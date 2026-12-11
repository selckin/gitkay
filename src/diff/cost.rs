//! What a row's diff will cost to build, measured without loading a blob — and read
//! back off a build that did. One type, `RowCostProbe`, carries the measurement both
//! ways, because the scheduler decides on it before a build and the slow-build report
//! and the split patch pass's ceiling read it after one.

use git2::Repository;

use super::{
    CommitStats, DiffSettings, RowScope, StatsWant, scoped_diff_opts, scoped_diff_with,
    side_path_bytes, source_diff, stats_of,
};
use crate::textconv::{self, Textconv};

/// What a build holds per byte of the blobs it reads: both sides of a delta, doubled
/// for xdiff's own line records and the rows built from them, which scale with the same
/// content.
///
/// The ONE charge for that, read by both admissions that ask how much memory a build
/// will hold — the split patch pass's per-worker charge (`workers_within_memory`) and
/// the heavy lane's (`Coordinator::heavy_need`). It was a literal 2 in each, kept equal
/// by a comment.
pub const BLOB_HOLD_MULTIPLE: u64 = 2;

/// What a row's diff will cost to build, measured **without loading any blob**.
///
/// Three dimensions rather than one because the first attempt measured the wrong thing.
/// libgit2's content diff loads both sides and runs xdiff over them, so cost tracks
/// BYTES READ, not the number of changed lines — a three-line change in a 265MB file
/// measured ~11s of one core. Guarding on the *largest* blob catches that shape and
/// misses the other one: a commit touching many medium files has a small maximum and a
/// large total, and one such row measured **5.6s to build** while a row of comparable
/// line count took 40ms.
///
/// `deltas` is carried for the same reason — it is free here, and it is the dimension
/// that would matter if rename detection were the cost. (It probably is not: libgit2
/// leaves `rename_limit` at its default 200 and *skips* detection above it rather than
/// going quadratic. Collected anyway, because that reasoning deserves to be checked
/// against a log rather than believed.)
///
/// Cheap by construction, and both halves matter: a tree-to-tree diff compares tree
/// *entries* (oid + mode) and loads no content, and `Odb::read_header` reads a size
/// from the object header without inflating the payload. So this costs a tree walk plus
/// two index lookups per changed file. It deliberately does NOT run `detect_similar`,
/// which loads blob content to score similarity — the very cost being avoided.
///
/// A header that cannot be read contributes 0 rather than failing the probe: an
/// unreadable object will fail the real build too, and refusing to *estimate* is not a
/// reason to refuse to warm.
///
/// **Two constructors, one set of dimensions.** `probe_deltas` reads the sizes out of
/// the odb headers *before* a build, which is what the scheduler decides on;
/// `from_built_sizes` reads them back off `DiffFile::size` *after* a build, which is
/// what the slow-build report says. They were two types until they were not, and the
/// duplicate carried the derivation the scheduler wanted (`parallel_ceiling`) while the
/// scheduler's own copy could not express it. `charge_delta` is the one place all three
/// dimensions are accumulated, so the two can never mean different things by `max`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RowCostProbe {
    /// Every changed blob, both sides, summed. The best single predictor of build cost,
    /// and what the prefetch guard thresholds on.
    pub total_blob_bytes: u64,
    /// The largest single delta — both sides of it, since xdiff needs the pair and a
    /// delta is the unit of work. Kept because it is what a "one enormous file" row
    /// looks like, and it reads very differently in a log from a wide-but-shallow one.
    ///
    /// **It is also the floor under any parallel patch pass**, which is what
    /// `parallel_ceiling` reads it for.
    pub max_delta_bytes: u64,
    /// Changed files.
    pub deltas: usize,
    /// Does any changed path have a `diff.<driver>.textconv`?
    ///
    /// A separate dimension because byte size cannot see this coming: a three-file zip
    /// behind `bsdtar` is a few KB and several hundred milliseconds of subprocess. It
    /// joins the costly test at both sites that ask it, which routes the row to the
    /// heavy lane and — crucially — makes `run_stats_job` send a file count and stop,
    /// so no subprocess is ever spawned on the commit-list column's path.
    ///
    /// Free to resolve where the probe already is: an attribute lookup reads no blob,
    /// and `probe_deltas` runs between the build and `detect_similar`.
    ///
    /// **Private, behind two accessors that name the question rather than the bit.** A
    /// consumer wanting "is this row expensive" writes `cost.driven`, which is the
    /// natural spelling and the wrong one — see `driver_unknown`. Making the wrong read
    /// a compile error is what keeps that from being a doc comment nobody reaches.
    driven: bool,
    /// Could not be determined, so whether any path is driven is unknown rather than
    /// false — the config read or an attribute lookup FAILED, or nobody asked
    /// (`from_built_sizes`).
    ///
    /// Separate from `driven`, and the separation is not cosmetic: the two are read by
    /// callers whose cost of being wrong differs by orders of magnitude. Routing to the
    /// heavy lane is a conservative guess that costs one slot and is corrected by the
    /// row's own diff, so it takes `may_be_driven`. `run_stats_job`'s virtual-row arm
    /// installs a *permanent* `LineStats::Withheld`, which `answered()` and so is never
    /// re-asked, so it takes `is_driven` — conflating the two let one EMFILE blank the
    /// "Uncommitted changes" row's `+`/`-` on a repo that configures no textconv driver
    /// at all, until the working tree changed enough to move that row's content hash.
    driver_unknown: bool,
}

