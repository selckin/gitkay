//! The diff data layer: building `DiffData` (lines + files) from git2 diffs —
//! commit, working-tree, and staged — plus the diff-shaping options, the
//! word-diff emphasis driver, and the pure line/file lookup helpers the render
//! reads. git2-facing and egui-free (except the `Span` type the rows'
//! colour spans use); the cache keying (`DiffCacheKey`) and all rendering stay in
//! `main.rs`, highlight orchestration in `diff_highlight.rs`.

use git2::{DiffOptions, Repository};
use std::collections::HashSet;
use std::num::NonZeroU32;
use std::sync::Arc;

mod anchor;
mod arena;
mod convert;
mod lines;
mod side;
mod wrap;

pub use anchor::{AnchorSide, DiffAnchor, anchor_hint, capture_anchor, resolve_anchor};
use arena::{ArenaFull, ArenaMark, Row, TextArena};
pub use arena::{ArenaLimits, ArenaWriter};
use convert::{
    ConvertCtx, DEFAULT_PREFIXES, DeltaDrivers, DeltaModes, HeaderOf, Substitution, delta_modes,
    delta_path, emit_converted, header_prefixes, modes_from_header, move_to_end, side_path_bytes,
};
#[cfg(test)]
pub use lines::views;
pub use lines::{DiffLines, LineRef};
pub use side::{DiffSide, RowMap, SideIndex};
pub use wrap::{RowSlice, WrapIndex, WrapKey};

use crate::datefmt::format_commit_time;
use crate::diffstat;
use crate::highlight;
use crate::mem;
use crate::textconv::{self, Textconv};
use crate::word_diff;

/// Sentinel OID for the "uncommitted changes" virtual entry.
pub fn oid_uncommitted() -> git2::Oid {
    git2::Oid::from_bytes(&[0xFF; 20]).expect("a 20-byte array is always a valid SHA-1 oid")
}

/// Sentinel OID for the "staged changes" virtual entry.
pub fn oid_staged() -> git2::Oid {
    git2::Oid::from_bytes(&[0xFE; 20]).expect("a 20-byte array is always a valid SHA-1 oid")
}

/// Sentinel OID for the "combined range" virtual entry.
pub fn oid_range() -> git2::Oid {
    git2::Oid::from_bytes(&[0xFD; 20]).expect("a 20-byte array is always a valid SHA-1 oid")
}

/// The resolved endpoints of a revision range: the combined row diffs `base`'s tree
/// against `head`'s, exactly like `git diff <base> <head>`.
///
/// For `A...B` the resolver folds the merge base into `base` before building this, so
/// the type always names the two trees to diff and no downstream reader has to know
/// which spelling produced it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct RangeEnds {
    pub base: git2::Oid,
    pub head: git2::Oid,
}

/// What a commit-list row represents. `Real` rows are keyed in the diff cache by their
/// immutable oid; every other kind is virtual — its sentinel oid is fixed while what it
/// shows moves under it — so they're content-keyed instead (see `DiffCacheKey::content` /
/// `finalize_diff_key`).
/// `CommitKind::of` is the single place a row is classified from its oid — every other
/// layer (the diff pipeline, the row tint) asks it rather than comparing the sentinel
/// oids itself, and `get_diff_data` dispatches on the enum so a new kind can't be missed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CommitKind {
    Real,
    Uncommitted,
    Staged,
    /// The combined `A..B` row. Its sentinel oid is fixed while its endpoints move
    /// with `HEAD`, so it is content-keyed like the working-tree rows — see
    /// `is_virtual`.
    Range,
}

impl CommitKind {
    pub fn of(oid: git2::Oid) -> Self {
        if oid == oid_uncommitted() {
            Self::Uncommitted
        } else if oid == oid_staged() {
            Self::Staged
        } else if oid == oid_range() {
            Self::Range
        } else {
            Self::Real
        }
    }

    /// Virtual rows — uncommitted, staged, and the combined range — are content-keyed
    /// in the diff cache; a real commit's oid already pins its content.
    pub const fn is_virtual(self) -> bool {
        !matches!(self, Self::Real)
    }

    /// Whether the cache key's `content` can only be filled in from the COMPUTED diff.
    ///
    /// The field exists to pin what a row shows, and what does the pinning differs by
    /// kind. A real commit's oid pins it, and the range row's endpoints pin it (two
    /// fixed oids naming two immutable trees) — both known when the key is built, so
    /// those rows can be looked up before their diff exists and a revisit costs
    /// nothing. The working-tree rows track a mutable index and worktree, where
    /// nothing short of the diff text says whether anything moved; their key is
    /// finished by `finalize_diff_key` afterwards, and every visit pays for one
    /// compute.
    ///
    /// Narrower than `is_virtual` on purpose: virtual-ness answers "does the sentinel
    /// oid pin this row?" (no, for all three), which is the eviction question. This
    /// answers "is the key complete yet?", which is the lookup question.
    pub const fn content_hashed_after_diff(self) -> bool {
        matches!(self, Self::Uncommitted | Self::Staged)
    }
}

/// A real commit (keyed in the diff cache by its immutable oid) vs the virtual
/// entries — uncommitted, staged, and the combined range — whose content moves under a
/// fixed sentinel oid, so they're keyed by a content hash instead (see
/// `DiffCacheKey::content`).
pub fn is_real_commit(oid: git2::Oid) -> bool {
    CommitKind::of(oid) == CommitKind::Real
}

/// What a row's diff is taken OVER: the kind, carrying whatever that kind needs.
///
/// The distinction from `CommitKind` is the payload. A kind can be read off an oid
/// alone, which is what the row tint, the verb mapping and the cache-key rules want —
/// cheap, no row lookup. A source additionally carries the range row's endpoints, which
/// an oid cannot supply: its sentinel names no commit.
///
/// Those endpoints live INSIDE the variant rather than beside it, so "a range with no
/// endpoints" is not a value any layer below `CommitInfo` can be handed. It used to be:
/// the pair travelled as `(oid, Option<RangeEnds>)` through the diff builder, the stats
/// column and the write layer, and each invented its own answer for a state none of
/// them could actually produce — an empty diff, a synthetic `git2::Error`, and an
/// `Unsupported` refusal, for one wiring bug, none compiler-checked. `CommitInfo` now
/// stores a source and derives its oid from it, so there is nothing left to check.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DiffSource {
    Commit(git2::Oid),
    Uncommitted,
    Staged,
    Range(RangeEnds),
}

impl DiffSource {
    /// The oid this row is keyed under — its own for a commit, the kind's sentinel
    /// otherwise. The inverse of `CommitKind::of`, which is why the two can't disagree.
    pub fn oid(self) -> git2::Oid {
        match self {
            Self::Commit(oid) => oid,
            Self::Uncommitted => oid_uncommitted(),
            Self::Staged => oid_staged(),
            Self::Range(_) => oid_range(),
        }
    }

    /// The kind, for the questions that don't need the payload (cache keying, eviction,
    /// the write verb).
    pub const fn kind(self) -> CommitKind {
        match self {
            Self::Commit(_) => CommitKind::Real,
            Self::Uncommitted => CommitKind::Uncommitted,
            Self::Staged => CommitKind::Staged,
            Self::Range(_) => CommitKind::Range,
        }
    }

    /// The endpoints, for the one caller that needs them without diffing: the cache key
    /// hashes them to pin the range row's content up front (`hash_range_ends`).
    pub const fn range(self) -> Option<RangeEnds> {
        match self {
            Self::Range(ends) => Some(ends),
            Self::Commit(_) | Self::Uncommitted | Self::Staged => None,
        }
    }
}

/// Everything a diff needs beyond the cache key's shaping options: what to diff, and
/// the pathspec to diff it under.
///
/// One struct rather than parallel parameters on each of the three job types, so a new
/// worker cannot pick up one and quietly forget the other — a failure that would be
/// silent rather than loud, since a diff scoped to nothing still computes and still
/// caches. Built once by `GitkApp::row_scope` from the row itself, so a rebuild cannot
/// leave it describing a list that has moved on.
#[derive(Clone, Debug)]
pub struct RowScope {
    pub source: DiffSource,
    pub paths: Vec<String>,
}

impl RowScope {
    /// The whole-repo scope for one source — no pathspec. Every test that isn't about
    /// `-- <path>` filtering wants this shape; production always has a pathspec to
    /// carry (possibly empty) and builds the struct directly in `GitkApp::row_scope`.
    /// `allow`, not `expect`: dead in the bin target, live under `--all-targets`, and
    /// only `allow` is silent in both (see AGENTS.md).
    #[allow(dead_code)]
    pub const fn new(source: DiffSource) -> Self {
        Self {
            source,
            paths: Vec::new(),
        }
    }
}

/// A content fingerprint of a generated diff — the text and kind of every line, with
/// the line count mixed in. Keys the cache for the virtual entries so re-selecting an
/// unchanged working tree reuses the highlighting, but an edit (different text) misses
/// and re-tokenizes. Kind matters because highlighting runs on `body()`, which strips
/// the leading `+`/`-` marker for Add/Del lines — so two diffs with byte-identical text
/// but a flipped kind tokenize differently and must not share a fingerprint.
///
/// A 64-bit collision (two different diffs, one hash) would serve the wrong cached diff,
/// but at ~1/2^64 per edit — self-healing on the next edit, and capped at one entry per
/// sentinel oid (see `stash_current_diff`'s `retain_keys`) so collisions can't pile up —
/// it's an accepted risk, not worth a wider hash or a full content compare on every hit.
pub fn hash_diff_content(data: &DiffData) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    data.lines.len().hash(&mut h);
    for line in data.lines.iter() {
        line.text.hash(&mut h);
        (line.kind as u8).hash(&mut h);
    }
    h.finish()
}

/// The same fingerprint for the combined range row, taken from its ENDPOINTS rather
/// than from its diff. Two fixed oids name two immutable trees, so they determine the
/// diff completely — which means the key is known before the diff is, and a revisit is
/// served from the cache instead of regenerating a patch for every file the range
/// touched. Moving `HEAD` under `main..` resolves a different head oid, so the key
/// still moves exactly when the content does; that is what `hash_diff_content` is
/// bought for on the working-tree rows, without paying a full diff to learn it.
pub fn hash_range_ends(ends: RangeEnds) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    ends.base.hash(&mut h);
    ends.head.hash(&mut h);
    h.finish()
}

/// Restrict `opts` to `paths` (each becomes a pathspec). Empty `paths` leaves `opts`
/// unrestricted. One place for the `-- <path>` pathspec so commit-filtering, the
/// uncommitted/staged detection, and every diff all scope identically.
pub fn apply_pathspec(opts: &mut DiffOptions, paths: &[String]) {
    for p in paths {
        opts.pathspec(p.as_str());
    }
}

/// A `DiffOptions` scoped only by `paths`, with no context/whitespace settings — for the
/// delta-count probes that just ask "does this diff touch the pathspec?".
pub fn pathspec_opts(paths: &[String]) -> DiffOptions {
    let mut opts = DiffOptions::new();
    apply_pathspec(&mut opts, paths);
    opts
}

/// A value the DISPLAY derives per diff row, held beside the rows rather than inside
/// them: syntax spans (`RowSpans`) and word-diff emphasis (`RowEmphasis`).
///
/// `DiffLine` carried both directly until it turned out to be what made the row array
/// unshareable. The highlight worker reads `text`/`kind` while the UI writes spans, and
/// aliasing in Rust is per VALUE rather than per field, so the worker had to be handed a
/// whole COPY of the diff — 12.0s on the frame loop for a 76.5M-line diff. Split out,
/// the rows are immutable from the moment the build returns, and the hand-off is an
/// `Arc` refcount bump at any size.
///
/// What the split costs is that the pairing is no longer structural: `rows()` has to
/// track the row count and index `i` has to mean row `i` in both. That is what this type
/// is for — one place that allocates the slots, one that moves them (`order_files`), and
/// no caller that can write past the end.
///
/// **Slots are allocated a CHUNK at a time, on the first write into that chunk**, which
/// is not a refinement but the point of the whole layout. One slot per row of a
/// 76.5M-line diff is 1.84GB and, measured, **1.17s to allocate and initialise** —
/// whether by `collect`, `vec![None; n]` or `resize_with`, none of which reach
/// `alloc_zeroed` for an `Option<Vec<_>>`. Paid eagerly that was a second of frozen
/// frame per install, for rows nothing would ever write: with word diff off nothing
/// writes an emphasis slot at all, and a pass that stops at `HIGHLIGHT_LINE_BUDGET`
/// writes at most that many span slots however long the diff is. Chunked, a blank is a
/// vector of empty vectors (18,694 of them for that diff, 450KB) and the memory follows
/// what was actually computed.
pub struct PerRow<T> {
    rows: usize,
    /// One entry per chunk; an EMPTY inner vector means nothing in that chunk has been
    /// written, and allocates nothing.
    chunks: Vec<Vec<Option<T>>>,
    /// Heap bytes owned by the values currently set, kept exact by `set`/`take`/`take_all`
    /// so `heap_bytes` never walks the rows.
    owned: usize,
}

/// What a value owns on the heap beyond its own `size_of` — the part a container holding
/// it cannot see. The diff cache weighs entries by it.
pub trait HeapSize {
    fn heap_size(&self) -> usize;
}

impl<T> HeapSize for Vec<T> {
    fn heap_size(&self) -> usize {
        self.capacity() * std::mem::size_of::<T>()
    }
}

/// Rows per `PerRow` chunk. 4096 slots is 96KB for a span chunk — small enough that a
/// viewport's worth of rows touches one or two, large enough that the chunk vector
/// itself stays trivial at any diff size.
const PER_ROW_CHUNK: usize = 4096;

/// Per-row syntax spans. Unset ⇒ not highlighted yet; set ⇒ highlighted, possibly to no
/// tokens at all. Rides with `DiffData`, because the LRU deliberately preserves a diff's
/// colour across a revisit.
pub type RowSpans = PerRow<Vec<highlight::Span>>;

/// Per-row word-diff emphasis: changed byte ranges within `LineRef::body()`. Unset ⇒
/// the lazy per-viewport pass has not reached this row — and, for the first row of a
/// change block, that its block has not been decided either: `emphasize_rows` writes a
/// whole-block alignment into every row of the block at once, so that one slot is what
/// tells the next frame the work is done. Owned by the UI alone and dropped with the
/// displayed diff — it is filled one window at a time and refills within the frame it is
/// next needed.
pub type RowEmphasis = PerRow<Vec<std::ops::Range<usize>>>;

impl<T> PerRow<T> {
    /// Room for `rows` rows, none of them computed — and nothing allocated for them
    /// until something is.
    pub fn blank(rows: usize) -> Self {
        Self {
            rows,
            chunks: std::iter::repeat_with(Vec::new)
                .take(rows.div_ceil(PER_ROW_CHUNK))
                .collect(),
            owned: 0,
        }
    }

    /// How many rows there are room for — which must be the diff's row count, and is
    /// what `from_parts` checks. Not `len`, because the question is about the rows and
    /// not about this collection.
    pub const fn rows(&self) -> usize {
        self.rows
    }

    /// This row's value, or `None` when it has not been computed (or the row is past
    /// the end — a stale index names no row rather than panicking, which is what the
    /// arriving-batch path has always done).
    pub fn get(&self, row: usize) -> Option<&T> {
        self.chunks
            .get(row / PER_ROW_CHUNK)?
            .get(row % PER_ROW_CHUNK)?
            .as_ref()
    }

    pub fn is_set(&self, row: usize) -> bool {
        self.get(row).is_some()
    }

    /// Back to "nothing computed", keeping the room — a theme change invalidates every
    /// span without changing a single row — and hand back what was computed, chunks
    /// and all, for the caller to free off the frame loop (`reaper::dispose`): what a
    /// re-highlight wants back is the memory, not the empty slots.
    #[must_use = "the computed values are the caller's to free"]
    pub fn take_all(&mut self) -> Self {
        std::mem::replace(self, Self::blank(self.rows))
    }
}

impl<T: HeapSize> PerRow<T> {
    /// Record this row's value, allocating its chunk if this is the first write into
    /// that chunk. A row past the end is dropped: highlight batches are computed
    /// against a snapshot of the diff and can outlive it.
    pub fn set(&mut self, row: usize, value: T) {
        if row >= self.rows {
            return;
        }
        // In range: `chunks` has a `rows.div_ceil(PER_ROW_CHUNK)` entry for every row.
        let chunk = &mut self.chunks[row / PER_ROW_CHUNK];
        if chunk.is_empty() {
            chunk.resize_with(PER_ROW_CHUNK, || None);
        }
        self.owned += value.heap_size();
        if let Some(old) = chunk[row % PER_ROW_CHUNK].replace(value) {
            self.owned -= old.heap_size();
        }
    }

    /// Remove this row's value and return it — the re-lay's half of `set`, so a
    /// permutation moves what was computed rather than copying it.
    pub fn take(&mut self, row: usize) -> Option<T> {
        let value = self
            .chunks
            .get_mut(row / PER_ROW_CHUNK)?
            .get_mut(row % PER_ROW_CHUNK)?
            .take()?;
        self.owned -= value.heap_size();
        Some(value)
    }

    /// Heap bytes held: every allocated chunk's slots, the chunk vector itself, and what
    /// the set values own. O(chunks) — the owned part is kept as values are written.
    pub fn heap_bytes(&self) -> usize {
        let slots: usize = self
            .chunks
            .iter()
            .map(|c| c.capacity() * std::mem::size_of::<Option<T>>())
            .sum();
        self.chunks.capacity() * std::mem::size_of::<Vec<Option<T>>>() + slots + self.owned
    }
}

impl<T> Default for PerRow<T> {
    /// No rows at all — paired with an empty diff. Spelled out rather than derived
    /// because `T` need not be `Default`, and it is what `std::mem::take` needs.
    fn default() -> Self {
        Self::blank(0)
    }
}

impl<T> PerRow<Vec<T>> {
    /// This row's values as a slice, empty when the row has none — what the render
    /// wants, since "not computed" and "computed to nothing" draw identically.
    pub fn slice(&self, row: usize) -> &[T] {
        self.get(row).map_or(&[], Vec::as_slice)
    }
}

/// One row as a build PUSHES it — the input row, and nothing a built diff holds. Its
/// text is COPIED into the diff's text arena when it is pushed (`DiffRows::push`), and
/// a built diff's rows are read through `DiffLines` (`line(i)` gives a `LineRef`,
/// `kind(i)`/`text(i)` a field). The fields are private to `diff`, so nothing outside
/// it can read a stored row any other way: that is what let the representation behind
/// `DiffLines` change without a reader noticing.
///
/// Only the rows a builder assembles itself come through here — the commit header, a
/// virtual row's title, the file-name rows: a handful per file. A patch row is written
/// from its parts straight into the arena (`DiffRows::push_parts`) and never is a
/// `DiffLine`, which is what keeps the build free of a per-row allocation.
#[derive(Clone)]
pub struct DiffLine {
    /// The line text, owned until the push copies it into the arena.
    text: String,
    kind: LineKind,
    /// This row's line numbers in the pre- and post-image, straight from git2's
    /// own `DiffLine` — the stable identity a scroll anchor re-finds a line by
    /// after a settings change reshapes the diff. `NonZeroU32` because git's
    /// line numbers are 1-based, so the niche keeps each `Option` at 4 bytes
    /// rather than 8 on the hottest struct in the program.
    ///
    /// `Context` carries both, `Add` only `new_lineno`, `Del` only `old_lineno`.
    /// Structural rows carry `None` on both — and so do git's EOF/binary marker
    /// rows, which are `LineKind::Context` but are filtered out by origin in
    /// `append_diff_body`.
    old_lineno: Option<NonZeroU32>,
    new_lineno: Option<NonZeroU32>,
}

impl DiffLine {
    /// `impl Into<String>` so a `format!` result is moved in rather than copied. The
    /// patch pass does NOT come through here — see `DiffRows::push_parts`, which writes
    /// a row's parts straight into the arena.
    pub fn new(text: impl Into<String>, kind: LineKind) -> Self {
        Self {
            text: text.into(),
            kind,
            old_lineno: None,
            new_lineno: None,
        }
    }

    /// `new` plus git's line numbers, for a suite assembling numbered rows by hand.
    /// Test-only: the app's numbered rows are patch rows, which the build and the
    /// store's decoder write straight into the arena with their numbers
    /// (`DiffRows::push_parts`, `ArenaWriter::push_parts`) and never as a `DiffLine`.
    #[cfg(test)]
    pub fn with_linenos(
        text: impl Into<String>,
        kind: LineKind,
        old_lineno: Option<NonZeroU32>,
        new_lineno: Option<NonZeroU32>,
    ) -> Self {
        Self {
            old_lineno,
            new_lineno,
            ..Self::new(text, kind)
        }
    }
}

/// The line-number gutter's shape for one diff: the digits each side needs.
///
/// Derived from the whole diff — `measure` reads it off the rows' summary
/// (`DiffLines::max_linenos`), O(1), on every frame that draws the gutter — and applied
/// to every row, so the numbers stand in a column rather than each file — or each row
/// — sizing its own. That is the rule the commit list's `MetaCols` follows,
/// for the same reason: a width taken from each row's own text makes every column
/// left of the widest field step in and out as the list scrolls.
///
/// The default is zero-width, which is exactly what "the gutter is off" renders
/// as — `chars` is 0 and `write` emits nothing — so no caller needs a second
/// is-it-on test beside the one that picks the value.
///
/// Nothing here is a diff SETTING: the numbers come from data every built diff
/// already carries (`DiffLines::linenos`, recorded for the scroll anchor and
/// encoded in the persistent store), so turning the gutter on changes no diff, no
/// cache key and no stored entry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LineNoGutter {
    old: usize,
    new: usize,
}

impl LineNoGutter {
    /// The widest number on each side of `lines`. A side no row carries — a
    /// commit that only adds files has no pre-image number anywhere — gets no
    /// column at all rather than a zero-width one with a separator after it.
    ///
    /// Reads `DiffLines::max_linenos`, the summary the rows were built with, so
    /// it costs nothing however many rows there are: it runs every frame the
    /// gutter is on, and a scan would be 183ms over a 76.5M-row diff.
    pub const fn measure(lines: &DiffLines) -> Self {
        let (old, new) = lines.max_linenos();
        Self {
            old: Self::digits(old),
            new: Self::digits(new),
        }
    }

    /// Decimal digits in `n` — and none at all for 0, which is how "no row
    /// carries this side" reaches `side_chars` as "no column".
    const fn digits(n: u32) -> usize {
        if n == 0 { 0 } else { n.ilog10() as usize + 1 }
    }

    /// The rendered width in characters. Every patch row gets exactly this many
    /// from `write`, so it is what the pane adds to its content width — an
    /// over-estimate for the header rows above the first file, which take none,
    /// and harmless there: it only ever leaves the horizontal scroll longer than
    /// the widest line, never shorter than it.
    pub const fn chars(self) -> usize {
        Self::side_chars(self.old) + Self::side_chars(self.new)
    }

    /// One side's contribution: its digits plus the space after them, and nothing
    /// at all when that side has no column. Shared by `chars` and `write` so the
    /// promised width and the drawn one cannot drift.
    const fn side_chars(digits: usize) -> usize {
        if digits == 0 { 0 } else { digits + 1 }
    }

    /// Append `line`'s gutter text: its two numbers right-aligned in their
    /// columns, blank where the row has none (an addition has no pre-image
    /// number, a hunk header has neither). Emits either nothing — for a row above
    /// the first file — or exactly `chars()` characters.
    pub fn write(self, line: LineRef<'_>, out: &mut String) {
        if !line.kind.in_patch() {
            return;
        }
        Self::write_side(out, line.old_lineno, self.old);
        Self::write_side(out, line.new_lineno, self.new);
    }

    /// The gutter as spaces, for a wrapped line's continuation row: the numbers
    /// belong to the LINE, not to each visual row it takes, so a continuation
    /// reserves the column and leaves it empty.
    ///
    /// Emits exactly what `write` would emit for the same line — nothing above
    /// the first file, `chars()` characters inside a patch — because both ask
    /// `in_patch` and both size from `chars`. A blank of the wrong width would
    /// step the wrapped body out of the column its first row set.
    pub fn blank(self, line: LineRef<'_>, out: &mut String) {
        if !line.kind.in_patch() {
            return;
        }
        out.extend(std::iter::repeat_n(' ', self.chars()));
    }

    fn write_side(out: &mut String, n: Option<NonZeroU32>, digits: usize) {
        if digits == 0 {
            return;
        }
        match n {
            // Writing into a `String` is infallible.
            Some(n) => {
                use std::fmt::Write as _;
                let _ = write!(out, "{:>digits$} ", n.get());
            }
            None => out.extend(std::iter::repeat_n(' ', Self::side_chars(digits))),
        }
    }
}

/// Terminal width the diffstat block's bars are scaled into — libgit2's `to_buf`
/// argument, kept at the 80 this always passed. Not the pane's width: the block is a
/// fixed piece of text inside a horizontally scrolling diff, so re-scaling it as the
/// window resized would reflow rows the reader is looking at.
const STAT_WIDTH: usize = 80;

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

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LineKind {
    Context,
    Add,
    Del,
    Hunk,
    Meta,
    FileMeta,
    FileName,
    Stat,
    /// A structural blank/separator line (header spacing, stat-block trailer) —
    /// NOT diff content, so `is_code()` is false and the highlighter skips it.
    /// Patch-context blank lines inside a hunk stay `Context`.
    Blank,
}

impl LineKind {
    /// Code lines (additions, deletions, context) are the ones we syntax
    /// highlight; structural lines (hunk/file headers, stats) are not.
    pub const fn is_code(self) -> bool {
        matches!(self, Self::Add | Self::Del | Self::Context)
    }

    /// Rows belonging to a file's patch — the ones the line-number gutter
    /// reserves its column on, whether or not they have a number to put in it (a
    /// hunk header has none, git's EOF marker has none, both sit inside a patch).
    /// The commit message, the diffstat block and the blanks between them are
    /// above the first file and keep column 0, so turning the gutter on does not
    /// indent the message by the width of a line number.
    pub const fn in_patch(self) -> bool {
        matches!(
            self,
            Self::Add | Self::Del | Self::Context | Self::Hunk | Self::FileMeta | Self::FileName
        )
    }
}

