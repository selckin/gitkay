//! The **commit list**: the rows of history the window shows, the virtual rows
//! included, with the selection and the search matches over them.
//!
//! It owns the rows and everything derived from them — the graph rows and their widest
//! lane count, the oid → row and first-child maps, the layout's resume state — and
//! keeps all of it in step across the three ways a list arrives: the startup install
//! (provisional or real), a rebuild, and an append. Which row stays selected when a
//! whole list is replaced is decided in ONE place (`reselect`), and a search query is
//! matched by ONE predicate (`commit_matches`), whether the list was rematched whole or
//! extended.
//!
//! Pure in `stats_ledger`'s way: no egui, no repository. The scope flags it needs are
//! fixed for the process and given at construction; everything else comes in on the
//! event that brings it, and what the app must pass on comes back as a value — the
//! real-commit count the history loader budgets, whether a selection moved.

use std::collections::{HashMap, HashSet};

use crate::graph::{GraphLayoutState, GraphRow, layout_graph_rows};
use crate::history::CommitInfo;
use crate::history_loader::Rows;
use crate::{CommitKind, is_real_commit, oid_hex_starts_with};

/// The commit list — see the module doc.
pub struct CommitList {
    /// `--reflog`: rows are parentless and routinely share oids, so a replaced list
    /// keeps the selection by INDEX and nothing is branch-highlighted.
    reflog: bool,
    /// `--combined`: the startup selection prefers the combined range row.
    combined: bool,
    /// The scope has a prefix a walk can resume — plain or `--all`, no path filter and
    /// no reflog. Only the history loader asks (`rows`).
    resumable: bool,
    commits: Vec<CommitInfo>,
    /// How many of `commits` are real, and the last of them — kept as the list
    /// changes, because the history loader's snapshot (`rows`) is taken every frame
    /// the view nears the end, and an append must stay O(tail).
    real: usize,
    last_real: Option<git2::Oid>,
    graph_rows: Vec<GraphRow>,
    graph_max_cols: usize,
    index_by_oid: HashMap<git2::Oid, usize>,
    first_child_of: HashMap<git2::Oid, usize>,
    layout_state: GraphLayoutState,
    selected: Option<usize>,
    /// Rows on the selected row's branch, drawn bright; empty when that would be every
    /// row (or nothing is selected, or in reflog mode).
    branch_highlight: HashSet<usize>,
    /// The search query, lowercased. Empty: no search.
    query: String,
    /// Rows matching `query`, ascending.
    matches: Vec<usize>,
    /// Which of `matches` is current.
    cursor: usize,
    /// Is this the provisional list? While true it must NOT be extended on scroll:
    /// `provisional_commits` can order rows past ~250 wrongly, and
    /// `load_commits_tail`'s resume assumes the prefix came from the real walk.
    provisional: bool,
    /// The row the startup install picked on the reader's behalf, as opposed to one
    /// they chose — what separates "the selection did not move" from "the reader
    /// settled on the tip commit" when the real list replaces a provisional one.
    auto_selected: Option<git2::Oid>,
}

impl CommitList {
    /// An empty list, its derived state taken from `derive` itself so it cannot drift
    /// from what one frame of the real function would produce.
    pub fn new(reflog: bool, combined: bool, resumable: bool) -> Self {
        let DerivedHistory {
            graph_rows,
            graph_max_cols,
            commit_index_by_oid,
            first_child_of,
            layout_state,
        } = derive(&[]);
        Self {
            reflog,
            combined,
            resumable,
            commits: Vec::new(),
            real: 0,
            last_real: None,
            graph_rows,
            graph_max_cols,
            index_by_oid: commit_index_by_oid,
            first_child_of,
            layout_state,
            selected: None,
            branch_highlight: HashSet::new(),
            query: String::new(),
            matches: Vec::new(),
            cursor: 0,
            provisional: false,
            auto_selected: None,
        }
    }

