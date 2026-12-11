//! Persistent on-disk diff store. See
//! `docs/superpowers/specs/2026-08-01-persistent-diff-store-design.md`.

use std::io::Write;
use std::num::NonZeroU32;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use crate::diff::{
    ArenaLimits, ArenaWriter, CommitStats, DiffData, DiffLines, DiffSettings, DiffSource,
    FileEntry, LineKind, RowScope, stats_of_files,
};

/// File magic. Any change to the byte layout below bumps `VERSION`; a version
/// mismatch invalidates the whole store, which is correct and free — these are
/// cache entries, and rebuilding one is the behaviour we already have.
const MAGIC: &[u8; 8] = b"gitkayD\x00";
/// Bumped when the byte layout below changes. A mismatch invalidates the whole
/// store, which is correct and free — these are cache entries, and rebuilding
/// one is the behaviour we already have.
///
/// 2: `diff_line_idx` went from a tagged native-width run to a plain `u64` with
/// 0 as `None`, so the format no longer differs between a 32- and a 64-bit
/// build. 4: `FileEntry::is_converted` joined the file record — a textconv-driven
/// file's patch names coordinates in text that exists in no blob, and the write
/// layer refuses a hunk click on it, so an entry that lost the flag on the way to
/// disk would come back applicable-by-hunk and fail as `Stale`. 5: `DiffData::tabless`
/// joined the header beside `max_chars`, so a store hit does not pay the frame-loop tab
/// census the build path stopped paying. 6: `FileEntry::new_blob` joined the file
/// record — the displayed new side's blob id, which a hunk click on an untracked file
/// is checked against. 7: rows became fixed 13 B records — kind, `u32` length, the two
/// `u32` line numbers — and the text one block after them in row order, so decode
/// validates UTF-8 once over the block and reads no per-row length prefix. 8: the
/// `tabless` header byte went — every row now carries its own tab count, which decode
/// takes in its one pass over the text block, so there is no diff-wide census left for
/// an entry to remember. Note this guards the LAYOUT only — a change to what the diff
/// BUILDER emits is invisible here, which is why `StoreContext` mixes in the crate
/// version.
const VERSION: u16 = 8;

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    put_u64(out, b.len() as u64);
    out.extend_from_slice(b);
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    put_bytes(out, s.as_bytes());
}

fn put_opt_bytes(out: &mut Vec<u8>, b: Option<&[u8]>) {
    match b {
        None => out.push(0),
        Some(b) => {
            out.push(1);
            put_bytes(out, b);
        }
    }
}

fn put_opt_str(out: &mut Vec<u8>, s: Option<&str>) {
    put_opt_bytes(out, s.map(str::as_bytes));
}

/// A bounds-checked cursor. Every read is fallible, so a truncated or garbled
/// file yields `None` rather than a panic on the highlight path.
struct Reader<'a> {
    b: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    const fn new(b: &'a [u8]) -> Self {
        Self { b, pos: 0 }
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        let slice = self.b.get(self.pos..end)?;
        self.pos = end;
        Some(slice)
    }

    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }

    /// A length-prefixed run. The length is validated against what is actually
    /// left, so a corrupt prefix cannot make us allocate gigabytes.
    fn bytes(&mut self) -> Option<&'a [u8]> {
        let n = usize::try_from(self.u64()?).ok()?;
        self.take(n)
    }

    fn string(&mut self) -> Option<String> {
        String::from_utf8(self.bytes()?.to_vec()).ok()
    }

    /// The two `Option` levels mean different things and collapsing them would
    /// lose the distinction the whole reader is built on: the outer is "the read
    /// succeeded" (every method here is fallible), the inner is "the field was
    /// present". `None` and `Some(None)` are a corrupt file and an absent
    /// `old_path` respectively — the caller must not confuse them.
    #[allow(clippy::option_option)]
    fn opt_bytes(&mut self) -> Option<Option<Vec<u8>>> {
        match self.u8()? {
            0 => Some(None),
            1 => Some(Some(self.bytes()?.to_vec())),
            _ => None,
        }
    }

    #[allow(clippy::option_option)]
    fn opt_string(&mut self) -> Option<Option<String>> {
        match self.opt_bytes()? {
            None => Some(None),
            Some(b) => Some(Some(String::from_utf8(b).ok()?)),
        }
    }

    /// A count read from the file, bounded by what the remaining bytes could
    /// actually DESCRIBE — `remaining / min_elem`, not `remaining`.
    ///
    /// The distinction is the whole point. An element costs at least `min_elem`
    /// bytes on disk but far more in memory (~20 B per row plus its text, ~136 for a
    /// `FileEntry`), so capping a count of ELEMENTS by a count of BYTES bounds
    /// nothing useful: a 15MB entry — about what `Limits::max_entry_lines`
    /// permits (a speculative warm is now also capped by `Limits::max_entry_bytes`,
    /// so that is an upper bound) — with a corrupted 8-byte count still admitted 15M lines and
    /// reserved ~1GB, or aborted the process outright on allocation failure. On
    /// the highlight path, which this module's header promises never panics.
    fn count(&mut self, min_elem: usize) -> Option<usize> {
        let n = usize::try_from(self.u64()?).ok()?;
        (n <= (self.b.len() - self.pos) / min_elem).then_some(n)
    }
}

/// The smallest a line can encode to: its fixed record — kind tag, `u32` text length
/// and the two line numbers — with no text in the block. Only used to bound `count`'s reserve, so it must be
/// a floor the encoder can never go under, which
/// `the_minimum_element_sizes_match_the_encoder` measures against the real
/// encoder rather than restating by hand.
const LINE_MIN_BYTES: usize = 1 + 4 + 4 + 4;
/// The same for a file: two empty length-prefixed paths, the two optional-path
/// tags, the status tag, the binary and converted flags, the optional-blob tag, and
/// three `u64`s.
const FILE_MIN_BYTES: usize = 8 + 1 + 8 + 1 + 1 + 1 + 1 + 1 + 8 + 8 + 8;

/// Exhaustive both ways: a new `LineKind` variant fails to compile here rather
/// than silently decoding as something else.
const fn kind_tag(k: LineKind) -> u8 {
    match k {
        LineKind::Context => 0,
        LineKind::Add => 1,
        LineKind::Del => 2,
        LineKind::Hunk => 3,
        LineKind::Meta => 4,
        LineKind::FileMeta => 5,
        LineKind::FileName => 6,
        LineKind::Stat => 7,
        LineKind::Blank => 8,
    }
}

const fn kind_from_tag(t: u8) -> Option<LineKind> {
    match t {
        0 => Some(LineKind::Context),
        1 => Some(LineKind::Add),
        2 => Some(LineKind::Del),
        3 => Some(LineKind::Hunk),
        4 => Some(LineKind::Meta),
        5 => Some(LineKind::FileMeta),
        6 => Some(LineKind::FileName),
        7 => Some(LineKind::Stat),
        8 => Some(LineKind::Blank),
        _ => None,
    }
}

/// `git2::Delta` is foreign, so its mapping is written out rather than derived.
/// `_` is deliberately absent from the encode side: git2 marks the enum
/// `#[non_exhaustive]`-in-spirit, and a variant appearing in a future release
/// should be a compile error here, not a silently wrong tag on disk.
const fn delta_tag(d: git2::Delta) -> u8 {
    match d {
        git2::Delta::Unmodified => 0,
        git2::Delta::Added => 1,
        git2::Delta::Deleted => 2,
        git2::Delta::Modified => 3,
        git2::Delta::Renamed => 4,
        git2::Delta::Copied => 5,
        git2::Delta::Ignored => 6,
        git2::Delta::Untracked => 7,
        git2::Delta::Typechange => 8,
        git2::Delta::Unreadable => 9,
        git2::Delta::Conflicted => 10,
    }
}

const fn delta_from_tag(t: u8) -> Option<git2::Delta> {
    match t {
        0 => Some(git2::Delta::Unmodified),
        1 => Some(git2::Delta::Added),
        2 => Some(git2::Delta::Deleted),
        3 => Some(git2::Delta::Modified),
        4 => Some(git2::Delta::Renamed),
        5 => Some(git2::Delta::Copied),
        6 => Some(git2::Delta::Ignored),
        7 => Some(git2::Delta::Untracked),
        8 => Some(git2::Delta::Typechange),
        9 => Some(git2::Delta::Unreadable),
        10 => Some(git2::Delta::Conflicted),
        _ => None,
    }
}

/// Serialise a diff's STRUCTURE. What the display derives per row — `RowSpans`, and
/// the emphasis the UI keeps of its own — is deliberately absent: spans are
/// theme-dependent and recolouring is cheap next to the build this exists to avoid, and
/// emphasis is computed lazily per viewport anyway. That boundary is now the type's as
/// well as the encoder's: neither value is part of a `DiffLine`.
fn encode(data: &DiffData) -> Vec<u8> {
    // Started at the floor the caller has already computed, rather than doubling up to
    // it from nothing: the floor is exact for the fixed fields, so this is the last
    // reallocation the text can force rather than the twenty a large diff pays.
    let mut out = Vec::with_capacity(
        usize::try_from(min_encoded_bytes(data.lines.len(), data.files.len())).unwrap_or(0),
    );
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&VERSION.to_le_bytes());
    put_u64(&mut out, data.max_chars as u64);

    // **The file table comes before the rows, and that ordering is what `load_stats`
    // is.** The commit-list column wants three integers this table already holds; with
    // the rows in front of it, reaching them meant walking every one — which for a
    // full `decode` means copying every line into the arena, 400k rows on a 400k-line
    // entry, to answer a question worth 24 bytes. Nothing else cares which comes first.
    put_u64(&mut out, data.files.len() as u64);
    for f in data.files.iter() {
        put_str(&mut out, &f.path);
        put_opt_str(&mut out, f.old_path.as_deref());
        put_bytes(&mut out, &f.path_bytes);
        put_opt_bytes(&mut out, f.old_path_bytes.as_deref());
        out.push(delta_tag(f.status));
        out.push(u8::from(f.is_binary));
        out.push(u8::from(f.is_converted));
        put_opt_bytes(&mut out, f.new_blob.as_ref().map(git2::Oid::as_bytes));
        put_u64(&mut out, f.additions as u64);
        put_u64(&mut out, f.deletions as u64);
        // `usize + 1`, so 0 is `None` — the same sentinel trick the line numbers
        // use, and eight fixed bytes instead of a tag plus a native-width run.
        // Native width would make the format differ between a 32- and a 64-bit
        // build under one `VERSION`: a store on a shared home read by the other
        // decodes as corrupt, so `load` deletes every entry and each launch
        // silently rebuilds and rewrites the lot.
        put_u64(&mut out, f.diff_line_idx.map_or(0, |i| i as u64 + 1));
    }

    // Rows in ROW order, not arena order: `order_files` permutes rows over an
    // unpermuted arena, and decode recovers each row's offset as the running sum of the
    // lengths before it.
    put_u64(&mut out, data.lines.len() as u64);
    // `text_len` is patched in once the records have summed it: a summing pass of its
    // own over every row cost ~6 ms of ~53 on `bench_store_codec`'s 1.6M rows.
    let text_len_at = out.len();
    put_u64(&mut out, 0);
    let mut text_len = 0u64;
    for l in data.lines.iter() {
        text_len += l.text.len() as u64;
        out.push(kind_tag(l.kind));
        put_u32(&mut out, l.text.len() as u32); // ≤ u32::MAX: the arena cuts longer rows
        // 0 stands for `None`: git's line numbers are 1-based, which is why the
        // field is a `NonZeroU32` in the first place.
        put_u32(&mut out, l.old_lineno.map_or(0, NonZeroU32::get));
        put_u32(&mut out, l.new_lineno.map_or(0, NonZeroU32::get));
    }
    out[text_len_at..text_len_at + 8].copy_from_slice(&text_len.to_le_bytes());
    for l in data.lines.iter() {
        out.extend_from_slice(l.text.as_bytes());
    }
    out
}

/// How a decoded diff's text is cut into chunks — and so, through its `chunk_cap`, the
/// largest text block `decode` accepts. One value for both, so the bound and the
/// writer it protects cannot drift apart.
const LIMITS: ArenaLimits = ArenaLimits::DEFAULT;

/// `None` for anything that is not a valid current-version entry. The caller
/// deletes the file and treats it as a miss — the fallback is "build it", which
/// always works.
///
/// The entry is untrusted input: `load` reads any file in the store directory, and
/// `MAX_ENTRY_BYTES` is enforced only on save.
fn decode(bytes: &[u8]) -> Option<DiffData> {
    decode_with(bytes, LIMITS.chunk_cap)
}