impl RowCostProbe {
    /// Measure a diff from the sizes its patch pass has already read.
    ///
    /// Free: `DiffFile::size` is filled in as libgit2 loads each blob, so this reads
    /// back what the pass just did rather than touching the odb again. Which is also why
    /// it must be taken AFTER the print — before it every size is zero, and
    /// `built_sizes_are_readable_once_the_patch_pass_has_run` pins that.
    ///
    /// **It takes the sizes rather than the diff, because "the diff the pass ran over"
    /// stopped being the caller's once the pass could be split.** A split pass loads
    /// every blob in the WORKERS' copies, so the caller's own deltas still read zero —
    /// which shipped, and reported a 1.3GB commit as `0 bytes … ceiling 1.0x` in the one
    /// log line `performance.md` §1 tells a reader to consult before starting. The
    /// diffstat's binary sizes had already been caught doing this and fixed; the report
    /// is the second consumer of the same fact and was missed.
    ///
    /// It answers the SIZES and nothing else: no driver is resolved here, so the row is
    /// recorded as `driver_unknown` — the reading that routes a row to the heavy lane
    /// rather than spawning a driver on the light one, so a value that escaped this
    /// reporting path into the costly test would err in the safe direction.
    pub fn from_built_sizes(sizes: &[(u64, u64)]) -> Self {
        let mut probe = Self {
            driver_unknown: true,
            ..Self::default()
        };
        for (old, new) in sizes {
            probe.charge_delta(old.saturating_add(*new));
        }
        probe
    }

    /// Charge one delta, both its sides already summed — the unit of work, since xdiff
    /// needs the pair.
    ///
    /// The one place the three size dimensions are accumulated, so the odb-header route
    /// and the built-sizes one cannot disagree about what `max_delta_bytes` counts.
    fn charge_delta(&mut self, bytes: u64) {
        self.deltas += 1;
        self.total_blob_bytes = self.total_blob_bytes.saturating_add(bytes);
        self.max_delta_bytes = self.max_delta_bytes.max(bytes);
    }

    /// The best speedup a per-delta parallel patch pass could reach on this row. `1.0`
    /// when one delta holds everything, which is the case worth knowing before starting.
    ///
    /// **The largest delta is the floor.** That pass is per-delta and libgit2 emits a
    /// delta's rows only once it has computed the whole patch (measured: the first line
    /// of a 900k-line single-file diff arrives at 1.000s of a 1.07s print), so one file
    /// cannot be split across threads however many there are — and `total / max` is the
    /// best an unlimited number of them could reach.
    ///
    /// It is the number to decide by, and it is not the thread count. On the repo this
    /// came from, commits whose builds take a minute have ceilings of **1.0 to 3.7**:
    /// one 435MB blob against a 1.2GB commit is 1.4, and a single-file 92MB one is
    /// exactly 1.0.
    pub fn parallel_ceiling(&self) -> f64 {
        parallel_ceiling(self.total_blob_bytes, self.max_delta_bytes)
    }

    /// Did a driver certainly match a changed path?
    ///
    /// The strict reading, for the caller whose answer is permanent.
    pub const fn is_driven(&self) -> bool {
        self.driven
    }

    /// Might this row spawn a driver — including "the resolution failed, so we cannot
    /// say"?
    ///
    /// The loose reading, for the caller that can afford to be wrong. A resolution that
    /// failed is not remembered, so the build that follows re-resolves and succeeds —
    /// spawning a driver per side on the light lane and the top-priority stats tier,
    /// exactly what `driven` exists to keep off both. Being wrong here costs one
    /// heavy-lane slot.
    pub const fn may_be_driven(&self) -> bool {
        self.driven || self.driver_unknown
    }

