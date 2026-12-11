//! The speculative tokenizer: the long-lived `gitkay-colour-{k}` threads a warm's colour
//! pass is handed to. It queues warms nearest the reader's current anchor first, colours
//! the nearest, and delivers each warm itself — its result first, its claim released
//! after — so a row waiting for colour is never built twice. A fixed set of threads
//! because the tokenizer's regex caches are kept per thread.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use super::WarmResult;
use crate::claims::InflightClaim;
use crate::diff::{DiffData, FileEntry};
use crate::diff_highlight::{ColourPass, HighlightBudget, Stopped, highlight_diff_within};
use crate::diff_key::DiffCacheKey;
use crate::highlight::Highlighter;
use crate::spawn_guarded;

/// How many long-lived threads colour speculative warms. Each one costs ~30 MiB of
/// regex caches over a multi-language session (fancy-regex keeps them per thread-id
/// slot), where colouring on every pool worker filled all of them; and each one is a
/// core of colouring throughput. One until a measurement says the band needs more.
const SPECULATIVE_TOKENIZERS: usize = 1;

/// How many handed-off warms the tokenizer holds. Bounded because each one keeps its
/// whole built diff alive while it waits (at most `PREFETCH_MAX_HIGHLIGHT_LINES` rows,
/// since only rows that small are coloured); past it, the one farthest from the reader
/// is delivered uncoloured, as a busy tokenizer's rows used to be.
const TOKENIZER_QUEUE_CAP: usize = 16;

/// What the tokenizer orders its queue by: distance from where the reader is NOW —
/// the anchor the UI publishes every frame (`PoolHandle::aim`) — with the row
/// below winning a tie, the rule `prefetch_targets` orders a band by. Ranked at every
/// decision rather than when queued, because a queued warm stays claimed and is never
/// offered again: under arrow-key reading each new band holds only the rows entering
/// its far edge, and a rank fixed at queueing would put those ahead of the previous
/// band's near rows, the ones the reader reaches next. Smaller is wanted sooner.
trait Ranked {
    /// The commit-list row the item was built for.
    fn row(&self) -> usize;

    fn rank(&self, anchor: usize) -> (usize, bool) {
        let row = self.row();
        (row.abs_diff(anchor), row < anchor)
    }
}

/// The tokenizer's pending warms. A `Vec` scanned for the best or worst entry: it
/// never holds more than `TOKENIZER_QUEUE_CAP` + 1 items, where a heap would need a
/// second one to evict from the far end — and would have to be rebuilt whenever the
/// anchor it was ordered by moved.
struct ColourQueue<T: Ranked> {
    items: Vec<T>,
}

impl<T: Ranked> Default for ColourQueue<T> {
    fn default() -> Self {
        Self { items: Vec::new() }
    }
}

impl<T: Ranked> ColourQueue<T> {
    /// Queue `item`; past the cap, hand back the item farthest from `anchor` (possibly
    /// `item`).
    fn push(&mut self, item: T, anchor: usize) -> Option<T> {
        self.items.push(item);
        if self.items.len() <= TOKENIZER_QUEUE_CAP {
            return None;
        }
        let worst = (0..self.items.len()).max_by_key(|&i| self.items[i].rank(anchor))?;
        Some(self.items.swap_remove(worst))
    }

    /// The item nearest `anchor`.
    fn pop(&mut self, anchor: usize) -> Option<T> {
        let best = (0..self.items.len()).min_by_key(|&i| self.items[i].rank(anchor))?;
        Some(self.items.swap_remove(best))
    }

    /// Take every item `pred` picks out, leaving the rest queued.
    fn take_where(&mut self, pred: impl FnMut(&mut T) -> bool) -> Vec<T> {
        self.items.extract_if(.., pred).collect()
    }

