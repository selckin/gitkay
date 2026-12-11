//! The patch pass: the rows of every delta's patch, written into a build's `DiffRows`,
//! and the counts `FileEntry` carries for them — either sequentially, streaming
//! `Diff::print`, or split across threads for the build a reader is waiting on.
//!
//! See **Startup & timing** in AGENTS.md for why the split exists and what gates it.

use std::collections::HashSet;
use std::num::NonZeroU32;

use git2::Repository;

use super::convert::{
    ConvertCtx, DEFAULT_PREFIXES, DeltaDrivers, DeltaModes, HeaderOf, Substitution, delta_modes,
    delta_path, emit_converted, header_prefixes, modes_from_header, move_to_end, side_path_bytes,
};
use super::{
    BuildEnv, DETECT_SIMILAR_COST, DiffLine, DiffRows, DiffSettings, DiffSource, FileEntry,
    LineKind, RowScope, RowsPart, SLOW_DETECT_SIMILAR, STAT_WIDTH, build_limits, delta_path_bytes,
    detect_similar, probe_deltas, scoped_diff_opts, source_diff,
};
use crate::diffstat;
use crate::mem;
use crate::textconv;

/// Which deltas `DiffSettings::hide_deleted` drops from the pane, indexed like the
/// diff's deltas (and so like `files`). Hidden = `Deleted`, and no OTHER delta carries
/// its path: libgit2 splits a typechange into a delete and an add sharing one path
/// (gitkay never sets `include_typechange`), and hiding that delete would make a
/// symlink↔file change read as a new file.
///
/// Computed once per build and read by every emit site, so the sequential pass, the
/// split pass and the textconv sweep cannot disagree about which file is hidden.
pub(super) fn hidden_deletions(diff: &git2::Diff<'_>, settings: DiffSettings) -> Vec<bool> {
    if !settings.hide_deleted {
        return vec![false; diff.deltas().len()];
    }
    let mut carried: std::collections::HashMap<&[u8], usize> = std::collections::HashMap::new();
    for d in diff.deltas() {
        *carried.entry(delta_path_bytes(&d)).or_default() += 1;
    }
    diff.deltas()
        .map(|d| {
            d.status() == git2::Delta::Deleted && carried.get(delta_path_bytes(&d)) == Some(&1)
        })
        .collect()
}

/// The counting half of `push_patch_line`: what a row adds to its file's entry. Its
/// own function so a hidden delta (`hidden_deletions`) is counted exactly as a shown
/// one is, without a row being written.
const fn count_patch_line(files: &mut [FileEntry], file_idx: Option<usize>, origin: char) {
    let Some(fi) = file_idx else { return };
    match origin {
        '+' => files[fi].additions += 1,
        '-' => files[fi].deletions += 1,
        // libgit2's binary marker. Recorded rather than merely rendered, so the
        // highlighter can skip the file (see `FileEntry::is_binary`).
        'B' => files[fi].is_binary = true,
        _ => {}
    }
}

/// One patch row, pushed exactly as libgit2 handed it over.
///
/// Split out of `append_diff_body`'s print callback so the CONVERTED patch of a
/// textconv-driven delta can be driven through the same closure — the whole point of
/// the substitution being a substitution rather than a second renderer: the converted
/// rows are ordinary `Add`/`Del`/`Context` lines carrying git's own line numbers, so
/// the scroll anchor, the hunk headers and the sidebar all work with no knowledge of
/// any of it.
pub(super) fn push_patch_line(
    lines: &mut DiffRows,
    files: &mut [FileEntry],
    file_idx: Option<usize>,
    line: &git2::DiffLine<'_>,
) {
    count_patch_line(files, file_idx, line.origin());
    let kind = match line.origin() {
        '+' => LineKind::Add,
        '-' => LineKind::Del,
        'H' => LineKind::Hunk,
        // The file-header block; per-piece FileMeta/FileName refinement below.
        'F' => LineKind::FileMeta,
        // Everything else (context ' ', binary/EOF markers — the binary one counted
        // above) is plain context.
        // Classify from origin codes only — sniffing the TEXT here would
        // misclassify code lines that happen to start with "diff "/"@@".
        _ => LineKind::Context,
    };
    let prefix = match line.origin() {
        '+' => "+",
        '-' => "-",
        _ => "",
    };
    // Line numbers are recorded for real patch rows only, and the filter is
    // on the ORIGIN char rather than on `kind`. git2 reports a number on its
    // EOF markers too — `\ No newline at end of file` arrives as origin '<'
    // carrying the number of the line it annotates (measured, not assumed) —
    // and the `_ =>` arm above has already folded those origins into
    // LineKind::Context, so by the time only the kind is left the
    // information needed to exclude them is gone.
    let (old_lineno, new_lineno) = match line.origin() {
        '+' | '-' | ' ' => (
            line.old_lineno().and_then(NonZeroU32::new),
            line.new_lineno().and_then(NonZeroU32::new),
        ),
        _ => (None, None),
    };
    // Lossy: legacy-encoded (e.g. Latin-1) content must render with
    // replacement chars, not as blank rows (from_utf8().unwrap_or("")
    // would also make distinct working-tree states hash identically).
    let content = String::from_utf8_lossy(line.content());
    // git2 delivers a multi-line file header (origin FILE_HDR) as ONE line
    // with embedded newlines; split it so every row is exactly one
    // visual line — the row-virtualized render allocates a fixed row height
    // per line, so a multi-line entry would draw over the lines below it.
    for piece in content.trim_end_matches('\n').split('\n') {
        // Within the header block, the `---`/`+++` file-name lines get their
        // own (brighter) kind; the rest (diff --git, index, mode, rename
        // from/to) stay dim FileMeta.
        let piece_kind = if kind == LineKind::FileMeta
            && (piece.starts_with("--- ") || piece.starts_with("+++ "))
        {
            LineKind::FileName
        } else {
            kind
        };
        // A content row is always a single piece — git splits the patch on
        // newlines — so the per-piece loop only ever multiplies header rows,
        // which carry no numbers anyway.
        lines.push_parts(piece_kind, old_lineno, new_lineno, &[prefix, piece]);
    }
}

/// One delta's patch, written the way every pass writes it: the sequential print, a
/// split worker, and the textconv sweep.
///
/// The per-delta rules used to be spelled out at each of those sites — where the
/// entry's `diff_line_idx` points, the back-filled `new_blob`, and the hide rule
/// (`hidden_deletions`: count every row, keep none) — and the split pass's copy is
/// where a rule goes missing without a test noticing, since it runs only for builds
/// large enough to split. The generators stay two, deliberately: the sequential pass
/// streams `Diff::print`, where `Patch::from_diff` would hold every line of a delta in
/// libgit2 before printing one (`patch_generated_line_cb`), ~60 B a line on a
/// single-delta diff that cannot split anyway.
///
/// Progress is left to the generators, which report a file at different moments for a
/// reason: a split worker names its delta before `Patch::from_diff`, which is where
/// its time goes; the stream names one at its header.
#[derive(Clone, Copy)]
pub(super) struct DeltaEmit {
    /// The delta's entry in `files`; `None` for rows no entry owns.
    fi: Option<usize>,
    hidden: bool,
}

impl DeltaEmit {
    /// Rows before any delta's header — none in a well-formed patch — belong to no entry.
    pub(super) const NONE: Self = Self {
        fi: None,
        hidden: false,
    };

    /// Open a delta at its file header, before the header row is written.
    ///
    /// Only a delta that prints a header is begun, on both generators: one whose every
    /// hunk an option suppressed prints nothing, keeps `diff_line_idx: None`, and is
    /// the sweep's to convert if it is driven.
    pub(super) fn begin(
        rows: &DiffRows,
        files: &mut [FileEntry],
        fi: Option<usize>,
        hidden: &[bool],
        delta: &git2::DiffDelta<'_>,
    ) -> Self {
        let hidden = fi.is_some_and(|fi| hidden[fi]);
        if let Some(entry) = fi.map(|fi| &mut files[fi]) {
            // A hidden delta writes no rows, so it gives its entry no body.
            if !hidden {
                entry.diff_line_idx = Some(rows.len());
            }
            // An untracked file's id exists only once its content has been read, which
            // is what printing it just did — the entry was built before.
            if entry.new_blob.is_none() {
                entry.new_blob = Some(delta.new_file().id()).filter(|id| !id.is_zero());
            }
        }
        Self { fi, hidden }
    }

    /// A delta the sweep converts: it printed no header, so nothing was begun, and the
    /// conversion sets `diff_line_idx` itself where its synthesized header begins.
    pub(super) const fn headless(fi: usize, hidden: bool) -> Self {
        Self {
            fi: Some(fi),
            hidden,
        }
    }

    /// One of libgit2's rows for this delta: counted always, kept unless hidden.
    pub(super) fn line(
        self,
        rows: &mut DiffRows,
        files: &mut [FileEntry],
        line: &git2::DiffLine<'_>,
    ) {
        if self.hidden {
            count_patch_line(files, self.fi, line.origin());
        } else {
            push_patch_line(rows, files, self.fi, line);
        }
    }

    /// Rows this delta writes itself rather than through `line` — a textconv
    /// conversion. A hidden delta still writes them, since their counts are the file's
    /// (the diffstat and the sidebar promise the converted numbers), and then gives
    /// back every row, the text and the widest-row measure with them; the counts stay
    /// on its entry and the entry stays bodyless.
    pub(super) fn write<T>(
        self,
        rows: &mut DiffRows,
        files: &mut [FileEntry],
        f: impl FnOnce(&mut DiffRows, &mut [FileEntry]) -> T,
    ) -> T {
        let mark = self.hidden.then(|| rows.mark());
        let out = f(rows, files);
        if let Some(mark) = mark {
            rows.rewind(mark);
            if let Some(fi) = self.fi {
                files[fi].diff_line_idx = None;
            }
        }
        out
    }

    /// Whether this delta's rows are kept, i.e. whether it gave its entry a body.
    pub(super) const fn shown(self) -> bool {
        !self.hidden
    }
}