/// `decode` with the text-block bound stated. The app always passes one chunk's worth
/// (`decode`); `bench_store_codec` passes more, so its 900,000-line baseline — whose
/// block is past one chunk — still decodes. A block over one chunk is correct, only
/// not what `save` writes: the writer seals the first chunk full and copies the rest
/// into a second one.
fn decode_with(bytes: &[u8], block_cap: usize) -> Option<DiffData> {
    let mut r = Reader::new(bytes);
    let (max_chars, files) = decode_head(&mut r)?;

    let n_rows = r.count(LINE_MIN_BYTES)?;
    // A file's patch starts at a row this entry holds: the pane indexes rows by it.
    if files
        .iter()
        .any(|f| f.diff_line_idx.is_some_and(|i| i >= n_rows))
    {
        return None;
    }
    let text_len = usize::try_from(r.u64()?).ok()?;
    // Bound the claim before anything is sized by it.
    if text_len > block_cap || text_len > u32::MAX as usize {
        return None;
    }
    let (table, _) = r
        .take(n_rows.checked_mul(LINE_MIN_BYTES)?)?
        .as_chunks::<LINE_MIN_BYTES>();
    // One UTF-8 pass over the whole block, borrowed out of the entry.
    let text = std::str::from_utf8(r.take(text_len)?).ok()?;
    // Trailing bytes mean the file is not what this version writes.
    if r.pos != bytes.len() {
        return None;
    }

    let row = |&[k, l0, l1, l2, l3, o0, o1, o2, o3, n0, n1, n2, n3]: &[u8; LINE_MIN_BYTES]| {
        Some((
            kind_from_tag(k)?,
            u32::from_le_bytes([l0, l1, l2, l3]) as usize,
            NonZeroU32::new(u32::from_le_bytes([o0, o1, o2, o3])),
            NonZeroU32::new(u32::from_le_bytes([n0, n1, n2, n3])),
        ))
    };
    // The lengths must account for the block exactly.
    let mut sum = 0usize;
    for rec in table {
        sum = sum.checked_add(row(rec)?.1)?;
    }
    if sum != text_len {
        return None;
    }

    // Straight into the arena, not through `DiffRows`: the entry carries `max_chars`
    // already, so nothing is re-measured. `str::get` refuses a split inside a code point
    // — the block being valid UTF-8 does not make the row SPLITS boundaries, and a bad
    // one would panic later in `text(i)`, on the frame loop. The same goes for an
    // Add/Del row with no one-byte marker to strip: `LineRef::body` slices `[1..]`.
    //
    // Each row's TAB count is its share of ONE pass over the block (`push_counted`):
    // the rows tile the block in order, so the tabs before a row's end that earlier rows
    // did not take are this row's.
    let mut w = ArenaWriter::with_capacity(LIMITS, n_rows, text_len);
    let mut tabs = memchr::memchr_iter(b'\t', text.as_bytes()).peekable();
    let mut off = 0;
    for rec in table {
        let (kind, len, old_lineno, new_lineno) = row(rec)?;
        let end = off + len;
        let t = text.get(off..end)?;
        if matches!(kind, LineKind::Add | LineKind::Del) && !t.is_char_boundary(1) {
            return None;
        }
        let mut n = 0u8;
        while tabs.next_if(|&at| at < end).is_some() {
            n = n.saturating_add(1);
        }
        w.push_counted(kind, old_lineno, new_lineno, t, n);
        off = end;
    }
    let (rows, arena) = w.finish().ok()?;
    Some(DiffData::with_max_chars(
        DiffLines::from_arena(rows, arena),
        files,
        max_chars,
    ))
}

/// The header and the file table — everything an entry holds except its rows.
///
/// Split out for `decode_stats`, and shared with `decode` rather than written twice:
/// the two must agree on the layout byte for byte, and the one that reads less is the
/// one that would silently drift.
fn decode_head(r: &mut Reader) -> Option<(usize, Vec<FileEntry>)> {
    if r.take(MAGIC.len())? != MAGIC {
        return None;
    }
    if u16::from_le_bytes(r.take(2)?.try_into().ok()?) != VERSION {
        return None;
    }
    let max_chars = usize::try_from(r.u64()?).ok()?;

    let n_files = r.count(FILE_MIN_BYTES)?;
    let mut files = Vec::with_capacity(n_files);
    for _ in 0..n_files {
        let path = r.string()?;
        let old_path = r.opt_string()?;
        let path_bytes = r.bytes()?.to_vec();
        let old_path_bytes = r.opt_bytes()?;
        let status = delta_from_tag(r.u8()?)?;
        let is_binary = r.u8()? != 0;
        let is_converted = r.u8()? != 0;
        let new_blob = match r.opt_bytes()? {
            None => None,
            Some(b) => Some(git2::Oid::from_bytes(&b).ok()?),
        };
        let additions = usize::try_from(r.u64()?).ok()?;
        let deletions = usize::try_from(r.u64()?).ok()?;
        let diff_line_idx = match r.u64()? {
            0 => None,
            n => Some(usize::try_from(n - 1).ok()?),
        };
        files.push(FileEntry {
            path,
            old_path,
            path_bytes,
            old_path_bytes,
            status,
            is_binary,
            is_converted,
            new_blob,
            additions,
            deletions,
            diff_line_idx,
        });
    }

    Some((max_chars, files))
}

/// The commit-list column's three numbers, without decoding a single row.
///
/// A stats job wants `files.len()` and two sums, and getting them through `decode` cost
/// the whole entry: every line copied into an arena and dropped — 400k rows on a
/// 400k-line diff to produce three integers. This reads the header and
/// the file table and stops, which is why the file table is written first.
///
/// It cannot disagree with the full path: `stats_of_files` is the same function
/// `stats_from_data` runs, over the same table.
fn decode_stats(bytes: &[u8]) -> Option<CommitStats> {
    let mut r = Reader::new(bytes);
    let (_, files) = decode_head(&mut r)?;
    Some(stats_of_files(&files))
}

/// Everything about the repository that changes a diff without changing a commit.
///
/// A commit oid does NOT determine its diff, and the ways it does not have been
/// under-enumerated twice — each time after the previous list had been asserted
/// complete. libgit2 resolves `.gitattributes` from the WORKING TREE even for a
/// tree-to-tree diff, and `git_diff_find_similar` falls back to repo config for
/// every `DiffFindOptions` field `detect_similar` leaves unset (measured:
/// `diff.renameLimit=1` turned 4 changed files into 6). So this folds in the repo
/// path, the contents of the attribute sources, the diff-affecting config, and
/// the crate version — four inputs, because being wrong twice is the reason to
/// stop relying on the enumeration being right.
///
/// Resolved ONCE, when the store is opened: a key is then a hash of this plus the
/// build's own arguments, and no lookup re-reads any of it.
pub struct StoreContext([u8; 20]);

impl StoreContext {
    /// `None` when the repo cannot be fingerprinted, which DISABLES the store.
    ///
    /// Failing closed, deliberately. The obvious alternative — a zero context —
    /// is a single constant shared by every repository, so it would serve one
    /// repo's entries to another: the one outcome the key exists to prevent, and
    /// reached precisely when we know least about the repo.
    pub fn of(repo: &git2::Repository) -> Option<Self> {
        Some(Self(context_digest(repo, env!("CARGO_PKG_VERSION"))?))
    }
}

/// The context digest over an explicit `version`, so a test can vary the one
/// input it cannot otherwise reach.
fn context_digest(repo: &git2::Repository, version: &str) -> Option<[u8; 20]> {
    let mut b = Vec::new();
    put_bytes(&mut b, repo_id(repo).as_os_str().as_bytes());
    put_bytes(&mut b, &attrs_fingerprint(repo));
    put_bytes(&mut b, &config_id(repo));
    // The crate version, because `VERSION` above guards only the byte LAYOUT.
    // A change to what the diff BUILDER emits — a header line, the stat block,
    // how a bodyless file renders, how `max_chars` is counted — never touches
    // the codec, so nothing would prompt a bump and an upgraded gitkay would
    // render the old version's diff for every stored commit until the budget
    // evicted it. Cheap insurance: a release invalidates the store, which is a
    // cache miss rather than a bug.
    put_bytes(&mut b, version.as_bytes());
    context_digest_from(&b, |bytes| {
        git2::Oid::hash_object(git2::ObjectType::Blob, bytes)
    })
}

/// Split from the hashing so the fail-closed path is testable without an odb
/// that refuses to hash — near-impossible to arrange, and, being the case that
/// decides whether two repos share entries, worth pinning anyway.
fn context_digest_from(
    bytes: &[u8],
    hash: impl Fn(&[u8]) -> Result<git2::Oid, git2::Error>,
) -> Option<[u8; 20]> {
    // SHA-1 over the whole fingerprint. `Oid::hash_object` is git's own hashing:
    // stable across toolchains, unlike `DefaultHasher`, which would silently
    // invalidate the store on a rustc bump.
    match hash(bytes) {
        Ok(oid) => oid.as_bytes().try_into().ok(),
        Err(e) => {
            log::warn!("diff store: cannot fingerprint this repo ({e}); disabling the store");
            None
        }
    }
}

/// The repo's identity: the canonicalized git directory. Deliberately `path()`
/// and not `commondir()` — two worktrees of one repo have separate working
/// directories and therefore separate `.gitattributes`, so keying them apart is
/// correct rather than wasteful. (`info/attributes` is the opposite case, and
/// `attrs_id` reads that one from `commondir()`.)
fn repo_id(repo: &git2::Repository) -> PathBuf {
    let p = repo.path();
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// `$XDG_CONFIG_HOME`, or `$HOME/.config` — where libgit2 looks for
/// `git/attributes` when `core.attributesFile` is unset. Read from the
/// environment rather than through `dirs`, so a test can point it elsewhere.
fn xdg_config_home() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
}

/// `attrs_id` over the attribute sources gitkay actually reads.
///
/// The single spelling of *which* files, so `StoreContext`'s on-disk key and the live
/// driver fingerprint `textconv::resolve_drivers` builds cannot end up covering
/// different ones. The `xdg` parameter below exists only so a test can point the
/// fallback elsewhere, which is why the production pairing is named once here rather
/// than repeated at both call sites.
pub fn attrs_fingerprint(repo: &git2::Repository) -> Vec<u8> {
    attrs_id(repo, xdg_config_home().as_deref())
}

/// A fingerprint of the attribute sources' CONTENTS.
///
/// The repo path alone stops one repo serving another, but not a repo serving
/// ITSELF after its own attributes changed — a stale entry that never expires and
/// never announces itself. A changed fingerprint simply misses, which is the
/// right failure.
///
/// Three sources, matching what libgit2 consults: the worktree root
/// `.gitattributes`, `$GIT_COMMON_DIR/info/attributes` — the COMMON dir, which is
/// where git reads it from, so a linked worktree (whose own gitdir has no such
/// file) still sees it — and the one out-of-tree file `global_attr_file` resolves.
///
/// Known gap: nested `.gitattributes` in subdirectories, and the system-wide
/// file, are not included. A bounded tree walk is not worth its cost; the escape
/// hatch is deleting the cache directory.
fn attrs_id(repo: &git2::Repository, xdg: Option<&Path>) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut fold = |p: Option<PathBuf>| {
        let content = p.and_then(|p| std::fs::read(p).ok()).unwrap_or_default();
        put_bytes(&mut buf, &content);
    };
    fold(repo.workdir().map(|w| w.join(".gitattributes")));
    fold(Some(repo.commondir().join("info").join("attributes")));
    fold(global_attr_file(
        repo.config()
            .ok()
            .and_then(|c| c.get_path("core.attributesFile").ok()),
        xdg,
    ));
    buf
}

/// The single out-of-tree attributes file libgit2 consults: `core.attributesFile`
/// if set, otherwise `$XDG_CONFIG_HOME/git/attributes`.
///
/// The fallback is a DEFAULT, not an addition — git documents
/// `core.attributesFile` as *having* that default — so exactly one of the two is
/// ever read. Pure, and tested as such: which branch applies depends on the
/// developer's own global config, so an integration test cannot reliably reach
/// the fallback (this machine sets `core.attributesFile`, which made an earlier
/// version of that test fail for a reason unrelated to the code).
fn global_attr_file(configured: Option<PathBuf>, xdg: Option<&Path>) -> Option<PathBuf> {
    configured.or_else(|| Some(xdg?.join("git").join("attributes")))
}