    /// The startup walk's list — `provisional` when it is the best-effort one shown
    /// while the real walk is still ordering the history. Answers the real-commit
    /// count, for the history loader.
    ///
    /// A list replacing a PROVISIONAL one keeps the READER's selection by oid instead
    /// of resetting: by then they may have clicked, and the whole point of showing
    /// early rows is that they are usable. "The reader's" is load-bearing, and it is
    /// why the app's own pick is remembered rather than merely the selection: the
    /// provisional list holds no virtual rows (the probes that decide those cost
    /// 162ms + 358ms, far past its deadline), so its auto-pick is the tip commit where
    /// the real list's is "Uncommitted changes". Carrying that over would open a slow
    /// repository on the tip commit while every other opens on the working tree. A
    /// reader who re-clicked that same already-selected row is the one case this
    /// cannot tell from no click at all, and it lands them on the standard startup
    /// state.
    ///
    /// The app's own pick clears the branch highlight — the state the window starts
    /// in, and why nothing is dimmed before the reader has chosen a row. A carried
    /// choice recomputes it, the highlight holding row INDICES and the real list
    /// prepending working-tree rows the provisional one has none of.
    pub fn install_startup(&mut self, commits: Vec<CommitInfo>, provisional: bool) -> usize {
        let chosen_by_reader = self
            .provisional
            .then(|| self.selected_oid())
            .flatten()
            .filter(|oid| Some(*oid) != self.auto_selected);
        let derived = derive(&commits);
        self.commits = commits;
        self.recount();
        self.install_derived(derived);
        self.provisional = provisional;
        // A query typed while the list was empty matched nothing.
        self.rematch();
        if let Some(i) = chosen_by_reader.and_then(|oid| self.index_by_oid.get(&oid).copied()) {
            self.auto_selected = None;
            self.reselect_at(i);
        } else {
            self.selected = startup_selection(&self.commits, self.combined);
            self.auto_selected = self.selected_oid();
            self.branch_highlight.clear();
        }
        self.real_count()
    }

    /// A rebuilt list, its derived state computed on the worker. Retires a provisional
    /// list — this one is real. Answers the real-commit count.
    pub fn rebuild(&mut self, commits: Vec<CommitInfo>, derived: DerivedHistory) -> usize {
        let previous = self.selection_anchor();
        self.provisional = false;
        self.commits = commits;
        self.recount();
        self.install_derived(derived);
        self.reselect(previous);
        self.real_count()
    }

    /// Rows the walk added past the end. Extends the derived state incrementally —
    /// resumes the graph layout from its stored end-of-list state, extends the maps and
    /// the matches — and leaves the selection where it is (an append moves no row).
    /// O(tail) but for the branch highlight, which the tail can extend. Falls back to a
    /// whole relayout when the resume would be unsound: a previously out-of-scope merge
    /// parent landing in this tail gives its already-laid-out merge row a diagonal only
    /// a relayout can add; the selection is then kept as a rebuild keeps it. Answers the
    /// real-commit count.
    pub fn append(&mut self, new: Vec<CommitInfo>) -> usize {
        if self.layout_state.resume_unsound_for(&new) {
            let previous = self.selection_anchor();
            self.commits.extend(new);
            self.recount();
            let derived = derive(&self.commits);
            self.install_derived(derived);
            self.reselect(previous);
            return self.real_count();
        }
        let base = self.commits.len();
        // The tail's own oids are the correct in-scope set: the walk is topological, so
        // a tail commit's parent is never in the prefix (see `layout_graph_rows`).
        let tail_oids: HashSet<git2::Oid> = new.iter().map(|c| c.oid).collect();
        let rows = layout_graph_rows(&new, |oid| tail_oids.contains(oid), &mut self.layout_state);
        self.graph_max_cols = self
            .graph_max_cols
            .max(rows.iter().map(|r| r.num_cols).max().unwrap_or(1));
        self.graph_rows.extend(rows);
        extend_commit_indexes(&mut self.index_by_oid, &mut self.first_child_of, &new, base);
        // Appending can only add matches, so extend rather than rescan: the cursor
        // stays valid, no match having moved or vanished.
        if !self.query.is_empty() {
            let q = &self.query;
            self.matches.extend(
                new.iter()
                    .enumerate()
                    .filter(|(_, c)| commit_matches(c, q))
                    .map(|(j, _)| base + j),
            );
        }
        self.real += real_commit_count(&new);
        self.last_real = last_real_oid(&new).or(self.last_real);
        self.commits.extend(new);
        match self.selected {
            Some(sel) => self.reselect_at(sel),
            None if !self.commits.is_empty() => self.reselect_at(0),
            None => {}
        }
        self.real_count()
    }

    /// Retake `real` and `last_real` over a replaced list.
    fn recount(&mut self) {
        self.real = real_commit_count(&self.commits);
        self.last_real = last_real_oid(&self.commits);
    }

    fn install_derived(&mut self, derived: DerivedHistory) {
        self.graph_rows = derived.graph_rows;
        self.graph_max_cols = derived.graph_max_cols;
        self.index_by_oid = derived.commit_index_by_oid;
        self.first_child_of = derived.first_child_of;
        self.layout_state = derived.layout_state;
    }

    /// What a replaced list restores the selection from.
    fn selection_anchor(&self) -> Anchor {
        Anchor {
            oid: self.selected_oid(),
            index: self.selected,
        }
    }