/// Append a git2 diff (per-file stats, the optional diffstat block, then the patch
/// body) onto an already-started `lines`/`files` pair. The caller pushes whatever
/// header lines it wants first; everything from here on is identical for a commit
/// diff and a working-tree/index diff.
///
/// Returns whether any `diff.<driver>.textconv` FAILED — see `DiffData::textconv_failed`.
pub(super) fn append_diff_body(
    lines: &mut DiffRows,
    files: &mut Vec<FileEntry>,
    repo: &Repository,
    scope: &RowScope,
    diff: &git2::Diff,
    settings: DiffSettings,
    env: BuildEnv<'_>,
) -> PatchPass {
    let tc = env.tc;
    let source = scope.source;
    // Collect file stats. `FileEntry::path_bytes` is the identity key for matching
    // patch lines back to their file below — `files[i].path` is a lossy display
    // string, so two non-UTF-8 names could share one and collide.
    for delta in diff.deltas() {
        let bytes = delta_path_bytes(&delta);
        let old_bytes = match delta.status() {
            git2::Delta::Renamed | git2::Delta::Copied => delta
                .old_file()
                .path_bytes()
                .filter(|old| *old != bytes)
                .map(<[u8]>::to_vec),
            _ => None,
        };
        files.push(FileEntry {
            path: String::from_utf8_lossy(bytes).into_owned(),
            old_path: old_bytes
                .as_deref()
                .map(|old| String::from_utf8_lossy(old).into_owned()),
            path_bytes: bytes.to_vec(),
            old_path_bytes: old_bytes,
            status: delta.status(),
            is_binary: false,
            is_converted: false,
            new_blob: Some(delta.new_file().id()).filter(|id| !id.is_zero()),
            additions: 0,
            deletions: 0,
            diff_line_idx: None,
        });
    }
    // Which deltas `hide_deleted` drops — see `hidden_deletions`. Every emit site below
    // reads this one answer.
    let hidden = hidden_deletions(diff, settings);

    // Which driver applies to each SIDE of each delta (by index, which is `files`'
    // index too). Resolved once here rather than per printed line: the attribute lookup
    // is cheap but the print callback fires per row.
    //
    // The driver map itself is taken once for the whole diff (`Textconv::resolved`)
    // rather than per lookup, and the empty case short-circuits the whole vector — on
    // an ordinary repo, which configures no driver at all, this is one mutex
    // acquisition per diff instead of one per delta on every one of up to sixteen
    // diff-building threads.
    let resolved = tc.map(|tc| tc.resolved(repo));
    // An attribute lookup that FAILED is the second half of `Resolved::failed`, and it
    // has to travel the same way: `.ok()` folded it into "this path has no driver", so
    // the identical transient condition (an EMFILE while eight workers open handles, an
    // EIO on `.gitattributes`, a momentarily unreadable index) produced an
    // ordinary-looking all-raw diff that `worth_persisting` accepted — `Binary files …
    // differ` written to `~/.cache/gitkay/diffs` under a key that does not move, and so
    // served on every later launch with the driver installed and working.
    let mut lookup_failed = false;
    let mut drivers: Vec<DeltaDrivers> = Vec::new();
    // A plain loop, not `.map().collect()`: the accumulators below are a second output
    // of this pass, and hiding them in an iterator adapter makes the closure
    // side-effecting for a reader who has every reason to assume it is not.
    if let Some(r) = resolved.as_ref().filter(|r| !r.is_empty()) {
        // The per-driver facts THIS build needs, taken once each and shared by every
        // delta that names the driver. Both are properties of the driver rather than of
        // a delta — the `stat(2)` behind `script_stamp`, and the refdb hit plus
        // commit-object load behind the notes cache's validity — and both used to be
        // re-derived per SIDE of every driven delta, so a commit touching fifty
        // archives paid each of them a hundred times for one unchanging answer.
        //
        // Lazily, keyed by driver name: a repo that configures a `*.zip` driver but
        // whose commit touches only `.rs` files must still pay nothing, which an eager
        // pass over the whole map would not honour.
        let mut facts: std::collections::HashMap<String, std::sync::Arc<textconv::DriverFacts>> =
            std::collections::HashMap::new();
        let mut run_for = |lookup: textconv::DriverLookup| {
            let driver = lookup.driver()?;
            let facts =
                std::sync::Arc::clone(facts.entry(driver.name.clone()).or_insert_with(|| {
                    std::sync::Arc::new(textconv::DriverFacts::of(repo, &driver))
                }));
            Some(textconv::DriverRun { driver, facts })
        };
        for d in diff.deltas() {
            let (old, new) = (
                r.driver_for(repo, side_path_bytes(&d, false)),
                r.driver_for(repo, side_path_bytes(&d, true)),
            );
            lookup_failed |= old.failed() || new.failed();
            drivers.push(DeltaDrivers {
                old: run_for(old),
                new: run_for(new),
            });
        }
    }
    let driver_at = |i: usize| drivers.get(i).filter(|d| d.any());

    // Stats — the diffstat block (per-file list + summary) plus its trailing blank,
    // suppressed when show_stats is off.
    //
    // RESERVED here and written after the patch pass, because the block is drawn above
    // the patch but counts what that pass finds. It used to come from `Diff::stats`,
    // which is a whole second generation of every patch — 960ms beside the 1.0s the
    // pass we keep costs, i.e. 38% of every build, thrown away for a few rows. The
    // counts are already accumulating in `files`; only the formatting was ever bought
    // with that pass, and `diffstat` is the port of it.
    //
    // One row per delta plus the summary, which is what libgit2 prints and what
    // `diffstat::block` returns — so the reservation is exact and every
    // `diff_line_idx` the print records below is already correct.
    let stats_at = settings.show_stats.then(|| {
        let at = lines.len();
        lines.reserve_blank(files.len() + 1, LineKind::Stat);
        lines.push(DiffLine::new("", LineKind::Blank));
        at
    });

    // Patch — track which delta we're in.
    let mut current_file_idx: Option<usize> = None;
    let mut emit = DeltaEmit::NONE;
    // The delta being substituted, if any: its raw body is replaced, so every
    // further line of it is swallowed.
    let mut substituting = false;
    // Driven deltas that produced a file header at all. Anything left over is
    // emitted by the sweep below.
    let mut headed: HashSet<usize> = HashSet::new();
    // The path prefixes libgit2 used, captured off the first header it printed that
    // could be PARSED. One pair for the whole diff, because libgit2 has one
    // (`diff->opts.old_prefix`); the sweep needs them and has no header of its own to
    // read them off. `None` — every delta was swept, or every header held a path
    // libgit2 had to C-quote — falls back to `DEFAULT_PREFIXES`.
    let mut prefixes: Option<(String, String)> = None;
    let mut failed = false;
    // The delta count is the denominator the placeholder shows. `files` is one entry
    // per delta (built above), so this is the count libgit2 is about to walk.
    env.start_patch(files.len());

    // **The pass across threads, where that is both safe and worth it.** Every
    // condition is in `parallel_patch_workers`, and the attempt is allowed to fail: a
    // worker that cannot reproduce the delta list this build is rendering (or runs out
    // of chunk indices) returns nothing and the sequential pass below runs instead, which is the only answer that
    // cannot render the wrong file's rows. See `performance.md` §1.
    if let Some(patches) = parallel_patch_workers(
        repo,
        scope,
        env,
        (0..files.len()).any(|i| driver_at(i).is_some()),
        diff,
    )
    .and_then(|workers| {
        let patches = parallel_delta_patches(repo, scope, settings, env, diff, &hidden, workers);
        if patches.is_none() {
            // The line above already said the pass was being split, and it is about to
            // run sequentially instead — the same two-contradicting-lines shape
            // `diff_store::save` was changed to return a `bool` to avoid, arriving here
            // because a worker cannot always finish what the gate admitted. Silence
            // would be worse: the reader would see a split announced and a build that
            // took the sequential time, with nothing to connect them.
            log::debug!(
                "perf: abandoned the split over {} deltas — a worker could not reproduce \
                 this diff or ran out of chunk indices; building it sequentially",
                diff.deltas().len()
            );
        }
        patches
    }) {
        let sizes: Vec<(u64, u64)> = patches.iter().map(|p| p.sizes).collect();
        merge_delta_patches(lines, files, patches);
        finish_stats_block(lines, files, &sizes, stats_at);
        // The sweep below has nothing to do — it emits driven deltas the print never
        // headed, and this path only runs where nothing is driven. `failed` likewise
        // stays false: the one thing that could set it is a print error, and a worker
        // that hits one abandons the attempt rather than reporting a short diff.
        return PatchPass {
            failed: lookup_failed || resolved.is_some_and(|r| r.failed),
            sizes,
        };
    }

    let printed = diff.print(git2::DiffFormat::Patch, |delta, _hunk, line| {
        // The file header is BOTH the delta boundary and where a driven delta is
        // substituted, and the ordering is exact rather than lucky: `diff_print.c:604`
        // queues the header and flushes it at the first hunk or binary line, so a
        // delta's 'F' callback always precedes its body, and a delta that prints no
        // body prints no 'F' either. (`Patch::from_diff` is not usable as the header
        // source instead — git2 documents it as returning `Ok(None)` for a binary or
        // unchanged file, i.e. for precisely the files textconv exists to make
        // readable.)
        //
        // The boundary may NOT be "the path changed": libgit2 splits a typechange
        // into a delete and an add that share one path (`diff_generate.c`
        // `maybe_modified` — "if basic type of file changed, then split into delete
        // and add"), and folding those two into one entry swallows the second's body
        // and leaves the sweep to re-emit it at the end of the pane, under the wrong
        // file. Deltas print in order, so the search runs FORWARD from the last one
        // matched; the full scan behind it keeps a surprise ordering a rescan rather
        // than a mis-attributed file.
        if line.origin() == 'F' {
            let path = delta_path_bytes(&delta);
            // The delta boundary is also the only progress this pass can report: a
            // single file's patch generation is one libgit2 call with nothing inside
            // it to count, which is exactly the case (one huge blob) where the wait is
            // longest — so the NAME is reported alongside the count, and a build stuck
            // on one file at least says which.
            env.enter_file(path);
            let from = current_file_idx.map_or(0, |i| i + 1);
            current_file_idx = files
                .iter()
                .skip(from)
                .position(|f| f.path_bytes == path)
                .map(|i| i + from)
                .or_else(|| files.iter().position(|f| f.path_bytes == path));
            // A hidden delta still runs everything below — progress, `new_blob`, a
            // driver's conversion, whose counts are the file's — and keeps no row.
            emit = DeltaEmit::begin(lines, files, current_file_idx, &hidden, &delta);
            substituting = false;
            emit.line(lines, files, &line);
            let header = String::from_utf8_lossy(line.content());
            let driven = current_file_idx.filter(|fi| tc.is_some() && driver_at(*fi).is_some());
            // Read back off THIS delta's header, and only when something needs it:
            // until the diff-wide pair is captured, and for a driven delta, whose
            // synthesized filename lines must match the header they sit under. It costs
            // two path strings, and a vendored-tree commit is tens of thousands of
            // deltas.
            let own_prefixes = (prefixes.is_none() || driven.is_some())
                .then(|| {
                    let paths = (delta_path(&delta.old_file()), delta_path(&delta.new_file()));
                    header_prefixes(&header, &paths.0, &paths.1)
                        .map(|(old, new)| (old.to_owned(), new.to_owned()))
                })
                .flatten();
            // Latched only when a header really PARSED. `header_prefixes` cannot split a
            // C-quoted path, and storing its miss as the answer let one such file decide
            // the whole diff: every swept header then claimed `a/`/`b/` in a repo that
            // sets `diff.noprefix`, disagreeing with each of its neighbours.
            if prefixes.is_none() {
                prefixes.clone_from(&own_prefixes);
            }
            if let (Some(fi), Some(tc)) = (driven, tc)
                && let Some(drivers) = driver_at(fi)
            {
                headed.insert(fi);
                let ctx = ConvertCtx {
                    repo,
                    tc,
                    drivers: drivers.pair(),
                    // Free: the header this delta just printed states them, so the
                    // `--raw` pass — which is a second full patch generation over
                    // every delta, see `delta_modes` — is never run for a diff whose
                    // driven deltas all got one.
                    modes: modes_from_header(&header),
                    source,
                    settings,
                };
                // Its own header first (exact), the diff's captured pair when that path
                // had to be quoted — never a hardcoded default while a real answer is
                // in hand.
                let pair = own_prefixes
                    .as_ref()
                    .or(prefixes.as_ref())
                    .map_or(DEFAULT_PREFIXES, |(old, new)| (old.as_str(), new.as_str()));
                let header = HeaderOf::OnScreen { prefixes: pair };
                match emit.write(lines, files, |lines, files| {
                    emit_converted(lines, files, ctx, fi, &delta, header)
                }) {
                    Substitution::Done => substituting = true,
                    Substitution::Unconvertible => {}
                    Substitution::Failed => failed = true,
                }
            }
            return true;
        }
        if substituting {
            // Including the 'B' marker, which is why `FileEntry::is_binary` stays
            // FALSE for a converted file — the desired effect and not a side one:
            // `is_binary` is what removes a file from `highlight_ranges`, so a
            // converted zip now gets syntax highlighting, word-diff emphasis and a
            // missing-grammar report like any other text. It also matches git, which
            // stops treating a side as binary once a textconv applies.
            return true;
        }
        emit.line(lines, files, &line);
        true
    });
    if let Err(e) = printed {
        // A TRUNCATED diff, and it used to be reported as a success.
        // `git_diff_foreach` calls `git_patch_from_diff` per delta and breaks on the
        // first error, so one unreadable blob part-way through a commit (a pruned odb,
        // a partial clone, an EIO) ends the pass with some deltas rendered and the rest
        // simply absent. Left unflagged, `worth_persisting` accepted that and it was
        // written to `~/.cache/gitkay/diffs` under a key that never moves — served
        // short, silently, on every later launch, with no retry.
        //
        // The same reasoning as `emit_converted`'s rewind, applied to the print it is
        // nested inside: this is the other exit that could not set the flag.
        log::warn!("gitkay: error rendering diff patch: {e}");
        failed = true;
    }

    let sizes = delta_sizes(diff);
    finish_stats_block(lines, files, &sizes, stats_at);

    // The sweep. A delta whose hunks are ALL suppressed — by `ignore_ws`, or equally by
    // `ignore_blank_lines` — never flushes
    // its header (`should_force_header` is false), so the 'F' callback never fires and
    // there is nothing to hook — while git, converting first, would still show the
    // converted patch. Anything driven that the pass above never headed is emitted
    // here, under a header synthesized from the delta (`swept_header_lines`).
    //
    // It converts under the same mode check as the print pass — a delta that reaches
    // here is no more allowed to hand a symlink to a driver than one that did not —
    // but not from the same SOURCE: there is no header to read them off, so this is
    // the one caller that pays for `delta_modes`, and it is asked for only when the
    // sweep has something to convert.
    let sweeping: Vec<usize> = (0..drivers.len())
        .filter(|fi| driver_at(*fi).is_some() && !headed.contains(fi))
        .collect();
    if let (Some(tc), false) = (tc, sweeping.is_empty()) {
        let modes = delta_modes(diff);
        let prefixes = prefixes.unwrap_or_else(|| {
            let (old, new) = DEFAULT_PREFIXES;
            (old.to_owned(), new.to_owned())
        });
        // Which entries ended up with their patch at the TAIL of `lines`, so the
        // sidebar can be put in the order the pane draws. The sidebar renders `files`
        // in `diff.deltas()` order, and these were re-emitted after every delta the
        // print pass had already written — so without this a swept file is listed
        // above files whose patches are drawn above it, and "next file" walks them in
        // the opposite order to the list showing them.
        let mut swept = Vec::new();
        for fi in sweeping {
            let (Some(drivers), Some(delta)) = (driver_at(fi), diff.get_delta(fi)) else {
                continue;
            };
            let ctx = ConvertCtx {
                repo,
                tc,
                drivers: drivers.pair(),
                modes: modes.get(fi).copied().unwrap_or(DeltaModes::Unknown),
                source,
                settings,
            };
            let header = HeaderOf::Missing {
                prefixes: (&prefixes.0, &prefixes.1),
            };
            // `diff_line_idx` is `emit_converted`'s to set and to take back — it means
            // exactly "this call wrote rows", which only that function knows. A hidden
            // delta converts for its counts and gives its rows back, as in the print
            // pass; it wrote nothing, so it is not moved to the end either. (Never
            // reached today: a deletion's modes differ, which makes libgit2 print its
            // header whatever an option suppressed — `should_force_header` — so a hidden
            // deletion is always converted in the print pass. Kept, rather than assumed,
            // because that is libgit2's rule and not ours.)
            let emit = DeltaEmit::headless(fi, hidden[fi]);
            match emit.write(lines, files, |lines, files| {
                emit_converted(lines, files, ctx, fi, &delta, header)
            }) {
                Substitution::Done if emit.shown() => swept.push(fi),
                Substitution::Done | Substitution::Unconvertible => {}
                Substitution::Failed => failed = true,
            }
        }
        move_to_end(files, &swept);
    }
    // A driver map that could not be READ is not a repo with no drivers, and the
    // difference has to reach the diff: an empty map drives nothing, so without this
    // the all-raw result looks like an ordinary diff of an ordinary repo and is written
    // to `~/.cache/gitkay/diffs` under a key that does not move. It is the same
    // transient-failure-served-for-weeks outcome a failed CONVERSION is refused for,
    // arriving one step earlier.
    PatchPass {
        failed: failed || lookup_failed || resolved.is_some_and(|r| r.failed),
        sizes,
    }
}

