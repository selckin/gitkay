//! The diff pane's wait: which diff the pane shows, which one it is waiting for, and
//! what becomes of every diff that finishes — a foreground load's or a warm's.
//!
//! Pure in the way `stats_ledger` is: no egui, no worker channels, no repository.
//! Events go in — a selection, a dispatch and its acknowledgement, an arrival, an
//! install, a failure — and what the app has to carry out comes back as a value
//! (`Select`, `Dispatch`, `Arrival`, `Installed`). The one shared thing it touches is the
//! prefetch pool's claim map, through `prefetch`'s own functions, because whether a warm
//! is adopted is a fact both sides read.
//!
//! What it does NOT hold is the diff itself (`DiffData` stays on the app, which shows,
//! stashes and caches it — a finished diff's rows only pass through `arrive`, handed
//! back on its answer), the scroll position, or the highlighting: it names which diff,
//! and the app moves the bytes.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use git2::Oid;

use crate::claims::{ClaimKind, ClaimMap, InflightClaim};
use crate::diff::{BuildOutcome, CommitKind, DiffData, DiffProgress, is_real_commit};
use crate::diff_key::{
    DiffCacheKey, KeyBasis, finalize_diff_key, respan, spans_alone_moved, spans_outlived,
};
use crate::epoch::Epoch;
use crate::reaper;

/// The pane's wait: when the reader started waiting, what the build is reporting, and
/// what it is a wait for.
///
/// One value, because all of it is only meaningful while a wait is armed and must stop
/// being read the moment one is not: `Option<Wait>` is the whole "is the pane waiting?"
/// answer, where parallel fields could disagree.
pub struct Wait {
    /// When the current RUN of waiting began — preserved across re-dispatch, so a
    /// burst of navigation is one wait rather than a series of fresh ones. What
    /// `DIFF_PLACEHOLDER_DELAY` is measured against.
    pub started: Instant,
    /// What the running build writes into (`diff::DiffProgress`), read once a frame by
    /// the placeholder. Shared with the worker, and with the in-flight map so a
    /// bounce-back can take it over.
    pub progress: Arc<DiffProgress>,
    /// Whether this wait is for a rebuild of the commit already on screen.
    ///
    /// Suppresses the "Loading diff…" placeholder: on a rebuild the outgoing diff is
    /// the SAME commit in a different shape, so holding it says more than blanking
    /// does, and pre-highlighting deliberately pushes these loads past the threshold
    /// (measured 118–154ms) in order to arrive coloured. A commit switch still blanks —
    /// there the outgoing content is a different commit.
    pub is_rebuild: bool,
    /// The row this wait is for — what `dispatch_commit_stats` leaves to the pane
    /// (`supplied_by_pane`). Carried rather than read off the selection, which is a
    /// different fact that merely coincides with it.
    pub oid: Oid,
    /// The key whose warm the reader's click adopted instead of building it again, when
    /// the wait is on that warm rather than on a foreground build: `progress` is then a
    /// fresh handle nothing writes into, so the placeholder says the diff is being built
    /// in the background instead of naming a phase.
    ///
    /// The key the warm was CLAIMED under, which a span-settings reload may since have
    /// moved the current key away from. Held on the wait, so no adoption outlives the
    /// wait on it. If the warm's claim goes without its result being installed,
    /// `close_warm_drain` falls back to a foreground load.
    pub adopted: Option<DiffCacheKey>,
}

/// What a (re)load owes the diff pane's scroll state, decided from the key of the
/// diff ON SCREEN and the oid being loaded — the single place that distinction is
/// made.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ScrollPlan {
    /// Same commit, rebuilt content: a toolbar toggle, a config reload, the
    /// virtual rows' refresh after a worktree edit. The remembered position is
    /// older than what is on screen, and the live row offset now names a
    /// different line — so capture an anchor and put the reader back on THEIR
    /// line once the rebuild lands.
    Anchor,
    /// A different commit: queue its remembered position from `scroll_memory`.
    /// Any pending anchor belongs to a diff being navigated away from — the app
    /// clears it on every selection, before this is even matched on; this arm only
    /// queues the restore.
    Restore,
}

impl ScrollPlan {
    fn of(displayed: Option<Oid>, wanted: Oid) -> Self {
        if displayed == Some(wanted) {
            Self::Anchor
        } else {
            Self::Restore
        }
    }
}

/// What a selection asks of the app (`PaneLoader::select`).
pub enum Select {
    /// The selected row's diff is already on screen. Any wait for another diff was
    /// ended, and superseded with it.
    Shown,
    /// Nothing is selected. The wait, if any, was ended; the app stashes `outgoing` —
    /// the diff the pane showed — and blanks the pane.
    Cleared { outgoing: Option<DiffCacheKey> },
    /// The row's diff is to be shown: out of the cache when `may_hit_cache` and the
    /// cache holds `key` (installed through `PaneLoader::install`), otherwise through
    /// `PaneLoader::dispatch`. `plan` is what the load owes the scroll position, and is
    /// carried out BEFORE either, since a cache hit installs in the same call.
    Load {
        key: DiffCacheKey,
        plan: ScrollPlan,
        /// The key is complete before the diff exists. The working-tree rows' is not:
        /// their content hash is only knowable from the diff, so a lookup could only
        /// ever miss (`CommitKind::content_hashed_after_diff`).
        may_hit_cache: bool,
    },
}

/// What a dispatch asks of the app (`PaneLoader::dispatch`). Either way the pane is
/// now waiting.
pub enum Dispatch {
    /// Nothing to start: a foreground load of this key is already running and the wait
    /// took it over, or a warm of it was adopted.
    Waiting,
    /// Start a foreground load, and report back through `PaneLoader::queued` once a
    /// worker took it.
    Build(Ticket),
}

/// A foreground load to start: everything the job carries that the pane decided.
pub struct Ticket {
    pub key: DiffCacheKey,
    /// The epoch token the job runs and reports under.
    pub epoch: u64,
    /// The epoch the worker checks its token against; never bumped by the worker.
    pub current: Epoch,
    /// The key's claim in the prefetch pool's map, held for as long as the job runs.
    /// `None` when a warm already holds it (the duplicate the adoption rule leaves).
    pub claim: Option<InflightClaim>,
    /// What the build reports into — the wait's own handle.
    pub progress: Arc<DiffProgress>,
}

/// A finished diff, with its rows. `arrive` reads what it needs off them and hands
/// them back on its answer (`Arrival`), so the rows and the decision never part.
pub enum Arriving<'a> {
    /// A foreground load's result. `data` is `None` for a bail or a failure.
    Foreground {
        epoch: u64,
        key: &'a DiffCacheKey,
        data: Option<DiffData>,
    },
    /// A warm's result; `cacheable` is false for an adopted oversized or unconverted
    /// row (`WarmResult::cacheable`).
    Warm {
        key: &'a DiffCacheKey,
        cacheable: bool,
        data: DiffData,
    },
}

/// What the app does with a finished diff, carrying the rows that arrived. Every arm
/// but `Install` and `Cache` lets them go, and the app hands those to the reaper.
pub enum Arrival {
    /// The reader's diff: install it (`PaneLoader::install`).
    Install(DiffData),
    /// A useful neighbour: cache it.
    Cache(DiffData),
    /// The reader's diff, and there is none to show: end the wait (`PaneLoader::fail`),
    /// stash what is on screen and blank the pane, so re-selecting the row retries.
    ClearPane(Option<DiffData>),
    /// A foreground load the wait took over bailed before computing: load the
    /// selection again.
    Redispatch(Option<DiffData>),
    /// Nothing to do but log why.
    Drop(DropReason, Option<DiffData>),
}

impl Arrival {
    /// The rows a decision is paired with. The table never installs or caches rows
    /// that did not arrive (`no_rows_never_install_or_cache`), which is the one thing
    /// this mapping has to prove.
    fn of(decision: Decision, data: Option<DiffData>) -> Self {
        match (decision, data) {
            (Decision::Install, Some(data)) => Self::Install(data),
            (Decision::Cache, Some(data)) => Self::Cache(data),
            (Decision::ClearPane, data) => Self::ClearPane(data),
            (Decision::Redispatch, data) => Self::Redispatch(data),
            (Decision::Drop(reason), data) => Self::Drop(reason, data),
            (Decision::Install | Decision::Cache, None) => {
                unreachable!("arrival installs or caches rows only when they arrived")
            }
        }
    }

    /// The table's answer this carries, for the suite.
    #[cfg(test)]
    const fn decision(&self) -> Decision {
        match self {
            Self::Install(_) => Decision::Install,
            Self::Cache(_) => Decision::Cache,
            Self::ClearPane(_) => Decision::ClearPane,
            Self::Redispatch(_) => Decision::Redispatch,
            Self::Drop(reason, _) => Decision::Drop(*reason),
        }
    }
}

/// `arrival`'s answer, before the rows are paired with it: what `Arrival` is, minus
/// the payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Decision {
    Install,
    Cache,
    ClearPane,
    Redispatch,
    Drop(DropReason),
}

