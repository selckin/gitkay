//! The stats ledger: which commits the commit-list column has answered, and which it
//! still owes.
//!
//! Every write to the column's numbers comes through here, as an event — a dispatch, a
//! landed job, a diff the app holds, a settings or driver change, a config change,
//! a `.git` reload — and nothing outside holds the map. That is the point of the module:
//! each rule below was once a free function handed `GitkApp`'s fields, and the column
//! went blank for the session three separate times through a writer that reached the
//! map without the rule (an uncleared submitted list, a stale result, a harvest of the
//! outgoing diff). Owning the state makes those writes impossible rather than
//! remembered.
//!
//! Pure and in-process: no egui, no pool. What the ledger decides comes back as a value
//! — a `Submission` to hand the pool, an `Invalidated` that says the pool's queue must
//! be cleared — and the caller carries it out.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::config::CommitListSection;
use crate::diff::{
    self, CommitKind, CommitStats, DiffData, DiffSettings, StatsWant, is_real_commit,
};
use crate::diff_key::{DiffCacheKey, built_under};
use crate::history::CommitInfo;
use crate::prefetch::{PoolHandle, StatsResult};

/// What a diff was built under — the half of its key that decides its COUNTS.
#[derive(Clone, Copy)]
pub struct BuiltUnder {
    pub settings: DiffSettings,
    pub drivers: u64,
}

/// How the app holds a diff it tells the ledger about.
#[derive(Clone, Copy)]
pub enum Held {
    /// Installed on screen (`show_installed`), whichever copy ends up shown.
    Shown,
    /// Being cached: the outgoing diff a stash caches, or a warm landing.
    Cached,
}

/// The rows to hand the pool, as the ledger decided them. The caller turns each oid
/// into a job and stamps every one with `epoch`.
#[derive(Debug, PartialEq, Eq)]
pub struct Submission {
    pub oids: Vec<git2::Oid>,
    pub want: StatsWant,
    pub epoch: u64,
}

/// The ledger was just cleared, so every stats job the pool still has queued answers a
/// question that has changed. A row already handed to a worker is not in any queue; its
/// result is dropped by the epoch instead.
#[must_use = "the pool's queued stats jobs answer a question that changed: clear them"]
#[derive(Debug)]
pub struct Invalidated(());

impl Invalidated {
    /// Drop what the pool still has queued, if there is a pool yet.
    pub fn clear_queue(self, pool: Option<&PoolHandle>) {
        let Self(()) = self;
        if let Some(pool) = pool {
            pool.clear_stats();
        }
    }
}

/// The settings that can change a diffstat COUNT — deliberately not the whole
/// `DiffSettings` comparison the config reload uses elsewhere.
type CountSettings = (bool, bool, bool, bool, bool);

pub struct StatsLedger {
    /// Per-commit counts. `Some(None)` means "computed and failed" — distinct from a
    /// missing key ("not asked yet"), which is what stops a broken object being
    /// re-queued every frame.
    ///
    /// Keyed by oid alone and surviving every history rebuild, correctly: a real
    /// commit's diff cannot change. The pathspec a stats job diffs against (`paths` —
    /// under `--follow`, `CommitInfo::follow_path`, recomputed on every rebuild) is an
    /// input to the cached value but is part of neither this key nor `stats_relevant`;
    /// a future scope-mutating feature must classify that deliberately rather than
    /// inherit this guarantee.
    answers: HashMap<git2::Oid, Option<CommitStats>>,
    /// The target list the pool was last handed, so a per-frame dispatch can compare
    /// before it rebuilds. Cleared by an invalidation, or the comparison would find an
    /// unchanged list and never re-queue.
    submitted: Vec<git2::Oid>,
    /// The stamp a job submitted now carries. Monotone; moved by anything that makes
    /// a job already handed out answer a question that has since changed. Its ONLY job
    /// is stopping such a result from writing stale numbers into the ledger. Don't
    /// remove it on the grounds that the queue is replaced: a row already handed to a
    /// worker is not in any queue to clear.
    epoch: u64,
    /// A result stamped below this is stale for EVERY row: an invalidation's floor.
    stale_before: u64,
    /// A result for any virtual row stamped below this is stale: a `.git` reload's
    /// floor, since the reload moved every virtual row's content at once.
    virtual_stale_before: u64,
    /// A result for this row stamped below its entry is stale: a virtual row whose
    /// content moved. Per row, so a worktree edit supersedes only the edited row's job
    /// and not every real commit's in flight beside it.
    row_stale_before: HashMap<git2::Oid, u64>,
    /// The content hash each virtual row's diff was last installed with — two entries
    /// at most. It is the only signal a worktree-only edit gives the app (nothing under
    /// `.git` changes, so the watcher stays quiet), and `pane_installed` turns a change
    /// in it into an eviction.
    virtual_content: HashMap<git2::Oid, u64>,
    /// The count-relevant half of the settings the column counts under now.
    counted_under: CountSettings,
    /// The repo's textconv drivers fingerprint — the app's one copy, shared, never
    /// mirrored (see `GitkApp::diff_drivers`).
    drivers: Arc<AtomicU64>,
    /// What the column asks for; `None` when it is switched off.
    want: Option<StatsWant>,
}

impl StatsLedger {
    pub fn new(cfg: CommitListSection, settings: DiffSettings, drivers: Arc<AtomicU64>) -> Self {
        Self {
            answers: HashMap::new(),
            submitted: Vec::new(),
            epoch: 0,
            stale_before: 0,
            virtual_stale_before: 0,
            row_stale_before: HashMap::new(),
            virtual_content: HashMap::new(),
            counted_under: stats_relevant(settings),
            drivers,
            want: want_of(cfg),
        }
    }

    /// The row's counts, if the column has any to draw. A failure and "not asked yet"
    /// both draw as a blank cell.
    pub fn cell(&self, oid: git2::Oid) -> Option<CommitStats> {
        self.answers.get(&oid).copied().flatten()
    }

    /// The rows to submit this frame, or `None` when there is nothing new to say —
    /// the column is off, or the pool already holds exactly this list.
    ///
    /// **Two-phase**: the `visible` rows first, and the `band` only once every visible
    /// row is answered, so the column fills where the user is looking before it warms
    /// where they might scroll.
    ///
    /// **The comparison against the last submission is the gate**, and on a MOVING view
    /// it lets a new list through every frame the visible row set changes. That is
    /// deliberate, not an oversight: the list changed because rows the user is now
    /// looking at have no numbers yet, which is precisely when the pool should be
    /// re-aimed; `submit_stats` replaces the tier, so the newly visible rows go to the
    /// front instead of queueing behind the ones being scrolled away from. The cost is
    /// ~18 hash lookups and as many empty-`Vec` clones, and the alternative — a
    /// `view_moved_enough`-style hysteresis, as the diff prefetch has — buys that back by
    /// delaying the numbers where the reader is, which is the one place this column is
    /// supposed to be prompt.
    ///
    /// A cheaper *precondition* in front of the comparison is the thing not to reach for.
    /// It has to know every way the target list can change — the view, the commit list,
    /// the map, the config — and missing one strands the column blank for the session
    /// with nothing logged. That failure has been shipped twice already by two different
    /// routes (an in-flight set as a batch gate, and a submitted list left uncleared
    /// across an invalidation), which is why the comparison against a freshly built list
    /// is the gate: it cannot be stale, because it is recomputed from the state it gates
    /// on.
    ///
    /// `pane_loading` is the row whose diff the pane is loading. A virtual one gets its
    /// numbers from that diff (`pane_installed`), so a stats job for it would be a second
    /// full worktree diff built to say the same thing.
    pub fn dispatch(
        &mut self,
        commits: &[CommitInfo],
        visible: Range<usize>,
        band: Range<usize>,
        pane_loading: Option<git2::Oid>,
    ) -> Option<Submission> {
        let want = self.want?;
        let supplied_by_pane = pane_loading.filter(|oid| CommitKind::of(*oid).is_virtual());
        let on_screen = self.targets(commits, visible, want, supplied_by_pane);
        let targets = if on_screen.is_empty() {
            self.targets(commits, band, want, supplied_by_pane)
        } else {
            on_screen
        };
        if targets == self.submitted {
            return None; // nothing has changed since the pool was last handed this list
        }
        self.submitted.clone_from(&targets);
        Some(Submission {
            oids: targets,
            want,
            epoch: self.epoch,
        })
    }