    /// The `, textconv` suffix the two defer logs print, or nothing. Beside the
    /// predicate rather than spelled out at both macros, where it no longer fits on the
    /// line and became a five-line block in each.
    pub const fn textconv_note(&self) -> &'static str {
        if self.may_be_driven() {
            ", textconv"
        } else {
            ""
        }
    }
}

/// Measure an already-built diff from the odb headers, inflating nothing. See
/// `RowCostProbe`.
///
/// Shared by both ways a row gets measured — before its diff exists (`probe_row_cost`,
/// where the point is to decide *without* building) and while it is being built
/// (`measured_row_diff`) — so the two can never threshold on differently-computed bytes.
/// The third reader of those sizes, the finished build's own report, takes them off the
/// pass it just ran (`RowCostProbe::from_built_sizes`) and thresholds on nothing.
pub(super) fn probe_deltas(
    repo: &Repository,
    diff: &git2::Diff<'_>,
    tc: Option<&Textconv>,
) -> Result<RowCostProbe, git2::Error> {
    let odb = repo.odb()?;
    let mut probe = RowCostProbe::default();
    // Once for the whole diff, not once per delta — see `Textconv::resolved`. A repo
    // with no drivers answers `is_empty` here and asks nothing per file, which is the
    // case every repo that uses none of this was paying a mutex per delta for.
    let resolved = tc.map(|tc| tc.resolved(repo));
    // A config read that FAILED answers an empty map, which is indistinguishable from
    // "this repo configures no drivers" — so it is reported as its own dimension rather
    // than as `driven`. `may_be_driven` is what routes the row to the heavy lane, so
    // the conservative verdict is unchanged; what it no longer does is reach the one
    // caller that reads `driven` as a permanent answer. See `RowCostProbe`.
    probe.driver_unknown = resolved.as_ref().is_some_and(|r| r.failed);
    let resolved = resolved.filter(|r| !r.is_empty());
    for delta in diff.deltas() {
        if !probe.driven
            && let Some(resolved) = resolved.as_ref()
        {
            // Both sides, and the attribute lookup's own failure is the config read's
            // failure by another route — it says nothing about whether a driver applies.
            for side in [true, false] {
                match resolved.driver_for(repo, side_path_bytes(&delta, side)) {
                    textconv::DriverLookup::Driver(_) => probe.driven = true,
                    textconv::DriverLookup::Failed => probe.driver_unknown = true,
                    textconv::DriverLookup::None => {}
                }
            }
        }
        let mut bytes: u64 = 0;
        for file in [delta.old_file(), delta.new_file()] {
            // A side whose blob is not in the odb — the worktree side of the uncommitted
            // row, a modified file's as much as an untracked one's — is read off the
            // disk, and its `stat` size is on the delta already. Charged, or that side
            // is built on the ordinary lane as though it were free. An absent side (an
            // add's old one, a delete's new one) has size 0 either way.
            let id = file.id();
            let size = if id.is_zero() {
                file.size()
            } else {
                odb.read_header(id)
                    .map_or_else(|_| file.size(), |(size, _)| size as u64)
            };
            bytes = bytes.saturating_add(size);
        }
        probe.charge_delta(bytes);
    }
    Ok(probe)
}

/// Measure `scope`'s diff without building it. See `RowCostProbe`.
///
/// For the caller deciding whether to build at all — it stops at the raw diff and never
/// runs `detect_similar`. A caller that is going to build the diff regardless wants
/// `measured_row_diff`, which gets the same measurement off the diff it already has.
pub fn probe_row_cost(
    repo: &Repository,
    scope: &RowScope,
    settings: DiffSettings,
    tc: Option<&Textconv>,
) -> Result<RowCostProbe, git2::Error> {
    let mut opts = scoped_diff_opts(settings, &scope.paths);
    let diff = source_diff(repo, scope, settings, &mut opts)?;
    probe_deltas(repo, &diff, tc)
}