    const fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

/// A built warm handed to the tokenizer to colour and deliver. It owns the warm's
/// result and its claim: the tokenizer sends the `WarmResult` (coloured, or not if it
/// is evicted or its pass panics) and only then lets the claim go — so a row waiting
/// for colour is never found unclaimed and built a second time.
pub(super) struct ColourJob {
    pub(super) key: DiffCacheKey,
    pub(super) data: DiffData,
    pub(super) hl: Arc<Highlighter>,
    /// The pass's time budget, started when the TOKENIZER starts it — a warm that
    /// waited its turn still gets its full budget rather than a lapsed one.
    pub(super) budget: Duration,
    /// The commit-list row it was built for (`PrefetchTarget::row`), what it is
    /// ranked by.
    pub(super) row: usize,
    /// How long the worker took to build it — for the `done` line the tokenizer logs.
    pub(super) built: Duration,
    pub(super) handed_at: std::time::Instant,
    pub(super) claim: InflightClaim,
}

impl Ranked for ColourJob {
    fn row(&self) -> usize {
        self.row
    }
}

/// What became of a warm's colour, for its `done` line.
#[derive(Clone, Copy)]
pub(super) enum Delivered {
    /// No pass was wanted: the row is too far, too big, or syntax is off.
    Uncoloured,
    /// The reader adopted the warm: it is waiting on exactly this row, so no
    /// speculative pass runs and the highlight thread colours it once installed.
    Adopted,
    /// A pass ran, and took this long (queueing excluded). The tokenizer also notes how
    /// far the row was from the reader when it was picked.
    Coloured(ColourPass, Duration, Option<usize>),
    /// Pushed out of a full tokenizer queue as the warm farthest from the reader's
    /// anchor, this far from it.
    Evicted(usize),
    /// The pass panicked; the spans are as far as it got.
    Panicked,
}

/// What a warm's `done` line says was applied — not what was asked for, and THREE
/// outcomes, not two. A depth downgrade the log hid would read as syntect being
/// mysteriously fast on an enormous row; the plain-text fallback reads the same way and
/// is worse, because it looks like a success. Nothing else can tell them apart: the
/// fallback still sets a span on every line, so `pending_files` comes back empty, the
/// diff is never re-tokenized, and it renders in one flat colour for the rest of the
/// session. `PlainText` here is the only place that shows up. (Measured: a whole band
/// of `.oml` rows logged `Highlighted` at ~3µs/line against ~60µs/line for the rows
/// that really tokenized — the ratio was the only clue.)
///
/// `None` unless the line will actually be printed: `has_grammar` lower-cases the
/// extension into a fresh `String` and then scans the whole syntax set, so on a
/// 1317-delta commit this is ~1300 allocations and ~1300 linear scans, discarded at the
/// default level.
pub(super) fn applied_label(
    hl: Option<&Arc<Highlighter>>,
    files: &[FileEntry],
    how: &Delivered,
) -> Option<String> {
    if !log::log_enabled!(log::Level::Debug) {
        return None;
    }
    let applied = match (hl, how) {
        (Some(_), Delivered::Panicked) => "DiffOnly (colour pass panicked)".to_owned(),
        (Some(_), Delivered::Adopted) => {
            "DiffOnly (adopted by the reader; coloured on install)".to_owned()
        }
        (Some(_), Delivered::Evicted(distance)) => {
            format!("DiffOnly (tokenizer queue full, distance {distance})")
        }
        // A COUNT, not `any`: one .rs beside 500 .oml files would otherwise read as
        // "Highlighted", which is the exact "looks like a success" reading the
        // PlainText label exists to remove. `any` also called an empty diff PlainText,
        // though nothing had been left uncoloured.
        (Some(hl), Delivered::Coloured(..)) => {
            // Binary files are not part of the denominator: the highlighter skips
            // them, so counting them as un-highlighted would report a commit that only
            // touches a .png as "PlainText" — a coverage gap that isn't one.
            let (mut with, mut candidates) = (0usize, 0usize);
            for f in files.iter().filter(|f| !f.is_binary) {
                candidates += 1;
                with += usize::from(hl.has_grammar(&f.path));
            }
            match (with, candidates) {
                (_, 0) => "Highlighted (no files)".to_owned(),
                (w, n) if w == n => "Highlighted".to_owned(),
                (0, _) => "PlainText".to_owned(),
                (w, n) => format!("Highlighted {w}/{n}, rest PlainText"),
            }
        }
        _ => "DiffOnly".to_owned(),
    };
    // Said out loud for the reason every other cut-off here is: a row that renders
    // half-plain otherwise looks like the highlighter simply failing on it. The pass
    // reports which bound stopped it, so nothing here compares clocks and guesses.
    Some(match how {
        Delivered::Coloured(pass, ..) if pass.stopped == Stopped::Deadline => {
            format!("{applied}, cut short at the time budget")
        }
        _ => applied,
    })
}

/// Send a handed-off warm to the UI, then let its claim go — in that order, so the row
/// is never free to be dispatched again before its result is on its way to the cache.
/// Every warm the tokenizer accepts leaves through here exactly once — or, on exit,
/// through `Drop`.
fn deliver(tx: &mpsc::Sender<WarmResult>, ctx: &egui::Context, job: ColourJob, how: Delivered) {
    let ColourJob {
        key,
        data,
        hl,
        built,
        handed_at,
        claim,
        ..
    } = job;
    // Read before the label, whose grammar scan (debug only) is not time spent with
    // the tokenizer.
    let with_tokenizer = handed_at.elapsed();
    let (oid, lines) = (key.oid, data.lines.len());
    let label = applied_label(Some(&hl), &data.files, &how);
    if tx
        .send(WarmResult {
            key,
            data,
            cacheable: true,
        })
        .is_err()
    {
        return; // the UI is gone, and the claim with this frame
    }
    drop(claim); // only now: the result is on its way to the cache
    if let Some(label) = label {
        if let Delivered::Coloured(_, tokenizing, distance) = how {
            let queued = with_tokenizer.saturating_sub(tokenizing);
            let distance = distance.map_or_else(String::new, |d| format!(", distance {d}"));
            log::debug!(
                "prefetch: done {oid} ({lines} lines, {label}) build {built:?} + colour \
                 {tokenizing:?} after {queued:?} queued{distance}"
            );
        } else {
            log::debug!(
                "prefetch: done {oid} ({lines} lines, {label}) build {built:?}, \
                 {with_tokenizer:?} with the tokenizer"
            );
        }
    }
    ctx.request_repaint();
}

/// Hand a built warm to the tokenizer. Never waits: the channel is unbounded and the
/// bound is the tokenizer's own queue. The job comes back only if no tokenizer is left
/// to receive it, for the worker to colour and deliver itself.
pub(super) fn hand_off(
    colour: &mpsc::Sender<ColourJob>,
    job: ColourJob,
) -> Result<(), Box<ColourJob>> {
    colour.send(job).map_err(|e| Box::new(e.0))
}

/// One tokenizer thread: the warms it has accepted, and where they go when done.
///
/// Dropping it — the pool gone, or a panic outside a pass unwinding the thread — sends
/// every warm still waiting to the UI uncoloured, so none the thread accepted is lost
/// with it. That path does no logging per warm and no label work: during an unwind a
/// second panic would abort the process.
pub(super) struct Tokenizer {
    rx: Arc<Mutex<mpsc::Receiver<ColourJob>>>,
    queue: ColourQueue<ColourJob>,
    /// Where the reader is, as the UI last published it (see `Ranked`).
    anchor: Arc<AtomicUsize>,
    tx: mpsc::Sender<WarmResult>,
    ctx: egui::Context,
}

impl Tokenizer {
    /// The reader's anchor, read once per queue decision. `Relaxed`: it is a ranking
    /// hint, and a stale read costs one warm coloured a little out of order.
    fn anchor(&self) -> usize {
        self.anchor.load(Ordering::Relaxed)
    }