/// Blob bytes below which the patch pass is not worth splitting across threads.
///
/// Each worker opens its own `Repository` and rebuilds the diff — git2's `Diff` is not
/// `Sync`, so there is nothing to share — which measured ~1.3ms apiece on a small repo.
/// Against a build of a few milliseconds that is the whole cost and none of the
/// benefit; against one of seconds it is noise. 64 MiB is ~3.5s of xdiff at the
/// ~55ms/MB the cost model uses, so the split only ever runs where there are seconds to
/// win.
const PARALLEL_PATCH_MIN_BYTES: u64 = 64 * 1024 * 1024;

/// Most threads one patch pass will split itself across.
///
/// The gain is bounded by `RowCostProbe::parallel_ceiling` — one delta cannot be split,
/// so a commit whose bytes sit in one blob gains nothing however many threads there are
/// — and the ceiling on a real repo of gigabyte blobs measured 1.0x to 3.7x. Eight is
/// past that with room, and is what the prefetch pool already allows itself.
const PARALLEL_PATCH_MAX_WORKERS: usize = 8;

/// One delta's patch, generated on a worker: the rows, and the counts `push_patch_line`
/// accumulated while building them.
pub(super) struct DeltaPatch {
    /// The rows, with what the worker's own `DiffRows` measured over them, so the merge
    /// appends rather than re-measuring — see `DiffRows::extend_measured`.
    part: RowsPart,
    entry: FileEntry,
    /// `(old, new)` blob sizes, which the diffstat block prints for a binary file.
    ///
    /// Read from the WORKER's delta, after its patch printed, because that is the only
    /// copy of this diff whose blobs were ever loaded — libgit2 fills these in as it
    /// reads them, so the main thread's delta still says `0 -> 0`. The oracle caught
    /// exactly that: `Bin 4 -> 5 bytes` against `Bin 0 -> 0 bytes`.
    sizes: (u64, u64),
}

/// May this build split its patch pass across threads, and into how many?
///
/// `None` — the usual answer — means the sequential pass. Every clause is a fact
/// already in hand rather than a fresh measurement, because this decision sits directly
/// in front of the pass it is deciding about.
fn parallel_patch_workers(
    repo: &Repository,
    scope: &RowScope,
    env: BuildEnv<'_>,
    driven: bool,
    diff: &git2::Diff<'_>,
) -> Option<usize> {
    // **Only the build a reader is waiting on** (`BuildEnv::tracked`, the foreground
    // load and nothing else), and for two reasons: the prefetch pool and the stats
    // column are ALREADY parallel across rows, so splitting one of their builds would
    // take cores from the other rows rather than from nobody, and it would multiply the
    // transient blob memory the heavy lane admits each row against.
    if !env.may_split {
        return None;
    }
    // A worker rebuilds this diff from `scope.source`, so the source has to be the same
    // thing twice. A commit and a range are trees, which are immutable; the working
    // tree and the index are not, and a rebuild that saw a different delta LIST would
    // attribute one file's rows to another.
    if !matches!(scope.source, DiffSource::Commit(_) | DiffSource::Range(_)) {
        return None;
    }
    // A driven delta is substituted mid-print from state the whole diff shares — the
    // prefixes captured off the first parseable header, the `headed` set the sweep
    // reads. All of that is sequential by construction, and a driven row is routed to
    // the heavy lane for a cost that is a subprocess rather than bytes anyway.
    if driven {
        return None;
    }
    // What a worker pays before it can generate anything: it rebuilds the diff, and the
    // rebuild runs `detect_similar` again. That is ~300ns on a commit of modifications
    // and SECONDS on one made of add/delete pairs of large blobs (measured: 6.29s for
    // eight 32MB files), where paying it per worker would cost more than the split
    // saves. The pass that just ran timed it, so this is a fact and not an estimate.
    if DETECT_SIMILAR_COST.with(std::cell::Cell::get) >= SLOW_DETECT_SIMILAR {
        return None;
    }
    let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    let workers = cores
        .min(PARALLEL_PATCH_MAX_WORKERS)
        .min(diff.deltas().len());
    // Never more workers than deltas: one delta is one unit of work, which is the same
    // thing `parallel_ceiling` says from the other side.
    if workers <= 1 {
        return None;
    }
    // A test says "pretend this diff is big enough", and nothing else. Every clause
    // above stays live — the fixtures really do carry a progress sink and really are
    // commits — because a suite that bypassed the gate wholesale would prove the merge
    // works and say nothing about when it runs. The alternative is a 64MB fixture,
    // which is a test nobody runs.
    #[cfg(test)]
    if let Some(forced) = crate::diff::tests::forced_parallel_workers() {
        // 0 pins the sequential pass, which a test comparing the two needs as much as
        // it needs the split one — this fixture is otherwise big enough to trip the
        // real gate, and a "sequential" baseline that quietly split would report a
        // speedup of 1.0x and look like the feature doing nothing.
        let forced = forced.min(diff.deltas().len());
        return (forced > 1).then_some(forced);
    }
    // LAST, because it is the only clause that costs anything — every cheap answer
    // above gets to say no before a single odb header is read.
    //
    // `probe_deltas` is the app's one answer to "how big is this row", and this asks it
    // rather than a bespoke variant for the reason §10 of the cleanup plan gives: two
    // ways to compute a diff's bytes is how they come to disagree. It is asked with no
    // `Textconv` because a driven diff was already declined above, so there is nothing
    // for the driver half to find.
    let cost = probe_deltas(repo, diff, None).ok()?;
    if cost.total_blob_bytes < PARALLEL_PATCH_MIN_BYTES {
        return None;
    }
    // What the machine will admit to having, now — the same live reading, and the same
    // meaning for `None`, that the heavy lane's admission uses.
    let workers = workers.min(workers_within_memory(
        cost.max_delta_bytes,
        mem::usable_bytes(),
    ));
    if workers <= 1 {
        return None;
    }
    // Only when it says yes: a line per declined build would be one per commit switch,
    // and what a reader wants to know is that a build they are waiting on was split and
    // into how many parts.
    log::debug!(
        "perf: splitting the patch pass over {} deltas across {workers} threads",
        diff.deltas().len()
    );
    Some(workers)
}