    /// Which rows in `view` are still **owed**, for the `want` the column asks for.
    ///
    /// Answers for whatever range it is handed, clamped to the list.
    ///
    /// No in-flight parameter: a row being computed is not yet answered, so it reads as
    /// owed and is re-offered. The coordinator drops it, in `SubmitStats` — not in
    /// `next_pool_job`, whose `busy_stats` check suppresses a queued copy only while the
    /// row is still busy and so lets it run the moment the oid is released.
    ///
    /// Deduped by oid (first appearance wins, order otherwise preserved) — a `--reflog`
    /// view routinely shows the same oid at several visible indices (reset-and-back,
    /// amends; see `CommitList`'s reselection). Duplicates would otherwise put N jobs for one commit
    /// in the queue, where the claim makes all but one a wasted dequeue, and the returned
    /// list is also what `dispatch` compares against the last submission — a list that
    /// varies with row *positions* rather than with content would resubmit on every
    /// scroll.
    fn targets(
        &self,
        commits: &[CommitInfo],
        view: Range<usize>,
        want: StatsWant,
        supplied_by_pane: Option<git2::Oid>,
    ) -> Vec<git2::Oid> {
        let mut seen = HashSet::new();
        commits
            .get(view.start.min(commits.len())..view.end.min(commits.len()))
            .unwrap_or_default()
            .iter()
            .map(|c| c.oid)
            .filter(|oid| {
                !stats_satisfy(self.answers.get(oid), want) && Some(*oid) != supplied_by_pane
            })
            .filter(|oid| seen.insert(*oid))
            .collect()
    }

    /// Install the stats results that landed this frame.
    ///
    /// A result stamped before the last invalidation, or before its own row's content
    /// last moved, is dropped — and clears the submitted list, so the next dispatch offers its row again: while that job ran,
    /// the coordinator refused the row's fresh job as busy (`busy_stats` is per oid),
    /// and with the target list unchanged nothing else would re-offer it until the view
    /// moved.
    ///
    /// A result that answers less than is now asked (a `FilesOnly` job outran a switch
    /// to `line_count`) leaves its row owed, and its fresh job was refused while the old
    /// one held the oid — so it clears the submitted list too. Judged on the ANSWER, not
    /// the entry: a failure leaves an older `FilesOnly` entry standing, and re-opening on
    /// that would rebuild a failing diff every frame.
    pub fn landed(&mut self, results: impl IntoIterator<Item = StatsResult>) {
        // Off, `line_count` is off too, so this is what the column asked last.
        let want = self.want.unwrap_or(StatsWant::FilesOnly);
        for StatsResult { epoch, oid, stats } in results {
            if self.is_stale(oid, epoch) {
                self.submitted.clear();
                continue;
            }
            let short = stats.is_some_and(|s| !stats_satisfy(Some(&Some(s)), want));
            self.install(oid, stats);
            if short {
                self.submitted.clear();
            }
        }
    }

    /// A diff exists and the app holds it. Real commit: harvest its counts when built
    /// under what the column counts under. Virtual row, `Shown`: record its content hash
    /// (evicting on a move) and install its counts. Virtual row, `Cached`: nothing.
    ///
    /// The one event for every place the app holds a diff — `show_installed`, for the
    /// one arriving on screen, and `cache_diff`, for the one being replaced or a warm
    /// landing — so none of them has to know which half of the domain each rule below
    /// covers (`diff_built` the real commits, `pane_installed` the virtual rows). It
    /// reads off the key what the diff was built under, and sums the diff only when the
    /// sum would be kept.
    ///
    /// Deliberately does NOT refuse an `Incomplete` diff, and both callers rely on
    /// telling the ledger before their own refusal: `run_stats_job` sends a driven row's
    /// file count and stops on the promise that the row's own diff supplies the line
    /// counts, and a driven row is exactly the one whose driver can fail. Sound because
    /// the pane shows the same fallback these numbers are summed from, so the column
    /// agrees with the sidebar either way. (`warm_row`'s two drop sites are a different
    /// mechanism — a channel, not this map — and deliberately send different values.)
    ///
    /// `Shown` is always the copy kept on screen — on an identical-key install the one
    /// already there, not the arrival — so the column sums what the sidebar shows.
    /// Holding the same diff again changes nothing.
    pub fn diff_held(&mut self, key: &DiffCacheKey, data: &DiffData, held: Held) {
        let built_under = built_under(key);
        let counts = || diff::built_stats(data);
        match (CommitKind::of(key.oid).is_virtual(), held) {
            (false, Held::Shown | Held::Cached) => self.diff_built(key.oid, built_under, counts),
            (true, Held::Shown) => self.pane_installed(key.oid, key.content, built_under, counts),
            (true, Held::Cached) => {}
        }
    }

    /// A diff was built — the pane's, a warm's, or the outgoing one being cached — and
    /// these are its counts. Taking the column's numbers off it is what stops the same
    /// blobs being read twice, once for the column and once for the pane.
    ///
    /// Taken only when two conditions hold, and the second is the load-bearing one.
    /// **Real commits only**: the virtual rows are content-keyed, and their numbers are
    /// taken where their content is recorded (`pane_installed`), never off a diff that
    /// may predate an edit — this runs for the diff being REPLACED too. **And only a
    /// diff built under settings and drivers whose COUNTS match the current ones**: the
    /// outgoing diff a toolbar toggle or a driver edit caches was built under what was
    /// just changed away from, and without the check the just-cleared ledger would be
    /// repopulated with the pre-change numbers, read as answered, and never re-asked.
    /// Because the check is against what the ledger was last told, the order does not
    /// matter: told before the harvest, the ledger refuses it; told after, it clears it.
    ///
    /// `counts` is asked only once both hold: summing a diff's files is O(files).
    fn diff_built(
        &mut self,
        oid: git2::Oid,
        built_under: BuiltUnder,
        counts: impl FnOnce() -> Option<CommitStats>,
    ) {
        if is_real_commit(oid)
            && self.counts_match(built_under)
            && let Some(counts) = counts()
        {
            self.install(oid, Some(counts));
        }
    }