    /// The one rule for which row stays selected when a whole list is replaced
    /// (`reselect_row`), then the matches over the new rows.
    fn reselect(&mut self, previous: Anchor) {
        self.rematch();
        if let Some(i) = reselect_row(&self.commits, &self.index_by_oid, self.reflog, previous) {
            self.reselect_at(i);
        } else {
            self.selected = None;
            self.branch_highlight.clear();
        }
    }

    /// Select `idx` and recompute the branch highlight — the list's own re-selection,
    /// which is no news to anyone.
    fn reselect_at(&mut self, idx: usize) {
        self.selected = Some(idx);
        // Reflog entries are parentless, so branch-ancestry highlighting would dim
        // every other row whenever one is selected.
        if self.reflog {
            self.branch_highlight.clear();
            return;
        }
        let highlight =
            compute_branch_highlight(&self.commits, idx, &self.index_by_oid, &self.first_child_of);
        self.branch_highlight = if highlight.len() < self.commits.len() {
            highlight
        } else {
            HashSet::new()
        };
    }

    /// The reader selected `idx`. Answers whether the selection MOVED — what retires a
    /// write error raised on the previous row.
    pub fn select(&mut self, idx: usize) -> bool {
        let moved = self.selected != Some(idx);
        self.reselect_at(idx);
        moved
    }

    /// The search query changed (`q`, as typed). Rematches the rows and goes back to
    /// the first match, which it answers.
    pub fn set_query(&mut self, q: &str) -> Option<usize> {
        self.query = q.to_lowercase();
        self.cursor = 0;
        self.rematch();
        self.current_match()
    }

    /// Back to the first match, which it answers.
    pub fn rewind_matches(&mut self) -> Option<usize> {
        self.cursor = 0;
        self.current_match()
    }

    /// Move the current match `delta` steps, wrapping, and answer it.
    pub fn step_match(&mut self, delta: isize) -> Option<usize> {
        if self.matches.is_empty() {
            return None;
        }
        let len = self.matches.len() as isize;
        self.cursor = (self.cursor as isize + delta).rem_euclid(len) as usize;
        self.current_match()
    }

    /// Match every row against the query, keeping the cursor where it still names a
    /// match.
    fn rematch(&mut self) {
        if self.query.is_empty() {
            self.matches.clear();
        } else {
            let q = &self.query;
            self.matches = self
                .commits
                .iter()
                .enumerate()
                .filter(|(_, c)| commit_matches(c, q))
                .map(|(i, _)| i)
                .collect();
        }
        if self.cursor >= self.matches.len() {
            self.cursor = 0;
        }
    }

    pub fn current_match(&self) -> Option<usize> {
        self.matches.get(self.cursor).copied()
    }

    /// `(1-based current match, match count)`, or `None` with no matches.
    pub fn match_position(&self) -> Option<(usize, usize)> {
        (!self.matches.is_empty()).then(|| (self.cursor + 1, self.matches.len()))
    }

    pub const fn has_matches(&self) -> bool {
        !self.matches.is_empty()
    }

    pub fn is_match(&self, idx: usize) -> bool {
        self.matches.binary_search(&idx).is_ok()
    }

    /// The search query, lowercased.
    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn commits(&self) -> &[CommitInfo] {
        &self.commits
    }

    pub fn graph_rows(&self) -> &[GraphRow] {
        &self.graph_rows
    }

    pub const fn graph_max_cols(&self) -> usize {
        self.graph_max_cols
    }

    pub const fn selected(&self) -> Option<usize> {
        self.selected
    }

    /// The selected row's oid — the single bounds-checked `selected → commits → oid`
    /// lookup.
    pub fn selected_oid(&self) -> Option<git2::Oid> {
        self.selected
            .and_then(|s| self.commits.get(s))
            .map(|c| c.oid)
    }

    /// The row `oid` names, through the oid index.
    pub fn commit_for(&self, oid: git2::Oid) -> Option<&CommitInfo> {
        self.index_of(oid).and_then(|i| self.commits.get(i))
    }

    pub fn index_of(&self, oid: git2::Oid) -> Option<usize> {
        self.index_by_oid.get(&oid).copied()
    }

    /// Is row `idx` on the selected row's branch?
    pub fn in_branch(&self, idx: usize) -> bool {
        self.branch_highlight.contains(&idx)
    }

    /// Is any row branch-highlighted (so the others are drawn dim)?
    pub fn has_branch_highlight(&self) -> bool {
        !self.branch_highlight.is_empty()
    }

    pub const fn is_provisional(&self) -> bool {
        self.provisional
    }

