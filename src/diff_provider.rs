//! The one way a row's diff is obtained: looked up in the persistent store, or
//! built and — when it was slow and is a faithful answer — written there.
//!
//! What lives here is what every builder shares and none may own: the store slot
//! (published once the repo is fingerprinted), the textconv drivers, and the write
//! policy (`worth_persisting`). The prefetch pool, the foreground workers and the
//! frame loop's fallback all depend downward on it, where they used to import it from
//! the crate root.

use std::sync::Arc;

use git2::Repository;

use crate::diff::{
    BuildEnv, BuildOutcome, DiffData, DiffProgress, DiffSettings, DiffSource, RowScope,
    get_diff_data,
};
use crate::diff_store::DiffStore;
use crate::textconv::Textconv;

/// The persistent diff store, shared by every thread that builds a diff and
/// published once — by the `gitkay-cache-prune` thread, which fingerprints the
/// repo off the window-creation critical path.
///
/// A `OnceLock` rather than a channel: there is exactly one value, it never
/// changes, and every consumer (the pool's workers, the diff-load worker, the UI
/// fallback) wants it without any of them being responsible for receiving it.
/// "Not yet published" and "no store at all" collapse to the same `None`
/// deliberately — both mean "build it yourself", which is what every caller did
/// before this feature existed.
pub type StoreSlot = Arc<std::sync::OnceLock<DiffStore>>;

/// The two process-wide values a diff build needs and no worker may own: the
/// persistent store (published once the repo has been fingerprinted, off the
/// window-creation path) and the textconv drivers (whose warn-once set and
/// notes-cache lock are only meaningful shared).
///
/// One value rather than two parameters because they travel together everywhere —
/// `WorkerCtx`, `DiffLoadJob`, `GitkApp`, the pool spawn — and a new one of the
/// same shape then reaches every builder by construction, as `PrefetchBudget`'s
/// two bounds do.
///
/// **Every diff a worker or the frame loop builds is asked of this**, through
/// `build_or_load`, which states the build's settings ONCE: the drivers it runs are
/// derived from the same settings the diff is built and stored under. Each caller used
/// to assemble the store and the drivers itself (`store_of`, a `textconv_for` with the
/// settings passed a second time), so a build could be handed one row's drivers and
/// another row's settings with nothing to notice.
#[derive(Clone, Default)]
pub struct DiffProvider {
    pub store: StoreSlot,
    pub textconv: Arc<Textconv>,
}

impl DiffProvider {
    /// The store, if there is one yet. One relaxed atomic load.
    pub fn store(&self) -> Option<&DiffStore> {
        self.store.get()
    }

    /// The textconv to run under `settings`, or `None` for "build the diff the way we
    /// always did".
    ///
    /// The single place `[diff] textconv` becomes a decision. `None` covers both halves
    /// of "do not convert" — the reader turned it off, and the repo configures no
    /// drivers (which `Textconv::driver_for` answers for free) — so no builder below
    /// has to ask twice.
    ///
    /// No toolbar checkbox to go with it: `ignore_ws`/`context` are toolbar-owned
    /// because they are read while reading a diff, and whether this machine may run
    /// external commands is not that kind of decision.
    pub fn textconv(&self, settings: DiffSettings) -> Option<&Textconv> {
        settings.textconv.then(|| self.textconv.as_ref())
    }

    /// Build a row's diff under `settings`, or load it from the store — see the free
    /// `build_or_load`, which this hands the store and the drivers `settings` asks for.
    /// `purpose` says who the build is for, which decides its sink, its split and its
    /// store cap.
    pub fn build_or_load(
        &self,
        repo: &Repository,
        scope: &RowScope,
        settings: DiffSettings,
        purpose: BuildFor<'_>,
    ) -> DiffData {
        let env = purpose.env(self.textconv(settings));
        build_or_load(
            self.store(),
            repo,
            scope,
            settings,
            env,
            purpose.store_cap(),
        )
    }
}

