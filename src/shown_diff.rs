//! The **shown diff**: the diff the diff pane displays, together with the file list laid
//! out from it — one value, replaced, stashed and re-laid whole.
//!
//! What it holds is the diff itself (`DiffData`, kept whole rather than split into the
//! app's fields, so no field of it can be lost at the display boundary), the word-diff
//! emphasis of the rows around the viewport, and the layout: the sidebar's rows, each
//! file's line range in the pane, and which files are test code. The layout is derived
//! from the diff and the `[diff] file_list` setting in ONE place, `lay_out`, which also
//! re-lays the pane's rows into the order the sidebar lists them — so the two can never
//! disagree, and no caller can replace the diff and forget the layout.
//!
//! It reports what happened and calls nothing: whoever replaces or re-lays it tells the
//! colour pass and the reading position (`PaneColour`, `PanePosition`). And it never
//! frees on the frame loop: everything it replaces goes to `reaper::dispose`.

use std::ops::Range;
use std::sync::Arc;

use crate::config::FileListLayout;
use crate::diff::{self, DiffData, DiffLines, FileEntry, RowEmphasis, RowSpans, emphasize_rows};
use crate::highlight::Span;
use crate::{reaper, split_dir, testcode};

/// The diff on the pane and the file list laid out from it — see the module doc.
pub struct ShownDiff {
    data: DiffData,
    /// Word-diff emphasis, one slot per row, filled a window at a time
    /// (`fill_emphasis`). Not part of the diff and never carried across one: a replace
    /// or a re-lay that moves rows blanks it.
    emphasis: RowEmphasis,
    rows: Vec<FileListRow>,
    /// Per file, in pane order: (first line, line count) — `diff::file_line_starts`
    /// over the laid-out files.
    line_starts: Vec<(usize, usize)>,
    /// Per file, in pane order: whether it is test code (`testcode::is_test_path`).
    is_test: Vec<bool>,
    /// Moves on every lay-out, so a cache of per-row galleys can key on it rather
    /// than being reset by whoever rebuilt the rows (`SidebarCache::ensure`).
    layout_gen: u64,
}

impl Default for ShownDiff {
    fn default() -> Self {
        Self {
            data: DiffData::empty(),
            emphasis: RowEmphasis::default(),
            rows: Vec::new(),
            line_starts: Vec::new(),
            is_test: Vec::new(),
            layout_gen: 0,
        }
    }
}

impl ShownDiff {
    /// Show `data`, laid out per `layout`. The outgoing diff and its emphasis are freed
    /// on the drop thread: its rows free in O(chunks), but a coloured diff's spans are
    /// a free per coloured row (3.24s at 76.5M lines, before the arena). Usually there
    /// is nothing left to free — `take` moved it into the cache first.
    pub fn replace(&mut self, data: DiffData, layout: FileListLayout) {
        let rows = data.lines.len();
        // Index `i` has to mean row `i` in both. Every writer goes through `PerRow`,
        // sized against the rows where a diff is built, so this is a check on the
        // builders rather than on anything done here.
        debug_assert_eq!(
            data.spans.rows(),
            rows,
            "a diff's spans must have a slot per row"
        );
        let t_swap = std::time::Instant::now();
        reaper::dispose((
            std::mem::replace(&mut self.data, data),
            std::mem::replace(&mut self.emphasis, RowEmphasis::blank(rows)),
        ));
        let swap = t_swap.elapsed();
        let t_layout = std::time::Instant::now();
        // Whether rows moved is no news here: everything was replaced.
        let _ = self.lay_out(layout);
        let layout = t_layout.elapsed();
        // Attributed, because this is the frame the reader feels on a large diff and
        // its two halves fail differently: the swap is per-CHUNK work (sizing the new
        // diff's slots — the outgoing one is freed off this thread) and the layout is
        // the re-lay, which is O(lines) only when the file order actually moves.
        if swap + layout > crate::DIFF_INSTALL_SLOW {
            log::debug!("perf: diff install {rows} lines: swap {swap:?}, layout {layout:?}");
        }
    }

    /// Hand the shown diff back whole — rows, spans (so a revisit restores its colour
    /// rather than re-tokenizing it), files and flags — leaving the pane empty. The
    /// emphasis does not go with it: it is one viewport's worth of LCS, refilled on the
    /// frame the diff is next drawn.
    pub fn take(&mut self) -> DiffData {
        reaper::dispose(std::mem::take(&mut self.emphasis));
        let data = std::mem::replace(&mut self.data, DiffData::empty());
        self.rows.clear();
        self.line_starts.clear();
        self.is_test.clear();
        self.layout_gen = self.layout_gen.wrapping_add(1);
        data
    }

