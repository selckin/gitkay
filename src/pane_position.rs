//! The diff pane's **reading position**: where the reader is, where the pane is being
//! asked to go, and the two mappings between the lines everything indexes by and the
//! rows the `ScrollArea` scrolls over.
//!
//! Pure in `pane_loader`'s way — no egui, no `GitkApp`. The diff's rows and files come
//! in as arguments on the events that read them (an anchor captured or resolved, an
//! index resynced), and nothing of the diff is kept here. What is kept:
//!
//! - the **pending target** (`DiffScrollTo`), one-shot: set by whatever navigated,
//!   consumed by the render;
//! - the **anchor**, captured before a same-row rebuild and resolved once the rebuilt
//!   content is in;
//! - each commit's **remembered position**, for the session;
//! - the file sidebar's queued restore, its live offset, and the file it last followed;
//! - the **viewport** the render publishes (`DiffViewport`);
//! - the soft-wrap and side-filter indices, composed into a `diff::RowMap`, which is
//!   only ever built here.
//!
//! Every rule below was a comment at one of `GitkApp`'s call sites, each of which
//! cleared or wrote some of these fields and left the rest to another.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::diff::{
    self, DiffAnchor, DiffLines, FileEntry, LineNoGutter, capture_anchor, file_index_at_line_opt,
    next_file_line, resolve_anchor,
};
use crate::pane_loader::ScrollPlan;

/// Where the diff pane is looking, written by the render's `on_visible` closure and
/// read by everything that acts on the reader's position: the file sidebar's
/// tracking, the scroll anchor, the word-diff and highlight windows, the page keys.
///
/// **Both coordinate systems, deliberately.** Without soft wrapping they are the
/// same number and one field would do; with it a screenful of *visual rows* can be a
/// handful of *logical lines*, and the consumers want different ones. Everything
/// that indexes the diff's lines — every consumer but one — wants lines; only the Space
/// page-scroll, which moves the viewport by half a screen, wants rows. Storing one
/// and deriving the other is what cannot be done: a visual row carries a sub-row
/// index that `row_of_line` cannot recover, so a Space press from inside a
/// screens-tall line would jump back to that line's first row instead of advancing.
///
/// Atomics rather than plain fields because the render writes them from
/// inside closures that hold `&self`. `Relaxed` throughout: each is one frame's
/// observation of a value that moves every frame, and a torn read costs a frame of
/// staleness — which the readers already tolerate, being a frame behind by
/// construction.
#[derive(Default)]
pub struct DiffViewport {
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
    /// lines that are actually there. Every consumer indexes the diff's lines with it,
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

    pub fn top_line(&self) -> usize {
        Self::get(&self.top_line)
    }

    pub fn top_row(&self) -> usize {
        Self::get(&self.top_row)
    }

    pub fn rows(&self) -> usize {
        Self::get(&self.rows)
    }

    pub fn lines(&self) -> usize {
        Self::get(&self.lines)
    }

