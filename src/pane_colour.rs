//! The **diff pane**'s colouring: whether its diff still wants a **colour pass**,
//! which pass is current, whether the pane has **settled**, the highlighter every pass
//! and warm colours with — and, riding on all of that, whether the **prefetch band**
//! may be warmed now.
//!
//! Pure in the way `pane_position` is: no egui, no thread, no channel to the worker.
//! The app tells it what happened to the pane — content replaced or re-laid, an
//! install, a span-settings change, a pass's end — and asks it two questions a frame:
//! `begin` (is there a pass to start, and with what) and `band` (may the band warm,
//! and with which highlighter). The diff's rows, spans and files come in as arguments
//! on `begin`, never kept. RUNNING a pass — the highlight thread, a thread of its own,
//! the frame loop as the last fallback — stays with the app, which reports back.
//!
//! **One answer to "may this job tokenize"**: `job_highlighter`. Syntax off answers
//! `None` to every pass, every warm and every pre-highlight, whether or not a
//! highlighter exists. It used to be asked at each dispatch site, and the band's
//! asked nobody — so after syntax was turned off mid-session (which keeps the
//! highlighter, to make turning it back on free) every warm went on tokenizing rows
//! nothing would draw in colour.

use std::ops::Range;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, mpsc};

use crate::SpanSettings;
use crate::diff::{DiffLines, FileEntry, RowSpans};
use crate::diff_highlight::{VisibleRange, pending_files};
use crate::epoch::Epoch;
use crate::highlight::{self, DiffPalette, Highlighter};
use crate::prefetch::view_moved_enough;

/// A colour pass for the app to run: what to colour, with what, under which
/// generation, and where the reader is.
pub struct Pass {
    pub hl: Arc<Highlighter>,
    pub generation: u64,
    /// `(file, start, end)` for every file holding an uncoloured code line.
    pub pending: Vec<(usize, usize, usize)>,
    /// The visible-file window, seeded with where the view is (or is about to be);
    /// the render keeps it current while the pass runs.
    pub priority: Arc<VisibleRange>,
    /// Where a pass on the frame loop starts, should it come to that.
    pub first_file: usize,
}

/// What `begin` found.
pub enum Begin {
    /// Nothing to start this frame.
    Idle,
    /// The prewarmed highlighter is still being built: look again shortly. The prewarm
    /// thread has no `Context` to wake the window with.
    Poll,
    Pass(Pass),
}

/// A band dispatch the app should make, with the highlighter its warms may colour with
/// (`None`: warm them diff-only).
pub struct Band {
    pub highlighter: Option<Arc<Highlighter>>,
}

pub struct PaneColour {
    /// `[diff] syntax`, as last told.
    syntax: bool,
    highlighter: Option<Arc<Highlighter>>,
    /// The startup-prewarmed highlighter, until installed.
    prewarm: Option<mpsc::Receiver<Arc<Highlighter>>>,
    /// The pane's content changed since `begin` last looked.
    needs: bool,
    /// Bumped by every invalidation and every pass, so a superseded pass bails and its
    /// queued results are dropped on arrival.
    generation: Epoch,
    /// The window the running pass prioritises, which the render publishes into.
    priority: Option<Arc<VisibleRange>>,
    /// No colour pass running for the pane's diff. Reported by the pass rather than
    /// derived: a pass stopped by its budget leaves rows plain on purpose, and a scan
    /// would read that as still colouring forever. True over an empty pane — which is
    /// why the band also waits for a highlighter.
    settled: bool,
    /// The generation and view the band was last dispatched for.
    band_gen: u64,
    band_view: Range<usize>,
}

impl PaneColour {
    /// `prewarm` is kept only with syntax on: with it off nothing installs it, and a
    /// re-enable takes the synchronous build.
    pub fn new(syntax: bool, prewarm: Option<mpsc::Receiver<Arc<Highlighter>>>) -> Self {
        Self {
            syntax,
            highlighter: None,
            prewarm: prewarm.filter(|_| syntax),
            needs: false,
            generation: Epoch::default(),
            priority: None,
            settled: true,
            band_gen: 0,
            band_view: 0..0,
        }
    }

    /// The generation a pass checks itself against.
    pub const fn generation(&self) -> &Epoch {
        &self.generation
    }

    /// Is a result of `generation` still for the pane's diff?
    pub fn accepts(&self, generation: u64) -> bool {
        self.generation.is_current(generation)
    }