    /// Lay the shown diff out again under `layout` — the `[diff] file_list` setting
    /// changed and nothing else. Answers whether rows MOVED, which the caller must pass
    /// on: a highlight pass names its results by row index and the row map names lines
    /// by index, so both are now pointing at the wrong rows (`PaneColour::content_changed`,
    /// `PanePosition::relaid`).
    #[must_use = "rows that moved invalidate the colour pass and the row map"]
    pub fn relay(&mut self, layout: FileListLayout) -> bool {
        self.lay_out(layout)
    }

    /// The one place the layout is derived. `build_file_rows` decides the order files
    /// are READ in — the sidebar's rows, grouped by directory with root-level files
    /// last — and `diff::order_files` re-lays the pane's patch bodies to match, so the
    /// pane and the list beside it can never disagree in any layout. A row's `idx`
    /// names a position in `files`, which the permutation moves, so the rows are
    /// renumbered: after it, the k-th file row IS `files[k]`. `order_files` is
    /// idempotent, so a diff already laid out (a cache hit, a store load, either flat
    /// layout) costs an O(files) scan and nothing more.
    fn lay_out(&mut self, layout: FileListLayout) -> bool {
        let mut rows = {
            let files: Vec<(&str, Option<&str>)> = self
                .data
                .files
                .iter()
                .map(|f| (f.path.as_str(), f.old_path.as_deref()))
                .collect();
            build_file_rows(&files, layout)
        };
        let order: Vec<usize> = rows
            .iter()
            .filter_map(|r| match *r {
                FileListRow::File { idx, .. } => Some(idx),
                FileListRow::Header { .. } => None,
            })
            .collect();
        let moved = diff::order_files(
            &mut self.data.lines,
            &mut self.data.spans,
            &mut self.data.files,
            &order,
        );
        if moved {
            for (k, idx) in rows
                .iter_mut()
                .filter_map(|r| match r {
                    FileListRow::File { idx, .. } => Some(idx),
                    FileListRow::Header { .. } => None,
                })
                .enumerate()
            {
                *idx = k;
            }
            // The emphasis is dropped rather than moved, being the cheap half: it
            // covers one viewport and refills on the next frame, where the spans it
            // sits beside — moved with their rows by `order_files` — cost seconds to
            // recompute.
            reaper::dispose(std::mem::replace(
                &mut self.emphasis,
                RowEmphasis::blank(self.data.lines.len()),
            ));
        }
        self.line_starts = diff::file_line_starts(&self.data.files);
        // Row order IS file order after the renumbering above, so the rows' flags read
        // off in sequence are indexed by file.
        self.is_test = rows
            .iter()
            .filter_map(|r| match *r {
                FileListRow::File { test, .. } => Some(test),
                FileListRow::Header { .. } => None,
            })
            .collect();
        self.rows = rows;
        self.layout_gen = self.layout_gen.wrapping_add(1);
        moved
    }

    pub const fn lines(&self) -> &Arc<DiffLines> {
        &self.data.lines
    }

    pub const fn files(&self) -> &Arc<Vec<FileEntry>> {
        &self.data.files
    }

    pub const fn spans(&self) -> &RowSpans {
        &self.data.spans
    }

    pub const fn emphasis(&self) -> &RowEmphasis {
        &self.emphasis
    }

    /// The widest row, in chars — sizes the pane's horizontal scroll.
    pub const fn max_chars(&self) -> usize {
        self.data.max_chars
    }

    /// The diff fell back to raw content for a file whose textconv driver failed.
    pub fn outcome(&self) -> crate::diff::BuildOutcome {
        self.data.outcome()
    }

    /// The sidebar's rows.
    pub fn rows(&self) -> &[FileListRow] {
        &self.rows
    }

    /// Per file: (first line, line count) in the pane.
    pub fn line_starts(&self) -> &[(usize, usize)] {
        &self.line_starts
    }

    /// Per file: whether it is test code.
    pub fn is_test(&self) -> &[bool] {
        &self.is_test
    }

    /// Moves whenever the sidebar's rows are rebuilt.
    pub const fn layout_gen(&self) -> u64 {
        self.layout_gen
    }

    /// Record one row's syntax spans. A row past the end is dropped: a highlight batch
    /// is computed against a snapshot of the diff and can outlive it.
    pub fn set_spans(&mut self, row: usize, spans: Vec<Span>) {
        self.data.spans.set(row, spans);
    }

    /// Forget every row's spans — a span setting changed — freeing them off the frame
    /// loop.
    pub fn blank_spans(&mut self) {
        reaper::dispose(self.data.spans.take_all());
    }

    /// What a colour pass run on the frame loop reads and writes.
    pub fn colour_parts(&mut self) -> (&DiffLines, &mut RowSpans, &[FileEntry]) {
        (&self.data.lines, &mut self.data.spans, &self.data.files)
    }

