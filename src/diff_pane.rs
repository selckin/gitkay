//! The **diff pane**'s state, joined: the shown diff (`ShownDiff`), the reading
//! position over it (`PanePosition`) and its colour pass (`PaneColour`). The app holds
//! the three only inside `DiffPane`, and `DiffPane` lends no `&mut` to any of the three modules
//! (`colour_parts()` lends only `&mut RowSpans`).
//!
//! The three were always driven together, and only `GitkApp` joined them: a content
//! change was a three-call fan-out written at two sites, a stash a pair, and about ten
//! position and colour calls took the shown diff's rows, files or line starts as
//! arguments. Which rows they were handed was a CALLER rule — `PanePosition::select`
//! must read the outgoing rows, `PanePosition::installed` the incoming ones — kept
//! only by where each call sat relative to `ShownDiff::replace`. Here every joined
//! event reads the pane's OWN rows as they stand when it is told, so the rows cannot
//! be the wrong ones; what is left to the caller is only WHEN it tells it (`select`
//! before the install, `installed` after it).
//!
//! Pure in the three modules' way: no egui, no repository, no thread. Nothing is
//! freed here — `ShownDiff` hands everything it replaces to `reaper::dispose`, and
//! `take_for_stash` hands the outgoing diff back to the app, whose cache it goes to.
//!
//! Every event is a method here: one that crosses modules is joined, and a
//! single-module event (spans landing, a pass's end, the band, a jump, a kept install)
//! is forwarded one by one. The read-only accessors hand out `&` alone; the only
//! things that move through them are the ones built to — the viewport and priority
//! window the render publishes into, and the colour generation's `Epoch`.

use std::ops::Range;

use crate::SpanSettings;
use crate::config::FileListLayout;
use crate::diff::{DiffData, DiffLines, DiffSide, FileEntry, LineNoGutter, RowMap, RowSpans};
use crate::highlight::{DiffPalette, Span};
use crate::pane_colour::{Band, Begin, PaneColour};
use crate::pane_loader::ScrollPlan;
use crate::pane_position::{DiffScrollTo, PanePosition, SidebarPosition};
use crate::shown_diff::ShownDiff;

/// The diff pane's state — see the module doc.
pub struct DiffPane {
    /// The diff on screen and the file list laid out from it. The rows are SHARED with
    /// the highlight worker rather than owned, so handing it a diff costs two refcount
    /// bumps rather than a copy of every row (12.0s on the frame loop, at 76.5M lines).
    shown: ShownDiff,
    /// The reading position: the pending scroll target, the anchor, each commit's
    /// remembered position, the sidebar's, the viewport and the row map.
    position: PanePosition,
    /// The colouring: the colour pass, settling, the highlighter, and whether the
    /// prefetch band may warm.
    colour: PaneColour,
}

impl DiffPane {
    /// An empty pane, colouring per `colour`.
    pub fn new(colour: PaneColour) -> Self {
        Self {
            shown: ShownDiff::default(),
            position: PanePosition::new(),
            colour,
        }
    }

    /// The shown diff — what the render and the drains read. Nothing behind it
    /// mutates through `&self`.
    pub const fn shown(&self) -> &ShownDiff {
        &self.shown
    }

    /// The reading position — the anchor, the side index, and the viewport, whose
    /// atomics the render publishes into (`DiffViewport::store`) by design.
    pub const fn position(&self) -> &PanePosition {
        &self.position
    }

    /// The colour state — the palette, the job highlighter, and two values that move
    /// through `&self` by design: the generation (an `Epoch` the highlight job clones
    /// and only compares) and the priority window the render publishes into.
    pub const fn colour(&self) -> &PaneColour {
        &self.colour
    }

    // ── Single-module events, forwarded one by one: no `&mut` to any of the three
    // leaves this type, so no joined event can be bypassed.

    /// Fill word-diff emphasis for the rows in `window` (`ShownDiff::fill_emphasis`).
    pub fn fill_emphasis(&mut self, window: Range<usize>) {
        self.shown.fill_emphasis(window);
    }

    /// What a colour pass run on the frame loop reads and writes (`ShownDiff::colour_parts`).
    pub fn colour_parts(&mut self) -> (&DiffLines, &mut RowSpans, &[FileEntry]) {
        self.shown.colour_parts()
    }