/// A row's diff, built once through the shared pipeline, together with what reaching it
/// cost.
///
/// The stats worker asks a row two questions — "is this too expensive to finish?" and
/// "what are its numbers?" — and one diff answers both. Asking them separately meant
/// `probe_row_cost` and `commit_stats` each ran `source_diff`, so every `FilesAndLines`
/// row paid two tree-to-tree walks where one does, on the pool's top-priority tier and
/// on every repo — including the ordinary ones where the cost guard never fires, so the
/// second walk bought nothing at all.
pub struct MeasuredDiff<'r> {
    diff: git2::Diff<'r>,
    /// What the build read, measured before the rename post-pass — see `RowCostProbe`
    /// for why that ordering is required rather than incidental.
    pub cost: RowCostProbe,
}

impl MeasuredDiff<'_> {
    /// This row's commit-list numbers. The same diff and the same pipeline
    /// `commit_stats` runs, so the two cannot disagree; `commit_stats` is now this
    /// without the measurement.
    pub fn stats(&self, want: StatsWant) -> Result<CommitStats, git2::Error> {
        stats_of(&self.diff, want)
    }
}

/// Build a row's diff through the shared pipeline, measuring it on the way. See
/// `MeasuredDiff`.
pub fn measured_row_diff<'r>(
    repo: &'r Repository,
    scope: &RowScope,
    settings: DiffSettings,
    tc: Option<&Textconv>,
) -> Result<MeasuredDiff<'r>, git2::Error> {
    let (diff, cost) = scoped_diff_with(
        repo,
        settings,
        &scope.paths,
        |repo, opts| source_diff(repo, scope, settings, opts),
        |repo, diff| probe_deltas(repo, diff, tc),
    )?;
    Ok(MeasuredDiff { diff, cost: cost? })
}