    /// The pane installed a diff for `oid`, whose content hashed to `content_hash`.
    /// For a virtual row this records that content, drops the row's answer whenever the
    /// content moved, and installs `counts` as its new answer — when the diff was built
    /// under what the column counts under. One step, so the numbers can only ever be the
    /// recorded content's: that is what spares the uncommitted row a stats job of its
    /// own. It runs for an unchanged hash too, so a reload that found the same content
    /// still answers the row. A real commit's diff is immutable and changes nothing here.
    ///
    /// The ledger is keyed by oid alone, which is right for a real commit and wrong for
    /// the two virtual rows: they keep one sentinel oid forever. A `.git` reload evicts
    /// them, but a worktree-only edit never touches `.git`, so that reload never fires
    /// and the column would keep pre-edit numbers while the pane — content-keyed, so it
    /// recomputes every time — shows the edit. The hash is the one signal the app gets
    /// that the working tree moved.
    ///
    /// Any move counts, including one that arrives alongside a settings change.
    /// Guarding on unchanged settings looks tempting — the same working tree laid out
    /// with more context hashes differently, and evicting for that alone is pure waste —
    /// but the two are indistinguishable from here, and one interleaving makes the guard
    /// unsafe: edit the file in an editor, then click the toolbar's context `+`. That
    /// click is what triggers the re-diff, so the install carries a new hash AND new
    /// settings at once; a guard would absorb it while still recording the post-edit
    /// hash, and no later install could ever detect that edit. An ambiguous hash change
    /// has to resolve toward recomputing. The price is that the two virtual rows blank
    /// briefly on a context change (two diffs, and only while they're on screen) where
    /// the real commits don't.
    ///
    /// An eviction also supersedes the row's job in flight, if there is one: it was
    /// handed out for the content that just went, so its answer is raised a floor it
    /// lands under (`row_stale_before`) — landing, it would put the pre-edit numbers
    /// back, read as answered and never re-asked. And it re-opens the dispatch gate,
    /// since the pool may last have been handed exactly this row: an edit seen in the
    /// frame its job landed leaves the target list unchanged, and the row owed for good.
    ///
    /// `counts` is asked only when it would be installed, as in `diff_built`.
    fn pane_installed(
        &mut self,
        oid: git2::Oid,
        content_hash: u64,
        built_under: BuiltUnder,
        counts: impl FnOnce() -> Option<CommitStats>,
    ) {
        if !CommitKind::of(oid).is_virtual() {
            return;
        }
        if self
            .virtual_content
            .insert(oid, content_hash)
            .is_some_and(|prev| prev != content_hash)
        {
            self.answers.remove(&oid);
            self.epoch += 1;
            self.row_stale_before.insert(oid, self.epoch);
            self.submitted.clear();
        }
        if self.counts_match(built_under)
            && let Some(counts) = counts()
        {
            self.install(oid, Some(counts));
        }
    }

    /// The diff settings are now `settings`. Clears the ledger iff a setting the counts
    /// depend on moved (`stats_relevant`) — the toolbar's `+`/`-` change `context` on
    /// nearly every click, and blanking the column for that would recompute a screenful
    /// of diffs for numbers that cannot have moved.
    pub fn settings_changed(&mut self, settings: DiffSettings) -> Option<Invalidated> {
        let now = stats_relevant(settings);
        (now != self.counted_under).then(|| {
            self.counted_under = now;
            self.invalidate()
        })
    }

    /// The repo's textconv drivers changed (the shared fingerprint has already moved).
    /// A driven row's counts are its converted lines, and nothing in `CommitStats`
    /// records which driver produced them — every row the band reached under a broken
    /// command sits here as `+0 -0`, answered, never re-asked — so the whole ledger goes.
    pub fn drivers_changed(&mut self) -> Invalidated {
        self.invalidate()
    }

    /// The `[commit_list]` config is now `cfg`. Switching the column off clears the
    /// ledger: nothing will read it again, so there is no reason to hold the memory,
    /// and a later re-enable should recompute against whatever the settings are then.
    ///
    /// Switching `line_count` ON clears nothing: a `FilesOnly` answer does not satisfy a
    /// `FilesAndLines` want, so those rows are owed again and re-queue themselves while
    /// their file counts stay on screen.
    pub fn configure(&mut self, cfg: CommitListSection) -> Option<Invalidated> {
        self.want = want_of(cfg);
        self.want.is_none().then(|| self.invalidate())
    }

    /// Something under `.git` changed. The virtual rows' content moved with it, and
    /// every real commit's answer stays valid, so exactly those are dropped — and, as
    /// an edit does (`pane_installed`), their jobs in flight are superseded, and the
    /// dispatch gate re-opens for the rows this drops.
    ///
    /// Failed rows are retried too: a `.git` write is precisely when a previously
    /// unreadable object may have become readable again — an NFS blip, a `git worktree`
    /// shuffle, a path briefly moved. This cannot loop: a genuinely broken object simply
    /// re-fails once per reload, same as any other miss.
    pub fn git_reloaded(&mut self) {
        self.answers
            .retain(|oid, answer| !CommitKind::of(*oid).is_virtual() && answer.is_some());
        self.epoch += 1;
        self.virtual_stale_before = self.epoch;
        self.submitted.clear();
    }

    /// Drop every answer, release the submitted list and supersede every job in flight.
    fn invalidate(&mut self) -> Invalidated {
        self.answers.clear();
        self.submitted.clear();
        self.epoch += 1;
        self.stale_before = self.epoch;
        Invalidated(())
    }

    /// Does a result for `oid`, stamped `epoch`, answer a question that has since
    /// changed?
    fn is_stale(&self, oid: git2::Oid, epoch: u64) -> bool {
        epoch < self.stale_before
            || (CommitKind::of(oid).is_virtual() && epoch < self.virtual_stale_before)
            || self
                .row_stale_before
                .get(&oid)
                .is_some_and(|&floor| epoch < floor)
    }

    /// Was a diff built under `built_under` counted the way the column counts now?
    fn counts_match(&self, built_under: BuiltUnder) -> bool {
        built_under.drivers == self.drivers.load(Ordering::Relaxed)
            && stats_relevant(built_under.settings) == self.counted_under
    }

    /// Record one answer. A failure never clobbers a success, and a fresh answer never
    /// replaces a more informative one (`LineStats::rank`).
    ///
    /// The second rule is not defensive: the costly/driven deferral in `run_stats_job`
    /// sends a `FilesOnly` count — i.e. `LineStats::NotAsked` — and its whole premise is
    /// that the row's own diff supplies the numbers instead, so it can land AFTER
    /// `diff_built` has taken them. Downgrading is terminal: the deferral puts the oid
    /// in the coordinator's `measured`, so `SubmitStats` filters that row out of every
    /// later submission, while `targets` reads `NotAsked` under a `FilesAndLines` want
    /// as still owed and re-lists it every frame — a cell blank for the session, and a
    /// band never warmed while the row is on screen. Nor may a `Withheld` overwrite real
    /// counts: `run_stats_job` withholds a driven virtual row's `+`/`-`, and the pane's
    /// own install of that row supplies them — a job already running when the pane's
    /// diff landed would otherwise blank what the sidebar beside it shows.
    ///
    /// The failure guard is kept as defence rather than deleted as unreachable: the
    /// ordering that makes it matter (a failure landing after a success for the same
    /// row) is a property of how jobs are queued and claimed, and the cost of being
    /// wrong is a number silently replaced by a blank.
    fn install(&mut self, oid: git2::Oid, stats: Option<CommitStats>) {
        match stats {
            Some(fresh) => {
                let downgrade = self.answers.get(&oid).is_some_and(|had| {
                    had.is_some_and(|had| fresh.lines.rank() < had.lines.rank())
                });
                if !downgrade {
                    self.answers.insert(oid, Some(fresh));
                }
            }
            None => {
                self.answers.entry(oid).or_insert(None);
            }
        }
    }

    /// The epoch a job submitted now would carry.
    #[cfg(test)]
    pub const fn stamp(&self) -> u64 {
        self.epoch
    }
}

/// What the column asks for under `cfg`, `None` when it is switched off.
const fn want_of(cfg: CommitListSection) -> Option<StatsWant> {
    if !cfg.any() {
        None
    } else if cfg.line_count {
        Some(StatsWant::FilesAndLines)
    } else {
        Some(StatsWant::FilesOnly)
    }
}