/// Why `arrival` dropped a finished diff. Decided by the table and nowhere else, so a
/// drain logs from the reason rather than re-deriving it from the facts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropReason {
    /// Row 4b: a superseded foreground result that is no cache entry (a virtual row, a
    /// stale key, the key on screen, or one already cached).
    Superseded,
    /// Row 7: a superseded foreground worker that reported no rows (a bail or failure).
    Bailed,
    /// Row 10: an adopted warm the reader left before it was delivered, or whose
    /// diff-shaping settings moved under it.
    Uncacheable,
    /// Row 11: built under settings that have since moved; the key can never be hit.
    StaleKey,
    /// Row 12: the warm's key is the one on screen.
    Shown,
    /// Rows 4a and 13: a cache entry but for the failed build.
    BuildFailed,
}

impl DropReason {
    /// The reason, as the drains' one log line words it (`"{source}: drop {oid}: {why}"`).
    pub const fn why(self) -> &'static str {
        match self {
            Self::Superseded => "superseded, and no cache entry",
            Self::Bailed => "superseded, and the worker reported no rows",
            Self::Uncacheable => "an uncacheable adopted result, no longer awaited",
            Self::StaleKey => "built under settings that moved",
            Self::Shown => "the key on screen",
            Self::BuildFailed => "the build failed",
        }
    }
}

/// What an install means for the pane (`PaneLoader::install`).
pub enum Installed {
    /// The identical key is already on screen and still right for it: keep that copy,
    /// and drop the arriving one. The wait is over all the same.
    Kept { key: DiffCacheKey },
    /// Show `key`'s diff. `outgoing` is the diff the pane showed until now, to be
    /// stashed; `waited` is the wait this install ended, when it was for this row.
    Replaces {
        key: DiffCacheKey,
        outgoing: Option<DiffCacheKey>,
        waited: Option<Waited>,
    },
}

impl Installed {
    /// The key the pane now shows. The app reads it off each arm, where it holds the
    /// diff that arm shows; the suite asks it whole.
    #[cfg(test)]
    pub const fn key(&self) -> &DiffCacheKey {
        match self {
            Self::Kept { key } | Self::Replaces { key, .. } => key,
        }
    }
}

/// The wait an install ended, for the app's timing line.
#[derive(Clone, Copy)]
pub struct Waited {
    pub started: Instant,
    pub is_rebuild: bool,
}

/// One frame's warm drain, opened before the prefetch channel is drained and closed
/// after (`PaneLoader::open_warm_drain`). Only `open_warm_drain` makes one and only
/// `close_warm_drain` takes one, so the claim reading a fallback is decided on is
/// always the one taken before the drain.
#[must_use = "close the drain once the prefetch channel is drained"]
pub struct WarmDrainToken {
    claim_gone: bool,
}

pub struct PaneLoader {
    /// The diff on screen: the key it was built (or last re-keyed) under. `None` is an
    /// empty pane; a virtual row's key carries its content hash.
    shown: Option<DiffCacheKey>,
    /// The content on screen is no longer a valid answer for `shown`.
    ///
    /// `shown` answers "which diff is on screen"; this answers "is what is on screen
    /// still right for it", and the two are genuinely different questions whenever a
    /// build OUTCOME the key does not record has been invalidated. There is one such
    /// outcome: a diff that fell back to raw content because a driver overran
    /// `TEXTCONV_TIMEOUT`, after the git reload re-arms the latch.
    ///
    /// Expressing that by clearing `shown` — which does make both early returns miss —
    /// lies to its other readers, and two of them bite immediately: the startup gate
    /// (`awaiting_first_diff`) is "nothing shown and a wait armed", documented as only
    /// ever true at startup, so both speculative pools stand down for the whole rebuild;
    /// and `ScrollPlan::of(None, oid)` answers `Restore` rather than `Anchor`, while the
    /// stash, handed no outgoing key, never saves the live position. Putting
    /// the build's outcome in `DiffCacheKey` is the other route and is worse: a failed
    /// diff is never cached or stored, so it would be key material nothing ever looks
    /// up, and it would break `key_current` for worker results that cannot know it.
    ///
    /// Cleared whenever `shown` is set or emptied.
    shown_stale: bool,
    /// The content on screen fell back (`BuildOutcome::Incomplete`), so a rebuild after
    /// a `.git` reload may come out faithful (`git_reloaded`). Recorded off the copy
    /// each install actually puts on screen: the arriving diff, unless the LRU holds
    /// its key — `show_installed` then shows the LRU's copy, and the LRU holds only
    /// faithful builds (`the_diff_cache_keeps_only_a_faithful_build`). Kept by an
    /// identical-key install (the copy on screen stays) and by a re-key of the same
    /// content (`respan_shown`); cleared whenever `shown` is emptied.
    shown_incomplete: bool,
    /// The wait, while one is armed.
    wait: Option<Wait>,
    /// The foreground loads running right now, each with the progress handle its worker
    /// reports into — so a re-dispatch for a tracked key (bouncing back to a commit
    /// whose load never finished) takes over both the worker and what it has to say,
    /// rather than restarting the build and resetting the display. Sound because every
    /// diff-load worker exit reports a `DiffLoadResult` (normal, failed, superseded
    /// bail, panic), and `arrive` clears the entry. Real commits only; a virtual row's
    /// key moves under it.
    inflight: HashMap<DiffCacheKey, Arc<DiffProgress>>,
    /// Bumped by every dispatch and install; supersedes the foreground loads and
    /// results issued before it.
    epoch: Epoch,
    /// The prefetch pool's claim map, shared with it.
    claims: ClaimMap,
}

impl PaneLoader {
    pub fn new(claims: ClaimMap) -> Self {
        Self {
            shown: None,
            shown_stale: false,
            shown_incomplete: false,
            wait: None,
            inflight: HashMap::new(),
            epoch: Epoch::default(),
            claims,
        }
    }

    /// The diff on screen.
    pub const fn shown(&self) -> Option<&DiffCacheKey> {
        self.shown.as_ref()
    }

    /// The wait, while one is armed.
    pub const fn wait(&self) -> Option<&Wait> {
        self.wait.as_ref()
    }

    /// The reader selected `selected` (or nothing).
    ///
    /// If the reader LEFT the diff an adopted warm is building — the selection moved,
    /// or its key moved in anything diff-shaping — the warm goes back to being
    /// speculative, or it would keep skipping colour and shipping an oversized row
    /// nobody waits for to the UI thread to be freed there. A return to the row
    /// re-adopts it. Still the same diff — the same key, or one a span-settings reload
    /// moved in span fields alone (`spans_alone_moved`, the rule `awaiting` installs its
    /// result by) — it stays adopted, and the dispatch waits on it again rather than
    /// building the same diff a second time. Not unadopted in between either: the warm
    /// would see an instant in which nobody had adopted it.
    ///
    /// Already showing this exact diff? Two cases converge there: a reload of the
    /// unchanged current commit (a fetch or rebase debounce), and navigating back to the
    /// on-screen commit after overshooting to one that is still loading. In the latter
    /// the abandoned wait is ended and superseded, so its result cannot replace what is
    /// on screen. Skipping the reload is safe exactly when the key pins the content: a
    /// real commit's oid does, and the range row's endpoints do — a rebuild that moved
    /// them rebuilds the row with new ones, so the key differs. A working-tree row's
    /// shown key carries a content hash where `KeyBasis::key` leaves it 0, so it never
    /// matches and always refreshes.
    pub fn select(&mut self, selected: Option<Oid>, basis: &KeyBasis) -> Select {
        let left = self.adopted().is_some_and(|adopted| {
            !selected.is_some_and(|oid| spans_alone_moved(adopted, &basis.key(oid)))
        });
        if left && let Some(adopted) = self.take_adopted() {
            self.claims.unadopt(&adopted);
        }
        let Some(oid) = selected else {
            self.epoch.bump();
            self.end_wait(None);
            self.shown_stale = false;
            self.shown_incomplete = false;
            return Select::Cleared {
                outgoing: self.shown.take(),
            };
        };
        let key = basis.key(oid);
        if self.shows_current(&key) {
            if self.end_wait(None) {
                self.epoch.bump();
            }
            return Select::Shown;
        }
        Select::Load {
            plan: ScrollPlan::of(self.shown.as_ref().map(|k| k.oid), oid),
            may_hit_cache: !CommitKind::of(oid).content_hashed_after_diff(),
            key,
        }
    }