    /// The window the running pass prioritises; the render publishes into it.
    pub const fn priority(&self) -> Option<&Arc<VisibleRange>> {
        self.priority.as_ref()
    }

    /// The highlighter's palette, once there is a highlighter.
    pub fn palette(&self) -> Option<&DiffPalette> {
        self.highlighter.as_ref().map(|h| h.palette())
    }

    /// The highlighter a job may colour with — a pass, a warm, a pre-highlight. `None`
    /// with syntax off whether or not one exists: the ONE place that is decided.
    pub fn job_highlighter(&self) -> Option<Arc<Highlighter>> {
        if self.syntax {
            self.highlighter.clone()
        } else {
            None
        }
    }

    /// The pane's content was replaced, or re-laid so that rows moved. Every result in
    /// flight names rows by index, so all of them are superseded.
    pub fn content_changed(&mut self) {
        self.needs = true;
        self.generation.bump();
    }

    /// A diff was installed. Unsettled while `begin` has yet to look at it; an install
    /// that kept the identical on-screen copy changed nothing for `begin` to look at,
    /// and must leave the band as it was, since nothing would reopen it.
    pub const fn installed(&mut self) {
        self.settled = self.settled && !self.needs;
    }

    /// The span settings changed: re-colour under them. A highlighter that exists is
    /// rebuilt for the new theme, grammars and bands — kept even with syntax off, so
    /// turning it back on costs nothing — and the palette the render uses comes back.
    /// A prewarm still running is dropped with syntax off: re-enabling takes the
    /// synchronous build, rather than a dead channel's `Empty` leaving the diff plain.
    pub fn span_changed(&mut self, spans: &SpanSettings) -> DiffPalette {
        self.syntax = spans.enabled;
        if !spans.enabled {
            self.prewarm = None;
        }
        let palette = if let Some(old) = self.highlighter.take() {
            let new = old.reconfigured(spans.theme, spans.diff_bg, &spans.languages);
            let palette = new.palette().clone();
            self.highlighter = Some(Arc::new(new));
            palette
        } else {
            highlight::palette_for(spans.theme, spans.diff_bg)
        };
        self.content_changed();
        palette
    }

    /// A pass of `generation` ended, however it ended. A superseded one's end is not
    /// news: the pass that superseded it is still running.
    pub fn pass_ended(&mut self, generation: u64) {
        if self.accepts(generation) {
            self.settled = true;
        }
    }

    /// The pass `begin` handed out ran on the frame loop, synchronously: no worker will
    /// report its end, and nothing is reading the window.
    pub fn ran_inline(&mut self) {
        self.priority = None;
        self.settled = true;
    }

    /// Is there a colour pass to start? Cheap every frame: idle until the content
    /// changes. `rows` is where the view is, or is about to land, in LINES.
    pub fn begin(
        &mut self,
        spans: &SpanSettings,
        lines: &DiffLines,
        row_spans: &RowSpans,
        files: &[FileEntry],
        starts: &[(usize, usize)],
        rows: Range<usize>,
    ) -> Begin {
        if !self.needs {
            return Begin::Idle;
        }
        // Settled unless this call starts a pass — asserted ahead of every way of not
        // starting one (syntax off, no diff, no highlighter yet, nothing left to
        // colour), none of which is the previous diff's answer.
        self.settled = true;
        if !self.syntax {
            self.needs = false;
            return Begin::Idle;
        }
        if self.highlighter.is_none() {
            match self.prewarm.as_ref().map(mpsc::Receiver::try_recv) {
                // Ready: install it, re-deriving the palette for the current theme.
                Some(Ok(prewarmed)) => {
                    self.highlighter = Some(Arc::new(prewarmed.reconfigured(
                        spans.theme,
                        spans.diff_bg,
                        &spans.languages,
                    )));
                    self.prewarm = None;
                }
                Some(Err(mpsc::TryRecvError::Empty)) => return Begin::Poll,
                // No prewarm (syntax turned on mid-session) or its thread died.
                Some(Err(mpsc::TryRecvError::Disconnected)) | None => {
                    self.prewarm = None;
                    let t = std::time::Instant::now();
                    let hl = Highlighter::new(spans.theme, spans.diff_bg, &spans.languages);
                    log::debug!("perf: built highlighter (sync fallback) {:?}", t.elapsed());
                    self.highlighter = Some(Arc::new(hl));
                }
            }
        }
        let Some(hl) = &self.highlighter else {
            return Begin::Idle;
        };
        self.needs = false;
        let generation = self.generation.bump();
        if lines.is_empty() {
            self.priority = None;
            return Begin::Idle;
        }
        // A diff restored from the cache, or warmed, already carries its spans and lists
        // nothing: the common path on every revisit.
        let t = std::time::Instant::now();
        let pending = pending_files(lines, row_spans, files);
        let scan = t.elapsed();
        if scan > crate::DIFF_INSTALL_SLOW {
            // Bounded by the FILES on an uncoloured diff and by the lines on a coloured
            // one, so a slow scan says which of the two this is.
            log::debug!(
                "perf: pending-file scan {scan:?} over {} lines, {} files",
                lines.len(),
                files.len()
            );
        }
        if pending.is_empty() {
            self.priority = None;
            return Begin::Idle;
        }
        log::debug!("perf: async highlight spawned ({} lines)", lines.len());
        self.settled = false;
        // Seeded with where the view IS, not zeros: a zeroed window has the worker
        // colour file 0 first, a whole chunk of the wrong end of the diff.
        let priority = Arc::new(VisibleRange {
            lo: AtomicUsize::new(0),
            hi: AtomicUsize::new(0),
            page_lo: AtomicUsize::new(0),
            page_hi: AtomicUsize::new(0),
        });
        let window = VisibleRange::window(starts, rows);
        priority.store(window);
        self.priority = Some(Arc::clone(&priority));
        Begin::Pass(Pass {
            hl: Arc::clone(hl),
            generation,
            pending,
            priority,
            first_file: window.lo,
        })
    }