/// The best speedup a per-delta parallel patch pass could reach over `total` bytes
/// whose largest single delta is `max_delta`: `total / max_delta`, at least 1.0, and
/// 1.0 when nothing was measured. One definition for the probe (`RowCostProbe`) and the
/// prefetch's stored measurement (`prefetch::RowCost`), which both decide by it.
pub fn parallel_ceiling(total: u64, max_delta: u64) -> f64 {
    if max_delta == 0 {
        return 1.0;
    }
    #[expect(
        clippy::cast_precision_loss,
        reason = "a ratio compared against thresholds and logged; the inputs are byte counts"
    )]
    let ceiling = total as f64 / max_delta as f64;
    ceiling.max(1.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::convert::tests::{commit_two_zips, driven_repo};
    use crate::diff::patch::delta_sizes;
    use crate::diff::tests::{CONV, base_settings, conv_settings, everything_repo, stats_settings};
    use crate::diff::{
        BuildEnv, DiffRows, DiffSource, append_diff_body, commit_parent_diff, commit_stats,
        scoped_diff,
    };

    /// The ceiling is what §1 of the performance plan is gated on, so its arithmetic is
    /// pinned rather than eyeballed off a log line. It answers "how much could
    /// parallelising the patch pass across deltas ever buy", and the answer is set by
    /// the LARGEST delta, not by the thread count.
    #[test]
    fn the_parallel_ceiling_is_set_by_the_largest_delta() {
        let of = |total_blob_bytes, max_delta_bytes| {
            RowCostProbe {
                total_blob_bytes,
                max_delta_bytes,
                ..RowCostProbe::default()
            }
            .parallel_ceiling()
        };
        // One file holding everything: threads buy nothing at all, which is the case
        // worth knowing before starting a project.
        assert!((of(200, 200) - 1.0).abs() < 1e-9);
        // Evenly spread over four: four threads could reach 4x.
        assert!((of(400, 100) - 4.0).abs() < 1e-9);
        // The real shape from the repo this came from — a 435MB blob (both sides) in a
        // 2.49GB commit of 16 files. Nowhere near the eight workers available.
        assert!((of(2_491_331_863, 871_878_346) - 2.857).abs() < 0.001);
        // An empty diff has no bytes to divide; it must not be a division by zero.
        assert!((of(0, 0) - 1.0).abs() < 1e-9);
    }

    /// `DiffFile::size` is only filled in as libgit2 loads each blob, so the summary is
    /// meaningless before the patch pass and correct after it — which is why
    /// `build_diff_data` takes it where it does.
    ///
    /// And it must report what the odb-header route reports for the same diff. The two
    /// were separate types measuring the same three quantities, and `max` meant a
    /// different thing in each; they are one type so that cannot recur, and this is what
    /// says so.
    #[test]
    fn built_sizes_are_readable_once_the_patch_pass_has_run() {
        let (_d, repo, oid) = everything_repo();
        let scope = RowScope::new(DiffSource::Commit(oid));
        let s = base_settings();
        let diff = scoped_diff(&repo, s, &scope.paths, |r, o| {
            commit_parent_diff(r, &r.find_commit(oid)?, Some(o))
        })
        .expect("the fixture diffs");

        assert_eq!(
            RowCostProbe::from_built_sizes(&delta_sizes(&diff)).total_blob_bytes,
            0,
            "control: before the pass every size is zero, which is why it is taken after"
        );
        let mut rows = DiffRows::new(Vec::new());
        let mut files = Vec::new();
        let pass = append_diff_body(
            &mut rows,
            &mut files,
            &repo,
            &scope,
            &diff,
            s,
            BuildEnv::of(None),
        );

        // What the PASS read — which is what the slow-build report is built from, and
        // is not the same thing as this thread's diff once the pass can be split.
        let bytes = RowCostProbe::from_built_sizes(&pass.sizes);
        assert_eq!(bytes.deltas, files.len());
        assert!(bytes.total_blob_bytes > 0 && bytes.max_delta_bytes > 0);
        assert!(bytes.max_delta_bytes <= bytes.total_blob_bytes);
        assert!(bytes.parallel_ceiling() >= 1.0);

        let probed = probe_deltas(&repo, &diff, None).expect("the fixture's headers read");
        assert_eq!(
            (
                probed.total_blob_bytes,
                probed.max_delta_bytes,
                probed.deltas
            ),
            (bytes.total_blob_bytes, bytes.max_delta_bytes, bytes.deltas),
            "the odb headers and the pass's own sizes measure the same diff"
        );
    }

    /// The cost probe charges an untracked file's size: it has no odb blob for the
    /// header read every other delta is charged through.
    #[test]
    fn the_cost_probe_charges_untracked_content() {
        use crate::test_repo::{commit_file, temp_repo};
        let (_d, repo) = temp_repo();
        commit_file(&repo, "a.txt", "1\n", "base");
        std::fs::write(
            repo.workdir().unwrap().join("dump.sql"),
            vec![b'x'; 300_000],
        )
        .unwrap();
        let probe = probe_row_cost(
            &repo,
            &RowScope::new(DiffSource::Uncommitted),
            base_settings(),
            None,
        )
        .unwrap();
        assert!(probe.total_blob_bytes >= 300_000, "{probe:?}");
    }

    /// The same rule for a MODIFIED tracked file: its worktree side is not in the odb
    /// either, and used to be charged nothing — half a big file's real cost.
    #[test]
    fn the_cost_probe_charges_a_modified_files_worktree_side() {
        use crate::test_repo::{commit_file, temp_repo};
        let (_d, repo) = temp_repo();
        commit_file(&repo, "big.txt", &"x".repeat(300_000), "base");
        std::fs::write(repo.workdir().unwrap().join("big.txt"), "y".repeat(300_000)).unwrap();
        let probe = probe_row_cost(
            &repo,
            &RowScope::new(DiffSource::Uncommitted),
            base_settings(),
            None,
        )
        .unwrap();
        assert!(probe.total_blob_bytes >= 600_000, "{probe:?}");
    }

    /// The whole point of the probe: cost tracks BYTES READ, not patch size. A one-line
    /// change inside a large file must report that file, or the guard it feeds would
    /// wave through exactly the rows that pin a core for seconds.
    #[test]
    fn probe_reports_the_blob_not_the_patch() {
        use crate::test_repo::{commit_file, temp_repo};
        let (_d, repo) = temp_repo();
        let big = "x".repeat(200_000);
        commit_file(&repo, "big.txt", &format!("head\n{big}\n"), "base");
        let oid = commit_file(&repo, "big.txt", &format!("HEAD\n{big}\n"), "one line");

        let got = probe_row_cost(
            &repo,
            &RowScope::new(DiffSource::Commit(oid)),
            base_settings(),
            None,
        )
        .unwrap();
        assert!(
            got.max_delta_bytes > 400_000,
            "a 1-line patch over a 200KB blob must report the blob, both sides of it \
             — the delta is the unit: {got:?}"
        );
        assert_eq!(
            got.total_blob_bytes, got.max_delta_bytes,
            "one delta holds everything, so there is nothing a parallel pass could \
             split: {got:?}"
        );
        assert!((got.parallel_ceiling() - 1.0).abs() < 1e-9, "{got:?}");
        assert_eq!(got.deltas, 1);
    }

    /// Total and max are different dimensions, and the total is the one the guard uses:
    /// many medium files have a small maximum and a large total, which is the shape a
    /// max-only guard waved through at 5.6s a row.
    #[test]
    fn probe_totals_across_files_not_just_the_largest() {
        use crate::test_repo::{commit_index, stage, temp_repo, write_file};
        let (_d, repo) = temp_repo();
        for i in 0..5 {
            write_file(&repo, &format!("f{i}.txt"), &"x".repeat(10_000));
            stage(&repo, &format!("f{i}.txt"));
        }
        let mut index = repo.index().unwrap();
        let oid = commit_index(&repo, &mut index, "five files");

        let got = probe_row_cost(
            &repo,
            &RowScope::new(DiffSource::Commit(oid)),
            base_settings(),
            None,
        )
        .unwrap();
        assert_eq!(got.deltas, 5);
        assert!(
            got.total_blob_bytes >= 5 * got.max_delta_bytes,
            "five equal files must total ~5x the largest: {got:?}"
        );
        assert!(
            (got.parallel_ceiling() - 5.0).abs() < 1e-9,
            "and five equal deltas are exactly what five threads could split: {got:?}"
        );
    }

    /// An added file has no old side, and a zero oid must not be looked up as if it
    /// were an object — the add's own blob is still what the row costs.
    #[test]
    fn probe_handles_a_one_sided_delta() {
        use crate::test_repo::{commit_file, temp_repo};
        let (_d, repo) = temp_repo();
        commit_file(&repo, "keep.txt", "k\n", "base");
        let oid = commit_file(&repo, "added.txt", "one\ntwo\n", "add");

        let got = probe_row_cost(
            &repo,
            &RowScope::new(DiffSource::Commit(oid)),
            base_settings(),
            None,
        )
        .unwrap();
        assert_eq!(got.total_blob_bytes, "one\ntwo\n".len() as u64);
        assert_eq!(
            got.max_delta_bytes, got.total_blob_bytes,
            "only one side exists"
        );
    }

    /// Measuring a row on the way in must not change what it counts.
    ///
    /// The stats worker builds one diff and asks it both questions, so `MeasuredDiff`
    /// takes the measurement between the build and `detect_similar`. Slipping it after
    /// the post-pass would still compile and still measure *something* — a rename
    /// coalesced into one entry, its two blobs counted once — while quietly costing the
    /// blob reads the guard exists to avoid. Pinned over the fixture holding a rename, a
    /// binary and a mode-only change, under both `detect_renames` settings.
    #[test]
    fn measuring_a_row_does_not_change_the_numbers_it_reports() {
        let (_d, repo, oid) = everything_repo();
        for detect_renames in [false, true] {
            let s = stats_settings(detect_renames);
            let scope = RowScope::new(DiffSource::Commit(oid));
            let measured = measured_row_diff(&repo, &scope, s, None).unwrap();
            for want in [StatsWant::FilesOnly, StatsWant::FilesAndLines] {
                assert_eq!(
                    measured.stats(want).unwrap(),
                    commit_stats(&repo, &scope, s, want).unwrap(),
                    "{want:?}, detect_renames = {detect_renames}"
                );
            }
            // And the measurement is the same one the un-built path reports, or the
            // guard would threshold on two different numbers depending on which
            // caller reached the row first.
            assert_eq!(
                measured.cost,
                probe_row_cost(&repo, &scope, s, None).unwrap(),
                "detect_renames = {detect_renames}"
            );
        }
    }

    /// A driven row is expensive for a reason byte-thresholding cannot see, so the
    /// probe says so — the one bit both costly tests (`run_stats_job`, `warm_row`)
    /// read.
    #[test]
    fn the_probe_reports_a_driven_row() {
        let (_t, repo, _) = driven_repo(CONV);
        let head = commit_two_zips(&repo);
        let scope = RowScope::new(DiffSource::Commit(head));
        let tc = Textconv::new();
        assert!(
            probe_row_cost(&repo, &scope, conv_settings(), Some(&tc))
                .unwrap()
                .is_driven()
        );
        assert!(
            !probe_row_cost(&repo, &scope, base_settings(), None)
                .unwrap()
                .is_driven(),
            "with textconv off no row is driven"
        );
        // And the measurement taken on the diff the stats path builds anyway agrees.
        assert!(
            measured_row_diff(&repo, &scope, conv_settings(), Some(&tc))
                .unwrap()
                .cost
                .is_driven()
        );
    }
}