    /// Arm the wait for `key`'s diff, which neither the screen nor the cache holds.
    /// `rebuild` says the row is the one on screen (`ScrollPlan::Anchor`).
    ///
    /// Every dispatch supersedes the loads before it — a burst of navigation dispatches
    /// once per row, and only the latest is the reader's. Then, in order: a foreground
    /// load of this very key still running (the reader bounced back to it) is taken over
    /// with its progress, rather than restarting the build and resetting the display;
    /// an adoptable warm of it is adopted (the reader waits on it instead of building
    /// the diff twice — `ClaimMap::adopt` decides adoptable, and declines a
    /// released claim); otherwise a foreground load is claimed and asked for.
    ///
    /// The running worker's own progress handle is taken over with it — which is why the
    /// in-flight map holds one per key rather than being a bare set: a fresh handle would
    /// park the placeholder on "comparing trees" for a build already most of the way
    /// through its files. Taking a worker over releases a warm kept adopted across a
    /// span-only key move; should that worker then bail before building and the drain
    /// re-dispatch, `ClaimMap::adopt` misses the warm (claimed under the old key) and the diff
    /// is built twice — accepted, because `try_claim` never lets a foreground load and a
    /// warm hold the same key.
    ///
    /// The reverse — a foreground load of a key a warm has claimed but which is not
    /// adoptable — still proceeds, with no claim of its own: the reader is waiting on THIS
    /// result now, and the warm may sit behind other queue targets, so waiting on it would
    /// trade bounded duplicate work for unbounded latency.
    pub fn dispatch(&mut self, key: DiffCacheKey, rebuild: bool) -> Dispatch {
        let epoch = self.epoch.bump();
        if is_real_commit(key.oid)
            && let Some(running) = self.inflight.get(&key).map(Arc::clone)
        {
            log::debug!("diff-load: adopt in-flight worker for {}", key.oid);
            // The wait is on that worker now, not on a warm.
            let adopted = self.take_adopted();
            self.end_adoption(adopted, None);
            self.arm(key.oid, running, rebuild, None);
            return Dispatch::Waiting;
        }
        // Under the key the warm was CLAIMED with, when one is adopted: a span-settings
        // reload may have moved the current key since (see `select`).
        let warm = self.take_adopted().unwrap_or_else(|| key.clone());
        if is_real_commit(key.oid) && self.claims.adopt(&warm) {
            log::debug!(
                "diff-load: {} is already being built by a warm; waiting for it",
                key.oid
            );
            self.arm(
                key.oid,
                Arc::new(DiffProgress::default()),
                rebuild,
                Some(warm),
            );
            return Dispatch::Waiting;
        }
        let progress = Arc::new(DiffProgress::default());
        self.arm(key.oid, Arc::clone(&progress), rebuild, None);
        let claim = self.claims.try_claim(key.clone(), ClaimKind::Foreground);
        Dispatch::Build(Ticket {
            key,
            epoch,
            current: self.epoch.clone(),
            claim,
            progress,
        })
    }

    /// A worker took the `Ticket` for `key`: track it, so a bounce-back takes it over.
    /// A ticket no worker took is not tracked: the synchronous fallback runs it to its
    /// report before the dispatch returns, so its key is never left running.
    pub fn queued(&mut self, key: &DiffCacheKey) {
        if is_real_commit(key.oid)
            && let Some(wait) = &self.wait
        {
            self.inflight
                .insert(key.clone(), Arc::clone(&wait.progress));
        }
    }

    /// The load cannot be run at all (no worker and no repository): end the wait, so
    /// the pane does not stick on the placeholder. The previous diff stays on screen.
    pub fn abandon(&mut self) {
        self.end_wait(None);
    }

    /// Decide a finished diff. `selected` is the reader's row now, `basis` what a key
    /// is made of now, and `cached` whether the LRU already holds `key`.
    ///
    /// A foreground result is the end of its worker, so it stops being tracked here,
    /// before anything the answer leads to can re-dispatch — or that dispatch would take
    /// over the dead worker.
    pub fn arrive(
        &mut self,
        arriving: Arriving<'_>,
        selected: Option<Oid>,
        basis: &KeyBasis,
        cached: bool,
    ) -> Arrival {
        let (source, key, data) = match arriving {
            Arriving::Foreground { epoch, key, data } => {
                self.inflight.remove(key);
                let current_epoch = self.epoch.is_current(epoch);
                (ArrivalSource::Foreground { current_epoch }, key, data)
            }
            Arriving::Warm {
                key,
                cacheable,
                data,
            } => (ArrivalSource::Warm { cacheable }, key, Some(data)),
        };
        // Asked only where some row reads it: every row a current-epoch foreground
        // result can reach is decided by `current_epoch` first.
        let awaited = !matches!(
            source,
            ArrivalSource::Foreground {
                current_epoch: true
            }
        ) && self.awaiting(key, selected, basis);
        let decision = arrival(ArrivalFacts {
            source,
            has_data: data.is_some(),
            build_failed: data
                .as_ref()
                .is_some_and(|d| d.outcome() == BuildOutcome::Failed),
            awaited,
            key_current: *key == basis.key(key.oid),
            real_commit: is_real_commit(key.oid),
            shown: self.shown.as_ref() == Some(key),
            cached,
        });
        Arrival::of(decision, data)
    }

    /// Put `key`'s diff (`data`) on screen — the pane's half of every install.
    ///
    /// Re-keys it first: span fields follow `basis`, and what the rows were BUILT
    /// under (settings, drivers, content hash) stays (`respan`); spans coloured under
    /// span settings that have since moved are blanked. Then supersedes every other
    /// load in flight, and ends the wait. `cached` answers whether the LRU holds the
    /// re-keyed key: the app shows that copy instead of `data` (`show_installed`), so
    /// it decides whether what lands on screen fell back (`shown_incomplete`).
    pub fn install(
        &mut self,
        key: &DiffCacheKey,
        data: &mut DiffData,
        basis: &KeyBasis,
        cached: impl FnOnce(&DiffCacheKey) -> bool,
    ) -> Installed {
        let fresh = finalize_diff_key(
            respan(key, &basis.key(key.oid)),
            CommitKind::of(key.oid),
            data,
        );
        if spans_outlived(key, &fresh) {
            reaper::dispose(data.spans.take_all());
        }
        self.epoch.bump();
        let incomplete = data.outcome() == BuildOutcome::Incomplete && !cached(&fresh);
        self.place(fresh, incomplete)
    }

    /// `key` goes on screen, as it is: the half of `install` after the re-key.
    /// `incomplete` is whether the copy that goes on screen fell back, recorded only if
    /// it replaces what is shown — a kept copy keeps its own.
    fn place(&mut self, key: DiffCacheKey, incomplete: bool) -> Installed {
        if self.shows_current(&key) {
            self.end_wait(Some(&key));
            return Installed::Kept { key };
        }
        let waited = self
            .wait
            .as_ref()
            .filter(|wait| wait.oid == key.oid)
            .map(|wait| Waited {
                started: wait.started,
                is_rebuild: wait.is_rebuild,
            });
        self.end_wait(Some(&key));
        self.shown_stale = false;
        self.shown_incomplete = incomplete;
        let outgoing = self.shown.replace(key.clone());
        Installed::Replaces {
            key,
            outgoing,
            waited,
        }
    }

    /// The reader's diff has nothing to show (`Arrival::ClearPane`): the wait ends, and
    /// the pane empties. Returns the diff it showed, for the app to stash.
    ///
    /// Deliberately no supersession: a still-running foreground duplicate of the same
    /// key stays current, so its good result can install — a free retry.
    pub fn fail(&mut self) -> Option<DiffCacheKey> {
        self.end_wait(None);
        self.shown_stale = false;
        self.shown_incomplete = false;
        self.shown.take()
    }

    /// Open this frame's warm drain, BEFORE the prefetch channel is drained: whether an
    /// adopted warm's claim is already gone.
    ///
    /// The ordering is the whole argument. Every warm path sends its `WarmResult` before
    /// its claim is released (the prefetch tests pin it, per path), and the claim is
    /// read here, before the drain, and decided on after it (`close_warm_drain`). So a
    /// claim seen gone means the result — if there was one — has been drained, and
    /// either installed, which ends the wait, or found unusable. Reading the claim AFTER
    /// the drain instead would race: a warm sending and releasing between the drain and
    /// the read would look undelivered, and its key would be built a second time.
    pub fn open_warm_drain(&self) -> WarmDrainToken {
        WarmDrainToken {
            claim_gone: self
                .adopted()
                .is_some_and(|key| !self.claims.is_claimed(key)),
        }
    }

