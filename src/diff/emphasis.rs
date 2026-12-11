//! The word-diff driver: which rows of a built diff get word emphasis, when, and at what
//! cost. `word_diff` aligns two runs of text and knows nothing about a diff; this half
//! knows `DiffLines` — change blocks, the window the pane asks about, and the budget one
//! pass may spend — and writes what it decides into a `RowEmphasis`, indexed by row.

use super::{DiffLines, LineKind, LineRef, RowEmphasis};
use crate::word_diff;

/// Fill in word-diff emphasis for every change block with a line in `rows`, skipping
/// what is already computed (`Some`). A change block is a run of `-` lines followed by
/// a run of `+` lines.
///
/// A block is aligned WHOLE where its weight affords it (`word_diff::alignment_fits`):
/// both sides' rows are tokenized concatenated, with the line breaks as ordinary
/// separators, so where the breaks fall does not reach the alignment. Rewrapped prose
/// then emphasizes the words that changed rather than every row the rewrap touched, and
/// a block whose two runs differ in length gets emphasis at all — neither of which 1:1
/// pairing can do.
///
/// **Whichever path runs, one alignment costs at most one budget** — and that is the
/// whole reason the fallback exists. Aligning a block whole is quadratic in the BLOCK
/// where pairing its lines is linear in it, so past the budget the same rows cost the
/// sum of the pairs' tables rather than the product of the block's: a 57-row block is
/// ~1M cells aligned whole against ~70k paired, and the whole-block form of it measures
/// a frame. So a block too heavy falls back to pairing the runs 1:1 when they are of
/// equal length — the common "edited in place" case.
///
/// A pure deletion — a Del run with no Add run after it — is left alone on both paths:
/// with nothing to align against, every token comes out changed, which is a solid
/// highlight over the block rather than information. (A pure addition never forms a
/// block at all; the walk enters one only at a `-` line.)
///
/// Lazy per window: the UI calls this each frame with the rows around the viewport, so
/// the LCS cost is bounded by the window and the budget no matter how large the diff is,
/// and a pass over an already-emphasized window is just kind checks. `rows` is clamped to
/// the slice; the walk extends it to the enclosing run of changed lines (kind checks
/// only), because a block straddling the window edge needs its true run lengths to be
/// aligned or paired correctly — and the pair loop then derives the pairs the window can
/// reach ARITHMETICALLY rather than testing every pair of the block.
///
/// **The LCS is bounded by the window and the budget; the block SCAN is bounded by the
/// block.** Those are different bounds and only the first is O(window). A change block is
/// `Del* Add*`, so an added file is one block covering the whole file, and a viewport
/// parked inside it walks that block's full length in kind checks every frame — the run
/// lengths on both sides of the window are exactly what decides how it is emphasized, so
/// nothing local can answer it. Bounding that too means recording each block's boundaries
/// once per diff (the sparse shape `wrap::WrapIndex` uses) and binary searching them; it
/// is a per-diff index and an invalidation site, not a tweak here. The guard below
/// removes the case that does not need the walk at all.
///
/// `lines` is read, never written: emphasis lands in `emph`, indexed by row.
pub fn emphasize_rows(lines: &DiffLines, emph: &mut RowEmphasis, rows: std::ops::Range<usize>) {
    let (lo, hi) = (rows.start.min(lines.len()), rows.end.min(lines.len()));
    if lo >= hi {
        return;
    }
    // Nothing changed on screen ⇒ nothing to emphasize, and the block walk below can be
    // skipped whole. A block is `Del* Add*` and nothing else, so a window holding neither
    // kind cannot overlap one — and BOTH paths below write only for a block the window
    // overlaps, so every block the extension could reach would be discarded after being
    // found. Without this, a viewport sitting in ordinary context next to a large change
    // block still walked that entire block, every frame.
    //
    // Stated over blocks rather than over pairs, which is what it used to say: the
    // whole-block path writes emphasis into EVERY row of a block it decides, including
    // rows far outside the window, so "a pair is only written when one of its two rows is
    // in the window" stopped being the reason this is safe.
    if !(lo..hi).any(|i| matches!(lines.kind(i), LineKind::Del | LineKind::Add)) {
        return;
    }
    let mut i = lo;
    while i > 0 && matches!(lines.kind(i - 1), LineKind::Del | LineKind::Add) {
        i -= 1;
    }
    let mut end = hi;
    while end < lines.len() && matches!(lines.kind(end), LineKind::Del | LineKind::Add) {
        end += 1;
    }
    // Cells this pass has already committed to. See `MAX_PASS_CELLS`.
    let mut spent = 0usize;
    while i < end {
        if lines.kind(i) != LineKind::Del {
            i += 1;
            continue;
        }
        let del_start = i;
        while i < end && lines.kind(i) == LineKind::Del {
            i += 1;
        }
        let add_start = i;
        while i < end && lines.kind(i) == LineKind::Add {
            i += 1;
        }
        // A block always opens with a Del run (the walk above skips anything else), so
        // only the Add run can be empty. A pure deletion has nothing to align against, so
        // `align_cells` turns it away with every other unaffordable block — in O(1), on
        // its empty side's weight, before a body is read.
        let (add_end, dn, an) = (i, add_start - del_start, i - add_start);
        // The block is undecided while its FIRST row is unset — this path writes every
        // row of a block together, so that one slot answers for all of them — and while
        // it REACHES the window, which the walk does not guarantee: it extends past the
        // window to the ends of the contiguous changed run, and that run can hold many
        // blocks. Without the second half, the first frame to enter a large rewritten
        // region would decide every block in it at once.
        let undecided = !emph.is_set(del_start) && del_start < hi && add_end > lo;
        // Whether the whole-block path ran and came back with nothing worth drawing, as
        // opposed to not having run: the difference decides whether the pair path below
        // is this block's fallback or a second attempt at what already succeeded.
        let mut block_refused = false;
        if undecided
            && let Some(cells) = align_cells(lines, del_start..add_start, add_start..add_end)
        {
            if !spend(&mut spent, cells) {
                // Affordable in itself, just not on this pass beside what it has already
                // run. Leave the block ENTIRELY undecided — its pairs included — so a
                // later frame aligns it whole. Falling through to the pair path would let
                // a per-frame budget decide how a block is rendered, and the same diff
                // would then look different depending on how the reader scrolled into it.
                continue;
            }
            match word_diff::block_emphasis(
                &bodies(lines, del_start..add_start),
                &bodies(lines, add_start..add_end),
            ) {
                Some((de, ae)) => {
                    for (row, e) in (del_start..).zip(de).chain((add_start..).zip(ae)) {
                        emph.set(row, e);
                    }
                    continue;
                }
                // Aligned, and the alignment said nothing worth drawing. The whole-block
                // path is an UPGRADE on pairing the block's rows 1:1, so it must never
                // draw LESS than pairing would — fall through and let the pairs, each
                // judged on its own, have their go.
                None => block_refused = true,
            }
        }
        if dn != an {
            // Refused above and with no pairing to fall back to — an uneven block, a pure
            // deletion — so nothing can ever write this block: decide it here rather than
            // re-weighing it on every frame it stays on screen. An empty slice draws
            // exactly as an unset one.
            if undecided {
                emph.set(del_start, Vec::new());
            }
            continue;
        }
        // Which pairs the window can reach is ARITHMETIC, not a scan: pair `k` is rows
        // `del_start + k` and `add_start + k`, so the window maps to a `k` interval on
        // each side. Walking `0..dn` and testing each would re-check every pair of a
        // whole-file rewrite on every frame, for the life of the diff — including long
        // after the block above decided it, since the `continue` there only fires on the
        // frame that computes it.
        //
        // Each side is clamped by ITS OWN run length. They are equal here, so `an` and
        // `dn` are interchangeable today and only the `dn != an` return above makes that
        // so — narrow or move that guard (to let an uneven block pair its common prefix,
        // say) and a shared clamp walks the Add side past its run and writes emphasis
        // onto whatever follows it.
        let ks = |side_start: usize, run: usize| {
            lo.saturating_sub(side_start)..hi.saturating_sub(side_start).min(run)
        };
        // A refused block is decided by pair 0 whether or not the window reaches it.
        // Without that the block stays undecided, and every later frame re-tokenizes and
        // re-aligns the whole of it to be told the same thing.
        let seed = usize::from(block_refused);
        for k in (0..seed).chain(ks(del_start, dn)).chain(ks(add_start, an)) {
            let (d, a) = (del_start + k, add_start + k);
            // The two intervals overlap where the window holds a pair's both halves.
            if emph.is_set(d) {
                continue;
            }
            // The same question the block asked, over one row a side. A pair that cannot
            // afford it — or is too long to read — is marked computed-empty rather than
            // left unset, so the window does not re-consider it every frame.
            let (de, ae) = match align_cells(lines, d..d + 1, a..a + 1) {
                Some(cells) if spend(&mut spent, cells) => {
                    word_diff::line_emphasis(lines.line(d).body(), lines.line(a).body())
                }
                // Over the pass budget rather than unaffordable in itself: leave it
                // unset so a later frame computes it, instead of deciding it empty.
                Some(_) => continue,
                None => (Vec::new(), Vec::new()),
            };
            emph.set(d, de);
            emph.set(a, ae);
        }
    }
}