#[derive(Clone)]
pub struct FileEntry {
    pub path: String,
    /// For a `Renamed`/`Copied` delta, the source path (old side) when it differs
    /// from `path`; `None` otherwise. Display-only — `path` (the new side) stays
    /// the identity/patch-boundary key. A write must NOT act on this without
    /// first asking `ApplyRequest::rename_source`: for a copy it names a
    /// bystander file. (Not the same thing as `main.rs`'s free `rename_source`,
    /// which is the `--follow` tracer.)
    pub old_path: Option<String>,
    /// `path` and `old_path` as raw bytes — the real filesystem/git identity.
    /// The display strings above go through `from_utf8_lossy`, which is fine for
    /// drawing but useless for acting: a non-UTF-8 name comes back with U+FFFD
    /// where its bytes were, so using it as a path or pathspec silently matches
    /// nothing. Every write goes through these.
    pub path_bytes: Vec<u8>,
    pub old_path_bytes: Option<Vec<u8>>,
    /// The delta's status, as the pane displayed it. Carried because a write
    /// cannot be decided from the paths alone: `old_path` means "the file moved
    /// from here" for a `Renamed` delta but "this was copied from that unrelated
    /// file" for a `Copied` one, and a whole-file Stage must know whether the
    /// pane showed a deletion before it records one.
    pub status: git2::Delta,
    /// Did git treat this file as binary? Set from libgit2's own `'B'` patch
    /// origin during printing, not from `DiffDelta::flags()` — the BINARY flag is
    /// only settled while the diff is generated, and the delta loop that builds
    /// these entries runs before that. A binary file has no source lines, so the
    /// highlighter skips it: tokenizing "Binary files … differ" is pointless, and
    /// reporting a missing grammar for `.png` would advise a config change that
    /// could never help.
    pub is_binary: bool,
    /// Did a `diff.<driver>.textconv` produce this file's patch body?
    ///
    /// A converted hunk names coordinates in text that exists in no file and no
    /// blob, so `apply.rs` refuses a HUNK click on it (`TextconvNotApplicable`) —
    /// otherwise the regenerated raw diff matches nothing and the click reports
    /// `Stale`, "the file has changed since this diff was shown", which is false and
    /// permanently so. Carried on the entry rather than re-derived from the driver
    /// config at click time, because a driven path whose delta was left unconverted
    /// (a symlink, a gitlink, a failed driver) still applies by hunk perfectly well.
    pub is_converted: bool,
    /// The new side's blob id as the pane showed it, where libgit2 knew one — for an
    /// untracked file, the hash of the content displayed. What a hunk click on one is
    /// checked and staged against (`apply::stage_untracked_as_shown`): its only hunk is
    /// the whole file, so no range can say whether the file still says what was shown.
    pub new_blob: Option<git2::Oid>,
    pub additions: usize,
    pub deletions: usize,
    /// `Some(n)`: this file's patch starts at `diff_lines[n]`. `None`: the file
    /// has no patch body — a real, occurring case: under `ignore_ws` a file
    /// whose every change is whitespace-only stays listed but loses its whole
    /// patch body (see `a_file_without_a_patch_body_falls_to_the_previous_header`
    /// / `a_leading_file_without_a_patch_body_falls_to_the_next_header`).
    /// `resolve_anchor`'s rungs 3 and 4 are the consumer: a bodyless file is why
    /// a scroll anchor falls back to a header instead of a line.
    pub diff_line_idx: Option<usize>,
}

/// What `DiffData::into_parts` splits into: the rows, their spans, the files, the
/// precomputed width and the textconv flag. Named because a five-value tuple in a
/// signature says nothing about which value is which.
pub type DiffParts = (Arc<DiffLines>, RowSpans, Arc<Vec<FileEntry>>, usize, bool);

pub struct DiffData {
    /// The rows, shared rather than owned: immutable from the moment a build returns,
    /// so the pane, the cache and the highlight worker all hold the same allocation and
    /// every hand-off between them is a refcount bump. `order_files` never writes them:
    /// it REPLACES this `Arc` with new rows over the same text arena, so a worker still
    /// holding the old one keeps reading the order it was handed.
    pub lines: Arc<DiffLines>,
    /// The rows' syntax spans, indexed alongside `lines`. Part of the diff because the
    /// LRU deliberately hands a revisited commit its colour back (see
    /// `install_preferring_cache`); deliberately NOT part of the persistent store,
    /// whose entries are theme-independent.
    pub spans: RowSpans,
    pub files: Arc<Vec<FileEntry>>,
    /// Widest line in characters — sizes the virtualized diff's horizontal
    /// scroll content (only visible rows are laid out, so egui can't otherwise
    /// know an off-screen line is wide; assumes a monospace diff font). Computed
    /// at build time — on whatever worker built the diff — so installing a diff
    /// never rescans every line on the UI thread, and on the build path
    /// accumulated row by row as they are pushed (`DiffRows`) rather than by a
    /// second traversal once the build is over, which walks rows that are
    /// cache-cold by then.
    pub max_chars: usize,
    /// A `diff.<driver>.textconv` was configured for one of these files and could
    /// not be run, so that file fell back to its raw body.
    ///
    /// git dies outright there and shows nothing; gitkay shows what it can and
    /// records the fact here, because a fallen-back diff must NOT be written to the
    /// persistent store (`main::worth_persisting`) — a driver missing on this
    /// machine today would otherwise be served from disk for weeks after it is
    /// installed. Deliberately absent from the store's byte layout: an entry on disk
    /// has it false by construction, since a failed one is never written.
    pub textconv_failed: bool,
}

impl DiffData {
    /// Approximate heap bytes held: the rows and their text arena (exact, O(chunks) —
    /// see `DiffLines::heap_bytes`), the spans (kept by `PerRow`), and the file list.
    /// The diff cache's weight. O(chunks + files), so weighing a diff never touches its
    /// rows on the UI thread.
    pub fn heap_bytes(&self) -> usize {
        let files = self.files.capacity() * std::mem::size_of::<FileEntry>()
            + self
                .files
                .iter()
                .map(|f| {
                    f.path.capacity()
                        + f.old_path.as_ref().map_or(0, String::capacity)
                        + f.path_bytes.capacity()
                        + f.old_path_bytes.as_ref().map_or(0, Vec::capacity)
                })
                .sum::<usize>();
        self.lines.heap_bytes() + self.spans.heap_bytes() + files
    }

    /// `with_max_chars` with the widest line rescanned off the finished rows.
    ///
    /// Test-only, and that is the point of `DiffRows`: the build path accumulates the
    /// same value as it pushes, so nothing in the app traverses a finished diff to get
    /// it. What is left is a suite assembling rows by hand, which has nothing to hand
    /// over.
    #[cfg(test)]
    pub fn new(lines: Vec<DiffLine>, files: Vec<FileEntry>) -> Self {
        let max_chars = lines.iter().map(|l| row_chars(&l.text)).max().unwrap_or(0);
        Self::with_max_chars(lines.into(), files, max_chars)
    }

    /// Finalize a diff whose widest line is already known: the build path, where
    /// `DiffRows` measured every row as it was pushed, and the persistent store's
    /// decoder, which encodes the value.
    ///
    /// Neither derived per-row value is computed here: spans start blank (the
    /// highlighter fills them, in viewport order) and emphasis is not even part of a
    /// diff — the UI fills one window at a time (`emphasize_rows`), so no builder or
    /// worker ever pays the LCS for lines nobody looks at.
    ///
    /// `textconv_failed` is stated `false` — true by construction for the decoder (a
    /// failed diff is never written), and overwritten straight afterwards by
    /// `build_diff_data`, which is holding the flag its own pass just returned. NOT for
    /// the display round-trip, which has a flag to carry and no builder beside it to
    /// take it from: see `into_parts`. This constructor used to serve that too, and
    /// stating `false` here laundered a transient textconv failure straight past
    /// `cache_diff`'s guard and back into the LRU, for the one diff most likely to be
    /// revisited.
    pub fn with_max_chars(lines: DiffLines, files: Vec<FileEntry>, max_chars: usize) -> Self {
        Self {
            // The one place a diff's span slots are allocated against its rows, which
            // is what keeps "index i means row i" true for everything downstream.
            spans: RowSpans::blank(lines.len()),
            lines: Arc::new(lines),
            files: Arc::new(files),
            max_chars,
            textconv_failed: false,
        }
    }

    /// Split into the parts `GitkApp` holds separately while a diff is on screen.
    ///
    /// Paired with `from_parts`, and both destructure/construct `Self` exhaustively so
    /// a field added to `DiffData` is a compile error in BOTH directions. That is the
    /// point: the display boundary is where a field quietly dies. `textconv_failed`
    /// already did — the reassembly went through `with_max_chars`, which states it
    /// `false`, and the flag had to be patched back by hand afterwards by a caller that
    /// remembered to. A new field would be lost the same way, silently, and for a diff
    /// that is then cached and served.
    pub fn into_parts(self) -> DiffParts {
        let Self {
            lines,
            spans,
            files,
            max_chars,
            textconv_failed,
        } = self;
        (lines, spans, files, max_chars, textconv_failed)
    }

    /// Reassemble what `into_parts` split — the stash path returning the *displayed*
    /// diff to the cache, so nothing is rescanned on the UI thread (which is what
    /// build-time `max_chars` exists to avoid). Every part moves: the rows and the
    /// spans go back to the cache as they are, which is what makes a revisit restore a
    /// diff's colour instead of re-tokenizing it.
    pub fn from_parts(
        lines: Arc<DiffLines>,
        spans: RowSpans,
        files: Arc<Vec<FileEntry>>,
        max_chars: usize,
        textconv_failed: bool,
    ) -> Self {
        // The one invariant the split gave up on being structural: index `i` has to mean
        // row `i` in both, so the two lengths have to agree. Every writer goes through
        // `PerRow`, so this is the only place they could be paired wrongly at all.
        debug_assert_eq!(
            spans.rows(),
            lines.len(),
            "a diff's spans must have a slot per row"
        );
        Self {
            lines,
            spans,
            files,
            max_chars,
            textconv_failed,
        }
    }

    /// An empty diff — returned when a git2 operation fails (the error is logged
    /// at the call site before returning this).
    pub fn empty() -> Self {
        Self::with_max_chars(DiffLines::default(), Vec::new(), 0)
    }

    /// Did the build that produced this fail? A real build always has rows — at least
    /// its header — so no rows means `empty()` came back from an error. Transient
    /// errors (EMFILE, a pack replaced under `git gc`) are exactly what this covers,
    /// so a failed build is kept out of every cache and every stats route: served from
    /// either, a blank pane or "0 files" would outlive the error.
    pub fn build_failed(&self) -> bool {
        self.lines.is_empty()
    }
}

/// Byte length of the leading directory segments that `a` and `b` share, ending at a
/// `/` — whole-segment, so `x/foo/` and `x/bar/` share `x/` (2) while `src2/` and
/// `src/` share nothing (0). Multibyte-safe: only ASCII `/` is a boundary, and a `/`
/// byte cannot occur inside a multi-byte UTF-8 sequence, so the result always lands on
/// a character boundary.
///
/// This is libgit2's `git_fs_path_common_dirlen`, and three callers in two layers want
/// exactly it: the diffstat block's `dir/{old => new}` factoring (a port, where
/// agreeing with libgit2 is the requirement), the file sidebar's dimming of the
/// ancestor a directory header repeats from the one above it, and `rename_brace`. It
/// lives here because that is the layer both of the others already depend on — as two
/// copies, the port and the sidebar's could have disagreed about a rename displayed one
/// above the other in the same window.
pub const fn common_dir_prefix_len(a: &str, b: &str) -> usize {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut pfx = 0;
    let mut i = 0;
    while i < a.len() && i < b.len() && a[i] == b[i] {
        if a[i] == b'/' {
            pfx = i + 1;
        }
        i += 1;
    }
    pfx
}

/// One row's width in characters. NOT `text.len()`: that is exact for ASCII and three
/// times too wide for CJK, and this value sizes the horizontal scroll range.
fn row_chars(text: &str) -> usize {
    text.chars().count()
}

/// Fold one row into a running widest-row maximum.
///
/// The character walk runs only where the row's BYTE length could beat the maximum,
/// which retires it for essentially every row: a character is never fewer bytes than
/// one, so a row no longer in bytes than the maximum cannot be wider in characters —
/// the same inequality `diff::wrap` builds its whole index on. The widest row turns up
/// early in a build and every row after it costs one `usize` comparison, where this
/// used to decode every character of every row pushed.
fn widen(max: &mut usize, text: &str) {
    if text.len() > *max {
        *max = (*max).max(row_chars(text));
    }
}

/// The rows a diff build is accumulating, with the widest one measured as they go.
///
/// `DiffData::max_chars` sizes the pane's horizontal scroll range, and `DiffData::new`
/// derives it by rescanning every row once the build has finished — a second traversal
/// of rows that are cache-cold by then, measured at 16ms per 900k lines and so ~1.4s on
/// a 76.5M-line diff. Measured at the push instead, the text is the one the builder
/// just wrote.
///
/// A type rather than a running counter carried beside the `Vec`, for two reasons.
/// Every row a build emits goes through `push_parts`/`push`/`extend`/`set`, so none
/// can be added without being measured — the commit-message header and the diffstat
/// block are as able to hold the widest row as a patch line is, and a missed one
/// under-reports, which is the direction that truncates the scroll range. And the
/// three signatures that carry the rows (`append_diff_body`, `push_patch_line`,
/// `emit_converted`) gain no argument for it — `append_diff_body` sits at clippy's
/// limit already.
///
/// A patch row is written from its PARTS (`push_parts`: the `+`/`-` marker and the
/// piece), so no caller assembles a row's text: the parts are copied straight into the
/// arena's tail, and where a row's text lives is this type's business.
struct DiffRows {
    /// The rows and their text, written straight into the arena's tail: a patch row's
    /// parts are copied there once and nothing is allocated for the row itself.
    arena: ArenaWriter,
    max_chars: usize,
}

/// One split-pass worker's rows and what was measured over them. Opaque outside
/// `DiffRows`: the merge hands it to `extend_measured` whole, so what a part carries can
/// change without its users noticing.
struct RowsPart {
    rows: Vec<Row>,
    text: TextArena,
    max_chars: usize,
}

impl RowsPart {
    /// Did the worker write no rows at all — a delta whose patch printed nothing?
    const fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
}

/// A point in a `DiffRows` a build can rewind to: the arena's position, and the widest
/// row seen at that point — see `DiffRows::rewind`.
#[derive(Clone, Copy)]
struct RowMark {
    arena: ArenaMark,
    max_chars: usize,
}

/// The limits a build's arena is cut under: `ArenaLimits::DEFAULT` in the app. Read on
/// the thread that starts the build, so a split pass reads it once and hands it to its
/// workers.
#[cfg(not(test))]
const fn build_limits() -> ArenaLimits {
    ArenaLimits::DEFAULT
}

/// The test build's limits: the default, unless a test has shrunk them
/// (`tests::with_build_limits`) so that running out of chunk indices — 65,536 chunks of
/// 64 MiB in the app — happens on a fixture of tens of thousands of rows.
#[cfg(test)]
fn build_limits() -> ArenaLimits {
    tests::forced_build_limits().unwrap_or(ArenaLimits::DEFAULT)
}

impl DiffRows {
    /// Start from rows the caller assembled itself — a diff's header block — measuring
    /// them: a commit message line is routinely the widest row in a small diff.
    fn new(lines: Vec<DiffLine>) -> Self {
        Self::start(build_limits(), lines)
    }

    /// An empty `DiffRows` cutting its text under `limits` — a test's small chunk cap.
    #[cfg(test)]
    fn with_limits(limits: ArenaLimits) -> Self {
        Self::start(limits, Vec::new())
    }

    fn start(limits: ArenaLimits, lines: Vec<DiffLine>) -> Self {
        let mut rows = Self {
            arena: ArenaWriter::new(limits),
            max_chars: 0,
        };
        rows.extend(lines);
        rows
    }

    const fn len(&self) -> usize {
        self.arena.len()
    }

    /// One row whose text is the concatenation of `parts` — a patch row is its `+`/`-`
    /// marker and its piece, and the caller hands them over apart. They are copied into
    /// the arena's tail, and the text measured is the one stored there.
    fn push_parts(
        &mut self,
        kind: LineKind,
        old_lineno: Option<NonZeroU32>,
        new_lineno: Option<NonZeroU32>,
        parts: &[&str],
    ) {
        let text = self.arena.push_parts(kind, old_lineno, new_lineno, parts);
        widen(&mut self.max_chars, text);
    }

    /// A row the caller already holds — a header or file-name row — copied in.
    fn push(&mut self, line: DiffLine) {
        let DiffLine {
            text,
            kind,
            old_lineno,
            new_lineno,
        } = line;
        self.push_parts(kind, old_lineno, new_lineno, &[text.as_str()]);
    }

    fn extend(&mut self, lines: impl IntoIterator<Item = DiffLine>) {
        for line in lines {
            self.push(line);
        }
    }

    /// `n` empty placeholder rows for `set` to fill once the counts they state are
    /// final — the diffstat block, which is drawn above the patch but counts what the
    /// patch pass finds. Empty, so they widen nothing and write no text until they are
    /// written.
    fn reserve_blank(&mut self, n: usize, kind: LineKind) {
        self.arena.reserve_blank(n, kind);
    }

    /// Write `text` into a row `reserve_blank` put there, as a `kind` row with no line
    /// numbers, measuring it. Out of range is a no-op, as the `get_mut` this replaced
    /// was: the reservation is exact by construction, and a mismatch must not panic in
    /// the middle of a build.
    fn set(&mut self, i: usize, kind: LineKind, text: &str) {
        if let Some(text) = self.arena.set(i, kind, text) {
            widen(&mut self.max_chars, text);
        }
    }

    const fn mark(&self) -> RowMark {
        RowMark {
            arena: self.arena.mark(),
            max_chars: self.max_chars,
        }
    }

    /// Drop everything pushed since `mark` — rows and text — INCLUDING its contribution
    /// to the widest row. A running maximum cannot be un-maxed by truncating alone, and
    /// what a rewind drops is a half-written converted patch about to be replaced by
    /// the raw body — leaving its width behind would size the scroll range for text no
    /// longer on screen.
    fn rewind(&mut self, mark: RowMark) {
        self.arena.rewind(mark.arena);
        self.max_chars = mark.max_chars;
    }

    /// Append a worker's rows, ALREADY measured, with what was measured over them.
    ///
    /// The one way into this type that does not measure, and it does not weaken the
    /// rule the others keep: a `RowsPart` is only made by `finish_part`, so it carries
    /// both the rows and the two facts a `push` derived from them. It exists for the
    /// parallel patch pass, whose workers each accumulate into a `DiffRows` of their
    /// own — re-deriving at the merge would be a second traversal of every row of the
    /// diff, on the thread that just avoided the first. The part's large chunks are
    /// adopted rather than copied (`ArenaWriter::append`).
    fn extend_measured(&mut self, part: RowsPart) {
        self.max_chars = self.max_chars.max(part.max_chars);
        self.arena.append(part.rows, part.text);
    }

    /// The rows and what was measured over them, for `build_diff_data`. Fails when the
    /// text needed more chunks than a `u16` names — the build fails rather than wrap.
    ///
    /// The rows grew by doubling, so up to half the buffer is spare; `ArenaWriter::finish`
    /// shrinks them, since a diff's row array outlives the build by the whole session it
    /// is cached for.
    fn finish(self) -> Result<(DiffLines, usize), ArenaFull> {
        let (rows, text) = self.arena.finish()?;
        Ok((DiffLines::from_arena(rows, text), self.max_chars))
    }

    /// A split-pass worker's rows, for the merge to append with `extend_measured`.
    fn finish_part(self) -> Result<RowsPart, ArenaFull> {
        let (rows, text) = self.arena.finish()?;
        Ok(RowsPart {
            rows,
            text,
            max_chars: self.max_chars,
        })
    }
}

/// Diff rendering options. `context`/`ignore_ws`/`ignore_blank_lines` shape the git diff
/// itself (via `diff_opts`); `show_stats` is a config-driven presentation flag (whether
/// the diffstat block is emitted) and is NOT read by `diff_opts`.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct DiffSettings {
    pub context: u32,
    pub ignore_ws: bool,
    /// git's `--ignore-blank-lines`: a line that is blank on one side and absent on the
    /// other is not a change. Separate from `ignore_ws`, which only collapses whitespace
    /// WITHIN a line and so leaves an added or removed blank line a change of its own.
    pub ignore_blank_lines: bool,
    pub show_stats: bool,
    pub detect_renames: bool,
    pub detect_copies: bool,
    /// Run `diff.<driver>.textconv` when `.gitattributes` names a driver for a
    /// path, as git does (`[diff] textconv`, on by default).
    ///
    /// A field HERE rather than a loose config bool, and that is the whole reason
    /// it lives in this struct: `DiffCacheKey` embeds a `DiffSettings` and derives
    /// `Hash`, so it joins the in-memory cache key with no second edit site, the
    /// config reload's whole-struct comparison triggers the re-diff for free, and
    /// `diff_store::entry_key`'s exhaustive destructuring makes forgetting it in the
    /// on-disk key a compile error rather than a silent stale hit.
    pub textconv: bool,
    /// Drop every FULLY deleted file's rows from the pane (`hidden_deletions`), keeping
    /// its `FileEntry` and its counts. A row-emission choice, not a `diff_opts` input —
    /// the shape `show_stats` has — so no `git2::Diff` ever sees it: not the stats
    /// column's, not an action diff's.
    pub hide_deleted: bool,
}

pub fn diff_opts(settings: DiffSettings) -> DiffOptions {
    let mut opts = DiffOptions::new();
    opts.context_lines(settings.context)
        .ignore_whitespace(settings.ignore_ws)
        .ignore_blank_lines(settings.ignore_blank_lines);
    opts
}

/// The toolbar's label for `DiffSettings::ignore_ws`. Named here rather than at the
/// checkbox because a refusal has to send the reader to a control they can find, so
/// `hiding_label` and `main`'s toolbar have to say the same word.
pub const IGNORE_WS_LABEL: &str = "Ignore whitespace";

/// The toolbar's label for `DiffSettings::ignore_blank_lines`. See `IGNORE_WS_LABEL`.
pub const IGNORE_BLANK_LINES_LABEL: &str = "Ignore blank lines";

/// The toolbar's label for `DiffSettings::hide_deleted`.
pub const HIDE_DELETED_LABEL: &str = "Hide deleted files";

impl DiffSettings {
    /// `self` with every option that HIDES real changed lines turned off — today
    /// `ignore_ws` and `ignore_blank_lines`, both of which turn changed lines into
    /// context. The shape a patch has to be generated in to be applied: a diff that
    /// does not describe the file's real content cannot be written to it.
    ///
    /// One list rather than a field spelled out per site, because both places that ask
    /// are the write layer's — `apply` generates through this, and its refusal path asks
    /// `hiding_label` which of them hid the changes the reader clicked on.
    ///
    /// **Destructured exhaustively, and so is `hiding_label`** — load-bearing rather
    /// than stylistic, the same discipline `diff_store::entry_key` and `stats_relevant`
    /// keep. A field added to `DiffSettings` fails to build in both until someone has
    /// decided whether it hides content; named field by field, an option that hides some
    /// and is forgotten here writes a patch the reader never saw, which is the one
    /// failure in this file that costs uncommitted work rather than a stale cache row.
    pub const fn showing_all_content(self) -> Self {
        let Self {
            context,
            ignore_ws: _,
            ignore_blank_lines: _,
            show_stats,
            detect_renames,
            detect_copies,
            textconv,
            hide_deleted,
        } = self;
        Self {
            context,
            ignore_ws: false,
            ignore_blank_lines: false,
            show_stats,
            detect_renames,
            detect_copies,
            textconv,
            // Kept: it drops rows, not deltas — an action diff is a raw `git2::Diff`
            // and never sees it.
            hide_deleted,
        }
    }

    /// Every option `showing_all_content` would turn off that is currently ON: the name
    /// the toolbar gives it, so a refusal can point at a control the reader can find,
    /// paired with `self` carrying **just that one** cleared and the rest left as the
    /// display has them.
    ///
    /// That pairing is what lets the write layer name the option actually responsible
    /// rather than the first one ticked. `hiding_label` alone answered "which control do
    /// I blame?" with "the first that is on", so a reader with both ticked was sent to
    /// untick whitespace for a hunk that blank-line hiding had merged — they untick,
    /// retry, and are refused again naming the other. Clearing each in turn and asking
    /// whether the clicked hunk survives distinguishes them; see `apply::apply_hunk`.
    ///
    /// Empty when the display is already showing every change, which is what makes it
    /// the guard on the refusal path.
    ///
    /// **Destructured exhaustively, like `showing_all_content`, and for the same
    /// reason** — the two must agree on the list, and a new option has to be looked at
    /// in both before it compiles.
    pub fn hiding_options(self) -> Vec<(&'static str, Self)> {
        let Self {
            ignore_ws,
            ignore_blank_lines,
            context: _,
            show_stats: _,
            detect_renames: _,
            detect_copies: _,
            textconv: _,
            // Not listed: it hides whole FILES' rows, never a hunk the reader can click,
            // so no refusal can be its fault — and listing it would make `hiding_label`
            // answer with it alone on, sending stale clicks through the probes.
            hide_deleted: _,
        } = self;
        let mut out = Vec::new();
        if ignore_ws {
            out.push((
                IGNORE_WS_LABEL,
                Self {
                    ignore_ws: false,
                    ..self
                },
            ));
        }
        if ignore_blank_lines {
            out.push((
                IGNORE_BLANK_LINES_LABEL,
                Self {
                    ignore_blank_lines: false,
                    ..self
                },
            ));
        }
        out
    }

    /// The option to name when nothing has singled one out — the first that is on.
    /// Derived from `hiding_options` rather than repeating its list, so "which options
    /// hide content" is stated once.
    pub fn hiding_label(self) -> Option<&'static str> {
        self.hiding_options().first().map(|&(label, _)| label)
    }
}

/// `diff_opts` scoped to `paths` — the settings + pathspec pair that every diff
/// call site needs before handing options to git2.
pub fn scoped_diff_opts(settings: DiffSettings, paths: &[String]) -> DiffOptions {
    let mut opts = diff_opts(settings);
    apply_pathspec(&mut opts, paths);
    opts
}

/// Coalesce renamed/copied files in a freshly built diff, per the diff settings.
/// No-op when both toggles are off. Renames are cheap; copies use plain `-C`
/// (`DiffFindOptions::copies`, no `copies_from_unmodified`): a deleted file is
/// an ordinary, unconditionally eligible copy source, not a special case
/// requiring modification. `diff_tform.c`'s `is_rename_source` takes `Deleted`
/// and `Typechange` outright, takes `Modified` only under `-C`, admits an
/// unmodified one only under `--find-copies-harder` (not requested here), and
/// rejects the rest — `Added`, `Untracked`, `Ignored`, `Unreadable`,
/// `Conflicted`, plus anything whose old mode is not a blob. Only the first
/// three statuses arise on the commit path; the others matter for the workdir
/// and index diffs. The same deleted entry can be claimed as an exact rename's
/// source AND, separately, as a copy source for a second, less-similar
/// addition (`tgt2src_copy` is filled from every eligible source regardless of
/// what else claims it), so a copy's `old_path_bytes` can name a source that
/// has no entry of its own left in the diff — the case `resolve_anchor`'s
/// `Renamed` gate exists for. A detection error is logged and left non-fatal —
/// the diff simply stays in its raw add/delete form (mirrors `rename_source`).
/// A `find_similar` slower than this gets a line in the log.
///
/// Rename/copy detection scores add/delete pairs by hashing blob CONTENT, so its cost
/// tracks BYTES rather than the number of files — which makes it a candidate for a
/// large share of a build on a repo of gigabyte-scale blobs, and nothing currently
/// attributes any of a build's time to it. Thresholded rather than always-on because
/// `scoped_diff` is also what the commit-list stats column runs, eight workers wide, on
/// every visible row: an unconditional line per call would bury every other log to
/// report 61µs.
///
/// Well clear of anything ordinary — the whole of `scoped_diff` measured 61µs on a
/// 900k-line single-file diff — so a quiet log means detection is not the problem.
const SLOW_DETECT_SIMILAR: std::time::Duration = std::time::Duration::from_millis(250);

pub fn detect_similar(diff: &mut git2::Diff, settings: DiffSettings) {
    if !settings.detect_renames && !settings.detect_copies {
        return;
    }
    let mut find = git2::DiffFindOptions::new();
    find.renames(settings.detect_renames);
    find.copies(settings.detect_copies);
    if let Err(e) = diff.find_similar(Some(&mut find)) {
        log::warn!("gitkay: rename/copy detection failed: {e}");
    }
}

/// Which stage of a diff build is running.
///
/// The two are where a slow build actually spends its time, and each is one libgit2
/// call or loop — so this is as fine as an honest report gets, and only the second of
/// them has anything to count.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum DiffPhase {
    /// Building the git2 diff: the tree walk, then rename/copy detection.
    #[default]
    Preparing,
    /// Generating the patch, delta by delta. The one phase with a denominator.
    ///
    /// There used to be a `Summarising` phase between these two, for the `Diff::stats`
    /// pass — silent, and on a large commit a real share of the wait. That pass is
    /// gone (see `diffstat`), so the phase went with it rather than staying as a state
    /// nothing can reach.
    Patching,
}