    /// Publish this frame's position.
    ///
    /// Takes the observation itself rather than four bare `usize`s: this is the one
    /// place the two coordinate systems meet, and `rows`/`lines` mean different things
    /// on either side of the call, so a positional list is exactly where they could be
    /// swapped without a type error.
    pub fn store(&self, v: &VisibleDiff) {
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

/// What the diff render observed about its own viewport this frame, handed to the
/// caller's `on_visible` so it can be published (`DiffViewport`).
///
/// A struct rather than the two loose values it used to be, because soft wrapping
/// makes "the visible rows" two different answers and each consumer wants a
/// specific one. Naming them here is what stops a consumer taking whichever was
/// nearest: `lines` indexes the diff's lines, `rows` measures the screen.
pub struct VisibleDiff {
    /// The logical lines on screen — for the highlight worker's file window.
    pub lines: std::ops::Range<usize>,
    /// The visual row at the top of the viewport, sub-row included.
    pub top_row: usize,
    /// The viewport's height in visual rows — the true screenful even where the
    /// bottom-padding rows clamp the real range short.
    pub rows: usize,
}

/// Where a commit's diff was left: the diff pane's top LINE and the file-list
/// sidebar's scroll offset. Kept per oid in `PanePosition::memory` (session-only)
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
pub enum DiffScrollTo {
    Line(usize),
    Row(usize),
}

impl DiffScrollTo {
    /// As a logical line, for the two read-ahead windows that index the diff's lines.
    pub fn line(self, map: diff::RowMap<'_>) -> usize {
        match self {
            Self::Line(l) => l,
            Self::Row(r) => map.line_of_row(r).0,
        }
    }

    /// As a visual row, which is what the `ScrollArea`'s offset is measured in.
    pub fn row(self, map: diff::RowMap<'_>) -> usize {
        match self {
            Self::Line(l) => map.row_of_line(l),
            Self::Row(r) => r,
        }
    }
}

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
/// covered by `content_replaced` and `relaid` dropping the index outright.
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

/// The diff pane's reading position and everything that moves it. See the module doc.
pub struct PanePosition {
    /// Where the diff pane is being asked to scroll, one-shot: set by whatever
    /// navigated, consumed by the render. See `DiffScrollTo` for why it is not simply
    /// a row.
    target: Option<DiffScrollTo>,
    /// Where the diff pane was reading when a same-oid rebuild was dispatched:
    /// captured by `select` from the content still on screen, and consumed by
    /// `installed` once the rebuilt content is in.
    ///
    /// Tagged with the oid it was measured against, and `installed` drops a mismatched
    /// anchor instead of resolving it against the wrong diff's lines. The tag is
    /// load-bearing, not belt-and-braces: the selection can move without a `select`
    /// at all (`jump_to_current_match_deferred` selects on a search keystroke and
    /// defers the diff load), and the pane loader deliberately lets a result for the
    /// selected row install even under a stale epoch — so a different commit's install,
    /// landing while this one's anchored load is still in flight, can consume the
    /// anchor measured for this commit before it ever resolves. A load always installs
    /// under its own oid; it is the *consumption*, not the installation, that crosses
    /// commits.
    anchor: Option<(git2::Oid, DiffAnchor)>,
    /// Per-commit positions, remembered for the session so re-selecting a commit
    /// reopens the diff and file list where they were left (an unvisited commit opens
    /// at the top). Saved by `stash` when a displayed diff is replaced; queued for
    /// restore by `select`.
    memory: HashMap<git2::Oid, ScrollMemory>,
    /// Where the content on screen was about to open when it was installed — its
    /// pending target as a line — until a frame draws it. `stash` prefers it to the
    /// viewport, which `content_replaced` reset to the top and only a drawn frame
    /// corrects: a diff replaced before the render ever reached it (installed by a
    /// drain, then replaced by a cache hit the same frame's input selected) is otherwise
    /// remembered at a top it never showed, losing the position it was restored to.
    landing: Option<usize>,
    /// One-shot file-list restore target — the sidebar's `target`: set on selection,
    /// handed to the sidebar once no diff load is in flight (mid-load the sidebar still
    /// shows the outgoing diff).
    sidebar_restore: Option<f32>,
    /// The sidebar's live scroll offset, recorded each frame it renders — what `stash`
    /// saves for the outgoing commit.
    sidebar_offset: f32,
    /// The file the sidebar has already followed the diff to, so the follow fires on
    /// the frame the diff crosses a file boundary and on no other. See
    /// `follow_tracked_file` for why it is written even on the frames that do not
    /// scroll.
    tracked_file: Option<usize>,
    /// Where the diff pane is, in both coordinate systems — written by the render each
    /// frame, read on the next one.
    viewport: Arc<DiffViewport>,
    /// Where each line sits in visual-row space, for the width the pane last had.
    /// Measured lazily by `frame` — the first frame that draws a wrapped pane — and
    /// dropped wherever the content, the width or the gutter moves. `None` with soft
    /// wrap off, which is the identity mapping.
    wrap: Option<diff::WrapIndex>,
    /// Where each line sits in view-row space under the side filter, over `wrap`.
    /// Measured lazily and dropped wherever the content, the mode or the wrapping
    /// moves, exactly as `wrap` is. `None` in `Both`, which is the identity mapping.
    sides: Option<diff::SideIndex>,
}

/// What the file sidebar is told this frame.
pub struct SidebarPosition {
    /// A remembered offset to restore, now that the sidebar shows the diff it was
    /// queued for.
    pub restore: Option<f32>,
    /// The file the diff is scrolled into (`None` in the commit header) — where the pane
    /// is ABOUT to be, see `top_line`.
    pub current_file: Option<usize>,
    /// Whether to scroll the sidebar to keep `current_file` in view — see
    /// `follow_tracked_file`.
    pub follow: bool,
}

impl PanePosition {
    pub fn new() -> Self {
        Self {
            target: None,
            anchor: None,
            landing: None,
            memory: HashMap::new(),
            sidebar_restore: None,
            sidebar_offset: 0.0,
            tracked_file: None,
            viewport: Arc::new(DiffViewport::default()),
            wrap: None,
            sides: None,
        }
    }

    /// The pending anchor, whichever row it was captured for — the foreground pre-highlight
    /// colours the rows around it first.
    pub fn anchor(&self) -> Option<&DiffAnchor> {
        self.anchor.as_ref().map(|(_, a)| a)
    }

    /// The viewport the render publishes into, and everything else reads.
    pub const fn viewport(&self) -> &Arc<DiffViewport> {
        &self.viewport
    }

    /// The side index, if the pane is filtered — for the toolbar, which says when the
    /// filter had to give up (`SideIndex::active`).
    pub const fn sides(&self) -> Option<&diff::SideIndex> {
        self.sides.as_ref()
    }

    /// The pane's row↔line mapping as it stands, over a diff of `lines` lines: soft
    /// wrapping and the side filter composed (`diff::RowMap`).
    ///
    /// Built per use rather than cached, being two borrows and a `usize` — and the two
    /// indices it reads are resynced by `frame`, so a cached copy would be a third thing
    /// to keep in step with them. Built nowhere else, so nothing can compose the two
    /// halves its own way.
    pub const fn row_map(&self, lines: usize) -> diff::RowMap<'_> {
        diff::RowMap::new(lines, self.wrap.as_ref(), self.sides.as_ref())
    }

    /// The pending target as a line, for the word-diff window.
    pub fn pending_line(&self, lines: usize) -> Option<usize> {
        self.target.map(|t| t.line(self.row_map(lines)))
    }

    /// The diff pane's top LINE as of the end of this frame: a pending target where one
    /// is due, else the live viewport.
    ///
    /// The viewport is a frame behind by construction — the render writes it — and
    /// `content_replaced` resets it to the top, so on the frame a restore or an anchor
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
    pub fn top_line(&self, honour_pending: bool, lines: usize) -> usize {
        self.target
            .filter(|_| honour_pending)
            .map_or_else(|| self.viewport.top_line(), |t| t.line(self.row_map(lines)))
    }

    /// A selection was resolved by the pane loader — `load` is the row to load and how
    /// to scroll for it, `None` when it is already on screen or nothing is selected.
    ///
    /// Every answer drops the pending targets and the anchor. Already on screen: a
    /// restore queued for an abandoned navigation would fire against this diff once
    /// the wait clears and yank it to the OTHER commit's remembered position, and a
    /// pending anchor was measured against content that is not being replaced — so the
    /// reader keeps their live position. A new diff: a same-frame PageUp/Down queued
    /// against the outgoing diff, or a superseded selection's restore.
    ///
    /// Then, for a load: on a COMMIT SWITCH the remembered position is right, and an
    /// unvisited commit opens at the top; the targets survive an in-flight load (the
    /// render does not consume them mid-load), so they apply once the new content
    /// lands. On a SAME-OID REBUILD the egui offsets are untouched, which used to be
    /// treated as good enough — but every setting in the toolbar reshapes the content
    /// under that fixed row offset, so the anchor records where the reader actually is,
    /// to be resolved after the rebuild. `lines` and `files` are the content on screen.
    ///
    /// **Called before anything installs the incoming diff** — the synchronous
    /// cache-hit install resolves the anchor in the same call, so a capture after it
    /// would resolve a stale or absent one.
    pub fn select(
        &mut self,
        load: Option<(git2::Oid, ScrollPlan)>,
        lines: &DiffLines,
        files: &[FileEntry],
    ) {
        self.target = None;
        self.sidebar_restore = None;
        self.anchor = None;
        match load {
            None => {}
            Some((oid, ScrollPlan::Restore)) => {
                let mem = self.memory.get(&oid);
                self.target = Some(DiffScrollTo::Line(mem.map_or(0, |m| m.diff_row)));
                self.sidebar_restore = Some(mem.map_or(0.0, |m| m.file_list_y));
            }
            Some((oid, ScrollPlan::Anchor)) => {
                // Safe even while the pane shows the "Loading diff…" placeholder: the
                // render's closure does not run then, so the viewport keeps its last
                // real value and `lines` is still the outgoing content — the two stay
                // mutually consistent, which is all the anchor needs. Unconditional on
                // every same-oid call, and consumption clears it, so rapid clicking
                // needs no epoch of its own: each capture reads what is genuinely on
                // screen at that moment, and a superseded load's anchor is simply
                // replaced. Lines, not visual rows, on both counts: the anchor indexes
                // the diff's lines, and under soft wrapping a screenful of rows can be
                // a handful of lines — a centre taken half a screen of ROWS below the
                // top line would land past the end of the diff.
                self.anchor = capture_anchor(
                    lines,
                    files,
                    self.viewport.top_line(),
                    self.viewport.lines(),
                )
                .map(|a| (oid, a));
            }
        }
    }

    /// Remember where the diff on screen, `oid`'s, was left — its top line and the
    /// sidebar's offset — so re-selecting that commit restores both. Called as that
    /// diff is replaced, before `content_replaced`.
    ///
    /// Keyed by oid alone: a settings change reshapes the content, but the remembered
    /// line then just clamps to the new length.
    pub fn stash(&mut self, oid: git2::Oid) {
        self.memory.insert(
            oid,
            ScrollMemory {
                // A LINE, which is what makes the memory survive a width change: a
                // visual row means nothing once the pane has been re-wrapped.
                diff_row: self.landing.unwrap_or_else(|| self.viewport.top_line()),
                file_list_y: self.sidebar_offset,
            },
        );
    }

    /// The pane's content was replaced by another diff.
    ///
    /// Both indices name lines by INDEX, and `WrapIndex::covers` / `SideIndex::covers`
    /// cannot see a different diff of the same line count, so they go here rather than
    /// being trusted to notice. The viewport goes back to the top, since the render's
    /// closure has not run for the new content yet.
    pub fn content_replaced(&mut self) {
        self.wrap = None;
        self.sides = None;
        self.landing = None;
        self.viewport.reset_top();
    }

    /// `oid`'s diff is now on screen, as `lines` and `files`.
    ///
    /// A same-oid rebuild's anchor resolves against it; an anchor left over from
    /// another diff is dropped instead (see `anchor`). The target is written only when
    /// an anchor resolved: a commit switch queued its restore before the content
    /// arrived, and the render keeps it across the load. The remembered position is
    /// patched too — `stash` saved the pre-rebuild line, in coordinates that no longer
    /// mean anything.
    pub fn installed(&mut self, oid: git2::Oid, lines: &DiffLines, files: &[FileEntry]) {
        if let Some((anchored, anchor)) = self.anchor.take()
            && anchored == oid
        {
            let row = resolve_anchor(&anchor, lines, files);
            self.target = Some(DiffScrollTo::Line(row));
            if let Some(mem) = self.memory.get_mut(&oid) {
                mem.diff_row = row;
            }
        }
        // Where this content opens, until a frame draws it (see `landing`). The indices
        // were dropped with the outgoing content, so the map is the identity here and a
        // `Row` target — none is queued by anything but Space — reads as its line.
        self.landing = self.target.map(|t| t.line(self.row_map(lines.len())));
    }

    /// The install kept the identical diff already on screen: the anchor was measured
    /// against content that is not being replaced.
    pub fn kept(&mut self) {
        self.anchor = None;
    }

    /// The content on screen was re-laid in another file order (`diff::order_files`).
    ///
    /// The indices name lines by INDEX: the permutation moves a 5,000-byte line to
    /// where a 40-byte one was, and a hidden run to where a visible line was, while
    /// leaving the line count untouched — which is exactly what `covers` compares. The
    /// next `frame` rebuilds them.
    pub fn relaid(&mut self) {
        self.wrap = None;
        self.sides = None;
    }

    /// Scroll the pane to `line` — a file clicked in the sidebar, which is the caller's
    /// to refuse while a load is in flight (the click is in the outgoing diff's lines).
    pub const fn jump(&mut self, line: usize) {
        self.target = Some(DiffScrollTo::Line(line));
    }

    /// Page Down / Page Up: the next or previous file's first line. Skipped when a target
    /// is already pending — a commit switch's restore queued this frame, which the new
    /// diff should still open at.
    ///
    /// Stepped from the live top: the diff's bottom padding lets any file scroll to the
    /// top, so the viewport always reflects a reachable position (no clamp to work
    /// around) and a manual scroll is honoured.
    pub fn page_file(&mut self, forward: bool, starts: &[(usize, usize)]) {
        if self.target.is_some() {
            return;
        }
        if let Some(line) = next_file_line(starts, self.viewport.top_line(), forward) {
            self.target = Some(DiffScrollTo::Line(line));
        }
    }

    /// Space / Shift+Space: half a screen down or up, over a diff of `lines` lines.
    /// Skipped while a target is pending, as `page_file` is.
    ///
    /// The one movement measured in SCREENFULS rather than in content, so the only one
    /// stated in visual rows: with wrapping on, half a screen can be half of one line.
    /// See `DiffScrollTo`. Half rather than whole — enough to advance, little enough to
    /// keep context.
    pub fn page_screen(&mut self, forward: bool, lines: usize) {
        if self.target.is_some() || lines == 0 {
            return;
        }
        let top = self.viewport.top_row();
        let page = (self.viewport.rows() / 2).max(1);
        let last = self.row_map(lines).total_rows();
        let new_top = if forward {
            (top + page).min(last)
        } else {
            top.saturating_sub(page)
        };
        self.target = Some(DiffScrollTo::Row(new_top));
    }

    /// The render's question, once a frame: bring both indices into line with the
    /// content and the pane's shape, and say where to scroll.
    ///
    /// A pending target wins; failing that, a mapping that moved holds the reader's
    /// place. Re-wrapping moves every visual row below the first line that broke
    /// differently, and a side change moves every row below the first hidden run, so
    /// without the pin dragging the window edge — or picking a side — scrolls the pane
    /// out from under whoever did it. The viewport's top line is a frame behind, which
    /// is exactly right: it is the pre-change position, and a line the new mode HIDES
    /// resolves to where it used to sit. Why `loading` suppresses only half of that is
    /// stated at `diff_scroll_target`.
    pub fn frame(
        &mut self,
        lines: &DiffLines,
        wrap: bool,
        cols: usize,
        gutter: LineNoGutter,
        side: diff::DiffSide,
        loading: bool,
    ) -> Option<DiffScrollTo> {
        let rewrapped = resync_wrap_index(&mut self.wrap, wrap, lines, cols, gutter);
        // The side filter sits on top of that mapping, and notices a re-wrap itself:
        // it is handed the wrap index, whose `WrapKey` its own `covers` compares.
        // `moved` is the two reports together — a bitwise `|`, since both resyncs must
        // RUN, the second having to rebuild on a re-wrap the first has already
        // reported.
        // The content on screen is drawn this frame, so the viewport is the truth from
        // here on — whether or not a target fires.
        self.landing = None;
        let moved = rewrapped | resync_side_index(&mut self.sides, side, lines, self.wrap.as_ref());
        diff_scroll_target(&mut self.target, loading, moved, self.viewport.top_line())
    }

    /// The file sidebar's question, once a frame, over a diff of `lines` lines whose
    /// files start at `starts`.
    ///
    /// The restore is handed over only once the sidebar shows the diff it was queued
    /// for — never mid-load, when the rows on screen still belong to the outgoing diff.
    /// The current file is read where the pane is ABOUT to be, except mid-load, where
    /// the pending target names the incoming diff and these rows are the outgoing one's
    /// (see `top_line`). And the follow is suppressed while a restore lands or a load
    /// runs, the position not being its to choose then — but advances all the same.
    pub fn sidebar(
        &mut self,
        loading: bool,
        starts: &[(usize, usize)],
        lines: usize,
    ) -> SidebarPosition {
        let restore = if loading {
            None
        } else {
            self.sidebar_restore.take()
        };
        let current_file = file_index_at_line_opt(starts, self.top_line(!loading, lines));
        let follow = follow_tracked_file(
            &mut self.tracked_file,
            current_file,
            restore.is_some() || loading,
        );
        SidebarPosition {
            restore,
            current_file,
            follow,
        }
    }

    /// The sidebar's live offset after this frame's scroll — what `stash` remembers.
    pub const fn sidebar_offset(&mut self, y: f32) {
        self.sidebar_offset = y;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::{DiffLine, DiffSide, LineKind};
    use crate::test_repo::file_entry;
    use std::num::NonZeroU32;

    fn oid(n: u8) -> git2::Oid {
        git2::Oid::from_bytes(&[n; 20]).unwrap()
    }

    /// The commit most tests read.
    fn a() -> git2::Oid {
        oid(1)
    }

    /// A diff of one header row and then, per file, its name row, a hunk header and
    /// `body` numbered context rows — `skew` extra rows at the top of each body, so a
    /// rebuild under a wider context can be stood in for. The files' first lines come
    /// back as `starts`, the shape `diff::file_line_starts` gives.
    fn diff(
        files: &[&str],
        body: u32,
        skew: u32,
    ) -> (DiffLines, Vec<FileEntry>, Vec<(usize, usize)>) {
        let mut lines = vec![DiffLine::new("commit abc", LineKind::Meta)];
        let mut entries = Vec::new();
        let mut starts = Vec::new();
        for (i, f) in files.iter().enumerate() {
            starts.push((lines.len(), i));
            entries.push(file_entry(f, Some(lines.len())));
            lines.push(DiffLine::new(
                format!("diff --git a/{f} b/{f}"),
                LineKind::FileName,
            ));
            lines.push(DiffLine::new("@@ -1 +1 @@", LineKind::Hunk));
            for _ in 0..skew {
                lines.push(DiffLine::new("+new", LineKind::Add));
            }
            for n in 1..=body {
                let n = NonZeroU32::new(n);
                lines.push(DiffLine::with_linenos(" x", LineKind::Context, n, n));
            }
        }
        (DiffLines::from(lines), entries, starts)
    }

    /// What the render would publish with the pane's top on `line`, unwrapped.
    fn scrolled_to(pos: &PanePosition, line: usize) {
        pos.viewport().store(&VisibleDiff {
            lines: line..line + 1,
            top_row: line,
            rows: 1,
        });
    }

    /// One settled frame, no wrapping, no filter.
    fn frame(pos: &mut PanePosition, lines: &DiffLines) -> Option<DiffScrollTo> {
        pos.frame(
            lines,
            false,
            80,
            LineNoGutter::default(),
            DiffSide::Both,
            false,
        )
    }

    /// A commit switch reopens both panes where that commit was left, and a commit
    /// never visited at the top.
    #[test]
    fn a_switch_restores_both_panes_from_memory_and_an_unvisited_commit_opens_at_the_top() {
        let (lines, files, starts) = diff(&["a.txt"], 60, 0);
        let mut pos = PanePosition::new();

        pos.select(Some((a(), ScrollPlan::Restore)), &lines, &files);
        assert_eq!(frame(&mut pos, &lines), Some(DiffScrollTo::Line(0)));
        assert_eq!(pos.sidebar(false, &starts, lines.len()).restore, Some(0.0));

        // Read down to line 30, sidebar scrolled 120pt, then leave for B.
        scrolled_to(&pos, 30);
        pos.sidebar_offset(120.0);
        pos.select(Some((oid(2), ScrollPlan::Restore)), &lines, &files);
        pos.stash(a());
        pos.content_replaced();
        assert_eq!(
            frame(&mut pos, &lines),
            Some(DiffScrollTo::Line(0)),
            "B is unvisited"
        );

        // Back to A: both panes where they were.
        pos.select(Some((a(), ScrollPlan::Restore)), &lines, &files);
        pos.stash(oid(2));
        pos.content_replaced();
        assert_eq!(frame(&mut pos, &lines), Some(DiffScrollTo::Line(30)));
        assert_eq!(
            pos.sidebar(false, &starts, lines.len()).restore,
            Some(120.0)
        );
        // One-shot, both of them.
        assert_eq!(frame(&mut pos, &lines), None);
        assert_eq!(pos.sidebar(false, &starts, lines.len()).restore, None);
    }

    /// A diff replaced before it was ever drawn is remembered where it was about to
    /// open, not at the top the install reset the viewport to.
    ///
    /// The shape: B is installed with its restore pending, and in the same frame — the
    /// drains run before the input does — an arrow key selects C, which is a cache hit
    /// and installs at once. B never reached the render, so the viewport still says
    /// line 0, and stashing that overwrote B's remembered line with the top.
    #[test]
    fn a_diff_replaced_before_it_was_drawn_keeps_its_remembered_position() {
        let (lines, files, _) = diff(&["a.txt"], 60, 0);
        let (b, c) = (oid(2), oid(3));
        let mut pos = PanePosition::new();
        // B was read down to line 40 earlier.
        scrolled_to(&pos, 40);
        pos.stash(b);

        // B selected and installed, its restore pending…
        pos.select(Some((b, ScrollPlan::Restore)), &lines, &files);
        pos.stash(a());
        pos.content_replaced();
        pos.installed(b, &lines, &files);
        // …and replaced by C in the same frame, before any render.
        pos.select(Some((c, ScrollPlan::Restore)), &lines, &files);
        pos.stash(b);
        pos.content_replaced();
        pos.installed(c, &lines, &files);
        assert_eq!(
            frame(&mut pos, &lines),
            Some(DiffScrollTo::Line(0)),
            "C is unvisited"
        );

        // Back to B: where it was left, not the top it never showed — and this time it
        // is drawn there, after which the viewport is the truth again: scrolled on to
        // 12, B is left at 12.
        pos.select(Some((b, ScrollPlan::Restore)), &lines, &files);
        pos.stash(c);
        pos.content_replaced();
        pos.installed(b, &lines, &files);
        assert_eq!(frame(&mut pos, &lines), Some(DiffScrollTo::Line(40)));
        scrolled_to(&pos, 12);
        pos.select(Some((c, ScrollPlan::Restore)), &lines, &files);
        pos.stash(b);
        pos.select(Some((b, ScrollPlan::Restore)), &lines, &files);
        assert_eq!(frame(&mut pos, &lines), Some(DiffScrollTo::Line(12)));
    }

    /// A same-row rebuild keeps the reader on the line they were reading, though the
    /// rebuilt diff put it at another index — and the remembered position moves with
    /// it, since the one saved as the old content went is in coordinates that are gone.
    #[test]
    fn a_rebuild_anchors_the_reader_and_moves_the_remembered_position_with_them() {
        let (before, files, _) = diff(&["a.txt"], 60, 0);
        let (after, files_after, _) = diff(&["a.txt"], 60, 3);
        let mut pos = PanePosition::new();
        scrolled_to(&pos, 20);

        pos.select(Some((a(), ScrollPlan::Anchor)), &before, &files);
        pos.stash(a());
        pos.content_replaced();
        pos.installed(a(), &after, &files_after);
        assert_eq!(frame(&mut pos, &after), Some(DiffScrollTo::Line(23)));

        // The memory says 23 too, not the 20 the stash saw.
        pos.select(Some((oid(2), ScrollPlan::Restore)), &after, &files_after);
        pos.select(Some((a(), ScrollPlan::Restore)), &after, &files_after);
        assert_eq!(frame(&mut pos, &after), Some(DiffScrollTo::Line(23)));
    }

    /// An anchor resolves only against the row it was measured on, and only once.
    #[test]
    fn an_anchor_is_dropped_by_another_rows_install_and_by_a_kept_one() {
        let (before, files, _) = diff(&["a.txt"], 60, 0);
        let (after, files_after, _) = diff(&["a.txt"], 60, 3);
        let mut pos = PanePosition::new();
        scrolled_to(&pos, 20);

        // Another row's install consumes it without resolving it…
        pos.select(Some((a(), ScrollPlan::Anchor)), &before, &files);
        pos.installed(oid(2), &after, &files_after);
        assert_eq!(frame(&mut pos, &after), None);
        // …so A's own install, arriving after, has nothing to resolve.
        pos.installed(a(), &after, &files_after);
        assert_eq!(frame(&mut pos, &after), None);

        // Kept: the content it was measured on stays, and so does the reader.
        pos.select(Some((a(), ScrollPlan::Anchor)), &before, &files);
        assert!(pos.anchor().is_some());
        pos.kept();
        assert!(pos.anchor().is_none());
        pos.installed(a(), &after, &files_after);
        assert_eq!(frame(&mut pos, &after), None);
    }

    /// Whatever a selection answers, targets queued before it are not for what comes
    /// next — a restore for an abandoned navigation would yank the diff to another
    /// commit's position.
    #[test]
    fn every_selection_drops_the_pending_targets() {
        let (lines, files, starts) = diff(&["a.txt"], 60, 0);
        let mut pos = PanePosition::new();

        pos.jump(7);
        pos.select(None, &lines, &files);
        assert_eq!(frame(&mut pos, &lines), None);

        pos.select(Some((a(), ScrollPlan::Restore)), &lines, &files);
        scrolled_to(&pos, 9);
        pos.select(Some((a(), ScrollPlan::Anchor)), &lines, &files);
        pos.select(None, &lines, &files);
        assert_eq!(frame(&mut pos, &lines), None);
        assert_eq!(pos.sidebar(false, &starts, lines.len()).restore, None);
        assert!(pos.anchor().is_none());
    }

    /// The sidebar's half of a restore: held back while the load runs (the rows on
    /// screen are still the outgoing diff's), handed over once it lands, and the follow
    /// quiet on that frame though it records where the pane is about to be — so the
    /// next frame does not scroll the restore away.
    #[test]
    fn the_sidebar_restore_waits_for_the_load_and_the_follow_does_not_undo_it() {
        let (lines, files, starts) = diff(&["a.txt", "b.txt"], 30, 0);
        let second = starts[1].0;
        let mut pos = PanePosition::new();
        scrolled_to(&pos, second + 5);
        pos.sidebar_offset(50.0);
        pos.select(Some((oid(2), ScrollPlan::Restore)), &lines, &files);
        pos.stash(a());
        pos.content_replaced();

        pos.select(Some((a(), ScrollPlan::Restore)), &lines, &files);
        // Loading: no restore, the live (outgoing) position, no follow.
        let s = pos.sidebar(true, &starts, lines.len());
        assert_eq!((s.restore, s.current_file, s.follow), (None, None, false));
        // Landed: the restore, the file the pane is ABOUT to show, still no follow.
        let s = pos.sidebar(false, &starts, lines.len());
        assert_eq!(
            (s.restore, s.current_file, s.follow),
            (Some(50.0), Some(1), false)
        );
        // The next frame is quiet: that file was already accounted for.
        assert!(!pos.sidebar(false, &starts, lines.len()).follow);
    }

    /// The page keys never overrule a target already queued — a commit switch's restore
    /// this frame wins — and move from the live position otherwise.
    #[test]
    fn the_page_keys_wait_for_a_pending_target() {
        let (lines, _, starts) = diff(&["a.txt", "b.txt"], 30, 0);
        let mut pos = PanePosition::new();
        pos.viewport().store(&VisibleDiff {
            lines: 0..10,
            top_row: 0,
            rows: 10,
        });

        pos.jump(7);
        pos.page_file(true, &starts);
        pos.page_screen(true, lines.len());
        assert_eq!(frame(&mut pos, &lines), Some(DiffScrollTo::Line(7)));

        pos.page_file(true, &starts);
        assert_eq!(
            frame(&mut pos, &lines),
            Some(DiffScrollTo::Line(starts[0].0))
        );
        pos.page_screen(true, lines.len());
        assert_eq!(frame(&mut pos, &lines), Some(DiffScrollTo::Row(5)));
        // Nothing to page over.
        pos.page_screen(true, 0);
        assert_eq!(frame(&mut pos, &lines), None);
    }

    /// Replacing or re-laying the content forces both indices to be rebuilt, and the
    /// rebuild holds the reader's line like any other move of the mapping: two diffs of
    /// one line count, or one diff in two file orders, are what `covers` cannot see.
    #[test]
    fn replaced_or_relaid_content_rebuilds_the_row_map_and_pins_the_reader() {
        let (lines, _, _) = diff(&["a.txt", "b.txt"], 30, 1);
        let mut pos = PanePosition::new();
        let frame = |pos: &mut PanePosition| {
            pos.frame(
                &lines,
                true,
                4,
                LineNoGutter::default(),
                DiffSide::Old,
                false,
            )
        };
        scrolled_to(&pos, 12);
        assert_eq!(frame(&mut pos), Some(DiffScrollTo::Line(12)), "first build");
        assert_eq!(frame(&mut pos), None, "settled");
        assert!(pos.sides().is_some());

        pos.relaid();
        assert!(pos.sides().is_none());
        assert_eq!(frame(&mut pos), Some(DiffScrollTo::Line(12)));
        assert_eq!(frame(&mut pos), None);

        pos.content_replaced();
        assert!(pos.sides().is_none());
        assert_eq!(pos.viewport().top_line(), 0, "back at the top");
        assert_eq!(frame(&mut pos), Some(DiffScrollTo::Line(0)));
        assert_eq!(frame(&mut pos), None);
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
}