/// Every git config key that shapes a diff we build.
///
/// `detect_similar` sets only `renames`/`copies` on its `DiffFindOptions` and
/// leaves the rest unset, so libgit2 fills them from config — which means a repo
/// can change its own diffs with no commit, no file and no gitkay setting
/// involved. The repo path in the key separates DIFFERENT repos; it says nothing
/// about one repo whose own config moved, which is the same "serving ITSELF after
/// its settings changed" hole `attrs_id` closes on the attributes side.
///
/// Read through `Config::snapshot`, so this is one parse covering the repo,
/// global and system files together and the key moves when any of them does.
///
/// Listed explicitly rather than hashing the whole config: most of a config has
/// nothing to do with diffs, and folding it in wholesale would miss the store on
/// every unrelated `git config` write — a `remote.*.url` edit, a new alias. A key
/// missing from this list is a stale-hit bug, so it is written to be read
/// alongside `diff_opts`/`detect_similar` and extended with them.
fn config_id(repo: &git2::Repository) -> Vec<u8> {
    const DIFF_KEYS: &[&str] = &[
        // Filled into DiffFindOptions for the fields detect_similar leaves unset.
        "diff.renames",
        "diff.renamelimit",
        // Consumed by the diff driver itself.
        "diff.algorithm",
        "diff.context",
        "diff.indentheuristic",
        "diff.ignoresubmodules",
        "core.ignorecase",
        // The path prefixes every file header carries (`diff_generate.c:571`).
        // Load-bearing beyond the headers libgit2 prints: `diff::header_prefixes`
        // reads them back off one and `swept_header_lines` builds a whole
        // `diff --git` line from them, so flipping either would leave stored diffs
        // stating prefixes the repo no longer uses.
        "diff.noprefix",
        "diff.mnemonicprefix",
        // Content filters change the bytes xdiff is handed.
        "core.autocrlf",
        "core.eol",
        "core.safecrlf",
    ];
    let mut buf = Vec::new();
    let Ok(cfg) = repo.config().and_then(|mut c| c.snapshot()) else {
        // Unreadable config is not "no config": fold in a marker so a repo whose
        // config could not be read never shares a key with one whose could.
        put_bytes(&mut buf, b"<unreadable>");
        return buf;
    };
    for key in DIFF_KEYS {
        put_str(&mut buf, key);
        // Absent and empty must differ, hence the option tag rather than "".
        put_opt_str(&mut buf, cfg.get_str(key).ok());
    }
    put_bytes(&mut buf, &driver_id(&cfg, repo.workdir()));
    buf
}

/// The second half of `config_id`: every per-driver key that changes a diff.
///
/// The explicit list above cannot express these — the driver names are unbounded —
/// so this is one glob instead, folded in sorted order so two configs that set the
/// same things fingerprint the same however they were written.
///
/// `textconv`/`cachetextconv` are here because gitkay now runs them, and without
/// this an edited driver command serves entries built under the OLD command
/// forever: the exact stale-hit failure `attrs_id` was added to close on the
/// attributes side. The other three are here because **libgit2 reads them**, so they
/// have always changed a diff while `config_id` missed them — `binary` decides
/// whether a delta gets a patch body at all, and `xfuncname`/`funcname` are the
/// regexes whose match libgit2 prints as the function context after `@@`
/// (`diff_driver.c` reads `diff.%s.xfuncname` then `diff.%s.funcname`). Editing
/// either of those last two changes every hunk header of every file the driver
/// applies to, with no commit, no file and no gitkay setting involved. Same pass,
/// same cost.
///
/// An unreadable iterator folds in nothing, which is the same "unreadable config"
/// case the caller already handles by marker.
///
/// Shared with `textconv`, which fingerprints the LIVE driver map off this same
/// pass. One key list, so the in-session verdict ("the reader edited a driver, drop
/// what the old one produced") and the on-disk one cannot cover different keys —
/// they did, and the live half was the smaller: adding a `diff.<name>.xfuncname`
/// moved the store's key while leaving every in-memory diff of the session alone.
pub fn driver_id(cfg: &git2::Config, worktree: Option<&Path>) -> Vec<u8> {
    let mut entries = Vec::new();
    // libgit2 matches an entry name with a POSIX regex, so `.` is escaped.
    let keys = r"^diff\..*\.(textconv|cachetextconv|binary|xfuncname|funcname)$";
    if let Ok(mut it) = cfg.entries(Some(keys)) {
        // An entry libgit2 could not hand over is SKIPPED, not the end of the scan:
        // `GIT_ITEROVER` arrives as `None`, so a `Some(Err(_))` is one bad entry.
        // Stopping there truncated the key silently — every driver declared after it
        // left out, so entries built while it was invisible keep being served once the
        // config problem is fixed.
        while let Some(e) = it.next() {
            let Ok(e) = e else { continue };
            // `ConfigEntry::value` PANICS on a valueless key, which for `binary` is
            // the ordinary spelling of "true" — so it is read as bytes, not skipped.
            let value = e.has_value().then(|| e.value_bytes().to_vec());
            entries.push((e.name_bytes().to_vec(), value));
        }
    }
    entries.sort();
    let mut buf = Vec::new();
    for (name, value) in entries {
        put_bytes(&mut buf, &name);
        put_opt_bytes(&mut buf, value.as_deref());
        // The command names a converter; the converter is what decides the output. A
        // `textconv = ~/bin/zipdiff.sh` keeps the same string when the script behind it
        // is FIXED, so folding in only the string served the broken script's patches on
        // every later launch with nothing short of deleting the cache directory to
        // clear them — where git, which re-runs the driver every time without
        // `cachetextconv`, has no such state to be stale. See `textconv::script_stamp`
        // for what it can and cannot see.
        if let Some(stamp) = value
            .as_deref()
            .filter(|_| name.ends_with(b".textconv"))
            .and_then(|v| std::str::from_utf8(v).ok())
            .and_then(|cmd| crate::textconv::script_stamp(cmd, worktree))
        {
            put_u64(&mut buf, stamp.0);
            put_u64(&mut buf, stamp.1);
        }
    }
    buf
}

/// The on-disk key for one row, or `None` when the row is not persistable.
///
/// The inputs are exactly `get_diff_data`'s own arguments plus the repo context
/// it silently reads — so the key cannot drift from the value it keys.
///
/// Both `DiffSource` and `DiffSettings` are destructured EXHAUSTIVELY, and that
/// is load-bearing rather than stylistic. `DiffCacheKey` embeds a `DiffSettings`
/// and derives `Hash`, so a new diff-shaping field joins the in-memory key with
/// no second edit site. A byte encoding cannot inherit that: a field added but
/// forgotten here silently keeps the old key, and entries built under the old
/// setting are then served under the new one.
fn entry_key(
    ctx: &StoreContext,
    drivers: u64,
    source: DiffSource,
    paths: &[String],
    settings: DiffSettings,
) -> Option<git2::Oid> {
    let mut b = Vec::new();
    b.extend_from_slice(&ctx.0);
    // Zero while the drivers are still the ones `ctx` was built from, which is every
    // launch until the reader edits one. See `DiffStore::drivers`.
    put_u64(&mut b, drivers);

    // Real commits only. A match, not an oid comparison, so a new row kind has
    // to be classified rather than silently inheriting persistence.
    match source {
        DiffSource::Commit(oid) => b.extend_from_slice(oid.as_bytes()),
        DiffSource::Uncommitted | DiffSource::Staged | DiffSource::Range(_) => return None,
    }

    put_u64(&mut b, paths.len() as u64);
    for p in paths {
        put_str(&mut b, p);
    }

    let DiffSettings {
        context,
        ignore_ws,
        ignore_blank_lines,
        show_stats,
        detect_renames,
        detect_copies,
        textconv,
        hide_deleted,
    } = settings;
    put_u32(&mut b, context);
    for flag in [
        ignore_ws,
        ignore_blank_lines,
        show_stats,
        detect_renames,
        detect_copies,
        textconv,
        hide_deleted,
    ] {
        b.push(u8::from(flag));
    }

    git2::Oid::hash_object(git2::ObjectType::Blob, &b).ok()
}

/// The persistent diff store: `~/.cache/gitkay/diffs`, one file per entry.
///
/// A value, not a global, so tests construct one over a temp directory and
/// `cargo test` can never write to the real cache.
pub struct DiffStore {
    root: PathBuf,
    context: StoreContext,
    /// Live, not fixed at open: `[cache] min_build_ms` applies on save like every
    /// other config key, and the store is shared as an `Arc` by the pool and the
    /// diff-load worker, so the threshold has to move in place.
    ///
    /// **Shared with `GitkApp`** (`store_min_build`), for the reason `drivers` is: the
    /// store opens on the prune thread, after a prune that can take seconds, and a save
    /// inside that window used to be lost — pushed at a store that did not exist yet,
    /// and pushed again only by the next save, which a reload now skips unless the key
    /// moved. One cell, written wherever the store is in its life, has no window.
    min_build: Arc<AtomicU64>,
    /// A fingerprint of the textconv drivers as they are NOW, `0` while they are still
    /// the ones `context` was built from.
    ///
    /// Live for a reason `min_build` is not. `StoreContext` folds in `driver_id`, but
    /// it is resolved exactly once — on the prune thread, at startup — so an edited
    /// `diff.<name>.textconv` could not move any key in the running process, and
    /// `~/.cache/gitkay/diffs` went on serving the old command's output until a
    /// restart. Editing that command is precisely how a reader fixes a file stuck on
    /// `Binary files … differ`, and a driven row is exactly the slow kind that clears
    /// `min_build_ms`, so the store hit was the likely case rather than the corner one.
    ///
    /// `0` at open keeps every entry an earlier launch wrote reachable, since a fresh
    /// launch's `context` already describes the current command. Entries written after
    /// an in-session edit are keyed under the new fingerprint and are unreachable next
    /// launch (which keys them under the new `context` and `0`) — a cache miss, and the
    /// pruner's budget collects them.
    ///
    /// **Shared with `GitkApp`, which is the point of the `Arc`.** The value used to be
    /// owned here and mirrored in `GitkApp::diff_drivers`, kept in step by a per-frame
    /// `publish_store_drivers` that silently did nothing while the store was still
    /// unopened — it is opened on the prune thread and published through a `OnceLock` no
    /// frame observes. A driver edit noticed inside that window (a slow `StoreContext::of`
    /// against a debounced reload — a cold cache or a network home reaches it easily) left
    /// the app keyed under the new fingerprint and the store under `0`, which is exactly
    /// what earlier launches wrote the PRE-EDIT entries under: every worker then loaded
    /// the broken driver's output back, and `cache_diff` pinned it in the LRU under the
    /// new key, where `diff_cache.contains` kept every later dispatch from rebuilding it.
    /// One value, written wherever the store happens to be in its life, has no window.
    drivers: Arc<AtomicU64>,
    /// "Already complained about this store". A plain flag, not an `Arc`: the
    /// store is only ever shared AS an `Arc<DiffStore>` (`GitkApp` and every
    /// `WorkerCtx` hold clones of one), so the field is already shared and an
    /// inner `Arc` would add an allocation and a pointer chase for nothing.
    warned: AtomicBool,
}

impl DiffStore {
    /// Open the user's store, or `None` when there is no cache directory — the
    /// whole feature then degrades to a no-op and gitkay behaves as it did
    /// before it existed.
    /// `min_build` (milliseconds) and `drivers` are the app's own live cells — see the
    /// fields.
    pub fn open(
        repo: &git2::Repository,
        min_build: Arc<AtomicU64>,
        drivers: Arc<AtomicU64>,
    ) -> Option<Self> {
        let root = dirs::cache_dir()?.join("gitkay").join("diffs");
        Some(Self::at(root, StoreContext::of(repo)?, Duration::ZERO).sharing(min_build, drivers))
    }

    /// Construct over an explicit root, keying entries under its own fingerprint cell.
    /// Public for the tests, which supply a temp directory and a context built from a
    /// repo of their own.
    pub fn at(root: PathBuf, context: StoreContext, min_build: Duration) -> Self {
        Self {
            root,
            context,
            min_build: Arc::new(AtomicU64::new(min_build.as_millis() as u64)),
            drivers: Arc::default(),
            warned: AtomicBool::new(false),
        }
    }