impl DiffPhase {
    /// The sink stores the phase as the one bit it needs — "has the patch pass
    /// started?" — and this is where that becomes the reported phase. A third phase
    /// would have nowhere to live, which is the point: it has to be dealt with here
    /// rather than silently resolving to whichever value a wider code fell through to.
    const fn of(patching: bool) -> Self {
        if patching {
            Self::Patching
        } else {
            Self::Preparing
        }
    }
}

/// A live report from the diff build the reader is waiting on — what the
/// "Loading diff…" placeholder shows instead of nothing.
///
/// Atomics rather than a channel because the reader wants the CURRENT state, not
/// every state: the frame loop samples this when it paints, and a build that emits
/// thousands of file boundaries must not queue up messages nobody will read. Nothing
/// here is an input to the diff, so a lost update costs a frame of staleness and
/// nothing else — hence `Relaxed` throughout, and a poisoned path lock that drops the
/// name rather than panicking mid-build.
///
/// Only the FOREGROUND load carries one. The prefetch pool builds diffs nobody is
/// waiting on and the stats column builds dozens at once; neither has a placeholder
/// to fill in, so both leave it `None` and pay nothing at all.
#[derive(Default)]
pub struct DiffProgress {
    /// Has the patch pass started? One bit, because there are two phases and
    /// `DiffPhase` says why there will not be a third. A sink belongs to one build and
    /// only ever moves forward, so its default already IS `Preparing` and nothing has
    /// to write that — `start_patch` is the only writer.
    patching: std::sync::atomic::AtomicBool,
    files_done: std::sync::atomic::AtomicUsize,
    files_total: std::sync::atomic::AtomicUsize,
    /// The delta whose patch is being generated. A lock rather than an atomic because
    /// it is a path: written once per file, read once per frame.
    file: std::sync::Mutex<String>,
}

/// One sample of a `DiffProgress`, taken whole so the phase and the counts a frame
/// draws cannot come from two different moments.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct DiffProgressReport {
    pub phase: DiffPhase,
    /// Deltas whose patch generation has STARTED. A delta that prints no body prints
    /// no header either (libgit2 emits neither for an unchanged or empty one), so a
    /// finished build can leave this below `files_total` — the count is a position,
    /// not a percentage to be trusted to reach 100.
    pub files_done: usize,
    pub files_total: usize,
    pub file: String,
}

impl DiffProgress {
    /// Take a sample: phase, counts and the current path.
    pub fn report(&self) -> DiffProgressReport {
        use std::sync::atomic::Ordering::Relaxed;
        DiffProgressReport {
            phase: DiffPhase::of(self.patching.load(Relaxed)),
            files_done: self.files_done.load(Relaxed),
            files_total: self.files_total.load(Relaxed),
            file: self
                .file
                .lock()
                .map_or_else(|_| String::new(), |f| f.clone()),
        }
    }
}

/// The optional capabilities a build may use, besides the repo and the settings: the
/// textconv drivers, and the progress sink the foreground load reports into.
///
/// One value rather than two parameters because the pipeline it travels —
/// `get_diff_data` → `build_diff_data` → `append_diff_body` — already sat at clippy's
/// argument limit carrying the drivers alone, and because both answer the same
/// question: what else may this build reach for? A third capability now costs no
/// signature change anywhere.
///
/// Threaded as a parameter and never a global, for the reason the drivers always
/// were: a global would make `get_diff_data` depend on invisible process state, and
/// the suite needs per-repo drivers.
#[derive(Clone, Copy)]
pub struct BuildEnv<'a> {
    /// `Some` only when the reader has left `[diff] textconv` on AND this build is
    /// allowed to run external commands; `None` means "build the diff the way we
    /// always did", which is also what a repo with no drivers configured amounts to.
    pub tc: Option<&'a Textconv>,
    /// `Some` only for the one build a reader is sitting in front of.
    pub progress: Option<&'a DiffProgress>,
}

impl<'a> BuildEnv<'a> {
    /// Neither — every build nobody is watching, in a repo that drives nothing.
    ///
    /// `allow`, not `expect`: every caller is a test, and the two clippy gates
    /// disagree about that (see the note in AGENTS.md).
    #[allow(dead_code)]
    pub const NONE: Self = Self {
        tc: None,
        progress: None,
    };

    /// Drivers, no progress: the prefetch pool and the stats column.
    ///
    /// It takes the `Option` the field holds rather than offering a `&Textconv`
    /// overload beside it. Both spellings existed and said the same thing, and the
    /// second one was reachable only from tests.
    pub const fn of(tc: Option<&'a Textconv>) -> Self {
        Self { tc, progress: None }
    }

    /// Drivers (when configured) and a progress sink: the foreground diff load.
    pub const fn tracked(tc: Option<&'a Textconv>, progress: &'a DiffProgress) -> Self {
        Self {
            tc,
            progress: Some(progress),
        }
    }

    /// The patch pass is starting, over `total` deltas — the sink's only phase write,
    /// the preparing one being what a fresh sink already says.
    fn start_patch(self, total: usize) {
        use std::sync::atomic::Ordering::Relaxed;
        let Some(p) = self.progress else { return };
        p.files_total.store(total, Relaxed);
        p.patching.store(true, Relaxed);
    }

    /// A delta's patch is being generated.
    ///
    /// **Called from several threads at once when the pass is split**, which changes
    /// what each half of the placeholder means. The COUNT is unharmed — it was always
    /// "deltas whose patch generation has started", and `fetch_add` keeps that true
    /// however many workers there are. The NAME becomes *a* file being worked on rather
    /// than *the* one, so the "a three-line patch inside a 265MB blob sits on 1/1 for
    /// eleven seconds and the name says where the time is going" reading holds only for
    /// a build that did not split — and a split build is by definition not sitting on
    /// one file. Both are still honest; neither is precise in the way it was.
    fn enter_file(self, path: &[u8]) {
        let Some(p) = self.progress else { return };
        p.files_done
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Ok(mut f) = p.file.lock() {
            f.clear();
            f.push_str(&String::from_utf8_lossy(path));
        }
    }
}

/// Build a row's displayed diff.
pub fn get_diff_data(
    repo: &Repository,
    scope: &RowScope,
    settings: DiffSettings,
    env: BuildEnv<'_>,
) -> DiffData {
    // Working-tree rows diff the index / worktree; the range row diffs the two trees its
    // variant carries; a real commit diffs against its parent. Exhaustive over the enum,
    // so a new source can't silently fall through to the commit path.
    let oid = match scope.source {
        DiffSource::Uncommitted => return get_working_tree_diff(repo, settings, scope, env),
        DiffSource::Staged => return get_staged_diff(repo, settings, scope, env),
        DiffSource::Range(ends) => return get_range_diff(repo, ends, settings, scope, env),
        DiffSource::Commit(oid) => oid,
    };

    let commit = match repo.find_commit(oid) {
        Ok(c) => c,
        Err(e) => {
            log::warn!("gitkay: cannot load commit {oid}: {e}");
            return DiffData::empty();
        }
    };

    // Header
    let mut header = Vec::new();
    header.push(DiffLine::new(format!("commit {oid}"), LineKind::Meta));
    header.push(DiffLine::new(
        format!("Author: {}", commit.author()),
        LineKind::Meta,
    ));
    // Author date, like `git log`/`git show` — commit.time() is the committer
    // timestamp, which diverges on rebased/cherry-picked/amended commits.
    let t = commit.author().when();
    let date = format_commit_time(t.seconds(), t.offset_minutes(), true);
    if !date.is_empty() {
        header.push(DiffLine::new(format!("Date:   {date}"), LineKind::Meta));
    }
    header.push(DiffLine::new("", LineKind::Blank));
    // Lossy: a legacy-encoded message should render with replacement chars,
    // not vanish (message() errs on non-UTF-8).
    let msg = String::from_utf8_lossy(commit.message_bytes());
    for l in msg.lines() {
        header.push(DiffLine::new(format!("    {l}"), LineKind::Meta));
    }
    // The blank above (after the commit message) stays, so the message flows
    // straight into the diffstat/patch produced below.
    header.push(DiffLine::new("", LineKind::Blank));

    build_diff_data(
        repo,
        settings,
        scope,
        env,
        || header,
        &format!("commit {oid}"),
        |repo, opts| commit_parent_diff(repo, &commit, Some(opts)),
    )
}

/// A raw git path as a `Path`, without laundering it through a lossy `String`.
///
/// git stores paths as bytes and unix filesystems accept any byte but NUL and
/// `/`, so a name need not be valid UTF-8; this is the free reinterpret that
/// makes the whole write layer byte-exact. There is no portable equivalent, and
/// no portable fallback is offered: a lossy one would silently reintroduce the
/// "matches nothing, reports success" bug this exists to prevent. gitkay is
/// unix-only anyway (see the `compile_error!` in main.rs).
///
/// Here, in the layer every user sits on: the write layer, `textconv` — which hands
/// the same raw bytes to `get_attr_bytes` and to the driver, where an attribute lookup
/// on a laundered name matches the wrong rules — and the untracked-file tally.
pub fn path_from_bytes(bytes: &[u8]) -> &std::path::Path {
    use std::os::unix::ffi::OsStrExt;
    std::path::Path::new(std::ffi::OsStr::from_bytes(bytes))
}

/// The path for a diff delta as raw bytes — the new side, falling back to the old
/// side (deletions/renames), or empty if neither is set. Bytes (not a lossy `&str`)
/// so file identity survives non-UTF-8 names: `String::from_utf8_lossy` would map two
/// distinct non-UTF-8 paths to the same display string and collide them.
///
/// The new side's own `side_path_bytes`, named for the question its callers ask
/// ("which path is this delta?") rather than for the side. One rule, so the
/// fall-back order cannot drift between the two.
pub fn delta_path_bytes<'a>(delta: &git2::DiffDelta<'a>) -> &'a [u8] {
    side_path_bytes(delta, true)
}

/// Which deltas `DiffSettings::hide_deleted` drops from the pane, indexed like the
/// diff's deltas (and so like `files`). Hidden = `Deleted`, and no OTHER delta carries
/// its path: libgit2 splits a typechange into a delete and an add sharing one path
/// (gitkay never sets `include_typechange`), and hiding that delete would make a
/// symlink↔file change read as a new file.
///
/// Computed once per build and read by every emit site, so the sequential pass, the
/// split pass and the textconv sweep cannot disagree about which file is hidden.
fn hidden_deletions(diff: &git2::Diff<'_>, settings: DiffSettings) -> Vec<bool> {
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
fn push_patch_line(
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

/// Append a git2 diff (per-file stats, the optional diffstat block, then the patch
/// body) onto an already-started `lines`/`files` pair. The caller pushes whatever
/// header lines it wants first; everything from here on is identical for a commit
/// diff and a working-tree/index diff.
///
/// Returns whether any `diff.<driver>.textconv` FAILED — see `DiffData::textconv_failed`.
fn append_diff_body(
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
            // driver's conversion, whose counts are the file's — and then gives back
            // every row it wrote. Its counts live on its entry and survive the rewind.
            let mark = current_file_idx
                .filter(|fi| hidden[*fi])
                .map(|_| lines.mark());
            substituting = false;
            if let Some(fi) = current_file_idx {
                files[fi].diff_line_idx = Some(lines.len());
                // An untracked file's id exists only once its content has been read,
                // which is what printing it just did — the entry was built before.
                if files[fi].new_blob.is_none() {
                    files[fi].new_blob = Some(delta.new_file().id()).filter(|id| !id.is_zero());
                }
            }
            push_patch_line(lines, files, current_file_idx, &line);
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
                match emit_converted(lines, files, ctx, fi, &delta, header) {
                    Substitution::Done => substituting = true,
                    Substitution::Unconvertible => {}
                    Substitution::Failed => failed = true,
                }
            }
            if let (Some(mark), Some(fi)) = (mark, current_file_idx) {
                lines.rewind(mark);
                files[fi].diff_line_idx = None;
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
        if current_file_idx.is_some_and(|fi| hidden[fi]) {
            count_patch_line(files, current_file_idx, line.origin());
            return true;
        }
        push_patch_line(lines, files, current_file_idx, &line);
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
            // pass; it wrote nothing, so it is not moved to the end either.
            let mark = hidden[fi].then(|| lines.mark());
            match emit_converted(lines, files, ctx, fi, &delta, header) {
                Substitution::Done if mark.is_none() => swept.push(fi),
                Substitution::Done | Substitution::Unconvertible => {}
                Substitution::Failed => failed = true,
            }
            if let Some(mark) = mark {
                lines.rewind(mark);
                files[fi].diff_line_idx = None;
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
struct DeltaPatch {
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
    // **Only the build a reader is waiting on.** The progress sink is what says so
    // (`BuildEnv::tracked` is the foreground load and nothing else), and it is the right
    // question twice over: the prefetch pool and the stats column are ALREADY parallel
    // across rows, so splitting one of their builds would take cores from the other
    // rows rather than from nobody, and it would multiply the transient blob memory the
    // heavy lane admits each row against.
    env.progress?;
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
    if let Some(forced) = tests::forced_parallel_workers() {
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
fn parallel_delta_patches(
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
                            let hide = hidden[i];
                            let ok = patch.print(&mut |_, _, line| {
                                let entry = std::slice::from_mut(&mut entry);
                                if hide {
                                    count_patch_line(entry, Some(0), line.origin());
                                } else {
                                    push_patch_line(&mut rows, entry, Some(0), &line);
                                }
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
fn delta_sizes(diff: &git2::Diff<'_>) -> Vec<(u64, u64)> {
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
struct PatchPass {
    failed: bool,
    sizes: Vec<(u64, u64)>,
}

/// Lay the workers' per-delta patches down in delta order, which is the order the
/// sequential pass emits them in.
///
/// Each delta's rows are contiguous and its counts are its own, so this is a
/// concatenation and two assignments — the whole reason the pass can be split at all.
fn merge_delta_patches(lines: &mut DiffRows, files: &mut [FileEntry], patches: Vec<DeltaPatch>) {
    for (fi, patch) in patches.into_iter().enumerate() {
        // Counts first and unconditionally: a delta `hidden_deletions` hides wrote no
        // rows but counted every line, and its sidebar `-N`, its diffstat line and the
        // column's numbers all read these. A delta that printed nothing at all carries
        // zeros, which its entry already holds.
        files[fi].additions = patch.entry.additions;
        files[fi].deletions = patch.entry.deletions;
        files[fi].is_binary = patch.entry.is_binary;
        // A delta with no rows — hidden, an option that hides changes suppressing every
        // hunk, an unchanged file — keeps `diff_line_idx: None`, exactly as the
        // sequential pass leaves it when the 'F' callback never fires.
        if patch.part.is_empty() {
            continue;
        }
        files[fi].diff_line_idx = Some(lines.len());
        lines.extend_measured(patch.part);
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

/// A build slower than this reports where its bytes went.
///
/// Well past anything interactive, so an ordinary repo never emits it and the stats
/// column's eight workers never do. The point is the commit you are actually waiting
/// on: the pane's build is deliberately unprobed (see `probe_row_cost`), so the one
/// diff whose cost the reader can feel was the one saying nothing about it.
const SLOW_BUILD_REPORT: std::time::Duration = std::time::Duration::from_secs(2);

/// A settings- and pathspec-scoped git diff, rename/copy-coalesced: `scoped_diff_opts`
/// → `build` → `measure` → `detect_similar`, the prologue every diff in the app shares.
///
/// The one place that sequence is written. `build_diff_data` (the pane, the file list)
/// and `commit_stats` (the commit-list column) both run it, and the column's whole
/// promise is that it cannot disagree with the pane — a post-pass added to one and not
/// the other would break that silently, with nothing for the compiler to catch. Here a
/// new stage reaches both by construction.
///
/// `measure` observes the RAW diff, between the build and the post-pass, and that slot
/// is the only correct one for it: `detect_similar` loads blob content to score
/// similarity, so anything measuring what a row will COST has to look before it runs.
/// `scoped_diff` passes a no-op; `measured_row_diff` passes `probe_deltas`.
///
/// Errors come back as errors: `build_diff_data` folds them into an empty `DiffData`,
/// `commit_stats` propagates them, and neither decision belongs to the pipeline.
///
/// (`apply.rs`'s `action_diff` deliberately stays out: it needs `reverse`, byte
/// pathspecs and `disable_pathspec_match`, none of which fit here — it builds on
/// `diff_opts` instead, which is where its own no-drift argument lives.)
fn scoped_diff_with<'r, T>(
    repo: &'r Repository,
    settings: DiffSettings,
    paths: &[String],
    build: impl FnOnce(&'r Repository, &mut DiffOptions) -> Result<git2::Diff<'r>, git2::Error>,
    measure: impl FnOnce(&'r Repository, &git2::Diff<'r>) -> T,
) -> Result<(git2::Diff<'r>, T), git2::Error> {
    let mut opts = scoped_diff_opts(settings, paths);
    let t = std::time::Instant::now();
    let mut diff = build(repo, &mut opts)?;
    let built = t.elapsed();
    let measured = measure(repo, &diff);
    // Rename/copy coalescing is a post-pass, not a DiffOptions flag: without it a
    // rename counts as two changed files in the column and one in the pane.
    let t = std::time::Instant::now();
    detect_similar(&mut diff, settings);
    let detected = t.elapsed();
    if detected >= SLOW_DETECT_SIMILAR {
        log::debug!(
            "perf: scoped_diff: {} deltas — tree walk {built:?}, rename/copy detection \
             {detected:?} (renames={}, copies={})",
            diff.deltas().len(),
            settings.detect_renames,
            settings.detect_copies
        );
    }
    DETECT_SIMILAR_COST.with(|c| c.set(detected));
    Ok((diff, measured))
}

thread_local! {
    /// What `detect_similar` cost the most recent `scoped_diff_with` on THIS thread.
    ///
    /// A thread-local rather than a return value, and that is a deliberate trade: five
    /// signatures carry the diff out of this pipeline and only one caller wants the
    /// number. It is read immediately after the call that set it (`append_diff_body`),
    /// on the same thread, for one decision — whether a worker rebuilding this diff
    /// would pay a second's rename detection to save a second's patch generation. Being
    /// stale can only mis-schedule that, never mis-render anything.
    static DETECT_SIMILAR_COST: std::cell::Cell<std::time::Duration> =
        const { std::cell::Cell::new(std::time::Duration::ZERO) };
}

/// `scoped_diff_with` for a caller that wants only the diff. See it for the pipeline.
fn scoped_diff<'r>(
    repo: &'r Repository,
    settings: DiffSettings,
    paths: &[String],
    build: impl FnOnce(&'r Repository, &mut DiffOptions) -> Result<git2::Diff<'r>, git2::Error>,
) -> Result<git2::Diff<'r>, git2::Error> {
    scoped_diff_with(repo, settings, paths, build, |_, _| ()).map(|(diff, ())| diff)
}

/// Shared pipeline tail for every diff build (commit, working-tree, staged): run
/// `scoped_diff` — the settings/pathspec options, `build`, and the rename post-pass —
/// then append the stats + patch body under the caller's `header` lines. A diff error
/// is logged (with `what`) and yields an empty `DiffData` so a transient failure never
/// aborts the view.
///
/// A new *rendering* stage added here lands in all three builders by construction; a
/// new *diff-shaping* one goes in `scoped_diff`, which additionally reaches
/// `commit_stats` — the commit-list column shares the pipeline precisely so it can
/// never disagree with what this renders.
pub fn build_diff_data<'r>(
    repo: &'r Repository,
    settings: DiffSettings,
    scope: &RowScope,
    env: BuildEnv<'_>,
    header: impl FnOnce() -> Vec<DiffLine>,
    what: &str,
    build: impl FnOnce(&'r Repository, &mut DiffOptions) -> Result<git2::Diff<'r>, git2::Error>,
) -> DiffData {
    // No phase to announce here: a sink starts at `Preparing`, and this is it.
    let diff = match scoped_diff(repo, settings, &scope.paths, build) {
        Ok(d) => d,
        Err(e) => {
            log::warn!("gitkay: cannot diff {what}: {e}");
            return DiffData::empty();
        }
    };
    // The header is built AFTER the diff, so a builder can say what it left out.
    let mut rows = DiffRows::new(header());
    let mut files = Vec::new();
    let t = std::time::Instant::now();
    let PatchPass { failed, sizes } =
        append_diff_body(&mut rows, &mut files, repo, scope, &diff, settings, env);
    let patched = t.elapsed();
    if patched >= SLOW_BUILD_REPORT {
        // The sizes the PASS read, which is not the same thing as the sizes on this
        // thread's diff once the pass has been split. See `RowCostProbe::from_built_sizes`.
        let bytes = RowCostProbe::from_built_sizes(&sizes);
        log::debug!(
            "perf: {what}: patch pass {patched:?} over {} deltas, {} bytes (largest {}) \
             — parallel ceiling {:.1}x",
            bytes.deltas,
            bytes.total_blob_bytes,
            bytes.max_delta_bytes,
            bytes.parallel_ceiling()
        );
    }
    let Ok((lines, max_chars)) = rows.finish() else {
        log::warn!("gitkay: cannot diff {what}: its text needs more than 65,536 chunks");
        return DiffData::empty();
    };
    DiffData {
        textconv_failed: failed,
        ..DiffData::with_max_chars(lines, files, max_chars)
    }
}

/// The header the two virtual (working-tree / staged) diffs share: a title line,
/// then the builder's notice when it has one, then a blank.
fn virtual_header(title: &str, notice: Option<String>) -> Vec<DiffLine> {
    let mut header = vec![DiffLine::new(title, LineKind::Meta)];
    header.extend(notice.map(|n| DiffLine::new(n, LineKind::Meta)));
    header.push(DiffLine::new("", LineKind::Blank));
    header
}

/// The HEAD commit's tree, or `None` on an unborn HEAD (fresh `git init`) — a staged
/// diff then runs against the EMPTY tree, exactly like `git diff --cached`, so a
/// staged initial commit still shows.
pub fn head_tree(repo: &Repository) -> Option<git2::Tree<'_>> {
    repo.head()
        .ok()
        .and_then(|h| h.peel_to_commit().ok())
        .and_then(|c| c.tree().ok())
}

/// The git diff that defines "staged changes" (index vs HEAD tree; empty tree on an
/// unborn HEAD). Both the virtual-row probe in `load_commits` and `get_staged_diff`
/// call this, so the row's existence and its diff can't disagree.
pub fn staged_git_diff<'r>(
    repo: &'r Repository,
    opts: &mut DiffOptions,
) -> Result<git2::Diff<'r>, git2::Error> {
    staged_diff_against(repo, head_tree(repo).as_ref(), opts)
}

/// The same "staged changes" diff, against a HEAD tree the caller resolved.
///
/// Split out for the write layer: `head_tree`'s `None` means two different things
/// — a genuinely unborn HEAD, or a HEAD that could not be read — and folding them
/// is only safe for a display. A write that diffs against the EMPTY tree by
/// mistake sees every staged path as a whole-file add/delete, which libgit2
/// applies outside the hunk callback. So `apply::head_tree_for_write` resolves
/// HEAD there and hands the answer in here, and the *definition* of the diff
/// still lives in one place.
pub fn staged_diff_against<'r>(
    repo: &'r Repository,
    head: Option<&git2::Tree<'_>>,
    opts: &mut DiffOptions,
) -> Result<git2::Diff<'r>, git2::Error> {
    repo.diff_tree_to_index(head, None, Some(opts))
}

/// Most untracked files the uncommitted row will load. Past it — or past
/// `MAX_UNTRACKED_BYTES` — every untracked file is withheld and the pane says so
/// (`UntrackedTally::notice`): a stray build tree or `node_modules/` nobody gitignored
/// would otherwise be read whole, and listed row by row in a sidebar that is not
/// virtualized, every time the row is looked at.
pub const MAX_UNTRACKED_FILES: usize = 1000;
/// Most untracked BYTES the uncommitted row will load — see `MAX_UNTRACKED_FILES`.
pub const MAX_UNTRACKED_BYTES: u64 = 16 << 20;
/// Most directory entries `walk_untracked_dir` will look at, IGNORED ones included.
/// The file budget only counts what would be shown, so a new directory holding
/// 100k gitignored logs would otherwise be read entry by entry — an ignore lookup
/// each — to find nothing; past this the tally is simply over.
const MAX_UNTRACKED_WALK: usize = 20 * MAX_UNTRACKED_FILES;

/// libgit2's own matcher over a user pathspec (`-- <path>…`) — the rules a diff's
/// pathspec applies — for the worktree paths the uncommitted row filters itself. `None`
/// for an empty pathspec, which covers everything.
///
/// It filters them itself because its listing has to be UNSCOPED: libgit2 matches a
/// pathspec against a new directory's ONE listing entry (`fresh/`), so a scoped listing
/// would find nothing inside it under `-- fresh/dir`.
fn path_matcher(paths: &[String]) -> Result<Option<git2::Pathspec>, git2::Error> {
    if paths.is_empty() {
        return Ok(None);
    }
    git2::Pathspec::new(paths.iter().map(String::as_str)).map(Some)
}

/// Does `path_matcher`'s answer cover `path`?
fn covered_by(matcher: Option<&git2::Pathspec>, path: &[u8]) -> bool {
    matcher
        .is_none_or(|spec| spec.matches_path(path_from_bytes(path), git2::PathspecFlags::DEFAULT))
}

/// Could anything under directory `dir` (`/`-terminated) be covered by `paths`? For
/// pruning the walk only, so it may say yes too often: a pattern is compared by the
/// literal part in front of its first glob character.
fn may_cover_under(paths: &[String], dir: &[u8]) -> bool {
    paths.is_empty()
        || paths.iter().any(|p| {
            let p = p.as_bytes();
            let lit = &p[..p
                .iter()
                .position(|b| b"*?[\\".contains(b))
                .unwrap_or(p.len())];
            lit.starts_with(dir) || dir.starts_with(lit)
        })
}

/// Does this repository want untracked files listed at all? `status.showUntrackedFiles
/// = no` is how a repository says it does not — a dotfiles repo whose worktree is `$HOME`
/// is the usual one, where every entry of the home directory is "untracked".
fn lists_untracked(repo: &Repository) -> bool {
    let setting = repo
        .config()
        .and_then(|c| c.get_string("status.showUntrackedFiles"));
    !setting.is_ok_and(|v| {
        ["no", "false", "off", "0"]
            .iter()
            .any(|off| v.eq_ignore_ascii_case(off))
    })
}

/// The untracked files a worktree listing names, counted until the first one past
/// a limit — so, when over, lower bounds: stopping is what keeps a huge directory
/// from costing a `stat` per file just to be told it is too big.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UntrackedTally {
    pub files: usize,
    pub bytes: u64,
    /// Entries `walk_untracked_dir` looked at, ignored ones included.
    walked: usize,
}

impl UntrackedTally {
    /// Over budget, so every untracked file is withheld. Running out of walk counts
    /// only once a file has been found: a walk that met nothing but ignored entries
    /// found nothing, and calling that "over" put an uncommitted row — and a notice —
    /// on a clean worktree whose only novelty was a big gitignored build tree.
    const fn over(self) -> bool {
        self.files > MAX_UNTRACKED_FILES
            || self.bytes > MAX_UNTRACKED_BYTES
            || (self.exhausted() && self.files > 0)
    }

    /// The walk has looked at all it may — see `MAX_UNTRACKED_WALK`.
    const fn exhausted(self) -> bool {
        self.walked > MAX_UNTRACKED_WALK
    }

    /// Stop counting: over, out of walk, or — `first_only` — an answer already.
    const fn done(self, first_only: bool) -> bool {
        self.over() || self.exhausted() || (first_only && self.files > 0)
    }

    /// The pane's notice line, for a tally that was over.
    pub fn notice(self) -> String {
        if self.files <= MAX_UNTRACKED_FILES && self.bytes <= MAX_UNTRACKED_BYTES {
            return format!(
                "Untracked files not shown: a new directory holds more than \
                 {MAX_UNTRACKED_WALK} entries to look through, gitignored ones included \
                 (stopped at {} files). Add it to .gitignore to keep it out.",
                self.files,
            );
        }
        format!(
            "Untracked files not shown: more than gitkay's limit of {MAX_UNTRACKED_FILES} \
             files / {} (stopped counting at {} files, {}). Add them to .gitignore to \
             keep them out.",
            size_label(MAX_UNTRACKED_BYTES),
            self.files,
            size_label(self.bytes),
        )
    }
}

/// `n` bytes as a short, rounded-up size: `16 MB`, `340 KB`, `12 B`.
fn size_label(n: u64) -> String {
    const KB: u64 = 1 << 10;
    const MB: u64 = 1 << 20;
    match n {
        0..KB => format!("{n} B"),
        KB..MB => format!("{} KB", n.div_ceil(KB)),
        _ => format!("{} MB", n.div_ceil(MB)),
    }
}

/// The untracked files `paths` covers, found from a worktree `listing` and counted
/// under the budget — the tally, and the files themselves unless it was over.
/// `first_only` stops at the first one, for a caller asking only whether there is any.
///
/// A file comes straight off the listing, its size from libgit2's own `stat`. A
/// directory the listing reported whole (`fresh/`: it was not asked to descend) is
/// walked HERE, under the same budget — libgit2's recursion has none, so letting it
/// descend a directory of a million files to find out it is too big would cost the
/// million. A nested repository is one opaque entry to libgit2 and to this.
fn tally_untracked(
    repo: &Repository,
    listing: &git2::Diff<'_>,
    paths: &[String],
    first_only: bool,
) -> Result<(UntrackedTally, Vec<Vec<u8>>), git2::Error> {
    let mut tally = UntrackedTally::default();
    let mut found = Vec::new();
    let Some(workdir) = repo.workdir() else {
        return Ok((tally, found));
    };
    let matcher = path_matcher(paths)?;
    let covered = |path: &[u8]| covered_by(matcher.as_ref(), path);
    for delta in listing.deltas() {
        if delta.status() != git2::Delta::Untracked {
            continue;
        }
        let path = delta_path_bytes(&delta);
        if path.ends_with(b"/") {
            let dir = workdir.join(path_from_bytes(path));
            if may_cover_under(paths, path) && !dir.join(".git").exists() {
                let walk = UntrackedWalk {
                    repo,
                    workdir,
                    paths,
                    covered: &covered,
                    first_only,
                };
                walk.dir(path, &mut tally, &mut found);
            }
        } else if covered(path) {
            tally.files += 1;
            tally.bytes = tally.bytes.saturating_add(delta.new_file().size());
            found.push(path.to_vec());
        }
        if tally.done(first_only) {
            break;
        }
    }
    if tally.over() {
        found.clear();
    }
    Ok((tally, found))
}

/// What `tally_untracked`'s walk of a wholly-untracked directory needs to know, beside
/// the tally it adds to.
struct UntrackedWalk<'a> {
    repo: &'a Repository,
    workdir: &'a std::path::Path,
    paths: &'a [String],
    covered: &'a dyn Fn(&[u8]) -> bool,
    first_only: bool,
}

impl UntrackedWalk<'_> {
    /// Walk `rel` (relative to the worktree, `/`-terminated): depth-first, symlinks
    /// counted rather than followed, ignored entries and nested repositories skipped the
    /// way libgit2's own walk skips them, subdirectories the paths cannot reach pruned,
    /// an unreadable directory simply not counted — and only regular files and symlinks
    /// counted, since a socket, FIFO or device is nothing git lists. Returns as soon as
    /// the tally is done.
    fn dir(&self, rel: &[u8], tally: &mut UntrackedTally, found: &mut Vec<Vec<u8>>) {
        let mut stack = vec![rel.to_vec()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(self.workdir.join(path_from_bytes(&dir))) else {
                continue;
            };
            for entry in entries.flatten() {
                tally.walked += 1;
                if tally.done(self.first_only) {
                    return;
                }
                let child = {
                    use std::os::unix::ffi::OsStrExt;
                    [dir.as_slice(), entry.file_name().as_bytes()].concat()
                };
                if self
                    .repo
                    .is_path_ignored(path_from_bytes(&child))
                    .unwrap_or(false)
                {
                    continue;
                }
                // `DirEntry`'s type and metadata do not follow symlinks, and the type
                // is usually free — only a file's size costs a `stat`.
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                if kind.is_dir() {
                    let child = [child, b"/".to_vec()].concat();
                    // A nested repository is one opaque entry to libgit2, never descended.
                    if may_cover_under(self.paths, &child) && !entry.path().join(".git").exists() {
                        stack.push(child);
                    }
                    continue;
                }
                if !(kind.is_file() || kind.is_symlink()) || !(self.covered)(&child) {
                    continue;
                }
                tally.files += 1;
                tally.bytes = tally
                    .bytes
                    .saturating_add(entry.metadata().map_or(0, |m| m.len()));
                found.push(child);
                if tally.done(self.first_only) {
                    return;
                }
            }
        }
    }
}

/// What `git status` would list as unstaged, over the WHOLE worktree: tracked changes
/// plus untracked entries, a wholly-new directory as ONE entry, no untracked content
/// read, and — `enable_fast_untracked_dirs` — a new directory not scanned to decide
/// whether everything in it is ignored, which libgit2 otherwise does WITHOUT a budget
/// (a new `out/` of 500k `*.class` files read in full). Unscoped on purpose: see
/// `path_matcher`. `opts` shape it — the caller's settings — so that, when it
/// turns out to hold nothing untracked over an unfiltered view, it IS the final diff.
/// A repository that asks for no untracked files (`lists_untracked`) gets none.
fn worktree_listing(
    repo: &Repository,
    mut opts: DiffOptions,
) -> Result<git2::Diff<'_>, git2::Error> {
    opts.include_untracked(lists_untracked(repo))
        .recurse_untracked_dirs(false)
        .show_untracked_content(false)
        .enable_fast_untracked_dirs(true);
    repo.diff_index_to_workdir(None, Some(&mut opts))
}

/// The TRACKED half of the uncommitted changes: workdir vs index, no untracked files —
/// under `opts`' settings and pathspec. All the Stage write's action diff needs,
/// untracked files being staged by `apply::stage_untracked_as_shown` rather than
/// through a diff.
pub fn worktree_tracked_diff<'r>(
    repo: &'r Repository,
    opts: &mut DiffOptions,
) -> Result<git2::Diff<'r>, git2::Error> {
    opts.include_untracked(false);
    repo.diff_index_to_workdir(None, Some(opts))
}