/// What one more worker is charged against the memory the machine will admit to having.
///
/// The worst case for a worker is that it holds the LARGEST delta — both sides, since
/// xdiff needs the pair — doubled for xdiff's own line records and the rows built from
/// them, which is the same charge `Coordinator::heavy_need` makes for the same reason.
const SPLIT_WORKER_BLOB_MULTIPLE: u64 = 2;

/// How many workers this machine can afford for a diff whose largest delta is
/// `max_delta_bytes`.
///
/// **The split doubles peak memory on exactly the commits it is for, and this is what
/// bounds that.** Measured on a 2.49GB commit: 3.82GB resident sequential against
/// 7.63GB across eight workers, because the workers hold their deltas' blobs at once
/// where the sequential pass holds one at a time. The foreground build is deliberately
/// not admitted against memory — it is the row the reader clicked — which was safe
/// while it read one delta at a time and is not once it reads eight.
///
/// **Every worker is charged, including the first.** An earlier version made the first
/// one free, on the reasoning that its memory is what the sequential pass would have
/// used anyway — which is wrong in the direction that matters: at the moment this
/// decides, the sequential build has not run either, so its blobs come out of the same
/// `usable` reading. On the measured commit that mattered — a 3.82GB sequential build
/// on a machine reporting 6GB spare would have been told it could afford four workers,
/// and four measured 7.44GB.
///
/// Conservative by design even so, since only one delta is actually the largest: on
/// that commit this charges 1.74GB a worker where the true marginal cost was ~1.2GB.
/// Erring the other way costs an OOM on the one build big enough to matter, and the
/// speed given up is small — four workers already measured 15.7s against eight
/// workers' 16.1s there, the two heaviest deltas being what the wall clock waits on.
///
/// **What this is NOT is a cap on peak memory, and the measurements say so plainly.**
/// Six workers and eight both peaked at 7.59GB on that commit, because its bytes sit in
/// three dominant deltas and any worker count at or above three has all three in
/// flight; only going down to two moved the peak (4.67GB), and that costs 29s against
/// 16s. What the bound does is scale the number of deltas that can be in flight with
/// the memory the machine has, so a constrained machine degrades toward the sequential
/// pass — 2GB spare admits nobody and the build stays as it was — and a commit whose
/// bytes are spread over MANY large deltas, where worker count really does set the
/// peak, is held down. Bounding the peak on a few-dominant-blobs commit needs
/// admission per DELTA rather than per worker, the shape `Coordinator::heavy_fits` has,
/// and that wants its own measurement rather than being assumed into this one.
///
/// `None` from `mem` means the platform will not say, and then the thread count is the
/// only bound — exactly as `Coordinator::heavy_fits` treats the same answer.
fn workers_within_memory(max_delta_bytes: u64, usable: Option<u64>) -> usize {
    let (Some(usable), Some(per_worker)) = (
        usable,
        max_delta_bytes
            .checked_mul(SPLIT_WORKER_BLOB_MULTIPLE)
            .filter(|b| *b > 0),
    ) else {
        return usize::MAX;
    };
    usize::try_from(usable / per_worker).unwrap_or(usize::MAX)
}

/// Generate every delta's patch across `workers` threads, in delta order.
///
/// **Returns `None` for anything surprising, and the caller then runs the sequential
/// pass.** A worker that cannot open the repository, cannot rebuild the diff, or
/// rebuilds one whose deltas are not the ones this build is rendering has no way to
/// produce the right rows, and there is exactly one safe response to that: don't. The
/// cost of the fallback is the work already done, which is why the check is the first
/// thing a worker does rather than something the merge discovers.
pub(super) fn parallel_delta_patches(
    repo: &Repository,
    scope: &RowScope,
    settings: DiffSettings,
    env: BuildEnv<'_>,
    diff: &git2::Diff<'_>,
    hidden: &[bool],
    workers: usize,
) -> Option<Vec<DeltaPatch>> {
    let n = diff.deltas().len();
    // The delta list this build is rendering, as a worker has to see it again. Paths
    // and statuses only — enough that a rebuild yielding a different set is caught
    // before a single row is attributed to the wrong file.
    let expected: Vec<(Vec<u8>, git2::Delta)> = diff
        .deltas()
        .map(|d| (delta_path_bytes(&d).to_vec(), d.status()))
        .collect();
    let git_dir = repo.path().to_path_buf();
    let expected = &expected;
    // Read here, on the thread the build runs on, and handed to the workers: the
    // workers' parts are cut under the same limits the merge appends them into.
    let limits = build_limits();

    // **Workers CLAIM their next delta rather than being handed a share up front.**
    // Deltas differ enormously in cost — on the commit this was measured against, one
    // file is 14.4s of a 54.1s pass and the next is 14.0s — so any fixed split loses to
    // whichever worker draws two heavy ones. Round-robin measured 2.75x on that commit
    // against a floor of 3.76x, and the gap was entirely one worker holding the tail.
    // A counter costs an atomic increment per delta and needs no cost model at all.
    let next = std::sync::atomic::AtomicUsize::new(0);
    let next = &next;

    let results: Vec<Option<Vec<(usize, DeltaPatch)>>> = std::thread::scope(|sc| {
        // Collected, not chained into the join below: spawning and joining in one
        // iterator chain would start each worker only once the previous had finished,
        // which is this function running sequentially and saying it did not.
        #[expect(clippy::needless_collect, reason = "the collect IS the parallelism")]
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                let git_dir = git_dir.clone();
                sc.spawn(move || {
                    let repo = Repository::open(&git_dir).ok()?;
                    // A worker's handle has to resolve the same diff CONFIG as the
                    // handle whose diff it is reproducing — `diff.noprefix`,
                    // `diff.mnemonicprefix` and the rest decide the header bytes. In
                    // the app both handles read the same system/global/local files, so
                    // they agree by construction. Under test they do not: `temp_repo`
                    // REPLACES its handle's config object to keep the developer's
                    // dotfiles out of a fixture, and a fresh handle here undoes that —
                    // which the oracle caught as `c/added.txt c/added.txt` against the
                    // main thread's `a/added.txt b/added.txt`, on a machine whose
                    // global config sets `diff.mnemonicprefix`.
                    #[cfg(test)]
                    crate::test_repo::confine_config_to_the_repo(&repo);
                    let mut opts = scoped_diff_opts(settings, &scope.paths);
                    let mut diff = source_diff(&repo, scope, settings, &mut opts).ok()?;
                    detect_similar(&mut diff, settings);
                    // The rebuild is the same trees under the same options, so this
                    // holds — and if it ever does not, the whole pass is abandoned
                    // rather than rendered wrongly.
                    if diff.deltas().len() != expected.len()
                        || diff
                            .deltas()
                            .zip(expected)
                            .any(|(d, (p, st))| delta_path_bytes(&d) != p || d.status() != *st)
                    {
                        return None;
                    }
                    let mut out = Vec::new();
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if i >= expected.len() {
                            break;
                        }
                        let mut rows = DiffRows::start(limits, Vec::new());
                        let mut entry = blank_entry();
                        env.enter_file(delta_path_bytes(&diff.get_delta(i)?));
                        if let Some(mut patch) = git2::Patch::from_diff(&diff, i).ok()? {
                            // The delta's own flag, read as the emitter reads the whole
                            // list: this worker's entry is index 0 of a slice of one.
                            let hidden = [hidden[i]];
                            let mut emit = DeltaEmit::NONE;
                            let ok = patch.print(&mut |delta, _, line| {
                                let entry = std::slice::from_mut(&mut entry);
                                if line.origin() == 'F' {
                                    emit = DeltaEmit::begin(&rows, entry, Some(0), &hidden, &delta);
                                }
                                emit.line(&mut rows, entry, &line);
                                true
                            });
                            ok.ok()?;
                        }
                        // A worker that ran out of chunk indices abandons the split, and
                        // the sequential pass runs, as for any worker failure.
                        let part = rows.finish_part().ok()?;
                        // After the print, which is when the sizes exist.
                        let d = diff.get_delta(i)?;
                        let sizes = (d.old_file().size(), d.new_file().size());
                        out.push((i, DeltaPatch { part, entry, sizes }));
                    }
                    Some(out)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().ok().flatten())
            .collect()
    });

    // Delta order, from whatever order the workers finished in. One slot per delta, so
    // a missing one is a hole rather than a silent shift.
    let mut slots: Vec<Option<DeltaPatch>> = (0..n).map(|_| None).collect();
    for chunk in results {
        for (i, patch) in chunk? {
            slots[i] = Some(patch);
        }
    }
    slots.into_iter().collect()
}

/// A `FileEntry` that exists only to carry one delta's counts back from a worker.
const fn blank_entry() -> FileEntry {
    FileEntry {
        path: String::new(),
        old_path: None,
        path_bytes: Vec::new(),
        old_path_bytes: None,
        status: git2::Delta::Unmodified,
        is_binary: false,
        is_converted: false,
        new_blob: None,
        additions: 0,
        deletions: 0,
        diff_line_idx: None,
    }
}