    /// Read the threshold and key entries from the app's cells instead of this
    /// store's own.
    ///
    /// Only `open` needs it, and separating it is what keeps the cells out of the
    /// signature every test call site has to satisfy: a store nobody shares the
    /// fingerprint with keys under `0` forever, which is exactly what a test wants and
    /// what the app has anyway until the reader edits a driver.
    fn sharing(mut self, min_build: Arc<AtomicU64>, drivers: Arc<AtomicU64>) -> Self {
        self.min_build = min_build;
        self.drivers = drivers;
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The build time at or above which a diff is worth persisting.
    pub fn min_build(&self) -> Duration {
        Duration::from_millis(self.min_build.load(Ordering::Relaxed))
    }

    /// Apply a new threshold. The app writes its own cell (`GitkApp::store_min_build`)
    /// instead, which reaches a store that has not opened yet.
    #[cfg(test)]
    pub fn set_min_build(&self, d: Duration) {
        self.min_build
            .store(d.as_millis() as u64, Ordering::Relaxed);
    }

    /// The driver fingerprint entry keys currently carry. Read by `build_or_load` on
    /// both sides of a build: this value can move WHILE one runs, and a build that
    /// snapshotted the old driver map must not be written under the new key.
    pub fn drivers(&self) -> u64 {
        self.drivers.load(Ordering::Relaxed)
    }

    fn key(&self, scope: &RowScope, settings: DiffSettings) -> Option<git2::Oid> {
        entry_key(
            &self.context,
            self.drivers.load(Ordering::Relaxed),
            scope.source,
            &scope.paths,
            settings,
        )
    }

    fn entry_path(&self, key: git2::Oid) -> PathBuf {
        self.root.join(key.to_string())
    }

    /// Read an entry and hand its bytes to `decode`, or `None` for anything that is
    /// not a readable current entry.
    ///
    /// Both public readers go through here so the two policies below are stated once.
    /// A corrupt file is deleted on the way out: leaving it would fail every future
    /// lookup for that key forever. And every hit is touched, whichever reader served
    /// it — a row served only through the commit-list column still counts as USED and
    /// is not pruned out from under the pane that would want it next.
    fn load_decoded<T>(
        &self,
        scope: &RowScope,
        settings: DiffSettings,
        decode: impl FnOnce(&[u8]) -> Option<T>,
    ) -> Option<T> {
        let key = self.key(scope, settings)?;
        let path = self.entry_path(key);
        let bytes = std::fs::read(&path).ok()?;
        let Some(value) = decode(&bytes) else {
            log::debug!("diff store: dropping unreadable entry {key}");
            let _ = std::fs::remove_file(&path);
            return None;
        };
        // Least-recently-USED ordering for the pruner. A failure here — a
        // read-only mount, say — is ignored on purpose: degrading a hit into a
        // multi-second rebuild over bookkeeping is the wrong trade.
        let _ = touch(&path);
        Some(value)
    }

    /// A stored diff, or `None` for anything that is not a readable current entry.
    pub fn load(&self, scope: &RowScope, settings: DiffSettings) -> Option<DiffData> {
        self.load_decoded(scope, settings, decode)
    }

    /// The commit-list column's numbers for a stored diff, without decoding its rows.
    ///
    /// `load`'s shape exactly, by construction rather than by convention — what differs
    /// is only that it stops after the file table; see `decode_stats`.
    pub fn load_stats(&self, scope: &RowScope, settings: DiffSettings) -> Option<CommitStats> {
        self.load_decoded(scope, settings, decode_stats)
    }

    /// Persist a diff. Silent no-op for a row with no key (the virtual rows), and for
    /// one too large for the store to keep (see `MAX_ENTRY_BYTES`).
    ///
    /// The cap is enforced HERE rather than left to the caller, because it is the
    /// store's own budget that decides it: `build_or_load`'s `store_cap` is a
    /// different question (whether the CALLER will keep what it built), and the
    /// foreground load deliberately answers "no cap of my own" to it.
    /// Returns whether the entry was WRITTEN, so the caller reports the outcome rather
    /// than its intention: `build_or_load` logged "saving" before calling this, and a
    /// refusal here then left two lines contradicting each other in the same log.
    pub fn save(&self, scope: &RowScope, settings: DiffSettings, data: &DiffData) -> bool {
        let Some(key) = self.key(scope, settings) else {
            return false;
        };
        // Named by the ROW, not the entry key: nothing is written on a refusal, so the
        // key identifies nothing, while the source oid is what every other line about
        // this diff already carries.
        let oid = scope.source.oid();
        // Cheap first, and the order is the whole point: `encode` builds the entry in
        // memory, so refusing only afterwards would still spend the seconds and the
        // gigabytes on exactly the diffs worth refusing. `min_encoded_bytes` is a floor
        // the encoder cannot go under, so a refusal here is never a false one.
        if over_entry_cap(
            oid,
            min_encoded_bytes(data.lines.len(), data.files.len()),
            "at least",
        ) {
            return false;
        }
        let bytes = encode(data);
        // Then exactly, for what the floor lets through: a few very long lines encode
        // to far more than their count suggests.
        if over_entry_cap(oid, bytes.len() as u64, "exactly") {
            return false;
        }
        if let Err(e) = self.write_atomic(key, &bytes) {
            // Once per store, not once per row: a whole band failing to write
            // would otherwise print one line per row per dispatch.
            if !self.warned.swap(true, Ordering::Relaxed) {
                log::warn!(
                    "diff store: cannot write to {}: {e}; diffs will not be cached across runs",
                    self.root.display()
                );
            }
            return false;
        }
        true
    }

    /// Write to a temp file in the same directory, then rename.
    ///
    /// Rename is what stops a reader ever seeing an interleaved write. It does
    /// NOT stop a post-crash zero-length file on every filesystem — `decode`'s
    /// magic/version/length checks are what cover that, and they are needed
    /// regardless. Given those, `fsync` would buy only durability, and losing a
    /// cache to a power cut is correct behaviour rather than a failure.
    ///
    /// `create_new` plus a counter rather than a bare pid: pids are unique per
    /// machine, and `~/.cache` on a shared network home would otherwise let two
    /// hosts interleave into one temp file.
    fn write_atomic(&self, key: git2::Oid, bytes: &[u8]) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.root)?;
        let pid = std::process::id();
        for n in 0..64u32 {
            let tmp = self.root.join(format!("{key}.tmp.{pid}.{n}"));
            match std::fs::File::options()
                .write(true)
                .create_new(true)
                .open(&tmp)
            {
                Ok(mut f) => {
                    let written = f.write_all(bytes);
                    drop(f);
                    return match written {
                        Ok(()) => std::fs::rename(&tmp, self.entry_path(key)),
                        Err(e) => {
                            let _ = std::fs::remove_file(&tmp);
                            Err(e)
                        }
                    };
                }
                // Taken by another writer — fall through to the next name.
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "no free temp name",
        ))
    }
}

/// Bump an entry's mtime so the pruner's "oldest" means least-recently-used.
/// Opened for write (not truncating) because `futimens` needs a writable fd for
/// a file we own; on a read-only mount the open fails and the caller ignores it.
fn touch(path: &Path) -> std::io::Result<()> {
    let f = std::fs::File::options().write(true).open(path)?;
    f.set_times(std::fs::FileTimes::new().set_modified(std::time::SystemTime::now()))
}

/// Total entry bytes kept on disk. Sized for measured reality rather than the
/// worst case: `Limits::max_entry_lines` permits an entry around 15MB (a warm is
/// now also capped by `Limits::max_entry_bytes`, which only lowers that), so a
/// store of maximal entries would hold only ~17 — but a measured band was 21
/// entries under 1MB, four orders of magnitude apart, so this holds hundreds of
/// bands in practice.
pub const DEFAULT_BUDGET_BYTES: u64 = 256 * 1024 * 1024;

/// The share of a cache's budget one entry may take: an eighth.
///
/// **Two caches, two budgets, one rule — and this is where the rule lives.** The split
/// is right: this module bounds BYTES on disk, the prefetch cache bounds LINES in
/// memory, and neither number means anything in the other's unit. The share does not
/// differ, and it used to be written twice — a literal `8` here and a
/// `PREFETCH_MAX_ENTRY_DIVISOR` in `main.rs` — so moving it meant finding both, and
/// finding one meant the two caches disagreed with nothing to say so.
///
/// An eighth rather than the whole, so one outsized entry cannot evict the band of
/// small ones a cache exists to hold: a measured band was 21 entries under 1MB, so the
/// 32MB this yields on disk already allows an entry thirty times that whole working
/// set.
pub const MAX_ENTRY_DIVISOR: usize = 8;

/// The largest entry the store will write.
///
/// An entry larger than the budget itself cannot survive the next prune, so writing
/// one is pure waste — and not small waste. Measured on a repo of large data blobs:
/// one commit produced a 76.5M-line diff whose build took 89.5s and whose SAVE took a
/// further 9s, encoding gigabytes into `~/.cache/gitkay/diffs` to produce a file the
/// next launch deletes unread.
///
/// The cost of refusing is that such a diff is rebuilt on every visit. That is the
/// right trade at this size — a diff this large has no fast path anyway (its INSTALL
/// alone takes seconds), and the alternative spends the whole store on it.
pub const MAX_ENTRY_BYTES: u64 = DEFAULT_BUDGET_BYTES / MAX_ENTRY_DIVISOR as u64;
// An entry holds its text block, so every entry `save` writes fits the block `decode`
// accepts.
const _: () = assert!(MAX_ENTRY_BYTES <= LIMITS.chunk_cap as u64);

/// A floor on what `encode` will produce for a diff of this shape: the fixed
/// per-line and per-file fields, before a byte of text. Pure and count-based so the
/// decision can be made — and tested — without building the diff it describes.
const fn min_encoded_bytes(lines: usize, files: usize) -> u64 {
    lines as u64 * LINE_MIN_BYTES as u64 + files as u64 * FILE_MIN_BYTES as u64
}

/// Whether an entry of this size is too large for the store to keep, saying so once
/// when it is.
///
/// `how` is how `bytes` was arrived at — `"at least"` for the pre-encode floor,
/// `"exactly"` for the encoded size — and it goes in the log because a reader
/// wondering why one commit rebuilds on every visit needs to know which of the two
/// checks refused it. The caller says the word rather than setting a flag this
/// function turns back into one: both call sites then read as the sentence they
/// produce.
fn over_entry_cap(oid: git2::Oid, bytes: u64, how: &str) -> bool {
    if bytes <= MAX_ENTRY_BYTES {
        return false;
    }
    log::debug!(
        "diff store: not saving {oid} — {how} {bytes} bytes, over the \
         {MAX_ENTRY_BYTES}-byte entry cap"
    );
    true
}

/// How long a temp file must sit before it is assumed orphaned. The longest
/// measured build is ~14s, so an hour is three orders of magnitude of headroom
/// while still bounding a crashed writer's leak to a single launch.
const TEMP_MAX_AGE: Duration = Duration::from_hours(1);