    /// Real (non-virtual) rows — what a walk's `count` budgets, so the virtual rows
    /// never shrink the window or skew the history loader's "all loaded".
    pub const fn real_count(&self) -> usize {
        self.real
    }

    /// What the history loader needs to know about the list. `startup_landed`: the
    /// startup walk has installed, or been retired.
    pub fn rows(&self, startup_landed: bool) -> Rows<'_> {
        Rows {
            query: &self.query,
            matched: self.has_matches(),
            real: self.real,
            last_real: self.last_real,
            // Not the provisional list, and not before the startup list has landed —
            // the startup install looks again for both.
            real_list: startup_landed && !self.provisional,
            plain_scope: self.resumable,
        }
    }
}

/// The selection a replaced list is restored from.
#[derive(Clone, Copy)]
struct Anchor {
    oid: Option<git2::Oid>,
    index: Option<usize>,
}

/// Which row stays selected when a whole list is replaced: the previously selected
/// commit by oid, else row 0 — except under `--reflog`, where entries routinely share
/// oids (reset-and-back, amends) and restoring by oid would snap to whichever entry the
/// oid index holds for that commit (the last), the wrong `@{n}`, so the position is
/// kept instead. `None` only for an empty list.
fn reselect_row(
    commits: &[CommitInfo],
    index_by_oid: &HashMap<git2::Oid, usize>,
    reflog: bool,
    previous: Anchor,
) -> Option<usize> {
    let kept = if reflog {
        previous.index.filter(|&i| i < commits.len())
    } else {
        previous.oid.and_then(|oid| index_by_oid.get(&oid).copied())
    };
    kept.or_else(|| (!commits.is_empty()).then_some(0))
}

/// Whether a commit matches the (already lowercased) search query — the one predicate
/// shared by the whole rematch and the append's extension.
pub fn commit_matches(c: &CommitInfo, q: &str) -> bool {
    c.summary_lc.contains(q)
        || c.author_lc.contains(q)
        || oid_hex_starts_with(c.oid, q)
        || c.refs_lc.iter().any(|r| r.contains(q))
}

/// Number of real (non-virtual) commits in a list. `max`/`count` budget these, so the
/// 0-2 virtual rows never shrink the window or skew the `all_loaded` check.
pub fn real_commit_count(commits: &[CommitInfo]) -> usize {
    commits.iter().filter(|c| is_real_commit(c.oid)).count()
}

fn last_real_oid(commits: &[CommitInfo]) -> Option<git2::Oid> {
    commits
        .iter()
        .rev()
        .find(|c| is_real_commit(c.oid))
        .map(|c| c.oid)
}

/// Which row the window opens on, as a preference order: the combined range row when
/// `--combined` asked for it, else the first row that is NOT it, else whatever is there.
///
/// Preferring the other rows in the `false` case is the whole point of the flag
/// existing. The row is present for any lone-range scope, but landing on it by default
/// would change what `gitkay a..b` opens on for everyone already using it; the flag is
/// how you ask for it.
///
/// The last rung is not the same as the second: a range whose walk is empty (`a..b`
/// with `b` an ancestor of `a`) has the range row as its ONLY row, and "the first row
/// that isn't it" answers nothing there — the window would open with a visible row, no
/// selection, and a pane that stays empty until the user clicks. Preferring is the
/// honest shape; refusing to select is only right when there are no rows at all.
///
/// Pure and index-based so the rule is unit-testable without a repo or an egui context.
pub fn startup_selection(commits: &[CommitInfo], combined: bool) -> Option<usize> {
    let range_at = commits
        .iter()
        .position(|c| CommitKind::of(c.oid) == CommitKind::Range);
    if combined && let Some(i) = range_at {
        return Some(i);
    }
    (0..commits.len())
        .find(|&i| Some(i) != range_at)
        .or_else(|| (!commits.is_empty()).then_some(0))
}

/// The two commit-derived lookup maps `compute_branch_highlight` needs: oid → index, and
/// first-parent oid → its (topologically latest) child index. Built once when `commits`
/// changes and kept by `CommitList`, so per-selection highlighting doesn't rescan every
/// commit on each arrow-key step.
pub fn build_commit_indexes(
    commits: &[CommitInfo],
) -> (HashMap<git2::Oid, usize>, HashMap<git2::Oid, usize>) {
    let (mut index_by_oid, mut first_child_of) = (HashMap::new(), HashMap::new());
    extend_commit_indexes(&mut index_by_oid, &mut first_child_of, commits, 0);
    (index_by_oid, first_child_of)
}