/// The git diff that defines "uncommitted changes": workdir vs index over the pathspec
/// `paths`, untracked files included — what `git status` lists, each new file shown
/// whole as an addition. Ignored files and nested repositories stay out, and untracked
/// files past `MAX_UNTRACKED_FILES` / `MAX_UNTRACKED_BYTES` are withheld whole; see
/// `worktree_diff_reporting` for which. The one definition the pane, the stats column
/// and the cost probe share, like `staged_git_diff`; the row's existence asks
/// `worktree_has_changes`.
pub fn worktree_git_diff<'r>(
    repo: &'r Repository,
    settings: DiffSettings,
    paths: &[String],
) -> Result<git2::Diff<'r>, git2::Error> {
    worktree_diff_reporting(repo, settings, paths).map(|(diff, _)| diff)
}

/// `worktree_git_diff`, plus the tally of the untracked files it withheld for being
/// over budget (`None`: nothing withheld).
///
/// ONE walk of the worktree — the listing, which is what any worktree diff costs,
/// `git status`'s own cost — and libgit2 never walks anything unbounded. The listing
/// names every changed path without reading content or descending into a new
/// directory; `tally_untracked` turns its untracked entries into files under the budget;
/// and the diff is then taken over EXACTLY the changed tracked paths the pathspec covers
/// plus those files, which libgit2 reaches by path rather than by walking. The listing
/// cannot be that diff itself — a new directory is one entry there, and its untracked
/// files carry no content — and a `git2::Diff` has no way to drop entries, so reusing it
/// would mean a second full walk to rebuild the tracked half, which is what this did.
/// Only an unfiltered view with nothing untracked takes the listing as it is.
pub fn worktree_diff_reporting<'r>(
    repo: &'r Repository,
    settings: DiffSettings,
    paths: &[String],
) -> Result<(git2::Diff<'r>, Option<UntrackedTally>), git2::Error> {
    let listing = worktree_listing(repo, diff_opts(settings))?;
    let untracked_listed = listing
        .deltas()
        .any(|d| d.status() == git2::Delta::Untracked);
    if paths.is_empty() && !untracked_listed {
        return Ok((listing, None));
    }
    let (tally, found) = tally_untracked(repo, &listing, paths, false)?;
    let withheld = tally.over().then_some(tally);
    let matcher = path_matcher(paths)?;
    let tracked: Vec<&[u8]> = listing
        .deltas()
        .filter(|d| d.status() != git2::Delta::Untracked)
        .map(|d| delta_path_bytes(&d))
        .filter(|p| covered_by(matcher.as_ref(), p))
        .collect();
    let mut opts = diff_opts(settings);
    if tracked.is_empty() && found.is_empty() {
        // An empty pathspec means EVERYTHING, so "these paths" cannot be spelled when
        // there are none — and the answer is known: no changes.
        return Ok((
            repo.diff_tree_to_tree(None, None, Some(&mut opts))?,
            withheld,
        ));
    }
    opts.include_untracked(!found.is_empty())
        .recurse_untracked_dirs(true)
        .show_untracked_content(true)
        .disable_pathspec_match(true);
    for path in tracked
        .iter()
        .copied()
        .chain(found.iter().map(Vec::as_slice))
    {
        opts.pathspec(path);
    }
    Ok((repo.diff_index_to_workdir(None, Some(&mut opts))?, withheld))
}

/// Does the uncommitted row have anything to show over the pathspec `paths` — a
/// tracked change, or an untracked file? What decides whether the row exists, so it
/// asks what `git status` would list rather than what the diff loads: an over-budget
/// untracked tree alone still gets the row, whose pane is where the withheld files are
/// explained. Stops at the first untracked file, which answers it.
pub fn worktree_has_changes(repo: &Repository, paths: &[String]) -> bool {
    let run = || -> Result<bool, git2::Error> {
        let listing = worktree_listing(repo, DiffOptions::new())?;
        let matcher = path_matcher(paths)?;
        let tracked = listing.deltas().any(|d| {
            d.status() != git2::Delta::Untracked
                && covered_by(matcher.as_ref(), delta_path_bytes(&d))
        });
        if tracked {
            return Ok(true);
        }
        let (tally, found) = tally_untracked(repo, &listing, paths, true)?;
        Ok(tally.over() || !found.is_empty())
    };
    run().unwrap_or_else(|e| {
        log::warn!("gitkay: cannot probe the working tree: {e}");
        false
    })
}

/// Generate diff for uncommitted working tree changes (workdir vs index).
pub fn get_working_tree_diff(
    repo: &Repository,
    settings: DiffSettings,
    scope: &RowScope,
    env: BuildEnv<'_>,
) -> DiffData {
    let withheld = std::cell::Cell::new(None);
    build_diff_data(
        repo,
        settings,
        scope,
        env,
        || {
            virtual_header(
                "Uncommitted changes (working tree)",
                withheld.get().map(UntrackedTally::notice),
            )
        },
        "working tree",
        // The pipeline's `opts` are settings plus a pathspec, and the worktree builds
        // its own from the same two — see `worktree_diff_reporting`.
        |repo, _opts| {
            worktree_diff_reporting(repo, settings, &scope.paths).map(|(diff, w)| {
                withheld.set(w);
                diff
            })
        },
    )
}

/// Generate diff for staged changes (index vs HEAD).
pub fn get_staged_diff(
    repo: &Repository,
    settings: DiffSettings,
    scope: &RowScope,
    env: BuildEnv<'_>,
) -> DiffData {
    build_diff_data(
        repo,
        settings,
        scope,
        env,
        || virtual_header("Staged changes (index)", None),
        "staged changes",
        staged_git_diff,
    )
}

/// The git diff that defines a real commit's changes: its tree against its first
/// parent's, or against the empty tree for a root commit (or an unreadable parent
/// tree — degrade to "everything added", matching the unborn-HEAD staged diff).
/// The single definition shared by the diff pane (`get_diff_data`), the
/// `-- <path>` commit filter, and the `--follow` rename tracer, so what "a
/// commit's diff" means can't drift between the graph filter and the pane.
pub fn commit_parent_diff<'r>(
    repo: &'r Repository,
    commit: &git2::Commit<'_>,
    opts: Option<&mut DiffOptions>,
) -> Result<git2::Diff<'r>, git2::Error> {
    let parent_tree = commit.parent(0).ok().and_then(|p| p.tree().ok());
    commit_diff_against(repo, commit, parent_tree.as_ref(), opts)
}

/// The `(base, head)` trees a range is diffed over — the ONE place a `RangeEnds`
/// becomes a tree pair, so the diff the pane rendered and the diff a revert
/// regenerates (`apply::RevertTrees`) can never come off different trees.
///
/// Neither side is optional. Unlike a root commit's parent, a range always has a
/// base, so a failure to read one is an error rather than an empty tree — which
/// downstream would read as "delete everything the range added".
pub fn range_trees(
    repo: &Repository,
    ends: RangeEnds,
) -> Result<(git2::Tree<'_>, git2::Tree<'_>), git2::Error> {
    Ok((
        repo.find_commit(ends.base)?.tree()?,
        repo.find_commit(ends.head)?.tree()?,
    ))
}

/// The git diff that defines a range's combined change: `base`'s tree against
/// `head`'s. The single definition shared by the diff pane (`get_range_diff`) and
/// the commit-list stats column (`commit_stats`), exactly as `commit_parent_diff` is
/// for a commit — so the column can never disagree with the pane.
pub fn range_git_diff<'r>(
    repo: &'r Repository,
    ends: RangeEnds,
    opts: &mut DiffOptions,
) -> Result<git2::Diff<'r>, git2::Error> {
    let (base, head) = range_trees(repo, ends)?;
    repo.diff_tree_to_tree(Some(&base), Some(&head), Some(opts))
}

/// Generate the combined diff for a revision range — the `A..B` row's pane content.
///
/// Runs the same `build_diff_data` pipeline as the commit and virtual-row builders,
/// so the pathspec, the rename post-pass and the diffstat block cannot drift from
/// what a commit's diff shows.
pub fn get_range_diff(
    repo: &Repository,
    ends: RangeEnds,
    settings: DiffSettings,
    scope: &RowScope,
    env: BuildEnv<'_>,
) -> DiffData {
    // Lossy, like every other summary here: a legacy-encoded subject should render
    // with replacement chars rather than vanish.
    let subject = |oid: git2::Oid| {
        repo.find_commit(oid).ok().map_or_else(String::new, |c| {
            c.summary_bytes()
                .map(|b| String::from_utf8_lossy(b).into_owned())
                .unwrap_or_default()
        })
    };
    let header = vec![
        DiffLine::new(
            format!("Range {:.12}..{:.12}", ends.base, ends.head),
            LineKind::Meta,
        ),
        DiffLine::new(
            format!("  from  {:.8}  {}", ends.base, subject(ends.base)),
            LineKind::Meta,
        ),
        DiffLine::new(
            format!("  to    {:.8}  {}", ends.head, subject(ends.head)),
            LineKind::Meta,
        ),
        DiffLine::new("", LineKind::Blank),
    ];
    build_diff_data(
        repo,
        settings,
        scope,
        env,
        || header,
        &format!("range {}..{}", ends.base, ends.head),
        |repo, opts| range_git_diff(repo, ends, opts),
    )
}

/// The same commit diff, against a parent tree the caller resolved.
///
/// Split out for the write layer, for the same reason as `staged_diff_against`:
/// the `None` in `commit_parent_diff` folds "root commit" together with "the first
/// parent could not be read", which for a *revert* turns the reversed diff into
/// "delete every file this commit has" — it would delete the worktree copy instead
/// of restoring the parent's version. `apply::parent_tree_for_write` tells the two
/// apart and hands the answer in here.
pub fn commit_diff_against<'r>(
    repo: &'r Repository,
    commit: &git2::Commit<'_>,
    parent_tree: Option<&git2::Tree<'_>>,
    opts: Option<&mut DiffOptions>,
) -> Result<git2::Diff<'r>, git2::Error> {
    let tree = commit.tree()?;
    repo.diff_tree_to_tree(parent_tree, Some(&tree), opts)
}

/// How much of a commit's diffstat the caller needs.
///
/// `FilesOnly` skips the expensive half: the delta list falls out of the tree
/// walk, while insertions and deletions require reading and diffing every
/// changed blob. (`detect_similar` reads content too when rename detection is
/// on, so `FilesOnly` is cheaper, not free.)
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StatsWant {
    FilesOnly,
    FilesAndLines,
}

impl StatsWant {
    /// Does answering this want mean reading blob CONTENT?
    ///
    /// The property three of `run_stats_job`'s decisions actually turn on — whether to
    /// consult the persistent store, whether to run the cost probe, and whether a
    /// driven row must withhold rather than convert. Each used to spell it
    /// `want == FilesAndLines`, so a third variant would be classified "needs no
    /// content" by all three with no compile error, and would then take the cheap path
    /// while asking for counts that read every blob — on the commit-list column's path,
    /// which is the one place a driver must never run. A `match`, so adding one is a
    /// build error instead.
    pub const fn needs_line_counts(self) -> bool {
        match self {
            Self::FilesOnly => false,
            Self::FilesAndLines => true,
        }
    }
}

/// One commit-list row's change counts.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CommitStats {
    pub files: usize,
    /// The `+`/`-` counts, if this row has any to give. See `LineStats`.
    pub lines: LineStats,
}

/// A row's `+`/`-` counts, and the two ways of having none.
///
/// Never a pair of zeros for "no answer": `+0 -0` is a real result (a mode-only
/// change), drawn as such in both the column and the sidebar, so a reader must not
/// have to tell it apart from a blank cell.
///
/// The two blank states differ in whether anything is still OWED, which is what
/// the stats ledger reads. Collapsing them left a driven virtual row listed as
/// unsatisfied forever: `dispatch_commit_stats` never reached its band-warm phase
/// while that row was on screen, and re-submitted the row — a full index→workdir diff
/// — every time any other row's numbers landed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LineStats {
    /// Not asked for — `StatsWant::FilesOnly`. A later job under a `FilesAndLines`
    /// want still owes this row its numbers, so it keeps being offered; that is what
    /// lets `[commit_list] line_count` be switched on without blanking the file counts
    /// already on screen.
    NotAsked,
    /// Asked for and deliberately WITHHELD — this job has said all it will say.
    /// `run_stats_job`'s driven-virtual arm is the one producer: the counts it could
    /// give are libgit2's raw ones (`+0 -0` on a binary change whose pane shows the
    /// converted patch). The row's real counts arrive only when the pane installs its
    /// own diff (`StatsLedger::pane_installed`), and a `Withheld` never overwrites them.
    Withheld,
    /// `(additions, deletions)`.
    Counted(usize, usize),
}

impl LineStats {
    /// How much this answer says: not asked < withheld < counted. A fresh result never
    /// replaces a more informative one (`StatsLedger`'s install rule). Not `Ord`, which would
    /// also rank one count against another by their numbers.
    pub const fn rank(self) -> u8 {
        match self {
            Self::NotAsked => 0,
            Self::Withheld => 1,
            Self::Counted(..) => 2,
        }
    }

    /// The numbers to draw, if there are any.
    pub const fn counted(self) -> Option<(usize, usize)> {
        match self {
            Self::Counted(add, del) => Some((add, del)),
            _ => None,
        }
    }

    /// Has this row answered the `+`/`-` question — by giving numbers, or by saying it
    /// has none to give?
    pub const fn answered(self) -> bool {
        !matches!(self, Self::NotAsked)
    }
}

/// Build the raw git2 diff a row names — before any rename post-pass, and before any
/// patch text is generated.
///
/// The single place a `DiffSource` becomes a `git2::Diff`, so `commit_stats` and
/// `RowCostProbe` cannot drift and a new row kind cannot reach one while missing the
/// other. Exhaustive on `CommitKind`'s four shapes for the same reason.
///
/// `opts` are `scoped_diff_opts(settings, &scope.paths)`; the worktree arm builds its
/// own from the same `settings` and paths, since it runs more than one libgit2 pass
/// (see `worktree_diff_reporting`).
pub fn source_diff<'r>(
    repo: &'r Repository,
    scope: &RowScope,
    settings: DiffSettings,
    opts: &mut DiffOptions,
) -> Result<git2::Diff<'r>, git2::Error> {
    match scope.source {
        DiffSource::Uncommitted => worktree_git_diff(repo, settings, &scope.paths),
        DiffSource::Staged => staged_git_diff(repo, opts),
        DiffSource::Range(ends) => range_git_diff(repo, ends, opts),
        DiffSource::Commit(oid) => {
            let commit = repo.find_commit(oid)?;
            commit_parent_diff(repo, &commit, Some(opts))
        }
    }
}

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
fn probe_deltas(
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

/// The commit-list numbers for a diff that has **already been built**.
///
/// Exactly what `commit_stats` would return for the same row — the identity is pinned
/// by `commit_stats_agrees_with_the_panes_own_per_file_counts`, over a repo containing
/// the cases most likely to drift (a binary change, a mode-only change) and under both
/// `detect_renames` settings.
///
/// It exists because the two paths were doing the same expensive work twice. Both
/// `commit_stats` and `build_diff_data` run `scoped_diff` and then force libgit2 to load
/// blob content — one to call `diff.stats()`, the other to walk hunks — so on a repo of
/// 265MB blobs the column and the pane each paid ~11s for the same bytes, independently.
/// Once a `DiffData` exists, its numbers are a sum over `files`: microseconds.
///
/// Note this is a *sum over the built entries*, so it is correct only for a `DiffData`
/// built under settings whose counts match — which is why `stats_relevant` excludes
/// `context` (surrounding lines are never counted) and includes the rename toggles.
/// The column's numbers from a built diff — `None` when the build failed
/// (`DiffData::build_failed`), which has no numbers to give. Every route that harvests
/// counts off a built diff goes through here.
pub fn built_stats(data: &DiffData) -> Option<CommitStats> {
    (!data.build_failed()).then(|| stats_from_data(data))
}

pub fn stats_from_data(data: &DiffData) -> CommitStats {
    stats_of_files(&data.files)
}

/// `stats_from_data` over the file table alone — what the persistent store's
/// `load_stats` has, having deliberately not decoded the rows. Shared so the column
/// cannot depend on which of the two answered it.
pub fn stats_of_files(files: &[FileEntry]) -> CommitStats {
    CommitStats {
        files: files.len(),
        lines: LineStats::Counted(
            files.iter().map(|f| f.additions).sum(),
            files.iter().map(|f| f.deletions).sum(),
        ),
    }
}

/// The diffstat for one commit-list row.
///
/// Runs the SAME `scoped_diff` pipeline `build_diff_data` does — the same options,
/// the same builders, the same rename post-pass — so the commit-list column can never
/// disagree with the diff pane or the file-list sidebar. It is that diff with the
/// patch text thrown away. Dispatches on `CommitKind` exhaustively, like
/// `get_diff_data`, so a new row kind can't silently fall through to the commit path.
pub fn commit_stats(
    repo: &Repository,
    scope: &RowScope,
    settings: DiffSettings,
    want: StatsWant,
) -> Result<CommitStats, git2::Error> {
    let diff = scoped_diff(repo, settings, &scope.paths, |repo, opts| {
        source_diff(repo, scope, settings, opts)
    })?;
    stats_of(&diff, want)
}

/// The numbers `want` asks for, off a diff that has already been through the pipeline.
/// Shared with `MeasuredDiff::stats` so a row measured on the way in and one that was
/// not are counted identically.
fn stats_of(diff: &git2::Diff<'_>, want: StatsWant) -> Result<CommitStats, git2::Error> {
    Ok(match want {
        StatsWant::FilesOnly => CommitStats {
            files: diff.deltas().len(),
            lines: LineStats::NotAsked,
        },
        StatsWant::FilesAndLines => {
            // Loads blob content — the expensive half, and what the cost guard exists
            // to keep off a row whose blobs are enormous.
            let st = diff.stats()?;
            CommitStats {
                files: st.files_changed(),
                lines: LineStats::Counted(st.insertions(), st.deletions()),
            }
        }
    })
}

/// Each file's `(file index, start, end)` line range, ordered by start. File
/// boundaries come from the structured `files` list (clean paths), not the
/// `--- /+++` display lines. Files with no patch body (`diff_line_idx` is `None`)
/// are skipped; `end` is clamped to `total_lines`.
pub fn file_line_ranges(files: &[FileEntry], total_lines: usize) -> Vec<(usize, usize, usize)> {
    let starts = file_line_starts(files);
    starts
        .iter()
        .enumerate()
        .map(|(k, &(start, i))| {
            let end = starts.get(k + 1).map_or(total_lines, |&(s, _)| s);
            (i, start.min(total_lines), end.min(total_lines))
        })
        .collect()
}

/// Sorted `(patch start line, file index)` pairs for every file with a patch body —
/// the single sorted file-boundary structure: `file_index_at_line*` binary-search
/// it, `next_file_line` steps over it, and `file_line_ranges` derives from it.
/// Derived once per diff at install; the lookups run several times per frame.
pub fn file_line_starts(files: &[FileEntry]) -> Vec<(usize, usize)> {
    let mut starts: Vec<(usize, usize)> = files
        .iter()
        .enumerate()
        .filter_map(|(i, f)| f.diff_line_idx.map(|s| (s, i)))
        .collect();
    // Full-tuple sort so equal starts tie-break on file index deterministically.
    starts.sort_unstable();
    starts
}

/// Re-lay a built diff so its patch bodies read in `order` — the file indices in the
/// sequence the file-list sidebar draws them — permuting `files` to match and
/// rewriting each entry's `diff_line_idx`. Returns whether anything moved.
///
/// The sidebar's grouped layout is not the delta order the diff was built in: it sorts
/// directories alphabetically and trails the root-level files last. Without this the
/// pane and the list beside it read in two different sequences. `files`' own order IS
/// the pane's order — the textconv sweep's `move_to_end` and `resolve_anchor`'s rung 4
/// both rest on that — so the two move together here and neither claim breaks.
///
/// Everything above the first file's patch (the commit header, the diffstat block)
/// stays put; a file with no patch body moves as an entry only. Deliberately NOT part
/// of the build: the order a diff is READ in is a display decision, and keeping it out
/// of the builder is what keeps the layout out of `DiffSettings` — and so out of both
/// cache keys — for a setting that changes no diff data. The cost is one pass over
/// the rows at install: block copies of 20 B rows into a NEW `Arc<DiffLines>` over the
/// same `Arc<TextArena>` (`DiffLines::gather`), so no text is touched, and a highlight
/// worker holding the old `Arc` keeps the order its results are indexed by.
///
/// **Idempotent**, which is what lets every install call it: re-ordering an
/// already-ordered diff yields the identity `order` and returns `false` before
/// touching anything, so a cache hit (whose lines were laid out under this same
/// order) and the two flat layouts (whose order is the identity by construction) both
/// pay an O(files) scan and nothing more.
pub fn order_files(
    lines: &mut Arc<DiffLines>,
    spans: &mut RowSpans,
    files: &mut Arc<Vec<FileEntry>>,
    order: &[usize],
) -> bool {
    let n = files.len();
    if order.len() != n {
        return false;
    }
    // Each file's position in the new order — and, in passing, the check that `order`
    // really is a permutation. A repeated or out-of-range index would drop a file's
    // entry while its lines stayed, so it is refused whole rather than half-applied;
    // `build_file_rows` lists every file exactly once, so this cannot fire.
    let mut rank = vec![usize::MAX; n];
    for (k, &i) in order.iter().enumerate() {
        if i >= n || rank[i] != usize::MAX {
            return false;
        }
        rank[i] = k;
    }
    if rank.iter().enumerate().all(|(i, &k)| i == k) {
        return false;
    }

    // Where each file's patch sits now. `file_line_ranges` is ordered by start and
    // skips bodyless files, so it also gives the head region: everything before the
    // first patch belongs to no file and stays where it is.
    let mut span: Vec<Option<(usize, usize)>> = vec![None; n];
    let bodies = file_line_ranges(files, lines.len());
    let head = bodies.first().map_or(lines.len(), |&(_, s, _)| s);
    for &(i, s, e) in &bodies {
        span[i] = Some((s, e));
    }

    // Past every refusal, so take the write handle only now: an identity re-lay — every
    // cache hit, every flat layout — must not clone an entry list a reader is holding.
    let files = Arc::make_mut(files);

    // Head region, then each file's block in display order. `start[i]` is where file i
    // lands.
    let mut start: Vec<Option<usize>> = vec![None; n];
    let mut ranges: Vec<std::ops::Range<usize>> = Vec::with_capacity(n + 1);
    ranges.push(0..head);
    let mut at = head;
    for &i in order {
        if let Some((s, e)) = span[i] {
            start[i] = Some(at);
            at += e - s;
            ranges.push(s..e);
        }
    }
    let permuted = lines.gather(&ranges);
    // A row and its spans move TOGETHER, block by block, because they are not one value:
    // leave the spans behind and the pane paints one file's colours onto another file's
    // text. Only rows that HAVE spans reach `set`, so re-laying a diff nobody has
    // coloured allocates no slots at all.
    let mut src_spans = std::mem::replace(spans, RowSpans::blank(permuted.len()));
    let mut to = 0;
    for r in &ranges {
        for k in r.clone() {
            if let Some(computed) = src_spans.take(k) {
                spans.set(to, computed);
            }
            to += 1;
        }
    }
    // A NEW Arc over the same text: a highlight worker holding the old one keeps reading
    // the rows it was handed, and nothing is cloned but 20 B rows. The old rows (and the
    // emptied span chunks) go to the reaper, as every freed diff part does.
    let old = std::mem::replace(lines, Arc::new(permuted));
    crate::reaper::dispose((old, src_spans));

    // The entries take the same walk the rows just did — `for &i in order` — and are
    // moved out of a source buffer, wrapped in `Option` so each is `take`n with a plain
    // memcpy. Tagging each with its rank and sorting back into it re-derives an order
    // already in hand, at O(n log n) and a `FileEntry` move per comparison.
    let mut src_files: Vec<Option<FileEntry>> =
        std::mem::take(files).into_iter().map(Some).collect();
    files.reserve_exact(n);
    for &i in order {
        // Every slot is taken exactly once: `order` was checked to be a permutation
        // above, which is also what makes `start[i]` this entry's own body.
        if let Some(mut f) = src_files[i].take() {
            f.diff_line_idx = start[i];
            files.push(f);
        }
    }
    true
}

/// Index of the file whose patch region contains `line` (the last start at or
/// before it), or `None` when `line` is in the pre-file header region. A binary
/// search over the per-diff `file_line_starts`.
pub fn file_index_at_line_opt(starts: &[(usize, usize)], line: usize) -> Option<usize> {
    let k = starts.partition_point(|&(s, _)| s <= line);
    k.checked_sub(1).map(|k| starts[k].1)
}

/// Like `file_index_at_line_opt` but defaults to 0 (the first file) in the header
/// region — for callers that always want a file index.
pub fn file_index_at_line(starts: &[(usize, usize)], line: usize) -> usize {
    file_index_at_line_opt(starts, line).unwrap_or(0)
}

/// One hunk's two line ranges, as spelled in its `@@ -old_start,old_lines
/// +new_start,new_lines @@` header. Copied out of the display's rows so an
/// action can be matched against a freshly generated diff's hunks later, when the
/// original `git2::DiffHunk` is long gone.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct HunkRange {
    pub old_start: u32,
    pub old_lines: u32,
    pub new_start: u32,
    pub new_lines: u32,
}