/// Who a build is for, which decides its sink, its split and its store cap.
#[derive(Clone, Copy)]
pub enum BuildFor<'a> {
    /// The foreground load a reader waits on: progress, may split, stored uncapped.
    /// It is the only build with a placeholder to fill in, and the one path a driver
    /// is deliberately unguarded on: a row the reader opened is theirs to pay for.
    Reader(&'a DiffProgress),
    /// A speculative warm: no sink (nobody is waiting, so no placeholder to fill in),
    /// no split, stored only under `store_cap` lines, because the drop after a warm
    /// that is too big would throw the entry away.
    Speculative { store_cap: usize },
    /// The synchronous fallback, on the frame loop: no sink (nothing could paint a
    /// placeholder while it runs), no split, uncapped.
    FrameLoop,
}

impl<'a> BuildFor<'a> {
    /// What the build may use: the sink and the split exist only for a reader.
    pub const fn env(self, tc: Option<&'a Textconv>) -> BuildEnv<'a> {
        match self {
            Self::Reader(progress) => BuildEnv::tracked(tc, progress),
            Self::Speculative { .. } | Self::FrameLoop => BuildEnv::of(tc),
        }
    }

    /// The most lines a built diff may have and still be written to the store.
    pub const fn store_cap(self) -> Option<usize> {
        match self {
            Self::Speculative { store_cap } => Some(store_cap),
            Self::Reader(_) | Self::FrameLoop => None,
        }
    }
}

/// Build a row's diff, or load it from the persistent store if an earlier run
/// already paid for it — and record it if it was slow.
///
/// The single funnel every diff build passes through, so the store cannot reach
/// one path and miss another. The key is derived from `scope` and `settings`
/// alone (plus the store's own repo context), i.e. exactly `get_diff_data`'s
/// arguments, so it cannot drift from the value it keys.
///
/// `store_cap` is a WRITE-side parameter only — it gates the store, never the
/// key — and it is `Some` for the SPECULATIVE path alone. The cap's whole
/// justification ("an entry the in-memory cache refuses to hold is one nobody
/// will ever hold") is `warm_row`'s: that path builds an over-cap row and drops
/// it. The display path is deliberately uncapped — `cache_diff` inserts whatever
/// the user opened, however large — so capping there would exclude exactly the
/// slow diffs this store exists for.
fn build_or_load(
    store: Option<&DiffStore>,
    repo: &Repository,
    scope: &RowScope,
    settings: DiffSettings,
    env: BuildEnv<'_>,
    store_cap: Option<usize>,
) -> DiffData {
    if let Some(store) = store
        && let Some(data) = store.load(scope, settings)
    {
        log::debug!(
            "diff store: hit {} ({} lines)",
            scope.source.oid(),
            data.lines.len()
        );
        return data;
    }
    // The driver fingerprint as it stood before the build, so a driver edit noticed
    // WHILE this one ran can be seen below. A build takes its driver map once, at the
    // start (`Textconv::resolved`), while the store's fingerprint is live — so without
    // this a row still building when the reader fixed a command was written under the
    // NEW key carrying the OLD command's output, which is the stale hit the fingerprint
    // joined the key to prevent, arriving by the one route the key cannot see.
    let drivers_before = store.map(DiffStore::drivers);
    let t = std::time::Instant::now();
    let data = get_diff_data(repo, scope, settings, env);
    let built = t.elapsed();
    if let Some(store) = store
        && built >= store.min_build()
        && drivers_before == Some(store.drivers())
        && store_cap.is_none_or(|cap| data.lines.len() <= cap)
        && worth_persisting(repo, scope, &data)
    {
        // Reported after the fact: the store has a cap of its own and may refuse, and
        // a line claiming a save that did not happen is worse than no line at all.
        if store.save(scope, settings, &data) {
            log::debug!(
                "diff store: saved {} ({} lines, built in {built:?})",
                scope.source.oid(),
                data.lines.len()
            );
        }
    }
    data
}

/// Is this diff a faithful answer, or the shape a FAILURE takes?
///
/// `get_diff_data` has no error channel — every display builder folds "could not
/// read" into a benign-looking value, which is right for a pane and wrong for
/// something written to disk and served for weeks. Two shapes to tell apart:
///
/// - **No lines at all** is `DiffData::empty()`, returned when `find_commit` or
///   the diff build failed. A real commit diff always carries its header lines,
///   so an empty one is never a legitimate result.
/// - **An unreadable first parent** makes `commit_parent_diff` diff against the
///   EMPTY tree, i.e. "this commit added every file" — exactly what a shallow
///   clone's boundary commit produces. That answer is correct only while the repo
///   stays shallow, so caching it means `git fetch --unshallow` never takes
///   effect: the store keeps serving "adds everything" on every launch. It is
///   also large and slow, so it sails straight past the build-time gate.
///
/// `parent_count` is what tells that apart from a ROOT commit, whose missing
/// parent is legitimate and whose diff is perfectly reproducible — the same
/// distinction `parent_tree_for_write` makes on the write path.
///
/// Asked only on the write path, which a slow build has already gated, so the
/// extra `find_commit`/`parent` costs nothing measurable.
fn worth_persisting(repo: &Repository, scope: &RowScope, data: &DiffData) -> bool {
    // A failed build is not an answer, and an incomplete one is the transient failure
    // that most looks like one: the delta simply shows its raw body. Writing that to
    // disk would serve "Binary files … differ" for weeks after the driver is installed.
    match data.outcome() {
        BuildOutcome::Faithful => {}
        refused @ (BuildOutcome::Failed | BuildOutcome::Incomplete) => {
            log::debug!(
                "diff store: not storing {} — {}",
                scope.source.oid(),
                refused.reason().unwrap_or_default()
            );
            return false;
        }
    }
    let DiffSource::Commit(oid) = scope.source else {
        return true; // no other source is persistable; `entry_key` refuses them
    };
    let Ok(commit) = repo.find_commit(oid) else {
        return false;
    };
    if commit.parent_count() > 0 && commit.parent(0).is_err() {
        log::debug!(
            "diff store: not storing {oid} — its first parent is unreadable, so this \
             diff is against the empty tree (a shallow boundary?)"
        );
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_repo::{commit_file, temp_repo};
    use crate::tests::probe_settings;

    /// The store is read on every build and written only when the build was slow —
    /// one rule for both the prefetch and the foreground path, so a heavy row
    /// clicked before the band reaches it is recorded too. Using the blob probe
    /// instead would leave that hole: the foreground caches the row in memory, and
    /// every later prefetch then skips it via `diff_cache.contains`.
    #[test]
    fn build_or_load_writes_only_a_slow_build_and_reads_it_back() {
        use crate::diff_store::{DiffStore, StoreContext};
        let (_d, repo) = temp_repo();
        commit_file(&repo, "a.rs", "fn main() {}\n", "one");
        let oid = commit_file(&repo, "a.rs", "fn main() {\n    todo!()\n}\n", "two");
        let scope = RowScope::new(DiffSource::Commit(oid));
        let s = probe_settings();
        let dir = tempfile::tempdir().unwrap();

        // A threshold no real build can reach: nothing is written.
        let never = DiffStore::at(
            dir.path().to_path_buf(),
            StoreContext::of(&repo).expect("hashable"),
            std::time::Duration::from_hours(1),
        );
        let built = build_or_load(Some(&never), &repo, &scope, s, BuildEnv::NONE, None);
        assert!(!built.lines.is_empty(), "control: the diff is real");
        assert_eq!(
            std::fs::read_dir(dir.path()).map_or(0, Iterator::count),
            0,
            "a fast build is not worth persisting"
        );

        // A zero threshold: written, and read back identically.
        let always = DiffStore::at(
            dir.path().to_path_buf(),
            StoreContext::of(&repo).expect("hashable"),
            std::time::Duration::ZERO,
        );
        let a = build_or_load(Some(&always), &repo, &scope, s, BuildEnv::NONE, None);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "written");
        let b = build_or_load(Some(&always), &repo, &scope, s, BuildEnv::NONE, None);
        assert_eq!(a.lines.len(), b.lines.len());
        assert_eq!(a.max_chars, b.max_chars);
    }

    /// A textconv that could not be run is the third transient failure
    /// `worth_persisting` covers, and the one that most looks like a result: the
    /// delta simply shows its raw body. Persisting it would serve "Binary files …
    /// differ" from disk for weeks after the driver is installed.
    ///
    /// Two assertions, because the second is what stops the failure being cached.
    #[test]
    fn build_or_load_never_stores_a_diff_whose_textconv_failed() {
        use crate::test_repo::{commit_bytes, write_driver};
        let (_d, repo) = temp_repo();
        write_driver(&repo, "gktest", "/bin/false", false, "*.zip");
        commit_bytes(&repo, "a.zip", &[0, 1, b'A', 0], "one");
        let oid = commit_bytes(&repo, "a.zip", &[0, 1, b'A', b'B', 0], "two");
        let scope = RowScope::new(DiffSource::Commit(oid));
        let s = DiffSettings {
            textconv: true,
            ..probe_settings()
        };
        let tc = Textconv::new();

        let data = get_diff_data(&repo, &scope, s, BuildEnv::of(Some(&tc)));
        assert!(
            !data.lines.is_empty(),
            "control: the pane still shows the raw diff rather than blanking"
        );
        assert!(
            !worth_persisting(&repo, &scope, &data),
            "an incomplete diff is not a faithful answer"
        );

        let (store_dir, store) = crate::diff_store::tests::temp_store(&repo);
        build_or_load(
            Some(&store),
            &repo,
            &scope,
            s,
            BuildEnv::of(Some(&tc)),
            None,
        );
        assert_eq!(
            std::fs::read_dir(store_dir.path()).unwrap().count(),
            0,
            "and nothing reaches the disk"
        );
    }

    /// A diff built from a read that FAILED must not be persisted.
    /// `get_diff_data` folds every failure into a benign-looking value — an
    /// unreadable commit or a failed diff build becomes `DiffData::empty()` — so
    /// `build_or_load` cannot tell one from a real result, and would cache the
    /// failure forever.
    #[test]
    fn build_or_load_never_stores_a_diff_that_failed_to_build() {
        use crate::diff_store::{DiffStore, StoreContext};
        let (dir, repo) = temp_repo();
        let oid = commit_file(&repo, "a.rs", "one\n", "one");
        let scope = RowScope::new(DiffSource::Commit(oid));
        let s = probe_settings();
        let store_dir = tempfile::tempdir().unwrap();
        let root = store_dir.path().to_path_buf();

        // Make the commit unreadable, exactly as a pruned odb would.
        let ctx = StoreContext::of(&repo).expect("hashable");
        drop(repo);
        crate::test_repo::remove_loose_object(dir.path(), oid);
        let repo = crate::test_repo::open_repo(dir.path());
        let store = DiffStore::at(root, ctx, std::time::Duration::ZERO);

        let data = build_or_load(Some(&store), &repo, &scope, s, BuildEnv::NONE, None);
        assert!(data.lines.is_empty(), "control: the build did fail");
        assert_eq!(
            std::fs::read_dir(store_dir.path()).map_or(0, Iterator::count),
            0,
            "a failed build must not become a permanent cache entry"
        );
    }

    /// The empty-diff guard, isolated. Reached when the commit loads fine but the
    /// DIFF build fails (an unreadable tree, a bad odb entry below the commit) —
    /// `build_diff_data` logs and returns `DiffData::empty()`. The unreadable-
    /// commit case is caught a line later by `find_commit`, so only a readable
    /// commit with an empty result exercises this one.
    #[test]
    fn worth_persisting_refuses_an_empty_diff_from_a_readable_commit() {
        let (_d, repo) = temp_repo();
        let oid = commit_file(&repo, "a.rs", "one\n", "one");
        let scope = RowScope::new(DiffSource::Commit(oid));
        assert!(
            repo.find_commit(oid).is_ok(),
            "control: the commit itself reads fine"
        );
        assert!(
            !worth_persisting(&repo, &scope, &DiffData::empty()),
            "an empty diff is what a failed build looks like, never a real result"
        );
        // And the same commit's real diff IS worth persisting, so the guard is
        // rejecting the failure rather than the commit.
        let real = get_diff_data(&repo, &scope, probe_settings(), BuildEnv::NONE);
        assert!(worth_persisting(&repo, &scope, &real));
    }

    /// A commit whose FIRST PARENT cannot be read diffs against the empty tree —
    /// "this commit added every file" — which is what a shallow clone's boundary
    /// commit looks like. That diff is correct only while the repo stays shallow,
    /// so persisting it means `git fetch --unshallow` never takes effect: the
    /// store keeps serving "adds everything" on every launch. A ROOT commit is
    /// the legitimate no-parent case and must still be persisted.
    #[test]
    fn build_or_load_never_stores_a_commit_whose_parent_is_unreadable() {
        use crate::diff_store::{DiffStore, StoreContext};
        let (dir, repo) = temp_repo();
        let root_oid = commit_file(&repo, "a.rs", "one\n", "one");
        let child = commit_file(&repo, "a.rs", "two\n", "two");
        let s = probe_settings();

        // A root commit has no parent legitimately — it must still be stored.
        let (store_dir, store) = crate::diff_store::tests::temp_store(&repo);
        build_or_load(
            Some(&store),
            &repo,
            &RowScope::new(DiffSource::Commit(root_oid)),
            s,
            BuildEnv::NONE,
            None,
        );
        assert_eq!(
            std::fs::read_dir(store_dir.path()).unwrap().count(),
            1,
            "a root commit's diff is reproducible and must be stored"
        );

        // The child's parent, made unreadable: a degraded diff, not a root commit.
        let ctx = StoreContext::of(&repo).expect("hashable");
        drop(repo);
        crate::test_repo::remove_loose_object(dir.path(), root_oid);
        let repo = crate::test_repo::open_repo(dir.path());
        let store_dir = tempfile::tempdir().unwrap();
        let store = DiffStore::at(
            store_dir.path().to_path_buf(),
            ctx,
            std::time::Duration::ZERO,
        );
        build_or_load(
            Some(&store),
            &repo,
            &RowScope::new(DiffSource::Commit(child)),
            s,
            BuildEnv::NONE,
            None,
        );
        assert_eq!(
            std::fs::read_dir(store_dir.path()).map_or(0, Iterator::count),
            0,
            "an unreadable parent is a degraded diff, not a cacheable one"
        );
    }

    /// The entry cap belongs to the SPECULATIVE path only. Its justification —
    /// "a diff the in-memory cache refuses to hold is one nobody will ever hold"
    /// — is `warm_row`'s: that path builds an over-cap row and drops it. The
    /// display path is deliberately uncapped (`cache_diff` inserts whatever the
    /// user opened), so applying the cap there excludes exactly the slow diffs
    /// the store exists for.
    #[test]
    fn build_or_load_caps_only_the_speculative_path() {
        use crate::diff_store::{DiffStore, StoreContext};
        let (_d, repo) = temp_repo();
        commit_file(&repo, "a.rs", "one\n", "one");
        let oid = commit_file(&repo, "a.rs", "two\n", "two");
        let scope = RowScope::new(DiffSource::Commit(oid));
        let s = probe_settings();
        let mk = |dir: &std::path::Path| {
            DiffStore::at(
                dir.to_path_buf(),
                StoreContext::of(&repo).expect("hashable"),
                std::time::Duration::ZERO,
            )
        };

        // Speculative, cap of 1: any real diff exceeds it, nothing is written.
        let spec = tempfile::tempdir().unwrap();
        build_or_load(
            Some(&mk(spec.path())),
            &repo,
            &scope,
            s,
            BuildEnv::NONE,
            Some(1),
        );
        assert_eq!(
            std::fs::read_dir(spec.path()).map_or(0, Iterator::count),
            0,
            "the prefetch would build and drop this row"
        );

        // Displayed: no cap, so the same diff IS worth keeping.
        let shown = tempfile::tempdir().unwrap();
        build_or_load(
            Some(&mk(shown.path())),
            &repo,
            &scope,
            s,
            BuildEnv::NONE,
            None,
        );
        assert_eq!(
            std::fs::read_dir(shown.path()).unwrap().count(),
            1,
            "a diff the user opened is theirs to keep, however large"
        );
    }

    /// `[cache] min_build_ms` is documented as applying live on save, like every
    /// other key. The store is shared as an Arc by the pool and the diff-load
    /// worker, so the threshold has to be updatable in place rather than fixed
    /// when the store was opened.
    #[test]
    fn the_store_threshold_can_be_changed_after_opening() {
        use crate::diff_store::{DiffStore, StoreContext};
        let (_d, repo) = temp_repo();
        commit_file(&repo, "a.rs", "one\n", "one");
        let oid = commit_file(&repo, "a.rs", "two\n", "two");
        let scope = RowScope::new(DiffSource::Commit(oid));
        let s = probe_settings();
        let dir = tempfile::tempdir().unwrap();
        let store = DiffStore::at(
            dir.path().to_path_buf(),
            StoreContext::of(&repo).expect("hashable"),
            std::time::Duration::from_hours(1),
        );

        build_or_load(Some(&store), &repo, &scope, s, BuildEnv::NONE, None);
        assert_eq!(
            std::fs::read_dir(dir.path()).map_or(0, Iterator::count),
            0,
            "control: nothing is worth an hour"
        );
        store.set_min_build(std::time::Duration::ZERO);
        build_or_load(Some(&store), &repo, &scope, s, BuildEnv::NONE, None);
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            1,
            "the new threshold applies without reopening the store"
        );
    }