/// Bring the store under budget and sweep orphaned temp files.
///
/// One walk, classifying by name — free, because it is already stat-ing
/// everything to sum sizes and order by mtime. Runs once per launch on its own
/// thread; between launches the store may drift over budget by one session's
/// writes, which is fine because writes only happen for slow rows.
///
/// Every error is ignored rather than propagated: a store that cannot be pruned
/// is still a store, and the alternative is failing a launch over a cache.
pub fn prune(root: &Path, budget: u64) {
    let Ok(dir) = std::fs::read_dir(root) else {
        return; // no store yet — the normal first-run state
    };
    let now = std::time::SystemTime::now();
    let mut entries: Vec<(std::time::SystemTime, u64, PathBuf)> = Vec::new();
    let mut swept = 0usize;

    for e in dir.flatten() {
        let Ok(md) = e.metadata() else { continue };
        if !md.is_file() {
            continue;
        }
        let mtime = md.modified().unwrap_or(now);
        let path = e.path();
        if e.file_name().to_string_lossy().contains(".tmp.") {
            // Stale only. A fresh one belongs to a live writer, and unlinking it
            // makes that writer's rename fail with ENOENT — throwing away a diff
            // that has already been paid for.
            if now
                .duration_since(mtime)
                .is_ok_and(|age| age >= TEMP_MAX_AGE)
                && std::fs::remove_file(&path).is_ok()
            {
                swept += 1;
            }
            continue; // never budgeted as an entry either way
        }
        entries.push((mtime, md.len(), path));
    }

    let mut total: u64 = entries.iter().map(|(_, size, _)| size).sum();
    let mut kept = entries.len();
    if total > budget {
        entries.sort_by_key(|(mtime, _, _)| *mtime); // least-recently-used first
        for (_, size, path) in &entries {
            if total <= budget {
                break;
            }
            if std::fs::remove_file(path).is_ok() {
                total = total.saturating_sub(*size);
                // Counted down with `total`, not fixed before the loop: this
                // line is the one diagnostic anyone reads to ask whether the
                // pruner is working, and a pre-eviction count reports a number
                // it already knows to be wrong.
                kept -= 1;
            }
        }
    }
    log::debug!(
        "diff store: {kept} entries, {total} bytes after prune (budget {budget}), {swept} stale temps swept"
    );
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::diff::BuildEnv;
    use crate::diff::{DiffData, DiffLine, FileEntry, LineKind};
    use std::num::NonZeroU32;

    fn line(text: &str, kind: LineKind, old: u32, new: u32) -> DiffLine {
        DiffLine::with_linenos(text, kind, NonZeroU32::new(old), NonZeroU32::new(new))
    }

    /// Every field the store claims to carry survives a round trip. Spans are
    /// deliberately NOT carried — the entry decodes to blank slots, which is the
    /// `DiffOnly` state the rest of the app already handles — and emphasis is not part
    /// of a diff at all.
    #[test]
    fn a_diff_round_trips_through_the_codec() {
        let data = DiffData::with_max_chars(
            vec![
                line("diff --git a/x.rs b/x.rs", LineKind::FileMeta, 0, 0),
                line("@@ -1,2 +1,2 @@", LineKind::Hunk, 0, 0),
                line("-old", LineKind::Del, 1, 0),
                line("+new", LineKind::Add, 0, 1),
                line(" ctx", LineKind::Context, 2, 2),
            ]
            .into(),
            vec![FileEntry {
                path: "x.rs".to_string(),
                old_path: Some("y.rs".to_string()),
                path_bytes: b"x.rs".to_vec(),
                old_path_bytes: Some(b"y.rs".to_vec()),
                status: git2::Delta::Renamed,
                is_binary: false,
                is_converted: false,
                new_blob: Some(git2::Oid::from_bytes(&[7; 20]).unwrap()),
                additions: 1,
                deletions: 1,
                diff_line_idx: Some(0),
            }],
            77,
        );

        let back = decode(&encode(&data)).expect("decodes");

        assert_eq!(back.max_chars, 77);
        assert_eq!(back.lines.len(), data.lines.len());
        for (i, (a, b)) in back.lines.iter().zip(data.lines.iter()).enumerate() {
            assert_eq!(a.text, b.text);
            assert_eq!(a.kind, b.kind);
            assert_eq!(a.old_lineno, b.old_lineno);
            assert_eq!(a.new_lineno, b.new_lineno);
            assert!(!back.spans.is_set(i), "an entry decodes uncoloured");
        }
        assert_eq!(
            back.spans.rows(),
            back.lines.len(),
            "and with a span slot per row, which every later writer indexes by"
        );
        assert_eq!(back.files.len(), 1);
        let f = &back.files[0];
        assert_eq!(f.path, "x.rs");
        assert_eq!(f.old_path.as_deref(), Some("y.rs"));
        assert_eq!(f.path_bytes, b"x.rs");
        assert_eq!(f.old_path_bytes.as_deref(), Some(&b"y.rs"[..]));
        assert_eq!(f.status, git2::Delta::Renamed);
        assert_eq!((f.additions, f.deletions), (1, 1));
        assert_eq!(f.diff_line_idx, Some(0));
    }

    /// A non-UTF-8 filename is legal in git and on Linux. `path_bytes` is the
    /// file's real identity — the display `path` already went through
    /// `from_utf8_lossy` — so the bytes must survive exactly. A lossy round trip
    /// here is the bug class the write layer went unix-only to avoid.
    #[test]
    fn a_non_utf8_path_survives_as_bytes() {
        let raw = vec![0x66, 0x6f, 0xff, 0x6f]; // "fo\xffo"
        let data = DiffData::with_max_chars(
            vec![].into(),
            vec![FileEntry {
                path: String::from_utf8_lossy(&raw).into_owned(),
                old_path: None,
                path_bytes: raw.clone(),
                old_path_bytes: None,
                status: git2::Delta::Added,
                is_binary: false,
                is_converted: false,
                new_blob: None,
                additions: 0,
                deletions: 0,
                diff_line_idx: None,
            }],
            0,
        );
        let back = decode(&encode(&data)).expect("decodes");
        assert_eq!(back.files[0].path_bytes, raw);
        assert_eq!(back.files[0].diff_line_idx, None);
    }

    /// Every `LineKind` and every `git2::Delta` the pipeline can produce needs a
    /// tag. A variant added later with no tag must fail to compile, not silently
    /// decode as something else.
    #[test]
    fn every_kind_and_status_tag_round_trips() {
        for k in [
            LineKind::Context,
            LineKind::Add,
            LineKind::Del,
            LineKind::Hunk,
            LineKind::Meta,
            LineKind::FileMeta,
            LineKind::FileName,
            LineKind::Stat,
            LineKind::Blank,
        ] {
            assert_eq!(kind_from_tag(kind_tag(k)), Some(k), "{k:?}");
        }
        for d in [
            git2::Delta::Unmodified,
            git2::Delta::Added,
            git2::Delta::Deleted,
            git2::Delta::Modified,
            git2::Delta::Renamed,
            git2::Delta::Copied,
            git2::Delta::Ignored,
            git2::Delta::Untracked,
            git2::Delta::Typechange,
            git2::Delta::Unreadable,
            git2::Delta::Conflicted,
        ] {
            assert_eq!(delta_from_tag(delta_tag(d)), Some(d), "{d:?}");
        }
    }

    /// Garbage never panics and never half-decodes: a truncated, wrong-magic or
    /// wrong-version payload is simply not an entry.
    #[test]
    fn a_corrupt_payload_decodes_to_none() {
        let good = encode(&DiffData::with_max_chars(vec![].into(), vec![], 0));
        assert!(decode(&good).is_some(), "control");

        assert!(decode(b"").is_none(), "empty");
        assert!(decode(b"not-gitkay-at-all").is_none(), "wrong magic");
        for cut in 1..good.len() {
            assert!(decode(&good[..cut]).is_none(), "truncated at {cut}");
        }
        let mut wrong_version = good;
        wrong_version[MAGIC.len()] = wrong_version[MAGIC.len()].wrapping_add(1);
        assert!(decode(&wrong_version).is_none(), "wrong version");
    }

    /// A VERSION 8 entry with no files, built by hand so a test can state what the
    /// encoder never would.
    fn v8_entry(rows: &[(LineKind, u32)], text: &[u8], text_len: u64) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        out.extend_from_slice(&VERSION.to_le_bytes());
        put_u64(&mut out, 0); // max_chars
        put_u64(&mut out, 0); // n_files
        put_u64(&mut out, rows.len() as u64);
        put_u64(&mut out, text_len);
        for &(kind, len) in rows {
            out.push(kind_tag(kind));
            put_u32(&mut out, len);
            put_u32(&mut out, 0);
            put_u32(&mut out, 0);
        }
        out.extend_from_slice(text);
        out
    }

    /// A claimed text block over one chunk is refused before anything is sized by it.
    /// `load` reads any file in the store directory; the 32 MiB cap is enforced only on
    /// save, so a crafted or corrupt entry can claim anything.
    #[test]
    fn a_claimed_text_block_past_the_chunk_cap_is_refused_before_it_is_allocated() {
        assert!(
            decode(&v8_entry(&[(LineKind::Context, 2)], b"ok", 2)).is_some(),
            "control"
        );
        for claim in [
            LIMITS.chunk_cap as u64 + 1,
            u64::from(u32::MAX) + 1,
            u64::MAX,
        ] {
            assert!(
                decode(&v8_entry(&[(LineKind::Context, 2)], b"ok", claim)).is_none(),
                "{claim}"
            );
        }
        // A block that really is that long, so running out of bytes cannot be what
        // refuses it: every byte is there and the lengths sum to the block.
        let past = LIMITS.chunk_cap + 1;
        let len = u32::try_from(past).expect("the cap fits a u32");
        let entry = v8_entry(&[(LineKind::Context, len)], &vec![b'a'; past], past as u64);
        assert!(decode(&entry).is_none(), "a real block past the cap");
    }

    /// An Add/Del row's text starts with its one-byte marker, which `LineRef::body`
    /// strips by slicing `[1..]` — on the frame loop. A row with no text, or whose first
    /// character is wider than a byte, would panic there, so decode refuses it.
    #[test]
    fn an_add_or_del_row_with_no_one_byte_marker_is_refused() {
        for kind in [LineKind::Add, LineKind::Del] {
            assert!(
                decode(&v8_entry(&[(kind, 2)], b"+x", 2)).is_some(),
                "control: {kind:?}"
            );
            assert!(
                decode(&v8_entry(&[(kind, 1)], b"+", 1)).is_some(),
                "control: a marker alone is an empty body, {kind:?}"
            );
            assert!(
                decode(&v8_entry(&[(kind, 0)], b"", 0)).is_none(),
                "empty {kind:?}"
            );
            assert!(
                decode(&v8_entry(&[(kind, 3)], "éx".as_bytes(), 3)).is_none(),
                "multi-byte first char, {kind:?}"
            );
        }
        // Only the marker kinds: an empty context or blank row is ordinary.
        for kind in [LineKind::Context, LineKind::Blank] {
            assert!(
                decode(&v8_entry(&[(kind, 0)], b"", 0)).is_some(),
                "{kind:?}"
            );
        }
    }

    /// A file's `diff_line_idx` names the row its patch starts at, and the pane indexes
    /// rows by it; one past the rows this entry holds is refused.
    #[test]
    fn a_file_pointing_past_the_rows_is_refused() {
        let entry = |idx| {
            let file = FileEntry {
                path: "x.rs".to_string(),
                old_path: None,
                path_bytes: b"x.rs".to_vec(),
                old_path_bytes: None,
                status: git2::Delta::Modified,
                is_binary: false,
                is_converted: false,
                new_blob: None,
                additions: 0,
                deletions: 0,
                diff_line_idx: idx,
            };
            let rows = vec![
                line("diff --git a/x.rs b/x.rs", LineKind::FileMeta, 0, 0),
                line(" ctx", LineKind::Context, 1, 1),
            ];
            encode(&DiffData::with_max_chars(rows.into(), vec![file], 0))
        };
        assert!(decode(&entry(None)).is_some(), "control: no body");
        assert!(decode(&entry(Some(1))).is_some(), "control: the last row");
        assert!(decode(&entry(Some(2))).is_none(), "one past the rows");
        assert!(decode(&entry(Some(usize::MAX - 1))).is_none(), "far past");
    }

    /// `order_files` permutes the rows over an unpermuted arena, so their text no longer
    /// sits in arena order; encode writes it in ROW order and decode recovers each
    /// row's offset from the lengths before it. A re-laid diff must come back row for
    /// row, with its entries' moved `diff_line_idx`s.
    #[test]
    fn a_diff_relaid_by_order_files_round_trips() {
        let entry = |path: &str, idx| FileEntry {
            path: path.to_string(),
            old_path: None,
            path_bytes: path.as_bytes().to_vec(),
            old_path_bytes: None,
            status: git2::Delta::Modified,
            is_binary: false,
            is_converted: false,
            new_blob: None,
            additions: 1,
            deletions: 1,
            diff_line_idx: Some(idx),
        };
        let mut data = DiffData::with_max_chars(
            vec![
                line("commit abc", LineKind::Meta, 0, 0),
                line("diff --git a/b.rs b/b.rs", LineKind::FileMeta, 0, 0),
                line("@@ -1,2 +1,2 @@", LineKind::Hunk, 0, 0),
                line("-bé", LineKind::Del, 1, 0),
                line("+b2", LineKind::Add, 0, 1),
                line(" b ctx", LineKind::Context, 2, 2),
                line("diff --git a/a.rs b/a.rs", LineKind::FileMeta, 0, 0),
                line("@@ -7 +7 @@", LineKind::Hunk, 0, 0),
                line("-a😀", LineKind::Del, 7, 0),
                line("+a", LineKind::Add, 0, 7),
            ]
            .into(),
            vec![entry("b.rs", 1), entry("a.rs", 6)],
            24,
        );
        assert!(
            crate::diff::order_files(&mut data.lines, &mut data.spans, &mut data.files, &[1, 0]),
            "a non-identity re-lay"
        );
        assert_eq!(data.lines.text(1), "diff --git a/a.rs b/a.rs", "control");

        let back = decode(&encode(&data)).expect("decodes");

        assert_eq!(back.lines.len(), data.lines.len());
        for (i, (a, b)) in back.lines.iter().zip(data.lines.iter()).enumerate() {
            assert_eq!(a.text, b.text, "row {i}");
            assert_eq!(a.kind, b.kind, "row {i}");
            assert_eq!(a.old_lineno, b.old_lineno, "row {i}");
            assert_eq!(a.new_lineno, b.new_lineno, "row {i}");
        }
        let laid = |d: &DiffData| {
            d.files
                .iter()
                .map(|f| (f.path.clone(), f.diff_line_idx))
                .collect::<Vec<_>>()
        };
        assert_eq!(laid(&back), laid(&data));
        assert_eq!(
            laid(&back),
            [("a.rs".to_string(), Some(1)), ("b.rs".to_string(), Some(5))]
        );
    }

    /// The block is valid UTF-8 but the split is not: "é" cut into 1 + 1 bytes.
    #[test]
    fn a_row_split_inside_a_code_point_is_refused() {
        let two = [(LineKind::Context, 1), (LineKind::Context, 1)];
        assert!(decode(&v8_entry(&two, "é".as_bytes(), 2)).is_none());
        assert!(
            decode(&v8_entry(&[(LineKind::Context, 2)], "é".as_bytes(), 2)).is_some(),
            "control"
        );
    }

    #[test]
    fn row_lengths_that_do_not_sum_to_the_block_are_refused() {
        assert!(decode(&v8_entry(&[(LineKind::Context, 1)], b"ab", 2)).is_none());
        assert!(decode(&v8_entry(&[(LineKind::Context, 3)], b"ab", 2)).is_none());
    }

    #[test]
    fn trailing_bytes_after_the_text_block_are_refused() {
        let mut e = v8_entry(&[(LineKind::Context, 2)], b"ok", 2);
        e.push(0);
        assert!(decode(&e).is_none());
    }

    /// Multibyte rows of every kind come back exactly, an empty one included.
    #[test]
    fn multibyte_rows_round_trip() {
        let data = DiffData::with_max_chars(
            vec![
                line("+héllo", LineKind::Add, 0, 1),
                line("", LineKind::Blank, 0, 0),
                line(" 😀 €", LineKind::Context, 2, 2),
            ]
            .into(),
            vec![],
            6,
        );
        let back = decode(&encode(&data)).expect("round trip");
        assert_eq!(
            back.lines.iter().collect::<Vec<_>>(),
            data.lines.iter().collect::<Vec<_>>()
        );
    }

    /// An entry written by an earlier layout misses and is deleted, through either
    /// reader — the same as every earlier bump, so no migration code.
    fn an_old_entry_misses_and_is_removed(version: u16) {
        for stats in [false, true] {
            let (_d, repo) = temp_repo();
            let oid = commit_file(&repo, "a.txt", "one\n", "c");
            let (_t, store) = temp_store(&repo);
            let built =
                crate::diff::get_diff_data(&repo, &scope_of(oid), settings(), BuildEnv::NONE);
            assert!(
                store.save(&scope_of(oid), settings(), &built),
                "control: written"
            );
            let entry = only_entry(&store);
            let mut bytes = std::fs::read(&entry).unwrap();
            bytes[MAGIC.len()..MAGIC.len() + 2].copy_from_slice(&version.to_le_bytes());
            std::fs::write(&entry, &bytes).unwrap();
            let hit = if stats {
                store.load_stats(&scope_of(oid), settings()).is_some()
            } else {
                store.load(&scope_of(oid), settings()).is_some()
            };
            assert!(
                !hit,
                "a VERSION {version} entry is a miss (load_stats: {stats})"
            );
            assert!(!entry.exists(), "and is deleted (load_stats: {stats})");
        }
    }

    #[test]
    fn a_version_6_entry_misses_and_is_removed_through_either_load() {
        an_old_entry_misses_and_is_removed(6);
    }

    /// VERSION 7 carried a `tabless` byte in the header, which 8 dropped: read as 8, its
    /// file table would start one byte early.
    #[test]
    fn a_version_7_entry_misses_and_is_removed_through_either_load() {
        an_old_entry_misses_and_is_removed(7);
    }

    /// Decode counts every row's tabs in one pass over the text block and hands each
    /// row its share, so a share landing on the wrong row — an off-by-one at a row
    /// boundary, a tab at a block edge — has to show here. Rows with tabs at both
    /// ends, runs either side of the `u8` saturating, and empty rows between them, each
    /// held to a recount of the row's own text.
    #[test]
    fn a_decoded_row_carries_its_own_tab_count() {
        let rows = [
            ("\t", LineKind::Context),
            ("", LineKind::Blank),
            ("+\tx\t", LineKind::Add),
            ("-\t\t", LineKind::Del),
            ("no tab", LineKind::Meta),
            ("\tlead", LineKind::FileName),
            ("trail\t", LineKind::Hunk),
        ];
        let mut lines: Vec<DiffLine> = rows.iter().map(|&(t, k)| DiffLine::new(t, k)).collect();
        for n in [254, 255, 256, 300] {
            lines.push(DiffLine::new("\t".repeat(n), LineKind::Context));
            lines.push(DiffLine::new("\t", LineKind::Context));
        }
        let data = DiffData::with_max_chars(lines.into(), vec![], 0);
        let back = decode(&encode(&data)).expect("round trip");
        assert_eq!(back.lines.len(), data.lines.len());
        for i in 0..back.lines.len() {
            let recount = back.lines.text(i).bytes().filter(|&b| b == b'\t').count();
            assert_eq!(back.lines.tab_count(i), recount, "row {i}");
        }
        assert_eq!(back.lines.wrap_blocks(), data.lines.wrap_blocks());
    }

    /// A corrupt COUNT must be refused against what the remaining bytes could
    /// actually DESCRIBE, not merely against their number.
    ///
    /// Tested on `count` directly rather than through `decode`, deliberately: a
    /// too-large count makes `decode` return `None` either way — it simply runs
    /// out of data — so a round-trip assertion passes with or without the bound
    /// while the oversized `Vec::with_capacity` still happened. The reserve is
    /// not observable from outside, so the bound itself is what gets pinned.
    #[test]
    fn a_count_is_bounded_by_what_the_remaining_bytes_could_describe() {
        // 24 bytes left, elements costing 8 each: 3 fit, 4 cannot.
        let bytes = |n: u64| {
            let mut v = n.to_le_bytes().to_vec();
            v.extend_from_slice(&[0u8; 24]);
            v
        };
        assert_eq!(Reader::new(&bytes(3)).count(8), Some(3), "3 × 8 = 24, fits");
        assert_eq!(Reader::new(&bytes(4)).count(8), None, "4 × 8 = 32, cannot");
        // The old bound compared the count against the BYTES remaining, so 24
        // elements passed however large each one is.
        assert_eq!(Reader::new(&bytes(24)).count(8), None, "the byte-cap bug");
        // No overflow panic on a hostile count, and no wrap into a small number.
        assert_eq!(Reader::new(&bytes(u64::MAX)).count(8), None, "saturates");
    }

    /// The floors `count` divides by must be the encoder's ACTUAL minimum. Too
    /// high silently rejects a legitimately dense entry as corrupt (rebuilt and
    /// rewritten every launch); too low weakens the bound it exists to provide.
    /// Measured against the encoder, so a field added to either record moves the
    /// floor here rather than leaving a hand-copied number behind.
    #[test]
    fn the_minimum_element_sizes_match_the_encoder() {
        let base = encode(&DiffData::with_max_chars(vec![].into(), vec![], 0)).len();
        let one_line = encode(&DiffData::with_max_chars(
            vec![line("", LineKind::Context, 0, 0)].into(),
            vec![],
            0,
        ))
        .len();
        assert_eq!(one_line - base, LINE_MIN_BYTES, "line floor");

        let one_file = encode(&DiffData::with_max_chars(
            vec![].into(),
            vec![crate::test_repo::file_entry("", None)],
            0,
        ))
        .len();
        assert_eq!(one_file - base, FILE_MIN_BYTES, "file floor");
    }

    /// The bound must still admit a legitimately dense entry, or a real diff
    /// would be rejected as corrupt and rebuilt on every launch. Empty-text
    /// context lines are the densest a diff gets: nothing but the fixed fields.
    #[test]
    fn the_count_bound_admits_a_real_dense_diff() {
        let lines: DiffLines = (0..500)
            .map(|_| line("", LineKind::Context, 1, 1))
            .collect::<Vec<_>>()
            .into();
        let data = DiffData::with_max_chars(lines, vec![], 0);
        assert_eq!(decode(&encode(&data)).expect("decodes").lines.len(), 500);

        // And the file side, whose minimum is larger (two paths plus two
        // optional-path tags).
        let files: Vec<FileEntry> = (0..200)
            .map(|_| crate::test_repo::file_entry("", None))
            .collect();
        let data = DiffData::with_max_chars(vec![].into(), files, 0);
        assert_eq!(decode(&encode(&data)).expect("decodes").files.len(), 200);
    }

    /// The on-disk width of every integer is fixed by the format, never by the
    /// host's `usize`. A store on a shared home read by the other word size would
    /// otherwise decode as corrupt, so every entry is deleted and rebuilt every
    /// launch — a silent, permanent cache miss rather than a visible failure.
    #[test]
    fn the_format_uses_no_native_width_integers() {
        let src = include_str!("diff_store.rs");
        let codec = &src[..src.find("pub struct StoreContext").expect("codec section")];
        assert!(
            !codec.contains("usize::to_le_bytes") && !codec.contains("usize::from_le_bytes"),
            "the codec must not encode a native-width usize"
        );
    }

    use crate::test_repo::{commit_file, temp_repo, write_attributes};
    // The shared baseline, not a copy of it: these are the key-derivation tests, so a
    // silently diverged `show_stats`/`detect_renames` here would assert about a key no
    // other suite builds.
    use crate::tests::probe_settings as settings;

    fn key_for(
        repo: &git2::Repository,
        oid: git2::Oid,
        paths: &[&str],
        s: DiffSettings,
    ) -> git2::Oid {
        let owned: Vec<String> = paths.iter().map(|p| (*p).to_string()).collect();
        entry_key(
            &StoreContext::of(repo).expect("hashable"),
            0,
            DiffSource::Commit(oid),
            &owned,
            s,
        )
        .expect("a real commit is persistable")
    }

    /// LOAD-BEARING. `DiffCacheKey` omits the pathspec, which is sound in memory —
    /// the scope is fixed for a run — and unsound on disk, where `gitkay` and
    /// `gitkay -- sub/` are separate runs producing different diffs for one oid.
    /// Without the pathspec in the key this is a HIT serving the wrong content.
    #[test]
    fn the_pathspec_is_part_of_the_key() {
        let (_d, repo) = temp_repo();
        let oid = commit_file(&repo, "a.txt", "one\n", "c");
        assert_ne!(
            key_for(&repo, oid, &[], settings()),
            key_for(&repo, oid, &["sub"], settings()),
            "an unscoped run must not be served a scoped entry"
        );
    }

    /// LOAD-BEARING. Verified by experiment before it was a test: libgit2 resolves
    /// `.gitattributes` from the working tree even for a tree-to-tree diff, so
    /// `-diff` turns a patch body into a binary marker for a commit nobody touched
    /// (measured: 4 patch lines against 2). Without `attrs_id` this is a HIT
    /// serving a patch body that no longer exists.
    #[test]
    fn the_attribute_sources_are_part_of_the_key() {
        let (_d, repo) = temp_repo();
        let oid = commit_file(&repo, "a.oml", "<x/>\n", "c");
        let before = key_for(&repo, oid, &[], settings());
        write_attributes(&repo, "*.oml -diff\n");
        let after = key_for(&repo, oid, &[], settings());
        assert_ne!(before, after, "a changed .gitattributes must miss");
    }

    /// LOAD-BEARING. The driver command is not a key `config_id`'s explicit list
    /// can name — driver names are unbounded — so it takes a second pass over the
    /// config. Without it, editing `diff.<name>.textconv` serves entries built
    /// under the OLD command forever: the same stale-hit failure `attrs_id` closes
    /// on the attributes side, arriving through config instead.
    #[test]
    fn a_changed_driver_command_is_part_of_the_key() {
        use crate::test_repo::set_config;
        let (_d, repo) = temp_repo();
        let oid = commit_file(&repo, "a.zip", "one\n", "c");
        write_attributes(&repo, "*.zip diff=gktest\n");
        set_config(&repo, "diff.gktest.textconv", "old-command");
        let before = key_for(&repo, oid, &[], settings());
        set_config(&repo, "diff.gktest.textconv", "new-command");
        assert_ne!(
            before,
            key_for(&repo, oid, &[], settings()),
            "a changed driver command must miss"
        );
        // `cachetextconv` decides whether the conversion is even read from a cache,
        // and `binary` has always changed a diff (libgit2 honours it) while
        // `config_id` missed it — both ride the same pass.
        let before = key_for(&repo, oid, &[], settings());
        set_config(&repo, "diff.gktest.cachetextconv", "true");
        let after = key_for(&repo, oid, &[], settings());
        assert_ne!(before, after, "cachetextconv is part of the key");
        set_config(&repo, "diff.gktest.binary", "true");
        let after = key_for(&repo, oid, &[], settings());
        assert_ne!(before, after, "so is binary");
        // And so are the two keys libgit2 reads in the same function as `binary`:
        // `diff.<driver>.xfuncname` / `.funcname` are the regexes whose match it
        // prints as the function context after `@@`, so editing either rewrites every
        // hunk header of every file the driver applies to.
        for key in ["xfuncname", "funcname"] {
            let before = key_for(&repo, oid, &[], settings());
            set_config(&repo, &format!("diff.gktest.{key}"), "^\\s*def\\s");
            assert_ne!(
                before,
                key_for(&repo, oid, &[], settings()),
                "{key} changes the hunk headers, so it must move the key"
            );
        }
    }

    /// A `DiffSettings` field left out of `entry_key` is a stale hit; the
    /// exhaustive destructure is what makes forgetting one a compile error, and
    /// this pins the one added most recently.
    #[test]
    fn the_textconv_setting_is_part_of_the_key() {
        let (_d, repo) = temp_repo();
        let oid = commit_file(&repo, "a.zip", "one\n", "c");
        let on = DiffSettings {
            textconv: true,
            ..settings()
        };
        assert_ne!(
            key_for(&repo, oid, &[], settings()),
            key_for(&repo, oid, &[], on)
        );
    }

    /// LOAD-BEARING. Two repos, same commit oid, different attributes. Beyond
    /// attributes the diff also depends on repo config (`diff.renameLimit` was
    /// measured changing a fixed oid's file count from 4 to 6), and that
    /// enumeration has been wrong twice — so the repo itself is in the key.
    #[test]
    fn two_repos_do_not_share_an_entry() {
        let (_d1, a) = temp_repo();
        let (_d2, b) = temp_repo();
        let oid = commit_file(&a, "a.txt", "one\n", "c");
        assert_ne!(
            entry_key(
                &StoreContext::of(&a).expect("hashable"),
                0,
                DiffSource::Commit(oid),
                &[],
                settings()
            ),
            entry_key(
                &StoreContext::of(&b).expect("hashable"),
                0,
                DiffSource::Commit(oid),
                &[],
                settings()
            ),
            "one repo's entry must never be served to another"
        );
    }

    /// Every `DiffSettings` field shapes the diff, so every one must shape the key.
    /// The encoder destructures the struct exhaustively so a field added later is a
    /// compile error; this is what makes that destructuring visibly load-bearing.
    #[test]
    fn every_diff_setting_changes_the_key() {
        let (_d, repo) = temp_repo();
        let oid = commit_file(&repo, "a.txt", "one\n", "c");
        let base = key_for(&repo, oid, &[], settings());
        // Named rather than `{v:?}`: `DiffSettings` is `Copy` and deliberately
        // has no `Debug`, and a failure needs to say WHICH field stopped moving
        // the key.
        let variants = [
            (
                "context",
                DiffSettings {
                    context: 9,
                    ..settings()
                },
            ),
            (
                "ignore_ws",
                DiffSettings {
                    ignore_ws: true,
                    ..settings()
                },
            ),
            (
                "ignore_blank_lines",
                DiffSettings {
                    ignore_blank_lines: true,
                    ..settings()
                },
            ),
            (
                "show_stats",
                DiffSettings {
                    show_stats: false,
                    ..settings()
                },
            ),
            (
                "detect_renames",
                DiffSettings {
                    detect_renames: false,
                    ..settings()
                },
            ),
            (
                "detect_copies",
                DiffSettings {
                    detect_copies: true,
                    ..settings()
                },
            ),
            (
                "hide_deleted",
                DiffSettings {
                    hide_deleted: true,
                    ..settings()
                },
            ),
        ];
        for (name, v) in variants {
            assert_ne!(
                base,
                key_for(&repo, oid, &[], v),
                "{name} left the key alone"
            );
        }
    }

    /// LOAD-BEARING, and the hole the repo path did NOT close. `detect_similar`
    /// sets only `renames`/`copies` and leaves `rename_limit`, the thresholds and
    /// the rest of `DiffFindOptions` unset, so libgit2 fills them from repo config
    /// — `diff.renameLimit=1` was measured turning a fixed oid's 4 changed files
    /// into 6. The repo path separates DIFFERENT repos; it says nothing about one
    /// repo whose own config moved.
    #[test]
    fn the_repo_config_is_part_of_the_key() {
        let (_d, repo) = temp_repo();
        let oid = commit_file(&repo, "a.txt", "one\n", "c");
        let before = key_for(&repo, oid, &[], settings());
        repo.config()
            .unwrap()
            .set_i32("diff.renameLimit", 1)
            .unwrap();
        assert_ne!(
            before,
            key_for(&repo, oid, &[], settings()),
            "a changed diff.renameLimit must miss"
        );
    }

    /// LOAD-BEARING. `VERSION` guards the byte LAYOUT; it cannot see a change to
    /// what the diff BUILDER emits — header lines, the stat block, how a bodyless
    /// or binary file renders, how `max_chars` is counted. None of those touch the
    /// codec, so nothing would prompt a bump, `decode` would keep accepting the
    /// old bytes, and an upgraded gitkay would render the previous version's diff
    /// for every stored commit until the budget evicted it.
    #[test]
    fn the_gitkay_version_is_part_of_the_key() {
        let (_d, repo) = temp_repo();
        assert_ne!(
            context_digest(&repo, env!("CARGO_PKG_VERSION")),
            context_digest(&repo, "some-other-gitkay-version"),
            "a different build must not be served this build's entries"
        );
    }

    /// libgit2 falls back to `$XDG_CONFIG_HOME/git/attributes` when
    /// `core.attributesFile` is unset, so an attributes file the user never
    /// pointed git at still changes every diff — and leaving it out is a HIT
    /// serving a patch body that no longer exists. The fallback is a default, not
    /// an addition: a set `core.attributesFile` replaces it.
    #[test]
    fn the_global_attributes_file_falls_back_to_xdg() {
        let xdg = Path::new("/xdg");
        assert_eq!(
            global_attr_file(None, Some(xdg)),
            Some(PathBuf::from("/xdg/git/attributes")),
            "unset: XDG is the default"
        );
        assert_eq!(
            global_attr_file(Some(PathBuf::from("/set/attrs")), Some(xdg)),
            Some(PathBuf::from("/set/attrs")),
            "set: replaces the default, never read alongside it"
        );
        assert_eq!(global_attr_file(None, None), None, "no home, no file");
    }

    /// And the resolved file's CONTENTS reach the fingerprint.
    #[test]
    fn the_global_attributes_contents_reach_the_fingerprint() {
        let (_d, repo) = temp_repo();
        let home = tempfile::tempdir().unwrap();
        let attrs = home.path().join("attributes");
        std::fs::write(&attrs, "*.oml -diff\n").unwrap();
        repo.config()
            .unwrap()
            .set_str("core.attributesFile", attrs.to_str().unwrap())
            .unwrap();

        let before = attrs_id(&repo, None);
        std::fs::write(&attrs, "*.oml diff\n").unwrap();
        assert_ne!(before, attrs_id(&repo, None), "its contents are counted");
    }

    /// LOAD-BEARING, and only demonstrable in a LINKED WORKTREE: everywhere else
    /// `commondir() == path()`, so the two are indistinguishable and a test over
    /// an ordinary repo cannot catch the difference (an earlier version of this
    /// test asserted that equality as a "control" and was therefore no guard at
    /// all). git reads `info/attributes` from the common dir, so keying off the
    /// per-worktree gitdir leaves this input permanently empty in a worktree and a
    /// change to the real file never misses.
    #[test]
    fn info_attributes_is_read_from_the_common_dir() {
        let (dir, repo) = temp_repo();
        commit_file(&repo, "a.txt", "one\n", "c");
        let wt_path = dir.path().join("linked");
        let wt = repo.worktree("linked", &wt_path, None).expect("worktree");
        let linked = git2::Repository::open_from_worktree(&wt).expect("open worktree");
        // A fresh handle rebuilds its config from the machine's own files; this
        // one has to inherit what `temp_repo` set up, `attrs_id` being a function
        // of `core.attributesFile` among other things.
        crate::test_repo::confine_config_to_the_repo(&linked);
        assert_ne!(
            linked.commondir(),
            linked.path(),
            "control: a linked worktree's gitdir differs from its common dir"
        );

        let before = attrs_id(&linked, None);
        let info = linked.commondir().join("info");
        std::fs::create_dir_all(&info).unwrap();
        std::fs::write(info.join("attributes"), "*.oml -diff\n").unwrap();
        assert_ne!(
            before,
            attrs_id(&linked, None),
            "the common dir's info/attributes must be counted"
        );
    }

    /// A store that cannot identify its repo must DISABLE itself, not fall back
    /// to a shared constant. An all-zero context is identical for every
    /// repository, so failing open serves one repo's entries to another — the one
    /// outcome `two_repos_do_not_share_an_entry` declares must never happen.
    #[test]
    fn a_context_that_cannot_be_hashed_disables_the_store() {
        assert!(
            context_digest_from(&[], |_| Err(git2::Error::from_str("no odb"))).is_none(),
            "no digest rather than a zero one shared by every repo"
        );
    }

    /// Only a real commit is persistable. The working-tree rows change content
    /// under a fixed sentinel oid; the range row's key would move with HEAD,
    /// accruing one entry per HEAD position for no reuse.
    #[test]
    fn only_a_real_commit_gets_a_key() {
        let (_d, repo) = temp_repo();
        let ctx = StoreContext::of(&repo).expect("hashable");
        assert!(entry_key(&ctx, 0, DiffSource::Uncommitted, &[], settings()).is_none());
        assert!(entry_key(&ctx, 0, DiffSource::Staged, &[], settings()).is_none());
        let oid = commit_file(&repo, "a.txt", "one\n", "c");
        assert!(entry_key(&ctx, 0, DiffSource::Commit(oid), &[], settings()).is_some());
    }

    /// An opened store reads the app's cells, not copies taken at open: a threshold
    /// or a fingerprint written later — or before the store existed — is the one it
    /// uses.
    #[test]
    fn a_store_reads_the_cells_it_was_opened_with() {
        let (_d, repo) = temp_repo();
        let (min_build, drivers) = (Arc::new(AtomicU64::new(5)), Arc::new(AtomicU64::new(0)));
        let (_dir, store) = temp_store(&repo);
        let store = store.sharing(Arc::clone(&min_build), Arc::clone(&drivers));
        assert_eq!(store.min_build(), Duration::from_millis(5));
        min_build.store(7_000, Ordering::Relaxed);
        drivers.store(42, Ordering::Relaxed);
        assert_eq!(store.min_build(), Duration::from_secs(7));
        assert_eq!(store.drivers(), 42);
    }

    pub fn temp_store(repo: &git2::Repository) -> (tempfile::TempDir, DiffStore) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = DiffStore::at(
            dir.path().to_path_buf(),
            StoreContext::of(repo).expect("hashable"),
            std::time::Duration::ZERO,
        );
        (dir, store)
    }

    fn scope_of(oid: git2::Oid) -> RowScope {
        RowScope::new(DiffSource::Commit(oid))
    }

    /// The store's one entry, for the tests that need to reach in and break it.
    fn only_entry(store: &DiffStore) -> std::path::PathBuf {
        std::fs::read_dir(store.root())
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .next()
            .expect("one entry")
    }

    /// End-to-end rather than fixture-based: store what `get_diff_data` actually
    /// produced over a real repo, load it back, and compare field by field. This
    /// exercises the codec against real data instead of against an idea of it.
    #[test]
    fn a_real_diff_survives_store_and_load() {
        let (_d, repo) = temp_repo();
        commit_file(&repo, "a.rs", "fn main() {}\n", "one");
        let oid = commit_file(&repo, "a.rs", "fn main() {\n    todo!()\n}\n", "two");
        let (_t, store) = temp_store(&repo);

        let built = crate::diff::get_diff_data(&repo, &scope_of(oid), settings(), BuildEnv::NONE);
        assert!(!built.lines.is_empty(), "control: the diff is not empty");

        store.save(&scope_of(oid), settings(), &built);
        let back = store.load(&scope_of(oid), settings()).expect("hit");

        assert_eq!(back.max_chars, built.max_chars);
        assert_eq!(back.lines.len(), built.lines.len());
        for (a, b) in back.lines.iter().zip(built.lines.iter()) {
            assert_eq!(
                (&a.text, a.kind, a.old_lineno, a.new_lineno),
                (&b.text, b.kind, b.old_lineno, b.new_lineno)
            );
        }
        assert_eq!(back.files.len(), built.files.len());
        for (a, b) in back.files.iter().zip(built.files.iter()) {
            assert_eq!(a.path, b.path);
            assert_eq!(a.path_bytes, b.path_bytes);
            assert_eq!(a.old_path_bytes, b.old_path_bytes);
            assert_eq!(a.status, b.status);
            assert_eq!(a.new_blob, b.new_blob);
            assert_eq!((a.additions, a.deletions), (b.additions, b.deletions));
            assert_eq!(a.diff_line_idx, b.diff_line_idx);
        }
    }

    /// `load_stats` reads less of the entry than `load` does, and the whole point is
    /// that the commit-list column cannot tell — a hit that answered differently
    /// depending on which one asked would put the column permanently at odds with the
    /// pane beside it, under a key `StatsLedger::diff_built` believes is stronger than its
    /// own rule.
    ///
    /// Over a diff with several files and both kinds of change, so the sums are not
    /// trivially equal by being zero.
    #[test]
    fn load_stats_says_what_a_full_load_would() {
        use crate::test_repo::{commit_index, stage, write_file};
        let (_d, repo) = temp_repo();
        commit_file(&repo, "a.rs", "one\ntwo\nthree\n", "base");
        commit_file(&repo, "b.rs", "keep\n", "add b");
        write_file(&repo, "a.rs", "one\nTWO\n");
        stage(&repo, "a.rs");
        write_file(&repo, "c.rs", "new\nfile\n");
        stage(&repo, "c.rs");
        let oid = {
            let mut index = repo.index().unwrap();
            commit_index(&repo, &mut index, "edit and add")
        };
        let (_t, store) = temp_store(&repo);

        let built = crate::diff::get_diff_data(&repo, &scope_of(oid), settings(), BuildEnv::NONE);
        assert!(built.files.len() > 1, "control: several files");
        store.save(&scope_of(oid), settings(), &built);

        let full = store.load(&scope_of(oid), settings()).expect("hit");
        let quick = store.load_stats(&scope_of(oid), settings()).expect("hit");
        assert_eq!(quick, crate::diff::stats_from_data(&full));
        assert_eq!(quick, crate::diff::stats_from_data(&built));
        assert!(
            matches!(quick.lines, crate::diff::LineStats::Counted(a, d) if a > 0 && d > 0),
            "control: both sides are non-zero, so agreement is not vacuous: {quick:?}"
        );
    }

    /// A rename carries `old_path` and a `Renamed` status; a bodyless file carries
    /// `diff_line_idx: None`. Both occur in real diffs and both are pure structure,
    /// which is exactly what a codec can lose silently.
    #[test]
    fn a_rename_and_a_bodyless_file_survive() {
        use crate::test_repo::{commit_rename, rename_file};
        let (_d, repo) = temp_repo();
        commit_file(&repo, "old.txt", "a\nb\nc\n", "one");
        rename_file(&repo, "old.txt", "new.txt");
        let oid = commit_rename(&repo, "old.txt", "new.txt", "rename");
        let (_t, store) = temp_store(&repo);

        let built = crate::diff::get_diff_data(&repo, &scope_of(oid), settings(), BuildEnv::NONE);
        store.save(&scope_of(oid), settings(), &built);
        let back = store.load(&scope_of(oid), settings()).expect("hit");

        let renamed = back.files.iter().find(|f| f.status == git2::Delta::Renamed);
        let paths: Vec<&str> = back.files.iter().map(|f| f.path.as_str()).collect();
        assert!(renamed.is_some(), "the rename survived: {paths:?}");
        assert_eq!(renamed.unwrap().old_path.as_deref(), Some("old.txt"));
    }

    /// A miss is a miss, not an error and not a panic.
    #[test]
    fn an_absent_entry_is_a_miss() {
        let (_d, repo) = temp_repo();
        let oid = commit_file(&repo, "a.txt", "one\n", "c");
        let (_t, store) = temp_store(&repo);
        assert!(store.load(&scope_of(oid), settings()).is_none());
    }

    /// A garbled entry is a miss AND is deleted, so a permanently unreadable file
    /// cannot sit there failing every future lookup.
    #[test]
    fn a_corrupt_entry_is_a_miss_and_is_removed() {
        let (_d, repo) = temp_repo();
        let oid = commit_file(&repo, "a.txt", "one\n", "c");
        let (_t, store) = temp_store(&repo);
        let built = crate::diff::get_diff_data(&repo, &scope_of(oid), settings(), BuildEnv::NONE);
        store.save(&scope_of(oid), settings(), &built);

        let entry = only_entry(&store);
        std::fs::write(&entry, b"garbage").unwrap();

        assert!(store.load(&scope_of(oid), settings()).is_none(), "miss");
        assert!(!entry.exists(), "and the bad file is gone");
    }

    /// The cheap check, on the shape that motivated the cap: a diff whose LINE COUNT
    /// alone puts it past the budget must be refused before `encode` is called, since
    /// encoding it is the multi-second, multi-gigabyte part.
    ///
    /// The figures are the measured ones — a 76.5M-line diff over 23 files — against
    /// a large-but-ordinary diff that must still be stored.
    #[test]
    fn a_diff_too_large_to_keep_is_refused_from_its_line_count_alone() {
        assert!(
            min_encoded_bytes(76_569_576, 23) > MAX_ENTRY_BYTES,
            "the measured pathological diff is refused without encoding it"
        );
        assert!(
            min_encoded_bytes(50_000, 300) <= MAX_ENTRY_BYTES,
            "a large but ordinary diff is still worth keeping"
        );
    }

    /// The exact check, on the shape the floor cannot see: few lines, each enormous.
    /// Without it a minified bundle's diff writes an entry that survives the prune
    /// only by evicting most of the store.
    #[test]
    fn an_entry_over_the_cap_is_not_written_even_when_its_line_count_is_small() {
        let (_d, repo) = temp_repo();
        let oid = commit_file(&repo, "a.txt", "one\n", "c");
        let (_t, store) = temp_store(&repo);

        // 100 lines of 400KB: ~40MB encoded, past the cap, while the line-count floor
        // sees under 2KB — so this reaches the check after `encode`, not before it.
        let lines: Vec<DiffLine> = (0..100)
            .map(|_| line(&"x".repeat(400 * 1024), LineKind::Context, 1, 1))
            .collect();
        assert!(
            min_encoded_bytes(lines.len(), 0) <= MAX_ENTRY_BYTES,
            "control: the cheap check lets this through"
        );
        store.save(&scope_of(oid), settings(), &DiffData::new(lines, vec![]));

        assert_eq!(
            std::fs::read_dir(store.root()).map_or(0, Iterator::count),
            0,
            "nothing written, temp file included"
        );
    }

    /// Never persist a row whose content is not pinned by its key.
    #[test]
    fn a_virtual_row_is_never_written() {
        let (_d, repo) = temp_repo();
        commit_file(&repo, "a.txt", "one\n", "c");
        let (_t, store) = temp_store(&repo);
        let data = DiffData::with_max_chars(vec![].into(), vec![], 0);
        for source in [DiffSource::Uncommitted, DiffSource::Staged] {
            store.save(&RowScope::new(source), settings(), &data);
        }
        assert_eq!(
            std::fs::read_dir(store.root()).map_or(0, Iterator::count),
            0
        );
    }

    /// The mtime touch is bookkeeping for the pruner, so a failure must not lose
    /// the hit. Simulated with a read-only file: `std::fs::read` still succeeds
    /// while opening it for write (which `futimens` needs) does not — the same
    /// shape as a read-only mount.
    #[test]
    fn a_read_whose_touch_fails_still_returns_the_entry() {
        use std::os::unix::fs::PermissionsExt;
        let (_d, repo) = temp_repo();
        let oid = commit_file(&repo, "a.txt", "one\n", "c");
        let (_t, store) = temp_store(&repo);
        let built = crate::diff::get_diff_data(&repo, &scope_of(oid), settings(), BuildEnv::NONE);
        store.save(&scope_of(oid), settings(), &built);

        let entry = only_entry(&store);
        std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o444)).unwrap();

        assert!(
            store.load(&scope_of(oid), settings()).is_some(),
            "a failed touch must not cost us the hit"
        );
        assert!(entry.exists(), "and must not be mistaken for corruption");
    }

    /// The write leaves no temp file behind on the success path.
    #[test]
    fn a_successful_write_leaves_only_the_entry() {
        let (_d, repo) = temp_repo();
        let oid = commit_file(&repo, "a.txt", "one\n", "c");
        let (_t, store) = temp_store(&repo);
        store.save(
            &scope_of(oid),
            settings(),
            &DiffData::with_max_chars(vec![].into(), vec![], 0),
        );
        let names: Vec<String> = std::fs::read_dir(store.root())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 1, "{names:?}");
        assert!(!names[0].contains(".tmp."), "{names:?}");
    }

    /// Write `bytes` bytes to `name` and backdate it by `age_secs`.
    fn aged_file(dir: &Path, name: &str, bytes: usize, age_secs: u64) {
        let path = dir.join(name);
        std::fs::write(&path, vec![b'x'; bytes]).unwrap();
        let when = std::time::SystemTime::now() - std::time::Duration::from_secs(age_secs);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(when))
            .unwrap();
    }

    /// Over budget, oldest goes first and the newest survives. "Oldest" is by
    /// mtime, which `load` bumps on every hit, so it means least-recently-used.
    #[test]
    fn the_pruner_evicts_oldest_first_until_under_budget() {
        let dir = tempfile::tempdir().unwrap();
        aged_file(dir.path(), "aaaa", 400, 300);
        aged_file(dir.path(), "bbbb", 400, 200);
        aged_file(dir.path(), "cccc", 400, 100);

        prune(dir.path(), 900);

        assert!(!dir.path().join("aaaa").exists(), "oldest evicted");
        assert!(dir.path().join("cccc").exists(), "newest kept");
        let total: u64 = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.metadata().unwrap().len())
            .sum();
        assert!(total <= 900, "{total} still over budget");
    }

    /// Under budget, nothing is touched at all.
    #[test]
    fn the_pruner_leaves_a_store_under_budget_alone() {
        let dir = tempfile::tempdir().unwrap();
        aged_file(dir.path(), "aaaa", 100, 300);
        aged_file(dir.path(), "bbbb", 100, 100);
        prune(dir.path(), 10_000);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    /// A crashed writer's temp file is counted by nothing and matched as no entry,
    /// so without an explicit sweep it can only be reclaimed by being outlived —
    /// which never happens while the store stays under budget. A FRESH temp belongs
    /// to a live writer: unlinking it does not hurt the writer on Unix, but the
    /// rename that follows fails with ENOENT, so a diff that cost seconds to build
    /// is silently not saved.
    #[test]
    fn the_pruner_sweeps_stale_temps_and_spares_fresh_ones() {
        let dir = tempfile::tempdir().unwrap();
        aged_file(dir.path(), "aaaa.tmp.1.0", 100, 60 * 60 * 24);
        aged_file(dir.path(), "bbbb.tmp.2.0", 100, 1);
        aged_file(dir.path(), "cccc", 100, 100);

        prune(dir.path(), u64::MAX);

        assert!(!dir.path().join("aaaa.tmp.1.0").exists(), "stale swept");
        assert!(dir.path().join("bbbb.tmp.2.0").exists(), "fresh spared");
        assert!(dir.path().join("cccc").exists(), "entry untouched");
    }

    /// A fresh temp is not an entry, so it must not be counted toward the budget or
    /// evicted as one — the budget decision is about entries.
    #[test]
    fn a_fresh_temp_is_not_budgeted_as_an_entry() {
        let dir = tempfile::tempdir().unwrap();
        aged_file(dir.path(), "bbbb.tmp.2.0", 10_000, 1);
        aged_file(dir.path(), "cccc", 100, 100);
        prune(dir.path(), 500);
        assert!(
            dir.path().join("cccc").exists(),
            "entry kept: temp not budgeted"
        );
        assert!(
            dir.path().join("bbbb.tmp.2.0").exists(),
            "fresh temp spared"
        );
    }

    /// A missing directory is the normal first-run state, not an error.
    #[test]
    fn the_pruner_tolerates_a_missing_directory() {
        let dir = tempfile::tempdir().unwrap();
        prune(&dir.path().join("nope"), 100);
    }

    /// CODEC BENCH: `encode` and `decode` over the row-memory bench's diff
    /// (`diff::tests::synthetic_rewrite_repo`, `BENCH_LINES` lines rewritten, default
    /// 900,000 — the row-memory bench's size, and the baseline's), each the median of
    /// `BENCH_REPS` (default 3), and the encoded size.
    ///
    /// ```text
    /// cargo test --release bench_store_codec -- --ignored --nocapture
    /// ```
    ///
    /// The codec functions are called directly rather than through `save`/`load`, so
    /// `MAX_ENTRY_BYTES` does not refuse an entry this size and no disk is involved.
    /// Decode goes through `decode_with` with no block cap of its own (the `u32` bound
    /// still holds): past ~880,000 lines the text block exceeds one chunk, which
    /// `decode` refuses, so `decode` itself could not be timed at the baseline size.
    /// The cost of that is one extra chunk per decode — the first sealed full, the rest
    /// copied into a second, reserved whole — which an entry `save` writes never has.
    #[test]
    #[ignore = "a benchmark; see the doc comment for how to run it"]
    fn bench_store_codec() {
        use crate::diff::{DiffSource, RowScope, get_diff_data};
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

        let (_d, repo, oid) = crate::diff::tests::synthetic_rewrite_repo(lines);
        let data = get_diff_data(
            &repo,
            &RowScope::new(DiffSource::Commit(oid)),
            settings(),
            BuildEnv::of(None),
        );
        let rows = data.lines.len();

        let mut encodes = Vec::with_capacity(reps);
        let mut bytes = Vec::new();
        for _ in 0..reps {
            let t = Instant::now();
            bytes = encode(&data);
            encodes.push(t.elapsed());
        }
        let mut decodes = Vec::with_capacity(reps);
        for _ in 0..reps {
            let t = Instant::now();
            let back = decode_with(&bytes, u32::MAX as usize).expect("decodes");
            decodes.push(t.elapsed());
            assert_eq!(back.lines.len(), rows, "the round trip keeps every row");
        }
        encodes.sort_unstable();
        decodes.sort_unstable();

        println!("store rows: {rows} ({lines} lines rewritten)");
        println!(
            "store encode: {:?} (median of {reps})",
            encodes[encodes.len() / 2]
        );
        println!(
            "store decode: {:?} (median of {reps})",
            decodes[decodes.len() / 2]
        );
        println!(
            "store bytes: {} ({} B/row)",
            bytes.len(),
            bytes.len().checked_div(rows).unwrap_or(0)
        );
    }
}