    /// Fill word-diff emphasis for the rows in `window` (`emphasize_rows`, which skips
    /// what is already decided).
    pub fn fill_emphasis(&mut self, window: Range<usize>) {
        emphasize_rows(&self.data.lines, &mut self.emphasis, window);
    }

    /// Abandon the shown diff without freeing it — the process is exiting, and freeing
    /// a coloured diff is a free per coloured row (see `GitkApp`'s `Drop`). A live
    /// highlight worker may hold the other reference to the rows; forgetting ours is
    /// what abandons them rather than leaving the freeing to whichever side lost the
    /// race.
    pub fn abandon(&mut self) {
        std::mem::forget(std::mem::take(self));
    }
}

/// One rendered row of the file-list sidebar.
pub enum FileListRow {
    /// A directory header (grouped layout only): the dir path with trailing `/` — or,
    /// for a Maven `src/main/` directory merged with its `src/test/` mirror, the
    /// shorter `module · package/` label `dir_header` gives it — plus
    /// `dim_len`, the byte length of the leading path it shares with the header above
    /// it. Precomputed at build time (the header sequence is fixed per rebuild) and
    /// drawn dimmed by `draw_dir_header`, so the draw loop needn't re-derive it per frame.
    Header { label: String, dim_len: usize },
    /// A file row. `idx` indexes the shown diff's files; `label` is what to draw.
    File {
        idx: usize,
        label: String,
        indented: bool,
        /// Test code (`testcode::is_test_path`) — decided here, once, and read back
        /// by the layout into the per-file test flags both bars draw from.
        test: bool,
    },
}

/// git-style rename/copy display: the parts common to `old` and `new` are factored
/// out at `/` boundaries, leaving the change in `{old ⇒ new}` braces. Returns
/// `(common_dir_prefix, label)`, where `prefix + label` is the full form —
/// `("a/b/", "{ ⇒ sub}/x.rs")` for a move into `sub/`, `("d/", "{a.txt ⇒ b.txt}")`
/// for a same-directory rename, `("", "x ⇒ y")` when nothing is shared. `prefix`
/// (always "" or `/`-terminated) is the directory the file groups under.
fn rename_brace(old: &str, new: &str) -> (String, String) {
    let (a, b) = (old.as_bytes(), new.as_bytes());
    let (la, lb) = (a.len(), b.len());

    // Common prefix, snapped to the last shared '/' — the same whole-segment shared
    // prefix `diff::common_dir_prefix_len` computes for directory-header dimming.
    let pfx = diff::common_dir_prefix_len(old, new);

    // Common suffix, snapped to a '/'. The floor lets the suffix reuse the slash that
    // ends the prefix (pfx > 0 ⇒ old[pfx-1] == '/'), which produces the
    // `dir/{ ⇒ sub}/file` form. Paths never contain a NUL byte, so 0 is a safe
    // past-the-end sentinel that matches only itself and is never '/'.
    let floor = pfx.saturating_sub(1);
    let byte_at = |s: &[u8], i: usize| if i == s.len() { 0u8 } else { s[i] };
    let mut sfx = 0;
    let (mut ai, mut bi) = (la, lb);
    while ai >= floor && bi >= floor && byte_at(a, ai) == byte_at(b, bi) {
        if byte_at(a, ai) == b'/' {
            sfx = la - ai;
        }
        if ai == 0 || bi == 0 {
            break;
        }
        ai -= 1;
        bi -= 1;
    }

    if pfx + sfx == 0 {
        return (String::new(), format!("{old} ⇒ {new}"));
    }
    let a_mid = &old[pfx..pfx + la.saturating_sub(pfx + sfx)];
    let b_mid = &new[pfx..pfx + lb.saturating_sub(pfx + sfx)];
    let suffix = &old[la - sfx..];
    (
        old[..pfx].to_string(),
        format!("{{{a_mid} ⇒ {b_mid}}}{suffix}"),
    )
}

/// The grouped-layout header a directory lists under, as `(sort key, label)`. A plain
/// directory is both. A Maven `src/main/` directory and its `src/test/` mirror
/// (`testcode::maven_dir`) share one: the key is the `src/main/` spelling, so a
/// module's `pom.xml` (`core/`) still sorts before its sources and `core/docs/`
/// before both, and the label drops the `src/main/java` the key spells out —
/// `core · org/example/match/`. A language other than Java is kept
/// (`core · resources · org/example/`), as is Java's own name when no package follows,
/// so a label is never empty.
fn dir_header(dir: &str) -> (String, String) {
    let Some(m) = testcode::maven_dir(dir) else {
        return (dir.to_string(), dir.to_string());
    };
    // The root module is named `src`, so a merged header can never read as a plain
    // top-level directory (`src · resources/`, not a `resources/` beside a real one).
    let mut parts = vec![m.module.strip_suffix('/').unwrap_or("src")];
    if m.lang != "java" || m.pkg.is_empty() {
        parts.push(m.lang);
    }
    if let Some(pkg) = m.pkg.strip_suffix('/') {
        parts.push(pkg);
    }
    (
        format!("{}src/main/{}/{}", m.module, m.lang, m.pkg),
        format!("{}/", parts.join(" · ")),
    )
}