/// The settings that can change a diffstat COUNT.
///
/// `context` changes how much surrounding text a patch carries, never how many
/// lines changed, and `show_stats` is presentation-only. Clearing the ledger on
/// either would blank the entire column and recompute a screenful of diffs
/// every time the toolbar's `+`/`-` buttons are clicked — visible flicker
/// bought with real work. A field added to `DiffSettings` later gets classified
/// here, in one place.
///
/// `textconv` IS in: the `+`/`-` on a driven row are counted off the CONVERTED
/// lines, so turning it off changes them.
///
/// Destructured rather than field-picked, which is load-bearing rather than
/// stylistic — the same discipline as `diff_store::entry_key` and
/// `diff_menu_salt`. Naming the fields it wants compiles unchanged when another is
/// added, so a count-affecting setting would silently stay out: `settings_changed`
/// would never clear and `diff_built` would wave the pre-toggle numbers through,
/// leaving the column permanently disagreeing with the sidebar beside it.
const fn stats_relevant(s: DiffSettings) -> CountSettings {
    let DiffSettings {
        ignore_ws,
        ignore_blank_lines,
        detect_renames,
        detect_copies,
        textconv,
        context: _,
        show_stats: _,
        // Out: a hidden deletion's lines are still counted, so the column's numbers
        // do not move with it.
        hide_deleted: _,
    } = s;
    (
        ignore_ws,
        ignore_blank_lines,
        detect_renames,
        detect_copies,
        textconv,
    )
}