/// Extend the two lookup maps for `new` rows appended at index `base` — the one fold
/// both maps are built by, so an appended list carries exactly the maps a fresh build
/// would produce. Plain insert for the index map; `or_insert` for first-child, which
/// keeps the first child met (topologically latest).
pub fn extend_commit_indexes(
    index_by_oid: &mut HashMap<git2::Oid, usize>,
    first_child_of: &mut HashMap<git2::Oid, usize>,
    new: &[CommitInfo],
    base: usize,
) {
    for (j, c) in new.iter().enumerate() {
        index_by_oid.insert(c.oid, base + j);
        if let Some(first_parent) = c.parents.first() {
            first_child_of.entry(*first_parent).or_insert(base + j);
        }
    }
}

/// Everything derived from a `commits` list: the graph rows, the max lane count
/// across them, the (oid→index, oid→first-child) lookup maps, and the layout's
/// end-of-list resume state (what `CommitList::append` continues from). Built by
/// `derive` — on the history worker for a rebuild, on the UI thread
/// otherwise — and installed whole by `CommitList` so the pieces
/// can't go out of sync with each other.
pub struct DerivedHistory {
    pub graph_rows: Vec<GraphRow>,
    pub graph_max_cols: usize,
    pub commit_index_by_oid: HashMap<git2::Oid, usize>,
    pub first_child_of: HashMap<git2::Oid, usize>,
    pub layout_state: GraphLayoutState,
}

pub fn derive(commits: &[CommitInfo]) -> DerivedHistory {
    // Built FIRST so the layout's in-scope test can read it: its keys are every
    // commit's oid, which is exactly the set the layout needs, and building a
    // `HashSet` beside it hashed the whole list a second time.
    let (commit_index_by_oid, first_child_of) = build_commit_indexes(commits);
    let mut layout_state = GraphLayoutState::default();
    let graph_rows = layout_graph_rows(
        commits,
        |oid| commit_index_by_oid.contains_key(oid),
        &mut layout_state,
    );
    let graph_max_cols = graph_rows.iter().map(|r| r.num_cols).max().unwrap_or(1);
    DerivedHistory {
        graph_rows,
        graph_max_cols,
        commit_index_by_oid,
        first_child_of,
        layout_state,
    }
}