    fn run(&mut self) {
        loop {
            // Block only when there is nothing to do; otherwise take whatever has
            // arrived, so a nearer row handed off mid-pass is served ahead of farther
            // ones queued before it.
            if self.queue.is_empty() {
                let Some(job) = self.recv() else {
                    return; // the pool is gone, and nothing is waiting
                };
                self.accept(job);
            }
            while let Some(job) = self.try_recv() {
                self.accept(job);
            }
            // Before each pass: a warm the reader adopted while it waited is the row they
            // are on, and waits for no other warm's colour.
            self.deliver_adopted();
            let anchor = self.anchor();
            if let Some(job) = self.queue.pop(anchor) {
                let distance = job.row.abs_diff(anchor);
                self.colour(job, distance);
            }
        }
    }

    fn accept(&mut self, job: ColourJob) {
        // Adopted after the worker handed it off: the reader is waiting on exactly this
        // row, so it is delivered now, uncoloured, rather than ranked behind others.
        if job.claim.adopted() {
            deliver(&self.tx, &self.ctx, job, Delivered::Adopted);
            return;
        }
        let anchor = self.anchor();
        if let Some(evicted) = self.queue.push(job, anchor) {
            let distance = evicted.row.abs_diff(anchor);
            deliver(&self.tx, &self.ctx, evicted, Delivered::Evicted(distance));
        }
    }