    /// Record one row's syntax spans from a highlight batch (`ShownDiff::set_spans`).
    pub fn set_spans(&mut self, row: usize, spans: Vec<Span>) {
        self.shown.set_spans(row, spans);
    }

    /// Abandon the shown diff without freeing it, at exit (`ShownDiff::abandon`).
    pub fn abandon(&mut self) {
        self.shown.abandon();
    }

    /// The install kept the identical diff on screen: drop the anchor (`PanePosition::kept`).
    pub fn kept(&mut self) {
        self.position.kept();
    }

    /// Scroll the pane to `line`, a file clicked in the sidebar (`PanePosition::jump`).
    pub const fn jump(&mut self, line: usize) {
        self.position.jump(line);
    }

    /// Record the sidebar's live offset after this frame's scroll (`PanePosition::sidebar_offset`).
    pub const fn sidebar_offset(&mut self, y: f32) {
        self.position.sidebar_offset(y);
    }

    /// A diff was installed, kept or replaced: unsettled until `begin_colour` looks
    /// (`PaneColour::installed`).
    pub const fn colour_installed(&mut self) {
        self.colour.installed();
    }

    /// The pass `begin_colour` handed out ran on the frame loop (`PaneColour::ran_inline`).
    pub fn ran_inline(&mut self) {
        self.colour.ran_inline();
    }

    /// A colour pass of `generation` ended, however it ended (`PaneColour::pass_ended`).
    pub fn pass_ended(&mut self, generation: u64) {
        self.colour.pass_ended(generation);
    }

    /// May the prefetch band be warmed now? (`PaneColour::band`).
    pub fn band(
        &mut self,
        view: &Range<usize>,
        awaiting_first_diff: bool,
        has_selection: bool,
    ) -> Option<Band> {
        self.colour.band(view, awaiting_first_diff, has_selection)
    }

    /// Install a highlighter as the prewarm would (`PaneColour::set_highlighter`).
    #[cfg(test)]
    pub fn set_highlighter(&mut self, hl: std::sync::Arc<crate::highlight::Highlighter>) {
        self.colour.set_highlighter(hl);
    }

    // ── Joined events.

    /// Show `data`, laid out per `layout`: the row map's two indices go and the
    /// viewport is back at the top (`PanePosition::content_replaced`), the diff is
    /// swapped in and laid out with the outgoing one freed off this thread
    /// (`ShownDiff::replace`), and every colour pass in flight is superseded
    /// (`PaneColour::content_changed`). Whichever diff it is — its key — the pane
    /// loader has already recorded.
    pub fn replace(&mut self, data: DiffData, layout: FileListLayout) {
        self.position.content_replaced();
        self.shown.replace(data, layout);
        self.colour.content_changed();
    }

    /// Lay the shown diff out again under `layout` — the `[diff] file_list` setting
    /// changed and nothing else. Only a re-lay that MOVES rows is passed on: a
    /// highlight pass names its results by row index (`PaneColour::content_changed`),
    /// and the row map names lines by index (`PanePosition::relaid`).
    pub fn relay(&mut self, layout: FileListLayout) {
        if self.shown.relay(layout) {
            self.colour.content_changed();
            self.position.relaid();
        }
    }

    /// Hand the shown diff back whole for the cache — spans included, so a revisit
    /// restores its colour — leaving the pane empty, and remember where `oid`'s diff
    /// was left so re-selecting it restores both panes (`PanePosition::stash`, read
    /// before the take empties the pane).
    #[must_use = "the outgoing diff goes to the cache or to the drop thread"]
    pub fn take_for_stash(&mut self, oid: git2::Oid) -> DiffData {
        self.position.stash(oid);
        self.shown.take()
    }

    /// A selection was resolved by the pane loader (`PanePosition::select`). A
    /// same-oid rebuild's anchor is captured from the rows on screen NOW — the
    /// outgoing diff — so this is told before anything installs the incoming one: the
    /// synchronous cache-hit install resolves the anchor in the same call.
    pub fn select(&mut self, load: Option<(git2::Oid, ScrollPlan)>) {
        self.position
            .select(load, self.shown.lines(), self.shown.files());
    }