/// Compute the set of commit indices to emphasize for `start_idx`.
/// Walks upward through first-parent children to stay on the selected lane,
/// and downward through all parents so merged ancestry stays highlighted.
pub fn compute_branch_highlight(
    commits: &[CommitInfo],
    start_idx: usize,
    index_by_oid: &HashMap<git2::Oid, usize>,
    first_child_of: &HashMap<git2::Oid, usize>,
) -> HashSet<usize> {
    let mut highlighted = HashSet::new();
    highlighted.insert(start_idx);

    // Walk downward: follow all parents so merged-in history stays highlighted.
    let mut stack = vec![start_idx];
    while let Some(idx) = stack.pop() {
        for parent_oid in &commits[idx].parents {
            if let Some(&parent_idx) = index_by_oid.get(parent_oid)
                && highlighted.insert(parent_idx)
            {
                stack.push(parent_idx);
            }
        }
    }

    // Walk upward: follow first-parent children
    let mut oid = commits[start_idx].oid;
    while let Some(&child_idx) = first_child_of.get(&oid) {
        highlighted.insert(child_idx);
        oid = commits[child_idx].oid;
    }

    highlighted
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::DiffSource;
    use crate::tests::{ci, commit, named, oid, range_row};

    /// `extend_commit_indexes` continues `build_commit_indexes`' fold: extending
    /// a prefix's maps with the tail must equal building from the full list.
    #[test]
    fn extend_commit_indexes_matches_full_build() {
        // Includes a shared first parent (3 and 4 both point at 2) so the
        // first-wins `or_insert` semantics are exercised across the split.
        let commits = vec![
            commit(6, &[5, 3]),
            commit(5, &[4]),
            commit(4, &[2]),
            commit(3, &[2]),
            commit(2, &[1]),
            commit(1, &[]),
        ];
        let (full_index, full_first_child) = build_commit_indexes(&commits);
        for split in 1..commits.len() {
            let (prefix, tail) = commits.split_at(split);
            let (mut index, mut first_child) = build_commit_indexes(prefix);
            extend_commit_indexes(&mut index, &mut first_child, tail, split);
            assert_eq!(index, full_index, "index map diverged at split {split}");
            assert_eq!(
                first_child, full_first_child,
                "first-child map diverged at split {split}"
            );
        }
    }

    #[test]
    fn test_merge_highlight_includes_merged_branch_ancestry() {
        //   1 (merge: parents 2, 3)
        //  / \
        // 2   3
        // |   |
        // 5   4
        //  \ /
        //   6
        let commits = vec![
            commit(1, &[2, 3]),
            commit(2, &[5]),
            commit(3, &[4]),
            commit(4, &[6]),
            commit(5, &[6]),
            commit(6, &[]),
        ];

        let (index_by_oid, first_child_of) = build_commit_indexes(&commits);
        let highlight = compute_branch_highlight(&commits, 0, &index_by_oid, &first_child_of);

        assert!(highlight.contains(&0), "merge commit should be highlighted");
        assert!(
            highlight.contains(&1),
            "first-parent side should be highlighted"
        );
        assert!(
            highlight.contains(&2),
            "merged branch tip should be highlighted"
        );
        assert!(
            highlight.contains(&3),
            "merged branch ancestry should be highlighted"
        );
    }

    /// `--combined` selects the row; without it the launch selection is unchanged.
    #[test]
    fn combined_flag_selects_the_range_row_at_startup() {
        let commits = vec![
            ci(range_row()),
            ci(DiffSource::Commit(oid(1))),
            ci(DiffSource::Commit(oid(2))),
        ];
        assert_eq!(startup_selection(&commits, true), Some(0));
        assert_eq!(startup_selection(&commits, false), Some(1));

        // No range row: the flag has nothing to select and must not shift anything.
        let plain = vec![
            ci(DiffSource::Commit(oid(1))),
            ci(DiffSource::Commit(oid(2))),
        ];
        assert_eq!(startup_selection(&plain, true), Some(0));
        assert_eq!(startup_selection(&plain, false), Some(0));

        assert_eq!(startup_selection(&[], true), None);
    }

    /// An empty walk (`a..b` with `b` an ancestor of `a`) leaves the range row alone in
    /// the list. Without the flag it is not PREFERRED, but it is still the only thing
    /// there — selecting nothing would open a window whose one visible row has an empty
    /// pane until it is clicked.
    #[test]
    fn a_lone_range_row_is_selected_even_without_the_flag() {
        let only = vec![ci(range_row())];
        assert_eq!(startup_selection(&only, false), Some(0));
        assert_eq!(startup_selection(&only, true), Some(0));
    }

    /// `ids`, newest first, each the first parent of the one before it.
    fn linear(ids: &[u32]) -> Vec<CommitInfo> {
        ids.iter()
            .enumerate()
            .map(|(i, &id)| commit(id, ids.get(i + 1).map_or(&[], std::slice::from_ref)))
            .collect()
    }

    /// A merge (5) of a side branch (4, 3) into a mainline (2, 1): highlighting one
    /// side leaves the other dim, so a highlight is never "every row".
    fn branchy() -> Vec<CommitInfo> {
        vec![
            commit(5, &[2, 4]),
            commit(4, &[3]),
            commit(3, &[1]),
            commit(2, &[1]),
            commit(1, &[]),
        ]
    }

    fn rebuilt(list: &mut CommitList, commits: Vec<CommitInfo>) -> usize {
        let derived = derive(&commits);
        list.rebuild(commits, derived)
    }

    fn plain() -> CommitList {
        CommitList::new(false, false, true)
    }

    /// A replaced list keeps the selected COMMIT, wherever it now sits; one that no
    /// longer holds it falls back to row 0, and an empty one selects nothing.
    #[test]
    fn a_rebuild_keeps_the_selected_commit_and_falls_back_to_row_zero() {
        let mut list = plain();
        let _ = list.install_startup(linear(&[3, 2, 1]), true);
        let _ = rebuilt(&mut list, linear(&[3, 2, 1]));
        assert!(!list.is_provisional(), "a rebuilt list is real");
        let _ = list.select(1);
        assert_eq!(rebuilt(&mut list, linear(&[9, 3, 2, 1])), 4);
        assert_eq!(list.selected_oid(), Some(oid(2)), "followed to row 2");
        assert_eq!(list.selected(), Some(2));

        let _ = rebuilt(&mut list, linear(&[8, 7]));
        assert_eq!(list.selected(), Some(0));

        let _ = rebuilt(&mut list, branchy());
        let _ = list.select(1);
        assert!(list.has_branch_highlight(), "control");
        let _ = rebuilt(&mut list, Vec::new());
        assert_eq!(list.selected(), None);
        assert!(!list.has_branch_highlight());
    }

    /// Reflog entries share oids (a reset and back), so a replaced reflog keeps the
    /// POSITION: by oid, the selection would snap to the other entry naming that
    /// commit — the wrong `@{n}`.
    #[test]
    fn a_rebuilt_reflog_keeps_the_position_not_the_oid() {
        let entries = || {
            vec![
                commit(1, &[]),
                commit(2, &[]),
                commit(1, &[]),
                commit(3, &[]),
            ]
        };
        let mut list = CommitList::new(true, false, false);
        let _ = rebuilt(&mut list, entries());
        let _ = list.select(0);
        assert!(
            !list.has_branch_highlight(),
            "reflog rows highlight nothing"
        );
        let _ = rebuilt(&mut list, entries());
        assert_eq!(
            list.selected(),
            Some(0),
            "not row 2, the other entry for that oid"
        );

        let _ = rebuilt(&mut list, entries()[..2].to_vec());
        assert_eq!(
            list.selected(),
            Some(0),
            "a position past the end falls back"
        );
    }

    /// The real list keeps a choice the READER made on the provisional one, by oid, and
    /// recomputes its highlight for the new indices; the app's own pick is not carried,
    /// so a slow repository opens where every other does.
    #[test]
    fn the_real_list_keeps_the_readers_choice_but_not_the_apps_pick() {
        // Untouched: the real list makes its own startup pick.
        let mut list = plain();
        let _ = list.install_startup(linear(&[3, 2, 1]), true);
        assert!(list.is_provisional());
        assert_eq!(list.selected_oid(), Some(oid(3)));
        assert!(
            !list.has_branch_highlight(),
            "nothing dimmed before a choice"
        );
        let _ = list.install_startup(linear(&[4, 3, 2, 1]), false);
        assert!(!list.is_provisional());
        assert_eq!(
            list.selected_oid(),
            Some(oid(4)),
            "not the provisional pick"
        );

        // Chosen: carried, at its new index, with a highlight for that index.
        let mut list = plain();
        let _ = list.install_startup(branchy()[1..].to_vec(), true);
        let _ = list.select(1);
        assert_eq!(list.selected_oid(), Some(oid(3)));
        let _ = list.install_startup(branchy(), false);
        assert_eq!(list.selected(), Some(2));
        assert!(
            list.in_branch(1) && !list.in_branch(3),
            "highlight for the new rows"
        );

        // Only a PROVISIONAL list hands its choice on, and the app's own pick leaves
        // nothing highlighted.
        let mut list = plain();
        let _ = list.install_startup(branchy(), false);
        let _ = list.select(1);
        assert!(list.has_branch_highlight(), "control");
        let _ = list.install_startup(branchy(), false);
        assert_eq!(list.selected(), Some(0));
        assert!(!list.has_branch_highlight());
    }

    /// `--combined` is the startup pick's to honour, through the list's own flag.
    #[test]
    fn the_startup_pick_honours_combined() {
        let rows = || vec![ci(range_row()), commit(1, &[])];
        let mut list = CommitList::new(false, true, true);
        let _ = list.install_startup(rows(), false);
        assert_eq!(list.selected(), Some(0));
        let mut list = plain();
        let _ = list.install_startup(rows(), false);
        assert_eq!(list.selected(), Some(1));
    }

    /// An append matches its rows with the predicate a whole rematch uses, keeping the
    /// cursor; the list it makes is the list a whole install would.
    #[test]
    fn an_append_extends_the_matches_as_a_whole_rematch_would() {
        let rows: Vec<CommitInfo> = (1..=30u32)
            .rev()
            .map(|i| {
                let parents: Vec<u32> = (i > 1).then_some(i - 1).into_iter().collect();
                named(i, &parents, &format!("Fix {}", i % 4))
            })
            .collect();
        let mut whole = plain();
        let _ = whole.install_startup(rows.clone(), false);
        let _ = whole.set_query("FIX 1");
        for split in [1, 7, 29] {
            let mut list = plain();
            let _ = list.install_startup(rows[..split].to_vec(), false);
            let _ = list.set_query("FIX 1");
            let _ = list.step_match(1);
            let before = list.match_position();
            let real = list.append(rows[split..].to_vec());
            assert_eq!(real, 30);
            assert_eq!(list.matches, whole.matches, "split {split}");
            assert_eq!(list.graph_rows(), whole.graph_rows(), "split {split}");
            if let Some((at, _)) = before {
                assert_eq!(list.match_position().map(|p| p.0), Some(at), "cursor kept");
            }
        }
    }

    /// An append whose tail brings a merge parent the laid-out rows had to skip cannot
    /// resume the layout: it lays out again, keeping the selection as a rebuild does.
    #[test]
    fn an_append_that_cannot_resume_lays_out_again_and_keeps_the_selection() {
        let all = vec![
            commit(4, &[3, 1]),
            commit(3, &[2]),
            commit(2, &[1]),
            commit(1, &[]),
        ];
        let mut list = plain();
        let _ = list.install_startup(all[..2].to_vec(), false);
        let _ = list.select(1);
        assert!(list.layout_state.resume_unsound_for(&all[2..]), "control");
        let _ = list.append(all[2..].to_vec());
        assert_eq!(list.graph_rows(), derive(&all).graph_rows.as_slice());
        assert_eq!(list.selected_oid(), Some(oid(3)));
        assert_eq!(list.selected(), Some(1));
    }

    /// An append into an empty selection selects row 0, as a rebuild would.
    #[test]
    fn an_append_into_nothing_selected_selects_the_first_row() {
        let mut list = plain();
        let _ = list.append(linear(&[2, 1]));
        assert_eq!(list.selected(), Some(0));
    }

    /// `select` answers whether the selection MOVED: re-selecting the row it is on is
    /// no news, which is what keeps a write error on screen.
    #[test]
    fn select_reports_a_move_only_on_a_change() {
        let mut list = plain();
        let _ = list.install_startup(branchy(), false);
        assert!(list.select(1));
        assert!(!list.select(1));
        // The side branch (4, 3) down to the root; not the merge, whose first parent
        // is the mainline, nor the mainline.
        assert!([1, 2, 4].iter().all(|&i| list.in_branch(i)));
        assert!(!list.in_branch(0) && !list.in_branch(3));
    }

    /// A query resets to its first match; stepping wraps both ways; rewinding goes back
    /// to the first.
    #[test]
    fn matches_step_and_wrap() {
        let mut list = plain();
        // Typed before the list arrived: matched once it does.
        assert_eq!(list.set_query("c"), None);
        let _ = list.install_startup(
            vec![
                named(3, &[2], "a x"),
                named(2, &[1], "b"),
                named(1, &[], "c x"),
            ],
            false,
        );
        assert!(list.is_match(2), "the query typed before the list");
        assert_eq!(list.set_query("X"), Some(0));
        assert_eq!(list.match_position(), Some((1, 2)));
        assert_eq!(list.step_match(1), Some(2));
        assert_eq!(
            list.set_query("x"),
            Some(0),
            "a new query starts at its first match"
        );
        assert_eq!(list.step_match(1), Some(2));
        assert_eq!(list.step_match(1), Some(0));
        assert_eq!(list.step_match(-1), Some(2));
        assert_eq!(list.rewind_matches(), Some(0));
        assert!(list.is_match(2) && !list.is_match(1));
        assert_eq!(list.set_query("zzz"), None);
        assert_eq!(list.step_match(1), None);
        assert_eq!(list.match_position(), None);
    }

    /// What the history loader is told: no real list while provisional or before the
    /// startup walk landed, the last REAL row, and the scope's resumability.
    #[test]
    fn rows_describe_the_list_to_the_history_loader() {
        let mut list = CommitList::new(false, false, false);
        let mut rows = linear(&[2, 1]);
        rows.push(ci(range_row()));
        let _ = list.install_startup(rows, true);
        let r = list.rows(true);
        assert!(!r.real_list, "provisional");
        assert_eq!((r.real, r.last_real), (2, Some(oid(1))));
        assert!(!r.plain_scope);
        let _ = list.install_startup(linear(&[2, 1]), false);
        assert!(list.rows(true).real_list);
        assert!(
            !list.rows(false).real_list,
            "the startup walk not yet landed"
        );
    }

    /// The kept count and last real row agree with a recount after every way the list
    /// changes: the startup install, a rebuild, a resumed append, a relaid append and
    /// an append of virtual rows only.
    #[test]
    fn the_kept_real_count_agrees_with_a_recount_after_every_change() {
        fn check(list: &CommitList) {
            let r = list.rows(true);
            assert_eq!(r.real, real_commit_count(list.commits()));
            assert_eq!(r.last_real, last_real_oid(list.commits()));
            assert_eq!(list.real_count(), r.real);
        }
        let mut list = plain();
        check(&list);
        let mut rows = vec![ci(range_row())];
        rows.extend(linear(&[9, 8]));
        let _ = list.install_startup(rows, false);
        check(&list);
        let _ = list.append(linear(&[7, 6]));
        check(&list);
        let _ = list.append(vec![ci(range_row())]);
        check(&list);
        let _ = rebuilt(&mut list, branchy());
        check(&list);
        // The tail holds 4, the merge's out-of-scope second parent: the relayout path.
        let mut list = plain();
        let _ = list.install_startup(vec![commit(5, &[2, 4]), commit(2, &[1])], false);
        let _ = list.append(vec![commit(4, &[3]), commit(3, &[1]), commit(1, &[])]);
        check(&list);
        assert_eq!(list.real_count(), 5);
    }
}