    /// Deliver, uncoloured, every queued warm the reader has adopted since it was
    /// accepted. The highlight thread colours it once it is installed.
    fn deliver_adopted(&mut self) {
        for job in self.queue.take_where(|job| job.claim.adopted()) {
            deliver(&self.tx, &self.ctx, job, Delivered::Adopted);
        }
    }

    fn colour(&self, mut job: ColourJob, distance: usize) {
        let started = std::time::Instant::now();
        let mut pass = None;
        let data = &mut job.data;
        let hl = &job.hl;
        let deadline = started + job.budget;
        crate::diff_highlight::contained("a speculative colour pass", || {
            pass = Some(highlight_diff_within(
                &data.lines,
                &mut data.spans,
                &data.files,
                hl,
                HighlightBudget {
                    lines: None,
                    deadline: Some(deadline),
                    until_row: None,
                },
                0,
            ));
        });
        // `None` only if the pass panicked before it could report.
        let how = pass.map_or(Delivered::Panicked, |pass| {
            Delivered::Coloured(pass, started.elapsed(), Some(distance))
        });
        deliver(&self.tx, &self.ctx, job, how);
    }

    /// The next hand-off, waiting for it; `None` once every worker is gone.
    fn recv(&self) -> Option<ColourJob> {
        self.rx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .recv()
            .ok()
    }