/// Cells one `emphasize_rows` pass will align before it leaves the rest for a later
/// frame — the bound that makes the per-alignment budgets add up to a frame.
///
/// `word_diff`'s budgets bound ONE alignment. A window is not one alignment: a block only
/// has to OVERLAP it to be decided, so a rewritten region holding three or four
/// near-maximal blocks paid three or four full tables on one frame loop, and the pair path
/// charges its own table per pair the window reaches. Sized at one maximal block, so a
/// pass costs about what the module's own measurement says one table does.
///
/// Nothing is refused for good here — a block or pair over the budget is simply left
/// unset, and the next frame (which starts with a full budget) computes it. Emphasis
/// fills in over a few frames instead of stalling one.
const MAX_PASS_CELLS: usize = word_diff::MAX_CELLS;

/// Charge `cells` against a pass's remaining budget, answering whether to go ahead.
///
/// The FIRST alignment of a pass is always allowed, whatever it costs: the budget is
/// there to stop several from landing on one frame, and a pass that could refuse its only
/// candidate would never make progress on a block bigger than the budget.
const fn spend(spent: &mut usize, cells: usize) -> bool {
    if *spent > 0 && spent.saturating_add(cells) > MAX_PASS_CELLS {
        return false;
    }
    *spent = spent.saturating_add(cells);
    true
}

