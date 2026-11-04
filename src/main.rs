// gitkay is a native Wayland application and was already unix-only in practice
// (`arboard::SetExtLinux` below, the mode handling in `apply::restore_binary`, the
// symlink tests). Stating it once, here, is what lets the write layer treat git
// paths as the raw bytes they are: the alternative is a lossy per-platform
// fallback that silently matches nothing and reports success — see
// `diff::path_from_bytes`.
#[cfg(not(unix))]
compile_error!("gitkay is unix-only: git paths are raw bytes, with no portable equivalent");

use arboard::SetExtLinux;
use eframe::egui;
use git2::Repository;
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;

mod apply;
mod cli;
mod commitgraph;
mod config;
mod datefmt;
mod diff;
mod diff_cache;
mod diff_highlight;
mod diff_store;
mod diffstat;
mod graph;
mod highlight;
mod history;
mod mem;
mod prefetch;
mod reaper;
#[cfg(test)]
mod test_repo;
mod testcode;
mod textconv;
mod topo;
mod word_diff;
mod workers;
use config::{FileListLayout, Fonts, Role};
use datefmt::{RELATIVE_DATE_SAMPLE, format_commit_time, format_relative_time};
use diff::{
    BuildEnv, CommitKind, CommitStats, DiffAnchor, DiffData, DiffLines, DiffPhase, DiffProgress,
    DiffProgressReport, DiffSettings, DiffSource, FileEntry, LineKind, LineNoGutter, LineRef,
    RowScope, StatsWant, capture_anchor, emphasize_rows, file_index_at_line,
    file_index_at_line_opt, file_line_starts, get_diff_data, hash_diff_content, is_real_commit,
    next_file_line, resolve_anchor,
};
use diff_cache::DiffCache;
use diff_highlight::{
    HighlightJob, HighlightMsg, HighlightService, band_warmable, highlight_on_frame_loop,
    highlight_worker, pending_files, spawn_prewarm,
};
use diff_store::DiffStore;
use graph::{GraphLayoutState, GraphRow, layout_graph_rows};
use highlight::{DiffBg, Highlighter};
use history::{
    CommitInfo, HISTORY_OID_CAP, HistoryWalk, PROVISIONAL_HISTORY_DELAY, RefKind, ScopeNotice,
    SeekMiss, TipPaths, diff_paths_for, load_history, provisional_commits, provisional_scope,
    scope_notice,
};
use prefetch::{
    ClaimKind, InflightClaim, InflightKeys, PoolHandle, PrefetchBudget, PrefetchTarget, StatsJob,
    StatsResult, WarmResult, adopt_warm, is_claimed, lock_inflight, prefetch_anchor,
    prefetch_targets, spawn_prefetch_pool, unadopt_warm, view_moved_enough, warm_band,
};
use textconv::Textconv;
use workers::{
    DiffLoadJob, DiffLoadResult, ForegroundJob, HistoryJob, HistoryJobKind, HistoryLoad,
    HistoryResult, PreHighlight, next_history_page, run_foreground_job, spawn_foreground_workers,
};

/// A monotonic supersession token shared between the UI thread and a background worker.
/// The UI calls `bump()` on each dispatch to get a fresh token that supersedes every
/// earlier one; a worker (holding a clone) keeps its dispatch token and calls
/// `is_current(token)` to check it hasn't been superseded — before running and before
/// applying its result. Arc-backed, so it clones cheaply into worker closures. Replaces
/// the three hand-rolled `Arc<AtomicU64>` counters, so the "bump once per dispatch;
/// workers compare, never write" invariant lives in one place.
#[derive(Clone, Default)]
struct Epoch(Arc<AtomicU64>);

impl Epoch {
    /// Advance to a fresh token, superseding all earlier ones, and return it.
    fn bump(&self) -> u64 {
        self.0.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// The latest token issued (0 before any `bump`). For callers that remember a value
    /// and watch it change, rather than validating a token they hold.
    fn current(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }

    /// Whether `token` is still the latest issued — i.e. no later `bump()` has run.
    fn is_current(&self, token: u64) -> bool {
        self.current() == token
    }
}

/// The visible diff-file range the UI publishes (lock-free) for the background
/// worker to prioritise. `lo..=hi` are the on-screen files; `page_lo..=page_hi`
/// extend that by one viewport's worth of *lines* in each direction (computed
/// from row positions, so it's line-accurate regardless of file sizes).
struct VisibleRange {
    lo: AtomicUsize,
    hi: AtomicUsize,
    page_lo: AtomicUsize,
    page_hi: AtomicUsize,
}

/// One observation of `VisibleRange` — where the reader is, in file indices.
///
/// A named struct rather than the `(usize, usize, usize, usize)` this used to be passed
/// around as: all four fields are the same type, so `store` destructured them
/// positionally and `pick_file` took them as four positional parameters, where swapping
/// `page_lo` and `page_hi` compiles cleanly and reads on screen as the worker colouring
/// the wrong end of the diff.
///
/// It also gives `visible` one definition. The picker and the worker's preempt check
/// both need it, and each spelled `(lo..=hi).contains(&fi)` out — against *different*
/// observations of the same four atomics, so the decision to ABANDON a file was taken
/// against a window the picker never saw. Should the band ever gain a term (the
/// word-diff window's equivalent already adds "plus any pending scroll target"), those
/// two would disagree and the worker would thrash between files with nothing logged.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FileWindow {
    /// First and last file on screen.
    lo: usize,
    hi: usize,
    /// Extended by one viewport's worth of lines either side, for read-ahead.
    page_lo: usize,
    page_hi: usize,
}

impl FileWindow {
    /// Is this file on screen right now?
    const fn visible(&self, fi: usize) -> bool {
        self.lo <= fi && fi <= self.hi
    }
}

impl VisibleRange {
    /// The file-index window for a viewport covering `rows`: the files on screen,
    /// plus one viewport's worth either side for read-ahead.
    ///
    /// Shared by the render's `on_visible` closure and by
    /// `ensure_diff_highlighted`'s seeding of a fresh window, so the two cannot
    /// drift — and the seeding is the point. Left at zeros, a fresh window makes
    /// `pick_file` choose file 0 whatever the reader is looking at, and the worker
    /// only switches after finishing a whole `HIGHLIGHT_CHUNK` and noticing the
    /// render has corrected it. At the ~0.5ms/line syntect costs on a loaded
    /// machine that is ~128ms spent colouring the wrong end of the diff, which is
    /// exactly the unstyled flash a cache hit of a part-highlighted diff shows.
    fn window(starts: &[(usize, usize)], rows: std::ops::Range<usize>) -> FileWindow {
        if rows.start >= rows.end {
            return FileWindow {
                lo: 0,
                hi: 0,
                page_lo: 0,
                page_hi: 0,
            };
        }
        let vh = rows.end - rows.start;
        FileWindow {
            lo: file_index_at_line(starts, rows.start),
            hi: file_index_at_line(starts, rows.end - 1),
            page_lo: file_index_at_line(starts, rows.start.saturating_sub(vh)),
            page_hi: file_index_at_line(starts, rows.end - 1 + vh),
        }
    }

    /// Publish a window for the worker to read on its next chunk boundary.
    fn store(&self, w: FileWindow) {
        self.lo.store(w.lo, Ordering::Relaxed);
        self.hi.store(w.hi, Ordering::Relaxed);
        self.page_lo.store(w.page_lo, Ordering::Relaxed);
        self.page_hi.store(w.page_hi, Ordering::Relaxed);
    }

    /// Read the published window back — ONE observation, so everything decided from it
    /// is decided against the same window. The four loads are `Relaxed` and can each
    /// see a different `store`; that was already true and costs at most a chunk of
    /// colour in the wrong place, where two separate reads cost a disagreement between
    /// the picker and the preempt.
    pub fn snapshot(&self) -> FileWindow {
        FileWindow {
            lo: self.lo.load(Ordering::Relaxed),
            hi: self.hi.load(Ordering::Relaxed),
            page_lo: self.page_lo.load(Ordering::Relaxed),
            page_hi: self.page_hi.load(Ordering::Relaxed),
        }
    }
}

/// Where the diff pane is looking, written by the render's `on_visible` closure and
/// read by everything that acts on the reader's position: the file sidebar's
/// tracking, the scroll anchor, the word-diff and highlight windows, the page keys.
///
/// **Both coordinate systems, deliberately.** Without soft wrapping they are the
/// same number and one field would do; with it a screenful of *visual rows* can be a
/// handful of *logical lines*, and the consumers want different ones. Everything
/// that indexes `diff_lines` — every consumer but one — wants lines; only the Space
/// page-scroll, which moves the viewport by half a screen, wants rows. Storing one
/// and deriving the other is what cannot be done: a visual row carries a sub-row
/// index that `row_of_line` cannot recover, so a Space press from inside a
/// screens-tall line would jump back to that line's first row instead of advancing.
///
/// Atomics rather than fields on `GitkApp` because the render writes them from
/// inside closures that hold `&self`. `Relaxed` throughout: each is one frame's
/// observation of a value that moves every frame, and a torn read costs a frame of
/// staleness — which the readers already tolerate, being a frame behind by
/// construction.
#[derive(Default)]
struct DiffViewport {
    /// Logical line of the first visible row.
    top_line: AtomicUsize,
    /// Visual row at the top of the viewport — equal to `top_line` unless a line
    /// above it wrapped, and carrying the sub-row when the top row is a
    /// continuation.
    top_row: AtomicUsize,
    /// Visual rows the viewport holds — the true screenful, even where the padding
    /// rows clamp the real range short.
    rows: AtomicUsize,
    /// Logical lines those rows DRAW. Never more than `rows`, and far fewer when one
    /// wrapped line fills the screen.
    ///
    /// Unlike `rows` this is the REAL count, not the screenful: at the end of a
    /// diff, where the padding rows clamp the visible range short, it reports the
    /// lines that are actually there. Every consumer indexes `diff_lines` with it,
    /// so the honest count is the useful one — a screenful's worth of lines that do
    /// not exist would only widen a read-ahead window past the end.
    ///
    /// **Which is why it is the drawn count and not the SPAN.** `VisibleDiff::lines`
    /// is contiguous, so under a side filter it covers the hidden lines between the
    /// first visible row and the last — and a hidden run is unbounded: in `Old`, a
    /// commit that adds a large file draws that file as two header rows while the
    /// span reaches over its whole body. Every reader here is asking "how much is on
    /// screen" as a read-ahead magnitude, and each multiplies it: the word-diff
    /// window is `3 ×` this, so an unclamped value put a per-frame walk over the
    /// whole diff on the frame loop. Clamping to `rows` restores the bound the
    /// paragraph above states, and is a no-op without a filter, where the span IS the
    /// drawn count. The SPAN is what the render reports and what
    /// `lines_of_rows` must return — the sidebar's file tracking reads `top_line`
    /// off its start — so the two answers are separated here rather than there.
    lines: AtomicUsize,
}

impl DiffViewport {
    /// Read one field. Every load goes through here so the ordering is stated once.
    fn get(field: &AtomicUsize) -> usize {
        field.load(Ordering::Relaxed)
    }

    fn top_line(&self) -> usize {
        Self::get(&self.top_line)
    }

    fn top_row(&self) -> usize {
        Self::get(&self.top_row)
    }

    fn rows(&self) -> usize {
        Self::get(&self.rows)
    }

    fn lines(&self) -> usize {
        Self::get(&self.lines)
    }

    /// Publish this frame's position.
    ///
    /// Takes the observation itself rather than four bare `usize`s: this is the one
    /// place the two coordinate systems meet, and `rows`/`lines` mean different things
    /// on either side of the call, so a positional list is exactly where they could be
    /// swapped without a type error.
    fn store(&self, v: &VisibleDiff) {
        self.top_line.store(v.lines.start, Ordering::Relaxed);
        self.top_row.store(v.top_row, Ordering::Relaxed);
        self.rows.store(v.rows, Ordering::Relaxed);
        // Clamped, and the field's own doc says why: the reported range is a
        // contiguous SPAN, which a side filter makes unbounded.
        self.lines
            .store(v.lines.len().min(v.rows.max(1)), Ordering::Relaxed);
    }

    /// Put the pane back at the top — what a freshly installed diff needs, since
    /// the render's closure will not have run for it yet.
    fn reset_top(&self) {
        self.top_line.store(0, Ordering::Relaxed);
        self.top_row.store(0, Ordering::Relaxed);
    }
}

// ── Commit data ──────────────────────────────────────────────────────────

/// Line budget the diff cache's BYTE budget is derived from (`diff_cache_byte_budget`).
/// The LRU evicts by heap bytes (`DiffData::heap_bytes`), so this is a ceiling expressed
/// through lines at `BYTES_PER_CACHED_LINE`, not a count of cached lines.
///
/// Sized so that **no diff a real repo produces gets refused a cache entry**, and so
/// that several `warm_band`s fit beside it. Two numbers set it:
///
/// - A ~54-row band averaged ~1,930 lines a row on a real repo, so a band is ~104k
///   lines. At `100_000` — where this sat — the cache held barely one band and evicted
///   during ordinary navigation, which defeats warming a window out of view at all.
/// - The largest single diff observed on that repo was **133,460 lines**.
///   `PREFETCH_MAX_ENTRY_LINES` is a *fraction* of this budget, so admitting that row
///   speculatively is what fixes the size: 8 × 133,460 ≈ 1.07M, rounded up here for
///   headroom.
///
/// **Cost, measured from the structs rather than guessed:** a row is 20 B
/// (`size_of`), pointing into the diff's text arena, where its text costs its bytes and
/// nothing more — no per-row header, no allocator overhead — so ~20 B plus the line's
/// text. A span is 24 B (`highlight::Span` is `(Color32, Range<usize>)` — byte offsets
/// INTO the shared text, not an owned string per token, which an earlier version of
/// this comment had wrong and priced ~3× too high). Spans are not part of the row: they
/// live in `PerRow` beside it, so a `DiffOnly` entry pays none of them.
///
/// **The two constants were sized under the old row representation**, where every row
/// was its own allocation, and the figures below were measured then. A row now costs
/// 20 B plus its text, well under what those figures carry per row, so at an unchanged
/// `BYTES_PER_CACHED_LINE` the same byte budget holds more lines than this ceiling
/// names — the cache itself is byte-weighed and still fills to its budget, so the
/// sizing rationale (a band several times over, and the largest observed diff
/// admitted) still holds, with headroom.
///
/// Measured on 300 commits each of two real repos (`DiffData::heap_bytes`): a `DiffOnly`
/// entry runs ~115-130 B/line (worst seen 2,132 B/line, a few very long lines), a
/// highlighted one ~400-450 B/line — ~5-8 spans a row at 24 B, held at near-exact
/// capacity since `tokenize_line` sizes its `Vec` up front (an in-place `collect` had
/// left ~2x the slots, and highlighted entries at ~590-600 B/line). These figures were
/// measured before the text arena, when every row also owned its text: they
/// exclude allocator overhead (~8-24 B per allocation), which today applies only to the
/// span `Vec`s (the arena's chunks are few and large), so the 10-20% gap under RSS for
/// short lines no longer holds.
///
/// The cache weighs entries by those heap bytes, so it fills to its byte budget
/// (`BYTES_PER_CACHED_LINE` x this ceiling, ~348 MB) whatever the highlighted/`DiffOnly`
/// mix: a mostly-`DiffOnly` cache holds far more lines than the budget names, a fully
/// highlighted one fewer. That is a deliberate trade of memory for never re-diffing, and
/// this is the one dial — turning it down scales the byte budget and both prefetch
/// bounds with it.
const DIFF_CACHE_LINE_CEILING: usize = 1_200_000;
/// Floor on the derived cache, so a machine already short of memory still caches
/// something. `DiffCache::insert` keeps at least one entry regardless, so this is about
/// the app staying useful rather than about it working at all.
/// The value gitkay shipped with before the ceiling was raised (~29MB), so the floor is
/// a budget known to work rather than a guess — and it keeps `PREFETCH_MAX_ENTRY_LINES`
/// above `PREFETCH_MAX_HIGHLIGHT_LINES` at every budget the derivation can produce,
/// which the `const` block asserts.
const DIFF_CACHE_LINE_FLOOR: usize = 100_000;
/// Share of the memory budget the diff cache may hold. The rest is for everything else
/// gitkay allocates — the live diff, the pool's transient blobs, egui's own buffers.
const CACHE_SHARE_PERCENT: u64 = 25;
/// Bytes one cached line is assumed to cost. Converts the line budget into the cache's
/// BYTE budget (`diff_cache_byte_budget`) — the cache itself is no longer line-shaped —
/// and keeps the prefetch bounds, which stay line-shaped, scaling with the same dial.
/// A rough figure between the measured `DiffOnly` and highlighted costs (see
/// `DIFF_CACHE_LINE_CEILING`).
const BYTES_PER_CACHED_LINE: u64 = 290;

/// The diff cache's line budget, from the system's memory where it will say.
///
/// Derived rather than fixed because `DIFF_CACHE_LINE_CEILING` was sized against a
/// 24-core workstation: it is ~350MB, which is reasonable there and absurd on an 8GB
/// laptop. The derivation can only ever **lower** it — the ceiling is a deliberate
/// choice (it is what admits the largest diff a real repo produced), and more cache
/// than that buys nothing, so a big machine keeps today's behaviour exactly.
///
/// `mem::usable_bytes` has already held back 10% of total, so what is divided here is
/// memory the machine can genuinely spare. Logged at startup, because a value that
/// varies by machine and by moment is otherwise impossible to reason about from a bug
/// report.
fn diff_cache_line_budget() -> usize {
    let derived = mem::usable_bytes().map_or(DIFF_CACHE_LINE_CEILING, |usable| {
        usize::try_from(usable / 100 * CACHE_SHARE_PERCENT / BYTES_PER_CACHED_LINE)
            .unwrap_or(usize::MAX)
    });
    let budget = derived.clamp(DIFF_CACHE_LINE_FLOOR, DIFF_CACHE_LINE_CEILING);
    log::debug!(
        "memory: diff cache budget {budget} lines (~{}MB){}",
        budget as u64 * BYTES_PER_CACHED_LINE / 1024 / 1024,
        if budget < DIFF_CACHE_LINE_CEILING {
            " — lowered from the ceiling by available memory"
        } else {
            ""
        }
    );
    budget
}

/// The diff cache's budget in heap BYTES — what `DiffData::heap_bytes` weighs entries
/// in. Derived from the line budget at `BYTES_PER_CACHED_LINE`, so there is still one
/// dial: the prefetch bounds are fractions of the line budget, and this moves with it.
/// What changed is only what an entry is charged — its measured bytes rather than its
/// line count — so a diff of a few enormous lines is no longer weighed like a short one.
fn diff_cache_byte_budget(line_budget: usize) -> usize {
    line_budget.saturating_mul(usize::try_from(BYTES_PER_CACHED_LINE).unwrap_or(usize::MAX))
}
/// Real commits loaded by the startup walk. The `all_loaded` derivation compares
/// the loaded count against this same constant (and the watcher-reload floor
/// reuses it), so the initial window, the fallback load, and the "is there more?"
/// check can't drift apart.
const INITIAL_COMMITS: usize = 200;
/// Real commits appended per lazy-load extension when scrolling near the bottom.
const LOAD_BATCH: usize = 500;

/// Debounce window for watcher-triggered reloads: a burst of `.git` writes
/// (rebase, fetch) coalesces into one reload after it settles, instead of a
/// synchronous history walk per event. Short enough that a single commit /
/// checkout still feels immediate.
const RELOAD_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(200);

/// Debounce for diff loads driven by a BURST of input, where every event but the
/// last names a state the reader is passing through: search keystrokes (each changed
/// keystroke selects and centers its match instantly, but typing "fix bug" must not
/// spawn seven diff workers) and wheel steps over the context width (the number
/// tracks the wheel, the patch is rebuilt once the wheel stops). A click or a
/// keypress is self-limiting and loads immediately instead.
///
/// It cannot be left to supersession, which drops a stale result but never cancels a
/// running build: with `FOREGROUND_WORKERS` free, a flick starts several complete
/// `get_diff_data` runs — on the one path deliberately unguarded by
/// `probe_row_cost`, so a big-blob or textconv-driven commit forks seconds of work
/// per step — and then refuses to cache any of them, `key_is_current` being false by
/// the time they land. Short enough that the diff still feels immediate on settling.
const DIFF_LOAD_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(120);

/// How often the frame loop looks again at a producer that cannot wake it.
///
/// Three threads answer over an `mpsc` with no `egui::Context` to repaint with — the
/// prewarm (it starts in `main()`, before the window exists), the deferred fonts, and
/// the history walks — so each polls instead. One constant rather than three literals
/// because the reason is one reason: near a frame's worth of latency on a handover
/// nobody is watching the clock for. Every other timer in this file is named; these
/// three cross-referenced each other in comments instead.
const POLL_TICK: std::time::Duration = std::time::Duration::from_millis(33);

/// How long an async diff load may run before the "Loading diff…" placeholder is
/// shown. A load that resolves faster than this (a small uncached diff) never flashes
/// the placeholder — the pane just swaps straight to the new diff, so quick jumps
/// through cold history don't strobe. Only a genuinely slow load (a large diff, or
/// copy detection) crosses the threshold and shows the placeholder.
const DIFF_PLACEHOLDER_DELAY: std::time::Duration = std::time::Duration::from_millis(100);

/// How slow a diff install has to be before it says what it spent the time on. Below
/// this it is a normal frame and the line would be noise; above it, the reader felt it.
const DIFF_INSTALL_SLOW: std::time::Duration = std::time::Duration::from_millis(50);

// Asserted at compile time rather than in a test, so a bad edit fails the build
// instead of one suite nobody may run.
const _: () = {
    assert!(
        SHA_SAMPLE.len() == history::SHORT_SHA_LEN,
        "the SHA column is measured from this sample and filled by `CommitInfo::new`, \
         so a sample of the wrong width mismeasures every column to its right"
    );
    assert!(
        CONTEXT_SAMPLE.len() == MAX_DIFF_CONTEXT.ilog10() as usize + 1,
        "the context cell is measured from this sample, so a sample narrower than the \
         widest width it must hold lets the number shove the `+` button as it grows"
    );
    // The rest of these live beside the constants they check — `diff_highlight`,
    // `workers`, `prefetch` — which is where the constants themselves now are. What is
    // left here is the pair that compares a UI sample against something else's width,
    // because the samples are the UI's own.
};

/// Everything a cached diff's content + spans depend on. `diff_bg` is excluded
/// (it's a render-time tint, not baked into spans). `content` is what pins the row's
/// contents when its oid does not: 0 for real commits (the immutable oid already
/// pins it), a hash of the ENDPOINTS for the combined range row (two fixed oids naming
/// two immutable trees), and a hash of the generated diff text for the uncommitted and
/// staged entries — whose content tracks the working tree, so the same sentinel oid
/// must not serve a stale highlighted diff. Only that last pair can be hashed after
/// the fact; see `CommitKind::content_hashed_after_diff`.
#[derive(Clone, PartialEq, Eq, Hash)]
struct DiffCacheKey {
    oid: git2::Oid,
    /// The diff-shaping options (context, whitespace, stats, rename/copy detection).
    /// Embedding the whole `DiffSettings` — rather than copying its fields out — keeps a
    /// new diff-affecting setting to a single edit site and stops the cache key from
    /// drifting out of sync with the diff it keys.
    settings: DiffSettings,
    theme: highlight::EmbeddedThemeName,
    enabled: bool,
    content: u64,
    /// The repo's textconv drivers, as `Textconv` fingerprints them — `0` until one
    /// has been re-resolved and found to have MOVED (`GitkApp::diff_drivers`).
    ///
    /// A driver decides a driven file's whole body, so an edited `diff.<name>.textconv`
    /// changes the diff without touching the oid or any setting here — the same shape
    /// as the attributes and config inputs `diff_store::StoreContext` folds in, and for
    /// the same reason: an entry built under the old command must MISS rather than be
    /// swept up by an eviction that has to be remembered everywhere. It is what stops a
    /// warm still running under the pre-edit map from landing back in the cache the
    /// edit just cleared, and what lets `load_selected_diff` rebuild the pane the reader
    /// is looking at instead of early-returning on an identical key.
    drivers: u64,
    /// `[diff.languages]`, as `highlight::languages_fingerprint` reduces it.
    ///
    /// The map decides which grammar a file is tokenized with, so an edited one
    /// changes a cached diff's SPANS without moving the oid or any setting here. In
    /// the key for exactly the reason `drivers` is: an entry tokenized under the old
    /// map misses, instead of needing an eviction that every dispatch site and every
    /// in-flight worker has to be told about.
    ///
    /// It is the last of the four span settings that needed one. `theme` and `enabled`
    /// are their own fields above; `diff_bg` is NOT here and does not belong here,
    /// because it reaches no span at all — it decides `DiffPalette::added_bg` /
    /// `deleted_bg`, which `diff_row_job` reads live from `self.diff_palette` at render
    /// time, and the one palette-derived span (`tokenize`'s grammar-hiccup fallback)
    /// takes `foreground`, which is theme-derived. So a `diff_bg` change recolours
    /// rows without invalidating anything, which is why the reload no longer clears
    /// the cache.
    languages: u64,
}

impl DiffCacheKey {
    /// True when the keys are identical apart from their content hash — i.e. they name
    /// the same (virtual) diff at possibly different working-tree states. Destructures
    /// exhaustively so a newly added key field can't silently be left out.
    fn same_modulo_content(&self, other: &Self) -> bool {
        let Self {
            oid,
            settings,
            theme,
            enabled,
            content: _,
            drivers,
            languages,
        } = other;
        self.oid == *oid
            && self.settings == *settings
            && self.theme == *theme
            && self.enabled == *enabled
            && self.drivers == *drivers
            && self.languages == *languages
    }
}

/// The four settings that decide a diff's SPANS: whether to tokenize at all, and
/// with which theme, row backgrounds and extension→grammar map.
///
/// One struct so the config reload can compare and assign it whole. As four loose
/// `GitkApp` fields the comparison was a four-term `||` chain that a fifth setting
/// could silently miss — and missing it is not a lost frame: every cached diff keeps
/// yesterday's colours, sticky via `diff_cache.contains`, for the rest of the session
/// with nothing logged. `DiffSettings` is compared whole for exactly this reason.
///
/// Three of the four are in `DiffCacheKey`: `enabled` and `theme` as their own
/// fields, `languages` as a fingerprint. The fourth, `diff_bg`, is deliberately not —
/// it shapes no span at all, only the row backgrounds `diff_row_job` reads live from
/// `self.diff_palette`. So a stale cache entry MISSES rather than needing to be swept
/// up, which is why the reload neither clears the cache nor carries a span epoch.
#[derive(Clone, PartialEq)]
struct SpanSettings {
    /// false ⇒ original flat per-line colouring, no tokenizing at all.
    enabled: bool,
    /// Configured syntax theme (validated at the config boundary).
    theme: highlight::EmbeddedThemeName,
    /// Add/del row background mode + colours.
    diff_bg: DiffBg,
    /// `[diff.languages]`: extensions syntect has no grammar for, and what to
    /// highlight them as. Held so the highlighter can be rebuilt with it — on the
    /// prewarm install, the synchronous fallback, and a config reload.
    languages: highlight::LanguageMap,
}

/// Whether `oid`'s lowercase hex starts with `prefix`, without allocating the full hex
/// string — the search filter runs this over every commit on each keystroke. `prefix`
/// is expected lowercase; any non-hex byte simply never matches.
fn oid_hex_starts_with(oid: git2::Oid, prefix: &str) -> bool {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let bytes = oid.as_bytes();
    if prefix.len() > bytes.len() * 2 {
        return false;
    }
    prefix.bytes().enumerate().all(|(i, want)| {
        let byte = bytes[i / 2];
        let nibble = if i % 2 == 0 { byte >> 4 } else { byte & 0x0f };
        HEX[nibble as usize] == want
    })
}

/// The query as a hash prefix worth looking up past the loaded rows: 7–40 chars, all
/// lowercase hex. `q` is already lowercased.
///
/// Seven is git's default abbreviation, and the floor is what keeps a hash being typed
/// from firing a load per keystroke: `2`, `20`, `20b` would each reach a different
/// commit.
fn sha_query(q: &str) -> Option<&str> {
    ((7..=40).contains(&q.len()) && q.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .then_some(q)
}

/// The first position at or after `from` in the walk's ordered oids whose hex starts
/// with `prefix`.
fn history_position(oids: &[git2::Oid], prefix: &str, from: usize) -> Option<usize> {
    let after = oids.get(from..)?;
    let i = after
        .iter()
        .position(|&oid| oid_hex_starts_with(oid, prefix))?;
    Some(from + i)
}

/// Width in points of `s` laid out on one line in `font` — the measurement the elide
/// helpers binary-search against. Color doesn't affect width, so any is fine.
fn text_width(painter: &egui::Painter, s: &str, font: &egui::FontId) -> f32 {
    painter
        .layout_no_wrap(s.to_string(), font.clone(), egui::Color32::WHITE)
        .size()
        .x
}

/// Largest `k` in `1..=n-1` whose candidate (built by `cand`, which keeps `k` chars
/// plus an ellipsis) still fits `max_width`. Candidates widen monotonically with `k`,
/// so this binary-searches instead of trimming a char at a time; returns a bare "…"
/// when not even one kept char fits. Shared body of `left_elide`/`right_elide`, which
/// handle the "whole string already fits" fast path before calling.
fn elide_bsearch(
    n: usize,
    max_width: f32,
    measure: impl Fn(&str) -> f32,
    cand: impl Fn(usize) -> String,
) -> String {
    let mut best = 0usize;
    let (mut lo, mut hi) = (1usize, n.saturating_sub(1));
    while lo <= hi {
        let mid = usize::midpoint(lo, hi); // lo >= 1 => mid >= 1, so `mid - 1` never underflows
        if measure(&cand(mid)) <= max_width {
            best = mid;
            lo = mid + 1;
        } else {
            hi = mid - 1;
        }
    }
    if best == 0 {
        "…".to_string()
    } else {
        cand(best)
    }
}

/// Fit `path` into `max_width` for left-aligned display: elide keeping the END,
/// prefixing a "…". Returns `path` unchanged when it already fits; otherwise the
/// longest trailing suffix that fits (so the filename + nearest dirs stay
/// visible), or `…` alone when even one char won't fit. `measure` returns a
/// string's rendered width and must be monotonic in suffix length. Pure (no
/// egui), so it is unit-testable.
fn left_elide(path: &str, max_width: f32, measure: impl Fn(&str) -> f32) -> String {
    left_elide_measured(path, measure(path), max_width, measure)
}

/// `left_elide` for a caller that has already measured `path`, so the fits-as-is test
/// costs nothing.
///
/// `measure` lays the string out to measure it (`text_width` allocates a `String` and
/// hits the galley cache), and `draw_dir_header` needs the tail's width anyway to
/// budget the dimmed ancestor beside it — so without this it measured the same tail
/// twice per directory header, every frame, unvirtualized.
fn left_elide_measured(
    path: &str,
    width: f32,
    max_width: f32,
    measure: impl Fn(&str) -> f32,
) -> String {
    if width <= max_width {
        return path.to_string();
    }
    // Byte offset where each char starts, so a kept suffix slices on a char boundary.
    let offsets: Vec<usize> = path.char_indices().map(|(i, _)| i).collect();
    let n = offsets.len();
    // Candidate for keeping the last `k` chars (1..=n-1): "…" + path[offsets[n-k]..].
    elide_bsearch(n, max_width, &measure, |k| {
        format!("…{}", &path[offsets[n - k]..])
    })
}

/// Like `left_elide` but keeps the START of `s` and drops the tail with a
/// trailing "…". For labels (basenames) whose distinguishing part is the front,
/// where dropping the leading chars would hide what tells two files apart.
fn right_elide(s: &str, max_width: f32, measure: impl Fn(&str) -> f32) -> String {
    if measure(s) <= max_width {
        return s.to_string();
    }
    // Byte offset where each char starts, so a kept prefix slices on a char boundary.
    let offsets: Vec<usize> = s.char_indices().map(|(i, _)| i).collect();
    let n = offsets.len();
    // Candidate keeping the first `k` chars (1..=n-1): s[..offsets[k]] + "…".
    elide_bsearch(n, max_width, &measure, |k| format!("{}…", &s[..offsets[k]]))
}

/// One rendered row of the file-list sidebar.
enum FileListRow {
    /// A directory header (grouped layout only): the dir path with trailing `/` — or,
    /// for a Maven `src/main/` directory merged with its `src/test/` mirror, the
    /// shorter `module · package/` label `dir_header` gives it — plus
    /// `dim_len`, the byte length of the leading path it shares with the header above
    /// it. Precomputed at build time (the header sequence is fixed per rebuild) and
    /// drawn dimmed by `draw_dir_header`, so the draw loop needn't re-derive it per frame.
    Header { label: String, dim_len: usize },
    /// A file row. `idx` indexes `diff_files`; `label` is what to draw.
    File {
        idx: usize,
        label: String,
        indented: bool,
        /// Test code (`testcode::is_test_path`) — decided here, once, and read back
        /// by `resync_file_layout` into the per-file `file_is_test` both bars draw from.
        test: bool,
    },
}

/// One file's cached `+n`/`-n` stat galleys. Both always exist — a zero count
/// draws as `+0`/`-0`, so there is no "nothing to draw" case.
type StatGalleys = (Arc<egui::Galley>, Arc<egui::Galley>);

/// Lazily-built render caches for the file-list sidebar. The sidebar isn't
/// row-virtualized — every row draws every frame — so per-row text is elided and
/// laid out into galleys once, not re-allocated and re-measured per frame. Scoped
/// to the current `file_rows`: `resync_file_layout` resets it (a font change must
/// too), and `ensure` drops the elided labels whenever the row width changes
/// (sidebar drag / window resize) and everything whenever the text scale does.
#[derive(Default)]
struct SidebarCache {
    /// Per file index: the stat galleys, `None` until first drawn.
    stats: Vec<Option<StatGalleys>>,
    /// The row width the elided labels below were computed for.
    elide_width: f32,
    /// The `pixels_per_point` every galley below was laid out at.
    scale: f32,
    /// Per file index: the label elided for `elide_width`, laid out in
    /// `Color32::PLACEHOLDER` so the normal/hover color applies at paint time
    /// (one galley serves both states).
    elided: Vec<Option<Arc<egui::Galley>>>,
}

impl SidebarCache {
    /// Size both caches for `files` entries and key the elided labels to `width`:
    /// a width change drops only the elided labels (the stat galleys are
    /// width-independent), a size mismatch (fresh diff) drops both.
    ///
    /// `scale` drops both as well, and is a KEY rather than something the zoom
    /// handler remembers to reset: a galley holds glyph UVs into the font atlas
    /// built for one `pixels_per_point`, and that value moves for two unrelated
    /// reasons — the UI zoom, and the window meeting a monitor of a different DPI,
    /// which nothing in this app is otherwise told about. Keyed here, neither can
    /// be forgotten, and the value asked for is exactly the one the galleys will
    /// be built at this frame.
    fn ensure(&mut self, files: usize, width: f32, scale: f32) {
        if self.scale != scale {
            self.scale = scale;
            self.stats.clear();
            self.elided.clear();
        }
        if self.stats.len() != files {
            self.stats = vec![None; files];
        }
        if self.elided.len() != files || self.elide_width != width {
            self.elided = vec![None; files];
            self.elide_width = width;
        }
    }
}

/// Per-frame context threaded through the sidebar's file-row draws: the shared
/// row height, the diff-tracked current file, and the render cache (taken out of
/// `GitkApp` for the loop, so the `&self` draws can fill it).
struct SidebarFrame<'c> {
    row_h: f32,
    current_file: Option<usize>,
    /// Where `current_file`'s row was drawn, filled by `draw_file_row` — the one
    /// place that knows it, the list not being virtualized and so having no
    /// arithmetic a caller could use instead (directory headers and file rows are
    /// different heights, and `indented` varies). Read by the caller to keep that row
    /// scrolled into view as the diff moves under it.
    current_rect: Option<egui::Rect>,
    cache: &'c mut SidebarCache,
    /// The write request chosen from a row's context menu, if any — filled by
    /// `draw_file_row` (an `&self` method) and drained by the caller once the
    /// row loop's borrows have ended.
    pending_apply: Option<apply::ApplyRequest>,
    /// Which diff these rows belong to — mixed into each row's widget id so an
    /// open context menu cannot outlive the diff it was opened over. See
    /// `diff_menu_salt`.
    menu_salt: u64,
    /// Is any popup open this frame? Probed once here rather than per row, so a
    /// non-hovered row can skip attaching its context menu entirely — see
    /// `draw_file_row`.
    any_menu_open: bool,
}

/// Split a path into (directory-with-trailing-slash, basename). The directory is
/// "" for a root-level file. Slices only at an ASCII `/`, so multibyte-safe.
fn split_dir(path: &str) -> (&str, &str) {
    path.rfind('/')
        .map_or(("", path), |i| (&path[..=i], &path[i + 1..]))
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
fn build_file_rows(files: &[(&str, Option<&str>)], layout: FileListLayout) -> Vec<FileListRow> {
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

/// The settings that can change a diffstat COUNT — deliberately not the whole
/// `DiffSettings` comparison the config reload uses elsewhere.
///
/// `context` changes how much surrounding text a patch carries, never how many
/// lines changed, and `show_stats` is presentation-only. Clearing the stats map
/// on either would blank the entire column and recompute a screenful of diffs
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
/// added, so a count-affecting setting would silently stay out:
/// `invalidate_stats_if_counts_changed` would never fire and `stats_harvestable`
/// would wave the pre-toggle numbers through, leaving the column permanently
/// disagreeing with the sidebar beside it.
const fn stats_relevant(s: DiffSettings) -> (bool, bool, bool, bool, bool) {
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

/// Whether a row's recorded stats answer what the column asks for — the one rule both
/// `stats_targets` (which rows are owed) and `drain_stats_results` (did a landed answer
/// leave its row owed) apply, so the two cannot disagree.
fn stats_satisfy(entry: Option<&Option<CommitStats>>, want: StatsWant) -> bool {
    match entry {
        // Never computed — it needs computing.
        None => false,
        // Recorded as failed: re-queueing it every frame is exactly what that
        // record exists to prevent. `handle_git_reload` is what retries it.
        Some(None) => true,
        // Computed: enough only if it holds what is being asked for.
        Some(Some(s)) => want == StatsWant::FilesOnly || s.lines.answered(),
    }
}

/// Which visible rows still need their stats computed, for the `want` the
/// column is currently asking for.
///
/// Answers for whatever range it is handed, clamped to the list. The caller decides
/// which range: `dispatch_commit_stats` asks for the visible rows first and for
/// `warm_band` only once those are all known, so the column fills where the user is
/// looking before it warms where they might scroll.
///
/// A row is skipped only when what is already cached **satisfies `want`** —
/// "known" is not a property of the map alone. A `FilesOnly` entry carries
/// `LineStats::NotAsked`, so it answers a `FilesOnly` want and not a
/// `FilesAndLines` one; without this the row would keep its file count and
/// never grow line counts. `LineStats::Withheld` is the third state and the
/// reason that enum is not an `Option`: the row was asked and has nothing more
/// to give, so it must stop being offered — see `LineStats`. A failed row
/// (`Some(None)`) is skipped whatever the want, which is what stops a broken
/// object being re-queued every frame forever.
///
/// Keeping the want here rather than blanking the map when `line_count` is
/// switched on is what lets the file counts stay on screen while the line
/// counts fill in.
///
/// No in-flight parameter: a row being computed is not yet in `known`, so it reads as
/// unknown and is re-offered. The coordinator drops it, in `SubmitStats` — not in
/// `next_pool_job`, whose `busy_stats` check suppresses a queued copy only while the
/// row is still busy and so lets it run the moment the oid is released.
///
/// Deduped by oid (first appearance wins, order otherwise preserved) — a `--reflog`
/// view routinely shows the same oid at several visible indices (reset-and-back,
/// amends; see `finish_resync`). Duplicates would otherwise put N jobs for one commit
/// in the queue, where the claim makes all but one a wasted dequeue, and the returned
/// list is also what `dispatch_commit_stats` compares against `stats_submitted` to
/// decide whether anything changed — a list that varies with row *positions* rather
/// than with content would resubmit on every scroll.
///
/// `supplied_by_pane` is a virtual row whose own diff the pane is loading right now:
/// installing it hands the column its numbers (`sync_virtual_stats`), so a stats job for
/// it would be a second full worktree diff built to say the same thing.
fn stats_targets(
    commits: &[CommitInfo],
    view: std::ops::Range<usize>,
    known: &HashMap<git2::Oid, Option<CommitStats>>,
    want: StatsWant,
    supplied_by_pane: Option<git2::Oid>,
) -> Vec<git2::Oid> {
    let satisfied = |oid: &git2::Oid| stats_satisfy(known.get(oid), want);
    let mut seen = HashSet::new();
    commits
        .get(view.start.min(commits.len())..view.end.min(commits.len()))
        .unwrap_or_default()
        .iter()
        .map(|c| c.oid)
        .filter(|oid| !satisfied(oid) && Some(*oid) != supplied_by_pane)
        .filter(|oid| seen.insert(*oid))
        .collect()
}

/// Drop every cached stat and release every claim, then supersede the batch in
/// flight. Free rather than a method so the regression test drives the real
/// thing — the in-flight clear is the load-bearing line (see
/// `GitkApp::invalidate_commit_stats`), and a test that reimplemented these
/// three steps would stay green with it deleted.
fn invalidate_stats_state(
    known: &mut HashMap<git2::Oid, Option<CommitStats>>,
    submitted: &mut Vec<git2::Oid>,
    epoch: &Epoch,
) {
    known.clear();
    submitted.clear();
    epoch.bump();
}

/// Install the stats results that landed this frame. A result from before the last
/// invalidation is dropped — and clears `submitted`, so the next dispatch offers its row
/// again: while that job ran, the coordinator refused the row's fresh job as busy
/// (`busy_stats` is per oid), and with the target list unchanged nothing else would
/// re-offer it until the view moved.
fn drain_stats_results(
    known: &mut HashMap<git2::Oid, Option<CommitStats>>,
    submitted: &mut Vec<git2::Oid>,
    epoch: &Epoch,
    want: StatsWant,
    landed: impl IntoIterator<Item = StatsResult>,
) {
    for StatsResult {
        epoch: at,
        oid,
        stats,
    } in landed
    {
        if !epoch.is_current(at) {
            submitted.clear();
            continue;
        }
        // Answered less than is now asked (a FilesOnly job outran a switch to
        // `line_count`): the row is still owed, and its fresh job was refused while the
        // old one held the oid — so the unchanged target list must not hide it. Judged
        // on the ANSWER, not the entry: a failure leaves an older FilesOnly entry
        // standing, and re-opening on that would rebuild a failing diff every frame.
        let short = stats.is_some_and(|s| !stats_satisfy(Some(&Some(s)), want));
        install_stats_result(known, oid, stats);
        if short {
            submitted.clear();
        }
    }
}

/// Install one landed stats result. A `None` (failed) result must never clobber an
/// existing `Some(_)`.
///
/// With per-row jobs and a claim per oid, one result per oid is the normal path and a
/// `Some` always overwrites — `handle_git_reload` retrying a failed entry is the only
/// way an oid legitimately gets a second one. The `None` guard is deliberately kept as
/// defence rather than deleted as unreachable: the ordering that makes it matter (a
/// failure landing after a success for the same row) is a property of how jobs are
/// queued and claimed, and the cost of being wrong is a number silently replaced by a
/// blank. Free rather than inline in `drain_commit_stats` so the regression test drives
/// the real decision, not a model of it.
fn install_stats_result(
    known: &mut HashMap<git2::Oid, Option<CommitStats>>,
    oid: git2::Oid,
    stats: Option<CommitStats>,
) {
    match stats {
        // A result that answered the `+`/`-` question always installs. One that did
        // NOT must never overwrite one that did, and that is not defensive: the
        // costly/driven deferral in `run_stats_job` sends a `FilesOnly` count — i.e.
        // `LineStats::NotAsked` — and its whole premise is that the row's own diff
        // supplies the numbers instead, so it can land AFTER `cache_diff` has
        // harvested them. Downgrading is terminal: the deferral puts the oid in the
        // coordinator's `measured`, so `SubmitStats` filters that row out of every
        // later submission, while `stats_targets` reads `NotAsked` under a
        // `FilesAndLines` want as "still owed" and re-lists it every frame — a cell
        // blank for the session, and a band never warmed while the row is on screen.
        //
        // Nor may a `Withheld` overwrite real counts: `run_stats_job` withholds a driven
        // virtual row's `+`/`-`, and the pane's own install of that row supplies them
        // (`sync_virtual_stats`) — a job already running when the pane's diff landed
        // would otherwise blank what the sidebar beside it shows. So: a fresh answer
        // never replaces a more informative one (`LineStats::rank`).
        Some(fresh) => {
            let downgrade = known
                .get(&oid)
                .is_some_and(|had| had.is_some_and(|had| fresh.lines.rank() < had.lines.rank()));
            if !downgrade {
                known.insert(oid, Some(fresh));
            }
        }
        None => {
            known.entry(oid).or_insert(None);
        }
    }
}

/// Whether a diff may hand its numbers to the commit-list column.
///
/// Two conditions, and the second is the load-bearing one. Real commits only: the
/// virtual rows are content-keyed, and their numbers are taken where their content is
/// recorded (`sync_virtual_stats`), never off a diff that may predate an edit — this
/// runs for the diff being REPLACED too. And only a diff
/// built under settings whose COUNTS match the current ones: `stash_current_diff`
/// reaches `cache_diff` with the **outgoing** diff, and the toolbar's rename/whitespace
/// toggles run `invalidate_stats_if_counts_changed` and *then* `load_selected_diff` —
/// so without the check the just-cleared map is immediately repopulated for that one
/// oid with the pre-toggle numbers, `stats_targets` reads it as known, and the column
/// disagrees with the pane beside it permanently.
///
/// The drivers are the same comparison for the same reason, and by the same route:
/// `apply_driver_change` clears the map and calls `load_selected_diff`, whose
/// `stash_current_diff` hands `cache_diff` the OUTGOING diff — built under the driver
/// the reader has just edited away. Without this the column is repopulated with the
/// pre-edit numbers (`+0 -0` for a zip the broken command could not convert) beside a
/// sidebar showing the converted patch's, and `stats_targets` reads the entry as
/// answered so nothing re-asks.
///
/// Free rather than inline in `cache_diff` so the regression test drives the real
/// decision rather than a model of it (`GitkApp` needs a real
/// `eframe::CreationContext`).
fn stats_harvestable(key: &DiffCacheKey, current: DiffSettings, drivers: u64) -> bool {
    is_real_commit(key.oid) && counts_match(key, current, drivers)
}

/// Was `key`'s diff built under the settings and drivers the column counts under now?
/// `stats_harvestable`'s second condition, and the whole condition for a virtual row
/// installing (`sync_virtual_stats`).
fn counts_match(key: &DiffCacheKey, current: DiffSettings, drivers: u64) -> bool {
    key.drivers == drivers && stats_relevant(key.settings) == stats_relevant(current)
}

/// Drop every failed stats entry, keeping successes untouched, so a reload
/// retries them instead of leaving the row blank for the rest of the session.
///
/// Called from `handle_git_reload`: a `.git` write is precisely when a
/// previously-unreadable object may have become readable again — an NFS
/// blip, a `git worktree` shuffle, a path briefly moved. This cannot loop: a
/// genuinely broken object simply re-fails once per reload, same as any
/// other cache miss. Free rather than inline so it's testable without a
/// `GitkApp` (constructing one needs a real `eframe::CreationContext`).
fn retry_failed_stats(known: &mut HashMap<git2::Oid, Option<CommitStats>>) {
    known.retain(|_, v| v.is_some());
}

/// Record the content hash a virtual row's freshly computed diff came back with,
/// and drop that row's cached stats whenever it moved.
///
/// The stats map is keyed by oid alone, which is right for a real commit (its
/// diff is immutable) and wrong for the two virtual rows: they keep one sentinel
/// oid forever. `handle_git_reload` evicts them, but a worktree-only edit never
/// touches `.git`, so that reload never fires and the column would keep pre-edit
/// numbers while the pane — content-keyed via `finalize_diff_key`, so it
/// recomputes every time — shows the edit. The hash is the one signal the app
/// gets that the working tree moved; act on it and the ordinary dispatch path
/// recomputes exactly that row.
///
/// Any move counts, including one that arrives alongside a settings change.
/// Guarding on unchanged `DiffSettings` looks tempting — the same working tree
/// laid out with more context hashes differently, and evicting for that alone is
/// pure waste — but the two are indistinguishable from here, and one interleaving
/// makes the guard unsafe: edit the file in an editor, then click the toolbar's
/// context `+`. That click is what triggers the re-diff, so the install carries a
/// new hash AND new settings at once; a guard would absorb it while still
/// recording the post-edit hash, and no later install could ever detect that
/// edit. An ambiguous hash change has to resolve toward recomputing — the
/// alternative is keeping a number that may be wrong, forever. The price is that
/// the two virtual rows blank briefly on a context change (two diffs, and only
/// while they're on screen) where the real commits don't.
///
/// **Known gap:** this doesn't bump `stats_epoch`, so a batch already in flight
/// can still install its pre-edit value afterwards, and `stats_targets` then
/// never re-queues the row. It needs two edits inside one batch's lifetime, so
/// it is left alone; the cheap fix if it ever bites is to record the evicted oid
/// and have `drain_commit_stats` drop the next result for it.
///
/// **And it installs the row's numbers, `counts`, off the very diff whose content it
/// just recorded** — `None` when that diff was built under settings the column does not
/// count under (`counts_match`). One step, so the numbers can only ever be the recorded
/// content's: that is what spares the uncommitted row a stats job of its own, a second
/// full worktree diff built only to count what the pane just counted. It runs for an
/// unchanged key too, so a reload that found the same content still answers the row.
///
/// Free rather than a method, and taking the two maps rather than `&mut self`,
/// so the regression is pinned against the real function instead of a model of
/// it — no repo, no worker, no `egui::Context`.
fn sync_virtual_stats(
    seen: &mut HashMap<git2::Oid, u64>,
    known: &mut HashMap<git2::Oid, Option<CommitStats>>,
    key: &DiffCacheKey,
    counts: Option<CommitStats>,
) {
    if !CommitKind::of(key.oid).is_virtual() {
        return;
    }
    if seen
        .insert(key.oid, key.content)
        .is_some_and(|prev| prev != key.content)
    {
        known.remove(&key.oid);
    }
    if let Some(counts) = counts {
        install_stats_result(known, key.oid, Some(counts));
    }
}

/// Whether a commit matches the (already lowercased) search query — the one
/// predicate shared by the full rescan (`refresh_search_matches`) and the
/// append-only extension in `append_commits`.
fn commit_matches(c: &CommitInfo, q: &str) -> bool {
    c.summary_lc.contains(q)
        || c.author_lc.contains(q)
        || oid_hex_starts_with(c.oid, q)
        || c.refs_lc.iter().any(|r| r.contains(q))
}

/// Number of real (non-virtual) commits in a loaded list. `max`/`count` budgets
/// these, so the 0-2 virtual uncommitted/staged rows never shrink the window or
/// skew the `all_loaded` check.
fn real_commit_count(commits: &[CommitInfo]) -> usize {
    commits.iter().filter(|c| is_real_commit(c.oid)).count()
}

/// A persisted value by key, or `default` when storage is absent or the key is
/// missing / no longer deserializable.
fn stored<T: serde::de::DeserializeOwned>(
    storage: Option<&dyn eframe::Storage>,
    key: &str,
    default: T,
) -> T {
    storage
        .and_then(|s| eframe::get_value(s, key))
        .unwrap_or(default)
}

/// Has an armed debounce timer expired? Clears it and answers `true` if so;
/// otherwise schedules the repaint that will run it.
///
/// The `else` branch is the load-bearing half, and the reason this is one function
/// rather than a shape copied per timer: egui only wakes on input, so a timer with no
/// `request_repaint_after` behind it simply never fires on a settled window — the
/// reload or the search load waits for some unrelated repaint to come along. Free and
/// taking the field rather than `&mut self`, so it is one rule for every debounce
/// gitkay arms.
fn debounce_expired(
    armed: &mut Option<std::time::Instant>,
    window: std::time::Duration,
    ctx: &egui::Context,
) -> bool {
    let Some(at) = *armed else { return false };
    let elapsed = at.elapsed();
    if elapsed >= window {
        *armed = None;
        return true;
    }
    ctx.request_repaint_after(window.saturating_sub(elapsed));
    false
}

/// Consume a directional key pair, returning +1 for `down`, -1 for `up`, or 0 if
/// neither fired. Each arg is a `(modifiers, key)` pair.
fn consume_dir(
    i: &mut egui::InputState,
    down: (egui::Modifiers, egui::Key),
    up: (egui::Modifiers, egui::Key),
) -> isize {
    if i.consume_key(down.0, down.1) {
        1
    } else if i.consume_key(up.0, up.1) {
        -1
    } else {
        0
    }
}

/// Persist a panel size only on an actual resize-drag, not when egui clamps the
/// panel to a narrow window (which would otherwise ratchet the saved value down
/// across launches). `ui` is the one the panel was shown in and `panel_id` the salt
/// it was built with — see `panel_resize_id`.
fn persist_on_resize_drag(ui: &egui::Ui, panel_id: &str, dst: &mut f32, value: f32) {
    if ui
        .read_response(panel_resize_id(ui, panel_id))
        .is_some_and(|r| r.dragged())
    {
        *dst = value;
    }
}

/// Whether winit will open the window on Wayland: it prefers Wayland whenever either
/// variable is set and non-empty, and gitkay forces no backend. winit's own rule
/// (`platform_impl/linux`), restated because it decides before any window exists and
/// exposes no answer to ask.
fn wayland_session(display: Option<&str>, socket: Option<&str>) -> bool {
    [display, socket]
        .into_iter()
        .flatten()
        .any(|v| !v.is_empty())
}

/// eframe's restore-time floor, which turning its clamp off also turned off: a saved
/// size from a minimised or unmapped window must not come back as a speck. Runs as
/// the `window_builder` hook, after eframe has put the restored size on the builder.
fn floor_window_size(builder: egui::ViewportBuilder) -> egui::ViewportBuilder {
    const MIN: egui::Vec2 = egui::Vec2::splat(64.0);
    match builder.inner_size {
        Some(size) => builder.with_inner_size(size.max(MIN)),
        None => builder,
    }
}

/// The id egui registers a panel's resize handle under, for a panel built with
/// `panel_id` and shown in `parent`. egui keeps its own derivation private (`Panel::id`,
/// `resize_widget_id`), so this restates it — and since 0.37 a panel's id is SALTED by
/// its parent's scope rather than global, which is why it takes the `Ui`. A wrong id
/// is silent: the handle is simply never found dragging, and the panel's size is never
/// saved. `the_panel_resize_id_is_the_handle_egui_registers` is the oracle.
fn panel_resize_id(parent: &egui::Ui, panel_id: &str) -> egui::Id {
    parent
        .scope_id()
        .with_salt(egui::IdSalt::new(panel_id))
        .with("__resize")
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
fn startup_selection(commits: &[CommitInfo], combined: bool) -> Option<usize> {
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

/// One colour per `LineKind`, taken from the active theme's palette. The
/// syntax-off render uses this for every line; `diff_row_job` uses it for its
/// non-code lines (hunk/file header/meta/stat) so both paths share one colour
/// source. Note the syntax-on path colours Add/Del/Context *bodies* with
/// `palette.foreground` (only the +/- marker and a row tint carry the add/del
/// colour), so the two modes agree on non-code lines but intentionally differ
/// on code lines.
const fn kind_color(kind: LineKind, palette: &highlight::DiffPalette) -> egui::Color32 {
    match kind {
        LineKind::Add => palette.added,
        LineKind::Del => palette.deleted,
        LineKind::Hunk => palette.hunk,
        LineKind::FileName => palette.file_header,
        LineKind::FileMeta | LineKind::Stat => palette.dim,
        LineKind::Meta | LineKind::Context | LineKind::Blank => palette.foreground,
    }
}

/// Layout inputs for `show_virtualized_diff`: how many rows there are, the widest
/// line (sizes the horizontal scroll), an optional forced scroll target, and the
/// deepest file start the bottom padding must let reach the top (`None` ⇒ no files ⇒
/// no padding).
///
/// **Two coordinate systems meet here and only one crosses the boundary.**
/// `scroll_target` and `last_top_anchor` are LINES, because that is what every
/// caller has; `map` is what turns them into the visual rows the `ScrollArea` scrolls
/// over, and it is passed in rather than consulted globally so the plain path is
/// literally the empty arm of each conversion. The line COUNT rides on the map
/// (`RowMap::new`) rather than beside it, there being nothing a second copy could do
/// but disagree.
#[derive(Clone, Copy)]
struct DiffView<'a> {
    /// Soft wrapping and the side filter composed — see `diff::RowMap`. Holding
    /// neither index, every conversion below is the identity.
    map: diff::RowMap<'a>,
    content_chars: usize,
    scroll_target: Option<DiffScrollTo>,
    last_top_anchor: Option<usize>,
    /// Which diff these rows belong to, mixed into each row's widget id so an
    /// open context menu cannot outlive it. See `diff_menu_salt`.
    menu_salt: u64,
    /// Per file index, whether its rows get the test-code bar (`TEST_STRIPE`) in
    /// the `DIFF_BAR_GUTTER` left of the pane. Indexed by what `row_menu_target`
    /// answers, so a row outside every file gets none; empty ⇒ no bars.
    test_files: &'a [bool],
}

/// The column the test-code bar is drawn in, left of the diff pane's `ScrollArea`.
/// The pane's frame reserves it as margin, which is what keeps the bar still under
/// horizontal scrolling and out from under the text — and, being margin, it is
/// already gone from the width `wrap_cols` measures.
const DIFF_BAR_GUTTER: i8 = 4;

/// What the diff render observed about its own viewport this frame, handed to the
/// caller's `on_visible` so `GitkApp` can publish it (`DiffViewport`).
///
/// A struct rather than the two loose values it used to be, because soft wrapping
/// makes "the visible rows" two different answers and each consumer wants a
/// specific one. Naming them here is what stops a consumer taking whichever was
/// nearest: `lines` indexes `diff_lines`, `rows` measures the screen.
struct VisibleDiff {
    /// The logical lines on screen — for the highlight worker's file window.
    lines: std::ops::Range<usize>,
    /// The visual row at the top of the viewport, sub-row included.
    top_row: usize,
    /// The viewport's height in visual rows — the true screenful even where the
    /// bottom-padding rows clamp the real range short.
    rows: usize,
}

/// Empty rows kept below the content (diff view and file list) for breathing room, so
/// the last line/file never sits flush against the bottom edge.
const BOTTOM_PAD_ROWS: usize = 2;

/// Rows of context the file sidebar keeps around the file it is following, as it
/// scrolls to bring that file into view.
///
/// A MINIMAL scroll (the margin at 0) leaves the tracked row flush against whichever
/// edge it entered from, which is the worst of both: no sight of what is coming, and
/// the list moves again at every single file boundary, since the next one is always
/// one row off screen. Scrolling far enough to clear this margin instead means the
/// crossings after it cost nothing, so the sidebar settles rather than creeping — the
/// number therefore buys calm, and pays for it in how far one move travels. Bounded
/// by the viewport at the call site, so a short sidebar cannot ask to scroll further
/// than it can show.
const FILE_LIST_FOLLOW_MARGIN_ROWS: f32 = 6.0;

/// How long a wrap-index build may take before it is worth a log line. It runs on
/// the frame loop, so this is a frame budget rather than a work budget.
const WRAP_INDEX_SLOW: std::time::Duration = std::time::Duration::from_millis(5);

/// Bring a diff pane's wrap index into line with `wrap`, `lines`, `cols` and
/// `gutter`, and report whether the row mapping MOVED.
///
/// Free and `Option`-shaped rather than a method, so the four transitions can be
/// unit-tested without a `GitkApp`. They are the whole of this function, and one of
/// them was wrong: **dropping an index is as much a re-wrap as building one.** The
/// `ScrollArea`'s offset is measured in visual rows, so the frame after soft wrap is
/// unticked that offset names a completely different line — an untick with the pane
/// a few hundred wrapped rows down jumped to another file entirely. Reporting only
/// the build case looks symmetric and is not: what the caller does with a `true` is
/// pin the reader's line, and the line needs pinning whenever the mapping under it
/// changes, in either direction.
///
/// `take()` is what makes the drop report exactly ONCE — on the frame the tick was
/// cleared, when there was still an index to drop — rather than on every frame
/// thereafter, which would pin the scroll offset permanently and make the pane
/// unscrollable.
///
/// Called from the render and nowhere else, which is what makes it lazy: a reader
/// who leaves soft wrap off never pays the pass, and ticking it needs no hook of
/// its own, "off" and "not measured yet" being one `None`.
/// Three of the four inputs that invalidate an index are compared here, inside
/// `WrapIndex::covers`; the fourth — a different diff with the same line count — is
/// covered by `set_diff_content` and `resync_file_layout` dropping the index outright.
fn resync_wrap_index(
    index: &mut Option<diff::WrapIndex>,
    wrap: bool,
    lines: &DiffLines,
    cols: usize,
    gutter: LineNoGutter,
) -> bool {
    if !wrap {
        return index.take().is_some();
    }
    if index
        .as_ref()
        .is_some_and(|w| w.covers(lines.len(), cols, gutter))
    {
        return false;
    }
    let t = std::time::Instant::now();
    let built = diff::WrapIndex::build(lines, cols, gutter);
    let took = t.elapsed();
    // One comparison a block where nothing can wrap, but one a LINE inside a block
    // where something can — so a diff of mostly long lines is still O(lines), and a
    // window resize runs it every frame of the drag, which is the shape worth seeing
    // in a log before anyone reaches for a debounce.
    if took > WRAP_INDEX_SLOW {
        log::debug!(
            "perf: wrap index {} lines → {} rows in {took:?} ({cols} cols)",
            lines.len(),
            built.total_rows(),
        );
    }
    *index = Some(built);
    true
}

/// Bring a diff pane's side index into line with `side`, `lines` and the wrap index
/// beside it, and report whether the row mapping MOVED.
///
/// The same four transitions `resync_wrap_index` above has, and the same rules —
/// **dropping an index is as much a move as building one** (the `ScrollArea`'s offset
/// is in view rows, so the frame after `Both` is reselected that offset names a
/// different line), and `take()` makes the drop report exactly ONCE, or the pin would
/// fire every frame and the pane could not be scrolled at all.
///
/// **The wrap index is passed, not its report**, which keeps invalidation to one
/// channel: `SideIndex::covers` compares the index's own `WrapKey`, so a re-wrap
/// fails it here without anyone having to say so. Taking the wrap resync's `bool`
/// instead left three obligations on the caller that no signature could enforce —
/// resync the wrap index first, thread its answer in, and combine the two reports
/// with `|` rather than `||` — of which only the last is visible at a call site.
///
/// Called from the render and nowhere else, so a reader who leaves the mode on `Both`
/// never pays the pass — "off" and "not measured yet" are one `None`, exactly as for
/// the wrap index and the line-number gutter.
fn resync_side_index(
    index: &mut Option<diff::SideIndex>,
    side: diff::DiffSide,
    lines: &DiffLines,
    wrap: Option<&diff::WrapIndex>,
) -> bool {
    if side == diff::DiffSide::Both {
        return index.take().is_some();
    }
    match index.as_mut() {
        Some(s) if s.covers(lines.len(), side, wrap) => false,
        // Same diff, same mode, different wrapping — which is every frame of a resize
        // drag. Which lines are hidden cannot have moved (a run is a span of one
        // `LineKind`), so only the runs' row halves are re-measured: O(runs) and no
        // allocation, against `build`'s O(lines) and a fresh vector. See
        // `SideIndex::rewrap` for what that is worth.
        Some(s) if s.describes(lines.len(), side) => {
            s.rewrap(wrap);
            true
        }
        _ => {
            *index = Some(diff::SideIndex::build(lines, side, wrap));
            true
        }
    }
}

/// Whether the file sidebar should scroll to keep the tracked file in view this
/// frame, advancing `tracked` to the file the diff is now in.
///
/// The sidebar highlights the file under the diff's top line, and highlighting it is
/// no use once the list is longer than a screenful — the accent lands on a row nobody
/// can see. What decides the scroll is the tracked file CHANGING, which is what makes
/// this follow the diff without fighting the reader: scrolling the sidebar on its own
/// moves no diff and so changes nothing here, and only the diff crossing a file
/// boundary does.
///
/// `suppressed` covers the frames where the position is not this function's to
/// choose — a diff still loading (the rows on screen belong to the OUTGOING diff) and
/// a remembered per-commit offset being restored (which is the position that should
/// win). **`tracked` advances on those frames all the same**, and that is the half
/// worth stating: left stale, the first ordinary frame after a commit switch would
/// scroll to a file the reader never moved to, undoing the restore one frame later.
///
/// Advancing is only half of that, though, and the other half is the caller's: what
/// it advances to has to be where the pane will BE, not where the stale viewport says
/// it was. `set_diff_content` resets the viewport to the top, so on the restore frame
/// the live value names line 0 — see the `top` the sidebar computes.
///
/// A free function over the `Option` rather than a method, for the reason
/// `resync_wrap_index` and `diff_scroll_target` are: the transitions are then
/// testable without a `GitkApp`, and this one is entirely transitions.
fn follow_tracked_file(
    tracked: &mut Option<usize>,
    current: Option<usize>,
    suppressed: bool,
) -> bool {
    if *tracked == current {
        return false;
    }
    *tracked = current;
    !suppressed
}

/// Where the diff pane scrolls this frame: a pending target if one is due, else the
/// pin that holds the reader's place across a re-wrap.
///
/// A free function over the pending `Option` rather than a method, for the reason
/// `resync_wrap_index` above it is one — the transitions are then testable without a
/// `GitkApp`, and the one that was wrong here is invisible from the call site.
///
/// `loading` suppresses the pending TARGET and not the pin. What is transient while a
/// diff loads is the CONTENT, not the reader's place in it: the pane is still drawing
/// the previous diff (the placeholder returns before this, and a same-oid rebuild never
/// blanks at all), so a resize mid-load moves those rows under whoever is resizing
/// exactly as it does otherwise. And `rewrapped` is a ONE-SHOT report —
/// `resync_wrap_index` answers `true` for the frame the mapping moved and never again —
/// so dropping it does not defer the pin, it loses it, and the pane stays where the
/// re-wrap left it.
fn diff_scroll_target(
    pending: &mut Option<DiffScrollTo>,
    loading: bool,
    rewrapped: bool,
    top_line: usize,
) -> Option<DiffScrollTo> {
    let pin = || rewrapped.then_some(DiffScrollTo::Line(top_line));
    if loading {
        pin()
    } else {
        pending.take().or_else(pin)
    }
}

/// How many monospace columns the diff pane has for content, for soft wrapping.
///
/// The pane's width less what a solid vertical scrollbar takes. Subtracted
/// unconditionally, though egui only reserves it when a bar is actually needed:
/// over-subtracting leaves a wrapped line a few points short of the right edge,
/// while under-subtracting would run it under the bar — and whether the bar is there
/// depends on the content height, which under wrapping depends on this number, so
/// asking would be circular.
///
/// The same monospace assumption `content_chars` makes, and no stronger: a wrapped
/// row is measured in BYTES against this, which for UTF-8 is never fewer than the
/// columns it draws (see `diff::wrap`).
fn wrap_cols(ui: &egui::Ui, font_id: &egui::FontId) -> usize {
    let char_w = ui.fonts_mut(|f| f.glyph_width(font_id, ' '));
    if char_w <= 0.0 {
        return 0;
    }
    let bar = ui.spacing().scroll.allocated_width();
    ((ui.available_width() - bar) / char_w).floor().max(0.0) as usize
}

/// The app's look, over egui's default style.
///
/// **Drag scrolling does not coast.** egui 0.37 carries a released drag on with
/// decaying velocity and rubber-bands it past the ends; every jump gitkay makes
/// (`vertical_scroll_offset` — next file, a commit's remembered position) writes the
/// offset and leaves that velocity in place, so a jump made mid-coast kept sliding
/// off its target. Both off is egui 0.36's drag, the one `SCROLL_SOURCE` restored.
fn gitkay_style(mut style: egui::Style) -> egui::Style {
    style.visuals = egui::Visuals::dark();
    style.visuals.panel_fill = BG;
    style.visuals.window_fill = BG;
    style.visuals.extreme_bg_color = BG;
    style.visuals.faint_bg_color = SURFACE0;
    style.visuals.override_text_color = Some(TEXT);
    style.spacing.scroll.kinetic.decay_time = 0.0;
    style.spacing.scroll.kinetic.rubber_band = false;
    style
}

/// What scrolls a scroll area: bar, wheel, and **press-and-drag with a mouse**.
///
/// Every `ScrollArea` here passes this rather than taking the default, because egui
/// 0.36 changed that default out from under them: `drag` went from `true` to
/// `DragScroll::OnTouch`, which asks `InputState::has_touch_screen` and so answers
/// false on an ordinary desktop. The three lists silently stopped scrolling on a
/// drag, with nothing to notice — no deprecation, no compile error, and no test can
/// see it, since it is decided from live input state at paint time.
///
/// `ScrollSource::ALL` is exactly egui 0.34's default (`drag: DragScroll::Always`),
/// so this restores prior behaviour rather than choosing new behaviour. Upstream
/// calls `OnTouch` "the recommended default" — reasonable for apps where a drag
/// competes with selecting text or dragging an item, and not the case here: the diff
/// pane and both row lists are custom-painted, act on click and on secondary-click,
/// and have nothing else bound to a primary drag.
const SCROLL_SOURCE: egui::containers::scroll_area::ScrollSource =
    egui::containers::scroll_area::ScrollSource::ALL;

/// The context width's ceiling. `git diff -U<n>` takes any number, but past a
/// screenful the patch is the whole file, and the toolbar's cell is sized from this.
/// Two sites clamp to it: the one place the width is adjusted, and the value restored
/// from storage, which is not trusted to be in range.
const MAX_DIFF_CONTEXT: u32 = 99;
/// The widest value `MAX_DIFF_CONTEXT` allows, as text — the toolbar's number cell is
/// MEASURED from this rather than multiplied out from a digit count, so a proportional
/// `[text] ui` font still fits (the same reason `STATS_CELL_CHARS` is a string). The
/// assert below ties its width to the ceiling.
const CONTEXT_SAMPLE: &str = "99";

/// How far a trackpad must travel, in points, to move the context width — or the
/// zoom — by one step.
///
/// It paces **only** devices reporting `MouseWheelUnit::Point`. A wheel reports
/// `Line`, one per notch, and a notch is one step by construction — nothing is
/// converted, so this number cannot re-tune it, and neither can egui's own
/// `InputOptions::line_scroll_speed` moving underneath us.
const TRACKPAD_POINTS_PER_STEP: f32 = 40.0;

/// Which half of the wheel input a reader is asking for. The line between them is
/// egui's zoom modifier, **read off `InputOptions::zoom_modifier`** and asked
/// through its own `matches_any` rather than named here — the same predicate
/// `InputState` itself partitions on, so our two halves cannot come apart from
/// egui's when that option is changed or its default moves under an upgrade (the
/// `SCROLL_SOURCE` lesson). And it is a partition: a notch belongs to exactly one
/// half, so no two readers can act on the same event.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Wheel {
    /// Scrolling with no zoom modifier held.
    Plain,
    /// Ctrl/cmd-scroll, which is a zoom gesture.
    Zoom,
}

/// The `want`ed wheel input this frame as whole steps — positive when scrolled up,
/// i.e. when the content would move down.
///
/// Read from the raw `MouseWheel` events rather than `InputState::smooth_scroll_delta`
/// because that field is smoothed over several frames: one notch arrives as a decaying
/// tail, which a threshold either splits into several steps or swallows whole. The raw
/// events are discrete, so a notch is a step and only `Point` devices need pacing.
/// `InputState::zoom_delta` is that same smoothing over the zoom half, exponentiated
/// (`scroll_zoom_speed`) after `line_scroll_speed` has turned a notch into 40 points
/// — a 22% jump per notch, and a different one per device — so the zoom reads these
/// events too rather than taking it.
///
/// `accum` carries the sub-step remainder between frames so a slow drag still steps
/// eventually. Each reader owns one, or a part-spent zoom would step the other.
///
/// `zoom_modifier` is egui's own (`Options::input_options`), passed in rather than
/// spelled out — see `Wheel`.
fn wheel_steps(
    events: &[egui::Event],
    accum: &mut f32,
    zoom_modifier: egui::Modifiers,
    want: Wheel,
) -> i32 {
    let want_zoom = want == Wheel::Zoom;
    for event in events {
        if let egui::Event::MouseWheel {
            unit,
            delta,
            modifiers,
            ..
        } = event
            && modifiers.matches_any(zoom_modifier) == want_zoom
        {
            *accum += match unit {
                egui::MouseWheelUnit::Point => delta.y / TRACKPAD_POINTS_PER_STEP,
                // A notch, whatever the backend counts it in.
                egui::MouseWheelUnit::Line | egui::MouseWheelUnit::Page => delta.y,
            };
        }
    }
    let steps = accum.trunc();
    *accum -= steps;
    steps as i32
}

/// What one wheel notch moves the UI zoom by, and the range it moves in. The step
/// is egui's own keyboard-zoom increment and the bounds are what its Ctrl+±/Ctrl+0
/// clamps to — both private to `egui::gui_zoom`, so they are restated here to keep
/// a notch and a keypress the same size and inside the same range.
const ZOOM_STEP: f32 = 0.1;
const ZOOM_MIN: f32 = 0.2;
const ZOOM_MAX: f32 = 5.0;

/// The factor `steps` notches from `current`, clamped and then snapped to the step
/// grid — **in that order and with that expression, because both are egui's**
/// (`gui_zoom::zoom_in`/`zoom_out`). `(z / ZOOM_STEP).round() * ZOOM_STEP` looks
/// equivalent and is not: it disagrees with egui in the last ulp at 1.3, 1.8, 2.1,
/// …, so a level reached by the wheel would be a different `f32` from the same
/// level reached by Ctrl+±. That is not cosmetic — `pixels_per_point` is derived
/// from this value and `SidebarCache` keys its galleys on it by exact equality, so
/// the two spellings would drop the sidebar's cache for nothing every time the
/// reader switched input.
///
/// Pure, so the three things worth pinning — the snap, both clamps, and that a
/// multi-notch flick moves by every notch rather than one — need no `Context`.
fn zoom_target(current: f32, steps: i32) -> f32 {
    let z = (current + ZOOM_STEP * steps as f32).clamp(ZOOM_MIN, ZOOM_MAX);
    (z * 10.0).round() / 10.0
}

/// Minimum height of one file-list row, in points — the floor `GitkApp::file_row_h`
/// grows from when the configured file-list font is larger than the default.
const FILE_ROW_H: f32 = 18.0;
/// Indent of a file row under its directory header in the grouped file list.
const FILE_INDENT: f32 = 12.0;

/// Minimum width of the file-list sidebar; also the floor for its max width so a
/// narrow window can't let the sidebar starve the diff strip.
const FILE_LIST_MIN_W: f32 = 140.0;

/// Width of one commit-graph lane column, in points.
const GRAPH_COL_W: f32 = 12.0;
/// Radius of a commit's graph dot; lines touching the node split around it.
const GRAPH_DOT_R: f32 = 3.5;

/// Width of a stats cell, in characters — `99999f`, `+99999`, `-99999` are the
/// longest values `compact_count` can produce with a prefix or suffix. Measured
/// rather than multiplied out by a digit count, so a proportional
/// `[text] commit_meta` font still fits.
const STATS_CELL_CHARS: &str = "-99999";
/// Gap between adjacent stats cells, in points.
const STATS_CELL_GAP: f32 = 6.0;

/// A short SHA is always `history::SHORT_SHA_LEN` characters (`CommitInfo::new`), so
/// one sample measures the column. Virtual rows carry an empty one and leave the slot
/// blank. Its length is asserted against that constant below, so the two cannot drift.
const SHA_SAMPLE: &str = "0000000";
/// The character the author column's width is counted in. A digit, not `M` or
/// `i`: in the default monospace `[text] commit_meta` font every glyph is the
/// same width so the count is exact, and in a proportional one a digit sits near
/// the average advance, where `M` would over-reserve by half a column.
const AUTHOR_SAMPLE_CHAR: &str = "0";
/// Gaps inside the right-hand meta group, and its margin from the row's right
/// edge, in points. Named because `MetaCols::origins` is the only place they are
/// summed, and a bare total there (they used to be one `40.0`) is a number a
/// reader cannot check and the next column added silently invalidates.
const META_GAP_SHA_AUTHOR: f32 = 8.0;
const META_GAP_AUTHOR_DATE: f32 = 24.0;
const META_RIGHT_MARGIN: f32 = 8.0;
/// How often an idle window re-reads the clock while showing relative dates.
/// Not the finest granularity the format has (the first 90 seconds count in
/// seconds) — an age is a coarse reading by construction, and waking a
/// backgrounded window once a second to redraw "48 seconds ago" is not what the
/// setting is for.
const RELATIVE_DATE_TICK: std::time::Duration = std::time::Duration::from_secs(30);

/// What the date column holds this frame, resolved from `[commit_list] date`.
///
/// The two are one type rather than a bool because the relative form needs a
/// reference instant, and that instant is sampled ONCE per frame and shared by
/// every row: taken per row, a list drawn across a second boundary could show
/// two commits a second apart as the same age, or one age twice.
///
/// Note the relative form only re-reads the clock when a frame is drawn, so a
/// window left untouched shows ages from whenever it last painted. egui repaints
/// on input, so it is current whenever anyone is looking at it.
#[derive(Clone, Copy)]
enum DateCol {
    Absolute,
    Relative { now: i64 },
}

impl DateCol {
    fn of(style: config::DateStyle) -> Self {
        match style {
            config::DateStyle::Absolute => Self::Absolute,
            config::DateStyle::Relative => Self::Relative {
                now: datefmt::now_unix_secs(),
            },
        }
    }

    /// The widest string this column can hold — what its width is measured from.
    fn sample(self) -> String {
        match self {
            // Formatted rather than written out as a literal, so the sample cannot
            // drift from the format the rows use. Every absolute date is the same
            // width, so which instant it is does not matter.
            Self::Absolute => format_commit_time(0, 0, false),
            Self::Relative { .. } => RELATIVE_DATE_SAMPLE.to_string(),
        }
    }

    /// What one row shows — both styles formatted here, from the raw time
    /// `CommitInfo` keeps, so `sample` above cannot drift from either.
    ///
    /// **The two working-tree rows show nothing.** `load_commits` stamps them
    /// with `now()` because `CommitInfo` needs some time, but that is the walk's
    /// own clock, not a property of the row — the range row beside them takes its
    /// endpoint's author date precisely because, as its comment says, the
    /// working-tree rows "have none to offer". Absolute hid that: the stamp
    /// renders as a plausible timestamp. Relative cannot, because the number
    /// visibly grows — an hour after launch "Uncommitted changes" would claim to
    /// be an hour old beside an edit made a moment ago. Blank in both styles, so
    /// the two agree and neither invents an answer. Classified through
    /// `CommitKind`, never by comparing sentinel oids, and `Range` is listed with
    /// `Real` rather than with its fellow virtual rows because what matters here
    /// is having a real timestamp, not being a real commit.
    ///
    /// The relative form has no empty case beyond that, where the absolute one
    /// also blanks on a timezone offset chrono cannot represent. An age doesn't
    /// involve the offset at all, so such a commit reads correctly here —
    /// deliberately not blanked to match, which would suppress a good answer for
    /// a bad reason.
    fn text(self, commit: &CommitInfo) -> String {
        match CommitKind::of(commit.oid) {
            CommitKind::Uncommitted | CommitKind::Staged => return String::new(),
            CommitKind::Real | CommitKind::Range => {}
        }
        match self {
            Self::Absolute => format_commit_time(commit.time, commit.tz_offset_min, false),
            Self::Relative { now } => format_relative_time(commit.time, now),
        }
    }
}

/// The commit list's right-hand column widths, measured once a frame.
///
/// Measured once a frame **is** the feature: taken per row — as they were, off
/// each row's own author name — every column to the left of the widest field
/// inherits its raggedness, so the SHAs and the stats cells stepped in and out
/// as the author changed. Every width here is a property of the font and the
/// config alone, never of a row's text: a long author is elided into `author`, a
/// virtual row leaves `sha` and `date` empty, and in both cases the column stays
/// exactly where it is.
#[derive(Clone, Copy)]
struct MetaCols {
    sha: f32,
    author: f32,
    date: f32,
    /// One stats cell; `draw_stats_cells` reserves `stats_cell_count` of them.
    stats_cell: f32,
    /// What the date column holds — carried here, not resolved per row, because
    /// the `date` width above is measured from this and the two must answer for
    /// the same frame.
    date_col: DateCol,
}

impl MetaCols {
    fn measure(
        painter: &egui::Painter,
        fonts: &config::Fonts,
        cfg: config::CommitListSection,
    ) -> Self {
        let font = fonts.font_id(Role::CommitMeta);
        let author_sample = AUTHOR_SAMPLE_CHAR.repeat(cfg.author_chars);
        let date_col = DateCol::of(cfg.date);
        Self {
            sha: text_width(painter, SHA_SAMPLE, &font),
            author: text_width(painter, &author_sample, &font),
            date: text_width(painter, &date_col.sample(), &font),
            stats_cell: text_width(painter, STATS_CELL_CHARS, &font),
            date_col,
        }
    }

    /// Where each field begins in a row whose right edge is `right_x`, laid out
    /// right to left. `sha_x` doubles as where the stats cells must stop.
    ///
    /// The origins live here rather than in the row draw so the gaps are summed
    /// once, in the type that knows the widths — the row previously derived its
    /// own from a bare `40.0` and then repeated two of the three gaps as inline
    /// literals further down the same function.
    fn origins(self, right_x: f32) -> MetaOrigins {
        let date = right_x - META_RIGHT_MARGIN - self.date;
        let author = date - META_GAP_AUTHOR_DATE - self.author;
        MetaOrigins {
            sha: author - META_GAP_SHA_AUTHOR - self.sha,
            author,
            date,
        }
    }
}

/// The left edge of each right-hand field, for one row's width. Read through a
/// binding that names it (`at.sha`), which is what keeps these apart from the
/// same-named widths on `MetaCols` (`cols.sha`).
#[derive(Clone, Copy)]
struct MetaOrigins {
    /// Also where the stats cells end, and so where the summary must stop.
    sha: f32,
    author: f32,
    date: f32,
}

/// Append a count in at most five characters to `out`, so a fixed-width cell can
/// never overflow: plain digits below 100 000, then thousands, then millions,
/// and on up the ladder.
///
/// The cap holds for EVERY `usize`, not just the plausible ones. A ladder that
/// stopped at `M` would render `usize::MAX` as `18446744073709M` while three
/// doc comments and a cell width promised five characters — unreachable for a
/// real diff, but a promise a caller cannot check is worth nothing. Stepping to
/// exa is enough for any 64-bit count: `usize::MAX / 10^18` is 18.
///
/// Appends rather than returning, because every caller wants the number inside
/// a `+`/`-`/`f` decoration: `draw_stats_cells` runs per cell, per visible row,
/// per frame, and a returning form makes each of those two allocations (the
/// number, then the wrapping `format!`) instead of one.
fn compact_count_into(out: &mut String, n: usize) {
    use std::fmt::Write as _;
    const UNITS: [&str; 7] = ["", "k", "M", "G", "T", "P", "E"];
    let mut n = n;
    let mut unit = 0;
    // Five plain digits fit the cell; a suffixed value only gets four, so the
    // first step down is at 100 000 and every later one at 10 000.
    let mut limit = 100_000;
    while n >= limit && unit + 1 < UNITS.len() {
        n /= 1_000;
        unit += 1;
        limit = 10_000;
    }
    // Writing into a `String` is infallible.
    let _ = write!(out, "{n}{}", UNITS[unit]);
}

/// `compact_count_into` on its own, so the five-character cap can be asserted on
/// a value rather than through a painter. Test-only: every real caller
/// decorates the number, and none of them wants a second allocation to do it.
#[cfg(test)]
fn compact_count(n: usize) -> String {
    let mut s = String::with_capacity(STATS_CELL_CHARS.len());
    compact_count_into(&mut s, n);
    s
}

/// How many stats cells a row reserves — the file count is one, the line counts
/// are a `+`/`-` pair (two cells, so a long `+` can't shift the `-` out of
/// line). Zero when `[commit_list]` turns both off, which is the whole column
/// gone and the width handed back to the summary.
fn stats_cell_count(cfg: config::CommitListSection) -> usize {
    usize::from(cfg.file_count) + 2 * usize::from(cfg.line_count)
}

/// Bottom-padding rows for the diff so the deepest file (`last_top_anchor`, the VISUAL
/// ROW its start line sits on) can scroll to the top of a `viewport_rows`-tall
/// viewport: only the rows that file leaves short of a screenful, so a last file that
/// already fills the viewport gets none from this function. (The caller then floors the
/// result at `BOTTOM_PAD_ROWS` for breathing room, so the rendered padding is never
/// actually zero.) `None` ⇒ no files ⇒ no padding.
///
/// Every term is in visual rows — the caller maps the anchor line through the pane's
/// `RowMap` before handing it over — because what has to reach the top of the viewport
/// is a row. Pure (no egui), so the off-by-one-prone arithmetic is unit-testable.
fn diff_pad_rows(n_rows: usize, last_top_anchor: Option<usize>, viewport_rows: usize) -> usize {
    last_top_anchor.map_or(0, |anchor| {
        viewport_rows.saturating_sub(n_rows.saturating_sub(anchor))
    })
}

/// The identity an open context menu is pinned to: which diff it was opened over.
///
/// egui keys a popup on its widget's id and keeps it open across frames, so an id
/// built from the row index alone survives the diff being replaced underneath it
/// — the debounced watcher reload, the post-apply refresh, an arrow key moving
/// the selection. The popup stays up, but its closure now re-resolves the row
/// against the NEW content, so the next click writes a file the user never
/// right-clicked. Mixing this into the id makes the widget a *different* widget
/// once the diff changes, which orphans the popup and closes it.
///
/// Hashes the key fields that decide the ROWS — more than the oid, less than the
/// whole key. The uncommitted and staged rows keep one sentinel oid for the life
/// of the process and are distinguished only by `content`, so an oid-only salt
/// would let every working-tree reload share a single id — exactly the rows where
/// the file list churns most. But `theme` and `enabled` only recolour the same
/// lines (they change spans, never the line or file list), so hashing them would
/// dismiss an open menu on a live config reload that merely re-themed the diff.
fn diff_menu_salt(key: Option<&DiffCacheKey>) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    // A discriminant first, so "no diff on screen" is its own identity rather
    // than colliding with some real key's hash.
    match key {
        None => h.write_u8(0),
        // Destructured, so a new key field has to be classified here — row
        // identity or not — instead of silently staying out of the salt.
        Some(DiffCacheKey {
            oid,
            settings,
            content,
            drivers,
            // Excluded for the same reason as the two below: an edited grammar map
            // recolours the same rows, so hashing it would dismiss a menu the reader
            // has open mid-interaction for a change that moved no path and no line.
            languages: _,
            theme: _,
            enabled: _,
        }) => {
            h.write_u8(1);
            // The drivers ARE row identity: an edited one replaces a driven file's
            // whole body, so a menu opened over the old rendering must not act on
            // the new one.
            (oid, settings, content, drivers).hash(&mut h);
        }
    }
    h.finish()
}

/// Render the diff with row virtualization — only the visible rows get a
/// `LayoutJob` (diffs can be tens of thousands of lines, all uniform
/// single-line height). `on_visible` receives this frame's position — see
/// `VisibleDiff` — from which the caller feeds the highlight worker, the file
/// sidebar and the page keys. `build_row` produces one visual row's job, an optional
/// background tint, and the galley fallback colour; it is called with a `(line,
/// sub_row)` pair, so a wrapped line's second row is `(line, 1)`. `row_menu_target`
/// answers "which file does this row act on, if any" — ONE lookup, so whether a menu
/// is attached and what it acts on cannot disagree — and `row_menu` draws it. The
/// same answer picks the row's test-code bar out of `DiffView::test_files`. The
/// callbacks keep the scroll/offset/width scaffold here separate from the
/// row-building policy in the (single) caller.
///
/// **Soft wrapping does not change the virtualization**, which is why it can stay on
/// `show_rows`: every VISUAL row is exactly one `row_h` tall, wrapped or not, because
/// the wrap index slices lines at fixed widths rather than asking a layouter where
/// they broke (`diff::wrap`). What wrapping changes is only the mapping between the
/// row indices egui scrolls over and the line indices everything above here uses.
fn show_virtualized_diff(
    ui: &mut egui::Ui,
    font_id: &egui::FontId,
    view: DiffView<'_>,
    mut on_visible: impl FnMut(VisibleDiff),
    mut build_row: impl FnMut(
        usize,
        usize,
    ) -> (egui::text::LayoutJob, Option<egui::Color32>, egui::Color32),
    row_menu_target: impl Fn(usize) -> Option<usize>,
    mut row_menu: impl FnMut(&mut egui::Ui, usize, usize),
) {
    let DiffView {
        map,
        content_chars,
        scroll_target,
        last_top_anchor,
        menu_salt,
        test_files,
    } = view;
    let n_rows = map.total_rows();
    // Taken OUTSIDE the ScrollArea: its painter is clipped to the pane's frame, which
    // includes the `DIFF_BAR_GUTTER` margin the ScrollArea's own clip leaves out.
    let bar_painter = ui.painter().clone();
    let bar_left = ui.max_rect().left() - f32::from(DIFF_BAR_GUTTER);
    let bar_x = egui::Rangef::new(bar_left, bar_left + ROW_BAR_W);
    let row_h = ui.fonts_mut(|f| f.row_height(font_id));
    let any_menu_open = egui::Popup::is_any_open(ui.ctx());
    // The pointer, read ONCE per frame rather than once per visible row.
    // `Ui::rect_contains_pointer` takes a `memory()` lock (for the layer
    // transform) and an `input()` lock before it gets as far as its cheap
    // `rect.contains` — two `Context` locks × ~50 visible rows, every frame,
    // to answer a question one point settles. See the pre-filter below.
    let pointer = ui.input(|i| i.pointer.interact_pos());
    ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
    // Bottom padding: empty rows below the diff so the deepest file's start can scroll
    // to the top of the viewport — without it the scroll clamps a near-end line partway
    // up the final screenful, so the last files can never sit at the top (nor be
    // highlighted in the file list, which tracks the top line). See diff_pad_rows.
    let viewport_rows = (ui.available_height() / row_h).ceil() as usize;
    // At least BOTTOM_PAD_ROWS empty rows of breathing room, even when the last file
    // already fills the viewport (diff_pad_rows would be 0). In VISUAL rows on every
    // term: the anchor is the deepest file's start LINE, and what has to reach the
    // top of the viewport is the row it starts on.
    let pad = diff_pad_rows(
        n_rows,
        last_top_anchor.map(|l| map.row_of_line(l)),
        viewport_rows,
    )
    .max(BOTTOM_PAD_ROWS);
    let total_rows = n_rows + pad;
    // Wrapping cuts every row to the window, so there is nothing to scroll to
    // horizontally and offering the dimension would only let the reader lose the
    // text sideways.
    let wrapping = map.wrapping();
    let mut scroll = if wrapping {
        egui::ScrollArea::vertical()
    } else {
        egui::ScrollArea::both()
    }
    .id_salt("diff_scroll")
    .auto_shrink([false, false])
    .scroll_source(SCROLL_SOURCE)
    .animated(false);
    // Jump-to-target works even when the row is off-screen (it isn't laid out)
    // by forcing the scroll offset. A target stated as a line is resolved HERE,
    // against the index for the content about to be drawn — see `DiffScrollTo`.
    if let Some(t) = scroll_target {
        scroll = scroll.vertical_scroll_offset(t.row(map) as f32 * row_h);
    }
    // Size the horizontal scroll to the widest line in the whole diff —
    // virtualization only lays out visible rows, so egui can't otherwise know an
    // off-screen line is wide. Monospace assumption.
    //
    // The `+ 1` is the MARKER column, not slack: `DiffData::max_chars` counts each
    // line's own text, and `diff_row_job` draws every code row one character wider
    // than that — a context row carries no `+`/`-` byte and is given a space in its
    // place, in both render modes. Drop it and the widest context line loses its
    // last character, but only while off screen, since a laid-out row widens the
    // ScrollArea itself. `content_chars` already includes the line-number gutter.
    let char_w = ui.fonts_mut(|f| f.glyph_width(font_id, ' '));
    let content_w = (content_chars as f32 + 1.0) * char_w;
    scroll.show_rows(ui, row_h, total_rows, |ui, rows| {
        // …and with wrapping on there is no such width to claim: every row is cut to
        // the window, so a min width taken from the widest LINE would push content
        // out past a viewport that no longer scrolls sideways to reach it.
        let content_w = if wrapping {
            ui.available_width()
        } else {
            ui.set_min_width(content_w);
            content_w
        };
        // Clipped to the viewport's height, or the half-visible row at either end
        // paints its bar over whatever sits above or below the pane.
        let bar_painter = bar_painter
            .with_clip_rect(egui::Rect::from_x_y_ranges(bar_x, ui.clip_rect().y_range()));
        // Report only real rows — the padding rows below aren't part of the diff —
        // plus the true viewport height (the real range clamps short over padding).
        let real = rows.start.min(n_rows.saturating_sub(1))..rows.end.min(n_rows);
        on_visible(VisibleDiff {
            lines: map.lines_of_rows(real.clone()),
            top_row: real.start,
            rows: viewport_rows,
        });
        for i in rows {
            if i >= n_rows {
                // Padding row: reserve the height, draw nothing. `allocate_space`,
                // not `allocate_exact_size` — the latter also registers a widget
                // and builds a `Response` that nothing here reads, and `pad` can
                // reach a full screenful at the end of a diff.
                ui.allocate_space(egui::vec2(content_w, row_h));
                continue;
            }
            let (line, sub) = map.line_of_row(i);
            let (job, row_bg, fallback) = build_row(line, sub);
            let galley = ui.fonts_mut(|f| f.layout_job(job));
            let width = ui.available_width().max(galley.size().x);
            let (_, rect) = ui.allocate_space(egui::vec2(width, row_h));
            // A STABLE id per line: inside show_rows the auto-generated ids are
            // positional, so an open menu would migrate to a different row as soon
            // as the view scrolled. `menu_salt` additionally pins it to the diff
            // this row belongs to, so an open menu cannot survive the diff being
            // replaced underneath it — see `diff_menu_salt`.
            // Decide *whether to attach* the menu, not just what it draws: egui commits
            // to opening a popup on secondary-click regardless of whether the context_menu
            // closure draws anything, so an attached-but-empty closure still paints a
            // popup frame (fill/stroke/shadow) with nothing in it. Rows with no menu (the
            // commit-message header, the diffstat block) must never get `context_menu`
            // called at all.
            //
            // Hover is the second gate, for cost: `context_menu` is not a cheap no-op
            // when closed — it allocates and takes several `Context` locks before it
            // even checks — and this runs for every visible row every frame. A menu can
            // only *open* on a hovered row, and while one IS open every row must keep
            // attaching, because egui closes a popup whose owner stops calling in.
            //
            // The whole interaction is inside the gate, so a row nobody is pointing at
            // registers no widget at all. `rect_contains_pointer` answers the hover
            // question without one; going through `ui.interact` first would register
            // every visible row every frame just to ask.
            //
            // Ordered cheapest-first. `any_menu_open` is a `bool` read once a frame,
            // so the open-menu case — the one where every row must attach — never
            // touches the pointer at all. Then `pointer` (hoisted above) pre-filters:
            // only the row the pointer is actually inside pays for the real
            // `rect_contains_pointer`, which still decides, because it is the call
            // that accounts for the clip rect and any layer transform.
            //
            // The pre-filter compares UNTRANSFORMED coordinates, which agrees with
            // `rect_contains_pointer` exactly as long as this layer carries no
            // transform — gitkay sets none. Were one ever set, the disagreement is a
            // false NEGATIVE: a menu that fails to attach. Never a menu attached to
            // the wrong row, and so never a wrong write.
            // By LINE: a menu acts on a file and a hunk, neither of which a wrapped
            // line's second row means anything different for. The widget ID below is
            // `(line, sub)` for the same reason — `sub` only so two rows of one line
            // are two widgets — and NOT the visual row `i`, which names a different
            // line after every re-wrap. An open menu keyed on `i` would silently
            // re-point at whatever line landed on that row when the window was
            // resized; keyed on the line, the row it was opened on either survives
            // the re-wrap or stops being drawn, and egui closes a popup whose owner
            // stops calling in. Unwrapped, `line == i` and `sub == 0`, so this is the
            // id the pane has always used.
            let file = row_menu_target(line);
            if file.and_then(|f| test_files.get(f)) == Some(&true) {
                let gutter_row = egui::Rect::from_x_y_ranges(bar_x, rect.y_range());
                paint_row_bar(&bar_painter, gutter_row, TEST_STRIPE);
            }
            if let Some(file_idx) = file
                && (any_menu_open
                    || (pointer.is_some_and(|p| rect.contains(p))
                        && ui.rect_contains_pointer(rect)))
            {
                // `Sense::CLICK`, not `Sense::click()` — the latter is
                // `CLICK | FOCUSABLE`, which enters every diff row into the tab
                // order, so Tab would walk ~50 invisible per-row widgets instead
                // of reaching the search field. Nothing here reads `clicked()`;
                // the sense exists only so `context_menu` can see a right-click.
                let resp = ui.interact(
                    rect,
                    ui.scope_id().with(("diff_row", menu_salt, line, sub)),
                    egui::Sense::CLICK,
                );
                resp.context_menu(|ui| row_menu(ui, line, file_idx));
            }
            if let Some(bg) = row_bg {
                ui.painter().rect_filled(rect, 0.0, bg);
            }
            ui.painter().galley(rect.min, galley, fallback);
        }
    });
}

/// Finalize a freshly computed diff's cache key. The working-tree rows are the only
/// ones whose `content` could not be filled in when the key was built, so mix a hash of
/// the diff text in here — a working-tree edit then re-keys and can't be served a stale
/// cached diff. A real commit's oid pins its content and the range row's endpoints pin
/// its own (`GitkApp::diff_cache_key` hashed them already), so both are left alone. The
/// single place the "content only knowable from the diff" rule lives.
fn finalize_diff_key(mut key: DiffCacheKey, kind: CommitKind, data: &DiffData) -> DiffCacheKey {
    if kind.content_hashed_after_diff() {
        key.content = hash_diff_content(data);
    }
    key
}

/// Spawn a named detached thread running `f`, catching (and logging, with `panic_msg`) a
/// panic in `f` so one bad job can't kill the thread and silently break the feature for
/// the rest of the session. Returns the spawn result so the caller can still handle
/// thread exhaustion (`Builder::spawn` errors rather than panicking like bare `spawn`).
fn spawn_guarded(
    name: &str,
    panic_msg: &'static str,
    f: impl FnOnce() + Send + 'static,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    spawn_reporting(name, panic_msg, f, || {})
}

/// `spawn_guarded` for workers whose every exit must deliver a result: on a panic
/// in `f`, `on_panic` runs after the warning — sending the failure result that
/// clears the UI's in-flight tracking (loading state, `inflight_loads`,
/// `history_inflight`), which would otherwise strand: the dispatchers retain a
/// sender clone, so the channel never disconnects to signal the death.
fn spawn_reporting(
    name: &str,
    panic_msg: &'static str,
    f: impl FnOnce() + Send + 'static,
    on_panic: impl FnOnce() + Send + 'static,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).is_err() {
                log::warn!("{panic_msg}");
                on_panic();
            }
        })
}

/// Spawn the `gitkay-fonts` thread: run `config::build_fonts` off the main thread
/// (fontdb's system scan takes ~150ms warm-ish, up to ~1.5s cold) and send the result.
/// `cfg: None` makes the thread read the config itself (startup — the main thread
/// hasn't parsed it yet); the live config reload passes the just-parsed config.
/// Returns the receiving end, or `None` on spawn failure (callers build inline).
/// Startup and reload both take this route, so a config save never freezes the UI.
fn spawn_font_build(
    cfg: Option<config::Config>,
) -> Option<mpsc::Receiver<(egui::FontDefinitions, Vec<String>)>> {
    let (tx, rx) = mpsc::channel();
    spawn_guarded(
        "gitkay-fonts",
        "font build thread panicked; keeping current fonts",
        move || {
            let cfg = cfg.unwrap_or_else(config::read_or_default);
            let _ = tx.send(config::build_fonts(&cfg));
        },
    )
    .ok()
    .map(|_| rx)
}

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
type StoreSlot = Arc<std::sync::OnceLock<DiffStore>>;

/// The store, if there is one yet. One relaxed atomic load.
fn store_of(slot: &StoreSlot) -> Option<&DiffStore> {
    slot.get()
}

/// The two process-wide values a diff build needs and no worker may own: the
/// persistent store (published once the repo has been fingerprinted, off the
/// window-creation path) and the textconv drivers (whose warn-once set and
/// notes-cache lock are only meaningful shared).
///
/// One value rather than two parameters because they travel together everywhere —
/// `WorkerCtx`, `DiffLoadJob`, `GitkApp`, the pool spawn — and a new one of the
/// same shape then reaches every builder by construction, as `PrefetchBudget`'s
/// two bounds do.
#[derive(Clone, Default)]
struct DiffDeps {
    store: StoreSlot,
    textconv: Arc<Textconv>,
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
    // A textconv that could not be run is the third transient failure this guard
    // covers, and the one that most looks like a result: the delta simply shows its
    // raw body. Writing that to disk would serve "Binary files … differ" for weeks
    // after the driver is installed.
    if data.textconv_failed {
        log::debug!(
            "diff store: not storing {} — a textconv driver failed, so this diff \
             fell back to raw content",
            scope.source.oid()
        );
        return false;
    }
    if data.build_failed() {
        log::debug!(
            "diff store: not storing {} — the build failed",
            scope.source.oid()
        );
        return false;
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

/// One finished apply. Every worker exit reports one of these — success, failure,
/// or panic — so the in-flight flag can never stick and wedge the menus off.
struct ApplyResult {
    req: apply::ApplyRequest,
    outcome: Result<(), apply::ApplyError>,
}

/// Resolve the visual config — the diff theme slug and the `[diff.bands]`
/// background — logging any warnings and reporting whether one fired (the caller
/// flashes the config-error toast). The single resolve-and-warn point, shared by
/// startup and the live config reload so the two boundaries can't drift in what
/// they validate and surface; everything downstream carries the already-valid
/// `Copy` values.
fn resolve_config_visuals(cfg: &config::Config) -> (highlight::EmbeddedThemeName, DiffBg, bool) {
    let mut warned = false;
    let (theme, theme_warn) = highlight::resolve_theme(cfg.diff.theme.as_deref());
    if let Some(w) = theme_warn {
        log::warn!("{w}");
        warned = true;
    }
    let (diff_bg, bg_warnings) = config::resolve_diff_bg(&cfg.diff.bands);
    for w in &bg_warnings {
        log::warn!("{w}");
        warned = true;
    }
    (theme, diff_bg, warned)
}

/// The `DiffSettings` fields the diff toolbar owns, and `App::save` persists.
///
/// Grouped into a struct so `config_diff_settings` can list every field of its
/// result in one literal without taking four loose parameters — three of them
/// bools, which `clippy::fn_params_excessive_bools` refuses, and rightly: four
/// positional bools at a call site are four chances to swap two.
///
/// Not the whole of what the toolbar owns: `ToolbarViewSettings` holds the rest —
/// toolbar-owned and persisted too, but changing no diff DATA and so not
/// `DiffSettings` fields at all.
#[derive(Clone, Copy)]
struct ToolbarDiffSettings {
    context: u32,
    ignore_ws: bool,
    ignore_blank_lines: bool,
    detect_renames: bool,
    detect_copies: bool,
    hide_deleted: bool,
}

impl ToolbarDiffSettings {
    /// The toolbar-owned half of live settings — what the reload keeps hold of
    /// while it replaces the config-owned half.
    const fn of(s: DiffSettings) -> Self {
        Self {
            context: s.context,
            ignore_ws: s.ignore_ws,
            ignore_blank_lines: s.ignore_blank_lines,
            detect_renames: s.detect_renames,
            detect_copies: s.detect_copies,
            hide_deleted: s.hide_deleted,
        }
    }

    /// Restore from storage, or the toolbar's own defaults.
    ///
    /// Paired with `save`, and the pair is what makes "every control the toolbar
    /// owns is remembered" a compiled property rather than a promise in a doc
    /// comment: this is an exhaustive struct literal and `save` destructures
    /// exhaustively, so a field added above fails to build in both directions.
    /// Without that a fifth control compiles clean and quietly resets at every
    /// launch — the exact failure moving these off config was meant to end.
    fn load(storage: Option<&dyn eframe::Storage>) -> Self {
        Self {
            // Clamped: a stale or hand-edited value must not escape the range the
            // toolbar's own buttons are bounded by.
            context: stored(storage, "diff_context", 3u32).min(MAX_DIFF_CONTEXT),
            ignore_ws: stored(storage, "diff_ignore_ws", false),
            ignore_blank_lines: stored(storage, "diff_ignore_blank_lines", false),
            detect_renames: stored(storage, "diff_detect_renames", true),
            detect_copies: stored(storage, "diff_detect_copies", false),
            hide_deleted: stored(storage, "diff_hide_deleted", false),
        }
    }

    /// Persist. Keys are `diff_`-prefixed because these are `DiffSettings` fields;
    /// `ToolbarViewSettings`' are stored bare beside them, being `GitkApp`'s own.
    fn save(self, storage: &mut dyn eframe::Storage) {
        let Self {
            context,
            ignore_ws,
            ignore_blank_lines,
            detect_renames,
            detect_copies,
            hide_deleted,
        } = self;
        eframe::set_value(storage, "diff_context", &context);
        eframe::set_value(storage, "diff_ignore_ws", &ignore_ws);
        eframe::set_value(storage, "diff_ignore_blank_lines", &ignore_blank_lines);
        eframe::set_value(storage, "diff_detect_renames", &detect_renames);
        eframe::set_value(storage, "diff_detect_copies", &detect_copies);
        eframe::set_value(storage, "diff_hide_deleted", &hide_deleted);
    }
}

/// The toolbar's RENDER-only toggles, which `App::save` persists alongside
/// `ToolbarDiffSettings`.
///
/// A second struct rather than four more fields on that one, because the split is
/// real: these change no diff DATA, so they are not `DiffSettings` fields, key
/// neither cache, and have no config-reload branch. What they share with it is the
/// thing that matters here — the reader flipped them while reading, so they must come
/// back exactly as left.
///
/// It exists for the same reason its sibling does, and the reason is a failure this
/// group actually had: `load` is an exhaustive struct literal and `save` an exhaustive
/// destructure, so a fifth control fails to build in both directions. As three
/// hand-written pairs it was a convention, and the convention had already slipped —
/// `wrap` was added third and the doc comments enumerating the group still said
/// "`word_diff` and `line_numbers`". Miss one half and the tick silently resets at
/// every launch, with nothing to say why.
///
/// Not all of them are booleans any more: `side` is three-state, which changes
/// nothing here — what the group shares is being flipped while reading and having no
/// config key that could contradict it.
#[derive(Clone, Copy)]
struct ToolbarViewSettings {
    word_diff: bool,
    line_numbers: bool,
    wrap: bool,
    side: diff::DiffSide,
}

impl ToolbarViewSettings {
    /// Restore from storage, or the toolbar's own defaults — every toggle off and
    /// both sides shown, so a reader who has never touched them gets the plain pane.
    fn load(storage: Option<&dyn eframe::Storage>) -> Self {
        Self {
            word_diff: stored(storage, "word_diff", false),
            line_numbers: stored(storage, "line_numbers", false),
            wrap: stored(storage, "wrap", false),
            side: stored(storage, "diff_side", diff::DiffSide::default()),
        }
    }

    /// Persist. Keys are bare, these being `GitkApp`'s own rather than
    /// `DiffSettings` fields.
    fn save(self, storage: &mut dyn eframe::Storage) {
        let Self {
            word_diff,
            line_numbers,
            wrap,
            side,
        } = self;
        eframe::set_value(storage, "word_diff", &word_diff);
        eframe::set_value(storage, "line_numbers", &line_numbers);
        eframe::set_value(storage, "wrap", &wrap);
        eframe::set_value(storage, "diff_side", &side);
    }
}

/// Build the app's `DiffSettings` from the `[diff]` config section plus the
/// toolbar-owned fields. The single site listing which fields config owns —
/// startup and the live reload both build through it, so a config-owned field
/// can't be wired into one path and silently miss the other (and a new
/// `DiffSettings` field fails to compile here until someone decides who owns it).
const fn config_diff_settings(
    diff: &config::DiffSection,
    toolbar: ToolbarDiffSettings,
) -> DiffSettings {
    DiffSettings {
        // Toolbar-owned: set while reading a diff, persisted across runs, and
        // never overwritten by a config reload — there is no key to overwrite
        // them with.
        context: toolbar.context,
        ignore_ws: toolbar.ignore_ws,
        ignore_blank_lines: toolbar.ignore_blank_lines,
        detect_renames: toolbar.detect_renames,
        detect_copies: toolbar.detect_copies,
        hide_deleted: toolbar.hide_deleted,
        // Config-owned: no toolbar control, so config is the only source.
        show_stats: diff.show_stats,
        textconv: diff.textconv,
    }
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
fn textconv_for(tc: &Arc<Textconv>, settings: DiffSettings) -> Option<&Textconv> {
    settings.textconv.then(|| tc.as_ref())
}

/// Word-diff highlight colour for a changed run on a `kind` line: `backdrop` pushed
/// halfway toward the diff accent colour, so the patch is a brighter version of
/// whatever is actually behind it. The caller passes the row tint (syntax-on, where
/// the row is tinted) or the pane background (syntax-off, where it isn't).
fn emphasis_bg(
    kind: LineKind,
    palette: &highlight::DiffPalette,
    backdrop: egui::Color32,
) -> egui::Color32 {
    let accent = match kind {
        LineKind::Del => palette.deleted,
        _ => palette.added,
    };
    backdrop.lerp_to_gamma(accent, 0.5)
}

/// Split `body` into the maximal segments that share one syntax colour and one
/// emphasis state, cutting at every span and emphasis boundary. Each segment is
/// (byte range, colour, is-emphasised).
fn body_sections(
    body: &str,
    spans: &[highlight::Span],
    base_color: egui::Color32,
    emphasis: &[std::ops::Range<usize>],
) -> Vec<(std::ops::Range<usize>, egui::Color32, bool)> {
    let len = body.len();
    let mut cuts = vec![0usize, len];
    for (_, r) in spans {
        cuts.push(r.start.min(len));
        cuts.push(r.end.min(len));
    }
    for r in emphasis {
        cuts.push(r.start.min(len));
        cuts.push(r.end.min(len));
    }
    cuts.sort_unstable();
    cuts.dedup();
    let mut out = Vec::new();
    for w in cuts.windows(2) {
        let (a, b) = (w[0], w[1]);
        if a >= b {
            continue;
        }
        let color = spans
            .iter()
            .find(|(_, r)| r.start <= a && a < r.end)
            .map_or(base_color, |(c, _)| *c);
        let emph = emphasis.iter().any(|r| r.start <= a && a < r.end);
        out.push((a..b, color, emph));
    }
    out
}

/// How many characters of one row the pane will lay out.
///
/// **The frame's vertex buffer grows with the LONGEST line, not with the viewport.**
/// egui lays a `layout_no_wrap` line out as ONE galley row, and the tessellator culls
/// by row rather than by glyph — so every character of that row becomes four vertices
/// whether it is on screen or a mile off it. A single 8.3M-character line (a minified
/// bundle) asked wgpu for a **666MB** vertex buffer against its 256MB limit and
/// panicked the process from inside `paint_and_update_textures`, after a 3.4s frame.
/// Nothing above the renderer bounds this: the diff pane virtualizes rows vertically
/// and clips horizontally, and a clip rect does not reduce what is tessellated.
///
/// 10,000 characters is on the order of 35 screens of horizontal scrolling at a typical
/// monospace advance, so nothing anyone can actually read is lost; what it buys is a
/// worst case — every visible row that long — of roughly 40MB of vertices instead of an
/// unbounded one.
///
/// **A RENDER cap and nothing else.** The row's text is untouched, so word diff, the
/// scroll anchor, the persistent store, the diffstat and every write action still see
/// the whole line; only the glyphs stop. And it is never silent — see
/// `clip_row_text`.
const MAX_ROW_RENDER_CHARS: usize = 10_000;

/// Where `text` has to be cut to fit `MAX_ROW_RENDER_CHARS`, or `None` when it fits —
/// which is every row of every ordinary diff. See `highlight::char_cut` for why the
/// walk is shared with the tokenizing bound while the number stays here.
fn clip_row_text(text: &str) -> Option<usize> {
    highlight::char_cut(text, MAX_ROW_RENDER_CHARS)
}

/// Spans restricted to the byte window one row draws, and rebased to it: those
/// outside go, and one STRADDLING either edge is truncated rather than dropped.
///
/// Dropping it would be the easy reading of `append_body`, whose `body.get(range)`
/// answers `None` for an out-of-range span and skips it — but that path emits ONLY the
/// spans, so a straddler taken out takes visible text with it, leaving a gap at exactly
/// the place the reader is looking when they scroll to the cut.
///
/// Two things narrow a window and they compose: the `MAX_ROW_RENDER_CHARS` clip, and
/// soft wrapping, where a visual row draws one slice of its line.
fn window_spans(spans: &[highlight::Span], w: &std::ops::Range<usize>) -> Vec<highlight::Span> {
    spans
        .iter()
        .filter_map(|(c, r)| Some((*c, clip_to_window(r, w)?)))
        .collect()
}

/// `window_spans` for the word-diff emphasis, which is bare ranges over the same body.
fn window_ranges(
    ranges: &[std::ops::Range<usize>],
    w: &std::ops::Range<usize>,
) -> Vec<std::ops::Range<usize>> {
    ranges.iter().filter_map(|r| clip_to_window(r, w)).collect()
}

/// One range cut to `w` and rebased to it, or `None` where the two do not overlap —
/// the half both functions above are about, written once because it is the half that
/// is easy to get wrong: the truncation of a STRADDLING range is what keeps visible
/// text from vanishing, and it was previously spelled out separately in each.
fn clip_to_window(
    r: &std::ops::Range<usize>,
    w: &std::ops::Range<usize>,
) -> Option<std::ops::Range<usize>> {
    (r.start < w.end && w.start < r.end)
        .then(|| r.start.max(w.start) - w.start..r.end.min(w.end) - w.start)
}

/// Say that a row was clipped, and by how much. A no-op for `cut = None`, which is
/// every row of every ordinary diff.
///
/// It is never silent, for the reason nothing else here is: a line that simply STOPS
/// reads as the line's content, and the reader has no way to tell a truncated minified
/// bundle from one that really ends there. In the dim colour, since it is not content.
///
/// Bytes rather than characters because `len()` is O(1) where counting the remaining
/// characters would walk the 8M-character tail this exists to avoid touching — once per
/// visible row per frame.
fn append_clip_marker(
    job: &mut egui::text::LayoutJob,
    font_id: &egui::FontId,
    palette: &highlight::DiffPalette,
    full: &str,
    cut: Option<usize>,
) {
    let Some(at) = cut else { return };
    job.append(
        &format!(" … {} more bytes", full.len() - at),
        0.0,
        egui::text::TextFormat {
            font_id: font_id.clone(),
            color: palette.dim,
            ..Default::default()
        },
    );
}

/// Append a diff line's body to `job`. `emph_bg = None` is the fast path (syntax
/// spans, or a single base colour); `Some(bg)` splits the body at span/emphasis
/// boundaries and paints the changed runs with `bg` (word-diff).
fn append_body(
    job: &mut egui::text::LayoutJob,
    font_id: &egui::FontId,
    body: &str,
    spans: &[highlight::Span],
    base_color: egui::Color32,
    emphasis: &[std::ops::Range<usize>],
    emph_bg: Option<egui::Color32>,
) {
    use egui::text::TextFormat;
    let fmt = |color, background| TextFormat {
        font_id: font_id.clone(),
        color,
        background,
        ..Default::default()
    };
    match emph_bg {
        Some(bg) => {
            for (range, color, emph) in body_sections(body, spans, base_color, emphasis) {
                if let Some(text) = body.get(range) {
                    let background = if emph { bg } else { egui::Color32::TRANSPARENT };
                    job.append(text, 0.0, fmt(color, background));
                }
            }
        }
        None if spans.is_empty() => {
            job.append(body, 0.0, fmt(base_color, egui::Color32::TRANSPARENT));
        }
        None => {
            for (color, range) in spans {
                if let Some(text) = body.get(range.start..range.end) {
                    job.append(text, 0.0, fmt(*color, egui::Color32::TRANSPARENT));
                }
            }
        }
    }
}

/// What the display has derived for one VISUAL row: which slice of its line the row
/// draws, and how that slice is coloured beyond its kind — the line's syntax spans
/// and its word-diff emphasis, each empty when nothing has been computed for it,
/// which renders identically to "computed to nothing" so the render never has to
/// tell them apart.
///
/// One value rather than three parameters because they are looked up together and
/// answer one question between them: what does this row put on screen? The spans and
/// emphasis are per LINE (two `PerRow`s beside the diff, on the same index) and the
/// slice is per row, which is exactly the pairing `diff_row_job` has to reconcile —
/// `window_spans` cuts the first two to the third.
#[derive(Clone, Copy)]
struct RowStyle<'a> {
    spans: &'a [highlight::Span],
    emphasis: &'a [std::ops::Range<usize>],
    /// The whole line without soft wrapping (`diff::RowSlice::whole`), one window of
    /// it with.
    slice: &'a diff::RowSlice,
}

/// Build the `LayoutJob` for one diff row plus its optional background tint. With
/// `syntax` on, code lines render their token spans over the theme foreground, an
/// accent +/-/space gutter (synthesized from `kind`, so context and changed lines
/// share one column), and an add/del row tint. With `syntax` off the whole line
/// takes one flat `kind_color` and there is no row tint — but the marker column is
/// still one character wide in both modes: the literal `+`/`-` where the text has
/// one, a synthesized space where it does not (git2 gives a context row no origin
/// char). Word-diff emphasis backgrounds apply either way — blended from
/// the row tint when syntax-on, from the pane background when off. Structural
/// (non-code) lines render whole in one palette colour in both modes.
///
/// `linenos` prepends the line-number gutter, ahead of the +/- column and ahead of
/// the structural early return — a hunk or file header belongs to the patch and so
/// keeps the column (blank), or every header would sit a gutter-width left of the
/// code under it. A zero-width gutter (the feature off) writes nothing, in both
/// modes and for every kind.
///
/// `slice` is which part of the line this VISUAL row draws — the whole of it without
/// soft wrapping, one window of it with. A continuation row (`!slice.first`) draws
/// spaces in the gutter and marker columns rather than repeating them, so a wrapped
/// line's text stays in one column: the numbers belong to the line, not to each row
/// it takes.
fn diff_row_job(
    line: LineRef<'_>,
    row: RowStyle<'_>,
    palette: &highlight::DiffPalette,
    font_id: &egui::FontId,
    linenos: LineNoGutter,
    word_diff: bool,
    syntax: bool,
) -> (egui::text::LayoutJob, Option<egui::Color32>) {
    use egui::text::{LayoutJob, TextFormat};
    let slice = row.slice;
    let fmt = |color| TextFormat {
        font_id: font_id.clone(),
        color,
        ..Default::default()
    };
    let mut job = LayoutJob::default();

    // The numbers take the palette's dim colour in both modes rather than the
    // row's: they are not part of the line, and a `+` line whose number was green
    // too would read as content.
    let mut gutter = String::new();
    if slice.first {
        linenos.write(line, &mut gutter);
    } else {
        linenos.blank(line, &mut gutter);
    }
    if !gutter.is_empty() {
        job.append(&gutter, 0.0, fmt(palette.dim));
    }

    // The text this row draws, derived ONCE for both exits below — two things narrow
    // it and they compose: the wrap slice, and the `MAX_ROW_RENDER_CHARS` clip applied
    // to whatever the slice left (so the clip is a no-op under wrapping, where a slice
    // is already a window wide). Derived here rather than in each branch because the
    // structural exit is the one nobody thinks about, and it is as able to carry an
    // enormous row as a patch line is.
    let whole = line.rendered();
    let text = whole.get(slice.range.clone()).unwrap_or("");
    let cut = clip_row_text(text);

    // Non-code lines (hunk/file header/meta/stat) take one flat colour in both modes.
    // Clipped like any other row: a commit message is a header line, and nothing stops
    // one being a single enormous paragraph.
    if !line.kind.is_code() {
        job.append(
            cut.map_or(text, |at| &text[..at]),
            0.0,
            fmt(kind_color(line.kind, palette)),
        );
        append_clip_marker(&mut job, font_id, palette, text, cut);
        return (job, None);
    }

    // Gutter — the +/-/space diff marker. A continuation row keeps the column and
    // leaves it empty, for the same reason the line numbers do.
    if !slice.first {
        job.append(" ", 0.0, fmt(palette.marker));
    } else if syntax {
        // Synthesize from `kind` so context lines get a space and share the +/-
        // column; drawn in the accent colour.
        let (glyph, glyph_color) = match line.kind {
            LineKind::Add => ("+", palette.added),
            LineKind::Del => ("-", palette.deleted),
            _ => (" ", palette.marker),
        };
        job.append(glyph, 0.0, fmt(glyph_color));
    } else {
        // Keep the literal marker bytes (only Add/Del carry one) in the flat
        // colour — and stand a space in where there are none. git2 excludes the
        // origin char from a context row's content, so without this a context
        // body starts one column left of every +/- body, which is not what git's
        // own output does and is plain to see against the line-number column.
        let marker_len = line.text.len() - line.body().len();
        if marker_len > 0 {
            job.append(
                &line.text[..marker_len],
                0.0,
                fmt(kind_color(line.kind, palette)),
            );
        } else {
            job.append(" ", 0.0, fmt(palette.marker));
        }
    }

    // Body — syntax spans over the theme foreground (syntax-on) or one flat colour
    // with no spans (syntax-off). Word-diff emphasis paints changed runs over the
    // right backdrop: the row's own add/del tint when syntax-on, else the pane bg.
    let (base_color, spans, backdrop): (_, &[highlight::Span], _) = if syntax {
        let tint = match line.kind {
            LineKind::Del => palette.deleted_bg,
            _ => palette.added_bg,
        };
        // Spans hold byte ranges into body(); an empty span set renders plain, which
        // is what a row nobody has tokenized yet looks like.
        (palette.foreground, row.spans, tint)
    } else {
        (kind_color(line.kind, palette), &[], palette.background)
    };
    // With the toggle off — or the lazy pass not yet over this line — render
    // un-emphasized; the per-frame viewport pass fills visible lines in.
    let emphasis: &[std::ops::Range<usize>] = if word_diff { row.emphasis } else { &[] };
    let emph_bg = (!emphasis.is_empty()).then(|| emphasis_bg(line.kind, palette, backdrop));
    // The spans and emphasis index into the body, so they are cut to the same window
    // the text was — all three together, or the ranges outlive the text they point at.
    let window = slice.range.start..slice.range.start + cut.unwrap_or(text.len());
    // `Cow`, so the ordinary unwrapped row — every row of every ordinary diff —
    // borrows what it already has, and a sliced or clipped one owns the two short
    // vectors it had to rebuild.
    let (body, spans, emphasis) = if window == (0..whole.len()) {
        (
            whole,
            std::borrow::Cow::Borrowed(spans),
            std::borrow::Cow::Borrowed(emphasis),
        )
    } else {
        (
            cut.map_or(text, |at| &text[..at]),
            std::borrow::Cow::Owned(window_spans(spans, &window)),
            std::borrow::Cow::Owned(window_ranges(emphasis, &window)),
        )
    };
    append_body(
        &mut job, font_id, body, &spans, base_color, &emphasis, emph_bg,
    );
    append_clip_marker(&mut job, font_id, palette, text, cut);

    let row_bg = match line.kind {
        LineKind::Add if syntax => Some(palette.added_bg),
        LineKind::Del if syntax => Some(palette.deleted_bg),
        _ => None,
    };
    (job, row_bg)
}

/// The two commit-derived lookup maps `compute_branch_highlight` needs: oid → index, and
/// first-parent oid → its (topologically latest) child index. Built once when `commits`
/// changes and cached on `GitkApp`, so per-selection highlighting doesn't rescan every
/// commit on each arrow-key step.
fn build_commit_indexes(
    commits: &[CommitInfo],
) -> (
    std::collections::HashMap<git2::Oid, usize>,
    std::collections::HashMap<git2::Oid, usize>,
) {
    let index_by_oid = commits
        .iter()
        .enumerate()
        .map(|(i, c)| (c.oid, i))
        .collect();
    let mut first_child_of: std::collections::HashMap<git2::Oid, usize> =
        std::collections::HashMap::new();
    for (i, c) in commits.iter().enumerate() {
        if let Some(first_parent) = c.parents.first() {
            // Only record the first child we encounter (topologically latest).
            first_child_of.entry(*first_parent).or_insert(i);
        }
    }
    (index_by_oid, first_child_of)
}

/// Extend the two lookup maps for `new` rows appended at index `base` — the same
/// fold `build_commit_indexes` runs, continued (plain insert for the index map,
/// `or_insert` for first-child), so an appended list carries exactly the maps a
/// fresh build would produce.
fn extend_commit_indexes(
    index_by_oid: &mut std::collections::HashMap<git2::Oid, usize>,
    first_child_of: &mut std::collections::HashMap<git2::Oid, usize>,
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
/// end-of-list resume state (what `append_commits` continues from). Built by
/// `derive_from_commits` — on the history worker for a rebuild, on the UI thread
/// otherwise — and installed atomically via `install_derived` so the pieces
/// can't go out of sync with each other.
struct DerivedHistory {
    graph_rows: Vec<GraphRow>,
    graph_max_cols: usize,
    commit_index_by_oid: std::collections::HashMap<git2::Oid, usize>,
    first_child_of: std::collections::HashMap<git2::Oid, usize>,
    layout_state: GraphLayoutState,
}

fn derive_from_commits(commits: &[CommitInfo]) -> DerivedHistory {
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
fn compute_branch_highlight(
    commits: &[CommitInfo],
    start_idx: usize,
    index_by_oid: &std::collections::HashMap<git2::Oid, usize>,
    first_child_of: &std::collections::HashMap<git2::Oid, usize>,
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

// ── Colors ───────────────────────────────────────────────────────────────

/// Graph lane palette: the first 8 (most distinct) entries of `REF_COLORS`, so the
/// two palettes stay one table.
const GRAPH_COLORS: &[(u8, u8, u8)] = REF_COLORS.split_at(8).0;

const fn graph_color(col: usize) -> egui::Color32 {
    let (r, g, b) = GRAPH_COLORS[col % GRAPH_COLORS.len()];
    egui::Color32::from_rgb(r, g, b)
}

/// A deterministic palette entry for `name`: a multiplicative byte hash folded into
/// `palette` by modulo. `mult` tunes the spread and differs per call site.
fn hashed_color(name: &str, mult: u32, palette: &[(u8, u8, u8)]) -> egui::Color32 {
    let hash = name
        .bytes()
        .fold(0u32, |acc, b| acc.wrapping_mul(mult).wrapping_add(b as u32));
    let (r, g, b) = palette[(hash as usize) % palette.len()];
    egui::Color32::from_rgb(r, g, b)
}

/// Deterministic color for an author name.
fn author_color(name: &str) -> egui::Color32 {
    hashed_color(name, 31, GRAPH_COLORS)
}

/// Extended palette for ref labels — more variation than graph colors.
const REF_COLORS: &[(u8, u8, u8)] = &[
    (203, 166, 247), // mauve
    (148, 226, 213), // teal
    (249, 226, 175), // yellow
    (166, 227, 161), // green
    (245, 194, 231), // pink
    (137, 180, 250), // blue
    (250, 179, 135), // peach
    (137, 220, 235), // sky
    (180, 190, 254), // lavender
    (242, 205, 205), // flamingo
    (245, 224, 220), // rosewater
    (148, 187, 233), // sapphire
];

/// Deterministic color for a ref name.
fn ref_color(name: &str) -> egui::Color32 {
    hashed_color(name, 37, REF_COLORS)
}

const BG: egui::Color32 = egui::Color32::from_rgb(30, 30, 46);
const TEXT: egui::Color32 = egui::Color32::from_rgb(205, 214, 244);
const SUBTEXT: egui::Color32 = egui::Color32::from_rgb(108, 112, 134);
// Dimmer than SUBTEXT: the shared parent path in a grouped directory header, so the
// leaf directory (drawn in SUBTEXT) stands out from the repeated ancestor path.
const SUBTEXT_DIM: egui::Color32 = egui::Color32::from_rgb(78, 81, 99);
const SURFACE0: egui::Color32 = egui::Color32::from_rgb(49, 50, 68);
const GREEN: egui::Color32 = egui::Color32::from_rgb(166, 227, 161);
const RED: egui::Color32 = egui::Color32::from_rgb(243, 139, 168);
const YELLOW: egui::Color32 = egui::Color32::from_rgb(249, 226, 175);
/// The bar marking test code — on a sidebar row and down the pane beside its patch.
/// Sky, because every warmer hue already means something: green/red are added/deleted,
/// yellow a search match, mauve the selection.
const TEST_STRIPE: egui::Color32 = egui::Color32::from_rgb(137, 220, 235);

/// A sidebar file row's name colour. A file with no patch body in the pane is drawn
/// dim, hovered or not: it is still listed, with its counts and its context menu, but
/// a click has nowhere to scroll to.
const fn file_row_name_color(hovered: bool, has_body: bool) -> egui::Color32 {
    match (has_body, hovered) {
        (false, _) => SUBTEXT,
        (true, true) => egui::Color32::from_rgb(220, 224, 252),
        (true, false) => TEXT,
    }
}
/// Width of a row's left-edge marker bar — the commit list's search match and the
/// file list's test code (`paint_row_bar`), and the diff pane's test bar beside them.
const ROW_BAR_W: f32 = 3.0;

/// A `ROW_BAR_W` marker bar down `row`'s left edge.
fn paint_row_bar(painter: &egui::Painter, row: egui::Rect, color: egui::Color32) {
    let bar = egui::Rect::from_min_size(row.min, egui::vec2(ROW_BAR_W, row.height()));
    painter.rect_filled(bar, 0.0, color);
}

/// `c` at a given alpha — for translucent tints derived from the named palette
/// constants, so a palette retune can't leave a tint behind on the old colour.
/// A fn (not a const) because `from_rgba_unmultiplied` is gamma-correct and not
/// const-constructible.
fn tinted(c: egui::Color32, alpha: u8) -> egui::Color32 {
    egui::Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), alpha)
}

/// The mauve accent (`GRAPH_COLORS[0]`) at a given alpha.
fn mauve(alpha: u8) -> egui::Color32 {
    let (r, g, b) = GRAPH_COLORS[0];
    egui::Color32::from_rgba_unmultiplied(r, g, b, alpha)
}

/// Mauve selection accent (translucent) — the fill behind the selected commit row and
/// the current file in the file list, so the two stay in sync.
fn select_accent() -> egui::Color32 {
    mauve(40)
}

// ── App state ────────────────────────────────────────────────────────────

/// The one in-flight foreground diff load: when the reader started waiting, and what
/// the build is reporting back.
///
/// Both, together, because both are only meaningful while a load is running and both
/// must stop being read the moment one is not: `Option<DiffLoadState>` is the whole
/// "is a diff loading?" answer, where two parallel fields could disagree.
struct DiffLoadState {
    /// When the current RUN of loading began — preserved across re-dispatch, so a
    /// burst of navigation is one wait rather than a series of fresh ones. What
    /// `DIFF_PLACEHOLDER_DELAY` is measured against.
    started: std::time::Instant,
    /// What the running build writes into (`diff::DiffProgress`), read once a frame
    /// by the placeholder. Shared with the worker, and with `inflight_loads` so a
    /// bounce-back can adopt it.
    progress: Arc<DiffProgress>,
    /// Whether this load rebuilds the diff of the commit already on screen.
    ///
    /// Suppresses the "Loading diff…" placeholder: on a rebuild the outgoing diff is
    /// the SAME commit in a different shape, so holding it says more than blanking
    /// does, and pre-highlighting deliberately pushes these loads past the threshold
    /// (measured 118–154ms) in order to arrive coloured. A commit switch still blanks —
    /// there the outgoing content is a different commit.
    ///
    /// In here for the reason the two fields above are: it is meaningful only while a
    /// load is running, and beside the `Option` as a bare `bool` it was a third thing
    /// to reset in lockstep with them.
    is_rebuild: bool,
    /// The row this load is building — what `dispatch_commit_stats` leaves to the pane
    /// (`supplied_by_pane`). Carried rather than read off the selection, which is a
    /// different fact that merely coincides with it.
    oid: git2::Oid,
    /// The wait is on a prefetch warm the click adopted (`GitkApp::adopted_warm`), not
    /// on a foreground build: `progress` is a fresh handle nothing writes into, so the
    /// placeholder says the diff is being built in the background instead of a phase.
    adopted: bool,
}

/// Drives the one-time deferral of the startup diff. `GitkApp::new` runs during
/// window creation (eframe doesn't paint until the creator returns), so computing
/// the first diff there blocks the window from appearing on a potentially slow,
/// I/O-bound `get_diff_data` (the working-tree entry stats files; a large diff
/// tokenizes). Instead the graph paints on the first frame and the diff loads on
/// the next one.
enum StartupDiff {
    /// First frame not yet painted: show an empty diff pane, then request a repaint.
    NeedsPaint,
    /// First frame painted: load the selected commit's diff now (this frame).
    NeedsLoad,
    /// Loaded (or nothing to load) — steady state.
    Done,
}

/// Where a commit's diff was left: the diff pane's top LINE and the file-list
/// sidebar's scroll offset. Kept per oid in `GitkApp::scroll_memory` (session-only)
/// so revisiting a commit reopens both views where they were. The diff side is a
/// line index, not pixels — it survives font-size changes, clamps cleanly when a
/// settings change reshapes the diff, and means the same thing after a soft-wrap
/// re-wrap has moved every visual row (which a stored row would not).
#[derive(Clone, Copy)]
struct ScrollMemory {
    /// A LINE of the diff, despite the name it has carried since rows and lines
    /// were the same number.
    diff_row: usize,
    file_list_y: f32,
}

/// What a (re)load owes the diff pane's scroll state, decided from the key of the
/// diff ON SCREEN and the oid being loaded — the single place that distinction is
/// made, and pure so the pairing it enforces is testable without a `GitkApp`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ScrollPlan {
    /// Same commit, rebuilt content: a toolbar toggle, a config reload, the
    /// virtual rows' refresh after a worktree edit. The remembered position is
    /// older than what is on screen, and the live row offset now names a
    /// different line — so capture an anchor and put the reader back on THEIR
    /// line once the rebuild lands.
    Anchor,
    /// A different commit: queue its remembered position from `scroll_memory`.
    /// Any pending anchor belongs to a diff being navigated away from — it is
    /// cleared unconditionally above, in `load_selected_diff`, before this is
    /// even matched on; this arm only queues the restore.
    Restore,
}

impl ScrollPlan {
    fn of(displayed: Option<git2::Oid>, wanted: git2::Oid) -> Self {
        if displayed == Some(wanted) {
            Self::Anchor
        } else {
            Self::Restore
        }
    }
}

/// A pending diff-pane scroll target, in whichever coordinate system the asker
/// actually has one in.
///
/// Without soft wrapping the two are the same number. With it they are not, and
/// which one a request is stated in is a property of the request rather than
/// something to normalize at the source:
///
/// - Everything that names a place in the CONTENT — a file click, a page-by-file
///   step, a restored position, a resolved anchor — has a line, and must keep it. A
///   line survives a width change, so a target queued before a resize still means
///   what it meant; and it is resolved against the index for the content being
///   drawn, at the `ScrollArea`, rather than against the outgoing diff's.
/// - The half-screen Space step has a visual row and only a visual row. Rounding it
///   to a line is not a small loss: half a screen inside a line that is itself
///   screens tall is a sub-row number `row_of_line` cannot produce, so the step
///   would land back at that line's first row and the key would do nothing at all.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum DiffScrollTo {
    Line(usize),
    Row(usize),
}

impl DiffScrollTo {
    /// As a logical line, for the two read-ahead windows that index `diff_lines`.
    fn line(self, map: diff::RowMap<'_>) -> usize {
        match self {
            Self::Line(l) => l,
            Self::Row(r) => map.line_of_row(r).0,
        }
    }

    /// As a visual row, which is what the `ScrollArea`'s offset is measured in.
    fn row(self, map: diff::RowMap<'_>) -> usize {
        match self {
            Self::Line(l) => map.row_of_line(l),
            Self::Row(r) => r,
        }
    }
}

/// What `main()` starts for syntax highlighting before the window exists, handed to
/// `GitkApp::new` together.
struct StartupHighlight {
    /// The startup-prewarmed highlighter, until installed.
    prewarm_rx: Option<mpsc::Receiver<Arc<Highlighter>>>,
    /// The long-lived highlight thread, when it spawned.
    service: Option<HighlightService>,
}

/// A hash search that has to reach past the loaded rows: what `reveal_unloaded_sha`
/// started, and what the search bar shows in place of the match count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShaReveal {
    /// Another history load is in flight, and the reveal waits for it. Dispatching
    /// would supersede it: a watcher rebuild superseded that way is simply lost, with
    /// nothing to re-arm it. So the reveal check runs again once that load lands,
    /// against the rows it brought. The load can also be the reveal's own walk for a
    /// prefix of this query or one extending it, kept across the keystroke
    /// (`keep_or_abandon_reveal_walk`): its rows are looked in the same way.
    Queued,
    /// The reveal's own load is in flight; its result selects the match.
    Searching,
    /// The reveal's own load is in flight a second time, after the first was lost:
    /// it failed, or the walk no longer lined up and came back as a rebuild. Losing
    /// this one too ends the reveal, so a load that keeps failing is retried once and
    /// is not re-dispatched for ever.
    Retrying,
    /// The search came back without the commit.
    Missed(SeekMiss),
}

/// How far into the history a hash search looks: `HISTORY_OID_CAP`, the most oids the
/// startup walk caches, so the cached route and the walking route stop at the same
/// place and say the same thing when they do.
#[cfg(not(test))]
const fn seek_cap() -> usize {
    HISTORY_OID_CAP
}

/// The test build's cap: `HISTORY_OID_CAP`, unless a test has lowered it
/// (`tests::with_seek_cap`) so that running out of it happens on a fixture of a few
/// hundred commits. Read on the UI thread, where the reveal is dispatched.
#[cfg(test)]
fn seek_cap() -> usize {
    tests::forced_seek_cap().unwrap_or(HISTORY_OID_CAP)
}

/// Whether a highlight pass is refused a thread of its own before the spawn is tried:
/// never, in the app — only thread exhaustion refuses one there.
#[cfg(not(test))]
const fn pass_thread_refused() -> bool {
    false
}

/// The test build's answer: never, unless a test is standing in for thread exhaustion
/// (`tests::with_pass_thread_refused`) to drive the UI-thread fallback.
#[cfg(test)]
fn pass_thread_refused() -> bool {
    tests::forced_pass_thread_refusal()
}

/// `n` with its thousands separated by commas: `200,000`.
fn digits_grouped(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, d) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(d);
    }
    out
}

struct GitkApp {
    commits: Vec<CommitInfo>,
    graph_rows: Vec<GraphRow>,
    /// Cached `max(num_cols)` over `graph_rows`, recomputed only when `graph_rows` is
    /// rebuilt — so the per-frame graph-width sizing needn't rescan every row.
    graph_max_cols: usize,
    /// Cached commit-index maps (oid → index, first-parent-oid → child index) for
    /// `compute_branch_highlight`, rebuilt with `commits` so per-selection highlighting
    /// doesn't rescan all commits on each arrow-key step. See `build_commit_indexes`.
    commit_index_by_oid: std::collections::HashMap<git2::Oid, usize>,
    first_child_of: std::collections::HashMap<git2::Oid, usize>,
    /// The graph layout's end-of-list resume state, kept in lockstep with
    /// `graph_rows` (installed by `install_derived`, advanced by `append_commits`)
    /// so a lazy-load append lays out only its tail.
    graph_layout_state: GraphLayoutState,
    selected: Option<usize>,
    startup_diff: StartupDiff, // one-time: defer the first diff off the window-creation path

    /// The displayed diff's rows and file entries — SHARED, not owned: the highlight
    /// worker holds the same allocations, so handing it a diff costs two refcount bumps
    /// rather than a copy of every row (12.0s on the frame loop, at 76.5M lines). They
    /// are immutable while displayed; `resync_file_layout`'s re-lay is the one writer,
    /// through `Arc::make_mut`.
    diff_lines: Arc<DiffLines>,
    diff_files: Arc<Vec<FileEntry>>,
    /// The rows' syntax spans, indexed alongside `diff_lines`. Filled by the highlight
    /// worker's batches, carried into the cache with the diff (a revisit keeps its
    /// colour) and dropped by the store (an entry on disk is theme-independent).
    diff_spans: diff::RowSpans,
    /// The rows' word-diff emphasis, indexed alongside `diff_lines`. Owned here alone
    /// and dropped with the displayed diff: `ensure_visible_word_emphasis` fills one
    /// window at a time, so what is dropped refills in the frame it is next needed.
    diff_emphasis: diff::RowEmphasis,
    file_rows: Vec<FileListRow>, // cached file-list rows; rebuilt when diff_files or file_list changes
    /// Where the diff pane is being asked to scroll, one-shot: set by whatever
    /// navigated, consumed by the render. See `DiffScrollTo` for why it is not
    /// simply a row.
    diff_scroll_to: Option<DiffScrollTo>,
    /// Per-commit scroll positions, remembered for the session so re-selecting a
    /// commit reopens the diff and file list where they were left (an unvisited
    /// commit opens at the top). Saved by `stash_current_diff` when a displayed
    /// diff is replaced; queued for restore by `load_selected_diff`.
    scroll_memory: std::collections::HashMap<git2::Oid, ScrollMemory>,
    /// One-shot file-list restore target — the sidebar's `diff_scroll_to`
    /// analogue: set on selection, consumed by the sidebar render once no diff
    /// load is in flight (mid-load the sidebar still shows the outgoing diff).
    file_list_scroll_to: Option<f32>,
    /// Where the diff pane was reading when a same-oid rebuild was dispatched:
    /// captured by `load_selected_diff` from the content still on screen, and
    /// consumed by `apply_loaded_diff` once the rebuilt content is installed.
    /// Tagged with the oid it was measured against — `apply_loaded_diff` checks
    /// the tag and drops a mismatched anchor instead of resolving it against the
    /// wrong diff's lines. The tag is load-bearing, not belt-and-braces: `selected`
    /// can move without going through `load_selected_diff` at all
    /// (`jump_to_current_match_deferred` selects on a search keystroke and defers
    /// the diff load), and the `awaiting` install routes deliberately let a
    /// result for `selected_oid()` install even under a stale epoch, so a
    /// different commit's install — landing while this one's anchored load is
    /// still in flight — can consume (via `take()`) the anchor measured for
    /// this commit before it ever resolves. A load always installs under its
    /// own oid (the drain re-keys from `key.oid`); it is the *consumption*,
    /// not the installation, that crosses commits.
    pending_anchor: Option<(git2::Oid, DiffAnchor)>,
    /// The sidebar's live scroll offset, recorded each frame it renders — what
    /// `stash_current_diff` saves into `scroll_memory` for the outgoing commit.
    file_list_scroll: f32,
    /// The file the sidebar has already followed the diff to — so the follow fires on
    /// the frame the diff crosses a file boundary and on no other. Compared against
    /// the live `current_file` in `show_file_sidebar`; see the follow there for why it
    /// is written even on the frames that do not scroll.
    file_list_tracked: Option<usize>,
    /// Where the diff pane is, in both coordinate systems — written by the render
    /// each frame, read by the frame loop on the next one. See `DiffViewport`.
    diff_viewport: Arc<DiffViewport>,
    /// Soft-wrap patch lines to the pane width — the toolbar's "Soft wrap", with
    /// no config key behind it. Render-only, so it is not in `DiffSettings` and
    /// neither cache is keyed on it.
    wrap: bool,
    /// Where each line sits in visual-row space, for the width the pane last had.
    /// Measured lazily in the render — the first frame that draws a wrapped pane —
    /// and dropped wherever the content, the width or the gutter moves.
    /// `None` with `wrap` off, which is the identity mapping.
    diff_wrap: Option<diff::WrapIndex>,
    /// Which side of the diff the pane shows — the toolbar's "Side", with no config
    /// key behind it. Render-only, like `wrap` above: it hides rows and rebuilds
    /// nothing, so it is not in `DiffSettings` and neither cache is keyed on it.
    side: diff::DiffSide,
    /// Where each line sits in view-row space under `side`, over the wrap index
    /// beside it. Measured lazily in the render and dropped wherever the content,
    /// the mode or the wrapping moves, exactly as `diff_wrap` is. `None` in `Both`,
    /// which is the identity mapping.
    diff_sides: Option<diff::SideIndex>,
    graph_scroll_to: Option<(usize, Option<egui::Align>)>, // (commit index, alignment) to scroll to in graph view
    repo_path: String,
    scope: cli::Scope, // CLI ref/path scope, set once at startup
    /// Why the view shows less than `scope` asked for (`history::scope_notice`), drawn
    /// as a bar above the commit list. `None` while the first real walk is still
    /// running, so a slow startup is never captioned "no commits match".
    ///
    /// Recomputed from each installed list rather than posted by whatever noticed, and
    /// deliberately not dismissible: it states what is on screen right now, so the
    /// reload that finds commits clears it and nothing can silence a claim that is
    /// still true.
    scope_notice: Option<ScopeNotice>,
    search_text: String,
    search_matches: Vec<usize>,
    search_cursor: usize,
    /// Where a hash search past the loaded rows stands (`reveal_unloaded_sha`), and
    /// what the search bar says about it in place of the match count. Cleared on every
    /// keystroke in the search box, which also keeps or abandons the reveal's own load
    /// in flight (`keep_or_abandon_reveal_walk`), and taken by every history result
    /// that lands.
    /// A result ends a pending search (`finish_reveal`). A `Missed` answer is put back
    /// while it is still true: across an extension or a failed load, which change no
    /// history, and across a rebuild when it is `Capped`. A rebuild re-asks an
    /// `Absent` one, since new commits may hold it, and any miss gives way to a loaded
    /// match, which a rebuild jumps to.
    sha_reveal: Option<ShaReveal>,
    /// The hash prefix the reveal's own load in flight is for: set by the dispatch
    /// `reveal_unloaded_sha` makes, and cleared by any other dispatch, by the landing
    /// of the current result and by abandoning it. So `Some` means the load in flight
    /// is the reveal's, whatever `sha_reveal` says — a keystroke that still wants it
    /// leaves the reveal `Queued` behind it (`keep_or_abandon_reveal_walk`), and a
    /// later keystroke that does not must still find it to abandon.
    reveal_walk: Option<String>,
    /// The last hash prefix a search found in no commit of the whole history. A query
    /// extending it is absent too, so it is answered without walking again; typing
    /// the rest of a missing hash would otherwise walk the history once a keystroke.
    /// Forgotten whenever the list is replaced, since a new history may hold it.
    /// Never set for a capped miss, which says nothing about commits past the cap.
    absent_prefix: Option<String>,
    copied_toast: Option<std::time::Instant>,
    all_loaded: bool,
    needs_reload: Arc<AtomicBool>,
    reload_armed_at: Option<std::time::Instant>, // debounce timer for watcher reloads
    /// Debounce timer for a diff load deferred behind a burst of input (see
    /// `DIFF_LOAD_DEBOUNCE`): armed by `jump_to_current_match_deferred` and by the
    /// toolbar's context wheel, fired by `handle_deferred_diff_load`, cancelled by
    /// any direct `load_selected_diff`.
    deferred_diff_load_at: Option<std::time::Instant>,
    _watcher: Option<RecommendedWatcher>,
    branch_highlight: HashSet<usize>, // indices of commits on the same branch as selected
    commit_panel_height: f32,         // persisted commit-list panel height (see App::save)
    file_list_width: f32,             // persisted file-list sidebar width (see App::save)
    // The diff-shaping settings, grouped into their one type. This IS what keys the diff
    // cache (see diff_cache_key), so a new data-affecting setting added to DiffSettings is
    // automatically part of the cache key AND the config-reload comparison — no separate
    // bucket to keep in sync. context/ignore_ws/ignore_blank_lines/detect_*/hide_deleted are toolbar-owned +
    // persisted (ToolbarDiffSettings); show_stats/textconv come from config.
    diff_settings: DiffSettings,
    word_diff: bool,           // highlight changed words within +/- lines (persisted)
    file_list: FileListLayout, // file-list sidebar layout (config [diff].file_list)
    /// Draw each patch row's old/new line numbers. Toolbar-owned and persisted
    /// (`App::save`), like every other control there. Render-only — see
    /// `LineNoGutter`: it is not a `DiffSettings` field, so flipping it rebuilds
    /// nothing and invalidates neither cache.
    line_numbers: bool,
    diff_toolbar_rect: Option<egui::Rect>, // last shown hover-toolbar bounds (flicker guard)
    /// Unspent trackpad scrolling over the toolbar's context-width group, in steps —
    /// see `wheel_steps`. Dropped when the toolbar stops being shown.
    diff_context_scroll: f32,
    /// Unspent trackpad zooming, in steps — the ctrl/cmd-scroll half of the same
    /// wheel input, read window-wide rather than over one widget.
    zoom_scroll: f32,
    fonts: Fonts, // resolved, clamped font settings; call .font_id(role) for a FontId
    // Deferred FontDefinitions from the off-thread build: Some until applied. Set when a
    // cold fontdb scan outlives window-init, so the window paints in default fonts and
    // swaps to the configured ones once the scan lands (polled in ui()). None once applied.
    pending_fonts: Option<mpsc::Receiver<(egui::FontDefinitions, Vec<String>)>>,
    /// The startup history walk, when it hadn't finished by the time the window was
    /// created. `Some` ⇒ the commit list on screen is empty or provisional.
    pending_history: Option<mpsc::Receiver<HistoryWalk>>,
    /// The approximate walk racing it. Read only once `PROVISIONAL_HISTORY_DELAY`
    /// has passed with no real result, so a fast repo never shows it.
    pending_provisional: Option<mpsc::Receiver<Vec<CommitInfo>>>,
    /// When the window was created — the clock `PROVISIONAL_HISTORY_DELAY` runs on.
    history_wait_since: std::time::Instant,
    /// Is the list on screen the approximate one? While true it must NOT be
    /// extended on scroll: `provisional_commits` can order rows past ~250 wrongly,
    /// and `load_commits_tail`'s resume assumes the prefix came from the real walk.
    history_is_provisional: bool,
    /// The row `install_startup_history` picked on the reader's behalf, as opposed
    /// to one they chose. What separates "the selection did not move" from "the
    /// reader settled on the tip commit" when the real list replaces a provisional
    /// one — see there.
    startup_auto_selected: Option<git2::Oid>,
    /// The ordered oids the last full walk produced, when the scope has one (see
    /// `load_commits_inner`). Pages after the first are hydrated from this instead
    /// of re-walking, which is the difference between ~2ms and a fresh 1.6s
    /// ordering pass per page.
    history_oids: Option<Vec<git2::Oid>>,
    /// Workers that own a repo handle each and serve the loads the user waits on.
    /// `None` only if not one could be spawned; every caller then falls back to
    /// loading synchronously, exactly as it did on a spawn failure before.
    foreground: Option<mpsc::Sender<ForegroundJob>>,
    config_path: Option<std::path::PathBuf>, // ~/.config/gitkay/config.toml (for live reload)
    needs_config_reload: Arc<AtomicBool>,    // set by the config-file watcher
    _config_watcher: Option<RecommendedWatcher>, // watches the config's parent dir so atomic-rename saves are caught
    config_error_toast: Option<std::time::Instant>, // transient parse-error notice
    highlighter: Option<Arc<Highlighter>>,       // built lazily on the first diff (when syntax on)
    /// Everything that decides a diff's spans, held whole so the config reload
    /// compares and assigns it in one move. See `SpanSettings`.
    span_settings: SpanSettings,
    /// `span_settings.languages`, reduced for `DiffCacheKey`. Cached rather than
    /// hashed per key build: `diff_cache_key` runs ~54 times per prefetch dispatch and
    /// the map would be a `BTreeMap` walk every time. Derived wherever the map is
    /// assigned, and only there: `new` (from the value it is about to store) and
    /// `set_span_settings`, which is the sole later writer.
    languages_fingerprint: u64,
    diff_palette: highlight::DiffPalette, // theme-derived diff colours (both modes)
    diff_needs_highlight: bool,           // diff_lines changed; ensure_diff_highlighted re-runs
    diff_generation: Epoch, // bumped each highlight pass; lets stale workers bail + results drop
    highlight_tx: mpsc::Sender<HighlightMsg>, // worker → UI: span batches, then the pass's end
    highlight_rx: mpsc::Receiver<HighlightMsg>,
    highlight_priority: Option<Arc<VisibleRange>>, // visible file range (lo, hi) the worker prioritises
    diff_max_chars: usize, // widest diff line (chars); sizes the virtualized h-scroll for off-screen lines
    /// Did the displayed diff fall back to a raw body because a textconv driver
    /// failed? Carried across the display so `stash_current_diff` can hand it back to
    /// `cache_diff`, which is the one caller that reassembles a `DiffData` from parts.
    diff_textconv_failed: bool,
    /// Cached per-row galleys for the (un-virtualized) file-list sidebar.
    sidebar_cache: SidebarCache,
    /// Sorted `(patch start line, file index)` for the current diff — the
    /// binary-search structure behind the per-frame `file_index_at_line*` lookups.
    file_line_starts: Vec<(usize, usize)>,
    /// Per `diff_files` index: is that file test code (`testcode::is_test_path`)?
    /// Drawn as the `TEST_STRIPE` bar on its sidebar row and down its patch in the
    /// pane. Built with the layout, because the re-lay moves the indices it is keyed on.
    file_is_test: Vec<bool>,
    /// Lazily-created arboard connection for the primary selection, kept for the
    /// session instead of reconnecting to the display server on every SHA click.
    clipboard: Option<arboard::Clipboard>,
    diff_cache: DiffCache<DiffCacheKey, DiffData>, // diffs the user navigated away from
    /// The persistent diff store, once the `gitkay-cache-prune` thread has
    /// fingerprinted the repo, and the repo's `diff.<driver>.textconv` drivers —
    /// see `DiffDeps`. The drivers are handed to each worker by `Arc` rather than
    /// published through a global, so `get_diff_data` depends on nothing a caller
    /// cannot see, and so the test suite can give each case its own drivers over
    /// its own temp repo. Cheap to build: the driver map resolves lazily on the
    /// first worker to need it, which keeps a config parse off this path.
    diff_deps: DiffDeps,
    /// The fingerprint of the repo's textconv drivers, as of the last CHANGE one of
    /// the workers reported (`Textconv::drivers_changed`), `0` until then. Read through
    /// `drivers_fingerprint`; see `DiffCacheKey::drivers`.
    ///
    /// **One cell, shared with `DiffStore`** — not a copy each. It is held here rather
    /// than inside the store because the store does not exist for the first frames of a
    /// session (it is opened on the `gitkay-cache-prune` thread and published through a
    /// `OnceLock`) while a driver edit can be noticed at any time; handing the cell to
    /// `DiffStore::open` means a fingerprint written before the store opens is already
    /// in force when it does. See the field's doc in `diff_store.rs` for the entries
    /// that came back out of `~/.cache/gitkay/diffs` under `0` when this was two copies
    /// reconciled per frame. A second field mirroring it here would be the same bug one
    /// scope in: the invariant would again be an adjacency rule rather than the type.
    diff_drivers: Arc<std::sync::atomic::AtomicU64>,
    /// The speculative bounds, resolved once so the prefetch pool and the
    /// diff-load worker cannot disagree about what is too big to keep.
    prefetch_budget: PrefetchBudget,
    current_diff_key: Option<DiffCacheKey>, // key the live diff_lines was built under (None ⇒ empty pane; virtual rows get a content-keyed one)
    /// The content on screen is no longer a valid answer for `current_diff_key`.
    ///
    /// `current_diff_key` answers "which diff is on screen"; this answers "is what is
    /// on screen still right for it", and the two are genuinely different questions
    /// whenever a build OUTCOME the key does not record has been invalidated. There is
    /// one such outcome: a diff that fell back to raw content because a driver overran
    /// `TEXTCONV_TIMEOUT`, after `handle_git_reload` re-arms the latch.
    ///
    /// Expressing that by clearing `current_diff_key` — which does make both early
    /// returns miss — lies to five other readers of that field, and two of them bite
    /// immediately: `awaiting_first_diff` is `current_diff_key.is_none() && a load is in
    /// flight`, documented as only ever true at startup, so both speculative pools stand
    /// down for the whole rebuild — on the one frame that just invalidated the stats map
    /// and told the pool to retry `unconverted`; and `ScrollPlan::of(None, oid)` answers
    /// `Restore` rather than `Anchor`, while `stash_current_diff` takes the now-`None`
    /// key and so never saved the live position, throwing the reader to a stale
    /// remembered row on every `.git` write. Putting `textconv_failed` in
    /// `DiffCacheKey` is the other route and is worse: a failed diff is never cached or
    /// stored, so it would be key material nothing ever looks up, and it would break
    /// `key_is_current` for worker results that cannot know the flag.
    ///
    /// Cleared by `set_diff_content`, which is where content and key are set together.
    diff_content_stale: bool,
    prewarm_rx: Option<mpsc::Receiver<Arc<Highlighter>>>, // startup-prewarmed highlighter, until installed
    /// The long-lived `gitkay-highlight` thread (see `HighlightService`); `None` when it
    /// could not be spawned or has gone, and a pass then gets a thread of its own.
    highlight_service: Option<HighlightService>,
    prefetch_tx: mpsc::Sender<WarmResult>,
    prefetch_rx: mpsc::Receiver<WarmResult>,
    /// The persistent worker pool, started on first dispatch. A dispatch replaces its
    /// queue rather than spawning threads, so concurrency is bounded by construction.
    prefetch_pool: Option<PoolHandle>,
    prefetched_gen: u64, // diff_generation we last dispatched prefetch for
    /// The visible row range the last prefetch dispatch was aimed at. Re-aiming when
    /// the view scrolls half a window past it is what makes the band follow a scroll
    /// rather than only a selection change; see `view_moved_enough`.
    prefetched_view: std::ops::Range<usize>,
    /// Diff keys some worker (prefetch or diff-load) is computing right now — the
    /// shared claim set that stops overlapping dispatches from recomputing the
    /// same diff concurrently. See `InflightKeys`.
    inflight_diffs: InflightKeys,
    /// Has colouring settled — i.e. is no highlight pass running for the displayed diff?
    ///
    /// What `band_warmable` waits on, and REPORTED by the worker
    /// (`HighlightMsg::Settled`) rather than derived. It used to be
    /// `diff_fully_highlighted`, an O(lines) scan for an uncoloured row, memoized per
    /// generation because both prefetch triggers ask every frame — ~8M line checks a
    /// second on a 133k-line diff without the memo. Two things retired all of that: a
    /// pass now stops at `HIGHLIGHT_LINE_BUDGET` and leaves rows uncoloured ON PURPOSE,
    /// which the scan would read as "still colouring" forever; and the worker knows the
    /// answer for nothing, where the UI has to look for it.
    ///
    /// True with no diff and no pass, which is the state `band_warmable`'s
    /// `have_highlighter` gate covers at startup.
    highlight_settled: bool,
    commit_view_range: std::ops::Range<usize>, // visible commit-list rows (set each frame)
    /// Per-commit change counts for the commit-list column. `Some(None)` means
    /// "computed and failed" — distinct from a missing key ("not asked yet"),
    /// which is what stops a broken object being re-queued every frame.
    /// A side map rather than a `CommitInfo` field: a history rebuild replaces
    /// every `CommitInfo`, and these survive it, correctly — a real commit's
    /// diff cannot change. The pathspec `commit_stats` diffs against
    /// (`paths` — under `--follow`, `CommitInfo::follow_path`, recomputed on
    /// every rebuild) is an input to the cached value but is part of neither
    /// this map's key nor `stats_relevant`; a future scope-mutating feature
    /// must classify that deliberately rather than inherit this guarantee.
    commit_stats: HashMap<git2::Oid, Option<CommitStats>>,
    /// The content hash each virtual row's diff was last computed with — two
    /// entries at most. It is the only signal a worktree-only edit gives the app
    /// (nothing under `.git` changes, so the watcher stays quiet), and
    /// `sync_virtual_stats` turns a change in it into an eviction from
    /// `commit_stats`.
    virtual_diff_content: HashMap<git2::Oid, u64>,
    /// The target list the pool was last handed, so a per-frame dispatch can compare
    /// before it rebuilds. Cleared by an invalidation, or the comparison would find an
    /// unchanged list and never re-queue.
    stats_submitted: Vec<git2::Oid>,
    /// Bumped by `invalidate_commit_stats`. Its ONLY job is stopping a row that
    /// outlived an invalidation from writing stale numbers into the freshly
    /// cleared map. Don't remove it on the grounds that the queue is replaced:
    /// a row already handed to a worker is not in any queue to clear.
    stats_epoch: Epoch,
    stats_tx: mpsc::Sender<StatsResult>,
    stats_rx: mpsc::Receiver<StatsResult>,
    /// `[commit_list]` — which counts to show, and whether to compute at all.
    commit_list_cfg: config::CommitListSection,
    // A cache miss (or virtual entry) computes get_diff_data on a worker so a large
    // diff / rename+copy detection can't freeze the window; the pane shows a
    // placeholder until the result lands (see load_selected_diff / dispatch_diff_load).
    diff_load_tx: mpsc::Sender<DiffLoadResult>, // worker → UI: the selected commit's finished diff
    diff_load_rx: mpsc::Receiver<DiffLoadResult>,
    diff_load_epoch: Epoch, // bumped per selection; supersedes older diff-load workers + results
    /// The foreground diff loads running right now, each with the progress handle
    /// its worker reports into — so a re-dispatch for a tracked key (bouncing back to
    /// a commit whose load never finished) skips spawning a duplicate and adopts both
    /// the worker and what it has to say, rather than restarting the build and
    /// resetting the display (see `dispatch_diff_load` / the drain's `awaiting` rule).
    /// Sound because every diff-load worker exit path reports a `DiffLoadResult`
    /// (normal, failed, superseded bail, panic), so the drain always clears the entry.
    /// Real commits only; a virtual row's key moves under it.
    inflight_loads: HashMap<DiffCacheKey, Arc<DiffProgress>>,
    /// The key whose prefetch warm the reader's click adopted instead of building it
    /// again (`dispatch_diff_load`). Watched by `drain_worker_results`: if the warm's
    /// claim goes without its result being installed, the foreground load is
    /// dispatched after all. Cleared by `load_selected_diff` when the reader left it
    /// (and `unadopt_warm`ed there) — a key moved in span fields alone has not left it,
    /// and `dispatch_diff_load` re-adopts it under this key — and by every end of the
    /// wait, which all go through `end_wait` (an install, a failed load, no selection,
    /// the diff already on screen). It keeps the key the warm was CLAIMED under, which a
    /// span-settings reload may since have moved the current key away from.
    adopted_warm: Option<DiffCacheKey>,
    /// Background history loads (lazy-load extension + watcher rebuild). Results
    /// return over this channel; `history_epoch` supersedes stale ones; the
    /// in-flight flag stops the scroll trigger from re-dispatching every frame.
    history_load_tx: mpsc::Sender<HistoryResult>,
    history_load_rx: mpsc::Receiver<HistoryResult>,
    history_epoch: Epoch,
    history_inflight: bool,
    // A diff-load worker is in flight iff this is `Some` — the single source of truth
    // (no separate bool to keep in sync). Carries when the current load began, so the
    // "Loading diff…" placeholder can be delayed past DIFF_PLACEHOLDER_DELAY, and what
    // that build is reporting, so the placeholder can say more than "…". Cleared to
    // None when a load applies, fails, or is cancelled — one field, so the clock and
    // the report cannot outlive each other.
    diff_load: Option<DiffLoadState>,
    egui_ctx: egui::Context, // stored Context handle so workers can request a repaint
    /// Applies run off the frame loop (a large file's diff regeneration is not
    /// frame-budget work) and one at a time — the menus disable while in flight.
    apply_tx: mpsc::Sender<ApplyResult>,
    apply_rx: mpsc::Receiver<ApplyResult>,
    apply_in_flight: bool,
    /// The transient status message: text, whether it is an error, and when it
    /// was posted (successes fade, errors persist).
    apply_status: Option<(String, bool, std::time::Instant)>,
}

/// The file paths a config-file event must match, and the directories to watch for
/// them. Always the config path + its parent dir; when `canonical` (the symlink-
/// resolved path) is given and differs, also the target + its parent — editing the
/// real file (e.g. in a dotfiles dir, a *different* directory than the link) modifies
/// an inode the link's own parent dir never sees, so its dir must be watched too.
/// Pure (no filesystem access) so the path logic is unit-testable. Dirs are deduped.
fn config_watch_targets(
    path: &std::path::Path,
    canonical: Option<std::path::PathBuf>,
) -> (Vec<std::path::PathBuf>, Vec<std::path::PathBuf>) {
    let mut files = vec![path.to_path_buf()];
    if let Some(c) = canonical
        && c != path
    {
        files.push(c);
    }
    let mut dirs: Vec<std::path::PathBuf> = Vec::new();
    for parent in files.iter().filter_map(|f| f.parent()) {
        if !dirs.iter().any(|d| d == parent) {
            dirs.push(parent.to_path_buf());
        }
    }
    (files, dirs)
}

/// Everything the `.git` watcher needs to know about where git actually keeps
/// the reload-relevant state.
struct GitWatchTargets {
    /// The dir refs (and the shared HEAD/packed-refs) live in — the MAIN repo's
    /// `.git` for a worktree, `git_dir` itself otherwise.
    refs_dir: std::path::PathBuf,
    /// `refs_dir/refs`, watched recursively; any event under it counts.
    refs_root: std::path::PathBuf,
    /// The reload-relevant files events are filtered to.
    interesting: [std::path::PathBuf; 4],
}

/// Resolve the `.git` watch targets from `git_dir` and the `commondir` file's
/// contents (`None` ⇒ not a worktree, everything lives in `git_dir`; a relative
/// commondir resolves against `git_dir`, as git writes for worktrees). Pure —
/// the trickiest filesystem-layout logic in the watcher, unit-tested like its
/// config-file analogue `config_watch_targets`.
fn git_watch_targets(git_dir: &std::path::Path, commondir: Option<&str>) -> GitWatchTargets {
    let refs_dir = commondir.map_or_else(
        || git_dir.to_path_buf(),
        |content| {
            let p = content.trim();
            if std::path::Path::new(p).is_absolute() {
                std::path::PathBuf::from(p)
            } else {
                git_dir.join(p)
            }
        },
    );
    GitWatchTargets {
        refs_root: refs_dir.join("refs"),
        interesting: [
            git_dir.join("HEAD"),
            git_dir.join("index"),
            refs_dir.join("HEAD"),
            refs_dir.join("packed-refs"),
        ],
        refs_dir,
    }
}

/// Build a notify watcher whose callback sets `flag` and requests a repaint for
/// events matching `keep`. Returns None (logged) if the watcher can't be created;
/// per-event OS watch errors are silently dropped.
fn make_watcher(
    ctx: &egui::Context,
    flag: Arc<AtomicBool>,
    keep: impl Fn(&notify::Event) -> bool + Send + 'static,
) -> Option<RecommendedWatcher> {
    let ctx = ctx.clone();
    notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if let Ok(event) = res
            && keep(&event)
        {
            flag.store(true, Ordering::Relaxed);
            ctx.request_repaint();
        }
    })
    .map_err(|e| log::warn!("watcher: {e}"))
    .ok()
}

/// Start the config-file live-reload watcher: watch the parent dir(s) from
/// `config_watch_targets` (non-recursive) so edits via atomic rename (temp file +
/// rename, as many editors do) are still seen, then filter events to the file.
/// An atomic rename shows up as a Create (not Modify) event, which is why both
/// kinds are matched. If the config path is a symlink, the resolved target's dir
/// is watched too, so editing the real file (e.g. in a dotfiles repo) fires.
/// Returns `None` when the watcher can't start or no target dir could be watched.
fn make_config_watcher(
    ctx: &egui::Context,
    flag: Arc<AtomicBool>,
    cfg_file: &std::path::Path,
) -> Option<RecommendedWatcher> {
    let canonical = std::fs::canonicalize(cfg_file).ok();
    let (files, dirs) = config_watch_targets(cfg_file, canonical);
    let mut w = make_watcher(ctx, flag, move |event| {
        matches!(
            event.kind,
            notify::EventKind::Create(_) | notify::EventKind::Modify(_)
        ) && event.paths.iter().any(|p| files.contains(p))
    })?;
    // Watch every target dir; succeed if at least one took. (A symlinked
    // config has two; a regular file has one.)
    let mut watched_any = false;
    for dir in &dirs {
        match w.watch(dir, RecursiveMode::NonRecursive) {
            Ok(()) => watched_any = true,
            Err(e) => {
                log::warn!("config watcher: cannot watch {}: {e}", dir.display());
            }
        }
    }
    watched_any.then_some(w)
}

/// Start the `.git` watcher (refs, HEAD, index). Watch the *directories*, not the
/// files: git replaces HEAD/index/packed-refs via lock-file + rename, and an
/// inotify watch on the file itself dies with the old inode (`IN_IGNORED`) after the
/// first such update — the second `git add` or `git checkout` of a session would
/// go unseen. Same technique as `make_config_watcher`; events are filtered to the
/// reload-relevant paths. Also returns whether coverage is degraded (a target
/// failed to watch — surfaced as a startup issue).
fn make_git_watcher(
    ctx: &egui::Context,
    flag: Arc<AtomicBool>,
    git_dir: &std::path::Path,
) -> (Option<RecommendedWatcher>, bool) {
    // A worktree's commondir file names the main repo's .git dir (where
    // refs and the shared HEAD/packed-refs live); a failed read means
    // this isn't a worktree and everything lives in git_dir itself.
    let commondir = std::fs::read_to_string(git_dir.join("commondir")).ok();
    let GitWatchTargets {
        refs_dir,
        refs_root,
        interesting,
    } = git_watch_targets(git_dir, commondir.as_deref());
    let mut watcher = make_watcher(ctx, flag, {
        let refs_root = refs_root.clone();
        move |event| {
            matches!(
                event.kind,
                notify::EventKind::Create(_)
                    | notify::EventKind::Modify(_)
                    | notify::EventKind::Remove(_)
            ) && event
                .paths
                .iter()
                .any(|p| p.starts_with(&refs_root) || interesting.contains(p))
        }
    });
    let mut degraded = false;
    if let Some(ref mut w) = watcher {
        let mut failed: Vec<String> = Vec::new();
        // The non-recursive dir watch covers HEAD + index (+ packed-refs
        // when this is not a worktree) surviving their atomic renames.
        if let Err(e) = w.watch(git_dir, RecursiveMode::NonRecursive) {
            failed.push(format!("{} ({e})", git_dir.display()));
        }
        if let Err(e) = w.watch(&refs_root, RecursiveMode::Recursive) {
            failed.push(format!("refs ({e})"));
        }
        if refs_dir != git_dir
            && let Err(e) = w.watch(&refs_dir, RecursiveMode::NonRecursive)
        {
            failed.push(format!("commondir {} ({e})", refs_dir.display()));
        }

        if !failed.is_empty() {
            log::warn!(
                "live-reload degraded (could not watch .git: {})",
                failed.join(", ")
            );
            degraded = true;
        }
    }
    (watcher, degraded)
}

/// A scope notice's colour. Only a FAILURE gets the warning colour: a path filter
/// that matches nothing is gitkay doing exactly what it was told, and painting that
/// yellow teaches the reader to read the colour as decoration.
const fn notice_color(notice: &ScopeNotice) -> egui::Color32 {
    if notice.failed { YELLOW } else { TEXT }
}

/// The bar form's band, matching `notice_color`. A bar with no fill reads as a commit
/// row that failed to draw; the empty-state form has no band at all, having a whole
/// panel of space to be distinct in.
fn notice_tint(notice: &ScopeNotice) -> egui::Color32 {
    if notice.failed {
        tinted(YELLOW, 40)
    } else {
        SURFACE0
    }
}

/// How often the "Loading diff…" placeholder re-paints while a build runs. Nothing
/// else asks for a frame during one, so this is the counter's entire clock — slow
/// enough to cost nothing on an idle window, fast enough that a tenth-of-a-second
/// figure does not visibly stutter.
const LOADING_TICK: std::time::Duration = std::time::Duration::from_millis(200);

/// How long a load must run before the placeholder starts naming seconds. Below this
/// the number would appear and vanish inside one glance, and "0.1s" answers a
/// question nobody was asking yet.
const LOADING_ELAPSED_FLOOR: std::time::Duration = std::time::Duration::from_secs(1);

/// How much of the file being generated the placeholder shows. Tail, not head: the
/// distinguishing part of a path is its end.
const LOADING_PATH_CHARS: usize = 44;

/// `s`, or its last `max` characters behind an ellipsis.
///
/// Chars, not bytes — a path is arbitrary bytes rendered lossily, and slicing one
/// mid-codepoint panics. Pure, and not `left_elide`: that one measures against a font
/// to fill a pixel width, where this is a budget inside a line of prose.
fn tail_elide(s: &str, max: usize) -> String {
    let count = s.chars().count();
    if count <= max {
        return s.to_string();
    }
    let skip = count - max.saturating_sub(1);
    std::iter::once('…').chain(s.chars().skip(skip)).collect()
}

/// The "Loading diff…" line: what the build is doing, and how long it has been at it.
///
/// The elapsed time alone would say only "still working"; the phase and the file
/// counter say WHERE the time is going, which is the difference between a wait and a
/// hang. Both halves are needed because they cover opposite shapes: a commit touching
/// thousands of files advances the counter and never dwells, while a three-line patch
/// inside a 265MB blob sits on `1/1` for eleven seconds — there the file NAME is the
/// answer, and the clock is what says it is still moving.
///
/// An `adopted` load is a prefetch warm the click waited for instead of building the
/// diff again. Nothing writes into its progress handle, so its report is ignored —
/// it would say "comparing trees" for as long as the wait lasted — and the line says
/// where the build is happening instead.
///
/// Pure, so the phrasing is testable without a build, a worker or a frame.
fn loading_diff_text(
    elapsed: std::time::Duration,
    report: Option<&DiffProgressReport>,
    adopted: bool,
) -> String {
    // Infallible into a String; the results are discarded for that reason.
    use std::fmt::Write as _;
    let mut s = String::from("Loading diff…");
    match report {
        _ if adopted => s.push_str(" — already being built in the background"),
        // Only before the first report — the handle is created with the dispatch, so
        // in practice this is the frame before the worker starts.
        None => {}
        Some(r) => {
            s.push(' ');
            match r.phase {
                DiffPhase::Preparing => s.push_str("comparing trees"),
                // A zero total is a diff with no deltas, which cannot be slow — but it
                // would read as "0/0 files", so say what is happening instead.
                DiffPhase::Patching if r.files_total == 0 => s.push_str("generating the patch"),
                DiffPhase::Patching => {
                    let _ = write!(s, "{}/{} files", r.files_done, r.files_total);
                    if !r.file.is_empty() {
                        s.push_str(" · ");
                        s.push_str(&tail_elide(&r.file, LOADING_PATH_CHARS));
                    }
                }
            }
        }
    }
    if elapsed >= LOADING_ELAPSED_FLOOR {
        let _ = write!(s, " ({:.1}s)", elapsed.as_secs_f32());
    }
    s
}

/// Whether an adopted warm ended without delivering: its claim had gone by the time
/// this frame looked (read BEFORE the drain, so a result sent before the claim's
/// release has been drained), and the reader is still waiting on it
/// (`waits_on_adopted`).
///
/// The ordering is the whole argument. Every warm path sends its `WarmResult` before
/// its claim is released (the prefetch tests pin it, per path), and the UI reads
/// "claim gone" before it drains `prefetch_rx`, deciding only after (`drain_warms`).
/// So a claim seen gone means the result — if there was one — has been drained, and
/// either installed, which ends the wait, or found unusable. Reading the claim AFTER
/// the drain instead would race: a warm sending and releasing between the drain and
/// the read would look undelivered, and its key would be built a second time.
const fn adopted_warm_undelivered(claim_gone_before_drain: bool, still_waiting: bool) -> bool {
    claim_gone_before_drain && still_waiting
}

/// Whether the reader is still waiting on the warm adopted for `oid`: the armed load is
/// an adopted one for that row, and that row is still selected.
///
/// Read off the load state, never off the key. A span-settings reload (theme, syntax
/// on/off, `[diff.languages]`) moves the current key without dispatching anything, so
/// the adopted wait carries on under a key `awaiting` no longer matches — and the
/// fallback, asking `awaiting`, would leave the placeholder up for good.
fn waits_on_adopted(
    load: Option<&DiffLoadState>,
    selected: Option<git2::Oid>,
    oid: git2::Oid,
) -> bool {
    load.is_some_and(|l| l.adopted && l.oid == oid) && selected == Some(oid)
}

/// Whether `arrived` differs from `current` in the span fields alone — theme, syntax
/// on/off, the grammar map — which decide a diff's colours and nothing about its rows.
/// Such a result is still the diff its key's row shows today, once re-keyed.
///
/// Built by overwriting exactly those fields, so a key field added later counts as
/// diff-shaping until someone shows otherwise — the safe direction.
fn spans_alone_moved(arrived: &DiffCacheKey, current: &DiffCacheKey) -> bool {
    DiffCacheKey {
        theme: current.theme,
        enabled: current.enabled,
        languages: current.languages,
        ..arrived.clone()
    } == *current
}

/// Whether an arriving result for `key` is the diff the reader is waiting on: a load is
/// armed, its row is selected, and `key` differs from the `current` key at most in span
/// fields. A span-settings reload (theme, syntax on/off, grammar map) moves the current
/// key under a waiting load without dispatching anything, so exact equality left it
/// neither installed nor cached — the installers `respan` the key and blank the spans
/// instead (`GitkApp::rekey_for_install`).
///
/// Deliberately blind to WHICH row the armed load is for: during the search debounce row
/// X's load is armed when a stale result for the newly selected row Y lands, and
/// installing Y is right — `install` supersedes X's worker, so X's result is cached
/// instead of flashing in over Y. Requiring the load's own row cached Y and let X install.
fn awaits(
    load_armed: bool,
    selected: Option<git2::Oid>,
    key: &DiffCacheKey,
    current: &DiffCacheKey,
) -> bool {
    load_armed && selected == Some(key.oid) && spans_alone_moved(key, current)
}

/// `built` — the key a diff was built (or last re-keyed) under — with its SPAN fields
/// (theme, syntax on/off, grammar map) taken from `fresh`, the key the current state
/// would give. Everything the content was built under (settings, drivers, its content
/// hash) stays `built`'s: re-keying the displayed diff from `diff_cache_key` wholesale
/// gave old-settings rows the settings a still-pending toolbar rebuild was for, and
/// that rebuild then looked "already shown" and was dropped. Exhaustive on purpose — a
/// field added to `DiffCacheKey` fails to compile here until it is classified.
const fn respan(built: &DiffCacheKey, fresh: &DiffCacheKey) -> DiffCacheKey {
    let &DiffCacheKey {
        oid,
        settings,
        content,
        drivers,
        theme: _,
        enabled: _,
        languages: _,
    } = built;
    DiffCacheKey {
        oid,
        settings,
        content,
        drivers,
        ..*fresh
    }
}

/// Whether a result built under `from` carries spans that are wrong under `to`: the
/// theme, syntax on/off, or the grammar map moved between them. Shared by both
/// re-keying installs (`GitkApp::rekey_for_install`).
fn spans_outlived(from: &DiffCacheKey, to: &DiffCacheKey) -> bool {
    from.theme != to.theme || from.enabled != to.enabled || from.languages != to.languages
}

/// The foreground drain's line for a result that computed but never reached the
/// screen — repeats of it are the duplicate-work signal.
fn log_superseded_result(key: &DiffCacheKey, data: &DiffData) {
    log::debug!(
        "diff-load: superseded result for {} ({} lines)",
        key.oid,
        data.lines.len()
    );
}

/// One wording for a failed build kept out of the LRU, whether `cache_diff` refuses it
/// or `arrival` drops it before it gets there.
fn log_failed_build_not_cached(oid: git2::Oid) {
    log::debug!("diff cache: not keeping {oid} — the build failed");
}

/// Where a finished diff came from — the one difference between the two drains that
/// the arrival decision needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArrivalSource {
    /// A diff-load worker's result; `current_epoch` = its epoch is the latest dispatch.
    Foreground { current_epoch: bool },
    /// A prefetch warm; `cacheable` = false for an adopted oversized/unconverted row
    /// (`WarmResult::cacheable`).
    Warm { cacheable: bool },
}

/// What a drain knows about one finished diff, gathered before `arrival` decides it.
/// A struct rather than loose `bool`s, which would be easy to transpose at the two
/// call sites and trip `clippy::fn_params_excessive_bools` besides.
#[derive(Clone, Copy, Debug)]
struct ArrivalFacts {
    source: ArrivalSource,
    /// Rows arrived (a warm always has them; a foreground `None` is a bail or failure).
    has_data: bool,
    /// `DiffData::build_failed` on the rows that arrived.
    build_failed: bool,
    /// `GitkApp::awaiting(&key)` — the reader is waiting on exactly this row (modulo
    /// span fields). The foreground drain asks it only for a stale epoch, as every row
    /// that reads it is already decided for a current one.
    awaited: bool,
    /// `GitkApp::key_is_current(&key)` — EXACT, span fields included (caching a
    /// span-stale result would keep blanked spans the band then never re-colours).
    key_current: bool,
    real_commit: bool,
    /// The diff on screen is this key (`current_diff_key == Some(key)`).
    shown: bool,
    /// The LRU already holds this key (don't clobber a possibly coloured entry).
    /// Consulted for foreground results only.
    cached: bool,
}

/// What a drain does with a finished diff.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Arrival {
    /// The reader's diff: `GitkApp::install` it.
    Install,
    /// A useful neighbour: `cache_diff`.
    Cache,
    /// The reader's diff, and there is none to show: stop the spinner, stash what is on
    /// screen and blank the pane, so re-selecting the row retries.
    ClearPane,
    /// An adopted foreground worker bailed before computing: dispatch a fresh load.
    Redispatch,
    /// Nothing to do but log why.
    Drop(DropReason),
}

/// Why `arrival` dropped a finished diff. Decided by the table and nowhere else, so a
/// drain logs from the reason rather than re-deriving it from the facts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DropReason {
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

/// Every finished diff — a foreground `DiffLoadResult` or a prefetch `WarmResult` — is
/// decided here, by one table; the drains only gather the facts and act on the answer.
/// First match wins:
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
///   installed only when awaited: the reader bounced back and the dispatch adopted the
///   still-running worker (`dispatch_diff_load`).
/// - 2 and 8: an error is not an answer. Installed, the empty diff became the shown
///   key, and `load_selected_diff`'s identical-key return then refused every retry.
///   Clearing leaves no key on screen, so re-selecting the row rebuilds it. Row 8
///   deliberately does not bump the epoch: a still-running foreground duplicate of the
///   same key stays current, so its good result can install — a free retry.
/// - 3: superseded work is still a valid cache entry — but only for a real commit (a
///   virtual row's content-keyed result may already be stale; the range row is left
///   out too), under a key that is current EXACTLY (a stale-keyed one could never be
///   hit), not the key on screen (the displayed diff is moved out of the LRU, so this
///   would be a second copy beside it), not over an existing entry (which may already
///   be coloured), and not a failed build (`cache_diff` refuses one anyway).
/// - 4a and 13: a failed build is the one thing keeping it out of the cache, which is
///   the reason worth logging; any other reason (4b, 10–12) outranks it.
/// - 5: keeping the previous diff would misattribute it to the selected row.
/// - 6: the adopted worker bailed pre-compute and nothing else will deliver this diff.
///   No loop: the fresh load is current-epoch, so its failure takes row 5.
/// - 9: the warm beat (or was adopted instead of) the foreground job. Installed even
///   when uncacheable — that is an adopted oversized/unconverted row, sent only so the
///   reader who adopted it gets it.
/// - 10: only an adopted warm is sent uncacheable; the reader left before delivery, so
///   it was never meant for the cache.
/// - 11: settings, theme or the grammar map moved while it built; the key can never be
///   hit. Covers the spans too — the grammar map is in the key.
/// - 12: `load_selected_diff` owns the key on screen.
/// - 14: unlike row 3, `cached` is not consulted — a warm overwrites an existing entry,
///   because a warm is never less coloured than a superseded foreground copy: the pool
///   colours it speculatively before delivery, where a foreground build colours at most
///   a pre-highlight window.
const fn arrival(f: ArrivalFacts) -> Arrival {
    match f.source {
        ArrivalSource::Foreground { current_epoch } => {
            if !f.has_data {
                if current_epoch {
                    Arrival::ClearPane
                } else if f.awaited {
                    Arrival::Redispatch
                } else {
                    Arrival::Drop(DropReason::Bailed)
                }
            } else if current_epoch || f.awaited {
                if f.build_failed {
                    Arrival::ClearPane
                } else {
                    Arrival::Install
                }
            } else if f.real_commit && f.key_current && !f.shown && !f.cached {
                if f.build_failed {
                    Arrival::Drop(DropReason::BuildFailed)
                } else {
                    Arrival::Cache
                }
            } else {
                Arrival::Drop(DropReason::Superseded)
            }
        }
        ArrivalSource::Warm { cacheable } => {
            if f.awaited {
                if f.build_failed {
                    Arrival::ClearPane
                } else {
                    Arrival::Install
                }
            } else if !cacheable {
                Arrival::Drop(DropReason::Uncacheable)
            } else if !f.key_current {
                Arrival::Drop(DropReason::StaleKey)
            } else if f.shown {
                Arrival::Drop(DropReason::Shown)
            } else if f.build_failed {
                Arrival::Drop(DropReason::BuildFailed)
            } else {
                Arrival::Cache
            }
        }
    }
}

/// `highlight_settled` after `GitkApp::install`: unsettled while
/// `ensure_diff_highlighted` has yet to look at the diff now on screen
/// (`needs_highlight`), and otherwise unchanged.
///
/// Not a plain `false`: an install that kept the on-screen copy of an identical key
/// (`install_preferring_cache`) swaps nothing and leaves `diff_needs_highlight` clear,
/// so `ensure_diff_highlighted` returns at its first line and never writes `true` back
/// — the band would stay shut until some later install. When it IS set, that call's
/// first statement is `highlight_settled = true`, so the band waits one frame at most.
const fn settled_after_install(settled: bool, needs_highlight: bool) -> bool {
    settled && !needs_highlight
}

/// One frame's prefetch drain, as `drain_warms` needs to see it. A trait so the frame
/// order can be driven by a scripted warm in the tests; `GitkApp` is the only real
/// implementation.
trait WarmDrain {
    type Warm;
    /// An adopted warm's claim is gone. `false` when nothing is adopted.
    fn adopted_claim_gone(&self) -> bool;
    /// The next result in the channel, if one has arrived.
    fn next_warm(&mut self) -> Option<Self::Warm>;
    /// Install, cache or drop one result.
    fn take_warm(&mut self, warm: Self::Warm);
    /// The reader is still waiting on the adopted warm. `false` when nothing is adopted.
    fn waiting_on_adopted(&self) -> bool;
}

/// Read the adopted claim, drain every arrived warm, then decide: `true` when the
/// adopted warm ended undelivered and the foreground load has to be dispatched.
///
/// The order is the correctness argument (`adopted_warm_undelivered`), which is why it
/// lives here once rather than spread across the drain.
fn drain_warms(d: &mut impl WarmDrain) -> bool {
    let claim_gone = d.adopted_claim_gone();
    while let Some(warm) = d.next_warm() {
        d.take_warm(warm);
    }
    adopted_warm_undelivered(claim_gone, d.waiting_on_adopted())
}

fn show_toast(
    ui: &mut egui::Ui,
    toast: &mut Option<std::time::Instant>,
    secs: f32,
    text: &str,
    color: egui::Color32,
    font: egui::FontId,
) {
    if let Some(t) = *toast {
        let remaining = secs - t.elapsed().as_secs_f32();
        if remaining > 0.0 {
            ui.label(egui::RichText::new(text).color(color).font(font));
            // egui only repaints on input — without a scheduled wake the toast
            // would stay on screen indefinitely once the app goes idle.
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_secs_f32(remaining));
        } else {
            *toast = None;
        }
    }
}

impl GitkApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        repo_path: String,
        scope: cli::Scope,
        history_rx: mpsc::Receiver<HistoryWalk>,
        provisional_rx: Option<mpsc::Receiver<Vec<CommitInfo>>>,
        font_rx: mpsc::Receiver<(egui::FontDefinitions, Vec<String>)>,
        startup_highlight: StartupHighlight,
    ) -> Result<Self, String> {
        let startup_t0 = std::time::Instant::now();
        // eframe has already restored egui's memory blob — before the window was
        // built, which is the whole reason it is saved (see `persist_egui_memory`).
        // Its `options` half is what was wanted; its `data` half is last session's
        // widget state, and a `ScrollArea` offset restored under a different diff
        // opens the pane part-way down a file nobody was reading. Dropped here
        // rather than declined at load, since the two halves arrive together.
        cc.egui_ctx.memory_mut(|m| m.data.clear());
        cc.egui_ctx
            .set_global_style(gitkay_style((*cc.egui_ctx.global_style()).clone()));

        // ── Fonts & sizes config ──
        // Optional ~/.config/gitkay/config.toml. With no file (or the freshly
        // written commented template) this reproduces today's look exactly.
        let t_cfg = std::time::Instant::now();
        let config_path = config::config_path();
        if let Some(ref p) = config_path
            && !p.exists()
        {
            config::write_default_template(p);
        }
        let mut startup_issue = false;
        let cfg = config_path
            .as_ref()
            .map(|p| match config::read_config(p) {
                Ok(c) => c,
                Err(e) => {
                    log::warn!("{e}; using defaults");
                    startup_issue = true;
                    config::Config::default()
                }
            })
            .unwrap_or_default();
        // Copied out here, next to the read: `cfg` is consumed piecemeal on the
        // way to the struct literal, and this is `Copy`.
        let commit_list_cfg = cfg.commit_list;
        let syntax_enabled = cfg.diff.syntax;
        // Theme + band validation happens here at startup regardless of syntax
        // mode — everything downstream (palette, prewarm, cache keys) carries the
        // already-valid values (see resolve_config_visuals).
        let (theme, diff_bg, visuals_warned) = resolve_config_visuals(&cfg);
        startup_issue |= visuals_warned;
        // The diff palette is always derived from the configured theme (cheap —
        // theme blob only, no grammars).
        let diff_palette = highlight::palette_for(theme, diff_bg);
        log::debug!("perf: startup: read + parse config {:?}", t_cfg.elapsed());

        // Fonts: never block the window on the font scan. The role map (sizes/families)
        // is cheap and comes straight from config; the heavy FontDefinitions (fontdb's
        // system scan — up to ~1.5s on a COLD font cache) is built off-thread. Warm
        // (cached) it's already waiting, so try_recv succeeds and set_fonts runs at
        // startup with no flash. Cold, it isn't ready: defer it (pending_fonts) so the
        // window paints in egui's default fonts now and swaps once the scan lands (ui()).
        // set_fonts must run on this (the creator/main) thread — it needs the Context.
        let fonts = Fonts::from_config(&cfg);
        let pending_fonts = match font_rx.try_recv() {
            Ok((font_defs, font_warnings)) => {
                startup_issue |= !font_warnings.is_empty();
                cc.egui_ctx.set_fonts(font_defs);
                log::debug!("perf: startup: fonts applied at startup (warm cache)");
                None
            }
            Err(mpsc::TryRecvError::Empty) => {
                log::debug!(
                    "perf: startup: fonts not ready (cold scan); window paints with defaults"
                );
                Some(font_rx)
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                // Prefetch thread failed to spawn — build inline (blocking, rare).
                let (font_defs, font_warnings) = config::build_fonts(&cfg);
                startup_issue |= !font_warnings.is_empty();
                cc.egui_ctx.set_fonts(font_defs);
                None
            }
        };

        // Watch the config file for live reload (see make_config_watcher).
        let needs_config_reload = Arc::new(AtomicBool::new(false));
        let config_watcher = config_path
            .as_ref()
            .and_then(|p| make_config_watcher(&cc.egui_ctx, needs_config_reload.clone(), p));

        if config_path.is_some() && config_watcher.is_none() {
            log::warn!("live-reload disabled (config watcher failed to start)");
            startup_issue = true;
        }

        let t_discover = std::time::Instant::now();
        let repo = Repository::discover(&repo_path)
            .map_err(|e| format!("not a git repository: {repo_path}: {e}"))?;
        log::debug!("perf: startup: repo discover {:?}", t_discover.elapsed());

        // Take the prefetched history (started in main(), overlapped with window
        // init) only if it is ALREADY there. `new()` must not wait: window creation
        // blocks until it returns, so a repo whose sorted revwalk is slow would hold
        // the window back by exactly that walk — measured 1.6s on a 67k-commit
        // checkout, where libgit2 traverses the whole history before yielding the
        // first oid however few rows we asked for. Not ready ⇒ start empty and let
        // `apply_pending_history` install it a few frames later; the window is up
        // and interactive meanwhile. A disconnected channel (the prefetch failed to
        // spawn or discover) still loads synchronously — there is nothing to wait
        // for, and an empty list would be permanent.
        let t_history = std::time::Instant::now();
        // One handle per worker, opened once — see `ForegroundJob`.
        let foreground_workers = spawn_foreground_workers(&repo_path);

        // A walk to install now, or a receiver to install from later. `new` builds the
        // app around an EMPTY list either way and hands any walk it already has to
        // `install_startup_history` below — the same function `apply_pending_history`
        // and the provisional path use. It used to derive and install inline, which
        // made two definitions of "what a commit list sets", and they had already
        // drifted: this one left `startup_auto_selected` as `None` where the install
        // records the row it picked, harmless only for as long as nothing but
        // `history_is_provisional` reads that field.
        let (startup_walk, pending_history) = match history_rx.try_recv() {
            Ok(walk) => {
                log::debug!(
                    "perf: startup: history ready ({} rows, new() waited {:?})",
                    walk.commits.len(),
                    t_history.elapsed()
                );
                (Some(walk), None)
            }
            Err(mpsc::TryRecvError::Empty) => {
                log::debug!("perf: startup: history still walking — window first, rows to follow");
                (None, Some(history_rx))
            }
            Err(mpsc::TryRecvError::Disconnected) => (
                Some(load_history(&repo, INITIAL_COMMITS, &scope, None)),
                None,
            ),
        };
        // The empty-list derived state, taken from the real function rather than
        // hand-written defaults, so it cannot drift from what one frame of
        // `derive_from_commits` would produce.
        let DerivedHistory {
            graph_rows,
            graph_max_cols,
            commit_index_by_oid,
            first_child_of,
            layout_state,
        } = derive_from_commits(&[]);

        // Restore persisted diff options — every control on the diff toolbar, so a
        // reader's view of a diff is the one they left. The defaults are the
        // toolbar's own; there is no config key behind any of them.
        let toolbar_diff = ToolbarDiffSettings::load(cc.storage);
        let ToolbarViewSettings {
            word_diff,
            line_numbers,
            wrap,
            side,
        } = ToolbarViewSettings::load(cc.storage);

        // The startup diff is deferred to the first frame: empty here, filled by
        // load_selected_diff on the StartupDiff::NeedsLoad pass. With no commits
        // there's nothing to load, so go straight to Done — and the install below
        // re-decides it for the list it brings.
        let diff_lines: Arc<DiffLines> = Arc::default();
        let diff_files: Arc<Vec<FileEntry>> = Arc::default();
        let current_diff_key: Option<DiffCacheKey> = None;

        // Watch .git for changes — refs, HEAD, index (see make_git_watcher).
        let needs_reload = Arc::new(AtomicBool::new(false));
        let (watcher, watch_degraded) =
            make_git_watcher(&cc.egui_ctx, needs_reload.clone(), repo.path());
        startup_issue |= watch_degraded;

        // Restore the persisted layout sizes (written in App::save).
        let commit_panel_height: f32 = stored(cc.storage, "commit_panel_height", 300.0);
        let file_list_width: f32 = stored(cc.storage, "file_list_width", 200.0);

        let (highlight_tx, highlight_rx) = mpsc::channel();
        // Resolved once, here: it is read from the system, so it must not be re-derived
        // per use or the cache and the pool could disagree about their own budget.
        let cache_line_budget = diff_cache_line_budget();
        // Derived once too, and for the same reason: the prefetch pool and the
        // diff-load worker both bound a build by these, and a second derivation
        // is a second chance for them to disagree.
        let cache_byte_budget = diff_cache_byte_budget(cache_line_budget);
        let prefetch_budget = PrefetchBudget::of(cache_line_budget, cache_byte_budget);
        // The store is OPENED off-thread too, not just pruned there. Opening it
        // fingerprints the repo — canonicalize, up to three attribute-file reads,
        // and a config snapshot that can force a full parse of .git/config,
        // ~/.gitconfig and /etc/gitconfig — and `GitkApp::new` blocks window
        // creation, where the rule is that no IO runs inline. Nothing needs the
        // store until the first diff load, which is at least a frame away.
        let diff_store = StoreSlot::default();
        // The app's own cell, so a driver edit noticed before the store is published
        // is already in force when it opens. See `GitkApp::diff_drivers`.
        let diff_drivers: Arc<std::sync::atomic::AtomicU64> = Arc::default();
        {
            let slot = Arc::clone(&diff_store);
            let repo_path = repo_path.clone();
            let drivers = Arc::clone(&diff_drivers);
            let min_build = std::time::Duration::from_millis(cfg.cache.min_build_ms);
            let _ = spawn_guarded(
                "gitkay-cache-prune",
                "cache store thread panicked; diffs will not be cached across runs",
                move || {
                    // Its own handle: git2's `Repository` is `Send` but not `Sync`,
                    // and the UI thread's is not ours to borrow.
                    let Ok(repo) = Repository::discover(&repo_path) else {
                        return;
                    };
                    let Some(store) = DiffStore::open(&repo, min_build, drivers) else {
                        return; // no cache dir, or the repo could not be fingerprinted
                    };
                    diff_store::prune(store.root(), diff_store::DEFAULT_BUDGET_BYTES);
                    // Published last: every consumer reads through `store_of`, so
                    // until this lands they simply build as they did before.
                    let _ = slot.set(store);
                },
            );
        }
        let (prefetch_tx, prefetch_rx) = mpsc::channel();
        let (diff_load_tx, diff_load_rx) = mpsc::channel();
        let (history_load_tx, history_load_rx) = mpsc::channel();
        let (stats_tx, stats_rx) = mpsc::channel();
        let (apply_tx, apply_rx) = mpsc::channel();
        let egui_ctx = cc.egui_ctx.clone();
        let diff_max_chars = 0; // no diff yet — set_diff_content installs the real width

        // The prewarmed highlighter (spawned in main(), overlapped with window init,
        // like the history/font prefetches). With syntax off, drop the receiver —
        // the thread bailed without building anyway — so the disabled mode stays
        // cost-free and a mid-session enable takes the synchronous build path.
        let StartupHighlight {
            prewarm_rx,
            service: highlight_service,
        } = startup_highlight;
        let prewarm_rx = if syntax_enabled { prewarm_rx } else { None };
        // Built before the literal so the fingerprint below is derived from the very
        // map that is stored, rather than from `cfg` a second time — the same one-source
        // rule `set_span_settings` enforces for every later assignment.
        let span_settings = SpanSettings {
            enabled: syntax_enabled,
            theme,
            diff_bg,
            languages: cfg.diff.languages.clone(),
        };

        log::debug!(
            "perf: startup: GitkApp::new total {:?}",
            startup_t0.elapsed()
        );
        let mut app = Self {
            commits: Vec::new(),
            graph_rows,
            graph_max_cols,
            commit_index_by_oid,
            first_child_of,
            graph_layout_state: layout_state,
            selected: None,
            // Re-decided by the install below when there is a list to decide from.
            startup_diff: StartupDiff::Done,
            diff_lines,
            diff_files,
            // Both are sized against the rows wherever a diff installs; with no rows
            // yet, both are empty.
            diff_spans: diff::RowSpans::default(),
            diff_emphasis: diff::RowEmphasis::default(),
            // Empty like diff_files — the deferred startup load rebuilds them together.
            file_rows: Vec::new(),
            diff_scroll_to: None,
            scroll_memory: std::collections::HashMap::new(),
            file_list_scroll_to: None,
            pending_anchor: None,
            file_list_scroll: 0.0,
            file_list_tracked: None,
            diff_viewport: Arc::new(DiffViewport::default()),
            wrap,
            diff_wrap: None,
            side,
            diff_sides: None,
            graph_scroll_to: None,
            repo_path,
            scope,
            scope_notice: None,
            search_text: String::new(),
            search_matches: Vec::new(),
            search_cursor: 0,
            sha_reveal: None,
            reveal_walk: None,
            absent_prefix: None,
            copied_toast: None,
            // True for an empty list, exactly as `real_commit_count(&[]) <
            // INITIAL_COMMITS` answered when this was computed here; the install
            // recomputes it for the list it brings.
            all_loaded: true,
            needs_reload,
            reload_armed_at: None,
            deferred_diff_load_at: None,
            _watcher: watcher,
            branch_highlight: HashSet::new(),
            commit_panel_height,
            file_list_width,
            diff_settings: config_diff_settings(&cfg.diff, toolbar_diff),
            word_diff,
            file_list: cfg.diff.file_list,
            line_numbers,
            diff_toolbar_rect: None,
            diff_context_scroll: 0.0,
            zoom_scroll: 0.0,
            fonts,
            pending_fonts,
            pending_history,
            pending_provisional: provisional_rx,
            history_wait_since: std::time::Instant::now(),
            history_is_provisional: false,
            startup_auto_selected: None,
            history_oids: None,
            foreground: foreground_workers,
            config_path,
            needs_config_reload,
            _config_watcher: config_watcher,
            config_error_toast: startup_issue.then(std::time::Instant::now),
            diff_max_chars,
            diff_textconv_failed: false,
            sidebar_cache: SidebarCache::default(),
            file_line_starts: Vec::new(),
            file_is_test: Vec::new(),
            clipboard: None,
            highlighter: None,
            languages_fingerprint: highlight::languages_fingerprint(&span_settings.languages),
            span_settings,
            diff_palette,
            diff_needs_highlight: false, // no diff yet — the deferred startup load arms highlighting
            diff_generation: Epoch::default(),
            highlight_tx,
            highlight_rx,
            highlight_priority: None,
            diff_cache: DiffCache::new(cache_byte_budget),
            diff_deps: DiffDeps {
                store: diff_store,
                textconv: Arc::new(Textconv::new()),
            },
            diff_drivers,
            prefetch_budget,
            current_diff_key,
            diff_content_stale: false,
            prewarm_rx,
            highlight_service,
            prefetch_tx,
            prefetch_rx,
            prefetch_pool: None,
            prefetched_gen: 0,
            // Empty, so the first frame always dispatches.
            prefetched_view: 0..0,
            inflight_diffs: Arc::default(),
            inflight_loads: HashMap::new(),
            adopted_warm: None,
            highlight_settled: true,
            // Empty until the panel has rendered once, NOT a generous estimate: the
            // band is derived from this length, so an over-guess is tripled. The old
            // 0..64 placeholder made the first dispatch warm 127 rows before the
            // real viewport (~18 rows) was known — harmless under the deleted
            // `PREFETCH_MAX` cap, 100+ wasted diffs without it. Costing one frame of
            // prefetch beats guessing; the panel fills this in on the very next.
            commit_view_range: 0..0,
            commit_stats: HashMap::new(),
            virtual_diff_content: HashMap::new(),
            stats_submitted: Vec::new(),
            stats_epoch: Epoch::default(),
            stats_tx,
            stats_rx,
            commit_list_cfg,
            diff_load_tx,
            diff_load_rx,
            diff_load_epoch: Epoch::default(),
            diff_load: None,
            history_load_tx,
            history_load_rx,
            history_epoch: Epoch::default(),
            history_inflight: false,
            egui_ctx,
            apply_tx,
            apply_rx,
            apply_in_flight: false,
            apply_status: None,
        };
        // The single definition of "what a loaded commit list sets", shared with
        // `apply_pending_history` and the provisional path. `new` reaches it with a
        // walk only when the prefetch had already finished (or had to be redone
        // synchronously); otherwise the window opens on the empty list above and
        // `apply_pending_history` calls this a few frames later.
        if let Some(walk) = startup_walk {
            app.install_startup_history(walk, false, &cc.egui_ctx);
        }
        Ok(app)
    }

    fn refresh_search_matches(&mut self) {
        if self.search_text.is_empty() {
            self.search_matches.clear();
            return;
        }

        let q = self.search_text.to_lowercase();
        self.search_matches = self
            .commits
            .iter()
            .enumerate()
            .filter(|(_, c)| commit_matches(c, &q))
            .map(|(i, _)| i)
            .collect();
        if self.search_cursor >= self.search_matches.len() {
            self.search_cursor = 0;
        }
    }

    /// The search box's text changed: rematch the loaded rows, jump to the first match,
    /// and for a hash that matched none of them, look past them.
    fn on_search_changed(&mut self) {
        self.search_cursor = 0;
        // Whatever the previous text was waiting for is not what this one wants. Its
        // own walk, if one is in flight, is decided on once this text has been looked
        // for (`keep_or_abandon_reveal_walk`). Taken now, so a walk this text
        // dispatches below is not mistaken for one it found running.
        self.sha_reveal = None;
        let walking = self.reveal_walk.clone();
        self.refresh_search_matches();
        // Jump to the first match (cursor just reset to 0) — selection and scroll
        // now, the diff after the debounce.
        self.jump_to_current_match_deferred();
        self.reveal_unloaded_sha();
        if let Some(walk) = walking {
            self.keep_or_abandon_reveal_walk(&walk);
        }
    }

    /// The search text changed under the reveal's own walk for `walk` (`reveal_walk`):
    /// keep it if the new text still wants it, and abandon it otherwise. Asked after
    /// `reveal_unloaded_sha` has looked for the new text, which cannot have dispatched
    /// past the walk: it was in flight.
    ///
    /// It is still wanted when the new query needs a load (`reveal_unloaded_sha` went
    /// `Queued` behind the walk) and it and the walk's prefix are prefixes of one
    /// another: typing more of the hash, or backspacing while it is still a hash. Such
    /// a query matches on the path the walk is taking — a longer one at or after the
    /// walk's match, a shorter one at or before it — so the walk is progress, and its
    /// rows are looked in once they land. Restarting it from the loaded tail on every
    /// keystroke would reach a deep hash last, and on the cached route leave every
    /// earlier page building beside the reader's diff load.
    ///
    /// Anything else abandons it: appended, the rows of a search nobody wants any more
    /// would grow the list for good, up to the cap. The epoch bump drops its result and
    /// stops the walk (`history_job`), and `history_inflight` is cleared because no
    /// result of the current epoch is coming. Only the reveal's OWN load is ever
    /// abandoned: any other dispatch clears `reveal_walk`, so a load the reveal merely
    /// waits on is never lost.
    fn keep_or_abandon_reveal_walk(&mut self, walk: &str) {
        let q = self.search_text.to_lowercase();
        let wanted = self.sha_reveal == Some(ShaReveal::Queued)
            && sha_query(&q).is_some_and(|q| q.starts_with(walk) || walk.starts_with(q));
        if wanted {
            return;
        }
        self.reveal_walk = None;
        self.history_epoch.bump();
        self.history_inflight = false;
        // It waited on the walk just abandoned, and nothing else is in flight now.
        if self.sha_reveal == Some(ShaReveal::Queued) {
            self.reveal_unloaded_sha();
        }
    }

    /// Load the rows down to the first commit past the loaded ones whose hash starts
    /// with the query, so the search can select it. The history only loads a window
    /// at a time, so without this a hash a few thousand commits down matches nothing
    /// until the reader has scrolled that far.
    ///
    /// A no-op unless the query is SHA-shaped, no loaded row matched it, and the list
    /// on screen is the real one. A provisional list cannot be extended, and before
    /// the startup list lands there is nothing to extend; `install_startup_history`
    /// runs this again for both. Only plain scopes are searched. A path filter's
    /// rewrite and the reflog's numbering are whole-list computations with no prefix
    /// to resume, so they keep today's "no match".
    ///
    /// Two routes reach the same `Extend`. With the walk's oids cached, the position
    /// is looked up and the page served from the cache; without them (the lazy walk
    /// caches none), a `Seek` resumes the walk on a worker to find it.
    fn reveal_unloaded_sha(&mut self) {
        let q = self.search_text.to_lowercase();
        let Some(prefix) = sha_query(&q) else { return };
        if !self.search_matches.is_empty()
            || self.scope.reflog
            || !self.scope.paths.is_empty()
            || self.pending_history.is_some()
            || self.history_is_provisional
        {
            return;
        }
        let known_absent = self
            .absent_prefix
            .as_deref()
            .is_some_and(|absent| prefix.starts_with(absent));
        // Every commit is already a row and none matched, or a shorter prefix of this
        // one is in no commit at all.
        if self.all_loaded || known_absent {
            self.record_miss(SeekMiss::Absent);
            return;
        }
        if self.history_inflight {
            self.sha_reveal = Some(ShaReveal::Queued);
            return;
        }
        let Some(last_real) = self.commits.iter().rev().find(|c| is_real_commit(c.oid)) else {
            return;
        };
        let skip = real_commit_count(&self.commits);
        let cap = seek_cap();
        let kind = if let Some(oids) = self.history_oids.as_deref() {
            let searched = &oids[..oids.len().min(cap)];
            let Some(position) = history_position(searched, prefix, skip) else {
                // A cache shorter than the cap is the whole history; one that
                // reached it stopped where the walk did.
                let miss = if oids.len() >= cap {
                    SeekMiss::Capped
                } else {
                    SeekMiss::Absent
                };
                self.record_miss(miss);
                return;
            };
            // Through the match and a page past it, so it can be centred rather than
            // sit on the last row. A cache that ends sooner hands over a short page,
            // which reads as the end of the history only where the cache is complete
            // (`next_history_page`).
            let max_new = position + 1 - skip + LOAD_BATCH;
            next_history_page(Some(oids), skip, last_real.oid, max_new)
        } else {
            HistoryJobKind::Seek {
                prefix: prefix.to_string(),
                skip,
                expect_last: last_real.oid,
                cap,
            }
        };
        self.dispatch_history_load(kind);
        self.sha_reveal = Some(ShaReveal::Searching);
        self.reveal_walk = Some(prefix.to_string());
    }

    /// What the search bar says in place of the match count while a hash is searched
    /// for past the loaded rows, or once that search came back without it.
    fn reveal_status(&self) -> Option<String> {
        self.sha_reveal.map(|reveal| match reveal {
            ShaReveal::Queued | ShaReveal::Searching | ShaReveal::Retrying => {
                "searching history…".to_string()
            }
            ShaReveal::Missed(SeekMiss::Absent) => "not in this history".to_string(),
            ShaReveal::Missed(SeekMiss::Capped) => {
                format!("not in the first {} commits", digits_grouped(seek_cap()))
            }
        })
    }

    /// The search came back without the commit: say so, and remember an absent
    /// prefix so that typing more of it walks nothing (`absent_prefix`).
    fn record_miss(&mut self, miss: SeekMiss) {
        if miss == SeekMiss::Absent
            && let Some(query) = sha_query(&self.search_text.to_lowercase())
            // Keep the SHORTER prefix: it answers for every query the longer one
            // does, and for the ones backspacing returns to as well.
            && !self
                .absent_prefix
                .as_deref()
                .is_some_and(|absent| query.starts_with(absent))
        {
            self.absent_prefix = Some(query.to_string());
        }
        self.sha_reveal = Some(ShaReveal::Missed(miss));
    }

    /// A history result has landed while a reveal was pending: select the match it
    /// brought, or look again.
    ///
    /// A reveal looks again when it was waiting on another load (`Queued`), and when
    /// its own load was `lost`: the worker failed, or the walk no longer lined up and
    /// a rebuild came back in its place. The second look after a loss is `Retrying`,
    /// and a loss there ends the reveal. Every look is one dispatch for one landed
    /// result, and only `Queued` (another load having landed) resets the retry, so a
    /// load that keeps failing is retried once rather than once a frame.
    fn finish_reveal(&mut self, reveal: ShaReveal, lost: bool) {
        if !self.search_matches.is_empty() {
            self.search_cursor = 0;
            self.jump_to_current_match_deferred();
            return;
        }
        match reveal {
            ShaReveal::Queued => self.reveal_unloaded_sha(),
            ShaReveal::Searching if lost => {
                self.reveal_unloaded_sha();
                if self.sha_reveal == Some(ShaReveal::Searching) {
                    self.sha_reveal = Some(ShaReveal::Retrying);
                }
            }
            ShaReveal::Searching | ShaReveal::Retrying | ShaReveal::Missed(_) => {}
        }
    }

    /// Center the current search match (`search_matches[search_cursor]`) in the graph
    /// and hand its row to `select`. No-op when there are no matches.
    ///
    /// The two ways in differ only in `select`, so where a match is and how it is
    /// centered are decided once: a third caller, or a change to the `Align`, has one
    /// place to reach rather than two that have to agree.
    fn jump_to_match_with(&mut self, select: impl FnOnce(&mut Self, usize)) {
        if let Some(&idx) = self.search_matches.get(self.search_cursor) {
            select(self, idx);
            self.graph_scroll_to = Some((idx, Some(egui::Align::Center)));
        }
    }

    /// Select the current search match and center it. The index is already valid for
    /// the loaded commit list, so this selects directly — no full reload/relayout.
    fn jump_to_current_match(&mut self) {
        self.jump_to_match_with(Self::select_loaded);
    }

    /// `jump_to_current_match` with the diff load deferred behind
    /// `DIFF_LOAD_DEBOUNCE`: selection and graph scroll track the keystroke
    /// instantly, but the diff (a worker spawn + full `get_diff_data` per
    /// dispatch) loads only once typing pauses — the pane keeps showing the
    /// previous diff meanwhile, exactly as during an in-flight async load.
    /// `handle_deferred_diff_load` fires the load; a direct `load_selected_diff`
    /// (click, arrow key, Enter) cancels the pending one.
    fn jump_to_current_match_deferred(&mut self) {
        self.jump_to_match_with(|app, idx| {
            app.set_selected(idx);
            app.defer_diff_load();
        });
    }

    /// Arm (or re-arm) the deferred diff load — see `DIFF_LOAD_DEBOUNCE` for which
    /// inputs defer and why. Every caller runs mid-frame, i.e. after
    /// `handle_deferred_diff_load` has already run for this frame, so the wake is
    /// scheduled here: a burst that stops with no further input would otherwise
    /// leave the load waiting on the next unrelated repaint.
    fn defer_diff_load(&mut self) {
        self.deferred_diff_load_at = Some(std::time::Instant::now());
        self.egui_ctx.request_repaint_after(DIFF_LOAD_DEBOUNCE);
    }

    fn set_selected(&mut self, idx: usize) {
        // A write error describes the diff it was raised on, so moving to another
        // row retires it — the second dismissal path besides Escape, and the one
        // that happens by itself in normal use.
        if self.selected != Some(idx) {
            self.apply_status.take_if(|&mut (_, is_error, _)| is_error);
        }
        self.selected = Some(idx);
        // Reflog entries are parentless, so branch-ancestry highlighting would dim
        // every other row whenever one is selected — skip it in reflog mode.
        if self.scope.reflog {
            self.branch_highlight.clear();
            return;
        }
        let highlight = compute_branch_highlight(
            &self.commits,
            idx,
            &self.commit_index_by_oid,
            &self.first_child_of,
        );
        self.branch_highlight = if highlight.len() < self.commits.len() {
            highlight
        } else {
            HashSet::new()
        };
    }

    /// The selected commit's oid, when a selection exists and is in bounds — the
    /// single bounds-checked `selected → commits → oid` lookup.
    fn selected_oid(&self) -> Option<git2::Oid> {
        self.selected
            .and_then(|s| self.commits.get(s))
            .map(|c| c.oid)
    }

    /// The per-row diff scope for `oid` (delegates to the pure `diff_paths_for` /
    /// `diff_range_for`). Every diff entry point — the selected diff, the prefetch
    /// worker, the stats worker — calls this, so none can drift from the --follow path
    /// resolution or the range row's endpoints.
    fn row_scope(&self, oid: git2::Oid) -> RowScope {
        RowScope {
            source: self.row_source(oid),
            paths: diff_paths_for(&self.scope, self.commit_for(oid)),
        }
    }

    /// What the row `oid` names diffs over — the ONE place an oid becomes a
    /// `DiffSource`, so the range row's endpoints have a single way into the layers
    /// below.
    ///
    /// The row is the authority, because that is where the endpoints live. A lookup
    /// that misses can only be a real commit — a sentinel exists exactly while
    /// `load_commits` has put its row in the list — and there the oid IS the whole
    /// source, so this is the answer rather than a fallback.
    fn row_source(&self, oid: git2::Oid) -> DiffSource {
        self.commit_for(oid)
            .map_or(DiffSource::Commit(oid), |c| c.source)
    }

    /// The row `oid` names, through the oid index — the single lookup every per-row
    /// accessor shares. Cheap enough (one hash lookup, no clone) for the callers that
    /// want one field, which `row_scope` is not: it clones the pathspec.
    fn commit_for(&self, oid: git2::Oid) -> Option<&CommitInfo> {
        self.commit_index_by_oid
            .get(&oid)
            .and_then(|&i| self.commits.get(i))
    }

    /// The cache key for a row, as complete as it can be before the diff exists.
    ///
    /// `content` is what pins the row's contents when its oid does not. A real
    /// commit's oid already does, so it stays 0; the range row's endpoints do, and are
    /// known right here; only the working-tree rows have to wait for their diff, and
    /// `finalize_diff_key` fills theirs in afterwards. See
    /// `CommitKind::content_hashed_after_diff`.
    fn diff_cache_key(&self, oid: git2::Oid) -> DiffCacheKey {
        DiffCacheKey {
            oid,
            settings: self.diff_settings,
            theme: self.span_settings.theme,
            enabled: self.span_settings.enabled,
            content: self
                .row_source(oid)
                .range()
                .map_or(0, diff::hash_range_ends),
            drivers: self.drivers_fingerprint(),
            languages: self.languages_fingerprint,
        }
    }

    /// (Re)load the selected commit's diff. An oid-keyed cache hit installs instantly
    /// on the UI thread; a miss (or a virtual/working-tree entry, which is content-
    /// keyed and so can't be looked up before its content is computed) computes
    /// `get_diff_data` on a worker thread and shows a placeholder until it lands —
    /// so a large diff or rename/copy detection never freezes the window. Takes no
    /// repo: the common paths (cache hit, worker dispatch) don't need one, and the rare
    /// synchronous fallback discovers it lazily — so navigation costs no `discover`.
    fn load_selected_diff(&mut self) {
        // A directly-requested load supersedes any debounced search load still
        // pending — left armed, the timer would fire after e.g. a click and
        // re-enter here for the same selection, cancelling that click's
        // in-flight load through the early-return path's epoch bump.
        self.deferred_diff_load_at = None;
        // If the reader LEFT the diff an adopted warm is building — the selection moved,
        // or its key moved in anything diff-shaping — the warm goes back to being
        // speculative, or it would keep skipping colour and shipping an oversized row
        // nobody waits for to the UI thread to be freed there. A return to the row
        // re-adopts it. Still the same diff — the same key, or one a span-settings
        // reload moved in span fields alone (`spans_alone_moved`, the rule `awaits`
        // installs its result by) — it stays adopted, and the dispatch below waits on
        // it again rather than building the same diff a second time. Not unadopted in
        // between either: the warm would see an instant in which nobody had adopted it.
        let left = self.adopted_warm.as_ref().is_some_and(|adopted| {
            !self
                .selected_oid()
                .is_some_and(|oid| spans_alone_moved(adopted, &self.diff_cache_key(oid)))
        });
        if left && let Some(adopted) = self.adopted_warm.take() {
            unadopt_warm(&self.inflight_diffs, &adopted);
        }
        // Already showing this exact diff (same commit + options)? Then there's nothing
        // to load. Two cases converge here: a reload/refresh of the unchanged current
        // commit (e.g. a fetch/rebase debounce), and navigating back to the on-screen
        // commit after overshooting to one that's still loading. In the latter, cancel
        // that abandoned load (bump the epoch, drop the loading state) so its result
        // can't replace what's on screen. Skipping the reload is safe exactly when the
        // key pins the content: a real commit's oid does, and the range row's endpoints
        // do — a rebuild that moved them (HEAD moving under `main..`) rebuilds the row
        // with new ones, so the key differs and this doesn't fire. A working-tree row's
        // stored key carries a content hash while diff_cache_key leaves it 0 here, so
        // its key never matches and it always refreshes. Return without queueing any
        // scroll restore so the user keeps their live position.
        let sel = self.selected.filter(|&s| s < self.commits.len());
        if let Some(oid) = self.selected_oid()
            && self.shows_current(&self.diff_cache_key(oid))
        {
            if self.end_wait(None) {
                self.diff_load_epoch.bump();
            }
            // Drop any restore target queued for the abandoned navigation — left
            // pending, it would fire against this diff once the load state clears
            // and yank it to the *other* commit's remembered position. Same for a
            // pending anchor: it was measured against content this call is
            // declining to replace.
            self.diff_scroll_to = None;
            self.file_list_scroll_to = None;
            self.pending_anchor = None;
            return;
        }

        // A new diff invalidates any pending scroll targets: a same-frame PageUp/Down
        // queued against the outgoing diff, or a superseded selection's restore. The
        // incoming commit's own restore is queued below once its oid is known; the
        // outgoing diff keeps its scroll position while a fast load is in flight (the
        // render path doesn't consume targets mid-load).
        self.diff_scroll_to = None;
        self.file_list_scroll_to = None;
        self.pending_anchor = None;

        let Some(sel) = sel else {
            // No selection: supersede any in-flight load, stash the outgoing diff for a
            // later revisit, and clear the pane.
            self.diff_load_epoch.bump();
            self.end_wait(None);
            self.stash_current_diff();
            self.clear_diff_pane();
            return;
        };

        let oid = self.commits[sel].oid;
        log::debug!("select: commit {oid} (#{sel})");
        // Queue the scroll restore for the incoming commit, or anchor the
        // outgoing one. On a COMMIT SWITCH the remembered position (saved by
        // stash_current_diff when it was last replaced) is right, and an
        // unvisited commit opens at the top; the targets survive an in-flight
        // load (see the render path), so they apply once the new content lands.
        // On a SAME-OID REBUILD the egui scroll offsets are untouched, which used
        // to be treated as good enough — but every setting in the toolbar
        // reshapes the content under that fixed row offset, so capture where the
        // reader actually is and resolve it back after the rebuild.
        //
        // Capturing HERE, ahead of the synchronous cache-hit install below, is
        // load-bearing: that branch calls apply_loaded_diff in this same call, so
        // a reordering would leave every cache-hit rebuild resolving a stale or
        // absent anchor.
        let plan = ScrollPlan::of(self.current_diff_key.as_ref().map(|k| k.oid), oid);
        match plan {
            ScrollPlan::Restore => {
                let mem = self.scroll_memory.get(&oid);
                self.diff_scroll_to = Some(DiffScrollTo::Line(mem.map_or(0, |m| m.diff_row)));
                self.file_list_scroll_to = Some(mem.map_or(0.0, |m| m.file_list_y));
            }
            ScrollPlan::Anchor => {
                // Safe even while the pane shows the "Loading diff…" placeholder:
                // the render's closure does not run then, so `diff_viewport` keeps
                // its last real value and diff_lines still holds the outgoing
                // content — the two stay mutually consistent, which is all the
                // anchor needs. Unconditional on every same-oid call, and
                // consumption clears it, so rapid clicking needs no epoch of its
                // own: each capture reads what is genuinely on screen at that
                // moment, and a superseded load's anchor is simply replaced.
                // Lines, not visual rows, on both counts: the anchor indexes
                // `diff_lines`, and under soft wrapping a screenful of rows can be
                // a handful of lines — a centre taken half a screen of ROWS below
                // the top line would land past the end of the diff.
                self.pending_anchor = capture_anchor(
                    &self.diff_lines,
                    &self.diff_files,
                    self.diff_viewport.top_line(),
                    self.diff_viewport.lines(),
                )
                .map(|a| (oid, a));
            }
        }
        // Identical for the synchronous hit-install and the async miss-dispatch below, so
        // build the cache key once here.
        let key = self.diff_cache_key(oid);

        // Key already complete: a cache hit installs synchronously — no worker, no
        // placeholder (neighbours are usually prefetched, so this is the common path).
        // The range row qualifies alongside real commits, and it is the row that gains
        // most: without it, every revisit regenerates a patch for every file the range
        // touched.
        if !CommitKind::of(oid).content_hashed_after_diff()
            && let Some(data) = self.diff_cache.remove(&key)
        {
            log::debug!(
                "perf: diff cache hit ({} lines) for {oid}",
                data.lines.len()
            );
            // `install` supersedes any in-flight worker, so its (now stale) result is
            // dropped; the key is the current one, so its re-key is a no-op.
            self.install(&key, data);
            return;
        }

        // Cache miss (or a working-tree row): compute off the UI thread, keeping the
        // previous diff on screen until the result lands (see dispatch_diff_load).
        // Resolve the row scope only here — a hit above must do no work, and under
        // --follow diff_paths_for is an O(commits) scan.
        let scope = self.row_scope(oid);
        // Pre-highlight only on a same-oid rebuild: on a commit switch, holding a
        // DIFFERENT commit's diff on screen longer is worse than a plain flash.
        self.dispatch_diff_load(key, scope, plan == ScrollPlan::Anchor);
    }

    /// Move the currently-displayed diff into the cache under its stored key (a move,
    /// not a clone) so a later revisit restores it — content and spans — instantly.
    /// A no-op when nothing is displayed (e.g. after the pane blanked to a placeholder).
    /// Real commits are keyed by their immutable oid; the virtual uncommitted/staged
    /// entries by a content hash.
    fn stash_current_diff(&mut self) {
        if let Some(key) = self.current_diff_key.take() {
            // Remember where the outgoing diff was left (top row + sidebar offset) so
            // re-selecting this commit restores the position (see load_selected_diff).
            // Keyed by oid alone: a settings change reshapes the content, but the
            // remembered row then just clamps to the new length.
            self.scroll_memory.insert(
                key.oid,
                ScrollMemory {
                    // A LINE, which is what makes the memory survive a width change:
                    // a visual row means nothing once the pane has been re-wrapped.
                    diff_row: self.diff_viewport.top_line(),
                    file_list_y: self.file_list_scroll,
                },
            );
            // The displayed diff's width is already known — reassemble without
            // rescanning every line (`DiffData::new` would). `from_parts` is the
            // counterpart of the `into_parts` split `set_diff_content` performs, and
            // takes every field explicitly: `textconv_failed` is carried on `GitkApp`
            // across the display precisely because this is where it has to survive to,
            // and it used to be patched on afterwards by hand — a step a fifth field
            // would simply not get.
            let data = DiffData::from_parts(
                std::mem::take(&mut self.diff_lines),
                // The spans go back with the rows, which is what makes a revisit
                // restore a diff's colour rather than re-tokenize it. The emphasis
                // does not: it is one viewport's worth of LCS, refilled on the frame
                // the diff is next drawn.
                std::mem::take(&mut self.diff_spans),
                std::mem::take(&mut self.diff_files),
                self.diff_max_chars,
                self.diff_textconv_failed,
            );
            // A virtual entry is content-keyed, so each working-tree edit — or, for the
            // range row, each move of its endpoints — produces a fresh hash and the
            // previous content would linger under the same sentinel oid as unreachable
            // dead weight. Drop superseded same-oid entries before
            // re-inserting — but only those sharing this key's settings/theme: an
            // entry stashed under OTHER settings (e.g. a different context width) is
            // still reachable by flipping the toolbar back, and a stale-content one
            // is never served anyway (the fresh content hash just misses).
            if !is_real_commit(key.oid) {
                reaper::dispose_all(
                    self.diff_cache
                        .retain_keys(|k| !k.same_modulo_content(&key)),
                );
            }
            self.cache_diff(key, data);
        }
    }

    /// Lazily fill word-diff emphasis for the rows around the viewport, plus any
    /// pending jump target so a scroll restore / sidebar click / page-step is
    /// emphasized the same frame it lands. Called every frame after the drains and
    /// key handling, before the panels render; the per-row `Option` memo in
    /// `emphasize_rows` — one slot per row, and the block's first row standing for a
    /// whole-block alignment — makes a settled viewport cost only kind checks. This is
    /// the ONLY place the LCS pass runs — bounded by the window, it replaces the
    /// old whole-diff passes (worker-side and the install backstop, which stalled
    /// a frame on huge diffs).
    fn ensure_visible_word_emphasis(&mut self) {
        if !self.word_diff || self.diff_lines.is_empty() {
            return;
        }
        // One viewport of slack each side tolerates the one-frame lag of the
        // stored scroll position and gives read-ahead for free. The floor covers
        // the frames before any diff render has stored a real viewport height.
        // LINES, not visual rows: this window indexes `diff_lines`, and the two
        // differ in BOTH directions — soft wrapping makes the line count the smaller
        // (a screenful of wrapped rows is a screenful of text however few lines it
        // came from), a side filter the larger (the reported span is contiguous, so
        // it covers the hidden lines between the visible ones). Either way it is the
        // text on screen, which is what this window is for.
        let visible = self.diff_viewport.lines().max(50);
        let around = |center: usize| center.saturating_sub(visible)..center + 2 * visible;
        emphasize_rows(
            &self.diff_lines,
            &mut self.diff_emphasis,
            around(self.diff_viewport.top_line()),
        );
        if let Some(target) = self.diff_scroll_to {
            let line = target.line(self.row_map());
            emphasize_rows(&self.diff_lines, &mut self.diff_emphasis, around(line));
        }
    }

    /// The pane's row↔line mapping as it stands: soft wrapping and the side filter
    /// composed (`diff::RowMap`).
    ///
    /// Built per use rather than cached, being two borrows and a `usize` — and the
    /// two indices it reads are resynced by the render, so a cached copy would be a
    /// third thing to keep in step with them. Every caller outside the render goes
    /// through here, so none of them can compose the two halves its own way.
    fn row_map(&self) -> diff::RowMap<'_> {
        diff::RowMap::new(
            self.diff_lines.len(),
            self.diff_wrap.as_ref(),
            self.diff_sides.as_ref(),
        )
    }

    /// The diff pane's top LINE as of the end of this frame: a pending
    /// `diff_scroll_to` where one is due, else the live viewport.
    ///
    /// The viewport is a frame behind by construction — the render writes it — and
    /// `set_diff_content` resets it to the top, so on the frame a restore or an anchor
    /// is queued the live value names line 0 rather than where the pane is about to
    /// be. Both readers want the latter: the highlight worker seeds its file window
    /// with it (a zeroed window colours the wrong end of the diff for a whole chunk),
    /// and the sidebar's follow records it (reading the stale value there undid the
    /// restore a frame later).
    ///
    /// `honour_pending` is the caller's answer to "is that pending target mine?".
    /// While a diff load is in flight it names the INCOMING diff, so a caller still
    /// drawing the outgoing one — the sidebar — passes `false` and takes the live
    /// value, which is the only one that matches what is on screen.
    ///
    /// One method rather than the expression twice: the resolution has to go through
    /// `row_map`, not the wrap index alone, now that a side filter exists — and that
    /// is exactly the kind of thing one of two copies forgets.
    fn pane_top_line(&self, honour_pending: bool) -> usize {
        self.diff_scroll_to
            .filter(|_| honour_pending)
            .map_or_else(|| self.diff_viewport.top_line(), |t| t.line(self.row_map()))
    }

    /// Insert a finished diff into the cache under `key` — the single place the cache's
    /// weight unit (heap bytes, `DiffData::heap_bytes`) is decided — and take the commit-list numbers off it
    /// while it is in hand.
    ///
    /// Harvesting the column here is what stops the same expensive work being done
    /// twice. `commit_stats` and `build_diff_data` both run `scoped_diff` and both force
    /// libgit2 to load blob content, so on a repo of 265MB blobs the column and the pane
    /// each paid ~11s for the same bytes — and the user saw it as "11s for the numbers,
    /// then another 11s for the diff". Off a built `DiffData` the numbers are a sum over
    /// `files`, and `stats_from_data` is exactly what `commit_stats` would have returned
    /// (pinned by `commit_stats_agrees_with_the_panes_own_per_file_counts`).
    ///
    /// It also **cancels the redundant job**: a row whose numbers land here stops being
    /// a `stats_targets` target, so the next `dispatch_commit_stats` submits a shorter
    /// list and `submit_stats` — which replaces the stats tiers rather than adding to
    /// them — drops any still-queued stats job for it. Whichever of the two finishes
    /// first wins and the other is dequeued. A diff too large to cache never reaches
    /// here, so its row keeps its own stats job, which is the correct outcome and needs
    /// no special case.
    ///
    /// Which diffs may hand their numbers over is `stats_harvestable` — real commits
    /// only, and only under settings whose counts match the current ones (the outgoing
    /// diff `stash_current_diff` brings here need not).
    ///
    /// A diff whose **textconv failed** is not kept at all, for the reason
    /// `worth_persisting` already refuses to store one: the delta shows its raw body,
    /// which is `Binary files … differ` on a repo whose driver works perfectly. A
    /// transient failure — an `EAGAIN` while the pool, the heavy lane and four
    /// foreground workers all have children, or one conversion overrunning
    /// `TEXTCONV_TIMEOUT` under that contention — happens on a speculative warm the
    /// reader never asked for, and `DiffCacheKey` does not record that it happened, so
    /// keeping it serves that fallback on every later click, scroll-back and watcher
    /// reload for the rest of the session. Dropping it costs one rebuild, which is the
    /// retry.
    fn cache_diff(&mut self, key: DiffCacheKey, data: DiffData) {
        // The harvest runs FIRST, and the order is load-bearing. `run_stats_job` sends a
        // driven row's file count and stops, on the promise that the row's own diff
        // supplies the line counts — and a driven row is exactly the one whose driver
        // can fail. Returning above this left those cells blank for the session AND
        // left `stats_targets` reading the row as still owed (its `LineStats` never
        // moving off `NotAsked`), so `dispatch_commit_stats` never reached its
        // band-warm phase while the row was on screen: the failure `LineStats::Withheld`
        // was introduced to fix for virtual rows, arriving for real commits by another
        // route. The numbers are a sum over the `FileEntry` list, which is what the
        // sidebar beside them shows whether or not a conversion happened.
        self.harvest_stats(&key, &data);
        if data.textconv_failed {
            log::debug!(
                "diff cache: not keeping {} — a textconv driver failed, so this diff \
                 fell back to raw content",
                key.oid
            );
            reaper::dispose(data);
            return;
        }
        if data.build_failed() {
            // Kept out for the reason `worth_persisting` refuses it: an error is not
            // an answer, and a revisit should retry rather than serve the blank.
            log_failed_build_not_cached(key.oid);
            reaper::dispose(data);
            return;
        }
        let weight = data.heap_bytes();
        reaper::dispose_all(self.diff_cache.insert(key, data, weight));
    }

    /// Is `key`'s diff both the one on screen AND still a valid answer for it?
    ///
    /// The single question behind the two early returns that decline to rebuild —
    /// `load_selected_diff`'s identical-key return and `install_preferring_cache`'s.
    /// They have always had to agree; routing both through here is what lets a caller
    /// invalidate the displayed content without reaching for `current_diff_key` and
    /// taking its other five readers with it. See `diff_content_stale`.
    fn shows_current(&self, key: &DiffCacheKey) -> bool {
        !self.diff_content_stale && self.current_diff_key.as_ref() == Some(key)
    }

    /// The driver fingerprint both halves of a diff key carry — the app's and the
    /// store's, which are one cell. See `diff_drivers`.
    fn drivers_fingerprint(&self) -> u64 {
        self.diff_drivers.load(Ordering::Relaxed)
    }

    /// Install new span settings, re-deriving the cached `[diff.languages]`
    /// fingerprint from the map being stored.
    ///
    /// The only later writer of either, so the fingerprint cannot describe a map that
    /// is no longer there — which would be silent and permanent: every diff keyed under
    /// it would hit entries tokenized with the wrong grammar, and `diff_cache.contains`
    /// would keep any dispatch from rebuilding them.
    fn set_span_settings(&mut self, spans: SpanSettings) {
        self.languages_fingerprint = highlight::languages_fingerprint(&spans.languages);
        self.span_settings = spans;
    }

    /// Take the commit-list column's numbers off a built diff, when this diff may speak
    /// for that row.
    ///
    /// One function rather than the same three-part rule (harvestable? → sum → install)
    /// written at both sites that know a diff: `cache_diff`, for the diff being
    /// replaced, and `apply_loaded_diff`, for the one arriving. `stats_harvestable`'s
    /// argument list has already grown once — the drivers fingerprint joined the
    /// settings — and a site left behind by the next such change fails silently and
    /// terminally, since an `answered()` entry is never re-asked and would disagree with
    /// the sidebar for the session.
    ///
    /// Deliberately does NOT refuse a `textconv_failed` diff, and both callers rely on
    /// running it before their own refusal: `run_stats_job` sends a driven row's file
    /// count and stops on the promise that the row's own diff supplies the line counts,
    /// and a driven row is exactly the one whose driver can fail. Sound because the pane
    /// shows the same fallback these numbers are summed from, so the column agrees with
    /// the sidebar either way. (`warm_row`'s two drop sites are a different mechanism —
    /// a channel, not this map — and deliberately send different values.)
    fn harvest_stats(&mut self, key: &DiffCacheKey, data: &DiffData) {
        if stats_harvestable(key, self.diff_settings, self.drivers_fingerprint())
            && let Some(stats) = diff::built_stats(data)
        {
            install_stats_result(&mut self.commit_stats, key.oid, Some(stats));
        }
    }

    /// True when `key` still matches the current settings/theme for its oid — the rule
    /// both result drains apply to keep stale-settings keys out of the LRU (such a key
    /// could never be hit again and would only bloat the cache).
    fn key_is_current(&self, key: &DiffCacheKey) -> bool {
        *key == self.diff_cache_key(key.oid)
    }

    /// True when the UI is sitting in the loading state waiting for exactly this
    /// diff: a load is armed, the selected commit is the key's oid, and the key
    /// matches the current one up to span fields (`awaits`). The drains install an arriving result
    /// that passes this — current epoch or not — which is what lets a re-selection
    /// adopt an in-flight worker instead of stacking a duplicate. Real commits
    /// only: a virtual key is content-keyed, so two computes of it aren't "the
    /// same diff" and those always take a fresh worker.
    fn awaiting(&self, key: &DiffCacheKey) -> bool {
        is_real_commit(key.oid)
            && awaits(
                self.diff_load.is_some(),
                self.selected_oid(),
                key,
                &self.diff_cache_key(key.oid),
            )
    }

    /// The key a finished diff installs under, re-derived from CURRENT state, with
    /// `data`'s spans blanked when they were coloured under settings that have moved.
    ///
    /// The dispatch-time `key` pins theme/enabled/the grammar map — a config reload of
    /// those while the build ran (which bumps only the highlight generation, not the
    /// load epoch, and dispatches nothing) would otherwise install (and later stash)
    /// under the stale key, serving wrong-theme spans on a later revisit. Callers
    /// install only results whose ROWS are still current: a foreground result of the
    /// current epoch (data-affecting changes always re-dispatch), or an adopted warm
    /// whose key moved in span fields alone (`spans_alone_moved`).
    ///
    /// The spans: the re-key used to rest on "the diff data itself is
    /// theme-independent" — true before pre-highlighting existed, false now that a
    /// same-oid rebuild's worker can bake spans under the highlighter it captured at
    /// dispatch time (`PreHighlight`, see `dispatch_diff_load`), and a warm can arrive
    /// coloured. If a live config reload's theme branch raced that build, `data`'s
    /// spans were coloured under `key`'s theme/enabled/grammar map but are about to be
    /// installed under the fresh key's — wrong colours that `pending_files` would then find
    /// nothing to re-do for, and that would get cached under the new key. Blank them
    /// exactly like `handle_config_reload`'s own re-highlight reset does for the live
    /// diff (`self.diff_spans.take_all()`) so the post-install pass recolours from
    /// scratch — same mechanism, applied to the arriving result instead of the field.
    fn rekey_for_install(&self, key: &DiffCacheKey, data: &mut DiffData) -> DiffCacheKey {
        // Span fields from now, everything else from what the result was built under
        // (`respan`): a result's rows are its own key's diff, whatever the toolbar says.
        let fresh = finalize_diff_key(
            respan(key, &self.diff_cache_key(key.oid)),
            CommitKind::of(key.oid),
            data,
        );
        if spans_outlived(key, &fresh) {
            reaper::dispose(data.spans.take_all());
        }
        fresh
    }

    /// Whether the reader is still waiting on the warm adopted for `oid`
    /// (`waits_on_adopted`, over this app's load state and selection).
    fn waiting_on_adopted_warm(&self, oid: git2::Oid) -> bool {
        waits_on_adopted(self.diff_load.as_ref(), self.selected_oid(), oid)
    }

    /// Swap `key`/`data` in as the displayed diff and run the install tail every
    /// installer needs: reset the scroll top, rebuild the file-list rows, resize the
    /// h-scroll, and (re)arm highlighting.
    fn set_diff_content(&mut self, key: Option<DiffCacheKey>, data: DiffData) {
        // Word-diff emphasis fills lazily per viewport (ensure_visible_word_emphasis)
        // at the top of each frame — an install later in a frame (a drain, a
        // mid-render cache-hit click) renders once before that pass sees the new
        // lines, so nudge one more frame rather than running any LCS inline here.
        if self.word_diff && !data.lines.is_empty() {
            self.egui_ctx.request_repaint();
        }
        // Exploded through `into_parts`, whose exhaustive destructure is what makes a
        // field added to `DiffData` a compile error here rather than a value silently
        // dropped at the display boundary. `max_chars` is precomputed at build time (on
        // the worker), so no per-line rescan happens here.
        let (lines, spans, files, max_chars, textconv_failed) = data.into_parts();
        self.diff_max_chars = max_chars;
        // The wrap index is indexed BY line, so a permutation invalidates it
        // (`resync_file_layout` drops it there too). Here it is simply a
        // different diff — and `WrapIndex::covers` cannot see that, two diffs being
        // free to have the same line count. The side index goes with it for exactly
        // the same reason, `SideIndex::covers` having the same blind spot.
        self.diff_wrap = None;
        self.diff_sides = None;
        self.diff_textconv_failed = textconv_failed;
        // Emphasis is not part of a diff and is not carried across one: it is per
        // viewport, and `ensure_visible_word_emphasis` refills the window on the next
        // frame. Sized here against the incoming rows, which is the one place it can be
        // — every other writer indexes it.
        let t_swap = std::time::Instant::now();
        let rows = lines.len();
        // The outgoing diff is freed on the drop thread, never here. Its rows free in
        // O(chunks) now, but a coloured diff's spans are still a free per coloured row
        // (the whole diff measured 3.24s at 76.5M lines with per-row `Arc<str>`s).
        // Usually they are already gone — `stash_current_diff` moved them into the
        // cache — but a caller that clears without stashing would otherwise free them
        // on this frame.
        reaper::dispose((
            std::mem::replace(&mut self.diff_lines, lines),
            std::mem::replace(&mut self.diff_spans, spans),
            std::mem::replace(&mut self.diff_files, files),
            std::mem::replace(&mut self.diff_emphasis, diff::RowEmphasis::blank(rows)),
        ));
        self.current_diff_key = key;
        self.diff_content_stale = false;
        self.diff_viewport.reset_top();
        let swap = t_swap.elapsed();
        let t_layout = std::time::Instant::now();
        self.resync_file_layout();
        let layout = t_layout.elapsed();
        self.invalidate_diff_highlight();
        // Attributed, because this is the frame the reader feels on a large diff and
        // its two halves fail differently: the swap is per-CHUNK work (sizing the new
        // diff's slots — the outgoing one is freed off this thread) and the layout is
        // the re-lay, which is O(lines) only when the file order actually moves.
        if swap + layout > DIFF_INSTALL_SLOW {
            log::debug!("perf: diff install {rows} lines: swap {swap:?}, layout {layout:?}");
        }
    }

    /// The reader's wait is over: no load is armed any more, and so no warm is adopted
    /// either (`end_adoption`, with `installed` the diff now on screen, if the wait
    /// ended in one). `true` when a load was armed.
    ///
    /// The ONE place the loading state is cleared, so no way of ending a wait can leave
    /// a warm adopted behind it — which the identical-key return of
    /// `install_preferring_cache` once did, clearing the load alone: the warm kept
    /// skipping colour and shipping oversized rows to the UI thread for a reader who was
    /// no longer waiting on anything.
    fn end_wait(&mut self, installed: Option<&DiffCacheKey>) -> bool {
        let armed = self.diff_load.take().is_some();
        self.end_adoption(installed);
        armed
    }

    /// The wait on an adopted warm is over. A warm adopted for anything but the diff now
    /// installed (`installed`) is unadopted — "the same diff" being the one
    /// `spans_alone_moved` names, so a warm that installs re-keyed after a span-settings
    /// reload is not released just after it delivered — so it goes back to colouring and to dropping
    /// an oversized row on the worker instead of shipping it to the UI thread to be freed:
    /// an install of the selected row can land while the adoption was for another key
    /// (a stale result for a newly selected row during the search debounce).
    fn end_adoption(&mut self, installed: Option<&DiffCacheKey>) {
        if let Some(adopted) = self.adopted_warm.take()
            && !installed.is_some_and(|key| spans_alone_moved(&adopted, key))
        {
            unadopt_warm(&self.inflight_diffs, &adopted);
        }
    }

    /// `Arrival::ClearPane`: the reader's load ended with nothing to show. Stop the
    /// spinner, stash what is on screen (a revisit is instant) and blank the pane, so
    /// nothing is misattributed to the selected row and re-selecting it retries.
    fn clear_failed_load(&mut self) {
        // Nothing waits on an adopted warm once no load is armed: hand a still-running
        // one back to the band (colour, drop an oversized row on the worker).
        self.end_wait(None);
        self.stash_current_diff();
        self.clear_diff_pane();
    }

    /// Clear the diff pane to empty (no current diff, no file rows). Callers that want
    /// the outgoing diff preserved call `stash_current_diff` first.
    fn clear_diff_pane(&mut self) {
        self.set_diff_content(None, DiffData::empty());
    }

    /// Install a finished diff (from the cache or a diff-load worker) as the current
    /// one: stash the outgoing diff, then swap in the new content (`set_diff_content`).
    /// Clears the loading state. A caller's `diff_scroll_to` (set after
    /// `load_selected_diff`) survives an in-flight load and overrides the reset top
    /// for the new diff.
    fn apply_loaded_diff(&mut self, key: DiffCacheKey, data: DiffData) {
        let oid = key.oid;
        // Stash whatever was on screen (the previous commit kept visible during the
        // load, or nothing if the pane already blanked to a placeholder) before it's
        // replaced, so a later revisit restores it instantly.
        self.stash_current_diff();
        // What the reader actually waited, from the first dispatch of this run of
        // loading (`DiffLoadState::started` survives re-dispatch) to the install. Only
        // when the armed load is FOR this row: a cache hit installs over a load still
        // armed for the row the reader just left, whose wait is not this diff's.
        if let Some(load) = self.diff_load.as_ref().filter(|load| load.oid == oid) {
            log::debug!(
                "perf: diff shown {oid} ({} lines, {}) after {:?}",
                data.lines.len(),
                if load.is_rebuild { "rebuild" } else { "switch" },
                load.started.elapsed()
            );
        }
        self.end_wait(Some(&key));
        // Harvest the INCOMING diff's numbers, not only the outgoing one's.
        // `stash_current_diff` → `cache_diff` covers the diff being replaced, which
        // left the SELECTED row — the one commit whose diff is guaranteed to exist —
        // as the single row nothing harvested: `prefetch_targets` excludes the selected
        // index and `dispatch_prefetch` excludes `current_diff_key`, so the band never
        // warms it either. `run_stats_job` defers a costly row on the promise that its
        // own diff supplies the line counts, so those cells stayed blank for as long as
        // the row stayed selected, filling only once the reader navigated away. Worse,
        // the deferral leaves `LineStats::NotAsked`, which `stats_targets` reads as
        // still owed — so `dispatch_commit_stats` never advanced past its visible-rows
        // phase while that row was on screen and the band around it was never warmed.
        // Rare while only `total_blob_bytes` could defer a row; ordinary once `driven`
        // can, which is any commit touching one small archive.
        //
        // Same rule and same order as `cache_diff`'s harvest, refusal included: these
        // numbers are a sum over the very `FileEntry` list the sidebar is about to
        // draw, so they agree with the pane whether or not a conversion happened.
        self.harvest_stats(&key, &data);
        self.set_diff_content(Some(key), data);
        // Put the reader back on the line they were reading, for a same-oid
        // rebuild. Only when an anchor is actually pending: on a commit switch
        // the caller set diff_scroll_to before the content arrived and the render
        // preserves it across the in-flight load, so an unconditional write here
        // would destroy the very restore it exists to perform. take() runs either
        // way, so an anchor measured against a DIFFERENT oid than the one
        // installing here (selection can move without a load — see
        // `pending_anchor`'s doc comment) is dropped rather than left pending to
        // fire against a later install.
        if let Some((anchored, anchor)) = self.pending_anchor.take()
            && anchored == oid
        {
            let row = resolve_anchor(&anchor, &self.diff_lines, &self.diff_files);
            self.diff_scroll_to = Some(DiffScrollTo::Line(row));
            // stash_current_diff just wrote the OUTGOING top row into
            // scroll_memory, in the pre-rebuild coordinate system. Left there, it
            // would undo this on the next navigate-away-and-back — the anchor is
            // what makes that long-standing inconsistency reachable, so it is
            // this change's to fix.
            if let Some(mem) = self.scroll_memory.get_mut(&oid) {
                mem.diff_row = row;
            }
        }
    }

    /// Put a finished diff on screen — the one way any source does it: the foreground
    /// drain, the prefetch drain (`Arrival::Install`) and `load_selected_diff`'s
    /// synchronous cache hit.
    ///
    /// Re-keys it to current span state (`rekey_for_install`), supersedes every other
    /// in-flight load, installs it (`install_preferring_cache`), and marks colouring
    /// unsettled while `ensure_diff_highlighted` has yet to look at the diff (which also
    /// covers a pending highlight with an unchanged diff). That last step is for the prefetch
    /// band: an install can land after this frame's `ensure_diff_highlighted` (the
    /// prefetch drain runs after it, and a cache hit from input can too), and with the
    /// previous diff's `highlight_settled` still standing the band would dispatch in
    /// the same frame, before the new diff's colour pass has started.
    fn install(&mut self, key: &DiffCacheKey, mut data: DiffData) {
        let fresh = self.rekey_for_install(key, &mut data);
        self.diff_load_epoch.bump();
        self.install_preferring_cache(fresh, data);
        self.highlight_settled =
            settled_after_install(self.highlight_settled, self.diff_needs_highlight);
        self.egui_ctx.request_repaint();
    }

    /// Install a freshly computed diff, but prefer an already-available copy of the
    /// same key over the fresh one — the LIVE diff (a virtual-row reload recomputed
    /// identical content while it was on screen), or a cache entry (a neighbour
    /// prefetch warmed the same commit while the worker ran) — so its highlighting
    /// is reused instead of re-tokenized.
    fn install_preferring_cache(&mut self, key: DiffCacheKey, data: DiffData) {
        // The single point where a freshly computed diff becomes the displayed
        // one (a working-tree row never installs from the cache — load_selected_diff
        // gates that on the key being complete), so it is also where a working-tree
        // edit becomes visible to the stats column. Before the early return: an
        // unchanged key is exactly the "content did not move" case, and it must
        // still be recorded as seen.
        let counts = (CommitKind::of(key.oid).is_virtual()
            && counts_match(&key, self.diff_settings, self.drivers_fingerprint()))
        .then(|| diff::built_stats(&data))
        .flatten();
        sync_virtual_stats(
            &mut self.virtual_diff_content,
            &mut self.commit_stats,
            &key,
            counts,
        );
        // Same key ⇒ same content (real commits are oid+settings-keyed; the range row
        // carries an endpoint hash, the working-tree rows a diff hash), so keep the
        // on-screen copy — spans and
        // scroll position included — and just clear the loading state. Nothing
        // moved, so a pending anchor has nothing to correct; dropping it here
        // keeps consumption exhaustive rather than leaving one to fire later.
        // Belt-and-braces, not load-bearing: this path returns without ever
        // calling `apply_loaded_diff`, so an anchor left here would otherwise
        // sit dangling until some LATER same-oid install consumed it — the oid
        // tag alone can't catch that, since the oid would still match.
        if self.shows_current(&key) {
            self.end_wait(Some(&key));
            self.pending_anchor = None;
            reaper::dispose(data);
            return;
        }
        let data = match self.diff_cache.remove(&key) {
            Some(cached) => {
                reaper::dispose(data);
                cached
            }
            None => data,
        };
        self.apply_loaded_diff(key, data);
    }

    /// Enter — or stay in — the loading state, reporting into `progress`.
    ///
    /// The start instant is PRESERVED across a re-dispatch, because a burst of
    /// navigation is one wait to the reader: resetting it per dispatch would keep the
    /// placeholder from ever appearing while they arrow through cold history. The
    /// progress handle is replaced, the newest job being the one they are now waiting
    /// on. One field, so no part can be armed without the rest.
    ///
    /// `is_rebuild` is likewise rewritten on every dispatch and not just the first of a
    /// burst, so a load that changes character mid-flight is classified by its latest
    /// dispatch.
    fn arm_diff_load(
        &mut self,
        oid: git2::Oid,
        progress: Arc<DiffProgress>,
        is_rebuild: bool,
        adopted: bool,
    ) {
        match &mut self.diff_load {
            Some(state) => {
                state.progress = progress;
                state.is_rebuild = is_rebuild;
                state.oid = oid;
                state.adopted = adopted;
            }
            None => {
                self.diff_load = Some(DiffLoadState {
                    started: std::time::Instant::now(),
                    progress,
                    is_rebuild,
                    oid,
                    adopted,
                });
            }
        }
    }

    /// Spawn a diff-load worker for `oid`, arm the loading state, and bump the epoch so
    /// any in-flight worker (and any not-yet-applied result) is superseded. The previous
    /// diff stays on screen until the result lands or the load outlives the placeholder
    /// delay (see the render path). On thread-spawn failure, fall back to computing
    /// synchronously so the diff still loads (accepting the old UI-thread stall in that
    /// rare case).
    fn dispatch_diff_load(&mut self, key: DiffCacheKey, scope: RowScope, same_oid_rebuild: bool) {
        let epoch = self.diff_load_epoch.bump();
        // A worker for this exact key is already in flight — the user bounced back
        // to a commit whose load never finished. Don't stack an identical worker:
        // stay in the loading state and adopt the in-flight result when it lands
        // (the drain installs any arriving result the UI is `awaiting`, current
        // epoch or not; a worker that bailed pre-compute reports `data: None` and
        // the drain re-dispatches). The epoch bump above still supersedes workers
        // for OTHER keys.
        //
        // The running worker's own progress handle is adopted with it — which is why
        // `inflight_loads` holds one per key rather than being a bare set: a fresh
        // handle here would park the placeholder on "comparing trees" for a build
        // already most of the way through its files.
        if is_real_commit(key.oid)
            && let Some(running) = self.inflight_loads.get(&key).map(Arc::clone)
        {
            log::debug!("diff-load: adopt in-flight worker for {}", key.oid);
            self.arm_diff_load(key.oid, running, same_oid_rebuild, false);
            // The wait is on that worker now, not on a warm `load_selected_diff` kept.
            // Accepted rare case: a warm kept across a span-only key move is released
            // here. If that queued foreground worker then gives up before building and
            // the drain re-dispatches, `adopt_warm(current key)` misses the warm (it is
            // claimed under the old key) and the diff is built twice — accepted, because
            // `try_claim` never lets a foreground and a warm hold the same key.
            self.end_adoption(None);
            return;
        }
        // A prefetch warm is already building this key, and it is one worth waiting
        // for (`adopt_warm`: a single-blob row, where splitting the build gains
        // nothing). Adopting it marks it so the warm side delivers it the moment it
        // has it, uncoloured, rather than ranking it behind others — so no claim and
        // no foreground job here. The wait ends when the drain installs that result,
        // or, if the warm's claim goes without one, when the drain's fallback
        // (`adopted_warm_undelivered`) dispatches the foreground load after all.
        // Any other claim — a multi-delta warm, a cheap row — proceeds as below and
        // accepts the duplicate.
        //
        // The warm is claimed under the key it was dispatched with. A warm already
        // adopted for this diff (`load_selected_diff` keeps only that one) is asked for
        // under ITS key: a span-settings reload since then moved `key` in span fields
        // alone, `adopt_warm(key)` would miss the claim, and its result still installs,
        // re-keyed (`awaits`, `rekey_for_install`). Taken either way, so a claim that
        // has gone falls through to the foreground load with nothing left adopted.
        let warm = self.adopted_warm.take().unwrap_or_else(|| key.clone());
        if is_real_commit(key.oid) && adopt_warm(&self.inflight_diffs, &warm) {
            log::debug!(
                "diff-load: {} is already being built by a warm; waiting for it",
                key.oid
            );
            let progress = Arc::new(DiffProgress::default());
            self.arm_diff_load(key.oid, progress, same_oid_rebuild, true);
            self.adopted_warm = Some(warm);
            return;
        }
        let progress = Arc::new(DiffProgress::default());
        // Keep the previous diff on screen while the worker runs — don't clear the pane.
        // The render path only blanks to the "Loading diff…" placeholder once the load
        // outlives DIFF_PLACEHOLDER_DELAY, so a fast uncached load swaps straight to the
        // new diff without a blank / sidebar-collapse strobe.
        self.arm_diff_load(key.oid, Arc::clone(&progress), same_oid_rebuild, false);

        let oid = key.oid;
        // The job owns its inputs: paths and key are moved in (not cloned) — on the
        // common queued path the originals would otherwise be dropped unused. The
        // rare no-worker fallback re-resolves them instead. The repo handle is not
        // among them: the worker already owns one (see `ForegroundJob`).
        // Claim the key so a prefetch dispatched while this load runs skips it. The
        // reverse — loading a key a prefetch already claimed — still proceeds: the
        // user is waiting on THIS result now, and the prefetch may sit behind other
        // queue targets, so blocking on it would trade bounded duplicate work for
        // unbounded latency.
        let claim =
            InflightClaim::try_claim(&self.inflight_diffs, key.clone(), ClaimKind::Foreground);
        // For the inflight_loads tracking below — `key` itself moves into the worker.
        let tracked_key = is_real_commit(oid).then(|| key.clone());
        // Colour the new content before installing it, so a same-oid rebuild
        // swaps in already highlighted instead of flashing a few plain frames.
        // The pass bounds itself by ROWS — the landing screenful — not by the
        // clock; `PREHIGHLIGHT_CEILING` records why, and why two clock-bounded
        // versions failed first.
        //
        // A `None` highlighter is the startup window before the prewarm thread
        // lands, not an error: skip and behave exactly as before.
        //
        // Also gated on `self.span_settings.enabled`: `self.highlighter` outlives a
        // syntax-off toggle (the config-reload branch rebuilds and keeps it
        // whenever the theme changes too, regardless of the new `enabled`
        // value), so `same_oid_rebuild` alone is not sufficient — without this,
        // a same-oid rebuild with syntax off would still spend up to the full
        // budget tokenizing spans that `diff_row_job`, gated on the `syntax`
        // bool, never reads. That would break the "syntax off is cost-free"
        // promise every other highlight-dispatch site in this file keeps
        // (`ensure_diff_highlighted`'s early return, `dispatch_prefetch`'s own
        // `if self.span_settings.enabled` guard at its call site) and delay the swap
        // for nothing.
        let prehighlight = (same_oid_rebuild && self.span_settings.enabled)
            .then(|| self.highlighter.clone())
            .flatten()
            .map(|hl| PreHighlight {
                hl,
                anchor: self.pending_anchor.as_ref().map(|(_, a)| a.clone()),
                // Lines: the pass bounds itself by an index into `data.lines`.
                visible_rows: self.diff_viewport.lines(),
            });
        let job = DiffLoadJob {
            key,
            scope,
            epoch,
            current_epoch: self.diff_load_epoch.clone(),
            tx: self.diff_load_tx.clone(),
            ctx: self.egui_ctx.clone(),
            prehighlight,
            deps: self.diff_deps.clone(),
            progress: Arc::clone(&progress),
        };
        // Hand it to a worker that already owns a repo handle. The claim rides
        // along and is released when the job ends, panic included.
        // A failed send reports nothing: the synchronous fallback below either installs
        // the diff or clears `diff_load` itself. Reporting `None` under the current epoch
        // as well made the next drain's `None if current` arm stash and blank the pane
        // the fallback had just filled.
        let queued = self
            .foreground
            .as_ref()
            .is_some_and(|tx| tx.send(ForegroundJob::Diff(job, claim)).is_ok());
        if queued {
            // Track the worker so a bounce-back to this commit adopts it instead of
            // stacking a duplicate; the drain removes the entry when its (always
            // delivered) result arrives.
            if let Some(k) = tracked_key {
                self.inflight_loads.insert(k, progress);
            }
        } else {
            log::warn!("no foreground worker took the diff load; loading synchronously");
            // scope/key moved into the `DiffLoadJob`, which was dropped unrun; re-resolve them for the
            // synchronous fallback. Only this rare path needs a repo handle, so discover
            // it here rather than on every navigation.
            match Repository::discover(&self.repo_path) {
                Ok(repo) => {
                    let scope = self.row_scope(oid);
                    let data = build_or_load(
                        store_of(&self.diff_deps.store),
                        &repo,
                        &scope,
                        self.diff_settings,
                        // No progress sink: this path runs ON the frame loop, so
                        // nothing could paint a placeholder while it does.
                        BuildEnv::of(textconv_for(&self.diff_deps.textconv, self.diff_settings)),
                        None,
                    );
                    let key =
                        finalize_diff_key(self.diff_cache_key(oid), scope.source.kind(), &data);
                    self.install_preferring_cache(key, data);
                }
                // No repo and no worker — clear the just-armed loading state so the pane
                // doesn't stick on the placeholder; the previous diff stays on screen.
                Err(e) => {
                    log::warn!("diff-load fallback: repo discover failed: {e}");
                    self.end_wait(None);
                }
            }
        }
    }

    /// Run one write on a worker. The repo handle is not `Send`, so the worker
    /// re-discovers from the path, exactly like the diff-load worker.
    fn request_apply(&mut self, req: apply::ApplyRequest) {
        if self.apply_in_flight {
            return;
        }
        // Same reasoning as the oid fix (I1): `action_diff_opts`' contract is
        // that `context` follows the DISPLAYED diff, not the live toolbar
        // field — during an in-flight re-diff after a toolbar change the two
        // disagree. Take the settings the diff on screen was actually built
        // with; no key means no diff is on screen, so there is nothing to act on.
        let Some(settings) = self.current_diff_key.as_ref().map(|k| k.settings) else {
            return;
        };
        self.apply_in_flight = true;
        let repo_path = self.repo_path.clone();
        let tx = self.apply_tx.clone();
        let ctx = self.egui_ctx.clone();
        let panic_req = req.clone();
        let panic_tx = self.apply_tx.clone();
        let panic_ctx = self.egui_ctx.clone();
        let spawn = spawn_reporting(
            "gitkay-apply",
            "apply worker panicked; reporting the write as failed",
            move || {
                let outcome = match Repository::discover(&repo_path) {
                    Ok(repo) => apply::apply_request(&repo, &req, settings),
                    Err(e) => Err(apply::ApplyError::Git(e)),
                };
                let _ = tx.send(ApplyResult { req, outcome });
                ctx.request_repaint();
            },
            move || {
                let _ = panic_tx.send(ApplyResult {
                    req: panic_req,
                    outcome: Err(apply::ApplyError::Git(git2::Error::from_str(
                        "the write worker crashed",
                    ))),
                });
                panic_ctx.request_repaint();
            },
        );
        if spawn.is_err() {
            log::warn!("apply thread spawn failed");
            self.apply_in_flight = false;
            self.set_apply_status("Could not start the write".to_string(), true);
        }
    }

    /// Install finished writes: post the status message and, on success, refresh
    /// through the same debounced reload the git watcher arms. Every action
    /// rewrites `.git/index` — staging by construction, and a worktree revert
    /// because `git_apply` initialises and commits an index writer for the
    /// `WorkDir` location too — so the watcher fires as well and the two triggers
    /// coalesce into one reload. Arming it here is what makes the refresh prompt
    /// rather than dependent on the watcher's own latency.
    fn drain_apply_results(&mut self) {
        while let Ok(ApplyResult { req, outcome }) = self.apply_rx.try_recv() {
            self.apply_in_flight = false;
            let action = apply::ApplyAction::of(req.source.oid());
            let scope = if req.hunk.is_some() { "hunk" } else { "file" };
            match outcome {
                Ok(()) => self.set_apply_status(
                    format!("{} {scope}: {}", action.verb(), req.display_path()),
                    false,
                ),
                Err(e) => {
                    if let Some(raw) = e.detail() {
                        log::warn!("gitkay: {} {scope} failed: {raw}", action.verb());
                    }
                    self.set_apply_status(e.user_message(action, &req.display_path()), true);
                }
            }
            // EVERY outcome re-arms the reload, success and failure alike. Most
            // failures are refusals decided before anything was written, where the
            // reload is a cheap no-op — but not all of them are: `restore_binary`
            // writes the parent-side file before it removes the commit-side one, so
            // an IO error in between fails with the worktree already changed, and
            // left unarmed the pane would keep rendering pre-write content.
            //
            // The repaint is ours to schedule because `handle_git_reload` — which
            // wakes an armed reload — already ran earlier this frame. Usually the
            // `.git` watcher would cover it (every action rewrites `.git/index`),
            // but not for the binary blob restore: that only touches the worktree,
            // so nothing under `.git` changes and the watcher stays silent.
            //
            // No `load_selected_diff()` here: the armed reload dispatches a Rebuild
            // and `drain_history_results` already ends with one, so calling it now
            // would compute the same diff twice — and for a virtual row
            // (content-keyed, so the immediate call always misses the cache) that
            // means two full `get_diff_data` runs plus a re-flash of the pane.
            self.reload_armed_at = Some(std::time::Instant::now());
            self.egui_ctx.request_repaint_after(RELOAD_DEBOUNCE);
        }
    }

    /// Post a line to the write status overlay, stamped now. One place so the
    /// "posted at" instant the fade reads cannot drift between call sites.
    fn set_apply_status(&mut self, text: String, is_error: bool) {
        self.apply_status = Some((text, is_error, std::time::Instant::now()));
    }

    /// The write status message: a small overlay at the bottom-left of the diff
    /// panel. NOT in the diff toolbar — that is revealed only while the pointer is
    /// in the panel's top strip, so a message parked there would go unseen.
    /// Successes fade; errors stay until the next action.
    ///
    /// Non-interactable, matching the file-list path tooltip's `Area` (see its
    /// comment above): an interactable overlay wins the hit-test over the
    /// diff's `ScrollArea` beneath it, so the panel would silently stop
    /// scrolling with the pointer parked here — errors persist indefinitely,
    /// so that dead zone could last as long as the message is showing.
    fn show_apply_status(&mut self, panel_rect: egui::Rect, ctx: &egui::Context) {
        const FADE: std::time::Duration = std::time::Duration::from_secs(3);
        // The two `Copy` fields first, and the expiry mutation with them — so the
        // message itself is only ever *borrowed* below. This runs every frame the
        // overlay is up, and an error stays until the next action, so cloning the
        // string here would be an unbounded per-frame allocation for a value
        // nothing mutates.
        let Some(&(_, is_error, posted)) = self.apply_status.as_ref() else {
            return;
        };
        if !is_error {
            let elapsed = posted.elapsed();
            if elapsed >= FADE {
                self.apply_status = None;
                return;
            }
            ctx.request_repaint_after(FADE.saturating_sub(elapsed));
        }
        // The `&mut self` write is behind us, so a shared borrow reaches the label.
        let Some((text, ..)) = &self.apply_status else {
            return;
        };
        let pos = egui::pos2(panel_rect.min.x + 8.0, panel_rect.max.y - 30.0);
        egui::Area::new(egui::Id::unique("apply_status"))
            .order(egui::Order::Foreground)
            .interactable(false)
            .fixed_pos(pos)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    let color = if is_error { RED } else { TEXT };
                    // Never wrap, for the same reason as the file-list path tooltip:
                    // a bare Area reports a tiny available_width, so the default wrap
                    // shreds the message into an unreadable one-word-per-line column.
                    // Extend keeps it at its natural width on a single line.
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(text)
                                .font(self.fonts.font_id(Role::Ui))
                                .color(color),
                        )
                        .extend(),
                    );
                });
            });
    }

    /// Mark the current diff as needing (re)highlighting and bump the generation
    /// so any in-flight worker's already-queued results for the previous
    /// diff/theme are dropped by the drain instead of landing on the new diff.
    fn invalidate_diff_highlight(&mut self) {
        self.diff_needs_highlight = true;
        self.diff_generation.bump();
    }

    /// Build the highlighter on first use and (re)highlight the current diff if
    /// it changed. Tokenization always runs on a background thread (the diff
    /// renders plain until the worker's spans arrive), because the FIRST time
    /// syntect tokenizes a given language it compiles that language's regexes
    /// (~0.5s with the fancy-regex backend) — doing that on the UI thread froze
    /// the window on commit selection. Cheap to call every frame: a no-op once
    /// `diff_needs_highlight` is cleared.
    fn ensure_diff_highlighted(&mut self, ctx: &egui::Context) {
        if !self.diff_needs_highlight {
            return;
        }
        // Colouring has settled unless this call starts a pass — asserted HERE, ahead of
        // every branch below, because each of them is a way of not starting one (syntax
        // off, no diff, no highlighter yet, nothing left to colour) and the previous
        // diff's answer is not one of them. The spawn writes `false` back.
        self.highlight_settled = true;
        // Syntax off ⇒ the original flat render path is used; never build the
        // highlighter or tokenize (keeps the disabled mode cost-free).
        if !self.span_settings.enabled {
            self.diff_needs_highlight = false;
            return;
        }
        if self.highlighter.is_none() {
            match self
                .prewarm_rx
                .as_ref()
                .map(std::sync::mpsc::Receiver::try_recv)
            {
                // Prewarmed highlighter ready: install it, re-deriving the palette
                // for the current theme (it may have changed since startup) — this
                // reuses the warm SyntaxSet.
                Some(Ok(prewarmed)) => {
                    self.highlighter = Some(Arc::new(prewarmed.reconfigured(
                        self.span_settings.theme,
                        self.span_settings.diff_bg,
                        &self.span_settings.languages,
                    )));
                    self.prewarm_rx = None;
                }
                // Still building off-thread: render plain this frame and retry —
                // leave diff_needs_highlight set. The prewarm thread has no Context to
                // wake us (it starts in main(), before the window exists), so poll;
                // this only runs during the brief warm-up window.
                Some(Err(mpsc::TryRecvError::Empty)) => {
                    ctx.request_repaint_after(POLL_TICK);
                    return;
                }
                // No prewarm (syntax toggled on mid-session) or the thread died:
                // build synchronously, as before.
                Some(Err(mpsc::TryRecvError::Disconnected)) | None => {
                    self.prewarm_rx = None;
                    let t = std::time::Instant::now();
                    let hl = Highlighter::new(
                        self.span_settings.theme,
                        self.span_settings.diff_bg,
                        &self.span_settings.languages,
                    );
                    log::debug!("perf: built highlighter (sync fallback) {:?}", t.elapsed());
                    self.highlighter = Some(Arc::new(hl));
                }
            }
        }
        let Some(hl) = &self.highlighter else {
            return;
        };
        self.diff_needs_highlight = false;
        // Bump the generation so any worker started for a previous diff/theme
        // bails early and its result is discarded on arrival.
        let generation = self.diff_generation.bump();

        if self.diff_lines.is_empty() {
            self.highlight_priority = None;
            return;
        }
        // Which files still hold an uncoloured code line — and, in passing, whether any
        // do. A diff restored from the cache (or warmed by prefetch) already carries its
        // spans and yields an empty list, so there is nothing to spawn for; that is the
        // common path on every revisit of a cached commit.
        //
        // Computed HERE rather than in the worker, which is where it used to live: the
        // spans it is derived from no longer travel with the rows, and this is the one
        // side that has them. It costs nothing new — the same scan already ran here as
        // `diff_fully_highlighted`, and it now answers with the file list instead of a
        // bool the worker had to rediscover.
        let t_pending = std::time::Instant::now();
        let pending = pending_files(&self.diff_lines, &self.diff_spans, &self.diff_files);
        let scan = t_pending.elapsed();
        if scan > DIFF_INSTALL_SLOW {
            // Bounded by the FILES on an uncoloured diff (each stops at its first
            // uncoloured code row) and by the lines on a coloured one, so a slow scan
            // here says which of the two the diff is — worth knowing before blaming the
            // install beside it.
            log::debug!(
                "perf: pending-file scan {scan:?} over {} lines, {} files",
                self.diff_lines.len(),
                self.diff_files.len()
            );
        }
        if pending.is_empty() {
            self.highlight_priority = None;
            return;
        }
        log::debug!(
            "perf: async highlight spawned ({} lines)",
            self.diff_lines.len()
        );
        // A pass is about to run: the band stands aside until it reports back.
        self.highlight_settled = false;
        // Tokenize off-thread, file-by-file, prioritising the files the render
        // marks visible. The diff is already shown plain.
        // Seed the window with where the view IS (or is about to be), not zeros.
        // A zeroed window makes `pick_file` choose file 0 regardless, and the
        // worker only corrects itself a whole chunk later — ~128ms of colouring
        // the wrong end of the diff on a loaded machine, which is precisely the
        // unstyled flash a cache hit of a part-highlighted diff shows. Everything
        // needed is already here: prefer a pending `diff_scroll_to` (a same-oid
        // rebuild's anchor, or a commit switch's restore, so where the view is
        // about to land) over the live top row.
        // Both in LINES — `VisibleRange::window` resolves them through
        // `file_line_starts`, which is indexed by line.
        let top = self.pane_top_line(true);
        let rows = top..top + self.diff_viewport.lines().max(1);
        let priority = Arc::new(VisibleRange {
            lo: AtomicUsize::new(0),
            hi: AtomicUsize::new(0),
            page_lo: AtomicUsize::new(0),
            page_hi: AtomicUsize::new(0),
        });
        let window = VisibleRange::window(&self.file_line_starts, rows);
        // Where the UI-thread fallback starts, should it come to that.
        let first_file = window.lo;
        priority.store(window);
        self.highlight_priority = Some(Arc::clone(&priority));
        // The hand-off: two refcount bumps and the pending list, whatever the diff's
        // size. The worker reads the rows while the UI writes spans, and those spans
        // live BESIDE the rows rather than inside them, so there is nothing to race and
        // nothing to copy. This used to hand over a clone of the whole diff — 12.02s of
        // a 12.07s frame at 76.5M lines, with the window already painted.
        let job = HighlightJob {
            hl: Arc::clone(hl),
            lines: Arc::clone(&self.diff_lines),
            files: Arc::clone(&self.diff_files),
            pending,
            generation,
            current_gen: self.diff_generation.clone(),
            priority,
            tx: self.highlight_tx.clone(),
            ctx: ctx.clone(),
            submitted: std::time::Instant::now(),
        };
        // The highlight thread when it is there; a thread of this pass's own when it is
        // not (the path that existed before the service); the frame loop last.
        let job = match &self.highlight_service {
            Some(service) => match service.submit_pass(job) {
                Ok(()) => return,
                Err(job) => {
                    log::warn!("highlight thread gone; this pass gets a thread of its own");
                    self.highlight_service = None;
                    *job
                }
            },
            None => job,
        };
        // `Builder::spawn` returns Err on thread exhaustion (vs `spawn`, which
        // panics). On failure, colour what a frame loop's budget reaches, synchronously,
        // so the view in front of the reader is not left plain.
        // Contain a syntect panic to this one diff (as the prefetch worker does): without
        // this a bad grammar/line would kill the highlight thread and leave every later
        // diff plain for the rest of the session.
        if pass_thread_refused()
            || spawn_guarded(
                "gitkay-highlight-pass",
                "highlight thread panicked",
                move || {
                    highlight_worker(job);
                },
            )
            .is_err()
        {
            log::warn!("highlight thread spawn failed; highlighting on the UI thread");
            self.highlight_priority = None;
            // Bounded to a frame loop's budget, from the file in view; what it does not
            // reach is left pending for a later pass — see `highlight_on_frame_loop`.
            let pass = highlight_on_frame_loop(
                &self.diff_lines,
                &mut self.diff_spans,
                &self.diff_files,
                hl,
                first_file,
            );
            log::debug!(
                "highlight: UI-thread pass from file {first_file}: {} lines, {:?}",
                pass.coloured,
                pass.stopped
            );
            // Done, synchronously — nothing will report for this pass, so say so here or
            // the band waits on a worker that was never created.
            self.highlight_settled = true;
        }
    }

    /// Is the pane still waiting for its FIRST diff?
    ///
    /// While it is, speculative work stands down. Both pools are sized to fill the
    /// machine — eight stats workers, eight prefetch — and neither has any thread
    /// priority, so at startup they race the one diff the reader is actually looking
    /// at: measured on a 67k-commit repo, eight stats jobs at 1.2–1.4s each and a
    /// 63-row prefetch band, alongside a foreground diff that took 997ms. Waiting
    /// costs the band nothing, since it is warm long before anyone can scroll to it.
    ///
    /// Only ever true at startup: `current_diff_key` is `Some` from the first
    /// install onward, so this stops gating anything the moment a diff exists.
    ///
    /// `startup_diff` is half the answer and is easy to leave out — the first frame
    /// deliberately paints the commit list BEFORE dispatching any diff
    /// (`StartupDiff::NeedsPaint`), so on that frame no load has started and a check
    /// on `diff_load` alone reads as "nothing is loading". Measured with
    /// only that half: the prefetch band waited correctly while eight stats jobs went
    /// out on the first frame and finished at 631–700ms, straddling the 692ms diff
    /// they were supposed to yield to.
    ///
    /// Both halves release on failure rather than sticking: a failed load clears
    /// `diff_load`, and `StartupDiff` reaches `Done` whether or not a diff
    /// arrived — including when there are no commits to load one for.
    const fn awaiting_first_diff(&self) -> bool {
        self.current_diff_key.is_none()
            && (self.diff_load.is_some() || !matches!(self.startup_diff, StartupDiff::Done))
    }

    /// Queue the commit-list rows still needing numbers onto the shared pool.
    ///
    /// No longer a batch on a dedicated thread. That shape put every row of a screenful
    /// through one worker in series and gated re-dispatch until the whole batch landed,
    /// so a single large commit blanked the numbers of every smaller commit behind it
    /// and kept them blank while you scrolled past. As jobs in the shared queue they
    /// run `prefetch_worker_count()`-wide, ahead of every speculative diff, and a slow
    /// row costs one worker.
    ///
    /// Called every frame, so it compares before it builds: `stats_targets` is a hash
    /// lookup per row in the range, while `row_scope` clones a pathspec per row and the
    /// submission allocates a job queue. On a settled view the comparison matches and
    /// none of the second group happens.
    ///
    /// On a MOVING view it does, every frame the visible row set changes — and that is
    /// deliberate, not an oversight. The list changed because rows the user is now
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
    /// routes (`stats_inflight` as a batch gate, and a `stats_submitted` left uncleared
    /// across an invalidation), which is why the comparison against a freshly built list
    /// is the gate: it cannot be stale, because it is recomputed from the state it gates
    /// on.
    fn dispatch_commit_stats(&mut self, ctx: &egui::Context) {
        if !self.commit_list_cfg.any() {
            return;
        }
        let want = if self.commit_list_cfg.line_count {
            StatsWant::FilesAndLines
        } else {
            StatsWant::FilesOnly
        };
        // A virtual row whose own diff is loading gets its numbers from that diff.
        let supplied_by_pane = self
            .diff_load
            .as_ref()
            .map(|load| load.oid)
            .filter(|oid| CommitKind::of(*oid).is_virtual());
        // Visible rows first, the band only once those are all known — the column fills
        // where the user is looking before it warms where they might scroll.
        let targets = {
            let visible = stats_targets(
                &self.commits,
                self.commit_view_range.clone(),
                &self.commit_stats,
                want,
                supplied_by_pane,
            );
            if visible.is_empty() {
                stats_targets(
                    &self.commits,
                    warm_band(&self.commit_view_range),
                    &self.commit_stats,
                    want,
                    supplied_by_pane,
                )
            } else {
                visible
            }
        };
        if targets == self.stats_submitted {
            return; // nothing has changed since the pool was last handed this list
        }
        let epoch = self.stats_epoch.current();
        let jobs: VecDeque<StatsJob> = targets
            .iter()
            .map(|&oid| StatsJob {
                scope: self.row_scope(oid),
                settings: self.diff_settings,
                want,
                epoch,
            })
            .collect();
        self.stats_submitted = targets;
        self.ensure_prefetch_pool(ctx).submit_stats(jobs);
    }

    /// Install finished stats. A result queued before an invalidation is dropped: the
    /// question it answers has changed.
    ///
    /// The map write goes through `install_stats_result` rather than a bare insert so a
    /// failure can never clobber a success — with per-row jobs each oid reports once,
    /// but a re-dispatch after `handle_git_reload` retries a failed row can put two
    /// results in flight for it.
    fn drain_commit_stats(&mut self) {
        let landed: Vec<StatsResult> = self.stats_rx.try_iter().collect();
        let want = if self.commit_list_cfg.line_count {
            StatsWant::FilesAndLines
        } else {
            StatsWant::FilesOnly
        };
        drain_stats_results(
            &mut self.commit_stats,
            &mut self.stats_submitted,
            &self.stats_epoch,
            want,
            landed,
        );
    }

    /// Drop every cached stat, because the question they answer changed.
    ///
    /// Also clears what the pool still has queued, and the record of what was last
    /// submitted — otherwise the next dispatch would compare against a stale list, find
    /// it unchanged, and never re-queue. A row already being computed has its claim
    /// released on its own and its result discarded by the epoch check — and that
    /// discard clears `stats_submitted` again (`drain_stats_results`), because the
    /// coordinator refused the row's fresh job as busy while the old one ran.
    ///
    /// The steps live in `invalidate_stats_state` so the regression test drives the real
    /// thing rather than a copy.
    fn invalidate_commit_stats(&mut self) {
        invalidate_stats_state(
            &mut self.commit_stats,
            &mut self.stats_submitted,
            &self.stats_epoch,
        );
        if let Some(pool) = &self.prefetch_pool {
            pool.clear_stats();
        }
    }

    /// Drop the cached stats iff the settings change that just landed is one the
    /// counts depend on (`stats_relevant`). Both places `diff_settings` moves —
    /// the toolbar mutating it in place, a config reload assigning it — owe this
    /// comparison, and neither may guess at it: the toolbar's `+`/`-` buttons
    /// change `context` on nearly every click, and blanking the column for that
    /// would recompute a screenful of diffs for numbers that cannot have moved.
    ///
    /// The `before` capture stays at the call site, since only the caller knows
    /// where its own snapshot has to be taken.
    fn invalidate_stats_if_counts_changed(&mut self, before: DiffSettings) {
        if stats_relevant(before) != stats_relevant(self.diff_settings) {
            self.invalidate_commit_stats();
        }
    }

    /// Spawn the background prefetch pool over the rows in (and a full window past)
    /// the visible range — nearest-first, tiered by `WarmDepth`, bounded by
    /// `Coordinator::line_budget` — skipping anything already cached or being computed
    /// by another worker.
    ///
    /// Best-effort throughout: a spawn failure just means a smaller pool, and no
    /// highlighter just means every row warms `DiffOnly`.
    fn dispatch_prefetch(&mut self, ctx: &egui::Context) {
        let Some(sel) = self.selected else {
            log::debug!("prefetch: skip — no commit selected");
            return;
        };
        // Each target carries its own pathspec, so --follow prefetches a pre-rename
        // commit under its old name (not the global path) — matching the single diff
        // path load_selected_diff would use, so the oid-keyed cache can't be poisoned
        // by a wrong-path prefetch.
        let view = self.commit_view_range.clone();
        let targets: VecDeque<PrefetchTarget> = {
            // Also drop targets some worker is already computing — their results
            // arrive regardless (the workers re-check at claim time; this filter is
            // just the early cut).
            let inflight = lock_inflight(&self.inflight_diffs);
            prefetch_targets(&self.commits, sel, &view)
                .into_iter()
                .map(|(oid, depth, row)| PrefetchTarget {
                    probed: None,
                    key: self.diff_cache_key(oid),
                    scope: self.row_scope(oid),
                    depth,
                    row,
                })
                .filter(|t| {
                    !self.diff_cache.contains(&t.key)
                        && self.current_diff_key.as_ref() != Some(&t.key)
                        && !inflight.contains_key(&t.key)
                })
                .collect()
        };
        // Recorded even when nothing needs warming: the band IS covered, so re-aiming
        // should wait until the view has moved off it, like any other dispatch.
        self.prefetched_view = view;
        if targets.is_empty() {
            log::debug!("prefetch: skip — band already cached (or empty)");
            return;
        }
        log::debug!(
            "prefetch: dispatched {} rows around commit #{sel}",
            targets.len()
        );
        let hl = self.highlighter.clone();
        // Hands the band to the pool that already exists, replacing whatever it was
        // working through. No threads are created here — that is the whole point: the
        // previous shape spawned a pool per dispatch, and overlapping dispatches
        // stacked pools until they were fighting each other for the CPU.
        self.ensure_prefetch_pool(ctx).submit(targets, hl);
    }

    /// The prefetch pool, started on first use.
    ///
    /// Lazy rather than built in `new()` because startup is latency-critical and a
    /// pool with nothing to do is pure cost on that path; by the time the first diff
    /// has settled the window is long since up.
    fn ensure_prefetch_pool(&mut self, ctx: &egui::Context) -> &PoolHandle {
        self.prefetch_pool.get_or_insert_with(|| {
            spawn_prefetch_pool(
                &self.repo_path,
                self.prefetch_budget,
                Arc::clone(&self.inflight_diffs),
                &self.prefetch_tx,
                &self.stats_tx,
                ctx,
                &self.diff_deps,
            )
        })
    }

    /// Spawn a background history load (lazy-load extension or watcher rebuild) —
    /// the walk costs a `find_commit` per commit (and per-commit tree diffs under a
    /// path filter), far too slow for the frame loop on a long-loaded history. A new
    /// dispatch supersedes any in-flight one via `history_epoch`; the result lands in
    /// `drain_history_results`. On thread-spawn failure the worker runs inline so the
    /// feature still works (accepting the UI stall).
    fn dispatch_history_load(&mut self, kind: HistoryJobKind) {
        let epoch = self.history_epoch.bump();
        self.history_inflight = true;
        // This supersedes a reveal's load as surely as any other, so the reveal goes
        // back to waiting, and runs again against whatever this one brings.
        // `reveal_unloaded_sha` marks its own dispatch after this returns.
        self.reveal_walk = None;
        if matches!(
            self.sha_reveal,
            Some(ShaReveal::Searching | ShaReveal::Retrying)
        ) {
            self.sha_reveal = Some(ShaReveal::Queued);
        }
        // `kind` now carries a Vec (Hydrate's page), so the job builder clones it
        // rather than copying — the sync fallback below builds a second job.
        let make_job = |kind: HistoryJobKind| HistoryJob {
            scope: self.scope.clone(),
            kind,
            epoch,
            current_epoch: self.history_epoch.clone(),
            tx: self.history_load_tx.clone(),
            ctx: self.egui_ctx.clone(),
        };
        // A panic must still deliver a result (`load: None`), or
        // `history_inflight` sticks and the extension is dead for the session.
        let on_panic = {
            let (tx, ctx) = (self.history_load_tx.clone(), self.egui_ctx.clone());
            move || {
                let _ = tx.send(HistoryResult { epoch, load: None });
                ctx.request_repaint();
            }
        };
        let queued = self.foreground.as_ref().is_some_and(|tx| {
            tx.send(ForegroundJob::History(make_job(kind.clone())))
                .inspect_err(|_| on_panic())
                .is_ok()
        });
        if !queued {
            // Run the worker inline (accepting the UI stall): its result flows
            // through the channel into drain_history_results exactly like the
            // async path's, so the install/re-anchor logic stays in one place
            // and the incremental Extend resume still applies.
            log::warn!("no foreground worker took the history load; loading synchronously");
            run_foreground_job(
                Repository::discover(&self.repo_path).ok().as_ref(),
                ForegroundJob::History(make_job(kind)),
            );
        }
    }

    /// Ask a foreground worker to re-read the repo's textconv drivers.
    ///
    /// Dispatched by the `.git` reload, right after `Textconv::invalidate` drops the
    /// map: the change that matters — the reader having edited a `diff.<name>.textconv`
    /// to fix a file stuck on `Binary files … differ` — is only ever REPORTED by a
    /// re-resolution, and on a settled view of a clean worktree nothing else performs
    /// one. Silently skipped when there is no worker: the fallback is the old
    /// behaviour, where the next build to need the map resolves it.
    fn dispatch_driver_resolve(&self, ctx: &egui::Context) {
        if let Some(tx) = &self.foreground {
            let job =
                ForegroundJob::ResolveDrivers(Arc::clone(&self.diff_deps.textconv), ctx.clone());
            let _dropped = tx.send(job);
        }
    }

    /// Install a finished background history load: append an extension tail
    /// incrementally (`append_commits` — O(tail), no full relayout on the frame
    /// loop), or swap in a rebuilt list whose derived state the worker already
    /// computed. Results superseded by a newer dispatch are dropped.
    fn drain_history_results(&mut self) {
        while let Ok(result) = self.history_load_rx.try_recv() {
            if !self.history_epoch.is_current(result.epoch) {
                // Superseded; the newer dispatch is still in flight. Logged: the
                // walk this result came from was wasted work.
                log::debug!("history-load: drop superseded result");
                continue;
            }
            self.history_inflight = false;
            // Every result that lands ends a pending reveal: its own result brings
            // the match or the miss, and any other load leaves it to look again.
            let mut reveal = self.sha_reveal.take();
            // The prefix this result was walked for, when it is the reveal's own.
            let walk = self.reveal_walk.take();
            // A failed load, or a rebuild in place of the page the reveal asked for
            // (its walk no longer lined up), brought it nothing to select.
            let rebuilt = matches!(result.load, Some(HistoryLoad::Rebuild { .. }));
            let lost = rebuilt || result.load.is_none();
            // A failed worker (logged there) leaves the commit list alone — a
            // scroll re-triggers the extension — but the diff refresh below still
            // has to run. The reload `drain_apply_results` armed is the ONLY
            // post-write refresh, and it is spent by the time we get here, so
            // returning early would strand the pane on pre-write content with
            // nothing left to re-arm it: the reverted file would keep reading as
            // changed, and clicking Revert again would then fail with "no longer
            // matches that commit".
            match result.load {
                None => {}
                Some(HistoryLoad::Missed(miss)) => {
                    // Only the reveal that is still waiting on it gets to say so; a
                    // miss for text since retyped is nobody's answer. Unless the text
                    // only grew: a walk kept across the keystrokes that typed more of
                    // its hash found no commit with the shorter prefix, so none has
                    // the longer one either, absent or within the cap alike.
                    let answers = match reveal {
                        Some(ShaReveal::Searching | ShaReveal::Retrying) => true,
                        Some(ShaReveal::Queued) => walk.as_deref().is_some_and(|w| {
                            sha_query(&self.search_text.to_lowercase())
                                .is_some_and(|q| q.starts_with(w))
                        }),
                        Some(ShaReveal::Missed(_)) | None => false,
                    };
                    if answers {
                        self.record_miss(miss);
                        reveal = self.sha_reveal;
                    }
                }
                Some(HistoryLoad::Extend { new, max_new }) => {
                    let requested = real_commit_count(&self.commits) + max_new;
                    self.append_commits(new, requested);
                }
                Some(HistoryLoad::Rebuild {
                    commits,
                    count,
                    derived,
                    oids,
                    tip,
                }) => {
                    // A rebuild is a newer view of the repo than the startup walk,
                    // which was begun in `main()` before the window existed — so it
                    // retires it. Without this, a commit made while a 1.6s walk is
                    // still running lands as a rebuild and is then overwritten by
                    // that walk's pre-commit history: the two paths share no epoch,
                    // so nothing supersedes it, and nothing re-arms a reload either.
                    // Clearing `history_is_provisional` here for the same reason —
                    // this list is real, and only ever cleared by an install that
                    // this path does not go through.
                    self.pending_history = None;
                    self.pending_provisional = None;
                    self.history_is_provisional = false;
                    // A new history may hold what the old one lacked.
                    self.absent_prefix = None;
                    let previous_oid = self.selected_oid();
                    let previous_index = self.selected;
                    self.commits = commits;
                    // Assigned, not merged: the rebuilt rows and the cached oids
                    // must describe the same walk, and a `None` here (reflog, path
                    // filter) means this scope has no cacheable prefix — keeping an
                    // older list would leave `next_history_page` serving pages for
                    // a history nobody is looking at.
                    self.history_oids = oids;
                    self.install_derived(*derived);
                    self.refresh_scope_notice(&tip);
                    self.finish_resync(count, None, previous_oid, previous_index);
                }
            }
            // Refresh the displayed diff: after a rebuild the selected row may
            // mean something else (rewritten history, changed virtual rows); after
            // a pure append the current-key check makes this a no-op.
            self.load_selected_diff();
            // After the refresh, so a revealed match's diff waits out the search
            // debounce like any other keystroke's.
            match reveal {
                Some(reveal @ (ShaReveal::Queued | ShaReveal::Searching | ShaReveal::Retrying)) => {
                    self.finish_reveal(reveal, lost);
                }
                Some(missed @ ShaReveal::Missed(miss)) => {
                    if !self.search_matches.is_empty() {
                        // The query matches a loaded row now, so the miss is no longer
                        // true. A rebuild that loaded the commit gets the reveal's
                        // jump; an extension only adds rows below, and does not move
                        // the reader.
                        if rebuilt {
                            self.search_cursor = 0;
                            self.jump_to_current_match_deferred();
                        }
                    } else if rebuilt && miss == SeekMiss::Absent {
                        // An absent hash may be among the new commits.
                        self.reveal_unloaded_sha();
                    } else {
                        // Still the answer. An extension or a failed load changes no
                        // history; a capped answer survives a rebuild because new
                        // commits almost never move it, and asking again would walk
                        // up to the cap on every `.git` change.
                        self.sha_reveal = Some(missed);
                    }
                }
                // Nothing was pending, but a rebuild installs a new history, as
                // `install_startup_history` does. A hash typed before the real list
                // arrived was not looked for yet: a watcher rebuild can retire the
                // startup walk, so `install_startup_history` never runs to look for
                // it.
                None if rebuilt => self.reveal_unloaded_sha(),
                None => {}
            }
        }
    }

    /// Recompute the scope notice for the commit list just installed, and log it when
    /// it changes — so the terminal says it once per situation rather than once per
    /// watcher reload, and says exactly what the window says.
    ///
    /// Called from the two places a whole REAL list is installed (the startup install
    /// and the rebuild), never for the provisional one: that list is an approximation
    /// of a walk still running, so its emptiness means "not yet", not "nothing
    /// matched". An append cannot reach a notice either — every case here is about
    /// rows being absent, and an append only adds.
    fn refresh_scope_notice(&mut self, tip: &TipPaths) {
        let notice = scope_notice(&self.scope, &self.commits, tip);
        if notice != self.scope_notice {
            if let Some(n) = &notice {
                log::warn!("{}", n.text);
            }
            self.scope_notice = notice;
        }
    }

    /// Install a `DerivedHistory` for the current `self.commits` — the one place
    /// the four derived fields and the layout resume state change together.
    fn install_derived(&mut self, derived: DerivedHistory) {
        self.graph_rows = derived.graph_rows;
        self.graph_max_cols = derived.graph_max_cols;
        self.commit_index_by_oid = derived.commit_index_by_oid;
        self.first_child_of = derived.first_child_of;
        self.graph_layout_state = derived.layout_state;
    }

    /// Append `new` rows and extend the derived state incrementally — resume the
    /// graph layout from the stored end-of-list state, extend the lookup maps and
    /// search matches, leave the selection untouched (a pure append moves no row,
    /// so scroll and selection stay put). O(tail) except the branch-highlight
    /// recompute. Falls back to a full `resync_commits` when the resume would be
    /// unsound: a previously out-of-scope merge parent landing in this tail gives
    /// its (already laid-out) merge row a diagonal only a relayout can add.
    fn append_commits(&mut self, new: Vec<CommitInfo>, requested: usize) {
        if self.graph_layout_state.resume_unsound_for(&new) {
            let previous_oid = self.selected_oid();
            let previous_index = self.selected;
            self.commits.extend(new);
            self.resync_commits(requested, None, previous_oid, previous_index);
            return;
        }

        let base = self.commits.len();
        // The tail's own oids are the correct in-scope set: the walk is
        // topological, so a tail commit's parent is never in the prefix (see
        // layout_graph_rows).
        let tail_oids: HashSet<git2::Oid> = new.iter().map(|c| c.oid).collect();
        let rows = layout_graph_rows(
            &new,
            |oid| tail_oids.contains(oid),
            &mut self.graph_layout_state,
        );
        self.graph_max_cols = self
            .graph_max_cols
            .max(rows.iter().map(|r| r.num_cols).max().unwrap_or(1));
        self.graph_rows.extend(rows);
        extend_commit_indexes(
            &mut self.commit_index_by_oid,
            &mut self.first_child_of,
            &new,
            base,
        );
        // Appending can only add matches, so extend instead of rescanning (the
        // cursor stays valid — no match moved or vanished).
        if !self.search_text.is_empty() {
            let q = self.search_text.to_lowercase();
            self.search_matches.extend(
                new.iter()
                    .enumerate()
                    .filter(|(_, c)| commit_matches(c, &q))
                    .map(|(j, _)| base + j),
            );
        }
        self.commits.extend(new);
        self.all_loaded = real_commit_count(&self.commits) < requested;
        // The tail can extend the selected branch's ancestry — recompute the
        // highlight through the same path a selection takes (mirroring
        // finish_resync, including its select-row-0 fallback).
        if let Some(sel) = self.selected {
            self.set_selected(sel);
        } else if !self.commits.is_empty() {
            self.set_selected(0);
        }
    }

    /// Rebuild everything derived from a freshly-(re)assigned `self.commits` (on
    /// the UI thread — the watcher-reload path gets its derive from the worker and
    /// calls `install_derived` + `finish_resync` directly), then restore the
    /// selection. Used by `append_commits`' relayout fallback.
    fn resync_commits(
        &mut self,
        count: usize,
        preferred_oid: Option<git2::Oid>,
        previous_oid: Option<git2::Oid>,
        previous_index: Option<usize>,
    ) {
        let derived = derive_from_commits(&self.commits);
        self.install_derived(derived);
        self.finish_resync(count, preferred_oid, previous_oid, previous_index);
    }

    /// The non-derive tail of a resync: the `all_loaded` flag (vs the requested
    /// `count`), search matches, and the restored selection + branch highlight.
    /// Selection re-anchors to `preferred_oid`, else the previously-selected
    /// commit (by oid for normal history; by index for reflog, where oids
    /// repeat), else row 0. Requires the derived state for the current
    /// `self.commits` to be installed already.
    fn finish_resync(
        &mut self,
        count: usize,
        preferred_oid: Option<git2::Oid>,
        previous_oid: Option<git2::Oid>,
        previous_index: Option<usize>,
    ) {
        // `count` budgets real commits; compare against the real count so the virtual
        // rows don't make a fully-loaded history read as "more available".
        self.all_loaded = real_commit_count(&self.commits) < count;
        self.refresh_search_matches();

        // Reflog entries routinely share oids (reset-and-back, amends), so restoring
        // selection by oid would snap to the first match (the wrong @{n}); keep the
        // position instead. An explicit target (preferred_oid) still wins.
        self.selected = if self.scope.reflog && preferred_oid.is_none() {
            previous_index
                .filter(|&i| i < self.commits.len())
                .or_else(|| (!self.commits.is_empty()).then_some(0))
        } else {
            preferred_oid
                .or(previous_oid)
                .and_then(|oid| self.commit_index_by_oid.get(&oid).copied())
                .or_else(|| (!self.commits.is_empty()).then_some(0))
        };

        if let Some(sel) = self.selected {
            self.set_selected(sel);
        } else {
            self.branch_highlight.clear();
        }
    }

    /// Select an already-loaded commit at `idx` and load its diff — no history
    /// reload / graph relayout (that's only needed to jump to a not-yet-loaded
    /// commit). The caller sets `graph_scroll_to` itself when it also needs to
    /// bring the row into view. The diff and file list open at the commit's
    /// remembered scroll position — the top for one not visited this session
    /// (`load_selected_diff` queues the restore).
    fn select_loaded(&mut self, idx: usize) {
        self.set_selected(idx);
        self.load_selected_diff();
    }

    /// Recompute everything the file-list layout decides: the cached sidebar rows,
    /// the order the pane's patch bodies are laid out in, and the file-boundary
    /// index derived from them. Call after `diff_files` or `file_list` changes — the
    /// rows are otherwise static between commit selections, and the sidebar isn't
    /// virtualized, so the draw loop reads this cache instead of rebuilding (and
    /// re-sorting) every frame.
    ///
    /// The three move together deliberately. `build_file_rows` is the ONE place that
    /// decides what order files are read in — grouped by directory, root-level files
    /// last — and `diff::order_files` re-lays the pane to match, so the pane and the
    /// list beside it can never disagree in any layout. `file_line_starts` is derived
    /// from the positions that re-lay produces, so leaving it to the caller would let
    /// a layout-only config reload (which reaches here and nothing else) point every
    /// jump, hunk click and page-step at the wrong file. A re-lay that genuinely
    /// moves rows invalidates the highlight generation for the same reason — see
    /// the comment at that branch.
    fn resync_file_layout(&mut self) {
        let files: Vec<(&str, Option<&str>)> = self
            .diff_files
            .iter()
            .map(|f| (f.path.as_str(), f.old_path.as_deref()))
            .collect();
        self.file_rows = build_file_rows(&files, self.file_list);
        // Lay the pane out in the order those rows list. A row's `idx` names a
        // position in `diff_files`, which the permutation moves, so renumber: after
        // it, the k-th file row IS `diff_files[k]`.
        let order: Vec<usize> = self
            .file_rows
            .iter()
            .filter_map(|r| match *r {
                FileListRow::File { idx, .. } => Some(idx),
                FileListRow::Header { .. } => None,
            })
            .collect();
        if diff::order_files(
            &mut self.diff_lines,
            &mut self.diff_spans,
            &mut self.diff_files,
            &order,
        ) {
            for (k, idx) in self
                .file_rows
                .iter_mut()
                .filter_map(|r| match r {
                    FileListRow::File { idx, .. } => Some(idx),
                    FileListRow::Header { .. } => None,
                })
                .enumerate()
            {
                *idx = k;
            }
            // The rows MOVED, so a highlight worker started before this one is now
            // sending `(row index, spans)` batches that name positions in the
            // pre-permutation order — the drain would apply one file's colours to
            // another file's text. Bump the generation here, at the permutation
            // itself, rather than at the callers: `set_diff_content` invalidates
            // immediately afterwards anyway, so the one path that reaches a re-lay
            // with a worker already running is the layout-only config reload
            // (`[diff] file_list` changed and nothing else), and it is exactly the
            // path a caller-side rule would be forgotten on. Nothing already
            // applied is lost — `order_files` moves each row's spans with it — so the
            // worker `ensure_diff_highlighted` restarts next frame re-tokenizes only
            // what `pending_files` still lists.
            self.invalidate_diff_highlight();
            // The emphasis is dropped rather than moved, being the cheap half: it
            // covers one viewport and `ensure_visible_word_emphasis` refills it on the
            // next frame, where the spans it sits beside cost seconds to recompute.
            reaper::dispose(std::mem::replace(
                &mut self.diff_emphasis,
                diff::RowEmphasis::blank(self.diff_lines.len()),
            ));
            // And the wrap index, which names lines by INDEX: the permutation moves a
            // 5,000-byte line to where a 40-byte one was, so every visual row past
            // the first moved file would draw the wrong slice of the wrong line.
            // `WrapIndex::covers` cannot catch it — the line count is unchanged, which
            // is exactly what a permutation means. The render rebuilds next frame.
            // The side index names lines by index too, and a permutation moves a
            // hidden run to where a visible line was, so it goes with it.
            self.diff_wrap = None;
            self.diff_sides = None;
        }
        self.file_line_starts = file_line_starts(&self.diff_files);
        // Row order IS file order after the renumbering above, so the rows' flags read
        // off in sequence are indexed by file.
        self.file_is_test = self
            .file_rows
            .iter()
            .filter_map(|r| match *r {
                FileListRow::File { test, .. } => Some(test),
                FileListRow::Header { .. } => None,
            })
            .collect();
        // New rows ⇒ the per-row galleys no longer correspond; rebuild lazily.
        self.sidebar_cache = SidebarCache::default();
    }

    /// File-list row height: `FILE_ROW_H` as the floor, growing with the configured
    /// `file_list` font so larger sizes don't overlap (mirrors the commit list).
    fn file_row_h(&self, ui: &egui::Ui) -> f32 {
        let font = self.fonts.font_id(Role::FileList);
        FILE_ROW_H.max(ui.fonts_mut(|f| f.row_height(&font)) + 4.0)
    }

    /// Draw one grouped directory header, breadcrumb-style. `dim_len` is the byte
    /// length of the leading path this header shares with the header above it
    /// (`diff::common_dir_prefix_len`); that repeated ancestor is drawn dimmed
    /// (`SUBTEXT_DIM`) and the distinguishing tail in `SUBTEXT`, so a deep tree reads
    /// like an indented breadcrumb instead of a wall of repeated path.
    fn draw_dir_header(&self, ui: &mut egui::Ui, dir: &str, dim_len: usize, row_h: f32) {
        // `allocate_space`: a header is inert, so registering a widget and
        // building a `Response` for it is pure waste — and in `Grouped` layout
        // there is one per directory, every frame, unvirtualized.
        let (_, rect) = ui.allocate_space(egui::vec2(ui.available_width(), row_h));
        let left = rect.min.x + 4.0;
        let right = rect.max.x - 4.0;
        let cy = rect.center().y;
        let font = self.fonts.font_id(Role::FileList);
        let measure = |s: &str| text_width(ui.painter(), s, &font);
        // `dim_len` lands on a '/' boundary, so the split is always char-safe.
        let (shared, tail) = dir.split_at(dim_len.min(dir.len()));
        let mut x = left;
        let tail_w = measure(tail);
        // Dim the ancestor shared with the header above; left-elide it (keeping the
        // segments nearest the tail) so the distinguishing tail always stays visible.
        if !shared.is_empty() && tail_w < right - left {
            let st = left_elide(shared, right - left - tail_w, measure);
            let sg = ui.painter().layout_no_wrap(st, font.clone(), SUBTEXT_DIM);
            let sw = sg.size().x;
            let sy = cy - sg.size().y / 2.0;
            ui.painter().galley(egui::pos2(x, sy), sg, SUBTEXT_DIM);
            x += sw;
        }
        // Distinguishing tail at normal header brightness; left-elide if it overflows.
        let tt = left_elide_measured(tail, tail_w, (right - x).max(0.0), measure);
        let tg = ui.painter().layout_no_wrap(tt, font.clone(), SUBTEXT);
        let ty = cy - tg.size().y / 2.0;
        ui.painter().galley(egui::pos2(x, ty), tg, SUBTEXT);
    }

    /// The right-click items for one target. `hunk: None` renders the hunk item
    /// disabled — a header row, a binary delta, or a rename with no body has
    /// nothing sub-file to point at. Returns the chosen request, if any.
    ///
    /// The oid comes from the diff that is actually ON SCREEN, not from
    /// `selected_oid()`: the two disagree for the whole duration of a diff load,
    /// because the sidebar and the pane keep rendering the OUTGOING diff while the
    /// new one computes. Taking the verb from the selection and the path/hunk from
    /// the displayed diff would mix two different diffs — e.g. `Stage file` on a
    /// path belonging to the commit being navigated away from. `set_diff_content`
    /// stores a key for virtual rows too, so the sentinel oids still classify.
    /// (The sidebar's click handler guards the same hazard by ignoring clicks
    /// mid-load; here the displayed key is the more precise answer, since it also
    /// keeps the menu working while a load is in flight.)
    ///
    /// `offer_hunk` is whether a hunk item belongs in this menu at all, which is
    /// a property of the CALLER, not of `hunk`. In the diff pane a row may or may
    /// not sit inside a hunk, so a disabled item explaining that is useful. A
    /// sidebar row is a whole file by definition and can never be inside one, so
    /// there the item could never become enabled — it would just be a permanently
    /// dead entry whose tooltip describes a concept that pane does not have.
    fn apply_menu_items(
        &self,
        ui: &mut egui::Ui,
        file_idx: usize,
        hunk: Option<diff::HunkRange>,
        offer_hunk: bool,
    ) -> Option<apply::ApplyRequest> {
        let oid = self.current_diff_key.as_ref().map(|k| k.oid)?;
        let file = self.diff_files.get(file_idx)?;
        // The SOURCE, not the oid: the range row's sentinel names no commit, so its
        // endpoints are the only thing that says which trees a revert works between.
        // Read off the row the displayed diff belongs to, like `oid` above.
        let source = self.row_source(oid);
        let verb = apply::ApplyAction::of(oid).verb();
        let busy = self.apply_in_flight;
        let mut chosen = None;

        if offer_hunk {
            let hunk_item = ui.add_enabled(
                !busy && hunk.is_some(),
                egui::Button::new(format!("{verb} hunk")),
            );
            if hunk.is_none() {
                let _ = hunk_item.on_disabled_hover_text("this row is not inside a hunk");
            } else if hunk_item.clicked() {
                chosen = Some(apply::ApplyRequest::for_entry(source, file, hunk));
                ui.close();
            }
        }

        if ui
            .add_enabled(!busy, egui::Button::new(format!("{verb} file")))
            .clicked()
        {
            chosen = Some(apply::ApplyRequest::for_entry(source, file, None));
            ui.close();
        }
        chosen
    }

    /// One file row: `label` at `indent`, with right-aligned `+/-` stats,
    /// current-file accent, hover highlight, and full-path tooltip. The label is
    /// elided to fit the space before the stats — `Full` layout draws full paths and
    /// elides from the front (keeping the filename); the others draw basenames and
    /// elide from the back (keeping the name's start). The elide (a binary search
    /// of measured candidates) and the text layout go through `frame.cache`, built
    /// once per (diff, width, font) instead of per frame. Returns the diff line to
    /// scroll to if the row was clicked, so the caller (not this `&self` method)
    /// does the scroll write.
    fn draw_file_row(
        &self,
        ui: &mut egui::Ui,
        idx: usize,
        label: &str,
        indent: f32,
        frame: &mut SidebarFrame,
    ) -> Option<usize> {
        let line_idx = self.diff_files[idx].diff_line_idx;

        let (_, rect) = ui.allocate_space(egui::vec2(ui.available_width(), frame.row_h));
        // A STABLE id, not the positional auto-id `allocate_space` would
        // hand back: the sidebar rebuilds its row list on every reload, so an
        // open context menu keyed on position migrates to whatever file now
        // occupies that slot — and reverts a file the user never right-clicked.
        // `frame.menu_salt` pins the row to the diff it belongs to, `idx` to the
        // file within it. Same reasoning as the diff pane's `("diff_row", ..)`.
        // `Sense::CLICK`, not `Sense::click()`: the latter is `CLICK | FOCUSABLE`,
        // which would enter every file row into the tab order. The row is a click
        // target, not a keyboard one.
        let resp = ui.interact(
            rect,
            ui.scope_id().with(("file_row", frame.menu_salt, idx)),
            egui::Sense::CLICK,
        );

        if frame.current_file == Some(idx) {
            ui.painter().rect_filled(rect, 2.0, select_accent());
            frame.current_rect = Some(rect);
        } else if resp.hovered() && line_idx.is_some() {
            // Not on a bodyless row: the hover says "click to go there", and there
            // is nowhere to go — the dim name (`file_row_name_color`) says the same.
            ui.painter().rect_filled(rect, 2.0, mauve(20));
        }
        // At the row's own edge rather than its indent, so the bars line up down the
        // list whether or not a row sits under a header.
        if self.file_is_test.get(idx) == Some(&true) {
            paint_row_bar(ui.painter(), rect, TEST_STRIPE);
        }

        let left = rect.min.x + 4.0 + indent;
        let right = rect.max.x - 4.0;
        let cy = rect.center().y;

        let name_color = file_row_name_color(resp.hovered(), line_idx.is_some());

        // Stats (+adds / -dels), right-aligned — galleys built once per diff (the
        // colors are fixed, so they're baked in at build time). Both sides always
        // draw, zero included, as in the commit list: a file that only adds and one
        // that only deletes then differ by the digit rather than by which cell is
        // there at all. The block stays flush-right either way, so its left edge
        // still moves with the digit count; what went away is the `-` slot
        // collapsing and letting `+` slide right into it.
        let stat_gap = 3.0;
        let (add_galley, del_galley) = frame.cache.stats[idx]
            .get_or_insert_with(|| {
                let f = &self.diff_files[idx];
                let stats_font = self.fonts.file_stats_font_id();
                let add = ui.painter().layout_no_wrap(
                    format!("+{}", f.additions),
                    stats_font.clone(),
                    GREEN,
                );
                let del = ui
                    .painter()
                    .layout_no_wrap(format!("-{}", f.deletions), stats_font, RED);
                (add, del)
            })
            .clone();
        let stats_w = add_galley.size().x + del_galley.size().x + stat_gap;
        let pad = 6.0;

        // Label, elided into the width left of the stats — cached in PLACEHOLDER
        // color so the normal/hover color is applied at paint time (one galley
        // serves both states).
        let g = Arc::clone(frame.cache.elided[idx].get_or_insert_with(|| {
            let name_font = self.fonts.font_id(Role::FileList);
            let label_max = (right - left - stats_w - pad).max(0.0);
            let measure = |s: &str| text_width(ui.painter(), s, &name_font);
            let elide_left = self.file_list == FileListLayout::Full;
            let elided = if elide_left {
                left_elide(label, label_max, measure)
            } else {
                right_elide(label, label_max, measure)
            };
            ui.painter()
                .layout_no_wrap(elided, name_font, egui::Color32::PLACEHOLDER)
        }));
        let gy = cy - g.size().y / 2.0;
        ui.painter().galley(egui::pos2(left, gy), g, name_color);

        // Stats flush-right.
        let mut sx = right - stats_w;
        for (g, color) in [(add_galley, GREEN), (del_galley, RED)] {
            let w = g.size().x;
            let sy = cy - g.size().y / 2.0;
            ui.painter().galley(egui::pos2(sx, sy), g, color);
            sx += w + stat_gap;
        }

        if resp.hovered() && !ui.input(egui::InputState::is_scrolling) {
            // Show the full path(s). For a rename/copy the row label is the elided
            // `{old ⇒ new}` brace form, so spell both sides out in full here —
            // otherwise the source path is never visible anywhere.
            //
            // Hand-rolled on a NON-interactable Area instead of show_tooltip_text: a
            // Popup tooltip is an interactable layer, and with the sidebar hugging
            // the window's right edge a wide full-path tooltip gets flipped over the
            // pointer — that layer then wins the hit-test, the ScrollArea beneath no
            // longer counts as hovered, and wheel input is silently discarded (the
            // list freezes until the mouse moves). Non-interactable, the tooltip can
            // never steal input no matter where it lands. The is_scrolling guard
            // keeps it from popping up at all mid-wheel (row churn under a still
            // pointer); it reappears ~150ms after the last wheel event.
            let f = &self.diff_files[idx];
            // Rename/copy: two lines (old on top, new below) — side by side the
            // combined width gets unwieldy, and stacked paths are easier to diff by
            // eye. The trailing ⇒ on line one marks the direction.
            let text = f
                .old_path
                .as_ref()
                .map_or_else(|| f.path.clone(), |old| format!("{old} ⇒\n{}", f.path));
            // Top-right pivot at the row's bottom-right: the tooltip opens below the
            // row and grows leftward, so it stays inside the window despite the
            // right-edge position (the Area additionally constrains to the screen).
            // Deliberately NOT `resp.id`: that carries `menu_salt`, a fresh value
            // per commit selected and per working-tree edit, and egui never prunes
            // `Areas` — it keeps every LayerId it has ever seen, linear-scans on
            // insert and re-sorts the whole order every frame. Inheriting the salt
            // would mint a new layer on every hover while browsing and grow both
            // without bound. The row index alone is all the tooltip needs: only one
            // is ever shown, and it belongs to whatever row is hovered now.
            egui::Area::new(ui.scope_id().with(("path_tip", idx)))
                .order(egui::Order::Tooltip)
                .interactable(false)
                .pivot(egui::Align2::RIGHT_TOP)
                .fixed_pos(rect.right_bottom() + egui::vec2(0.0, 4.0))
                .show(ui.ctx(), |ui| {
                    egui::Frame::popup(ui.style()).show(ui, |ui| {
                        // Never wrap: a path reads far better as one long line, and
                        // the tooltip is transient anyway. Extend keeps the label at
                        // its natural width instead of the default tooltip wrap.
                        ui.add(egui::Label::new(text).extend());
                    });
                });
        }
        // Attaching is not free — `Response::context_menu` allocates a style
        // modifier and takes several `Context` locks before it even checks
        // whether a popup is open — and the file list is NOT row-virtualized, so
        // this runs for every file every frame. A menu can only *open* on a
        // hovered row (`secondary_clicked` implies hover), so non-hovered rows
        // need it only while some popup is already up and must keep being drawn.
        if resp.hovered() || frame.any_menu_open {
            resp.context_menu(|ui| {
                // Sidebar rows are whole files: no hunk to point at, and no hunk
                // item either — see `apply_menu_items`' `offer_hunk`.
                if let Some(req) = self.apply_menu_items(ui, idx, None, false) {
                    frame.pending_apply = Some(req);
                }
            });
        }

        if resp.clicked() { line_idx } else { None }
    }

    /// The screen x of lane column `col`'s centre, saturated into the `cols` the
    /// layout reserved room for — see `draw_graph_cell`, whose every coordinate
    /// comes from here.
    fn graph_col_x(left_x: f32, col: usize, cols: usize) -> f32 {
        let last = cols.saturating_sub(1);
        left_x + col.min(last) as f32 * GRAPH_COL_W + GRAPH_COL_W / 2.0
    }

    /// Draw one commit's graph cell: its lane lines (edges to/from the rows above
    /// and below, split around the dot) and the commit dot itself. `left_x` is the
    /// graph area's left edge; the row spans `y_center ± row_height / 2`.
    ///
    /// `cols` is how many columns the layout reserved room for, and every x is
    /// **saturated** into it. A row's `node_col` is not bounded by that reservation
    /// — an integration repo keeping dozens of topic branches open (git.git does)
    /// puts nodes in column 21+ — so without the clamp such a row draws its dot and
    /// every line touching it outside the reserved width, where the caller's clip
    /// erases them: a completely blank graph cell, with no dot and no lane, for a
    /// commit that is on the graph. Saturating instead collapses the overflowing
    /// lanes onto the last column, which reads as a gutter of "more lanes than fit"
    /// and always keeps the node visible. Only the x mapping saturates — every
    /// topology decision below still compares the true columns.
    fn draw_graph_cell(
        &self,
        painter: &egui::Painter,
        idx: usize,
        left_x: f32,
        y_center: f32,
        row_height: f32,
        cols: usize,
    ) {
        let gr = &self.graph_rows[idx];
        let y_top = y_center - row_height / 2.0;
        let y_bottom = y_center + row_height / 2.0;
        let gx = |col: usize| -> f32 { Self::graph_col_x(left_x, col, cols) };

        // Whether this node has an incoming line from the row above is
        // loop-invariant — compute it once per row, not once per graph line.
        let has_incoming = idx > 0
            && self.graph_rows[idx - 1]
                .lines
                .iter()
                .any(|&(_, to, _)| to == gr.node_col);

        for &(from, to, color_col) in &gr.lines {
            let c = graph_color(color_col).linear_multiply(if from == to { 0.5 } else { 0.7 });
            let stroke = egui::Stroke::new(2.0_f32, c);
            let x_top = gx(from);
            let x_bot = gx(to);

            // Check if this line passes through the node
            let touches_node = from == gr.node_col || to == gr.node_col;

            if !touches_node {
                // Straight or diagonal, doesn't touch the node
                painter.line_segment(
                    [egui::pos2(x_top, y_top), egui::pos2(x_bot, y_bottom)],
                    stroke,
                );
            } else if from == to && from == gr.node_col {
                // Node's own lane continuation: split around dot
                if has_incoming {
                    painter.line_segment(
                        [
                            egui::pos2(x_top, y_top),
                            egui::pos2(x_top, y_center - GRAPH_DOT_R - 1.0),
                        ],
                        stroke,
                    );
                }
                painter.line_segment(
                    [
                        egui::pos2(x_bot, y_center + GRAPH_DOT_R + 1.0),
                        egui::pos2(x_bot, y_bottom),
                    ],
                    stroke,
                );
            } else if from == gr.node_col {
                // Outgoing from node: dot center → target column bottom
                painter.line_segment(
                    [
                        egui::pos2(gx(gr.node_col), y_center),
                        egui::pos2(x_bot, y_bottom),
                    ],
                    stroke,
                );
            } else if to == gr.node_col {
                // Incoming to node: source column top → dot center
                painter.line_segment(
                    [
                        egui::pos2(x_top, y_top),
                        egui::pos2(gx(gr.node_col), y_center),
                    ],
                    stroke,
                );
            }
        }

        // Commit dot
        painter.circle_filled(
            egui::pos2(gx(gr.node_col), y_center),
            GRAPH_DOT_R,
            graph_color(gr.node_color),
        );
    }

    /// Draw a commit's ref-label chips (branch/tag/HEAD/…) left-to-right from
    /// `start_x`, one coloured pill per ref, returning the x where the summary
    /// text should start.
    fn draw_ref_chips(
        &self,
        painter: &egui::Painter,
        refs: &[(String, RefKind)],
        start_x: f32,
        y_center: f32,
    ) -> f32 {
        let mut cursor_x = start_x;
        for (ref_name, kind) in refs {
            let (bg, fg) = match kind {
                RefKind::Head => (egui::Color32::from_rgb(80, 40, 50), RED),
                RefKind::Tag => (egui::Color32::from_rgb(60, 55, 30), YELLOW),
                RefKind::Reflog => (SURFACE0, SUBTEXT),
                // The virtual rows keep the same styling they had
                // when they borrowed Head/Tag, but as their own
                // kinds — restyling real HEAD/tag chips can no
                // longer silently restyle these.
                #[allow(clippy::match_same_arms)]
                RefKind::WorkingTree => (egui::Color32::from_rgb(80, 40, 50), RED),
                #[allow(clippy::match_same_arms)]
                // deliberately identical to Tag, not merged (see above)
                RefKind::Index => (egui::Color32::from_rgb(60, 55, 30), YELLOW),
                // Neutral, so it reads as structural rather than as another
                // uncommitted-state row.
                #[allow(clippy::match_same_arms)]
                RefKind::Range => (SURFACE0, SUBTEXT),
                RefKind::Branch | RefKind::Remote => {
                    // Unique color per branch/remote name
                    let color = ref_color(ref_name);
                    let bg = egui::Color32::from_rgba_unmultiplied(
                        (color.r() / 4).max(20),
                        (color.g() / 4).max(20),
                        (color.b() / 4).max(20),
                        200,
                    );
                    (bg, color)
                }
            };
            let font = self.fonts.font_id(Role::Refs);
            let galley = painter.layout_no_wrap(ref_name.clone(), font, fg);
            let label_w = galley.size().x + 10.0;
            // Chip height/centering follow the galley so a
            // configured refs font size still fits its pill.
            let label_h = galley.size().y + 3.0;
            let galley_h = galley.size().y;
            let label_rect = egui::Rect::from_min_size(
                egui::pos2(cursor_x, y_center - label_h / 2.0),
                egui::vec2(label_w, label_h),
            );
            painter.rect_filled(label_rect, 4.0, bg);
            painter.galley(
                egui::pos2(cursor_x + 5.0, y_center - galley_h / 2.0),
                galley,
                fg,
            );
            cursor_x += label_w + 4.0;
        }
        cursor_x
    }

    /// Draw a row's change counts, right-aligned in fixed-width cells ending at
    /// `end_x`, and return the x where they begin (where the summary must stop).
    ///
    /// Fixed width, not per-row natural width, for stability WITHIN the row: the
    /// slot is reserved before the number arrives, so nothing reflows when the
    /// worker's result lands, and a `+` count that gains a digit cannot shove
    /// the `-` count sideways. Alignment DOWN the list is a separate property and
    /// comes from `end_x`, which is `MetaCols`-derived and so identical on every
    /// row; it did not hold while that x was computed from each row's own author
    /// name.
    ///
    /// A blank cell is what "not computed yet" looks like — no spinner, no
    /// placeholder — which is why a zero side is drawn as `+0`/`-0` rather than
    /// omitted (as the file-list sidebar does): omitting it makes "this commit
    /// only adds" and "the worker hasn't answered yet" the same picture, and the
    /// two are read constantly while scrolling. `0` in the side's own colour says
    /// which.
    ///
    /// It does NOT make blank unambiguous. A row whose stats FAILED is recorded
    /// as `Some(oid) -> None` (`install_stats_result`, so the dispatcher stops
    /// re-queueing it) and renders identically blank, and unlike the pending case
    /// it stays that way until a `.git` write runs `retry_failed_stats`. Telling
    /// those two apart needs a third rendering, not a fourth reading of a blank
    /// cell; the zero case is separated here because it is the common one.
    fn draw_stats_cells(
        &self,
        painter: &egui::Painter,
        oid: git2::Oid,
        end_x: f32,
        y_center: f32,
        cell_w: f32,
    ) -> f32 {
        let cells = stats_cell_count(self.commit_list_cfg);
        if cells == 0 {
            return end_x;
        }
        let start_x = end_x - cells as f32 * (cell_w + STATS_CELL_GAP);
        let stats = self.commit_stats.get(&oid).copied().flatten();
        let font = self.fonts.font_id(Role::CommitMeta);
        let mut x = start_x;
        let mut cell = |text: Option<String>, color: egui::Color32| {
            if let Some(text) = text {
                let galley = painter.layout_no_wrap(text, font.clone(), color);
                painter.galley(
                    egui::pos2(
                        x + cell_w - galley.size().x,
                        y_center - galley.size().y / 2.0,
                    ),
                    galley,
                    color,
                );
            }
            x += cell_w + STATS_CELL_GAP;
        };
        // One `String` per drawn cell, not two: the count is written straight
        // into the decorated buffer rather than allocated and then wrapped in a
        // `format!`. This runs per cell, per visible row, every frame. The
        // capacity is the cell's own widest value, so none of them ever grows.
        if self.commit_list_cfg.file_count {
            cell(
                stats.map(|s| {
                    let mut t = String::with_capacity(STATS_CELL_CHARS.len());
                    compact_count_into(&mut t, s.files);
                    t.push('f');
                    t
                }),
                SUBTEXT,
            );
        }
        if self.commit_list_cfg.line_count {
            let lines = stats.and_then(|s| s.lines.counted());
            let signed = |sign: char, n: usize| {
                let mut t = String::with_capacity(STATS_CELL_CHARS.len());
                t.push(sign);
                compact_count_into(&mut t, n);
                t
            };
            cell(lines.map(|(add, _)| signed('+', add)), GREEN);
            cell(lines.map(|(_, del)| signed('-', del)), RED);
        }
        start_x
    }

    /// Draw a commit row's text: the summary (clipped so it can't overflow into the
    /// right-aligned block) plus short SHA, author, and date. `cursor_x` is where
    /// the ref chips ended; `is_branch_member` drives the branch-highlight dimming.
    /// `cols` holds the right-hand column widths, measured once a frame by
    /// `show_commit_list` — the row lays its text out INTO them and never the
    /// other way round.
    fn draw_row_text(
        &self,
        painter: &egui::Painter,
        commit: &CommitInfo,
        row_rect: egui::Rect,
        cursor_x: f32,
        is_branch_member: bool,
        cols: MetaCols,
    ) {
        let y_center = row_rect.center().y;

        // SHA + author + date — computed first to know where the summary must stop.
        let right_x = row_rect.max.x;
        let at = cols.origins(right_x);
        let meta_font = self.fonts.font_id(Role::CommitMeta);
        let date_galley =
            painter.layout_no_wrap(cols.date_col.text(commit), meta_font.clone(), SUBTEXT);
        let sha_galley =
            painter.layout_no_wrap(commit.short_sha.clone(), meta_font.clone(), SUBTEXT);

        // Elided into the author column, which is `[commit_list] author_chars`
        // wide whatever this name needs. The colour hashes the FULL name, so
        // two authors sharing an elided prefix keep their own colours.
        //
        // Laid out first and re-elided only on overflow, rather than passed
        // through `right_elide` unconditionally: that helper's fast path measures
        // the string itself, and `text_width` measures by laying out — so every
        // name that fits (nearly all of them) was laid out twice per frame, once
        // to be measured and discarded and once to be drawn.
        let a_color = author_color(&commit.author);
        let mut author_galley =
            painter.layout_no_wrap(commit.author.clone(), meta_font.clone(), a_color);
        if author_galley.size().x > cols.author {
            let measure = |s: &str| text_width(painter, s, &meta_font);
            author_galley = painter.layout_no_wrap(
                right_elide(&commit.author, cols.author, measure),
                meta_font,
                a_color,
            );
        }

        // The counts sit between the summary and the SHA; the summary clips to
        // where they start, exactly as it already clips to the meta group.
        let stats_x = self.draw_stats_cells(painter, commit.oid, at.sha, y_center, cols.stats_cell);

        // Summary — truncate to available space before the counts
        let summary_max_w = (stats_x - cursor_x - 12.0).max(20.0);
        let has_highlight = !self.branch_highlight.is_empty();
        let search_active = !self.search_matches.is_empty();
        let summary_color = if search_active || !has_highlight || is_branch_member {
            TEXT
        } else {
            SUBTEXT // dim non-branch commits
        };
        let summary_font = self.fonts.font_id(Role::CommitSummary);
        let summary_galley =
            painter.layout_no_wrap(commit.summary.clone(), summary_font, summary_color);
        // Clip to not overflow into author/date
        let summary_clip = egui::Rect::from_min_max(
            egui::pos2(cursor_x + 4.0, row_rect.min.y),
            egui::pos2(cursor_x + 4.0 + summary_max_w, row_rect.max.y),
        );
        // Center each galley on the row so configured font
        // sizes stay vertically centred instead of clipping.
        let summary_y = y_center - summary_galley.size().y / 2.0;
        painter.with_clip_rect(summary_clip).galley(
            egui::pos2(cursor_x + 4.0, summary_y),
            summary_galley,
            TEXT,
        );

        // Draw SHA, author, date — each from its own column's left edge, so a row
        // missing one (the virtual rows have no SHA, and an unrepresentable
        // timezone offset yields no date) leaves a gap rather than pulling the
        // rest of the group sideways. The date is drawn the same way as the other
        // two deliberately: right-aligning it was harmless while every date was
        // `YYYY-MM-DD HH:MM`, but under `[commit_list] date = "relative"` widths
        // run from `2 days ago` to `4 years, 11 months ago`, and right-aligning
        // those makes the text *start* at a different x on every row — the exact
        // raggedness these columns exist to remove, just moved one field over.
        //
        // Clipped to what is left of the row after the ref chips, which the
        // summary beside it has always been. Fixed columns made that necessary:
        // the group used to shrink with a short author name, so it ran out of
        // room only on an unusually long one, and now it claims the same ~250-290
        // points on every row whatever the window width. Narrow enough — a split
        // screen, with relative dates costing another six characters — and `at.sha`
        // lands left of `cursor_x`, where an unclipped draw paints the SHA over the
        // ref chips and the graph. One rect for the group rather than one per
        // column: nothing can overflow its own column (the SHA is exactly 7
        // characters and the author is elided to fit), so the only two edges that
        // can be crossed are the group's.
        let meta_y = y_center - date_galley.size().y / 2.0;
        let meta_clip = egui::Rect::from_min_max(
            egui::pos2(at.sha.max(cursor_x), row_rect.min.y),
            egui::pos2(right_x, row_rect.max.y),
        )
        .intersect(painter.clip_rect());
        let meta = painter.with_clip_rect(meta_clip);
        meta.galley(egui::pos2(at.sha, meta_y), sha_galley, SUBTEXT);
        meta.galley(egui::pos2(at.author, meta_y), author_galley, a_color);
        meta.galley(egui::pos2(at.date, meta_y), date_galley, SUBTEXT);
    }

    /// A click in the commit list: select the row it landed on, and copy a real
    /// commit's SHA to both clipboards.
    ///
    /// Beside the `draw_*` row helpers rather than inline in `show_rows`' closure,
    /// because it is the one `&mut self` mutation tangled in the row-drawing borrow
    /// region — and the only part of that closure to reach five levels of nesting.
    fn handle_commit_click(
        &mut self,
        response: &egui::Response,
        top_y: f32,
        row_height: f32,
        first_row: usize,
        ctx: &egui::Context,
    ) {
        if !response.clicked() {
            return;
        }
        let Some(pos) = response.interact_pointer_pos() else {
            return;
        };
        let clicked_idx = first_row + ((pos.y - top_y) / row_height) as usize;
        let Some(commit) = self.commits.get(clicked_idx) else {
            return;
        };
        let clicked_oid = commit.oid;
        // Copy SHA to both clipboards — but only for real commits: the virtual
        // Uncommitted/Staged rows carry sentinel oids (ffff…/fefe…) that would
        // clobber the clipboard with a fake SHA.
        if is_real_commit(clicked_oid) {
            let sha = clicked_oid.to_string();
            ctx.copy_text(sha.clone());
            // Also set primary selection (middle-click paste), over a display-server
            // connection made once and kept for the session.
            if self.clipboard.is_none() {
                self.clipboard = arboard::Clipboard::new().ok();
            }
            if let Some(clip) = self.clipboard.as_mut() {
                let _ = clip
                    .set()
                    .clipboard(arboard::LinuxClipboardKind::Primary)
                    .text(&sha);
            }
            self.copied_toast = Some(std::time::Instant::now());
        }
        // The clicked commit is already loaded at clicked_idx — select it and load
        // its diff, exactly like arrow-key nav.
        self.select_loaded(clicked_idx);
    }

    /// The scope notice takes one of two forms, and which one is decided by whether
    /// there are rows to sit above — not by the notice itself.
    ///
    /// With rows (a path filter matching nothing but the working tree; a lone range
    /// whose combined row was refused) it is a bar at the top of the list, IN THE
    /// FLOW rather than an overlay like `show_apply_status`: it must never cover a
    /// row whose absence it is explaining. With no rows at all there is nothing to
    /// cover and nothing to sit above, so it becomes a centred empty state
    /// (`show_empty_scope_notice`) — a strip along the top of a window that is
    /// otherwise entirely blank reads as "still loading", which is the one thing
    /// this must not say.
    ///
    /// Neither fades: the situation lasts as long as the view does, and a message
    /// that expires leaves a blank window with no explanation for whoever looks a
    /// minute later.
    fn show_scope_notice_bar(&self, ui: &mut egui::Ui) {
        let Some(notice) = self
            .scope_notice
            .as_ref()
            .filter(|_| !self.commits.is_empty())
        else {
            return;
        };
        egui::Frame::NONE
            .fill(notice_tint(notice))
            .inner_margin(egui::Margin::symmetric(6, 3))
            .show(ui, |ui| {
                // A Frame sizes to its content, so without this the tint stops at the
                // end of the text and reads as a stray highlight rather than a bar.
                ui.set_min_width(ui.available_width());
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(&notice.text)
                            .font(self.fonts.font_id(Role::Ui))
                            .color(notice_color(notice)),
                    )
                    .wrap(),
                );
            });
    }

    /// The empty-list form: the notice centred in the commit panel, over the space
    /// it is explaining, with the scope gitkay resolved under it.
    ///
    /// That second line is the actionable half. It is the same string the window
    /// title carries (`cli::scope_title_suffix`), and it says which token became a
    /// revision and which a path — and, for a path, what it was rewritten to
    /// relative to the repo root, which is what actually matched nothing and need
    /// not be what was typed.
    ///
    /// An `Area` because the panel's space is already spoken for by the (empty)
    /// scroll area: this paints over it rather than competing with it for layout.
    /// Non-interactable, so it cannot eat scroll input the way an egui tooltip does
    /// — moot while the list is empty, but the list is what decides that, and it can
    /// fill in under a running reload.
    fn show_empty_scope_notice(&self, panel: egui::Rect, ctx: &egui::Context) {
        let Some(notice) = self
            .scope_notice
            .as_ref()
            .filter(|_| self.commits.is_empty())
        else {
            return;
        };
        let font = self.fonts.font_id(Role::Ui);
        let color = notice_color(notice);
        let scope = cli::scope_title_suffix(&self.scope);
        egui::Area::new(egui::Id::unique("scope_notice"))
            .order(egui::Order::Foreground)
            .interactable(false)
            .fixed_pos(panel.center())
            .pivot(egui::Align2::CENTER_CENTER)
            .show(ctx, |ui| {
                // A bare `Area` reports a tiny available width, which a wrapping label
                // shreds into one word per line. Stating the width fixes that AND
                // keeps a long path from painting out over the diff pane, which an
                // Area is not clipped to.
                ui.set_max_width((panel.width() - 32.0).max(FILE_LIST_MIN_W));
                ui.with_layout(egui::Layout::top_down(egui::Align::Center), |ui| {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(&notice.text)
                                .font(font.clone())
                                .color(color),
                        )
                        .wrap(),
                    );
                    // Empty for the default scope — the one case with no command line
                    // to report back, and the one where an empty list is about the
                    // repo rather than about what was asked for.
                    if !scope.is_empty() {
                        ui.add_space(6.0);
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(format!("scope: {scope}"))
                                    .font(font)
                                    .color(SUBTEXT),
                            )
                            .wrap(),
                        );
                    }
                });
            });
    }

    fn show_commit_list(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        // Row height follows the largest configured row font (summary/meta) so
        // `[text]` sizes beyond the default don't overlap or clip; today's 20px
        // stays the floor, so the default look is byte-identical.
        let text_h = ui.fonts_mut(|f| {
            f.row_height(&self.fonts.font_id(Role::CommitSummary))
                .max(f.row_height(&self.fonts.font_id(Role::CommitMeta)))
        });
        let row_height = 20.0f32.max(text_h + 4.0);
        // The right-hand columns, measured once a frame rather than per row —
        // which is what lines them up down the list.
        let cols = MetaCols::measure(ui.painter(), &self.fonts, self.commit_list_cfg);
        // Relative dates are the one thing on screen that goes stale with no
        // input to prompt a repaint, so ask for one. egui coalesces this with
        // whatever else is pending, and an idle window wakes twice a minute to
        // re-read a clock — cheap enough that living with ages frozen at the last
        // paint (which is what this cost before) was never the better trade.
        if matches!(cols.date_col, DateCol::Relative { .. }) {
            ctx.request_repaint_after(RELATIVE_DATE_TICK);
        }
        let max_graph_cols = 20;

        // ── Commit list: a resizable top panel. egui remembers its height
        // across window resizes, so growing the window grows the diff (the
        // central panel below), not the commit list. ──
        let saved_commit_h = self.commit_panel_height;
        let commit_panel = egui::Panel::top("commit_panel")
            .resizable(true)
            .min_size(120.0)
            .default_size(saved_commit_h)
            .show(ui, |ui| {
                self.show_scope_notice_bar(ui);
                let num_commits = self.commits.len();
                // Reflog rows are parentless, so the graph is just a column of
                // disconnected dots — drop it and reclaim the width for the text.
                let reflog_mode = self.scope.reflog;
                // One number decides both the reserved width and where a lane may
                // be drawn — see `draw_graph_cell`, which saturates into it. Split
                // them and a row past the cap loses its dot.
                let graph_cols = self.graph_max_cols.min(max_graph_cols);
                let graph_width = if reflog_mode {
                    4.0
                } else {
                    (graph_cols as f32) * GRAPH_COL_W + 8.0
                };

                let graph_scroll_to = self.graph_scroll_to.take();
                // The rows are painted, and the scroll target below computed, at a pitch
                // of exactly `row_height`. `show_rows` adds the item spacing to it, so with
                // the default spacing its rows sat 3pt apart from ours. Every scroll to a
                // row then landed short by 3/23 of its distance from the top, which is
                // hundreds of rows for a hash revealed thousands down.
                ui.spacing_mut().item_spacing.y = 0.0;
                // Virtualize with egui show_rows (same as the diff pane): it reserves the
                // full virtual height and hands back the visible row range. An early-egui
                // bottom-gap bug once forced manual pre/post spacers here; that's fixed as
                // of 0.34, so there's no manual spacing to keep in sync anymore.
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .scroll_source(SCROLL_SOURCE)
                    .show_rows(ui, row_height, num_commits, |ui, row_range| {
                        let first_row = row_range.start;
                        let last_row = row_range.end;
                        // Remember the visible rows so the prefetcher can warm them
                        // (read next frame, before this panel renders again).
                        self.commit_view_range = row_range.clone();

                        let rows_height = last_row.saturating_sub(first_row) as f32 * row_height;
                        let (response, painter) = ui.allocate_painter(
                            egui::vec2(ui.available_width(), rows_height),
                            egui::Sense::click(),
                        );
                        let top_left = response.rect.min;
                        // The pointer, read ONCE per frame rather than once per visible
                        // row — the same hoist `show_virtualized_diff` makes, for the
                        // same reason. `Response::hover_pos` takes a `memory()` lock
                        // (for the layer transform) and an `input()` lock, and both the
                        // response and the pointer are the same for every row here, so
                        // ~30 rows × 2 `Context` locks a frame answered a question one
                        // point settles.
                        let hover = response.hover_pos();

                        self.handle_commit_click(
                            &response,
                            top_left.y,
                            row_height,
                            row_range.start,
                            ctx,
                        );

                        for idx in row_range.clone() {
                            let commit = &self.commits[idx];
                            let row_offset = (idx - row_range.start) as f32;
                            let y_center = top_left.y + row_offset * row_height + row_height / 2.0;
                            let y_top = y_center - row_height / 2.0;

                            // Row background
                            let row_rect = egui::Rect::from_min_size(
                                egui::pos2(top_left.x, y_top),
                                egui::vec2(response.rect.width(), row_height),
                            );

                            let is_search_match = !self.search_matches.is_empty()
                                && self.search_matches.binary_search(&idx).is_ok();
                            let kind = CommitKind::of(commit.oid);
                            let is_branch_member = self.branch_highlight.contains(&idx);

                            // Virtual rows get a faint tint; branch members get none here
                            // (handled via brighter text below).
                            match kind {
                                CommitKind::Uncommitted => {
                                    painter.rect_filled(row_rect, 0.0, tinted(RED, 18));
                                }
                                CommitKind::Staged => {
                                    painter.rect_filled(row_rect, 0.0, tinted(GREEN, 18));
                                }
                                // Neutral, like its chip: the range row is structural,
                                // not another uncommitted-state row.
                                CommitKind::Range => {
                                    painter.rect_filled(row_rect, 0.0, tinted(SUBTEXT, 18));
                                }
                                CommitKind::Real => {}
                            }

                            if self.selected == Some(idx) {
                                painter.rect_filled(row_rect, 0.0, select_accent());
                            }
                            // Yellow accent bar on the left edge — independent of the
                            // selection fill (drawn on top of it), so the selected
                            // commit still shows it when it's also a search match.
                            if is_search_match {
                                paint_row_bar(&painter, row_rect, YELLOW);
                            }
                            if self.selected != Some(idx)
                                && hover.is_some_and(|p| row_rect.contains(p))
                            {
                                painter.rect_filled(row_rect, 0.0, mauve(12));
                            }

                            if !reflog_mode {
                                // Clip the RIGHT EDGE only, to the width the
                                // layout reserved, so no stroke width or dot
                                // radius can bleed over the commit text.
                                // `draw_graph_cell` saturates its columns into the
                                // same `graph_cols`, so this clips nothing the
                                // reader needs — it used to be the only guard, and
                                // erased the dot of every row whose lane exceeded
                                // the cap. Tightening the existing clip rather than
                                // building a new one keeps the vertical extent
                                // exactly as it was: a rect of one row's height
                                // would clip the line ends at the row boundary
                                // and leave a seam between rows, and one built
                                // from `top_left` — the whole list's origin, not
                                // this row's — blanks every row but the first.
                                let mut graph_clip = painter.clip_rect();
                                graph_clip.max.x = graph_clip.max.x.min(top_left.x + graph_width);
                                self.draw_graph_cell(
                                    &painter.with_clip_rect(graph_clip),
                                    idx,
                                    top_left.x,
                                    y_center,
                                    row_height,
                                    graph_cols,
                                );
                            }

                            // ── Text: ref chips, then summary + right-aligned meta ──
                            let text_x = top_left.x + graph_width;
                            let cursor_x =
                                self.draw_ref_chips(&painter, &commit.refs, text_x, y_center);
                            self.draw_row_text(
                                &painter,
                                commit,
                                row_rect,
                                cursor_x,
                                is_branch_member,
                                cols,
                            );
                        }

                        // Scroll to target commit if requested
                        if let Some((target_idx, align)) = graph_scroll_to {
                            // Compute the target rect in the scroll content's coordinate space.
                            // The content origin is at top_left.y - (first_row as f32 * row_height)
                            // (since top_left is after the pre-spacer).
                            let content_origin_y = top_left.y - first_row as f32 * row_height;
                            let target_y = content_origin_y + target_idx as f32 * row_height;
                            let target_rect = egui::Rect::from_min_size(
                                egui::pos2(top_left.x, target_y),
                                egui::vec2(1.0, row_height),
                            );
                            ui.scroll_to_rect(target_rect, align);
                        }

                        // Lazy load: when near the bottom, grow the window — on a
                        // worker thread, so scrolling never stalls the frame loop.
                        // The common (plain-scope) case appends incrementally via
                        // load_commits_tail; path-filtered/reflog scopes (whose
                        // parent rewrite / numbering are whole-list computations)
                        // fall back to a full background rebuild. The in-flight
                        // flag keeps this from re-dispatching every frame; the
                        // result lands in drain_history_results.
                        // Never extend a provisional list: its tail order is
                        // approximate, and `load_commits_tail` resumes by skipping a
                        // prefix it assumes the real walk produced. The real walk is
                        // already in flight and replaces the whole list.
                        if !self.all_loaded
                            && !self.history_is_provisional
                            && last_row + 50 >= num_commits
                            && !self.history_inflight
                            && let Some(last_real) =
                                self.commits.iter().rev().find(|c| is_real_commit(c.oid))
                        {
                            let skip = real_commit_count(&self.commits);
                            self.dispatch_history_load(next_history_page(
                                self.history_oids.as_deref(),
                                skip,
                                last_real.oid,
                                LOAD_BATCH,
                            ));
                        }
                    });
            });
        persist_on_resize_drag(
            ui,
            "commit_panel",
            &mut self.commit_panel_height,
            commit_panel.response.rect.height(),
        );
        // Over the panel, once it has one: an empty list leaves the whole rect free,
        // and the message belongs in the space it is explaining.
        self.show_empty_scope_notice(commit_panel.response.rect, ctx);
        // After the panel has rendered, so `commit_view_range` is this frame's.
        // Not while the first diff is still loading — see `awaiting_first_diff`.
        if !self.awaiting_first_diff() {
            self.dispatch_commit_stats(ctx);
        }
    }

    /// The diff-options hover toolbar: hidden until the pointer is near the top of
    /// the diff panel (`panel_rect`), then shown as a floating overlay so it never
    /// takes vertical space from the diff. A changed option re-diffs immediately.
    fn show_diff_toolbar(&mut self, panel_rect: egui::Rect, ctx: &egui::Context) {
        // Anchor the overlay just below the panel's resize-grab strip so it
        // doesn't sit on top of (and steal drags from) the splitter handle.
        let toolbar_pos = egui::pos2(panel_rect.min.x, panel_rect.min.y + 8.0);
        // Hover zone starts below the resize edge and is tall enough to
        // cover the whole toolbar (avoids flicker at the toolbar's bottom edge).
        let hover_zone = egui::Rect::from_min_max(
            egui::pos2(panel_rect.min.x, panel_rect.min.y + 6.0),
            egui::pos2(panel_rect.max.x, panel_rect.min.y + 46.0),
        );
        // Reveal when the pointer is over the top strip OR still over the
        // toolbar itself. Use the raw pointer position rather than
        // rect_contains_pointer, which is occlusion-aware and flickers
        // once the foreground overlay slides under the cursor.
        let show_toolbar = ctx.pointer_hover_pos().is_some_and(|p| {
            hover_zone.contains(p)
                || self
                    .diff_toolbar_rect
                    .is_some_and(|r| r.expand(2.0).contains(p))
        });
        // The whole struct, compared after the widgets have run — not a flag each
        // widget sets by hand. A fifth `DiffSettings` control that forgot the flag
        // would mutate the settings and skip both the stats invalidation and the
        // reload, leaving the pane on the old shape and the column on counts from
        // settings that no longer apply — and the omission would read as deliberate,
        // since `word_diff` beside them legitimately does not trigger a reload. It is
        // also more precise: `-` at context 0 and `+` at `MAX_DIFF_CONTEXT` set the
        // flag while changing nothing. `word_diff` is not a `DiffSettings` field, so
        // it stays excluded for free.
        let before = self.diff_settings;
        // Which control moved it decides only WHEN the diff is rebuilt, never
        // whether — the comparison above is still the one answer to that, so a
        // control added below and forgotten here reloads immediately, which is the
        // safe half of the choice.
        let mut wheeled = false;
        if show_toolbar {
            let area = egui::Area::new(egui::Id::unique("diff_opts_toolbar"))
                .order(egui::Order::Foreground)
                .fixed_pos(toolbar_pos)
                .show(ctx, |ui| {
                    egui::Frame::popup(ui.style()).show(ui, |ui| {
                        // Wrap onto a second line rather than run off the window. This is
                        // an `Area`, which does not scroll and whose `constrain` (on by
                        // default) CLIPS what does not fit and slides the rest left over
                        // the graph — so on a narrow window the right-hand controls were
                        // simply unreachable, with no scrollbar and no overflow menu to
                        // get at them. The row already needed ~1000pt for eight controls
                        // and every toggle added since has made it worse.
                        //
                        // The width has to be STATED: a bare `Area` reports a tiny
                        // `available_width` (see AGENTS.md's `Area` pitfall), so
                        // `horizontal_wrapped` left to itself would break after every
                        // widget. Given the panel's width it wraps only when it must, so
                        // a wide window is laid out exactly as before. The taller toolbar
                        // stays revealed because `show_toolbar` also tests the toolbar's
                        // own last rect, not just the fixed-height hover strip.
                        let margin = egui::Frame::popup(ui.style()).total_margin().sum().x;
                        ui.set_max_width((panel_rect.width() - margin).max(0.0));
                        ui.horizontal_wrapped(|ui| {
                            // The context controls in their own group, so the wheel
                            // target below is egui's own rect for them — the spacing
                            // between them included — rather than a union of their
                            // rects that a control added here must remember to join.
                            let group = ui.horizontal(|ui| {
                                ui.label("Context:");
                                let mut steps = -i32::from(ui.small_button("-").clicked());
                                // A cell fixed at the widest width the ceiling allows,
                                // so the number cannot widen at 9 → 10 and shove the
                                // `+` button out from under the pointer mid-scroll.
                                let font = self.fonts.font_id(Role::Ui);
                                let cell = egui::vec2(
                                    text_width(ui.painter(), CONTEXT_SAMPLE, &font),
                                    ui.spacing().interact_size.y,
                                );
                                let (_, rect) = ui.allocate_space(cell);
                                ui.painter().text(
                                    rect.center(),
                                    egui::Align2::CENTER_CENTER,
                                    self.diff_settings.context,
                                    font,
                                    ui.visuals().text_color(),
                                );
                                steps += i32::from(ui.small_button("+").clicked());
                                steps
                            });
                            // Scrolling anywhere over that group nudges the width too —
                            // the group and not just the number, a two-character cell
                            // too small to aim a wheel at. `rect_contains_pointer` is
                            // occlusion-aware, which is also what keeps the diff pane
                            // still while this reads the wheel: `ScrollArea` asks the
                            // same of its own rect and loses it to this foreground
                            // `Area`. Deliberately unlabelled — an `on_hover_text`
                            // would put an interactable tooltip layer under the
                            // pointer, which wins the hit-test and swallows the very
                            // wheel events this reads (see AGENTS.md's tooltip pitfall).
                            let mut steps = group.inner;
                            if ui.rect_contains_pointer(group.response.rect) {
                                // Outside the `input` closure — nesting two
                                // `Context` reads is egui's documented deadlock.
                                let zoom_modifier =
                                    ui.ctx().options(|o| o.input_options.zoom_modifier);
                                let wheel = ui.input(|i| {
                                    wheel_steps(
                                        &i.events,
                                        &mut self.diff_context_scroll,
                                        zoom_modifier,
                                        Wheel::Plain,
                                    )
                                });
                                wheeled |= wheel != 0;
                                steps += wheel;
                            }
                            // One clamp for all three adjusters — a fourth cannot be
                            // added past the width the rest of the UI is sized for.
                            if steps != 0 {
                                self.diff_settings.context = self
                                    .diff_settings
                                    .context
                                    .saturating_add_signed(steps)
                                    .min(MAX_DIFF_CONTEXT);
                            }
                            ui.add_space(12.0);
                            // Labels from `diff.rs`, which is also where a refusal reads
                            // them (`DiffSettings::hiding_label`) to name the control the
                            // reader has to come back here and untick.
                            ui.checkbox(&mut self.diff_settings.ignore_ws, diff::IGNORE_WS_LABEL);
                            ui.checkbox(
                                &mut self.diff_settings.ignore_blank_lines,
                                diff::IGNORE_BLANK_LINES_LABEL,
                            );
                            ui.checkbox(
                                &mut self.diff_settings.hide_deleted,
                                diff::HIDE_DELETED_LABEL,
                            );
                            ui.checkbox(&mut self.diff_settings.detect_renames, "Detect renames");
                            ui.checkbox(&mut self.diff_settings.detect_copies, "Detect copies");
                            // Word-diff only changes the render, so no diff
                            // reload. Emphasis fills lazily per viewport
                            // (ensure_visible_word_emphasis) at the top of
                            // the next frame — nudge one so an enable with
                            // no further input still emphasizes.
                            if ui.checkbox(&mut self.word_diff, "Word diff").changed()
                                && self.word_diff
                            {
                                ui.ctx().request_repaint();
                            }
                            // Likewise render-only, and with nothing to fill in
                            // afterwards: the widths were measured when the diff
                            // installed, so the next frame simply draws them.
                            ui.checkbox(&mut self.line_numbers, "Line numbers");
                            // Also render-only, and also needing nothing here: the
                            // render's `resync_wrap_index` builds an index on the
                            // frame after a tick and drops it on the frame after an
                            // untick, and reports EITHER as a move — which puts the
                            // reader back on the line they were reading, so the pane
                            // does not jump when the row count under it changes by a
                            // factor of ten.
                            ui.checkbox(&mut self.wrap, "Soft wrap");
                            // Which side of a change the pane shows. Render-only like
                            // the three toggles above — it hides rows and rebuilds
                            // nothing — so it stays out of `self.diff_settings` and
                            // out of the comparison below. Grouped in its own
                            // `horizontal` so the wrapped row breaks around the whole
                            // control rather than between the label and its options,
                            // the way the context adjusters are.
                            ui.add_space(12.0);
                            ui.horizontal(|ui| {
                                ui.label("Side:");
                                for s in diff::DiffSide::ALL {
                                    ui.selectable_value(&mut self.side, s, s.label());
                                }
                                // A refusal names itself. `SideIndex` falls back to
                                // the `Both` mapping past its run cap, so without
                                // this the pane would quietly ignore the mode the
                                // reader just picked and look like a bug in the
                                // filter rather than a limit of it.
                                if self.diff_sides.as_ref().is_some_and(|s| !s.active()) {
                                    ui.colored_label(SUBTEXT_DIM, "(too many change blocks)");
                                }
                            });
                        });
                    });
                });
            self.diff_toolbar_rect = Some(area.response.rect);
        } else {
            self.diff_toolbar_rect = None;
            // The toolbar's transient state, dropped together. The remainder has to
            // be cleared where "the toolbar is not live" is decided rather than
            // inside the group's own hover test: the closure above doesn't run at
            // all on the way out, which is the exit that actually happens.
            self.diff_context_scroll = 0.0;
        }
        if self.diff_settings != before {
            self.invalidate_stats_if_counts_changed(before);
            // A wheel step is one of a burst, and every step but the last names a
            // width the reader is scrolling past — so the patch is rebuilt once the
            // wheel stops (see `DIFF_LOAD_DEBOUNCE`). The number in the cell reads
            // `diff_settings` directly, so it still tracks the wheel frame by frame.
            // Clicks and checkboxes are self-limiting and load at once.
            if wheeled {
                self.defer_diff_load();
            } else {
                self.load_selected_diff();
            }
        }
    }

    /// The resizable file-list sidebar (right panel): draggable splitter, width
    /// persisted across runs (see `App::save`). Shown only when the selected commit
    /// touches files and the pane isn't blanked to the loading placeholder; returns
    /// the panel rect (for the divider line) when shown.
    fn show_file_sidebar(
        &mut self,
        ui: &mut egui::Ui,
        showing_placeholder: bool,
    ) -> Option<egui::Rect> {
        if self.diff_files.is_empty() || showing_placeholder {
            return None;
        }
        let saved_w = self.file_list_width;
        // Let the sidebar grow with the window — up to all but a readable
        // ~300px strip for the diff — so paths have room on wide screens.
        // Floor at the panel min (not 400) so the diff keeps its strip on
        // narrow windows too. `ui` here still spans the whole diff region
        // (the diff's central panel is carved out after this right panel).
        let max_w = (ui.available_width() - 300.0).max(FILE_LIST_MIN_W);
        let file_panel = egui::Panel::right("file_list_panel")
            .resizable(true)
            .default_size(saved_w)
            .min_size(FILE_LIST_MIN_W)
            .max_size(max_w)
            .frame(egui::Frame::NONE)
            .show(ui, |ui| {
                ui.label(
                    egui::RichText::new(format!("{} files", self.diff_files.len()))
                        .color(SUBTEXT)
                        .font(self.fonts.font_id(Role::Ui)),
                );
                ui.add_space(4.0);
                let mut file_scroll = egui::ScrollArea::vertical()
                    .id_salt("file_list")
                    .scroll_source(SCROLL_SOURCE);
                // Apply a queued per-commit restore (see
                // load_selected_diff) only once the sidebar shows the
                // diff it was queued for — never mid-load, when the
                // rows on screen still belong to the outgoing diff.
                let restore = self
                    .diff_load
                    .is_none()
                    .then(|| self.file_list_scroll_to.take())
                    .flatten();
                if let Some(y) = restore {
                    file_scroll = file_scroll.vertical_scroll_offset(y);
                }
                let file_scroll_out = file_scroll.show(ui, |ui| {
                    // The file the diff is scrolled into (None while
                    // still in the commit header) — highlighted below
                    // with the same accent the commit list uses for the
                    // selected row, so the list tracks the diff view.
                    //
                    // Where the pane is ABOUT to be, not where it was — see
                    // `pane_top_line` for why the live viewport is the wrong value on
                    // the frame a restore lands, and why a load in flight is the one
                    // case that wants it anyway.
                    let top = self.pane_top_line(self.diff_load.is_none());
                    let current_file = file_index_at_line_opt(&self.file_line_starts, top);
                    // Shared by every row this frame — the metric
                    // lookup takes the font lock, so don't repeat
                    // it per row (this list isn't virtualized).
                    let row_h = self.file_row_h(ui);
                    // Take the render cache out of self so the
                    // `&self` row draws can fill it while the
                    // row list is borrowed.
                    let mut cache = std::mem::take(&mut self.sidebar_cache);
                    cache.ensure(
                        self.diff_files.len(),
                        ui.available_width(),
                        ui.ctx().pixels_per_point(),
                    );
                    let mut frame = SidebarFrame {
                        row_h,
                        current_file,
                        current_rect: None,
                        cache: &mut cache,
                        pending_apply: None,
                        menu_salt: diff_menu_salt(self.current_diff_key.as_ref()),
                        any_menu_open: egui::Popup::is_any_open(ui.ctx()),
                    };
                    let mut scroll_to: Option<usize> = None;
                    for row in &self.file_rows {
                        match row {
                            FileListRow::Header { label, dim_len } => {
                                self.draw_dir_header(ui, label, *dim_len, row_h);
                            }
                            FileListRow::File {
                                idx,
                                label,
                                indented,
                                ..
                            } => {
                                let indent = if *indented { FILE_INDENT } else { 0.0 };
                                if let Some(li) =
                                    self.draw_file_row(ui, *idx, label, indent, &mut frame)
                                {
                                    scroll_to = Some(li);
                                }
                            }
                        }
                    }
                    // Hand the chosen request back the same way the clicked-file
                    // index is: out of `frame`, into a local, before `frame`'s
                    // borrow of `cache` (and the loop's borrow of `self.file_rows`)
                    // end — the dispatch below needs `&mut self`.
                    let pending_apply = frame.pending_apply.take();
                    let current_rect = frame.current_rect;
                    self.sidebar_cache = cache;

                    // Keep the tracked file in view, not merely accented — see
                    // `follow_tracked_file` for when, and `current_rect` for where.
                    //
                    // `Align::None` is a MINIMAL scroll, and the margin is what turns
                    // that from "flush against the edge" into "comfortably inside":
                    // the rect asked for is the row plus `FILE_LIST_FOLLOW_MARGIN_ROWS`
                    // of context each side, so the scroll travels far enough that the
                    // next several boundaries need none. Minimal is still the right
                    // mode underneath — a row already sitting inside the margin does
                    // not move at all, so clicking a file, which jumps the diff to a
                    // row the reader can already see, stays a no-op rather than a jolt.
                    //
                    // Capped at the viewport's own half-height: past that the expanded
                    // rect is taller than the visible area, which egui resolves by
                    // aligning one of its edges — so the row the margin exists to
                    // centre would end up pinned to an edge again, in a sidebar too
                    // short to show the context that was asked for.
                    if follow_tracked_file(
                        &mut self.file_list_tracked,
                        current_file,
                        restore.is_some() || self.diff_load.is_some(),
                    ) && let Some(rect) = current_rect
                    {
                        let margin = (FILE_LIST_FOLLOW_MARGIN_ROWS * row_h)
                            .min((ui.clip_rect().height() - rect.height()).max(0.0) / 2.0);
                        ui.scroll_to_rect(rect.expand2(egui::vec2(0.0, margin)), None);
                    }
                    // Ignore a click while a diff load is in flight:
                    // the sidebar still shows the OUTGOING diff, so
                    // the clicked line index is in its coordinates —
                    // the render deliberately preserves diff_scroll_to
                    // across the load, so the stale target would jump
                    // the INCOMING diff to an arbitrary line.
                    if let Some(li) = scroll_to
                        && self.diff_load.is_none()
                    {
                        self.diff_scroll_to = Some(DiffScrollTo::Line(li));
                    }
                    if let Some(req) = pending_apply {
                        self.request_apply(req);
                    }
                    // Breathing room so the last file isn't flush
                    // against the bottom edge.
                    ui.add_space(BOTTOM_PAD_ROWS as f32 * row_h);
                });
                // Live offset — what stash_current_diff remembers
                // for this commit when its diff is replaced.
                self.file_list_scroll = file_scroll_out.state.clamped_offset().y;
            });
        persist_on_resize_drag(
            ui,
            "file_list_panel",
            &mut self.file_list_width,
            file_panel.response.rect.width(),
        );
        Some(file_panel.response.rect)
    }

    /// Install the startup history once the walk lands, for the case where it hadn't
    /// finished by window creation. The diff goes through the same `StartupDiff`
    /// deferral, so the rows paint one frame before the diff is built.
    fn apply_pending_history(&mut self, ctx: &egui::Context) {
        if self.pending_history.is_none() {
            return;
        }
        // The real walk always wins, whenever it lands — before the deadline (the
        // usual case, and then no provisional row is ever shown) or after it,
        // replacing the approximate list.
        match self.pending_history.as_ref().map(mpsc::Receiver::try_recv) {
            Some(Ok(walk)) => {
                self.pending_history = None;
                self.pending_provisional = None;
                self.install_startup_history(walk, false, ctx);
                return;
            }
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                // The walker died without sending — a panic inside it, or its own
                // `Repository::discover` failing. Nothing else produces a list, and
                // what is on screen is not a usable stand-in: under `--all` or a
                // path filter there is no provisional list at all, so the window
                // would stay empty for the session with nothing on screen saying
                // why; and in the plain scope the approximate rows would be frozen
                // at `INITIAL_COMMITS`, because `history_is_provisional` blocks the
                // scroll extension and only a real install clears it.
                //
                // So retry, once, down the ordinary background path — never inline,
                // which is the 1.6s frame-loop stall this whole module is built to
                // avoid. One shot, not a loop: `pending_history` is cleared here, so
                // this arm cannot be reached again, and a repo that really is
                // unreadable installs an empty list and stops.
                log::warn!("gitkay: history walk ended without a result; retrying");
                self.pending_history = None;
                self.pending_provisional = None;
                self.dispatch_history_load(HistoryJobKind::Rebuild {
                    count: INITIAL_COMMITS,
                });
                return;
            }
            _ => {}
        }

        // Still walking. Once the deadline passes, show the approximate list rather
        // than an empty window — but only once, and never over the real one.
        if !self.history_is_provisional
            && self.history_wait_since.elapsed() >= PROVISIONAL_HISTORY_DELAY
            && let Some(Ok(commits)) = self
                .pending_provisional
                .as_ref()
                .map(mpsc::Receiver::try_recv)
        {
            self.pending_provisional = None;
            self.install_startup_history(
                HistoryWalk {
                    commits,
                    oids: None,
                    // Provisional: no notice is computed for it at all, so there is
                    // nothing for a tip answer to phrase.
                    tip: TipPaths::Unknown,
                },
                true,
                ctx,
            );
        }
        // Poll rather than block: neither walk has an egui Context to wake us with.
        ctx.request_repaint_after(POLL_TICK);
    }

    /// Install a startup commit list, real or provisional.
    ///
    /// The ONE definition of what a loaded commit list sets — `new` calls it too, on
    /// the empty app it builds, rather than deriving and installing inline. It used to
    /// do both, and the two had already drifted: `new` left `startup_auto_selected` as
    /// `None` where this records the row it picked, which was harmless only for as long
    /// as nothing but `history_is_provisional` read that field, an argument no comment
    /// made and nothing checked.
    ///
    /// A list replacing a PROVISIONAL one keeps the reader's selection by oid instead
    /// of resetting: by then they may have clicked, and the whole point of showing
    /// early rows is that they are usable.
    ///
    /// "The reader's" is the load-bearing word, and it is why the app's own pick is
    /// remembered rather than merely the selection. The provisional list holds no
    /// virtual rows — the probes that decide those cost 162ms + 358ms, far past the
    /// deadline — so its auto-pick is the tip commit where the real list's is
    /// "Uncommitted changes". Carrying that over would open a slow repo on the tip
    /// commit while every other repo opens on the working tree, so a reader with
    /// local edits on a 67k-commit checkout would simply not be shown them. A reader
    /// who re-clicked that same already-selected row is the one case this cannot
    /// tell from no click at all, and it lands them on the standard startup state.
    fn install_startup_history(
        &mut self,
        walk: HistoryWalk,
        provisional: bool,
        ctx: &egui::Context,
    ) {
        let HistoryWalk { commits, oids, tip } = walk;
        let t = std::time::Instant::now();
        let chosen_by_reader = self
            .history_is_provisional
            .then(|| self.selected_oid())
            .flatten()
            .filter(|oid| Some(*oid) != self.startup_auto_selected);
        let derived = derive_from_commits(&commits);
        self.commits = commits;
        self.install_derived(derived);
        if !provisional {
            self.refresh_scope_notice(&tip);
        }
        // A provisional list is never "all there is", however short: the real walk
        // decides that. Leaving it true would also let the scroll extension run
        // against a prefix load_commits_tail cannot resume from.
        self.all_loaded = !provisional && real_commit_count(&self.commits) < INITIAL_COMMITS;
        self.history_is_provisional = provisional;
        // A provisional list has no cacheable walk behind it; the real one that
        // replaces it brings the oids with it.
        self.history_oids = oids;
        // A query typed while the list was empty matched nothing; re-run it now
        // that there are rows to match — and, for a hash none of them holds, look
        // past them, which `reveal_unloaded_sha` declined to do before the real list
        // was here. Any reveal state was about the list this one replaces.
        self.refresh_search_matches();
        self.sha_reveal = None;
        self.absent_prefix = None;
        self.reveal_unloaded_sha();
        // The selection, and with it the branch highlight, which holds row INDICES.
        // This list is a different list: the real one prepends the working-tree rows
        // the provisional one has none of, so an index computed against that one
        // names a different commit here. Carrying a reader's choice over therefore
        // goes through `set_selected`, which recomputes the highlight exactly as a
        // click does; the app's own pick clears it, which is the empty-highlight
        // state `new()` starts in and the reason nothing is dimmed before the reader
        // has chosen a row.
        if let Some(i) =
            chosen_by_reader.and_then(|oid| self.commit_index_by_oid.get(&oid).copied())
        {
            self.startup_auto_selected = None;
            self.set_selected(i);
        } else {
            self.selected = startup_selection(&self.commits, self.scope.combined);
            self.startup_auto_selected = self.selected_oid();
            self.branch_highlight.clear();
        }
        self.startup_diff = if self.selected.is_none() {
            StartupDiff::Done
        } else {
            StartupDiff::NeedsPaint
        };
        log::debug!(
            "perf: startup: {} history installed ({} rows) {:?}",
            if provisional { "provisional" } else { "real" },
            self.commits.len(),
            t.elapsed()
        );
        ctx.request_repaint();
    }

    /// Drop everything a CHANGED set of textconv drivers has made stale.
    ///
    /// `Textconv::invalidate` — which the `.git` reload calls — makes the next diff
    /// re-read git config, and on its own that changed nothing the reader could see.
    /// Two caches sit in front of it, and neither records which command produced an
    /// entry: the in-memory LRU (whose `DiffCacheKey` has no driver field) and
    /// `~/.cache/gitkay/diffs` (whose `StoreContext` is fingerprinted once, at startup,
    /// on the prune thread). So editing `diff.<name>.textconv` to fix a file stuck on
    /// `Binary files … differ` kept serving the old command's output until a restart —
    /// and a driven row is the slow kind that clears `min_build_ms`, so the store hit
    /// was the likely case.
    ///
    /// The detection comes from the worker that re-resolved the map rather than from
    /// here, because resolving needs a `Repository` and opening one on the frame loop is
    /// the IO this app keeps off it. See `Textconv::drivers_changed`.
    ///
    /// **The displayed diff is re-loaded from here**, and that is not belt-and-braces:
    /// it is the very row the reader edited the driver to fix, and nothing else would
    /// rebuild it. A reload does end in `load_selected_diff` — but the fingerprint
    /// arrives from a worker, so it can (and on a settled view usually does) land after
    /// that call has already run. The rebuild is possible at all because the fingerprint
    /// is part of `DiffCacheKey`: without it `load_selected_diff` early-returns on an
    /// identical key and `install_preferring_cache` would drop the result on arrival.
    fn apply_driver_change(&mut self) {
        if let Some(fingerprint) = self.diff_deps.textconv.drivers_changed() {
            log::debug!("textconv: drivers changed — dropping diffs built under the old ones");
            // One store, for both halves of the key. It moves HERE, before the rebuild
            // is dispatched below: `DiffStore::key` reads it at load time, so a build
            // that starts first computes the key the pre-edit entries were written
            // under and is served one of them — deterministically on the synchronous
            // fallback path, where `dispatch_diff_load` runs `build_or_load` inline on
            // the UI thread. The reader's fix would then reload the pane to the
            // identical broken output, out of `~/.cache/gitkay/diffs`. This lands
            // whether or not the store has been opened yet, the cell being the app's own.
            self.diff_drivers.store(fingerprint, Ordering::Relaxed);
            // Entries under the old fingerprint can no longer be reached, so this frees
            // memory rather than deciding anything — including for a warm still running
            // under the pre-edit map, whose result now fails `key_is_current` and is
            // dropped instead of landing back in the cache this just emptied.
            reaper::dispose_all(self.diff_cache.retain_keys(|_| false));
            // The commit-list column is the third cache holding the old driver's
            // answers, and `CommitStats` records nothing about which driver produced
            // them: `cache_diff` harvests a driven row's `+`/`-` off its diff, so
            // every row the band reached under the broken command sits in
            // `commit_stats` as `+0 -0`. `stats_targets` skips an entry that has
            // already `answered()`, so nothing re-queues them and they disagree with
            // the sidebar for the session. Bumping the epoch and clearing
            // `stats_submitted` (which `invalidate_commit_stats` does) is what makes
            // the next dispatch re-ask.
            self.invalidate_commit_stats();
            if let Some(pool) = &self.prefetch_pool {
                pool.drivers_changed();
            }
            // The store keeps its entries; they simply stop being reachable, since the
            // fingerprint joins their key.
            self.load_selected_diff();
        }
    }

    /// Apply deferred fonts once an off-thread build finishes — the startup
    /// cold fontdb scan that outlived window init, or a config-reload rebuild.
    /// Until they land, keep waking at a modest cadence so the swap happens
    /// promptly — the off-thread builder has no Context handle to wake us itself.
    fn apply_pending_fonts(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.pending_fonts {
            match rx.try_recv() {
                Ok((font_defs, warnings)) => {
                    ctx.set_fonts(font_defs);
                    // The sidebar's cached galleys bake the old glyph definitions;
                    // rebuild them lazily under the new ones.
                    self.sidebar_cache = SidebarCache::default();
                    if !warnings.is_empty() {
                        self.config_error_toast = Some(std::time::Instant::now());
                    }
                    self.pending_fonts = None;
                    log::debug!("perf: deferred fonts applied");
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(POLL_TICK);
                }
                Err(mpsc::TryRecvError::Disconnected) => self.pending_fonts = None, // builder died; keep defaults
            }
        }
    }

    /// Ctrl/cmd-scroll zooms the whole UI, a notch per `ZOOM_STEP` — the same
    /// scale egui's built-in Ctrl+±/Ctrl+0 moves, so the wheel and the keyboard
    /// are one setting and not two. Nothing here has to notice the keyboard's
    /// half: the factor is read from the `Context` and every cache the scale
    /// invalidates is keyed on it (`SidebarCache::ensure`).
    ///
    /// It scales rather than resizing text: every length here is in points, so
    /// `zoom_factor` takes the rows, the gutters and the sidebar with the glyphs,
    /// where a font-size change would leave the layout around them at the old size.
    ///
    /// Read window-wide (`Context`, not a hovered widget) because a zoom is not
    /// aimed at anything, and unlike the toolbar's context wheel it is not
    /// occlusion-tested: egui hands ctrl-scroll to nobody else — `InputState`
    /// routes it to `zoom_factor_delta` instead of `smooth_scroll_delta`, so the
    /// `ScrollArea` under the pointer does not also move.
    ///
    /// **Persisted, and not as a convenience**: eframe's window geometry is stored
    /// divided by the live zoom and rebuilt multiplied by whatever the `Context`
    /// holds at startup, so the factor has to survive a restart for those two to
    /// agree — see `persist_egui_memory`. It rides in egui's own memory blob
    /// rather than a key of this app's, because only that is loaded before the
    /// window exists; nothing here saves or restores it. The `[text]` sizes remain
    /// the permanent per-role knob, which this scales on top of.
    fn apply_zoom(&mut self, ctx: &egui::Context) {
        // Read before `input`, not inside it: both take a `Context` read lock, and
        // nesting them is the deadlock egui warns about.
        let zoom_modifier = ctx.options(|o| o.input_options.zoom_modifier);
        let steps = ctx
            .input(|i| wheel_steps(&i.events, &mut self.zoom_scroll, zoom_modifier, Wheel::Zoom));
        if steps != 0 {
            // From the LIVE factor, which `set_zoom_factor` does not write until
            // the next pass begins: counting from a value written this frame would
            // land on it again and swallow the notch. The snap and the clamps are
            // `zoom_target`'s, which is egui's keyboard zoom to the ulp.
            ctx.set_zoom_factor(zoom_target(ctx.zoom_factor(), steps));
        }
    }

    /// Auto-reload when git refs change, debounced: a new .git event (re)arms
    /// a timer, and the reload runs only once the writes settle. This collapses
    /// the burst of ref/index churn from a rebase or fetch into a single
    /// (synchronous) history walk instead of one per event.
    fn handle_git_reload(&mut self, ctx: &egui::Context) {
        if self.needs_reload.swap(false, Ordering::Relaxed) {
            self.reload_armed_at = Some(std::time::Instant::now());
        }
        if debounce_expired(&mut self.reload_armed_at, RELOAD_DEBOUNCE, ctx) {
            // `.git/config` is under the watcher, so this is where a
            // `diff.<name>.textconv` edit takes effect — and editing one is how a
            // reader FIXES a file stuck on `Binary files … differ`. The driver map
            // is resolved once by the first worker to build a diff, so without this
            // the fix needs a restart. It also re-arms every command that hung, and
            // gives a config read that failed once (an EMFILE while eight workers
            // open handles) a second chance instead of leaving textconv off for the
            // session.
            //
            // Dropping the map is necessary and NOT sufficient: the two caches in
            // front of it record no command, so the fix would re-resolve and change
            // nothing on screen. `apply_driver_change` is the other half, and it
            // runs when the next build reports that the map really moved.
            self.diff_deps.textconv.invalidate();
            // Which needs something to re-resolve it, and on a settled view of a
            // clean worktree nothing does: the closing `load_selected_diff` hits its
            // identical-key early return, the prefetch band is already warm so every
            // target is filtered out by `diff_cache.contains`, and no virtual row
            // means no stats job either. So the edit was re-resolved by nobody and
            // the fix appeared to need a restart. This asks explicitly, on a worker
            // that owns a repo handle — resolving needs one, and opening it here is
            // the IO this app keeps off the frame loop.
            self.dispatch_driver_resolve(ctx);
            // The latch `invalidate` just re-armed has a counterpart in the band:
            // rows dropped for a conversion that failed are remembered by the
            // coordinator, and nothing else would ever let them back in.
            if let Some(pool) = &self.prefetch_pool {
                pool.retry_unconverted();
            }
            // And the same latch has a counterpart on SCREEN, which nothing else
            // reaches. The displayed diff may be the raw fallback one overrun of
            // `TEXTCONV_TIMEOUT` produced, and `textconv_failed` is not part of
            // `DiffCacheKey` — so the closing `load_selected_diff` takes its
            // identical-key early return, and `install_preferring_cache` would drop
            // the result even if it did not. Meanwhile the band re-warms that row
            // successfully, so the cache ends up holding the converted patch while
            // the pane keeps `Binary files … differ` until the reader navigates
            // away and back. Dropping the displayed key states what is true — the
            // content on screen is not a valid answer for it — which is what
            // `apply_driver_change` gets for free from the fingerprint moving.
            if self.diff_textconv_failed {
                self.diff_content_stale = true;
                self.load_selected_diff();
            }
            // The virtual rows' content moved; every real commit's stats
            // stay valid, so drop exactly those rather than the map. Asked
            // through `CommitKind::of`, the single oid → kind mapping —
            // never by comparing the sentinel oids here.
            self.commit_stats
                .retain(|oid, _| !CommitKind::of(*oid).is_virtual());
            // Retry failed rows: a reload is exactly when a previously
            // unreadable object may have become readable again. See
            // `retry_failed_stats`.
            retry_failed_stats(&mut self.commit_stats);
            // Rebuild on a worker (the walk stalls the frame loop on a
            // long-loaded history); the result lands in drain_history_results,
            // which re-anchors the selection and refreshes the diff.
            let count = real_commit_count(&self.commits).max(INITIAL_COMMITS);
            self.dispatch_history_load(HistoryJobKind::Rebuild { count });
        }
    }

    /// Fire the debounced search diff load once typing has paused (see
    /// `jump_to_current_match_deferred`) — the same arm/expire shape as
    /// `handle_git_reload`.
    fn handle_deferred_diff_load(&mut self, ctx: &egui::Context) {
        if debounce_expired(&mut self.deferred_diff_load_at, DIFF_LOAD_DEBOUNCE, ctx) {
            self.load_selected_diff();
        }
    }

    /// Live-reload the config when its file changes: fonts (off-thread rebuild),
    /// theme/syntax/bands (re-palette + re-highlight), and the diff-shaping and
    /// layout settings (re-diff / row rebuild as needed). On a parse error, keep
    /// the current state and flash a toast — never blank the UI.
    fn handle_config_reload(&mut self, ctx: &egui::Context) {
        let armed = self.needs_config_reload.swap(false, Ordering::Relaxed);
        if !armed {
            return;
        }
        let Some(ref p) = self.config_path else {
            return;
        };
        match config::read_config(p) {
            Ok(cfg) => {
                // The role map (sizes/families) is cheap — apply it now. The
                // FontDefinitions rebuild can hit fontdb's system scan (~150ms,
                // up to ~1.5s on a cold font cache) when a named family isn't
                // cached, so it builds off-thread and lands via the
                // pending_fonts poll — the same path as the startup cold scan,
                // which also surfaces the thread's font warnings as the toast.
                self.fonts = Fonts::from_config(&cfg);
                // The sidebar's cached galleys bake the old font metrics; rebuild
                // them lazily under the new role map.
                self.sidebar_cache = SidebarCache::default();
                let mut warned = false;
                self.pending_fonts = spawn_font_build(Some(cfg.clone()));
                if self.pending_fonts.is_none() {
                    // Rare spawn failure: build inline (blocking) rather
                    // than dropping the font change. self.fonts is already
                    // set (Fonts::from_config above).
                    let (defs, warns) = config::build_fonts(&cfg);
                    ctx.set_fonts(defs);
                    warned |= !warns.is_empty();
                }
                // Same resolve-and-warn path as startup (stderr now, toast below),
                // so config typos aren't silent on a headless desktop.
                let (new_theme, new_diff_bg, visuals_warned) = resolve_config_visuals(&cfg);
                warned |= visuals_warned;
                // Compared and assigned WHOLE, the way `DiffSettings` is below and for
                // the same reason: a fifth span setting joins both for free, where the
                // four-term chain this replaced would have compiled unchanged without
                // it and left every cached diff on yesterday's colours for the session.
                let new_spans = SpanSettings {
                    enabled: cfg.diff.syntax,
                    theme: new_theme,
                    diff_bg: new_diff_bg,
                    languages: cfg.diff.languages.clone(),
                };
                if new_spans != self.span_settings {
                    // No cache clear and no span epoch. Every one of these settings is
                    // now either IN `DiffCacheKey` — `theme`, `enabled`, and
                    // `languages` through its fingerprint — or reaches no span at all,
                    // which is `diff_bg`: it decides `added_bg`/`deleted_bg`, read live
                    // from `self.diff_palette` by `diff_row_job` at render time and
                    // never baked into a `Span`. So a stale entry MISSES, and a warm
                    // still running under the old map comes back failing
                    // `key_is_current` and is dropped as stale-keyed.
                    //
                    // That is strictly better than the clear it replaces, which threw
                    // away the whole warm band for a `diff_bg` tweak that invalidated
                    // nothing — and it needs no counterpart for the in-flight warms the
                    // clear could not reach, which is what `span_gen` existed to do.
                    self.set_span_settings(new_spans);
                    // If syntax was just turned off, drop any in-flight prewarm
                    // receiver: it would otherwise linger as a dead channel, and
                    // on re-enable a still-warming thread could leave the diff
                    // plain (the Empty branch returns and the thread's single
                    // request_repaint already fired). Re-enabling then takes the
                    // synchronous build path.
                    if !self.span_settings.enabled {
                        self.prewarm_rx = None;
                    }
                    // Refresh the theme-derived palette (used by the syntax-off
                    // render and as the pre-highlighter fallback) and rebuild
                    // the highlighter for the new theme. When a highlighter
                    // exists, take the palette from its rebuild so the theme
                    // blob is loaded once, not twice; a new Arc leaves any
                    // in-flight worker holding the old one valid.
                    if let Some(old_hl) = self.highlighter.take() {
                        let new_hl = old_hl.reconfigured(
                            self.span_settings.theme,
                            self.span_settings.diff_bg,
                            &self.span_settings.languages,
                        );
                        self.diff_palette = new_hl.palette().clone();
                        self.highlighter = Some(Arc::new(new_hl));
                    } else {
                        self.diff_palette = highlight::palette_for(
                            self.span_settings.theme,
                            self.span_settings.diff_bg,
                        );
                    }
                    // Re-highlight the visible diff under the new settings.
                    // Reset live spans to None so the worker re-colours every
                    // file (the skip-done filter would otherwise keep the old
                    // theme's colours), preserving the invariant that a `Some`
                    // spans value always reflects the current (theme, enabled).
                    // One vector, not a write through every row: the rows are
                    // shared with a worker that may still be reading them, and
                    // none of them says anything about colour any more.
                    reaper::dispose(self.diff_spans.take_all());
                    // Re-key the live diff so its eventual stash lands under the
                    // new span settings — and ONLY those (`respan`): the displayed
                    // diff keeps the settings it was built with, which are not
                    // `diff_settings` while a toolbar rebuild is still in flight.
                    self.current_diff_key = self
                        .current_diff_key
                        .take()
                        .map(|k| respan(&k, &self.diff_cache_key(k.oid)));
                    // Bumps the generation so an in-flight old-theme worker's
                    // queued spans are dropped, not applied for a frame.
                    self.invalidate_diff_highlight();
                }
                // show_stats changes the diff DATA (the stat lines appear or
                // vanish), so a change to it needs a full rebuild, not just a
                // re-highlight. Update the field first so the rebuild keys/builds
                // under the new value; the new cache key misses and rebuilds,
                // stale entries evict. Reload at most once, even when several
                // config keys flip in the same save.
                // Everything the toolbar owns passes through untouched — config has
                // no key for any of it (the ownership split lives in
                // `config_diff_settings`). Comparing the whole DiffSettings means a
                // field added to it can't silently skip the reload.
                // `[cache] min_build_ms` applies live like every other key — the
                // template promises it, and the store is shared as an `Arc`, so
                // the threshold moves in place rather than needing a reopen (which
                // would re-fingerprint the repo on the UI thread).
                if let Some(store) = store_of(&self.diff_deps.store) {
                    store.set_min_build(std::time::Duration::from_millis(cfg.cache.min_build_ms));
                }
                let before_settings = self.diff_settings;
                let new_settings =
                    config_diff_settings(&cfg.diff, ToolbarDiffSettings::of(self.diff_settings));
                let reload_diff = new_settings != self.diff_settings;
                self.diff_settings = new_settings;
                self.invalidate_stats_if_counts_changed(before_settings);
                // Config owns the column's shape. Switching it off entirely:
                // nothing will read the map again, so there is no reason to hold
                // the memory, and a later re-enable should recompute against
                // whatever the settings are then rather than serve entries built
                // under these.
                //
                // Switching line_count ON needs nothing here: `stats_targets`
                // asks whether a cached entry satisfies the current `StatsWant`,
                // so the FilesOnly entries re-queue themselves and the file
                // counts stay on screen while the line counts fill in.
                let stats_off = !cfg.commit_list.any();
                self.commit_list_cfg = cfg.commit_list;
                if stats_off {
                    self.invalidate_commit_stats();
                }
                // The file-list layout is render-only: it decides the order files are
                // read in, in both the sidebar and the pane, but changes no diff data
                // — which is why it stays out of `DiffSettings` and neither cache is
                // invalidated here. Update it before any reload so the reload lays
                // both out under the new layout in one pass; if nothing reloads,
                // re-lay them here for a layout-only change.
                let layout_changed = self.file_list != cfg.diff.file_list;
                self.file_list = cfg.diff.file_list;
                if reload_diff {
                    self.load_selected_diff();
                } else if layout_changed {
                    self.resync_file_layout();
                }
                self.config_error_toast = warned.then(std::time::Instant::now);
            }
            Err(e) => {
                log::warn!("{e}");
                self.config_error_toast = Some(std::time::Instant::now());
            }
        }
    }

    /// Drain the three worker channels: install a finished async diff load, apply
    /// finished highlight batches, and cache prefetched neighbour diffs — then,
    /// once the current diff is fully coloured, warm the visible commit window.
    fn drain_worker_results(&mut self, ctx: &egui::Context) {
        // Install a finished async diff load (the selected commit's diff, computed off
        // the UI thread). Only the latest dispatch's result is displayed; an older one
        // (the user moved on) fails the epoch check — but if it computed successfully we
        // still cache it, so returning to that commit is instant instead of recomputing.
        while let Ok(result) = self.diff_load_rx.try_recv() {
            let DiffLoadResult { epoch, key, data } = result;
            // This worker has delivered — clear its tracking BEFORE anything below
            // can re-dispatch, or the new dispatch would "adopt" the dead worker.
            // (A virtual result's content-keyed `key` was never tracked; no-op.)
            self.inflight_loads.remove(&key);
            let current_epoch = self.diff_load_epoch.is_current(epoch);
            let facts = ArrivalFacts {
                source: ArrivalSource::Foreground { current_epoch },
                has_data: data.is_some(),
                build_failed: data.as_ref().is_some_and(DiffData::build_failed),
                // A stale-epoch result the UI is nonetheless waiting on: the user
                // bounced back to this commit while its (superseded, but tracked and
                // adopted) load was still running. Install it like a current one.
                // Asked only for a stale epoch — every row that reads it is decided
                // by `current_epoch` first.
                awaited: !current_epoch && self.awaiting(&key),
                key_current: self.key_is_current(&key),
                real_commit: is_real_commit(key.oid),
                shown: self.current_diff_key.as_ref() == Some(&key),
                cached: self.diff_cache.contains(&key),
            };
            match (arrival(facts), data) {
                // Only its key can be behind (span fields; `arrival`, row 1), which
                // `install` re-keys.
                (Arrival::Install, Some(data)) => self.install(&key, data),
                (Arrival::Cache, Some(data)) => {
                    // Superseded but successfully computed, and still a valid entry
                    // (`arrival`, row 3). Logged: this compute never reached the
                    // screen — repeats of this line are the duplicate-work signal that
                    // exposed the pre-dedupe stacking.
                    log_superseded_result(&key, &data);
                    self.cache_diff(key, data);
                }
                // The current load failed (the repo was momentarily unavailable, or the
                // build itself failed). Stop the spinner and clear the pane — keeping
                // the previous commit's diff would misattribute it to the now-selected
                // commit. Stashed first so a revisit is instant; re-selecting this
                // commit retries.
                (Arrival::ClearPane, data) => {
                    reaper::dispose(data);
                    self.clear_failed_load();
                }
                // The adopted worker turned out to have bailed pre-compute (it was
                // superseded before it started, then the user bounced back). Nothing
                // else will deliver this diff — dispatch a fresh load. No retry loop:
                // that fresh load runs under the current epoch, so its failure clears.
                (Arrival::Redispatch, data) => {
                    reaper::dispose(data);
                    self.load_selected_diff();
                }
                // A superseded failure or pre-compute bail: nothing to install,
                // but log it — during the dedupe diagnosis the open question was
                // "did that worker ever report?", and this line is the answer.
                (Arrival::Drop(DropReason::Bailed), data) => {
                    reaper::dispose(data);
                    log::debug!("diff-load: superseded bail/failure for {}", key.oid);
                }
                (Arrival::Drop(reason), Some(data)) => {
                    log_superseded_result(&key, &data);
                    reaper::dispose(data);
                    // `cache_diff` used to be the one refusing this, and said so.
                    if reason == DropReason::BuildFailed {
                        log_failed_build_not_cached(key.oid);
                    }
                }
                (Arrival::Install | Arrival::Cache | Arrival::Drop(_), None) => {
                    unreachable!("arrival installs, caches or drops rows only when they arrived")
                }
            }
        }

        // Apply finished background-highlight results (one batch per file) for
        // the current diff; drop stale ones (the diff or theme changed since the
        // worker was spawned).
        while let Ok(msg) = self.highlight_rx.try_recv() {
            match msg {
                HighlightMsg::Batch { generation, lines }
                    if self.diff_generation.is_current(generation) =>
                {
                    for (i, spans) in lines {
                        // `set` drops a row past the end, which is what `get_mut` did
                        // here before: a batch is computed against a snapshot and can
                        // outlive it.
                        self.diff_spans.set(i, spans);
                    }
                }
                // The pass that was colouring the displayed diff has ended, however it
                // ended: nothing more is competing with the band. A superseded pass's
                // `Settled` is dropped by the same generation check that drops its
                // batches — the pass that superseded it is the one still running.
                HighlightMsg::Settled { generation }
                    if self.diff_generation.is_current(generation) =>
                {
                    self.highlight_settled = true;
                }
                _ => {}
            }
        }
        self.ensure_diff_highlighted(ctx);

        // Apply prefetched neighbour diffs into the cache. Skip one that became the
        // live diff in the meantime (load_selected_diff owns that key), and drop one
        // whose settings no longer match the current ones: a prefetch dispatched under
        // an old context/theme/etc finishes with a key pinning those old settings, so
        // it could never be hit again and would only bloat the LRU. (Settings unchanged
        // but selection moved still matches — those neighbour diffs stay useful.)
        //
        // An adopted warm's claim is read BEFORE the drain and decided after it
        // (`drain_warms`): a warm sends before it releases its claim, so a claim already
        // gone here means its result, if any, is drained below. `true` means it ended
        // undelivered — it failed or was dropped before it built, or it was delivered
        // under a key whose diff-shaping inputs moved after it was adopted, which
        // `take_warm` declines to install — so build it in the foreground. With the
        // claim gone `adopt_warm` cannot adopt again, so this is a real load.
        if drain_warms(self) {
            if let Some(k) = self.adopted_warm.take() {
                log::debug!(
                    "diff-load: the warm for {} ended undelivered; building it",
                    k.oid
                );
            }
            self.load_selected_diff();
        }
        // Nothing wakes the UI when a claim is released without a send, and a
        // same-oid rebuild's wait schedules no ticks of its own: keep looking while
        // the reader waits on a warm.
        if self.waiting_on_adopted() {
            ctx.request_repaint_after(LOADING_TICK);
        }
        // Once the current diff is fully coloured, warm the band around the visible
        // rows (nearest-first): once per settled diff, and again whenever the view has
        // scrolled half a window off the range the last dispatch was aimed at. Without
        // the scroll trigger the band would only ever follow the *selection*, and a
        // wheel-scroll two pages down would land entirely cold.
        //
        // No longer gated on syntax being enabled: a `DiffOnly` row needs no
        // highlighter, so with `[diff] syntax = false` — where nothing was prefetched
        // at all before — every row now warms diff-only.
        let current_gen = self.diff_generation.current();
        let settled_diff_unwarmed = self.prefetched_gen != current_gen;
        let scrolled_off_band = view_moved_enough(&self.prefetched_view, &self.commit_view_range);
        // Where the reader is NOW, every frame: the tokenizer ranks its queue against it,
        // and a dispatch only runs when the band needs re-aiming — arrow-keying within an
        // already-warm band submits nothing.
        if let (Some(pool), Some(sel)) = (&self.prefetch_pool, self.selected) {
            pool.aim(prefetch_anchor(sel, &self.commit_view_range));
        }
        if settled_diff_unwarmed || scrolled_off_band {
            // Still never compete with the foreground diff's own colouring: the reader
            // is looking at that, not at a row they might scroll to. With syntax OFF
            // there is no colouring to compete with — and no pass is ever started, so
            // the question is not asked in that mode at all.
            //
            // `highlight_settled` is reported by the pass rather than derived from the
            // diff, so both triggers can ask on every frame for nothing. It used to be
            // an O(lines) scan behind a per-generation memo, because the scroll trigger
            // stays true for every frame until a dispatch actually succeeds.
            let syntax = self.span_settings.enabled;
            let have_highlighter = self.highlighter.is_some();
            if !self.awaiting_first_diff()
                && band_warmable(syntax, have_highlighter, self.highlight_settled)
            {
                self.prefetched_gen = current_gen;
                self.dispatch_prefetch(ctx);
            }
        }
    }

    /// Global keyboard handling for the frame: focus-search-on-type, Up/Down
    /// (match cycling or selection), PageUp/Down (file jumps), and Space /
    /// Shift+Space (half-page diff scroll).
    fn handle_keys(&mut self, ctx: &egui::Context, search_id: egui::Id) {
        // Escape dismisses a write error. The overlay itself cannot do it: it is
        // `interactable(false)` on purpose (an interactable layer over the diff
        // steals the hit-test and silently eats wheel input — see AGENTS.md), so
        // clicking it does nothing. Only the success branch of `show_apply_status`
        // expires on its own, so without this an error box sits over the bottom
        // of every diff for the rest of the session.
        //
        // Not while a context menu is open, though. egui's `Popup` decides to
        // close on Escape by READING the key (`key_pressed`) when it draws, which
        // happens later in the frame — so consuming it here deletes the event
        // first and leaves the menu stuck open, having silently dismissed the
        // error instead. The menu is what the user is looking at; let it have the
        // key, and the error goes on the next press.
        if !egui::Popup::is_any_open(ctx)
            && self
                .apply_status
                .as_ref()
                .is_some_and(|&(_, is_error, _)| is_error)
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            self.apply_status = None;
        }

        // Alt+B / Alt+O / Alt+N pick which side of a change the diff pane shows.
        //
        // ABOVE the search-focus block below, and with a modifier rather than a bare
        // letter, because any printable keypress focuses the search bar — so `o` and
        // `n` are not available to bind. Consuming the key here is not enough on its
        // own: `Event::Text` is a separate event from `Event::Key` and carries no
        // modifiers of its own, so the guard on the focus test is what stops a layout
        // that emits text for Alt+letter opening search alongside this. Alt+letter
        // should never start a search regardless.
        for (key, side) in [
            (egui::Key::B, diff::DiffSide::Both),
            (egui::Key::O, diff::DiffSide::Old),
            (egui::Key::N, diff::DiffSide::New),
        ] {
            if ctx.input_mut(|i| i.consume_key(egui::Modifiers::ALT, key)) {
                // Render-only: the render's `resync_side_index` rebuilds the index on
                // the next frame and reports the move, which puts the reader back on
                // the line they were reading. Nothing to reload and nothing to
                // invalidate.
                self.side = side;
            }
        }

        // Any printable keypress when search bar is not focused → focus it. The literal
        // Space is the one exception: it's the diff page-scroll key, so it must not open
        // search (you'd never start a search with a leading space anyway). Only ' ' is
        // excluded — other whitespace (Tab, NBSP, …) still focuses and types normally.
        let mut search_has_focus = ctx.memory(|m| m.has_focus(search_id));
        if !search_has_focus {
            let has_text_event = ctx.input(|i| {
                !i.modifiers.alt
                    && i.events.iter().any(
                        |e| matches!(e, egui::Event::Text(t) if !t.is_empty() && t.as_str() != " "),
                    )
            });
            if has_text_event {
                ctx.memory_mut(|m| m.request_focus(search_id));
                // Focus takes effect this frame; route keys to search accordingly.
                search_has_focus = true;
            }
        }

        // Up/Down: cycle through search matches when the search bar is focused,
        // otherwise move the commit-list selection (view follows minimally).
        let arrow_delta: isize = ctx.input_mut(|i| {
            consume_dir(
                i,
                (egui::Modifiers::NONE, egui::Key::ArrowDown),
                (egui::Modifiers::NONE, egui::Key::ArrowUp),
            )
        });
        if arrow_delta != 0 {
            if search_has_focus {
                if !self.search_matches.is_empty() {
                    let len = self.search_matches.len() as isize;
                    self.search_cursor =
                        (self.search_cursor as isize + arrow_delta).rem_euclid(len) as usize;
                    self.jump_to_current_match();
                }
            } else if !self.commits.is_empty() {
                let last = self.commits.len() as isize - 1;
                let new = self
                    .selected
                    .map_or(0, |s| (s as isize + arrow_delta).clamp(0, last) as usize);
                if Some(new) != self.selected {
                    self.select_loaded(new);
                    self.graph_scroll_to = Some((new, None));
                }
            }
        }

        // PageDown / PageUp: jump to the next / previous file in the diff. Handled
        // even while the search field is focused — a single-line field has no use for
        // these keys. Skipped when a commit switch already queued a scroll restore this
        // frame (diff_scroll_to set), so the new commit's diff still opens at its
        // remembered position (or the top).
        let page_delta: isize = ctx.input_mut(|i| {
            consume_dir(
                i,
                (egui::Modifiers::NONE, egui::Key::PageDown),
                (egui::Modifiers::NONE, egui::Key::PageUp),
            )
        });
        if page_delta != 0 && self.diff_scroll_to.is_none() {
            // Step from the live top: the diff's bottom padding lets any file scroll to
            // the top, so `top` always reflects a reachable position (no clamp to work
            // around) and a manual scroll is honoured.
            let top = self.diff_viewport.top_line();
            if let Some(line) = next_file_line(&self.file_line_starts, top, page_delta > 0) {
                self.diff_scroll_to = Some(DiffScrollTo::Line(line));
            }
        }

        // Space / Shift+Space: scroll the diff down / up by ~a page. Only when no
        // widget has keyboard focus, so it doesn't steal Space from the search field
        // or a toolbar checkbox (where Space types / toggles).
        let space_dir: isize = if ctx.memory(|m| m.focused().is_none()) {
            ctx.input_mut(|i| {
                consume_dir(
                    i,
                    (egui::Modifiers::NONE, egui::Key::Space),
                    (egui::Modifiers::SHIFT, egui::Key::Space),
                )
            })
        } else {
            0
        };
        if space_dir != 0 && self.diff_scroll_to.is_none() && !self.diff_lines.is_empty() {
            // The one movement measured in SCREENFULS rather than in content, so
            // the only one stated in visual rows: with wrapping on, half a screen
            // can be half of one line. See `DiffScrollTo`.
            let top = self.diff_viewport.top_row();
            // Half a viewport per press — enough to advance, little enough to keep
            // context (a full page scrolls away almost everything you were reading).
            let page = (self.diff_viewport.rows() / 2).max(1);
            let last = self.row_map().total_rows();
            let new_top = if space_dir > 0 {
                (top + page).min(last)
            } else {
                top.saturating_sub(page)
            };
            self.diff_scroll_to = Some(DiffScrollTo::Row(new_top));
        }
    }
}

impl Drop for GitkApp {
    /// Hand the app's largest fields to the OS instead of freeing them line by
    /// line.
    ///
    /// Freeing them is real work and buys nothing: a coloured diff holds a span `Vec`
    /// per coloured row, and the allocator walks every one of them to hand the memory back to a
    /// process that is about to stop existing. Measured with per-row `Arc<str>`s, on a
    /// 76.5M-line diff: **3.24s of a 3.44s exit**, with the window already gone — the
    /// reader sees gitkay linger after they closed it, and eframe drops the app inside
    /// its event loop after the last frame, so nothing even logged it. The kernel
    /// reclaims the whole address space in one operation moments later regardless.
    ///
    /// The rows themselves now free in O(chunks) — a few `munmap`s of their text
    /// arena — so what the `forget` still saves is the spans (a `Vec` per coloured
    /// row) and the cache's entries with theirs. The rows' `forget` is kept anyway: it
    /// costs nothing, and it keeps the exit path one rule, since a live highlight
    /// worker may hold the other `Arc`.
    ///
    /// Nothing is skipped but the deallocation: these hold plain memory — `Arc`s,
    /// `Vec`s, `String`s — and no destructor with an effect anyone could observe. The
    /// rest of the struct still drops normally, which matters: dropping the channel
    /// senders is how the worker threads learn to stop.
    ///
    /// The cost of the trick is that a leak checker now reports this memory as leaked
    /// at exit. That is what it is: the leak is deliberate, bounded by the process
    /// lifetime, and confined to these fields.
    fn drop(&mut self) {
        let t = std::time::Instant::now();
        let displayed = self.diff_lines.len();
        let cached = self.diff_cache.weight();
        // Forgetting the `Arc` is what abandons the rows: a live highlight worker may
        // hold the other reference, and dropping ours would just leave the freeing to
        // whichever side lost the race.
        std::mem::forget(std::mem::take(&mut self.diff_lines));
        // The spans are now the bigger half of a coloured diff — a `Vec` per code line,
        // ~24 B a span — and they left `DiffLine`, so they need abandoning by name
        // rather than riding along inside the rows.
        std::mem::forget(std::mem::take(&mut self.diff_spans));
        // `replace` rather than `take`: the cache has no `Default`, and a throwaway
        // with a zero budget allocates nothing.
        std::mem::forget(std::mem::replace(&mut self.diff_cache, DiffCache::new(0)));
        // Still timed, and still reporting the sizes: the numbers say how much was in
        // flight at exit, and the duration is what would regress if someone put the
        // freeing back.
        log::debug!(
            "shutdown: abandoned {displayed} displayed lines + {cached} cached diff bytes \
             to the OS in {:?}",
            t.elapsed()
        );
    }
}

/// The real prefetch drain behind `drain_warms`.
impl WarmDrain for GitkApp {
    type Warm = WarmResult;

    fn adopted_claim_gone(&self) -> bool {
        self.adopted_warm
            .as_ref()
            .is_some_and(|k| !is_claimed(&self.inflight_diffs, k))
    }

    fn next_warm(&mut self) -> Option<WarmResult> {
        self.prefetch_rx.try_recv().ok()
    }

    fn take_warm(&mut self, warm: WarmResult) {
        let WarmResult {
            key,
            data,
            cacheable,
        } = warm;
        // No re-key before deciding: `awaiting` already accepts a key a span-settings
        // reload moved under the adopted warm (`awaits`), and the install re-keys.
        let facts = ArrivalFacts {
            source: ArrivalSource::Warm { cacheable },
            has_data: true,
            build_failed: data.build_failed(),
            awaited: self.awaiting(&key),
            key_current: self.key_is_current(&key),
            real_commit: is_real_commit(key.oid),
            shown: self.current_diff_key.as_ref() == Some(&key),
            cached: self.diff_cache.contains(&key),
        };
        match arrival(facts) {
            // The user is sitting on "Loading diff…" for exactly this key and the
            // prefetch got there first (its head start beat the diff-load worker
            // spawned alongside it, or the click adopted it) — install it now instead
            // of waiting out the duplicate, and supersede that worker so its later
            // result is cached rather than installed over this one.
            //
            // Awaited may mean "differs in span fields only" (`awaits`): `install`
            // re-keys it to the current key, with spans coloured under old settings
            // blanked.
            Arrival::Install => self.install(&key, data),
            Arrival::Cache => self.cache_diff(key, data),
            Arrival::ClearPane => {
                reaper::dispose(data);
                self.clear_failed_load();
            }
            // Only an adopted warm is sent uncacheable, and only the reader moving away
            // between adopting it — or the diff-shaping settings moving under it — and
            // its delivery lands it here: it was never meant for the cache, so it is
            // freed rather than kept.
            Arrival::Drop(DropReason::Uncacheable) => {
                log::debug!(
                    "prefetch: drop uncacheable adopted result for {} — no longer awaited",
                    key.oid
                );
                reaper::dispose(data);
            }
            // Logged: this completed prefetch was wasted work.
            Arrival::Drop(DropReason::StaleKey) => {
                log::debug!("prefetch: drop stale-keyed result for {}", key.oid);
                reaper::dispose(data);
            }
            Arrival::Drop(DropReason::BuildFailed) => {
                log_failed_build_not_cached(key.oid);
                reaper::dispose(data);
            }
            // Only a foreground bail redispatches; a warm always carries rows. The key
            // on screen is `load_selected_diff`'s, and needs no word.
            Arrival::Redispatch
            | Arrival::Drop(DropReason::Shown | DropReason::Superseded | DropReason::Bailed) => {
                reaper::dispose(data);
            }
        }
    }

    fn waiting_on_adopted(&self) -> bool {
        self.adopted_warm
            .as_ref()
            .is_some_and(|k| self.waiting_on_adopted_warm(k.oid))
    }
}

impl eframe::App for GitkApp {
    /// Save egui's own memory blob, which is eframe's default and is stated here
    /// because the obvious reading of this app says otherwise. What the blob is
    /// wanted for is ONE field — `Options::zoom_factor` — and not for restoring
    /// the zoom as a convenience: eframe records the window size divided by the
    /// live zoom (`WindowSettings::from_window`) and rebuilds the window
    /// multiplied by whatever the `Context` holds before this app exists, so with
    /// nothing restored that factor is 1.0 and a session spent zoomed comes back
    /// in a window scaled by 1/zoom — compounding every launch, and on the 30s
    /// autosave rather than only on a clean exit. This blob is the only thing
    /// loaded early enough to make those two agree (`create_egui_context`, before
    /// the window is built).
    ///
    /// The blob's widget state — scroll offsets above all — is emphatically NOT
    /// wanted and is dropped in `GitkApp::new`; see the `Memory::data` clear there.
    /// (`Memory::areas` rides along too and is left: every `Area` this app shows is
    /// positioned by the code that shows it, so a restored one is overwritten on
    /// the frame it appears.)
    fn persist_egui_memory(&self) -> bool {
        true
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, "commit_panel_height", &self.commit_panel_height);
        eframe::set_value(storage, "file_list_width", &self.file_list_width);
        // Every control on the diff toolbar, so the pane reopens as it was left.
        // None of these has a config key: a setting the reader flips while reading
        // is owned by the place they flipped it, and one that a config reload could
        // overwrite is one they would have to set twice.
        ToolbarDiffSettings::of(self.diff_settings).save(storage);
        ToolbarViewSettings {
            word_diff: self.word_diff,
            line_numbers: self.line_numbers,
            wrap: self.wrap,
            side: self.side,
        }
        .save(storage);
    }

    /// eframe calls this after `save`, before dropping us — the last point the app
    /// can say anything about its own shutdown.
    fn on_exit(&mut self) {
        log::debug!("shutdown: window closed, tearing down");
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // 0.34 split App::update into ui/logic; we keep one body and take a cheap
        // (Arc) clone of the Context so the existing ctx-based logic is unchanged,
        // while the top-level panels attach to `ui` via `Panel::show`.
        let ctx = ui.ctx().clone();
        // Frame-time attribution for the slow-frame log at the end of this fn: any
        // UI stutter (scroll hitches, input lag) shows up here as which section ate
        // the frame. Debug-level like the other `perf:` logs.
        let frame_t0 = std::time::Instant::now();

        // Deferred startup diff: paint the graph on the first frame, then compute the
        // initial diff on the next one (load_selected_diff runs get_diff_data + arms
        // async highlighting), so window creation isn't blocked on it. See StartupDiff.
        match self.startup_diff {
            StartupDiff::NeedsPaint => {
                self.startup_diff = StartupDiff::NeedsLoad;
                ctx.request_repaint(); // come back next frame to load the diff
            }
            StartupDiff::NeedsLoad => {
                self.startup_diff = StartupDiff::Done;
                let t = std::time::Instant::now();
                self.load_selected_diff();
                log::debug!(
                    "perf: startup: deferred first diff loaded {:?}",
                    t.elapsed()
                );
            }
            StartupDiff::Done => {}
        }

        // Ahead of the drains, so the frame that notices a driver edit is the frame
        // that re-dispatches the diff on screen. (Order is no longer load-bearing for
        // correctness: the fingerprint is in `DiffCacheKey`, so a warm built under the
        // old map misses on its own.)
        self.apply_driver_change();

        // Before the fonts: this is the one that puts rows on an empty window, and
        // it must run ahead of the drains and the render so the frame that installs
        // the history is the frame that draws it.
        self.apply_pending_history(&ctx);
        self.apply_pending_fonts(&ctx);
        self.handle_git_reload(&ctx);
        self.handle_deferred_diff_load(&ctx);
        self.handle_config_reload(&ctx);
        self.drain_history_results();
        // Timed apart from its neighbours because it is the one that can be slow for a
        // reason the reader feels: it installs a finished diff and hands it to the
        // highlighter, both O(lines). The others are bounded by how many results
        // arrived.
        let t_worker = std::time::Instant::now();
        self.drain_worker_results(&ctx);
        let worker_drain = t_worker.elapsed();
        self.drain_apply_results();
        self.drain_commit_stats();
        let t_drains = std::time::Instant::now();

        let search_id = egui::Id::unique("search_field");
        self.apply_zoom(&ctx);
        self.handle_keys(&ctx, search_id);
        // After the drains and key handling: any diff installed or scroll target
        // queued above gets its visible rows emphasized before this frame renders.
        self.ensure_visible_word_emphasis();
        let t_keys = std::time::Instant::now();

        // ── Top panel: search bar ──
        egui::Panel::top("search_panel")
            .exact_size(28.0)
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.label(egui::RichText::new("🔍").size(14.0));
                    let ui_font = self.fonts.font_id(Role::Ui);
                    // Leave space for the match count, or for the reveal's status, which
                    // can be wider than it.
                    let reserve = self.reveal_status().map_or(120.0, |status| {
                        f32::max(120.0, text_width(ui.painter(), &status, &ui_font) + 16.0)
                    });
                    let avail = ui.available_width() - reserve;
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut self.search_text)
                            .id(search_id)
                            .desired_width(avail.max(100.0))
                            .hint_text("Search SHA, author, message...")
                            .font(ui_font.clone()),
                    );
                    if resp.changed() {
                        self.on_search_changed();
                    }
                    // Enter cycles through matches
                    if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        if !self.search_matches.is_empty() {
                            self.search_cursor =
                                (self.search_cursor + 1) % self.search_matches.len();
                            self.jump_to_current_match();
                        }
                        resp.request_focus();
                    }
                    let count = if self.search_matches.is_empty() {
                        self.reveal_status()
                    } else {
                        Some(format!(
                            "{}/{}",
                            self.search_cursor + 1,
                            self.search_matches.len()
                        ))
                    };
                    if let Some(count) = count {
                        ui.label(
                            egui::RichText::new(count)
                                .color(SUBTEXT)
                                .font(ui_font.clone()),
                        );
                    }
                    // Copied toast
                    show_toast(
                        ui,
                        &mut self.copied_toast,
                        2.0,
                        "SHA copied!",
                        GREEN,
                        ui_font.clone(),
                    );
                    // Config-error toast
                    show_toast(
                        ui,
                        &mut self.config_error_toast,
                        4.0,
                        "config error — see terminal",
                        RED,
                        ui_font,
                    );
                });
            });

        self.show_commit_list(ui, &ctx);
        let t_commits = std::time::Instant::now();

        // ── Diff view: the central panel, so it fills the height left below
        // the commit list and absorbs window resizes. ──
        egui::CentralPanel::default()
            .frame(
                egui::Frame::side_top_panel(&ctx.global_style())
                    .inner_margin(egui::Margin::symmetric(4, 0)),
            )
            .show(ui, |ui| {
                // A divider line below the commit list, plus a small strip so the
                // commit-panel splitter handle and the hover toolbar don't overlap.
                ui.add_space(3.0);
                ui.separator();
                ui.add_space(2.0);

                // Diff options toolbar — a floating hover overlay (see
                // show_diff_toolbar).
                self.show_diff_toolbar(ui.max_rect(), &ctx);
                self.show_apply_status(ui.max_rect(), &ctx);

                // A diff-load worker is computing the selected commit's diff. Until it
                // lands we keep the previous diff (and its sidebar) on screen so fast
                // uncached navigation doesn't strobe; only once the load outlives
                // DIFF_PLACEHOLDER_DELAY do we blank to the "Loading diff…" placeholder.
                // Snapshot the decision once so the sidebar and the diff pane agree even
                // if the threshold is crossed mid-frame.
                let diff_load_elapsed = self.diff_load.as_ref().map(|l| l.started.elapsed());
                // A same-oid rebuild NEVER blanks. The outgoing diff is the same
                // commit in a different shape, so holding it says strictly more than
                // "Loading diff…" does — and pre-highlighting deliberately pushes
                // these loads past the threshold (measured 118–154ms: ~80ms compute
                // plus ~40-60ms colouring a screenful) precisely so they arrive
                // coloured. Blanking them would trade the plain-diff flash this
                // whole feature exists to remove for a placeholder flash instead.
                // A commit switch still blanks: there the outgoing content belongs
                // to a different commit, and holding it longer is the worse lie.
                let can_blank = !self.diff_load.as_ref().is_some_and(|l| l.is_rebuild);
                let showing_placeholder =
                    can_blank && diff_load_elapsed.is_some_and(|e| e >= DIFF_PLACEHOLDER_DELAY);

                // Right: resizable file-list sidebar (see show_file_sidebar).
                let divider = self.show_file_sidebar(ui, showing_placeholder);

                // Left: diff content fills the remaining width. Right padding keeps
                // the diff scrollbar from crowding the file-list resize bar — only
                // when that sidebar is actually shown.
                let diff_right_pad = if divider.is_some() { 10 } else { 0 };
                let mut frame = egui::Frame::NONE.inner_margin(egui::Margin {
                    left: DIFF_BAR_GUTTER,
                    right: diff_right_pad,
                    top: 0,
                    bottom: 0,
                });
                // The diff pane always uses the theme background, so syntax-off on a
                // light theme gets a light pane too (not dark text on a dark pane).
                frame = frame.fill(self.diff_palette.background);
                // Filled by the row-menu closure below (it only holds an immutable
                // `self` borrow); declared out here so it outlives the panel's
                // closure and the dispatch can take `&mut self`.
                let mut pending_apply: Option<apply::ApplyRequest> = None;
                egui::CentralPanel::default().frame(frame).show(ui, |ui| {
                    ui.style_mut().override_font_id = Some(self.fonts.font_id(Role::Diff));
                    // A diff-load worker is in flight. On a commit switch, once it
                    // has outlived DIFF_PLACEHOLDER_DELAY, blank to the "Loading
                    // diff…" text instead of the (now stale, and wrong-commit)
                    // previous diff; before then, keep rendering it and wake at
                    // the threshold to flip. Returning here leaves diff_scroll_to
                    // untouched, so the diff still opens where the caller asked
                    // once the real content lands.
                    //
                    // A same-oid rebuild never reaches the blank at all — see
                    // `can_blank` where it is decided — so it also has no
                    // threshold to wake for.
                    if let Some(elapsed) = diff_load_elapsed {
                        if showing_placeholder {
                            let report = self.diff_load.as_ref().map(|l| l.progress.report());
                            let adopted = self.diff_load.as_ref().is_some_and(|l| l.adopted);
                            let text = loading_diff_text(elapsed, report.as_ref(), adopted);
                            ui.centered_and_justified(|ui| {
                                ui.label(egui::RichText::new(text).color(SUBTEXT));
                            });
                            // Nothing else will ask for a frame: the worker only
                            // repaints when it FINISHES, and a long build produces no
                            // input of its own. Without this the counter would freeze
                            // at whatever it read on the frame that blanked the pane —
                            // which is exactly the "is it stuck?" question it exists
                            // to answer.
                            ui.ctx().request_repaint_after(LOADING_TICK);
                            return;
                        }
                        if can_blank {
                            ui.ctx().request_repaint_after(
                                DIFF_PLACEHOLDER_DELAY.saturating_sub(elapsed),
                            );
                        }
                        // fall through: keep rendering the previous diff below
                    }
                    // Layout inputs are identical for both render branches (only the
                    // closures differ), so build the DiffView once. last_top_anchor
                    // is the deepest file start, which the bottom padding lets reach
                    // the top (None ⇒ no files). While a load is in flight the
                    // previous diff on screen is transient, so don't consume
                    // diff_scroll_to (leave it for the incoming diff) or jump the old
                    // diff to a pending target.
                    // The gutter, or a zero-width one when it is switched off — one
                    // value read by both the width below and every row, so the space
                    // reserved and the space drawn cannot disagree. `measure` reads the
                    // rows' summary, so it is O(1) and needs no cache to invalidate.
                    let linenos = if self.line_numbers {
                        LineNoGutter::measure(&self.diff_lines)
                    } else {
                        LineNoGutter::default()
                    };
                    // The wrap index, for the pane's CURRENT width and gutter.
                    // Measured lazily: a reader who leaves soft wrap off pays
                    // nothing, and turning it on needs no hook of its own — "off"
                    // and "not measured yet" are one state.
                    //
                    // The width is the pane's less what a solid scrollbar takes.
                    // Subtracted unconditionally, though egui only reserves it when
                    // the bar is actually needed: over-subtracting leaves a wrapped
                    // line a few points short of the right edge, while
                    // under-subtracting would run it under the bar — and the bar's
                    // presence depends on the content height, which depends on this.
                    let font_id = self.fonts.font_id(Role::Diff);
                    let cols = wrap_cols(ui, &font_id);
                    let rewrapped = resync_wrap_index(
                        &mut self.diff_wrap,
                        self.wrap,
                        &self.diff_lines,
                        cols,
                        linenos,
                    );
                    // The side filter sits on top of that mapping, and notices a
                    // re-wrap itself: it is handed the wrap index, whose `WrapKey` its
                    // own `covers` compares. `moved` is the two reports together — a
                    // bitwise `|`, since both resyncs must RUN, the second having to
                    // rebuild on a re-wrap the first has already reported.
                    let moved = rewrapped
                        | resync_side_index(
                            &mut self.diff_sides,
                            self.side,
                            &self.diff_lines,
                            self.diff_wrap.as_ref(),
                        );
                    // Read before the `&mut` borrow the scroll target takes below —
                    // and the target is resolved before the literal for the same
                    // reason, so the `&mut self.diff_scroll_to` it needs does not
                    // conflict with the `&self` of `row_map()` beside it. Spelling
                    // the map out here instead would be a second copy of `row_map`'s
                    // body, which is the one thing that function exists to prevent.
                    let top_line = self.diff_viewport.top_line();
                    // A pending target wins; failing that, a mapping that moved holds
                    // the reader's place. Re-wrapping moves every visual row below the
                    // first line that broke differently, and a side change moves every
                    // row below the first hidden run, so without this dragging the
                    // window edge — or picking a side — scrolls the pane out from under
                    // whoever did it. `top_line` is a frame behind, which is exactly
                    // right: it is the pre-change position, and a line the new mode
                    // HIDES resolves to where it used to sit. Why a load suppresses
                    // only half of that is stated there.
                    let scroll_target = diff_scroll_target(
                        &mut self.diff_scroll_to,
                        diff_load_elapsed.is_some(),
                        moved,
                        top_line,
                    );
                    let diff_view = DiffView {
                        map: self.row_map(),
                        // Capped where the rendering is: past `MAX_ROW_RENDER_CHARS`
                        // no row draws anything, so a scroll range sized to an 8M-char
                        // line would be tens of millions of pixels of blank to get
                        // lost in. A row that IS laid out widens the ScrollArea itself,
                        // which is what covers the clip marker's own few characters.
                        content_chars: self.diff_max_chars.min(MAX_ROW_RENDER_CHARS)
                            + linenos.chars(),
                        scroll_target,
                        // Deepest file-start line (None ⇒ no files). `file_line_starts`
                        // is sorted by start, so the last entry is the largest — an
                        // O(1) read, derived here rather than mirrored in a field
                        // that a future write to `file_line_starts` could forget.
                        last_top_anchor: self.file_line_starts.last().map(|&(s, _)| s),
                        menu_salt: diff_menu_salt(self.current_diff_key.as_ref()),
                        test_files: &self.file_is_test,
                    };
                    // One render path for both modes. Syntax-on takes row colours from
                    // the theme's token spans plus an add/del tint; syntax-off uses one
                    // flat colour per LineKind with no spans and no row tint (diff_row_job
                    // returns row_bg = None when syntax is off, so passing it through
                    // matches the old explicit `None`). The palette is always derived
                    // from the active theme: with syntax on prefer the highlighter's
                    // copy once built, falling back to the theme palette until then;
                    // with syntax off use the theme palette directly.
                    let syntax = self.span_settings.enabled;
                    let render_palette = if syntax {
                        self.highlighter
                            .as_ref()
                            .map_or(&self.diff_palette, |h| h.palette())
                    } else {
                        &self.diff_palette
                    };
                    let lines = &self.diff_lines;
                    let spans = &self.diff_spans;
                    let emphasis = &self.diff_emphasis;
                    let starts = &self.file_line_starts;
                    let priority = self.highlight_priority.as_ref();
                    let word_diff = self.word_diff;
                    let viewport = Arc::clone(&self.diff_viewport);
                    let map = diff_view.map;
                    show_virtualized_diff(
                        ui,
                        &font_id,
                        diff_view,
                        |v| {
                            viewport.store(&v);
                            // Tell the background worker which files are on screen so it
                            // tokenizes those first, plus one viewport (in lines)
                            // above/below for read-ahead. No-op with syntax off — there
                            // is no worker, so priority is None.
                            if let Some(p) = priority
                                && v.lines.start < v.lines.end
                            {
                                p.store(VisibleRange::window(starts, v.lines));
                            }
                        },
                        |i, sub| {
                            let line = lines.line(i);
                            let slice = map.slice(i, line, sub);
                            let (job, row_bg) = diff_row_job(
                                line,
                                RowStyle {
                                    spans: spans.slice(i),
                                    emphasis: emphasis.slice(i),
                                    slice: &slice,
                                },
                                render_palette,
                                &font_id,
                                linenos,
                                word_diff,
                                syntax,
                            );
                            (job, row_bg, render_palette.foreground)
                        },
                        // A row above the first file (commit meta, diffstat) belongs to
                        // no file — `None` means no menu is attached for it at all, so
                        // egui never opens a (necessarily empty) popup there.
                        |i| file_index_at_line_opt(starts, i),
                        |ui, i, file_idx| {
                            if let Some(req) = self.apply_menu_items(
                                ui,
                                file_idx,
                                diff::hunk_at_line(lines, i),
                                true,
                            ) {
                                pending_apply = Some(req);
                            }
                        },
                    );
                });
                if let Some(req) = pending_apply {
                    self.request_apply(req);
                }

                // The side panel already draws a separator at the divider that
                // brightens on hover. Add a second static line a few px into the
                // gap so the divider reads as a double line — matching the
                // commit-list / diff separator above.
                if let Some(r) = divider {
                    let stroke = ui.visuals().widgets.noninteractive.bg_stroke;
                    ui.painter().vline(r.left() - 5.0, r.y_range(), stroke);
                }
            });

        // Slow-frame log: anything over a vsync-ish budget, attributed by section,
        // so scroll hitches can be blamed on render cost vs background drains.
        let total = frame_t0.elapsed();
        if total > std::time::Duration::from_millis(20) {
            log::debug!(
                "perf: slow frame {total:?} (drains {:?} of which worker {worker_drain:?}, \
                 keys {:?}, commits {:?}, diff+files {:?})",
                t_drains - frame_t0,
                t_keys - t_drains,
                t_commits - t_keys,
                t_commits.elapsed(),
            );
        }
    }
}

/// The logger: warnings by default, `RUST_LOG=gitkay=debug` for timing logs.
///
/// Built here rather than inline in `main` so the directives are reachable from a test
/// — the muting below is the kind of thing that silently starts covering more than it
/// meant to.
///
/// **`egui_winit::clipboard` is muted to `error`.** egui initializes its own clipboard
/// at startup, and on a Wayland session with no reachable X11 server arboard's fallback
/// takes the timeout and logs a `WARN` every run:
///
/// > Failed to initialize arboard clipboard: … X11 server connection timed out
///
/// It is noise, not news: nothing gitkay does depends on egui's clipboard. gitkay's own
/// SHA copy runs through its own `arboard::Clipboard` (`GitkApp::clipboard`), which
/// reports its own failures. Muted to `error` rather than `off` so a real clipboard
/// error still surfaces — only the routine warning goes.
///
/// **`calloop::loop_logic` is muted to `error`.** winit's Wayland event loop logs, at
/// irregular intervals while keys are held and released:
///
/// > [calloop] Received an event for non-existence source: TokenInner { id: 3, … }
///
/// Nothing is wrong. `Poll::poll` builds one batch holding both epoll events and every
/// expired timer, then walks it looking each token up as it goes — so a callback that
/// removes another source strands that source's already-drained event later in the same
/// batch, and the lookup finds an empty slot. winit hits it on **key repeat**: it
/// inserts a repeat timer per repeating key press and removes it on release or focus
/// change, so releasing a held key just as a repeat tick came due (arrowing through the
/// commit list does it) leaves the Wayland socket's callback cancelling a timer whose
/// event is already in the batch. The `version` field in the token counts how often that
/// slot has been recycled, which is why it climbs through a session.
///
/// Not gitkay's to fix — this crate never touches calloop, and calloop 0.14 kept the
/// same code path, so upstream treats it as a diagnostic rather than an error. `error`
/// rather than `off` for the usual reason.
///
/// `loop_logic` and not the whole crate, deliberately: the ping sources warn when winit
/// cannot wake its own event loop, which is a window that stops repainting on demand and
/// is exactly the kind of thing worth hearing about. The cost of the module-wide scope is
/// its sibling "Failed to unregister source from the polling system", which goes too —
/// acceptable, being the same event-loop bookkeeping, equally out of the reader's hands,
/// and reached only after the failure it reports has already been survived.
///
/// **`egui_system_font_provider` is muted to `error`.** egui's system-font fallback
/// (eframe's `system_fonts`) reads the locale to choose between fonts for one script —
/// a Japanese or a Chinese face for CJK ideographs — and warns on every launch when
/// that locale is not a BCP-47 tag:
///
/// > Failed to parse locale "C": InvalidLanguage
///
/// `C`/`POSIX` is an ordinary setting, and the provider then simply uses the platform
/// default, which is what an unset locale would have meant. That is the crate's only
/// warning, so the module-wide scope hides nothing else.
///
/// **How `RUST_LOG` interacts with it, which is not what insertion order suggests.**
/// `env_logger` sorts its directives by module-name LENGTH and takes the longest one
/// that prefixes the target, so specificity decides, not the order they went in.
/// `RUST_LOG=egui_winit=warn` therefore does NOT bring the message back — the longer
/// `egui_winit::clipboard` still wins. Naming the module exactly does:
///
/// ```text
/// RUST_LOG=egui_winit::clipboard=warn
/// ```
///
/// and that works only because the mute goes in FIRST and `parse_env` appends after:
/// the sort is stable, so between two directives of equal length the later one is
/// checked first. Build it the other way round — `from_env(..)` then `filter_module` —
/// and the mute becomes unconditional, with no spelling that can lift it.
///
/// **The baseline level is `parse_env`'s job, not a directive here.** See `log_defaults`
/// for why that distinction is load-bearing rather than stylistic.
///
/// Every one of these `RUST_LOG` rules is pinned by a test. They are all easy to assume
/// backwards, and two of them were: that a broader `RUST_LOG` prefix would lift the mute,
/// and that setting the baseline as a directive was the same as letting `parse_env`
/// supply it.
fn log_builder() -> env_logger::Builder {
    let mut builder = log_defaults();
    builder.parse_env(env_logger::Env::default().default_filter_or("warn"));
    builder
}

/// gitkay's own directives, before any `RUST_LOG` is applied. Split out so the tests
/// can supply a filter string in place of the environment and still exercise the real
/// mute rather than a copy of it.
///
/// It holds ONLY the mutes. The baseline level is deliberately left to `parse_env`'s
/// `default_filter_or("warn")` and is NOT set here as a `filter_level` directive: a
/// `None`-named directive would survive `RUST_LOG` instead of being replaced by it, so
/// `RUST_LOG=gitkay=debug` would newly print warnings from wgpu, winit and every other
/// dependency, where `env_logger`'s own semantics are that an explicit `RUST_LOG`
/// replaces the default outright. That regression shipped once and is pinned now by
/// `rust_log_replaces_the_baseline_rather_than_adding_to_it`.
fn log_defaults() -> env_logger::Builder {
    let mut builder = env_logger::Builder::new();
    builder.filter_module("egui_winit::clipboard", log::LevelFilter::Error);
    builder.filter_module("calloop::loop_logic", log::LevelFilter::Error);
    builder.filter_module("egui_system_font_provider", log::LevelFilter::Error);
    builder
}

fn main() -> eframe::Result {
    // First, before any thread or large buffer exists — see `mem::pin_mmap_threshold`.
    let pinned = mem::pin_mmap_threshold();
    log_builder().init();
    log::debug!("memory: mmap threshold pinned: {pinned}");
    let startup_t0 = std::time::Instant::now();

    let raw = match cli::parse_flags(std::env::args().skip(1)) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("gitkay: {e}");
            std::process::exit(2);
        }
    };
    if raw.help {
        cli::print_help();
        return Ok(());
    }
    if raw.version {
        cli::print_version();
        return Ok(());
    }
    let repo_path = raw.repo_dir.clone().unwrap_or_else(|| ".".to_string());
    let Ok(repo) = Repository::discover(&repo_path) else {
        eprintln!("gitkay: not a git repository: {repo_path}");
        std::process::exit(1);
    };

    // Paths are taken relative to where gitkay runs (the `-C` dir, or the cwd) and
    // rewritten to repo-root-relative pathspecs, like git. `prefix` is that run
    // directory's location inside the repo (empty at the repo root).
    let run_dir = raw.repo_dir.as_ref().map_or_else(
        || std::env::current_dir().unwrap_or_default(),
        |d| std::fs::canonicalize(d).unwrap_or_else(|_| std::path::PathBuf::from(d)),
    );
    let workdir = repo.workdir().map(std::path::Path::to_path_buf);
    let prefix = workdir
        .as_ref()
        .and_then(|w| std::fs::canonicalize(w).ok())
        .zip(std::fs::canonicalize(&run_dir).ok())
        .and_then(|(w, c)| {
            c.strip_prefix(&w)
                .ok()
                .map(|r| r.to_string_lossy().into_owned())
        })
        .unwrap_or_default();

    // Classify positional tokens into revs vs paths against the real repo.
    let is_rev = |tok: &str| match cli::rev_token_kind(tok) {
        cli::RevTokenKind::Single(s) | cli::RevTokenKind::Exclude(s) => {
            repo.revparse_single(&s).is_ok()
        }
        cli::RevTokenKind::Range(a, b) | cli::RevTokenKind::Symmetric(a, b) => {
            repo.revparse_single(&a).is_ok() && repo.revparse_single(&b).is_ok()
        }
    };
    // Existence is checked relative to the run dir, so `gitkay foo.rs` in a subdir
    // resolves against that subdir — the path the user actually typed.
    let is_path = |tok: &str| run_dir.join(tok).exists();
    let (revs, raw_paths) = match cli::classify(&raw.pre, raw.post.as_deref(), is_rev, is_path) {
        Ok(rp) => rp,
        Err(e) => {
            eprintln!("gitkay: {e}");
            std::process::exit(2);
        }
    };
    // Rewrite each path to a repo-root-relative pathspec; drop any that resolve to the
    // repo root (e.g. `.` at the top, or `gitkay .` whose dir is the whole repo).
    let paths: Vec<String> = match &workdir {
        Some(w) => raw_paths
            .iter()
            .map(|p| cli::token_to_pathspec(p, &prefix, w))
            .filter(|p| !p.is_empty())
            .collect(),
        None => raw_paths, // bare repo: no worktree to anchor paths against
    };
    let scope = cli::Scope {
        all: raw.all,
        revs,
        paths,
        reflog: raw.reflog,
        follow: raw.follow,
        combined: raw.combined,
        first_parent: raw.first_parent,
    };
    // Reject flag/positional misuse (--follow needs exactly one path, etc.).
    if let Err(e) = cli::validate(&scope) {
        eprintln!("gitkay: {e}");
        std::process::exit(2);
    }

    // Build the window title from the repo we already discovered, before dropping
    // it — re-discovering here and unwrapping would panic on a TOCTOU removal.
    let title = {
        let workdir = repo
            .workdir()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("gitkay");
        let suffix = cli::scope_title_suffix(&scope);
        if suffix.is_empty() {
            format!("gitkay — {workdir}")
        } else {
            format!("gitkay — {workdir} ({suffix})")
        }
    };
    drop(repo); // GitkApp re-discovers from repo_path

    log::debug!(
        "perf: startup: cli parse + discover + classify {:?}",
        startup_t0.elapsed()
    );

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1200.0, 800.0])
            // eframe's clamp divides the monitor by Wayland's INTEGER output scale (2 on
            // a 1.5-scaled screen), shrinking every restored window past two thirds of
            // it — off there, kept on X11, where the scale it reads is the real one. Its
            // floor survives as `floor_window_size`, below.
            .with_clamp_size_to_monitor_size(!wayland_session(
                std::env::var("WAYLAND_DISPLAY").ok().as_deref(),
                std::env::var("WAYLAND_SOCKET").ok().as_deref(),
            ))
            .with_app_id("gitkay")
            .with_title(&title),
        // Persist the egui layout (the diff splitter) AND the native window
        // size/position. This round-trip used to be unstable on Wayland
        // (fractional scaling + client-side decorations grew the window on every
        // restart) so it was disabled; that no longer reproduces, so it's back
        // on. The size above is just the first-run fallback until geometry is
        // saved.
        persist_window: true,
        window_builder: Some(Box::new(floor_window_size)),
        ..Default::default()
    };

    // The provisional walk, started FIRST because it does nothing until told: it blocks
    // on a go-ahead the real walk sends only if it turns out to be taking the sorted
    // revwalk, so the two never race — an exact lazy answer is never preceded by
    // approximate rows it would reorder, and a slow walk is never left with a blank
    // window because a graph merely existed (see `history::ProvisionalGo`). The
    // go-ahead precedes the ordering pass, so the stand-in overlaps the whole of it;
    // on a repo whose sorted walk is fast the rows are computed and discarded by
    // PROVISIONAL_HISTORY_DELAY, which is the design rather than waste.
    //
    // Only a scope the heap walk can stand in for gets one at all (`provisional_scope`,
    // asked here and nowhere else, being a property of the command line rather than of
    // any walk), and the sender exists only once the thread really spawned: `Some(go)`
    // must mean "something is waiting to stand in", or the walk reports a best-effort
    // pass over a window where nothing was ever displayed.
    let (go_tx, provisional_rx) = if provisional_scope(&scope) {
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let (quick_tx, quick_rx) = mpsc::channel();
        let repo_path = repo_path.clone();
        let first_parent = scope.first_parent;
        spawn_guarded(
            "gitkay-history-quick",
            "provisional history thread panicked",
            move || {
                // Opened BEFORE the wait, so this cold IO overlaps the real walk's
                // own prelude — its ref map, its probes, its attempt at the lazy
                // path — rather than landing in front of the stand-in once the
                // go-ahead arrives. On the lazy path it is one wasted open on a
                // thread nobody is waiting on; on the slow path it is tens of ms
                // off a blank window with a 200ms budget.
                let repo = Repository::discover(&repo_path);
                if go_rx.recv().is_err() {
                    log::debug!(
                        "perf: startup: no provisional walk — the real one never \
                         asked to be stood in for"
                    );
                    return;
                }
                if let Ok(repo) = repo {
                    let t = std::time::Instant::now();
                    let commits = provisional_commits(&repo, INITIAL_COMMITS, first_parent);
                    log::debug!(
                        "perf: startup: provisional history ({} rows, off-thread) {:?}",
                        commits.len(),
                        t.elapsed()
                    );
                    let _ = quick_tx.send(commits);
                }
            },
        )
        .map_or_else(
            |_| {
                log::warn!("provisional history thread spawn failed; no early rows");
                (None, None)
            },
            |_| (Some(go_tx), Some(quick_rx)),
        )
    } else {
        (None, None)
    };

    // Prefetch the commit history on a background thread so its cold git I/O (index
    // + worktree stats — ~200-330ms on a cold cache, near-instant warm) overlaps
    // with eframe's window/GL initialisation, which runs on this thread inside
    // run_native *before* the app creator is called. GitkApp::new receives the walk
    // over this channel and only blocks if it hasn't finished (it usually has, since
    // window init is the larger cost). On spawn or discover failure the sender drops,
    // recv() returns Err, and new() loads synchronously — never worse than before.
    let (history_tx, history_rx) = mpsc::channel();
    {
        let repo_path = repo_path.clone();
        let scope = scope.clone();
        if spawn_guarded(
            "gitkay-history",
            "history prefetch thread panicked",
            move || {
                if let Ok(repo) = Repository::discover(&repo_path) {
                    let t = std::time::Instant::now();
                    let walk = load_history(&repo, INITIAL_COMMITS, &scope, go_tx.as_ref());
                    log::debug!(
                        "perf: startup: history prefetch (off-thread) {:?}",
                        t.elapsed()
                    );
                    let _ = history_tx.send(walk);
                }
                // `go_tx` drops here whatever happened — a lazy walk, a repository
                // that would not open, a panic caught by `spawn_guarded` — and that
                // disconnect is what releases the thread above.
            },
        )
        .is_err()
        {
            log::warn!("history prefetch thread spawn failed; loading synchronously");
        }
    }

    // Build the font set on a background thread too: fontdb's system-font scan
    // (~150ms when a font is configured by name and not yet cached) overlaps with
    // window/GL init. The thread re-reads config (cheap) and runs build_fonts; the
    // main thread only does the Context-bound set_fonts. Default config names no
    // font, so build_fonts is near-free then — this hoists no wasted work. On spawn
    // failure the dead receiver's disconnect makes new() build fonts inline.
    let font_rx = spawn_font_build(None).unwrap_or_else(|| {
        log::warn!("font prefetch thread spawn failed; building fonts inline");
        mpsc::channel().1
    });

    // And the syntax highlighter: the multi-MB syntect SyntaxSet deserialize also
    // overlaps window/GL init, so the deferred first diff usually finds it already
    // built and installs coloured — no plain → highlighted flash.
    // The one thread every visible diff is coloured on — spawned before the prewarm so
    // the prewarm can hand it the grammar warm-up (see `HighlightService`).
    let highlight_service = HighlightService::spawn();
    let prewarm_rx = spawn_prewarm(repo_path.clone(), highlight_service.clone());

    // Stable app id "gitkay" (not the per-repo title) so Wayland compositors can
    // match window rules on app_id, and so eframe uses a stable storage dir for
    // the persisted layout regardless of which repo is open. (egui-winit 0.31
    // applies app_id only on Wayland; it does NOT set the X11 WM_CLASS.)
    eframe::run_native(
        "gitkay",
        options,
        Box::new(move |cc| {
            // run_native has already created the winit window + GL context by the
            // time this creator runs, so the elapsed-so-far here isolates the
            // window/GL init cost (everything between the pre-eframe work above and
            // GitkApp::new) — typically a large, mostly-uncontrollable chunk.
            log::debug!("perf: startup: window + GL init {:?}", startup_t0.elapsed());
            // …and this end-to-end figure covers the whole path from process start
            // to a built app: pre-eframe work, window/GL init, and GitkApp::new.
            let app = GitkApp::new(
                cc,
                repo_path,
                scope,
                history_rx,
                provisional_rx,
                font_rx,
                StartupHighlight {
                    prewarm_rx,
                    service: highlight_service,
                },
            )?;
            log::debug!(
                "perf: startup: ready (process start -> app built) {:?}",
                startup_t0.elapsed()
            );
            Ok(Box::new(app) as Box<dyn eframe::App>)
        }),
    )
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::diff::{DiffLine, LineStats, RowSpans, oid_staged, oid_uncommitted};
    use crate::diff_highlight::{file_fully_highlighted, pending_files, pick_file, requeue_file};
    use crate::history::load_commits;
    use crate::test_repo::{
        commit_file, commit_index, commit_rename, rename_file, temp_repo, write_commit_graph,
    };

    #[test]
    fn the_byte_budget_is_the_line_budget_at_the_documented_rate() {
        // One dial: the byte budget moves with the line budget the pool's bounds are
        // fractions of, so turning one down cannot leave the other where it was.
        let rate = usize::try_from(BYTES_PER_CACHED_LINE).unwrap();
        assert_eq!(
            diff_cache_byte_budget(DIFF_CACHE_LINE_CEILING),
            DIFF_CACHE_LINE_CEILING * rate
        );
        assert_eq!(
            diff_cache_byte_budget(DIFF_CACHE_LINE_FLOOR),
            DIFF_CACHE_LINE_FLOOR * rate
        );
        assert_eq!(diff_cache_byte_budget(usize::MAX), usize::MAX, "saturates");
    }

    /// A row's `node_col` is not bounded by the width the layout reserved, so the
    /// lane mapping must saturate into it: without that, the caller's right-edge
    /// clip erases the dot and every line touching it, leaving a blank cell for a
    /// commit that is on the graph. The reserved width has to contain the result,
    /// or the clip erases it just the same.
    #[test]
    fn a_lane_past_the_reserved_width_is_drawn_at_its_edge_not_off_it() {
        let cols = 20;
        let width = cols as f32 * GRAPH_COL_W + 8.0;
        let edge = GitkApp::graph_col_x(0.0, cols - 1, cols);

        // Within the reservation: exact, one column apart.
        assert!((GitkApp::graph_col_x(0.0, 0, cols) - GRAPH_COL_W / 2.0).abs() < f32::EPSILON);
        assert!(
            (GitkApp::graph_col_x(0.0, 3, cols) - GitkApp::graph_col_x(0.0, 2, cols) - GRAPH_COL_W)
                .abs()
                < f32::EPSILON
        );
        // Past it: collapsed onto the last column, and still inside the width.
        for col in [cols, cols + 5, 1000] {
            let x = GitkApp::graph_col_x(0.0, col, cols);
            assert!((x - edge).abs() < f32::EPSILON, "column {col} drew at {x}");
            assert!(
                x < width,
                "column {col} drew at {x}, past the reserved {width}"
            );
        }
        // A degenerate reservation must still land somewhere drawable.
        assert!(GitkApp::graph_col_x(0.0, 7, 0) >= 0.0);
    }

    /// Make a fake OID from an integer for testing.
    pub fn oid(n: u32) -> git2::Oid {
        let mut bytes = [0u8; 20];
        bytes[..4].copy_from_slice(&n.to_be_bytes());
        git2::Oid::from_bytes(&bytes).unwrap()
    }

    /// Build a `CommitInfo` for testing. Commits are listed in topological
    /// order (newest first), just like `load_commits` returns.
    pub fn commit(id: u32, parents: &[u32]) -> CommitInfo {
        CommitInfo::new(
            DiffSource::Commit(oid(id)),
            format!("Commit {id}"),
            "test".into(),
            0,
            0,
            parents.iter().map(|p| oid(*p)).collect(),
            vec![],
            None,
        )
    }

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

    #[test]
    fn config_watch_targets_plain_and_symlinked() {
        use std::path::{Path, PathBuf};
        let link = Path::new("/home/u/.config/gitkay/config.toml");

        // Plain file (no canonical): just the path + its parent dir.
        let (files, dirs) = config_watch_targets(link, None);
        assert_eq!(files, vec![link.to_path_buf()]);
        assert_eq!(dirs, vec![PathBuf::from("/home/u/.config/gitkay")]);

        // canonicalize returned the same path (not a symlink): no duplicates.
        let (files, dirs) = config_watch_targets(link, Some(link.to_path_buf()));
        assert_eq!(files.len(), 1);
        assert_eq!(dirs.len(), 1);

        // Symlink into a different dir (the dotfiles case): both files matched,
        // both dirs watched — the target's dir is what catches a real-file edit.
        let target = PathBuf::from("/home/u/dotfiles/gitkay/config.toml");
        let (files, dirs) = config_watch_targets(link, Some(target.clone()));
        assert_eq!(files, vec![link.to_path_buf(), target]);
        assert_eq!(
            dirs,
            vec![
                PathBuf::from("/home/u/.config/gitkay"),
                PathBuf::from("/home/u/dotfiles/gitkay"),
            ]
        );

        // Symlink to a sibling in the SAME dir: the parent dir is deduped to one.
        let sibling = PathBuf::from("/home/u/.config/gitkay/config.real.toml");
        let (files, dirs) = config_watch_targets(link, Some(sibling));
        assert_eq!(files.len(), 2);
        assert_eq!(dirs, vec![PathBuf::from("/home/u/.config/gitkay")]);
    }

    #[test]
    fn format_commit_time_applies_recorded_offset() {
        let secs = 1_609_459_200; // 2021-01-01 00:00:00 UTC
        assert_eq!(format_commit_time(secs, 0, true), "2021-01-01 00:00:00");
        // +120 min (UTC+2): 02:00 the same day.
        assert_eq!(format_commit_time(secs, 120, false), "2021-01-01 02:00");
        // -300 min (UTC-5): 19:00 the *previous* day — the offset shifts the date.
        assert_eq!(format_commit_time(secs, -300, false), "2020-12-31 19:00");
        // Out-of-range offset → "" (treated as "no date" by callers).
        assert_eq!(format_commit_time(secs, 100_000, false), "");
    }

    /// A context menu is keyed on its widget's id, and egui keeps a popup open
    /// across frames. So the id has to carry the identity of the diff the menu
    /// was opened over: if it does not, a diff that swaps underneath an open menu
    /// leaves the popup attached, and the closure re-resolves its file against
    /// the NEW content — reverting a file the user never right-clicked.
    ///
    /// The whole key, not just the oid: the uncommitted/staged rows keep one
    /// sentinel oid forever and are told apart only by `content`, so an oid-only
    /// salt would leave every working-tree reload sharing one id.
    #[test]
    fn the_menu_salt_changes_whenever_the_displayed_diff_does() {
        let key = |oid: git2::Oid, content: u64| DiffCacheKey {
            oid,
            settings: ds(),
            theme: highlight::EmbeddedThemeName::CatppuccinMocha,
            enabled: true,
            content,
            drivers: 0,
            languages: 0,
        };
        let a = key(diff::oid_uncommitted(), 1);
        let same = key(diff::oid_uncommitted(), 1);
        let edited = key(diff::oid_uncommitted(), 2);
        let other_commit = key(git2::Oid::from_bytes(&[7u8; 20]).unwrap(), 1);

        assert_eq!(
            diff_menu_salt(Some(&a)),
            diff_menu_salt(Some(&same)),
            "the same diff must keep one id, or menus would close every frame"
        );
        assert_ne!(
            diff_menu_salt(Some(&a)),
            diff_menu_salt(Some(&edited)),
            "a working-tree edit re-keys the diff and must orphan an open menu"
        );
        assert_ne!(
            diff_menu_salt(Some(&a)),
            diff_menu_salt(Some(&other_commit)),
            "selecting another commit must orphan an open menu"
        );
        assert_ne!(
            diff_menu_salt(None),
            diff_menu_salt(Some(&a)),
            "no diff on screen is its own identity"
        );
        // …but only the fields that decide the ROWS. A live config reload that
        // re-themes the diff re-keys it with byte-identical lines and files, and
        // dismissing a menu the user has open mid-interaction for that is a
        // change that moved nothing.
        let retimed = DiffCacheKey {
            theme: highlight::EmbeddedThemeName::CatppuccinLatte,
            enabled: false,
            ..a
        };
        assert_eq!(
            diff_menu_salt(Some(&a)),
            diff_menu_salt(Some(&retimed)),
            "a re-theme changes only colours, so it must not orphan an open menu"
        );
    }

    use crate::test_repo::file_entry as fe;

    /// Baseline `DiffSettings` (default context, every toggle off); tests flip the
    /// flag under test via struct-update syntax: `DiffSettings { show_stats: true, ..ds() }`.
    pub use crate::diff::tests::base_settings as ds;

    #[test]
    fn diff_pad_rows_sizes_to_the_last_file() {
        // No files → no padding.
        assert_eq!(diff_pad_rows(100, None, 30), 0);
        // Last file already fills (or exactly fills) the viewport → no padding.
        assert_eq!(diff_pad_rows(100, Some(50), 30), 0); // 50 lines below ≥ 30
        assert_eq!(diff_pad_rows(100, Some(70), 30), 0); // exactly 30 below
        // Small last file → pad just enough for its start to reach the top.
        assert_eq!(diff_pad_rows(100, Some(90), 30), 20); // 10 below, need 30
        // One-line last file at the very end → almost a full screenful.
        assert_eq!(diff_pad_rows(100, Some(99), 30), 29); // 1 below, need 30
    }

    /// A `FileWindow` from its four bounds, in `VisibleRange::window`'s own order.
    const fn fw(lo: usize, hi: usize, page_lo: usize, page_hi: usize) -> FileWindow {
        FileWindow {
            lo,
            hi,
            page_lo,
            page_hi,
        }
    }

    /// The window the highlight worker prioritises by. The load-bearing case is
    /// the last one: a viewport deep in the diff must NOT produce file 0, because
    /// a zeroed window is what made the worker colour the wrong end first and
    /// leave the visible rows plain for a chunk.
    #[test]
    fn visible_range_window_tracks_the_viewport_not_the_start() {
        // Four files of 100 rows each, as file_line_starts yields: (start, index).
        let starts = &[(0usize, 0usize), (100, 1), (200, 2), (300, 3)];

        // Viewport over file 2, 50 rows tall: on-screen is file 2, read-ahead
        // reaches file 1 above and file 3 below.
        assert_eq!(
            VisibleRange::window(starts, 210..260),
            fw(2, 2, 1, 3),
            "deep viewport must prioritise its own file, never file 0"
        );
        // Straddling a boundary reports both files as on-screen.
        assert_eq!(VisibleRange::window(starts, 90..110).lo, 0);
        assert_eq!(VisibleRange::window(starts, 90..110).hi, 1);
        // At the top, the read-ahead below still reaches forward.
        assert_eq!(VisibleRange::window(starts, 0..50), fw(0, 0, 0, 0));
        assert_eq!(VisibleRange::window(starts, 0..150), fw(0, 1, 0, 2));
        // An empty range has no window to report and must not panic.
        assert_eq!(VisibleRange::window(starts, 10..10), fw(0, 0, 0, 0));
        assert_eq!(VisibleRange::window(&[], 0..50), fw(0, 0, 0, 0));
    }

    #[test]
    fn pick_file_visible_page_below_page_above_rest() {
        // `pending` in file order: (file index, start, end).
        let p = |fis: &[usize]| -> Vec<(usize, usize, usize)> {
            fis.iter().map(|&fi| (fi, fi, fi + 1)).collect()
        };
        // Files 0..=9, viewport shows 3..=4, page bounds 1..=6: page below = 5,6;
        // page above = 1,2; rest below = 7,8,9; rest above = 0.
        // The file index that gets picked next, for the given remaining set:
        let picked = |fis: &[usize]| -> usize {
            let pend = p(fis);
            pend[pick_file(&pend, &fw(3, 4, 1, 6))].0
        };
        assert_eq!(picked(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9]), 3); // visible top
        assert_eq!(picked(&[0, 1, 2, 4, 5, 6, 7, 8, 9]), 4); // visible
        assert_eq!(picked(&[0, 1, 2, 5, 6, 7, 8, 9]), 5); // page below, nearest
        assert_eq!(picked(&[0, 1, 2, 6, 7, 8, 9]), 6); // page below
        assert_eq!(picked(&[0, 1, 2, 7, 8, 9]), 2); // page above, nearest
        assert_eq!(picked(&[0, 1, 7, 8, 9]), 1); // page above
        assert_eq!(picked(&[0, 7, 8, 9]), 7); // rest below, downward
        assert_eq!(picked(&[0, 8, 9]), 8);
        assert_eq!(picked(&[0]), 0); // rest above
        // Stale range past all files: no panic, picks something.
        assert_eq!(pick_file(&p(&[3, 4]), &fw(9, 9, 9, 9)), 1);
    }

    /// `pick_file` reads `pending` as sorted, so the preempt path has to put a file
    /// back where it belongs rather than at the tail. The two `rposition` bands are
    /// where a `push` shows: they take the LAST match, so the appended file answers as
    /// the nearest one above the viewport however far away it is.
    #[test]
    fn a_preempted_file_is_requeued_in_file_order() {
        let p = |fis: &[usize]| -> Vec<(usize, usize, usize)> {
            fis.iter().map(|&fi| (fi, fi, fi + 1)).collect()
        };
        // File 5 was being tokenized, scrolled out of view, and is handed back.
        let mut pending = p(&[2, 8]);
        requeue_file(&mut pending, (5, 5, 6));
        assert_eq!(
            pending.iter().map(|&(fi, _, _)| fi).collect::<Vec<_>>(),
            [2, 5, 8],
            "a requeued file belongs at its index, not at the end"
        );
        // Viewport at 10..=12 with everything below it: the "page above" band must
        // answer with 8, the file the reader is scrolling back towards. Appended, 5
        // would sit last and win the `rposition` instead.
        assert_eq!(pending[pick_file(&pending, &fw(10, 12, 0, 20))].0, 8);

        // Both ends: a file that belongs first, and one that belongs last.
        let mut pending = p(&[4, 6]);
        requeue_file(&mut pending, (1, 1, 2));
        requeue_file(&mut pending, (9, 9, 10));
        assert_eq!(
            pending.iter().map(|&(fi, _, _)| fi).collect::<Vec<_>>(),
            [1, 4, 6, 9]
        );
        // And an empty list is just the one file.
        let mut pending = Vec::new();
        requeue_file(&mut pending, (3, 3, 4));
        assert_eq!(pending, [(3, 3, 4)]);
    }

    #[test]
    fn diff_line_body_strips_marker_by_kind() {
        let body = |text: &str, kind| {
            DiffLines::from(vec![DiffLine::new(text, kind)])
                .line(0)
                .body()
                .to_string()
        };
        assert_eq!(body("+added", LineKind::Add), "added");
        assert_eq!(body("-removed", LineKind::Del), "removed");
        assert_eq!(body("context", LineKind::Context), "context");
        assert_eq!(body("@@ hunk", LineKind::Hunk), "@@ hunk");
        // A marker-only add/del line → empty body, no panic.
        assert_eq!(body("+", LineKind::Add), "");
    }

    #[test]
    fn diff_row_job_background_by_kind() {
        let hl = highlight::test_highlighter();
        let palette = hl.palette().clone();
        let fid = egui::FontId::monospace(13.0);
        let bg = |text: &str, kind| {
            let row = DiffLines::from(vec![DiffLine::new(text, kind)]);
            let line = row.line(0);
            diff_row_job(
                line,
                RowStyle {
                    spans: &[],
                    emphasis: &[],
                    slice: &diff::RowSlice::whole(line),
                },
                &palette,
                &fid,
                LineNoGutter::default(),
                false,
                true,
            )
            .1
        };
        assert_eq!(bg("+x", LineKind::Add), Some(palette.added_bg));
        assert_eq!(bg("-x", LineKind::Del), Some(palette.deleted_bg));
        assert_eq!(bg("x", LineKind::Context), None);
        assert_eq!(bg("@@ -1 +1 @@", LineKind::Hunk), None);
    }

    /// A row is bounded in the glyphs it lays out, whatever the line is.
    ///
    /// egui lays a no-wrap line out as ONE galley row and the tessellator culls by row,
    /// so every character becomes four vertices whether it is on screen or a mile off
    /// it — a single 8.3M-character line asked wgpu for a 666MB vertex buffer against a
    /// 256MB limit and PANICKED the process from inside the paint. Nothing above the
    /// renderer bounds this; the clip rect does not reduce what is tessellated.
    ///
    /// Every row kind is checked, because the early return for structural rows is a
    /// second path through this function and a commit message is a structural row.
    #[test]
    fn a_row_lays_out_a_bounded_number_of_characters() {
        let hl = highlight::test_highlighter();
        let palette = hl.palette().clone();
        let fid = egui::FontId::monospace(13.0);
        // Well past the cap, and past any viewport, in one line.
        let huge: String = "x".repeat(MAX_ROW_RENDER_CHARS * 3);
        for kind in [
            LineKind::Add,
            LineKind::Del,
            LineKind::Context,
            LineKind::Meta,
            LineKind::Hunk,
        ] {
            let text = match kind {
                LineKind::Add => format!("+{huge}"),
                LineKind::Del => format!("-{huge}"),
                _ => huge.clone(),
            };
            let row = DiffLines::from(vec![DiffLine::new(text.as_str(), kind)]);
            let line = row.line(0);
            let (job, _) = diff_row_job(
                line,
                RowStyle {
                    spans: &[],
                    emphasis: &[],
                    slice: &diff::RowSlice::whole(line),
                },
                &palette,
                &fid,
                LineNoGutter::default(),
                false,
                true,
            );
            let laid_out = job.text.chars().count();
            assert!(
                laid_out < MAX_ROW_RENDER_CHARS + 64,
                "{kind:?}: laid out {laid_out} of {} characters",
                text.chars().count()
            );
            // ...and it SAYS so, rather than looking like a line that ends there.
            assert!(job.text.contains(" … "), "{kind:?}: {}", &job.text[..40]);
        }
    }

    /// An ordinary row is untouched — no marker, no clipping, and the spans it was
    /// given are the spans it draws. The control for the test above: a cap that fired
    /// on everything would satisfy that one and ruin every diff.
    #[test]
    fn an_ordinary_row_is_not_clipped() {
        let hl = highlight::test_highlighter();
        let palette = hl.palette().clone();
        let fid = egui::FontId::monospace(13.0);
        let row = DiffLines::from(vec![DiffLine::new("+let x = 1;", LineKind::Add)]);
        let line = row.line(0);
        let (job, _) = diff_row_job(
            line,
            RowStyle {
                spans: &[(palette.foreground, 0..3)],
                emphasis: &[],
                slice: &diff::RowSlice::whole(line),
            },
            &palette,
            &fid,
            LineNoGutter::default(),
            false,
            true,
        );
        assert!(!job.text.contains('…'), "{}", job.text);
    }

    /// The cut is by CHARACTERS, so a multi-byte one is never split — a byte cut would
    /// panic on the slice, which is the one way this guard could itself crash the app.
    #[test]
    fn the_row_clip_falls_on_a_character_boundary() {
        let hl = highlight::test_highlighter();
        let palette = hl.palette().clone();
        let fid = egui::FontId::monospace(13.0);
        // Three bytes a character, so a byte-index cut lands mid-character.
        let text = format!("+{}", "日".repeat(MAX_ROW_RENDER_CHARS * 2));
        let row = DiffLines::from(vec![DiffLine::new(text.as_str(), LineKind::Add)]);
        let line = row.line(0);
        let (job, _) = diff_row_job(
            line,
            RowStyle {
                spans: &[],
                emphasis: &[],
                slice: &diff::RowSlice::whole(line),
            },
            &palette,
            &fid,
            LineNoGutter::default(),
            false,
            true,
        );
        assert!(job.text.chars().count() < MAX_ROW_RENDER_CHARS + 64);
    }

    /// A span straddling the cut is TRUNCATED, not dropped.
    ///
    /// `append_body`'s span path emits only the spans, so a straddler taken out takes
    /// its visible text with it — a gap at exactly the column the reader reaches when
    /// they scroll to the cut. `body.get(range)` answering `None` makes dropping the
    /// easy mistake.
    #[test]
    fn a_span_straddling_the_clip_keeps_its_visible_half() {
        let colour = egui::Color32::RED;
        let spans = vec![
            (colour, 0..10),
            (colour, 10..MAX_ROW_RENDER_CHARS + 500),
            (
                colour,
                MAX_ROW_RENDER_CHARS + 500..MAX_ROW_RENDER_CHARS + 900,
            ),
        ];
        let got = window_spans(&spans, &(0..MAX_ROW_RENDER_CHARS));
        assert_eq!(got.len(), 2, "the span wholly past the cut goes");
        assert_eq!(got[0].1, 0..10, "the span wholly before it is untouched");
        assert_eq!(
            got[1].1,
            10..MAX_ROW_RENDER_CHARS,
            "and the straddler keeps the half that is still drawn"
        );
        // Same rule for the word-diff emphasis, over the same body.
        let emph = vec![0..10, 10..MAX_ROW_RENDER_CHARS + 500];
        let got = window_ranges(&emph, &(0..MAX_ROW_RENDER_CHARS));
        assert_eq!(got, vec![0..10, 10..MAX_ROW_RENDER_CHARS]);
    }

    /// A window that does not start at 0 — which is every row of a soft-wrapped line
    /// past the first — cuts the spans to it AND rebases them, since they index the
    /// slice the row draws rather than the line it came from. An un-rebased span
    /// would colour the wrong characters, or fall outside the slice entirely and
    /// take its text with it (see `append_body`).
    #[test]
    fn a_windowed_rows_spans_are_cut_and_rebased_to_it() {
        let c = egui::Color32::RED;
        let spans = vec![(c, 0..5), (c, 5..12), (c, 12..20)];
        assert_eq!(
            window_spans(&spans, &(5..12)),
            vec![(c, 0..7)],
            "a window matching one span keeps it alone, at 0"
        );
        assert_eq!(
            window_spans(&spans, &(3..14))
                .into_iter()
                .map(|(_, r)| r)
                .collect::<Vec<_>>(),
            vec![0..2, 2..9, 9..11],
            "both straddlers keep the half that is drawn"
        );
        assert!(
            window_spans(&spans, &(20..24)).is_empty(),
            "a window past every span draws none of them"
        );
        // Same rule for the word-diff emphasis, over the same body.
        assert_eq!(window_ranges(&[0..5, 12..20], &(3..14)), vec![0..2, 9..11]);
    }

    /// A soft-wrapped line's visual rows tile it, under one gutter: the first row
    /// carries the line numbers and the `+`/`-` marker, every continuation blanks
    /// both columns so the text stays in a single column, and the drawn bodies
    /// concatenate back to the line.
    ///
    /// The two halves have to agree or the wrapping is wrong in a way no unit of
    /// either half can see: `diff::wrap` subtracts the gutter and marker from the
    /// columns it wraps at, and `diff_row_job` is what has to actually draw them
    /// that wide.
    #[test]
    fn a_wrapped_lines_rows_tile_it_under_one_gutter() {
        let hl = highlight::test_highlighter();
        let palette = hl.palette().clone();
        let fid = egui::FontId::monospace(13.0);
        let n = std::num::NonZeroU32::new;
        let body = "abcdefghij".repeat(10);
        let body = body.as_str();
        let lines = DiffLines::from(vec![DiffLine::with_linenos(
            format!("+{body}"),
            LineKind::Add,
            None,
            n(7),
        )]);
        let g = LineNoGutter::measure(&lines);
        // One digit and a space, on the new side only.
        assert_eq!(g.chars(), 2);
        // Comfortably over `diff::wrap`'s minimum body width, so the wrap really
        // happens at `cols - prefix_len` and not at that floor.
        let cols = 23;
        let prefix_len = g.chars() + 1; // + the marker column
        let idx = diff::WrapIndex::build(&lines, cols, g);
        let rows = idx.total_rows();
        assert_eq!(rows, body.len().div_ceil(cols - prefix_len));
        let mut drawn = String::new();
        for sub in 0..rows {
            let slice = idx.slice(0, lines.line(0), sub);
            let (job, _) = diff_row_job(
                lines.line(0),
                RowStyle {
                    spans: &[],
                    emphasis: &[],
                    slice: &slice,
                },
                &palette,
                &fid,
                g,
                false,
                true,
            );
            let (prefix, text) = job.text.split_at(prefix_len);
            if sub == 0 {
                assert_eq!(prefix, "7 +");
            } else {
                assert_eq!(prefix, "   ", "row {sub} blanks the gutter and the marker");
            }
            assert!(
                text.len() <= cols - prefix_len,
                "row {sub} is {} columns wide, over {cols}",
                text.len() + prefix_len
            );
            drawn.push_str(text);
        }
        assert_eq!(drawn, body, "every byte of the line is drawn exactly once");
    }

    /// What a re-wrap's pin survives, and specifically that **an in-flight diff load
    /// does not eat it**.
    ///
    /// The load suppresses the pending TARGET, because the content under it is about to
    /// be replaced and the incoming diff wants that target. The pin is the opposite
    /// question — where the reader is in the content still on screen — and the pane IS
    /// still drawing it: the placeholder returns before this, and a same-oid rebuild
    /// never blanks at all. Suppressing it too was silent, and permanently so, because
    /// `resync_wrap_index` reports a move for exactly one frame: dropping the report
    /// does not defer the pin, it loses it.
    #[test]
    fn a_diff_load_suppresses_the_pending_scroll_target_but_not_the_re_wrap_pin() {
        let pinned = Some(DiffScrollTo::Line(12));
        let pending = || Some(DiffScrollTo::Row(99));

        // Settled: a pending target wins, and is consumed.
        let mut p = pending();
        assert_eq!(diff_scroll_target(&mut p, false, true, 12), pending());
        assert_eq!(p, None, "a target that fired must not fire again");

        // Settled, nothing pending: the pin holds the reader's line.
        let mut p = None;
        assert_eq!(diff_scroll_target(&mut p, false, true, 12), pinned);
        // …and with no re-wrap either, the pane is left alone.
        assert_eq!(diff_scroll_target(&mut None, false, false, 12), None);

        // Loading: the pending target is PRESERVED for the incoming diff…
        let mut p = pending();
        assert_eq!(diff_scroll_target(&mut p, true, false, 12), None);
        assert_eq!(p, pending(), "the incoming diff still opens where asked");

        // …and the pin still fires, over the diff that is on screen right now.
        let mut p = pending();
        assert_eq!(
            diff_scroll_target(&mut p, true, true, 12),
            pinned,
            "resizing mid-load must not scroll the pane out from under the reader"
        );
        assert_eq!(
            p,
            pending(),
            "and must still leave the target for the arrival"
        );
    }

    /// Every transition of the wrap index, and specifically that **dropping one
    /// reports a move**.
    ///
    /// Only reporting the build looks symmetric and is not. The `ScrollArea`'s offset
    /// is in visual rows, so the frame after soft wrap is unticked that offset names a
    /// different line entirely — unticking a few hundred wrapped rows into a diff
    /// jumped to another file. What the caller does with a `true` is pin the reader's
    /// line, and the line needs pinning whenever the mapping under it changes, in
    /// either direction.
    #[test]
    fn dropping_the_wrap_index_reports_a_move_exactly_as_building_one_does() {
        let g = LineNoGutter::default();
        let lines = DiffLines::from(vec![
            DiffLine::new("x".repeat(400), LineKind::Context),
            DiffLine::new("short", LineKind::Context),
        ]);
        let mut index = None;

        // Off, and nothing to drop: no move, on this frame or any after it.
        assert!(!resync_wrap_index(&mut index, false, &lines, 40, g));
        assert!(!resync_wrap_index(&mut index, false, &lines, 40, g));
        assert!(index.is_none());

        // Ticked on: built, and a move.
        assert!(resync_wrap_index(&mut index, true, &lines, 40, g));
        assert!(index.as_ref().is_some_and(|w| w.total_rows() > lines.len()));
        // Settled: same inputs, no move — or the pane would be pinned every frame
        // and could not be scrolled at all.
        assert!(!resync_wrap_index(&mut index, true, &lines, 40, g));
        // A narrower pane re-wraps: a move.
        assert!(resync_wrap_index(&mut index, true, &lines, 30, g));

        // Unticked: the index goes, and that IS a move — this is the assertion the
        // bug failed.
        assert!(resync_wrap_index(&mut index, false, &lines, 30, g));
        assert!(index.is_none());
        // And exactly once: every frame after the untick is quiet again.
        assert!(!resync_wrap_index(&mut index, false, &lines, 30, g));
    }

    /// A diff row's context-menu id follows the LINE it draws, not the visual row.
    ///
    /// The id was the visual row until soft wrapping made the two different things, and
    /// under wrapping a visual row names a different line after every re-wrap — so an
    /// open menu survived a window resize by silently re-pointing at another line, and
    /// this menu writes: stage, unstage, revert.
    ///
    /// The id is not reachable from outside the pane, so it is isolated rather than
    /// reconstructed: `menu_salt` is the one input nothing else in the pane depends on,
    /// so the single id that changes with it, among those under the pointer, is the
    /// row's. And the pointer's y is not computed from a guessed layout — the sweep
    /// reads the rows off in the order they are drawn, which needs no geometry at all.
    #[test]
    fn a_diff_rows_menu_id_follows_its_line_across_a_re_wrap() {
        let g = LineNoGutter::default();
        let lines = DiffLines::from(vec![
            DiffLine::new("commit abc", LineKind::Meta),
            DiffLine::new("x".repeat(400), LineKind::Context),
            DiffLine::new("tail", LineKind::Context),
        ]);

        // The ids under the pointer at `y`, for one wrap index and one salt.
        let ids_at =
            |wrap: &diff::WrapIndex, salt: u64, y: f32| -> std::collections::HashSet<egui::Id> {
                let ctx = egui::Context::default();
                let input = egui::RawInput {
                    events: vec![egui::Event::PointerMoved(egui::pos2(20.0, y))],
                    ..headless_screen(600.0, 400.0)
                };
                // Twice, with the same input: egui resolves what contains the pointer
                // against the widget rects of the pass BEFORE, so one pass registers the
                // rows and the second is the one that can answer.
                let pass = |input: egui::RawInput| {
                    ctx.run_ui(input, |ui| {
                        let fid = egui::FontId::monospace(13.0);
                        show_virtualized_diff(
                            ui,
                            &fid,
                            DiffView {
                                map: diff::RowMap::new(3, Some(wrap), None),
                                content_chars: 0,
                                scroll_target: None,
                                last_top_anchor: None,
                                menu_salt: salt,
                                test_files: &[],
                            },
                            |_| {},
                            |_, _| (egui::text::LayoutJob::default(), None, egui::Color32::WHITE),
                            |_| Some(0), // every row gets a menu, so every row registers
                            |_, _, _| {},
                        );
                    })
                    .drop_without_applying_deltas();
                };
                pass(input.clone());
                pass(input);
                ctx.interaction_snapshot(|s| s.contains_pointer.iter().copied().collect())
            };

        // The row widget is the only thing under the pointer whose id moves with the
        // salt, so the difference of the two sets is exactly it.
        let row_id_at = |wrap: &diff::WrapIndex, y: f32| -> Option<egui::Id> {
            let (a, b) = (ids_at(wrap, 1, y), ids_at(wrap, 2, y));
            let mut only_a = a.difference(&b);
            let id = only_a.next().copied();
            assert!(
                only_a.next().is_none(),
                "the salt must move ONE id, at y={y}"
            );
            id
        };

        // The rows in the order they are drawn, read off by sweeping the pointer down
        // the pane: each row is a contiguous band, so a change of id is the next row.
        let row_ids = |cols: usize| -> Vec<egui::Id> {
            let wrap = diff::WrapIndex::build(&lines, cols, g);
            let mut out: Vec<egui::Id> = Vec::new();
            for step in 0..200 {
                if let Some(id) = row_id_at(&wrap, step as f32 * 2.0)
                    && out.last() != Some(&id)
                {
                    out.push(id);
                }
            }
            out
        };

        let (narrow, wide) = (40, 200);
        let (in_, iw) = (
            diff::WrapIndex::build(&lines, narrow, g),
            diff::WrapIndex::build(&lines, wide, g),
        );
        // Control: the re-wrap has to actually move the last line to another row, and
        // leave a different line on the row it came from.
        let (rn, rw) = (in_.row_of_line(2), iw.row_of_line(2));
        assert_ne!(rn, rw, "the fixture must re-wrap line 2 onto another row");
        assert_ne!(
            in_.line_of_row(rw).0,
            2,
            "and put another line where it lands"
        );

        let (narrow_ids, wide_ids) = (row_ids(narrow), row_ids(wide));
        assert!(
            narrow_ids.len() > rn && wide_ids.len() > rw,
            "both rows must be on screen: {} and {} rows drawn",
            narrow_ids.len(),
            wide_ids.len()
        );
        assert_eq!(
            narrow_ids[rn], wide_ids[rw],
            "line 2's menu must keep its id when a re-wrap moves it to another row"
        );
        assert_ne!(
            narrow_ids[rw], wide_ids[rw],
            "and a fixed visual row must NOT keep one, since it is another line now"
        );
    }

    /// What one headless pass of the diff pane did: which `(line, sub)` pairs the row
    /// builder was asked for, which LINES the menu was asked about, and the viewport
    /// the render reported.
    struct LaidOutPane {
        asked: Vec<(usize, usize)>,
        menus: Vec<usize>,
        top_row: usize,
        lines: std::ops::Range<usize>,
    }

    /// Lay the diff pane out once, headless, over `map`.
    ///
    /// Shared by the two tests of the renderer seam rather than copied into each: the
    /// `DiffView` literal is the part that drifts, and a field added to it should
    /// break one call site rather than silently leave a second test measuring a
    /// different pane. The third headless site
    /// (`a_diff_rows_menu_id_follows_its_line_across_a_re_wrap`) deliberately stays
    /// its own — it drives `ctx.run_ui` twice and reads an interaction snapshot,
    /// which is a different harness rather than this one plus options.
    fn lay_out_pane(map: diff::RowMap<'_>) -> LaidOutPane {
        let mut asked: Vec<(usize, usize)> = Vec::new();
        // `RefCell` because `row_menu_target` is an `impl Fn` — it answers one
        // question per row and is deliberately not allowed to mutate anything.
        let menus: std::cell::RefCell<Vec<usize>> = std::cell::RefCell::default();
        let mut seen: Option<(usize, std::ops::Range<usize>)> = None;
        run_headless_input(headless_screen(600.0, 400.0), |ui| {
            let fid = egui::FontId::monospace(13.0);
            show_virtualized_diff(
                ui,
                &fid,
                DiffView {
                    map,
                    content_chars: 0,
                    scroll_target: None,
                    last_top_anchor: None,
                    menu_salt: 0,
                    test_files: &[],
                },
                |v| seen = Some((v.top_row, v.lines)),
                |line, sub| {
                    asked.push((line, sub));
                    (egui::text::LayoutJob::default(), None, egui::Color32::WHITE)
                },
                |line| {
                    menus.borrow_mut().push(line);
                    None
                },
                |_, _, _| {},
            );
        });
        let (top_row, lines) = seen.expect("the render reports its viewport");
        LaidOutPane {
            asked,
            menus: menus.into_inner(),
            top_row,
            lines,
        }
    }

    /// The test-code bar, through the real renderer: a file flagged in
    /// `DiffView::test_files` gets one bar per row it owns and an unflagged one none,
    /// and every bar sits in the `DIFF_BAR_GUTTER` left of the pane — outside the
    /// `ScrollArea`, so it is neither scrolled sideways nor drawn under the text — and
    /// inside the clip it is painted with, which is the half that fails silently.
    #[test]
    fn the_test_bar_marks_only_a_test_files_rows_in_the_gutter() {
        let mut pane_left = f32::NAN;
        let shapes = run_headless_shapes(headless_screen(600.0, 400.0), |ui| {
            egui::Frame::NONE
                .inner_margin(egui::Margin {
                    left: DIFF_BAR_GUTTER,
                    ..Default::default()
                })
                .show(ui, |ui| {
                    pane_left = ui.max_rect().left();
                    show_virtualized_diff(
                        ui,
                        &egui::FontId::monospace(13.0),
                        DiffView {
                            map: diff::RowMap::new(12, None, None),
                            content_chars: 0,
                            scroll_target: None,
                            last_top_anchor: None,
                            menu_salt: 0,
                            test_files: &[false, true],
                        },
                        |_| {},
                        |_, _| (egui::text::LayoutJob::default(), None, egui::Color32::WHITE),
                        // Lines 0-1 are the commit header, 2-6 file 0, 7-11 file 1.
                        |line| match line {
                            0..2 => None,
                            2..7 => Some(0),
                            _ => Some(1),
                        },
                        |_, _, _| {},
                    );
                });
        });
        let bars: Vec<(egui::Rect, egui::Rect)> = shapes
            .iter()
            .filter_map(|c| match &c.shape {
                egui::epaint::Shape::Rect(r) if r.fill == TEST_STRIPE => {
                    Some((r.rect, c.clip_rect))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            bars.len(),
            5,
            "one bar per row of the test file, none elsewhere"
        );
        for (bar, clip) in bars {
            assert!(
                bar.right() <= pane_left,
                "{bar:?} is under the pane at {pane_left}"
            );
            assert!(bar.left() >= pane_left - f32::from(DIFF_BAR_GUTTER));
            assert!(
                clip.contains_rect(bar),
                "{bar:?} is clipped away by {clip:?}"
            );
        }
    }

    /// The pane's virtualization under soft wrapping, end to end: `show_rows`
    /// scrolls over VISUAL rows, and every callback above the renderer is handed the
    /// LINE that row belongs to.
    ///
    /// The unit tests either side of this one pin the index and the row builder
    /// separately; this is the seam between them, and it is where an off-by-one
    /// would show as a row of the wrong file rather than as a failing assertion.
    #[test]
    fn a_wrapped_pane_lays_out_visual_rows_and_reports_lines() {
        let lines = DiffLines::from(vec![
            DiffLine::new("commit abc", LineKind::Meta),
            DiffLine::new("x".repeat(400), LineKind::Context),
            DiffLine::new("tail", LineKind::Context),
        ]);
        let cols = 40;
        let idx = diff::WrapIndex::build(&lines, cols, LineNoGutter::default());
        assert!(idx.total_rows() > 3, "the long line has to actually wrap");
        let lay_out = |wrap: Option<&diff::WrapIndex>| {
            let laid = lay_out_pane(diff::RowMap::new(lines.len(), wrap, None));
            (laid.asked, (laid.lines.start, laid.top_row, laid.lines))
        };

        let (asked, (top_line, top_row, visible)) = lay_out(Some(&idx));
        // Row 0 is the commit-message line, and rows 1.. are the long line's own,
        // in order — exactly what the index says.
        let want: Vec<(usize, usize)> = (0..asked.len()).map(|r| idx.line_of_row(r)).collect();
        assert_eq!(asked, want);
        assert!(
            asked.len() > 3,
            "the viewport should hold several of the wrapped rows, got {}",
            asked.len()
        );
        assert_eq!((top_line, top_row), (0, 0));
        assert_eq!(
            visible,
            0..lines.len(),
            "the reported window is in LINES, and here the whole diff is on screen"
        );

        // The control, and the claim the default rests on: with no index the pane
        // lays out one row per line and reports the identity — literally the `None`
        // arm of every conversion above.
        let (asked, (top_line, top_row, visible)) = lay_out(None);
        assert_eq!(asked, vec![(0, 0), (1, 0), (2, 0)]);
        assert_eq!((top_line, top_row), (0, 0));
        assert_eq!(visible, 0..lines.len());
    }

    /// Every transition of the sidebar's follow, and specifically that a SUPPRESSED
    /// change still advances the tracked file.
    ///
    /// That is the half a caller-side `if` gets wrong. Left stale across a commit
    /// switch — the frames where the restore owns the position — the first ordinary
    /// frame afterwards sees a change that is not one and scrolls to a file the reader
    /// never moved to, undoing the restore a frame later.
    #[test]
    fn a_suppressed_follow_still_advances_the_tracked_file() {
        let mut tracked = None;

        // Settled on nothing: no change, no scroll, however many frames pass.
        assert!(!follow_tracked_file(&mut tracked, None, false));
        assert!(!follow_tracked_file(&mut tracked, None, false));

        // The diff crosses into a file: follow it.
        assert!(follow_tracked_file(&mut tracked, Some(0), false));
        assert_eq!(tracked, Some(0));
        // Settled again — or the sidebar would be pinned every frame and the reader
        // could not scroll it at all, which is the failure `Align::None` alone would
        // not prevent.
        assert!(!follow_tracked_file(&mut tracked, Some(0), false));
        // And on across a boundary.
        assert!(follow_tracked_file(&mut tracked, Some(3), false));

        // Suppressed (a load in flight, or a remembered offset being restored): no
        // scroll — but the tracked file moves anyway…
        assert!(!follow_tracked_file(&mut tracked, Some(7), true));
        assert_eq!(tracked, Some(7));
        // …so the first unsuppressed frame afterwards is quiet, rather than firing
        // on a change that was already accounted for.
        assert!(!follow_tracked_file(&mut tracked, Some(7), false));

        // Scrolling back into the commit header is a change like any other.
        assert!(follow_tracked_file(&mut tracked, None, false));
        assert_eq!(tracked, None);
    }

    /// Every transition of the side index, and — as for the wrap index above —
    /// specifically that **dropping one reports a move**.
    ///
    /// Same argument, same failure: the `ScrollArea`'s offset is in view rows, so the
    /// frame after `Both` is reselected that offset names a different line.
    ///
    /// A re-wrap is in here too, and it is not a separate input: the index is handed
    /// the wrap index itself, so `SideIndex::covers` sees the new `WrapKey` and
    /// rebuilds on its own. Passing the wrap resync's `bool` down instead put the
    /// invalidation on two levels and three unwritten obligations on this caller.
    #[test]
    fn dropping_the_side_index_reports_a_move_exactly_as_building_one_does() {
        use diff::DiffSide;
        let lines = DiffLines::from(vec![
            DiffLine::new("@@ -1,2 +1,2 @@", LineKind::Hunk),
            DiffLine::new("-a", LineKind::Del),
            DiffLine::new("+A", LineKind::Add),
            DiffLine::new(" ctx", LineKind::Context),
        ]);
        let g = LineNoGutter::default();
        let mut index = None;
        let resync = |index: &mut Option<diff::SideIndex>, side, wrap| {
            resync_side_index(index, side, &lines, wrap)
        };

        // Both, and nothing to drop: no move, on this frame or any after it.
        assert!(!resync(&mut index, DiffSide::Both, None));
        assert!(!resync(&mut index, DiffSide::Both, None));
        assert!(index.is_none());

        // A side picked: built, and a move.
        assert!(resync(&mut index, DiffSide::Old, None));
        assert!(index.as_ref().is_some_and(|s| s.total_rows() == 3));
        // Settled: same inputs, no move — or the pane would be pinned every frame.
        assert!(!resync(&mut index, DiffSide::Old, None));
        // The other side: a move.
        assert!(resync(&mut index, DiffSide::New, None));

        // Soft wrap coming on re-positions every view row, which the index notices
        // itself — no report threaded in from the wrap resync.
        let w = diff::WrapIndex::build(&lines, 100, g);
        assert!(resync(&mut index, DiffSide::New, Some(&w)));
        assert!(!resync(&mut index, DiffSide::New, Some(&w)));

        // Back to Both: the index goes, and that IS a move.
        assert!(resync(&mut index, DiffSide::Both, Some(&w)));
        assert!(index.is_none());
        // And exactly once.
        assert!(!resync(&mut index, DiffSide::Both, Some(&w)));
    }

    /// The side filter through the renderer itself: `show_rows` scrolls over the rows
    /// the mode leaves, and every callback above it is still handed LINE indices.
    ///
    /// That second half is the whole safety argument for the feature — `row_menu_target`
    /// is what a right-click stages through — so it is asserted here rather than left
    /// to the module's doc comment.
    #[test]
    fn a_filtered_pane_lays_out_fewer_rows_and_still_reports_lines() {
        use diff::DiffSide;
        let lines = DiffLines::from(vec![
            DiffLine::new("@@ -1,3 +1,3 @@", LineKind::Hunk),
            DiffLine::new(" ctx", LineKind::Context),
            DiffLine::new("-a", LineKind::Del),
            DiffLine::new("-b", LineKind::Del),
            DiffLine::new("+A", LineKind::Add),
            DiffLine::new(" tail", LineKind::Context),
        ]);
        // Which lines each mode is expected to draw, spelled out rather than derived
        // through anything under test.
        let expect = |side: DiffSide| -> Vec<usize> {
            match side {
                DiffSide::Both => vec![0, 1, 2, 3, 4, 5],
                DiffSide::Old => vec![0, 1, 2, 3, 5],
                DiffSide::New => vec![0, 1, 4, 5],
            }
        };

        for side in DiffSide::ALL {
            let sides =
                (side != DiffSide::Both).then(|| diff::SideIndex::build(&lines, side, None));
            let laid = lay_out_pane(diff::RowMap::new(lines.len(), None, sides.as_ref()));
            let want = expect(side);
            assert_eq!(
                laid.asked,
                want.iter().map(|&l| (l, 0)).collect::<Vec<_>>(),
                "{side:?} draws the wrong lines"
            );
            // The menu target is asked about the same LINE the row builder drew —
            // never the view row — so a right-click in Old or New resolves to the
            // hunk it does in Both.
            assert_eq!(
                laid.menus, want,
                "{side:?} asks the menu about the wrong line"
            );
            // The reported window is contiguous in line space, so under a filter it
            // covers the hidden lines it spans. Every consumer widens it anyway.
            assert_eq!(laid.lines, 0..lines.len(), "{side:?}");
        }
    }

    /// A bodyless file row — a deletion `hide_deleted` hid, a whitespace-only change
    /// under `ignore_ws` — reads dim whether or not the pointer is on it: a click has
    /// nowhere to go, and a hover brightening it would say otherwise.
    #[test]
    fn a_bodyless_file_row_is_dim_whether_or_not_it_is_hovered() {
        assert_eq!(file_row_name_color(false, false), SUBTEXT);
        assert_eq!(file_row_name_color(true, false), SUBTEXT);
        assert_eq!(file_row_name_color(false, true), TEXT);
        assert_ne!(file_row_name_color(true, true), TEXT);
    }

    /// An in-memory `eframe::Storage`, for the toolbar settings' round trips.
    #[derive(Default)]
    struct MapStorage(std::collections::HashMap<String, String>);
    impl eframe::Storage for MapStorage {
        fn get_string(&self, key: &str) -> Option<String> {
            self.0.get(key).cloned()
        }
        fn set_string(&mut self, key: &str, value: String) {
            self.0.insert(key.to_owned(), value);
        }
        fn remove_string(&mut self, key: &str) {
            self.0.remove(key);
        }
        fn flush(&mut self) {}
    }

    /// The diff-shaping half of the toolbar survives storage too — the exhaustive
    /// `load`/`save` pair proves both halves exist, this proves they use one key.
    #[test]
    fn the_toolbar_diff_settings_round_trip_through_storage() {
        let empty = MapStorage::default();
        assert!(
            !ToolbarDiffSettings::load(Some(&empty)).hide_deleted,
            "off by default"
        );
        let mut storage = MapStorage::default();
        ToolbarDiffSettings {
            context: 5,
            ignore_ws: true,
            ignore_blank_lines: true,
            detect_renames: false,
            detect_copies: true,
            hide_deleted: true,
        }
        .save(&mut storage);
        let back = ToolbarDiffSettings::load(Some(&storage));
        assert_eq!(back.context, 5);
        assert!(back.ignore_ws && back.ignore_blank_lines && !back.detect_renames);
        assert!(back.detect_copies && back.hide_deleted);
    }

    /// The toolbar's view settings survive a round trip through storage — which for
    /// `side` is the half the exhaustive `load`/`save` pair cannot check: it is the
    /// only non-boolean there, so it is the only one whose serde derive could be
    /// wrong while both halves are present.
    #[test]
    fn the_toolbar_view_settings_round_trip_through_storage() {
        // Nothing stored yet: the toolbar's own defaults, and `Both` among them.
        let empty = MapStorage::default();
        let fresh = ToolbarViewSettings::load(Some(&empty));
        assert!(!fresh.word_diff && !fresh.line_numbers && !fresh.wrap);
        assert_eq!(fresh.side, diff::DiffSide::Both);

        for side in diff::DiffSide::ALL {
            let mut storage = MapStorage::default();
            ToolbarViewSettings {
                word_diff: true,
                line_numbers: true,
                wrap: true,
                side,
            }
            .save(&mut storage);
            let back = ToolbarViewSettings::load(Some(&storage));
            assert!(back.word_diff && back.line_numbers && back.wrap);
            assert_eq!(back.side, side);
        }
    }

    /// The gutter is prepended by the ROW builder, ahead of the structural early
    /// return: a hunk or file header belongs to the patch and keeps the column
    /// (blank), so it lines up with the code beneath it rather than sitting a
    /// gutter-width to its left. The commit message above the first file takes
    /// none — turning line numbers on must not indent the message.
    #[test]
    fn diff_row_job_puts_every_patch_row_in_one_line_number_column() {
        fn plain(slice: &diff::RowSlice) -> RowStyle<'_> {
            RowStyle {
                spans: &[],
                emphasis: &[],
                slice,
            }
        }
        let hl = highlight::test_highlighter();
        let palette = hl.palette().clone();
        let fid = egui::FontId::monospace(13.0);
        let n = std::num::NonZeroU32::new;
        let lines = DiffLines::from(vec![
            DiffLine::new("commit abc", LineKind::Meta),
            DiffLine::new("@@ -9,2 +9,2 @@", LineKind::Hunk),
            DiffLine::with_linenos("ctx", LineKind::Context, n(9), n(9)),
            DiffLine::with_linenos("-old", LineKind::Del, n(10), None),
            DiffLine::with_linenos("+new", LineKind::Add, None, n(100)),
        ]);
        let g = LineNoGutter::measure(&lines);
        let row = |i: usize, g| {
            let slice = diff::RowSlice::whole(lines.line(i));
            diff_row_job(lines.line(i), plain(&slice), &palette, &fid, g, false, true)
                .0
                .text
        };

        assert_eq!(row(0, g), "commit abc", "the message keeps column 0");
        for (i, want) in [
            (1, "       "),
            (2, " 9   9 "),
            (3, "10     "),
            (4, "   100 "),
        ] {
            let text = row(i, g);
            assert_eq!(&text[..g.chars()], want, "row {i} gutter");
        }

        // Switched off, the same rows render exactly as they did before the gutter
        // existed — the zero-width default writes nothing, for every kind.
        assert_eq!(row(1, LineNoGutter::default()), "@@ -9,2 +9,2 @@");
        assert_eq!(row(2, LineNoGutter::default()), " ctx");

        // Flat mode too: git2 hands a context row no origin char, so the marker
        // column is stood in for rather than skipped — else the context bodies
        // sit one column left of the changed ones, beside a column of numbers
        // that lines up perfectly.
        let flat = |i: usize| {
            let slice = diff::RowSlice::whole(lines.line(i));
            diff_row_job(
                lines.line(i),
                plain(&slice),
                &palette,
                &fid,
                g,
                false,
                false,
            )
            .0
            .text
        };
        assert_eq!(flat(2), " 9   9  ctx");
        assert_eq!(flat(3), "10     -old");
    }

    #[test]
    fn kind_color_maps_each_kind() {
        // Both render paths colour each line by its LineKind from the palette.
        let c = |n| egui::Color32::from_rgb(n, n, n);
        let p = highlight::DiffPalette {
            background: c(1),
            foreground: c(2),
            added: c(3),
            deleted: c(4),
            hunk: c(5),
            file_header: c(6),
            dim: c(7),
            marker: c(8),
            added_bg: c(9),
            deleted_bg: c(10),
        };
        assert_eq!(kind_color(LineKind::Add, &p), p.added);
        assert_eq!(kind_color(LineKind::Del, &p), p.deleted);
        assert_eq!(kind_color(LineKind::Hunk, &p), p.hunk);
        assert_eq!(kind_color(LineKind::FileName, &p), p.file_header);
        assert_eq!(kind_color(LineKind::FileMeta, &p), p.dim);
        assert_eq!(kind_color(LineKind::Stat, &p), p.dim);
        assert_eq!(kind_color(LineKind::Meta, &p), p.foreground);
        assert_eq!(kind_color(LineKind::Context, &p), p.foreground);
        assert_eq!(kind_color(LineKind::Blank, &p), p.foreground);
        // Blank is structural: never handed to the highlighter, unlike Context.
        assert!(!LineKind::Blank.is_code());
        assert!(LineKind::Context.is_code());
    }

    #[test]
    fn file_fully_highlighted_predicate() {
        let span = || (egui::Color32::WHITE, 0..1);

        // Structural-only range is vacuously done.
        let structural = DiffLines::from(vec![DiffLine::new("@@ -1 +1 @@", LineKind::Hunk)]);
        assert!(file_fully_highlighted(
            &structural,
            &RowSpans::blank(1),
            0,
            1
        ));

        // All code lines set (incl. one set to no tokens at all); structural ignored.
        let done = DiffLines::from(vec![
            DiffLine::new("+a", LineKind::Add),
            DiffLine::new("+", LineKind::Add),
            DiffLine::new("@@ -1 +1 @@", LineKind::Hunk),
        ]);
        let mut spans = RowSpans::blank(3);
        spans.set(0, vec![span()]);
        spans.set(1, Vec::new()); // highlighted, produced no tokens
        assert!(file_fully_highlighted(&done, &spans, 0, 3));

        // One code line still unset ⇒ not done.
        let partial = DiffLines::from(vec![
            DiffLine::new("+a", LineKind::Add),
            DiffLine::new("+b", LineKind::Add),
        ]);
        let mut spans = RowSpans::blank(2);
        spans.set(0, vec![span()]);
        assert!(!file_fully_highlighted(&partial, &spans, 0, 2));
    }

    /// A code line outside every tokenizable file range is never coloured and must not
    /// keep the diff listed as pending: that is the bug that made the prefetch trigger
    /// never fire when the question was asked over `[0, len)`.
    #[test]
    fn a_row_outside_every_file_range_is_not_pending() {
        let span = || (egui::Color32::WHITE, 0..1);
        let lines = DiffLines::from(vec![
            DiffLine::new("commit abc", LineKind::Meta), // 0 header (structural)
            // 1: a `Context` line outside any file range (as a no-patch/binary
            // file's placeholder would be) — is_code, but never tokenized.
            DiffLine::new("Binary files differ", LineKind::Context),
            DiffLine::new("+a", LineKind::Add),     // 2 file code
            DiffLine::new(" b", LineKind::Context), // 3 file code
        ]);
        let files = vec![fe("x.rs", Some(2))]; // file's range starts at index 2
        let mut spans = RowSpans::blank(lines.len());
        spans.set(2, vec![span()]);
        spans.set(3, vec![span()]);
        assert_eq!(
            pending_files(&lines, &spans, &files),
            [] as [(usize, usize, usize); 0]
        );

        // An unset code line *inside* the file range ⇒ still pending.
        let mut partial = RowSpans::blank(lines.len());
        partial.set(2, vec![span()]);
        assert_eq!(pending_files(&lines, &partial, &files).len(), 1);
    }

    #[test]
    fn pending_files_skips_fully_highlighted() {
        // file A starts at line 1 [1,3): both code lines Some ⇒ done.
        // file B starts at line 3 [3,5): one code line None ⇒ pending.
        let span = || (egui::Color32::WHITE, 0..1);
        let lines = DiffLines::from(vec![
            DiffLine::new("diff --git", LineKind::FileMeta), // 0 (pre-file header)
            DiffLine::new("+a0", LineKind::Add),
            DiffLine::new("+a1", LineKind::Add), // file A: [1,3)
            DiffLine::new("+b0", LineKind::Add),
            DiffLine::new("+b1", LineKind::Add), // file B: [3,5)
        ]);
        let files = vec![fe("a.rs", Some(1)), fe("b.rs", Some(3))];
        let mut spans = RowSpans::blank(lines.len());
        for row in [1, 2, 3] {
            spans.set(row, vec![span()]);
        }
        // Row 4 is left unset ⇒ file B is not done.

        let pending: Vec<usize> = pending_files(&lines, &spans, &files)
            .into_iter()
            .map(|(fi, _, _)| fi)
            .collect();
        assert_eq!(pending, vec![1], "only file B (index 1) still needs work");
    }

    #[test]
    fn diff_cache_key_includes_theme_enabled_show_stats_and_content() {
        use highlight::EmbeddedThemeName as T;
        let key = |theme: T, enabled: bool, show_stats: bool, content: u64| DiffCacheKey {
            oid: git2::Oid::ZERO_SHA1,
            settings: DiffSettings { show_stats, ..ds() },
            theme,
            enabled,
            content,
            drivers: 0,
            languages: 0,
        };
        let dark = T::CatppuccinMocha;
        let mut c: DiffCache<DiffCacheKey, u32> = DiffCache::new(100);
        assert_eq!(c.insert(key(dark, true, true, 0), 1, 1), [] as [u32; 0]);
        assert_eq!(
            c.remove(&key(T::CatppuccinLatte, true, true, 0)),
            None,
            "different theme ⇒ miss"
        );
        assert_eq!(
            c.remove(&key(dark, false, true, 0)),
            None,
            "different enabled ⇒ miss"
        );
        assert_eq!(
            c.remove(&key(dark, true, false, 0)),
            None,
            "different show_stats ⇒ miss"
        );
        // content distinguishes virtual diffs whose working-tree content changed.
        assert_eq!(
            c.remove(&key(dark, true, true, 7)),
            None,
            "different content ⇒ miss"
        );
        assert_eq!(
            c.remove(&key(dark, true, true, 0)),
            Some(1),
            "same key ⇒ hit"
        );
    }

    /// An edited `diff.<name>.textconv` replaces a driven file's whole body without
    /// moving the oid or any setting, so the driver fingerprint has to be in the key.
    ///
    /// Three things rest on it, and none of them is an eviction sweep: a warm still
    /// running under the pre-edit map now MISSES instead of landing back in the cache
    /// the edit just cleared, `load_selected_diff` rebuilds the pane the reader is
    /// looking at instead of early-returning on an identical key, and
    /// `install_preferring_cache` installs that rebuild instead of dropping it.
    /// The grammar map decides which syntax a file is tokenized with, so an edited
    /// `[diff.languages]` changes a cached diff's SPANS without moving its oid or any
    /// `DiffSettings` field. In the key it simply misses.
    ///
    /// This replaced a `span_gen` epoch stamped on every warm job and threaded through
    /// the pool's whole protocol. Without the field, a warm dispatched under the old
    /// map comes back passing `key_is_current`, is cached carrying plain-text spans,
    /// and is then skipped by every later dispatch via `diff_cache.contains` — flat for
    /// the rest of the session.
    #[test]
    fn diff_cache_key_includes_the_language_map() {
        let key = |languages: u64| DiffCacheKey {
            oid: git2::Oid::ZERO_SHA1,
            settings: ds(),
            theme: highlight::DEFAULT_THEME,
            enabled: true,
            content: 0,
            drivers: 0,
            languages,
        };
        let mut c: DiffCache<DiffCacheKey, u32> = DiffCache::new(100);
        assert_eq!(c.insert(key(0), 1, 1), [] as [u32; 0]);
        assert_eq!(c.remove(&key(7)), None, "different language map ⇒ miss");
        assert_eq!(c.remove(&key(0)), Some(1), "same key ⇒ hit");
        assert!(
            !key(0).same_modulo_content(&key(7)),
            "and it is row identity, not a content hash: the virtual rows' eviction \
             sweep must not treat two grammar maps as one row"
        );
    }

    /// The fingerprint is a function of the map's CONTENT, not of its identity — two
    /// equal maps must key alike or every reload of an unchanged config would miss the
    /// whole cache, and two different ones must not or the miss never happens.
    #[test]
    fn the_language_fingerprint_follows_the_maps_content() {
        let map = |pairs: &[(&str, &str)]| -> highlight::LanguageMap {
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect()
        };
        let fp = highlight::languages_fingerprint;
        assert_eq!(
            fp(&map(&[("oml", "xml"), ("tfvars", "hcl")])),
            fp(&map(&[("tfvars", "hcl"), ("oml", "xml")])),
            "a BTreeMap is ordered, so insertion order must not change the fingerprint"
        );
        assert_ne!(
            fp(&map(&[("oml", "xml")])),
            fp(&map(&[("oml", "json")])),
            "a changed grammar must move it"
        );
        assert_ne!(
            fp(&map(&[("oml", "xml")])),
            fp(&map(&[("oml", "xml"), ("tfvars", "hcl")])),
            "an added extension must move it"
        );
        assert_ne!(
            fp(&map(&[])),
            fp(&map(&[("oml", "xml")])),
            "and the empty map — the default — must not collide with a configured one"
        );
    }

    #[test]
    fn diff_cache_key_includes_the_driver_fingerprint() {
        let key = |drivers: u64| DiffCacheKey {
            oid: git2::Oid::ZERO_SHA1,
            settings: ds(),
            theme: highlight::DEFAULT_THEME,
            enabled: true,
            content: 0,
            drivers,
            languages: 0,
        };
        let mut c: DiffCache<DiffCacheKey, u32> = DiffCache::new(100);
        assert_eq!(c.insert(key(0), 1, 1), [] as [u32; 0]);
        assert_eq!(c.remove(&key(7)), None, "different drivers ⇒ miss");
        assert_eq!(c.remove(&key(0)), Some(1), "same key ⇒ hit");
        assert!(
            !key(0).same_modulo_content(&key(7)),
            "and it is row identity, not a content hash: the virtual rows' eviction \
             sweep must not treat two driver maps as one row"
        );
    }

    /// The invariant the range row's synchronous cache hit rests on: the key its worker
    /// caches a result under is the key the UI already built before dispatching. Taking
    /// its `content` from the computed diff would break that — the UI cannot know that
    /// value — which is exactly why the working-tree rows miss on every visit.
    #[test]
    fn finalize_only_re_keys_the_rows_that_had_nothing_else_to_pin_them() {
        use highlight::EmbeddedThemeName as T;
        let data = DiffData::new(
            vec![diff::DiffLine::new("+x", diff::LineKind::Add)],
            Vec::new(),
        );
        let key = |o: git2::Oid, content: u64| DiffCacheKey {
            oid: o,
            settings: ds(),
            theme: T::CatppuccinMocha,
            enabled: true,
            content,
            drivers: 0,
            languages: 0,
        };

        let ends = diff::RangeEnds {
            base: oid(1),
            head: oid(2),
        };
        let pinned = diff::hash_range_ends(ends);
        assert_eq!(
            finalize_diff_key(key(diff::oid_range(), pinned), CommitKind::Range, &data).content,
            pinned,
            "the endpoints already pinned it — finalize must leave the key alone"
        );
        assert_eq!(
            finalize_diff_key(key(oid(3), 0), CommitKind::Real, &data).content,
            0,
            "a real commit's oid pins it"
        );
        assert_ne!(
            finalize_diff_key(
                key(diff::oid_uncommitted(), 0),
                CommitKind::Uncommitted,
                &data
            )
            .content,
            0,
            "nothing but the diff pins a working-tree row"
        );
    }

    /// Endpoint keying is only sound if the hash moves whenever the endpoints do —
    /// `HEAD` advancing under `main..` resolves a new head oid, and the diff cached for
    /// the old pair must not be served for the new one.
    #[test]
    fn the_range_key_moves_with_its_endpoints() {
        let h = |base, head| diff::hash_range_ends(diff::RangeEnds { base, head });
        assert_eq!(h(oid(1), oid(2)), h(oid(1), oid(2)));
        assert_ne!(h(oid(1), oid(2)), h(oid(1), oid(3)), "head moved");
        assert_ne!(h(oid(1), oid(2)), h(oid(3), oid(2)), "base moved");
        assert_ne!(h(oid(1), oid(2)), h(oid(2), oid(1)), "the pair is ordered");
    }

    #[test]
    fn diff_cache_key_includes_detect_toggles() {
        let key = |detect_renames: bool, detect_copies: bool| DiffCacheKey {
            oid: git2::Oid::ZERO_SHA1,
            settings: DiffSettings {
                show_stats: true,
                detect_renames,
                detect_copies,
                ..ds()
            },
            theme: highlight::DEFAULT_THEME,
            enabled: true,
            content: 0,
            drivers: 0,
            languages: 0,
        };
        let mut c: DiffCache<DiffCacheKey, u32> = DiffCache::new(100);
        assert_eq!(c.insert(key(false, false), 1, 1), [] as [u32; 0]);
        assert_eq!(
            c.remove(&key(true, false)),
            None,
            "different detect_renames ⇒ miss"
        );
        assert_eq!(
            c.remove(&key(false, true)),
            None,
            "different detect_copies ⇒ miss"
        );
        assert_eq!(c.remove(&key(false, false)), Some(1), "same key ⇒ hit");
    }

    #[test]
    fn oid_hex_starts_with_matches_full_string_semantics() {
        let oid = git2::Oid::from_bytes(&[0xab; 20]).unwrap(); // hex "abab…ab" (40 chars)
        assert!(oid_hex_starts_with(oid, "")); // empty prefix always matches
        assert!(oid_hex_starts_with(oid, "a"));
        assert!(oid_hex_starts_with(oid, "abab"));
        assert!(oid_hex_starts_with(oid, &oid.to_string())); // whole hex
        assert!(!oid_hex_starts_with(oid, "abc")); // 3rd char is 'a', not 'c'
        assert!(!oid_hex_starts_with(oid, "xyz")); // non-hex never matches
        assert!(!oid_hex_starts_with(oid, &format!("{oid}0"))); // longer than the hex
        // Matches String::starts_with over the real hex for a mixed oid.
        let mixed = git2::Oid::from_bytes(&[
            0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ])
        .unwrap();
        let hex = mixed.to_string();
        for k in 0..=hex.len() {
            assert_eq!(
                oid_hex_starts_with(mixed, &hex[..k]),
                hex.starts_with(&hex[..k])
            );
        }
    }

    /// The combined range row's source, over placeholder endpoints — for the tests that
    /// only care THAT a row is the range row, not which range it spans.
    pub fn range_row() -> DiffSource {
        DiffSource::Range(diff::RangeEnds {
            base: oid(1),
            head: oid(2),
        })
    }

    /// A bare `CommitInfo` carrying only a source, for prefetch-target tests.
    pub fn ci(source: DiffSource) -> CommitInfo {
        CommitInfo::new(
            source,
            String::new(),
            String::new(),
            0,
            0,
            Vec::new(),
            Vec::new(),
            None,
        )
    }

    /// A seeded stand-in for the dispatch's live memory reading.
    ///
    /// `heavy_fits` takes that reading as a parameter — one per dispatch rather than one
    /// per candidate row — which is also what lets a test state the machine it is
    /// reasoning about instead of inheriting whatever `/proc/meminfo` says right now.
    /// 8GiB: room for any ordinary row, not room for a `u64::MAX`-sized one.
    pub fn memory_reading() -> std::cell::OnceCell<Option<u64>> {
        std::cell::OnceCell::from(Some(8 << 30))
    }

    /// Whether `logger` would emit `level` from `target`. `Log::enabled` is the same
    /// question the macros ask, so this exercises the real directives rather than a
    /// model of them; `build()` does not install anything globally.
    fn logs(logger: &impl log::Log, target: &str, level: log::Level) -> bool {
        logger.enabled(&log::Metadata::builder().level(level).target(target).build())
    }

    /// A `C`/`POSIX` locale is not a BCP-47 tag, and the font fallback warns about it on
    /// every launch before using the platform default anyway.
    #[test]
    fn the_font_providers_locale_warning_is_muted() {
        let logger = log_defaults().parse_filters("warn").build();
        assert!(!logs(
            &logger,
            "egui_system_font_provider",
            log::Level::Warn
        ));
        assert!(logs(
            &logger,
            "egui_system_font_provider",
            log::Level::Error
        ));
    }

    /// egui's clipboard init warns on every run of a Wayland session with no reachable
    /// X11 server. Muted — but only that module, and only below `error`, so a real
    /// clipboard failure still reaches the terminal.
    #[test]
    fn the_routine_clipboard_warning_is_muted_and_nothing_else_is() {
        // "warn" is what `default_filter_or` supplies when RUST_LOG is unset.
        let logger = log_defaults().parse_filters("warn").build();
        assert!(
            !logs(&logger, "egui_winit::clipboard", log::Level::Warn),
            "the arboard init warning is noise, not news"
        );
        assert!(
            logs(&logger, "egui_winit::clipboard", log::Level::Error),
            "a real clipboard error still surfaces"
        );
        assert!(
            logs(&logger, "egui_winit", log::Level::Warn),
            "the rest of egui_winit is untouched"
        );
        assert!(
            logs(&logger, "gitkay::highlight", log::Level::Warn),
            "and so is gitkay — the missing-grammar warning has to arrive"
        );
        assert!(
            !logs(&logger, "gitkay", log::Level::Debug),
            "debug still needs asking for"
        );
    }

    /// The mute is liftable, but only by naming the module exactly — `env_logger` picks
    /// the LONGEST directive prefixing the target, so a broader `egui_winit=warn` loses
    /// to our `egui_winit::clipboard`. Insertion order decides only between names of
    /// equal length, which is exactly the case that matters here: it is what lets the
    /// reader's own `egui_winit::clipboard=warn` outrank ours, and it holds only
    /// because `log_builder` sets its defaults before `parse_env` appends.
    #[test]
    fn the_mute_is_liftable_only_by_naming_the_module_exactly() {
        let muted = |spec: &str| {
            let logger = log_defaults().parse_filters(spec).build();
            !logs(&logger, "egui_winit::clipboard", log::Level::Warn)
        };
        assert!(
            !muted("egui_winit::clipboard=warn"),
            "the exact module name lifts it"
        );
        assert!(
            muted("egui_winit=warn"),
            "a shorter prefix does not — the longer directive still wins"
        );
        assert!(muted("debug"), "nor does turning everything up");
    }

    /// An explicit `RUST_LOG` REPLACES the default level rather than adding to it —
    /// `env_logger`'s own semantics, and what `RUST_LOG=gitkay=debug` has always meant
    /// here: gitkay's timing logs, and silence from everything else.
    ///
    /// Which is why `log_defaults` holds only the mute. Setting the baseline there as a
    /// `filter_level` directive looks equivalent and is not: a `None`-named directive
    /// survives `RUST_LOG` instead of being replaced by it, so asking for gitkay's own
    /// debug output would newly drag in warnings from wgpu, winit and everything else
    /// linked in. That shipped once; this is the test that would have caught it.
    #[test]
    fn rust_log_replaces_the_baseline_rather_than_adding_to_it() {
        let logger = log_defaults().parse_filters("gitkay=debug").build();
        assert!(
            logs(&logger, "gitkay", log::Level::Debug),
            "what was asked for"
        );
        assert!(
            !logs(&logger, "wgpu_hal::vulkan", log::Level::Warn),
            "and nothing else, not even at warn"
        );
    }

    #[test]
    fn view_moved_enough_needs_half_a_window() {
        let prev = 100..118; // 18 rows
        assert!(!view_moved_enough(&prev, &(100..118)), "unmoved");
        assert!(
            !view_moved_enough(&prev, &(103..121)),
            "3 rows — under half"
        );
        assert!(
            !view_moved_enough(&prev, &(92..110)),
            "8 rows up — under half"
        );
        assert!(
            view_moved_enough(&prev, &(109..127)),
            "9 rows — half a window"
        );
        assert!(
            view_moved_enough(&prev, &(91..109)),
            "9 rows up — half a window"
        );
    }

    /// The band is derived from the window length, so growing the pane extends the
    /// band past what the last dispatch covered without the top row moving at all.
    #[test]
    fn view_moved_enough_on_a_resized_window() {
        assert!(view_moved_enough(&(100..118), &(100..130)), "grown by 12");
        assert!(view_moved_enough(&(100..118), &(100..112)), "shrunk by 6");
    }

    /// `show_rows` hands back a range whose length wobbles by a row while a window
    /// lays out or a fractional scroll offset rounds. Re-aiming on that — which
    /// comparing lengths for inequality did — is a dispatch storm: measured at
    /// startup as 127 rows, then 21, 17, 2, 1, 4, 1 …, each bumping the epoch and
    /// stacking a fresh pool on the previous one's still-running diffs.
    #[test]
    fn view_moved_enough_ignores_a_one_row_wobble() {
        assert!(!view_moved_enough(&(100..118), &(100..119)), "grown by one");
        assert!(
            !view_moved_enough(&(100..118), &(100..117)),
            "shrunk by one"
        );
        assert!(!view_moved_enough(&(100..118), &(101..119)), "slid by one");
    }

    /// A zero-length view (before the first render stores a range) would give a zero
    /// threshold, and `>=` would then call every frame a move.
    #[test]
    fn view_moved_enough_on_an_empty_view_needs_an_actual_move() {
        assert!(!view_moved_enough(&(0..0), &(0..0)));
        assert!(view_moved_enough(&(0..0), &(1..1)));
    }

    /// Only what can change a COUNT invalidates cached stats. `context` cannot
    /// — clearing on it would blank the whole column and recompute a screenful
    /// of diffs every time the toolbar's +/- buttons are clicked.
    #[test]
    fn stats_relevant_ignores_presentation_only_settings() {
        let base = ds();
        assert_eq!(
            stats_relevant(base),
            stats_relevant(DiffSettings {
                context: 12,
                ..base
            }),
            "context changes no count"
        );
        assert_eq!(
            stats_relevant(base),
            stats_relevant(DiffSettings {
                show_stats: true,
                ..base
            }),
            "show_stats is presentation-only"
        );
        assert_ne!(
            stats_relevant(base),
            stats_relevant(DiffSettings {
                ignore_ws: true,
                ..base
            })
        );
        assert_ne!(
            stats_relevant(base),
            stats_relevant(DiffSettings {
                ignore_blank_lines: true,
                ..base
            })
        );
        assert_ne!(
            stats_relevant(base),
            stats_relevant(DiffSettings {
                detect_renames: true,
                ..base
            })
        );
        assert_ne!(
            stats_relevant(base),
            stats_relevant(DiffSettings {
                detect_copies: true,
                ..base
            })
        );
        assert_ne!(
            stats_relevant(base),
            stats_relevant(DiffSettings {
                textconv: true,
                ..base
            }),
            "a driven row's counts are its CONVERTED lines, so this changes them"
        );
    }

    /// A failed commit is recorded as `None` and must NOT be asked again: the
    /// dispatcher would re-queue it every frame, busy-looping against a broken
    /// object.
    #[test]
    fn stats_targets_skips_known_and_failed_rows() {
        let commits = vec![
            ci(DiffSource::Commit(oid(1))),
            ci(DiffSource::Commit(oid(2))),
            ci(DiffSource::Commit(oid(3))),
            ci(DiffSource::Commit(oid(4))),
        ];
        let mut known: HashMap<git2::Oid, Option<CommitStats>> = HashMap::new();
        known.insert(
            oid(2),
            Some(CommitStats {
                files: 1,
                lines: LineStats::Counted(1, 0),
            }),
        );
        known.insert(oid(3), None); // tried, failed

        let got = stats_targets(&commits, 0..4, &known, StatsWant::FilesAndLines, None);
        assert_eq!(got, vec![oid(1), oid(4)]);
        // A failed row stays skipped for the cheaper want too.
        assert_eq!(
            stats_targets(&commits, 0..4, &known, StatsWant::FilesOnly, None),
            vec![oid(1), oid(4)]
        );
    }

    /// A `FilesOnly` entry carries `lines: None`, which is "not asked for", not
    /// "nothing changed". It satisfies a `FilesOnly` want and must NOT satisfy a
    /// `FilesAndLines` one, or turning `line_count` on would leave every cached
    /// row with a permanently blank `+`/`-` pair — the reason this used to be
    /// patched over by blanking the whole map from the config reload.
    #[test]
    fn stats_targets_requeues_a_files_only_row_when_lines_are_wanted() {
        let commits = vec![
            ci(DiffSource::Commit(oid(1))),
            ci(DiffSource::Commit(oid(2))),
        ];
        let mut known: HashMap<git2::Oid, Option<CommitStats>> = HashMap::new();
        known.insert(
            oid(1),
            Some(CommitStats {
                files: 3,
                lines: LineStats::NotAsked, // computed under StatsWant::FilesOnly
            }),
        );
        known.insert(
            oid(2),
            Some(CommitStats {
                files: 3,
                lines: LineStats::Counted(7, 2),
            }),
        );

        assert_eq!(
            stats_targets(&commits, 0..2, &known, StatsWant::FilesAndLines, None),
            vec![oid(1)],
            "the FilesOnly entry has no lines to show, so it must be recomputed"
        );
        assert!(
            stats_targets(&commits, 0..2, &known, StatsWant::FilesOnly, None).is_empty(),
            "and it fully answers a FilesOnly want — as does the richer entry"
        );
    }

    /// `stats_targets` answers for whatever range it is handed and clamps to the
    /// list; the two-phase dispatch (visible rows, then `warm_band`) is what turns
    /// that into "visible first". Pinning the clamp here keeps a band that runs past
    /// the end of a short list from panicking.
    /// A virtual row whose own diff the pane is loading is not a target: the install
    /// hands the column its numbers, and a stats job would build a second full worktree
    /// diff to say the same thing.
    #[test]
    fn stats_targets_leaves_a_row_the_pane_is_loading_to_the_pane() {
        let commits = vec![ci(DiffSource::Uncommitted), ci(DiffSource::Commit(oid(1)))];
        let known = HashMap::new();
        assert_eq!(
            stats_targets(
                &commits,
                0..2,
                &known,
                StatsWant::FilesAndLines,
                Some(oid_uncommitted())
            ),
            vec![oid(1)]
        );
        assert_eq!(
            stats_targets(&commits, 0..2, &known, StatsWant::FilesAndLines, None),
            vec![oid_uncommitted(), oid(1)]
        );
    }

    #[test]
    fn stats_targets_is_limited_to_the_range_it_is_given() {
        let commits = vec![
            ci(DiffSource::Commit(oid(1))),
            ci(DiffSource::Commit(oid(2))),
            ci(DiffSource::Commit(oid(3))),
            ci(DiffSource::Commit(oid(4))),
        ];
        let known = HashMap::new();
        assert_eq!(
            stats_targets(&commits, 1..3, &known, StatsWant::FilesAndLines, None),
            vec![oid(2), oid(3)]
        );
        // A range past the end must clamp, not panic.
        assert_eq!(
            stats_targets(&commits, 3..99, &known, StatsWant::FilesAndLines, None),
            vec![oid(4)]
        );
    }

    /// The two-phase rule the dispatcher implements: while any visible row is
    /// unknown the batch is visible-only, and the band is asked for only once they
    /// are all known. A single batch spanning both would leave the on-screen numbers
    /// blank while the one-batch-at-a-time worker ground through rows nobody can see.
    #[test]
    fn stats_two_phase_prefers_visible_rows_over_the_band() {
        let commits: Vec<CommitInfo> = (0..40).map(|n| ci(DiffSource::Commit(oid(n)))).collect();
        let view = 20..25;
        let want = StatsWant::FilesAndLines;
        let mut known: HashMap<git2::Oid, Option<CommitStats>> = HashMap::new();

        // Phase 1: nothing known ⇒ exactly the visible rows.
        assert_eq!(
            stats_targets(&commits, view.clone(), &known, want, None),
            (20..25).map(oid).collect::<Vec<_>>(),
            "visible rows only while any is unknown"
        );

        // Once every visible row is known, phase 1 comes back empty and the band is
        // what remains to warm.
        for n in 20..25 {
            known.insert(
                oid(n),
                Some(CommitStats {
                    files: 1,
                    lines: LineStats::Counted(1, 1),
                }),
            );
        }
        assert_eq!(
            stats_targets(&commits, view.clone(), &known, want, None),
            [] as [git2::Oid; 0]
        );
        let band = stats_targets(&commits, warm_band(&view), &known, want, None);
        assert_eq!(band.len(), 10, "band is 15 rows less the 5 already known");
        assert!(band.contains(&oid(15)), "one window above");
        assert!(band.contains(&oid(29)), "one window below");
    }

    /// A `--reflog` view shows the same oid at several visible indices
    /// (reset-and-back, amends). `stats_targets` must yield exactly one
    /// target per distinct oid, in first-appearance order — not one per row —
    /// because a duplicated target would put N jobs for one commit in the pool's
    /// queue, where all but one are a wasted dequeue at best —
    /// and because the returned list is what `dispatch_commit_stats` compares
    /// against `stats_submitted`, so a list varying with row *positions* rather
    /// than content would resubmit on every scroll.
    #[test]
    fn stats_targets_dedupes_reflog_repeated_oids() {
        // reset-and-back: oid(1) shows up again a couple of entries later.
        let commits = vec![
            ci(DiffSource::Commit(oid(1))),
            ci(DiffSource::Commit(oid(2))),
            ci(DiffSource::Commit(oid(1))),
            ci(DiffSource::Commit(oid(3))),
            ci(DiffSource::Commit(oid(1))),
        ];
        let known = HashMap::new();
        assert_eq!(
            stats_targets(&commits, 0..5, &known, StatsWant::FilesAndLines, None),
            vec![oid(1), oid(2), oid(3)]
        );
    }

    /// The commit list's right-hand fields line up only because every row asks
    /// one `MetaCols` for its x positions. That arithmetic is pure — three widths
    /// and three gap constants — so it is pinned here rather than left to the eye
    /// on a running app, where a swapped gap or a dropped margin looks like a few
    /// points of drift.
    #[test]
    fn meta_origins_lay_the_columns_out_right_to_left() {
        let cols = MetaCols {
            sha: 50.0,
            author: 144.0,
            date: 115.0,
            stats_cell: 43.0,
            date_col: DateCol::Absolute,
        };
        let right_x = 1000.0;
        let at = cols.origins(right_x);

        // Each field ends one gap before the next one starts, and the date ends
        // one margin short of the row.
        assert_eq!(at.date + cols.date, right_x - META_RIGHT_MARGIN);
        assert_eq!(at.author + cols.author, at.date - META_GAP_AUTHOR_DATE);
        assert_eq!(at.sha + cols.sha, at.author - META_GAP_SHA_AUTHOR);
        // Left to right, so a swapped pair of gaps cannot pass the checks above
        // by shuffling the fields.
        assert!(at.sha < at.author && at.author < at.date);

        // Widening any one column pushes everything to ITS LEFT over by exactly
        // that much and moves nothing to its right — which is what lets the stats
        // cells (which end at `sha`) reserve their space independently.
        let wider = MetaCols {
            author: cols.author + 10.0,
            ..cols
        };
        let then = wider.origins(right_x);
        assert_eq!(then.date, at.date, "the date column does not move");
        assert_eq!(then.author, at.author - 10.0);
        assert_eq!(then.sha, at.sha - 10.0);
    }

    /// Counts are compacted so a fixed-width cell can never overflow: at most
    /// five characters, which with a sign fits the six-character cell.
    #[test]
    fn compact_count_never_exceeds_five_characters() {
        assert_eq!(compact_count(0), "0");
        assert_eq!(compact_count(42), "42");
        assert_eq!(compact_count(99_999), "99999");
        assert_eq!(compact_count(100_000), "100k");
        assert_eq!(compact_count(123_456), "123k");
        assert_eq!(compact_count(9_999_999), "9999k");
        assert_eq!(compact_count(10_000_000), "10M");
        assert_eq!(compact_count(12_345_678), "12M");
        // Past anything a diff can reach, but the promise is unconditional, so
        // the ladder has to keep climbing. `pow` rather than a literal: a
        // 10-digit literal doesn't fit a 32-bit `usize` and wouldn't compile.
        assert_eq!(compact_count(10usize.pow(10)), "10G");
        assert_eq!(compact_count(10usize.pow(13)), "10T");
        assert_eq!(compact_count(10usize.pow(16)), "10P");
        assert_eq!(compact_count(10usize.pow(19)), "10E");
        for n in [0, 1, 99_999, 100_000, 9_999_999, 10_000_000, 999_999_999] {
            assert!(compact_count(n).len() <= 5, "{n} → {}", compact_count(n));
        }
        // Every magnitude the type can hold, up to its maximum — a cap that
        // stops being true somewhere above the test data is not a cap, and the
        // cell width is derived from it.
        let mut n: usize = 1;
        while let Some(next) = n.checked_mul(10) {
            assert!(compact_count(n).len() <= 5, "{n} → {}", compact_count(n));
            n = next;
        }
        assert!(
            compact_count(usize::MAX).len() <= 5,
            "usize::MAX → {}",
            compact_count(usize::MAX)
        );
    }

    /// `[commit_list]` decides how many cells a row reserves, and so how much
    /// width the summary loses to them. Both keys off is no column at all — not
    /// a blank gap where one would have been.
    #[test]
    fn stats_cell_count_follows_the_config() {
        let cfg = |file_count, line_count| config::CommitListSection {
            file_count,
            line_count,
            ..Default::default()
        };
        assert_eq!(stats_cell_count(cfg(true, true)), 3);
        assert_eq!(stats_cell_count(cfg(true, false)), 1);
        // The line counts are a pair: `+n` and `-n` are separate cells, so a
        // long `+` count can never push the `-` count out of alignment.
        assert_eq!(stats_cell_count(cfg(false, true)), 2);
        assert_eq!(stats_cell_count(cfg(false, false)), 0);
        assert_eq!(
            stats_cell_count(config::CommitListSection::default()),
            3,
            "the default shows all three"
        );
    }

    /// Invalidating while rows are in flight must clear the submitted list too.
    ///
    /// The old hazard was an unreleased CLAIM: the in-flight set doubled as the "a batch
    /// is running" gate, so results discarded by the epoch check left claims nothing
    /// could free, and the column died silently for the session. Pool-side RAII claims
    /// made that unrepresentable. What replaces it is subtler and just as fatal:
    /// `dispatch_commit_stats` submits only when the target list differs from
    /// `stats_submitted`, so leaving that list behind makes the next dispatch compare an
    /// unchanged list against a freshly cleared map and never re-queue — the same
    /// silently-stuck column, reached a different way.
    ///
    /// Driven through the production function, so deleting its `submitted.clear()` turns
    /// this red.
    #[test]
    fn invalidating_mid_flight_lets_the_dispatcher_requeue() {
        let mut submitted: Vec<git2::Oid> = Vec::new();
        let mut known: HashMap<git2::Oid, Option<CommitStats>> = HashMap::new();
        let epoch = Epoch::default();
        let batch = vec![oid(1), oid(2), oid(3)];

        // Dispatch: the pool is handed this list under the current epoch.
        let dispatched_epoch = epoch.current();
        submitted.clone_from(&batch);

        invalidate_stats_state(&mut known, &mut submitted, &epoch);

        // The in-flight results land and are stale — the same `is_current` gate
        // `drain_commit_stats` applies, over the same `Epoch`.
        for o in &batch {
            if !epoch.is_current(dispatched_epoch) {
                continue;
            }
            known.insert(*o, None);
        }

        assert!(
            known.is_empty(),
            "stale results must not land in the freshly cleared map"
        );
        assert_ne!(
            submitted, batch,
            "the submitted list must not survive an invalidation, or the next dispatch \
             finds it unchanged and never re-queues"
        );
    }

    /// A `None` landing for an oid that already holds `Some(_)` must not clobber it.
    ///
    /// Pins `install_stats_result`'s guard, which is defence rather than a path the
    /// current queueing reaches: with per-row jobs and a claim per oid, each row reports
    /// once. The cost of being wrong is a number silently replaced by a blank, so the
    /// guard stays and this holds it in place.
    #[test]
    fn a_none_result_does_not_clobber_an_already_succeeded_row() {
        let stats = CommitStats {
            files: 2,
            lines: LineStats::Counted(3, 1),
        };
        let mut known: HashMap<git2::Oid, Option<CommitStats>> = HashMap::new();
        known.insert(oid(1), Some(stats));

        install_stats_result(&mut known, oid(1), None);

        assert_eq!(
            known.get(&oid(1)),
            Some(&Some(stats)),
            "a failure must not overwrite an already-succeeded row"
        );
    }

    /// A `FilesOnly` answer landing on a row whose numbers are already in must not
    /// take them back out — and unlike the `None` guard above, this one IS reachable.
    ///
    /// `run_stats_job`'s costly/driven branch sends the file count and stops, on the
    /// premise that the row's own diff supplies the line counts instead; `cache_diff`
    /// harvests them the moment that diff lands, which can be while the stats job is
    /// still running. The downgrade is terminal, not merely a lost frame: that branch
    /// puts the oid in the coordinator's `measured`, so `SubmitStats` filters the row
    /// out of every later submission, while `stats_targets` reads `NotAsked` under a
    /// `FilesAndLines` want as still owed and re-lists it every frame — a cell blank
    /// for the session, and `dispatch_commit_stats` never reaching its band-warm phase
    /// while the row is on screen.
    #[test]
    fn a_files_only_answer_does_not_take_back_line_counts_already_harvested() {
        let counted = CommitStats {
            files: 2,
            lines: LineStats::Counted(3, 1),
        };
        let mut known: HashMap<git2::Oid, Option<CommitStats>> = HashMap::new();
        known.insert(oid(1), Some(counted));

        install_stats_result(
            &mut known,
            oid(1),
            Some(CommitStats {
                files: 2,
                lines: LineStats::NotAsked,
            }),
        );
        assert_eq!(
            known.get(&oid(1)),
            Some(&Some(counted)),
            "the deferral's file count must not replace numbers the diff already gave"
        );

        // `Withheld` is an ANSWER — the job saying it has none to give — so it installs
        // where there are no counts, and a later `Counted` replaces it. But it never
        // takes counts back: a driven virtual row's stats job withholds, and the pane's
        // install of that row harvests the real numbers — a job still running then would
        // otherwise blank what the sidebar shows.
        let withheld = CommitStats {
            files: 2,
            lines: LineStats::Withheld,
        };
        install_stats_result(&mut known, oid(1), Some(withheld));
        assert_eq!(
            known.get(&oid(1)),
            Some(&Some(counted)),
            "a withheld answer must not replace real counts"
        );
        let mut asked: HashMap<git2::Oid, Option<CommitStats>> = HashMap::new();
        install_stats_result(&mut asked, oid(1), Some(withheld));
        assert_eq!(asked.get(&oid(1)), Some(&Some(withheld)));
        install_stats_result(&mut asked, oid(1), Some(counted));
        assert_eq!(asked.get(&oid(1)), Some(&Some(counted)));

        // And a row that has said nothing yet takes the file count, which is the
        // whole point of sending it early.
        let mut fresh: HashMap<git2::Oid, Option<CommitStats>> = HashMap::new();
        let files_only = CommitStats {
            files: 7,
            lines: LineStats::NotAsked,
        };
        install_stats_result(&mut fresh, oid(2), Some(files_only));
        assert_eq!(fresh.get(&oid(2)), Some(&Some(files_only)));
    }

    /// `cache_diff` harvests the column off a built diff, and the settings half of that
    /// decision is not defensive — it is the only thing standing between the toolbar's
    /// rename/whitespace toggles and a permanently wrong number.
    ///
    /// The sequence: the toggle runs `invalidate_stats_if_counts_changed` (clearing the
    /// map), then `load_selected_diff`, whose `stash_current_diff` calls `cache_diff`
    /// with the OUTGOING diff — built under the settings just toggled away from. Without
    /// the check that pre-toggle count lands in the freshly cleared map, `stats_targets`
    /// reads it as known, and the column disagrees with the pane beside it for good.
    #[test]
    fn a_diff_built_under_other_count_settings_may_not_feed_the_column() {
        let k = |o: git2::Oid, settings| DiffCacheKey {
            oid: o,
            settings,
            theme: highlight::EmbeddedThemeName::CatppuccinMocha,
            enabled: true,
            content: 0,
            drivers: 7,
            languages: 0,
        };
        let now = ds();
        assert!(
            stats_harvestable(&k(oid(1), now), now, 7),
            "the ordinary path: same settings, same drivers, real commit"
        );
        // Not a count setting: a hidden deletion keeps its counts, so a diff built
        // under the other `hide_deleted` still answers the column correctly.
        assert!(
            stats_harvestable(
                &k(
                    oid(1),
                    DiffSettings {
                        hide_deleted: !now.hide_deleted,
                        ..now
                    }
                ),
                now,
                7
            ),
            "hide_deleted moves no count"
        );
        // The drivers travel the same route as the settings — `apply_driver_change`
        // clears the map and reloads, and `stash_current_diff` hands the outgoing diff
        // to `cache_diff` — and a driven file's counts move with the command, so a diff
        // built under the edited-away driver may not repopulate the column either.
        assert!(
            !stats_harvestable(&k(oid(1), now), now, 8),
            "a diff built under other textconv drivers counts differently"
        );
        // `context` reshapes the patch but cannot move a COUNT, so widening it must not
        // cost the column an otherwise free harvest.
        assert!(
            stats_harvestable(&k(oid(1), DiffSettings { context: 9, ..now }), now, 7),
            "context is not a count-relevant setting"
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
                !stats_harvestable(&k(oid(1), stale), now, 7),
                "a diff built under a different {what} counts differently than the \
                 column now does"
            );
        }
        // Virtual rows never harvest here — this runs for the diff being REPLACED,
        // which may predate an edit. Theirs come in `sync_virtual_stats`, where the
        // installed content is recorded.
        assert!(!stats_harvestable(&k(oid_uncommitted(), now), now, 7));
        assert!(!stats_harvestable(&k(oid_staged(), now), now, 7));
    }

    /// The uncommitted row's numbers come off the diff the pane installs, in the same
    /// step that records its content — so they are always that content's, a moved
    /// content's old numbers are gone before the new ones land, and a reload that found
    /// the same content still answers a row nothing else will count.
    #[test]
    fn installing_a_virtual_rows_diff_answers_its_stats_cell() {
        let k = |content: u64| DiffCacheKey {
            oid: oid_uncommitted(),
            settings: ds(),
            theme: highlight::EmbeddedThemeName::CatppuccinMocha,
            enabled: true,
            content,
            drivers: 0,
            languages: 0,
        };
        let st = |files| CommitStats {
            files,
            lines: LineStats::Counted(files, 0),
        };
        let mut seen: HashMap<git2::Oid, u64> = HashMap::new();
        let mut known: HashMap<git2::Oid, Option<CommitStats>> = HashMap::new();

        sync_virtual_stats(&mut seen, &mut known, &k(1), Some(st(2)));
        assert_eq!(known.get(&oid_uncommitted()), Some(&Some(st(2))));

        // Moved content: the new numbers, not the old ones.
        sync_virtual_stats(&mut seen, &mut known, &k(2), Some(st(5)));
        assert_eq!(known.get(&oid_uncommitted()), Some(&Some(st(5))));

        // Same content, after something cleared the map (a `.git` reload does).
        known.clear();
        sync_virtual_stats(&mut seen, &mut known, &k(2), Some(st(5)));
        assert_eq!(known.get(&oid_uncommitted()), Some(&Some(st(5))));

        // Built under settings the column does not count under: no numbers, and
        // moved content still evicts the old ones.
        sync_virtual_stats(&mut seen, &mut known, &k(3), None);
        assert_eq!(known.get(&oid_uncommitted()), None);
    }

    /// A worktree-only edit never touches `.git`, so the watcher's debounced
    /// reload — the only other thing that evicts the virtual rows' stats — never
    /// fires. The diff PANE stays correct regardless (a virtual key carries a
    /// content hash, so it re-keys and recomputes), and without this the column
    /// would sit beside it showing the pre-edit numbers: exactly the
    /// column-vs-pane disagreement the feature exists to make impossible.
    #[test]
    fn a_worktree_edit_drops_the_edited_virtual_rows_stats() {
        let k = |o: git2::Oid, content: u64| DiffCacheKey {
            oid: o,
            settings: ds(),
            theme: highlight::EmbeddedThemeName::CatppuccinMocha,
            enabled: true,
            content,
            drivers: 0,
            languages: 0,
        };
        let st = |files| {
            Some(CommitStats {
                files,
                lines: LineStats::Counted(1, 0),
            })
        };
        let mut seen: HashMap<git2::Oid, u64> = HashMap::new();
        let mut known: HashMap<git2::Oid, Option<CommitStats>> = HashMap::new();
        known.insert(oid_uncommitted(), st(1));
        known.insert(oid_staged(), st(2));
        known.insert(oid(9), st(3));

        // First sighting of each virtual diff: recorded, nothing evicted.
        sync_virtual_stats(&mut seen, &mut known, &k(oid_uncommitted(), 10), None);
        sync_virtual_stats(&mut seen, &mut known, &k(oid_staged(), 20), None);
        assert_eq!(known.len(), 3, "a first sighting is not a change");

        // The same content again — re-selecting the row, a debounced refresh,
        // an apply that changed nothing. Must not evict, or the column would
        // blank and recompute on every visit to a virtual row.
        sync_virtual_stats(&mut seen, &mut known, &k(oid_uncommitted(), 10), None);
        assert_eq!(
            known.len(),
            3,
            "recomputing identical content is not a change"
        );

        // A real commit's diff is immutable; it can never invalidate anything.
        sync_virtual_stats(&mut seen, &mut known, &k(oid(9), 99), None);
        assert!(
            known.contains_key(&oid(9)),
            "a real commit is never evicted"
        );

        // The edit: same diff, new content hash.
        sync_virtual_stats(&mut seen, &mut known, &k(oid_uncommitted(), 11), None);
        assert!(
            !known.contains_key(&oid_uncommitted()),
            "the edited row must be recomputed, not left showing pre-edit numbers"
        );
        assert!(
            known.contains_key(&oid_staged()),
            "the other virtual row did not change"
        );
        assert!(
            known.contains_key(&oid(9)),
            "and neither did any real commit"
        );

        // Widening the toolbar's context re-hashes the SAME working tree (more
        // context lines in the diff text), so this eviction is pure waste — and
        // it is still the right answer, because the case below is the same
        // install seen from here and absorbing it is permanent.
        let wider = DiffCacheKey {
            settings: DiffSettings { context: 9, ..ds() },
            ..k(oid_staged(), 21)
        };
        sync_virtual_stats(&mut seen, &mut known, &wider, None);
        assert!(
            !known.contains_key(&oid_staged()),
            "a moved hash always recomputes — settings changed or not"
        );

        // The interleaving that makes a settings guard unsafe: the user edits
        // the file, THEN clicks the toolbar's context `+`. That click is the
        // re-diff trigger, so one install carries both a new hash and new
        // settings, and it is indistinguishable from the pure re-layout above.
        // Absorbing it would leave the row permanently wrong: the post-edit
        // hash is recorded either way, so no later install could detect it.
        known.insert(oid_uncommitted(), st(1));
        let edited_and_widened = DiffCacheKey {
            settings: DiffSettings { context: 9, ..ds() },
            ..k(oid_uncommitted(), 12)
        };
        sync_virtual_stats(&mut seen, &mut known, &edited_and_widened, None);
        assert!(
            !known.contains_key(&oid_uncommitted()),
            "an edit arriving with a settings change must not be absorbed"
        );

        // Same for a re-theme, which doesn't even reshape the diff.
        known.insert(oid_staged(), st(2));
        let retimed = DiffCacheKey {
            theme: highlight::EmbeddedThemeName::CatppuccinLatte,
            settings: DiffSettings { context: 9, ..ds() },
            ..k(oid_staged(), 22)
        };
        sync_virtual_stats(&mut seen, &mut known, &retimed, None);
        assert!(
            !known.contains_key(&oid_staged()),
            "a re-theme must not mask a working-tree change"
        );

        // The only thing that holds an eviction back is an unmoved hash — so
        // the last install of each row, repeated, still changes nothing.
        known.insert(oid_uncommitted(), st(1));
        known.insert(oid_staged(), st(2));
        sync_virtual_stats(&mut seen, &mut known, &edited_and_widened, None);
        sync_virtual_stats(&mut seen, &mut known, &retimed, None);
        assert_eq!(
            known.len(),
            3,
            "a repeat of the same content is not a change"
        );
    }

    /// `handle_git_reload` retries failed stats rows through this, because a
    /// `.git` write (an NFS blip clearing, a `git worktree` shuffle finishing,
    /// a moved repo path coming back) is precisely when a previously
    /// unreadable object may have become readable again. A succeeded row must
    /// survive untouched — this is a retry, not a second `invalidate_commit_stats`.
    #[test]
    fn retry_failed_stats_drops_only_the_failures() {
        let mut known: HashMap<git2::Oid, Option<CommitStats>> = HashMap::new();
        known.insert(
            oid(1),
            Some(CommitStats {
                files: 1,
                lines: LineStats::Counted(2, 0),
            }),
        );
        known.insert(oid(2), None); // previously failed

        retry_failed_stats(&mut known);

        assert!(
            known.contains_key(&oid(1)),
            "a succeeded row must survive a reload"
        );
        assert!(
            !known.contains_key(&oid(2)),
            "a failed row must be retried after a reload"
        );
    }

    pub fn scope(all: bool, revs: &[&str]) -> cli::Scope {
        cli::Scope {
            all,
            revs: revs.iter().map(std::string::ToString::to_string).collect(),
            paths: Vec::new(),
            ..Default::default()
        }
    }

    pub fn summaries(commits: &[CommitInfo]) -> Vec<String> {
        commits
            .iter()
            .filter(|c| is_real_commit(c.oid))
            .map(|c| c.summary.clone())
            .collect()
    }

    /// The real commits of a full `load_commits` under `sc` (virtual rows dropped).
    pub fn real_commits(repo: &git2::Repository, max: usize, sc: &cli::Scope) -> Vec<CommitInfo> {
        load_commits(repo, max, sc)
            .into_iter()
            .filter(|c| is_real_commit(c.oid))
            .collect()
    }

    /// One headless egui pass, with the frame's texture deltas consumed.
    ///
    /// The `FullOutput` must NOT simply be dropped. epaint 0.36 asserts in
    /// `TexturesDelta::drop` that the deltas were handled, and a first pass always
    /// produces one — the font atlas. It is a `debug_assert!`, so it fires in the
    /// dev profile and is silent under `--release`: exactly the split CI relies on,
    /// where the gating suite runs dev and only the release-time ones run `--release`.
    /// A test dropping the output therefore fails the gate and passes the packagers'
    /// `%check`, which is the confusing half of the failure.
    ///
    /// Consumed through egui's own `FullOutput::drop_without_applying_deltas` — the
    /// helper the assertion's own message points at — rather than by reaching into
    /// `textures_delta` here, so a future `FullOutput` field with the same drop rule
    /// is covered without this function knowing about it.
    fn run_headless(f: impl FnMut(&mut egui::Ui)) {
        run_headless_input(egui::RawInput::default(), f);
    }

    /// `run_headless` for a test that needs a viewport of a stated size — one
    /// rendering a virtualized list, where the number of rows laid out is the thing
    /// under test and the default rect is not something to depend on.
    fn run_headless_input(input: egui::RawInput, f: impl FnMut(&mut egui::Ui)) {
        run_headless_shapes(input, f);
    }

    /// `run_headless_input` for a test whose subject is what got PAINTED: returns the
    /// frame's shapes, taken out of the output before its deltas are dropped.
    fn run_headless_shapes(
        input: egui::RawInput,
        f: impl FnMut(&mut egui::Ui),
    ) -> Vec<egui::epaint::ClippedShape> {
        let ctx = egui::Context::default();
        let mut out = ctx.run_ui(input, f);
        let shapes = std::mem::take(&mut out.shapes);
        out.drop_without_applying_deltas();
        shapes
    }

    /// A `RawInput` whose viewport is `w` × `h` points.
    fn headless_screen(w: f32, h: f32) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(w, h),
            )),
            ..Default::default()
        }
    }

    /// A real [`GitkApp`] driven headlessly through `eframe::App::ui` on a bare
    /// `egui::Context`. There is no GL and no window, but the `ui` body is the one the
    /// app runs. Shared by the frame bench and the tests that need the whole app, so
    /// the two cannot drift in how they build it.
    ///
    /// The startup history sender is dropped, so `new` walks synchronously and the
    /// list is installed before the first frame. That is the same fallback `main()`
    /// takes when its prefetch thread cannot start.
    pub struct HeadlessApp {
        pub app: GitkApp,
        ctx: egui::Context,
        frame: eframe::Frame,
        /// The input clock, advanced a 60 Hz frame at a time. egui animates against
        /// it — a centred scroll is one — and with no time at all an animation never
        /// finishes.
        time: f64,
    }

    impl HeadlessApp {
        pub fn new(repo_path: &str, scope: cli::Scope) -> Self {
            let ctx = egui::Context::default();
            let cc = eframe::CreationContext::_new_kittest(ctx.clone());
            let service = HighlightService::spawn();
            let prewarm_rx =
                crate::diff_highlight::spawn_prewarm(repo_path.to_string(), service.clone());
            // Each in its own statement, so the sender is gone before `new` asks: as a
            // temporary inside the call it would live until `new` returns, and the
            // history would read as "still walking" for a walk that never comes.
            let history_rx = mpsc::channel().1;
            let font_rx = mpsc::channel().1;
            let app = GitkApp::new(
                &cc,
                repo_path.to_string(),
                scope,
                history_rx,
                None,
                font_rx,
                StartupHighlight {
                    prewarm_rx,
                    service,
                },
            )
            .expect("the app opens the repository");
            Self {
                app,
                ctx,
                frame: eframe::Frame::_new_kittest(),
                time: 0.0,
            }
        }

        /// One frame on a 900 × 1150 viewport, 1/60 s after the last, its texture
        /// deltas consumed (see `run_headless`).
        pub fn frame(&mut self) {
            self.time += 1.0 / 60.0;
            let input = egui::RawInput {
                time: Some(self.time),
                ..headless_screen(900.0, 1150.0)
            };
            let out = self.ctx.run_ui(input, |ui| {
                eframe::App::ui(&mut self.app, ui, &mut self.frame);
            });
            out.drop_without_applying_deltas();
        }
    }

    thread_local! {
        /// Set by `with_seek_cap` while a test wants a hash search to stop early.
        /// Read by `seek_cap` on the UI thread, which in a headless test is the
        /// test's own.
        static FORCE_SEEK_CAP: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    }

    /// The forced hash-search cap, if a test is asking for one.
    pub fn forced_seek_cap() -> Option<usize> {
        FORCE_SEEK_CAP.with(std::cell::Cell::get)
    }

    thread_local! {
        /// Set by `with_pass_thread_refused` while a test wants a highlight pass to find
        /// no thread of its own. Read by `pass_thread_refused` on the UI thread, which in
        /// a headless test is the test's own.
        static FORCE_PASS_THREAD_REFUSED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// Whether a test is refusing a highlight pass its own thread.
    pub fn forced_pass_thread_refusal() -> bool {
        FORCE_PASS_THREAD_REFUSED.with(std::cell::Cell::get)
    }

    /// Run `f` with every highlight pass it starts failing to spawn a thread of its own,
    /// as thread exhaustion would. Restores the previous setting on the way out, panic
    /// included, as `with_build_limits` does.
    fn with_pass_thread_refused<T>(f: impl FnOnce() -> T) -> T {
        struct Restore(bool);
        impl Drop for Restore {
            fn drop(&mut self) {
                FORCE_PASS_THREAD_REFUSED.with(|c| c.set(self.0));
            }
        }
        let _restore = Restore(FORCE_PASS_THREAD_REFUSED.with(std::cell::Cell::get));
        FORCE_PASS_THREAD_REFUSED.with(|c| c.set(true));
        f()
    }

    /// Run `f` with every hash search it starts stopping at `cap` oids. Restores the
    /// previous setting on the way out, panic included, as `with_build_limits` does.
    fn with_seek_cap<T>(cap: usize, f: impl FnOnce() -> T) -> T {
        struct Restore(Option<usize>);
        impl Drop for Restore {
            fn drop(&mut self) {
                FORCE_SEEK_CAP.with(|c| c.set(self.0));
            }
        }
        let _restore = Restore(FORCE_SEEK_CAP.with(std::cell::Cell::get));
        FORCE_SEEK_CAP.with(|c| c.set(Some(cap)));
        f()
    }

    #[test]
    fn default_fonts_fit_the_row_height_floors() {
        // The commit list floors its row height at 20px and the file list at
        // FILE_ROW_H (18px), growing only when the configured font outgrows the
        // floor. Pin that the DEFAULT font sizes (summary/meta 13/12, file list
        // 12) stay under their floors — i.e. the default look is unchanged by
        // the font-derived heights — and that a large size actually grows.
        // Headless egui context; the runtime fonts start from the same
        // FontDefinitions::default() (build_fonts only adds user fonts on top).
        run_headless(|ui| {
            let h = |size: f32| ui.fonts_mut(|f| f.row_height(&egui::FontId::monospace(size)));
            assert!(
                h(13.0).max(h(12.0)) + 4.0 <= 20.0,
                "default commit-row fonts must fit the 20px floor (got {})",
                h(13.0).max(h(12.0)) + 4.0
            );
            assert!(
                h(12.0) + 4.0 <= FILE_ROW_H,
                "default file-list font must fit the {FILE_ROW_H}px floor (got {})",
                h(12.0) + 4.0
            );
            assert!(
                h(24.0) + 4.0 > 20.0,
                "a large configured font must grow the row (got {})",
                h(24.0) + 4.0
            );
        });
    }

    #[test]
    fn show_stats_false_hides_the_diffstat_block() {
        let (_d, repo) = temp_repo();
        commit_file(&repo, "a.txt", "1\n", "base");
        let c2 = commit_file(&repo, "a.txt", "1\n2\n", "grow-a");

        let on = get_diff_data(
            &repo,
            &RowScope::new(DiffSource::Commit(c2)),
            DiffSettings {
                show_stats: true,
                ..ds()
            },
            BuildEnv::NONE,
        );
        assert!(
            on.lines.iter().any(|l| l.kind == LineKind::Stat),
            "show_stats=true must include the diffstat block"
        );

        let off = get_diff_data(
            &repo,
            &RowScope::new(DiffSource::Commit(c2)),
            ds(),
            BuildEnv::NONE,
        );
        assert!(
            !off.lines.iter().any(|l| l.kind == LineKind::Stat),
            "show_stats=false must omit the diffstat block"
        );

        // The patch itself is unaffected: same files, same add/del line counts.
        let count = |d: &DiffData, k: LineKind| d.lines.iter().filter(|l| l.kind == k).count();
        assert_eq!(off.files.len(), on.files.len());
        assert_eq!(count(&off, LineKind::Add), count(&on, LineKind::Add));
        assert_eq!(count(&off, LineKind::Del), count(&on, LineKind::Del));
    }

    #[test]
    fn detect_renames_coalesces_add_delete() {
        let (_d, repo) = temp_repo();
        commit_file(&repo, "old.txt", "same content\n", "base");
        rename_file(&repo, "old.txt", "new.txt");
        let oid = commit_rename(&repo, "old.txt", "new.txt", "rename");

        let on = DiffSettings {
            detect_renames: true,
            ..ds()
        };
        let files: Vec<String> = get_diff_data(
            &repo,
            &RowScope::new(DiffSource::Commit(oid)),
            on,
            BuildEnv::NONE,
        )
        .files
        .iter()
        .map(|f| f.path.clone())
        .collect();
        assert_eq!(
            files,
            vec!["new.txt".to_string()],
            "rename detected ⇒ one entry"
        );

        let mut files: Vec<String> = get_diff_data(
            &repo,
            &RowScope::new(DiffSource::Commit(oid)),
            ds(),
            BuildEnv::NONE,
        )
        .files
        .iter()
        .map(|f| f.path.clone())
        .collect();
        files.sort();
        assert_eq!(
            files,
            vec!["new.txt".to_string(), "old.txt".to_string()],
            "no detection ⇒ add + delete",
        );
    }

    #[test]
    fn renamed_file_has_old_path_and_header() {
        let (_d, repo) = temp_repo();
        commit_file(&repo, "old.txt", "same content\n", "base");
        rename_file(&repo, "old.txt", "new.txt");
        let oid = commit_rename(&repo, "old.txt", "new.txt", "rename");

        let s = DiffSettings {
            detect_renames: true,
            ..ds()
        };
        let data = get_diff_data(
            &repo,
            &RowScope::new(DiffSource::Commit(oid)),
            s,
            BuildEnv::NONE,
        );
        assert_eq!(data.files.len(), 1);
        assert_eq!(data.files[0].path, "new.txt");
        assert_eq!(data.files[0].old_path.as_deref(), Some("old.txt"));

        let body = data
            .lines
            .iter()
            .map(|l| l.text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            body.contains("rename from old.txt"),
            "header shows rename from: {body}"
        );
        assert!(
            body.contains("rename to new.txt"),
            "header shows rename to: {body}"
        );
    }

    #[test]
    fn copied_file_has_old_path() {
        let (_d, repo) = temp_repo();
        commit_file(&repo, "a.txt", "l1\nl2\nl3\nl4\nl5\n", "base");
        // One commit that MODIFIES a.txt (plain -C only considers modified files as
        // copy sources) and ADDS b.txt as a duplicate of a.txt's new content.
        let root = repo.workdir().unwrap();
        std::fs::write(root.join("a.txt"), "l1\nl2\nl3\nl4\nl5\nl6\n").unwrap();
        std::fs::write(root.join("b.txt"), "l1\nl2\nl3\nl4\nl5\nl6\n").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(std::path::Path::new("a.txt")).unwrap();
        index.add_path(std::path::Path::new("b.txt")).unwrap();
        let oid = commit_index(&repo, &mut index, "copy a->b");

        let s = DiffSettings {
            detect_renames: true,
            detect_copies: true,
            ..ds()
        };
        let data = get_diff_data(
            &repo,
            &RowScope::new(DiffSource::Commit(oid)),
            s,
            BuildEnv::NONE,
        );
        let b = data
            .files
            .iter()
            .find(|f| f.path == "b.txt")
            .expect("b.txt present");
        assert_eq!(
            b.old_path.as_deref(),
            Some("a.txt"),
            "b.txt detected as copy of a.txt"
        );
    }

    #[test]
    fn git_watch_targets_plain_worktree_and_relative_commondir() {
        let gd = std::path::Path::new("/repo/.git");

        // Plain repo: everything lives under .git itself.
        let t = git_watch_targets(gd, None);
        assert_eq!(t.refs_dir, gd);
        assert_eq!(t.refs_root, gd.join("refs"));
        assert!(t.interesting.contains(&gd.join("HEAD")));
        assert!(t.interesting.contains(&gd.join("index")));

        // Worktree with an absolute commondir (trailing newline, as git writes).
        let t = git_watch_targets(gd, Some("/main/.git\n"));
        let main = std::path::Path::new("/main/.git");
        assert_eq!(t.refs_dir, main);
        assert_eq!(t.refs_root, main.join("refs"));
        // The WORKTREE's own HEAD/index stay watched; the shared HEAD and
        // packed-refs come from the main repo.
        assert!(t.interesting.contains(&gd.join("HEAD")));
        assert!(t.interesting.contains(&gd.join("index")));
        assert!(t.interesting.contains(&main.join("HEAD")));
        assert!(t.interesting.contains(&main.join("packed-refs")));

        // Relative commondir (what git actually writes for worktrees:
        // "../.." from .git/worktrees/<name>) resolves against git_dir.
        let wt = std::path::Path::new("/main/.git/worktrees/w");
        let t = git_watch_targets(wt, Some("../..\n"));
        assert_eq!(t.refs_dir, wt.join("../.."));
        assert_eq!(t.refs_root, wt.join("../..").join("refs"));
        assert!(
            t.interesting
                .contains(&wt.join("../..").join("packed-refs"))
        );
    }

    #[test]
    fn sidebar_cache_ensure_scopes_invalidation() {
        run_headless(|ui| {
            let galley = || {
                ui.painter().layout_no_wrap(
                    "x".to_string(),
                    egui::FontId::monospace(12.0),
                    egui::Color32::PLACEHOLDER,
                )
            };
            let mut c = SidebarCache::default();
            c.ensure(2, 100.0, 1.0);
            assert_eq!((c.stats.len(), c.elided.len()), (2, 2));
            c.stats[0] = Some((galley(), galley()));
            c.elided[0] = Some(galley());
            // Same shape ⇒ everything kept.
            c.ensure(2, 100.0, 1.0);
            assert!(c.stats[0].is_some() && c.elided[0].is_some());
            // Width change ⇒ elided labels dropped, stat galleys kept.
            c.ensure(2, 90.0, 1.0);
            assert!(c.stats[0].is_some());
            assert!(c.elided.iter().all(Option::is_none));
            // Scale change (a zoom step, or a move to a monitor of another DPI)
            // ⇒ both dropped, the width being untouched: every galley here was
            // laid out against the atlas for the old `pixels_per_point`, and the
            // stat galleys are the ones no other key would have caught.
            c.elided[0] = Some(galley());
            c.ensure(2, 90.0, 1.5);
            assert!(c.stats.iter().all(Option::is_none));
            assert!(c.elided.iter().all(Option::is_none));
            // File-count change (fresh diff) ⇒ both dropped.
            c.stats[0] = Some((galley(), galley()));
            c.elided[0] = Some(galley());
            c.ensure(3, 90.0, 1.5);
            assert!(c.stats.iter().all(Option::is_none));
            assert!(c.elided.iter().all(Option::is_none));
        });
    }

    #[test]
    fn body_sections_tile_a_multibyte_body() {
        // Multibyte body with a syntax-span boundary and an emphasis boundary that
        // don't coincide: the segments must tile the whole body exactly, on char
        // boundaries (slicing would panic otherwise) — guarding against dropped
        // text under word-diff on non-ASCII lines.
        let body = "café = naïve";
        let mid = "café".len(); // a char boundary partway through
        let nv = body.find("naïve").unwrap();
        let spans: Vec<highlight::Span> = vec![
            (egui::Color32::RED, 0..mid),
            (egui::Color32::BLUE, mid..body.len()),
        ];
        let emphasis: Vec<std::ops::Range<usize>> = std::iter::once(nv..body.len()).collect();
        let segs = body_sections(body, &spans, egui::Color32::WHITE, &emphasis);
        // Segments reconstruct the body byte-for-byte (no gaps, no overlaps).
        let rebuilt: String = segs.iter().map(|(r, _, _)| &body[r.clone()]).collect();
        assert_eq!(rebuilt, body);
        // The emphasised segments cover exactly the changed word.
        let emph: String = segs
            .iter()
            .filter(|(_, _, e)| *e)
            .map(|(r, _, _)| &body[r.clone()])
            .collect();
        assert_eq!(emph, "naïve");
    }

    /// A mainline with a merged side branch:
    ///
    /// ```text
    ///   merge      <- adds g.txt to the mainline
    ///   |\
    ///   | side_c   <- adds g.txt on the side branch
    ///   main_c |
    ///   |/
    ///   root
    /// ```
    ///
    /// The branch name is read back rather than hardcoded. `temp_repo` now states
    /// it in the init options, so it is knowable — but naming it here would tie
    /// this fixture to that choice, and `set_head` on a branch the repo does not
    /// have leaves HEAD attached-unborn for the following `checkout_head` to
    /// panic on, which is a confusing way to learn the two disagree.
    pub fn merged_history(repo: &git2::Repository) -> (git2::Oid, git2::Oid, git2::Oid, git2::Oid) {
        use crate::test_repo::{commit_file, commit_merge, stage, write_file};
        let root = commit_file(repo, "f.txt", "0", "root");
        let mainline = repo.head().unwrap().name().unwrap().to_string();
        repo.branch("side", &repo.find_commit(root).unwrap(), false)
            .unwrap();
        let main_c = commit_file(repo, "f.txt", "main", "on-main");

        repo.set_head("refs/heads/side").unwrap();
        repo.checkout_head(Some(git2::build::CheckoutBuilder::new().force()))
            .unwrap();
        let side_c = commit_file(repo, "g.txt", "side", "on-side");

        repo.set_head(&mainline).unwrap();
        repo.checkout_head(Some(git2::build::CheckoutBuilder::new().force()))
            .unwrap();
        // The force-checkout dropped g.txt; put the side's contribution back so the
        // merge commit really carries it. Without this the merge tree equals
        // main_c's and the path-filter test below has nothing to find.
        write_file(repo, "g.txt", "side");
        stage(repo, "g.txt");
        let merge = commit_merge(repo, main_c, side_c, "merge");
        (root, main_c, side_c, merge)
    }

    pub fn first_parent_scope() -> cli::Scope {
        cli::Scope {
            first_parent: true,
            ..Default::default()
        }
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

    /// Synthetic width: one unit per char (including the "…", which is one char).
    fn char_count(s: &str) -> f32 {
        s.chars().count() as f32
    }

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
        // Each row carries its own classification, which `resync_file_layout` reads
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

    /// The pane and the sidebar read in the SAME order, because it is the same
    /// decision made once: `resync_file_layout` derives the permutation from
    /// `build_file_rows`' own rows and hands it to `diff::order_files`. Pinned as a
    /// pairing — the two halves live in different modules, and nothing else makes the
    /// grouped layout's root-files-last order reach the patch bodies.
    #[test]
    fn the_pane_is_laid_out_in_the_order_the_sidebar_lists_its_files() {
        // Delta order — what the diff was built in.
        let blocks = [
            ("src/main/java/com/acme/Foo.java", 2),
            ("src/main/java/com/acme/Bar.java", 2),
            ("README.md", 2),
            ("docs/guide.md", 2),
        ];
        let (mut spans, mut lines, mut entries) = diff::tests::paned(1, &blocks);

        let order = |entries: &[diff::FileEntry]| {
            let paths: Vec<(&str, Option<&str>)> =
                entries.iter().map(|f| (f.path.as_str(), None)).collect();
            build_file_rows(&paths, FileListLayout::Grouped)
                .iter()
                .filter_map(|r| match *r {
                    FileListRow::File { idx, .. } => Some(idx),
                    FileListRow::Header { .. } => None,
                })
                .collect::<Vec<usize>>()
        };
        let sidebar = order(&entries);
        assert!(diff::order_files(
            &mut lines,
            &mut spans,
            &mut entries,
            &sidebar
        ));

        // Grouped order: docs/ then src/…/acme/ (Bar before Foo), root file last.
        let paths: Vec<&str> = entries.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "docs/guide.md",
                "src/main/java/com/acme/Bar.java",
                "src/main/java/com/acme/Foo.java",
                "README.md",
            ]
        );
        // Each entry's recorded start really is where its own rows now sit.
        for f in entries.iter() {
            let start = f.diff_line_idx.expect("every fixture file has a body");
            assert!(
                lines.text(start).starts_with(&f.path),
                "{} claims line {start}, which reads {}",
                f.path,
                lines.text(start)
            );
        }
        // Re-deriving over the laid-out entries is the identity — what makes the
        // install-time call free on a cache hit and in the two flat layouts.
        let again = order(&entries);
        assert!(!diff::order_files(
            &mut lines,
            &mut spans,
            &mut entries,
            &again
        ));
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

    #[test]
    fn left_elide_keeps_short_path() {
        assert_eq!(left_elide("a/b/c", 10.0, char_count), "a/b/c");
    }

    #[test]
    fn left_elide_truncates_from_front() {
        // "aaaa/bbbb/cccc" is 14 chars; budget 6 fits "…" + the last 5 chars.
        let out = left_elide("aaaa/bbbb/cccc", 6.0, char_count);
        assert_eq!(out, "…/cccc");
        assert!(out.starts_with('…'));
        assert!(char_count(&out) <= 6.0);
    }

    #[test]
    fn left_elide_degenerate_returns_ellipsis() {
        assert_eq!(left_elide("abc", 0.5, char_count), "…");
    }

    #[test]
    fn left_elide_multibyte_no_panic() {
        // Multibyte chars must be trimmed on char boundaries, never mid-byte.
        let out = left_elide("αβ/γδ/εζ.rs", 5.0, char_count);
        assert!(out.starts_with('…'));
        assert!(char_count(&out) <= 5.0);
    }

    #[test]
    fn right_elide_keeps_short_name() {
        assert_eq!(right_elide("file.rs", 10.0, char_count), "file.rs");
    }

    #[test]
    fn right_elide_truncates_from_back() {
        // "VeryLongName.tsx" is 16 chars; budget 6 keeps the first 5 + "…",
        // preserving the distinguishing START of the name.
        let out = right_elide("VeryLongName.tsx", 6.0, char_count);
        assert_eq!(out, "VeryL…");
        assert!(out.ends_with('…'));
        assert!(char_count(&out) <= 6.0);
    }

    #[test]
    fn right_elide_degenerate_returns_ellipsis() {
        assert_eq!(right_elide("abc", 0.5, char_count), "…");
    }

    #[test]
    fn right_elide_multibyte_no_panic() {
        // Multibyte chars must be trimmed on char boundaries, never mid-byte.
        let out = right_elide("αβγδε.rs", 4.0, char_count);
        assert!(out.ends_with('…'));
        assert!(char_count(&out) <= 4.0);
    }

    fn progress_at(phase: DiffPhase, done: usize, total: usize, file: &str) -> DiffProgressReport {
        DiffProgressReport {
            phase,
            files_done: done,
            files_total: total,
            file: file.to_string(),
        }
    }

    /// Each phase says what it is doing in its own words, and the counter appears only
    /// where there is something to count — "0/0 files" would be the placeholder
    /// claiming a denominator it does not have.
    #[test]
    fn the_loading_line_names_the_phase_it_is_in() {
        let quick = std::time::Duration::from_millis(200);
        let r = progress_at(DiffPhase::Preparing, 0, 0, "");
        assert_eq!(
            loading_diff_text(quick, Some(&r), false),
            "Loading diff… comparing trees"
        );
        let r = progress_at(DiffPhase::Patching, 0, 0, "");
        assert_eq!(
            loading_diff_text(quick, Some(&r), false),
            "Loading diff… generating the patch"
        );
        let r = progress_at(DiffPhase::Patching, 7, 20, "src/a.rs");
        assert_eq!(
            loading_diff_text(quick, Some(&r), false),
            "Loading diff… 7/20 files · src/a.rs"
        );
        // Before the worker has reported anything, and for a load with no handle at
        // all, the line is exactly what it always was.
        assert_eq!(loading_diff_text(quick, None, false), "Loading diff…");
    }

    /// The clock is the half that keeps moving when the counter cannot — a huge blob
    /// sits on one file for seconds — but it only starts once the wait is real, so a
    /// glancing placeholder doesn't flash a number.
    #[test]
    fn the_loading_line_starts_counting_seconds_once_the_wait_is_real() {
        let r = progress_at(DiffPhase::Patching, 1, 1, "big.bin");
        let just_under = LOADING_ELAPSED_FLOOR.saturating_sub(std::time::Duration::from_millis(1));
        assert!(!loading_diff_text(just_under, Some(&r), false).contains('('));
        assert_eq!(
            loading_diff_text(std::time::Duration::from_millis(11_500), Some(&r), false),
            "Loading diff… 1/1 files · big.bin (11.5s)"
        );
    }

    /// A path longer than the budget keeps its END — which is the part that identifies
    /// it — and is cut on char boundaries, a path being arbitrary bytes rendered
    /// lossily.
    #[test]
    fn the_loading_line_elides_a_long_path_from_the_left() {
        let long = format!("{}/αβγδε.rs", "deep/".repeat(20));
        let out = loading_diff_text(
            std::time::Duration::ZERO,
            Some(&progress_at(DiffPhase::Patching, 1, 2, &long)),
            false,
        );
        let shown = out.rsplit(" · ").next().expect("the path is last");
        assert_eq!(shown.chars().count(), LOADING_PATH_CHARS, "{out}");
        assert!(shown.starts_with('…'), "{out}");
        assert!(shown.ends_with("αβγδε.rs"), "{out}");
    }

    /// An adopted warm reports no progress — its handle is fresh and nothing writes
    /// into it — so the line says where the build is happening instead of claiming a
    /// phase. The clock still runs: it is what says the wait is moving.
    #[test]
    fn the_loading_line_says_an_adopted_warm_is_building_in_the_background() {
        let quick = std::time::Duration::from_millis(200);
        let untouched = DiffProgressReport::default();
        assert_eq!(
            loading_diff_text(quick, Some(&untouched), true),
            "Loading diff… — already being built in the background"
        );
        assert_eq!(
            loading_diff_text(std::time::Duration::from_millis(11_500), None, true),
            "Loading diff… — already being built in the background (11.5s)"
        );
    }

    /// The fallback fires only when both halves hold: the warm's claim was already gone
    /// before this frame drained (so anything it sent has been drained), and the reader
    /// is still waiting on that key (so nothing it sent was installed).
    #[test]
    fn an_adopted_warm_is_undelivered_only_when_its_claim_went_and_the_reader_still_waits() {
        assert!(adopted_warm_undelivered(true, true));
        assert!(
            !adopted_warm_undelivered(true, false),
            "delivered, or the reader left"
        );
        assert!(!adopted_warm_undelivered(false, true), "still building");
        assert!(!adopted_warm_undelivered(false, false));
    }

    fn adopted_load(oid: git2::Oid, adopted: bool) -> DiffLoadState {
        DiffLoadState {
            started: std::time::Instant::now(),
            progress: Arc::new(DiffProgress::default()),
            is_rebuild: false,
            oid,
            adopted,
        }
    }

    /// "Still waiting" is a property of the LOAD STATE, not of the key: a span-settings
    /// reload moves the current key under an adopted wait without dispatching anything,
    /// so a key comparison would say the reader stopped waiting while the placeholder is
    /// still up — and the fallback would never fire.
    #[test]
    fn waiting_on_an_adopted_warm_is_read_off_the_load_state() {
        let (a, b) = (oid(1), oid(2));
        assert!(waits_on_adopted(Some(&adopted_load(a, true)), Some(a), a));
        assert!(
            !waits_on_adopted(Some(&adopted_load(a, false)), Some(a), a),
            "a foreground load is not an adopted wait"
        );
        assert!(
            !waits_on_adopted(Some(&adopted_load(b, true)), Some(a), a),
            "the load is for another row"
        );
        assert!(
            !waits_on_adopted(Some(&adopted_load(a, true)), Some(b), a),
            "the reader selected another row"
        );
        assert!(!waits_on_adopted(None, Some(a), a), "nothing is loading");
    }

    /// An adopted warm delivered under a key that only a span-settings reload moved is
    /// still the diff the reader is waiting for — the span fields decide colour, not
    /// content — so it is re-keyed and installed. Anything else that moved (settings,
    /// drivers, content) means its rows are not that diff.
    /// A load the reader is waiting on stays awaited across a span-settings reload
    /// (theme, syntax, grammar map): the rows are still this view's diff, only their
    /// colours are stale. Exact key equality left a bounced-back foreground load
    /// neither installed nor cached, and nothing re-dispatched — "Loading…" for good.
    #[test]
    fn a_load_stays_awaited_across_a_span_only_reload_but_not_a_settings_change() {
        use highlight::EmbeddedThemeName as T;
        let current = DiffCacheKey {
            oid: oid(1),
            settings: ds(),
            theme: T::CatppuccinLatte,
            enabled: true,
            content: 0,
            drivers: 0,
            languages: 0,
        };
        let built = |f: fn(&mut DiffCacheKey)| {
            let mut k = current.clone();
            f(&mut k);
            k
        };
        let sel = Some(oid(1));
        assert!(awaits(true, sel, &current, &current));
        assert!(awaits(
            true,
            sel,
            &built(|k| k.theme = T::CatppuccinMocha),
            &current
        ));
        assert!(awaits(true, sel, &built(|k| k.languages = 3), &current));
        assert!(!awaits(
            true,
            sel,
            &built(|k| k.settings.context += 1),
            &current
        ));
        assert!(!awaits(false, sel, &current, &current), "no load armed");
        assert!(
            !awaits(true, Some(oid(2)), &current, &current),
            "reader moved on"
        );
    }

    /// `arrival`'s table, row by row: each assertion is a baseline with the one
    /// deciding fact flipped, so a row that stops deciding — or one that starts deciding
    /// for another — fails on its own line. Then the precedence cases, where two rows
    /// would match and the first must win, and the old `warm_disposition` truth table
    /// over every combination of its four facts. A drop is asserted with its reason,
    /// which is what the drains log from.
    #[test]
    fn arrival_decides_every_finished_diff() {
        use Arrival::{Cache, ClearPane, Drop, Install, Redispatch};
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

    /// An install that swapped the diff on screen holds the prefetch band shut until
    /// `ensure_diff_highlighted` has looked at it; one that kept the identical on-screen
    /// copy leaves nothing for that call to look at, so it must not shut the band, which
    /// nothing would then reopen.
    #[test]
    fn an_install_unsettles_colouring_only_when_the_new_diff_awaits_its_colour_pass() {
        assert!(
            !band_warmable(true, true, settled_after_install(true, true)),
            "a swapped-in diff: the band waits for its colour pass"
        );
        assert!(
            band_warmable(true, true, settled_after_install(true, false)),
            "the on-screen copy kept: the band stays open"
        );
        assert!(
            !settled_after_install(false, false),
            "a pass already running keeps the band shut"
        );
    }

    /// A stats result dropped as stale (its job outlived an invalidation) must make the
    /// next dispatch re-submit: while that job ran, the coordinator refused the row's
    /// fresh job as busy, and an unchanged target list would never offer it again.
    #[test]
    fn a_stale_stats_result_forces_the_next_dispatch_to_resubmit() {
        let epoch = Epoch::default();
        let stale = epoch.current();
        epoch.bump();
        let mut known = HashMap::new();
        let mut submitted = vec![oid(1)];
        drain_stats_results(
            &mut known,
            &mut submitted,
            &epoch,
            StatsWant::FilesOnly,
            [StatsResult {
                epoch: stale,
                oid: oid(1),
                stats: None,
            }],
        );
        assert!(known.is_empty(), "a stale result installs nothing");
        assert!(submitted.is_empty(), "and the next dispatch submits again");
        let mut submitted = vec![oid(1)];
        drain_stats_results(
            &mut known,
            &mut submitted,
            &epoch,
            StatsWant::FilesOnly,
            [StatsResult {
                epoch: epoch.current(),
                oid: oid(1),
                stats: None,
            }],
        );
        assert_eq!(
            submitted,
            vec![oid(1)],
            "a current result leaves the gate alone"
        );
    }

    /// A result that answers less than the column now asks for leaves its row owed —
    /// and must make the next dispatch re-submit. The case: `line_count` switched on
    /// while a `FilesOnly` job ran for the only owed row. The `FilesAndLines` job submitted
    /// meanwhile was refused (the oid was busy), the `FilesOnly` answer then landed in the
    /// current epoch, and with targets == submitted nothing ever offered the row again.
    #[test]
    fn a_result_that_leaves_its_row_owed_forces_a_resubmit() {
        let epoch = Epoch::default();
        let files_only = CommitStats {
            files: 2,
            lines: LineStats::NotAsked,
        };
        let counted = CommitStats {
            files: 2,
            lines: LineStats::Counted(3, 1),
        };
        let mut known = HashMap::new();
        let mut submitted = vec![oid(1)];
        drain_stats_results(
            &mut known,
            &mut submitted,
            &epoch,
            StatsWant::FilesAndLines,
            [StatsResult {
                epoch: epoch.current(),
                oid: oid(1),
                stats: Some(files_only),
            }],
        );
        assert!(known.contains_key(&oid(1)), "the file count still installs");
        assert!(
            submitted.is_empty(),
            "but the row is still owed, so offer it again"
        );
        let mut submitted = vec![oid(2)];
        drain_stats_results(
            &mut known,
            &mut submitted,
            &epoch,
            StatsWant::FilesAndLines,
            [StatsResult {
                epoch: epoch.current(),
                oid: oid(2),
                stats: Some(counted),
            }],
        );
        assert_eq!(
            submitted,
            vec![oid(2)],
            "an answer that satisfies leaves the gate alone"
        );
        // A failure over a standing FilesOnly entry leaves the row owed, but must NOT
        // re-open the gate: the retry would fail the same way, every frame.
        let mut submitted = vec![oid(1)];
        drain_stats_results(
            &mut known,
            &mut submitted,
            &epoch,
            StatsWant::FilesAndLines,
            [StatsResult {
                epoch: epoch.current(),
                oid: oid(1),
                stats: None,
            }],
        );
        assert_eq!(submitted, vec![oid(1)], "a failure does not loop");
    }

    /// A diff's span fields follow a reload; what it was BUILT under does not. The
    /// regression: a toolbar toggle had already moved `diff_settings` while its rebuild
    /// was in flight, a theme reload re-keyed the displayed (old-settings) diff with the
    /// NEW settings, and the rebuild then looked "already shown" and was dropped — the
    /// old content stayed on screen under the new settings' key.
    #[test]
    fn respan_moves_only_the_span_fields_of_a_built_diffs_key() {
        use highlight::EmbeddedThemeName as T;
        let built = DiffCacheKey {
            oid: oid(1),
            settings: ds(),
            theme: T::CatppuccinMocha,
            enabled: true,
            content: 5,
            drivers: 6,
            languages: 0,
        };
        let mut now = ds();
        now.context += 1; // the toolbar moved the settings; the rebuild is in flight
        let fresh = DiffCacheKey {
            oid: oid(1),
            settings: now,
            theme: T::CatppuccinLatte,
            enabled: false,
            content: 0,
            drivers: 9,
            languages: 7,
        };
        let respanned = respan(&built, &fresh);
        assert!(respanned.settings == built.settings, "built under, so kept");
        assert_eq!(respanned.drivers, built.drivers, "built under, so kept");
        assert_eq!(respanned.content, built.content, "its content, so kept");
        assert_eq!(respanned.oid, built.oid);
        assert_eq!(respanned.theme, T::CatppuccinLatte, "span field follows");
        assert!(!respanned.enabled, "span field follows");
        assert_eq!(respanned.languages, 7, "span field follows");
    }

    #[test]
    fn only_a_key_moved_by_span_settings_alone_is_rekeyed_for_an_adopted_wait() {
        use highlight::EmbeddedThemeName as T;
        let current = DiffCacheKey {
            oid: oid(1),
            settings: ds(),
            theme: T::CatppuccinMocha,
            enabled: true,
            content: 0,
            drivers: 0,
            languages: 0,
        };
        let moved = |f: fn(&mut DiffCacheKey)| {
            let mut k = current.clone();
            f(&mut k);
            k
        };
        assert!(spans_alone_moved(&current, &current));
        assert!(spans_alone_moved(
            &moved(|k| k.theme = T::CatppuccinLatte),
            &current
        ));
        assert!(spans_alone_moved(&moved(|k| k.enabled = false), &current));
        assert!(spans_alone_moved(&moved(|k| k.languages = 7), &current));
        assert!(!spans_alone_moved(
            &moved(|k| k.settings.context += 1),
            &current
        ));
        assert!(!spans_alone_moved(&moved(|k| k.drivers = 7), &current));
        assert!(!spans_alone_moved(&moved(|k| k.content = 7), &current));
        assert!(!spans_alone_moved(&moved(|k| k.oid = oid(2)), &current));

        // Which re-keys blank the arriving spans: the foreground drain's rule, shared.
        assert!(spans_outlived(
            &moved(|k| k.theme = T::CatppuccinLatte),
            &current
        ));
        assert!(spans_outlived(&moved(|k| k.enabled = false), &current));
        // A grammar-map change alone: spans tokenized with the old grammar are wrong.
        assert!(spans_outlived(&moved(|k| k.languages = 7), &current));
        assert!(!spans_outlived(&current, &current));
    }

    /// A scripted warm on the far side of `prefetch_rx`, for `drain_warms`. Each poll
    /// first takes what is already in the channel, THEN lets the warm act — the
    /// instant after the drain looked, which is the window the frame order exists for.
    #[derive(Default)]
    struct ScriptedWarm {
        adopted: bool,
        claimed: bool,
        waiting: bool,
        channel: VecDeque<u32>,
        /// At this poll (1-based, counted across frames) the warm sends its result.
        sends_at: Option<usize>,
        /// At this poll the warm releases its claim.
        releases_at: Option<usize>,
        polls: usize,
        installed: Vec<u32>,
    }

    /// The adopted warm's own result; anything else in the channel is a neighbour.
    const ADOPTED: u32 = 7;

    impl WarmDrain for ScriptedWarm {
        type Warm = u32;
        fn adopted_claim_gone(&self) -> bool {
            self.adopted && !self.claimed
        }
        fn next_warm(&mut self) -> Option<u32> {
            let got = self.channel.pop_front();
            self.polls += 1;
            if self.sends_at == Some(self.polls) {
                self.channel.push_back(ADOPTED);
            }
            if self.releases_at == Some(self.polls) {
                self.claimed = false;
            }
            got
        }
        fn take_warm(&mut self, warm: u32) {
            if warm == ADOPTED && self.waiting {
                self.installed.push(warm);
                self.waiting = false;
            }
        }
        fn waiting_on_adopted(&self) -> bool {
            self.adopted && self.waiting
        }
    }

    fn adopted_and_building() -> ScriptedWarm {
        ScriptedWarm {
            adopted: true,
            claimed: true,
            waiting: true,
            ..ScriptedWarm::default()
        }
    }

    /// The warm sends and releases its claim in the instant after this frame's drain
    /// looked at the channel. The claim was read BEFORE the drain, so this frame does
    /// not fall back; the next one drains the result and installs it. Reading the claim
    /// after the drain instead would have seen it gone with the result still in flight,
    /// and built the diff a second time.
    #[test]
    fn a_warm_that_sends_and_releases_mid_drain_is_installed_not_rebuilt() {
        let mut w = ScriptedWarm {
            sends_at: Some(1),
            releases_at: Some(1),
            ..adopted_and_building()
        };
        assert!(
            !drain_warms(&mut w),
            "the claim was held when this frame read it"
        );
        assert!(
            w.installed.is_empty(),
            "the send landed after the drain looked"
        );
        assert!(
            adopted_warm_undelivered(!w.claimed, w.waiting_on_adopted()),
            "control: a claim read AFTER the drain would have fallen back here"
        );
        assert!(!drain_warms(&mut w), "the next frame installs instead");
        assert_eq!(w.installed, [ADOPTED]);
    }

    /// The same, but the send lands while a neighbour is being drained: the drain's
    /// next poll takes it in the same frame.
    #[test]
    fn a_warm_that_sends_while_the_drain_runs_is_installed_that_frame() {
        let mut w = ScriptedWarm {
            channel: VecDeque::from([1]),
            sends_at: Some(1),
            releases_at: Some(1),
            ..adopted_and_building()
        };
        assert!(!drain_warms(&mut w));
        assert_eq!(w.installed, [ADOPTED]);
    }

    /// A warm released without sending (it failed, or was dropped before it built)
    /// strands nothing: the frame that first sees the claim gone falls back.
    #[test]
    fn a_warm_released_without_sending_falls_back_to_a_real_load() {
        let mut w = ScriptedWarm {
            releases_at: Some(1),
            ..adopted_and_building()
        };
        assert!(
            !drain_warms(&mut w),
            "the claim was held when this frame read it"
        );
        assert!(
            drain_warms(&mut w),
            "gone, nothing delivered, still waiting"
        );
        assert_eq!(w.installed, [] as [u32; 0]);

        let mut gone = ScriptedWarm {
            claimed: false,
            ..adopted_and_building()
        };
        assert!(drain_warms(&mut gone), "already gone when the frame began");
    }

    /// Nothing adopted, nothing to fall back from — whatever the channel holds.
    #[test]
    fn without_an_adopted_warm_the_drain_never_falls_back() {
        let mut w = ScriptedWarm {
            channel: VecDeque::from([1, 2]),
            ..ScriptedWarm::default()
        };
        assert!(!drain_warms(&mut w));
        assert!(w.channel.is_empty(), "the neighbours were drained");
    }

    /// A real app over `repo`, its history walked and no frame run, so nothing has
    /// been dispatched: what a test then does is the only thing that happens.
    fn idle_app(dir: &tempfile::TempDir) -> HeadlessApp {
        HeadlessApp::new(dir.path().to_str().unwrap(), cli::Scope::default())
    }

    /// Select `oid`'s row without loading it — what the search debounce does.
    fn select_row(app: &mut GitkApp, oid: git2::Oid) {
        app.selected = Some(app.commit_index_by_oid[&oid]);
    }

    /// A prefetch warm building `oid`'s diff under the key the app would give it now,
    /// claimed adoptable (one blob dominates the row). Held by the returned claim.
    fn adoptable_warm(app: &GitkApp, oid: git2::Oid) -> InflightClaim {
        InflightClaim::try_claim(
            &app.inflight_diffs,
            app.diff_cache_key(oid),
            ClaimKind::Warm {
                adoptable: true,
                adopted: false,
            },
        )
        .expect("nothing else claims the key")
    }

    /// `oid`'s diff as a build under the app's current settings produces it.
    fn built_diff(repo: &git2::Repository, app: &GitkApp, oid: git2::Oid) -> DiffData {
        get_diff_data(
            repo,
            &RowScope::new(DiffSource::Commit(oid)),
            app.diff_settings,
            BuildEnv::NONE,
        )
    }

    /// With the highlight thread gone and no thread of its own to be had, a pass runs on
    /// the frame loop — and must stop at a frame loop's budget like every other pass,
    /// rather than tokenize the whole diff while the window is frozen. What it did not
    /// reach stays pending, for the next pass to offer a thread again, and colouring
    /// reads as settled, so the band is not held shut waiting on a worker that was never
    /// created.
    #[test]
    fn the_ui_thread_fallback_pass_stops_at_a_frame_loops_budget() {
        let (dir, repo) = temp_repo();
        // Far more than the budget can tokenize, in either profile: ~1.2ms a line in a
        // debug build (12s for the file, which is what the unbounded pass took on the
        // frame loop) and tens of µs in release — still several budgets' worth.
        let mut body = String::new();
        for i in 0..10_000 {
            use std::fmt::Write as _;
            writeln!(body, "let x{i}: &str = \"{i}\"; // line {i}").unwrap();
        }
        let tip = commit_file(&repo, "big.rs", &body, "add a big file");
        let mut h = idle_app(&dir);
        let app = &mut h.app;
        app.highlight_service = None;
        app.highlighter = Some(Arc::new(highlight::test_highlighter()));
        let data = built_diff(&repo, app, tip);
        let key = app.diff_cache_key(tip);
        app.set_diff_content(Some(key), data);
        assert!(
            app.diff_needs_highlight,
            "control: the install asks for a pass"
        );

        let ctx = egui::Context::default();
        let t = std::time::Instant::now();
        with_pass_thread_refused(|| app.ensure_diff_highlighted(&ctx));
        let took = t.elapsed();

        assert!(
            took < crate::diff_highlight::FRAME_LOOP_HIGHLIGHT_BUDGET * 10,
            "the frame loop must not colour past its budget: took {took:?}"
        );
        assert!(
            (0..app.diff_lines.len()).any(|i| app.diff_spans.is_set(i)),
            "it still colours what it can reach"
        );
        assert!(
            !pending_files(&app.diff_lines, &app.diff_spans, &app.diff_files).is_empty(),
            "the rest is left pending for a later pass, not tokenized on this frame"
        );
        assert!(
            app.highlight_settled && !app.diff_needs_highlight,
            "no worker will report this pass's end, so it is settled here"
        );
    }

    /// The reader adopted the warm building a row, and a span-settings reload then moved
    /// the current key in span fields alone. Every history drain calls
    /// `load_selected_diff`, and that call must still see the same diff: unadopting the
    /// warm there, and missing `adopt_warm` under the new key, started a foreground
    /// build of the very diff the warm was building — both holding the blob at once,
    /// one result thrown away. The warm's result, under the key it was claimed with,
    /// then installs re-keyed to the current one.
    #[test]
    fn a_span_only_key_move_keeps_the_adopted_warm() {
        let (dir, repo) = temp_repo();
        commit_file(&repo, "a.txt", "1\n", "base");
        let tip = commit_file(&repo, "a.txt", "1\n2\n", "grow");
        let mut h = idle_app(&dir);
        let app = &mut h.app;
        select_row(app, tip);
        let claim = adoptable_warm(app, tip);
        app.load_selected_diff();
        let adopted = app.diff_cache_key(tip);
        assert!(
            app.adopted_warm.as_ref() == Some(&adopted),
            "the click adopted it"
        );
        assert!(claim.adopted());

        // Syntax on/off: a span field, reloaded without dispatching anything.
        app.span_settings.enabled = !app.span_settings.enabled;
        let current = app.diff_cache_key(tip);
        assert!(
            current != adopted && spans_alone_moved(&adopted, &current),
            "control: the key moved, in span fields alone"
        );

        app.load_selected_diff();
        assert!(claim.adopted(), "the warm is still the one being waited on");
        assert!(app.adopted_warm.as_ref() == Some(&adopted));
        assert!(
            app.diff_load.as_ref().is_some_and(|l| l.adopted),
            "still an adopted wait"
        );
        assert!(
            !is_claimed(&app.inflight_diffs, &current),
            "no foreground build of the same diff"
        );

        // The warm delivers under its own key, then releases its claim.
        let data = built_diff(&repo, app, tip);
        app.take_warm(WarmResult {
            key: adopted,
            data,
            cacheable: true,
        });
        drop(claim);
        assert!(
            app.current_diff_key.as_ref() == Some(&current),
            "installed, re-keyed to now"
        );
        assert!(app.diff_load.is_none(), "the wait is over");
        assert!(app.adopted_warm.is_none());
    }

    /// A re-keyed install of the adopted warm is the same diff: ending the wait with the
    /// current key, which differs from the adopted one in span fields alone, leaves the
    /// warm adopted, while an install of any other diff releases it.
    #[test]
    fn a_re_keyed_install_ends_only_an_adoption_for_another_diff() {
        let (dir, repo) = temp_repo();
        commit_file(&repo, "a.txt", "1\n", "base");
        let tip = commit_file(&repo, "a.txt", "1\n2\n", "grow");
        let mut h = idle_app(&dir);
        let app = &mut h.app;
        select_row(app, tip);
        let claim = adoptable_warm(app, tip);
        app.load_selected_diff();
        let adopted = app.diff_cache_key(tip);
        assert!(app.adopted_warm.as_ref() == Some(&adopted) && claim.adopted());

        app.span_settings.enabled = !app.span_settings.enabled;
        let current = app.diff_cache_key(tip);
        assert!(
            current != adopted && spans_alone_moved(&adopted, &current),
            "control: the key moved, in span fields alone"
        );
        app.end_adoption(Some(&current));
        assert!(app.adopted_warm.is_none(), "the wait is over");
        assert!(claim.adopted(), "the same diff: the warm stays adopted");

        // Control: an install of a diff-shaping different key does release it.
        app.adopted_warm = Some(adopted);
        let mut other = current;
        other.settings.context += 1;
        app.end_adoption(Some(&other));
        assert!(!claim.adopted(), "another diff: the warm is released");
    }

    /// An install can land on the key already on screen while a warm is adopted for
    /// another row: here the reader clicked B (adopting its warm), the search debounce
    /// moved the selection back to A without a load, and A's diff arrived again. That
    /// ends the wait, so it must end the adoption too — left adopted, B's warm keeps
    /// skipping colour and ships an oversized row to the UI thread for nobody.
    #[test]
    fn an_install_of_the_key_on_screen_ends_the_adoption() {
        let (dir, repo) = temp_repo();
        let a = commit_file(&repo, "a.txt", "1\n", "base");
        let b = commit_file(&repo, "a.txt", "1\n2\n", "grow");
        let mut h = idle_app(&dir);
        let app = &mut h.app;
        select_row(app, a);
        let key_a = app.diff_cache_key(a);
        let data = built_diff(&repo, app, a);
        app.install(&key_a, data);
        assert!(app.current_diff_key.as_ref() == Some(&key_a), "A on screen");

        select_row(app, b);
        let claim = adoptable_warm(app, b);
        app.load_selected_diff();
        assert!(claim.adopted(), "the click on B adopted its warm");

        select_row(app, a);
        let data = built_diff(&repo, app, a);
        app.install(&key_a, data);
        assert!(
            app.current_diff_key.as_ref() == Some(&key_a),
            "A kept on screen"
        );
        assert!(app.diff_load.is_none(), "the wait is over");
        assert!(!claim.adopted(), "so B's warm is speculative again");
        assert!(app.adopted_warm.is_none());
    }

    /// egui's default `InputOptions::zoom_modifier`, which is what the app reads
    /// off the live `Context`. Stated here rather than constructed, so a test says
    /// which modifier it is splitting on.
    const ZM: egui::Modifiers = egui::Modifiers::COMMAND;

    /// One `MouseWheel` event, as a backend reports it.
    fn wheel(unit: egui::MouseWheelUnit, dy: f32, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::MouseWheel {
            unit,
            delta: egui::vec2(0.0, dy),
            phase: egui::TouchPhase::Move,
            modifiers,
            source: egui::MouseWheelSource::Wheel,
        }
    }

    /// A wheel reports whole lines, and a notch must be exactly one step — not
    /// several (the context width would race to its ceiling on one flick) and not
    /// none. Sign follows egui's: positive delta moves the content down, i.e. the
    /// wheel rolled up, which reads more context.
    #[test]
    fn one_wheel_notch_is_one_context_step() {
        let mut accum = 0.0;
        let up = [wheel(
            egui::MouseWheelUnit::Line,
            1.0,
            egui::Modifiers::NONE,
        )];
        assert_eq!(wheel_steps(&up, &mut accum, ZM, Wheel::Plain), 1);
        assert_eq!(accum, 0.0, "a notch leaves no remainder to drift on");

        let down = [wheel(
            egui::MouseWheelUnit::Line,
            -1.0,
            egui::Modifiers::NONE,
        )];
        assert_eq!(wheel_steps(&down, &mut accum, ZM, Wheel::Plain), -1);
        assert_eq!(accum, 0.0);
    }

    /// A trackpad streams deltas far below one step. They must accumulate ACROSS
    /// frames — a per-frame threshold would ignore a slow drag entirely — and the
    /// remainder must be kept, or a stream of sub-step deltas that adds up to two
    /// steps would deliver one.
    #[test]
    fn trackpad_points_accumulate_across_frames_and_keep_the_remainder() {
        let mut accum = 0.0;
        let nudge = [wheel(
            egui::MouseWheelUnit::Point,
            TRACKPAD_POINTS_PER_STEP * 0.3,
            egui::Modifiers::NONE,
        )];
        assert_eq!(
            wheel_steps(&nudge, &mut accum, ZM, Wheel::Plain),
            0,
            "0.3 of a step"
        );
        assert_eq!(
            wheel_steps(&nudge, &mut accum, ZM, Wheel::Plain),
            0,
            "0.6 of a step"
        );
        assert_eq!(
            wheel_steps(&nudge, &mut accum, ZM, Wheel::Plain),
            0,
            "0.9 of a step"
        );
        assert_eq!(
            wheel_steps(&nudge, &mut accum, ZM, Wheel::Plain),
            1,
            "1.2 crosses it"
        );
        assert!(
            (accum - 0.2).abs() < 0.001,
            "the remainder carries: {accum}"
        );
    }

    /// Several events in one frame are one decision, and a flick may well be
    /// worth more than one step.
    #[test]
    fn a_frames_events_are_summed() {
        let mut accum = 0.0;
        let flick = [
            wheel(egui::MouseWheelUnit::Line, 2.0, egui::Modifiers::NONE),
            wheel(egui::MouseWheelUnit::Line, 1.0, egui::Modifiers::NONE),
        ];
        assert_eq!(wheel_steps(&flick, &mut accum, ZM, Wheel::Plain), 3);
    }

    /// Ctrl-scroll is the zoom gesture. A widget that happens to be under the
    /// pointer must not also read it — the user asked to zoom, and the re-diff
    /// this would trigger is not free. All three spellings of that modifier, since
    /// the veto asks egui's `matches_any` rather than naming the fields itself.
    #[test]
    fn zoom_scroll_is_not_a_context_step() {
        let mut accum = 0.0;
        let zoom = [
            wheel(egui::MouseWheelUnit::Line, 1.0, egui::Modifiers::CTRL),
            wheel(egui::MouseWheelUnit::Line, 1.0, egui::Modifiers::COMMAND),
            wheel(egui::MouseWheelUnit::Line, 1.0, egui::Modifiers::MAC_CMD),
        ];
        assert_eq!(wheel_steps(&zoom, &mut accum, ZM, Wheel::Plain), 0);
        assert_eq!(accum, 0.0, "and it leaves nothing behind to step later");
    }

    /// …and the other half of that partition: the zoom reads exactly the notches
    /// the context width refuses, and none of the ones it takes. Both directions
    /// of the split are pinned, or a modifier the two disagree about would either
    /// act twice or be dropped on the floor.
    #[test]
    fn the_zoom_reads_ctrl_scroll_and_only_that() {
        // One accumulator each, as the two real readers have: sharing one is the
        // aliasing the helper's own doc rules out.
        let (mut zoom_accum, mut plain_accum) = (0.0, 0.0);
        let mixed = [
            wheel(egui::MouseWheelUnit::Line, 1.0, egui::Modifiers::CTRL),
            wheel(egui::MouseWheelUnit::Line, 1.0, egui::Modifiers::COMMAND),
            wheel(egui::MouseWheelUnit::Line, 1.0, egui::Modifiers::MAC_CMD),
            wheel(egui::MouseWheelUnit::Line, 1.0, egui::Modifiers::NONE),
            wheel(egui::MouseWheelUnit::Line, 1.0, egui::Modifiers::SHIFT),
        ];
        assert_eq!(
            wheel_steps(&mixed, &mut zoom_accum, ZM, Wheel::Zoom),
            3,
            "the three modified notches, and neither unmodified one"
        );
        assert_eq!(
            wheel_steps(&mixed, &mut plain_accum, ZM, Wheel::Plain),
            2,
            "and the two the zoom left"
        );
    }

    /// The zoom arithmetic, which is the whole of `apply_zoom` once the notches
    /// are counted: every notch of a flick moves (a three-notch flick that moved
    /// one step would make a trackpad useless), the result lands on the step grid
    /// so repeated `+ 0.1` cannot drift off it, and both ends clamp rather than
    /// running away.
    #[test]
    fn zoom_target_steps_snaps_and_clamps() {
        assert_eq!(zoom_target(1.0, 1), 1.1);
        assert_eq!(zoom_target(1.0, -1), 0.9);
        assert_eq!(zoom_target(1.0, 3), 1.3, "every notch of a flick, not one");
        assert_eq!(zoom_target(1.0, 0), 1.0);
        assert_eq!(zoom_target(ZOOM_MAX, 1), ZOOM_MAX);
        assert_eq!(zoom_target(ZOOM_MIN, -1), ZOOM_MIN);
        assert_eq!(
            zoom_target(1.0, 100),
            ZOOM_MAX,
            "a long flick stops at the end"
        );
        assert_eq!(zoom_target(1.0, -100), ZOOM_MIN);
        // Walking up a notch at a time must land on the same values as naming the
        // level outright — the drift a snap exists to prevent.
        let mut z = 1.0;
        for _ in 0..10 {
            z = zoom_target(z, 1);
        }
        assert_eq!(z, 2.0);
    }

    #[test]
    fn a_wayland_session_is_recognised_as_winit_recognises_it() {
        assert!(wayland_session(Some("wayland-1"), None));
        assert!(wayland_session(None, Some("3")));
        assert!(
            wayland_session(Some(""), Some("3")),
            "an empty display falls to the socket"
        );
        assert!(!wayland_session(Some(""), None), "empty counts as unset");
        assert!(!wayland_session(None, None));
    }

    #[test]
    fn a_restored_window_is_floored_and_otherwise_kept() {
        let size = |w: f32, h: f32| {
            floor_window_size(egui::ViewportBuilder::default().with_inner_size([w, h])).inner_size
        };
        assert_eq!(size(10.0, 0.0), Some(egui::vec2(64.0, 64.0)));
        assert_eq!(size(10.0, 900.0), Some(egui::vec2(64.0, 900.0)));
        assert_eq!(
            size(2381.0, 1306.0),
            Some(egui::vec2(2381.0, 1306.0)),
            "no ceiling: a fractionally scaled screen's real size must come back"
        );
        assert_eq!(
            floor_window_size(egui::ViewportBuilder::default()).inner_size,
            None
        );
    }

    /// `panel_resize_id` restates a derivation egui keeps private, so this runs a real
    /// panel and asks whether a widget was registered under the id it names. The pre-0.37
    /// global id is the control: if it also matched, the test could not tell a correct
    /// derivation from the old one.
    #[test]
    fn the_panel_resize_id_is_the_handle_egui_registers() {
        let ctx = egui::Context::default();
        let mut found = (false, false);
        // Two passes: a response is read back from the PREVIOUS pass's widgets.
        for _ in 0..2 {
            ctx.run_ui(egui::RawInput::default(), |ui| {
                found = (
                    ui.read_response(panel_resize_id(ui, "probe_panel"))
                        .is_some(),
                    ui.read_response(egui::Id::unique("probe_panel").with("__resize"))
                        .is_some(),
                );
                egui::Panel::top("probe_panel")
                    .resizable(true)
                    .show(ui, |ui| ui.label("x"));
            })
            .drop_without_applying_deltas();
        }
        assert!(found.0, "panel_resize_id names no widget egui registered");
        assert!(
            !found.1,
            "control: the pre-0.37 global id must not be the handle, or this test \
             cannot tell the two derivations apart"
        );
    }

    /// `ZOOM_STEP` / `ZOOM_MIN` / `ZOOM_MAX` are copies of constants private to
    /// `egui::gui_zoom`, so nothing but this pins them: egui's own public
    /// `zoom_in`/`zoom_out` are the oracle, exactly as libgit2 is the oracle for
    /// the diffstat block it no longer implements. Without it an egui upgrade that
    /// moved either bound would leave Ctrl+± reaching a level Ctrl+scroll cannot,
    /// with nothing to say so.
    #[test]
    fn the_zoom_constants_are_egui_s_own() {
        let ctx = egui::Context::default();
        // `set_zoom_factor` only takes effect at the start of the next pass.
        let pass = || {
            ctx.run_ui(egui::RawInput::default(), |_| {})
                .drop_without_applying_deltas();
        };
        let settle = |z: f32| {
            ctx.set_zoom_factor(z);
            pass();
        };

        settle(1.0);
        egui::gui_zoom::zoom_in(&ctx);
        pass();
        assert_eq!(
            ctx.zoom_factor(),
            zoom_target(1.0, 1),
            "one keypress is one notch"
        );

        settle(ZOOM_MAX);
        egui::gui_zoom::zoom_in(&ctx);
        pass();
        assert_eq!(ctx.zoom_factor(), ZOOM_MAX, "egui's ceiling is ours");

        settle(ZOOM_MIN);
        egui::gui_zoom::zoom_out(&ctx);
        pass();
        assert_eq!(ctx.zoom_factor(), ZOOM_MIN, "and its floor");
    }

    /// A drag-scroll stops where it is released: a coast would carry a jump made during
    /// it off its target (see `gitkay_style`).
    #[test]
    fn drag_scrolling_neither_coasts_nor_rubber_bands() {
        let kinetic = gitkay_style(egui::Style::default()).spacing.scroll.kinetic;
        assert_eq!(kinetic.decay_time, 0.0);
        assert!(!kinetic.rubber_band);
    }

    /// A pending anchor may only ever be captured on `Anchor`, and `Restore`
    /// must drop one: it would name a line in a diff the user has navigated away
    /// from, and firing it against the incoming commit would yank the view to a
    /// row that means nothing there. `ScrollPlan::of` is the single place that
    /// distinction is made, so it is the single place worth pinning.
    #[test]
    fn scroll_plan_anchors_only_on_the_same_oid() {
        let a = git2::Oid::from_bytes(&[1u8; 20]).unwrap();
        let b = git2::Oid::from_bytes(&[2u8; 20]).unwrap();

        assert_eq!(ScrollPlan::of(Some(a), a), ScrollPlan::Anchor);
        assert_eq!(
            ScrollPlan::of(Some(b), a),
            ScrollPlan::Restore,
            "a commit switch restores the remembered position instead"
        );
        assert_eq!(
            ScrollPlan::of(None, a),
            ScrollPlan::Restore,
            "nothing on screen means nothing to anchor to"
        );
        // The virtual rows keep one sentinel oid forever, so a working-tree
        // refresh is a same-oid rebuild and anchors like any other.
        assert_eq!(
            ScrollPlan::of(Some(oid_uncommitted()), oid_uncommitted()),
            ScrollPlan::Anchor
        );
    }

    /// The diff-shaping settings the `build_or_load` tests share.
    pub fn probe_settings() -> DiffSettings {
        DiffSettings {
            context: 3,
            ignore_ws: false,
            ignore_blank_lines: false,
            show_stats: true,
            detect_renames: true,
            detect_copies: false,
            textconv: false,
            hide_deleted: false,
        }
    }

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
        use crate::diff_store::{DiffStore, StoreContext};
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
            "a fallen-back diff is not a faithful answer"
        );

        let store_dir = tempfile::tempdir().unwrap();
        let store = DiffStore::at(
            store_dir.path().to_path_buf(),
            StoreContext::of(&repo).expect("hashable"),
            std::time::Duration::ZERO,
        );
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
        let ctx = StoreContext::of(&repo).expect("hashable");

        // A root commit has no parent legitimately — it must still be stored.
        let store_dir = tempfile::tempdir().unwrap();
        let store = DiffStore::at(
            store_dir.path().to_path_buf(),
            ctx,
            std::time::Duration::ZERO,
        );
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

    #[test]
    fn a_sha_query_is_seven_to_forty_hex_characters() {
        assert_eq!(
            sha_query("20b175"),
            None,
            "six is short of git's abbreviation"
        );
        assert_eq!(sha_query("20b1752"), Some("20b1752"));
        assert_eq!(sha_query(&"a".repeat(40)), Some("a".repeat(40).as_str()));
        assert_eq!(sha_query(&"a".repeat(41)), None, "longer than any oid");
        assert_eq!(sha_query("20b175g"), None, "not hex");
        assert_eq!(sha_query("20b1752 "), None, "a space is not hex either");
    }

    #[test]
    fn a_history_position_is_the_first_match_at_or_after_from() {
        let oids: Vec<git2::Oid> = [
            "aaaa000000000000000000000000000000000000",
            "bbbb000000000000000000000000000000000000",
            "aaaa111111111111111111111111111111111111",
            "cccc000000000000000000000000000000000000",
        ]
        .iter()
        .map(|h| git2::Oid::from_str(h).unwrap())
        .collect();
        assert_eq!(history_position(&oids, "aaaa", 0), Some(0));
        assert_eq!(
            history_position(&oids, "aaaa", 1),
            Some(2),
            "a match before `from` is already loaded and not the one wanted"
        );
        assert_eq!(history_position(&oids, "cccc", 3), Some(3));
        assert_eq!(history_position(&oids, "dddd", 0), None);
        assert_eq!(history_position(&oids, "aaaa", 9), None, "past the end");
    }

    #[test]
    fn digits_are_grouped_in_thousands() {
        assert_eq!(digits_grouped(0), "0");
        assert_eq!(digits_grouped(210), "210");
        assert_eq!(digits_grouped(1_000), "1,000");
        assert_eq!(digits_grouped(HISTORY_OID_CAP), "200,000");
        assert_eq!(digits_grouped(1_234_567), "1,234,567");
    }

    /// Where a reveal fixture's target sits in the walk: past the startup window and
    /// inside the history, so it is reachable but not loaded.
    const REVEAL_TARGET_POSITION: usize = INITIAL_COMMITS + 40;

    /// The reveal fixtures' usual length: the history ends 19 rows past the target,
    /// well inside the page a reveal loads past it.
    const REVEAL_HISTORY: usize = INITIAL_COMMITS + 60;

    /// Every row a reveal of a target at walk position `target` loads, when the
    /// history is long enough to hold them: through the target and a page past it.
    const fn reveal_loads(target: usize) -> usize {
        target + 1 + LOAD_BATCH
    }

    /// A one-branch history `len` commits long, every commit touching `f.txt`, newest
    /// first. `graph` writes a commit-graph over it. That moves the walk onto the lazy
    /// path, which caches no oids, so it decides which of the reveal's two routes the
    /// app takes.
    fn reveal_fixture_of(len: usize, graph: bool) -> (tempfile::TempDir, Vec<git2::Oid>) {
        let (dir, repo) = temp_repo();
        let mut walk: Vec<git2::Oid> = (0..len)
            .map(|i| commit_file(&repo, "f.txt", &format!("{i}\n"), &format!("c{i}")))
            .collect();
        walk.reverse();
        if graph {
            write_commit_graph(&repo, &walk[..1]);
        }
        (dir, walk)
    }

    /// `reveal_fixture_of` at the usual length.
    fn reveal_fixture(graph: bool) -> (tempfile::TempDir, Vec<git2::Oid>) {
        reveal_fixture_of(REVEAL_HISTORY, graph)
    }

    /// Open a reveal fixture headlessly, run frames until the layout has settled, and
    /// check the route. The panels take a few frames to reach their sizes, and a
    /// scroll centred against the first frame's would be centred in a viewport that is
    /// about to shrink.
    fn open_fixture(dir: &tempfile::TempDir, scope: cli::Scope, cached: bool) -> HeadlessApp {
        let mut h = HeadlessApp::new(dir.path().to_str().unwrap(), scope);
        for _ in 0..5 {
            h.frame();
        }
        assert_eq!(
            h.app.history_oids.is_some(),
            cached,
            "the route under test: a plain walk caches its oids, the lazy one does not"
        );
        h
    }

    /// Type `q` into the search box.
    fn search(h: &mut HeadlessApp, q: &str) {
        h.app.search_text = q.to_string();
        h.app.on_search_changed();
    }

    /// How long `poll_history` waits before giving up. Generous, because the reveal
    /// tests run in the debug profile beside the whole suite: a two-second budget once
    /// timed out on a walk of a few hundred commits.
    const HISTORY_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

    /// Drain history results every few ms until `done`, and say how many polls that
    /// took. It drains directly rather than pumping whole frames: the frame's render
    /// consumes `graph_scroll_to`, which is half of what a reveal has to set.
    fn poll_history(h: &mut HeadlessApp, done: impl Fn(&GitkApp) -> bool) -> Option<usize> {
        let deadline = std::time::Instant::now() + HISTORY_DEADLINE;
        let mut polls = 0;
        while std::time::Instant::now() < deadline {
            if done(&h.app) {
                return Some(polls);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
            h.app.drain_history_results();
            polls += 1;
        }
        done(&h.app).then_some(polls)
    }

    /// Wait for the history job dispatched under `epoch` to report, and hand back its
    /// result — undrained, so the caller decides what the app sees. A superseded job
    /// reports too (`history_job`), so this is how a test knows an abandoned walk has
    /// ENDED, rather than guessing from a clock. Anything else that lands meanwhile is
    /// put back on the channel.
    fn wait_for_report(h: &HeadlessApp, epoch: u64) -> HistoryResult {
        let deadline = std::time::Instant::now() + HISTORY_DEADLINE;
        let mut others = Vec::new();
        let result = loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let result = h
                .app
                .history_load_rx
                .recv_timeout(left)
                .expect("the history job never reported");
            if result.epoch == epoch {
                break result;
            }
            others.push(result);
        };
        for other in others {
            h.app.history_load_tx.send(other).unwrap();
        }
        result
    }

    /// The target is loaded, selected and centred, the pending reveal is gone, and a
    /// few frames later the list is actually showing it.
    fn assert_revealed(h: &mut HeadlessApp, target: git2::Oid) {
        let idx = *h
            .app
            .commit_index_by_oid
            .get(&target)
            .expect("the target row is loaded");
        assert_eq!(h.app.commits[idx].oid, target);
        assert_eq!(h.app.selected_oid(), Some(target));
        assert_eq!(
            h.app.graph_scroll_to,
            Some((idx, Some(egui::Align::Center))),
            "the list is told to centre the match"
        );
        assert_eq!(h.app.sha_reveal, None, "the pending reveal is cleared");
        assert_eq!(h.app.search_matches.get(h.app.search_cursor), Some(&idx));
        assert_centred_on_screen(h, idx);
    }

    /// Run frames until a centred scroll has finished animating (at most 0.3s), and
    /// check that row `idx` is in the middle of what the commit list shows.
    fn assert_centred_on_screen(h: &mut HeadlessApp, idx: usize) {
        for _ in 0..30 {
            h.frame();
        }
        let view = h.app.commit_view_range.clone();
        let middle = usize::midpoint(view.start, view.end);
        assert!(
            view.contains(&idx) && middle.abs_diff(idx) <= 1,
            "row {idx} is centred on screen ({view:?})"
        );
    }

    /// A search jump centres its row whatever its distance from the top. The scroll
    /// target is computed from the row pitch, and a pitch that disagreed with the
    /// list's lands short by a share of the distance: invisible at row 30, a whole
    /// screen off at row 150, and hundreds of rows off for a revealed hash.
    #[test]
    fn a_search_jump_centres_its_row_on_screen() {
        let (dir, walk) = reveal_fixture(false);
        for idx in [30, 150, 199] {
            let mut h = open_fixture(&dir, cli::Scope::default(), true);
            search(&mut h, &walk[idx].to_string()[..8]);
            assert_eq!(h.app.selected_oid(), Some(walk[idx]));
            assert_centred_on_screen(&mut h, idx);
        }
    }

    /// The whole feature, end to end through a real app on both routes. The plain repo
    /// takes the cached route (`history_position` + `next_history_page`), and the one
    /// with a commit-graph takes the walking one (`HistoryJobKind::Seek`). The route
    /// is asserted, so neither run can pass by taking the other.
    ///
    /// Each route runs over three histories:
    /// - one that ends inside the page loaded past the match, so the load comes up
    ///   short and the list must read as complete;
    /// - one that runs on past that page, so the load is full and the list must not;
    /// - one whose match is more than a page past the loaded rows, where a load that
    ///   stopped at the match would leave it on the last row, where it cannot be
    ///   centred.
    #[test]
    fn a_hash_past_the_loaded_history_is_loaded_and_selected() {
        let near = REVEAL_TARGET_POSITION;
        for graph in [false, true] {
            for (len, position) in [
                (REVEAL_HISTORY, near),
                (reveal_loads(near) + 20, near),
                (
                    reveal_loads(REVEAL_DEEP_POSITION) + 20,
                    REVEAL_DEEP_POSITION,
                ),
            ] {
                reveal_and_check(graph, len, position);
            }
        }
    }

    /// One run of `a_hash_past_the_loaded_history_is_loaded_and_selected`: reveal the
    /// commit at walk `position` in a `len`-commit fixture.
    fn reveal_and_check(graph: bool, len: usize, position: usize) {
        let (dir, walk) = reveal_fixture_of(len, graph);
        let target = walk[position];
        let mut h = open_fixture(&dir, cli::Scope::default(), !graph);
        assert!(
            !h.app.commit_index_by_oid.contains_key(&target),
            "control: the target starts out unloaded"
        );

        search(&mut h, &target.to_string()[..8]);
        assert_eq!(h.app.sha_reveal, Some(ShaReveal::Searching));
        assert_eq!(h.app.reveal_status().as_deref(), Some("searching history…"));
        let polls = poll_history(&mut h, |a| a.selected_oid() == Some(target));
        assert!(
            polls.is_some(),
            "graph={graph} len={len}: the target was never selected"
        );
        assert_eq!(
            real_commit_count(&h.app.commits),
            len.min(reveal_loads(position)),
            "graph={graph} len={len}: loaded through the match and a page past it"
        );
        assert_eq!(
            h.app.all_loaded,
            len <= reveal_loads(position),
            "graph={graph} len={len}: the list is complete only if the history ended"
        );
        assert_ne!(
            h.app.commits.last().map(|c| c.oid),
            Some(target),
            "the match is not the last loaded row"
        );
        assert_revealed(&mut h, target);
    }

    /// A hash no commit has is answered from the cache with no load at all, because a
    /// complete cache is the whole history.
    #[test]
    fn a_hash_in_no_commit_is_answered_from_the_cache_without_a_load() {
        let (dir, walk) = reveal_fixture(false);
        let mut h = open_fixture(&dir, cli::Scope::default(), true);
        let rows = h.app.commits.len();
        let absent = "deadbeefdeadbeef";
        assert!(
            !walk.iter().any(|&o| oid_hex_starts_with(o, absent)),
            "control: no commit has the hash"
        );

        search(&mut h, absent);
        assert!(!h.app.history_inflight, "no load was dispatched");
        assert_eq!(h.app.sha_reveal, Some(ShaReveal::Missed(SeekMiss::Absent)));
        assert_eq!(
            h.app.reveal_status().as_deref(),
            Some("not in this history")
        );
        for _ in 0..3 {
            h.frame();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!h.app.history_inflight);
        assert_eq!(h.app.commits.len(), rows, "nothing was appended");
    }

    /// With no cache, the same answer takes a walk to the end of the history, and
    /// appends nothing.
    #[test]
    fn a_hash_in_no_commit_is_walked_for_without_a_cache() {
        let (dir, _walk) = reveal_fixture(true);
        let mut h = open_fixture(&dir, cli::Scope::default(), false);
        let rows = h.app.commits.len();

        search(&mut h, "deadbeefdeadbeef");
        assert_eq!(h.app.sha_reveal, Some(ShaReveal::Searching));
        assert!(
            poll_history(&mut h, |a| a.sha_reveal != Some(ShaReveal::Searching)).is_some(),
            "the walk never answered"
        );
        assert_eq!(h.app.sha_reveal, Some(ShaReveal::Missed(SeekMiss::Absent)));
        assert_eq!(
            h.app.reveal_status().as_deref(),
            Some("not in this history")
        );
        assert_eq!(h.app.commits.len(), rows, "nothing was appended");
    }

    /// A commit past the cap is not claimed to be absent. The search names how far it
    /// looked, on both routes.
    #[test]
    fn a_hash_past_the_cap_says_how_far_the_search_looked() {
        for graph in [false, true] {
            with_seek_cap(INITIAL_COMMITS + 10, || {
                let (dir, walk) = reveal_fixture(graph);
                let mut h = open_fixture(&dir, cli::Scope::default(), !graph);
                let rows = h.app.commits.len();

                search(&mut h, &walk[REVEAL_TARGET_POSITION].to_string()[..8]);
                assert!(
                    poll_history(&mut h, |a| !matches!(
                        a.sha_reveal,
                        Some(ShaReveal::Searching | ShaReveal::Queued)
                    ))
                    .is_some(),
                    "graph={graph}: the search never answered"
                );
                assert_eq!(h.app.sha_reveal, Some(ShaReveal::Missed(SeekMiss::Capped)));
                assert_eq!(
                    h.app.reveal_status().as_deref(),
                    Some("not in the first 210 commits")
                );
                assert_eq!(h.app.commits.len(), rows, "graph={graph}: nothing appended");
            });
        }
    }

    /// A hash already on screen is today's search: found among the loaded rows, with
    /// no load and no reveal.
    #[test]
    fn a_hash_of_a_loaded_row_needs_no_load() {
        let (dir, walk) = reveal_fixture(false);
        let mut h = open_fixture(&dir, cli::Scope::default(), true);
        let loaded = walk[10];

        search(&mut h, &loaded.to_string()[..8]);
        assert_eq!(h.app.selected_oid(), Some(loaded));
        assert!(!h.app.history_inflight, "no load was dispatched");
        assert_eq!(h.app.sha_reveal, None);
        assert_eq!(h.app.reveal_status(), None);
    }

    /// A path-filtered scope has no cache and no walk to resume, so a hash past its
    /// loaded rows stays today's "no match".
    #[test]
    fn a_path_filtered_scope_does_not_reveal() {
        let (dir, walk) = reveal_fixture(false);
        let scope = cli::Scope {
            paths: vec!["f.txt".to_string()],
            ..Default::default()
        };
        let mut h = open_fixture(&dir, scope, false);
        let rows = h.app.commits.len();
        let target = walk[REVEAL_TARGET_POSITION];
        assert!(!h.app.commit_index_by_oid.contains_key(&target));

        search(&mut h, &target.to_string()[..8]);
        assert_eq!(h.app.sha_reveal, None);
        assert!(!h.app.history_inflight, "no load was dispatched");
        for _ in 0..3 {
            h.frame();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(h.app.commits.len(), rows, "nothing was appended");
        assert_eq!(h.app.search_matches, [] as [usize; 0]);
    }

    /// A commit at walk position `REVEAL_DEEP_POSITION` is more than a page past the
    /// loaded rows, so a load of `skip + LOAD_BATCH` rows does not reach it.
    const REVEAL_DEEP_POSITION: usize = INITIAL_COMMITS + LOAD_BATCH + 40;

    /// A reveal whose own walk no longer lines up comes back as a full rebuild of a
    /// page past the loaded rows. Here that rebuild does not reach the target: a new
    /// commit on the branch shifts the walk by one, so the anchor no longer matches.
    /// The reveal must look again against the rebuilt list rather than end without
    /// a word.
    #[test]
    fn a_reveal_whose_walk_moved_looks_again_on_the_rebuilt_list() {
        let (dir, walk) = reveal_fixture_of(reveal_loads(REVEAL_DEEP_POSITION) + 20, true);
        let target = walk[REVEAL_DEEP_POSITION];
        let mut h = open_fixture(&dir, cli::Scope::default(), false);
        let repo = crate::test_repo::open_repo(dir.path());
        commit_file(&repo, "f.txt", "moved\n", "moved");

        search(&mut h, &target.to_string()[..8]);
        assert_eq!(h.app.sha_reveal, Some(ShaReveal::Searching));
        assert!(
            poll_history(&mut h, |a| a.selected_oid() == Some(target)).is_some(),
            "the target was never selected after the rebuild"
        );
        assert_eq!(h.app.sha_reveal, None);
    }

    /// A hash search the reader abandons — the box cleared, or a word typed over the
    /// hash, including after more of the hash was typed and the walk kept — drops what
    /// its walk brings back, on both routes. Appended, a search nobody wants any more
    /// would grow the list for good, up to the cap: ~120ms on the frame loop and ~200k
    /// rows. Dropping it must not strand the history either: the scroll extension's
    /// gate is open again at once, and the next extension lands.
    #[test]
    fn an_abandoned_hash_search_drops_its_walks_result() {
        for graph in [false, true] {
            for kept_first in [false, true] {
                for typed_over in ["", "nothing matches this"] {
                    abandon_and_check(graph, kept_first, typed_over);
                }
            }
        }
    }

    /// One run of `an_abandoned_hash_search_drops_its_walks_result`.
    fn abandon_and_check(graph: bool, kept_first: bool, typed_over: &str) {
        let case = format!("graph={graph} kept_first={kept_first} {typed_over:?}");
        let (dir, walk) = reveal_fixture(graph);
        let target = walk[REVEAL_TARGET_POSITION];
        let hex = target.to_string();
        let mut h = open_fixture(&dir, cli::Scope::default(), !graph);
        let rows = h.app.commits.len();

        search(&mut h, &hex[..8]);
        assert_eq!(h.app.sha_reveal, Some(ShaReveal::Searching));
        let walking = h.app.history_epoch.current();
        if kept_first {
            search(&mut h, &hex[..9]);
            assert_eq!(h.app.history_epoch.current(), walking, "{case}: control");
        }
        search(&mut h, typed_over);
        assert_eq!(h.app.sha_reveal, None, "{case}");
        assert_eq!(h.app.reveal_status(), None, "{case}");
        assert!(
            !h.app.history_inflight,
            "{case}: the extension's gate is open"
        );

        // The abandoned job's own report, whenever it comes, changes nothing.
        let abandoned = wait_for_report(&h, walking);
        h.app.history_load_tx.send(abandoned).unwrap();
        h.app.drain_history_results();
        assert_eq!(
            h.app.commits.len(),
            rows,
            "{case}: the abandoned search appended nothing"
        );
        assert!(!h.app.commit_index_by_oid.contains_key(&target), "{case}");

        // The scroll extension, as the list dispatches it near its bottom.
        let last = h
            .app
            .commits
            .iter()
            .rev()
            .find(|c| is_real_commit(c.oid))
            .unwrap()
            .oid;
        h.app.dispatch_history_load(next_history_page(
            h.app.history_oids.as_deref(),
            real_commit_count(&h.app.commits),
            last,
            LOAD_BATCH,
        ));
        assert!(
            poll_history(&mut h, |a| !a.history_inflight).is_some(),
            "{case}: the extension never landed"
        );
        assert_eq!(
            real_commit_count(&h.app.commits),
            REVEAL_HISTORY,
            "{case}: the extension loaded the rest"
        );
        assert!(h.app.all_loaded, "{case}");
    }

    /// Typing more of a hash, or backspacing while it is still one, keeps the walk
    /// already in flight: the new prefix matches on the path it is taking. Restarted
    /// from the loaded tail on every keystroke, a deep hash would be reached last, and
    /// the cached route would leave a deep page building per keystroke. The reveal
    /// waits behind the walk and finds the match among the rows it brings.
    #[test]
    fn typing_more_of_a_hash_keeps_its_walk() {
        for graph in [false, true] {
            for len in [9, 7] {
                let (dir, walk) = reveal_fixture(graph);
                let target = walk[REVEAL_TARGET_POSITION];
                let hex = target.to_string();
                let mut h = open_fixture(&dir, cli::Scope::default(), !graph);

                search(&mut h, &hex[..8]);
                let walking = h.app.history_epoch.current();
                search(&mut h, &hex[..len]);
                assert!(
                    h.app.search_matches.is_empty(),
                    "control: no loaded row has the prefix"
                );
                assert_eq!(
                    h.app.history_epoch.current(),
                    walking,
                    "graph={graph} len={len}: the walk was kept, not restarted"
                );
                assert_eq!(h.app.sha_reveal, Some(ShaReveal::Queued));
                assert!(h.app.history_inflight);
                assert!(
                    poll_history(&mut h, |a| a.selected_oid() == Some(target)).is_some(),
                    "graph={graph} len={len}: the target was never selected"
                );
                assert_eq!(
                    h.app.history_epoch.current(),
                    walking,
                    "graph={graph} len={len}: from the kept walk's rows alone"
                );
                assert_revealed(&mut h, target);
            }
        }
    }

    /// A kept walk that finds no commit with its prefix has found none with the
    /// longer one typed since, so that answer is shown, and remembered, without a
    /// second walk.
    #[test]
    fn typing_more_of_an_absent_hash_takes_its_walks_answer() {
        let (dir, _walk) = reveal_fixture(true);
        let mut h = open_fixture(&dir, cli::Scope::default(), false);
        search(&mut h, "deadbeefdead");
        let walking = h.app.history_epoch.current();
        search(&mut h, "deadbeefdeadb");
        assert_eq!(h.app.sha_reveal, Some(ShaReveal::Queued));
        assert!(poll_history(&mut h, |a| !a.history_inflight).is_some());
        assert_eq!(h.app.sha_reveal, Some(ShaReveal::Missed(SeekMiss::Absent)));
        assert_eq!(h.app.history_epoch.current(), walking, "no second walk");
        assert_eq!(h.app.absent_prefix.as_deref(), Some("deadbeefdeadb"));
    }

    /// Land a failed history load (a worker that reported no result) on a reveal in
    /// the given state, as the result of the load it is waiting on. Returns the epoch
    /// it landed under.
    fn land_failed_load(h: &mut HeadlessApp, reveal: ShaReveal) -> u64 {
        let epoch = h.app.history_epoch.bump();
        h.app.history_inflight = true;
        h.app.sha_reveal = Some(reveal);
        h.app
            .history_load_tx
            .send(HistoryResult { epoch, load: None })
            .unwrap();
        h.app.drain_history_results();
        epoch
    }

    /// A reveal whose load fails is retried, once: the retry reaches the target, and
    /// a retry that fails too ends the reveal with no further load. A failure that
    /// re-dispatched every time would re-walk on every frame for as long as the
    /// worker kept failing.
    #[test]
    fn a_failed_reveal_load_is_retried_once() {
        let (dir, walk) = reveal_fixture(true);
        let target = walk[REVEAL_TARGET_POSITION];
        let mut h = open_fixture(&dir, cli::Scope::default(), false);
        h.app.search_text = target.to_string()[..8].to_string();

        // What the first loss leaves is asserted by the dispatch it makes, not by the
        // `Retrying` state: the drain keeps receiving, so a retry whose worker finishes
        // before the drain's next `try_recv` lands in the SAME call, and the reveal is
        // already answered when this returns. The epoch moves synchronously.
        let failed = land_failed_load(&mut h, ShaReveal::Searching);
        assert_ne!(
            h.app.history_epoch.current(),
            failed,
            "the retry dispatched a real load"
        );
        assert!(
            poll_history(&mut h, |a| a.selected_oid() == Some(target)).is_some(),
            "the retry never selected the target"
        );

        let mut h = open_fixture(&dir, cli::Scope::default(), false);
        h.app.search_text = target.to_string()[..8].to_string();
        let failed = land_failed_load(&mut h, ShaReveal::Retrying);
        assert_eq!(h.app.sha_reveal, None, "a second loss ends the reveal");
        assert_eq!(h.app.history_epoch.current(), failed, "no load dispatched");
        assert!(!h.app.history_inflight, "and dispatches nothing");
    }

    /// A hash typed while the startup walk is still pending is not looked for yet.
    /// When that walk is then replaced by a rebuild (a watcher reload retires it),
    /// `install_startup_history` never runs, so the rebuild has to look instead.
    #[test]
    fn a_hash_typed_before_the_list_is_revealed_by_the_rebuild_that_replaces_it() {
        let (dir, walk) = reveal_fixture(true);
        let target = walk[REVEAL_TARGET_POSITION];
        let mut h = open_fixture(&dir, cli::Scope::default(), false);
        let (_walking, pending) = mpsc::channel();
        h.app.pending_history = Some(pending);

        search(&mut h, &target.to_string()[..8]);
        assert_eq!(h.app.sha_reveal, None, "control: not before the real list");
        h.app.dispatch_history_load(HistoryJobKind::Rebuild {
            count: INITIAL_COMMITS,
        });
        assert!(
            poll_history(&mut h, |a| a.selected_oid() == Some(target)).is_some(),
            "the rebuild never revealed the target"
        );
    }

    /// Wait for a walking reveal to answer.
    fn poll_until_answered(h: &mut HeadlessApp) {
        assert!(
            poll_history(h, |a| !matches!(
                a.sha_reveal,
                Some(ShaReveal::Searching | ShaReveal::Retrying | ShaReveal::Queued)
            ))
            .is_some(),
            "the search never answered"
        );
    }

    /// A hash that extends one the whole history lacks is lacking too, so it is
    /// answered without walking the history again: typing the rest of a missing hash
    /// would otherwise walk it once a keystroke. A capped miss proves nothing about a
    /// longer prefix past the cap, and a rebuilt history may hold what the old one
    /// did not, so neither is remembered.
    #[test]
    fn an_absent_prefix_answers_its_extensions_without_a_walk() {
        let (dir, _walk) = reveal_fixture(true);
        let mut h = open_fixture(&dir, cli::Scope::default(), false);

        search(&mut h, "deadbeefdead");
        poll_until_answered(&mut h);
        assert_eq!(h.app.sha_reveal, Some(ShaReveal::Missed(SeekMiss::Absent)));

        search(&mut h, "deadbeefdeadb");
        assert_eq!(h.app.sha_reveal, Some(ShaReveal::Missed(SeekMiss::Absent)));
        assert!(!h.app.history_inflight, "an extension walks nothing");

        search(&mut h, "deadbeefdeac");
        assert_eq!(
            h.app.sha_reveal,
            Some(ShaReveal::Searching),
            "control: a different prefix still walks"
        );
        poll_until_answered(&mut h);

        // A rebuild replaces the history the answer was about.
        search(&mut h, "");
        h.app.dispatch_history_load(HistoryJobKind::Rebuild {
            count: INITIAL_COMMITS,
        });
        assert!(poll_history(&mut h, |a| !a.history_inflight).is_some());
        search(&mut h, "deadbeefdeac0");
        assert_eq!(
            h.app.sha_reveal,
            Some(ShaReveal::Searching),
            "the rebuild forgot the absent prefix"
        );
    }

    /// Dispatch a rebuild, as a watcher reload does, and drain until it has landed
    /// over the miss `shown`: the shown answer changed, or no load is in flight.
    fn land_rebuild_over(h: &mut HeadlessApp, shown: SeekMiss) -> u64 {
        h.app.dispatch_history_load(HistoryJobKind::Rebuild {
            count: INITIAL_COMMITS,
        });
        let rebuild = h.app.history_epoch.current();
        assert!(
            poll_history(h, |a| a.sha_reveal != Some(ShaReveal::Missed(shown))
                || !a.history_inflight)
            .is_some(),
            "the rebuild never landed"
        );
        rebuild
    }

    /// A rebuild is a new history. A commit absent from the old one may be in it, so
    /// an absent hash is searched for again. A capped answer almost never changes,
    /// and searching again is a walk of up to the cap per `.git` change, so it stays
    /// on screen with no walk.
    #[test]
    fn a_rebuild_searches_an_absent_hash_again_but_keeps_a_capped_answer() {
        let (dir, walk) = reveal_fixture(true);
        let mut h = open_fixture(&dir, cli::Scope::default(), false);
        search(&mut h, "deadbeefdead");
        poll_until_answered(&mut h);
        assert_eq!(h.app.sha_reveal, Some(ShaReveal::Missed(SeekMiss::Absent)));
        // Asserted by the dispatch, not by `Searching`: the drain keeps receiving, so a
        // re-search whose worker finishes before the drain's next `try_recv` lands in the
        // SAME call, and the reveal is already answered again when this returns. The
        // epoch moves synchronously.
        let rebuild = land_rebuild_over(&mut h, SeekMiss::Absent);
        assert_ne!(
            h.app.history_epoch.current(),
            rebuild,
            "an absent hash is searched for in the rebuilt history"
        );
        poll_until_answered(&mut h);
        assert_eq!(h.app.sha_reveal, Some(ShaReveal::Missed(SeekMiss::Absent)));

        with_seek_cap(INITIAL_COMMITS + 10, || {
            let mut h = open_fixture(&dir, cli::Scope::default(), false);
            search(&mut h, &walk[REVEAL_TARGET_POSITION].to_string()[..8]);
            poll_until_answered(&mut h);
            assert_eq!(h.app.sha_reveal, Some(ShaReveal::Missed(SeekMiss::Capped)));
            let rebuild = land_rebuild_over(&mut h, SeekMiss::Capped);
            assert_eq!(
                h.app.sha_reveal,
                Some(ShaReveal::Missed(SeekMiss::Capped)),
                "a capped answer stays on screen"
            );
            assert!(!h.app.history_inflight, "and is not walked for again");
            assert_eq!(h.app.history_epoch.current(), rebuild, "no load dispatched");
            search(&mut h, "");
            assert_eq!(h.app.sha_reveal, None, "a text change still clears it");
        });
    }

    /// The remembered absent prefix is the SHORTEST one found absent: extending it
    /// answers without a walk, and backspacing back to it must too, which it would not
    /// if each extension had replaced it with the longer query.
    #[test]
    fn backspacing_to_an_absent_prefix_walks_nothing() {
        let (dir, _walk) = reveal_fixture(true);
        let mut h = open_fixture(&dir, cli::Scope::default(), false);
        search(&mut h, "deadbeefdead");
        poll_until_answered(&mut h);
        assert_eq!(h.app.sha_reveal, Some(ShaReveal::Missed(SeekMiss::Absent)));
        search(&mut h, "deadbeefdeadbe");
        assert!(
            !h.app.history_inflight,
            "control: an extension walks nothing"
        );
        search(&mut h, "deadbeefdead");
        assert_eq!(h.app.sha_reveal, Some(ShaReveal::Missed(SeekMiss::Absent)));
        assert!(!h.app.history_inflight, "backspacing walks nothing either");
    }

    /// A miss is an answer about the query and the history, so a load that changes
    /// neither — a scroll extension, or a worker that failed — leaves it on screen.
    #[test]
    fn a_miss_survives_a_scroll_extension_and_a_failed_load() {
        let (dir, _walk) = reveal_fixture(false);
        let mut h = open_fixture(&dir, cli::Scope::default(), true);
        search(&mut h, "deadbeefdead");
        assert_eq!(h.app.sha_reveal, Some(ShaReveal::Missed(SeekMiss::Absent)));
        let rows = h.app.commits.len();
        let last = h
            .app
            .commits
            .iter()
            .rev()
            .find(|c| is_real_commit(c.oid))
            .unwrap()
            .oid;
        h.app.dispatch_history_load(HistoryJobKind::Extend {
            skip: real_commit_count(&h.app.commits),
            expect_last: last,
            max_new: LOAD_BATCH,
        });
        assert!(poll_history(&mut h, |a| !a.history_inflight).is_some());
        assert!(
            h.app.commits.len() > rows,
            "control: the extension appended rows"
        );
        assert_eq!(
            h.app.reveal_status().as_deref(),
            Some("not in this history")
        );

        let epoch = h.app.history_epoch.bump();
        h.app.history_inflight = true;
        h.app
            .history_load_tx
            .send(HistoryResult { epoch, load: None })
            .unwrap();
        h.app.drain_history_results();
        assert_eq!(
            h.app.reveal_status().as_deref(),
            Some("not in this history")
        );
    }

    /// A capped answer is kept across a rebuild only while it is still true of the
    /// list: a rebuild that loads the commit replaces it with the match, selected and
    /// centred as a reveal would.
    #[test]
    fn a_rebuild_that_loads_a_capped_hash_jumps_to_it() {
        with_seek_cap(INITIAL_COMMITS + 10, || {
            let (dir, walk) = reveal_fixture(true);
            let target = walk[REVEAL_TARGET_POSITION];
            let mut h = open_fixture(&dir, cli::Scope::default(), false);
            search(&mut h, &target.to_string()[..8]);
            poll_until_answered(&mut h);
            assert_eq!(h.app.sha_reveal, Some(ShaReveal::Missed(SeekMiss::Capped)));

            h.app.dispatch_history_load(HistoryJobKind::Rebuild {
                count: REVEAL_HISTORY,
            });
            assert!(
                poll_history(&mut h, |a| a.selected_oid() == Some(target)).is_some(),
                "the rebuilt list's match was never selected"
            );
            let idx = h.app.commit_index_by_oid[&target];
            assert_eq!(
                h.app.graph_scroll_to,
                Some((idx, Some(egui::Align::Center)))
            );
            assert_eq!(h.app.sha_reveal, None, "the capped answer is gone");
        });
    }

    /// The cap is not remembered: a longer prefix of a capped miss is searched again.
    #[test]
    fn a_capped_prefix_is_not_remembered() {
        with_seek_cap(INITIAL_COMMITS + 10, || {
            let (dir, walk) = reveal_fixture(true);
            let mut h = open_fixture(&dir, cli::Scope::default(), false);
            let hex = walk[REVEAL_TARGET_POSITION].to_string();

            search(&mut h, &hex[..8]);
            poll_until_answered(&mut h);
            assert_eq!(h.app.sha_reveal, Some(ShaReveal::Missed(SeekMiss::Capped)));
            search(&mut h, &hex[..9]);
            assert_eq!(h.app.sha_reveal, Some(ShaReveal::Searching));
        });
    }

    /// A reveal never supersedes another history load. A watcher rebuild superseded
    /// that way would be lost, with nothing left to re-arm it. So a reveal typed while
    /// a load is in flight waits for it, and a load dispatched over a reveal sends the
    /// reveal back to waiting. Either way the target is reached once the other load
    /// has landed.
    #[test]
    fn a_reveal_waits_for_a_history_load_already_in_flight() {
        for reveal_first in [false, true] {
            let (dir, walk) = reveal_fixture(true);
            let target = walk[REVEAL_TARGET_POSITION];
            let mut h = open_fixture(&dir, cli::Scope::default(), false);
            let rebuild = HistoryJobKind::Rebuild {
                count: INITIAL_COMMITS,
            };
            if reveal_first {
                search(&mut h, &target.to_string()[..8]);
                h.app.dispatch_history_load(rebuild);
            } else {
                h.app.dispatch_history_load(rebuild);
                search(&mut h, &target.to_string()[..8]);
            }
            assert_eq!(h.app.sha_reveal, Some(ShaReveal::Queued));
            assert_eq!(h.app.reveal_status().as_deref(), Some("searching history…"));
            assert!(
                poll_history(&mut h, |a| a.selected_oid() == Some(target)).is_some(),
                "reveal_first={reveal_first}: the target was never selected"
            );
            assert_revealed(&mut h, target);
        }
    }

    /// Times the UI frame that installs a big diff, and the frames right after it.
    ///
    /// The install frame is where whole-diff scans (the line-number gutter measure, the
    /// wrap index build) land, so a regression shows up as a slow
    /// `frame: install+first`, and a per-frame scan as a slow `frame: max after`.
    /// Headless: a real [`GitkApp`] driven through `eframe::App::ui` on a bare
    /// `egui::Context` — no GL or window, but the same `ui` body the app runs.
    /// `BENCH_REPO` and `BENCH_REV` are required; `BENCH_LINENOS=1` and `BENCH_WRAP=1`
    /// switch the line-number gutter and wrapping on. Use fresh cache dirs so a cache
    /// hit cannot hide the build:
    ///
    /// ```fish
    /// env XDG_CACHE_HOME=(mktemp -d) XDG_DATA_HOME=(mktemp -d) BENCH_REPO=… BENCH_REV=… BENCH_WRAP=1 BENCH_LINENOS=1 $bin bench_frame_after_install --ignored --nocapture
    /// ```
    #[test]
    #[ignore = "a benchmark; see the doc comment for how to run it"]
    fn bench_frame_after_install() {
        const MAX_FRAMES: usize = 4000;
        const FRAMES_AFTER: usize = 20;
        let _ = env_logger::Builder::new()
            .parse_filters("gitkay=debug")
            .is_test(true)
            .try_init();
        let repo = std::env::var("BENCH_REPO").expect("BENCH_REPO is required");
        let rev = std::env::var("BENCH_REV").expect("BENCH_REV is required");
        let oid = git2::Repository::open(&repo)
            .and_then(|r| Ok(r.revparse_single(&rev)?.peel_to_commit()?.id()))
            .expect("BENCH_REV resolves to a commit in BENCH_REPO");
        let scope = cli::Scope {
            revs: vec![rev],
            ..Default::default()
        };
        let mut h = HeadlessApp::new(&repo, scope);
        h.app.line_numbers = std::env::var("BENCH_LINENOS").is_ok_and(|v| v == "1");
        h.app.wrap = std::env::var("BENCH_WRAP").is_ok_and(|v| v == "1");
        let mut installed_at = None;
        let mut max_after = std::time::Duration::ZERO;
        for n in 0..MAX_FRAMES {
            let started = std::time::Instant::now();
            h.frame();
            let took = started.elapsed();
            let installed = h.app.diff_load.is_none()
                && h.app
                    .current_diff_key
                    .as_ref()
                    .is_some_and(|k| k.oid == oid);
            match installed_at {
                None if installed => {
                    installed_at = Some(n);
                    eprintln!("frame: install+first {took:?}");
                }
                Some(first) if n > first => {
                    max_after = max_after.max(took);
                    if n >= first + FRAMES_AFTER {
                        break;
                    }
                }
                _ => {}
            }
            std::thread::sleep(std::time::Duration::from_millis(16));
        }
        assert!(
            installed_at.is_some(),
            "the diff for {oid} was not installed within {MAX_FRAMES} frames"
        );
        eprintln!("frame: max after {max_after:?}");
        eprintln!("rows {}", h.app.diff_lines.len());
    }
}