/// Whether a row's recorded answer satisfies what the column asks for — the one rule
/// both `targets` (which rows are owed) and `landed` (did a landed answer leave its row
/// owed) apply, so the two cannot disagree.
fn stats_satisfy(entry: Option<&Option<CommitStats>>, want: StatsWant) -> bool {
    match entry {
        // Never computed — it needs computing.
        None => false,
        // Recorded as failed: re-queueing it every frame is exactly what that
        // record exists to prevent. `git_reloaded` is what retries it.
        Some(None) => true,
        // Computed: enough only if it holds what is being asked for.
        Some(Some(s)) => want == StatsWant::FilesOnly || s.lines.answered(),
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::diff::{
        DiffLine, DiffSource, FileEntry, LineKind, LineStats, oid_staged, oid_uncommitted,
    };
    use crate::prefetch::warm_band;
    use crate::test_repo::file_entry;
    use crate::tests::{ci, ds, oid};

    pub fn cfg(file_count: bool, line_count: bool) -> CommitListSection {
        CommitListSection {
            file_count,
            line_count,
            ..Default::default()
        }
    }

    /// A ledger asking for files and lines, under `ds()` and driver fingerprint 0.
    fn ledger() -> StatsLedger {
        StatsLedger::new(cfg(true, true), ds(), Arc::default())
    }

    fn commits(oids: impl IntoIterator<Item = git2::Oid>) -> Vec<CommitInfo> {
        oids.into_iter()
            .map(|o| ci(DiffSource::Commit(o)))
            .collect()
    }

    const fn counted(files: usize, add: usize, del: usize) -> CommitStats {
        CommitStats {
            files,
            lines: LineStats::Counted(add, del),
        }
    }

    const fn files_only(files: usize) -> CommitStats {
        CommitStats {
            files,
            lines: LineStats::NotAsked,
        }
    }

    const fn under(settings: DiffSettings, drivers: u64) -> BuiltUnder {
        BuiltUnder { settings, drivers }
    }

    /// One result, stamped as a job submitted now would be.
    fn land(ledger: &mut StatsLedger, oid: git2::Oid, stats: Option<CommitStats>) {
        let epoch = ledger.stamp();
        ledger.landed([StatsResult { epoch, oid, stats }]);
    }

    /// What a dispatch over `view` (with no band) submits; empty for "nothing new".
    fn offered(
        ledger: &mut StatsLedger,
        list: &[CommitInfo],
        view: Range<usize>,
    ) -> Vec<git2::Oid> {
        ledger
            .dispatch(list, view, 0..0, None)
            .map(|s| s.oids)
            .unwrap_or_default()
    }

    /// Carry out an invalidation as the app would, reporting whether there was one.
    fn cleared(invalidated: Option<Invalidated>) -> bool {
        invalidated.map(|i| i.clear_queue(None)).is_some()
    }

    /// Only what can change a COUNT clears the ledger. `context` cannot — clearing on it
    /// would blank the whole column and recompute a screenful of diffs every time the
    /// toolbar's +/- buttons are clicked.
    #[test]
    fn a_settings_change_clears_the_ledger_only_when_a_count_can_move() {
        let base = ds();
        for (what, moved) in [
            (
                "context",
                DiffSettings {
                    context: 12,
                    ..base
                },
            ),
            (
                "show_stats",
                DiffSettings {
                    show_stats: !base.show_stats,
                    ..base
                },
            ),
            (
                "hide_deleted",
                DiffSettings {
                    hide_deleted: !base.hide_deleted,
                    ..base
                },
            ),
        ] {
            let mut l = ledger();
            land(&mut l, oid(1), Some(counted(1, 1, 0)));
            assert!(
                !cleared(l.settings_changed(moved)),
                "{what} changes no count"
            );
            assert!(
                l.cell(oid(1)).is_some(),
                "{what}: the answer stays on screen"
            );
        }
        for (what, moved) in [
            (
                "ignore_ws",
                DiffSettings {
                    ignore_ws: !base.ignore_ws,
                    ..base
                },
            ),
            (
                "ignore_blank_lines",
                DiffSettings {
                    ignore_blank_lines: !base.ignore_blank_lines,
                    ..base
                },
            ),
            (
                "detect_renames",
                DiffSettings {
                    detect_renames: !base.detect_renames,
                    ..base
                },
            ),
            (
                "detect_copies",
                DiffSettings {
                    detect_copies: !base.detect_copies,
                    ..base
                },
            ),
            // A driven row's counts are its CONVERTED lines, so this changes them.
            (
                "textconv",
                DiffSettings {
                    textconv: !base.textconv,
                    ..base
                },
            ),
        ] {
            let mut l = ledger();
            land(&mut l, oid(1), Some(counted(1, 1, 0)));
            assert!(cleared(l.settings_changed(moved)), "{what} moves counts");
            assert_eq!(l.cell(oid(1)), None, "{what}: the old answer is gone");
            assert!(
                !cleared(l.settings_changed(moved)),
                "{what}: told twice, cleared once"
            );
        }
    }

    /// A failed commit is recorded and must NOT be asked again: the dispatcher would
    /// re-queue it every frame, busy-looping against a broken object.
    #[test]
    fn answered_and_failed_rows_are_not_offered() {
        let list = commits([oid(1), oid(2), oid(3), oid(4)]);
        for want in [cfg(true, true), cfg(true, false)] {
            let mut l = StatsLedger::new(want, ds(), Arc::default());
            land(&mut l, oid(2), Some(counted(1, 1, 0)));
            land(&mut l, oid(3), None); // tried, failed
            assert_eq!(offered(&mut l, &list, 0..4), vec![oid(1), oid(4)]);
        }
    }

    /// A `FilesOnly` answer is "not asked for", not "nothing changed". It answers a
    /// `FilesOnly` want and must NOT answer a `FilesAndLines` one, or turning
    /// `line_count` on would leave every such row with a permanently blank `+`/`-` —
    /// and it must stay on screen meanwhile rather than be blanked.
    #[test]
    fn a_files_only_answer_is_owed_again_when_lines_are_wanted() {
        let list = commits([oid(1), oid(2)]);
        let mut l = StatsLedger::new(cfg(true, false), ds(), Arc::default());
        land(&mut l, oid(1), Some(files_only(3)));
        land(&mut l, oid(2), Some(counted(3, 7, 2)));
        assert_eq!(offered(&mut l, &list, 0..2), [] as [git2::Oid; 0]);

        assert!(!cleared(l.configure(cfg(true, true))), "nothing is cleared");
        assert_eq!(
            offered(&mut l, &list, 0..2),
            vec![oid(1)],
            "the FilesOnly answer has no lines to show, so it is owed again"
        );
        assert_eq!(
            l.cell(oid(1)),
            Some(files_only(3)),
            "its file count stays up"
        );
    }

    /// A virtual row whose own diff the pane is loading is not offered: the install
    /// hands the column its numbers, and a stats job would build a second full worktree
    /// diff to say the same thing. A real commit the pane is loading is still offered.
    #[test]
    fn a_virtual_row_the_pane_is_loading_is_left_to_the_pane() {
        let list = vec![ci(DiffSource::Uncommitted), ci(DiffSource::Commit(oid(1)))];
        let dispatch = |loading| {
            ledger()
                .dispatch(&list, 0..2, 0..0, loading)
                .map(|s| s.oids)
                .unwrap_or_default()
        };
        assert_eq!(dispatch(Some(oid_uncommitted())), vec![oid(1)]);
        assert_eq!(dispatch(None), vec![oid_uncommitted(), oid(1)]);
        assert_eq!(dispatch(Some(oid(1))), vec![oid_uncommitted(), oid(1)]);
    }

    /// Only the rows in the range are offered, and a range running past the end of a
    /// short list clamps rather than panicking.
    #[test]
    fn the_offer_is_limited_to_its_range_and_clamped() {
        let list = commits([oid(1), oid(2), oid(3), oid(4)]);
        assert_eq!(offered(&mut ledger(), &list, 1..3), vec![oid(2), oid(3)]);
        assert_eq!(offered(&mut ledger(), &list, 3..99), vec![oid(4)]);
    }

    /// While any visible row is owed the offer is visible-only, and the band is asked
    /// for only once they are all answered — the column fills where the user is looking
    /// before it warms where they might scroll.
    #[test]
    fn visible_rows_are_offered_before_the_band() {
        let list = commits((0..40).map(oid));
        let view = 20..25;
        let mut l = ledger();
        let first = l
            .dispatch(&list, view.clone(), warm_band(&view), None)
            .unwrap();
        assert_eq!(first.oids, (20..25).map(oid).collect::<Vec<_>>());

        for n in 20..25 {
            land(&mut l, oid(n), Some(counted(1, 1, 1)));
        }
        let band = l
            .dispatch(&list, view.clone(), warm_band(&view), None)
            .unwrap()
            .oids;
        assert_eq!(band.len(), 10, "the band is 15 rows less the 5 answered");
        assert!(band.contains(&oid(15)), "one window above");
        assert!(band.contains(&oid(29)), "one window below");
    }

    /// A `--reflog` view shows the same oid at several visible indices (reset-and-back,
    /// amends). One offer per distinct oid, in first-appearance order: duplicates would
    /// queue N jobs for one commit, and a list varying with row positions rather than
    /// content would resubmit on every scroll.
    #[test]
    fn reflog_repeated_oids_are_offered_once() {
        let list = commits([oid(1), oid(2), oid(1), oid(3), oid(1)]);
        assert_eq!(
            offered(&mut ledger(), &list, 0..5),
            vec![oid(1), oid(2), oid(3)]
        );
    }

    /// A dispatch submits only when its list differs from the last one, so an
    /// invalidation must forget the last one too: otherwise the next dispatch finds an
    /// unchanged list against a freshly cleared ledger and never re-queues — the column
    /// silently stuck. And the jobs it supersedes must not write into the cleared ledger.
    #[test]
    fn invalidating_mid_flight_lets_the_dispatcher_requeue() {
        let list = commits([oid(1), oid(2), oid(3)]);
        let mut l = ledger();
        let before = l.dispatch(&list, 0..3, 0..0, None).unwrap();

        l.drivers_changed().clear_queue(None);
        // Before anything lands: the invalidation alone must re-open the gate.
        let again = l
            .dispatch(&list, 0..3, 0..0, None)
            .expect("the rows are re-queued");
        assert_eq!(again.oids, before.oids);
        assert_ne!(again.epoch, before.epoch, "under the new epoch");

        l.landed(before.oids.iter().map(|&o| StatsResult {
            epoch: before.epoch,
            oid: o,
            stats: Some(counted(1, 1, 1)),
        }));
        assert!(
            before.oids.iter().all(|&o| l.cell(o).is_none()),
            "stale results must not land in the freshly cleared ledger"
        );
    }

    /// A failure landing for a row that already holds counts must not clobber them.
    /// Defence rather than a path the current queueing reaches; the cost of being wrong
    /// is a number silently replaced by a blank.
    #[test]
    fn a_failure_does_not_clobber_an_already_answered_row() {
        let mut l = ledger();
        land(&mut l, oid(1), Some(counted(2, 3, 1)));
        land(&mut l, oid(1), None);
        assert_eq!(l.cell(oid(1)), Some(counted(2, 3, 1)));
    }

    /// Each "a diff exists" event sums the diff only when it would keep the sum: the
    /// other kind of row, or a diff built under other settings, never asks.
    #[test]
    fn a_diff_the_ledger_would_not_count_is_never_summed() {
        let mut l = ledger();
        let row = oid_uncommitted();
        let other = DiffSettings {
            ignore_ws: true,
            ..ds()
        };
        l.diff_built(row, under(ds(), 0), || unreachable!("a virtual row"));
        l.diff_built(oid(1), under(other, 0), || unreachable!("other settings"));
        l.pane_installed(oid(1), 0, under(ds(), 0), || unreachable!("a real commit"));
        l.pane_installed(row, 1, under(other, 0), || unreachable!("other settings"));
    }

    /// A `FilesOnly` answer landing on a row whose numbers are already in must not take
    /// them back out — and this one IS reachable. `run_stats_job`'s costly/driven branch
    /// sends the file count on the premise that the row's own diff supplies the line
    /// counts, and that diff can land first. The downgrade is terminal: the coordinator
    /// never offers that row again, while the ledger reads it as owed forever.
    #[test]
    fn a_files_only_answer_does_not_take_back_line_counts_already_harvested() {
        let mut l = ledger();
        l.diff_built(oid(1), under(ds(), 0), || Some(counted(2, 3, 1)));
        land(&mut l, oid(1), Some(files_only(2)));
        assert_eq!(
            l.cell(oid(1)),
            Some(counted(2, 3, 1)),
            "the deferral's file count must not replace numbers the diff already gave"
        );

        // `Withheld` is an ANSWER — the job saying it has none to give — so it installs
        // where there are no counts, and a later `Counted` replaces it. But it never
        // takes counts back.
        let withheld = CommitStats {
            files: 2,
            lines: LineStats::Withheld,
        };
        land(&mut l, oid(1), Some(withheld));
        assert_eq!(
            l.cell(oid(1)),
            Some(counted(2, 3, 1)),
            "withheld never replaces counts"
        );
        let mut asked = ledger();
        land(&mut asked, oid(1), Some(withheld));
        assert_eq!(asked.cell(oid(1)), Some(withheld));
        land(&mut asked, oid(1), Some(counted(2, 3, 1)));
        assert_eq!(asked.cell(oid(1)), Some(counted(2, 3, 1)));

        // And a row that has said nothing yet takes the file count, which is the whole
        // point of sending it early.
        let mut fresh = ledger();
        land(&mut fresh, oid(2), Some(files_only(7)));
        assert_eq!(fresh.cell(oid(2)), Some(files_only(7)));
    }

    /// A built diff speaks for its row only when it was counted the way the column
    /// counts now. The outgoing diff of a toolbar toggle or a driver edit was not, and
    /// letting it in repopulates the cleared ledger with numbers nothing re-asks.
    #[test]
    fn a_diff_built_under_other_count_settings_may_not_feed_the_column() {
        let now = ds();
        let drivers = Arc::new(AtomicU64::new(7));
        let harvests = |built: BuiltUnder, row: git2::Oid| {
            let mut l = StatsLedger::new(cfg(true, true), now, Arc::clone(&drivers));
            l.diff_built(row, built, || Some(counted(1, 1, 0)));
            l.cell(row).is_some()
        };
        assert!(harvests(under(now, 7), oid(1)), "the ordinary path");
        assert!(
            harvests(
                under(
                    DiffSettings {
                        hide_deleted: !now.hide_deleted,
                        ..now
                    },
                    7
                ),
                oid(1)
            ),
            "hide_deleted moves no count"
        );
        assert!(
            harvests(under(DiffSettings { context: 9, ..now }, 7), oid(1)),
            "context is not a count-relevant setting"
        );
        assert!(
            !harvests(under(now, 8), oid(1)),
            "a diff built under other textconv drivers counts differently"
        );
        for (what, stale) in [
            (
                "detect_renames",
                DiffSettings {
                    detect_renames: !now.detect_renames,
                    ..now
                },
            ),
            (
                "detect_copies",
                DiffSettings {
                    detect_copies: !now.detect_copies,
                    ..now
                },
            ),
            (
                "textconv",
                DiffSettings {
                    textconv: !now.textconv,
                    ..now
                },
            ),
            (
                "ignore_ws",
                DiffSettings {
                    ignore_ws: !now.ignore_ws,
                    ..now
                },
            ),
            (
                "ignore_blank_lines",
                DiffSettings {
                    ignore_blank_lines: !now.ignore_blank_lines,
                    ..now
                },
            ),
        ] {
            assert!(
                !harvests(under(stale, 7), oid(1)),
                "a diff built under a different {what} counts differently"
            );
        }
        // The shared fingerprint is read live, never copied: once it moves, a diff
        // built under the old drivers is refused without anyone telling the ledger.
        drivers.store(8, Ordering::Relaxed);
        assert!(!harvests(under(now, 7), oid(1)));
        assert!(harvests(under(now, 8), oid(1)));
        // Virtual rows never harvest here — this runs for the diff being REPLACED,
        // which may predate an edit. Theirs come from `pane_installed`.
        assert!(!harvests(under(now, 8), oid_uncommitted()));
        assert!(!harvests(under(now, 8), oid_staged()));
    }

    /// Whether the ledger hears of a toolbar toggle before or after the outgoing diff
    /// is harvested, the answer is the same: the pre-toggle numbers never stand. Told
    /// first, it refuses them; told after, it clears them.
    #[test]
    fn a_toggle_told_before_or_after_the_outgoing_harvest_leaves_the_same_ledger() {
        let old = ds();
        let new = DiffSettings {
            ignore_ws: !old.ignore_ws,
            ..old
        };
        let list = commits([oid(1)]);

        let mut told_first = ledger();
        assert!(cleared(told_first.settings_changed(new)));
        told_first.diff_built(oid(1), under(old, 0), || Some(counted(1, 5, 0)));

        let mut told_after = ledger();
        told_after.diff_built(oid(1), under(old, 0), || Some(counted(1, 5, 0)));
        assert!(cleared(told_after.settings_changed(new)));

        for l in [&mut told_first, &mut told_after] {
            assert_eq!(l.cell(oid(1)), None);
            assert_eq!(
                offered(l, &list, 0..1),
                vec![oid(1)],
                "the row is owed again"
            );
        }
    }

    /// The three writers in the order a toggle can produce them: a job from before the
    /// toggle lands, the selected row's diff is harvested under the new settings, and a
    /// deferred `FilesOnly` answer arrives last. The harvested counts are what stands,
    /// and nothing is left owed.
    #[test]
    fn a_stale_result_then_a_harvest_then_a_deferred_files_only() {
        let list = commits([oid(1)]);
        let new = DiffSettings {
            detect_renames: !ds().detect_renames,
            ..ds()
        };
        let mut l = ledger();
        let before = l.dispatch(&list, 0..1, 0..0, None).unwrap();
        assert!(cleared(l.settings_changed(new)));
        let after = l.dispatch(&list, 0..1, 0..0, None).unwrap();

        l.landed([StatsResult {
            epoch: before.epoch,
            oid: oid(1),
            stats: Some(counted(1, 9, 9)),
        }]);
        assert_eq!(l.cell(oid(1)), None, "the pre-toggle job is dropped");
        l.diff_built(oid(1), under(new, 0), || Some(counted(1, 3, 1)));
        l.landed([StatsResult {
            epoch: after.epoch,
            oid: oid(1),
            stats: Some(files_only(1)),
        }]);

        assert_eq!(l.cell(oid(1)), Some(counted(1, 3, 1)));
        assert_eq!(
            offered(&mut l, &list, 0..1),
            [] as [git2::Oid; 0],
            "nothing is owed"
        );
    }

    /// The uncommitted row's numbers come off the diff the pane installs, in the same
    /// step that records its content — so they are always that content's, a moved
    /// content's old numbers are gone before the new ones land, and a reload that found
    /// the same content still answers a row nothing else will count.
    #[test]
    fn installing_a_virtual_rows_diff_answers_its_stats_cell() {
        let row = oid_uncommitted();
        let mut l = ledger();

        l.pane_installed(row, 1, under(ds(), 0), || Some(counted(2, 2, 0)));
        assert_eq!(l.cell(row), Some(counted(2, 2, 0)));

        // Moved content: the new numbers, not the old ones.
        l.pane_installed(row, 2, under(ds(), 0), || Some(counted(5, 5, 0)));
        assert_eq!(l.cell(row), Some(counted(5, 5, 0)));

        // Same content, after a `.git` reload dropped the row.
        l.git_reloaded();
        assert_eq!(l.cell(row), None);
        l.pane_installed(row, 2, under(ds(), 0), || Some(counted(5, 5, 0)));
        assert_eq!(l.cell(row), Some(counted(5, 5, 0)));

        // Built under settings the column does not count under: no numbers, and moved
        // content still evicts the old ones.
        let other = DiffSettings {
            ignore_ws: !ds().ignore_ws,
            ..ds()
        };
        l.pane_installed(row, 3, under(other, 0), || Some(counted(9, 9, 0)));
        assert_eq!(l.cell(row), None);
    }

    /// A worktree-only edit never touches `.git`, so the watcher's reload never fires.
    /// The pane stays correct regardless (a virtual key carries a content hash), and
    /// without this the column would sit beside it showing the pre-edit numbers.
    #[test]
    fn a_worktree_edit_drops_the_edited_virtual_rows_stats() {
        let (unc, staged) = (oid_uncommitted(), oid_staged());
        let mut l = ledger();
        let reset = |l: &mut StatsLedger| {
            land(l, unc, Some(counted(1, 1, 0)));
            land(l, staged, Some(counted(2, 1, 0)));
        };
        reset(&mut l);
        land(&mut l, oid(9), Some(counted(3, 1, 0)));
        let answered = |l: &StatsLedger, o| l.cell(o).is_some();
        // `None`: a diff whose counts there are none of, so only the content is tested.
        let install = |l: &mut StatsLedger, o, hash, settings| {
            l.pane_installed(o, hash, under(settings, 0), || None);
        };

        // First sighting of each virtual diff: recorded, nothing evicted.
        install(&mut l, unc, 10, ds());
        install(&mut l, staged, 20, ds());
        assert!(
            answered(&l, unc) && answered(&l, staged),
            "a first sighting is not a change"
        );

        // The same content again — re-selecting the row, a debounced refresh, an apply
        // that changed nothing — must not evict, or the column would blank and
        // recompute on every visit to a virtual row.
        install(&mut l, unc, 10, ds());
        assert!(
            answered(&l, unc),
            "recomputing identical content is not a change"
        );

        // A real commit's diff is immutable; it can never invalidate anything.
        install(&mut l, oid(9), 99, ds());
        assert!(answered(&l, oid(9)), "a real commit is never evicted");

        // The edit: same diff, new content hash.
        install(&mut l, unc, 11, ds());
        assert!(!answered(&l, unc), "the edited row must be recomputed");
        assert!(answered(&l, staged), "the other virtual row did not change");
        assert!(answered(&l, oid(9)), "and neither did any real commit");

        // Widening the context re-hashes the SAME working tree, so this eviction is
        // pure waste — and still the right answer, because the case below is the same
        // install seen from here.
        let wider = DiffSettings { context: 9, ..ds() };
        install(&mut l, staged, 21, wider);
        assert!(!answered(&l, staged), "a moved hash always recomputes");

        // The interleaving that makes a settings guard unsafe: the user edits the
        // file, THEN clicks the toolbar's context `+`, so one install carries both a
        // new hash and new settings. Absorbing it would record the post-edit hash and
        // leave the row permanently wrong.
        reset(&mut l);
        install(&mut l, unc, 12, wider);
        assert!(
            !answered(&l, unc),
            "an edit arriving with a settings change is not absorbed"
        );

        // The only thing that holds an eviction back is an unmoved hash — so the last
        // install of each row, repeated, changes nothing.
        reset(&mut l);
        install(&mut l, unc, 12, wider);
        install(&mut l, staged, 21, wider);
        assert!(
            answered(&l, unc) && answered(&l, staged),
            "a repeat is not a change"
        );
    }

    /// A job computing a virtual row while its content moves answers for content that
    /// is gone. Landing it would put pre-edit numbers back beside a pane showing the
    /// edit — or over the post-edit numbers that pane's own install supplied — and,
    /// answered, nothing would ask again.
    #[test]
    fn a_job_in_flight_across_a_worktree_edit_does_not_land() {
        let row = oid_uncommitted();
        let list = vec![ci(DiffSource::Uncommitted)];
        let pre_edit = Some(counted(1, 1, 0));

        let mut l = ledger();
        l.pane_installed(row, 1, under(ds(), 0), || None);
        let job = l.dispatch(&list, 0..1, 0..0, None).unwrap();
        l.pane_installed(row, 2, under(ds(), 0), || None); // the edit
        l.landed([StatsResult {
            epoch: job.epoch,
            oid: row,
            stats: pre_edit,
        }]);
        assert_eq!(l.cell(row), None, "the pre-edit answer does not stand");
        assert_eq!(
            offered(&mut l, &list, 0..1),
            vec![row],
            "and the row is asked again"
        );

        // The same, with the pane's install having answered the edited content.
        let mut l = ledger();
        l.pane_installed(row, 1, under(ds(), 0), || None);
        let job = l.dispatch(&list, 0..1, 0..0, None).unwrap();
        l.pane_installed(row, 2, under(ds(), 0), || Some(counted(2, 2, 0)));
        l.landed([StatsResult {
            epoch: job.epoch,
            oid: row,
            stats: pre_edit,
        }]);
        assert_eq!(
            l.cell(row),
            Some(counted(2, 2, 0)),
            "the edited content's numbers stand"
        );

        // A real commit's job in flight across the same edit still lands: only the
        // edited row's question changed.
        let mut l = ledger();
        let list = commits([oid(1)]);
        let job = l.dispatch(&list, 0..1, 0..0, None).unwrap();
        l.pane_installed(row, 1, under(ds(), 0), || None);
        l.pane_installed(row, 2, under(ds(), 0), || None);
        l.landed([StatsResult {
            epoch: job.epoch,
            oid: oid(1),
            stats: Some(counted(1, 1, 0)),
        }]);
        assert_eq!(l.cell(oid(1)), Some(counted(1, 1, 0)));
    }

    /// An edit seen after the row's job landed, before the next dispatch, evicts an
    /// answer the pool was last handed the row for. The target list is then the one
    /// last submitted, so without re-opening the gate the row is owed and never asked.
    #[test]
    fn an_edit_seen_after_its_job_landed_offers_the_row_again() {
        let row = oid_uncommitted();
        let list = vec![ci(DiffSource::Uncommitted)];
        let mut l = ledger();
        l.pane_installed(row, 1, under(ds(), 0), || None);
        let job = l.dispatch(&list, 0..1, 0..0, None).unwrap();
        l.landed([StatsResult {
            epoch: job.epoch,
            oid: row,
            stats: Some(counted(1, 1, 0)),
        }]);
        l.pane_installed(row, 2, under(ds(), 0), || None); // the edit, same frame
        assert_eq!(l.cell(row), None);
        assert_eq!(offered(&mut l, &list, 0..1), vec![row]);
    }

    /// A `.git` write is precisely when a previously unreadable object may have become
    /// readable again, so a reload retries failed rows; and the virtual rows' content
    /// moved with it. A real commit's answer survives — this is a retry, not an
    /// invalidation.
    #[test]
    fn a_git_reload_retries_failures_and_drops_the_virtual_rows() {
        let list = vec![
            ci(DiffSource::Uncommitted),
            ci(DiffSource::Commit(oid(1))),
            ci(DiffSource::Commit(oid(2))),
        ];
        let mut l = ledger();
        land(&mut l, oid_uncommitted(), Some(counted(1, 1, 0)));
        land(&mut l, oid(1), Some(counted(1, 2, 0)));
        land(&mut l, oid(2), None); // previously failed
        assert_eq!(offered(&mut l, &list, 0..3), [] as [git2::Oid; 0]);

        l.git_reloaded();
        assert_eq!(
            l.cell(oid(1)),
            Some(counted(1, 2, 0)),
            "a succeeded row survives"
        );
        assert_eq!(
            offered(&mut l, &list, 0..3),
            vec![oid_uncommitted(), oid(2)],
            "the failed row is retried, and the virtual row recomputed"
        );
    }

    /// A `.git` reload moves the virtual rows' content as an edit does, so a virtual
    /// row's job in flight across it answers for content that is gone. A real commit's
    /// job in flight across the same reload still lands.
    #[test]
    fn a_job_in_flight_across_a_git_reload_does_not_land_for_a_virtual_row() {
        let row = oid_uncommitted();
        let list = vec![ci(DiffSource::Uncommitted), ci(DiffSource::Commit(oid(1)))];
        let mut l = ledger();
        let job = l.dispatch(&list, 0..2, 0..0, None).unwrap();
        l.git_reloaded();
        l.landed([
            StatsResult {
                epoch: job.epoch,
                oid: row,
                stats: Some(counted(1, 1, 0)),
            },
            StatsResult {
                epoch: job.epoch,
                oid: oid(1),
                stats: Some(counted(2, 2, 0)),
            },
        ]);
        assert_eq!(l.cell(row), None, "the pre-reload answer does not stand");
        assert_eq!(
            l.cell(oid(1)),
            Some(counted(2, 2, 0)),
            "a real commit's does"
        );
        assert_eq!(offered(&mut l, &list, 0..2), vec![row]);
    }

    /// A reload in the frame a job landed drops answers the pool was last handed those
    /// rows for — a virtual row's, and a failure it retries. The target list is then
    /// the one last submitted, so without re-opening the gate neither is asked again.
    #[test]
    fn a_git_reload_in_the_frame_its_jobs_landed_asks_again() {
        let list = vec![ci(DiffSource::Uncommitted), ci(DiffSource::Commit(oid(1)))];
        let mut l = ledger();
        let job = l.dispatch(&list, 0..2, 0..0, None).unwrap();
        l.landed([
            StatsResult {
                epoch: job.epoch,
                oid: oid_uncommitted(),
                stats: Some(counted(1, 1, 0)),
            },
            StatsResult {
                epoch: job.epoch,
                oid: oid(1),
                stats: None,
            },
        ]);
        l.git_reloaded();
        assert_eq!(
            offered(&mut l, &list, 0..2),
            vec![oid_uncommitted(), oid(1)]
        );
    }

    /// Switching the column off clears it and asks for nothing; switching it back on
    /// asks again.
    #[test]
    fn switching_the_column_off_clears_it_and_asks_nothing() {
        let list = commits([oid(1)]);
        let mut l = ledger();
        land(&mut l, oid(1), Some(counted(1, 1, 0)));
        assert!(cleared(l.configure(cfg(false, false))));
        assert_eq!(l.cell(oid(1)), None);
        assert_eq!(l.dispatch(&list, 0..1, 0..0, None), None);
        assert!(!cleared(l.configure(cfg(true, false))));
        assert_eq!(offered(&mut l, &list, 0..1), vec![oid(1)]);
    }

    /// A stats result dropped as stale (its job outlived an invalidation) must make the
    /// next dispatch re-submit: while that job ran, the coordinator refused the row's
    /// fresh job as busy, and an unchanged target list would never offer it again.
    #[test]
    fn a_stale_stats_result_forces_the_next_dispatch_to_resubmit() {
        let list = commits([oid(1)]);
        let mut l = ledger();
        let stale = l.dispatch(&list, 0..1, 0..0, None).unwrap().epoch;
        l.drivers_changed().clear_queue(None);
        assert!(
            l.dispatch(&list, 0..1, 0..0, None).is_some(),
            "re-queued after the clear"
        );
        assert_eq!(
            l.dispatch(&list, 0..1, 0..0, None),
            None,
            "and then settled"
        );

        l.landed([StatsResult {
            epoch: stale,
            oid: oid(1),
            stats: None,
        }]);
        assert_eq!(l.cell(oid(1)), None, "a stale result installs nothing");
        assert!(
            l.dispatch(&list, 0..1, 0..0, None).is_some(),
            "and the row is offered again"
        );

        // A current result for a row off the list leaves the gate alone.
        land(&mut l, oid(9), None);
        assert_eq!(l.dispatch(&list, 0..1, 0..0, None), None);
    }

    /// A result that answers less than the column now asks for leaves its row owed —
    /// and must make the next dispatch re-submit. The case: `line_count` switched on
    /// while a `FilesOnly` job ran for the only owed row. The `FilesAndLines` job
    /// submitted meanwhile was refused (the oid was busy), the `FilesOnly` answer then
    /// landed in the current epoch, and with an unchanged list nothing offered the row
    /// again.
    #[test]
    fn a_result_that_leaves_its_row_owed_forces_a_resubmit() {
        let list = commits([oid(1)]);
        let mut l = ledger();
        assert!(l.dispatch(&list, 0..1, 0..0, None).is_some());
        land(&mut l, oid(1), Some(files_only(2)));
        assert_eq!(
            l.cell(oid(1)),
            Some(files_only(2)),
            "the file count still installs"
        );
        assert_eq!(
            offered(&mut l, &list, 0..1),
            vec![oid(1)],
            "but the row is offered again"
        );

        // An answer that satisfies leaves the gate alone.
        land(&mut l, oid(9), Some(counted(2, 3, 1)));
        assert_eq!(l.dispatch(&list, 0..1, 0..0, None), None);

        // A failure over a standing FilesOnly answer leaves the row owed but must NOT
        // re-open the gate: the retry would fail the same way, every frame.
        land(&mut l, oid(1), None);
        assert_eq!(
            l.dispatch(&list, 0..1, 0..0, None),
            None,
            "a failure does not loop"
        );
    }

    /// A cache key for `oid`'s diff with content hash `content`, under `ds()` and
    /// driver fingerprint 0 — what `ledger()` counts under.
    fn held_key(oid: git2::Oid, content: u64) -> DiffCacheKey {
        DiffCacheKey {
            oid,
            settings: ds(),
            theme: crate::highlight::DEFAULT_THEME,
            enabled: true,
            content,
            drivers: 0,
            languages: 0,
        }
    }

    /// A built diff of one file, `+2 -1`. It needs a row: a diff with none is a
    /// FAILED build, which has no numbers to give.
    fn held_diff() -> DiffData {
        DiffData::new(
            vec![DiffLine::new("+x", LineKind::Add)],
            vec![FileEntry {
                additions: 2,
                deletions: 1,
                ..file_entry("a", None)
            }],
        )
    }

    /// A held diff speaks for a real commit however it is held, and for a virtual row
    /// only when shown: a cached virtual diff may predate an edit, so it neither
    /// answers the row nor records its content.
    #[test]
    fn a_held_diff_speaks_for_its_row_by_kind_and_holding() {
        let data = held_diff();
        let counts = Some(counted(1, 2, 1));
        let unc = oid_uncommitted();
        let mut l = ledger();

        l.diff_held(&held_key(oid(1), 0), &data, Held::Shown);
        assert_eq!(l.cell(oid(1)), counts, "a real commit, shown");
        l.diff_held(&held_key(oid(2), 0), &data, Held::Cached);
        assert_eq!(l.cell(oid(2)), counts, "a real commit, cached");

        l.diff_held(&held_key(unc, 5), &data, Held::Cached);
        assert_eq!(l.cell(unc), None, "a virtual row, cached");
        let before = l.stamp();
        l.diff_held(&held_key(unc, 6), &data, Held::Shown);
        assert_eq!(
            l.stamp(),
            before,
            "the cached copy recorded no content, so another hash is a first sighting"
        );
        assert_eq!(l.cell(unc), counts, "a virtual row, shown");
        l.diff_held(&held_key(unc, 7), &data, Held::Shown);
        assert_eq!(
            l.stamp(),
            before + 1,
            "the shown copy's content was recorded, so a move evicts"
        );
    }

    /// The `Kept` install holds the diff already on screen again, real commits
    /// included: a second hold of the same diff must move nothing — no cell, no epoch,
    /// and no re-opened dispatch gate.
    #[test]
    fn holding_the_same_diff_twice_changes_nothing() {
        let data = held_diff();
        let unc = oid_uncommitted();
        let list = vec![
            ci(DiffSource::Commit(oid(1))),
            ci(DiffSource::Uncommitted),
            ci(DiffSource::Commit(oid(3))),
        ];
        let mut l = ledger();
        let hold = |l: &mut StatsLedger| {
            l.diff_held(&held_key(oid(1), 0), &data, Held::Shown);
            l.diff_held(&held_key(unc, 5), &data, Held::Shown);
        };

        hold(&mut l);
        assert_eq!(offered(&mut l, &list, 0..3), vec![oid(3)]);
        let (real, virt, epoch) = (l.cell(oid(1)), l.cell(unc), l.stamp());

        hold(&mut l);
        assert_eq!(l.cell(oid(1)), real, "the real commit's cell");
        assert_eq!(l.cell(unc), virt, "the virtual row's cell");
        assert_eq!(l.stamp(), epoch, "no job in flight is superseded");
        assert_eq!(
            l.dispatch(&list, 0..3, 0..0, None),
            None,
            "the last submission still stands"
        );
    }
}