/// The table `word_diff` would fill for these two runs, or `None` where it refuses them —
/// `word_diff`'s whole question, asked over a diff's rows. One predicate and one call, so
/// the block path and the 1:1 pair path cannot come to different answers about the same
/// rows, and so the ORDER stays right: weighing short-circuits on the first row that
/// busts the budget, where a per-row scan would walk a million-row block to the end
/// before finding nothing wrong with any single row.
///
/// It returns the COST rather than a bool because affording one alignment and affording
/// every alignment a window asks for are different questions — see `MAX_PASS_CELLS` —
/// and the cost is already computed here, where the weights are.
///
/// The floor is asked FIRST and lives here rather than at the call site. Rows alone bound
/// a side's weight — every row weighs at least one — so a block the floor already refuses
/// is refused whatever its bodies hold, in O(1), before a body is read at all; asked
/// outside, a later caller gets the expensive form and silently loses it.
fn align_cells(
    lines: &DiffLines,
    del: std::ops::Range<usize>,
    add: std::ops::Range<usize>,
) -> Option<usize> {
    if !word_diff::alignment_fits(
        word_diff::SideWeight::at_least(del.len()),
        word_diff::SideWeight::at_least(add.len()),
    ) {
        return None;
    }
    let weigh = |rows: std::ops::Range<usize>| {
        // A block's rows are all Add or Del, whose rendered text IS their body.
        word_diff::SideWeight::of(rows.map(|i| lines.rendered_len(i)))
    };
    let (d, a) = (weigh(del), weigh(add));
    word_diff::alignment_fits(d, a).then(|| word_diff::alignment_cells(d, a))
}