impl From<&git2::DiffHunk<'_>> for HunkRange {
    /// The write layer reads a generated hunk's ranges in two places that AGENTS.md
    /// requires to agree — the pre-check and the apply callback — so the copy-out
    /// lives here rather than being spelled twice.
    fn from(hunk: &git2::DiffHunk<'_>) -> Self {
        Self {
            old_start: hunk.old_start(),
            old_lines: hunk.old_lines(),
            new_start: hunk.new_start(),
            new_lines: hunk.new_lines(),
        }
    }
}

/// Parse a unified-diff hunk header. git omits a range's count when it is 1
/// (`@@ -1 +1 @@`), so an absent count reads as 1. Returns `None` for anything that
/// isn't a well-formed header — the caller then treats the row as hunkless rather
/// than guessing.
#[must_use]
pub fn parse_hunk_header(text: &str) -> Option<HunkRange> {
    let inner = text.strip_prefix("@@ ")?;
    let inner = &inner[..inner.find(" @@")?];
    let mut sides = inner.split_whitespace();
    let old = sides.next()?.strip_prefix('-')?;
    let new = sides.next()?.strip_prefix('+')?;
    let range = |s: &str| -> Option<(u32, u32)> {
        let mut parts = s.split(',');
        let start = parts.next()?.parse().ok()?;
        let lines = parts.next().map_or(Some(1), |c| c.parse().ok())?;
        Some((start, lines))
    };
    let (old_start, old_lines) = range(old)?;
    let (new_start, new_lines) = range(new)?;
    Some(HunkRange {
        old_start,
        old_lines,
        new_start,
        new_lines,
    })
}

/// The hunk that `line` belongs to: scan back to the nearest `LineKind::Hunk`,
/// stopping at the file boundary so a row in a hunkless file (binary, mode-only) or
/// in a file's header block never inherits the previous file's hunk. `None` ⇒ the
/// row has no hunk to act on.
#[must_use]
pub fn hunk_at_line(lines: &DiffLines, line: usize) -> Option<HunkRange> {
    let mut i = line.min(lines.len().checked_sub(1)?);
    loop {
        match lines.kind(i) {
            LineKind::Hunk => return parse_hunk_header(lines.text(i)),
            // File header / commit header: we've left the hunk body.
            LineKind::FileMeta | LineKind::FileName | LineKind::Meta | LineKind::Stat => {
                return None;
            }
            _ => {}
        }
        i = i.checked_sub(1)?;
    }
}