/// The blob sizes libgit2 filled in as it loaded them, per delta.
///
/// Only meaningful on a diff whose patch pass has RUN, and only on that one: a split
/// pass loads its blobs in the workers' copies, so this reads zeroes off the caller's.
/// See `PatchPass::sizes`.
pub(super) fn delta_sizes(diff: &git2::Diff<'_>) -> Vec<(u64, u64)> {
    diff.deltas()
        .map(|d| (d.old_file().size(), d.new_file().size()))
        .collect()
}

/// What a patch pass leaves behind besides the rows themselves.
///
/// `sizes` is the blob sizes libgit2 filled in as it loaded them, per delta — which the
/// diffstat block prints for a binary file and the slow-build report measures the diff
/// by. It travels rather than being read off the caller's `git2::Diff` because a SPLIT
/// pass loads its blobs in the workers' copies, leaving the caller's deltas at zero.
/// Both consumers were caught by that, separately.
pub(super) struct PatchPass {
    pub(super) failed: bool,
    pub(super) sizes: Vec<(u64, u64)>,
}

/// Lay the workers' per-delta patches down in delta order, which is the order the
/// sequential pass emits them in.
///
/// Each delta's rows are contiguous and its counts are its own, so this is a
/// concatenation and two assignments — the whole reason the pass can be split at all.
fn merge_delta_patches(lines: &mut DiffRows, files: &mut [FileEntry], patches: Vec<DeltaPatch>) {
    for (fi, patch) in patches.into_iter().enumerate() {
        files[fi].absorb_patch(&patch.entry, lines.len());
        lines.extend_measured(patch.part);
    }
}

impl FileEntry {
    /// Take what a split worker's patch pass wrote into `from` — its delta's counts,
    /// and where its rows begin, relative to `row_base`, the row the worker's part is
    /// appended at.
    ///
    /// **`from` is destructured exhaustively**, so a field added to `FileEntry` does
    /// not compile until it is classified here. This used to be a list of three
    /// assignments, and a field the pass wrote but the list did not name would have
    /// been dropped on the split path alone — which runs only for builds large enough
    /// to split, where no ordinary test looks.
    fn absorb_patch(&mut self, from: &Self, row_base: usize) {
        let Self {
            // The delta list's, written before the pass from the same deltas the worker
            // reproduced (it checks their paths and statuses first).
            path: _,
            old_path: _,
            path_bytes: _,
            old_path_bytes: _,
            status: _,
            // Set only by a textconv conversion, and a diff with a driven delta never
            // splits (`parallel_patch_workers`).
            is_converted: _,
            additions,
            deletions,
            is_binary,
            new_blob,
            diff_line_idx,
        } = *from;
        // Counts unconditionally: a delta `hidden_deletions` hides wrote no rows but
        // counted every line, and its sidebar `-N`, its diffstat line and the column's
        // numbers all read these. A delta that printed nothing carries zeros, which the
        // entry already holds.
        self.additions = additions;
        self.deletions = deletions;
        self.is_binary = is_binary;
        // The back-fill `DeltaEmit::begin` makes, if the delta list had no id.
        self.new_blob = self.new_blob.or(new_blob);
        // `None` for a delta that kept no rows — hidden, or with every hunk suppressed —
        // exactly as the sequential pass leaves it.
        self.diff_line_idx = diff_line_idx.map(|at| row_base + at);
    }
}