    /// Close the drain: `true` when the adopted warm ended undelivered — its claim had
    /// gone before the drain and the reader still waits on it — so the app must load
    /// the selection in the foreground. With the claim gone `ClaimMap::adopt` cannot adopt
    /// it again, so that load is a real one.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "taken by value so a drain is closed once, with the claim read it opened"
    )]
    pub fn close_warm_drain(&mut self, drain: WarmDrainToken, selected: Option<Oid>) -> bool {
        if !(drain.claim_gone && self.waiting_on_adopted(selected)) {
            return false;
        }
        if let Some(key) = self.take_adopted() {
            log::debug!(
                "diff-load: the warm for {} ended undelivered; building it",
                key.oid
            );
        }
        true
    }

    /// Whether the reader still waits on the adopted warm: the wait is an adopted one,
    /// for that row, and that row is still selected.
    ///
    /// Read off the wait, never off the key. A span-settings reload (theme, syntax
    /// on/off, `[diff.languages]`) moves the current key without dispatching anything,
    /// so the adopted wait carries on under a key `awaiting` no longer matches — and
    /// the fallback, asking `awaiting`, would leave the placeholder up for good.
    pub fn waiting_on_adopted(&self, selected: Option<Oid>) -> bool {
        self.wait.as_ref().is_some_and(|wait| {
            wait.adopted.as_ref().is_some_and(|key| key.oid == wait.oid)
                && selected == Some(wait.oid)
        })
    }

    /// A span-settings reload re-keys the diff on screen so its eventual stash lands
    /// under the new span settings — and ONLY those (`respan`): the shown diff keeps the
    /// settings it was built with, which are not the current ones while a toolbar
    /// rebuild is still in flight.
    pub fn respan_shown(&mut self, basis: &KeyBasis) {
        self.shown = self
            .shown
            .take()
            .map(|key| respan(&key, &basis.key(key.oid)));
    }

    /// The `.git` reload re-armed the textconv latch; `true` when the content on screen
    /// fell back and must be rebuilt.
    ///
    /// A fallback (`BuildOutcome::Incomplete`) is not an answer once the reload has
    /// re-armed what it fell back on: a rebuild may come out faithful now.
    /// The build's outcome is not part of `DiffCacheKey`, so without this the next
    /// selection's identical-key return, and an identical-key install, would keep the
    /// fallback on screen while the band caches the converted patch. So the content is
    /// marked stale (`shown_stale`) and the next selection of its row rebuilds it, as a
    /// same-row rebuild. A failed build is never shown (`arrival` clears the pane), so a
    /// faithful diff is the only other content on screen, and it stands.
    pub const fn git_reloaded(&mut self) -> bool {
        if self.shown_incomplete {
            self.shown_stale = true;
        }
        self.shown_incomplete
    }

    /// The pane shows `key`'s diff, and it is still right for it.
    fn shows_current(&self, key: &DiffCacheKey) -> bool {
        !self.shown_stale && self.shown.as_ref() == Some(key)
    }

    /// Whether an arriving result for `key` is the diff the reader is waiting on: a wait
    /// is armed, its row is selected, and `key` differs from the current key at most in
    /// span fields. A span-settings reload (theme, syntax on/off, grammar map) moves the
    /// current key under a waiting load without dispatching anything, so exact equality
    /// left it neither installed nor cached — the install re-keys it and blanks the
    /// spans instead. Real commits only: a virtual row's key is content-keyed, so a
    /// stale one would be installed over newer content.
    ///
    /// Deliberately blind to WHICH row the wait is for: during the search debounce row
    /// X's wait is armed when a stale result for the newly selected row Y lands, and
    /// installing Y is right — the install supersedes X's worker, so X's result is
    /// cached instead of flashing in over Y. Requiring the wait's own row cached Y and
    /// let X install.
    fn awaiting(&self, key: &DiffCacheKey, selected: Option<Oid>, basis: &KeyBasis) -> bool {
        is_real_commit(key.oid)
            && self.wait.is_some()
            && selected == Some(key.oid)
            && spans_alone_moved(key, &basis.key(key.oid))
    }

    /// Arm the wait for `oid`, or re-aim the one armed: a new wait starts the clock, a
    /// re-dispatch keeps it, so a burst of navigation is one wait.
    fn arm(
        &mut self,
        oid: Oid,
        progress: Arc<DiffProgress>,
        is_rebuild: bool,
        adopted: Option<DiffCacheKey>,
    ) {
        let started = self.wait.as_ref().map_or_else(Instant::now, |w| w.started);
        self.wait = Some(Wait {
            started,
            progress,
            is_rebuild,
            oid,
            adopted,
        });
    }

    /// The adopted warm's key, for the suite's invariant check.
    #[cfg(test)]
    fn adopted_for_test(&self) -> Option<&DiffCacheKey> {
        self.adopted()
    }

    /// The key of the warm the wait is on, if it is on an adopted one.
    fn adopted(&self) -> Option<&DiffCacheKey> {
        self.wait.as_ref()?.adopted.as_ref()
    }

    /// The adopted warm's key, taken off the wait: the wait carries on, no longer on a
    /// warm. The caller decides what becomes of the warm's adoption.
    fn take_adopted(&mut self) -> Option<DiffCacheKey> {
        self.wait.as_mut()?.adopted.take()
    }

    /// The reader's wait is over: no wait is armed any more, and so no warm is adopted
    /// either (`end_adoption`, with `installed` the diff now on screen, if the wait ended
    /// in one). `true` when a wait was armed.
    ///
    /// The ONE place the wait is cleared, so no way of ending one can leave a warm
    /// adopted behind it — which the identical-key return once did: an install landing
    /// on the key on screen while a warm was adopted for another row left that warm
    /// adopted for nobody, skipping colour and shipping oversized rows to the UI thread.
    fn end_wait(&mut self, installed: Option<&DiffCacheKey>) -> bool {
        let Some(wait) = self.wait.take() else {
            return false;
        };
        self.end_adoption(wait.adopted, installed);
        true
    }

    /// `adopted`, a key taken off the wait, is adopted no more. Unadopted unless
    /// `installed` is the very diff it was building — the same key, or one a
    /// span-settings reload moved in span fields alone — in which case it has delivered
    /// and there is nothing to hand back.
    fn end_adoption(&self, adopted: Option<DiffCacheKey>, installed: Option<&DiffCacheKey>) {
        if let Some(adopted) = adopted
            && !installed.is_some_and(|key| spans_alone_moved(&adopted, key))
        {
            self.claims.unadopt(&adopted);
        }
    }
}

/// Where a finished diff came from — the one difference between the two drains that
/// the arrival decision needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArrivalSource {
    /// A diff-load worker's result; `current_epoch` = its epoch is the latest dispatch.
    Foreground { current_epoch: bool },
    /// A warm; `cacheable` = false for an adopted oversized/unconverted row.
    Warm { cacheable: bool },
}

/// What is known about one finished diff, gathered before `arrival` decides it. A
/// struct rather than loose `bool`s, which would be easy to transpose and trip
/// `clippy::fn_params_excessive_bools` besides.
#[derive(Clone, Copy, Debug)]
#[allow(clippy::struct_excessive_bools)]
struct ArrivalFacts {
    source: ArrivalSource,
    /// Rows arrived (a warm always has them; a foreground `None` is a bail or failure).
    has_data: bool,
    /// `DiffData::outcome() == BuildOutcome::Failed` on the rows that arrived, computed
    /// by `arrive`.
    build_failed: bool,
    /// The reader is waiting on exactly this row, modulo span fields (`PaneLoader::awaiting`).
    awaited: bool,
    /// The key is current EXACTLY, span fields included (caching a span-stale result
    /// would keep blanked spans the band then never re-colours).
    key_current: bool,
    real_commit: bool,
    /// The diff on screen is this key.
    shown: bool,
    /// The LRU already holds this key (don't clobber a possibly coloured entry).
    /// Consulted for foreground results only.
    cached: bool,
}