/// The diff line to scroll to for a page-by-file step, given `top` (the first visible
/// line): when `down`, the next file's start strictly below `top`; otherwise the
/// nearest file start strictly above `top` (so paging up from inside a file lands on
/// its own header first, then the previous file's). None when there's no file in that
/// direction. `starts` is the per-diff `file_line_starts` (sorted, body-bearing files).
pub fn next_file_line(starts: &[(usize, usize)], top: usize, down: bool) -> Option<usize> {
    let starts = starts.iter().map(|&(s, _)| s);
    if down {
        starts.filter(|&s| s > top).min()
    } else {
        starts.filter(|&s| s < top).max()
    }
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
// Crate-visible so the fixtures below (`base_settings`, `diff_of`) are shared rather
// than re-rolled per suite — a diverged baseline makes two suites assert about
// different settings while looking identical.
pub mod tests {
    use super::*;

    use crate::diff::convert::tests::{commit_two_zips, driven_repo};

    use crate::test_repo::file_entry as fe;

    fn text_row(text: &str) -> DiffLine {
        DiffLine::new(text, LineKind::Context)
    }

    #[test]
    fn heap_bytes_weighs_long_lines_by_their_text() {
        let short = DiffData::with_max_chars(vec![text_row("x"); 2].into(), vec![], 1);
        let long_text = "y".repeat(1 << 20);
        let long = DiffData::with_max_chars(
            vec![text_row("x"), text_row(&long_text)].into(),
            vec![],
            long_text.len(),
        );
        assert!(
            long.heap_bytes() - short.heap_bytes() >= (1 << 20) - 1,
            "a 1MB line must weigh ~1MB more than a 1-byte one: {} vs {}",
            long.heap_bytes(),
            short.heap_bytes()
        );
    }

    #[test]
    fn heap_bytes_counts_spans_once_set() {
        let mut d = DiffData::with_max_chars(vec![text_row("abc"); 4].into(), vec![], 3);
        let bare = d.heap_bytes();
        d.spans.set(0, vec![(egui::Color32::RED, 0..3); 10]);
        assert!(d.heap_bytes() >= bare + 10 * std::mem::size_of::<highlight::Span>());
    }

    /// A diff's weight survives the display round trip — the cache charges what it was
    /// charged, now read off the arena in O(chunks) rather than carried beside it.
    #[test]
    fn heap_bytes_survives_the_display_round_trip() {
        let d = DiffData::with_max_chars(vec![text_row("hello"); 3].into(), vec![], 5);
        let before = d.heap_bytes();
        let (lines, spans, files, max_chars, failed) = d.into_parts();
        let back = DiffData::from_parts(lines, spans, files, max_chars, failed);
        assert_eq!(back.heap_bytes(), before);
    }

    /// A diff's row weight is now exact: the row buffer at 20 B a slot plus the chunks'
    /// bytes and the wrap summary's 4 B a block, and every arena byte belongs to exactly
    /// one row (no dead text).
    #[test]
    fn heap_bytes_is_the_row_buffer_plus_the_chunks() {
        let (_d, repo, oid) = everything_repo();
        let data = get_diff_data(
            &repo,
            &RowScope::new(DiffSource::Commit(oid)),
            base_settings(),
            BuildEnv::NONE,
        );
        let lines = &data.lines;
        let text: usize = lines.iter().map(|l| l.text.len()).sum();
        assert_eq!(lines.row_capacity(), lines.len(), "finish shrank the rows");
        assert_eq!(
            lines.heap_bytes(),
            lines.len() * 20 + lines.wrap_blocks().len() * 4 + lines.text_arena().heap_bytes()
        );
        assert_eq!(lines.text_arena().heap_bytes(), text);
    }

    /// No text at all is no chunk at all, and every row still reads as "".
    #[test]
    fn rows_without_text_need_no_chunk() {
        let lines = DiffLines::from(vec![
            DiffLine::new("", LineKind::Blank),
            DiffLine::new("", LineKind::Context),
        ]);
        assert_eq!(lines.text_arena().chunk_count(), 0);
        assert_eq!((lines.text(0), lines.text(1)), ("", ""));
        assert_eq!(lines.rendered_len(1), 0);
        assert_eq!(DiffLines::default().iter().count(), 0);
    }

    /// Running out of chunk indices fails `DiffRows::finish` rather than wrapping an
    /// index onto another file's text. Its two consumers are pinned through real
    /// builds: `a_diff_that_runs_out_of_chunks_builds_as_failed` and
    /// `a_split_worker_that_runs_out_of_chunks_abandons_the_split`.
    #[test]
    fn a_build_that_runs_out_of_chunks_fails() {
        let mut rows = DiffRows::with_limits(ArenaLimits {
            chunk_cap: 1,
            adopt_min: 1,
            max_row: u32::MAX as usize,
        });
        for _ in 0..=usize::from(u16::MAX) + 1 {
            rows.push_parts(LineKind::Context, None, None, &["x"]);
        }
        assert!(rows.finish().is_err());
    }

    /// The stat block this build writes is byte-for-byte what libgit2 would have
    /// written — over a commit carrying every shape the formatter branches on.
    ///
    /// This is the test that justifies not calling `Diff::stats` at all: it keeps
    /// libgit2 as the ORACLE while `diffstat` is the implementation, so the port is
    /// checked against the thing it replaced rather than against its own idea of the
    /// format. `everything_repo` is deliberately the fixture — a modify, an add, a
    /// delete, a rename, a binary change and a mode-only change — because each of
    /// those takes a different branch through the row builder.
    #[test]
    fn the_stat_block_is_what_libgit2_would_have_printed() {
        let (_d, repo, oid) = everything_repo();
        assert_stat_block_matches_libgit2(&repo, oid);
    }

    /// The same oracle over the shapes `everything_repo` does not reach, each of which
    /// is a branch of the formatter that would otherwise go unchecked: counts large
    /// enough to force the bar to SCALE (and with it the `max(minus, 1)` quirk), a path
    /// long enough to squeeze the bar to its floor, a rename that shares a directory
    /// and one that shares none.
    #[test]
    fn the_stat_block_matches_libgit2_on_scaling_and_long_paths() {
        use crate::test_repo::{commit_index, rename_file, stage, temp_repo, write_file};
        let (_d, repo) = temp_repo();
        let deep = "a/very/deeply/nested/directory/that/is/quite/long/indeed.txt";
        write_file(&repo, deep, "x\n");
        write_file(&repo, "src/pkg/old.rs", "one\ntwo\n");
        // A copy source has to be MODIFIED in the same commit for plain `-C` to take
        // it (see `is_rename_source`), so this one is edited below as well as copied.
        write_file(&repo, "src/pkg/dup.rs", "alpha\nbeta\ngamma\n");
        write_file(&repo, "top.txt", "keep\n");
        write_file(&repo, "gone.txt", "delete me\n");
        for p in [
            deep,
            "src/pkg/old.rs",
            "src/pkg/dup.rs",
            "top.txt",
            "gone.txt",
        ] {
            stage(&repo, p);
        }
        commit_index(&repo, &mut repo.index().unwrap(), "base");

        // A big add, so every other file's bar is scaled against it.
        let mut big = String::new();
        for i in 0..900 {
            use std::fmt::Write as _;
            let _ = writeln!(big, "line {i}");
        }
        write_file(&repo, "big.txt", &big);
        write_file(&repo, deep, "x\ny\nz\n");
        rename_file(&repo, "src/pkg/old.rs", "src/pkg/new.rs");
        rename_file(&repo, "top.txt", "moved/deeper/top.txt");
        write_file(&repo, "src/pkg/dup.rs", "alpha\nBETA\ngamma\n");
        write_file(&repo, "src/pkg/dup_copy.rs", "alpha\nbeta\ngamma\n");
        std::fs::remove_file(repo.workdir().unwrap().join("gone.txt")).unwrap();
        let mut index = repo.index().unwrap();
        for p in [
            "big.txt",
            deep,
            "src/pkg/new.rs",
            "src/pkg/dup.rs",
            "src/pkg/dup_copy.rs",
            "moved/deeper/top.txt",
        ] {
            index.add_path(std::path::Path::new(p)).unwrap();
        }
        for p in ["src/pkg/old.rs", "top.txt", "gone.txt"] {
            index.remove_path(std::path::Path::new(p)).unwrap();
        }
        let oid = commit_index(&repo, &mut index, "everything wide");

        assert_stat_block_matches_libgit2(&repo, oid);

        // Control: the fixture really does produce a COPY under `-C`, and a rename
        // under `-M`. Without this the oracle above could agree with libgit2 by both
        // sides finding neither, leaving the `old => new` branch unexercised.
        let s = DiffSettings {
            show_stats: true,
            detect_renames: true,
            detect_copies: true,
            ..base_settings()
        };
        let data = diff_of(&repo, oid, s, None);
        let statuses: Vec<git2::Delta> = data.files.iter().map(|f| f.status).collect();
        assert!(
            statuses.contains(&git2::Delta::Copied),
            "the fixture must exercise a copy: {statuses:?}"
        );
        assert!(
            statuses.contains(&git2::Delta::Renamed),
            "and a rename: {statuses:?}"
        );
        let block: Vec<String> = data
            .lines
            .iter()
            .filter(|l| l.kind == LineKind::Stat)
            .map(|l| l.text.to_string())
            .collect();
        assert!(
            block.iter().filter(|r| r.contains(" => ")).count() >= 2,
            "both the copy and the rename print their old path: {block:#?}"
        );
        // The one that shares a directory prints it once, in braces.
        assert!(
            block.iter().any(|r| r.contains("src/pkg/{")),
            "a same-directory rename or copy collapses its common prefix: {block:#?}"
        );
    }

    /// Both stat-block oracles: the rows this build writes must be the rows
    /// `Diff::stats` would have written — under every combination of the two detection
    /// settings, because each decides whether a delta carries a DIFFERENT old path and
    /// so takes the `old => new` branch of the formatter. A copy is that branch too:
    /// libgit2 compares the paths and never asks which status produced them, and
    /// `FileEntry::old_path` is set for `Copied` exactly as it is for `Renamed`.
    fn assert_stat_block_matches_libgit2(repo: &Repository, oid: git2::Oid) {
        for ((detect_renames, detect_copies), hide_deleted) in
            [(false, false), (true, false), (true, true), (false, true)]
                .into_iter()
                .flat_map(|d| [(d, false), (d, true)])
        {
            let s = DiffSettings {
                show_stats: true,
                detect_renames,
                detect_copies,
                hide_deleted,
                ..base_settings()
            };
            let scope = RowScope::new(DiffSource::Commit(oid));
            // The oracle: the pass this build no longer runs.
            let diff = scoped_diff(repo, s, &scope.paths, |r, o| {
                commit_parent_diff(r, &r.find_commit(oid)?, Some(o))
            })
            .expect("the fixture diffs");
            let buf = diff
                .stats()
                .expect("stats")
                .to_buf(git2::DiffStatsFormat::FULL, STAT_WIDTH)
                .expect("formats");
            let want: Vec<&str> = buf.as_str().expect("utf-8").lines().collect();

            let data = diff_of(repo, oid, s, None);
            let got: Vec<String> = data
                .lines
                .iter()
                .filter(|l| l.kind == LineKind::Stat)
                .map(|l| l.text.to_string())
                .collect();

            assert_eq!(
                got, want,
                "renames={detect_renames} copies={detect_copies} hide_deleted={hide_deleted}"
            );
            // ...and the block really is above the patch, where git draws it.
            let first_stat = data
                .lines
                .iter()
                .position(|l| l.kind == LineKind::Stat)
                .expect("a stat block");
            let first_patch = data.lines.iter().position(|l| l.kind == LineKind::FileMeta);
            if let Some(first_patch) = first_patch {
                assert!(
                    first_stat < first_patch,
                    "the block is drawn above the patch"
                );
            } else {
                assert!(hide_deleted, "a patch exists unless every file was hidden");
            }
        }
    }

    /// The reserved rows are exactly filled: one per delta plus the summary, with no
    /// blank left over. A reservation that did not match `diffstat::block`'s output
    /// would leave an empty row in the middle of the block (or drop the summary), and
    /// every `diff_line_idx` recorded during the patch pass rests on the count being
    /// right before the pass runs.
    #[test]
    fn the_stat_block_fills_every_row_it_reserved() {
        let (_d, repo, oid) = everything_repo();
        let s = DiffSettings {
            show_stats: true,
            ..base_settings()
        };
        let data = diff_of(&repo, oid, s, None);
        let stat: Vec<LineRef<'_>> = data
            .lines
            .iter()
            .filter(|l| l.kind == LineKind::Stat)
            .collect();
        assert_eq!(stat.len(), data.files.len() + 1);
        assert!(
            stat.iter().all(|l| !l.text.is_empty()),
            "every reserved row was written"
        );
        // And each file's recorded patch position still points at its own header.
        for f in data.files.iter() {
            let at = f.diff_line_idx.expect("every fixture file has a body");
            assert_eq!(data.lines.kind(at), LineKind::FileMeta, "{}", f.path);
        }
    }

    /// One commit carrying every shape the two counters could disagree on: a
    /// modify, an add, a delete, a rename, a binary change and a mode-only
    /// change. Returns the repo and that commit's oid.
    ///
    /// `pub` because `history`'s suite wants the same shapes to check its tree-lookup
    /// touch test against the diff — a second fixture would be one that drifts.
    pub fn everything_repo() -> (tempfile::TempDir, Repository, git2::Oid) {
        use crate::test_repo::{commit_index, stage, temp_repo, write_file};
        let (d, repo) = temp_repo();
        write_file(&repo, "text.txt", "one\ntwo\nthree\n");
        std::fs::write(repo.workdir().unwrap().join("bin.dat"), [0u8, 1, 2, 3]).unwrap();
        write_file(&repo, "old.txt", "move me\nsecond line\nthird line\n");
        write_file(&repo, "gone.txt", "delete me\n");
        write_file(&repo, "mode.sh", "#!/bin/sh\necho hi\n");
        for p in ["text.txt", "bin.dat", "old.txt", "gone.txt", "mode.sh"] {
            stage(&repo, p);
        }
        {
            let mut index = repo.index().unwrap();
            commit_index(&repo, &mut index, "base");
        }

        write_file(&repo, "text.txt", "one\nTWO\nthree\nfour\n");
        std::fs::write(repo.workdir().unwrap().join("bin.dat"), [0u8, 9, 9, 9, 9]).unwrap();
        std::fs::rename(
            repo.workdir().unwrap().join("old.txt"),
            repo.workdir().unwrap().join("new.txt"),
        )
        .unwrap();
        std::fs::remove_file(repo.workdir().unwrap().join("gone.txt")).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                repo.workdir().unwrap().join("mode.sh"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        write_file(&repo, "added.txt", "brand new\n");
        let oid = {
            let mut index = repo.index().unwrap();
            index.remove_path(std::path::Path::new("old.txt")).unwrap();
            index.remove_path(std::path::Path::new("gone.txt")).unwrap();
            for p in ["text.txt", "bin.dat", "new.txt", "mode.sh", "added.txt"] {
                index.add_path(std::path::Path::new(p)).unwrap();
            }
            commit_index(&repo, &mut index, "everything at once")
        };
        (d, repo, oid)
    }

    /// One file of `lines` lines, then a commit rewriting every one of them: a diff of
    /// `2 × lines` patch rows in a single hunk, plus the header and diffstat. Returns
    /// the repo and the rewriting commit's oid.
    ///
    /// The row-memory fixture: the rewrite keeps every line's length, so the `-` and
    /// `+` halves weigh the same and nothing in the diff is shared. `pub` because the
    /// store's codec bench measures the same diff the row benches do.
    pub fn synthetic_rewrite_repo(lines: usize) -> (tempfile::TempDir, Repository, git2::Oid) {
        use crate::test_repo::{commit_index, stage, temp_repo};
        use std::fmt::Write as _;
        let body = |word: &str| {
            let mut s = String::with_capacity(lines * 40);
            for i in 0..lines {
                let _ = writeln!(s, "{word} {i:08x} padding padding padding");
            }
            s
        };
        let (d, repo) = temp_repo();
        let path = repo.workdir().unwrap().join("big.txt");
        std::fs::write(&path, body("line")).unwrap();
        stage(&repo, "big.txt");
        {
            let mut index = repo.index().unwrap();
            commit_index(&repo, &mut index, "base");
        }
        std::fs::write(&path, body("LINE")).unwrap();
        stage(&repo, "big.txt");
        let oid = {
            let mut index = repo.index().unwrap();
            commit_index(&repo, &mut index, "rewrite every line")
        };
        (d, repo, oid)
    }

    /// The shared-directory rule, at the boundaries it actually turns on. Both of this
    /// helper's callers had their own suite of these; the cases are the union, since a
    /// case either of them covered is one the other's caller now depends on too.
    #[test]
    fn common_dir_prefix_len_is_the_last_shared_directory_separator() {
        // Sibling directories under a shared ancestor.
        assert_eq!(common_dir_prefix_len("x/ui/actions/", "x/ui/activity/"), 5);
        assert_eq!(common_dir_prefix_len("a/b/one.txt", "a/b/two.txt"), 4);
        // A child of the path above shares the whole parent.
        assert_eq!(common_dir_prefix_len("a/", "a/b/"), 2);
        // Nothing shared.
        assert_eq!(common_dir_prefix_len("a/one.txt", "b/one.txt"), 0);
        assert_eq!(common_dir_prefix_len("docs/", "src/main/"), 0);
        // No directory at all.
        assert_eq!(common_dir_prefix_len("one.txt", "two.txt"), 0);
        // Whole-segment: a shared prefix that is not a directory boundary does not
        // count, in either direction.
        assert_eq!(common_dir_prefix_len("abc/x", "abd/x"), 0);
        assert_eq!(common_dir_prefix_len("src2/x/", "src/x/"), 0);
        // The separator has to be at the same index in both.
        assert_eq!(common_dir_prefix_len("a/b/x", "a/bb/x"), 2);
        // Multibyte segment (α is 2 bytes); the boundary is the ASCII '/'.
        assert_eq!(common_dir_prefix_len("α/foo/", "α/bar/"), 3);
    }

    thread_local! {
        /// Set by `with_parallel_patch_pass` while a test wants the split patch pass to
        /// run over a fixture too small to trip its size gate. Read on the thread that
        /// decides, which is the one that set it.
        static FORCE_PARALLEL: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    }

    /// The forced worker count, if a test is asking for one.
    pub(super) fn forced_parallel_workers() -> Option<usize> {
        FORCE_PARALLEL.with(std::cell::Cell::get)
    }

    /// Run `f` with the patch pass split across `workers` threads whatever the diff's
    /// size. Restores the previous setting on the way out, panic included, so one test
    /// cannot leak the override into the next.
    pub fn with_parallel_patch_pass<T>(workers: usize, f: impl FnOnce() -> T) -> T {
        struct Restore(Option<usize>);
        impl Drop for Restore {
            fn drop(&mut self) {
                FORCE_PARALLEL.with(|c| c.set(self.0));
            }
        }
        let _restore = Restore(FORCE_PARALLEL.with(std::cell::Cell::get));
        FORCE_PARALLEL.with(|c| c.set(Some(workers)));
        f()
    }

    thread_local! {
        /// Set by `with_build_limits` while a test wants a build's arena cut under
        /// small limits. Read by `build_limits` on the thread that starts the build.
        static FORCE_LIMITS: std::cell::Cell<Option<ArenaLimits>> = const { std::cell::Cell::new(None) };
    }

    /// The forced build limits, if a test is asking for them.
    pub(super) fn forced_build_limits() -> Option<ArenaLimits> {
        FORCE_LIMITS.with(std::cell::Cell::get)
    }

    /// Run `f` with every build it starts cutting its text under `limits`. Restores the
    /// previous setting on the way out, panic included, as `with_parallel_patch_pass`
    /// does.
    pub fn with_build_limits<T>(limits: ArenaLimits, f: impl FnOnce() -> T) -> T {
        struct Restore(Option<ArenaLimits>);
        impl Drop for Restore {
            fn drop(&mut self) {
                FORCE_LIMITS.with(|c| c.set(self.0));
            }
        }
        let _restore = Restore(FORCE_LIMITS.with(std::cell::Cell::get));
        FORCE_LIMITS.with(|c| c.set(Some(limits)));
        f()
    }

    /// Limits a build runs out of chunk indices under within 65,537 non-empty rows:
    /// every row needs its own chunk.
    const ONE_BYTE_CHUNKS: ArenaLimits = ArenaLimits {
        chunk_cap: 1,
        adopt_min: 1,
        max_row: u32::MAX as usize,
    };

    /// A commit adding two files, one of more rows than a `u16` can name chunks for
    /// under `ONE_BYTE_CHUNKS` — so a build of it runs out, and only under those
    /// limits. Two deltas because the split gate takes `forced.min(deltas)`: with one
    /// the "split" would quietly be the sequential pass.
    fn too_many_chunks_repo() -> (tempfile::TempDir, Repository, git2::Oid) {
        let (d, repo) = crate::test_repo::temp_repo();
        crate::test_repo::commit_file(&repo, "seed.txt", "seed\n", "base");
        let body = "x\n".repeat(usize::from(u16::MAX) + 2);
        crate::test_repo::write_file(&repo, "big.txt", &body);
        crate::test_repo::write_file(&repo, "small.txt", "small\n");
        let mut index = repo.index().unwrap();
        for path in ["big.txt", "small.txt"] {
            index.add_path(std::path::Path::new(path)).unwrap();
        }
        let oid = crate::test_repo::commit_index(&repo, &mut index, "many rows");
        (d, repo, oid)
    }

    /// The build's own consumer of an exhausted arena: `build_diff_data` logs it and
    /// returns `DiffData::empty()`, which every cache refuses (`build_failed`). Through
    /// both patch passes — the split one abandons and falls back to the sequential one,
    /// which then fails the same way — against a control showing the same commit builds
    /// whole under the app's limits.
    #[test]
    fn a_diff_that_runs_out_of_chunks_builds_as_failed() {
        let (_d, repo, oid) = too_many_chunks_repo();
        let scope = RowScope::new(DiffSource::Commit(oid));
        let s = base_settings();
        let whole = get_diff_data(&repo, &scope, s, BuildEnv::NONE);
        assert!(!whole.build_failed(), "control: the default limits fit it");
        assert!(whole.lines.len() > usize::from(u16::MAX) + 1);

        let sequential = with_build_limits(ONE_BYTE_CHUNKS, || {
            with_parallel_patch_pass(0, || get_diff_data(&repo, &scope, s, BuildEnv::NONE))
        });
        assert!(sequential.build_failed(), "sequential pass");
        let progress = DiffProgress::default();
        let split = with_build_limits(ONE_BYTE_CHUNKS, || {
            with_parallel_patch_pass(2, || {
                get_diff_data(&repo, &scope, s, BuildEnv::tracked(None, &progress))
            })
        });
        assert!(split.build_failed(), "split pass");
    }

    /// The split pass's consumer: a worker whose part runs out of chunk indices
    /// abandons the whole split (`parallel_delta_patches` answers `None`), and the build
    /// takes the sequential pass, as for any worker failure — never a merge missing a
    /// delta's rows.
    #[test]
    fn a_split_worker_that_runs_out_of_chunks_abandons_the_split() {
        let (_d, repo, oid) = too_many_chunks_repo();
        let scope = RowScope::new(DiffSource::Commit(oid));
        let s = base_settings();
        let split = || {
            let mut opts = scoped_diff_opts(s, &scope.paths);
            let mut diff = source_diff(&repo, &scope, s, &mut opts).expect("diff");
            detect_similar(&mut diff, s);
            parallel_delta_patches(
                &repo,
                &scope,
                s,
                BuildEnv::NONE,
                &diff,
                &hidden_deletions(&diff, s),
                2,
            )
            .is_some()
        };
        assert!(
            split(),
            "control: under the app's limits the split completes"
        );
        assert!(!with_build_limits(ONE_BYTE_CHUNKS, split));
    }

    /// A build that failed returns `DiffData::empty()` — no rows at all, where any real
    /// build has at least its header. Its "0 files" must never reach the stats column:
    /// it would sit there as a real answer until the next invalidation.
    #[test]
    fn a_failed_build_has_no_stats_to_give() {
        let failed = DiffData::empty();
        assert!(failed.build_failed());
        assert!(built_stats(&failed).is_none());
        let built = DiffData::new(
            vec![DiffLine::new("commit abc", LineKind::Meta)],
            vec![crate::test_repo::file_entry("a.rs", None)],
        );
        assert!(!built.build_failed());
        assert_eq!(built_stats(&built).map(|s| s.files), Some(1));
    }

    /// Baseline `DiffSettings` for every fixture in this module: git's default
    /// context, every toggle off. Tests override the one flag under test with
    /// struct-update syntax: `DiffSettings { ignore_ws: true, ..base_settings() }`.
    pub fn base_settings() -> DiffSettings {
        DiffSettings {
            context: 3,
            ignore_ws: false,
            ignore_blank_lines: false,
            show_stats: false,
            detect_renames: false,
            detect_copies: false,
            textconv: false,
            hide_deleted: false,
        }
    }

    fn stats_settings(detect_renames: bool) -> DiffSettings {
        DiffSettings {
            detect_renames,
            ..base_settings()
        }
    }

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

    /// `max_chars` sizes the pane's horizontal scroll range, and the build accumulates
    /// it as it pushes rows (`DiffRows`) instead of rescanning the finished diff. So it
    /// has to say what a rescan would, whichever part of the build produced the widest
    /// row — a push that skipped its measurement under-reports, and the direction
    /// matters: too small truncates the scroll range for the one line that needed it.
    #[test]
    fn max_chars_matches_a_rescan_of_the_finished_rows() {
        let (_d, repo, oid) = everything_repo();
        for show_stats in [false, true] {
            let s = DiffSettings {
                show_stats,
                ..base_settings()
            };
            let data = diff_of(&repo, oid, s, None);
            assert_eq!(
                data.max_chars,
                data.lines
                    .iter()
                    .map(|l| row_chars(l.text))
                    .max()
                    .unwrap_or(0),
                "show_stats={show_stats}"
            );
            assert!(data.max_chars > 0, "control: the fixture has rows");
        }
    }

    /// The wrap index skips whole blocks on the tab counts the rows carry, so a count
    /// has to be right for every row a build emits, not merely the patch body — a header
    /// or diffstat row whose tabs went uncounted would be sliced by `len()`, three
    /// columns short per tab, and clipped where wrapping leaves no horizontal scroll.
    ///
    /// Held to a recount of each row's text, over a fixture with a tab in the commit
    /// message, in a file NAME (which the diffstat prints raw, where git's own headers
    /// quote it) and in the patch.
    #[test]
    fn every_built_row_carries_its_tab_count() {
        use crate::test_repo::{commit_file, temp_repo};
        let (_d, repo) = temp_repo();
        commit_file(&repo, "base.txt", "a\n", "base");
        let oid = commit_file(
            &repo,
            "tab\tname.txt",
            "\tindented\nplain\n",
            "subject\n\n\tindented body",
        );
        for show_stats in [false, true] {
            let s = DiffSettings {
                show_stats,
                ..base_settings()
            };
            let data = diff_of(&repo, oid, s, None);
            let lines = &data.lines;
            let recount = |i: usize| lines.text(i).bytes().filter(|&b| b == b'\t').count();
            let mut kinds = vec![LineKind::Meta, LineKind::Add];
            if show_stats {
                kinds.push(LineKind::Stat);
            }
            for kind in kinds {
                assert!(
                    (0..lines.len()).any(|i| lines.kind(i) == kind && recount(i) > 0),
                    "control: a {kind:?} row holds a tab (show_stats={show_stats})"
                );
            }
            for i in 0..lines.len() {
                assert_eq!(
                    lines.tab_count(i),
                    recount(i),
                    "row {i} {:?} (show_stats={show_stats})",
                    lines.text(i)
                );
            }
        }
    }

    /// `ignore_blank_lines` is git's `--ignore-blank-lines`, and it is not a stronger
    /// `ignore_ws`: one is about a line's EXISTENCE, the other about whitespace within a
    /// line, so neither covers the other.
    #[test]
    fn ignore_blank_lines_hides_an_added_blank_line() {
        use crate::test_repo::{commit_file, temp_repo};
        let (_d, repo) = temp_repo();
        commit_file(&repo, "f.txt", "one\ntwo\n", "base");
        let oid = commit_file(&repo, "f.txt", "one\n\ntwo\n", "blank line added");
        let added = |s| {
            diff_of(&repo, oid, s, None)
                .lines
                .iter()
                .filter(|l| l.kind == LineKind::Add)
                .count()
        };
        assert_eq!(added(base_settings()), 1, "a change by default");
        assert_eq!(
            added(DiffSettings {
                ignore_ws: true,
                ..base_settings()
            }),
            1,
            "ignore_ws collapses whitespace WITHIN a line; the line is still added"
        );
        assert_eq!(
            added(DiffSettings {
                ignore_blank_lines: true,
                ..base_settings()
            }),
            0
        );
    }

    /// The write layer generates through `showing_all_content` and diagnoses a refusal
    /// through `hiding_label`, so the two have to agree on the list.
    #[test]
    fn content_hiding_options_are_cleared_and_named_together() {
        let both = DiffSettings {
            ignore_ws: true,
            ignore_blank_lines: true,
            context: 9,
            detect_renames: true,
            ..base_settings()
        };
        let shown = both.showing_all_content();
        assert!(!shown.ignore_ws && !shown.ignore_blank_lines);
        assert_eq!(
            (shown.context, shown.detect_renames),
            (9, true),
            "the rest of the display's shape is what makes the hunks line up"
        );
        assert_eq!(both.hiding_label(), Some(IGNORE_WS_LABEL));
        assert_eq!(
            DiffSettings {
                ignore_blank_lines: true,
                ..base_settings()
            }
            .hiding_label(),
            Some(IGNORE_BLANK_LINES_LABEL)
        );
        assert_eq!(
            shown.hiding_label(),
            None,
            "nothing hidden, nothing to name"
        );
    }

    /// `hide_deleted` drops ROWS, never a `git2::Diff` delta — an action diff is a raw
    /// `git2::Diff` built from `diff_opts`, which does not read it. So the write layer
    /// neither clears it (that would claim it reaches a patch) nor names it in a
    /// refusal (no hunk the reader can click is hidden by it).
    #[test]
    fn hide_deleted_is_not_an_option_that_hides_a_hunk() {
        let s = DiffSettings {
            hide_deleted: true,
            ..base_settings()
        };
        assert!(s.showing_all_content().hide_deleted);
        assert!(s.hiding_options().is_empty());
        assert_eq!(s.hiding_label(), None);
    }

    #[test]
    fn every_option_showing_all_content_clears_is_one_hiding_label_names() {
        // What the exhaustive destructures buy is that a new field must be LOOKED at in
        // both methods — not that the two agree about it. Clearing a field in
        // `showing_all_content` and writing `_` for it in `hiding_label` compiles, and
        // the write layer then refuses that hunk as `Stale`: a permanently false reason,
        // which is the failure both methods exist to prevent. So the biconditional is
        // pinned over every combination rather than sampled at two points.
        for bits in 0..1u8 << 7 {
            let bit = |n: u8| bits & (1 << n) != 0;
            let s = DiffSettings {
                context: u32::from(bits),
                ignore_ws: bit(0),
                ignore_blank_lines: bit(1),
                show_stats: bit(2),
                detect_renames: bit(3),
                detect_copies: bit(4),
                textconv: bit(5),
                hide_deleted: bit(6),
            };
            assert_eq!(
                s.hiding_label().is_none(),
                s.showing_all_content() == s,
                "an option is cleared but not named, or named but not cleared ({bits:#b})"
            );
        }
    }

    /// The header block is the caller's, assembled before `append_diff_body` runs, and
    /// a commit message line is routinely the widest row in a small diff — so
    /// `DiffRows::new` measures what it is handed rather than starting at zero.
    #[test]
    fn max_chars_counts_the_commit_message_header() {
        use crate::test_repo::{commit_file, temp_repo};
        let (_d, repo) = temp_repo();
        commit_file(&repo, "f.txt", "a\n", "base");
        let wide = "x".repeat(300);
        let oid = commit_file(&repo, "f.txt", "b\n", &wide);
        let data = diff_of(&repo, oid, base_settings(), None);
        // The message is indented by four, and nothing in this patch comes close.
        assert_eq!(data.max_chars, wide.chars().count() + 4);
    }

    /// Counted in CHARS, not bytes: `text.len()` is exact for ASCII and three times too
    /// wide for CJK, which would size the scroll range for a line that isn't there.
    #[test]
    fn max_chars_counts_characters_not_bytes() {
        use crate::test_repo::{commit_file, temp_repo};
        let (_d, repo) = temp_repo();
        let wide = "日".repeat(100);
        let oid = commit_file(&repo, "f.txt", &format!("{wide}\n"), "cjk");
        let data = diff_of(&repo, oid, base_settings(), None);
        // The added row, plus its `+` marker — not the 300 bytes it occupies.
        assert_eq!(data.max_chars, 101);
    }

    /// `extend` measures every row it takes, not the first or the last. The sweep's
    /// synthesized header goes in this way, and its `diff --git` line is as wide as the
    /// path is long.
    #[test]
    fn extending_rows_measures_each_one() {
        for widest in 0..3 {
            let mut rows = DiffRows::new(Vec::new());
            // The same three rows in each rotation, so no position is privileged.
            let mut lines: Vec<DiffLine> = (0..3)
                .map(|i| DiffLine::new("-".repeat(i * 10 + 1), LineKind::FileMeta))
                .collect();
            lines.rotate_left(widest);
            rows.extend(lines);
            let (lines, max_chars) = rows.finish().expect("fits");
            assert_eq!(
                max_chars,
                lines.iter().map(|l| row_chars(l.text)).max().unwrap()
            );
            assert_eq!(max_chars, 21);
        }
    }

    /// A rewind takes the widest row back with the rows it drops. `emit_converted`
    /// abandons a half-written converted patch and falls back to the raw body; a
    /// running maximum cannot be un-maxed by truncating alone, so the mark carries it.
    #[test]
    fn rewinding_rows_restores_the_widest_one() {
        let mut rows = DiffRows::new(vec![DiffLine::new("short", LineKind::Meta)]);
        let mark = rows.mark();
        rows.push(DiffLine::new(
            "a much wider row than that one",
            LineKind::Add,
        ));
        assert!(rows.max_chars > mark.max_chars, "control: the row is wider");
        rows.rewind(mark);
        assert_eq!(rows.len(), 1);
        let (lines, max_chars) = rows.finish().expect("fits");
        assert_eq!(
            max_chars,
            lines.iter().map(|l| row_chars(l.text)).max().unwrap()
        );
    }

    /// A row written from its parts is their concatenation, measured like any other
    /// row; `set` measures what it writes and ignores a slot out of range; and the
    /// finished rows carry no spare capacity.
    #[test]
    fn pushing_parts_stores_their_concatenation_and_measures_it() {
        let mut rows = DiffRows::new(vec![DiffLine::new("head", LineKind::Meta)]);
        rows.push_parts(
            LineKind::Add,
            None,
            NonZeroU32::new(7),
            &["+", "a\tbcdefgh"],
        );
        rows.push_parts(
            LineKind::Context,
            NonZeroU32::new(3),
            NonZeroU32::new(8),
            &["", ""],
        );
        rows.reserve_blank(1, LineKind::Stat);
        rows.set(3, LineKind::Stat, "wider than anything else");
        rows.set(9, LineKind::Stat, "out of range is a no-op");
        let (lines, max_chars) = rows.finish().expect("fits");
        assert_eq!(lines.len(), 4);
        assert_eq!(
            lines.line(1),
            LineRef {
                text: "+a\tbcdefgh",
                kind: LineKind::Add,
                old_lineno: None,
                new_lineno: NonZeroU32::new(7),
            }
        );
        assert_eq!(lines.text(2), "");
        assert_eq!(lines.linenos(2), (NonZeroU32::new(3), NonZeroU32::new(8)));
        assert_eq!(lines.text(3), "wider than anything else");
        assert_eq!(max_chars, "wider than anything else".len());
        assert_eq!(
            lines.tab_count(1),
            1,
            "the tab in the second part was counted"
        );
        assert_eq!(
            lines.row_capacity(),
            lines.len(),
            "finish gives back the spare capacity"
        );
    }

    /// The split pass's merge is the one way into `DiffRows` that does not measure: it
    /// trusts what `finish_part` carried. So a host merged with two parts — one holding
    /// a row wider than anything in the host, one holding a tab — has to come out as if
    /// the same rows had been pushed into it one by one: same rows, same widest row,
    /// same tab count on every row.
    ///
    /// Under both ways a part's text can enter the host: COPIED (the app's limits, where
    /// no chunk this small reaches `ADOPT_MIN`) and ADOPTED (8-byte chunks adopted from
    /// 4 bytes up, so the parts' chunks are moved in whole and their rows rebased onto
    /// them) — each asserted by whether the parts' chunk allocations survive the merge.
    #[test]
    fn merging_parts_measures_what_pushing_the_same_rows_does() {
        let small = ArenaLimits {
            chunk_cap: 8,
            adopt_min: 4,
            max_row: u32::MAX as usize,
        };
        merge_matches_pushing(ArenaLimits::DEFAULT, false);
        merge_matches_pushing(small, true);
    }

    fn merge_matches_pushing(limits: ArenaLimits, adopts: bool) {
        type Row = (
            LineKind,
            Option<NonZeroU32>,
            Option<NonZeroU32>,
            [&'static str; 2],
        );
        let host: [Row; 1] = [(
            LineKind::Context,
            NonZeroU32::new(1),
            NonZeroU32::new(1),
            [" ", "host"],
        )];
        let wide: [Row; 5] = [
            (
                LineKind::Add,
                None,
                NonZeroU32::new(2),
                ["+", "a row much wider than the host's"],
            ),
            (LineKind::Del, NonZeroU32::new(2), None, ["-", "x"]),
            (
                LineKind::Context,
                NonZeroU32::new(3),
                NonZeroU32::new(3),
                [" ", "y"],
            ),
            (LineKind::Add, None, NonZeroU32::new(4), ["+", "z"]),
            (LineKind::Add, None, NonZeroU32::new(5), ["+", "w"]),
        ];
        let tabbed: [Row; 2] = [
            (LineKind::Add, None, NonZeroU32::new(6), ["+", "\tindented"]),
            (
                LineKind::Context,
                NonZeroU32::new(7),
                NonZeroU32::new(7),
                [" ", "plain"],
            ),
        ];
        let push_all = |rows: &mut DiffRows, from: &[Row]| {
            for (kind, old, new, parts) in from {
                rows.push_parts(*kind, *old, *new, parts);
            }
        };
        let header = || vec![DiffLine::new("head", LineKind::Meta)];

        let mut sequential = DiffRows::start(limits, header());
        for block in [&host[..], &wide, &tabbed] {
            push_all(&mut sequential, block);
        }

        let mut merged = DiffRows::start(limits, header());
        push_all(&mut merged, &host);
        let mut parts = Vec::new();
        for block in [&wide[..], &tabbed] {
            let mut part = DiffRows::start(limits, Vec::new());
            push_all(&mut part, block);
            parts.push(part.finish_part().expect("fits"));
        }
        let part_chunks: Vec<(*const u8, usize)> = parts
            .iter()
            .flat_map(|p| p.text.chunk_ptrs().into_iter().zip(p.text.chunk_lens()))
            .collect();
        assert!(
            parts[0].rows.iter().all(|r| r.tabs == 0) && parts[1].rows[0].tabs == 1,
            "control: only the second holds a tab"
        );
        assert!(
            parts[0].max_chars > merged.max_chars,
            "control: the first is the wider"
        );
        for part in parts {
            merged.extend_measured(part);
        }

        let (want, want_chars) = sequential.finish().expect("fits");
        let (got, got_chars) = merged.finish().expect("fits");
        if adopts {
            // A pointer survives only a MOVE; a copied chunk is freed by the merge. EVERY
            // part chunk the limits adopt must be present (one surviving by allocator
            // reuse of a freed copy cannot satisfy all of them), and the arena holds
            // exactly 6 chunks (counted from the fixture: the host's, those adopted
            // and the copied remainder).
            let kept = got.text_arena().chunk_ptrs();
            let adopted: Vec<_> = part_chunks
                .iter()
                .filter(|(_, len)| *len >= limits.adopt_min)
                .collect();
            assert!(!adopted.is_empty(), "control: some part chunk is adoptable");
            for (ptr, len) in &adopted {
                assert!(
                    kept.contains(ptr),
                    "{limits:?}: the {len}-byte part chunk is adopted"
                );
            }
            assert_eq!(
                got.text_arena().chunk_count(),
                6,
                "{limits:?}: the merged arena's chunk count"
            );
        } else {
            // Not by pointer: a freed part chunk's address may be reused by the host.
            assert_eq!(
                got.text_arena().chunk_count(),
                1,
                "{limits:?}: the parts' text is copied into the host's one chunk"
            );
        }
        assert_eq!(
            got.iter().collect::<Vec<_>>(),
            want.iter().collect::<Vec<_>>()
        );
        assert_eq!(got_chars, want_chars);
        assert_eq!(got_chars, "+a row much wider than the host's".len());
        let counts = |l: &DiffLines| (0..l.len()).map(|i| l.tab_count(i)).collect::<Vec<_>>();
        assert_eq!(
            counts(&got),
            counts(&want),
            "every row's tab count survives the merge"
        );
        assert_eq!(got.wrap_blocks(), want.wrap_blocks());
    }

    /// A reserved row is measured when it is WRITTEN, not when it is reserved: the
    /// diffstat block reserves its rows before the patch pass (so every
    /// `diff_line_idx` that pass records is right) and fills them once the counts are
    /// final.
    #[test]
    fn a_filled_placeholder_row_is_measured() {
        let mut rows = DiffRows::new(Vec::new());
        rows.reserve_blank(2, LineKind::Stat);
        assert_eq!(rows.max_chars, 0, "an empty placeholder widens nothing");
        rows.set(1, LineKind::Stat, "a filled stat row");
        let (lines, max_chars) = rows.finish().expect("fits");
        assert_eq!(
            max_chars,
            lines.iter().map(|l| row_chars(l.text)).max().unwrap()
        );
        assert_eq!(max_chars, "a filled stat row".len());
    }

    /// git's line numbers ride along on every patch row: a context row carries
    #[test]
    fn range_diff_collapses_two_edits_to_one_file() {
        use crate::test_repo::{commit_file, temp_repo};
        let (_d, repo) = temp_repo();
        let base = commit_file(&repo, "f.txt", "a\nb\nc\n", "base");
        commit_file(&repo, "f.txt", "a\nB\nc\n", "second");
        let head = commit_file(&repo, "f.txt", "a\nB\nC\n", "third");

        let data = get_range_diff(
            &repo,
            RangeEnds { base, head },
            base_settings(),
            &RowScope::new(DiffSource::Range(RangeEnds { base, head })),
            BuildEnv::NONE,
        );

        assert_eq!(
            data.files.len(),
            1,
            "two commits touched one file; the range shows it once"
        );
        assert_eq!(data.files[0].path, "f.txt");
        assert_eq!((data.files[0].additions, data.files[0].deletions), (2, 2));
    }

    /// The property that makes a range diff different from replaying its commits:
    /// work that cancels out inside the range is not a change OF the range.
    #[test]
    fn range_diff_omits_a_file_added_and_deleted_inside_the_range() {
        use crate::test_repo::{commit_file, commit_index, temp_repo};
        let (_d, repo) = temp_repo();
        let base = commit_file(&repo, "keep.txt", "k\n", "base");
        commit_file(&repo, "temp.txt", "t\n", "add temp");
        std::fs::remove_file(repo.workdir().unwrap().join("temp.txt")).unwrap();
        let head = {
            let mut index = repo.index().unwrap();
            index.remove_path(std::path::Path::new("temp.txt")).unwrap();
            commit_index(&repo, &mut index, "drop temp")
        };

        let data = get_range_diff(
            &repo,
            RangeEnds { base, head },
            base_settings(),
            &RowScope::new(DiffSource::Range(RangeEnds { base, head })),
            BuildEnv::NONE,
        );

        assert!(
            data.files.is_empty(),
            "added and deleted inside the range cancels out, got {:?}",
            data.files.iter().map(|f| &f.path).collect::<Vec<_>>()
        );
    }

    /// The uncommitted row lists what `git status` does: an untracked file — nested
    /// inside an untracked directory too — shown whole as an addition, and an ignored
    /// one not at all.
    #[test]
    fn the_worktree_diff_shows_untracked_files_whole_and_skips_ignored_ones() {
        use crate::test_repo::{commit_file, temp_repo, write_file};
        let (_d, repo) = temp_repo();
        commit_file(&repo, ".gitignore", "*.log\n", "base");
        write_file(&repo, "new.txt", "one\ntwo\n");
        write_file(&repo, "fresh/dir/deep.txt", "deep\n");
        write_file(&repo, "noise.log", "ignored\n");

        let data = get_working_tree_diff(
            &repo,
            base_settings(),
            &RowScope::new(DiffSource::Uncommitted),
            BuildEnv::NONE,
        );
        let paths: Vec<&str> = data.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["fresh/dir/deep.txt", "new.txt"]);
        let new = &data.files[1];
        assert_eq!((new.additions, new.deletions), (2, 0));
        assert!(data.lines.iter().any(|l| l.text == "+two"), "shown whole");
    }

    /// A path filter reaches INTO a new directory: libgit2's listing names the directory
    /// once (`fresh/`) and matches a pathspec against that entry, so `-- fresh/dir` used
    /// to find nothing there. The walk applies the filter to the files themselves.
    #[test]
    fn a_path_filter_reaches_untracked_files_inside_a_new_directory() {
        use crate::test_repo::{commit_file, temp_repo, write_file};
        let (_d, repo) = temp_repo();
        commit_file(&repo, "a.txt", "1\n", "base");
        write_file(&repo, "a.txt", "2\n");
        write_file(&repo, "fresh/dir/deep.txt", "deep\n");
        write_file(&repo, "fresh/other.txt", "o\n");
        let scope = RowScope {
            source: DiffSource::Uncommitted,
            paths: vec!["fresh/dir".to_string()],
        };
        let data = get_working_tree_diff(&repo, base_settings(), &scope, BuildEnv::NONE);
        let paths: Vec<&str> = data.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["fresh/dir/deep.txt"]);
        assert!(data.lines.iter().any(|l| l.text == "+deep"));

        assert!(worktree_has_changes(&repo, &["fresh/dir".into()]));
        assert!(!worktree_has_changes(&repo, &["nowhere".into()]));
    }

    /// Under a pathspec the diff is taken over exactly the covered paths, tracked and
    /// untracked alike, off the one unscoped listing — a deletion and a modification in
    /// scope, one out of it, and a new file inside a new directory.
    #[test]
    fn a_path_filter_selects_tracked_and_untracked_paths_off_one_listing() {
        use crate::test_repo::{commit_file, temp_repo, write_file};
        let (_d, repo) = temp_repo();
        commit_file(&repo, "keep/a.txt", "1\n", "a");
        commit_file(&repo, "keep/gone.txt", "g\n", "gone");
        commit_file(&repo, "other.txt", "o\n", "o");
        write_file(&repo, "keep/a.txt", "2\n");
        std::fs::remove_file(repo.workdir().unwrap().join("keep/gone.txt")).unwrap();
        write_file(&repo, "other.txt", "changed\n");
        write_file(&repo, "keep/fresh/new.txt", "n\n");
        let paths = ["keep".to_string()];
        let (diff, withheld) = worktree_diff_reporting(&repo, base_settings(), &paths).unwrap();
        assert_eq!(withheld, None);
        let got: Vec<_> = diff
            .deltas()
            .map(|d| {
                (
                    String::from_utf8_lossy(delta_path_bytes(&d)).into_owned(),
                    d.status(),
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                ("keep/a.txt".to_string(), git2::Delta::Modified),
                ("keep/fresh/new.txt".to_string(), git2::Delta::Untracked),
                ("keep/gone.txt".to_string(), git2::Delta::Deleted),
            ]
        );
    }

    /// A nested clone is one opaque entry to git: never walked, never counted, and
    /// never a row — nor is a new directory holding nothing but one, which used to come
    /// back as a bodyless `vendor/` "file".
    #[test]
    fn a_nested_repository_is_neither_counted_nor_listed() {
        use crate::test_repo::{commit_file, temp_repo, write_file};
        let (_d, repo) = temp_repo();
        commit_file(&repo, "a.txt", "1\n", "base");
        let wd = repo.workdir().unwrap().to_path_buf();
        for nested in ["nested", "vendor/lib"] {
            git2::Repository::init(wd.join(nested)).unwrap();
            for i in 0..=MAX_UNTRACKED_FILES {
                write_file(&repo, &format!("{nested}/f{i}.txt"), "x\n");
            }
        }
        write_file(&repo, "real.txt", "r\n");

        let (diff, withheld) = worktree_diff_reporting(&repo, base_settings(), &[]).unwrap();
        assert_eq!(withheld, None, "the clones' files are not ours to count");
        let paths: Vec<_> = diff
            .deltas()
            .map(|d| String::from_utf8_lossy(delta_path_bytes(&d)).into_owned())
            .collect();
        assert_eq!(paths, ["real.txt"]);
    }

    /// Over the file budget every untracked file is withheld — the tracked change
    /// still shows — and the header says so. Counting stops at the first file past
    /// the limit, however many more there are: that is the whole cost bound.
    #[test]
    fn too_many_untracked_files_are_withheld_with_a_notice() {
        use crate::test_repo::{commit_file, temp_repo, write_file};
        let (_d, repo) = temp_repo();
        commit_file(&repo, "a.txt", "1\n", "base");
        write_file(&repo, "a.txt", "2\n");
        write_file(&repo, "top.txt", "t\n");
        for i in 0..MAX_UNTRACKED_FILES + 50 {
            write_file(&repo, &format!("gen/{}/f{i}.txt", i % 7), "x\n");
        }

        let (diff, withheld) = worktree_diff_reporting(&repo, base_settings(), &[]).unwrap();
        let w = withheld.expect("over budget");
        assert_eq!(
            w.files,
            MAX_UNTRACKED_FILES + 1,
            "counting stops past the limit"
        );
        assert_eq!(diff.deltas().len(), 1, "only the tracked change is left");

        let data = get_working_tree_diff(
            &repo,
            base_settings(),
            &RowScope::new(DiffSource::Uncommitted),
            BuildEnv::NONE,
        );
        let paths: Vec<&str> = data.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["a.txt"]);
        assert_eq!(data.lines.text(1), &*w.notice());
        assert!(data.lines.text(1).starts_with("Untracked files not shown"));
    }

    /// One file can spend the byte budget on its own.
    #[test]
    fn untracked_bytes_over_budget_are_withheld() {
        use crate::test_repo::{commit_file, temp_repo, write_file};
        let (_d, repo) = temp_repo();
        commit_file(&repo, "a.txt", "1\n", "base");
        write_file(&repo, "small.txt", "s\n");
        let big = usize::try_from(MAX_UNTRACKED_BYTES).unwrap() + 1;
        std::fs::write(repo.workdir().unwrap().join("dump.sql"), vec![b'x'; big]).unwrap();

        let (diff, withheld) = worktree_diff_reporting(&repo, base_settings(), &[]).unwrap();
        assert!(withheld.is_some_and(|w| w.bytes > MAX_UNTRACKED_BYTES));
        assert_eq!(diff.deltas().len(), 0);
    }

    /// The walk of a new directory skips what `.gitignore` excludes, as libgit2's own
    /// walk does — or an ignored build tree inside it would spend the budget on files
    /// the diff was never going to show.
    #[test]
    fn ignored_files_in_a_new_directory_do_not_count_against_the_budget() {
        use crate::test_repo::{commit_file, temp_repo, write_file};
        let (_d, repo) = temp_repo();
        commit_file(&repo, ".gitignore", "target/\n*.log\n", "base");
        write_file(&repo, "module/src/Main.java", "class Main {}\n");
        for i in 0..MAX_UNTRACKED_FILES + 10 {
            write_file(&repo, &format!("module/target/c{i}.class"), "x");
        }
        write_file(&repo, "module/build.log", "noise\n");

        let (diff, withheld) = worktree_diff_reporting(&repo, base_settings(), &[]).unwrap();
        assert_eq!(withheld, None);
        let paths: Vec<_> = diff
            .deltas()
            .map(|d| String::from_utf8_lossy(delta_path_bytes(&d)).into_owned())
            .collect();
        assert_eq!(paths, ["module/src/Main.java"]);
    }

    /// Ignored entries cost a look each even though they never count, so the walk has
    /// its own cap. Running out of it AFTER finding a file is over budget — what else
    /// is there cannot be known — and the notice names that limit, not a file count.
    /// (`a/` lists before `b/`, so the file is found before the cap, whatever order the
    /// filesystem hands a directory's entries back in.)
    #[test]
    fn running_out_of_walk_after_a_file_is_over_budget() {
        use crate::test_repo::{commit_file, temp_repo, write_file};
        let (_d, repo) = temp_repo();
        commit_file(&repo, ".gitignore", "*.log\n", "base");
        write_file(&repo, "a/keep.txt", "k\n");
        for i in 0..=MAX_UNTRACKED_WALK {
            write_file(&repo, &format!("b/l{i}.log"), "");
        }
        let (_, withheld) = worktree_diff_reporting(&repo, base_settings(), &[]).unwrap();
        let w = withheld.expect("the walk gives up");
        assert_eq!(w.files, 1);
        assert!(
            w.notice().contains("entries to look through"),
            "{}",
            w.notice()
        );
    }

    /// Running out of walk having found NOTHING is nothing found: a clean worktree
    /// whose only novelty is a big gitignored build tree got an uncommitted row, and a
    /// notice, while `git status` said clean.
    #[test]
    fn a_new_directory_of_only_ignored_files_is_nothing() {
        use crate::test_repo::{commit_file, temp_repo, write_file};
        let (_d, repo) = temp_repo();
        commit_file(&repo, ".gitignore", "*.class\n", "base");
        for i in 0..=MAX_UNTRACKED_WALK {
            write_file(&repo, &format!("out/production/C{i}.class"), "");
        }
        let (diff, withheld) = worktree_diff_reporting(&repo, base_settings(), &[]).unwrap();
        assert_eq!(withheld, None);
        assert_eq!(diff.deltas().len(), 0);
        assert!(!worktree_has_changes(&repo, &[]));
    }

    /// `status.showUntrackedFiles = no` is a repository asking for none — a dotfiles
    /// repo over `$HOME` is the usual one — and it gets none, nor a row for them.
    #[test]
    fn a_repository_that_hides_untracked_files_lists_none() {
        use crate::test_repo::{commit_file, set_config, temp_repo, write_file};
        let (_d, repo) = temp_repo();
        commit_file(&repo, "a.txt", "1\n", "base");
        write_file(&repo, "new.txt", "n\n");
        write_file(&repo, "fresh/deep.txt", "d\n");
        set_config(&repo, "status.showUntrackedFiles", "no");
        let diff = worktree_git_diff(&repo, base_settings(), &[]).unwrap();
        assert_eq!(diff.deltas().len(), 0);
        assert!(!worktree_has_changes(&repo, &[]));
    }

    /// Only files and symlinks are untracked files: a socket in a new directory is
    /// nothing git lists, so it is no row either.
    #[test]
    fn a_socket_is_not_an_untracked_file() {
        use crate::test_repo::{commit_file, temp_repo};
        let (_d, repo) = temp_repo();
        commit_file(&repo, "a.txt", "1\n", "base");
        let run = repo.workdir().unwrap().join("run");
        std::fs::create_dir(&run).unwrap();
        let _sock = std::os::unix::net::UnixListener::bind(run.join("app.sock")).unwrap();
        assert!(!worktree_has_changes(&repo, &[]));
        let (diff, withheld) = worktree_diff_reporting(&repo, base_settings(), &[]).unwrap();
        assert_eq!((diff.deltas().len(), withheld), (0, None));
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

    #[test]
    fn size_labels_round_up() {
        assert_eq!(size_label(12), "12 B");
        assert_eq!(size_label(1025), "2 KB");
        assert_eq!(size_label(16 << 20), "16 MB");
        assert_eq!(size_label((16 << 20) + 1), "17 MB");
    }

    #[test]
    fn range_diff_shows_an_added_then_modified_file_once_with_final_content() {
        use crate::test_repo::{commit_file, temp_repo};
        let (_d, repo) = temp_repo();
        let base = commit_file(&repo, "keep.txt", "k\n", "base");
        commit_file(&repo, "new.txt", "one\n", "add");
        let head = commit_file(&repo, "new.txt", "one\ntwo\n", "extend");

        let data = get_range_diff(
            &repo,
            RangeEnds { base, head },
            base_settings(),
            &RowScope::new(DiffSource::Range(RangeEnds { base, head })),
            BuildEnv::NONE,
        );

        assert_eq!(data.files.len(), 1);
        assert_eq!(data.files[0].path, "new.txt");
        assert_eq!(data.files[0].status, git2::Delta::Added);
        assert_eq!((data.files[0].additions, data.files[0].deletions), (2, 0));
    }

    #[test]
    fn get_diff_data_dispatches_the_range_kind() {
        use crate::test_repo::{commit_file, temp_repo};
        let (_d, repo) = temp_repo();
        let base = commit_file(&repo, "f.txt", "a\n", "base");
        let head = commit_file(&repo, "f.txt", "a\nb\n", "more");

        let data = get_diff_data(
            &repo,
            &RowScope::new(DiffSource::Range(RangeEnds { base, head })),
            base_settings(),
            BuildEnv::NONE,
        );
        assert_eq!(data.files.len(), 1);
        assert_eq!(data.files[0].path, "f.txt");
    }

    /// A finished diff holds no spare row capacity. The rows grow by doubling, so a
    /// sequential build ended up to 2x its length: measured on a 76.5M-row commit,
    /// 134M slots (4.29GB) for 2.45GB of rows, which `heap_bytes` charged the cache for.
    #[test]
    fn a_finished_diff_holds_no_spare_row_capacity() {
        let (_dir, repo, oid) = synthetic_rewrite_repo(300);
        let data = get_diff_data(
            &repo,
            &RowScope::new(DiffSource::Commit(oid)),
            base_settings(),
            BuildEnv::NONE,
        );
        assert!(data.lines.len() > 600);
        assert_eq!(data.lines.row_capacity(), data.lines.len());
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

    #[test]
    fn commit_stats_counts_a_range() {
        use crate::test_repo::{commit_file, temp_repo};
        let (_d, repo) = temp_repo();
        let base = commit_file(&repo, "f.txt", "a\n", "base");
        commit_file(&repo, "f.txt", "a\nb\n", "second");
        let head = commit_file(&repo, "g.txt", "g\n", "third");

        let s = commit_stats(
            &repo,
            &RowScope::new(DiffSource::Range(RangeEnds { base, head })),
            base_settings(),
            StatsWant::FilesAndLines,
        )
        .unwrap();
        assert_eq!(s.files, 2);
        assert_eq!(s.lines, LineStats::Counted(2, 0));
    }

    #[test]
    fn commit_kind_classifies_the_range_sentinel() {
        assert_eq!(CommitKind::of(oid_range()), CommitKind::Range);
        assert!(CommitKind::of(oid_range()).is_virtual());
        assert!(!is_real_commit(oid_range()));
        // The three sentinels stay distinct.
        assert_ne!(oid_range(), oid_staged());
        assert_ne!(oid_range(), oid_uncommitted());
    }

    /// The range row is the one kind where the two questions diverge, and collapsing
    /// them back into one is the regression to catch. Virtual (its sentinel pins
    /// nothing, so every eviction path must still watch it) but NOT hashed after the
    /// fact (its endpoints pin it up front, so it can be looked up before it is built).
    #[test]
    fn virtual_ness_and_when_the_key_is_known_are_different_questions() {
        for kind in [CommitKind::Uncommitted, CommitKind::Staged] {
            assert!(kind.is_virtual());
            assert!(kind.content_hashed_after_diff());
        }
        assert!(CommitKind::Range.is_virtual());
        assert!(!CommitKind::Range.content_hashed_after_diff());

        assert!(!CommitKind::Real.is_virtual());
        assert!(!CommitKind::Real.content_hashed_after_diff());
    }

    /// both sides, an addition only the new side, a deletion only the old — and
    /// nothing structural claims either.
    #[test]
    fn patch_rows_carry_gits_line_numbers() {
        use crate::test_repo::{commit_file, temp_repo};
        let (_d, repo) = temp_repo();
        commit_file(&repo, "f.txt", "one\ntwo\nthree\n", "base");
        let oid = commit_file(&repo, "f.txt", "one\nTWO\nthree\n", "edit");
        let data = get_diff_data(
            &repo,
            &RowScope::new(DiffSource::Commit(oid)),
            base_settings(),
            BuildEnv::NONE,
        );

        // Context rows carry no marker prefix in gitkay (the origin char is
        // excluded from git2's context content), so " one" would find nothing.
        let row = |text: &str| -> LineRef<'_> {
            data.lines
                .iter()
                .find(|l| l.text == text)
                .unwrap_or_else(|| panic!("no {text:?} row in the patch"))
        };
        let n = std::num::NonZeroU32::new;

        assert_eq!(row("one").kind, LineKind::Context);
        assert_eq!((row("one").old_lineno, row("one").new_lineno), (n(1), n(1)));
        assert_eq!(row("-two").kind, LineKind::Del);
        assert_eq!(
            (row("-two").old_lineno, row("-two").new_lineno),
            (n(2), None)
        );
        assert_eq!(row("+TWO").kind, LineKind::Add);
        assert_eq!(
            (row("+TWO").old_lineno, row("+TWO").new_lineno),
            (None, n(2))
        );

        for l in data.lines.iter().filter(|l| !l.kind.is_code()) {
            assert_eq!(
                (l.old_lineno, l.new_lineno),
                (None, None),
                "structural row {:?} must claim no line number",
                l.text
            );
        }
    }

    /// git2 reports a line number on its EOF marker rows — `\ No newline at end
    /// of file` arrives as origin '<' carrying the number of the line it
    /// annotates — and `append_diff_body` folds those origins into
    /// `LineKind::Context`, so no kind-based filter could tell them apart.
    /// Recording numbers by ORIGIN is what keeps them out; without that filter
    /// this fails with the annotated line's number. The binary marker ('B') is
    /// the one that git2 already reports as `None`/`None`.
    #[test]
    fn eof_and_binary_marker_rows_carry_no_line_number() {
        use crate::test_repo::{commit_bytes, commit_file, temp_repo};
        let (_d, repo) = temp_repo();
        commit_file(&repo, "f.txt", "one\ntwo\n", "base");
        let oid = commit_file(&repo, "f.txt", "one\ntwo\nthree", "no trailing newline");
        let data = get_diff_data(
            &repo,
            &RowScope::new(DiffSource::Commit(oid)),
            base_settings(),
            BuildEnv::NONE,
        );
        let marker = data
            .lines
            .iter()
            .find(|l| l.text.contains("No newline at end of file"))
            .expect("the EOF marker row is in the patch");
        assert_eq!((marker.old_lineno, marker.new_lineno), (None, None));

        let (_d2, repo2) = temp_repo();
        commit_bytes(&repo2, "b.dat", &[0, 1, 2, 3], "base");
        let oid2 = commit_bytes(&repo2, "b.dat", &[0, 9, 9, 9], "edit");
        let data2 = get_diff_data(
            &repo2,
            &RowScope::new(DiffSource::Commit(oid2)),
            base_settings(),
            BuildEnv::NONE,
        );
        let bin = data2
            .lines
            .iter()
            .find(|l| l.text.starts_with("Binary files"))
            .expect("the binary marker row is in the patch");
        assert_eq!((bin.old_lineno, bin.new_lineno), (None, None));
    }

    /// A hand-built patch: three files' worth of shapes in one list, so the
    /// gutter's widths are asked of a whole diff rather than of one file.
    fn gutter_rows() -> DiffLines {
        let n = std::num::NonZeroU32::new;
        DiffLines::from(vec![
            DiffLine::new("commit abc", LineKind::Meta),
            DiffLine::new("", LineKind::Blank),
            DiffLine::new("diff --git a/f b/f", LineKind::FileMeta),
            DiffLine::new("@@ -8,3 +8,3 @@", LineKind::Hunk),
            DiffLine::with_linenos("ctx", LineKind::Context, n(9), n(9)),
            DiffLine::with_linenos("-old", LineKind::Del, n(10), None),
            DiffLine::with_linenos("+new", LineKind::Add, None, n(100)),
            // git's EOF marker: Context, but carrying neither number.
            DiffLine::new("\\ No newline at end of file", LineKind::Context),
        ])
    }

    /// One width per SIDE per diff, taken from the widest number anywhere in it —
    /// not per file and not per row, or the column steps in and out as the pane
    /// scrolls past a file with more digits than the one above it.
    #[test]
    fn the_line_number_gutter_is_measured_over_the_whole_diff() {
        let g = LineNoGutter::measure(&gutter_rows());
        // Two digits on the old side (10), three on the new (100), each plus the
        // space that separates it from what follows.
        assert_eq!(g.chars(), 3 + 4);

        let mut out = String::new();
        g.write(gutter_rows().line(4), &mut out);
        assert_eq!(out, " 9   9 ", "a context row states both sides");
    }

    /// A permutation moves rows without changing any number, so the widths taken
    /// from the gathered rows' retaken summary equal the source's.
    #[test]
    fn the_gutter_of_a_gathered_permutation_equals_its_source() {
        let rows = gutter_rows();
        let n = rows.len();
        let moved = rows.gather(&[n / 2..n, 0..n / 2]);
        assert_eq!(moved.len(), n);
        assert_eq!(LineNoGutter::measure(&moved), LineNoGutter::measure(&rows));
    }

    /// Each side is skipped whole when no row carries it — a commit that only adds
    /// files has no pre-image number anywhere, and a zero-width column would still
    /// leave its separating space behind.
    #[test]
    fn a_side_no_row_carries_gets_no_column_at_all() {
        let n = std::num::NonZeroU32::new;
        let rows = DiffLines::from(vec![
            DiffLine::with_linenos("+one", LineKind::Add, None, n(1)),
            DiffLine::with_linenos("+two", LineKind::Add, None, n(2)),
        ]);
        let g = LineNoGutter::measure(&rows);
        assert_eq!(g.chars(), 2);
        let mut out = String::new();
        g.write(rows.line(0), &mut out);
        assert_eq!(out, "1 ");

        // An empty diff has no gutter at all, which is also what the feature being
        // switched off renders as — the default value, asserted here so the render
        // needs no separate is-it-on branch.
        assert_eq!(
            LineNoGutter::measure(&DiffLines::default()),
            LineNoGutter::default()
        );
        assert_eq!(LineNoGutter::default().chars(), 0);
    }

    /// `chars` is what the pane reserves and `write` is what fills it. If the two
    /// drift the numbers stop lining up with each other, so every row of the patch
    /// gets exactly the promised width — the rows with no number to show (a hunk
    /// header, a file header, git's EOF marker) included, since those are what a
    /// blanked column is for. The rows ABOVE the first file get none, which is why
    /// this asserts on `in_patch` rather than on every row.
    #[test]
    fn every_patch_row_writes_exactly_the_width_the_gutter_promises() {
        let rows = gutter_rows();
        let g = LineNoGutter::measure(&rows);
        for l in &rows {
            let mut out = String::new();
            g.write(l, &mut out);
            let want = if l.kind.in_patch() { g.chars() } else { 0 };
            assert_eq!(
                out.chars().count(),
                want,
                "wrong gutter width for {:?} row {:?}",
                l.kind,
                l.text
            );
        }
    }

    /// The progress sink is only useful if the build actually writes to it, and a
    /// dropped `BuildEnv` somewhere in the pipeline would leave it silently at its
    /// defaults — a placeholder frozen on "comparing trees" for the whole wait, which
    /// is exactly the impression it exists to remove.
    ///
    /// Asserts what a finished build must have reported: the last phase, a total that
    /// is the diff's own file count, and a `files_done` that reached it here (every
    /// fixture file has a patch body — a delta that prints none reports none, which is
    /// why the general contract is `<=`).
    #[test]
    fn a_build_reports_its_progress_as_it_goes() {
        use crate::test_repo::{commit_file, commit_index, stage, temp_repo, write_file};
        let (_d, repo) = temp_repo();
        commit_file(&repo, "a.rs", "one\n", "add a");
        commit_file(&repo, "b.rs", "one\n", "add b");
        write_file(&repo, "a.rs", "two\n");
        write_file(&repo, "b.rs", "two\n");
        stage(&repo, "a.rs");
        stage(&repo, "b.rs");
        let oid = {
            let mut index = repo.index().unwrap();
            commit_index(&repo, &mut index, "touch both")
        };
        let scope = RowScope::new(DiffSource::Commit(oid));

        let progress = DiffProgress::default();
        assert_eq!(
            progress.report(),
            DiffProgressReport::default(),
            "control: nothing is claimed before a build runs"
        );

        let data = get_diff_data(
            &repo,
            &scope,
            DiffSettings {
                show_stats: true,
                ..base_settings()
            },
            BuildEnv::tracked(None, &progress),
        );

        let report = progress.report();
        assert_eq!(report.phase, DiffPhase::Patching, "{report:?}");
        assert_eq!(report.files_total, data.files.len(), "{report:?}");
        assert_eq!(report.files_done, data.files.len(), "{report:?}");
        assert!(
            data.files.iter().any(|f| f.path == report.file),
            "the reported file is one of the diff's own: {report:?}"
        );
    }

    /// The column and the file-list sidebar must never show different numbers for the
    /// same commit. They can't, by construction — `commit_stats` runs the same builders,
    /// options and rename post-pass `get_diff_data` does — and this is what pins that.
    /// Measured during design: a binary change and a mode-only change each count as one
    /// changed file with zero lines on BOTH sides, which is the case most likely to drift.
    ///
    /// Load-bearing beyond documentation: `stats_from_data` reads the column straight off
    /// a built diff so the expensive work is done once instead of twice, and this
    /// equality is the entire licence for that.
    #[test]
    fn commit_stats_agrees_with_the_panes_own_per_file_counts() {
        let (_d, repo, oid) = everything_repo();
        for (detect_renames, hide_deleted) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            let s = DiffSettings {
                hide_deleted,
                ..stats_settings(detect_renames)
            };
            let got = commit_stats(
                &repo,
                &RowScope::new(DiffSource::Commit(oid)),
                s,
                StatsWant::FilesAndLines,
            )
            .unwrap();

            let data = get_diff_data(
                &repo,
                &RowScope::new(DiffSource::Commit(oid)),
                s,
                BuildEnv::NONE,
            );
            // Through the production function, not a copy of it: `cache_diff` derives
            // the column from a built diff by calling exactly this, so a divergence
            // here is a divergence the user would see.
            assert_eq!(
                got,
                stats_from_data(&data),
                "detect_renames = {detect_renames} hide_deleted = {hide_deleted}"
            );
        }
    }

    fn entry<'a>(d: &'a DiffData, path: &str) -> &'a FileEntry {
        d.files.iter().find(|f| f.path == path).expect(path)
    }

    /// What both patch passes owe `everything_repo`'s `gone.txt` (rename detection on,
    /// so `old.txt` is a rename and stays): listed, same counts, no row, and every other
    /// file's body untouched.
    fn assert_hides_only_gone(shown: &DiffData, hidden: &DiffData) {
        let (was, now) = (entry(shown, "gone.txt"), entry(hidden, "gone.txt"));
        assert!(was.diff_line_idx.is_some(), "control: shown, it has a body");
        assert_eq!(now.diff_line_idx, None, "hidden: no body");
        assert_eq!(
            (now.additions, now.deletions),
            (was.additions, was.deletions)
        );
        assert_eq!(now.deletions, 1, "its one line is still counted");
        assert!(
            !texts(hidden)
                .iter()
                .any(|l| l.contains("gone.txt") || l.ends_with("delete me")),
            "no row of the hidden file survives"
        );
        assert_eq!(hidden.files.len(), shown.files.len());
        for f in hidden.files.iter().filter(|f| f.path != "gone.txt") {
            assert_eq!(
                f.diff_line_idx.is_some(),
                entry(shown, &f.path).diff_line_idx.is_some(),
                "{} changed body state",
                f.path
            );
        }
    }

    /// Both passes, because the split one keeps its counts in a worker's entry and the
    /// merge used to copy them only for a delta that wrote rows — a hidden deletion's
    /// would have come back zero on any commit large enough to split.
    #[test]
    fn both_patch_passes_hide_a_deletion_alike() {
        let (_d, repo, oid) = everything_repo();
        let scope = RowScope::new(DiffSource::Commit(oid));
        let on = DiffSettings {
            detect_renames: true,
            hide_deleted: true,
            ..base_settings()
        };
        let off = DiffSettings {
            hide_deleted: false,
            ..on
        };
        // A progress sink, because only a build somebody is waiting on splits.
        let progress = DiffProgress::default();
        for workers in [0, 2] {
            let build = |s| {
                with_parallel_patch_pass(workers, || {
                    get_diff_data(&repo, &scope, s, BuildEnv::tracked(None, &progress))
                })
            };
            assert_hides_only_gone(&build(off), &build(on));
        }
    }

    /// libgit2 splits a typechange into a delete and an add on ONE path (gitkay never
    /// sets `include_typechange`). Its delete half is not a deleted file, and hiding it
    /// would make a file→symlink change read as a new file.
    #[test]
    fn a_typechange_is_not_a_deletion_to_hide() {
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
        let s = DiffSettings {
            hide_deleted: true,
            ..base_settings()
        };
        let data = get_diff_data(
            &repo,
            &RowScope::new(DiffSource::Commit(oid)),
            s,
            BuildEnv::NONE,
        );
        let statuses: Vec<git2::Delta> = data.files.iter().map(|f| f.status).collect();
        assert!(
            statuses.len() == 2
                && statuses.contains(&git2::Delta::Deleted)
                && statuses.contains(&git2::Delta::Added),
            "control: libgit2 split the typechange"
        );
        assert!(
            data.files.iter().all(|f| f.diff_line_idx.is_some()),
            "both halves keep their bodies"
        );
    }

    /// The fast path must change only the WORK, never the answer: the delta
    /// count and libgit2's `files_changed` are the same number, which is what
    /// makes `FilesOnly` equivalent rather than merely close.
    #[test]
    fn files_only_matches_the_full_file_count_and_omits_lines() {
        let (_d, repo, oid) = everything_repo();
        for detect_renames in [false, true] {
            let s = stats_settings(detect_renames);
            let full = commit_stats(
                &repo,
                &RowScope::new(DiffSource::Commit(oid)),
                s,
                StatsWant::FilesAndLines,
            )
            .unwrap();
            let fast = commit_stats(
                &repo,
                &RowScope::new(DiffSource::Commit(oid)),
                s,
                StatsWant::FilesOnly,
            )
            .unwrap();
            assert_eq!(fast.files, full.files, "detect_renames = {detect_renames}");
            assert_eq!(
                fast.lines,
                LineStats::NotAsked,
                "FilesOnly must not report line counts"
            );
        }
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

    /// Rename detection collapses the add+delete pair into ONE changed file —
    /// the pane does this too, so the column must agree.
    #[test]
    fn commit_stats_counts_a_rename_as_one_file_when_detection_is_on() {
        let (_d, repo, oid) = everything_repo();
        let off = commit_stats(
            &repo,
            &RowScope::new(DiffSource::Commit(oid)),
            stats_settings(false),
            StatsWant::FilesAndLines,
        )
        .unwrap();
        let on = commit_stats(
            &repo,
            &RowScope::new(DiffSource::Commit(oid)),
            stats_settings(true),
            StatsWant::FilesAndLines,
        )
        .unwrap();
        assert_eq!(
            off.files,
            on.files + 1,
            "detection removes exactly one entry"
        );
    }

    /// A root commit has no parent: `commit_parent_diff` diffs against the empty
    /// tree, so everything it contains counts as added.
    #[test]
    fn commit_stats_counts_a_root_commit_as_all_added() {
        use crate::test_repo::{commit_file, temp_repo};
        let (_d, repo) = temp_repo();
        let root = commit_file(&repo, "f.txt", "one\ntwo\n", "root");
        let got = commit_stats(
            &repo,
            &RowScope::new(DiffSource::Commit(root)),
            stats_settings(true),
            StatsWant::FilesAndLines,
        )
        .unwrap();
        assert_eq!(
            got,
            CommitStats {
                files: 1,
                lines: LineStats::Counted(2, 0)
            }
        );
    }

    /// The virtual rows are diffs like any other, and must route to the same
    /// builders `get_diff_data` uses for them. The staged and uncommitted edits
    /// are sized DIFFERENTLY on purpose: HEAD-vs-index (staged) adds two lines,
    /// index-vs-workdir (uncommitted) adds a further one, so the two asserted
    /// results are numerically distinct — swapping the `Staged`/`Uncommitted`
    /// match arms in `commit_stats` would make one of the two assertions below
    /// fail instead of silently agreeing.
    #[test]
    fn commit_stats_covers_the_virtual_rows() {
        use crate::test_repo::{commit_file, stage, temp_repo, write_file};
        let (_d, repo) = temp_repo();
        commit_file(&repo, "f.txt", "one\n", "base");
        // Staged: two added lines on top of HEAD.
        write_file(&repo, "f.txt", "one\ntwo\nthree\n");
        stage(&repo, "f.txt");
        // Uncommitted: one more line on top of the index.
        write_file(&repo, "f.txt", "one\ntwo\nthree\nfour\n");

        let s = stats_settings(true);
        let staged_full = commit_stats(
            &repo,
            &RowScope::new(DiffSource::Staged),
            s,
            StatsWant::FilesAndLines,
        )
        .unwrap();
        assert_eq!(
            staged_full,
            CommitStats {
                files: 1,
                lines: LineStats::Counted(2, 0)
            }
        );
        let uncommitted_full = commit_stats(
            &repo,
            &RowScope::new(DiffSource::Uncommitted),
            s,
            StatsWant::FilesAndLines,
        )
        .unwrap();
        assert_eq!(
            uncommitted_full,
            CommitStats {
                files: 1,
                lines: LineStats::Counted(1, 0)
            }
        );

        // FilesOnly must agree with the full path's file count and omit lines,
        // for both virtual rows.
        let staged_fast = commit_stats(
            &repo,
            &RowScope::new(DiffSource::Staged),
            s,
            StatsWant::FilesOnly,
        )
        .unwrap();
        assert_eq!(staged_fast.files, staged_full.files);
        assert_eq!(staged_fast.lines, LineStats::NotAsked);
        let uncommitted_fast = commit_stats(
            &repo,
            &RowScope::new(DiffSource::Uncommitted),
            s,
            StatsWant::FilesOnly,
        )
        .unwrap();
        assert_eq!(uncommitted_fast.files, uncommitted_full.files);
        assert_eq!(uncommitted_fast.lines, LineStats::NotAsked);
    }

    #[test]
    fn file_ranges_and_index_lookup() {
        // File "a" at line 2, a no-patch file (None, skipped), file "b" at 5.
        let files = vec![fe("a", Some(2)), fe("bin", None), fe("b", Some(5))];

        // Ranges: ordered by start, no-patch skipped, end = next start / total.
        assert_eq!(file_line_ranges(&files, 9), vec![(0, 2, 5), (2, 5, 9)]);

        // Line → containing file, via the per-diff search structure (header
        // region maps to 0).
        let starts = file_line_starts(&files);
        assert_eq!(file_index_at_line(&starts, 0), 0); // header, before any file
        assert_eq!(file_index_at_line(&starts, 2), 0); // inclusive left edge of "a"
        assert_eq!(file_index_at_line(&starts, 3), 0); // inside "a"
        assert_eq!(file_index_at_line(&starts, 5), 2); // first line of "b"
        assert_eq!(file_index_at_line(&starts, 8), 2); // inside "b"
        assert_eq!(file_index_at_line(&starts, 999), 2); // past the last file → last file

        // The _opt variant distinguishes the header region (no current file) from 0.
        assert_eq!(file_index_at_line_opt(&starts, 0), None); // header → no file
        assert_eq!(file_index_at_line_opt(&starts, 3), Some(0)); // inside "a"
        assert_eq!(file_index_at_line_opt(&starts, 8), Some(2)); // inside "b"

        // Out-of-order entries (with a bodyless file interleaved): the lookup
        // follows line order, not entry order.
        let ooo = file_line_starts(&[fe("x", Some(5)), fe("y", None), fe("z", Some(2))]);
        assert_eq!(file_index_at_line_opt(&ooo, 3), Some(2)); // inside "z"
        assert_eq!(file_index_at_line_opt(&ooo, 6), Some(0)); // inside "x"
    }

    #[test]
    fn next_file_line_steps_between_files() {
        // File starts at lines 2 and 5 (a no-patch file in between is skipped).
        let starts = file_line_starts(&[fe("x", Some(2)), fe("x", None), fe("x", Some(5))]);
        let down = |top| next_file_line(&starts, top, true);
        let up = |top| next_file_line(&starts, top, false);

        // Down → the next file start strictly below `top`.
        assert_eq!(down(0), Some(2)); // header → first file
        assert_eq!(down(2), Some(5)); // at A's top → B
        assert_eq!(down(3), Some(5)); // inside A → B
        assert_eq!(down(5), None); // at/inside the last file → nothing below
        assert_eq!(down(7), None);

        // Up → the nearest file start strictly above `top`.
        assert_eq!(up(0), None); // header → nothing above
        assert_eq!(up(2), None); // at A's top → nothing above
        assert_eq!(up(3), Some(2)); // inside A → A's top
        assert_eq!(up(5), Some(2)); // at B's top → previous file A
        assert_eq!(up(7), Some(5)); // inside B → B's top
    }

    #[test]
    fn unsorted_files_and_clamping() {
        // Input out of order: ranges must still come out start-ordered.
        let files = vec![fe("x", Some(5)), fe("x", Some(2))];
        assert_eq!(file_line_ranges(&files, 9), vec![(1, 2, 5), (0, 5, 9)]);
        // total_lines below a start clamps both ends to total.
        assert_eq!(file_line_ranges(&files, 3), vec![(1, 2, 3), (0, 3, 3)]);
    }

    /// A built pane: `head` rows belonging to no file (a commit header / diffstat
    /// block), then one block per `(path, rows)` in delta order. Every row names its
    /// own file, so a block that moved is visible in the text.
    ///
    /// Returns what `order_files` takes — including the (blank) spans, since they are
    /// half of what a re-lay has to move.
    pub fn paned(head: usize, blocks: &[(&str, usize)]) -> Paned {
        let mut lines: Vec<DiffLine> = (0..head)
            .map(|i| DiffLine::new(format!("head{i}"), LineKind::Meta))
            .collect();
        let files: Vec<FileEntry> = blocks
            .iter()
            .map(|&(path, rows)| {
                let start = (rows > 0).then_some(lines.len());
                lines
                    .extend((0..rows).map(|i| DiffLine::new(format!("{path}#{i}"), LineKind::Add)));
                fe(path, start)
            })
            .collect();
        (
            RowSpans::blank(lines.len()),
            Arc::new(DiffLines::from(lines)),
            Arc::new(files),
        )
    }

    /// `paned`'s output: spans first so a caller destructuring it cannot silently swap
    /// the two `Arc`s.
    pub type Paned = (RowSpans, Arc<DiffLines>, Arc<Vec<FileEntry>>);

    fn rows(lines: &DiffLines) -> Vec<String> {
        lines.iter().map(|l| l.text.to_string()).collect()
    }

    /// Each entry as `path@start`, in entry order — `@-` for a file with no body.
    fn laid_out(files: &[FileEntry]) -> Vec<String> {
        files
            .iter()
            .map(|f| {
                let at = f
                    .diff_line_idx
                    .map_or_else(|| "-".to_string(), |s| s.to_string());
                format!("{}@{at}", f.path)
            })
            .collect()
    }

    /// The pane reads in the sidebar's order, which the grouped layout takes root
    /// files out of delta order to produce. Both the lines and the entries move, and
    /// the head region does not.
    #[test]
    fn order_files_relays_the_pane_and_its_entries_together() {
        let (mut spans, mut lines, mut files) =
            paned(2, &[("src/a.rs", 3), ("Cargo.toml", 2), ("src/b.rs", 1)]);
        // What `build_file_rows` lists for this diff: src/ first, root last.
        assert!(order_files(&mut lines, &mut spans, &mut files, &[0, 2, 1]));

        assert_eq!(
            rows(&lines),
            [
                "head0",
                "head1",
                "src/a.rs#0",
                "src/a.rs#1",
                "src/a.rs#2",
                "src/b.rs#0",
                "Cargo.toml#0",
                "Cargo.toml#1",
            ]
        );
        assert_eq!(
            laid_out(&files),
            ["src/a.rs@2", "src/b.rs@5", "Cargo.toml@6"]
        );
        // The claim `files`' order makes about where each patch is still holds — the
        // whole point of moving the entries with the lines.
        let starts = file_line_starts(&files);
        assert_eq!(file_index_at_line_opt(&starts, 5), Some(1)); // src/b.rs
        assert_eq!(file_index_at_line_opt(&starts, 7), Some(2)); // Cargo.toml
        assert_eq!(file_index_at_line_opt(&starts, 1), None); // head region
    }

    #[test]
    fn per_row_heap_bytes_tracks_chunks_and_owned_values() {
        let slot = std::mem::size_of::<Option<Vec<u8>>>();
        let mut p: PerRow<Vec<u8>> = PerRow::blank(super::PER_ROW_CHUNK * 3);
        let empty = p.heap_bytes();

        p.set(1, Vec::with_capacity(100));
        assert_eq!(
            p.heap_bytes() - empty,
            super::PER_ROW_CHUNK * slot + 100,
            "the first write allocates one chunk of slots and owns its value's capacity"
        );

        p.set(1, Vec::with_capacity(40));
        assert_eq!(
            p.heap_bytes() - empty,
            super::PER_ROW_CHUNK * slot + 40,
            "an overwrite replaces the old value's bytes rather than adding to them"
        );

        assert_eq!(p.take(1).map(|v| v.capacity()), Some(40));
        assert_eq!(
            p.heap_bytes() - empty,
            super::PER_ROW_CHUNK * slot,
            "a taken value's bytes leave with it; the chunk stays allocated"
        );

        p.set(super::PER_ROW_CHUNK * 2, Vec::with_capacity(8));
        let taken = p.take_all();
        assert_eq!(
            p.heap_bytes(),
            empty,
            "take_all leaves no chunk and no value behind"
        );
        assert_eq!(
            taken.heap_bytes() - empty,
            2 * super::PER_ROW_CHUNK * slot + 8,
            "every chunk and value goes with what take_all hands back"
        );
    }

    /// Plain integers own nothing on the heap; lets the chunk-arithmetic test store them.
    impl HeapSize for usize {
        fn heap_size(&self) -> usize {
            0
        }
    }

    /// The chunk arithmetic, at the boundaries it can be wrong at — which is the whole
    /// of what the chunked layout adds, since every read and write now goes through two
    /// indexes instead of one.
    #[test]
    fn per_row_addresses_every_row_across_its_chunk_boundaries() {
        let rows = PER_ROW_CHUNK * 2 + 5;
        let mut p: PerRow<usize> = PerRow::blank(rows);
        assert_eq!(p.rows(), rows);

        // Either side of both boundaries, and the last row there is room for.
        let probes = [
            0,
            PER_ROW_CHUNK - 1,
            PER_ROW_CHUNK,
            PER_ROW_CHUNK + 1,
            PER_ROW_CHUNK * 2,
            rows - 1,
        ];
        for row in probes {
            assert!(!p.is_set(row), "row {row} starts unset");
            p.set(row, row);
        }
        for row in probes {
            assert_eq!(p.get(row), Some(&row), "row {row} reads back");
        }
        // A neighbour inside a materialized chunk stays unset — a chunk allocated for
        // one row must not read as computed for the rest of it.
        assert!(!p.is_set(1));
        assert!(!p.is_set(PER_ROW_CHUNK + 2));

        // Past the end: dropped rather than panicking or growing (a highlight batch is
        // computed against a snapshot of the diff and can outlive it).
        p.set(rows, 999);
        p.set(usize::MAX, 999);
        assert!(!p.is_set(rows));
        assert_eq!(p.rows(), rows);

        // `take` removes what `set` wrote — the re-lay's half of the pair.
        assert_eq!(p.take(PER_ROW_CHUNK), Some(PER_ROW_CHUNK));
        assert!(!p.is_set(PER_ROW_CHUNK));

        // And `take_all` unsets everything while keeping the room, handing back what
        // was set.
        let taken = p.take_all();
        assert!(probes.iter().all(|&row| !p.is_set(row)));
        assert_eq!(p.rows(), rows);
        for row in probes.into_iter().filter(|&row| row != PER_ROW_CHUNK) {
            assert_eq!(taken.get(row), Some(&row), "row {row} handed back");
        }
    }

    /// A row's spans move with the row. This used to be structural — the spans were a
    /// field of the `DiffLine` — and the re-lay is where the split has to make good on
    /// it: leave them behind and the pane paints one file's colours onto another
    /// file's text, in a state no later pass corrects.
    #[test]
    fn order_files_moves_each_rows_spans_with_it() {
        let (mut spans, mut lines, mut files) =
            paned(1, &[("src/a.rs", 2), ("Cargo.toml", 1), ("src/b.rs", 1)]);
        // Every row is coloured with a span that names the row it was computed for.
        for i in 0..lines.len() {
            spans.set(i, vec![(egui::Color32::WHITE, i..i + 1)]);
        }
        let was_at: std::collections::HashMap<String, usize> = lines
            .iter()
            .enumerate()
            .map(|(i, l)| (l.text.to_string(), i))
            .collect();

        assert!(order_files(&mut lines, &mut spans, &mut files, &[0, 2, 1]));

        for (now, line) in lines.iter().enumerate() {
            let then = was_at[line.text];
            assert_eq!(
                spans.slice(now).first().map(|(_, r)| r.start),
                Some(then),
                "row {now} reads {:?} but carries row {then}'s spans",
                line.text
            );
        }
    }

    /// Idempotent, which is what lets every install call it: the order derived from
    /// an already-ordered diff is the identity, and that is refused before anything
    /// is touched.
    #[test]
    fn order_files_is_idempotent() {
        let (mut spans, mut lines, mut files) = paned(1, &[("src/a.rs", 2), ("Cargo.toml", 1)]);
        assert!(order_files(&mut lines, &mut spans, &mut files, &[1, 0]));
        let (once, entries) = (rows(&lines), laid_out(&files).len());

        // The same list re-derived over the permuted files is [0, 1].
        assert!(!order_files(&mut lines, &mut spans, &mut files, &[0, 1]));
        assert_eq!(rows(&lines), once);
        assert_eq!(laid_out(&files).len(), entries);
    }

    /// A file with no patch body (a whitespace-only change under `ignore_ws`, a
    /// mode-only entry) moves as an entry and takes no rows with it.
    #[test]
    fn order_files_moves_a_bodyless_entry_without_moving_rows() {
        let (mut spans, mut lines, mut files) =
            paned(0, &[("src/a.rs", 2), ("mode-only", 0), ("z.txt", 1)]);
        assert!(order_files(&mut lines, &mut spans, &mut files, &[2, 1, 0]));

        assert_eq!(rows(&lines), ["z.txt#0", "src/a.rs#0", "src/a.rs#1"]);
        assert_eq!(laid_out(&files), ["z.txt@0", "mode-only@-", "src/a.rs@1"]);
    }

    /// An order that is not a permutation would drop a file's entry while its rows
    /// stayed, so it is refused whole rather than half-applied.
    #[test]
    fn order_files_refuses_anything_that_is_not_a_permutation() {
        let (mut spans, mut lines, mut files) = paned(1, &[("a", 1), ("b", 1)]);
        let (before, entries) = (rows(&lines), laid_out(&files));

        for bad in [&[0][..], &[0, 1, 0][..], &[1, 1][..], &[0, 2][..]] {
            assert!(
                !order_files(&mut lines, &mut spans, &mut files, bad),
                "{bad:?}"
            );
            assert_eq!(rows(&lines), before, "{bad:?}");
            assert_eq!(laid_out(&files), entries, "{bad:?}");
        }
    }

    /// `order_files` permutes ROWS and leaves the text alone: the same arena, chunk for
    /// chunk. Rebuilding it in display order would copy every byte on the UI thread.
    #[test]
    fn order_files_moves_rows_and_never_the_text() {
        let (mut spans, mut lines, mut files) =
            paned(2, &[("src/a.rs", 3), ("Cargo.toml", 2), ("src/b.rs", 1)]);
        let arena = Arc::clone(lines.text_arena());
        let chunks = arena.chunk_ptrs();
        let mut before = rows(&lines);
        assert!(order_files(&mut lines, &mut spans, &mut files, &[0, 2, 1]));
        assert!(
            Arc::ptr_eq(lines.text_arena(), &arena),
            "the permuted rows share the arena"
        );
        assert_eq!(
            lines.text_arena().chunk_ptrs(),
            chunks,
            "and no chunk was rewritten"
        );
        let mut after = rows(&lines);
        before.sort();
        after.sort();
        assert_eq!(after, before, "the same texts, re-ordered");
    }

    /// The highlight worker holds a second `Arc<DiffLines>` across a layout-only reload.
    /// It keeps the rows it was handed (its results name rows by index), and both share
    /// one arena: the re-lay copied 20 B rows and no text (§4.5).
    #[test]
    fn a_held_copy_keeps_its_rows_while_order_files_relays_the_pane() {
        let (mut spans, mut lines, mut files) = paned(1, &[("src/a.rs", 2), ("Cargo.toml", 1)]);
        let worker = Arc::clone(&lines);
        let was = rows(&worker);
        assert!(order_files(&mut lines, &mut spans, &mut files, &[1, 0]));
        assert_eq!(rows(&worker), was, "the worker's view did not move");
        assert_ne!(rows(&lines), was, "control: the pane's did");
        assert!(Arc::ptr_eq(worker.text_arena(), lines.text_arena()));
    }

    #[test]
    fn hash_diff_content_tracks_text_changes() {
        let mk = |texts: &[&str]| {
            DiffData::new(
                texts
                    .iter()
                    .map(|t| DiffLine::new(*t, LineKind::Add))
                    .collect(),
                Vec::new(),
            )
        };
        let a = mk(&["fn main() {}", "let x = 1;"]);
        assert_eq!(
            hash_diff_content(&a),
            hash_diff_content(&mk(&["fn main() {}", "let x = 1;"]))
        );
        assert_ne!(
            hash_diff_content(&a),
            hash_diff_content(&mk(&["fn main() {}", "let x = 2;"]))
        );
        assert_ne!(
            hash_diff_content(&a),
            hash_diff_content(&mk(&["fn main() {}"]))
        ); // length differs
    }

    #[test]
    fn hash_diff_content_tracks_line_kind() {
        // Same text, different kind: body() strips the +/- marker per kind, so these
        // tokenize differently and must hash differently (else a cached virtual diff
        // would be highlighted from the wrong bodies).
        let one = |text: &str, kind| DiffData::new(vec![DiffLine::new(text, kind)], Vec::new());
        assert_ne!(
            hash_diff_content(&one("+foo", LineKind::Add)),
            hash_diff_content(&one("+foo", LineKind::Context)),
            "identical text but different kind ⇒ different fingerprint"
        );
    }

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

    #[test]
    fn parse_hunk_header_reads_both_ranges() {
        assert_eq!(
            parse_hunk_header("@@ -8,6 +12,9 @@ fn context()"),
            Some(HunkRange {
                old_start: 8,
                old_lines: 6,
                new_start: 12,
                new_lines: 9
            })
        );
    }

    #[test]
    fn parse_hunk_header_defaults_omitted_counts_to_one() {
        // git omits the count when it is 1: "@@ -1 +1 @@"
        assert_eq!(
            parse_hunk_header("@@ -1 +1 @@"),
            Some(HunkRange {
                old_start: 1,
                old_lines: 1,
                new_start: 1,
                new_lines: 1
            })
        );
        // A pure insertion has a zero-length old side, which IS spelled out.
        assert_eq!(
            parse_hunk_header("@@ -0,0 +1,3 @@"),
            Some(HunkRange {
                old_start: 0,
                old_lines: 0,
                new_start: 1,
                new_lines: 3
            })
        );
    }

    #[test]
    fn parse_hunk_header_rejects_non_headers() {
        assert_eq!(parse_hunk_header("+ not a header"), None);
        assert_eq!(parse_hunk_header("@@ garbage @@"), None);
        assert_eq!(parse_hunk_header(""), None);
    }

    #[test]
    fn hunk_at_line_finds_the_enclosing_hunk() {
        let lines = DiffLines::from(vec![
            DiffLine::new("commit abc", LineKind::Meta),
            DiffLine::new("diff --git a/f b/f", LineKind::FileMeta),
            DiffLine::new("--- a/f", LineKind::FileName),
            DiffLine::new("@@ -1,3 +1,3 @@", LineKind::Hunk),
            DiffLine::new(" ctx", LineKind::Context),
            DiffLine::new("+add", LineKind::Add),
            DiffLine::new("@@ -20,3 +20,4 @@", LineKind::Hunk),
            DiffLine::new("+second", LineKind::Add),
        ]);
        // A body row resolves to the hunk above it.
        assert_eq!(hunk_at_line(&lines, 5).unwrap().old_start, 1);
        assert_eq!(hunk_at_line(&lines, 7).unwrap().old_start, 20);
        // The hunk header row itself resolves to its own hunk.
        assert_eq!(hunk_at_line(&lines, 6).unwrap().old_start, 20);
    }

    #[test]
    fn hunk_at_line_stops_at_the_file_boundary() {
        let lines = DiffLines::from(vec![
            DiffLine::new("@@ -1,3 +1,3 @@", LineKind::Hunk),
            DiffLine::new(" ctx", LineKind::Context),
            DiffLine::new("diff --git a/g b/g", LineKind::FileMeta),
            DiffLine::new("--- a/g", LineKind::FileName),
            // Binary bodies print as Context ("Binary files ... differ") with no hunk.
            DiffLine::new("Binary files a/g and b/g differ", LineKind::Context),
        ]);
        // Must NOT walk back past the file header into the previous file's hunk.
        assert_eq!(hunk_at_line(&lines, 4), None);
        assert_eq!(hunk_at_line(&lines, 2), None);
        // Header rows above any file have no hunk either.
        assert_eq!(hunk_at_line(&DiffLines::default(), 0), None);
    }

    #[test]
    fn parse_hunk_header_is_multibyte_safe() {
        // The trailing context text is never sliced, but it is attacker-adjacent
        // input — pin that a multibyte tail cannot panic the parser.
        assert_eq!(
            parse_hunk_header("@@ -1,2 +1,2 @@ fn 日本語() {"),
            Some(HunkRange {
                old_start: 1,
                old_lines: 2,
                new_start: 1,
                new_lines: 2,
            })
        );
    }

    // ---- textconv -------------------------------------------------------
    //
    // Fixtures are a `.gitattributes` plus repo-local config plus a small shell
    // script, so the suite depends on `/bin/sh` and nothing else. **No test may
    // depend on the developer's own drivers** — `temp_repo` pins its config for
    // the same reason it pins `core.autocrlf`.

    /// A driver whose output depends on the file's SIZE, so two versions of a
    /// binary blob convert to two different texts without the shell ever having to
    /// read bytes it cannot handle. Modelled on the measured `bsdtar`/`od` shape:
    /// a constant first line naming the file, then content.
    pub const CONV: &str = "printf 'CONVERTED %s\\n' \"$(basename \"$1\")\"\n\
                        printf 'size %s\\n' \"$(wc -c < \"$1\" | tr -d ' ')\"\n";

    /// `base_settings` with textconv on — the flag the app reads; the tests below
    /// additionally hand `get_diff_data` a `Textconv`, which is what actually
    /// enables the conversion.
    pub fn conv_settings() -> DiffSettings {
        DiffSettings {
            textconv: true,
            ..base_settings()
        }
    }

    pub fn diff_of(
        repo: &Repository,
        oid: git2::Oid,
        s: DiffSettings,
        tc: Option<&Textconv>,
    ) -> DiffData {
        get_diff_data(
            repo,
            &RowScope::new(DiffSource::Commit(oid)),
            s,
            BuildEnv::of(tc),
        )
    }

    pub fn texts(data: &DiffData) -> Vec<String> {
        data.lines.iter().map(|l| l.text.to_string()).collect()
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

    /// The commit-list column takes a driven row's numbers off the BUILT diff
    /// (`stats_from_data`), which counts converted lines — so it cannot disagree
    /// with the sidebar beside it. `diff.stats()` counts the raw blobs and would;
    /// this pins that the two really differ, which is why the column may not come
    /// from it for a driven row.
    #[test]
    fn a_driven_rows_column_counts_are_the_converted_ones() {
        let (_t, repo, _) = driven_repo(CONV);
        let head = commit_two_zips(&repo);
        let scope = RowScope::new(DiffSource::Commit(head));
        let tc = Textconv::new();
        let data = get_diff_data(&repo, &scope, conv_settings(), BuildEnv::of(Some(&tc)));
        assert_eq!(
            stats_from_data(&data),
            CommitStats {
                files: 1,
                lines: LineStats::Counted(1, 1),
            }
        );
        // git's own diffstat for the same commit: `Bin 4 -> 8 bytes`, i.e. no lines.
        assert_eq!(
            commit_stats(&repo, &scope, conv_settings(), StatsWant::FilesAndLines).unwrap(),
            CommitStats {
                files: 1,
                lines: LineStats::Counted(0, 0),
            },
            "if these ever agree, this test is no longer testing anything"
        );
    }
}

#[cfg(test)]
mod parallel_patch_tests {
    use super::tests::{base_settings, everything_repo};
    use super::*;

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
            let progress = DiffProgress::default();
            let pass = super::tests::with_parallel_patch_pass(workers, || {
                append_diff_body(
                    &mut rows,
                    &mut files,
                    &repo,
                    &scope,
                    &diff,
                    s,
                    BuildEnv::tracked(None, &progress),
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
                        // A progress sink, because the pass only splits for a build
                        // someone is waiting on — so this is the real gate, minus the
                        // size clause.
                        let progress = DiffProgress::default();
                        let parallel = super::tests::with_parallel_patch_pass(4, || {
                            get_diff_data(repo, &scope, s, BuildEnv::tracked(None, &progress))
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
                        for (a, b) in sequential.files.iter().zip(parallel.files.iter()) {
                            assert_eq!(
                                (
                                    &a.path,
                                    &a.old_path,
                                    a.status,
                                    a.is_binary,
                                    a.additions,
                                    a.deletions,
                                    a.diff_line_idx
                                ),
                                (
                                    &b.path,
                                    &b.old_path,
                                    b.status,
                                    b.is_binary,
                                    b.additions,
                                    b.deletions,
                                    b.diff_line_idx
                                ),
                                "{what}: file {}",
                                a.path
                            );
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
            let data = super::tests::with_parallel_patch_pass(forced, || {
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
        let (_d, repo, oid) = super::tests::synthetic_rewrite_repo(lines);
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
            let data = super::tests::with_parallel_patch_pass(0, || {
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
                    super::tests::with_parallel_patch_pass(w, || {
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
                    super::tests::with_parallel_patch_pass(w, || {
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