/// Turn the diff's files (new path + optional rename/copy source) into render rows
/// for the given layout. `Name`/`Full` are flat (diff order); `Grouped` groups files
/// by directory — one header per directory (alphabetical, parents before children),
/// labels indented underneath, root-level files last without a header. A renamed or
/// copied file is shown git-style (`rename_brace`) and grouped under the directory
/// common to its old and new path, so the move reads clearly (`{ ⇒ admin}/File.java`
/// under the `…/actions/` header) instead of a bare `File.java → File.java`. A Maven
/// `src/main/` directory and its `src/test/` mirror share one header, so a class and
/// its test list next to each other (`dir_header`).
pub fn build_file_rows(files: &[(&str, Option<&str>)], layout: FileListLayout) -> Vec<FileListRow> {
    let full = layout == FileListLayout::Full;
    let grouped = layout == FileListLayout::Grouped;
    let test: Vec<bool> = files
        .iter()
        .map(|&(new, _)| testcode::is_test_path(new))
        .collect();
    // (group directory, rendered label) per file. The group directory is read only
    // by the Grouped arm below, so the flat Name/Full layouts skip its allocation.
    let computed: Vec<(String, String)> = files
        .iter()
        // `old` is already `None` for a non-rename — append_diff_body records it only
        // when the raw *bytes* differ. This extra string-level guard is a rendering
        // safeguard, not a second identity decision: it keeps rename_brace from
        // emitting a degenerate `{ ⇒ }` when two distinct non-UTF-8 paths collide to
        // the same lossy display string.
        .map(|&(new, old)| {
            old.filter(|o| *o != new).map_or_else(
                || {
                    let (dir, base) = split_dir(new);
                    let label = if full { new } else { base };
                    let dir = if grouped {
                        dir.to_string()
                    } else {
                        String::new()
                    };
                    (dir, label.to_string())
                },
                |old| {
                    let (prefix, brace) = rename_brace(old, new);
                    // Grouped/Name show the compact brace; Full prepends the full prefix.
                    let label = if full {
                        format!("{prefix}{brace}")
                    } else {
                        brace
                    };
                    (prefix, label)
                },
            )
        })
        .collect();

    match layout {
        FileListLayout::Name | FileListLayout::Full => computed
            .into_iter()
            .enumerate()
            .map(|(idx, (_, label))| FileListRow::File {
                idx,
                label,
                indented: false,
                test: test[idx],
            })
            .collect(),
        FileListLayout::Grouped => {
            // Group indices by directory, then each directory under its header —
            // one per directory, except that a Maven `src/test/` directory shares its
            // `src/main/` mirror's (`dir_header`). The header's key sorts directories
            // alphabetically (parents before children). Root files ("") are split out
            // and emitted last, headerless.
            let mut by_dir: std::collections::BTreeMap<&str, Vec<usize>> =
                std::collections::BTreeMap::new();
            for (idx, (dir, _)) in computed.iter().enumerate() {
                by_dir.entry(dir.as_str()).or_default().push(idx);
            }
            let root = by_dir.remove("").unwrap_or_default();
            let mut by_header: std::collections::BTreeMap<String, (String, Vec<usize>)> =
                std::collections::BTreeMap::new();
            for (dir, idxs) in by_dir {
                let (key, label) = dir_header(dir);
                let (_, group) = by_header.entry(key).or_insert_with(|| (label, Vec::new()));
                group.extend(idxs);
            }
            // Emit each directory's header then its files (sorted by label); root files
            // trail last, headerless. `dim_len` — the leading path a header shares with
            // the one above it — is fixed by the header sequence, so it's computed here
            // (once per rebuild) rather than re-derived every frame in the draw loop.
            // Labels are cloned out of `computed`: they're short (basenames / brace forms)
            // and this runs once per selection, not per frame.
            let mut rows = Vec::with_capacity(computed.len() + by_header.len());
            //
            // A merged Maven header can hold one file of a name from each set
            // (`application.properties` in main and test resources). The header's key
            // IS the `src/main/` directory, so a file whose own directory is not the
            // key came from the `src/test/` mirror: the pair sorts main-first and the
            // mirrored one says so, or the two rows are identical.
            let push_files =
                |rows: &mut Vec<FileListRow>, mut idxs: Vec<usize>, key: &str, indented: bool| {
                    let mirrored = |idx: usize| computed[idx].0 != key;
                    idxs.sort_by(|&a, &b| {
                        (&computed[a].1, mirrored(a)).cmp(&(&computed[b].1, mirrored(b)))
                    });
                    for (k, &idx) in idxs.iter().enumerate() {
                        let label = &computed[idx].1;
                        let twin = k > 0 && computed[idxs[k - 1]].1 == *label;
                        let label = if twin && mirrored(idx) {
                            format!("{label} (test)")
                        } else {
                            label.clone()
                        };
                        rows.push(FileListRow::File {
                            idx,
                            label,
                            indented,
                            test: test[idx],
                        });
                    }
                };
            let mut prev_label = String::new();
            for (key, (label, idxs)) in by_header {
                rows.push(FileListRow::Header {
                    dim_len: diff::common_dir_prefix_len(&prev_label, &label),
                    label: label.clone(),
                });
                prev_label = label;
                push_files(&mut rows, idxs, &key, true);
            }
            push_files(&mut rows, root, "", false);
            rows
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::{DiffLine, LineKind};

    #[test]
    fn build_file_rows_name_mode_is_flat_basenames() {
        let files = [("src/a.rs", None), ("b.rs", None)];
        let rows = build_file_rows(&files, FileListLayout::Name);
        let desc: Vec<String> = rows.iter().map(row_desc).collect();
        assert_eq!(desc, vec!["F:0:a.rs:false", "F:1:b.rs:false"]);
    }

    #[test]
    fn build_file_rows_full_mode_is_flat_full_paths() {
        let files = [("src/a.rs", None), ("b.rs", None)];
        let rows = build_file_rows(&files, FileListLayout::Full);
        let desc: Vec<String> = rows.iter().map(row_desc).collect();
        assert_eq!(desc, vec!["F:0:src/a.rs:false", "F:1:b.rs:false"]);
    }

    #[test]
    fn build_file_rows_grouped_sorts_and_headers() {
        // Diff order is unsorted; grouped groups by directory (alphabetical,
        // parents before children) with root files last.
        let files = [
            ("src/main/java/com/acme/Foo.java", None), // 0
            ("src/main/java/com/acme/Bar.java", None), // 1
            ("docs/guide.md", None),                   // 2
            ("README.md", None),                       // 3
        ];
        let rows = build_file_rows(&files, FileListLayout::Grouped);
        let desc: Vec<String> = rows.iter().map(row_desc).collect();
        assert_eq!(
            desc,
            vec![
                "H:docs/",
                "F:2:guide.md:true",
                "H:src · com/acme/",
                "F:1:Bar.java:true", // Bar sorts before Foo
                "F:0:Foo.java:true",
                "F:3:README.md:false", // root, no header, last
            ]
        );
    }

    #[test]
    fn dir_header_labels() {
        let label = |dir: &str| dir_header(dir).1;
        assert_eq!(label("docs/"), "docs/");
        // The root module is `src`, so it cannot pass for a top-level directory.
        assert_eq!(label("src/main/java/org/example/"), "src · org/example/");
        assert_eq!(label("src/main/resources/"), "src · resources/");
        assert_eq!(
            label("app/mod/src/test/resources/org/"),
            "app/mod · resources · org/"
        );
        assert_eq!(label("core/src/main/resources/"), "core · resources/");
        // Java's name stays when no package follows, so the label is never bare.
        assert_eq!(label("core/src/main/java/"), "core · java/");
        assert_eq!(label("src/main/java/"), "src · java/");
        // Both sets key on the `src/main/` spelling.
        assert_eq!(
            dir_header("core/src/test/java/org/").0,
            "core/src/main/java/org/"
        );
    }

    /// A Maven `src/main/` package and its `src/test/` mirror are ONE header, so a
    /// class and its test read next to each other — in the pane too, which follows
    /// this order. Headers still sort by path (the `src/main/` spelling), so a
    /// module's `pom.xml` precedes its sources and modules stay apart.
    #[test]
    fn build_file_rows_grouped_merges_maven_main_and_test() {
        let files = [
            ("core/src/test/java/org/example/MatcherTest.java", None), // 0
            ("core/src/main/java/org/example/Matcher.java", None),     // 1
            ("core/pom.xml", None),                                    // 2
            ("core/src/test/resources/data.json", None),               // 3
            ("api/src/main/java/org/Api.java", None),                  // 4
            ("core/src/main/java/org/example/sub/Deep.java", None),    // 5
            ("core/src/it/java/org/example/MatcherIT.java", None),     // 6: not paired
        ];
        let rows = build_file_rows(&files, FileListLayout::Grouped);
        let desc: Vec<String> = rows.iter().map(row_desc).collect();
        assert_eq!(
            desc,
            vec![
                "H:api · org/",
                "F:4:Api.java:true",
                "H:core/",
                "F:2:pom.xml:true",
                "H:core/src/it/java/org/example/",
                "F:6:MatcherIT.java:true",
                "H:core · org/example/",
                "F:1:Matcher.java:true",
                "F:0:MatcherTest.java:true",
                "H:core · org/example/sub/",
                "F:5:Deep.java:true",
                "H:core · resources/",
                "F:3:data.json:true",
            ]
        );
        // Each row carries its own classification, which `ShownDiff::lay_out` reads
        // back per file: under the merged header only the test class is marked.
        let tests: Vec<(usize, bool)> = rows
            .iter()
            .filter_map(|r| match *r {
                FileListRow::File { idx, test, .. } => Some((idx, test)),
                FileListRow::Header { .. } => None,
            })
            .filter(|&(idx, _)| idx <= 1)
            .collect();
        assert_eq!(tests, vec![(1, false), (0, true)]);
        // The breadcrumb dimming reads the LABELS, so a sub-package dims the
        // package header it repeats.
        let dims: Vec<usize> = rows
            .iter()
            .filter_map(|r| match r {
                FileListRow::Header { dim_len, .. } => Some(*dim_len),
                FileListRow::File { .. } => None,
            })
            .collect();
        assert_eq!(dims, vec![0, 0, 5, 0, "core · org/example/".len(), 0]);
    }

    /// The one collision a merged header makes: a file of the same name in each
    /// set. The pair lists main first and the test one says so, where it used to be
    /// two identical rows.
    #[test]
    fn build_file_rows_names_the_test_twin_under_a_merged_header() {
        let files = [
            ("core/src/test/resources/app.properties", None), // 0
            ("core/src/main/resources/app.properties", None), // 1
            ("core/src/test/resources/only-test.json", None), // 2
        ];
        let rows = build_file_rows(&files, FileListLayout::Grouped);
        let desc: Vec<String> = rows.iter().map(row_desc).collect();
        assert_eq!(
            desc,
            vec![
                "H:core · resources/",
                "F:1:app.properties:true",
                "F:0:app.properties (test):true",
                "F:2:only-test.json:true",
            ]
        );
    }

    fn fe(path: &str, start: Option<usize>) -> FileEntry {
        crate::test_repo::file_entry(path, start)
    }

    /// A diff in DELTA order — what a build produces — whose grouped layout differs:
    /// one header row, then a modified class (a `-`/`+` pair word diff can align), a
    /// README, a guide, and the class's test.
    fn delta_ordered() -> DiffData {
        let mut lines = vec![DiffLine::new("commit", LineKind::Meta)];
        let mut files = Vec::new();
        for (path, body) in [
            (
                "src/main/java/a/Foo.java",
                &["-let a = 1;", "+let b = 2;"][..],
            ),
            ("README.md", &["+readme"][..]),
            ("docs/guide.md", &["+guide"][..]),
            ("src/test/java/a/FooTest.java", &["+test"][..]),
        ] {
            files.push(fe(path, Some(lines.len())));
            lines.push(DiffLine::new(path, LineKind::FileName));
            for row in body {
                let kind = if row.starts_with('-') {
                    LineKind::Del
                } else {
                    LineKind::Add
                };
                lines.push(DiffLine::new(*row, kind));
            }
        }
        DiffData::with_max_chars(DiffLines::from(lines), files, 40).incomplete()
    }

    fn paths(shown: &ShownDiff) -> Vec<&str> {
        shown.files().iter().map(|f| f.path.as_str()).collect()
    }

    /// The pane and the sidebar read in the SAME order, because it is one decision: a
    /// replace lays the pane out in the order the rows list, renumbers the rows to
    /// match, and derives each file's line range and test flag from the laid-out files.
    #[test]
    fn a_replace_lays_the_pane_out_in_the_sidebars_order() {
        let mut shown = ShownDiff::default();
        shown.replace(delta_ordered(), FileListLayout::Grouped);

        // Grouped: docs/, then the class and its test under one Maven header, root
        // files last.
        assert_eq!(
            paths(&shown),
            [
                "docs/guide.md",
                "src/main/java/a/Foo.java",
                "src/test/java/a/FooTest.java",
                "README.md",
            ]
        );
        // The k-th file row IS the k-th file.
        let idx: Vec<usize> = shown
            .rows()
            .iter()
            .filter_map(|r| match *r {
                FileListRow::File { idx, .. } => Some(idx),
                FileListRow::Header { .. } => None,
            })
            .collect();
        assert_eq!(idx, [0, 1, 2, 3]);
        // Each entry's start really is where its own rows now sit, and the line ranges
        // are those of the laid-out files.
        for f in shown.files().iter() {
            let start = f.diff_line_idx.expect("every fixture file has a body");
            assert_eq!(shown.lines().text(start), f.path);
        }
        assert_eq!(shown.line_starts(), diff::file_line_starts(shown.files()));
        assert_eq!(shown.is_test(), [false, false, true, false]);
        assert_eq!(shown.emphasis().rows(), shown.lines().len());
    }

    /// `take` hands back exactly what was shown — the rows as laid out, their colour
    /// and the flags — and leaves an empty pane with no layout describing it.
    #[test]
    fn take_hands_back_what_was_shown_colour_included() {
        let mut shown = ShownDiff::default();
        shown.replace(delta_ordered(), FileListLayout::Grouped);
        shown.set_spans(1, vec![(egui::Color32::RED, 0..3)]);
        let lines = Arc::clone(shown.lines());
        let files = Arc::clone(shown.files());

        let back = shown.take();
        assert!(
            Arc::ptr_eq(&back.lines, &lines),
            "the laid-out rows, not a copy"
        );
        assert!(Arc::ptr_eq(&back.files, &files));
        assert!(back.spans.is_set(1), "a revisit keeps its colour");
        assert_eq!(
            back.outcome(),
            crate::diff::BuildOutcome::Incomplete,
            "the fallback stays out of the cache"
        );
        assert_eq!(back.max_chars, 40);

        assert!(shown.lines().is_empty() && shown.files().is_empty());
        assert!(shown.rows().is_empty() && shown.line_starts().is_empty());
        assert_eq!(shown.is_test(), [] as [bool; 0]);
    }

    /// A re-lay answers whether rows MOVED — the identity re-lay is free and moves
    /// nothing — and rows that moved lose their emphasis, which named the old order.
    #[test]
    fn a_relay_reports_only_rows_that_moved() {
        let mut shown = ShownDiff::default();
        shown.replace(delta_ordered(), FileListLayout::Full);
        assert_eq!(
            paths(&shown)[0],
            "src/main/java/a/Foo.java",
            "flat: delta order"
        );
        assert!(!shown.relay(FileListLayout::Full), "the identity");
        assert!(!shown.relay(FileListLayout::Name), "another flat layout");

        shown.fill_emphasis(0..shown.lines().len());
        assert!(shown.emphasis().is_set(2), "control: the pair was aligned");
        assert!(shown.relay(FileListLayout::Grouped));
        assert_eq!(paths(&shown)[0], "docs/guide.md");
        assert_eq!(shown.line_starts(), diff::file_line_starts(shown.files()));
        assert!(
            (0..shown.lines().len()).all(|i| !shown.emphasis().is_set(i)),
            "emphasis named the old rows"
        );
        assert_eq!(shown.emphasis().rows(), shown.lines().len());
        assert!(!shown.relay(FileListLayout::Grouped), "now laid out");
    }

    /// The layout generation moves whenever the sidebar's rows are rebuilt — a replace,
    /// a re-lay (labels change between flat layouts without a row moving) and a take —
    /// so a cache of per-row galleys keyed on it can never outlive them.
    #[test]
    fn every_rebuild_of_the_rows_moves_the_layout_generation() {
        let mut shown = ShownDiff::default();
        let mut last = shown.layout_gen();
        let mut moved = |shown: &ShownDiff| {
            let now = shown.layout_gen();
            let fresh = now != last;
            last = now;
            fresh
        };
        shown.replace(delta_ordered(), FileListLayout::Full);
        assert!(moved(&shown));
        let _ = shown.relay(FileListLayout::Name);
        assert!(moved(&shown), "same order, new labels");
        let _ = shown.take();
        assert!(moved(&shown));
        assert!(!moved(&shown), "control: nothing rebuilt");
    }

    /// Spans: a batch row past the end is dropped (it was computed against a diff since
    /// replaced), and blanking forgets every row.
    #[test]
    fn spans_past_the_end_are_dropped_and_blanking_forgets_them_all() {
        let mut shown = ShownDiff::default();
        shown.replace(delta_ordered(), FileListLayout::Full);
        let n = shown.lines().len();
        shown.set_spans(0, Vec::new());
        shown.set_spans(n, Vec::new());
        assert!(shown.spans().is_set(0));
        assert!(!shown.spans().is_set(n));
        shown.blank_spans();
        assert!(!shown.spans().is_set(0));
        assert_eq!(shown.spans().rows(), n, "the room is kept");
    }

    #[test]
    fn build_file_rows_grouped_dir_with_subdir_emits_one_header() {
        // A directory with both direct files and a subdirectory must emit its
        // header exactly once with all its direct files under it — sorting by full
        // path alone would interleave the subdir between b.rs and d.rs and re-emit
        // the "a/" header.
        let files = [("a/b.rs", None), ("a/c/x.rs", None), ("a/d.rs", None)];
        let rows = build_file_rows(&files, FileListLayout::Grouped);
        let desc: Vec<String> = rows.iter().map(row_desc).collect();
        assert_eq!(
            desc,
            vec![
                "H:a/",
                "F:0:b.rs:true",
                "F:2:d.rs:true",
                "H:a/c/",
                "F:1:x.rs:true",
            ]
        );
    }

    #[test]
    fn build_file_rows_grouped_root_only_has_no_headers() {
        let files = [("b.txt", None), ("a.txt", None)];
        let rows = build_file_rows(&files, FileListLayout::Grouped);
        let desc: Vec<String> = rows.iter().map(row_desc).collect();
        // Sorted: a.txt (idx 1) then b.txt (idx 0); no headers.
        assert_eq!(desc, vec!["F:1:a.txt:false", "F:0:b.txt:false"]);
    }

    #[test]
    fn build_file_rows_grouped_multibyte_dir() {
        let files = [("α/β.rs", None), ("α/γ.rs", None)];
        let rows = build_file_rows(&files, FileListLayout::Grouped);
        assert!(matches!(&rows[0], FileListRow::Header { label, .. } if label == "α/"));
        assert_eq!(rows.len(), 3); // header + 2 files
    }

    #[test]
    fn build_file_rows_renames_use_git_brace() {
        // Moved into a subdirectory keeping its name — the case that used to render a
        // useless "Panel.html → Panel.html". Grouped under the COMMON directory with
        // the git `{ ⇒ admin}` brace.
        let files = [("ui/actions/admin/Panel.html", Some("ui/actions/Panel.html"))];
        assert_eq!(
            build_file_rows(&files, FileListLayout::Grouped)
                .iter()
                .map(row_desc)
                .collect::<Vec<_>>(),
            vec!["H:ui/actions/", "F:0:{ ⇒ admin}/Panel.html:true"]
        );
        // Full prepends the common prefix; Name shows the compact brace.
        assert_eq!(
            build_file_rows(&files, FileListLayout::Full)
                .iter()
                .map(row_desc)
                .collect::<Vec<_>>(),
            vec!["F:0:ui/actions/{ ⇒ admin}/Panel.html:false"]
        );
        assert_eq!(
            build_file_rows(&files, FileListLayout::Name)
                .iter()
                .map(row_desc)
                .collect::<Vec<_>>(),
            vec!["F:0:{ ⇒ admin}/Panel.html:false"]
        );
    }

    #[test]
    fn build_file_rows_renames_sibling_and_same_dir() {
        // A sibling-directory move and a same-directory rename, grouped under their
        // respective common directories (sorted: "d/" before "ui/").
        let files = [
            ("ui/baz/Bar.java", Some("ui/foo/Bar.java")), // 0: sibling move
            ("d/New.java", Some("d/Old.java")),           // 1: rename in place
        ];
        assert_eq!(
            build_file_rows(&files, FileListLayout::Grouped)
                .iter()
                .map(row_desc)
                .collect::<Vec<_>>(),
            vec![
                "H:d/",
                "F:1:{Old.java ⇒ New.java}:true",
                "H:ui/",
                "F:0:{foo ⇒ baz}/Bar.java:true",
            ]
        );
    }

    #[test]
    fn rename_brace_cases() {
        let s = |t: &str| t.to_string();
        // Moved into a subdirectory (empty old-mid).
        assert_eq!(rename_brace("a/x.c", "a/b/x.c"), (s("a/"), s("{ ⇒ b}/x.c")));
        // Moved up out of a subdirectory (empty new-mid).
        assert_eq!(rename_brace("a/b/x.c", "a/x.c"), (s("a/"), s("{b ⇒ }/x.c")));
        // Sibling-directory move.
        assert_eq!(
            rename_brace("p/foo/x.c", "p/baz/x.c"),
            (s("p/"), s("{foo ⇒ baz}/x.c"))
        );
        // Same-directory rename: filename parts aren't factored (suffix snaps to '/').
        assert_eq!(
            rename_brace("d/Old.java", "d/New.java"),
            (s("d/"), s("{Old.java ⇒ New.java}"))
        );
        // Deep shared prefix.
        assert_eq!(
            rename_brace("a/b/c/foo/F.java", "a/b/c/baz/F.java"),
            (s("a/b/c/"), s("{foo ⇒ baz}/F.java"))
        );
        // Nothing shared ⇒ no braces, empty prefix.
        assert_eq!(rename_brace("x.c", "y.c"), (String::new(), s("x.c ⇒ y.c")));
        // Multibyte directory segments.
        assert_eq!(
            rename_brace("α/foo/x", "α/bar/x"),
            (s("α/"), s("{foo ⇒ bar}/x"))
        );
    }

    /// Compact one row to a string for assertions.
    fn row_desc(r: &FileListRow) -> String {
        match r {
            FileListRow::Header { label, .. } => format!("H:{label}"),
            FileListRow::File {
                idx,
                label,
                indented,
                ..
            } => {
                format!("F:{idx}:{label}:{indented}")
            }
        }
    }
}