    /// A hand-off that has already arrived, if any. `try_lock`, because with more than
    /// one tokenizer the lock can be held by one blocked in `recv` — one with nothing
    /// to do, which takes the next job, and is the right place for it.
    fn try_recv(&self) -> Option<ColourJob> {
        match self.rx.try_lock() {
            Ok(rx) => rx.try_recv().ok(),
            Err(std::sync::TryLockError::Poisoned(rx)) => rx.into_inner().try_recv().ok(),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }
}

impl Drop for Tokenizer {
    fn drop(&mut self) {
        let mut abandoned = 0usize;
        let anchor = self.anchor();
        while let Some(job) = self.queue.pop(anchor).or_else(|| self.try_recv()) {
            let ColourJob {
                key, data, claim, ..
            } = job;
            abandoned += 1;
            let _gone = self.tx.send(WarmResult {
                key,
                data,
                cacheable: true,
            });
            drop(claim); // after the send, as in `deliver`
        }
        if abandoned > 0 {
            log::warn!("prefetch: tokenizer exited; delivered {abandoned} warms uncoloured");
            self.ctx.request_repaint();
        }
    }
}

/// The tokenizer threads, fed through one unbounded channel: a worker hands its built
/// warm over and moves on, and the tokenizer delivers it on `tx`. `anchor` is where the
/// reader is, which the coordinator keeps current. `None` when not one could be
/// spawned, which makes every worker colour inline.
pub(super) fn spawn_colour_service(
    tx: &mpsc::Sender<WarmResult>,
    ctx: &egui::Context,
    anchor: &Arc<AtomicUsize>,
) -> Option<mpsc::Sender<ColourJob>> {
    let (colour, rx) = mpsc::channel::<ColourJob>();
    let rx = Arc::new(Mutex::new(rx));
    let mut spawned = 0;
    for k in 0..SPECULATIVE_TOKENIZERS {
        let mut tokenizer = Tokenizer {
            rx: Arc::clone(&rx),
            queue: ColourQueue::default(),
            anchor: Arc::clone(anchor),
            tx: tx.clone(),
            ctx: ctx.clone(),
        };
        let ok = spawn_guarded(
            &format!("gitkay-colour-{k}"),
            "colour thread panicked outside a pass; its waiting warms went uncoloured",
            move || tokenizer.run(),
        )
        .is_ok();
        spawned += usize::from(ok);
    }
    (spawned > 0).then_some(colour)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::claims::{ClaimKind, ClaimMap};
    use crate::highlight;
    use crate::prefetch::PoolHandle;
    use crate::prefetch::tests::{coloured_rows, heavy_target, rust_diff};

    /// Every item `q` holds, popped in the order an unmoving reader at `anchor` gets.
    /// A queued item that is only a commit-list row.
    #[derive(Debug, PartialEq, Eq)]
    struct Probe(usize);
    impl Ranked for Probe {
        fn row(&self) -> usize {
            self.0
        }
    }

    fn drain_at(q: &mut ColourQueue<Probe>, anchor: usize) -> Vec<usize> {
        std::iter::from_fn(|| q.pop(anchor)).map(|p| p.0).collect()
    }

    /// Nearest the reader's anchor first; on a tie the row below wins, the rule
    /// `prefetch_targets` orders a band by.
    #[test]
    fn the_colour_queue_serves_the_row_nearest_the_anchor_first() {
        let mut q = ColourQueue::default();
        for row in [0, 8, 3, 6, 4, 1, 7, 2, 5] {
            assert!(q.push(Probe(row), 4).is_none());
        }
        assert_eq!(drain_at(&mut q, 4), vec![4, 5, 3, 6, 2, 7, 1, 8, 0]);
    }

    /// A queued item is ranked against where the reader is NOW, not where they were
    /// when it was queued: arrow-keying on keeps the next rows nearest, where a rank
    /// fixed at queueing would serve the far edge of the newest band ahead of them.
    #[test]
    fn the_colour_queue_re_ranks_when_the_anchor_moves() {
        let mut q = ColourQueue::default();
        for row in 0..10 {
            assert!(q.push(Probe(row), 2).is_none());
        }
        assert_eq!(q.pop(2), Some(Probe(2)), "served from where the reader was");
        assert_eq!(
            drain_at(&mut q, 8),
            vec![8, 9, 7, 6, 5, 4, 3, 1, 0],
            "then from where the reader moved to"
        );
    }

    /// Past the cap the item FARTHEST from the current anchor leaves — handed back so
    /// the caller can deliver it uncoloured — which may be the one just pushed.
    #[test]
    fn a_full_colour_queue_evicts_the_item_farthest_from_the_current_anchor() {
        let mut q = ColourQueue::default();
        for row in 0..TOKENIZER_QUEUE_CAP {
            assert!(q.push(Probe(row), 0).is_none());
        }
        assert_eq!(
            q.push(Probe(100), 0),
            Some(Probe(100)),
            "the newcomer is the farthest"
        );
        assert_eq!(
            q.push(Probe(100), 100),
            Some(Probe(0)),
            "the reader moved: what was nearest is now farthest"
        );
        assert_eq!(q.pop(100), Some(Probe(100)), "the near row stays");
        // Equally far either side, the row ABOVE is the one evicted: the mirror of
        // the below-wins tie at the front.
        let mut q = ColourQueue::default();
        for row in 51..=50 + TOKENIZER_QUEUE_CAP {
            assert!(q.push(Probe(row), 50).is_none());
        }
        let above = 50 - TOKENIZER_QUEUE_CAP;
        assert_eq!(q.push(Probe(above), 50), Some(Probe(above)));
    }

    /// A built warm of commit-list row `row`, as a worker hands it off, holding an
    /// adoptable (not yet adopted) warm claim on `key` in `inflight`.
    fn colour_job(inflight: &ClaimMap, key: &DiffCacheKey, row: usize) -> ColourJob {
        ColourJob {
            key: key.clone(),
            data: rust_diff(),
            hl: Arc::new(highlight::test_highlighter()),
            budget: Duration::from_secs(5),
            row,
            built: Duration::ZERO,
            handed_at: std::time::Instant::now(),
            claim: inflight
                .try_claim(
                    key.clone(),
                    ClaimKind::Warm {
                        adoptable: true,
                        adopted: false,
                    },
                )
                .unwrap(),
        }
    }

    /// An evicted warm is delivered, uncoloured, and then unclaimed; with the UI gone
    /// there is nowhere to deliver it, and the claim still goes.
    #[test]
    fn an_evicted_warm_is_delivered_uncoloured_and_its_claim_released() {
        let inflight = ClaimMap::default();
        let key = heavy_target(1).key;
        let (tx, rx) = mpsc::channel();
        let ctx = egui::Context::default();
        deliver(
            &tx,
            &ctx,
            colour_job(&inflight, &key, 9),
            Delivered::Evicted(9),
        );
        let got = rx.try_recv().expect("an evicted warm is still delivered");
        assert!(got.key == key, "the warm handed off is the one delivered");
        assert_eq!(coloured_rows(&got.data), 0, "uncoloured");
        assert!(!inflight.is_claimed(&key), "released after");

        drop(rx);
        deliver(
            &tx,
            &ctx,
            colour_job(&inflight, &key, 9),
            Delivered::Evicted(9),
        );
        assert!(
            !inflight.is_claimed(&key),
            "the UI gone, the claim is not leaked"
        );
    }

    /// A tokenizer that delivers on `tx`, ranks against `anchor`, and has no worker
    /// left to hand it anything.
    fn idle_tokenizer(tx: &mpsc::Sender<WarmResult>, anchor: usize) -> Tokenizer {
        Tokenizer {
            rx: Arc::new(Mutex::new(mpsc::channel().1)),
            queue: ColourQueue::default(),
            anchor: Arc::new(AtomicUsize::new(anchor)),
            tx: tx.clone(),
            ctx: egui::Context::default(),
        }
    }

    /// A tokenizer that delivers on `tx` and whose workers' channel is `waiting`, for a
    /// test that drops it with warms still in that channel.
    pub(in crate::prefetch) fn tokenizer_draining(
        waiting: mpsc::Receiver<ColourJob>,
        tx: &mpsc::Sender<WarmResult>,
    ) -> Tokenizer {
        Tokenizer {
            rx: Arc::new(Mutex::new(waiting)),
            queue: ColourQueue::default(),
            anchor: Arc::default(),
            tx: tx.clone(),
            ctx: egui::Context::default(),
        }
    }

    /// A handed-off warm the tokenizer's full queue pushes out is DELIVERED, uncoloured,
    /// and unclaimed — the eviction is a delivery path, not a drop — while the warms it
    /// kept stay claimed.
    #[test]
    fn a_warm_evicted_from_the_tokenizers_queue_arrives_uncoloured_and_unclaimed() {
        let inflight = ClaimMap::default();
        let (tx, rx) = mpsc::channel();
        let mut tokenizer = idle_tokenizer(&tx, 0);
        let kept: Vec<DiffCacheKey> = (0..TOKENIZER_QUEUE_CAP)
            .map(|row| heavy_target(u32::try_from(row).unwrap()).key)
            .collect();
        for (row, key) in kept.iter().enumerate() {
            tokenizer.accept(colour_job(&inflight, key, row));
        }
        assert!(
            rx.try_recv().is_err(),
            "control: nothing evicted under the cap"
        );
        let far = heavy_target(1000).key;
        tokenizer.accept(colour_job(&inflight, &far, 1000));
        let got = rx.try_recv().expect("the evicted warm is delivered");
        assert!(got.key == far, "the farthest warm is the one evicted");
        assert_eq!(coloured_rows(&got.data), 0, "uncoloured");
        assert!(!inflight.is_claimed(&far), "and unclaimed");
        assert!(rx.try_recv().is_err(), "exactly one delivered");
        assert!(
            kept.iter().all(|k| inflight.is_claimed(k)),
            "the queued warms stay claimed"
        );
    }

    /// A tokenizer dropped with warms in its QUEUE — accepted, not yet coloured —
    /// delivers each of them, uncoloured, and lets each claim go.
    #[test]
    fn an_exiting_tokenizer_delivers_the_warms_in_its_queue() {
        let inflight = ClaimMap::default();
        let (tx, rx) = mpsc::channel();
        let mut tokenizer = idle_tokenizer(&tx, 0);
        let keys: Vec<DiffCacheKey> = (1..=3).map(|n| heavy_target(n).key).collect();
        for (row, key) in keys.iter().enumerate() {
            tokenizer.accept(colour_job(&inflight, key, row));
        }
        assert!(rx.try_recv().is_err(), "control: all three are queued");
        drop(tokenizer);
        let got: Vec<WarmResult> = rx.try_iter().collect();
        assert_eq!(got.len(), keys.len(), "each queued warm delivered once");
        for key in &keys {
            let result = got.iter().find(|r| r.key == *key).expect("delivered");
            assert_eq!(coloured_rows(&result.data), 0, "uncoloured");
            assert!(!inflight.is_claimed(key), "and unclaimed");
        }
    }

    /// A warm adopted while it waits in the tokenizer's queue is delivered at once,
    /// uncoloured — ahead of the nearer warm the tokenizer would otherwise colour first.
    #[test]
    fn a_warm_adopted_in_the_tokenizers_queue_is_delivered_ahead_of_the_pass() {
        let inflight = ClaimMap::default();
        let (tx, rx) = mpsc::channel();
        let mut tokenizer = idle_tokenizer(&tx, 0);
        let (ahead, adopted) = (heavy_target(1).key, heavy_target(2).key);
        tokenizer.accept(colour_job(&inflight, &ahead, 0));
        tokenizer.accept(colour_job(&inflight, &adopted, 50));
        assert!(rx.try_recv().is_err(), "control: both are queued");
        assert!(inflight.adopt(&adopted));
        // Returns once its queue is empty: the idle tokenizer has no worker left.
        tokenizer.run();
        let got: Vec<WarmResult> = rx.try_iter().collect();
        assert_eq!(got.len(), 2, "each delivered once");
        assert!(
            got[0].key == adopted,
            "the adopted warm does not wait behind the pass on the one ahead of it"
        );
        assert_eq!(coloured_rows(&got[0].data), 0, "uncoloured");
        assert!(got[0].cacheable);
        assert!(got[1].key == ahead);
        assert!(
            coloured_rows(&got[1].data) > 0,
            "control: the pass ran on the warm ahead"
        );
        assert!(!inflight.is_claimed(&adopted) && !inflight.is_claimed(&ahead));
    }

    /// A warm adopted before the tokenizer even accepts it is delivered on the spot,
    /// uncoloured, however far down the queue it would have ranked.
    #[test]
    fn a_warm_adopted_before_the_tokenizer_accepts_it_is_delivered_at_once() {
        let inflight = ClaimMap::default();
        let (tx, rx) = mpsc::channel();
        let mut tokenizer = idle_tokenizer(&tx, 0);
        let (ahead, adopted) = (heavy_target(1).key, heavy_target(2).key);
        tokenizer.accept(colour_job(&inflight, &ahead, 0));
        let job = colour_job(&inflight, &adopted, 50);
        assert!(inflight.adopt(&adopted));
        tokenizer.accept(job);
        let got = rx.try_recv().expect("delivered as it is accepted");
        assert!(got.key == adopted);
        assert_eq!(coloured_rows(&got.data), 0, "uncoloured");
        assert!(!inflight.is_claimed(&adopted), "released after the send");
        assert!(
            inflight.is_claimed(&ahead),
            "control: the other one still waits"
        );
    }

    /// `aim` is what the tokenizer ranks against: whatever the UI published last is the
    /// anchor the next pop is ordered by, with no band submitted in between.
    #[test]
    fn aim_is_what_the_tokenizer_ranks_its_queue_against() {
        let (coord_tx, _coord_rx) = mpsc::channel();
        let pool = PoolHandle {
            tx: coord_tx,
            anchor: Arc::default(),
        };
        let inflight = ClaimMap::default();
        let (tx, _rx) = mpsc::channel();
        let mut tokenizer = idle_tokenizer(&tx, 0);
        tokenizer.anchor = Arc::clone(&pool.anchor);
        let keys: Vec<DiffCacheKey> = (1..=3).map(|n| heavy_target(n).key).collect();
        for (row, key) in [2, 20, 40].into_iter().zip(&keys) {
            tokenizer.accept(colour_job(&inflight, key, row));
        }
        let mut popped = Vec::new();
        for aim in [41, 1] {
            pool.aim(aim);
            let anchor = tokenizer.anchor();
            popped.push(tokenizer.queue.pop(anchor).map(|job| job.row));
        }
        assert_eq!(
            popped,
            vec![Some(40), Some(2)],
            "each pop follows the latest aim"
        );
    }
}