    /// `oid`'s diff is now on screen (`PanePosition::installed`): a same-oid
    /// rebuild's anchor resolves against the rows on screen NOW — the incoming diff —
    /// so this is told after `replace`.
    pub fn installed(&mut self, oid: git2::Oid) {
        self.position
            .installed(oid, self.shown.lines(), self.shown.files());
    }

    /// The pane's row↔line mapping as it stands (`PanePosition::row_map`).
    pub fn row_map(&self) -> RowMap<'_> {
        self.position.row_map(self.shown.lines().len())
    }

    /// The pending target as a line, for the word-diff window
    /// (`PanePosition::pending_line`).
    pub fn pending_line(&self) -> Option<usize> {
        self.position.pending_line(self.shown.lines().len())
    }

    /// The pane's top LINE as of the end of this frame (`PanePosition::top_line`).
    pub fn top_line(&self, honour_pending: bool) -> usize {
        self.position
            .top_line(honour_pending, self.shown.lines().len())
    }

    /// Page Down / Page Up: the next or previous file (`PanePosition::page_file`).
    pub fn page_file(&mut self, forward: bool) {
        self.position.page_file(forward, self.shown.line_starts());
    }

    /// Space / Shift+Space: half a screen (`PanePosition::page_screen`).
    pub fn page_screen(&mut self, forward: bool) {
        self.position.page_screen(forward, self.shown.lines().len());
    }

    /// The render's question, once a frame: resync the row map to the shown rows and
    /// the pane's shape, and say where to scroll (`PanePosition::frame`).
    pub fn frame(
        &mut self,
        wrap: bool,
        cols: usize,
        gutter: LineNoGutter,
        side: DiffSide,
        loading: bool,
    ) -> Option<DiffScrollTo> {
        self.position
            .frame(self.shown.lines(), wrap, cols, gutter, side, loading)
    }

    /// The file sidebar's question, once a frame (`PanePosition::sidebar`).
    pub fn sidebar(&mut self, loading: bool) -> SidebarPosition {
        self.position
            .sidebar(loading, self.shown.line_starts(), self.shown.lines().len())
    }

    /// Is there a colour pass to start over the shown diff? `rows` is where the view
    /// is, or is about to land, in LINES (`PaneColour::begin`).
    pub fn begin_colour(&mut self, spans: &SpanSettings, rows: Range<usize>) -> Begin {
        self.colour.begin(
            spans,
            self.shown.lines(),
            self.shown.spans(),
            self.shown.files(),
            self.shown.line_starts(),
            rows,
        )
    }

    /// The span settings changed: the highlighter is rebuilt and every pass in flight
    /// superseded (`PaneColour::span_changed`), and the shown diff's spans are blanked
    /// so the next pass re-colours every file — the skip-done filter would otherwise
    /// keep the old theme's colours. Answers the palette the render uses.
    pub fn span_changed(&mut self, spans: &SpanSettings) -> DiffPalette {
        let palette = self.colour.span_changed(spans);
        self.shown.blank_spans();
        palette
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::FileListLayout;
    use crate::diff::{DiffData, DiffSide, LineNoGutter};
    use crate::highlight;
    use crate::pane_colour::PaneColour;
    use crate::pane_loader::ScrollPlan;
    use crate::pane_position::tests::diff;
    use crate::pane_position::{DiffScrollTo, VisibleDiff};
    use crate::tests::oid;

    /// `pane_position`'s fixture diff, as the `DiffData` the pane is handed.
    fn data(files: &[&str], body: u32, skew: u32) -> DiffData {
        let (lines, files, _) = diff(files, body, skew);
        DiffData::with_max_chars(lines, files, 0)
    }

    /// A pane colouring with syntax off: no highlighter to build, and `begin_colour`
    /// settles at once.
    fn pane() -> DiffPane {
        DiffPane::new(PaneColour::new(false, None))
    }

    /// What the render would publish with the pane's top on `line`, unwrapped.
    fn scrolled_to(pane: &DiffPane, line: usize) {
        pane.position().viewport().store(&VisibleDiff {
            lines: line..line + 1,
            top_row: line,
            rows: 1,
        });
    }

    /// One frame, soft-wrapped when `wrap`, no filter, nothing loading.
    fn frame(pane: &mut DiffPane, wrap: bool) -> Option<DiffScrollTo> {
        pane.frame(wrap, 80, LineNoGutter::default(), DiffSide::Both, false)
    }

    /// The anchor is measured on the rows on screen when `select` is told — the
    /// OUTGOING diff — and resolved on the rows on screen when `installed` is — the
    /// INCOMING one. Reading A' at `select` would anchor on body line 15 (what A' has
    /// at line 20) and land on line 20; reading A at `installed` would resolve it back
    /// onto 20 as well.
    #[test]
    fn select_captures_the_anchor_from_the_outgoing_rows() {
        let a = oid(1);
        let mut pane = pane();
        pane.replace(data(&["a.txt"], 60, 0), FileListLayout::Full);
        pane.installed(a);
        assert_eq!(frame(&mut pane, false), None, "control: nothing pending");
        scrolled_to(&pane, 20);

        pane.select(Some((a, ScrollPlan::Anchor)));
        let outgoing = pane.take_for_stash(a);
        assert_eq!(
            outgoing.lines.len(),
            63,
            "the stash hands the diff back whole"
        );
        pane.replace(data(&["a.txt"], 60, 3), FileListLayout::Full);
        pane.installed(a);

        assert_eq!(frame(&mut pane, false), Some(DiffScrollTo::Line(23)));
    }

    /// A replace puts the pane back at the top, supersedes every pass in flight, and
    /// asks for a new one.
    #[test]
    fn replace_resets_the_position_and_asks_for_a_new_pass() {
        let mut pane = pane();
        pane.replace(data(&["a.txt"], 60, 0), FileListLayout::Full);
        let spans = SpanSettings {
            enabled: false,
            theme: highlight::DEFAULT_THEME,
            diff_bg: highlight::FIXED_DEFAULT_BANDS,
            languages: highlight::LanguageMap::new(),
        };
        assert!(matches!(pane.begin_colour(&spans, 0..1), Begin::Idle));
        assert!(pane.colour().settled(), "control: a settled frame");
        scrolled_to(&pane, 20);
        assert_eq!(pane.top_line(false), 20, "control: scrolled");
        let generation = pane.colour().generation().current();

        let _ = pane.take_for_stash(oid(1));
        pane.replace(data(&["b.txt"], 60, 0), FileListLayout::Full);

        assert_eq!(pane.top_line(false), 0);
        assert!(pane.colour().needs(), "the new content wants a pass");
        assert_ne!(pane.colour().generation().current(), generation);
        // What `GitkApp::install` does next: the pass asked for leaves the pane
        // unsettled until `begin_colour` has looked.
        pane.colour_installed();
        assert!(!pane.colour().settled());
    }

    /// Only a re-lay that MOVES rows drops the row map's indices and supersedes the
    /// colour pass — files given out of directory order move under `Grouped` and not
    /// under a flat layout.
    #[test]
    fn a_relay_that_moves_rows_drops_the_indices_and_bumps_the_generation() {
        let mut pane = pane();
        pane.replace(data(&["z/b.txt", "a/a.txt"], 30, 0), FileListLayout::Full);
        scrolled_to(&pane, 12);
        assert_eq!(
            frame(&mut pane, true),
            Some(DiffScrollTo::Line(12)),
            "first build"
        );
        assert_eq!(frame(&mut pane, true), None, "settled");
        let generation = pane.colour().generation().current();

        pane.relay(FileListLayout::Name);
        assert_eq!(pane.colour().generation().current(), generation, "identity");
        assert_eq!(frame(&mut pane, true), None, "the index is kept");

        pane.relay(FileListLayout::Grouped);
        assert_ne!(pane.colour().generation().current(), generation);
        assert!(pane.colour().needs());
        assert_eq!(
            frame(&mut pane, true),
            Some(DiffScrollTo::Line(12)),
            "rebuilt, and the reader's line pinned"
        );
        assert_eq!(pane.shown().files()[0].path, "a/a.txt", "re-laid");

        let generation = pane.colour().generation().current();
        pane.relay(FileListLayout::Grouped);
        assert_eq!(pane.colour().generation().current(), generation, "laid out");
        assert_eq!(frame(&mut pane, true), None);
    }
}