    /// May the band be warmed now? Asked every frame with the commit list's view.
    ///
    /// It re-aims once per pane diff and whenever the view has moved half a window off
    /// the last dispatch — never before the first diff is on screen, and never while
    /// the pane's own colour pass runs or before there is a highlighter to warm with
    /// (a row cached diff-only is skipped by every later dispatch, so warming a frame
    /// early costs its colour for the session). With syntax off none of that is asked:
    /// no pass ever runs and every row warms diff-only. Without a selection the
    /// generation is marked done and the view is not, as before.
    pub fn band(
        &mut self,
        view: &Range<usize>,
        awaiting_first_diff: bool,
        has_selection: bool,
    ) -> Option<Band> {
        let current = self.generation.current();
        let unwarmed = self.band_gen != current;
        if !(unwarmed || view_moved_enough(&self.band_view, view)) {
            return None;
        }
        let warmable = !self.syntax || (self.highlighter.is_some() && self.settled);
        if awaiting_first_diff || !warmable {
            return None;
        }
        self.band_gen = current;
        if !has_selection {
            log::debug!("prefetch: skip — no commit selected");
            return None;
        }
        // Recorded even when every target turns out cached: the band IS covered.
        self.band_view = view.clone();
        Some(Band {
            highlighter: self.job_highlighter(),
        })
    }

    /// Install a highlighter as the prewarm would.
    #[cfg(test)]
    pub fn set_highlighter(&mut self, hl: Arc<Highlighter>) {
        self.highlighter = Some(hl);
        self.prewarm = None;
    }

    /// Does the pane's content still want `begin` to look at it?
    #[cfg(test)]
    pub const fn needs(&self) -> bool {
        self.needs
    }