/// Write the diffstat rows `append_diff_body` reserved, now that the counts are final.
///
/// Called by both patch passes, and BEFORE the sweep, which reorders `files` — the
/// block is in delta order, as libgit2's is, and `diff.get_delta(i)` (the binary sizes)
/// is indexed the same way. A swept file is the one case that misses its counts here,
/// and it is a driven file, whose row this block already renders differently from
/// libgit2 on purpose.
fn finish_stats_block(
    lines: &mut DiffRows,
    files: &[FileEntry],
    sizes: &[(u64, u64)],
    stats_at: Option<usize>,
) {
    let Some(at) = stats_at else { return };
    let entries: Vec<diffstat::StatFile<'_>> = files
        .iter()
        .enumerate()
        .map(|(i, f)| diffstat::StatFile {
            old_path: f.old_path.as_deref(),
            new_path: &f.path,
            insertions: f.additions,
            deletions: f.deletions,
            // The sizes are libgit2's, filled in as it loads each blob — so they are
            // only there to be read after the print, and they belong to the diff the
            // print actually ran over. That is not the same object on both paths, which
            // is why they arrive as an argument rather than being read off one here.
            binary: f.is_binary.then(|| sizes.get(i).copied().unwrap_or((0, 0))),
        })
        .collect();
    for (row, text) in diffstat::block(&entries, STAT_WIDTH)
        .into_iter()
        .enumerate()
    {
        lines.set(at + row, LineKind::Stat, &text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::tests::{base_settings, everything_repo};
    use crate::diff::*;

    /// Every row `Diff::print` emits for delta `i`, tagged with its origin.
    fn whole_diff_rows(diff: &git2::Diff<'_>) -> Vec<(char, String)> {
        let mut out = Vec::new();
        diff.print(git2::DiffFormat::Patch, |_d, _h, l| {
            out.push((
                l.origin(),
                String::from_utf8_lossy(l.content()).into_owned(),
            ));
            true
        })
        .expect("prints");
        out
    }

    /// The same rows, generated one delta at a time.
    fn per_delta_rows(diff: &git2::Diff<'_>) -> Vec<(char, String)> {
        let mut out = Vec::new();
        for i in 0..diff.deltas().len() {
            match git2::Patch::from_diff(diff, i) {
                Ok(Some(mut p)) => {
                    p.print(&mut |_d, _h, l| {
                        out.push((
                            l.origin(),
                            String::from_utf8_lossy(l.content()).into_owned(),
                        ));
                        true
                    })
                    .expect("patch prints");
                }
                // Recorded rather than skipped: a delta the whole-diff pass renders and
                // this one cannot is exactly the divergence under test.
                Ok(None) => out.push(('!', "<NO PATCH>".into())),
                Err(e) => out.push(('!', format!("<ERR {e}>"))),
            }
        }
        out
    }

    fn diff_of(repo: &Repository, oid: git2::Oid, s: DiffSettings) -> git2::Diff<'_> {
        let scope = RowScope::new(DiffSource::Commit(oid));
        scoped_diff(repo, s, &scope.paths, |r, o| {
            commit_parent_diff(r, &r.find_commit(oid)?, Some(o))
        })
        .expect("diffs")
    }

    /// **The whole feature rests on this.** A parallel pass generates each delta's
    /// patch on its own, so `Patch::from_diff(i).print` has to emit exactly what
    /// `Diff::print` emits for that delta — same rows, same origins, same bytes, and
    /// nothing extra for a delta the whole-diff pass renders nothing for.
    ///
    /// `git2` documents `from_diff` as returning `Ok(None)` for a binary or unchanged
    /// file, which reads like precisely the gap that would break this; the fixtures say
    /// otherwise, and that is why they are here rather than the documentation being
    /// taken at its word.
    #[test]
    fn a_delta_prints_the_same_alone_as_it_does_in_the_whole_diff() {
        for detect_renames in [false, true] {
            let (_d, repo, oid) = everything_repo();
            let s = DiffSettings {
                detect_renames,
                ..base_settings()
            };
            let diff = diff_of(&repo, oid, s);
            assert_eq!(
                whole_diff_rows(&diff),
                per_delta_rows(&diff),
                "everything_repo (binary, rename, delete, add, mode change), \
                 renames={detect_renames}"
            );
        }
    }

    /// An `ignore_ws` diff whose hunks are all suppressed: the whole-diff pass emits
    /// NOTHING for that delta, header included (`should_force_header` is false), and
    /// the per-delta one must not invent a header for it.
    #[test]
    fn a_delta_suppressed_by_ignore_ws_prints_alone_as_it_does_together() {
        use crate::test_repo::{commit_file, temp_repo};
        let (_d, repo) = temp_repo();
        commit_file(&repo, "w.txt", "a\nb\n", "base");
        let oid = commit_file(&repo, "w.txt", "a  \nb\t\n", "whitespace only");
        for ignore_ws in [true, false] {
            let diff = diff_of(
                &repo,
                oid,
                DiffSettings {
                    ignore_ws,
                    ..base_settings()
                },
            );
            assert_eq!(
                whole_diff_rows(&diff),
                per_delta_rows(&diff),
                "ignore_ws={ignore_ws}"
            );
        }
    }

    /// The split doubles peak memory on the commits it is for — measured 3.82GB
    /// resident sequential against 7.63GB across eight workers on a 2.49GB commit — and
    /// the foreground build is deliberately not admitted against memory, being the row
    /// the reader clicked. So this bound is the only thing standing between a big
    /// commit and eight copies of its worst delta.
    ///
    /// A pure unit, because a memory bound that is silently wrong is worse than none:
    /// it would look like the feature working right up until the machine it was meant
    /// to protect ran out.
    #[test]
    fn the_worker_count_is_bounded_by_what_the_machine_can_spare() {
        const GB: u64 = 1024 * 1024 * 1024;

        // Nothing to spare admits nobody, and the caller turns that into no split at
        // all. EVERY worker is charged, the first included — see the doc.
        assert_eq!(workers_within_memory(GB, Some(0)), 0);
        // Four spare against a 1GB largest delta charged double is two workers.
        assert_eq!(workers_within_memory(GB, Some(4 * GB)), 2);
        // The measured commit: a 0.87GB largest delta against the ~12.4GB this machine
        // reported spare admits 7, so `PARALLEL_PATCH_MAX_WORKERS` is what bounds it
        // there and the bound costs nothing.
        assert_eq!(workers_within_memory(871_878_346, Some(12_412_251_760)), 7);
        // The same commit on a laptop with 2GB spare gets no split: one worker is not a
        // split, and the caller declines it.
        assert!(workers_within_memory(871_878_346, Some(2 * GB)) < 2);

        // A platform that will not say bounds nothing, as `heavy_fits` also treats it.
        assert_eq!(workers_within_memory(GB, None), usize::MAX);
        // Nor does a diff whose deltas measured nothing — an unreadable object reads as
        // 0, and a zero charge must not become a division by it.
        assert_eq!(workers_within_memory(0, Some(GB)), usize::MAX);
        // A delta so large the doubling overflows is not a reason to panic.
        assert_eq!(workers_within_memory(u64::MAX, Some(GB)), usize::MAX);
    }

    /// **The split pass has to report the diff's SIZE, and this is the regression that
    /// escaped into a release build.**
    ///
    /// libgit2 fills `DiffFile::size` in as it loads each blob, so a split pass fills in
    /// the WORKERS' copies and leaves the caller's deltas reading zero. Two things
    /// consume those sizes: the diffstat block's `Bin <old> -> <new> bytes`, which the
    /// oracle caught, and `build_diff_data`'s slow-build report, which it did not —
    /// because that report is a log line and no test read it. It shipped, and said
    ///
    /// ```text
    /// patch pass 17.98s over 53 deltas, 0 bytes (largest 0) — parallel ceiling 1.0x
    /// ```
    ///
    /// for a 1.3GB commit. That line is not decoration: `performance.md` §1 gates this
    /// whole feature on reading the ceiling for a real commit before starting, so the
    /// split blinded the instrument that justifies it.
    #[test]
    fn the_split_pass_reports_the_same_sizes_as_the_sequential_one() {
        let (_d, repo, oid) = everything_repo();
        let s = base_settings();
        let scope = RowScope::new(DiffSource::Commit(oid));

        let sizes_of = |workers: usize| {
            let diff = diff_of(&repo, oid, s);
            let mut rows = DiffRows::new(Vec::new());
            let mut files = Vec::new();
            let pass = crate::diff::tests::with_parallel_patch_pass(workers, || {
                append_diff_body(
                    &mut rows,
                    &mut files,
                    &repo,
                    &scope,
                    &diff,
                    s,
                    BuildEnv::SPLITTABLE,
                )
            });
            pass.sizes
        };

        let sequential = sizes_of(0);
        let split = sizes_of(4);
        let reported = RowCostProbe::from_built_sizes(&sequential);
        assert!(
            reported.total_blob_bytes > 0,
            "control: the fixture has blobs to measure"
        );
        assert_eq!(
            split, sequential,
            "the split pass must report the sizes it read, not the zeroes left on the \
             caller's own deltas"
        );
    }

    /// Whether the pass splits is `BuildEnv::may_split`, and nothing else: a progress
    /// sink is the foreground load's, but asking for one does not ask for threads, and
    /// a build that wants threads need not report progress.
    ///
    /// Observed through the caller's own deltas: a split pass loads its blobs in the
    /// workers' copies of the diff, so this thread's deltas still say size 0 afterwards,
    /// where a sequential pass has filled them in.
    #[test]
    fn the_split_is_asked_for_and_not_inferred_from_a_progress_sink() {
        let (_d, repo, oid) = everything_repo();
        let s = base_settings();
        let scope = RowScope::new(DiffSource::Commit(oid));
        let progress = DiffProgress::default();
        let split = |env: BuildEnv<'_>| {
            let diff = diff_of(&repo, oid, s);
            let mut rows = DiffRows::new(Vec::new());
            let mut files = Vec::new();
            crate::diff::tests::with_parallel_patch_pass(4, || {
                append_diff_body(&mut rows, &mut files, &repo, &scope, &diff, s, env)
            });
            delta_sizes(&diff)
                .iter()
                .all(|&(old, new)| old == 0 && new == 0)
        };
        assert!(
            !split(BuildEnv::NONE),
            "control: a sequential pass leaves the sizes on this thread's deltas"
        );
        assert!(split(BuildEnv::SPLITTABLE), "asked for, with no sink");
        assert!(
            !split(BuildEnv {
                may_split: false,
                ..BuildEnv::tracked(None, &progress)
            }),
            "a sink alone does not split"
        );
        assert!(
            split(BuildEnv::tracked(None, &progress)),
            "the foreground load splits"
        );
    }

    /// **The oracle `performance.md` §1 asks for: the sequential builder is the
    /// specification, and the split pass has to reproduce it exactly.**
    ///
    /// Not the rows alone — `lines` AND `files`, because half of what the pass produces
    /// is the per-file counts and the `diff_line_idx` the sidebar, the anchor, the
    /// gutter and the write layer all index by. A pass that got the rows right and the
    /// offsets wrong would look perfect in a screenshot.
    ///
    /// Run over every fixture with a shape worth doubting, under both rename settings
    /// and with the diffstat block on and off — the block is RESERVED before the pass
    /// and written after it, so it is the one part whose row numbers depend on the pass
    /// having filled in what it promised.
    #[test]
    fn the_split_patch_pass_builds_exactly_what_the_sequential_one_does() {
        use crate::test_repo::{commit_file, commit_index, stage, temp_repo, write_file};

        // Every fixture is a `(name, repo, oid)`, kept alive by its TempDir.
        let (d1, r1, o1) = everything_repo();

        let (d2, r2) = temp_repo();
        commit_file(&r2, "w.txt", "a\nb\n", "base");
        let o2 = commit_file(&r2, "w.txt", "a  \nb\t\n", "whitespace only");

        let (d3, r3) = temp_repo();
        commit_file(&r3, "t.txt", "a file\n", "base");
        {
            let wd = r3.workdir().unwrap().to_path_buf();
            std::fs::remove_file(wd.join("t.txt")).unwrap();
            std::os::unix::fs::symlink("elsewhere", wd.join("t.txt")).unwrap();
            stage(&r3, "t.txt");
            let mut index = r3.index().unwrap();
            commit_index(&r3, &mut index, "file becomes a symlink");
        }
        let o3 = r3.head().unwrap().peel_to_commit().unwrap().id();

        // More deltas than workers, so the round-robin split really interleaves and a
        // merge that laid them down in completion order would show.
        let (d4, r4) = temp_repo();
        for f in 0..11 {
            write_file(&r4, &format!("f{f}.txt"), &format!("{f} one\n{f} two\n"));
            stage(&r4, &format!("f{f}.txt"));
        }
        {
            let mut index = r4.index().unwrap();
            commit_index(&r4, &mut index, "base");
        }
        for f in 0..11 {
            write_file(
                &r4,
                &format!("f{f}.txt"),
                &format!("{f} ONE\n{f} two\n{f} three\n"),
            );
            stage(&r4, &format!("f{f}.txt"));
        }
        let o4 = {
            let mut index = r4.index().unwrap();
            commit_index(&r4, &mut index, "touch all eleven")
        };

        let fixtures: [(&str, &Repository, git2::Oid); 4] = [
            ("everything_repo", &r1, o1),
            ("whitespace only", &r2, o2),
            ("typechange", &r3, o3),
            ("eleven files", &r4, o4),
        ];

        for (name, repo, oid) in fixtures {
            for detect_renames in [false, true] {
                for show_stats in [false, true] {
                    for ignore_ws in [false, true] {
                        let s = DiffSettings {
                            ignore_ws,
                            show_stats,
                            detect_renames,
                            ..base_settings()
                        };
                        let scope = RowScope::new(DiffSource::Commit(oid));
                        let what = format!(
                            "{name}: renames={detect_renames} stats={show_stats} ws={ignore_ws}"
                        );

                        let sequential = get_diff_data(repo, &scope, s, BuildEnv::NONE);
                        // Allowed to split, so this is the real gate minus the size
                        // clause.
                        let parallel = crate::diff::tests::with_parallel_patch_pass(4, || {
                            get_diff_data(repo, &scope, s, BuildEnv::SPLITTABLE)
                        });

                        assert_eq!(
                            sequential.lines.len(),
                            parallel.lines.len(),
                            "{what}: row count"
                        );
                        for (i, (a, b)) in sequential
                            .lines
                            .iter()
                            .zip(parallel.lines.iter())
                            .enumerate()
                        {
                            assert_eq!(
                                (&a.text, a.kind, a.old_lineno, a.new_lineno),
                                (&b.text, b.kind, b.old_lineno, b.new_lineno),
                                "{what}: row {i}"
                            );
                        }
                        assert_eq!(
                            sequential.files.len(),
                            parallel.files.len(),
                            "{what}: file count"
                        );
                        // Whole entries, not a list of fields: a list is the same
                        // gap the merge's field-by-field copy was — a field the split
                        // pass dropped and the list did not name passed both.
                        for (a, b) in sequential.files.iter().zip(parallel.files.iter()) {
                            assert_eq!(a, b, "{what}: file {}", a.path);
                        }
                        assert_eq!(
                            sequential.max_chars, parallel.max_chars,
                            "{what}: max_chars"
                        );
                        for i in 0..sequential.lines.len() {
                            assert_eq!(
                                sequential.lines.tab_count(i),
                                parallel.lines.tab_count(i),
                                "{what}: row {i}'s tab count"
                            );
                        }
                    }
                }
            }
        }
        drop((d1, d2, d3, d4));
    }

    /// REAL-REPO BENCH: the split pass against a commit in a repository on disk.
    ///
    /// The synthetic bench measures eight equal deltas, which is the best case by
    /// construction; `performance.md`'s own header warns that such a number does not
    /// project. Point this at a real commit instead:
    ///
    /// ```text
    /// BENCH_REPO=/path/to/repo BENCH_REV=<rev> BENCH_WORKERS=1,2,4 \
    ///   cargo test --release bench_real_repo -- --ignored --nocapture
    /// ```
    ///
    /// It prints the commit's `parallel_ceiling` first, because that is the number the
    /// speedup has to be read against — a commit whose bytes sit in one blob cannot go
    /// faster than 1.0x however many threads there are. Every build is followed by its
    /// `heap_bytes` and the time its `drop` took.
    #[test]
    #[ignore = "a benchmark; see the doc comment for how to run it"]
    fn bench_real_repo() {
        use std::time::Instant;

        let Ok(path) = std::env::var("BENCH_REPO") else {
            println!("set BENCH_REPO (and BENCH_REV) — see the doc comment");
            return;
        };
        let rev = std::env::var("BENCH_REV").unwrap_or_else(|_| "HEAD".to_string());
        let workers: Vec<usize> = std::env::var("BENCH_WORKERS")
            .unwrap_or_else(|_| "1,2,4".to_string())
            .split(',')
            .filter_map(|w| w.trim().parse().ok())
            .collect();

        let open = || Repository::open(&path).expect("opens the repo");
        let oid = {
            let repo = open();
            repo.revparse_single(&rev)
                .expect("resolves BENCH_REV")
                .peel_to_commit()
                .expect("is a commit")
                .id()
        };
        let scope = RowScope::new(DiffSource::Commit(oid));
        let s = base_settings();

        let run = |label: &str, forced: usize| {
            let repo = open();
            let progress = DiffProgress::default();
            let t = Instant::now();
            let data = crate::diff::tests::with_parallel_patch_pass(forced, || {
                get_diff_data(&repo, &scope, s, BuildEnv::tracked(None, &progress))
            });
            let took = t.elapsed();
            let rows = data.lines.len();
            println!("  {label}: {took:?} ({rows} rows)");
            report_heap_and_drop(data);
            (took, rows)
        };

        // `BENCH_ONLY=<n>` runs ONE build and nothing else — 0 for the sequential pass,
        // otherwise that many workers — so an external `/usr/bin/time -v` attributes its
        // peak RSS to that shape rather than to whichever phase of a mixed run was
        // largest. Before the warm-up below for the same reason.
        if let Ok(only) = std::env::var("BENCH_ONLY")
            && let Ok(w) = only.parse::<usize>()
        {
            run(&format!("only, workers={w}"), w);
            return;
        }

        {
            let repo = open();
            let diff = scoped_diff(&repo, s, &scope.paths, |r, o| {
                commit_parent_diff(r, &r.find_commit(oid)?, Some(o))
            })
            .expect("diffs");
            let t = Instant::now();
            let mut n = 0usize;
            diff.print(git2::DiffFormat::Patch, |_, _, _| {
                n += 1;
                true
            })
            .expect("prints");
            let printed = t.elapsed();
            let cost = RowCostProbe::from_built_sizes(&delta_sizes(&diff));
            println!(
                "{rev} ({oid:.8}): {} deltas, {} bytes, largest delta {} — ceiling {:.2}x",
                cost.deltas,
                cost.total_blob_bytes,
                cost.max_delta_bytes,
                cost.parallel_ceiling()
            );
            let usable = mem::usable_bytes();
            println!(
                "  memory: {usable:?} usable — bound {} workers (cap {})",
                workers_within_memory(cost.max_delta_bytes, usable),
                PARALLEL_PATCH_MAX_WORKERS
            );
            println!("  warm-up (bare print): {printed:?} ({n} rows)");

            // What the size gate costs on THIS repository, capped against uncapped —
            // the measurement that retired the cap.
            for (label, bound) in [("first 64 deltas", 64), ("every delta", usize::MAX)] {
                let reps = 5;
                let t = Instant::now();
                for _ in 0..reps {
                    let odb = repo.odb().expect("odb");
                    let mut total: u64 = 0;
                    for delta in diff.deltas().take(bound) {
                        for f in [delta.old_file(), delta.new_file()] {
                            if !f.id().is_zero()
                                && let Ok((size, _)) = odb.read_header(f.id())
                            {
                                total = total.saturating_add(size as u64);
                            }
                        }
                        if total >= PARALLEL_PATCH_MIN_BYTES {
                            break;
                        }
                    }
                    std::hint::black_box(total);
                }
                println!("  gate probe {label}: {:?}", t.elapsed() / reps);
            }

            // The ceiling above is a BYTES model, and bytes are a proxy for time rather
            // than time itself. Time each delta on its own to see what the real floor
            // is: the split cannot beat the slowest single delta, whichever that is.
            if std::env::var("BENCH_PER_DELTA").is_ok() {
                let repo = open();
                let diff = scoped_diff(&repo, s, &scope.paths, |r, o| {
                    commit_parent_diff(r, &r.find_commit(oid)?, Some(o))
                })
                .expect("diffs");
                let mut timed: Vec<(std::time::Duration, u64, String)> = Vec::new();
                for i in 0..diff.deltas().len() {
                    let t = Instant::now();
                    if let Ok(Some(mut patch)) = git2::Patch::from_diff(&diff, i) {
                        patch.print(&mut |_, _, _| true).expect("prints");
                    }
                    let d = diff.get_delta(i).expect("delta");
                    timed.push((
                        t.elapsed(),
                        d.old_file().size().saturating_add(d.new_file().size()),
                        String::from_utf8_lossy(delta_path_bytes(&d)).into_owned(),
                    ));
                }
                let total: std::time::Duration = timed.iter().map(|(t, _, _)| *t).sum();
                timed.sort_by_key(|(t, _, _)| std::cmp::Reverse(*t));
                println!("  per-delta, slowest first (total {total:?}):");
                for (t, bytes, path) in timed.iter().take(5) {
                    println!("    {t:?}  {bytes} bytes  {path}");
                }
                let slowest = timed.first().map_or(total, |(t, _, _)| *t);
                println!(
                    "  TIME ceiling {:.2}x (against the BYTE ceiling {:.2}x)",
                    total.as_secs_f64() / slowest.as_secs_f64(),
                    cost.parallel_ceiling()
                );
            }
        }

        let (sequential, rows) = run("sequential", 0);
        for w in workers {
            if w < 2 {
                continue;
            }
            let (par, par_rows) = run(&format!("{w} workers"), w);
            assert_eq!(rows, par_rows, "the split must produce the same rows");
            let speedup = sequential.as_secs_f64() / par.as_secs_f64();
            println!("REAL {rev}: {w} workers = {speedup:.2}x");
        }

        // The shipped gate, deciding for itself — including whether to split at all.
        // On a repository of small files this is the number that matters: it is what a
        // commit that gains nothing PAYS to find that out.
        let repo = open();
        let progress = DiffProgress::default();
        let t = Instant::now();
        let data = get_diff_data(&repo, &scope, s, BuildEnv::tracked(None, &progress));
        let shipped = t.elapsed();
        assert_eq!(rows, data.lines.len());
        let ratio = sequential.as_secs_f64() / shipped.as_secs_f64();
        println!(
            "  as shipped: {shipped:?} ({} rows) = {ratio:.2}x",
            data.lines.len()
        );
        report_heap_and_drop(data);
    }

    /// What a built diff weighs (`heap_bytes`, the cache's own measure) and what freeing
    /// it costs, timed inline: the drop is the cost under measurement here, so it is not
    /// handed to `reaper::dispose` as the app would.
    fn report_heap_and_drop(data: DiffData) {
        let heap = data.heap_bytes();
        let rows = data.lines.len();
        let held = vm_rss_kib();
        let dropped = timed_drop(data);
        println!(
            "    heap_bytes {heap} ({} B/row), drop {dropped:?}, VmRSS {held:?} KiB held -> {:?} KiB after drop",
            heap.checked_div(rows).unwrap_or(0),
            vm_rss_kib()
        );
    }

    /// This process's resident set, from `/proc/self/status`: what a drop actually gave
    /// back to the OS, which `heap_bytes` cannot say — per-row frees can stay in glibc's
    /// arenas. `None` off Linux or on a parse failure.
    fn vm_rss_kib() -> Option<u64> {
        std::fs::read_to_string("/proc/self/status")
            .ok()?
            .lines()
            .find_map(|l| l.strip_prefix("VmRSS:"))?
            .trim()
            .trim_end_matches("kB")
            .trim()
            .parse()
            .ok()
    }

    /// Drop `value` here, on this thread, and say how long it took.
    fn timed_drop<T>(value: T) -> std::time::Duration {
        let t = std::time::Instant::now();
        drop(value);
        t.elapsed()
    }

    /// The middle sample — the upper middle of an even count. Sorts `samples`.
    fn median(samples: &mut [std::time::Duration]) -> std::time::Duration {
        samples.sort_unstable();
        samples[samples.len() / 2]
    }

    /// ROW-MEMORY BENCH: what a diff's rows cost to build, to hold and to free, over
    /// `tests::synthetic_rewrite_repo` — one file of `BENCH_LINES` lines (default
    /// 900,000) rewritten whole, so twice that many patch rows.
    ///
    /// ```text
    /// BENCH_LINES=900000 BENCH_REPS=3 \
    ///   cargo test --release bench_synthetic_rows -- --ignored --nocapture
    /// ```
    ///
    /// It prints the bare `Diff::print` under a no-op callback (what libgit2 costs on
    /// its own) and `get_diff_data` forced sequential, each the median of `BENCH_REPS`
    /// (default 3), and their difference: the CONSTRUCTION, what gitkay spends turning
    /// printed lines into rows. Then the rows, the diff's `heap_bytes` and the median
    /// time its `drop` takes, timed inline rather than handed to `reaper::dispose`,
    /// and the O(rows) passes the UI thread runs over an installed diff:
    /// `pending_files` over blank spans, `LineNoGutter::measure`, and
    /// `WrapIndex::build` at 100 columns. Every line starts `synthetic`, so a run
    /// under `/usr/bin/time -v` can be filtered down to it; `BENCH_REPS=1` holds one
    /// diff at a time, so the peak RSS is that diff's.
    #[test]
    #[ignore = "a benchmark; see the doc comment for how to run it"]
    fn bench_synthetic_rows() {
        use crate::diff_highlight::pending_files;
        use crate::test_repo::open_repo;
        use std::time::Instant;

        let lines: usize = std::env::var("BENCH_LINES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(900_000);
        let reps: usize = std::env::var("BENCH_REPS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(3)
            .max(1);

        let t = Instant::now();
        let (_d, repo, oid) = crate::diff::tests::synthetic_rewrite_repo(lines);
        let git_dir = repo.path().to_path_buf();
        drop(repo);
        println!(
            "synthetic fixture: {lines} lines rewritten, built in {:?}",
            t.elapsed()
        );
        let scope = RowScope::new(DiffSource::Commit(oid));
        let s = base_settings();

        // A fresh handle per run, as `bench_split_patch_pass` has it: libgit2 caches
        // inflated objects per `git_repository`, so a reused handle would read the blobs
        // warm on every run after the first and the two medians would not compare.
        let mut prints = Vec::with_capacity(reps);
        for _ in 0..reps {
            let repo = open_repo(&git_dir);
            let diff = scoped_diff(&repo, s, &scope.paths, |r, o| {
                commit_parent_diff(r, &r.find_commit(oid)?, Some(o))
            })
            .expect("diffs");
            let t = Instant::now();
            diff.print(git2::DiffFormat::Patch, |_, _, _| true)
                .expect("prints");
            prints.push(t.elapsed());
        }
        let print = median(&mut prints);

        // Every build but the last is freed as soon as it is timed, so no more than one
        // diff is alive at a time; the last stays for the UI passes below.
        let mut builds = Vec::with_capacity(reps);
        let mut drops = Vec::with_capacity(reps);
        let mut last = None;
        for rep in 0..reps {
            let repo = open_repo(&git_dir);
            let progress = DiffProgress::default();
            let t = Instant::now();
            let data = crate::diff::tests::with_parallel_patch_pass(0, || {
                get_diff_data(&repo, &scope, s, BuildEnv::tracked(None, &progress))
            });
            builds.push(t.elapsed());
            if rep + 1 == reps {
                last = Some(data);
            } else {
                drops.push(timed_drop(data));
            }
        }
        let data = last.expect("at least one rep");
        let build = median(&mut builds);
        let rows = data.lines.len();
        assert!(
            rows >= 2 * lines,
            "a whole rewrite is a `-` and a `+` row per line: {rows} rows for {lines} lines"
        );
        let heap = data.heap_bytes();

        let blank = RowSpans::blank(rows);
        let (mut pendings, mut gutters, mut wraps) = (Vec::new(), Vec::new(), Vec::new());
        let (mut pending, mut wrapped_rows) = (0, 0);
        for _ in 0..reps {
            let t = Instant::now();
            pending = pending_files(&data.lines, &blank, &data.files).len();
            pendings.push(t.elapsed());
            let t = Instant::now();
            let gutter = LineNoGutter::measure(&data.lines);
            gutters.push(t.elapsed());
            let t = Instant::now();
            let index = WrapIndex::build(&data.lines, 100, gutter);
            wraps.push(t.elapsed());
            wrapped_rows = index.total_rows();
        }
        let rss_held = vm_rss_kib();
        drops.push(timed_drop(data));
        let rss_after = vm_rss_kib();

        println!("synthetic rows: {rows} ({lines} lines rewritten)");
        println!("synthetic VmRSS: {rss_held:?} KiB held -> {rss_after:?} KiB after the last drop");
        println!("synthetic bare print: {print:?} (median of {reps})");
        println!("synthetic build, sequential: {build:?} (median of {reps})");
        println!(
            "synthetic construction (build - print): {:?}",
            build.saturating_sub(print)
        );
        println!(
            "synthetic heap_bytes: {heap} ({} B/row)",
            heap.checked_div(rows).unwrap_or(0)
        );
        println!(
            "synthetic drop: {:?} (median of {reps})",
            median(&mut drops)
        );
        println!(
            "synthetic pending_files, blank spans: {:?} ({pending} pending)",
            median(&mut pendings)
        );
        println!("synthetic gutter measure: {:?}", median(&mut gutters));
        println!(
            "synthetic wrap build, 100 cols: {:?} ({wrapped_rows} rows)",
            median(&mut wraps)
        );
    }

    /// GATE BENCH: what the split pass COSTS a build it will not split — the odb
    /// header read per side of every delta that `parallel_patch_workers` finishes with.
    /// `cargo test --release bench_split_patch_gate -- --ignored --nocapture`
    #[test]
    #[ignore = "a benchmark; see the doc comment for how to run it"]
    fn bench_split_patch_gate() {
        use crate::test_repo::{commit_index, stage, temp_repo, write_file};
        use std::time::Instant;

        let n: usize = std::env::var("BENCH_FILES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1000);
        let (_d, repo) = temp_repo();
        for f in 0..n {
            write_file(&repo, &format!("f{f}.txt"), &format!("{f} one\n{f} two\n"));
            stage(&repo, &format!("f{f}.txt"));
        }
        {
            let mut index = repo.index().unwrap();
            commit_index(&repo, &mut index, "base");
        }
        for f in 0..n {
            write_file(&repo, &format!("f{f}.txt"), &format!("{f} ONE\n{f} two\n"));
            stage(&repo, &format!("f{f}.txt"));
        }
        let oid = {
            let mut index = repo.index().unwrap();
            commit_index(&repo, &mut index, "touch all")
        };
        let scope = RowScope::new(DiffSource::Commit(oid));
        let s = base_settings();
        let git_dir = repo.path().to_path_buf();

        // `Some(0)` returns from the gate before the probe; `None` lets the real gate
        // run, which on a diff this small means paying the probe and then declining.
        let run = |label: &str, forced: Option<usize>| {
            let repo = crate::test_repo::open_repo(&git_dir);
            let progress = DiffProgress::default();
            let t = Instant::now();
            let data = forced.map_or_else(
                || get_diff_data(&repo, &scope, s, BuildEnv::tracked(None, &progress)),
                |w| {
                    crate::diff::tests::with_parallel_patch_pass(w, || {
                        get_diff_data(&repo, &scope, s, BuildEnv::tracked(None, &progress))
                    })
                },
            );
            let took = t.elapsed();
            println!("  {label}: {took:?} ({} rows)", data.lines.len());
            took
        };
        run("warm-up", Some(0));
        let without = run("gate skipped", Some(0));
        let with = run("gate runs (probe + decline)", None);
        println!(
            "{n} small files: whole build {without:?} vs {with:?} (differencing is below \
             the noise floor at this scale; the direct measurement is below)"
        );

        // The gate itself, timed on its own — the difference of two 60ms builds cannot
        // resolve a sub-millisecond effect.
        let repo = crate::test_repo::open_repo(&git_dir);
        let diff = scoped_diff(&repo, s, &scope.paths, |r, o| {
            commit_parent_diff(r, &r.find_commit(oid)?, Some(o))
        })
        .expect("diffs");
        let deltas = diff.deltas().len();
        for (label, bound) in [
            ("first 64 deltas", 64),
            ("every delta (what the gate does)", usize::MAX),
        ] {
            let t = Instant::now();
            let reps = 20;
            for _ in 0..reps {
                let odb = repo.odb().unwrap();
                let mut total: u64 = 0;
                for delta in diff.deltas().take(bound) {
                    for f in [delta.old_file(), delta.new_file()] {
                        if !f.id().is_zero()
                            && let Ok((size, _)) = odb.read_header(f.id())
                        {
                            total = total.saturating_add(size as u64);
                        }
                    }
                    if total >= PARALLEL_PATCH_MIN_BYTES {
                        break;
                    }
                }
                std::hint::black_box(total);
            }
            println!(
                "  {label}: {:?} per gate over {deltas} deltas",
                t.elapsed() / reps
            );
        }
    }

    /// END-TO-END BENCH: `get_diff_data` with the split pass against without, over a
    /// synthetic repo of large blobs.
    /// `cargo test --release bench_split_patch_pass -- --ignored --nocapture`
    #[test]
    #[ignore = "a benchmark; see the doc comment for how to run it"]
    fn bench_split_patch_pass() {
        use crate::test_repo::{commit_index, stage, temp_repo};
        use std::fmt::Write as _;
        use std::time::Instant;

        let n_files: usize = std::env::var("BENCH_FILES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(8);
        let mb: usize = std::env::var("BENCH_MB")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(8);

        let (_d, repo) = temp_repo();
        let wd = repo.workdir().unwrap().to_path_buf();
        let body = |seed: usize| {
            let mut s = String::with_capacity(mb * 1024 * 1024 + 64);
            let mut i = seed;
            while s.len() < mb * 1024 * 1024 {
                i = i.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                let _ = writeln!(s, "line {i:x} padding padding padding");
            }
            s
        };
        for f in 0..n_files {
            std::fs::write(wd.join(format!("f{f}.txt")), body(f)).unwrap();
            stage(&repo, &format!("f{f}.txt"));
        }
        {
            let mut index = repo.index().unwrap();
            commit_index(&repo, &mut index, "base");
        }
        for f in 0..n_files {
            let mut b = body(f);
            b.push_str("one more line\n");
            std::fs::write(wd.join(format!("f{f}.txt")), b).unwrap();
            stage(&repo, &format!("f{f}.txt"));
        }
        let oid = {
            let mut index = repo.index().unwrap();
            commit_index(&repo, &mut index, "touch all")
        };

        let scope = RowScope::new(DiffSource::Commit(oid));
        let s = base_settings();
        let git_dir = repo.path().to_path_buf();
        // **A FRESH handle per run, so both sides start with a cold odb cache.** libgit2
        // caches inflated objects per `git_repository`, and the workers each open their
        // own — so reusing one warm handle for the sequential run compares a warm read
        // against N cold ones and says nothing.
        let run = |label: &str, workers: Option<usize>| {
            let repo = crate::test_repo::open_repo(&git_dir);
            let progress = DiffProgress::default();
            let t = Instant::now();
            // `None` means "let the shipped gate decide", so it must not go through the
            // override at all — wrapping it would answer the one question this run is
            // asking.
            let data = workers.map_or_else(
                || get_diff_data(&repo, &scope, s, BuildEnv::tracked(None, &progress)),
                |w| {
                    crate::diff::tests::with_parallel_patch_pass(w, || {
                        get_diff_data(&repo, &scope, s, BuildEnv::tracked(None, &progress))
                    })
                },
            );
            let took = t.elapsed();
            println!("  {label}: {took:?} ({} rows)", data.lines.len());
            (took, data.lines.len())
        };

        run("warm-up (page cache)", Some(0));
        let (sequential, rows) = run("sequential", Some(0));

        // Head to head on ONE handle, single-threaded: is per-delta generation
        // intrinsically dearer than the whole-diff print, or was that an artefact?
        {
            let repo = crate::test_repo::open_repo(&git_dir);
            let diff = scoped_diff(&repo, s, &scope.paths, |r, o| {
                commit_parent_diff(r, &r.find_commit(oid)?, Some(o))
            })
            .expect("diffs");
            let t = Instant::now();
            let mut n = 0usize;
            diff.print(git2::DiffFormat::Patch, |_, _, _| {
                n += 1;
                true
            })
            .unwrap();
            let whole = t.elapsed();

            let repo2 = crate::test_repo::open_repo(&git_dir);
            let diff2 = scoped_diff(&repo2, s, &scope.paths, |r, o| {
                commit_parent_diff(r, &r.find_commit(oid)?, Some(o))
            })
            .expect("diffs");
            let t = Instant::now();
            let mut m = 0usize;
            for i in 0..diff2.deltas().len() {
                if let Ok(Some(mut p)) = git2::Patch::from_diff(&diff2, i) {
                    p.print(&mut |_, _, _| {
                        m += 1;
                        true
                    })
                    .unwrap();
                }
            }
            let per_delta = t.elapsed();
            println!(
                "  PRIMITIVE: Diff::print {whole:?} ({n} rows) vs per-delta {per_delta:?} ({m} rows)"
            );
        }
        for w in [2usize, 4, 8] {
            let (par, par_rows) = run(&format!("{w} workers"), Some(w));
            assert_eq!(rows, par_rows, "the split must produce the same rows");
            let speedup = sequential.as_secs_f64() / par.as_secs_f64();
            println!("{n_files} x {mb}MB: {w} workers = {speedup:.2}x");
        }
        // The REAL gate, deciding for itself — the number that matters, since every
        // line above bypasses the size clause the app actually ships.
        let (real, real_rows) = run("the gate deciding for itself", None);
        assert_eq!(rows, real_rows);
        let speedup = sequential.as_secs_f64() / real.as_secs_f64();
        println!("{n_files} x {mb}MB: as shipped = {speedup:.2}x");
    }

    /// A typechange, which libgit2 splits into a delete and an add sharing ONE path.
    /// The sequential callback recovers the delta from that path by searching forward;
    /// the parallel pass is handed the index instead, so this is where the two would
    /// disagree if the search were doing something subtler than it looks.
    #[test]
    fn a_typechange_prints_alone_as_it_does_together() {
        use crate::test_repo::{commit_file, commit_index, stage, temp_repo};
        let (_d, repo) = temp_repo();
        commit_file(&repo, "t.txt", "a file\n", "base");
        let wd = repo.workdir().unwrap().to_path_buf();
        std::fs::remove_file(wd.join("t.txt")).unwrap();
        std::os::unix::fs::symlink("elsewhere", wd.join("t.txt")).unwrap();
        stage(&repo, "t.txt");
        let oid = {
            let mut index = repo.index().unwrap();
            commit_index(&repo, &mut index, "file becomes a symlink")
        };
        let diff = diff_of(&repo, oid, base_settings());
        assert_eq!(whole_diff_rows(&diff), per_delta_rows(&diff), "typechange");
    }
}