/// The bodies of `rows`, for handing a block to `word_diff` — which knows `&str` and
/// deliberately nothing about `DiffLines`.
fn bodies(lines: &DiffLines, rows: std::ops::Range<usize>) -> Vec<&str> {
    lines.range(rows).map(LineRef::body).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::DiffLine;

    /// True when the row's emphasis was computed AND found changed ranges.
    fn emphasized(emph: &RowEmphasis, row: usize) -> bool {
        emph.get(row).is_some_and(|e| !e.is_empty())
    }

    /// Emphasis slots for a hand-built row list.
    fn blank_emphasis(lines: &DiffLines) -> RowEmphasis {
        RowEmphasis::blank(lines.len())
    }

    #[test]
    fn word_emphasis_lazy_by_window_and_memoized() {
        // Two change blocks separated by context.
        let lines = DiffLines::from(vec![
            DiffLine::new("-foo bar", LineKind::Del),
            DiffLine::new("+foo baz", LineKind::Add),
            DiffLine::new(" ctx", LineKind::Context),
            DiffLine::new("-a b", LineKind::Del),
            DiffLine::new("+a c", LineKind::Add),
        ]);
        let mut emph = blank_emphasis(&lines);
        // Nothing computes until a window asks for it.
        assert!((0..lines.len()).all(|i| !emph.is_set(i)));
        // A window over the first block computes it and leaves the second alone.
        emphasize_rows(&lines, &mut emph, 0..2);
        assert!(emphasized(&emph, 0));
        assert!(emphasized(&emph, 1));
        assert!(!emph.is_set(3));
        assert!(!emph.is_set(4));
        // Idempotent: a second pass over the same window changes nothing; a
        // window over the rest completes the diff.
        let snapshot: Vec<_> = (0..lines.len()).map(|i| emph.slice(i).to_vec()).collect();
        emphasize_rows(&lines, &mut emph, 0..2);
        let after: Vec<_> = (0..lines.len()).map(|i| emph.slice(i).to_vec()).collect();
        assert_eq!(after, snapshot);
        emphasize_rows(&lines, &mut emph, 3..5);
        assert!(emphasized(&emph, 3));
        assert!(emphasized(&emph, 4));
    }

    #[test]
    fn word_emphasis_window_extends_to_block_boundaries() {
        // The window covers only the Add half of a pair: the walk must still see
        // the full Del-run above it to pair correctly, and emphasizes both sides.
        let lines = DiffLines::from(vec![
            DiffLine::new(" ctx", LineKind::Context),
            DiffLine::new("-foo bar", LineKind::Del),
            DiffLine::new("+foo baz", LineKind::Add),
        ]);
        let mut emph = blank_emphasis(&lines);
        emphasize_rows(&lines, &mut emph, 2..3);
        assert!(emphasized(&emph, 1));
        assert!(emphasized(&emph, 2));
    }

    #[test]
    fn word_emphasis_aligns_an_uneven_block_whole() {
        // 1 del, 2 add: there is no 1:1 pairing to be had, and aligning the block whole
        // is what gives it emphasis at all — landing on the row the changed word is on,
        // wherever the rewrap put it.
        let lines = DiffLines::from(vec![
            DiffLine::new("-one two three", LineKind::Del),
            DiffLine::new("+one two", LineKind::Add),
            DiffLine::new("+four", LineKind::Add),
        ]);
        let mut emph = blank_emphasis(&lines);
        emphasize_rows(&lines, &mut emph, 0..3);
        let shown = |row: usize| -> Vec<&str> {
            assert!(emph.is_set(row), "row {row} must be computed");
            emph.slice(row)
                .iter()
                .map(|r| &lines.line(row).body()[r.clone()])
                .collect()
        };
        assert_eq!(shown(0), ["three"]);
        assert!(shown(1).is_empty(), "the row that did not change is plain");
        assert_eq!(shown(2), ["four"]);
    }

    #[test]
    fn word_emphasis_leaves_a_block_the_window_does_not_reach() {
        // ONE contiguous changed region holding two blocks — the walk extends through
        // all of it, so the whole-block path needs a window test of its own: it writes a
        // block at a time, and a large rewritten region holds many blocks.
        let lines = DiffLines::from(vec![
            DiffLine::new("-one two", LineKind::Del),
            DiffLine::new("+one three", LineKind::Add),
            DiffLine::new("-four five", LineKind::Del),
            DiffLine::new("+four six", LineKind::Add),
        ]);
        let mut emph = blank_emphasis(&lines);
        emphasize_rows(&lines, &mut emph, 2..4);
        assert!(
            !emph.is_set(0) && !emph.is_set(1),
            "the block above the window must still be waiting"
        );
        assert!(emphasized(&emph, 2) && emphasized(&emph, 3));
    }

    #[test]
    fn word_emphasis_leaves_a_pure_deletion_alone() {
        // Nothing to align against: every token would come out changed, so the block is
        // refused by `alignment_fits` on its empty side and NOTHING is emphasized.
        let lines = DiffLines::from(vec![
            DiffLine::new("-one two", LineKind::Del),
            DiffLine::new("-three", LineKind::Del),
            DiffLine::new(" ctx", LineKind::Context),
        ]);
        let mut emph = blank_emphasis(&lines);
        emphasize_rows(&lines, &mut emph, 0..3);
        assert!(
            (0..lines.len()).all(|i| !emphasized(&emph, i)),
            "a pure deletion draws plain"
        );
        // Refused for good — decided once, on the block's first row, rather than weighed
        // again on every frame it stays on screen. An empty slice draws as an unset one,
        // which is why the assertion above is about emphasis and not about `is_set`.
        assert!(emph.is_set(0), "and is not re-weighed every frame");
    }

    #[test]
    fn word_emphasis_falls_back_to_pairs_when_the_block_alignment_says_nothing() {
        // An ordinary two-row rewrite. Aligned whole, less than half of the larger side
        // survives, so the minority guard refuses it — and the 1:1 pair path, which
        // judges each row on its own and is exempt from that guard, is what must then
        // draw it. While a refusal was indistinguishable from "aligned, nothing
        // changed", `emphasize_rows` wrote the empty ranges in as the block's decision,
        // the pair path below was unreachable, and this drew NOTHING: emphasis the code
        // had before there was a block path at all.
        let lines = DiffLines::from(vec![
            DiffLine::new("-    let a = 1;", LineKind::Del),
            DiffLine::new("-    let b = 2;", LineKind::Del),
            DiffLine::new("+    let x = compute(p, q);", LineKind::Add),
            DiffLine::new("+    let y = compute(r, s);", LineKind::Add),
        ]);
        assert!(
            word_diff::block_emphasis(&bodies(&lines, 0..2), &bodies(&lines, 2..4)).is_none(),
            "control: the whole-block alignment must be what refuses here, or this test \
             passes without exercising the fallback"
        );
        let mut emph = blank_emphasis(&lines);
        emphasize_rows(&lines, &mut emph, 0..lines.len());
        for i in 0..lines.len() {
            assert!(emphasized(&emph, i), "row {i} drew nothing");
        }
    }

    #[test]
    fn a_refused_block_is_decided_even_when_the_window_misses_its_first_pair() {
        // Same shape, but the window sits on the block's SECOND pair. The refusal has to
        // be recorded on the block's first row all the same — that slot is what says the
        // block is decided — or every later frame re-tokenizes and re-aligns the whole
        // block to be told the same thing.
        let lines = DiffLines::from(vec![
            DiffLine::new("-    let a = 1;", LineKind::Del),
            DiffLine::new("-    let b = 2;", LineKind::Del),
            DiffLine::new("+    let x = compute(p, q);", LineKind::Add),
            DiffLine::new("+    let y = compute(r, s);", LineKind::Add),
        ]);
        let mut emph = blank_emphasis(&lines);
        emphasize_rows(&lines, &mut emph, 1..2);
        assert!(
            emph.is_set(0),
            "the block must be decided, not left to be re-aligned"
        );
    }

    #[test]
    fn one_pass_aligns_one_heavy_block_and_leaves_the_next_for_a_later_frame() {
        // `word_diff`'s budgets bound ONE alignment; a window is not one alignment. Two
        // near-maximal blocks both overlapping the window used to pay two full tables on
        // the same frame loop — and a rewritten region can hold three or four.
        let filler = "s".repeat(400);
        let row = |sign: char, tag: &str, i: usize| format!("{sign}{filler} {tag}{i}");
        let mut texts = Vec::new();
        for block in 0..2 {
            for i in 0..2 {
                texts.push((row('-', "A", block * 2 + i), LineKind::Del));
            }
            for i in 0..2 {
                texts.push((row('+', "B", block * 2 + i), LineKind::Add));
            }
        }
        let lines: DiffLines = DiffLines::from(
            texts
                .iter()
                .map(|(t, k)| DiffLine::new(t.as_str(), *k))
                .collect::<Vec<_>>(),
        );
        // Control: each block is affordable on its own, and two do not fit one pass.
        let cells = align_cells(&lines, 0..2, 2..4).expect("a block must be alignable alone");
        assert!(
            cells <= MAX_PASS_CELLS && cells * 2 > MAX_PASS_CELLS,
            "fixture must be sized so one block fits a pass and two do not ({cells} cells)"
        );

        let mut emph = blank_emphasis(&lines);
        emphasize_rows(&lines, &mut emph, 0..lines.len());
        assert!(emph.is_set(0), "the first block is decided");
        assert!(
            !emph.is_set(4),
            "the second must be left for a later frame, not aligned on this one"
        );
        // Left UNSET rather than decided empty, so the next pass — which starts with a
        // full budget — computes it. Emphasis fills in over frames instead of stalling
        // one.
        emphasize_rows(&lines, &mut emph, 0..lines.len());
        assert!(emph.is_set(4), "and the next pass picks it up");
    }

    #[test]
    fn word_emphasis_falls_back_to_pairs_on_an_oversized_block() {
        // Too heavy to align whole, so equal runs pair 1:1 instead — the path whose cost
        // is bounded by the WINDOW, which is what the untouched rows below show: aligning
        // whole would have written every one of them.
        let rows = 64;
        let filler = "x".repeat(26); // 64 rows of 32-33 bytes: a side weighs 2166
        let texts: Vec<(String, LineKind)> = (0..rows)
            .map(|i| (format!("-old {filler} {i}"), LineKind::Del))
            .chain((0..rows).map(|i| (format!("+new {filler} {i}"), LineKind::Add)))
            .collect();
        let lines: DiffLines = DiffLines::from(
            texts
                .iter()
                .map(|(t, kind)| DiffLine::new(t.as_str(), *kind))
                .collect::<Vec<_>>(),
        );
        // Asked through the gate itself, so the fixture cannot drift away from it.
        assert!(
            align_cells(&lines, 0..rows, rows..lines.len()).is_none(),
            "fixture must be too heavy to align whole"
        );
        let mut emph = blank_emphasis(&lines);
        emphasize_rows(&lines, &mut emph, 0..1);
        assert!(emphasized(&emph, 0)); // the window's row, and its 1:1 partner
        assert!(emphasized(&emph, rows));
        assert!(!emph.is_set(1)); // outside the window: still waiting
        assert!(!emph.is_set(rows + 1));
    }

    #[test]
    fn word_emphasis_marks_overlong_pairs_computed() {
        // A pair over word_diff::MAX_ROW_BYTES is skipped, but marked computed-empty so
        // the per-frame window doesn't re-consider it forever.
        let long = format!("-{}", "x".repeat(word_diff::MAX_ROW_BYTES + 1));
        let lines = DiffLines::from(vec![
            DiffLine::new(long.as_str(), LineKind::Del),
            DiffLine::new("+short", LineKind::Add),
        ]);
        let mut emph = blank_emphasis(&lines);
        emphasize_rows(&lines, &mut emph, 0..2);
        assert_eq!(emph.get(0), Some(&Vec::new()));
        assert_eq!(emph.get(1), Some(&Vec::new()));
    }
}