    /// Has the pane settled?
    #[cfg(test)]
    pub const fn settled(&self) -> bool {
        self.settled
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::{DiffLine, LineKind, file_line_starts};
    use crate::test_repo::file_entry as fe;

    fn spans(enabled: bool) -> SpanSettings {
        SpanSettings {
            enabled,
            theme: highlight::DEFAULT_THEME,
            diff_bg: highlight::FIXED_DEFAULT_BANDS,
            languages: highlight::LanguageMap::new(),
        }
    }

    /// Two files of two code lines each, every row uncoloured.
    struct Diff {
        lines: DiffLines,
        spans: RowSpans,
        files: Vec<FileEntry>,
        starts: Vec<(usize, usize)>,
    }

    fn diff() -> Diff {
        let lines = DiffLines::from(vec![
            DiffLine::new("let a = 1;", LineKind::Context),
            DiffLine::new("let b = 2;", LineKind::Context),
            DiffLine::new("let c = 3;", LineKind::Context),
            DiffLine::new("let d = 4;", LineKind::Context),
        ]);
        let files = vec![fe("a.rs", Some(0)), fe("b.rs", Some(2))];
        Diff {
            spans: RowSpans::blank(lines.len()),
            starts: file_line_starts(&files),
            lines,
            files,
        }
    }

    fn colour() -> PaneColour {
        let mut c = PaneColour::new(true, None);
        c.set_highlighter(Arc::new(highlight::test_highlighter()));
        c
    }

    /// `begin` over `d`, with the reader at `rows`.
    fn begin(c: &mut PaneColour, d: &Diff, rows: Range<usize>, enabled: bool) -> Begin {
        c.begin(
            &spans(enabled),
            &d.lines,
            &d.spans,
            &d.files,
            &d.starts,
            rows,
        )
    }

    fn pass(c: &mut PaneColour, d: &Diff) -> Pass {
        match begin(c, d, 0..1, true) {
            Begin::Pass(p) => p,
            Begin::Idle => panic!("expected a pass, got Idle"),
            Begin::Poll => panic!("expected a pass, got Poll"),
        }
    }

    /// A change asks for one pass; the pane is unsettled until that pass reports its
    /// end, and a superseded pass's end is not news.
    #[test]
    fn a_change_starts_one_pass_and_only_its_end_settles_the_pane() {
        let d = diff();
        let mut c = colour();
        c.content_changed();
        let first = pass(&mut c, &d);
        assert_eq!(first.pending.len(), 2, "both files hold uncoloured code");
        assert!(!c.settled());
        assert!(
            matches!(begin(&mut c, &d, 0..1, true), Begin::Idle),
            "one pass per change"
        );

        // Re-laid while it ran: every result it sends now names the wrong rows.
        c.content_changed();
        assert!(!c.accepts(first.generation));
        c.pass_ended(first.generation);
        assert!(!c.settled(), "a superseded pass's end settles nothing");

        let second = pass(&mut c, &d);
        assert!(c.accepts(second.generation));
        c.pass_ended(second.generation);
        assert!(c.settled());
    }

    /// Nothing to colour — a coloured diff from the cache, an empty one — is settled at
    /// once, whatever the previous diff's pass was doing.
    #[test]
    fn nothing_to_colour_settles_at_once() {
        let mut d = diff();
        let mut c = colour();
        c.content_changed();
        let _running = pass(&mut c, &d);
        for i in 0..d.lines.len() {
            d.spans.set(i, Vec::new());
        }
        c.content_changed();
        assert!(matches!(begin(&mut c, &d, 0..1, true), Begin::Idle));
        assert!(c.settled(), "a fully coloured diff needs no pass");
        assert!(c.priority().is_none());

        let empty = Diff {
            lines: DiffLines::from(Vec::new()),
            spans: RowSpans::blank(0),
            files: Vec::new(),
            starts: Vec::new(),
        };
        c.content_changed();
        let _running = pass(&mut c, &diff());
        c.content_changed();
        assert!(matches!(begin(&mut c, &empty, 0..1, true), Begin::Idle));
        assert!(c.settled());
        assert!(
            c.priority().is_none(),
            "no pass reads the last diff's window"
        );
    }

    /// An install holds the band shut until `begin` has looked at the new diff; one
    /// that kept the identical copy on screen gave `begin` nothing to look at, so it
    /// must leave the band as it was; and a pass already running stays running.
    #[test]
    fn an_install_unsettles_only_a_diff_awaiting_its_pass() {
        let mut c = colour();
        c.content_changed();
        c.installed();
        assert!(
            !c.settled(),
            "a swapped-in diff: the band waits for its pass"
        );

        let mut c = colour();
        c.installed();
        assert!(c.settled(), "the on-screen copy kept: the band stays open");

        let d = diff();
        let mut c = colour();
        c.content_changed();
        let _running = pass(&mut c, &d);
        c.installed();
        assert!(!c.settled(), "a pass already running keeps the band shut");
    }

    /// The pass is seeded with where the reader is, not file 0: a zeroed window has the
    /// worker colour the wrong end of the diff first.
    #[test]
    fn a_pass_starts_from_the_file_in_view() {
        let d = diff();
        let mut c = colour();
        c.content_changed();
        let Begin::Pass(p) = begin(&mut c, &d, 2..4, true) else {
            panic!("expected a pass");
        };
        assert_eq!(p.first_file, 1);
        assert!(
            c.priority().is_some_and(|w| Arc::ptr_eq(w, &p.priority)),
            "the render publishes into the window the pass reads"
        );
        c.ran_inline();
        assert!(
            c.settled() && c.priority().is_none(),
            "a pass the frame loop ran reports itself, and nothing reads its window"
        );
    }

    /// Syntax off: no pass, and no highlighter handed to any job — the highlighter is
    /// kept, so turning syntax back on is free, but nothing may tokenize with it. The
    /// band used to be handed it regardless, so warms went on colouring.
    #[test]
    fn syntax_off_never_hands_out_the_highlighter_it_keeps() {
        let d = diff();
        let mut c = colour();
        assert!(c.job_highlighter().is_some(), "control: syntax on");
        let _ = c.span_changed(&spans(false));
        assert!(c.job_highlighter().is_none());
        assert!(matches!(begin(&mut c, &d, 0..1, false), Begin::Idle));
        assert!(
            !c.needs() && c.settled(),
            "nothing to colour, nothing running"
        );
        let band = c
            .band(&(0..20), false, true)
            .expect("syntax off warms at once");
        assert!(band.highlighter.is_none(), "every row warms diff-only");

        let _ = c.span_changed(&spans(true));
        assert!(
            c.job_highlighter().is_some(),
            "the kept highlighter comes back"
        );
        assert!(matches!(begin(&mut c, &d, 0..1, true), Begin::Pass(_)));
    }

    /// The band waits for a highlighter (a row warmed diff-only stays so for the
    /// session), for the first diff, and for the pane's own pass; then warms once per
    /// diff, and again only when the view has moved half a window.
    #[test]
    fn the_band_waits_for_colour_and_reaims_on_a_new_diff_or_a_moved_view() {
        let d = diff();
        let view = 100..120;
        let mut c = PaneColour::new(true, None);
        assert!(c.settled(), "control: an empty pane is settled");
        assert!(c.band(&view, false, true).is_none(), "no highlighter yet");

        let mut c = colour();
        assert!(
            c.band(&view, true, true).is_none(),
            "the first diff awaited"
        );
        c.content_changed();
        let p = pass(&mut c, &d);
        assert!(
            c.band(&view, false, true).is_none(),
            "the pane is colouring"
        );
        c.pass_ended(p.generation);
        let band = c.band(&view, false, true).expect("settled: warm");
        assert!(band.highlighter.is_some());

        assert!(c.band(&view, false, true).is_none(), "already warmed here");
        assert!(c.band(&(103..123), false, true).is_none(), "a wobble");
        assert!(
            c.band(&(111..131), false, true).is_some(),
            "half a window off"
        );
        c.content_changed();
        let _ = begin(&mut c, &diff_coloured(), 0..1, true);
        assert!(
            c.band(&(111..131), false, true).is_some(),
            "a new diff re-aims"
        );
    }

    /// Without a selection the diff is marked warmed and the view is not, so the first
    /// frame with a selection dispatches.
    #[test]
    fn a_band_without_a_selection_marks_the_diff_but_not_the_view() {
        let mut c = colour();
        let view = 100..120;
        assert!(c.band(&view, false, false).is_none());
        assert!(c.band(&view, false, true).is_some());
    }

    /// A prewarm still building is polled, not waited on; one that died — or that
    /// syntax-off dropped — is replaced by a synchronous build.
    #[test]
    fn a_prewarm_is_polled_and_a_dead_or_dropped_one_is_built() {
        let d = diff();
        let (tx, rx) = mpsc::channel();
        let mut c = PaneColour::new(true, Some(rx));
        c.content_changed();
        assert!(matches!(begin(&mut c, &d, 0..1, true), Begin::Poll));
        assert!(c.needs(), "still wants its pass");
        tx.send(Arc::new(highlight::test_highlighter())).unwrap();
        assert!(matches!(begin(&mut c, &d, 0..1, true), Begin::Pass(_)));

        let (tx, rx) = mpsc::channel::<Arc<Highlighter>>();
        let mut c = PaneColour::new(true, Some(rx));
        let _ = c.span_changed(&spans(false));
        let _ = c.span_changed(&spans(true));
        assert!(
            matches!(begin(&mut c, &d, 0..1, true), Begin::Pass(_)),
            "turned off, the prewarm was dropped: a live but silent one is not polled"
        );
        drop(tx);

        let (tx, rx) = mpsc::channel::<Arc<Highlighter>>();
        drop(tx);
        let mut c = PaneColour::new(true, Some(rx));
        c.content_changed();
        assert!(matches!(begin(&mut c, &d, 0..1, true), Begin::Pass(_)));
    }

    fn diff_coloured() -> Diff {
        let mut d = diff();
        for i in 0..d.lines.len() {
            d.spans.set(i, Vec::new());
        }
        d
    }
}