    /// The provider runs the drivers the build's OWN settings ask for — the one fact
    /// its callers no longer state twice. A driver with `textconv` on converts, with it
    /// off the raw body shows; and a store published into the slot is the one written.
    #[test]
    fn the_provider_runs_the_drivers_its_settings_ask_for_and_writes_its_store() {
        use crate::test_repo::{commit_bytes, driver_script, write_driver};
        let (d, repo) = temp_repo();
        let conv = driver_script(d.path(), "conv.sh", "echo CONVERTED-$(wc -c < \"$1\")\n");
        write_driver(&repo, "gktest", &conv.display().to_string(), false, "*.zip");
        commit_bytes(&repo, "a.zip", &[0, 1, b'A', 0], "one");
        let oid = commit_bytes(&repo, "a.zip", &[0, 1, b'A', b'B', 0], "two");
        let scope = RowScope::new(DiffSource::Commit(oid));
        let converted = |data: &DiffData| data.lines.iter().any(|l| l.text.contains("CONVERTED-"));

        let provider = DiffProvider::default();
        let on = DiffSettings {
            textconv: true,
            ..probe_settings()
        };
        let off = DiffSettings {
            textconv: false,
            ..on
        };
        let data = provider.build_or_load(&repo, &scope, on, BuildFor::FrameLoop);
        assert_eq!(
            data.outcome(),
            BuildOutcome::Faithful,
            "control: the driver ran"
        );
        assert!(
            converted(&data),
            "textconv on: the driver's output is the body"
        );
        let data = provider.build_or_load(&repo, &scope, off, BuildFor::FrameLoop);
        assert!(!converted(&data), "textconv off: the raw body");
        assert_ne!(
            data.outcome(),
            BuildOutcome::Failed,
            "control: still a diff"
        );

        let (store_dir, store) = crate::diff_store::tests::temp_store(&repo);
        assert!(provider.store.set(store).is_ok());
        let _ = provider.build_or_load(&repo, &scope, on, BuildFor::FrameLoop);
        assert_eq!(std::fs::read_dir(store_dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn each_build_purpose_names_its_sink_split_and_cap() {
        let p = DiffProgress::default();
        let r = BuildFor::Reader(&p).env(None);
        assert!(r.progress.is_some() && r.may_split);
        assert_eq!(BuildFor::Reader(&p).store_cap(), None);
        let s = BuildFor::Speculative { store_cap: 7 };
        assert!(s.env(None).progress.is_none() && !s.env(None).may_split);
        assert_eq!(s.store_cap(), Some(7));
        let f = BuildFor::FrameLoop;
        assert!(f.env(None).progress.is_none() && !f.env(None).may_split);
        assert_eq!(f.store_cap(), None);
    }

    /// No store (no cache directory) is a no-op, not a failure.
    #[test]
    fn build_or_load_without_a_store_still_builds() {
        let (_d, repo) = temp_repo();
        commit_file(&repo, "a.rs", "one\n", "one");
        let oid = commit_file(&repo, "a.rs", "two\n", "two");
        let data = build_or_load(
            None,
            &repo,
            &RowScope::new(DiffSource::Commit(oid)),
            probe_settings(),
            BuildEnv::NONE,
            None,
        );
        assert!(!data.lines.is_empty());
    }
}