/// Every finished diff — a foreground `DiffLoadResult` or a prefetch `WarmResult` — is
/// decided here, by one table. First match wins:
///
/// | # | Source | Condition | → |
/// |---|---|---|---|
/// | 1 | Fg | rows, `!build_failed`, `current_epoch \|\| awaited` | `Install` |
/// | 2 | Fg | rows, `build_failed`, `current_epoch \|\| awaited` | `ClearPane` |
/// | 3 | Fg | rows, `real_commit && key_current && !shown && !cached && !build_failed` | `Cache` |
/// | 4a | Fg | rows, row 3 but `build_failed` | `Drop(BuildFailed)` |
/// | 4b | Fg | rows, otherwise | `Drop(Superseded)` |
/// | 5 | Fg | no rows, `current_epoch` | `ClearPane` |
/// | 6 | Fg | no rows, `awaited` | `Redispatch` |
/// | 7 | Fg | no rows, otherwise | `Drop(Bailed)` |
/// | 8 | Warm | `awaited`, `build_failed` | `ClearPane` |
/// | 9 | Warm | `awaited` | `Install` |
/// | 10 | Warm | `!cacheable` | `Drop(Uncacheable)` |
/// | 11 | Warm | `!key_current` | `Drop(StaleKey)` |
/// | 12 | Warm | `shown` | `Drop(Shown)` |
/// | 13 | Warm | `build_failed` | `Drop(BuildFailed)` |
/// | 14 | Warm | otherwise | `Cache` |
///
/// Why the rows are what they are:
/// - 1: data-affecting settings always re-dispatch (bumping the epoch), so a
///   current-epoch result's ROWS are valid and only its span fields can lag — the
///   install re-keys. It installs whatever is selected: during a search debounce the
///   latest dispatch installs while another row is selected. A stale-epoch result is
///   installed only when awaited: the reader bounced back and the dispatch took over
///   the still-running worker (`PaneLoader::dispatch`).
/// - 2 and 8: an error is not an answer. Installed, the empty diff became the shown
///   key, and the identical-key return of `select` then refused every retry.
///   Clearing leaves no key on screen, so re-selecting the row rebuilds it. Row 8
///   deliberately does not supersede: a still-running foreground duplicate of the same
///   key stays current, so its good result can install — a free retry.
/// - 3: superseded work is still a valid cache entry — but only for a real commit (a
///   virtual row's content-keyed result may already be stale; the range row is left
///   out too), under a key that is current EXACTLY (a stale-keyed one could never be
///   hit), not the key on screen (the displayed diff is moved out of the LRU, so this
///   would be a second copy beside it), not over an existing entry (which may already
///   be coloured), and not a failed build (`cache_diff` refuses one anyway).
/// - 4a and 13: a failed build is the one thing keeping it out of the cache, which is
///   the reason worth logging; any other reason (4b, 10–12) outranks it.
/// - 5: keeping the previous diff would misattribute it to the selected row.
/// - 6: the worker the wait took over bailed pre-compute and nothing else will deliver
///   this diff. No loop: the fresh load is current-epoch, so its failure takes row 5.
/// - 9: the warm beat (or was adopted instead of) the foreground job. Installed even
///   when uncacheable — that is an adopted oversized/unconverted row, sent only so the
///   reader who adopted it gets it.
/// - 10: only an adopted warm is sent uncacheable; the reader left before delivery, so
///   it was never meant for the cache.
/// - 11: settings, theme or the grammar map moved while it built; the key can never be
///   hit. Covers the spans too — the grammar map is in the key.
/// - 12: the key on screen is the pane's own.
/// - 14: unlike row 3, `cached` is not consulted — a warm overwrites an existing entry,
///   because a warm is never less coloured than a superseded foreground copy: the pool
///   colours it speculatively before delivery, where a foreground build colours at most
///   a pre-highlight window.
const fn arrival(f: ArrivalFacts) -> Decision {
    match f.source {
        ArrivalSource::Foreground { current_epoch } => {
            if !f.has_data {
                if current_epoch {
                    Decision::ClearPane
                } else if f.awaited {
                    Decision::Redispatch
                } else {
                    Decision::Drop(DropReason::Bailed)
                }
            } else if current_epoch || f.awaited {
                if f.build_failed {
                    Decision::ClearPane
                } else {
                    Decision::Install
                }
            } else if f.real_commit && f.key_current && !f.shown && !f.cached {
                if f.build_failed {
                    Decision::Drop(DropReason::BuildFailed)
                } else {
                    Decision::Cache
                }
            } else {
                Decision::Drop(DropReason::Superseded)
            }
        }
        ArrivalSource::Warm { cacheable } => {
            if f.awaited {
                if f.build_failed {
                    Decision::ClearPane
                } else {
                    Decision::Install
                }
            } else if !cacheable {
                Decision::Drop(DropReason::Uncacheable)
            } else if !f.key_current {
                Decision::Drop(DropReason::StaleKey)
            } else if f.shown {
                Decision::Drop(DropReason::Shown)
            } else if f.build_failed {
                Decision::Drop(DropReason::BuildFailed)
            } else {
                Decision::Cache
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::oid_uncommitted;
    use crate::diff::tests::base_settings as ds;
    use crate::highlight::EmbeddedThemeName as T;
    use crate::tests::oid;

    fn basis() -> KeyBasis {
        KeyBasis {
            settings: ds(),
            theme: T::CatppuccinMocha,
            enabled: true,
            drivers: 0,
            languages: 0,
            range_content: 0,
        }
    }

    fn loader() -> PaneLoader {
        PaneLoader::new(ClaimMap::default())
    }

    /// A rows-bearing diff whose content the install does not inspect.
    fn data() -> DiffData {
        DiffData::empty()
    }

    /// `oid`'s diff, put on screen under `b` as an install from any drain would.
    fn show(l: &mut PaneLoader, b: &KeyBasis, o: Oid) {
        let installed = l.install(&b.key(o), &mut data(), b, |_| false);
        assert!(matches!(installed, Installed::Replaces { .. }), "control");
    }

    /// Dispatch the selection, expecting a foreground load to start.
    fn build(l: &mut PaneLoader, b: &KeyBasis, o: Oid) -> Ticket {
        match l.select(Some(o), b) {
            Select::Load { key, plan, .. } => match l.dispatch(key, plan == ScrollPlan::Anchor) {
                Dispatch::Build(ticket) => ticket,
                Dispatch::Waiting => panic!("expected a foreground load"),
            },
            _ => panic!("expected a load"),
        }
    }

    /// Dispatch the selection, expecting it to wait on something already running.
    fn waits(l: &mut PaneLoader, b: &KeyBasis, o: Oid) {
        let Select::Load { key, plan, .. } = l.select(Some(o), b) else {
            panic!("expected a load");
        };
        assert!(matches!(
            l.dispatch(key, plan == ScrollPlan::Anchor),
            Dispatch::Waiting
        ));
    }

    fn foreground(
        l: &mut PaneLoader,
        ticket_epoch: u64,
        key: &DiffCacheKey,
        sel: Oid,
        has_data: bool,
    ) -> Decision {
        l.arrive(
            Arriving::Foreground {
                epoch: ticket_epoch,
                key,
                data: has_data.then(|| rows(false)),
            },
            Some(sel),
            &basis(),
            false,
        )
        .decision()
    }

    fn warm(l: &mut PaneLoader, key: &DiffCacheKey, sel: Option<Oid>, b: &KeyBasis) -> Decision {
        l.arrive(
            Arriving::Warm {
                key,
                cacheable: true,
                data: rows(false),
            },
            sel,
            b,
            false,
        )
        .decision()
    }

    /// A warm building `key`, claimed adoptable (one blob dominates the row).
    fn adoptable_warm(l: &PaneLoader, key: &DiffCacheKey) -> InflightClaim {
        l.claims
            .try_claim(
                key.clone(),
                ClaimKind::Warm {
                    adoptable: true,
                    adopted: false,
                },
            )
            .expect("nothing else claims the key")
    }

    /// The row on screen is not loaded again. Selecting it while another row's load is
    /// in flight — overshooting and coming back — ends that wait and supersedes it, so
    /// the abandoned result cannot replace what is on screen.
    #[test]
    fn selecting_the_row_on_screen_ends_the_wait_for_another() {
        let b = basis();
        let mut l = loader();
        show(&mut l, &b, oid(1));
        let ticket = build(&mut l, &b, oid(2));
        l.queued(&ticket.key);
        assert!(matches!(l.select(Some(oid(1)), &b), Select::Shown));
        assert!(l.wait().is_none(), "the wait for row 2 is over");
        assert_eq!(
            foreground(&mut l, ticket.epoch, &ticket.key, oid(1), true),
            Decision::Cache,
            "row 2's result is superseded: kept for a revisit, not installed"
        );
    }

    #[test]
    fn selecting_nothing_hands_back_the_diff_on_screen() {
        let b = basis();
        let mut l = loader();
        show(&mut l, &b, oid(1));
        let ticket = build(&mut l, &b, oid(2));
        let Select::Cleared { outgoing } = l.select(None, &b) else {
            panic!("expected the pane cleared");
        };
        assert!(outgoing == Some(b.key(oid(1))), "the diff to stash");
        assert!(l.shown().is_none() && l.wait().is_none());
        assert!(!ticket.current.is_current(ticket.epoch), "superseded");
    }

    /// The scroll plan follows the diff on screen: the same row anchors, another row
    /// restores. A working-tree row is never looked up in the cache, its key being
    /// complete only once its diff exists.
    #[test]
    fn a_load_owes_an_anchor_for_the_row_on_screen_and_a_restore_for_another() {
        let b = basis();
        let mut l = loader();
        let Select::Load {
            plan,
            may_hit_cache,
            ..
        } = l.select(Some(oid(1)), &b)
        else {
            panic!("expected a load");
        };
        assert_eq!(plan, ScrollPlan::Restore, "nothing on screen to anchor to");
        assert!(may_hit_cache);

        show(&mut l, &b, oid(1));
        let mut moved = b.clone();
        moved.settings.context += 1;
        let Select::Load { plan, .. } = l.select(Some(oid(1)), &moved) else {
            panic!("a settings change rebuilds the row on screen");
        };
        assert_eq!(plan, ScrollPlan::Anchor);
        let Select::Load { plan, .. } = l.select(Some(oid(2)), &b) else {
            panic!("expected a load");
        };
        assert_eq!(plan, ScrollPlan::Restore);

        let Select::Load {
            plan,
            may_hit_cache,
            ..
        } = l.select(Some(oid_uncommitted()), &b)
        else {
            panic!("expected a load");
        };
        assert_eq!(plan, ScrollPlan::Restore);
        assert!(!may_hit_cache, "content-keyed after the diff");
    }

    #[test]
    fn scroll_plan_anchors_only_on_the_same_oid() {
        let (a, b) = (oid(1), oid(2));
        assert_eq!(ScrollPlan::of(Some(a), a), ScrollPlan::Anchor);
        assert_eq!(ScrollPlan::of(Some(b), a), ScrollPlan::Restore);
        assert_eq!(ScrollPlan::of(None, a), ScrollPlan::Restore);
        // The virtual rows keep one sentinel oid forever, so a working-tree
        // refresh is a same-oid rebuild and anchors like any other.
        assert_eq!(
            ScrollPlan::of(Some(oid_uncommitted()), oid_uncommitted()),
            ScrollPlan::Anchor
        );
    }

    /// Bouncing back to a row whose foreground load is still running waits on that
    /// load, with its progress, rather than starting a second build — and its result,
    /// superseded by the dispatches in between, is still the one installed.
    #[test]
    fn a_bounce_back_waits_on_the_foreground_load_still_running() {
        let b = basis();
        let mut l = loader();
        let first = build(&mut l, &b, oid(1));
        l.queued(&first.key);
        let other = build(&mut l, &b, oid(2));
        l.queued(&other.key);
        waits(&mut l, &b, oid(1));
        assert!(
            Arc::ptr_eq(&l.wait().unwrap().progress, &first.progress),
            "the placeholder keeps reading the running build's progress"
        );
        assert!(
            !first.current.is_current(first.epoch),
            "control: superseded"
        );
        assert_eq!(
            foreground(&mut l, first.epoch, &first.key, oid(1), true),
            Decision::Install
        );
    }

    /// A load the wait took over that bailed before building is dispatched again; once
    /// it has reported, it is not running, and a bounce-back builds afresh.
    #[test]
    fn a_taken_over_load_that_bailed_is_redispatched_and_not_waited_on_again() {
        let b = basis();
        let mut l = loader();
        let first = build(&mut l, &b, oid(1));
        l.queued(&first.key);
        let _ = build(&mut l, &b, oid(2));
        waits(&mut l, &b, oid(1));
        assert_eq!(
            foreground(&mut l, first.epoch, &first.key, oid(1), false),
            Decision::Redispatch
        );
        let _ = build(&mut l, &b, oid(1));
    }

    /// A ticket no worker took is not running, so nothing can wait on it.
    #[test]
    fn an_unqueued_load_is_never_waited_on() {
        let b = basis();
        let mut l = loader();
        let _ = build(&mut l, &b, oid(1));
        let _ = build(&mut l, &b, oid(2));
        let _ = build(&mut l, &b, oid(1));
    }

    /// A virtual row's key moves with its content, so two loads of it are not the same
    /// diff and the second never waits on the first.
    #[test]
    fn a_virtual_rows_load_is_never_waited_on() {
        let b = basis();
        let mut l = loader();
        let first = build(&mut l, &b, oid_uncommitted());
        l.queued(&first.key);
        let _ = build(&mut l, &b, oid(1));
        let _ = build(&mut l, &b, oid_uncommitted());
    }

    /// A burst of navigation is one wait: re-dispatching keeps the clock, so the
    /// placeholder can appear while the reader arrows through cold history.
    #[test]
    fn a_redispatch_keeps_the_wait_started_when_it_began() {
        let b = basis();
        let mut l = loader();
        let _ = build(&mut l, &b, oid(1));
        let started = l.wait().unwrap().started;
        let _ = build(&mut l, &b, oid(2));
        let wait = l.wait().unwrap();
        assert_eq!(wait.started, started);
        assert_eq!(wait.oid, oid(2), "re-aimed at the latest row");
    }

    /// The latest dispatch installs; a superseded real commit's result is kept for a
    /// revisit; the latest failing clears the pane rather than leaving the previous
    /// row's diff attributed to this one.
    #[test]
    fn the_latest_load_installs_and_a_superseded_one_is_cached() {
        let b = basis();
        let mut l = loader();
        let first = build(&mut l, &b, oid(1));
        let second = build(&mut l, &b, oid(2));
        assert_eq!(
            foreground(&mut l, first.epoch, &first.key, oid(2), true),
            Decision::Cache
        );
        assert_eq!(
            foreground(&mut l, second.epoch, &second.key, oid(2), true),
            Decision::Install
        );
        assert_eq!(
            foreground(&mut l, second.epoch, &second.key, oid(2), false),
            Decision::ClearPane
        );
    }

    /// A load the reader is waiting on stays awaited across a span-settings reload
    /// (theme, syntax, grammar map): the rows are still this view's diff, only their
    /// colours are stale. A settings change, a wait that is over, or a reader who moved
    /// on all mean it is not.
    #[test]
    fn a_wait_survives_a_span_only_reload_but_not_a_settings_change() {
        let b = basis();
        let built = b.key(oid(1));
        let mut l = loader();
        let _ = build(&mut l, &b, oid(1));
        let reloaded = |f: fn(&mut KeyBasis)| {
            let mut n = b.clone();
            f(&mut n);
            n
        };
        for span_only in [
            reloaded(|n| n.theme = T::CatppuccinLatte),
            reloaded(|n| n.enabled = false),
            reloaded(|n| n.languages = 3),
        ] {
            assert_eq!(
                warm(&mut l, &built, Some(oid(1)), &span_only),
                Decision::Install
            );
        }
        let shaped = reloaded(|n| n.settings.context += 1);
        assert_eq!(
            warm(&mut l, &built, Some(oid(1)), &shaped),
            Decision::Drop(DropReason::StaleKey)
        );
        assert_eq!(
            warm(&mut l, &built, Some(oid(2)), &b),
            Decision::Cache,
            "reader moved on"
        );
        let _ = l.fail();
        assert_eq!(
            warm(&mut l, &built, Some(oid(1)), &b),
            Decision::Cache,
            "no wait armed"
        );
    }

    /// A span-settings reload re-keys the diff on screen in its span fields alone, so
    /// selecting its row again under the new span settings finds it shown — and a
    /// rebuild already dispatched under new diff settings still is not.
    #[test]
    fn a_respanned_diff_on_screen_is_still_the_one_shown() {
        let b = basis();
        let mut l = loader();
        show(&mut l, &b, oid(1));
        let mut themed = b.clone();
        themed.theme = T::CatppuccinLatte;
        l.respan_shown(&themed);
        assert!(matches!(l.select(Some(oid(1)), &themed), Select::Shown));
        let mut shaped = themed.clone();
        shaped.settings.context += 1;
        l.respan_shown(&shaped);
        assert!(
            matches!(l.select(Some(oid(1)), &shaped), Select::Load { .. }),
            "the shown diff keeps the settings it was built under"
        );
    }

    /// A diff with rows, faithful unless `incomplete` — a build that fell back
    /// (`BuildOutcome::Incomplete`).
    fn rows(incomplete: bool) -> DiffData {
        let data = DiffData::new(
            vec![crate::diff::DiffLine::new(
                "commit",
                crate::diff::LineKind::Meta,
            )],
            Vec::new(),
        );
        if incomplete { data.incomplete() } else { data }
    }

    /// A `.git` reload stales the content on screen only when it is a fallback: that is
    /// rebuilt by the next selection of its row, as a same-row rebuild (anchored), and
    /// is not kept by an identical-key install either. A faithful diff, or the rebuild's
    /// own faithful result, stays the answer.
    #[test]
    fn a_git_reload_stales_only_a_fallback_on_screen() {
        let b = basis();
        let mut l = loader();
        let installed = l.install(&b.key(oid(1)), &mut rows(false), &b, |_| false);
        assert!(matches!(installed, Installed::Replaces { .. }), "control");
        assert!(!l.git_reloaded(), "a faithful diff is still right");
        assert!(matches!(l.select(Some(oid(1)), &b), Select::Shown));

        let installed = l.install(&b.key(oid(2)), &mut rows(true), &b, |_| false);
        assert!(matches!(installed, Installed::Replaces { .. }), "control");
        assert!(l.git_reloaded(), "a fallback must be rebuilt");
        let Select::Load { key, plan, .. } = l.select(Some(oid(2)), &b) else {
            panic!("a stale fallback is not shown");
        };
        assert!(key == b.key(oid(2)));
        assert_eq!(plan, ScrollPlan::Anchor);

        let installed = l.install(&key, &mut rows(false), &b, |_| false);
        assert!(
            matches!(installed, Installed::Replaces { .. }),
            "the rebuild replaces the stale copy"
        );
        assert!(!l.git_reloaded(), "the rebuild's faithful result stands");
        assert!(matches!(l.select(Some(oid(2)), &b), Select::Shown));
    }

    /// The fallback flag describes the copy that ends up on screen: not a fallback the
    /// app swaps for the LRU's faithful copy, not after the pane is emptied either way,
    /// and still the copy on screen when an identical-key arrival is kept instead.
    #[test]
    fn the_fallback_flag_follows_the_copy_on_screen() {
        let b = basis();
        let mut themed = b.clone();
        themed.theme = T::CatppuccinLatte;
        let mut l = loader();
        let mut asked = None;
        let installed = l.install(&b.key(oid(1)), &mut rows(true), &themed, |k| {
            asked = Some(k.clone());
            true
        });
        assert!(matches!(installed, Installed::Replaces { .. }), "control");
        assert!(
            asked == Some(themed.key(oid(1))),
            "the LRU is asked for the re-keyed key"
        );
        assert!(
            !l.git_reloaded(),
            "the LRU's faithful copy is what is shown"
        );

        let mut l = loader();
        let _ = l.install(&b.key(oid(1)), &mut rows(true), &b, |_| false);
        assert!(matches!(l.select(None, &b), Select::Cleared { .. }));
        assert!(!l.git_reloaded(), "an emptied pane shows no fallback");

        let mut l = loader();
        let _ = l.install(&b.key(oid(1)), &mut rows(true), &b, |_| false);
        assert!(l.fail().is_some(), "control");
        assert!(!l.git_reloaded(), "a failed load empties the pane");

        let mut l = loader();
        let _ = l.install(&b.key(oid(1)), &mut rows(true), &b, |_| false);
        let installed = l.install(&b.key(oid(1)), &mut rows(false), &b, |_| false);
        assert!(matches!(installed, Installed::Kept { .. }), "control");
        assert!(l.git_reloaded(), "the kept copy is still the fallback");
    }

    /// The pane's half of an install: an identical key already on screen keeps that
    /// copy; anything else replaces it, handing back the outgoing key, and reports the
    /// wait it ended only when that wait was for this row.
    #[test]
    fn an_install_replaces_the_diff_on_screen_unless_it_is_the_same() {
        let b = basis();
        let mut l = loader();
        let ticket = build(&mut l, &b, oid(1));
        let Installed::Replaces {
            outgoing, waited, ..
        } = l.install(&ticket.key, &mut data(), &b, |_| false)
        else {
            panic!("nothing was on screen");
        };
        assert!(outgoing.is_none() && waited.is_some());
        let _ = build(&mut l, &b, oid(2));
        assert!(matches!(
            l.install(&b.key(oid(1)), &mut data(), &b, |_| false),
            Installed::Kept { .. }
        ));
        assert!(
            l.wait().is_none(),
            "the wait ends even when nothing is swapped"
        );
        let Installed::Replaces {
            outgoing, waited, ..
        } = l.install(&b.key(oid(3)), &mut data(), &b, |_| false)
        else {
            panic!("another row");
        };
        assert!(outgoing == Some(b.key(oid(1))));
        assert!(waited.is_none(), "no wait was armed");
    }

    /// An install re-keys to the span fields current now and supersedes every load in
    /// flight, so a result still running for the previous selection is cached when it
    /// lands rather than flashing in over this one.
    #[test]
    fn an_install_re_keys_and_supersedes() {
        let b = basis();
        let mut l = loader();
        let ticket = build(&mut l, &b, oid(1));
        let mut themed = b.clone();
        themed.theme = T::CatppuccinLatte;
        let installed = l.install(&b.key(oid(2)), &mut data(), &themed, |_| false);
        assert!(*installed.key() == themed.key(oid(2)));
        assert!(!ticket.current.is_current(ticket.epoch));
    }

    #[test]
    fn a_failure_ends_the_wait_and_empties_the_pane() {
        let b = basis();
        let mut l = loader();
        show(&mut l, &b, oid(1));
        let _ = build(&mut l, &b, oid(2));
        assert!(l.fail() == Some(b.key(oid(1))));
        assert!(l.wait().is_none() && l.shown().is_none());
    }

    /// A click on a row an adoptable warm is building waits on the warm instead of
    /// building the same diff again: no foreground claim, no job.
    #[test]
    fn a_click_adopts_a_warm_of_the_same_diff() {
        let b = basis();
        let mut l = loader();
        let claim = adoptable_warm(&l, &b.key(oid(1)));
        waits(&mut l, &b, oid(1));
        assert!(claim.adopted());
        assert!(l.wait().is_some_and(|w| w.adopted.is_some()));
        assert!(l.waiting_on_adopted(Some(oid(1))));
    }

    /// The reader leaving an adopted warm — another row selected — hands it back to the
    /// band; returning adopts it again.
    #[test]
    fn leaving_an_adopted_warm_releases_it_and_returning_adopts_it_again() {
        let b = basis();
        let mut l = loader();
        let claim = adoptable_warm(&l, &b.key(oid(1)));
        waits(&mut l, &b, oid(1));
        let _ = build(&mut l, &b, oid(2));
        assert!(!claim.adopted(), "speculative again");
        waits(&mut l, &b, oid(1));
        assert!(claim.adopted());
    }

    /// A span-settings reload moves the current key under an adopted wait without
    /// dispatching anything. That is not the reader leaving: the next selection keeps
    /// the warm adopted and waits on it under the key it was CLAIMED with, rather than
    /// missing it and building the same diff in the foreground beside it. Its result,
    /// under its own key, then installs re-keyed to now.
    #[test]
    fn a_span_only_key_move_keeps_the_adopted_warm() {
        let b = basis();
        let adopted = b.key(oid(1));
        let mut l = loader();
        let claim = adoptable_warm(&l, &adopted);
        waits(&mut l, &b, oid(1));

        let mut reloaded = b.clone();
        reloaded.enabled = false;
        let current = reloaded.key(oid(1));
        assert!(current != adopted, "control: the key moved");
        waits(&mut l, &reloaded, oid(1));
        assert!(claim.adopted(), "the warm is still the one being waited on");
        assert!(
            !l.claims.is_claimed(&current),
            "no foreground build of the same diff"
        );
        assert!(
            l.waiting_on_adopted(Some(oid(1))),
            "read off the wait, not the key"
        );

        assert_eq!(
            warm(&mut l, &adopted, Some(oid(1)), &reloaded),
            Decision::Install
        );
        let installed = l.install(&adopted, &mut data(), &reloaded, |_| false);
        assert!(*installed.key() == current, "re-keyed to now");
        assert!(l.wait().is_none());
        assert!(claim.adopted(), "it delivered: nothing to hand back");
    }

    /// An install of any OTHER diff than the adopted warm's ends the wait and hands the
    /// warm back to the band — here a diff-shaping key for the same row.
    #[test]
    fn an_install_of_another_diff_releases_the_adopted_warm() {
        let b = basis();
        let mut l = loader();
        let claim = adoptable_warm(&l, &b.key(oid(1)));
        waits(&mut l, &b, oid(1));
        let mut shaped = b.clone();
        shaped.settings.context += 1;
        let _ = l.install(&shaped.key(oid(1)), &mut data(), &shaped, |_| false);
        assert!(!claim.adopted());
    }

    /// An install can land on the key already on screen while a warm is adopted for
    /// another row: the reader clicked B (adopting its warm), the search debounce moved
    /// the selection back to A without a load, and A's diff arrived again. That ends
    /// the wait, so it ends the adoption too — left adopted, B's warm keeps skipping
    /// colour and ships an oversized row to the UI thread for nobody.
    #[test]
    fn an_install_of_the_key_on_screen_ends_the_adoption() {
        let b = basis();
        let mut l = loader();
        show(&mut l, &b, oid(1));
        let claim = adoptable_warm(&l, &b.key(oid(2)));
        waits(&mut l, &b, oid(2));
        assert!(claim.adopted());
        assert!(matches!(
            l.install(&b.key(oid(1)), &mut data(), &b, |_| false),
            Installed::Kept { .. }
        ));
        assert!(l.wait().is_none());
        assert!(!claim.adopted(), "B's warm is speculative again");
    }

    /// The warm sends and releases its claim in the instant after this frame's drain
    /// looked at the channel. The claim was read BEFORE the drain, so this frame does
    /// not fall back; the next one drains the result and installs it. Reading the claim
    /// after the drain instead would have seen it gone with the result still in flight,
    /// and built the diff a second time.
    #[test]
    fn a_warm_that_sends_and_releases_mid_drain_is_installed_not_rebuilt() {
        let b = basis();
        let key = b.key(oid(1));
        let mut l = loader();
        let claim = adoptable_warm(&l, &key);
        waits(&mut l, &b, oid(1));

        let drain = l.open_warm_drain();
        // (the channel is empty as the drain looks; then the warm sends and releases)
        drop(claim);
        assert!(
            l.open_warm_drain().claim_gone,
            "control: a claim read AFTER the drain would be gone"
        );
        assert!(
            !l.close_warm_drain(drain, Some(oid(1))),
            "the claim was held when this frame read it"
        );

        let drain = l.open_warm_drain();
        assert_eq!(warm(&mut l, &key, Some(oid(1)), &b), Decision::Install);
        let _ = l.install(&key, &mut data(), &b, |_| false);
        assert!(!l.close_warm_drain(drain, Some(oid(1))), "delivered");
    }

    /// A warm released without sending (it failed, or was dropped before it built)
    /// strands nothing: the frame that first sees the claim gone falls back, and the
    /// load it falls back to is a real one, the released claim being unadoptable.
    #[test]
    fn a_warm_released_without_sending_falls_back_to_a_real_load() {
        let b = basis();
        let mut l = loader();
        let claim = adoptable_warm(&l, &b.key(oid(1)));
        waits(&mut l, &b, oid(1));

        let drain = l.open_warm_drain();
        drop(claim);
        assert!(!l.close_warm_drain(drain, Some(oid(1))));
        let drain = l.open_warm_drain();
        assert!(
            l.close_warm_drain(drain, Some(oid(1))),
            "gone, nothing delivered, still waiting"
        );
        let _ = build(&mut l, &b, oid(1));
    }

    /// No fallback when nothing is adopted, or when the reader stopped waiting.
    #[test]
    fn the_drain_falls_back_only_for_a_reader_still_waiting_on_an_adopted_warm() {
        let b = basis();
        let mut l = loader();
        let drain = l.open_warm_drain();
        assert!(!l.close_warm_drain(drain, Some(oid(1))), "nothing adopted");

        let claim = adoptable_warm(&l, &b.key(oid(1)));
        waits(&mut l, &b, oid(1));
        drop(claim);
        let drain = l.open_warm_drain();
        assert!(
            !l.close_warm_drain(drain, Some(oid(2))),
            "the reader selected another row"
        );
        assert!(!l.waiting_on_adopted(Some(oid(2))));
    }

    /// An adopted key never outlives the wait on it, nor names another row than the
    /// wait's: the premise that lets "the wait is on an adopted warm" be stored once, on
    /// the wait. Driven through every event that adopts, leaves, returns, falls back or
    /// ends a wait.
    #[test]
    fn an_adopted_key_never_outlives_its_wait() {
        fn holds(l: &PaneLoader) -> bool {
            l.adopted_for_test()
                .is_none_or(|key| l.wait().is_some_and(|wait| wait.oid == key.oid))
        }
        let b = basis();
        let mut l = loader();

        let claim = adoptable_warm(&l, &b.key(oid(1)));
        waits(&mut l, &b, oid(1));
        assert!(l.adopted_for_test().is_some(), "control: adopted");
        assert!(holds(&l), "dispatch adopts");
        let _ = build(&mut l, &b, oid(2));
        assert!(l.adopted_for_test().is_none(), "control: left");
        assert!(holds(&l), "select away");
        waits(&mut l, &b, oid(1));
        assert!(l.adopted_for_test().is_some(), "control: adopted again");
        assert!(holds(&l), "select back");

        drop(claim);
        let drain = l.open_warm_drain();
        assert!(l.close_warm_drain(drain, Some(oid(1))), "control: fallback");
        assert!(holds(&l), "close_warm_drain falls back");
        let _ = build(&mut l, &b, oid(1));
        assert!(holds(&l), "the fallback's real load");

        let claim = adoptable_warm(&l, &b.key(oid(2)));
        waits(&mut l, &b, oid(2));
        assert!(l.adopted_for_test().is_some(), "control: adopted");
        let _ = l.install(&b.key(oid(2)), &mut data(), &b, |_| false);
        assert!(holds(&l), "install");
        drop(claim);

        let claim = adoptable_warm(&l, &b.key(oid(3)));
        waits(&mut l, &b, oid(3));
        assert!(l.adopted_for_test().is_some(), "control: adopted");
        let _ = l.fail();
        assert!(holds(&l), "fail");
        drop(claim);

        let claim = adoptable_warm(&l, &b.key(oid(4)));
        waits(&mut l, &b, oid(4));
        assert!(l.adopted_for_test().is_some(), "control: adopted");
        l.abandon();
        assert!(holds(&l), "abandon");
        drop(claim);

        let ticket = build(&mut l, &b, oid(5));
        l.queued(&ticket.key);
        let claim = adoptable_warm(&l, &b.key(oid(6)));
        waits(&mut l, &b, oid(6));
        assert!(l.adopted_for_test().is_some(), "control: adopted");
        waits(&mut l, &b, oid(5));
        assert!(holds(&l), "a bounce-back takes over the in-flight worker");
        drop(claim);

        let claim = adoptable_warm(&l, &b.key(oid(7)));
        waits(&mut l, &b, oid(7));
        assert!(l.adopted_for_test().is_some(), "control: adopted");
        let _ = l.select(None, &b);
        assert!(holds(&l), "nothing selected");
        drop(claim);
    }

    /// A foreground wait is not an adopted one.
    #[test]
    fn a_foreground_wait_is_not_waiting_on_a_warm() {
        let b = basis();
        let mut l = loader();
        let _ = build(&mut l, &b, oid(1));
        assert!(!l.waiting_on_adopted(Some(oid(1))));
    }

    /// What `arrive`'s mapping relies on: the table never installs or caches rows that
    /// did not arrive. Every combination of the facts with `has_data` false, under both
    /// epochs. Only a foreground result can arrive without rows: a warm's are not
    /// optional (`Arriving::Warm::data`), so `arrive` always reports them, and the
    /// table's warm half — which never reads `has_data` — is never asked otherwise.
    #[test]
    fn no_rows_never_install_or_cache() {
        let sources = [
            ArrivalSource::Foreground {
                current_epoch: false,
            },
            ArrivalSource::Foreground {
                current_epoch: true,
            },
        ];
        let mut seen = 0;
        for source in sources {
            for bits in 0u8..64 {
                let bit = |n: u8| bits & (1 << n) != 0;
                let facts = ArrivalFacts {
                    source,
                    has_data: false,
                    build_failed: bit(0),
                    awaited: bit(1),
                    key_current: bit(2),
                    real_commit: bit(3),
                    shown: bit(4),
                    cached: bit(5),
                };
                assert!(
                    !matches!(arrival(facts), Decision::Install | Decision::Cache),
                    "no rows arrived, yet {:?} for {facts:?}",
                    arrival(facts)
                );
                seen += 1;
            }
        }
        assert_eq!(seen, 2 * 64, "control: every combination was asked");
    }

    /// `arrival`'s table, row by row: each assertion is a baseline with the one
    /// deciding fact flipped, so a row that stops deciding — or one that starts deciding
    /// for another — fails on its own line. Then the precedence cases, where two rows
    /// would match and the first must win, and the old `warm_disposition` truth table
    /// over every combination of its four facts. A drop is asserted with its reason,
    /// which is what the drains log from.
    #[test]
    fn arrival_decides_every_finished_diff() {
        use Decision::{Cache, ClearPane, Drop, Install, Redispatch};
        use DropReason::{Bailed, BuildFailed, Shown, StaleKey, Superseded, Uncacheable};
        let fg = |current_epoch| ArrivalFacts {
            source: ArrivalSource::Foreground { current_epoch },
            has_data: true,
            build_failed: false,
            awaited: false,
            key_current: true,
            real_commit: true,
            shown: false,
            cached: false,
        };
        let warm = |cacheable| ArrivalFacts {
            source: ArrivalSource::Warm { cacheable },
            ..fg(false)
        };

        // Foreground, rows arrived. A superseded result is the cache baseline.
        let superseded = fg(false);
        assert_eq!(arrival(superseded), Cache, "3: a valid superseded result");
        assert_eq!(arrival(fg(true)), Install, "1: the latest dispatch");
        let awaited = ArrivalFacts {
            awaited: true,
            ..superseded
        };
        assert_eq!(
            arrival(awaited),
            Install,
            "1: a bounced-back adopted worker"
        );
        let failed = |f: ArrivalFacts| ArrivalFacts {
            build_failed: true,
            ..f
        };
        assert_eq!(arrival(failed(fg(true))), ClearPane, "2: current, failed");
        assert_eq!(arrival(failed(awaited)), ClearPane, "2: awaited, failed");
        assert_eq!(
            arrival(failed(superseded)),
            Drop(BuildFailed),
            "4a: superseded, the build failed"
        );
        for (why, f) in [
            (
                "virtual",
                ArrivalFacts {
                    real_commit: false,
                    ..superseded
                },
            ),
            (
                "stale key",
                ArrivalFacts {
                    key_current: false,
                    ..superseded
                },
            ),
            (
                "on screen",
                ArrivalFacts {
                    shown: true,
                    ..superseded
                },
            ),
            (
                "already cached",
                ArrivalFacts {
                    cached: true,
                    ..superseded
                },
            ),
        ] {
            assert_eq!(arrival(f), Drop(Superseded), "4b: superseded, {why}");
            assert_eq!(
                arrival(failed(f)),
                Drop(Superseded),
                "4b before 4a: superseded, {why}, and the build failed"
            );
        }

        // Foreground, nothing arrived (a bail or failure).
        let bail = |f: ArrivalFacts| ArrivalFacts {
            has_data: false,
            ..f
        };
        assert_eq!(
            arrival(bail(fg(true))),
            ClearPane,
            "5: the current load failed"
        );
        assert_eq!(
            arrival(bail(awaited)),
            Redispatch,
            "6: the adopted worker bailed"
        );
        assert_eq!(
            arrival(bail(superseded)),
            Drop(Bailed),
            "7: a superseded bail"
        );

        // Warms. A neighbour is the cache baseline.
        let neighbour = warm(true);
        assert_eq!(arrival(neighbour), Cache, "14: a useful neighbour");
        let awaited_warm = ArrivalFacts {
            awaited: true,
            ..neighbour
        };
        assert_eq!(arrival(awaited_warm), Install, "9: the reader waits on it");
        assert_eq!(
            arrival(failed(awaited_warm)),
            ClearPane,
            "8: awaited, failed"
        );
        assert_eq!(
            arrival(warm(false)),
            Drop(Uncacheable),
            "10: uncacheable, not awaited"
        );
        let stale = ArrivalFacts {
            key_current: false,
            ..neighbour
        };
        assert_eq!(arrival(stale), Drop(StaleKey), "11: stale key");
        let live = ArrivalFacts {
            shown: true,
            ..neighbour
        };
        assert_eq!(arrival(live), Drop(Shown), "12: already on screen");
        assert_eq!(
            arrival(failed(neighbour)),
            Drop(BuildFailed),
            "13: build failed"
        );
        assert_eq!(
            arrival(ArrivalFacts {
                cached: true,
                ..neighbour
            }),
            Cache,
            "14: a warm overwrites a cached copy — never less coloured than it"
        );

        // First match wins.
        assert_eq!(
            arrival(ArrivalFacts {
                awaited: true,
                ..warm(false)
            }),
            Install,
            "9 before 10: an adopted uncacheable warm the reader awaits is shown"
        );
        assert_eq!(
            arrival(ArrivalFacts {
                awaited: true,
                ..fg(true)
            }),
            Install,
            "1: current and awaited"
        );
        assert_eq!(
            arrival(bail(ArrivalFacts {
                awaited: true,
                ..fg(true)
            })),
            ClearPane,
            "5 before 6: a current failure clears rather than re-dispatching"
        );
        assert_eq!(
            arrival(ArrivalFacts {
                key_current: false,
                ..failed(awaited_warm)
            }),
            ClearPane,
            "8 before 11: awaited wins over a stale key"
        );
        for (why, f, reason) in [
            ("10", warm(false), Uncacheable),
            ("11", stale, StaleKey),
            ("12", live, Shown),
        ] {
            assert_eq!(
                arrival(failed(f)),
                Drop(reason),
                "{why} before 13: a failed build is not the reason it was dropped"
            );
        }

        // The retired `warm_disposition` truth table, every combination of its facts:
        // awaited wins (installed, cacheable or not); then uncacheable, stale key and
        // live drop, in that order; otherwise cache.
        for awaited in [false, true] {
            for cacheable in [false, true] {
                for key_current in [false, true] {
                    for shown in [false, true] {
                        let f = ArrivalFacts {
                            awaited,
                            key_current,
                            shown,
                            ..warm(cacheable)
                        };
                        let want = if awaited {
                            Install
                        } else if !cacheable {
                            Drop(Uncacheable)
                        } else if !key_current {
                            Drop(StaleKey)
                        } else if shown {
                            Drop(Shown)
                        } else {
                            Cache
                        };
                        assert_eq!(arrival(f), want, "{f:?}");
                    }
                }
            }
        }
    }
}
