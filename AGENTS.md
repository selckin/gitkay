# gitkay

Native Wayland git history viewer — gitk, but okay. Built with Rust + egui.

This is the agent guide for the repo (`CLAUDE.md` is a symlink to it), and the
only file loaded into an agent's context automatically. When a change affects
documented behavior or architecture, update it in the same change. Edit and
`git add` **`AGENTS.md`** — staging `CLAUDE.md` records an unchanged symlink and
silently drops the change.

**This file and `GLOSSARY.md` are the only tracked prose in the repo.**
`GLOSSARY.md` names the domain's parts and nothing else: no invariants, no
implementation, no decisions. Those live here, beside what they govern; a rejected
approach is recorded as an invariant in the section it belongs to, not as a separate
decision record. Three subsystems — the
startup path and its two work pools, textconv, and the write layer — had companion
deep dives that went with them, and what survived is here: the invariants, without
the measurements and the tried-and-failed approaches that justified them. So a
claim below that reads like it is summarising something is not, and there is
nothing to go and check it against — **if you need the reasoning, it is in the code
and its comments, and if you change an invariant, restate it here rather than
assuming a longer version exists elsewhere.**

`.git/info/exclude` excludes `/docs/*`, so anything you write under `docs/` —
specs, plans, notes — stays untracked. Don't `git add -f` it. Note the exclude
uses `/docs/*`, not `/docs/`: git does not descend into an excluded *directory*,
so a negation under one silently never applies, which is what the rule was
originally shaped around. And `.git/info/exclude` is per-clone, so the rule itself
does not travel.

## Build / Test / Run

```sh
./build.sh                        # pre-push gate: fmt (applied) + clippy --all-targets + debug build
                                  # (stricter than CI: lints test code; fails if fmt reformatted anything)
cargo build                       # debug; release: cargo build --release
cargo test                        # all tests (main/diff/config/highlight/cli/diff_cache/diff_store/word_diff modules)
cargo test test_pr_merge_pattern  # one test by name (substring match)
cargo test config::               # one module's suite
cargo clippy -- -D warnings       # CI gate: any warning fails CI — keep it clean
                                  # (clippy::pedantic + nursery are on via [lints] in Cargo.toml, minus commented allows)
cargo fmt                         # CI gate: cargo fmt --check must pass (default rustfmt, no rustfmt.toml)
RUST_LOG=gitkay=debug cargo run   # run with per-phase startup/perf timing logs
cp target/release/gitkay ~/.local/bin/   # install
```

- Binary crate, not a lib: `cargo test --lib` fails — filter by test name instead.
- `RUST_LOG`'s `/filter` suffix is a plain SUBSTRING match, not a regex: env_logger's
  `regex` feature is off (`Cargo.toml`), so `RUST_LOG='gitkay=debug/patch pass'` works
  and `…/perf: .*patch` matches nothing.
- `cargo test` takes ONE filter: `cargo test foo bar` errors out. Use `cargo test foo` or a
  module (`cargo test apply::`).
- **The two clippy gates differ and both must pass.** CI runs `cargo clippy -- -D warnings`
  (bin target only); `./build.sh` adds `--all-targets` (test target too). A lint attribute
  can satisfy one and fail the other: `#[expect(dead_code)]` on an item that is dead in the
  bin but used by its own `#[cfg(test)]` tests is *unfulfilled* under `--all-targets`. Use
  `#[allow(dead_code)]` — silent in both — and delete it when a real consumer lands.
- Editor/IDE diagnostics can lag mid-edit and report phantom errors (walls of `dead_code`, a
  bogus `E0004`). Confirm with a forced recompile before acting:
  `touch src/*.rs && cargo clippy --all-targets -- -D warnings`.
- System deps: a C compiler and `pkg-config`, nothing more — Ubuntu/Debian
  `build-essential pkg-config`, Fedora/openSUSE `gcc pkg-config`. **Not** GTK,
  graphene, OpenSSL or cmake; see **Build dependencies** under CI & Release for
  why that list (inherited from the original project) matches nothing in the tree.
- Rust deps of note: `fontdb` (system-font name → file lookup), `dirs` (XDG paths),
  `memchr` (counting the tabs `diff::wrap` has to charge four columns for, as each row
  is written and in one pass over a decoded entry's text — already in the tree under
  syntect and toml, and 10× a byte loop on the enormous single line that module exists
  for: 699µs against 7.4ms over 8.3MB),
  `serde` + `toml` (config).
- CLI: `gitkay [-C <dir>] [--all] [--combined] [--first-parent] [<rev>…] [-- <path>…]`,
  `gitkay --reflog [<ref>]`, `gitkay --follow [<rev>…] <path>` (`--follow` needs exactly
  one path). The rev-vs-path classification of positional tokens lives in `cli.rs`, as do
  `range_tokens`/`combined_range` — the single answer to "is this scope a lone `A..B`?",
  asked both by `validate` (for the usage error) and by `load_commits` (for whether to
  build the combined row), so the flag can never be accepted for a scope that then
  produces no row. Which flags *deny* the row is likewise one datum, `combined_conflict`:
  `combined_range` filters on it and `validate` names its answer in the usage error, so a
  fourth mutually-exclusive flag cannot be added to one and forgotten in the other.
  `RangeTokens::token` carries the token as typed — the label the row gets — so "which
  token is the range" is decided where it is matched, not re-derived from `revs`.
  `validate` takes the whole `Scope` because it needs
  `all`/`reflog`/`follow`/`combined` plus the revs, and four bool params would trip
  `clippy::fn_params_excessive_bools`; `main()` therefore builds the `Scope` *before*
  validating it.
  `--first-parent` restricts the walk (`Revwalk::simplify_first_parent`, set in
  `history_revwalk` so both walks get it) **and** truncates each row's drawn parents to
  the first (`commit_parents`, applied at the three sites that read parents off git2).
  Both halves are needed: an out-of-scope parent draws a continuation stub, so the walk
  alone would give every merge a dangling lane. Truncating where the parents are READ,
  rather than over the finished list, is load-bearing — the path filter resolves
  `nearest` from the lists it collects mid-walk, and `provisional_commits` pushes them
  onto its heap, so a later truncation would rewrite through parents the walk never
  yielded and traverse the whole DAG respectively. Matches
  `git log --graph --first-parent`, which draws one lane and no diagonals; note that
  `git rev-list --parents --first-parent` still *prints* both parents — the graph is
  what is being matched, not the plumbing. It composes with `--all`, a path filter,
  `--follow` and `--combined`; `validate` rejects it alongside `--reflog`, which has its
  own loader and never builds a revwalk, so the flag would be silently inert there.

## CI & Release

- CI (`.github/workflows/ci.yml`): push/PR to master → release build, tests,
  then the clippy gate above.
  **The tests run in the DEV profile, deliberately, though the build beside them
  is release.** There is no `[profile.release]` in `Cargo.toml`, so release means
  `debug-assertions = false` and `overflow-checks = false`: run the suite there
  and every `debug_assert!` is compiled out — including the two guarding
  `layout_graph`'s pipe invariants, which is exactly the regression that suite
  exists to catch — and every integer overflow in tested code wraps silently
  instead of panicking. CI ran `cargo test --release` for a while and had neither.
  The shipped configuration is still covered: `release.yml` runs the same tests
  under `--release` on both targets at tag time, as do `packaging/gitkay.spec`'s
  `%check`, `PKGBUILD`'s `check()` and `debian/rules`. Those verify the artifact;
  CI is the gate that has to hold the assertions. Note `./build.sh` runs no tests
  at all, so CI is the only place either profile's suite runs automatically.
- Release (`.github/workflows/release.yml`): **Actions ▸ Release ▸ Run workflow**
  with a version, or a hand-pushed `vMAJOR.MINOR.PATCH` tag — two entry points
  into one pipeline, which is why the version a job builds comes from the
  `version` job's outputs and never from `github.ref_name`. Either way it builds
  x86_64 + aarch64 Linux tarballs, repacks the x86_64 binary into an RPM and a
  deb, and uploads all four to the GitHub release.
  **The two repacks are `packaging/build-rpm.sh` and `packaging/build-deb.sh`,
  not the workflow.** They are still deliberately distinct from the source-build
  files (`rpmbuild` over `gitkay.spec`, `dpkg-buildpackage` over `debian/`,
  `PKGBUILD`) — a prebuilt binary wrapped in a package has no `%build`, no
  `%check` and no `BuildRequires` — but the metadata around it is **read** from
  those files rather than restated: Summary, License, URL and `%description`
  out of `packaging/gitkay.spec`, Section, Priority, Maintainer, Homepage and
  Description out of `packaging/debian/control`. So there is nothing left to
  keep in sync, and both can be run and their output inspected without pushing
  a tag, which is what a YAML heredoc could never offer.
  Neither repack gets its dependencies for free, and both used to declare
  **none**, so the package installed onto a system missing the libraries and
  failed at launch instead of at install. The deb computes `Depends` with
  `dpkg-shlibdeps` off the actual ELF and **dies** rather than shipping an
  empty one; the RPM leaves rpm's auto-requires on (no `AutoReq: no`), whose
  SONAME requires resolve on any target distro.
  **Reading the ELF is not enough, and that half was once missing from all four
  packaging files.** winit/glutin/wayland-sys **dlopen** everything
  windowing-related, so the binary's `NEEDED` entries are just glibc and libgcc
  — `dpkg-shlibdeps` and rpm's auto-requires both compute a dependency list
  that omits Wayland, EGL and xkbcommon entirely, and the package installs
  cleanly on a minimal desktop and aborts at launch on
  `dlopen("libxkbcommon.so.0")`. That is the same failure the paragraph above
  describes, arriving by a route neither generator can see, so the sonames the
  binary actually names (`strings target/release/gitkay`) are stated by hand —
  and now in **two** places rather than four, the repack scripts having become
  readers of `packaging/gitkay.spec` and `packaging/debian/control` instead of
  second copies of them. An empty result from that reading is a **refusal**, not
  a package with fewer dependencies: it means the parser stopped early, and the
  package it would produce is precisely the one that installs and then aborts.
  Wayland + EGL +
  xkbcommon are `Depends`/`Requires`; the X11 set is the fallback backend and is
  `Recommends`, so a Wayland-only system is not made to pull it in. So is
  `libfontconfig.so.1`, which egui 0.37's `system_fonts` (eframe default, via
  `fontique`) dlopens to fill glyphs the configured fonts lack — without it the
  fallback finds nothing and every other glyph renders as before. The two
  lists cannot be collapsed into one, which is why this is two and not one: the
  rpm side states **sonames**, not package names — those differ per distro
  (`libwayland-client` on Fedora, `libwayland-client0` on openSUSE) while every
  rpm distro's auto-PROVIDES emits the soname — and hardcodes the `()(64bit)`
  suffix, which is part of the provide's name on a 64-bit build and has no macro
  that renders both widths correctly.
- **Versioning: this fork numbers from 0.0.1, below the original project's 1.x
  line.** The version lives in five places that must move together —
  `Cargo.toml`, `Cargo.lock`, `packaging/gitkay.spec`, `packaging/PKGBUILD`,
  `packaging/debian/changelog`. **Never edit them by hand:**
  `./packaging/set-version.sh <version>` rewrites all five (and generates both
  changelog entries from the commit subjects since the previous tag, so the two
  formats cannot tell different stories). **The release workflow's dispatch path
  runs that script itself**, commits what it wrote and pushes it, so cutting a
  release is one button and the bump cannot be the step that was forgotten;
  running the script by hand, committing and tagging is still supported and is
  what the tag trigger is for. `Cargo.lock` is
  in that list because it pins `gitkay`'s own version: bump `Cargo.toml` alone
  and every `--locked` build fails, which is why "just `sed` it in CI" does not
  work. It is also the reason the `version` job carries a toolchain and a
  `cargo fetch` that no other step there needs: `Cargo.lock` is rewritten by
  `cargo update -p gitkay --offline`, and offline resolution reads the registry
  INDEX cache — empty on a fresh runner, so the resolve fails on the first
  dependency and the dispatch dies before anything builds. `ci.yml` never meets
  this because it caches `~/.cargo/registry`. The toolchain is pinned there like
  the build jobs' rather than inherited from the image, since the lock file that
  job writes is the one they then have to accept under `--locked`.
  The release workflow derives the .rpm/.deb version from the **tag**, so the
  committed sites drifting from it is silent — v0.0.1–v0.0.4 all shipped a
  binary reporting `gitkay 1.2.0`. The `version` job is what makes it loud:
  it runs `set-version.sh --check` against the version it resolved, and every
  other job needs it, so a mismatched tag fails in seconds rather than producing
  a bad release. One script owns both directions, so "where the version lives"
  cannot be listed correctly in one place and wrongly in the other.
  **The dispatch path closes that gap from the other side rather than checking
  it faster**: it bumps before it builds, so there is no hand step left to skip.
  It runs on the **default branch and nowhere else** — read off the repository
  rather than named in the file, so a rename cannot leave the guard pointing at
  a branch that is gone. Two things rest on that. The run ends by pushing a
  commit and tagging it, so a side branch would publish a version built from
  unreviewed work; and `workflow_dispatch` takes the WORKFLOW FILE from the ref
  it was started on, so without the guard the dispatch is itself the way around
  whatever the default branch requires.
  **Nothing is written until every build has passed** — not the tag, and not
  the bump commit either. The `version` job COMPUTES the bump and emits it as a
  patch artifact; every job that builds checks out the pre-bump sha and applies
  that patch (`.github/actions/apply-version-bump`, one composite action rather
  than a copy per job — a job added later that forgot it would build the version
  the release is moving off, and that ships rather than failing); the `release`
  job applies it once more, commits, pushes the branch and only then creates the
  tag with `gh release create --target`. So a
  failure anywhere leaves the repository exactly as it was — no commit to
  revert, no tag to delete, and re-dispatching is simply the same run again.
  Three consequences worth knowing. The patch is generated **once** and handed
  on verbatim, because each job re-running `set-version.sh` would stamp its
  changelog entries with its own `date -R` and the tree that compiled would not
  be the tree that gets committed; the two are instead reconstructed
  independently and tied together by both running `--check` against the same
  version, and they were verified byte-identical (one git tree hash) when this
  landed. The push is **not forced**: a branch that moved mid-build means the
  artifacts describe a tree that is no longer its tip, so the push is refused
  and the answer is to re-dispatch. And the whole write half now lives in one
  job, so the jobs that compile third-party build scripts hold no credentials
  at all — `contents: write` and a persisted token exist only in `release`.
  A tree that ALREADY says the requested version is not an error: there is no
  patch, nothing is committed, and the release job simply tags that sha. That
  is what the hand flow leaves behind (`set-version.sh`, commit, no tag), so
  dispatching after a manual bump releases what is on the branch.
  The drift is not only cosmetic — `CARGO_PKG_VERSION` is folded into
  `StoreContext` (`diff_store.rs`) precisely so a release invalidates the
  persistent diff store, and a version that never moves leaves that lever dead
  while the diff builder's output changes underneath it.
- **Build dependencies are a C compiler and `pkg-config`, nothing more.** Not
  GTK, graphene, OpenSSL or cmake — those were inherited from the original
  project and match nothing in the tree: no such crate exists in `Cargo.lock`,
  `git2` is built with `default-features = []` (so no `openssl-sys`), and
  `libgit2-sys` compiles the bundled libgit2 with `cc`, never cmake. libgit2
  and zlib are compiled in unless `pkg-config` finds system copies. The MSRV is
  **1.95**, and it is the first one gitkay does not set itself. gitkay's own
  floor is **1.91** — edition 2024 needs 1.85, the let-chains in
  `diff.rs`/`apply.rs`/`main.rs` need 1.88, and `diff_store.rs`'s const
  `Duration::from_hours` needs 1.91 — and eframe/egui 0.37 declares 1.95 (as 0.36 did).
  **Read the dependency's floor, do not guess it**: every 0.34.x *and* 0.35.0
  declare **1.92**, not 1.91, so the `rust-version = "1.91"` this repo carried
  while on egui 0.34 was already a minor version short, and dropping back to
  0.34 would make **1.92** correct rather than 1.91. `grep rust-version
  ~/.cargo/registry/src/*/egui-*/Cargo.toml` answers it in one line.
  Keep the two numbers distinct when raising either: the language floor is
  what `clippy::incompatible_msrv` can check for you, and it is what found the
  1.91 item under a hand-guessed 1.88 — raise it in `Cargo.toml` and let clippy
  confirm rather than reasoning it out. A dependency's floor is not checkable
  that way and is only ever as current as the last upgrade. **Note the cost of
  a dependency-driven bump**: `rust-version` is the only input
  `clippy::incompatible_msrv` has, so with it at 1.95 nothing checks gitkay's
  own 1.91 floor any more — code needing 1.92–1.95 now lands silently, and the
  "dropping back to egui 0.34" escape hatch stops being free without someone
  re-deriving it by hand.
  Mirrored by the spec's `BuildRequires`, debian's `Build-Depends`, the
  README's build-dependencies and `dpkg-buildpackage` notes, and `install.sh`'s
  header comment — six sites, all of which move together.
- Design specs for larger features live in `docs/superpowers/specs/`.

## Architecture

One egui/eframe immediate-mode app — all app state lives in the `GitkApp`
struct. `src/main.rs` holds that state, the frame loop and the rendering; every
subsystem it drives has been lifted out beside it, so what remains there is the UI
and the wiring. **A bound lives in the module that enforces it**, not at the root:
`diff_highlight` owns the highlight chunk/line/time budgets and the prewarm caps,
`prefetch` the `PREFETCH_*` bounds, `workers` the pre-highlight ceiling,
`diff_store` the entry-cap divisor both caches share — each with the compile-time
consistency block that checks it, so a reader adjusting a number meets its
constraints in the same file. What the root still holds are the UI's own samples and
the diff-cache budget derivation the pool's bounds are fractions of. Those modules: `src/diff.rs` (the diff **data** layer: `DiffLine` /
`DiffData` / `FileEntry` / `DiffSettings` — a built diff's rows are READ through
`DiffLines` (`src/diff/lines.rs`: `line(i)` gives a `Copy` `LineRef` view that keeps
`DiffLine`'s field names, plus `text(i)`, `kind(i)`, `linenos(i)`, `rendered_len(i)`,
`tab_count(i)`, `iter()`/`range(r)`, and the SUMMARY — `max_linenos()` and
`wrap_blocks()`, see the row representation), and `DiffLine` is only the INPUT row a build pushes, its fields
private to `diff` so the compiler proves nothing outside it reads a stored row any other
way — which is what lets the representation behind `DiffLines` change without a reader
noticing. **The iteration contract**: `iter()`/`range()` return the named `Lines`, whose
`nth`/`nth_back`/`count`/`size_hint` delegate to the slice iterator, so reaching row k
is O(1); reach a start with `range(start..end)`, never `.skip(start)` over a mapped
iterator (`Map` does not forward `nth`, which would make the per-file pending scan
O(files × lines) on the UI thread); and a pass that needs no text reads
`kind(i)`/`linenos(i)`/`lineno_on(i, side)`/`anchor_point(i)`/`rendered_len(i)`, never a
`LineRef`, since a view touches the text through `str`'s boundary check.
`diff::views()` — test-only, a thread-local count of the views a thread has
materialized — is the guard: the suite pins the jump, the range and the pending scan by
it rather than by a clock. `PerRow` and its two aliases
`RowSpans`/`RowEmphasis` — what the DISPLAY derives per row, held BESIDE the rows
rather than inside them, which is what lets the row array be shared with the highlight
worker instead of copied for it, and CHUNKED (a chunk of slots is allocated on the
first write into it, so what is allocated follows what was computed rather than how
long the diff is — one slot per row is 1.84GB and a measured 1.17s on a 76.5M-line
diff) — `CommitKind` + the sentinel oids,
`DiffSource` + `RowScope` (what a row's diff is taken over, and the pathspec —
the one value every diff entry point receives),
`BuildEnv` (what a build MAY use, as opposed to what it is over: the textconv
drivers, the progress sink, and leave to split the patch pass across threads —
`may_split`, which only the foreground load's `BuildEnv::tracked` sets, and which is its
own field rather than read off the sink, as it once was) and `DiffProgress`/`DiffPhase` (see **Diff-load
progress**),
`get_diff_data` and the commit/staged/worktree builders (all three run through
one `build_diff_data` pipeline, whose diff-building prologue — scoped options,
build, `detect_similar` — is `scoped_diff`, shared with `commit_stats` so the
commit-list column cannot drift from the pane; and every "commit vs its first
parent" diff — the pane, the path filter, the `--follow` tracer — goes through
`commit_parent_diff`), the diff-shaping `DiffOptions` helpers, the content hash, the file-boundary lookups and `order_files` (the
display-order re-lay the file-list sidebar drives — see **Bottom panel**),
the row representation (a built diff's rows are 20 B `Copy` records — `arena::Row`:
chunk, offset, length, kind, line numbers, and the row's TAB count (`tabs`, in what was
the padding byte, saturating at `u8::MAX`; `DiffLines::tab_count` recounts the text of
a saturated row) — pointing into ONE text arena per diff,
`src/diff/arena.rs`, cut into chunks of at most `CHUNK_CAP` (64 MiB), and shared as
`DiffLines { rows: Vec<Row>, text: Arc<TextArena>, summary }`. The tab count is taken
in `ArenaWriter::write_row`, the one door every row with text passes through — a
truncated row through it again, so it counts what was KEPT — and `append` carries it
across the split-pass merge. The store's decoder alone hands the count IN
(`push_counted`, its door): each row's share of one `memchr` pass over the entry's text
block, since a `memchr` set-up per row took `bench_store_codec`'s decode from 64ms to
87ms where the one pass costs ~4ms. The count is of the STORED text, so an Add/Del
row's includes its marker — over `rendered()` it can only over-count, which is the
direction `wrap` tolerates (see **Soft wrapping**). The **summary** is what two O(rows)
scans on the frame loop read instead (`LineNoGutter::measure` and `WrapIndex::build`,
189ms and 196ms over the 76.5M-row diff; now O(1) and 7.6ms): the largest old/new line
number, and per `WRAP_BLOCK` (1024) rows one
`u32`, the widest any of them can draw — `rendered_len + 3 × tabs`, or
`stored_len × TAB_COLS` for a saturated count. **It is kept by the constructors**,
`from_arena` and `gather`, both through the one `summarize`, so no `DiffLines` exists
whose summary was not taken from its own rows; `gather` retakes it because a permutation
moves rows between blocks. It costs a pass over the rows where they are handed over —
on the build's worker, in the store's decode, and in `order_files`' re-lay. **Why**: one allocation per row
was ~40 B of row and malloc overhead on top of its text — 3 GB on the 76.5M-line diff —
and per-row frees went back to glibc's arenas and stayed there, ~4 GB resident after the
diff was gone; 64 MiB chunks sit far above the mmap threshold and are unmapped when the
diff is freed. A patch row (`push_patch_line`) and a decoded store row are copied
straight into the arena's tail, so neither a build nor a decode allocates per row; only
the input `DiffLine`s a builder assembles itself (the header, file-name rows — a handful
per file) own a `String`, copied in when pushed. **The invariants**, each pinned in
`arena`'s suite: the tail takes its chunk index when its first byte is written and is
sealed into that same slot, and anything else that adds a chunk (an oversized row, an
adopted part chunk) takes the next free index WITHOUT sealing the tail — sealing it there
would, on a split merge whose ≥ `ADOPT_MIN` deltas alternate with small ones, seal a
sliver of tail and reserve a fresh whole one per alternation, chunk and VMA counts
growing with the alternations rather than the text; a tail past the
first chunk is reserved whole at the cap, because a tail doubling up from small sizes
reallocs by memcpy below the mmap threshold — and `write` asks that by CAPACITY, so a
tail a rewind brought back from a sealed chunk (a `Box<str>`, capacity = length) is
topped up like a fresh one rather than doubling again; a row over the cap gets its own
exactly-sized chunk; `set` fills only a `reserve_blank` row (`debug_assert`), never one
older than an outstanding mark; `rewind` drops the chunks indexed since the mark and
takes a tail sealed since back out of the slot the mark recorded, leaving the chunks
indexed after it before the mark where they are (and, rewound back into the first chunk, its growing as a
`String` does); a split-pass part's chunks of at least `ADOPT_MIN` are ADOPTED by
the merge while two indices of headroom remain, anything else copied into the tail the
merge found; and a chunk index
past `u16::MAX` FAILS the build rather than wrapping onto another file's text —
`build_diff_data` returns `DiffData::empty()` with a `warn`, a split worker abandons the
split for the sequential pass, the store's decode misses. `DiffLines::heap_bytes` is
`rows.capacity() × 20 + Σ chunk bytes`, plus the summary's 4 B a block: exact (no per-row blocks for malloc to round up)
and O(chunks), which is why `finish` shrinks the rows),
`DiffRows` (the rows a build is accumulating, plus the widest one measured AS THEY ARE
PUSHED — `DiffData::max_chars` sizes the pane's horizontal scroll range and used to be
rescanned off the finished diff, a second traversal of rows that are cache-cold by
then, at 16ms per 900k lines. A type rather than a counter carried beside the `Vec` for
two reasons: every writer goes through `push_parts`/`push`/`extend`/`set`, so no row
can be added without being measured — the commit-message header and the diffstat block
are as able to hold the widest row as a patch line is, and a missed one UNDER-reports,
which is the direction that truncates the scroll range — and the three signatures
carrying the rows gain no argument for it, `append_diff_body` being at clippy's limit
already. It writes through an `ArenaWriter`: a patch row is written from its PARTS
(`push_parts(kind, linenos, &[prefix, piece])`), copied straight into the arena's tail
and measured as stored there, and `set` takes the text it writes, so no caller assembles
a row. `finish` hands back `DiffLines` with the rows shrunk to fit — or `ArenaFull`,
which fails the build. A split-pass worker hands back a `RowsPart` (its rows, its own
arena and what was measured over them, opaque outside `DiffRows`, from `finish_part`),
and the merge appends it with `extend_measured`, which rebases each row through the
adopted-or-copied chunk map. `mark`/`rewind` rather than `truncate`: the mark carries an
ARENA position (rows, chunks, the tail's slot and length), so a rewind drops the text as well as the
rows, and the widest row as it stood, because a running maximum cannot
be un-maxed by dropping rows: `emit_converted` abandons a half-written converted patch,
and its width would otherwise outlive the text. `DiffData::new`, which rescans, is now
`#[cfg(test)]` — nothing in the app traverses a finished diff for this),
`LineNoGutter` (the line-number column's widths and per-row text — pure, and here
rather than in `main.rs` because it is a question about `DiffLines` data),
the scroll anchor (its own child module,
`src/diff/anchor.rs`: `DiffAnchor` / `capture_anchor` / `resolve_anchor` — pure,
so all five resolution rungs are unit-testable), soft wrapping (likewise its own
child module, `src/diff/wrap.rs`: `WrapIndex` / `RowSlice` — see **Soft wrapping**),
the side filter and the ROW MAP the two of them meet in (`src/diff/side.rs`:
`DiffSide` / `SideIndex` / `RowMap` — see **Reading one side**),
and the pure line/file lookups — git2-facing and egui-free; cache keying
and rendering stay in `main.rs`, highlight orchestration in
`src/diff_highlight.rs`), `src/apply.rs` (the
write layer: `ApplyAction`/`ApplyRequest`/`ApplyError`, the
`CommitKind`-driven verb mapping, and the three write mechanisms — see below),
`src/config_reload.rs` (what a config MEANS to the running app, and what changed
between two: `ConfigSettings::of` reads a parsed `Config` into the values the app holds —
the fonts, the span settings, the `DiffSettings` (the config's fields merged with the
toolbar's, `config_diff_settings`), the commit-list column, the file layout and the store
threshold, plus the values that did not take effect as written — and it is the ONE
derivation, used by `GitkApp::new` and by every reload, so the two cannot read a key two
ways. A reload is `plan(old, new, toolbar)`: that derivation applied to the config last
applied (`GitkApp::applied_config`) and the one just saved, compared on what each MEANS,
into a `Reload` that sets a field only for what moved. So a save to `[cache]` no longer
rebuilds the fonts, and an unchanged or reformatted save plans nothing. A warning is
raised by the save that changed its SOURCE key, not its resolved value: a misspelt theme
typed over the default resolves to the default again, and that save is exactly the one
that must say so — and the saves after it say nothing. Pure; carrying a plan out is
`GitkApp::apply_reload`, which states its order and the two orderings that are
load-bearing (spans assigned before the shown diff is re-keyed, the layout before the
re-diff). `[cache] min_build_ms` reaches the store through a cell the app owns
(`store_min_build`, the `diff_drivers` shape), because the store opens on the prune
thread after a prune that can take seconds, and a change-only reload would otherwise
lose a save made in that window for good),
`src/config.rs`
(`[fonts]`/`[text]`/`[diff]`/`[cache]` config: TOML parsing, `[diff.bands]` resolution
(`resolve_diff_bg`), `[diff.languages]`, fontdb resolution + cache,
role→FontId map), `src/highlight.rs` (syntect highlighter, theme/palette
resolution, grammar selection, per-line tokenization — no diff knowledge; the
diff-side orchestration is `src/diff_highlight.rs`), `src/diff_cache.rs` (weight-budget LRU cache; the app weighs a diff by `DiffData::heap_bytes`
— the rows read off their arena in O(chunks) (`DiffLines::heap_bytes`, so no weight is
carried beside them), spans kept by `PerRow` as they are
written — under
`diff_cache_byte_budget`, which is the line budget at `BYTES_PER_CACHED_LINE`, so the prefetch
bounds and the cache still turn on one dial. **The UI thread never frees a diff**: freeing
one was a pass over every row's allocation, measured at **3.24s** on the frame loop for a
76.5M-line diff (with per-row `Arc<str>`s) and a dropped frame at a few hundred thousand
lines. Since the rows moved into the text arena, freeing the rows is O(chunks) — a few
`munmap`s — but the spans of a coloured diff are still a free per coloured row, and a send
costs ~100ns, so the rule stays. The exit-time `forget` in `GitkApp`'s `Drop` stays for the
same reason: what it still saves is the spans and the cache's entries with theirs, and the
rows' `forget` is kept because it costs nothing and keeps the exit path one rule. So `insert` and
`retain_keys` hand back what they evict, overwrite or purge instead of dropping it, and
every place the app lets a diff go — those values, a dropped or refused arrival, the copy
`show_installed` declines, the outgoing content `set_diff_content` replaces, the
spans a re-key or theme change blanks (`PerRow::take_all`) — passes it to
`reaper::dispose`, unconditionally rather than above a size: a send is ~100ns, and a
threshold would be one more rule to keep right. What the cache hands back goes through
`reaper::dispose_all`, which skips an empty list: that is most inserts, and the only
case not worth a box and a send. `order_files` disposes the replaced
`Arc<DiffLines>` (N × 20 B rows) the same way, with the emptied span chunks. The cost
is a brief overshoot: a bulk purge (a driver change's `retain_keys`, or evicting one giant
entry) empties the cache's books at once, so the band can re-warm while the old bytes are
still being freed — bounded by about one cache budget, and the heavy lane's live reading
sees it),
`src/reaper.rs` (the `gitkay-drop` thread: `dispose` boxes any `Send` value onto an
unbounded channel to one long-lived thread that drops it, spawned on first use and never
joined — process exit frees everything, and waiting would slow shutdown; a failed spawn or
a thread that is gone means dropping inline, never a panic),
`src/stats_ledger.rs` (`StatsLedger`, the commit-list column's numbers: which commits are
answered and which are owed, the submitted list, the epoch, the virtual rows' content
hashes, and every rule about when an answer stands. Pure — no egui, no pool: events go in,
a `Submission` or an `Invalidated` comes out; see **Commit-list stats column**),
`src/diff_key.rs` (`DiffCacheKey` — what a built diff is keyed by in the LRU, the
prefetch pool's claims and a worker's result — with `KeyBasis`, everything a row's key
is made of apart from the row, as a value: `GitkApp::key_basis().key(oid)` is the one
way a key is made before its diff exists. The re-keying rules live beside it: `respan`,
`spans_alone_moved`, `spans_outlived`, `finalize_diff_key`),
`src/claims.rs` (`ClaimMap`, the **claim map**: which diffs some worker is building right
now, shared by the prefetch pool, the foreground workers and the pane loader. A build
claims its key before it starts (`try_claim`, which never overwrites a holder) and the
`InflightClaim` releases it on drop, a panicking holder's unwind included. Each claim
is a `ClaimKind` — `Foreground`, or `Warm { adoptable, adopted }` — not just a key:
`adopt` / `InflightClaim::adopted` are the UI's and the holder's two sides of the
adoption flag, `unadopt` the UI's way back. The map is a newtype with private state, so
nothing outside can hold its lock across other work, as the prefetch filter once did),
`src/epoch.rs` (`Epoch`, the supersession token a dispatcher bumps and its workers
only compare),
`src/diffstat.rs` (the `--stat` block above a patch, formatted from the counts the
build already has — a port of libgit2's own formatter, which exists so `Diff::stats`
(a whole second pass over every blob, 38% of a build) never runs; see **Diffstat
block**),
`src/diff_provider.rs` (`DiffProvider`, the ONE way a row's diff is obtained: looked
up in the persistent store, or built and — slow, and a faithful answer
(`worth_persisting`) — written there. It holds the store slot and the textconv drivers,
which every builder shares and none may own, and `build_or_load` takes the build's
settings once and derives the drivers from them; the prefetch pool, the foreground
workers and the frame loop's fallback all call it, and none assembles a store or a
driver set of its own),
`src/diff_store.rs` (the persistent layer below that cache: a hand-rolled binary
codec for a diff's structure — store `VERSION` 8: header, file table, then fixed 13 B
row records and the rows' text as one block in row order, which decode validates with
a single UTF-8 pass, counts the tabs of in a single `memchr` pass, and copies into one
arena chunk, treating the entry as untrusted
(refusing too what would only panic later, on the frame loop: a row split inside a code
point, an Add/Del row with no one-byte marker, a file pointing past the rows) —
key derivation, atomic load/save under its own
`MAX_ENTRY_BYTES` — an entry the budget could never keep is refused before it is
even encoded — and the budget-and-temp-sweep pruner),
`src/diff/arena.rs` (the chunked text arena a diff's rows point into —
`ArenaWriter` writing into chunks of at most `CHUNK_CAP`, the sealed `TextArena`, and
the 20 B `Row` holding chunk, offset, length and tab count; see the row representation
above),
`src/diff/cost.rs` (what a row's diff will cost to build: `RowCostProbe`, measured
off the odb headers before a build (`probe_row_cost`, `probe_deltas`) and read back off
the pass's own sizes after one (`from_built_sizes`), `measured_row_diff` for the stats
job, `BLOB_HOLD_MULTIPLE` and `parallel_ceiling` — see **Startup & timing** for why cost
tracks bytes),
`src/diff/worktree.rs` (the two virtual rows' git diffs and builders: the working tree
against the index — `worktree_git_diff`, the one definition the pane, the stats column
and the cost probe share, the listing it is taken off and the untracked tally under its
budget, `worktree_has_changes` for the row's existence, `worktree_tracked_diff` for the
Stage write — and the index against HEAD, `staged_git_diff` / `staged_diff_against`;
see **Write actions** for the untracked rules),
`src/diff/emphasis.rs` (the word-diff DRIVER, `emphasize_rows`: which rows of a built
diff get emphasis, when and at what cost — change blocks, the window the pane asks
about, the pass budget `MAX_PASS_CELLS` — beside `word_diff`, which aligns text and
knows nothing about a diff; see `word_diff.rs` above for the rules),
`src/diff/patch.rs` (the patch pass: every delta's rows written into a build's
`DiffRows` and its counts into its `FileEntry` — `append_diff_body`, streaming
`Diff::print` with the textconv substitution and sweep, and the split pass beside it
(`parallel_patch_workers`, `parallel_delta_patches`, `merge_delta_patches`); see
**Startup & timing**),
`src/diff/convert.rs` (turning a delta a driver applies to into a readable patch
body: the substitution point, the synthesized header, the `ignore_ws` sweep, and the
two mode sources — see **Textconv**),
`src/textconv.rs` (`diff.<driver>.textconv`: driver resolution out of git config,
the runner and its watchdog, and reading git's own `cachetextconv` notes cache — the
one place gitkay runs an external program, and it writes nothing to the repo; see
**Textconv**),
`src/diff_highlight.rs` (applying a `Highlighter` to a built diff — which rows, in
what order, on which thread, and how much of them one pass will colour before it
stops (`HIGHLIGHT_LINE_BUDGET` bounds the memory it commits to, `HIGHLIGHT_TIME_BUDGET`
its appetite for a core — a line costs 3µs or 70µs depending on the grammar, so neither
bound stands in for the other. **EVERY colour pass needs both**, and the speculative one
had only the line cap until a 5,310-line row under a 10,000-line cap coloured for
**29.6 seconds** — 5.6ms a line, 43× the rate that cap's "~1.3s worst case" assumed. The
rate is a property of the grammar, not of the repo, so no line count can stand in for a
clock: see `Limits::highlight_budget`. The three bounds are one type, `HighlightBudget`
— lines, deadline, `until_row` — tested at one place, `exhausted`, at every pass's chunk
boundary, so a fourth pass answers for each of them instead of inventing its own
arithmetic. **No unbounded budget exists outside the tests**: `HighlightBudget::UNBOUNDED`
is `#[cfg(test)]` and the type has no `Default` (all-`None` would be one by omission) —
its last production callers, the prefetch worker's whole-diff pass and the UI-thread
fallback, both through a since-deleted `highlight_diff`, answer to a clock now. And a pass REPORTS what it did (`ColourPass`: how much it coloured and which
bound stopped it) rather than leaving a caller to compare elapsed time against its own
deadline or rescan the finished diff to count spans, which is what two of the three used
to do. **A budget over LINES cannot bound one line
either** — every pass checks its deadline between chunks of 16 or 256 lines, never
inside one — so `highlight::MAX_TOKENIZE_CHARS` (20,000) bounds what syntect sees of a
single line, which is what makes the clocks above mean anything: a repo of minified
sources had a 1.5s budget overrun to 13.5s and a 20s one to 25.4s, ~750ms on ONE line.
The tail past it takes a single flat span rather than none, because `append_body`'s span
path emits only the spans and a body whose tail no span reaches is not drawn at all. The
per-file parser state is SNAPSHOTTED across a truncated line, so what the bound costs is
that line's colour and not the rest of the file's: advancing the state over a fragment
leaves syntect wherever the cut landed — mid-string, mid-comment — and every later line
of the file is then tokenized from there, which does not heal. It
is deliberately NOT `MAX_ROW_RENDER_CHARS`, which bounds an UNWRAPPED row's VERTICES and
is the cap soft wrapping removes — with wrapping on the whole long line does get drawn,
a window at a time, so a tokenizing bound has to stand on its own cost argument). The worker SHARES the rows with the UI — two `Arc` clones
and the pending-file list — where it used to be handed a copy of the whole diff, which
measured 12.0s on the frame loop at 76.5M lines; and it REPORTS its own end
(`HighlightMsg::Settled`, from a drop guard, so a superseded or panicking pass says so
too), which is what the prefetch band waits on. Separate from `highlight.rs`, which knows syntect and
nothing about diffs: this half knows `DiffLines`, `FileEntry` and the viewport, and
is about ORDER rather than colour. **Tokenizing happens on a fixed set of long-lived threads**: `gitkay-highlight`
(`HighlightService` — every visible pass, and the startup prewarm between passes) and the
prefetch pool's `gitkay-colour-{k}` (see `prefetch.rs`). The reason is memory, not speed:
fancy-regex's regex-automata caches are kept per THREAD-ID SLOT (`thread_id % 8`, plus an
owner) for the life of the process, ~30 MiB per extra tokenizing thread on a
multi-language mix — so a thread per pass, or every pool worker colouring its own warms,
filled all eight slots (plus the owner). The foreground pre-highlight (≤`PREHIGHLIGHT_CEILING`) runs on every
same-oid rebuild (`ScrollPlan::Anchor`) — toolbar toggles, config reloads, and the
uncommitted/staged rows' refresh — and still tokenizes on `gitkay-fg-*`; over a session
it can touch all four of those threads (bounded per pass by `PREHIGHLIGHT_CEILING` and
the landing screenful). The UI thread tokenizes only as the last fallback — the
highlight thread gone AND a thread of the pass's own refused — and answers to both bounds
like any other pass: `highlight_on_frame_loop`, the line budget plus a frame loop's clock
(`FRAME_LOOP_HIGHLIGHT_BUDGET`, 50ms), from the file in view. It was the one pass left
unbounded, so a large diff froze the window for as long as the whole diff took to colour
(12s for a 10k-line file in a debug build). What it does not reach is left PENDING, not
sliced across later frames: a resumed file is re-tokenized from its first line, so one
longer than a frame's budget would restart every frame and never finish. A later pass —
the next install, a revisit, a span-settings reload — finds the rest through
`pending_files` and asks for a thread again first. It reports settled itself, nothing
else being left to.),
`src/commit_list.rs` (`CommitList`, the **commit list**: the rows, everything derived
from them — the graph rows, the oid → row and first-child maps, the layout's resume state
(`derive`, run on the history worker for a rebuild) — the selection and its branch
highlight, the search query, its matches and cursor, whether the list is the
**provisional list**, and the app's own startup pick. Pure in `stats_ledger`'s way: the
scope flags it needs (`--reflog`, `--combined`, whether the scope is resumable) are fixed
for the process and given at construction; told `install_startup`, `rebuild`, `append`,
`select`, `set_query`/`step_match`/`rewind_matches`, it answers the real-commit count the
history loader budgets, whether a selection MOVED (what retires a write error — the app's,
not the list's), the match to jump to, and the `Rows` snapshot the history loader reads.
Which row stays selected across a whole-list replacement is ONE rule (`reselect_row`, plus
the startup carry-over); a query is matched by ONE predicate (`commit_matches`) whether the
list was rematched whole or extended),
`src/shown_diff.rs` (`ShownDiff`, the **shown diff**: the `DiffData` the pane displays,
held WHOLE rather than split into fields — so no field of it can be lost at the display
boundary, which is what the retired `into_parts`/`from_parts` pair existed to police —
plus the rows' word-diff emphasis and the file list laid out from it: the sidebar's rows,
each file's line range, its test flag, and a layout generation. `replace` swaps a diff in
and lays it out, `take` hands it back whole for the stash, `relay` re-lays it under a
changed `[diff] file_list` and answers whether rows MOVED, and the span and emphasis
writers go through it. ONE `lay_out` derives the whole layout and re-lays the pane's rows
into the sidebar's order (`build_file_rows`, then `diff::order_files`), so no caller can
replace the diff and forget the layout. It reports and calls nothing — the app tells
`PaneColour` and `PanePosition` (a replace: `content_replaced` + `content_changed`; rows
moved by a re-lay: `relaid` + `content_changed`, in `relay_shown`) — and frees nothing on
the frame loop: whatever it replaces goes to `reaper::dispose`. `SidebarCache` keys its
galleys on the layout generation instead of being reset by whoever rebuilt the rows),
`src/pane_colour.rs` (`PaneColour`, the diff pane's **colour pass** and whether it has
**settled**: the generation every pass and its results are checked against, the visible-file
window the running pass reads, the highlighter's lifecycle (the startup prewarm, the
synchronous fallback build, the rebuild a span-settings change takes), and the prefetch
band's gate — the diff and view it was last aimed at. Pure in `pane_position`'s way: told
`content_changed` (a replace, or a re-lay that moved rows), `installed`, `span_changed`,
`pass_ended`, `ran_inline`, and asked `begin` (a `Pass` to run, `Poll` while the prewarm
builds, or nothing) and `band` (dispatch now, with which highlighter). RUNNING a pass —
the highlight thread, a thread of its own, the frame loop — stays in `main`. **One answer
to "may this job tokenize"**: `job_highlighter`, `None` with syntax off whether or not a
highlighter exists. The highlighter is KEPT across syntax off, so turning it back on is
free, and that is exactly why the answer has to be one place: the band was once handed it
unasked, and every warm went on tokenizing after syntax was turned off),
`src/pane_loader.rs` (`PaneLoader`, the diff pane's **wait**: which diff the pane shows
(`shown`, plus whether that content is still right for it — `mark_shown_stale`), which one
it waits for (`Wait` — when the wait began, the progress handle the build reports into,
whether it is a rebuild of the row on screen, its row, and whether it is an adopted warm),
the foreground loads running per key, the adopted warm's key, and the epoch every dispatch
and install bumps. Pure in `stats_ledger`'s way: events go in — `select`, `dispatch` and
its acknowledgement `queued`, `arrive`, `install`, `fail`, `abandon`, the warm drain's
`open_warm_drain`/`close_warm_drain`, `respan_shown` — and what the app carries out comes
back as a value (`Select`, `Dispatch`/`Ticket`, `Arrival`, `Installed`). It names WHICH
diff; the app moves the bytes (`DiffData`, the LRU, the stash), the scroll position and
the highlighting. The one shared thing it touches is the claim map (`src/claims.rs`),
through `ClaimMap`'s methods. Every rule below was once spread across `GitkApp`'s
methods, each of which changed the wait, the content, the stats ledger and the scroll in
one body.
**The click adopts an adoptable warm instead of building the diff twice**: `dispatch`,
right after its check for a foreground load of the key still running, calls `ClaimMap::adopt`
for a real commit and, when it adopts, arms an adopted wait with a fresh progress handle
(the placeholder says "already being built in the background" rather than a phase nothing
reports), records the adopted key, and answers `Dispatch::Waiting` — no claim, no job.
Limited to rows one blob dominates (parallel ceiling < `ADOPT_MAX_CEILING`) because that
is where waiting costs nothing: elsewhere the foreground's split patch pass gains up to
4.5x over the single-threaded warm (see **Startup & timing**), so a multi-delta or cheap
row keeps the old behaviour — the foreground proceeds and the duplicate is accepted.
**The fallback is structural**: `open_warm_drain` reads whether the adopted key is still
claimed BEFORE the app drains `prefetch_rx`, and `close_warm_drain` decides AFTER, on the
token only `open_warm_drain` makes; since every warm sends before it releases its claim, a
claim seen gone means its result, if any, has been drained — and installed (or, a failed
build, cleared), unless it was not this view's diff — so a reader still waiting means it
ended undelivered and `load_selected_diff` dispatches the real foreground load
(`ClaimMap::adopt` cannot adopt a released claim). Reading the claim after the drain would race
a warm that sends and releases in between, and build the key twice; the token pair is the
one place that order lives, and the suite drives it against a real claim map.
**"Still waiting" is read off the wait, never off a key** (`waiting_on_adopted`: the wait
is adopted, for that row, and the row is still selected). A span-settings reload — theme,
syntax on/off, `[diff.languages]` — moves the current key under the wait without
dispatching anything, so `awaiting`'s key equality would leave the placeholder up for
good. The same reload is why `awaiting` (`awaits`) still accepts an adopted result whose
key moved in span fields alone (`spans_alone_moved`), and `install` re-keys it — the same
re-key every install takes (spans blanked when theme, syntax or the grammar map moved);
there is no separate re-key ahead of the decision. A key moved in anything diff-shaping
(settings, drivers) is not this view's diff, is dropped, and the claim-gone fallback
builds the real one.
**Every re-key of a built diff goes through `respan`** — `respan_shown` (the config
reload's re-key of the displayed diff) and `install` alike: span fields follow the current
state, and what the rows were BUILT under (settings, drivers, content hash) stays. The
reload once re-keyed the displayed diff wholesale from `diff_cache_key`, which gave
old-settings rows the settings of a still-pending toolbar rebuild; that rebuild then looked
already shown and was dropped, leaving the old content up. `respan` destructures the key
exhaustively, so a new `DiffCacheKey` field must be classified there to compile. The same
holds for a FOREGROUND load the reader is waiting on: `awaiting` accepts a result whose key
differs from the current one in span fields only, and `install` re-keys it. It does NOT ask
whether the wait is for that row: during the search debounce row X's wait is still armed
when a stale result for the newly selected row Y lands, and installing Y there is right —
the install supersedes X's worker (the epoch bump), so X's result is cached rather than
flashing in over Y, and the debounced dispatch of Y then finds Y on screen. Requiring the
wait's own row was tried, and cached Y instead, letting X's current result install while
Y was selected; with exact equality a bounced-back load hit by a theme or grammar reload
was neither installed nor cached, and nothing re-dispatched it.
**What happens to a finished diff is one decision**: `arrive` gathers the facts and
answers from `arrival`, one table (`src/pane_loader.rs`) — read it there. Its doc gives
each row's reason, among them why a superseded result is cached only for a real commit
under an exactly current key (row 3: a virtual row's content-keyed result may already be
stale, and a stale-keyed one could never be hit) and never as a second copy of the key on
screen, and why a warm overwrites a cached entry where a superseded foreground result does
not (row 14). A dropped result carries its `DropReason` out of the table, and the drains
log from that rather than re-deriving it from the facts. A foreground result stops being
tracked as it arrives, before anything its answer leads to can re-dispatch — or that
dispatch would take over the dead worker.
**Every install goes through `GitkApp::install`** — the foreground drain's, the prefetch
drain's and `load_selected_diff`'s synchronous cache hit — and every finished FOREGROUND
build reaches it through `arrive` first, the synchronous fallback (no foreground worker to
take the job) included: it hands its result to the same handler a worker's goes to
(`take_foreground`), under the epoch its own dispatch issued. Placed on screen directly,
as it once was, a failed build became the key on screen and the row was never rebuilt,
and a successful one left the band free to dispatch before the diff's colour pass
started. `install`: `PaneLoader::install` re-keys,
supersedes every other in-flight load and ends the wait, answering `Installed`;
`show_installed` moves the content (an identical key on screen keeps that copy; otherwise
an LRU copy of the key is preferred, the outgoing diff stashed and a pending anchor
resolved); and colouring is marked unsettled while `ensure_diff_highlighted` has yet to
look at the diff (`PaneColour::installed`; this also covers a pending highlight with an
unchanged diff). That last step exists because an install can land after the frame's
`ensure_diff_highlighted` — the prefetch drain runs after it — and the previous diff's
settled state would otherwise let the band dispatch in that same frame, before the
new diff's colour pass has started. It is conditional because an install that kept the
identical on-screen copy leaves nothing for `ensure_diff_highlighted` to look at, so
nothing would write `true` back and the band would stay shut.
While the reader waits on an adopted warm the drain asks for a repaint every
`LOADING_TICK`, because a claim released without a send wakes nothing. **Every end of a
wait goes through the loader's `end_wait`**, the one place the wait is cleared: it ends the
adoption too (`end_adoption`, which unadopts a warm adopted for any diff but the one
installed — a key moved in span fields alone (`spans_alone_moved`) is the same diff). So an
install, an identical-key install (`Installed::Kept`), a failure (`fail`), a selection
finding the diff already on screen or nothing selected, and the dispatch fallback that
finds no repository (`abandon`) all end it alike. The identical-key return once cleared the
wait alone, so an install landing on the key on screen while a warm was adopted for
another row (the search debounce moving the selection back) left that warm adopted for
nobody — skipping colour and shipping oversized rows to the UI thread. The adopted key is
otherwise cleared by `select` when the reader left it, by `dispatch` when it finds a
foreground load of the key still running (the wait is on that worker instead), and by
`close_warm_drain` when it falls back. When `select` finds the reader LEFT it — the
selection moved, or its key moved in anything diff-shaping — it also `ClaimMap::unadopt`s the
claim, so the warm goes back to colouring and to dropping an oversized row on the worker
instead of shipping it to the UI thread to be freed; a return to the row adopts it again.
**A key moved in span fields alone has not left it**, by the same predicate `awaits`
installs the warm's result by (`spans_alone_moved` — one definition, not a second
"span-only" rule): the adoption is kept, and `dispatch` asks `ClaimMap::adopt` for the ADOPTED
key, the one the warm is claimed under, rather than the moved one. Every history drain
calls `load_selected_diff`, so comparing exactly there meant a theme, syntax or grammar
reload followed by a scroll page unadopted the warm, missed it under the new key and built
the same diff in the foreground beside it — both holding the blob, one result thrown away.
The kept warm's result installs re-keyed like any span-moved arrival),
`src/history_loader.rs` (`HistoryLoader`, the commit list's background loads — the
epoch, the in-flight flag, the cached walk, whether the list is complete — and the
**reveal** riding on them. Pure; see **Top panel**),
`src/pane_position.rs` (`PanePosition`, the diff pane's **reading position**: the
pending scroll target, the anchor across a same-row rebuild, each commit's remembered
position, the sidebar's restore / offset / followed file, the published
`DiffViewport`, and the wrap and side indices behind the one `RowMap`. Pure — the
diff's rows come in on the events that read them; see **Bottom panel**),
`src/workers.rs` (the four persistent foreground workers and the three jobs they
run — a clicked diff, a history extension, the reload's driver re-resolution. The
distinction from `prefetch` is simply that someone is waiting; see **Startup &
timing**),
`src/prefetch.rs` (the speculative work pool: the `Coordinator` actor, its
`Job`/`Outcome`/`CoordMsg` protocol, the workers, and the two things they do —
`run_stats_job` and `warm_row`. `PoolHandle` is the only way in, which the module
boundary now enforces rather than merely asserting; see **Startup & timing**. A warm's
`InflightClaim` travels in its `Job::Warm` and is released when the warm ends, on whichever
thread ends it — except that an outcome the coordinator must RECORD (`TooBig`, `Oversized`,
`Unconverted`) carries the claim back, and `finish` drops it only after the record, so a
band re-submitted while the report is queued can never find the row free and unrecorded and
hand it out twice. The claim map itself is `src/claims.rs`; the pool's rule is that a
warm is claimed adoptable when its measured `RowCost::parallel_ceiling` is under
`ADOPT_MAX_CEILING` (one blob dominates, so the foreground's split patch pass cannot
beat it). **A warm the reader adopted skips speculative colour and is delivered
even when it cannot be cached**: the worker sends it at once, uncoloured (no hand-off, no
inline pass — the highlight thread colours it on install), and an oversized or unconverted
row it would otherwise drop is sent too, as `WarmResult { cacheable: false }`, BEFORE the
outcome carrying its claim goes back — every warm path sends before its claim is released.
The tokenizer honours adoption as well: a job adopted after the hand-off is delivered
uncoloured as it is accepted or before the next pass, waiting behind at most the pass in
progress. An uncacheable result is installed if still awaited and otherwise dropped
(`arrival`, row 10), never cached by the drain; once installed it is the
reader's diff, cached on stash like any diff they opened. An adopted `Unconverted` result is
installed as the raw-content fallback (`BuildOutcome::Incomplete`), not retried — what a
foreground build would have shown. A warm nobody adopted still drops its oversized and
unconverted rows on the worker. The PANE's side of adoption — when a click adopts a warm, how a wait on one ends, and the fallback when it ends undelivered — is `pane_loader`'s; see that module. A warm's colour pass is handed to the tokenizer (`src/prefetch/tokenizer.rs`) together
with the built diff and the row's in-flight claim, and the worker returns at once),
`src/prefetch/tokenizer.rs` (the speculative tokenizer: the `gitkay-colour-{k}` threads
(`SPECULATIVE_TOKENIZERS`) a warm's colour pass is handed to, its queue and every way it
delivers a warm. The tokenizer keeps up to `TOKENIZER_QUEUE_CAP` warms ordered
nearest to where the reader is NOW (`PrefetchTarget::row` against the anchor — `prefetch_anchor`,
where the reader is now, published by the UI every frame with `PoolHandle::aim` through an
atomic the tokenizer reads at each decision; arrow-keying inside a warm band submits
nothing, so a value sent with a band would go stale), so a warm already
queued stays near as the reader moves; ranked when queued instead, each arrow-key band's
far-edge rows would outrank the previous band's near ones. It colours the nearest, and
DELIVERS each warm itself — `WarmResult` first, claim released after — so a row waiting for
colour is never built twice. Past the cap the warm farthest from the anchor is delivered
uncoloured ('tokenizer queue full, distance N' in the log). A tokenizer thread that exits
delivers what it still holds uncoloured too, but that drain is best-effort: a warm handed
off in the instant before an abnormal exit (a panic outside a pass) can be dropped with its
claim released and no result, and the next band re-offers the row. The pass's time budget
starts when the tokenizer starts it. A tokenizer
that is gone means colouring inline on the worker, as with none. See the tokenizing-threads
note under `diff_highlight.rs` for why),
`src/history.rs` (the commit list: walking a repo's history into the `CommitInfo`
rows the app draws, plus the ref map that labels them — `history_revwalk` and the
loaders, the provisional walk and its `topo_window`, the resumable tail extension,
the local probes, `build_ref_map`, and `scope_notice` + `TipPaths` — why the list
holds less than the scope asked for. git2-facing and egui-free, the same shape
`diff.rs` has: everything here answers "which rows are there", never "how are they
drawn". See **Startup & timing** for why the walk needs three strategies rather
than one),
`src/commitgraph.rs` (reading git's commit-graph file — the generation numbers
libgit2 will not give us, the PARENTS it will only give us by parsing a commit object,
and the changed-path Bloom filters a path filter asks:
`OIDF`/`OIDL`/`CDAT` by `pread` for the first two, `BIDX`/`BDAT` through `ChangedPaths`
(which loads the oid list and filter index into memory, because that question is
asked once per commit examined rather than a few thousand times) for the third,
refusing anything malformed rather than guessing. Parents are `CDAT`'s two columns plus
`EDGE` for an octopus merge, and they are POSITIONS — **global across a split chain**,
which is what `bases` exists for and what the old per-layer lookup did not need;
verified against a two-layer chain git wrote),
`src/topo.rs` (the lazy topological walk those numbers make possible — see
**The commit order**),
`src/graph.rs` (the commit graph's lane/pipe layout: `CommitInfo`s in, per-row
node columns and line segments out — pure and egui-free, a row's colour being an
INDEX the renderer resolves, which is what lets its suite run on fake oids with no
repository; see **Graph Layout**),
`src/mem.rs` (what the system will say about memory —
`/proc/meminfo` plus the cgroup limit, Linux only, no dependency; advisory, `None` ⇒
the caller uses its static default. One consumer: `diff_cache_line_budget`. Also
`pin_mmap_threshold`, the crate's one `unsafe`, which `main` calls first; see the
mmap-threshold pitfall under **Common Pitfalls**),
`src/datefmt.rs` (a commit timestamp rendered absolutely or as an age — pure, and
its own module rather than `diff.rs`'s, where it had ended up by accident: it is the
commit LIST's concern, and the relative form is a port of git's `show_date_relative`
whose rounding is the whole of it),
`src/testcode.rs` (which files are test code, and the Maven `src/main/`/`src/test/`
directories the grouped sidebar merges headers over — both from the path alone, pure;
see **Bottom panel**),
`src/cli.rs` (pure argv parser, rev-vs-path classification, pathspec
resolution, window-title suffix, help/version text), and
`src/word_diff.rs` (pure word diff: tokenizer + LCS alignment. A change block is
aligned **whole** — both sides' rows concatenated, and every whitespace run collapsed
to one separator token, the LINE BREAK between two rows included — so where the breaks
fall never reaches the alignment. Rewrapped prose then emphasizes the words that
changed rather than every row the rewrap touched, and a block whose `-` and `+` runs
differ in length gets emphasis at all, which 1:1 pairing cannot give it. What that
costs is only the whitespace a rewrap touches: a run INSIDE a row keeps its own text, so
`a  b` against `a b` still marks the run that grew, but a run that merges with a break
beside it (trailing spaces, the next row's indent) goes canonical, the two sides of a
rewrap having to see the same separator there. **Emphasis has to be a minority of the
block to mean anything** — where less than half the larger side aligned, it is dropped
whole, because a `-` side of one blank line or a lone `}` against an insertion of hundreds
of rows would otherwise draw every one of them as changed, which is the solid highlight a
pure deletion is refused for. That guard is about AREA, so **a single row a side is
exempt**: painting one row solid is what the pane draws for it without word diff anyway,
and applied to a pair the rule silently stops emphasizing ordinary rewrites.
**A refused block comes back as `None`, not as empty ranges**, because the whole-block
path is an UPGRADE on pairing the block's rows 1:1 and must never draw LESS than pairing
would: `emphasize_rows` falls back to the pair path on a `None`, where each row is judged
on its own and the guard does not reach it. Collapsed into one value the refusal was
written in as the block's decision, the pair fallback below became unreachable, and an
ordinary two-row rewrite (`let a = 1;` / `let b = 2;` → `let x = compute(p, q);` /
`let y = compute(r, s);`) drew nothing at all — emphasis the code had before there was a
block path. The fallback then decides pair 0 whether or not the window reaches it, or the
block stays undecided and every later frame re-tokenizes and re-aligns the whole of it to
be told the same thing.
**What word diff costs is bounded by ONE question, `word_diff::alignment_fits`, asked
over a `SideWeight` per side** — and a `SideWeight` is gathered from the rows' LENGTHS in
one short-circuiting pass, never from tokens, which is what lets a block of millions of
rows be disqualified by its first few thousand without tokenizing any of it. Three
numbers make up that answer because they bound three different costs, none implying
another: `MAX_CELLS`, the table, a bound on TIME before it is one on memory (the fill is a
dependent scan, so a 1M-cell table measures ~13ms, a whole frame); `MAX_SIDE_WEIGHT`, one
side, since tokenizing it and writing its rows are O(that side) where the table is O(the
product) — a blank line deleted above a huge insertion weighs 1 against a million and
would clear a product budget alone; and `MAX_ROW_BYTES`, a READABILITY rule, the one thing
that looks at a row on its own, since a side's weight says nothing about its widest row.
**A PAIR — one row a side — takes a larger cell budget than a block** (`MAX_PAIR_CELLS`,
sized from `MAX_ROW_BYTES` so the two cannot drift): a pair's two dimensions are each
bounded by `MAX_ROW_BYTES` already, so its worst case is fixed and lands on the one row
the reader is looking at, where a block's sides can each reach `MAX_SIDE_WEIGHT` and one
window can hold several blocks. Under the block budget alone the widest symmetric pair
that aligned was **1023** bytes a side, half what the pre-block code covered
(`MAX_WORD_DIFF_LINE`, 2048) and a silent loss of emphasis on every long JSON row and
wide SQL statement — and it left `MAX_ROW_BYTES` naming no limit a symmetric pair could
reach, so raising it to widen coverage changed nothing. Which budget applies is decided
inside `alignment_fits`, from the row counts `SideWeight` carries, so neither caller has
to know there are two.
They live together in `word_diff` with the `const _: () = assert!` block that keeps them
consistent, and `emphasize_rows` asks all three through one `alignable` predicate — ONE
call, the O(1) floor over the row counts included, so the block path and the pair path
cannot answer differently about the same rows and a later caller cannot get the expensive
form by forgetting the cheap one. It returns the COST rather than a bool, because
affording ONE alignment and affording every alignment a window asks for are different
questions: `word_diff`'s budgets bound one table, and a block only has to OVERLAP the
window to be decided, so a rewritten region holding three or four near-maximal blocks paid
three or four full tables on a single frame loop. `diff::emphasis::MAX_PASS_CELLS` bounds one
`emphasize_rows` pass at about one maximal table; the first alignment of a pass is always
allowed, so a block larger than the budget still makes progress. Nothing is refused for
good — a block over the budget is left **entirely** undecided, its pairs included, and a
later frame aligns it whole. Letting it fall through to the pair path instead would put a
per-frame budget in charge of how a block is RENDERED, so the same diff would look
different depending on how the reader scrolled into it.
The question is asked about a BLOCK rather than a row because aligning a block whole is
quadratic in the block where pairing its lines is linear in it (a 57-row block: ~1M cells
whole, ~70k paired), so a block that cannot afford one table falls back to pairing its
runs 1:1, which costs the sum of the pairs' tables. Pairing needs equal-length runs — an
oversized UNEVEN block gets nothing, and is marked decided so it is not re-weighed every
frame — and is computed only for the pairs the window reaches (derived arithmetically, not
by testing every pair of the block; the whole-block path is window-gated too, since it
writes a block at a time and a large rewritten region holds many blocks). Because the
weight bounds the table exactly, an alignment never refuses a block for SIZE — a
`debug_assert` in `block_emphasis` holds the caller to weighing it, rather than a `None`
nobody could tell from "nothing changed". Within the table, the common prefix and suffix
are matched off before it is built: they are what a rewrap leaves behind, so the quadratic
fill runs over the part that actually differs. A pure deletion — a `-` run with no `+` run
after it — is left alone on both paths; with nothing to align against every token comes
out changed, which is a solid highlight rather than information. That is
`alignment_fits`'s own answer, not the driver's: a side of NO ROWS weighs 0, and refusing
it there is what makes the predicate's "the whole question" claim true — carried in
`emphasize_rows` instead, only the one caller that remembered it was covered, and the
block was never marked decided, so it was re-weighed on every frame it stayed on screen.
The `DiffLines`-aware driver `emphasize_rows` lives in `src/diff/emphasis.rs`, and is
**lazy per viewport**: each row's emphasis is a `RowEmphasis` slot (unset = not
computed, as an unset `RowSpans` slot is), and `ensure_visible_word_emphasis` fills only the
rows around the visible window — plus any pending scroll target — every frame.
So the toggle-off path never pays the LCS, and no whole-diff LCS pass ever runs
anywhere, no matter the diff size; installs and the toggle just nudge a repaint.
**The LCS is what that bounds — with the block cap — and the block SCAN is a separate
bound this file used to claim it covered.** A change block is `Del* Add*`, so an added
file is ONE block spanning the whole file, and `emphasize_rows` must know both runs'
true lengths to align or pair them — so a viewport parked inside such a block walks its
full length in kind checks every frame. A window holding no `Del`/`Add` at all returns
before the walk, which is the case that never needed it; bounding the rest means
recording each block's boundaries once per diff, in the sparse shape `wrap::WrapIndex`
uses, and that index does not exist).

The big picture, ahead of the detail sections below:

- **The commit-graph layout (`src/graph.rs`) is the subtle part** — lane/pipe
  tracking with a load-bearing "first parent always continues straight"
  invariant. Its test suite uses fake OIDs (`oid(n)`), so no real repo is
  needed; change it only with those tests green. It is its own module because
  that is exactly what it needs to be asked of it: nothing there touches
  `GitkApp` or egui, so the boundary is the compiler's rather than a convention.
- **Startup is latency-critical** (the window should be up before anything
  expensive finishes; the old "sub-200ms" figure is no longer claimed anywhere
  user-facing, but the budget it implied still governs this code): heavy/IO-bound
  work is prefetched on threads or deferred — never run inline in
  `GitkApp::new`. See **Startup & timing**.
- **Immediate mode means explicit virtualization:** the commit list and diff
  pane both virtualize with egui `show_rows`, and diffs compute +
  syntax-highlight asynchronously off the UI thread.

### Data Layer (`src/history.rs` + `src/diff.rs`)
- `load_commits()` — **two walks, one order**. The plain scope and `--all` go through
  `topo::TopoWalk` when the repo has a commit-graph it can use (`topo_oids`):
  generation numbers make a lazy topological walk exact, so 200 rows off a
  1.47M-commit kernel clone cost 1.0s instead of 45s, and 423ms instead of 44.8s
  under `--all` (which git itself answers in 3.1s). Every other scope, every repo
  without the file, and every graph the walk refuses, falls back to the `git2`
  revwalk. **Whether the lazy path was taken is only knowable from inside that
  choice** — a graph existing does not mean the walk accepted it — so nothing
  predicts it from the side; see the provisional walk under **Startup & timing**. Both produce `git log
  --graph`'s order — see **The commit order** below. Precomputed ref map either way
- **A path filter is its own walk on top of that one** (`filtered_walk`, driven by
  `lazy_filtered_walk` then `sorted_filtered_walk`): keep the commits whose diff
  against their FIRST parent touches the pathspec, then rewrite each survivor's parents
  to its nearest surviving ancestor, or every kept commit lands on its own lane. The
  two drivers differ only in where the oids come from, so the kept rows are the same
  subsequence either way — which is what makes the lazy one a speed change and nothing
  else. **That rule is neither of git's**, and the plan this came from said it was:
  `--full-history` keeps a commit differing from ANY parent (so it keeps a merge whose
  conflict resolution took the mainline's side, which gitkay drops), and the default
  simplification drops a merge treesame to any parent (so it drops a merge that brought
  a change in, which gitkay keeps). Both checked against git on fixtures built for the
  two shapes. gitkay's rule is the one that matches the DIFF PANE: every row in a
  filtered view has a non-empty diff under that pathspec, and no row is listed whose
  pane would be blank. The lazy driver **runs to completion**, and used to be bounded:
  a filter, unlike every other scope, need not stop early, and the lazy walk once cost
  more per commit than the sorted one, so past a share of the repository being wrong the
  slow way was cheaper. Reading parents from `CDAT` inverted that — the per-commit work
  is now the same code on both drivers, and what differs is a fixed cost each pays once
  (the walk's own traversal, 5.5s over 191k commits and 13.3s over all 1.465M, against
  libgit2's 59.8–72.4s ordering pass). On a kernel clone the lazy filter is 9.5s against
  89.6s on a real path, 31.1s against 86.0s without changed-path filters, and — the row
  the budget existed for — **43.1s against 170.3s on a mistyped path that walks
  everything**. See `lazy_filtered_walk` for the table.
  A ruled-out commit's object is **never read**: the loop needs only its parents, for
  the rewrite to chain through, and the lazy walk hands those over with the oid
  (`TopoWalk::next`) having read them once to build the indegree. On the kernel clone
  that is 190,618 of 191,485 commits. The sorted driver has none to offer and pays
  nothing for it, libgit2's ordering pass having already parsed every commit.
  Both drivers consult the **changed-path Bloom filters** when the repo has them
  (`PathBloom` → `commitgraph::ChangedPaths`), which is what turns the per-commit tree
  comparison into a few bits: on that clone, 190,618 of 191,485 commits ruled out and
  the touch test down from 7.0s to 1.2s. Its keys are built once, so `--follow` (whose
  path moves) and a glob (which git never hashed) decline; a graph without `BIDX`/`BDAT`
  — what `git gc` writes — declines too
- `load_commits_tail()` — incremental extension for the plain (no path filter,
  non-reflog) scope: re-runs the same deterministic walk (`history_revwalk` is the
  single walk config — both walks must order identically for the resume to be sound),
  skips the loaded prefix cheaply (oid iteration only, anchored on the last loaded
  real commit's oid), and builds only the new tail. Returns `None` for scopes whose
  parent rewrite / `@{n}` numbering are whole-list computations, or when the anchor
  moved (repo changed) — callers then do a full walk
- `build_ref_map()` — single pass over all refs, O(refs) instead of O(commits × refs)
- `get_diff_data()` — diff lines with syntax classification + file list with per-file stats and line offsets.
  **What a finished build is worth is ONE question, `DiffData::outcome()`, with three
  answers (`BuildOutcome`):** `Faithful`; `Failed` — a git error returned
  `DiffData::empty()`, no rows where a real build always has its header; and `Incomplete` —
  rows, but a textconv driver could not be run or looked up, or an unreadable blob cut the
  patch pass short. Every consumer matches all three with no `_` arm — `cache_diff`,
  `worth_persisting`, `warm_row`, `built_stats`, the two arrival call sites and the git
  reload — so a fourth kind does not compile until each decides what it means there; and
  both caches log a refusal in one wording, `BuildOutcome::reason`. It was a public field
  read in some places and a method in others, and adding the second kind meant finding
  every site by hand. Two reactions differ on purpose, each stated on its arm:
  `built_stats` counts a `Incomplete` diff (the sidebar beside the cell shows the same
  fallback), and `warm_row` latches only a `Incomplete` row as unconverted (a `Failed` one
  is a transient error with nothing to say about the next try). A failed build is kept
  out of the LRU (`cache_diff`), the persistent store (`worth_persisting`) and every stats
  harvest (`diff::built_stats`): served from any of them, a transient error (EMFILE, a pack
  replaced under `git gc`) became a blank pane on every revisit and a "0 files" cell that
  stood as a real answer. **Nor is one installed**: a failed build the reader is waiting
  on clears the pane (`arrival`, rows 2 and 8). Installed, the empty diff became the key
  on screen, and `load_selected_diff`'s identical-key return then refused every retry.
- **`hide_deleted` (toolbar) drops a fully deleted file's ROWS, never its entry.**
  `hidden_deletions` answers once per build — `Deleted`, and no other delta on its path,
  since libgit2 splits a typechange into a delete and an add sharing one (gitkay sets no
  `include_typechange`) — and every emit site applies it through one `DeltaEmit`
  (`src/diff/patch.rs`): the sequential print, a split worker and the textconv sweep each
  open a delta through it, and a hidden one counts its lines (`count_patch_line`) without
  keeping them — converted rows included, written and given back (`DeltaEmit::write`) —
  leaving the bodyless entry (`diff_line_idx: None`) `ignore_ws` already produces, its
  counts intact. So the sidebar's `-N`, the diffstat block and the stats column do not
  move with the toggle. **The two generators stay two**: the sequential pass streams
  `Diff::print`, where `Patch::from_diff` — what a split worker must use, one delta at a
  time — holds every line of its delta in libgit2 before printing one, ~60 B a line on a
  single-delta diff that cannot split anyway. **The merge takes a worker's entry through
  `FileEntry::absorb_patch`, which destructures it exhaustively**, so a field added to
  `FileEntry` does not compile until it is classified there; it was three assignments by
  name, and its counts were once gated on a non-empty part, which brought every hidden
  deletion back `-0` on any commit large enough to split.
  **With rename detection off, a rename's old half IS hidden** — deliberately: git
  itself then shows a rename as a delete and an add on two paths, and only a SHARED
  path (the typechange split) is spared.
  `both_patch_passes_hide_a_deletion_alike` pins both passes; note it builds with
  `BuildEnv::SPLITTABLE`, because without `may_split` `parallel_patch_workers` declines
  and the "split" iteration silently runs the sequential pass.

### Startup & timing
Startup work is structured so the window paints as soon as possible; the heavy/IO-bound
parts run off the window-creation critical path. Threads: `gitkay-history` (+
`gitkay-history-quick`, `gitkay-slow-walk`), `gitkay-probes`, `gitkay-fonts`,
`gitkay-prewarm`, `gitkay-highlight` (one, long-lived; `gitkay-highlight-pass` only as its fallback),
`gitkay-fg-{i}`, `gitkay-prefetch-coord` / `-{i}` / `-heavy-{k}`, `gitkay-colour-{k}`, `gitkay-cache-prune`,
`gitkay-drop` (one, long-lived, spawned on first use; see `src/reaper.rs`).

**> Most of what follows was found by MEASUREMENT, and several plausible
"simplifications" have already been tried and were wrong. The measurements and the
failed attempts are not written down anywhere — so treat each invariant below as
the whole of the evidence, and change the startup path, either work pool or the
diff store only with a fresh measurement in hand rather than on an argument that
one of these could be simpler.**

The invariants:

- **No IO runs inline in `GitkApp::new`** — window creation blocks until the creator
  returns. Everything expensive is prefetched on a thread or deferred to a later frame
  (`pending_fonts` / `apply_pending_history` / `StartupDiff`).
- **The FALLBACK history walk is not cheap and must never be awaited.** *Any* sorted
  libgit2 revwalk parses the whole history before yielding row one — 1.6s on a
  67k-commit repo, **45s and 1.79GB of peak RSS on a 1.47M-commit one**, regardless of
  the row limit. Do not "simplify" the deferred install back to a blocking `recv()`.
  The lazy walk is fast, but it does not cover every scope and needs a file the repo
  may not have, so the deferral protects the case that still happens.
- **libgit2 cannot be made lazy, and a commit-graph does not help it ORDER.** Measured
  45.1s without the file and 45.3s with it, on the same repo and query. Nothing in
  `git2` exposes the format either. That is why `commitgraph.rs` parses it and
  `topo.rs` walks with it, rather than either being a flag passed to libgit2. **It does
  read the file for parents**, though — a hand-written test fixture whose parent columns
  said "no parent" truncated `git2`'s own revwalk to one commit — so a fixture graph
  must describe its commits truthfully or the walk a test compares against is the wrong
  one (`test_repo::write_graph_of` fills every column from the real commit).
- **gitkay does not write a commit-graph, and keeps no generation cache of its own** —
  it says the file is absent and names the command (`commit_graph_advice`, its own
  `warn` line under its own latch, `GRAPH_ADVICE_REPORTED`). **That line quotes no
  measurement**: the reader cannot act on a file size, and a line of figures about
  somebody else's clone reads as diagnostics about gitkay rather than as a suggestion
  about their repository. It says what the thing IS — a standard git file, which `git
  gc` writes unasked, so a fresh clone has simply not got one yet — because "no
  commit-graph" is not a fault the reader caused. The numbers stay in that function's
  doc, which is where they justify the advice rather than deliver it; the two claims
  about git's own behaviour there were verified against git 2.55.0, not read off the
  documentation. That gitkay writes none is a measurement, not a preference: traversing the kernel's history through `git2` to compute generations
  costs **62.8s** against the 45s walk it would replace, because `find_commit` parses
  every commit object out of the pack — the exact cost the format exists to eliminate,
  and what lets `git commit-graph write --reachable` do the same job in 35s. So a cache
  would make the FIRST open of a graph-less repository slower than doing nothing, and
  only pay from the second launch — which is when one `git` command would also have
  paid, faster, and to every other tool's benefit. There are **four cases**, because a
  path filter also wants the changed-path index, which only `--changed-paths` writes, so
  a repository whose graph lacks one is worth a word — but only when a pathspec is what
  was slow. **Each half is gated by the code that would do the gaining, and neither
  gate is re-derived from the scope.** `topo_scope` gates the LAZINESS — naming a fix
  for a scope that would ignore the file is a false promise, which is why the line did
  not exist before the lazy walk did. `PathBloom::applicable` gates the INDEX, and it
  is a wider scope but not every scope: `sorted_filtered_walk` opens the filters for a
  range as readily as for the plain one, so a range saves the same tree comparisons
  whether or not a graph exists — but `--follow` moves its path as the walk descends
  and a glob is not a path git ever hashed, and `PathBloom::of` builds keys for
  neither. Both were being offered `--changed-paths` — minutes of writing for a file
  their walk declines — while `commit_graph_advice` asked the *scope* about the index
  instead of asking `PathBloom`; that predicate is `applicable` precisely so the two
  cannot drift, and a fourth decline reason added to `PathBloom` reaches the advice by
  construction. So a filtered scope gets an answer whether or not it would walk lazily
  and whether or not a graph exists, but only where something would read the file, and
  the sentence it gets promises exactly the halves its own walk would gain. Same lesson
  as `WalkCost::of` below: the fact belongs to the code that acts on it.
- **A slow walk says so WHILE it runs, not only once it is over** — the end-of-walk
  report arrives 57s after the window on a 1.47M-commit clone, by which time the wait it
  explains is finished. `arm_slow_walk_notice` is a thread the two slow branches arm
  (`SLOW_ORDERING_NOTICE`, `SLOW_FILTER_NOTICE`) that waits out `SLOW_HISTORY_WALK` and
  speaks only if the walk is still going; the walk's own stack frame owns the sender, so
  every exit path — panic included — cancels it, and nothing is ever sent through the
  channel. It cannot be predicted, only timed: the same branch is 17ms at 13k commits.
  The advice goes to whichever reporter gets there first, which is why it has a latch of
  its own, taken only when there is something to print — latching on a scope with no
  advice would silence the next scope that has some.
  **No early sentence may describe the window**: the notice fires at
  `SLOW_HISTORY_WALK` and a stand-in lands at `PROVISIONAL_HISTORY_DELAY`, 300ms
  earlier, while a watcher rebuild leaves the PREVIOUS list up for the whole walk — and
  the thread reporting knows neither. It shipped saying "before the first row can be
  drawn" over a list that was already on screen. What each sentence names is the work,
  plus the stand-in where one was arranged.
  **Which sentence, and whether there is one at all, is the WALK KIND's answer rather
  than the branch's.** A branch declares a `WalkKind` where it begins; that arms the
  notice (`early_notice`, `None` for the lazy walk) and it is what the branch's `Walked`
  is built from at the end. Those were two independent statements — a literal chosen by
  hand at the top, a variant produced fifty lines below — so one walk could be described
  two ways, or, worse, a branch could arm nothing and leave the window silent for the
  whole 57s. A branch that declares no kind now fails to compile.
- **Every input to the report is a fact the walk RECORDED, and the scope is not one of
  them.** `WalkCost::of` takes a `Walked` and `stood_in`; reading either back off the
  scope has been wrong in a way that reached the screen. `Walked` is **produced by the
  branch chain as an expression**, not written into a `let mut` above it — a default
  there is a fact held by convention, and a fourth walk strategy would inherit "sorted"
  for free and report itself as an ordering pass, which is the same mistake as inferring
  it, arriving from the default instead. `Walked::Lazily` makes the report answer `None`:
  a lazy walk crosses the 500ms threshold on a large repository (660ms for 200 rows on
  that clone, the rest being each row's own commit read out of the pack) and was handed
  the sorted walk's sentence, "the whole history walked and sorted" for a walk that did
  neither, SPENDING the once-per-process latch on the one case with no lever to name.
  `stood_in` is whether a provisional list was actually arranged, where
  `provisional_scope(scope)` is equally true of a rebuild that runs none and so promised
  a "best-effort pass" that never happened. Same lesson as the provisional walk below: a
  commit-graph existing says nothing about which walk ran.
- **`Sort::NONE` is WRONG — do not retry it.** ~150× faster and emits *parents before
  children* on git.git past row 252, which breaks the graph layout invariant. Test any
  ordering change against git.git at 700+ rows, checking parent-before-child.
- **The provisional walk is an approximation, and it is TOLD when it is needed rather
  than predicting it.** A provisional list (`CommitList::is_provisional`) blocks the scroll extension until the
  real walk lands; it is deliberately unmarked in the UI. Its whole purpose is covering
  an intolerably slow walk, so racing one that is both exact and fast could only
  reintroduce the reshuffle it exists to avoid — but "is the real walk the lazy one?"
  cannot be answered from the side. It was, by asking whether a commit-graph exists,
  and existing is not the question: `TopoWalk` refuses a file it cannot read a parent
  out of, `load_commits_inner` then falls back to the sorted revwalk, and the
  stand-in had already been declined — a blank window for the 57s that walk takes on a
  1.47M-commit clone. So `load_commits_inner` sends a `ProvisionalGo` at the moment it
  enters the sorted branch, and the quick thread blocks until it arrives; a dropped
  sender (lazy path taken, walk dead, scope ineligible) ends that thread having sent
  nothing, which the deadline already handles. Waiting costs nothing — the go-ahead
  precedes the ordering pass, so the two overlap exactly as they did when they raced.
  Only the scope gate is asked ahead of time (`provisional_scope`, at the one place the
  channel is created), because it is a property of the command line and not of the
  walk. **The sender exists only once the quick thread really spawned**, so `Some(go)`
  means "something is waiting to stand in" by construction: built before the spawn was
  known to succeed, a failed spawn left the walk reporting a best-effort pass over a
  window where nothing was ever displayed. That thread also opens its `Repository`
  BEFORE it waits, so the open overlaps the real walk's prelude instead of landing in
  front of the stand-in — one wasted open on the lazy path, against tens of ms off a
  blank window with a 200ms budget.
- **A scroll extension must come from the same walk as the prefix it extends.** Not an
  optimisation: resuming a topological prefix from a date-ordered walk would splice two
  orderings and draw a parent above its own child. `load_commits_tail` picks its walk
  the same way `load_commits` does, and the anchor check is a second line, not the
  first.
- **Speculative work stands down until the first diff is on screen**
  (`awaiting_first_diff`) — and that predicate must ask `StartupDiff` too, not just
  `diff_load_started_at`: the first frame paints the list before dispatching any diff.
- **The work pool is an actor.** One `Coordinator` thread owns every scheduling
  decision and its fields are private; `PoolHandle` is the only way in. No mutexes, no
  lock ordering. Do not spawn a pool per dispatch — concurrency was unbounded that way.
- **The heavy lane is separate threads, admitted against memory**, with two bounds that
  fail differently: our own commitments against a budget fixed at startup (stops a
  stampede), and one row's need against a live reading (notices a busy machine). Do not
  swap those pairings — each has already been a bug. The budget fixed at startup is `HEAVY_SHARE_PERCENT` (25%) of `mem::usable_bytes`, not all of it — measured: with all of it, eight single-blob warms on a 23 GB-spare machine peaked the process at 9.1 GB — and the thread count follows it (`prefetch_heavy_workers`). **A row that does not RUN must
  still log**: everything that runs logs twice and everything that waited logged
  nothing, so a commit left cold — and its stats cell left blank — was indistinguishable
  from one never queued. `report_outstanding` (queue depth, on change) plus a line for
  each way `next_heavy` declines.
- **The patch pass splits across threads for the build a reader is waiting on**, and
  only there. Each worker opens its own `Repository` and rebuilds the diff — git2's
  `Diff` is not `Sync`, so there is nothing to share — then generates its share of the
  deltas with `Patch::from_diff(i)`, which is byte-for-byte what `Diff::print` emits for
  that delta (pinned over a binary, a rename, a typechange and an `ignore_ws`-suppressed
  delta, because git2 documents `from_diff` as returning `Ok(None)` for a binary file
  and the fixtures say otherwise). Measured end to end through `get_diff_data` on a real
  repository of gigabyte blobs — and in the running app, where the build
  `performance.md` records at 74.1s now takes **17.4s**: **80.1s → 17.9s (4.5x)** on a 37-file 3.2GB commit,
  3.7x on a 16-file 2.5GB one, and **1.00x on a single-blob commit**, which is the shape
  that cannot gain and does not lose.
  **Workers CLAIM their next delta from a counter rather than taking a fixed share.**
  Deltas differ enormously in cost — one file was 14.4s of a 54.1s pass and the next
  14.0s — so a round-robin split loses to whichever worker draws two heavy ones: it
  measured 2.75x where claiming measures 3.67x, on the same commit, against a floor of
  3.76x.
  `RowCostProbe::parallel_ceiling` is `total / max` over BYTES and is a **lower bound**
  on what is available, not an upper one: cost tracks changed lines as much as bytes, so
  the largest blob is not the slowest delta — measured 55.7 MB/s for an 871MB file
  against 17.9 MB/s for a 97MB one in the same commit, which is why all three
  multi-delta commits beat their byte ceiling. The real floor is the slowest single
  delta.
  **Every clause of `parallel_patch_workers` is load-bearing**, and two of them are not
  obvious. A worker rebuilds the diff, so the source must be a TREE — a commit or a
  range — since a rebuild over a moving working tree could see a different delta list
  and attribute one file's rows to another; and the rebuild re-runs `detect_similar`,
  which is ~300ns on a commit of modifications and **6.29s** on one made of add/delete
  pairs of large blobs, so the pass that just ran hands its measured cost forward
  (`DETECT_SIMILAR_COST`) and a build that paid it does not split. The size gate is
  **bounded** (`PARALLEL_PATCH_PROBE_DELTAS`): an odb header read per side of every
  delta measured 26ms on a 1000-file commit whose whole build was 66ms, which is a tax
  on the shape with nothing to gain, and stopping after 64 deltas takes it to 1.4ms.
  A worker that cannot reproduce the delta list abandons the attempt and the sequential
  pass runs — the only answer that cannot render the wrong file's rows.
  **The split doubles peak memory, and `workers_within_memory` is what scales that
  with the machine.** Measured on a 2.49GB commit: 3.82GB resident sequential against
  7.59GB split, because the workers hold their deltas' blobs at once where the
  sequential pass holds one at a time — and the foreground build is deliberately not
  admitted against memory, being the row the reader clicked, which was safe while it
  read one delta at a time. Every worker is charged the largest delta doubled (`diff::BLOB_HOLD_MULTIPLE`, the
  one charge the heavy lane's `heavy_need` makes too), against
  the same live `mem::usable_bytes` reading the heavy lane uses, so a constrained
  machine degrades toward the sequential pass. **It is not a cap on the peak**: six
  workers and eight both peaked at 7.59GB there, the commit's bytes sitting in three
  dominant deltas that any worker count above three has in flight together. Capping
  that needs admission per DELTA, which is `heavy_fits`'s shape and wants its own
  measurement.
  **The size gate reads every delta, and a 64-delta cap was tried and removed.** It
  looked free — the probe is an odb header read per side, and capping took an all-loose
  1000-file fixture's gate from 26ms to 1.4ms — but it declines any diff whose bytes are
  spread thinly, and that is not the shape with nothing to gain: the kernel's SPDX sweep
  is 11,139 files with no delta over 616KB and splits **2.60x**, which the cap gave up
  to save 58ms of a 3.58s build. Uncapped the cost is self-limiting, the probe and the
  build both scaling with the delta count — 0.46% of a 2,044-delta build, 1.6% of an
  11,139-delta one, and two deltas' worth on the blob-heavy commits, which exit early.
  Two things a split pass must carry back that the sequential one reads off the shared
  diff afterwards: the per-file counts, and the **binary sizes** the diffstat block
  prints, which libgit2 fills in as it loads each blob and so exist only in the copy of
  the diff that did the loading.
- **A diff's cost tracks bytes read, not changed lines** — a 3-line patch inside a 265MB
  file is ~11s. Rows are probed (`diff::probe_row_cost`) before being built, and a
  driven row (textconv) is costly whatever its size. **Rename detection reads those
  bytes a SECOND time**: `find_similar` hashes blob content to score add/delete pairs,
  which roughly doubles the build on a commit made of them (~25ms/MB; four 128MB files
  measured 12.8s) and costs ~300ns on a commit that only modifies files. So the
  dimension is `total_blob_bytes`, not `deltas` — an earlier version of this file
  guessed the opposite from `rename_limit`, which bounds the file count and not the
  bytes. `scoped_diff` logs the split past `SLOW_DETECT_SIMILAR`. **One type carries
  that measurement both ways**: `RowCostProbe` is built from the odb headers *before* a
  build (`probe_deltas`, what the scheduler decides on) and read back off the pass's own
  `DiffFile::size`s *after* one (`from_built_sizes`, what the slow-build report and its
  `parallel_ceiling` print), with `charge_delta` the one place the three dimensions are
  accumulated. `max_delta_bytes` counts a DELTA and not one side, because a delta is
  what xdiff holds at once and what a parallel patch pass could never split — it is the
  floor the ceiling is taken against.
- **A commit oid does NOT determine its diff.** The persistent store's `StoreContext`
  folds in the git dir, an attributes fingerprint, the diff-affecting config and the
  crate version. That list has been wrong three times — extend it, don't trust it.
- **Every diff-load worker exit reports a `DiffLoadResult`** — success, failure,
  supersession or panic. The pane loader's wait and its record of running loads both
  depend on it. An adopted wait has no worker to report: it relies on the warm's claim
  instead, the drain dispatching the foreground load once that claim is gone with nothing
  installed (see `pane_loader.rs` under **Architecture**).

### The commit order

**Both walks show `git log --graph`'s order, which is `--topo-order`, not date
order.** The distinction is visible and was wrong here until recently: date order
stacks a maintainer's merges together and pushes what they merged hundreds of rows
below, where topological order shows each merge followed by the commits it brought
in.

The evidence is git itself, and any change here owes the same: on a 1.47M-commit
kernel clone gitkay's old `TIME | TOPOLOGICAL` matched `git rev-list --date-order`
exactly, and shared only **82 of the first 120 commits** with `--topo-order`.

Two implementations produce it and they must not disagree:

- `history_revwalk` sets **`Sort::TOPOLOGICAL` alone**. Adding `Sort::TIME` is what
  produced date order. Verified against `git rev-list --topo-order` on five
  repositories, including the two where the sortings actually differ — so the
  agreement is not an artifact of linear history.
- `topo::TopoWalk` is Kahn's algorithm with a **LIFO** ready-queue, which is git's.
  The stack is the whole distinction: a merge pushes parent 1 then parent 2, so
  parent 2 pops first and the walk descends into the merged branch. A date-ordered
  queue in the same algorithm gives `--date-order` back.

**Speed may depend on a cache file; order may not.** A `git gc` writing a
commit-graph in the background must change how fast the list appears and nothing
about what it says.

**`TopoWalk` takes a commit's parents from `CDAT` where the graph holds it**, and from
the object only for the tip region a stale graph does not cover. That is 24.1s → 4.5s of
walking on a filtered pass over the kernel clone, `find_commit` being a commit object
parsed out of the pack against an 8-byte read beside the generation. Verified against
git after the change: 2,000 and 10,000 rows of the plain scope and 2,000 of `--all`
(945 refs) byte-identical to `git rev-list --topo-order`, and a filtered walk's 100 kept
rows a strict subsequence of git's full 1,465,159-row order.

**What that gave up is the ancestry-closure check, deliberately.** Reading real parents,
the walk could see a graph holding a commit but not its parent and decline; read from
`CDAT` a parent is in the graph by construction, so such a file instead reads as a root
and the walk stops there — a short list rather than the ancestor-above-descendant
inversion the check prevented. git writes no such file, and git and libgit2 trust these
columns the same way. A record that cannot be READ — a position past the end of the
chain, an `EDGE` run that never ends — is still refused, all-or-nothing.

**Under `--all` the tips are the order** — the walk seeds its stack with them — and
git's are its starting points sorted by COMMITTER date, newest first
(`commit_list_insert_by_date` over refs taken in `for_each_ref` order), with the
refname as the only tiebreak. `history::topo_tips` reproduces that, sorting the
refnames itself rather than inheriting libgit2's iteration order, and takes the same
ref set `history_revwalk` pushes: `refs/heads/*`, `refs/remotes/*`, `refs/tags/*`,
plus HEAD for the detached case. That set is narrower than `git rev-list --all`,
which walks everything under `refs/` — so an oracle run on a repository holding
`refs/stash` or `refs/notes/*` must name the tips explicitly (`--stdin`) rather than
pass `--all`.

**A tip is routinely another tip's ancestor** (every tag on a commit the branch
descends from) and is then not a starting point at all. git drops those before it
starts, by computing indegrees down to the lowest tip's generation — a whole-history
pass on a repository with an old tag, which is the pass this walk exists to avoid.
`TopoWalk` seeds them anyway and filters at the moment one is POPPED, when the
generation floor has just made its indegree final; the emitted sequence is
unchanged, because dropping a stack entry that could not have been emitted there
disturbs no order. Verified byte-identical to `git rev-list --topo-order` over the
whole history of four repositories carrying 156–452 tags, and at 200/1,000/10,000
rows on the kernel.

`topo_scope` is deliberately narrow — the current-branch scope and `--all`, with or
without a path filter. Nothing about a range or `--follow` is beyond the walk; what is
missing is the VERIFICATION. Widening it owes an oracle run against `git rev-list
--topo-order` for that scope, not an argument. A path filter's own oracle is one step
removed, since its keep-rule is not git's (see **Data Layer**): what is checked is that
the kept oids are a SUBSEQUENCE of `git rev-list --topo-order`, and that the lazy and
sorted drivers keep the same rows with the same rewritten parents.

### Graph Layout (`src/graph.rs`)
- **Pipes**: `Vec<Option<(Oid, color_index)>>` — fixed column slots, `None` = empty
- **Algorithm** per commit:
  1. Find matching pipe(s). Multiple matches = convergence → merge lines + clear extras
  2. Clear node slot. First parent reuses node column (same color). Even if parent tracked elsewhere, keep both — convergence resolves at parent's row
  3. Additional parents get new lanes in empty slots (tracked as `new_lanes`)
  4. Other active pipes continue straight. Skip `new_lanes` (no vertical stub)
  5. Add convergence lines. Trim trailing empty slots
- **Key invariant**: first parent always continues straight → no false diagonals
- **Color tracking**: per-pipe color index, persists through column shifts

### UI (egui immediate mode)
- **Top panel**: search bar (SHA/author/message/ref), Enter cycles matches, any keypress focuses search, graph auto-scrolls to match. A changed keystroke selects and centers its match instantly but defers the diff load behind `DIFF_LOAD_DEBOUNCE` (120ms of input pause), so typing a word doesn't spawn a diff worker per keystroke; Enter/arrow match-cycling and clicks load immediately, and any direct `load_selected_diff` cancels the pending debounced load. That timer is **one mechanism, not the search bar's own** — the toolbar's context wheel arms it too (`defer_diff_load`), because supersession drops a stale result but never cancels a running build: with the foreground workers free, a burst starts several complete `get_diff_data` runs on the one path deliberately unguarded by `probe_row_cost`, then refuses to cache any of them.

  **A hash reaches past the loaded rows** — the **reveal**. Its state, and the
  history-load protocol it rides on (the epoch, the in-flight flag, the cached walk,
  whether the list is complete), are one module, `src/history_loader.rs`
  (`HistoryLoader`): pure, told events with a `Rows` snapshot of the commit list —
  `query_changed`, `page`, `look`, `dispatch`, `arrive` / `settle` around a landed
  result's install, `loaded`, `rebuilt`, `installed_startup` — and answering
  `HistoryDispatch`es for the app to send and a `Settle` saying whether to jump. Its
  suite drives every rule below with fake oids and no repository; what stays in
  `main`'s suite is what needs a real walk (the target found and centred on both
  routes, the cap, a walk that moved, an abandoned walk's rows never appended, a kept
  walk's rows found). The list loads a
  window at a time, so a hash a few thousand commits down used to match nothing until
  the reader had scrolled that far. Typing one now loads the rows down to it and
  centres it. Four conditions gate it (`HistoryLoader::look`): the query is SHA-shaped (`sha_query`: 7–40 hex,
  where seven is git's abbreviation and the floor stops a hash being typed from
  loading per keystroke), no loaded row matched (a loaded match is always preferred),
  the scope is plain or `--all`, and the list is the real one (not provisional, not
  still pending). Whatever installs a new list runs the check again:
  `install_startup_history`, and the `Rebuild` arm of `drain_history_results`, since a
  watcher reload can retire the startup walk before it lands.

  **There are two routes, because the lazy walk caches no oids.** With the walk's oids
  cached, `history_position` looks the hash up and `next_history_page` serves the
  page. With none — every repository with a usable commit-graph, which is most of
  them — `HistoryJobKind::Seek` resumes the walk on a worker
  (`history::seek_commits_tail`) and scans for it. It skips and anchors through
  `skip_to_anchor`, the one step `load_commits_tail`'s resume also takes, so the two
  cannot count the loaded prefix differently. Either answer is an ordinary `Extend`
  through the match **and up to `LOAD_BATCH` past it**, so `CommitList::append` installs
  it and the pending reveal centres it. A load that stopped at the match would leave
  it on the last row, where it cannot be centred. The margin's `max_new` is the whole
  ask, so a load cut short by the true end of the history latches the loader's
  `all_loaded`, and
  only that one does. The cap bounds the search, not the margin: a page cut at the cap
  would come back short and read as the end of a history that goes on.

  Both routes stop at `HISTORY_OID_CAP` and say why they missed, in the bar where the
  match count goes: `not in this history` for a complete search, `not in the first
  200,000 commits` for a capped one, and `searching history…` while in flight.
  `ShaReveal` is that state, in one field. An absent prefix is remembered
  until the list is replaced (a `Rebuilt` landing, or the startup install), so typing the rest of a missing hash
  walks nothing; a capped one is not, since it says nothing past the cap. The prefix
  kept is the shortest one found absent, so backspacing back to it walks nothing
  either. A miss stays on screen until the text or the history changes: a scroll
  extension or a failed load puts it back. A rebuild searches an absent hash again,
  since new commits may hold it, but keeps a capped answer: it almost never changes,
  and asking again walks up to the cap on every `.git` change. Any miss gives way to a
  loaded match, which a rebuild jumps to.

  **A reveal never supersedes another history load.** A watcher rebuild superseded by
  it would be lost with nothing to re-arm it, so it waits (`Queued`) and looks again
  once that load lands, and a load dispatched over a reveal sends it back to waiting.
  A reveal whose own load is lost — the worker failed, or the walk no longer lined up
  and a rebuild came back instead — looks again once (`Retrying`). A second loss ends
  it, so a failing worker is not re-dispatched every frame. A path filter and the
  reflog keep the old "no match": they have no prefix to resume, and finding the hash
  there needs a walk. So does finding it past the cap.

  **A search the reader abandons drops its own load; one still being typed keeps
  it** (`HistoryLoader::query_changed`, on every change to the search text).
  The loader's `walk` holds the prefix the reveal's own load in flight is for, and any other
  dispatch clears it, so `Some` means the load in flight is the reveal's. The walk is
  kept when the new query still needs a load and it and the walk's prefix are
  prefixes of one another — typing more of the hash, or backspacing while it is still
  one. Such a query matches on the path the walk is taking, so the reveal goes
  `Queued` behind it and looks in the rows it brings; restarting from the loaded tail
  on each keystroke reached a deep hash last and, on the cached route, left a deep
  page building per keystroke beside the reader's diff load. A miss for the walk's
  prefix answers a query extending it (absent or capped alike) and is recorded as
  that query's. Anything else abandons the walk: appended, a walk toward the cap for
  a hash since cleared or typed over would grow the list for good, 200k rows and
  ~120ms on the frame loop for nothing. Abandoning bumps the epoch (its result
  is dropped as superseded) and clears the in-flight flag (no current result is
  coming, and the scroll extension's gate must not stay shut waiting for one). A load
  the reveal merely waits on is never abandoned. The two deep loads also stop
  themselves: `history_job` checks the job's own `current_epoch` per oid in a `Seek`
  (`seek_commits_tail`'s `live`) and in a `Hydrate` page, and a superseded job sends
  `load: None`, which the drain drops as stale. **Every history job reports exactly
  once**, superseded or not, which is what lets a test wait for an abandoned job's
  end rather than a clock.

  **The landing is O(tail) on the frame loop**, as every append is. Measured on
  a large data repository at 1.6ms (release) for the 2,627 rows down to row 2,827, before the
  margin added a page to that. Extrapolated linearly, a reveal 200k rows deep costs
  ~120ms in one frame.
- **Central panel**: commit graph + list (`show_commit_list`), virtualized with egui `show_rows` (same mechanism as the diff pane). Lazy loading: 200 initial, +500 on scroll-near-bottom — computed on a `gitkay-history-load` worker (never the frame loop), appended incrementally via `load_commits_tail` in the common plain scope, full background rebuild otherwise. The debounced git-watcher reload takes the same worker path. The history loader's epoch supersedes stale results; both land in `drain_history_results`. An append installs through `CommitList::append` — O(tail), not O(history): the graph layout **resumes** from the stored `GraphLayoutState` (pipes + colour counter) and the lookup maps / search matches extend in place, leaving selection and scroll untouched. The resume is unsound when a previously out-of-scope merge parent lands in the tail (its already-laid-out merge row would gain a diagonal only a relayout can add) — `deferred_parents` tracks those and forces a whole relayout then; `layout_resume_matches_full_layout` pins the parity. A rebuild arrives with its `DerivedHistory` already computed on the worker (`rebuild_load`), so the frame loop only installs it and restores the selection (`CommitList::rebuild`). Which row stays selected across any whole-list replacement — by oid, by position under `--reflog`, row 0 otherwise, and at startup the reader's choice carried off a provisional list but never the app's own pick — is ONE function there (`reselect_row`, plus `install_startup`'s carry-over), where it used to be three install paths each with its own copy
- **Scope notice**: why the view holds less than the command line asked for —
  `history::scope_notice`, pure, one phrasing for both the log line and the screen
  (`refresh_scope_notice` writes both, and
  logs only on a CHANGE so a watcher reload doesn't repeat it). An *invalid* command
  line never gets here: `cli::classify`/`cli::validate` report to the terminal and
  exit before a window exists. What does is a scope that parsed, resolved and then
  selected nothing — a path filter no commit touches, an empty range, a reflog ref
  with no entries, an unborn HEAD — which otherwise paints a blank window
  indistinguishable from a repo that really looks like that. It also covers the one
  shortfall that is NOT an empty window: a lone-range scope whose combined row
  `range_ends` refused, where the commit list beside it looks entirely normal.
  Three properties are load-bearing. It is **derived from the installed list**, not
  posted by whatever noticed, so it cannot outlive the situation — the next walk that
  finds rows produces `None`. It is **not computed for the provisional list**, whose
  emptiness means "still walking", not "nothing matched". And it is **not
  dismissible**: it states what is on screen right now, so nothing can silence a claim
  that is still true. Recomputed at the two places a whole real list is installed
  (`install_startup_history`, the `Rebuild` arm of `drain_history_results`); an append
  can't reach one, since every case is about rows being ABSENT.
  **The one thing it cannot read off the rows is whether a path filter is even
  right**, and that is the reader's most likely mistake — a typo, or a file they have
  created and never committed, looks exactly like a correct filter over a range that
  happens not to touch it. So the WALK answers it (`TipPaths`, carried on
  `HistoryWalk` and `HistoryLoad::Rebuild`): one `Pathspec::match_tree` against the
  tip commit, computed only when the filter kept nothing, on the walk's own thread —
  the frame loop has no `Repository` and opening one there is the IO this app keeps
  off it. libgit2's own matcher, not a tree lookup, so directories and globs answer as
  they did for the filter that selected the commits. `Missing` (all of them) replaces
  the sentence rather than annotating it — "nothing at 'x' is tracked here" is a
  different problem from "no commit touches it"; a partial `Missing` names only the
  half that is wrong; `AllTracked` says the revisions are what exclude it, which is
  the opposite conclusion; `Unknown` (no tip to look in) falls back to the plain
  message. Phrasing stays pure — the loader supplies the fact, `scope_notice` writes
  the sentence.
  It **takes one of two forms, decided by whether there are rows to sit above** —
  which is `commits.is_empty()`, not "did the walk find anything": a path filter can
  leave the working-tree rows behind while selecting no commit at all. With rows it is
  a bar at the top of the list, in the flow rather than an overlay like
  `show_apply_status`, since it must never cover a row whose absence it is explaining.
  With none it is a centred empty state over the panel (`show_empty_scope_notice`, a
  non-interactable `Area` — the panel's space is already spoken for by the empty
  scroll area) carrying a second dim line, `cli::scope_title_suffix`: the same string
  the window title holds, and the actionable half, since it says which token became a
  revision and which a path, and what a path was rewritten to. A strip along the top
  of an otherwise blank window reads as "still loading", which is the one thing this
  must not say. Both wrap rather than elide, neither being scrollable.
  **Only a FAILURE is drawn in the warning colour** (`ScopeNotice::failed`, today just
  the refused combined row): a path filter that matches nothing is gitkay doing exactly
  what it was told, and painting that yellow teaches the reader to read the colour as
  decoration. That severity is a property of the notice; where it is drawn is a
  property of the list — they coincide today and must not be collapsed.
- **Commit-list stats column**: each row's files-changed / `+`/`-` counts, from
  `diff::commit_stats` — the same `scoped_diff` prologue the pane's own
  `build_diff_data` runs (options, builder, rename post-pass), so the column can
  never disagree with the sidebar and a new pipeline stage reaches both by
  construction. Computed on the **shared work
  pool** (`src/prefetch.rs`) as one
  `Job::Stats` per row, and recorded in the **stats ledger** (`src/stats_ledger.rs`,
  `StatsLedger`) — an oid-keyed map that survives history rebuilds because a real
  commit's diff is immutable. **The ledger is the only writer of the column's numbers**:
  a dispatch, a landed job, a harvest, a pane install, a settings, driver or config
  change and a `.git` reload are each an event on it, and what it decides comes back as
  a value the app carries out — a `Submission` to turn into jobs, a `#[must_use]`
  `Invalidated` that empties the pool's stats queue. Every rule below was once a free
  function handed `GitkApp`'s fields, and the column went blank for the session through
  writers that reached the map without the rule; owning the state is what makes that
  write impossible rather than remembered.
  They ride in the pool's **top tier**, ahead of every speculative diff: a blank cell is
  visible, a cold cache entry is not. This replaced a dedicated single-threaded
  `gitkay-stats` worker that took one batch at a time — a screenful went through one
  thread in series AND re-dispatch was gated until the whole batch landed, so one large
  commit blanked the numbers of every smaller commit behind it and kept them blank while
  you scrolled past. As queue items they run pool-wide and a slow row costs one worker.
  Two things went away with the batch, and both were scaffolding for it rather than for
  the feature. `stats_inflight` was a UI-owned claim set that doubled as the "a batch is
  running" gate, so any worker exit that skipped its report stranded a claim and silently
  killed the column for the session — `report_batch_failed` existed solely to make
  "every dispatched target reports back" true by construction. The coordinator owns
  that claim now (`busy_stats`), releasing it when the worker reports, and every job
  reports exactly once — a panicking one included — so neither the hazard nor its
  remedy exists. **Do not reintroduce a dispatch gate**: what stops
  per-frame resubmission is comparing the target list against the ledger's last
  submission, which is why an invalidation must clear that list — leave it and the next dispatch
  finds it unchanged against a cleared map and never re-queues, the same silently-stuck
  column by a different route. **A stats result dropped as stale clears it too**
  (`StatsLedger::landed`): a job still running across an invalidation keeps its oid in
  `busy_stats`, so the coordinator refuses the row's fresh job, and once the stale result
  is dropped an unchanged target list would never offer the row again until the view
  moved. **So does a current result that leaves its row still owed** (`stats_satisfy`,
  shared with the ledger's `targets`): switching `line_count` on while a FilesOnly job runs for
  the only owed row had its FilesAndLines job refused as busy, and the FilesOnly answer
  then landed in the current epoch with the target list unchanged. A costly row's
  deliberate FilesOnly answer costs one extra submission, which `measured` refuses. It
  is judged on the landed ANSWER, not the entry: a failed FilesAndLines job leaves an
  older FilesOnly entry standing, and re-opening on that rebuilt the failing diff (a
  missing blob in a partial clone) on every frame.
  That comparison is the gate precisely because it **cannot go stale**: it is recomputed
  every frame from the same state it gates on. A cheaper *precondition* in front of it —
  "skip unless the view moved or the map changed" — has to enumerate every way the list
  can change (the view, the commit list, the map, the config), and missing one strands
  the column blank for the session with nothing logged, which is the same failure the two
  paragraphs above describe arriving by two other routes. So on a **moving** view the
  ~18-row list is rebuilt and resubmitted per frame, deliberately: it changed because
  rows the reader is now looking at have no numbers, which is exactly when the pool
  should be re-aimed, and `submit_stats` replaces the tier so those rows go to the front
  rather than queueing behind the ones being scrolled away from. `view_moved_enough`-style
  hysteresis, as the diff prefetch has, would buy the ~18 hash lookups and empty-`Vec`
  clones back by delaying the numbers where the reader is — the one place this column is
  supposed to be prompt. On a settled view the comparison matches and none of it runs.
  `StatsLedger::dispatch` stays **two-phase**: the visible rows first, and
  `warm_band` — the same band the diff prefetch warms — only once those are all
  known, so the column fills where the user is looking before warming where they might
  scroll. Stats **are** derived from a built `DiffData` — `diff::stats_from_data`, called by
  `cache_diff` on every real commit it caches, which is what stops the same blobs being
  read twice (once for the column, once for the pane), and by `run_stats_job` off a
  persistent-store hit — consulted BEFORE the cost probe, because that probe runs a whole
  `scoped_diff` and with rename detection on a 1317-delta commit that measured **10.2s**,
  paid to answer a question already answered on disk (a miss is ~6-8µs). Losing the cost
  measurement is safe: a stored row is loaded rather than built, and a pruned entry is
  re-probed by `warm_row` and deferred there. A warm sends them ITSELF, as soon as its diff exists and
  **before it colours**: `cache_diff` only runs when the `WarmResult` lands, on the far
  side of a speculative pass that measured 29.6s once, so a row whose counts were known
  at 418ms shipped them half a minute later — and a blob-heavy row, whose stats job
  deferred on the promise that the diff would supply them, is exactly the row that takes
  longest to colour. Safe and not a shortcut: summing
  `FileEntry` is exactly what `commit_stats` returns, pinned by
  `commit_stats_agrees_with_the_panes_own_per_file_counts` over a repo holding a binary
  change and a mode-only change, under both `detect_renames` settings. **An earlier
  version of this file claimed the two counts differ and refused the derivation on that
  basis. It was wrong, and that test was already in the tree disproving it.**
  **That send bypasses `StatsLedger::diff_built`'s gate, so the epoch has to carry the same rule**:
  a warm job is stamped with `Coordinator::band_stats_epoch`, the `stats_epoch` as it
  stood when the BAND was submitted, not the live one. The two must come from the same
  moment because the counts are summed off a diff built under the band's own
  `key.settings` — a band can sit in `ready` while a toolbar toggle bumps the epoch and
  the next `SubmitStats` raises `stats_epoch`, and stamping at claim time then installs
  pre-toggle counts under the current epoch, where `answered()` stops anything
  re-asking and the column disagrees with the pane for the session.
  **Stamping the band is only sound while every queued target belongs to it**, and
  `take_band` replaces both queues wholesale, so there is exactly one hole: `finish`'s
  `TooBig` arm, which puts a row probed under an earlier band back on the live band's
  `deferred`. It is guarded by `Coordinator::band_settings` — the settings the current
  band was submitted under — and a row that does not match is dropped rather than
  requeued. Settings and not a band serial, because a band is re-submitted constantly
  while scrolling and neither thing this guards cares about that: the counts are only
  wrong when the stats-relevant settings moved, and `measured` is oid-keyed with
  `textconv` (a `DiffSettings` field) its only invalidator — so recording that row's
  cost would also re-pin it to the heavy lane just after `note_settings` cleared the
  map to prevent exactly that.
  Harvested (`StatsLedger::diff_built`) only when the diff's `stats_relevant` settings
  and drivers match the ones the ledger counts under, and that guard is load-bearing
  rather than defensive: `stash_current_diff` reaches `cache_diff` with the **outgoing**
  diff, built under the settings a toolbar toggle (or the drivers an edit) just moved
  away from — so without it the just-cleared ledger is repopulated for that one oid with
  the pre-toggle numbers, read as answered, and the column disagrees with the pane beside
  it permanently. The ledger compares against the settings it was last told
  (`settings_changed`) and reads the drivers off the app's one shared cell
  (`GitkApp::diff_drivers`, never a copy), so **the order of the toggle and the harvest
  does not matter**: told first, the ledger refuses the outgoing numbers; told after, it
  clears them (`a_toggle_told_before_or_after_the_outgoing_harvest_leaves_the_same_ledger`).
  Harvesting there also cancels the redundant job: a row whose numbers land stops being
  **owed**, so the next dispatch submits a shorter list and `submit_stats` —
  which replaces the stats tiers rather than adding to them — drops any still-queued stats
  job for it. Whichever finishes first wins; the other is dequeued.
  **A job the harvest beat must not take the numbers back out**, which is
  the ledger's install rule: a result whose `LineStats` has not `answered()`
  never replaces one that has. The deferral in `run_stats_job` sends a `FilesOnly`
  count — i.e. `NotAsked` — on the premise that the row's diff supplies the rest, and
  it can land after `cache_diff` already did. The downgrade is terminal rather than a
  lost frame: that branch puts the oid in the coordinator's `measured`, so
  `SubmitStats` filters the row out of every later submission, while the ledger
  reads `NotAsked` under a `FilesAndLines` want as still owed and re-lists it every
  frame — a cell blank for the session, and the band around it never warmed while the
  row is on screen. `Withheld` is an answer and does install — but never over real
  counts, which the pane's install of a driven virtual row supplies (below). The pathspec `commit_stats` diffs against (`paths` — under
  `--follow`, `CommitInfo::follow_path`, recomputed on every rebuild) is an
  input to the cached value but is part of neither the map's key nor
  `stats_relevant`; a scope-mutating feature must classify that deliberately
  rather than inherit this guarantee. **`DiffCacheKey` has the same gap and it is
  the same rule**: `diff_store::entry_key` folds `paths` in, the LRU key does not,
  and what makes that sound is only that a plain scope's pathspec is fixed for the
  process while a `--follow` path is a function of the oid the key already carries.
  It is deliberately not a key field — recomputing it per key costs an O(commits)
  `diff_paths_for` scan under `--follow`, ~54 times a dispatch, to guard a state
  nothing can currently produce. A commit whose diff fails is recorded as
  failed, not left unknown —
  otherwise the dispatcher re-queues it every frame. An invalidation clears the ledger
  and its last submission and bumps the epoch, and the `Invalidated` it returns empties
  the pool's stats queue; a job running across it keeps its own claim (`busy_stats`,
  released when it reports) and its result is discarded as stale — which clears the last
  submission again so the row is re-offered (see above). Invalidation is keyed on `stats_relevant` — `ignore_ws` /
  `ignore_blank_lines` / `detect_renames` / `detect_copies` / `textconv` — not the
  whole `DiffSettings`, so bumping the toolbar's context doesn't blank the column (nor
  `hide_deleted`, which keeps a hidden file's counts). The oid key is wrong for the two
  **virtual rows**, which keep one sentinel oid forever: a worktree-only edit
  never touches `.git`, so the watcher's reload (which does evict them) never
  fires, and they would show pre-edit numbers beside a pane that recomputed. Their
  diff key carries a content hash, and `StatsLedger::pane_installed` — told where a
  freshly computed diff installs — evicts a virtual row whose hash moved, **whatever
  else moved with it**. A hash change under changed `DiffSettings` is ambiguous (a
  re-layout, or an edit the toolbar click merely triggered the re-diff for), and
  ambiguity resolves toward recomputing rather than toward a number that may be
  wrong forever. So the two virtual rows do blank briefly on a context change,
  unlike the real commits — two diffs, and only while those rows are visible.
  **An eviction supersedes that row's job in flight, and that row's alone**: the epoch
  is monotone with three floors — one an invalidation raises for every row, one a
  `.git` reload (`StatsLedger::git_reloaded`) raises for every virtual row, and one per
  virtual row that an eviction raises — so a job handed out for content that has since
  moved lands under its floor and is dropped, where it used to put the old numbers
  back, answered and never re-asked. A global bump would have dropped every real
  commit's job in flight too, each time the reader looked at an edited row or anything
  touched `.git`. Both evictions also clear the last submission, because a move seen in
  the frame a row's job landed otherwise leaves the target list unchanged and the row
  owed for good — which holds for a failure the reload retries as much as for a
  virtual row.
  **A virtual row's numbers come off the pane's own diff when there is one**:
  `pane_installed` — where the installed diff's content hash is recorded, and old
  numbers evicted if it moved — installs that diff's counts in the same step (when it was
  built under settings and drivers the column counts under, `counts_match`), so the
  numbers are always the recorded content's, and a reload that found the same content
  still answers the row. `diff_built` stays real-commits-only: it also runs for
  the diff being REPLACED (`cache_diff`), which may predate an edit. And while the pane
  is loading a virtual row — `Wait::oid` — the dispatch leaves it out
  (`pane_loading`): its stats job would be a second full worktree diff built only to
  count what the install is about to count.
  A row the pane never shows still gets its stats job, as before.
  Rendering is `draw_stats_cells`: fixed-width cells (`STATS_CELL_CHARS`)
  right-aligned between the summary and the SHA. Fixed width buys
  stability *within* a row — the slot exists before the number does, so a landing
  result never reflows the row and a growing `+` never shifts the `-`. Alignment
  *down the list* is a separate property, and comes from `MetaCols` (below).
  A blank cell is what "not computed yet" looks like, and that is the ONLY thing it
  means: a zero side is drawn as `+0`/`-0` in its own colour (as in the file-list
  sidebar). Omitting it collides with the blank — "this commit only adds" and "the
  worker has not answered yet" would look identical, on a column being read while
  scrolling. `compact_count` caps a number
  at five characters (`123k`, `12M`, and on up to `E` so no `usize` can overflow
  the cell).
  `[commit_list] file_count` / `line_count` choose the cells
  (either enables the column, `stats_cell_count` turns them into reserved width);
  `line_count = false` is **modestly** cheaper, not markedly — roughly 20-45% of
  the column's cost (`StatsWant`). Measured warm, per commit: 15.4ms vs 19.7ms on
  a 67k-commit repo, 7.7ms vs 14.1ms on a 13k-commit one. Both variants build the
  same diff and only `diff.stats()` is skipped, so the file count does NOT "come
  from the tree walk" — an earlier version of this file, the config template and
  the README all said it did, and the measurement says otherwise. What it does cap
  is the tail: the worst commit in that sample took 66ms with line counts against
  24ms without. Rename detection, measured at the same time, is nearly free for
  this column (+0.3ms and +1.3ms respectively), so it is not the lever it looks
  like either.
  "Already computed" is therefore relative to the `StatsWant` being asked for,
  and the ledger's `targets` is where that lives: it skips a cached entry only when that
  entry *satisfies* the want (`LineStats::NotAsked` is exactly "only `FilesOnly` was
  asked for"), so switching `line_count` on re-queues the rows
  instead of blanking the map — the file counts stay on screen while the line
  counts fill in. Switching the whole column OFF still clears the ledger
  (`StatsLedger::configure`), since nothing will read it again.
  `LineStats` has a **third** state for the row that was asked and has nothing to
  give — `Withheld`, produced only by the driven-virtual arm of `run_stats_job` (see
  **Textconv**); the row's real counts arrive when the pane installs its own diff. It is not an `Option` because "not asked" and "asked, none to give"
  differ in whether anything is still owed, and collapsing them left that row on the
  target list forever: the dispatcher never advanced to its band phase while the row
  was visible, and re-ran its whole worktree diff on every landing result. Neither
  blank state is ever drawn as `+0 -0`, which is a real answer with its own colour.
- **Commit-list right-hand columns** (`MetaCols`, measured once a frame in
  `show_commit_list` and handed to `draw_row_text`): stats cells, short SHA, author,
  date. Measuring once a frame **is** the feature. These widths used to come off each
  row's own text — `author_date_x` subtracted that row's author name — so every column
  to the left of the widest field inherited its raggedness, and the SHAs and stat cells
  stepped in and out down the list as the author changed. Each width is now a property
  of the font and the config alone: `SHA_SAMPLE` (short SHAs are always 7 chars),
  `STATS_CELL_CHARS`, the date from `DateCol::sample`, and the author at
  `[commit_list] author_chars` (default 20) `'0'` glyphs —
  a digit rather than `M` or `i` because it sits near the average advance in a
  proportional font and is exact in the default monospace one. `author_chars` is
  clamped **as it parses** (`clamped_author_chars`), so no read site sees a raw value
  and none has to remember an accessor — a clamping accessor was tried and needs the
  field private to be unskippable, which costs struct-update syntax for every test in
  another module.
  A row lays its text out
  INTO those columns and never the other way round: a long author is `right_elide`d
  (colour still hashes the **full** name, so two authors sharing an elided prefix keep
  their own colours), and a row missing a field — the virtual rows have no SHA, an
  unrepresentable timezone offset yields no date — leaves a gap instead of pulling the
  group sideways. **All three fields draw from their column's left edge**, the date
  included: right-aligning it was harmless while every date was `YYYY-MM-DD HH:MM`, but
  relative dates vary in width and right-aligning those moves the raggedness one field
  over instead of removing it.
  `MetaCols::origins` turns the widths into the per-row x positions
  (`MetaOrigins`, whose `sha` is also where the stats cells stop), so the three gaps are
  summed in one place — the row used to derive its own from a bare `40.0` and then
  repeat two of the three as inline literals. Pure, and pinned by
  `meta_origins_lay_the_columns_out_right_to_left`, since a swapped gap reads on screen
  as a few points of drift. The author is laid out **first and
  re-elided only on overflow**, not passed through `right_elide` unconditionally:
  that helper measures by laying out, so every name that fits was laid out twice a frame.
  The group is **clipped** to what the ref chips leave, as the summary always has been —
  fixed columns claim the same ~250–290pt on every row where the old per-row widths
  shrank with a short author name, so on a narrow window `sha` can now land left of the
  chips, and an unclipped draw put the SHA over the graph.
- **The date column** (`DateCol`, carried on `MetaCols`) reads either the commit's own
  timestamp or its age, per `[commit_list] date = "absolute" | "relative"`. It rides on
  `MetaCols` rather than being resolved per row because the date column's *width* is
  measured from `DateCol::sample`, so the style and the width have to answer for the
  same frame. **Both styles format in `DateCol::text`**, from the raw `time` +
  `tz_offset_min` that `CommitInfo` keeps — unlike every other render-derived field
  there, the date is NOT pre-formatted at construction. It cannot be for the relative
  style (an age moves), and pre-formatting only the absolute one would split one
  decision across two types while allocating a string per commit that the relative
  setting never reads. The cost is a `format_commit_time` per visible row per frame
  (~30 rows) in place of a `String` clone — well under the `layout_no_wrap` on the same
  row. `now` is sampled **once per frame** into the `Relative` variant, so two
  rows can never be measured against different instants. The relative form is a **port
  of git's own `show_date_relative` (`date.c`)**, deliberately rather than an
  equivalent-looking ladder: the interesting part is the rounding, and it is not what
  anyone writes from scratch — each rung rounds into the next unit before testing it
  (`(diff + 30) / 60`) and every threshold overshoots (90s, 90min, 36h, 14d, 10w), so
  `90s` reads `2 minutes ago` and `36h` reads `2 days ago`, and 1–5 years takes git's
  two-part `4 years, 11 months ago`. Its test expectations come from **real git output**
  (2.55.0 — a scratch repo, one empty commit per boundary age, read back with `%ar`),
  not from reading `date.c`; re-derive them that way. Width is bounded by
  `datefmt::RELATIVE_DATE_SAMPLE`, which lives beside the formatter that must honour it
  rather than beside the column measuring from it, and holds for **every** `i64` — the
  two-part form is the widest ordinary output and ties, coincidentally, with `i64::MIN`'s
  `292471208678 years ago`. A future timestamp reads `in the future` as git has it, and
  the arithmetic saturates so a corrupt
  timestamp near `i64`'s edge cannot overflow a row draw. Relative has no blank case
  where absolute has one: a timezone offset chrono cannot represent makes
  `format_commit_time` return `""`. An age never involves the offset, so that
  commit reads correctly rather than being blanked to match.
  **The two working-tree rows show no date at all**, in either style. `load_commits`
  stamps them with `now()` because `CommitInfo` needs a time, but that is the walk's
  clock rather than a property of the row — the range row beside them takes its
  endpoint's author date for exactly this reason ("the working-tree rows have none to
  offer"). Absolute concealed it, since a stamp renders as a plausible timestamp;
  relative cannot, because the number grows — an hour after launch "Uncommitted changes"
  claimed to be an hour old beside an edit made a moment ago. `DateCol::text` classifies
  through `CommitKind`, with `Range` grouped alongside `Real`: what matters there is
  having a real timestamp, not being a real commit.
  Relative mode also asks for a repaint every `RELATIVE_DATE_TICK` (30s), since it is
  the one thing on screen that goes stale with no input to prompt one; without it an
  idle window showed ages frozen at its last paint.
- **Diff toolbar**: the row **wraps** (`horizontal_wrapped` under a stated
  `set_max_width`) rather than running off the window. It is an `Area`, which does not
  scroll and whose `constrain` — on by default — CLIPS what does not fit and slides the
  rest left over the graph, so on a narrow window the right-hand controls were simply
  unreachable, with no scrollbar and no overflow menu to reach them; eight controls
  already wanted ~1000pt and every toggle added has made it worse. The width has to be
  STATED because a bare `Area` reports a tiny `available_width` (see the `Area` pitfall
  below), so a wrapped layout left to itself breaks after every widget. A taller toolbar
  stays revealed because `show_toolbar` also tests the toolbar's own last rect, not just
  the fixed-height hover strip.
  The `±` context buttons and the rename/copy,
  ignore-whitespace/ignore-blank-lines and hide-deleted checkboxes mutate `self.diff_settings` directly,
  and whether anything moved is decided by comparing the **whole struct** against a
  snapshot taken before the widgets ran — not by a flag each widget sets. A control
  added there that forgot such a flag would mutate the settings and skip both telling the stats ledger (`StatsLedger::settings_changed`)
  and `load_selected_diff`, leaving the pane on the old shape and the column on counts
  from settings that no longer apply; and the omission would read as deliberate, since
  `word_diff` beside them legitimately triggers no reload. The comparison is also more
  precise than a flag — `-` at context 0 and `+` at `MAX_DIFF_CONTEXT` change nothing —
  and `word_diff`/`line_numbers`/`wrap` stay excluded for free by not being
  `DiffSettings` fields. **Every control here is persisted and none has a config key**: a setting
  the reader flips while reading is owned by the place they flipped it.
  `detect_renames`/`detect_copies`/`line_numbers` were `[diff]` keys the toolbar
  overrode for a session, which meant a save to an unrelated config key silently
  reverted a tick. `wrap` came the other way — a `[diff]` key with no control at all,
  so the one decision you would want to take while looking at a wide line was the one
  you had to leave the app to make. For the six that are `DiffSettings` fields that is *compiled*
  rather than promised — `ToolbarDiffSettings::load` is an exhaustive struct literal
  and `save` an exhaustive destructure, so another field fails to build in both
  directions instead of silently resetting every launch. `word_diff`,
  `line_numbers`, `wrap` and `side` sit outside that struct (they change no diff data)
  and have **`ToolbarViewSettings`, the same mechanism for the same reason** — two
  structs rather than one because the split between diff-shaping and render-only is
  real, but both `load`/`save` pairs are exhaustive, so a fifth control fails to build
  rather than resetting the tick every launch with nothing to say so. They were three
  hand-written key pairs, and the convention had already slipped: `wrap` was added
  third and every doc comment enumerating the group still named only the first two.
  `side` is the first non-boolean of the group, which changes nothing there and does
  add one thing exhaustiveness cannot check — see **Reading one side**.
  **The context width also takes the wheel**, over the whole `Context: - N +` group
  (`wheel_steps`). Five things there are load-bearing. It reads the raw `MouseWheel`
  events and **never `InputState::smooth_scroll_delta`**, which is smoothed across
  frames — one notch arrives as a decaying tail that any threshold either splits into
  several steps or swallows whole; raw `Line` events make a notch one step by
  construction, so only `Point` devices are paced. It asks for the **plain** half of
  that input (`Wheel::Plain`), the zoom below taking the modified half, so a notch
  reaches exactly one of the two — and the line between them is
  `Options::input_options.zoom_modifier`, **read off the live `Context` rather than
  named here**, because it is the same value `InputState` partitions on: hardcode
  `Modifiers::COMMAND` and a changed option (or a moved default) leaves a notch either
  zooming *and* scrolling a `ScrollArea` or doing neither, which is the
  `SCROLL_SOURCE` pitfall again. Read it OUTSIDE the `input` closure — two nested
  `Context` reads are egui's documented deadlock. The group is **deliberately
  unlabelled** — an `on_hover_text` parks an interactable tooltip layer under the
  pointer, which wins the hit-test and swallows the very wheel events this reads (see
  the tooltip pitfall below). All three adjusters clamp at **one** site, so the width
  cannot escape the `MAX_DIFF_CONTEXT` the number's fixed-width cell is measured from.
  And a wheel step **defers** its re-diff (`defer_diff_load`) where a click loads at
  once — see the top panel's `DIFF_LOAD_DEBOUNCE` for why supersession does not cover
  a burst.
- **UI zoom**: ctrl/cmd-scroll scales the whole window, `ZOOM_STEP` (0.1) per notch,
  between `ZOOM_MIN` and `ZOOM_MAX` — the step and the range egui's own Ctrl+±/Ctrl+0
  keyboard zoom moves in, restated here only because `gui_zoom`'s constants are private.
  The two are **one setting** and `apply_zoom` holds none of it: it counts notches and
  writes `Context::set_zoom_factor`, and every step is counted from the LIVE factor —
  which that call does not write until the next pass begins, so a step counted off a
  value written this frame would land on it again and swallow the notch.
  **"One setting" is compiled and tested rather than asserted, in two places.** The
  arithmetic is `zoom_target` (pure), which clamps and *then* snaps, with egui's own
  expression: `(z / ZOOM_STEP).round() * ZOOM_STEP` looks equivalent and disagrees in
  the last ulp at 1.3, 1.8, 2.1, … — `pixels_per_point` is derived from this value and
  `SidebarCache` keys its galleys on it by exact equality, so the two spellings would
  drop the sidebar's cache every time the reader switched between the wheel and the
  keyboard. And the three copied constants are pinned against
  `egui::gui_zoom::zoom_in`/`zoom_out` through a headless `Context`
  (`the_zoom_constants_are_egui_s_own`) — egui's public half is the oracle for its own
  private constants, the way libgit2 is the oracle for the diffstat block it no longer
  implements. Without that test an egui bump moving either bound leaves Ctrl+±
  reaching a level Ctrl+scroll cannot, silently.
  It **scales rather than resizing text**: every length here is in points, so
  `zoom_factor` takes the rows, the gutters, the column samples and the sidebar along
  with the glyphs, where scaling `Fonts`' role sizes would leave the layout around them
  at their old size and invalidate every width measured from a font (the wrap index,
  `MetaCols`, `LineNoGutter`) rather than nothing.
  What a scale change *does* invalidate is the **sidebar's cached galleys** — the only
  galleys held across frames — which bake glyph UVs into the atlas for one
  `pixels_per_point`. That is a **key on `SidebarCache::ensure`, not something the zoom
  remembers to reset**: the same value moves when the window meets a monitor of another
  DPI, which no handler here is told about at all, and keyed at the one gate every row
  draw passes through, neither trigger can be forgotten. A font swap is genuinely the
  other rule and stays an explicit reset (`apply_pending_fonts`, the config reload):
  `set_fonts` changes the glyphs without moving any value a cache could poll.
  It reads the wheel **window-wide** and, unlike the toolbar's context group, is not
  occlusion-tested — egui hands ctrl-scroll to nobody else: `InputState` routes a wheel
  event carrying the `zoom_modifier` into `zoom_factor_delta` and leaves
  `smooth_scroll_delta` at zero, so the `ScrollArea` under the pointer does not move
  with it. Raw events rather than that `zoom_delta`, for the same reason the context
  width refuses `smooth_scroll_delta` — and it is worse here, being exponentiated
  (`scroll_zoom_speed`) after `line_scroll_speed` has made a notch 40 points:
  `exp(40/200)`, a 22% jump, twice the keyboard's step and a different size on every
  device.
  **Persisted, and the WINDOW is why** — not the convenience of reopening zoomed.
  eframe stores the window size divided by the live zoom factor
  (`WindowSettings::from_window`) and rebuilds the window multiplied by whatever the
  `Context` holds before this app exists, so the two only agree if the factor survives
  the restart: leave it at 1.0 and a session spent at zoom 2 reopens in a half-size
  window, again on the next launch, and again — the same compounding shape as the
  Wayland window-growth bug the `persist_window` comment records, and reached through
  the 30s autosave rather than only a clean exit. Ctrl+± could always do this; the
  wheel made it easy. **An earlier version of this file concluded the opposite — "not
  persisted, deliberately" — off the same arithmetic. The asymmetry is on the SAVE
  side, so declining to persist does not avoid it, it is what causes it.**
  It rides in **egui's own memory blob** (`persist_egui_memory`, back on) rather than a
  key of this app's, because that blob is the only thing loaded early enough
  (`create_egui_context`, ahead of the window); `apply_zoom` neither saves nor restores
  anything. What that blob also carries — last session's `ScrollArea` offsets, which
  would open the pane part-way down a file nobody was reading — is dropped in
  `GitkApp::new` (`Memory::data`, cleared; `options`, which holds the factor, is kept).
  The `[text]` sizes remain the permanent per-role knob, which this scales on top of.
- **Diff-load progress**: past `DIFF_PLACEHOLDER_DELAY` a commit switch blanks the
  pane, and what it blanks to says what the build is doing rather than only that it is
  doing something — `loading_diff_text` (pure), fed by a `diff::DiffProgress` the
  running build writes into. Two phases (`DiffPhase`), which is as fine as an honest
  report gets: each is one libgit2 call or loop, and only the patch pass has a
  denominator (`Loading diff… 143/2310 files · src/…/Foo.java (11.5s)`). There was a
  third, `Summarising`, for the `Diff::stats` pass — it went when that pass did (see
  **Diffstat**) rather than staying as a state nothing can reach.
  **A split patch pass writes into this from several threads**, which the count
  survives unchanged (`fetch_add` over "deltas whose generation has STARTED") while the
  NAME becomes one of the files in flight rather than the one — so the
  file-name-says-where-the-time-is-going reading below holds for a build that did not
  split, and a split build is by definition not stuck on one file.
  **The counter and the clock cover opposite shapes and both are needed**: a commit
  touching thousands of files advances the counter, while a three-line patch inside a
  265MB blob sits on `1/1` for eleven seconds — there the file NAME says where the time
  is going and the clock says it is still moving. Seconds appear only past
  `LOADING_ELAPSED_FLOOR`, so a glancing placeholder flashes no number.
  Atomics rather than a channel: the reader wants the current state, not every state,
  and a build emitting thousands of file boundaries must not queue messages nobody
  reads. Nothing in it is an input to the diff, so a lost update costs a frame of
  staleness — `Relaxed` throughout, and a poisoned path lock drops the name rather than
  panicking mid-build.
  **Only the foreground load carries a sink.** The prefetch pool and the stats column
  build diffs nobody is waiting on, pass `BuildEnv::of(..)`, and pay nothing.
  Two things are easy to get wrong. The placeholder must **ask for its own repaints**
  (`LOADING_TICK`): the worker only repaints when it FINISHES, and a long build
  produces no input, so without it the counter freezes at whatever the blanking frame
  read — precisely the "is it stuck?" impression it exists to remove. And the handle
  lives on the pane loader's `Wait` **beside the start instant and the
  is-this-a-rebuild flag, in one `Option`**, so "the pane is waiting" stays one answer;
  the loader maps each running foreground key to its handle so a bounce-back takes over
  the worker AND its progress instead of resetting the display to "comparing trees". The
  rebuild flag (which suppresses the placeholder — see the delay above) belongs in
  there for the same reason the other two do: it is meaningful only while a wait is
  armed, and as a bare `bool` beside the `Option` it was a third thing to reset in
  lockstep. Every dispatch re-aims all three rather than the first of a burst only — and
  keeps the start instant — so a load that changes character mid-flight is classified by
  its latest dispatch.
- **Diffstat block** (`src/diffstat.rs`): the `--stat` summary drawn above the patch,
  formatted from counts the build already has instead of asked of libgit2. `Diff::stats`
  is a COMPLETE second pass — it regenerates every patch, takes its line counts and
  throws it away — measured at **960ms beside the 1.0s the patch pass itself costs**, so
  **38% of every diff build** went on a few summary rows. `push_patch_line` is already
  accumulating those counts per file; the only thing that pass ever bought was the
  FORMATTING, and that is what the module is: a port of libgit2's `diff_stats.c` under
  `GIT_DIFF_STATS_FULL`, **quirks included** — a file with no deletions still gets one
  `-` on a scaled bar, because each run of the bar is `max(n, 1)`. Renames and copies
  take the same branch as each other and as libgit2's, which compares the two paths and
  never asks which status produced them (`FileEntry::old_path` is set for `Copied`
  exactly as for `Renamed`): `dir/{old => new}` when they share a directory, `old => new`
  when they do not.
  **libgit2 stays the ORACLE though it is no longer the implementation**: the tests
  assert the block this build writes is byte-for-byte `Diff::stats().to_buf()`, over
  fixtures covering a modify/add/delete/rename/copy/binary/mode-change, bar scaling, a
  path long enough to squeeze the bar to its floor, and all four rename/copy settings —
  with a control asserting the fixture really produces a copy, since two sides agreeing
  that nothing is a copy would pass while testing nothing.
  The block is **reserved before the patch pass and written after it**: it is drawn
  above the patch but counts what that pass finds, so `files.len() + 1` rows (exactly
  what the formatter returns) are pushed as placeholders, keeping every `diff_line_idx`
  the pass records correct, and filled in afterwards. Two divergences from libgit2 are
  deliberate: a **textconv-driven** file is counted from its converted patch (so the
  block now agrees with the sidebar, where the old path documented the disagreement and
  accepted it), and a swept driven file — the rare delta whose header never printed —
  misses its counts, being reordered out of delta order after the block is written.
- **Bottom panel**: diff view (left, syntax-highlighted) + file list sidebar
  (right, dynamic width). **Both read in the same order, and it is the sidebar's**
  — one decision made once in `build_file_rows`, whose grouped layout is not the
  delta order the diff was built in (directories alphabetical, root-level files
  last). `ShownDiff::lay_out` (`src/shown_diff.rs`) derives the permutation from the
  rows it just built and hands it to `diff::order_files`, which re-lays the patch
  bodies, permutes `files` to match and rewrites each `diff_line_idx`; it then
  renumbers the rows, so the k-th file row IS the k-th file. `files`' own order is the pane's order
  — the textconv sweep's `move_to_end` and `resolve_anchor`'s rung 4 both rest on
  that — which is why the entries move with the lines rather than only the lines.
  **The rows' SPANS move with them too**, over the same list of blocks the rows were
  gathered from: `RowSpans` is indexed by row, so a row that moves without its spans
  paints one file's colours onto another file's text. That pairing used to be
  structural (the spans were a field of the `DiffLine`) and is now this function's to
  keep — `order_files_moves_each_rows_spans_with_it` pins it. **The re-lay never writes
  the rows it was handed**: after every refusal it builds the permuted rows with
  `DiffLines::gather` (block copies of 20 B rows) into a NEW `Arc<DiffLines>` over the
  same `Arc<TextArena>`, and swaps it in. A highlight worker holding the old `Arc` keeps
  the old order its results are indexed by, and the text is never touched — no
  `Arc::make_mut` on the rows remains (it stays on `files`, also after every refusal, so
  an identity re-lay clones nothing). The emphasis is dropped rather than moved: it
  covers one viewport and refills on the next frame, where the spans beside it cost
  seconds to recompute.
  **A re-lay that genuinely moves rows also invalidates the highlight generation**,
  and at the permutation rather than at its callers: a highlight worker names its
  results by ROW INDEX, so an in-flight batch computed before the move would paint
  one file's colours onto another file's text. `set_diff_content` invalidates right
  afterwards anyway, so the only path this covers is the layout-only config reload
  — the one a caller-side rule would be forgotten on. Nothing already applied is
  lost: those spans moved with their rows, so the restarted worker re-tokenizes
  only what `pending_files` still lists.
  Deliberately NOT part of the diff build: the order a diff is read in changes no
  diff data, so `[diff] file_list` stays out of `DiffSettings` and out of both
  cache keys. That works because `order_files` is **idempotent** — the order
  re-derived over an already-laid-out diff is the identity, and it returns before
  touching anything — so a cache hit, a store load and the two flat layouts pay an
  O(files) scan and nothing more, and only a genuinely new grouped diff pays one
  O(lines) pass of 20 B row copies that never touches the text. Measured warm with
  per-row `Arc`s, before the arena: ~9µs for an ordinary 8-file / 243-line commit,
  7.5ms for a 100k-line one, against ~1-10µs for the identity scan.
  What that pass costs is filling a second buffer, so it scales with LINES and not
  with how far anything moved; a big commit pays one extra half-frame at install,
  against the seconds its diff took to build.
  **Test code is marked, not separated.** `testcode::is_test_path` classifies each
  file from its path, ONCE — in `build_file_rows`, carried on each file row — and
  the layout reads the flags back off the renumbered rows into
  `ShownDiff::is_test`, beside `line_starts` for the same reason (the re-lay moves the
  indices it is keyed on); a test file gets a `TEST_STRIPE` bar on its sidebar row and down the pane
  beside every row it owns. A Maven/Gradle source set is authoritative where there is
  one — under `src/main/` a `test` package is a test-support LIBRARY, production code
  of its module — so a false one marks a whole tree: a Gradle custom set
  (`integrationTest`) counts only with a JVM source dir under it, `src/testimonials/`
  being an app folder. The file-name rules (`*.spec.ts`, `*_test.go`, …) apply
  everywhere, but each only in its own language's extensions — `api_spec.yaml` and
  `test_plan.md` are not tests. The order is untouched except in `grouped`, where
  `dir_header` (over `testcode::maven_dir`) gives a `src/test/` directory its
  `src/main/` mirror's key, so a class and its test share one header
  (`core · org/example/match/`; the root module reads `src ·`, so it never passes for a
  top-level directory) and read next to each other in the pane too. A name present in
  both sets lists main first and the test one as `name (test)`, or the two rows would
  be identical — decided from the merge itself (the header's key IS the `src/main/`
  directory, so a file whose own directory differs came from the mirror), not by
  asking the classifier again. Only main↔test pair: they are the one mirror a build tool
  guarantees. The pane's bar lives in `DIFF_BAR_GUTTER`, the left margin of the
  pane's frame, painted with a painter taken OUTSIDE the `ScrollArea` — whose own clip
  would erase it — so it neither scrolls sideways nor sits under the text, and, being
  margin, is already gone from the width `wrap_cols` measures.
  `the_test_bar_marks_only_a_test_files_rows_in_the_gutter` pins the clip half,
  which is the one that fails silently.
  **A bodyless file row is drawn dim** (`file_row_name_color`), hovered or not — a
  deletion `hide_deleted` hid, or a whitespace-only change under `ignore_ws`. It keeps
  its counts and its context menu; only the click, which has nowhere to scroll to, is
  gone, and it already was. It takes no hover fill either, for the same reason.
  The **line-number gutter** (`diff::LineNoGutter`, a persisted toolbar checkbox,
  off until ticked) is render-only in the strongest sense:
  the numbers are `LineRef::old_lineno`/`new_lineno`, which every diff already
  carries for the scroll anchor and the store already encodes — so it keys nothing,
  invalidates nothing, and a stored diff from before the feature renders them. Its
  widths are read from the rows' summary (`DiffLines::max_linenos`, kept by the
  constructors), so `LineNoGutter::measure` is O(1) and runs each frame the gutter is
  on; there is no cache to invalidate. A scan there cost 183ms on the first frame
  over the 76.5M-row diff. Not a `DiffData` field
  either — that would have to cross the store's byte layout to carry a value the display can re-derive and only sometimes wants. Per-diff rather
  than per-file or per-row for the reason `MetaCols` states for the commit list: a
  width taken from the row makes the column step in and out as the pane scrolls.
  `chars()` and `write` share `side_chars` so the width the pane reserves is the
  width each row fills, and a side no row carries (a commit that only adds files
  has no pre-image number) is dropped whole rather than left zero-wide with its
  separator. `diff_row_job` prepends it **above the structural early return** —
  a hunk or file header is `in_patch` and keeps the column blank, so headers line
  up with the code under them, while the commit message and diffstat above the
  first file take none and do not shift when the gutter is switched on. It scrolls
  horizontally with the content (it is part of each row's one `LayoutJob`); a
  pinned gutter would mean painting outside the `ScrollArea`'s offset, and is
  deliberately not built. Each file's line range (`ShownDiff::line_starts`) is
  derived by the same lay-out as the rows, for the same reason: a layout-only config
  reload reaches `ShownDiff::relay` and nothing else, and a stale boundary index points
  every jump, hunk click and page-step at the wrong file. **Everything about WHERE the reader is lives in
  `src/pane_position.rs`** (`PanePosition`): the pending scroll target, the anchor,
  each commit's remembered position, the sidebar's restore, live offset and followed
  file, the viewport the render publishes (`DiffViewport`), and the wrap and side
  indices — the only place a `RowMap` is built. Pure in `pane_loader`'s way: the app
  tells it pane events (`select`, `stash`, `content_replaced`, `installed`, `kept`,
  `relaid`, `jump`, `page_file`/`page_screen`) and asks it two questions a frame —
  `frame`, the render's (resync both indices, and where to scroll), and `sidebar`,
  the file list's (restore, current file, follow) — and the diff's rows and files come
  in as arguments, never kept. Its suite drives those sequences with no repository and
  no egui; each rule below has a test there. Both panes remember their position per
  commit for the session (`stash` as the displayed diff is replaced, restore queued by
  `select` on a commit switch — an unvisited commit opens at the top). **A diff that
  never reached the render is stashed where it was about to open** (`landing`, the
  pending target at install, cleared by the first frame that draws it): installed by a
  drain and replaced by a cache hit the same frame's input selected, it was remembered
  at the top `content_replaced` had reset the viewport to, losing the position it had
  just been restored to. A **same-oid
  rebuild anchors instead of restoring**: every toolbar setting reshapes the content
  under a fixed row offset (context width inserts lines above every hunk,
  an option that hides changes merges hunks and can leave a file with no patch body,
  rename detection collapses two entries into one), so `select`
  captures a `DiffAnchor` — byte path, side, git line number, and rows below
  the viewport's top — from the content still on screen, and
  `installed` resolves it back to a row through a five-rung ladder
  (the line, the next surviving line at or after it, its file's header, the
  nearest surviving file's header, the top) into the pending target. Rung 4 finds that neighbour by taking the last entry whose
  PATH precedes the anchor's and stepping one past its POSITION — the two halves
  answer different questions (which neighbour, which direction) and `files` is
  not sorted: the textconv sweep re-emits a driven delta at the end of the pane
  and `move_to_end` relocates its entry to match, so a `partition_point` read
  every element as less than the anchor's path, landed at the end and walked
  back into the swept entry — jumping the pane to its last patch on every
  context-width or whitespace toggle. Over a sorted list the two are identical.
  The **bearing is taken from the middle of the viewport**
  (`diff_visible_rows / 2` below the top), not its top edge: the reader's
  attention is mid-screen, and a structural row — a hunk header parked at the
  top while reading it — is far less likely to land there, so the anchor lands
  on a row that represents what is being read. `delta` is nonetheless measured
  from the top, because that is what the restore reconstructs; measuring it from
  the centre would restore the centre. A `visible_rows` of 0, before the first
  render has stored a height, collapses the centre onto the top and gives the
  pre-centring behaviour, which is what the unit tests pass. Note this does NOT
  keep a hunk header parked at the top from moving when the context width
  changes, and cannot: widening inserts context lines *between* the header and
  whatever line is pinned, so the two cannot both hold still — measured, and
  accepted. Pinning the header itself is the only thing that would, and is
  deliberately not built. `PanePosition::select` is told in `load_selected_diff`
  because that is the one choke point every rebuild passes through, so the toolbar
  toggles, the config reload and the virtual-row refresh all get it without
  per-trigger wiring — and it must stay ABOVE the synchronous cache-hit install,
  which resolves the anchor in the same call. `ScrollPlan::of` is the single place
  the switch-vs-rebuild distinction is made. Every `select` drops the anchor (and
  the pending targets), and so does `kept` — the identical key already on screen —
  but what actually keeps a stale one from firing against the wrong diff is the oid
  it is tagged with: `installed` drops any anchor whose tag doesn't match the oid it
  is installing. The resolve writes the target only when an anchor resolved (a
  commit switch queued its restore before the content arrived, and the render keeps
  it across the in-flight load), and rewrites that oid's remembered line, which
  `stash` had just saved in the pre-rebuild coordinate system.
  The **sidebar keeps its pixel offset** and can still drift
  under `ignore_ws` — a second mechanism for a much smaller annoyance,
  deliberately not built.
  The sidebar also **follows the diff**, not merely accenting the file under its top
  line: the list is as long as the commit is wide, so past a screenful the highlight
  landed on a row nobody could see and the sidebar read as not tracking at all.
  `follow_tracked_file` (inside `pane_position`, answered through `sidebar`) fires on the tracked file CHANGING, which is what makes
  it follow without fighting the reader: scrolling the sidebar on its own moves no
  diff and so changes nothing, and only the diff crossing a file boundary does. The
  scroll is `Align::None`, i.e. MINIMAL, over the row **expanded by
  `FILE_LIST_FOLLOW_MARGIN_ROWS`** — minimal alone left the row flush against
  whichever edge it entered from, which is the worst of both: no sight of what is
  coming, and the list moved again at every single boundary, the next one always being
  one row off screen. Scrolling clear of that margin means the crossings after it cost
  nothing, so the sidebar settles rather than creeping; the constant buys calm and pays
  in how far one move travels. Minimal is still the right mode underneath — a row
  already inside the margin does not move, so clicking a file, which jumps the diff to
  a row the reader can already see, stays a no-op rather than a jolt. The margin is
  **capped at the viewport's half-height**, or the expanded rect is taller than the
  visible area, egui aligns one of its edges, and the row is pinned to an edge again in
  exactly the sidebar too short to show the context asked for. **A suppressed frame advances the tracked file all the
  same**, and that is the half a caller-side `if` gets wrong: suppression covers a
  diff still loading (the rows on screen belong to the outgoing diff) and a remembered
  offset being restored (which is the position that should win), and leaving the value
  stale across those makes the first ordinary frame afterwards scroll to a file the
  reader never moved to, undoing the restore one frame later. **What it advances TO is
  the other half, and it is not the live viewport**: `set_diff_content` resets that to
  the top, so on the restore frame it names line 0 and usually no file at all — the
  suppressed frame would then record nothing and the next frame would scroll after
  all, which is the same undo arriving one step later. So the tracked file is read off
  a pending target where there is one, the preference `dispatch_prefetch`
  makes for the same reason, and off the live top line only while a load is in flight,
  where the pending target names the incoming diff and these rows are the outgoing
  one's.
  Where the row IS comes from `SidebarFrame::current_rect`, filled by `draw_file_row`:
  the list is not virtualized and its rows are not uniform (directory headers and
  indented file rows), so there is no arithmetic the caller could use instead. What makes the anchor possible is
  `LineRef::old_lineno`/`new_lineno`, recorded in `append_diff_body` from
  git2's **origin char** and not from `LineKind`: git2 reports a line number
  on its EOF markers too, and those origins have already been folded into
  `LineKind::Context` by the time only the kind is left.
- **Reading one side** (the toolbar's "Side", `Both` until changed — `src/diff/side.rs`):
  `Old` hides the `+` lines, leaving `Context + Del`, which is exactly the pre-image
  within the hunks; `New` hides the `-` lines, leaving the post-image. Hunk and file
  headers stay in both, being what makes the remainder readable. Also on **Alt+B /
  Alt+O / Alt+N**.
  **Render-only, and that is a CORRECTNESS property rather than a cost one.** It hides
  rows: it never touches the diff's lines, keys neither cache, and rebuilds nothing.
  Everything above the renderer — `hunk_at_line`, `file_line_starts`, the highlight and
  word-diff windows, and every write in `apply.rs` — addresses the diff by LINE index,
  so a filter that reached the line array would have to be re-argued at each of those
  sites, one of which stages patches. Confined to the row map it cannot reach one, and
  `a_filtered_pane_lays_out_fewer_rows_and_still_reports_lines` pins that the menu
  target is asked about the same line the row builder drew.
  **THREE coordinate systems now exist**, where soft wrapping introduced the second:
  a **line** (an index into the diff's lines), a **wrap row** (`WrapIndex`'s output, in line
  order), and a **view row** (what the `ScrollArea` scrolls over — wrap rows less the
  hidden lines' rows). `diff::RowMap` is the ONE place the two transforms compose, and
  the pane addresses rows through nothing else: `DiffView` carries a `RowMap` rather
  than a `WrapIndex`, `DiffScrollTo::line`/`row` take one, and `PanePosition::row_map`
  builds it for the callers outside the render (the Space page-step, the word-diff and
  highlight windows). It also carries the LINE COUNT, which `DiffView` therefore does
  not — two copies could only disagree. A third transform added later has one place to
  compose into rather than eleven call sites to find; `WrapIndex::lines_of_rows` was
  deleted when `RowMap`'s became its only implementation.
  The index is **sparse in the shape `WrapIndex` is**: one entry per maximal RUN of
  hidden lines — i.e. per change block, git emitting a `-` block then a `+` block — so
  an ordinary diff has a few thousand entries where a per-line prefix sum would be the
  306MB that module refuses. Each run carries its line range, the view row it collapses
  at and the running total of rows removed through it, so both directions are one
  binary search with no array beside it that could disagree. The build is one O(lines)
  pass reading `DiffLines::kind` and no text at all, and consults the wrap index once
  per run BOUNDARY (`row_of_line`, itself a
  binary search), not once per hidden line. **Runs are strictly increasing in view
  row**, two maximal runs being separated by at least one visible line: that is what
  makes both searches unambiguous, and it is asserted rather than left to be inferred.
  A **hidden** line maps to its run's collapse point — where its first visible successor
  now sits — which is what a scroll anchor pointing at a line the reader just hid
  should resolve to. `lines_of_rows` stays CONTIGUOUS and so returns a superset under a
  filter, spanning the hidden lines between the first and last visible ones; the
  sidebar's file tracking reads `top_line` off its start, so the span is what the
  render must report.
  **What the span must not become is a read-ahead magnitude**, and
  `DiffViewport::store` is where the two are separated: a hidden run is unbounded (in
  `Old`, a commit adding a large file draws it as two header rows while the span
  reaches over its whole body), and `lines` is multiplied by every reader —
  `ensure_visible_word_emphasis` takes `3 ×` it — so an unclamped value put a
  per-frame `emphasize_rows` walk over the whole diff on the frame loop, plus a
  highlight read-ahead band over files the mode never draws. It is stored clamped to
  `rows`, which restores the bound its own doc states ("never more than `rows`") and
  is a no-op without a filter, where the span IS the drawn count.
  `resync_side_index` mirrors `resync_wrap_index` exactly — same four transitions, and
  **dropping an index is as much a move as building one**, for the same reason (the
  offset is in view rows, so the frame after `Both` is reselected it names a different
  line), reported exactly once via `take()`.
  It is handed the wrap INDEX rather than the wrap resync's report, which keeps
  invalidation to ONE channel: `SideIndex::covers` compares `WrapIndex::key` (a
  `WrapKey` — the line count, the columns and the gutter), so a re-wrap fails it here
  without anyone having to say so. **The reason for comparing the key is not that a
  row count would be unsound** — a line's row count is non-increasing in the pane
  width, so two wrappings sharing a total share every per-line count and hence the
  whole mapping. It is that a count rests on an argument about `body_cols` being
  monotone that nothing checks, and that it left the caller having to observe the
  re-wrap and thread it down: three ordering obligations (resync wrap first, pass its
  answer in, combine with `|` not `||`) of which only the last is visible at a call
  site.
  A re-wrap under an unchanged diff and mode does NOT rebuild: `SideIndex::rewrap`
  re-measures the runs' row halves in place, since which lines are hidden cannot move
  under a re-wrap — a run is a maximal span of one `LineKind`. It exists because a
  resize drag re-measures the wrap index on every frame of the drag. Measured on a
  rewrite-heavy diff at 100 columns, `build` costs 450µs / 5.21ms / 39.7ms at 100k /
  1M / 5M lines beside the wrap index's then per-line re-measure (`rewidth`, since
  retired) at 851µs / 13.7ms / 61.9ms on the same frame, where `rewrap` costs
  42µs / 502µs / 2.67ms — so the filter's share of a resize frame dropped from ~40-60%
  of the wrap index's cost to ~4%. The wrap index now skips the blocks where nothing can
  wrap, so on a diff that mostly fits its own cost is far below those figures, and
  `rewrap` matters more rather than less.
  `rewrap_agrees_with_a_full_build_at_the_new_width` pins the parity, which is the
  whole safety argument for skipping the pass; a refused index has no runs and stays
  refused, the cap being on the run COUNT, which a re-wrap cannot change. `PanePosition::frame` combines the
  two with a bitwise `|` — both must RUN — into the `moved` that `diff_scroll_target`
  turns into a `DiffScrollTo::Line(top_line)`, which is what holds the reader's place
  across a mode change. The index is dropped where the wrap index is
  (`PanePosition::content_replaced` and `relaid`) and for the same two reasons: `covers` cannot see
  a different diff of the same line count, and a permutation moves a hidden run to where
  a visible line was.
  Past `MAX_HIDDEN_RUNS` the build goes **inactive** — every mapping the identity, i.e.
  the `Both` rendering — so the refusal needs no second code path above the module.
  Unlike the wrap refusal it is **not silent**: falling back to `Both` is the pane
  ignoring the mode that was asked for, so the toolbar reads `SideIndex::active()` and
  says `(too many change blocks)` beside the control. `active()` means exactly that,
  because the resync drops the index outright in `Both` — an index that exists at all
  was asked to hide something.
  It is a toolbar control with **no config key**, persisted in `ToolbarViewSettings`
  beside `word_diff`/`line_numbers`/`wrap` — the shape the **Diff toolbar** section
  argues for. It is the first non-boolean there, which changes nothing about the group
  (what they share is being flipped while reading) but does add a failure mode the
  exhaustive `load`/`save` pair cannot catch: a wrong serde derive. Hence
  `the_toolbar_view_settings_round_trip_through_storage`.
  **The key is `Alt`+letter and has to be.** Any printable keypress focuses the search
  bar, so `o`/`n`/`b` are not available to bind. Consuming the key is not enough on its
  own either: `Event::Text` is a separate event from `Event::Key` and carries no
  modifiers, so the focus test also refuses `i.modifiers.alt` — Alt+letter should never
  start a search regardless.
  `diff_row_job` is untouched: the surviving side keeps its `-`/`+` marker and its row
  tint, which is what says which side is being read. So are `LineNoGutter::measure`
  (taken over all lines, so the gutter width does not jump between modes), the word-diff
  emphasis and the syntax spans (both per line), and `wrapping` — the filter drops whole
  lines and never narrows one, so it has no say in whether the horizontal scroll is
  offered.
- **Soft wrapping** (the toolbar's "Soft wrap", off until ticked — `src/diff/wrap.rs`): a long patch
  line folds to the pane's width instead of scrolling off it. **The pane slices lines
  itself and does NOT ask egui to wrap them.** egui lays a whole `LayoutJob` out
  before culling anything, so an 8.3M-character line would become ~40,000 galley rows
  and 8.3M glyphs on the frame it appeared — the same unbounded cost
  `MAX_ROW_RENDER_CHARS` exists to avoid, arriving through layout instead of
  tessellation and then held in the galley cache. Slicing makes one visual row one
  small job of at most `cols` characters, so layout, tessellation and memory all
  follow the viewport, which is what the clip could never do.
  Slicing also keeps every visual row exactly `row_h` tall, so **the pane stays on
  `show_rows`** rather than moving to `show_viewport`: what wrapping changes is only
  the MAPPING between the rows egui scrolls over and the lines everything above the
  renderer indexes by. A predicted height (egui wraps, we guess how many rows) was
  the alternative and is wrong in the direction that cannot be noticed — a guess one
  row short overlaps the row below it, every frame, silently. The price is that lines
  break mid-word, which for a diff is the better half of the trade: column alignment
  survives, and matching egui's word breaker closely enough to predict its row count
  is a reimplementation that would drift on the next upgrade.
  **Widths are counted in COLUMNS, and BYTES stand in for them everywhere but one.**
  In UTF-8 a character's byte length is never less than the columns it occupies in a
  monospace font (1⇒1, 2⇒1, 3⇒2, 4⇒2), so a slice of `n` bytes never occupies more
  than `n` columns: byte wrapping can only break EARLY, never overflow the pane. The
  failure mode is a short-looking row in a CJK file, not text running under the
  scrollbar. What it buys is that the index is built without reading a single
  character — one `len()` comparison per line — and that a slice boundary is
  arithmetic plus at most three bytes of walking back to a character boundary.
  **TAB is the exception and it breaks the rule the unsafe way**: one byte,
  `TAB_COLS` (4) columns, because epaint gives `'\t'` an advance of
  `FontTweak::tab_size × space_width` and gitkay sets no tweak. Measured by `len()` a
  tab-indented line is recorded as fitting a row it overflows by three columns per
  tab — and wrapping is exactly the mode with no horizontal scroll to reach the tail
  with, so what runs off the right edge is clipped where nothing can bring it back.
  So a line holding a tab is measured and sliced by a walk over its characters
  (`column_rows`), which charges the tab its real width and lets a character that
  would straddle the edge start the next row — **once**, at measure time, whose row
  starts are then kept (`MAX_ROW_STARTS`, a 32MB ceiling like the one above) for
  `slice` to index. Restarting that walk per row is quadratic in how far the reader has
  scrolled INTO the line, every frame; past the cap a line falls back to it, and the
  slices are identical either way.
  **Nothing about the tabs is found by reading the text** — that is ~400ms/GB of short
  lines against 20ms for their `len()`s, and the index is built on the frame loop, on
  the first frame after every install. Each row's TAB count is taken where the row is
  WRITTEN (`Row::tabs`, see the row representation) and read back as
  `DiffLines::tab_count`: a line whose worst case fits (`len() + 3×tabs ≤ width`)
  takes one row with no walk, and only a line holding a tab that does NOT fit has its
  text read, to be walked (`tab_count` also reads the text of a row whose count
  saturated, 255+ tabs). Nor does a build visit every line: per `WRAP_BLOCK` rows the
  summary holds the widest any of them can draw, and a block no wider than the
  narrowest body any row is given (`min_body` — a code row inside a patch, carrying
  both the gutter and the marker; `min_body_is_the_narrowest_body` holds it to the
  minimum over every `LineKind`) is one in which every line passes that same test, so
  it is counted whole. That is the fit test applied to a block at once, **not** a
  second way out of `tall`. Over the 76.5M-row diff at 75 columns the build went from
  220ms to 7.6ms on the install frame (`bench_frame_after_install`), and the 900k-line
  synthetic rewrite's from 4.5ms to 3µs — so a resize simply rebuilds, with nothing
  carried across a width change. `block_skip_agrees_with_the_per_line_measure` pins
  the skip against the per-line pass, blocks whose widest row is exactly at and one
  past `min_body` and a saturated count included. The count is of the STORED text,
  which for an Add/Del row includes the marker `rendered()` strips, so it can exceed
  the rendered count (a marker that is itself a TAB — no build writes one) and never
  falls short of it; an over-count only sends a fitting line to the walk, which slices
  `rendered()` and gets it right. This replaced `DiffData::tabless`, a diff-wide census
  the build carried (and the store's header with it, until `VERSION` 8) that could
  only say "no tab anywhere" — one tab in a diff sent every line of it through a text
  scan on the frame loop, which is what the 76.5M-row diff paid.
  The index is **sparse**: only the lines that wrap are stored (`line`, `first_row`,
  `rows`), because in an ordinary diff none do and the mapping is the identity. A
  prefix sum over all lines would be 306MB to describe a 76.5M-line diff in which
  nothing wraps. Past `MAX_WRAPPED_LINES` it gives up and returns an **inactive**
  index — every mapping the identity, i.e. exactly the `wrap = false` rendering — so
  the refusal needs no second code path anywhere above the module; it is logged, and
  the only thing it changes above is that the horizontal scroll comes back.
  It is a **toolbar checkbox, persisted, with no config key** — the shape
  `word_diff` and `line_numbers` have, and for the reason the **Diff toolbar**
  section gives: whether the pane you are reading right now folds its lines is a
  read-while-reading decision, and a `[diff]` key beside it would be a second state
  that an unrelated config save could silently revert. (It shipped as a `[diff]`
  key first; that key is gone.) It is **render-only**, like `file_list`: no diff data
  moves, so it is not a `DiffSettings` field either — nor of `ToolbarDiffSettings`,
  whose whole point is the fields that force a re-diff — and neither cache is keyed
  on it. A tick needs no branch of its own: `resync_wrap_index` builds an index on
  the next frame and an untick drops it — and **both report a move**, which is the
  half that was wrong at first. The `ScrollArea`'s offset is in visual rows, so the
  frame after an untick that offset names a completely different line; unticking a
  few hundred wrapped rows into a diff jumped the pane to another file. Reporting
  only the build looks symmetric and is not: a `true` pins the reader's line, and the
  line needs pinning whenever the mapping under it changes, in either direction. The
  drop reports exactly once (`Option::take`), or the pin would fire every frame and
  the pane could not be scrolled at all. Measured **lazily** in the
  render ("off" and "not measured yet" are one `None`), and dropped at three places: `PanePosition::content_replaced` (a different diff
  can have the same line count, which `WrapIndex::covers` cannot see),
  `PanePosition::relaid`, told when `ShownDiff::relay` reports rows moved (the index names lines by INDEX, so a
  permutation invalidates it while leaving the line count untouched), and by `covers`
  itself when the width, the gutter or the checkbox moves. A change **holds the
  reader's place**: `resync_wrap_index` reports whether the mapping moved, and the
  position's `frame` turns that into a `DiffScrollTo::Line(top_line)` — without it,
  dragging the window edge scrolls the pane out from under whoever is resizing it. It
  is a free function over an `Option<WrapIndex>` inside `pane_position` precisely so
  its four transitions are unit-testable on their own, which is where the untick bug
  above was caught the second time.
  **Two coordinate systems now exist and the split is the whole risk of the
  feature**, not the wrapping. `DiffViewport` publishes both (`top_line`/`top_row`,
  `rows`/`lines`) because the consumers want different ones — and `store` takes the
  render's whole `VisibleDiff` rather than four positional `usize`s, since this is the
  one place the two systems meet and `rows`/`lines` mean different things on either
  side of the call. `top_line` is not carried on that observation: it is `lines.start`
  by construction, and a second field would have to be kept equal to it by hand.
  Everything that indexes
  the diff's lines — the anchor, the word-diff window, the highlight window, the sidebar's
  file tracking, the remembered positions — wants LINES, and only the half-screen Space step
  wants visual rows. `DiffScrollTo` carries that distinction into the pending target:
  `Line` for every request that names a place in the content (resolved at the
  ScrollArea, against the index for the content being drawn, so it survives a
  re-wrap), `Row` only for Space, where rounding to a line is not a small loss —
  half a screen inside a screens-tall line is a sub-row `row_of_line` cannot produce,
  so the key would land back at that line's top and never advance.
- **Rename/copy detection**: `detect_similar` (`git2::Diff::find_similar`) post-passes
  `get_diff_data`/`get_working_tree_diff`/`get_staged_diff`, coalescing an add+delete pair
  into one `old → new` entry. `detect_renames` (default on, git `-M`) and
  `detect_copies` (default off, git `-C`; a copy source is **not** required to
  be modified — `is_rename_source` takes a deleted or typechanged delta outright, a
  modified one under `-C`, an unmodified one only under `--find-copies-harder`, and
  rejects the rest: added, untracked, ignored, unreadable, conflicted, and anything
  whose old mode is not a blob) are **toolbar checkboxes, persisted, with no config
  key** — see `ToolbarDiffSettings`. They used to be `[diff]` keys the checkbox
  overrode for a session and a reload re-asserted, which is one state too many:
  the reader ticks a box, a save to an unrelated key unticks it, and nothing says
  why. Sidebar rendering goes through `rename_brace` git-style braces
  (`ui/{foo ⇒ baz}/Bar.java`); in `Grouped` layout the file groups under the directory
  common to old and new (the brace prefix). **Limitations**: working-tree detection
  never pairs a deleted file with an UNTRACKED one (a `mv` not yet `git add`ed reads as a
  delete plus a new file, as `git status` shows it — libgit2 only does so under
  `GIT_DIFF_FIND_FOR_UNTRACKED`, which is not set), an untracked file never forms the
  old side, and a
  rename whose old path falls outside an active pathspec is undetectable
  (`apply_pathspec` filters before `detect_similar`). The `--follow` tracer
  (`rename_source`) walks parent trees directly and is unaffected by both.
- **Graph rendering**: lane columns are **saturated into the width the layout
  reserved** (`graph_cols` = `graph_max_cols.min(max_graph_cols)`, cap 20), in
  `GitkApp::graph_col_x` — the single source of every x in `draw_graph_cell`, so a
  new coordinate cannot escape it. The cap bounds the reserved width and NOT the
  lanes a row has: an integration repo keeping dozens of topic branches open at once
  (git.git does) puts nodes in column 21+, so clipping alone — which is what this
  was at first — erased the dot and every line touching it, leaving a completely
  blank cell for a commit that is on the graph. Saturating collapses the overflowing
  lanes onto the last column, reading as a gutter of "more lanes than fit", and
  always keeps the node visible. Only the x mapping saturates; every topology
  decision still compares the true columns. The right-edge clip stays as a second
  line, so no stroke width or dot radius bleeds over the commit text.
  `a_lane_past_the_reserved_width_is_drawn_at_its_edge_not_off_it` pins both halves.
  Each edge
  `(from, to, color)` = one line segment. Lines touching node split around dot. No incoming line for first commits (no parent above)
- **Text**: summary clipped via `with_clip_rect`. Authors colored by hash. Refs colored by name hash (12-color extended palette)
- **Clipboard**: SHA copied to both clipboard + primary selection on click

### Textconv (`src/textconv.rs`, `src/diff/convert.rs`)
A repo setting `*.zip diff=archive` + `[diff "archive"] textconv = bsdtar -xOf` gets a
readable diff from `git show` and `Binary files … differ` from gitkay, because **libgit2
does not implement textconv** — there is no option to turn on, so honouring it means
running the command ourselves. This is the **only** place gitkay runs an external
program.

**> The hazards here are not obvious from the code, and no longer written up
anywhere. Take the invariants below as the whole of it before changing driver
resolution, the conversion memo, or the caches in front of them.**

The invariants:

- **The switch is `[diff] textconv` (default on) and lives on `DiffSettings`** — so it
  joins `DiffCacheKey` and the config-reload comparison with no second edit site, and
  `diff_store::entry_key`'s exhaustive destructure makes omitting it a compile error.
  No toolbar checkbox: whether this machine may run external commands is not a
  read-while-reading decision.
- **`Textconv` is threaded as a parameter, never a global** — inside `BuildEnv`, down
  `get_diff_data` → `build_diff_data` → `append_diff_body`. A global would make
  `get_diff_data` depend on invisible process state, and the suite needs per-repo
  drivers. It shares that value with the progress sink (see **Diff-load progress**)
  and `may_split` because the pipeline sat at clippy's argument limit carrying the
  drivers alone; a further capability costs no signature change.
- **A driven row is costly whatever its size** — byte-thresholding cannot see a
  subprocess coming. `RowCostProbe::driven` routes it to the heavy lane and makes its
  stats job send a file count and stop, so no driver ever runs on the commit-list
  column's path. Ask `may_be_driven()` / `is_driven()`, never the private bit.
- **Failure falls back to the raw body and makes the build `BuildOutcome::Incomplete`**, which
  keeps the diff out of **both** caches. A transient failure served for weeks (disk) or
  for the session (LRU) is the failure mode this exists to prevent. Four routes reach
  the flag and only one is a failed conversion.
- **An edited driver takes effect without a restart.** `Textconv::invalidate` re-resolves;
  the fingerprint (config keys **and** `.gitattributes`) is part of `DiffCacheKey` and the
  store key, and the commit-list stats map is dropped with them. There is exactly ONE
  copy of that fingerprint (`GitkApp::store_drivers`, an `Arc<AtomicU64>` handed to
  `DiffStore::open`) — a mirror is the bug this replaced.
- **A hidden driven deletion (`hide_deleted`) still runs its driver.** Its counts are
  the converted patch's, which the diffstat and the sidebar promise, so the conversion is
  bracketed by `DiffRows::mark`/`rewind` instead of skipped — in the print pass and the
  sweep alike: the counts on its `FileEntry` survive, the rows, their text and their
  width do not, and a swept one is not `move_to_end`ed, having written nothing.
- **`cachetextconv` is honoured for READ only. gitkay never writes it** — doing so
  correctly means reimplementing `notes.c` (git fans the tree out as it grows, writes the
  ref once per run, and every ref write under `refs/` would trip our own watcher).
  `a_conversion_never_writes_to_the_repo` pins it as an invariant, not an omission.
- **Conversions run through `sh -c '<cmd> "$@"' <cmd> <file>`, git's own shape**, with
  stdout to a private unlinked FILE (not a pipe — a forking driver defeats a pipe's EOF),
  a temp copy written `O_EXCL` at 0600 inside a 0700 directory, `TEXTCONV_TIMEOUT` (10s)
  per command, and a hung-driver latch so one blocking driver costs one deadline rather
  than one per driven file.
- **`FileEntry::is_binary` is deliberately FALSE for a converted file** (the `'B'` marker
  is swallowed), which is what gives it highlighting and word-diff. So the write layer
  must read `delta_is_binary` (which sniffs blobs), never the displayed flag — and a
  converted file's hunk clicks are refused as `TextconvNotApplicable`, its coordinates
  naming text that exists in no blob.
### Write actions (`src/apply.rs`)
Right-click in the diff pane or file sidebar to act on a hunk or a file. The verb comes
from the row kind via `ApplyAction::of` → `CommitKind::of` (uncommitted ⇒ Stage, staged ⇒
Unstage, real commit **or combined range** ⇒ Revert). Every action is reversible, so none
prompts. Applies run on a `gitkay-apply` worker, one at a time, and arm the same debounced
reload the git watcher arms — that armed reload is the *only* post-write refresh, on the
failure branch too.

**> This code can destroy uncommitted work, and each guard below exists because of
a specific libgit2 behaviour rather than out of caution. Which behaviour forces
which guard is not written up anywhere, so the guard's own test — every one has a
test demonstrated to fail without it — is the only place that argument survives.
Read the test before removing a guard.**

The invariants:

- **Because nothing prompts, every decision is taken before anything is written**, and
  libgit2 will not take them for us. Its **hunk callback is not a gate** (deletes and
  renames are carried out outside the patch machinery, so an acceptance count of zero
  does not mean nothing happened); its **workdir reader follows symlinks**; and its
  display-side builders fold "could not read" into "there is nothing there".
- **Patch application is the mechanism for HUNKS, not for everything.** Whole-file
  stage/unstage are direct index operations (exact for binary, modes, CRLF); a whole-file
  binary revert restores the parent blob; everything else regenerates the diff through the
  *same* `diff.rs` builder and lets libgit2 reverse and select. `repo.apply` commits its
  own index writer — that path must NOT call `index.write()`; the index routes must.
- **A failure to READ is never a benign default on a write path.** Every tree, entry and
  blob the write layer needs, it resolves itself (`head_tree_for_write`,
  `parent_tree_for_write`, `side_blob`), because the display's `None` means "no such
  file" and would silently stage a deletion. Only `NotFound` counts as absent — not
  EACCES/ELOOP/ESTALE (`path_present`).
- **The worktree is touched only through lstat-first helpers** (`worktree_content` →
  `Absent`/`Blob(oid)`/`Other`), or a guard validates one file while the write lands on
  another through a symlink. Known limitation: the hash is of RAW bytes, so
  `core.autocrlf`/`ident`/LFS repos get a permanent `ChangedSinceCommit`.
- **Paths are carried as raw bytes**, never the lossy display `String` — a non-UTF-8
  filename used as a pathspec matches nothing and the write reports success having done
  nothing. That is what makes the crate **unix-only** (`compile_error!` in `main.rs`).
- **A patch is never generated through an option that HIDES content.**
  `DiffSettings::showing_all_content` — ignore-whitespace and ignore-blank-lines — is
  cleared for every action diff, because a diff that hides real changes does not
  describe the file and cannot be written to it. That is also the whole of `hunk_fit`'s
  correctness argument: those are the ONLY options that diverge from the display, and
  hiding a change can only ever make the generated hunk WIDER (a hidden change reads as
  context, which splits the display into narrower hunks and can never merge it), so an
  overlapping-but-wider hunk is never "more of what the reader clicked". Such a click is
  refused as `HiddenByOption`, carrying the toggle's own name from `hiding_options` —
  diagnosed by regenerating the diff **as shown** and asking whether the clicked hunk
  fits there, since `Exceeds` alone cannot tell "the toggle hid this" from "the file
  moved on". One list in one place: an option added to `diff_opts` but not to those two
  methods silently makes both the write and the refusal wrong.
  `hide_deleted` is deliberately NOT on that list: it drops a file's ROWS from the pane,
  never a delta from a `git2::Diff`, and every action diff is a raw `git2::Diff` built
  from `diff_opts`, which never reads it. `showing_all_content` passes it through and
  `hiding_options` skips it — listed, it would make `hiding_label` answer with it alone
  ticked, for a refusal no hidden file can cause.
  **WHICH option is named is asked, not guessed.** With both toggles on, "the first that
  is on" blamed whitespace for a hunk that blank-line hiding had merged, and the reader
  unticked it, retried and was refused again naming the other. `hiding_options` pairs each
  option that is ON with `self` carrying *just that one* cleared, and the refusal path
  clears each in turn: the one whose absence stops the clicked hunk fitting is the one
  holding the wider hunk together, and the only one whose name makes "turn it off" true.
  Every probe is an `as_shown_diff`, so this costs nothing outside a refusal.
  **The clearing is `action_diff`'s own, not a flag it takes**, and the diagnosis diff is
  a second entry point (`as_shown_diff`) that hands back the diff ALONE — no
  `ActionTarget`, which is what a diff is applied THROUGH, so the one shape forbidden
  above is unapplyable rather than merely commented as unused. As a fourth parameter it
  was a bare `bool` beside `reversed`: a later write route passing `true`, or swapping
  the two, compiled and wrote a patch the reader never saw.
- **Refusals name an action that works, and exist because the alternative is a
  permanently false reason**: `RenameNeedsWholeFile`, `CopyNeedsWholeFile`,
  `TextconvNotApplicable`, `HiddenByOption`, and symlinks/gitlinks on the worktree
  routes. Modes are read
  from the **trees** via `TreeEntry::filemode` — `DiffFile::mode()` `panic!`s outside
  git2's canonical seven and a tree-to-tree diff carries the tree's mode verbatim.
- **The uncommitted row lists UNTRACKED files** (`worktree_git_diff` — the one
  definition the pane, the stats column and the cost probe share; ignored files, nested
  repositories and anything but files and symlinks stay out, and a repository with
  `status.showUntrackedFiles = no` gets none, as it asked), **under a budget**:
  `MAX_UNTRACKED_FILES` (1000) and `MAX_UNTRACKED_BYTES` (16 MB). Past either, EVERY
  untracked file is withheld — the tracked changes still show — and the pane's header
  says so (`UntrackedTally::notice`), because a stray build tree or `node_modules/`
  nobody gitignored would otherwise be read whole and listed row by row in a sidebar that
  is not virtualized.
  **libgit2 is never asked to walk untracked files, because nothing about how it does so
  can be bounded or scoped**, and each way it was asked has already been a bug. Its
  recursion into a new directory has no budget. Without recursion it lists the directory
  as ONE entry (`fresh/`) and matches a pathspec against that entry — so `-- fresh/dir`,
  and a Stage (whose action diff is scoped to the one file), found nothing inside it. And
  deciding whether a new directory is wholly ignored scans it, unbounded, unless
  `enable_fast_untracked_dirs` is set. So `worktree_diff_reporting` is: an UNSCOPED
  listing (`worktree_listing` — untracked entries, no content, no recursion, fast dirs);
  `tally_untracked`, OUR walk of the new directories under the budget, applying the
  user pathspec itself through libgit2's own `Pathspec` matcher (`path_matcher`),
  pruning directories it cannot reach, skipping ignored entries and nested repositories,
  and stopping at the first file past a limit — or past `MAX_UNTRACKED_WALK` entries
  LOOKED AT, ignored ones included, since those cost an ignore lookup each and never
  count toward the file budget (the notice's counts are lower bounds). **Running out of
  walk is "over" only once a file has been found**: a walk that met nothing but ignored
  entries found nothing, and treating it as over put a row and a notice on a clean
  worktree whose only novelty was a big gitignored build tree. **The listing is the ONE
  walk of the worktree** — what any worktree diff costs, `git status`'s own cost — and the
  diff is then taken over EXACTLY the changed tracked paths the pathspec covers (read off
  the listing, filtered by the same matcher) plus the untracked files found, which
  libgit2 reaches by path rather than by walking. The listing cannot be that diff itself
  — a new directory is one entry there and its untracked files carry no content — and a
  `git2::Diff` has no way to drop entries, so reusing it would mean a second full walk
  to rebuild the tracked half. An empty pathspec means everything, so "no paths" is answered with an
  empty diff rather than spelled; an unfiltered view with nothing untracked takes the
  listing as it is. `source_diff` therefore takes the settings: the worktree arm builds
  its own options rather than using the pipeline's. The Stage write's action diff is
  tracked-only (`worktree_tracked_diff`), an untracked target never reaching it.
  The row's EXISTENCE asks `worktree_has_changes` (the listing plus a tally that stops
  at the first file), not the
  diff, so an over-budget tree alone still gets the row, and its pane is where the
  withheld files are explained — which is also why `build_diff_data` takes its header as
  a closure, built after the diff. Whole-file Stage needs nothing new (`index.add_path`),
  but **a hunk click on one cannot go through `repo.apply`**, which wants an index
  preimage for an `Untracked` delta and refuses ("index does not contain …"). Its one
  hunk is the whole file, and nothing about the hunk can say whether the file still holds
  what was shown: `hunk_fit` reads the display's OLD side, which a new file has none of,
  and the header (`@@ -0,0 +1,N @@`) is only a line count. So the check is the CONTENT —
  `FileEntry::new_blob`, the displayed blob id, recorded at print time because libgit2
  only knows an untracked file's id once it has read it. `stage_untracked_as_shown`
  stages through `add_path` — `git add`'s own clean filters, `core.fileMode` and symlink
  rules, which the displayed id was computed under too, where hashing and staging the
  raw bytes disagreed with both and refused every click on a filtered file — then reads
  the id back off the entry it just staged and writes the index only if it matches,
  re-reading it from disk otherwise, so what is checked is what gets written
  (`staging_an_untracked_files_hunk_refuses_content_changed_since_it_was_shown`,
  including a same-line-count rewrite, and `…_follows_git_adds_rules`). The cost probe
  charges any side whose blob is not in the odb — the worktree side of every
  uncommitted delta, modified or untracked — at its `stat` size.
- **The context menu takes its oid from the diff on screen (`PaneLoader::shown`), never `selected_oid()`**, and
  is pinned to the diff it was opened over by `diff_menu_salt` — otherwise an open menu
  survives the diff being replaced and writes a file the user never right-clicked.
- **Each destructive guard is pinned by a test demonstrated to fail without it.** A new
  guard without one is not covered. Assert through a **reopened** `Repository` when
  testing that a mutation reached `.git/index`.

## Tests

Each module carries its own `#[cfg(test)]` suite: `config` (TOML parsing +
clamping), `highlight` (theme/palette resolution), `cli` (rev-vs-path
classification + pathspec/title helpers), `cost` (the probe reporting blobs and not patches, totals across files, one-sided
and driven deltas, the worktree side of an uncommitted delta charged at its `stat` size,
the built sizes agreeing with the probe's, and measuring a row not moving its numbers), `worktree` (untracked files listed whole and ignored ones skipped, a path filter
reaching into a new directory off one listing, a nested repository, both budgets and
the walk limit, ignored-only directories, `status.showUntrackedFiles = no`), `emphasis` (word-diff laziness by window, block alignment and its
fallback to pairs, the pass budget), `diff` (line/file lookups, content hashing, the progress a build reports as it goes — a
control asserting the sink is untouched beforehand, since a `BuildEnv` dropped
anywhere in the pipeline would leave the placeholder frozen at its defaults rather
than fail — and the textconv substitution over real temp
repos: the delta boundary a typechange breaks, the sweep — its synthesized header and
the entry re-ordering that follows it — the two mode sources, the unmerged path
that used to switch textconv off for the pane, the conflicted path whose null old oid
used to fail the whole diff, the rename across a driver boundary that used to run
the wrong converter, the converted output holding a NUL that libgit2 re-sniffed as
binary, and — as a pure unit over a hand-built list, since the shape is about order
alone — the scroll anchor's rung 4 against the swept entry the sweep leaves at the
tail; and, likewise as pure units, `order_files`: the re-lay that moves the lines and
the entries together, the bodyless entry that moves without rows, the idempotence
every install rests on, the non-permutation refused whole rather than
half-applied, the re-lay sharing the very same text arena chunk for chunk (it moves
rows, never text), and a held copy — the highlight worker's `Arc` — keeping its old
order across the re-lay; and the row container itself: `heap_bytes` held to exactly
the row buffer at 20 B a slot plus the chunks' bytes and the summary's blocks over a real build (no dead
text), rows of no text needing no chunk, a build that runs out of `u16` chunk
indices failing rather than wrapping — at `DiffRows`, and through a real build under
shrunk limits (`tests::with_build_limits`, a thread-local override `build_limits` reads
on the building thread): `build_diff_data` returning the failed diff on both patch
passes, and a split worker abandoning the split — and the split pass's merge measuring
exactly what pushing the same rows does, both with the parts' text copied and with their
chunks adopted; and `LineNoGutter`: the widths taken over a whole diff, the side no
row carries being dropped whole, and every patch row filling exactly the width
`chars()` promises — the two halves the pane reserves and draws with, which is
what stops them drifting; and `wrap`, whose two mappings are checked against a
brute-force layout over widths that straddle the boundary in both directions, plus
the boundary itself — a line exactly as wide as its column takes one row and one
byte more takes two — the slices tiling a line exactly, a multi-byte line slicing on
character boundaries, the over-cap build falling back to the identity, and the two
things TAB costs: no row of a tab-indented line drawing past the pane's columns
(measured against an independent column count, and demonstrated to fail under a byte
measure), and the block skip — agreeing with the per-line measure over blocks either
side of the narrowest body and exactly on it, with tabs, a saturated count, the gutter
on and off and the floor width, that narrowest body being the minimum over every
`LineKind`, and the measure reading the text of only the lines it walks; and `side`,
whose subject is a MAPPING rather than a filter — `Both`
being the identity, each mode keeping exactly the other side's lines, a hidden line
resolving to its run's collapse point, the runs strictly increasing in view row (the
invariant both binary searches rest on), a run at the very start and a diff hidden
entirely, `lines_of_rows` spanning the hidden lines it covers, an over-cap build
falling back to the identity, and the composition with a real `WrapIndex` where the
hidden run wraps too, so what it removes is its ROWS and not its lines; and `arena`,
whose oracle is a `Vec<String>` that cannot get an offset wrong, driven by random
pushes, reserved rows filled by `set`, nested marks and rewinds, and split-pass parts
(built the same way, one level of their own parts included) appended anywhere — inside
a mark later rewound too — under every `adopt_min` either side of 8-to-100-BYTE caps — runs of one-row parts
alternating adopted and copied chunks among them, each append whose copies fit held to
keeping the tail it found —
so the shapes a 64 MiB cap meets on a huge diff happen within a few rows, and every row's
tab count is held to a recount of the model's TEXT (runs of tabs either side of the `u8`
saturating included); it also holds
`heap_bytes` to exactly the rows' text, the one check that sees dead text a rewind left
behind — plus pins for the first chunk growing and the tail allocated whole after the
first seal — a rewound one included, checked after every write the oracle makes into the tail (a push, a `set`, a merge's copies) too —
`with_capacity`, `finish` shrinking the rows, a row over the cap getting its
own exactly-sized chunk while the tail keeps its slot, a rewind across a seal and one
onto an empty tail (which starts a fresh tail rather than reviving the chunk pushed past
it), a merge alternating adopted and copied parts filling ONE tail under one whole-cap
reservation, a split part reading back
the same adopted or copied (and adopted chunks moved, not copied), running out of `u16`
chunk indices failing rather than wrapping — and staying failed across a rewind — the
merge copying instead of adopting near that limit (pinned by allocation, since adopting
there ends at the same chunk count), and an over-long row cut on a char boundary, counting the tabs it kept). `lines`' suite
holds the summary to a brute-force recount from the text over about two and a half
blocks of every row shape and over a `gather`ed permutation of them, and `tab_count` to
the true count of a saturated row,
`diff`'s `a_built_diff_answers_one_question` (the three outcomes and the precedence —
no rows is `Failed` whatever else was recorded), with each consumer's reaction to them
pinned where it lives — the LRU (`the_diff_cache_keeps_only_a_faithful_build`), the store,
the warm (a `Failed` build not latched as unconverted), the arrival of a failed warm and
the git reload's rebuild of an incomplete diff on screen — each demonstrated caught by
breaking it; `config_reload` (one row per config key, each moving exactly the field it feeds, to the
value the new config means, and back; a reformatted save, an unchanged unresolvable value
and spelt-out defaults planning nothing; toolbar-owned settings never the config's; and a
warning raised by the save that changed its source and not the saves after it — each rule
demonstrated caught by breaking it), `commit_list` (fake oids, no repository: a rebuild keeping the selected commit and
falling back to row 0 (and an empty list selecting nothing), a rebuilt reflog keeping the
POSITION where by oid it would land on another entry for the same commit, the real list
keeping the reader's choice off a provisional one but neither the app's own pick nor a
choice off a real one, `--combined` at startup, an append extending the matches and the
graph exactly as a whole install would and keeping the cursor, an append that cannot resume
laying out again and keeping the selection, `select` reporting only a real move, matches
stepping and wrapping, a query typed before the list arrived, and the `Rows` the history
loader reads — each rule demonstrated caught by breaking it; plus the index maps, the branch
highlight and the startup pick, moved with it),
`shown_diff` (a hand-built diff in delta order: a replace laying the pane out in the
sidebar's order with the rows renumbered and the line ranges and test flags derived from
the laid-out files, `take` handing back the laid-out rows, colour and flags and leaving
no layout behind, a re-lay reporting only rows that moved and dropping their emphasis,
every rebuild of the rows moving the layout generation, and the span writers — each rule
demonstrated caught by breaking it; plus the file-list builder's suite, moved with it),
`pane_colour` (driven through its events alone, with hand-built rows and the test
highlighter: one pass per change and only the current pass's end settling, nothing to
colour settling at once, an install unsettling only a diff awaiting its pass, the pass
seeded from the file in view, syntax off handing no job the highlighter it keeps, the
band waiting for a highlighter, the first diff and the pane's pass and re-aiming on a new
diff or a moved view, and the prewarm polled or replaced — each rule demonstrated caught by
breaking it), `pane_loader` (driven through its events alone, over a real claim map and no repository:
the row on screen not loaded again and an abandoned wait superseded, the pane cleared to
nothing, the scroll plan, a bounce-back waiting on the foreground load still running —
its progress included — and one that bailed redispatched, an unqueued or virtual load
never waited on, the wait's clock kept across a burst, a wait surviving a span-only
reload, a respanned or stale diff on screen, the install's two outcomes and its
supersession, adoption — leaving and returning, a span-only key move keeping it, an
install of another diff or of the key on screen ending it — the warm drain's frame order
(a warm that sends and releases mid-drain installed, never rebuilt; one released without
sending falling back), and `arrival`'s table row by row — each row a baseline with its one
deciding fact flipped, every drop with its reason, the precedence where two rows match,
and the retired `warm_disposition` truth table ported whole),
`history_loader` (driven through its events alone, with fake oids: the four gates, both
routes, the answers given without a load, an absent prefix answering its extensions and
backspacing while a capped one and a rebuilt history are not remembered, a walk kept
while the query extends it and abandoned otherwise, waiting behind a load in flight, a
lost load retried once, a miss standing until the history could have changed it, a hash
typed before the list, and the next page's gates and end — each rule demonstrated
caught by breaking it), `pane_position` (driven through its events alone, with hand-built rows and no
repository: a switch restoring both panes and an unvisited commit opening at the top, a
rebuild's anchor resolving and moving the remembered line with it, an anchor dropped by
another row's install and by a kept one, every selection dropping the pending targets,
the sidebar's restore held back mid-load and the follow not undoing it, the page keys
yielding to a pending target, replaced or re-laid content rebuilding both indices, and
the four index/target transitions on their own — each rule demonstrated caught by
breaking it), `stats_ledger` (driven through its events alone, never its fields: the two-phase offer,
the reflog dedupe, the pane leaving its own virtual row out, an invalidation re-opening the
gate before anything lands, a stale or short result re-opening it and a failure not, the
install rule's refusals, the harvest refusing a diff counted another way — the shared
driver cell read live — and the cross-writer orders: a toggle told before or after the
outgoing harvest giving the same ledger, and a stale result, a harvest and a deferred
`FilesOnly` landing in turn), `diff_provider` (the store written only for a slow, faithful build and read back, the
speculative path alone capped, no store still building, and the drivers a build runs
being the ones its own settings ask for), `diff_cache` (LRU eviction, and what `insert`/`retain_keys` hand back: the
overwritten value, the LRU victims in order, the purged values), `reaper` (a disposed
value is dropped on `gitkay-drop`, not the caller's thread; with no thread, or one that
is gone, it is dropped inline), `diff_store`
(codec round trips including a non-UTF-8 path, every tag and a diff `order_files`
re-laid into a non-identity order, key derivation, load/save
over real temp repos, the entry cap from both sides (the measured 76.5M-line shape
refused from its line count alone, and a few enormous lines refused only after
encoding), the VERSION 8 decode's refusals (a text block claimed past one chunk,
refused before anything is sized by it; a row split inside a code point; lengths that
do not sum to the block; trailing bytes; and the two that would panic on render rather
than in decode — an Add/Del row with no one-byte marker for `LineRef::body`'s `[1..]`
(empty, or a first character wider than a byte), and a file whose `diff_line_idx` is
past the rows), each decoded row's tab count against a recount of its text (the one
pass over the block handing every row exactly its share), VERSION 6 and 7 entries
missing and being deleted through both `load` and `load_stats`, and the pruner's
eviction + temp sweep),
`word_diff` (LCS word
alignment), `testcode` (test-path classification per convention, including the
negatives a looser rule would catch — a test-SUPPORT package under `src/main/`, a
directory merely containing `test`, an API `spec/` — and the Maven directory parse),
`claims` (a duplicate claim refused and released on drop, a panicking holder
included, only an adoptable warm adopted, and unadopting keeping the claim), `prefetch` (the coordinator's scheduling decisions, driven through its message
protocol rather than by reaching into its fields: the heavy lane's two admission
bounds and the stampede a whole dispatch would otherwise commit, the deferral round
trip — and the band boundary it must not cross, the one way a superseded target can
reach the live band — the conversion charge that keeps a driven row from being admitted
as free, stats claiming, a warm claim's lifetime (held by its job, handed back to `finish`
by a bookkeeping outcome and released only after the record, freed by a failed send), the
every way a handed-off warm is delivered by the pool — coloured by the tokenizer (on its
own channel, so an inline send cannot pass for it), left in the channel by an exiting
tokenizer, or coloured inline when it is gone — each releasing the claim only after its
send; an adopted warm delivered at once and uncoloured by the worker, and an adopted oversized or unconverted one sent uncacheable before its
claim goes back (the unadopted control still dropped on the worker), and a warm the reader
left unadopted — still claimed, adoptable again),
`tokenizer` (the queue nearest the CURRENT anchor first — the `aim` the pool publishes
— re-ranked when it moves and evicting the farthest, a warm evicted through `accept` or
left in the queue by an exiting tokenizer delivered uncoloured and unclaimed, and an
adopted warm delivered at once or ahead of the next pass), `commitgraph` (the file format, over fixtures this suite writes itself so it depends
on no `git` binary: both on-disk shapes, a zeroed generation refused as the
pre-2.19 marker it is, a chunk whose claimed end is past the real end of the file,
and a chain naming anything but a hash — the file names the files to open and a
repository is untrusted input; then the changed-path filters, where the hazard is that
a writer and a reader sharing a WRONG hash agree perfectly, so the hash is pinned
against vectors from a separate implementation — murmur3's own published ones, and
git's two Bloom seeds over paths — and the rest asserts what a filter must never do:
rule out a path the commit changed, or read a "too large" filter as anything but
"maybe". **The check those cannot make is against git's own filters**, which needs a
`git` binary and so cannot live here: it was run by hand over two repositories whose
graphs git wrote with `--changed-paths` (13,424 and 4,336 commits, both hash versions),
asserting across 223,910 changed paths that not one was ruled out — re-run that, not
just the suite, before trusting a change to the hashing), `topo` (the walk: a brute-force topological oracle,
the merge-grouping property a reader actually sees, a deliberately stale graph, the
ancestry-closure guard, and `--first-parent`; each of the three mechanisms was
demonstrated to fail a specific test when removed — and the parity that matters most
is not in the suite at all, being a comparison against `git rev-list --topo-order`
itself on the kernel, which is what any change here should re-run),
`history` (the walk over real temp repos: the tail extension against a full walk,
the provisional walk's agreement with the real one and the two orderings that break
it, the path filter's parent rewriting, `--first-parent`, `--follow`, the reflog and
the range endpoints, and `scope_notice` over every shortfall it names — driven
through a whole `load_commits_inner` (`walk_notice`), so the `TipPaths` under test is
the one the loader really computed, and each with a control asserting what the list
still holds, since a notice that fires on a healthy view is the failure worth
catching — sharing `main`'s
`scope`/`summaries`/`real_commits` fixtures rather than keeping copies that drift), `textconv` (driver resolution and its re-resolution after `invalidate`, the
runner's argument shape, its two bounds and the fork that used to defeat them, the
hung-driver latch and the reload that re-arms it, the reported driver CHANGE that lets
the two caches be dropped — including one carried by a key only libgit2 reads, which
the map-based fingerprint missed, and one carried by `.gitattributes` alone, which a
config-only fingerprint missed — the two independent file offsets that keep a late-writing
grandchild out of the output, the conversion memo — including the basename and the
script stamp that keep two paths and two script versions apart (a same-length re-save
inside one mtime second included), the worktree the
stamp of a relative command is resolved against and the bare command word that is not
stamped against it at all — the temp copy's
permissions, and the notes cache
read out of fixtures written in git's own layout, flat and fanned out — every driver
fixture a `/bin/sh` script, so the suite depends on nothing else), `apply` (the largest suite — hunk matching and error phrasing
as pure units, then stage/unstage/revert end-to-end over real temp repos: renames,
binaries, symlinks, modes, and every refusal the write layer owes the user), and `main` (graph
layout, diff integration over temp repos, and UI helpers — including
`loading_diff_text`, whose cases (three phases, and an adopted warm building in the
background) are each a sentence the reader will stare at while they wait;
the synchronous fallback's result decided like a worker's (a
failed build not installed, a successful one unsettling colour); and
the soft-wrap seam: a wrapped line's rows tiling it under one gutter,
the spans rebased to the window each row draws, and — headless, through
`show_virtualized_diff` itself — the pane laying out VISUAL rows while reporting
LINES, with a `wrap: None` control that pins the default as the identity). The graph-layout suite uses fake
OIDs via `oid(n)` — no real repo needed — and pins the layout invariants (lane
stability, merge diagonals, convergence, out-of-scope-parent continuation
lines; `grep 'fn test_' src/graph.rs` for the list), plus
`layout_resume_matches_full_layout`, which pins the append contract. Change
`layout_graph` only with that suite green. Its two fixtures — `oid(n)` and
`commit(id, parents)` — stay in `main.rs`'s own suite, which is the larger user of
both, and are `pub` so the graph suite can share them rather than keep a copy that
drifts.

**A test that needs a real `egui::Ui` goes through `run_headless`, never a bare
`ctx.run_ui`.** epaint `debug_assert!`s in `TexturesDelta::drop` that a frame's
deltas were handled, and the first pass always produces one — the font atlas — so
dropping the `FullOutput` panics. It is a *debug* assertion, which lands on exactly
the wrong side of the profile split: CI's gating suite runs dev and fails, while
`--release` (release.yml, `%check`, `check()`, `debian/rules`) is silent, so the
same test passes for the packagers. `run_headless` calls egui's own
`FullOutput::drop_without_applying_deltas`. A test whose subject is how many rows a
virtualized list lays out takes `run_headless_input(headless_screen(w, h), …)`
instead, so the viewport is a stated size rather than whatever egui defaults to, and
one whose subject is what got painted takes `run_headless_shapes`, which hands back
the frame's shapes — the one path all three share, so none drops the deltas itself.

**No test may depend on the developer's own git config or attributes, and that is
enforced by construction rather than by convention.** `temp_repo` builds a repo the
machine cannot reach into, in three moves:

- **`confine_config_to_the_repo`** replaces the repo's config object with one holding
  only its own `.git/config` (`git_repository_set_config`), so the system, XDG and
  global levels are not merged in at all. The app must read all four — git does, and
  honouring the reader's `[diff "archive"]` is the point of the textconv feature — but
  a test that reads them asserts against dotfiles. Shadowing key by key is **not** an
  alternative: `[diff "<name>"]` sections have unbounded names, so there is no key to
  shadow and no list that stays complete. The local file is read off `commondir()`, not
  `path()`, so a linked worktree (whose gitdir holds only the optional
  `config.worktree`, added at its own level) is covered too.
- **`core.attributesFile` and `core.excludesFile`** are pinned to an empty file inside
  `.git`. Config confinement alone does not close these: left unset, libgit2 falls back
  to `$XDG_CONFIG_HOME/git/{attributes,ignore}` through the **sysdirs**, which no config
  level controls. Without the pin a `~/.gitattributes` line as ordinary as
  `*.zip diff=archive` decides which fixtures are driven, and a `~/.gitignore` decides
  which untracked fixtures a worktree diff can see at all.
- **`init.defaultBranch`** is stated in the init options (`initial_head("master")`),
  being the one key that is read before the config can be replaced — and
  **`external_template(false)`** is stated beside it, closing the other half of that
  same window. `RepositoryInitOptions::new` turns the flag ON, and libgit2's
  `repo_init_structure` then reads `init.templatedir` out of the DEFAULT config (system
  + XDG + global) and copies that directory into the new `.git`. A template holding an
  `info/attributes` therefore lands one inside `$GIT_DIR` — which libgit2 reads at
  HIGHER priority than `core.attributesFile`, so nothing below can shadow it, and a
  line as ordinary as `*.zip diff=archive` would decide which fixtures are driven.

`core.autocrlf=false` / `core.fileMode=true` / `core.symlinks=true` are still written
explicitly — not to un-inherit them, but because libgit2's own defaults are
platform-derived and these three decide test outcomes (with `autocrlf` on, reverted
patches land through the CRLF filter and the on-disk assertions compare `"x\r\n"`
against `"x\n"`).

Three tests in `test_repo.rs` pin the isolation itself, `a.zip` being the probe a real
global driver is most likely to claim. Verified end to end: under a `HOME` holding
`autocrlf=true`, `fileMode=false`, `symlinks=false`, `defaultBranch=trunk`,
`renameLimit=1`, `noprefix`, `mnemonicprefix`, a `* diff=archive` attributes file and a
`[diff "gktest"]` of its own, the suite goes from **57 failures to 0**.

Two consequences. **Reopening a repo goes through `open_repo`, never
`git2::Repository::open`** — a fresh handle builds a fresh config from the machine's
files and silently undoes all of the above, and reopening is routine here (it is how the
write layer reads `.git/index` back). And a test may now assert on driver identity, but
**still not on the driver COUNT** and still under a name nobody has (`gktest`): the
count is a property of the fixture, and asserting it invites a reader to "fix" it by
re-admitting the global config. The residue this does not cover is the system-wide
`/etc/gitattributes`, which is reached through the sysdirs alone; nothing short of
libgit2's `GIT_OPT_SET_SEARCH_PATH` (an `unsafe fn` in git2, mutating process-global
state) removes it, which is not worth `unsafe` for a test fixture (the crate's one
`unsafe` is `mem::pin_mmap_threshold`, which pays for itself in resident memory).

Read the initial branch back with `repo.head().unwrap().name()` all the same, as
`default_scope_is_current_branch_only` and the shared `merged_history` fixture do:
naming it ties the fixture to `temp_repo`'s choice, and `set_head` on a branch the repo
does not have succeeds (attached-unborn HEAD) only for the following `checkout_head` to
panic on `GIT_EUNBORNBRANCH`.

For the history: a developer's own `[diff "archive"]` used to be enough to turn a
symlink fixture binary and a whitespace-only fixture into one with a patch body (a
repo-local `diff.<name>.textconv` does not shadow a global `diff.<name>.binary`), and
their `*.zip diff=archive` was enough to fail
`a_repo_with_no_drivers_still_resolves_to_an_empty_map` outright. The same machine's
`diff.noprefix` is why `header_prefixes` exists rather than a hardcoded `a/` — that one
is a real-world case the app must handle, not merely a test hazard.

`src/test_repo.rs` (`#[cfg(test)]`, so nothing lands in the binary) holds the temp-repo
helpers the `apply`, `diff_store` and `main` suites share — `temp_repo` and
`open_repo`/`confine_config_to_the_repo` (the isolation above),
`write_file`/`stage`/
`commit_index`/`commit_file`/`commit_bytes`/`commit_rename` to build history,
`rename_file` to move a worktree file (its own helper rather than folded into
`commit_rename`, because several tests edit the file *between* the move and the
commit), `stage_gitlink`/`write_conflict_stages` to build the two index shapes that
need a hand-rolled `git2::IndexEntry` — a submodule entry and a path left unmerged at
stages 1/2/3 — `commit_at`/`commit_file_at` to state a commit's TIME and parents explicitly — the
other helpers inherit `now()`, which stamps every commit in a test with the same
second, so an ordering derived from time (the provisional heap walk sorts on exactly
that field, and the shapes that break it are a parent dated newer than its child, or
a merge base newer than the side branch below it) is unreachable without them —
`remove_loose_object`/`corrupt_head` to break a repo the way a pruned odb or a bad HEAD
does (the failure-to-read guards need them), `write_attributes` to change a fixed
commit's diff without touching the commit (libgit2 reads `.gitattributes` from the
working tree — the diff store's key depends on it), `set_config`/`write_driver` plus
`driver_script` to stand up a whole textconv fixture (a `[diff "<name>"]` section, the
`.gitattributes` line that selects it, and a `/bin/sh` script to run),
`write_commit_graph` / `write_commit_graph_exact` /
`write_commit_graph_with_changed_paths` / `write_commit_graph_with_bad_parent` to put a
commit-graph beside a real repository
— every column filled from the real commit, because **libgit2 reads this file** and a
fixture that lies about a commit's parents corrupts `git2`'s own revwalk (measured:
truncated to one commit); `_exact` deliberately writes an ancestry-UNCLOSED file, which
the walk no longer refuses but merely stops at (see **The commit order**), and
`_with_bad_parent` writes a position past the end of the chain, which it does refuse —
that one is usable **only where nothing afterwards walks the repository through
libgit2**, which does not truncate on a bad position but HANGS — and
`read_file`/`index_blob`
to assert on the worktree vs. the index separately. Add fixtures there rather than
re-rolling them per module.

The same rule covers the `DiffSettings` baselines, which are **two values, not five**:
`diff::tests::base_settings` (every toggle off) and `crate::tests::probe_settings`
(stats and rename detection on). `diff::tests` is `pub` so the first is shared rather
than copied — `main`'s `ds` is a re-export of it — and `diff_store`'s suite imports the
second under its own local name. A suite that spells the literal out instead is one
whose asserted key or diff can drift from every other suite's while looking identical.

The write layer's tests are the safety net for code that can destroy uncommitted work, so
each destructive guard is pinned by a test that was **demonstrated to fail without it**
(revert refusing a file changed since the commit, a stale hunk click on a deletion staging
nothing, a whole-file revert keeping a later change to the same file). Keep that standard:
a new guard without a test proven to catch its removal is not covered.

Assert through a **reopened** `Repository` when the thing under test is that a mutation
reached `.git/index`. `repo.index()` returns the repo's cached in-memory index — the very
object `stage_file`/`unstage_file` just mutated — so a test that reads it back passes with
or without the `index.write()`. That blind spot is why the whole-file routes went
unpinned; `stage_file_persists_to_the_index_file_on_disk` and its unstage twin are the
ones that actually fail when the write is removed.

`bench_frame_after_install` (in `src/main.rs`, `#[ignore]`) times the UI frame that
installs a big diff and the 20 after it, headless: a real `GitkApp` driven through
`eframe::App::ui` without GL, built and pumped by `tests::HeadlessApp`, the same helper
the hash-reveal tests drive. The two share it so they cannot drift in how the app is
built: `HeadlessApp` drops the startup history sender before `new` runs, so the walk is
synchronous, and it advances an input clock so egui's animations finish. It prints `frame: install+first`, `frame: max after` and
the row count. Whole-diff scans per frame (the gutter measure, the wrap index) show up
there. It needs `BENCH_REPO` and `BENCH_REV`, optionally `BENCH_LINENOS=1` and
`BENCH_WRAP=1`; use fresh cache dirs so a cache hit cannot hide the build:

```fish
env XDG_CACHE_HOME=(mktemp -d) XDG_DATA_HOME=(mktemp -d) BENCH_REPO=… BENCH_REV=… BENCH_WRAP=1 BENCH_LINENOS=1 $bin bench_frame_after_install --ignored --nocapture
```

## Common Pitfalls

- **glibc's mmap threshold is pinned at 4 MiB** (`mem::pin_mmap_threshold`, the first
  line of `main`). Left alone, glibc raises it to the size of every mapped block that is
  freed, up to 32 MiB. libgit2's blob and patch buffers trip that on the first large
  diff, and from then on they are carved from the per-thread arenas and never returned.
  - **Measured** on a 76.5M-line commit and the heavy lane's 541 MB neighbours: 0.84–1.26 GB
    freed but kept, and 1.10–1.48 GB resident once idle. Pinned: 17 MB and 0.27 GB, with
    build, decode and frame times unchanged and the 8-worker build's peak 0.3 GB lower.
  - **mimalloc does not fix it.** libgit2 allocates through glibc's `malloc` whatever
    Rust's global allocator is, so the arenas filled just the same, and it built that
    commit 58% slower with 4.4 GB still resident after the drop. Nor does a periodic
    `malloc_trim`, which returned only about half of it.
  - **A headless `GitkApp` test does not go through `main`**, so it runs with glibc's
    default unless it calls `mem::pin_mmap_threshold` itself. A memory measurement taken
    that way describes the unpinned app.

- Both scrolled lists (commit list + diff pane) virtualize with egui `show_rows`. An early-egui bottom-gap bug once forced manual pre/post spacers on the commit list; that's fixed as of 0.34 (verified — no gap at end-of-list / few commits / on resize), so `show_rows` is used throughout. Don't reintroduce manual spacers. **`show_rows`' row
  pitch is `row_height` PLUS the item spacing**, and both lists paint at `row_height`,
  so both zero `item_spacing.y` before calling it. The commit list didn't. Its rows then
  sat 3pt apart from `show_rows`' pitch, and every scroll to a row landed short by 3/23
  of its distance from the top. That was invisible near the top, a screen off at row 150,
  and hundreds of rows off for a revealed hash. `a_search_jump_centres_its_row_on_screen`
  pins it.
- **Every `ScrollArea` passes `SCROLL_SOURCE`, and none takes the default.** egui
  0.36 changed `ScrollSource::default()`'s `drag` from `true` to
  `DragScroll::OnTouch`, which asks `InputState::has_touch_screen` and answers
  false on an ordinary desktop — so all three lists silently stopped scrolling on
  a press-and-drag. Nothing catches that class of change: no deprecation, no
  compile error, and no test either, since it is decided from live input state at
  paint time. `SCROLL_SOURCE` is `ScrollSource::ALL`, which is exactly 0.34's
  default, so it restores prior behaviour rather than choosing new behaviour —
  upstream's `OnTouch` is aimed at apps where a drag competes with selecting text
  or dragging an item, and nothing here binds a primary drag. The lesson beyond
  this one field: an egui upgrade's real cost is in defaults that moved, not in
  the renames the compiler points at.
  **0.37 moved two more.** A `Panel`'s id is now its parent `Ui`'s `scope_id()`
  salted with the name, not the global `Id::new(name)` — so the hand-built
  resize-handle id `persist_on_resize_drag` reads stopped naming anything, and the
  commit-list height and sidebar width would silently never save again. It is
  `panel_resize_id` now, restating egui's private derivation, and
  `the_panel_resize_id_is_the_handle_egui_registers` runs a real panel to prove it
  names the handle (with the old derivation as a control). And drag scrolling —
  which `SCROLL_SOURCE` turns on — now coasts after release and rubber-bands past
  the ends (`KineticScrollStyle`, on by default; the wheel is unaffected). Both are
  OFF (`gitkay_style`): every jump gitkay makes writes the offset through
  `vertical_scroll_offset`, which leaves the coast's velocity in place, so a jump
  made mid-coast kept sliding off its target. The sidebar's remembered offset is
  read through `clamped_offset()` all the same. A third, outside gitkay's code: 0.37 nests the saved window geometry
  under `normal_geometry` and does not read the 0.36 entry (`MissingStructField`), so
  the first launch after the upgrade opens at the 1200×800 fallback; the next save
  writes the new shape and restoring works from then on.
  **eframe's restore-time size clamp is OFF under Wayland** (`with_clamp_size_to_monitor_size`
  in `main`, keyed on `wayland_session` — winit's own backend rule; X11 keeps it, its
  scale factor being the real one). It caps a saved size at the largest monitor divided by
  `MonitorHandle::scale_factor()`, and on Wayland that is the integer `wl_output`
  scale: a 3840×2160 output at fractional 1.5 advertises 2, so the cap was 1920×1080
  points against a real 2560×1440, and every larger window came back shrunk. The
  saved size is one a gitkay window already had; what the clamp would still catch is
  a monitor set that shrank since, which the same arithmetic gets wrong. The flag
  also switched off eframe's 64pt floor, which `floor_window_size` restates as the
  `window_builder` hook (it runs after eframe has put the restored size on the
  builder); the cap on the first-run 1200×800 is NOT restated — nothing before the
  window exists can see a monitor.
- `layout_no_wrap` + `with_clip_rect` for text truncation (egui `layout()` wraps)
- **A clip rect does NOT reduce what is tessellated, so a frame's vertex buffer grows
  with the longest LINE rather than with the viewport.** `layout_no_wrap` makes a line
  one galley row, and epaint culls by row, so every character becomes four vertices
  whether it is on screen or a mile off it. One 8.3M-character line (a minified bundle)
  asked wgpu for a **666MB** buffer against its 256MB limit and panicked the process
  from inside `paint_and_update_textures` — a hard crash no amount of row
  virtualization prevents, because the row was visible. `MAX_ROW_RENDER_CHARS` (10,000)
  caps what `diff_row_job` lays out, and `window_spans`/`window_ranges` cut the spans and
  emphasis with it, since both index into the body. A straddling span is TRUNCATED, not
  dropped: `append_body`'s span path emits only the spans, so dropping one takes visible
  text with it. **Render-only** — the row's text is untouched, so word diff, the
  anchor, the store and the write layer still see the whole line (nothing searches diff
  text: `commit_matches` is over `CommitInfo`) — and never silent
  (`append_clip_marker`). `content_chars` is capped to match, or the horizontal scroll
  runs tens of millions of pixels into blank. This is the backstop for the toolbar's
  soft wrap being OFF; with it on the row never gets long enough to reach the cap (see
  **Soft wrapping**), and the two mechanisms COMPOSE rather than alternating — the clip is
  applied to whatever the wrap slice left, which is why there is one windowing path
  and not two.
- egui tooltips (`show_tooltip_text` / `on_hover_*`) live on an **interactable** layer: if one lands over the pointer (likely at the right window edge, where a wide tooltip flips across the cursor), it wins the hit-test and the ScrollArea underneath silently drops wheel input until the mouse moves. The file-list path tooltip is therefore a hand-rolled `Area` with `.interactable(false)` (plus an `is_scrolling` guard so it doesn't churn mid-wheel) — don't swap it back to the convenience API
- A bare `Area` reports a tiny `available_width`, so a default-wrapped label inside one shreds into a one-word-per-line column. Use `Label::new(..).extend()` — the file-list path tooltip and the apply status line both do
- `Response::context_menu` commits to opening on secondary-click, and `Frame::popup` paints its fill/stroke/shadow even when the content closure draws nothing — so a menu that decides it has no items still shows an empty box. Gate the **attachment** (`row_menu_target` returning `None`), not what the closure draws
- `Response::context_menu` is not a cheap no-op when the menu is closed: it allocates a style modifier and takes several `Context` locks *before* it checks whether anything is open. Both row lists call it per row per frame, so attachment is additionally gated on `resp.hovered() || any_menu_open` (probed once per frame). A menu can only *open* on a hovered row, and while one IS open every row must keep attaching — egui closes a popup whose owner stops calling in — so the fallback restores the old unconditional behaviour exactly when it matters
- Rows that are inert (diff padding, directory headers) use `ui.allocate_space`, not `allocate_exact_size`: the latter also registers a widget and builds a `Response`, and the sidebar is not row-virtualized
- egui's auto-generated widget ids are positional, so a menu opened on a row migrates to a different row as soon as the list under it changes — the diff pane when it scrolls (virtualized `show_rows`), the sidebar when a re-lay produces a different list. Neither may keep the auto id: interact with a stable one built from the row's identity AND `diff_menu_salt` — `ui.id().with(("diff_row", menu_salt, line, sub))`. The line stops the row moving under the popup; the salt stops the whole *diff* changing under it (see **Write actions**). **The LINE, not the visual row**: under soft wrapping the visual row names a different line after every re-wrap, so an open menu keyed on it would silently re-point at whatever landed there when the window was resized. Keyed on the line, the row either survives the re-wrap or stops being drawn, and egui closes a popup whose owner stops calling in. `sub` is in the id only so two rows of one wrapped line are two widgets; unwrapped, `line == i` and `sub == 0`
- Lane colors: track per-pipe, not per-column, or colors change on shifts
- Two branches → same parent: both keep lanes, convergence at parent row
- New merge lanes: skip vertical (diagonal already connects, no source above)
- `collect_refs` per commit is O(commits × refs) → precompute ref map once
- Working-tree edits do not touch `.git`; refresh commits/diff on selection changes to keep virtual staged/uncommitted entries current without a recursive worktree watcher
- Branch highlighting walks first-parent children upward, but all parents downward, so merge commits keep merged history highlighted
- File-list sidebar is not row-virtualized — every row draws each frame, so per-row file text goes through `SidebarCache`: elided labels (laid out in `Color32::PLACEHOLDER` so normal/hover color applies at paint time) and `+n`/`-n` stat galleys are built once per (diff, width, scale, font) — a font reload resets the cache, and `ensure` re-keys it on the shown diff's layout generation (`ShownDiff::layout_gen`, moved by every rebuild of the rows), the row width and `pixels_per_point`, which is what covers a zoom step and a monitor-DPI change (see **UI zoom**). Both stat galleys always exist, a zero count included (`+0`/`-0`, as in the commit list), so `StatGalleys` holds no `Option` and the row's stats block is a fixed distance from its right edge instead of sliding when one side is empty. `shown_diff::build_file_rows` (pure) turns `(new_path, Option<old_path>)` pairs into header/file rows per `[diff] file_list` (`grouped` = one header per directory, files sorted by label, root-level files last; renames/copies group under their `rename_brace` common directory; a Maven `src/test/` directory shares its `src/main/` mirror's header, labelled `module · package/` — `dir_header`) — and it is the single decision of what order files are read in, the **diff pane** included (see **Bottom panel**); `left_elide` left-truncates labels, measuring the full string once and binary-searching only when it overflows (directory headers still elide per frame — they're the minority of rows). `grouped` directory headers are drawn breadcrumb-style (`draw_dir_header` + `diff::common_dir_prefix_len` — shared with the diffstat block's `dir/{old => new}` factoring, which is libgit2's own rule and was a second copy of it): the ancestor path a header shares with the header drawn just above it — measured over the LABELS, so a merged Maven header dims the package it repeats — is dimmed (`SUBTEXT_DIM`) and the distinguishing tail is `SUBTEXT`, so deep trees don't repeat the same long prefix on every header
- Any new diff-*data*-affecting setting goes in `DiffSettings` only. `GitkApp` holds one `DiffSettings` field (the diff-shaping state — `context`/`ignore_ws`/`ignore_blank_lines`/`detect_renames`/`detect_copies`/`hide_deleted` are toolbar-owned + persisted, grouped as `ToolbarDiffSettings`; `show_stats`/`textconv` come from `[diff]` config), and `DiffCacheKey` *embeds* a `DiffSettings`. (It also carries a `drivers` fingerprint, which is NOT a setting — it is the repo's own `diff.<name>.textconv` config, and it is in the key for the same reason: an edited driver changes a driven file's whole body without moving the oid. See **Textconv**.) So a field added to `DiffSettings` is automatically (a) part of the cache key — cached diffs invalidate when it changes, no second edit site — and (b) covered by the reload plan's whole-struct comparison (`config_reload::plan`), which triggers the re-diff. The prefetch mapping reads it back as `key.settings`. Settings that only change *spans* (theme, syntax on/off, `diff_bg`, `[diff.languages]`) or *render* (`file_list`) are handled by their own fields of the reload plan (`config_reload::Reload`), not `DiffSettings`. The four render-only settings the TOOLBAR owns — `word_diff`, `line_numbers`, `wrap` and `side` — have no reload branch at all, because they have no config key to reload from; a render-only setting added later has to choose which of those two shapes it is. `file_list` decides the order the pane's patch bodies are laid out in as well as the sidebar's rows, which is a re-lay of built data and not a re-diff — it stays out here because `diff::order_files` is idempotent, so a cached or stored diff is re-laid on install rather than rebuilt (see **Bottom panel**). `wrap` is the third shape and not a config setting at all: it is toolbar-owned like `word_diff` and `line_numbers`, so it has no reload branch to forget, and it needs no re-lay either — the wrap index is measured by the render on the first frame that wants one and `resync_wrap_index`'s own `!wrap` arm drops it, reporting that drop as a move so the reader's line is pinned (see **Soft wrapping**). `side` is that same third shape, and its index composes with `wrap`'s rather than replacing it — the composition living in `diff::RowMap`, which is what the pane addresses rows through (see **Reading one side**).
  The span half is **one struct too** (`SpanSettings`, held as `GitkApp::span_settings`), compared and assigned whole for the same reason `DiffSettings` is: as four loose fields the reload's test was a four-term `||` chain that a fifth setting could silently miss, and missing it is not a lost frame — every cached diff keeps yesterday's colours, sticky via `diff_cache.contains`, for the session with nothing logged. Which of the four are in `DiffCacheKey` is unchanged and is the next paragraph's subject.
  **Three of those four span settings are in `DiffCacheKey`, and the fourth shapes no span** — so a stale entry simply misses, and the reload neither clears the cache nor carries an epoch. `theme` and `enabled` are their own key fields; `[diff.languages]` is a `u64` from `highlight::languages_fingerprint`, cached on `GitkApp` because `diff_cache_key` runs ~54 times per dispatch and the map is a `BTreeMap`. `diff_bg` is **not** in the key and must not be: it decides `DiffPalette::added_bg`/`deleted_bg`, which `diff_row_job` reads live from `self.diff_palette` at render time, and the one palette-derived span (`tokenize`'s grammar-hiccup fallback) takes `foreground`, which is theme-derived. Nothing bakes it into a `Span`. `set_span_settings` is the sole later writer of the map and the fingerprint both, so the cached value cannot describe a map that is gone — which would be silent and permanent, every key hitting entries tokenized with the wrong grammar while `diff_cache.contains` kept any dispatch from rebuilding them.
  **This replaced a cache clear plus a `span_gen` epoch, and the epoch is the part worth understanding.** The clear could not reach warms already queued or running: they were dispatched under the OLD span settings, and with `diff_bg`/`languages` absent from the key `key_is_current` waved their results through, so they landed back in the just-cleared cache carrying the old colours — after which every dispatch skipped them via `contains` and those rows stayed flat for the session. The fix at the time was to stamp a generation on every warm job (on the job, like `hl`, so a reload could not race a worker mid-row) and check it on return, which cost a `u64` threaded through seven layers: `GitkApp` → `PoolHandle::submit` → `CoordMsg::Submit` → `Coordinator` → `Job::Warm` → `warm_row` → `WarmResult` → `WarmFacts::spans_current` → `WarmDisposition::DropStaleSpans` (both since retired with `warm_disposition`, which `arrival` replaced). Putting `languages` in the key retires all of it: such a warm now fails `key_is_current` and is dropped as **stale-KEYED**, by the mechanism that already existed for every other setting. It is also strictly better than the clear, which threw away the whole warm band for a `diff_bg` tweak that invalidated nothing. `DiffCacheKey.drivers` had already solved the identical problem — a config-shaped input that changes a diff without moving the oid — the same way; this is that lesson applied to the last input that had not learned it. **A span setting added later joins the KEY**, unless it can be shown to reach no span.
- **A missing grammar is invisible unless something reports it.** `Highlighter::new_file_state` resolves a syntax from the path's extension and falls back to syntect's **plain text** — which still sets a span on every line. So `pending_files` comes back empty, `ensure_diff_highlighted` skips the diff on selection, and it renders in one flat colour for the session with every log line calling it highlighted. `highlight::DEFAULT_LANGUAGES` maps the few suffixes syntect has a grammar for but does
  not claim (`.mjs`/`.cjs` → JavaScript), config entries overriding it; an extension where
  plain text is the CORRECT rendering (`.pem`) is deliberately absent, since mapping it to
  plain text would make `has_grammar` answer true for plain text and defeat the very
  reporting below. `[diff.languages]` (`highlight::LanguageMap`) is the fix for a repo's own suffix — `oml = "xml"`, `tfvars = "hcl"` — consulted BEFORE the built-in lookup so it can also override one, and matched lower-cased and dot-insensitive; the built-in lookup still gets the extension as written, because syntect distinguishes `.C` from `.c`. First-line sniffing is not an alternative even when the content would give it away: a diff holds hunks, and the `<?xml` line of a large file is not in them. `has_grammar` is what makes the state reportable, and `warm_row` logs three outcomes rather than two — `Highlighted` / `PlainText` / `DiffOnly` — reporting a **count** where they are mixed (`Highlighted 1/501, rest PlainText`). Binary files are excluded from that denominator, since the highlighter skips them: counting them would report a commit touching only a `.png` as `PlainText`, a coverage gap that is not one. A count and not `any`: one grammar-backed file among 500 `.oml` ones otherwise logged a flat `Highlighted`, which is the exact "looks like a success" reading this label exists to remove, and an empty diff logged `PlainText` though nothing had been left uncoloured. Measured on a repo of `.oml` ontologies: a whole band logged `Highlighted` at ~3µs/line against ~60µs/line for rows that really tokenized, and that ratio was the only clue.
  The gap itself is announced at **`info`**, from `new_file_state` — the one place the fallback actually happens — **once per extension per session** (`note_missing_grammar`). `info` is below `env_logger`'s default filter here, so a plain run stays quiet and the line appears under `RUST_LOG=gitkay=info` when someone wonders why a file renders flat. It was `warn` and that was wrong: most repos hold a few suffixes syntect has no grammar for, nothing is broken when they fall back to plain text, and there is no obligation to act — so it read as a defect report for normal operation. Not the same as `resolve_font_path`'s warning, which reports a setting the reader wrote that did not take effect. **A file git calls binary never reports at all**: `FileEntry::is_binary` (set from libgit2's `'B'` patch origin during printing, since `DiffDelta::flags()` is not settled when the delta loop builds the entries) drops the file from `highlight_ranges`, so `.png`/`.jar` cannot be announced as a config gap that no `[diff.languages]` entry could close. **`highlight_ranges` — `file_line_ranges` minus the binary files — is where that exclusion lives, and EVERY highlight-side consumer derives from it**: the tokenizing passes and, critically, `pending_files`. Skipping the file only in the passes that write spans is a live bug, not a tidiness question: that `'B'` marker is a `LineKind::Context` row, so `is_code()` is true for it, and the file has a patch body so it IS in `file_line_ranges` — the pending list would then keep offering a file every writer skips, so every commit touching a binary blob spawns a pass on each install to colour a "Binary files … differ" line as though it were code. (Before the pass reported its own end, the same disagreement was worse: `diff_fully_highlighted` answered false forever, which pinned the band's gate shut and turned the prefetch band off entirely.) `a_binary_file_is_never_reported_as_a_missing_grammar` asserts both the skip and that consequence, and fails on the latter without this. The dedup still matters: a diff holds hundreds of files and the band warms dozens of rows across threads, so a per-file line would bury every other log. Its `HashSet` is shared by `Arc` and passed *through* `reconfigured`, because the prefetch pool holds `Arc` clones of one highlighter whose workers must dedupe against each other, and a theme change would otherwise re-announce everything. A path with **no extension** (`Makefile`) is deliberately silent: `[diff.languages]` is keyed by extension, so there is nothing the reader could add. Split from the logging so the dedup is testable without capturing output; a poisoned lock drops the report rather than panicking on the highlight path.
- The uncommitted/staged/combined-range rows are "virtual": each has a fixed sentinel oid (`oid_uncommitted`/`oid_staged`/`oid_range`) — which the graph layout needs as a node id — but is classified by `CommitKind::of(oid)`, the single place that maps oid → `Real`/`Uncommitted`/`Staged`/`Range`. `get_diff_data` classifies from the oid it was already given and dispatches on the `CommitKind` (exhaustive — a new kind can't fall through to the commit path), and the "virtual ⇒ content-keyed cache entry" rule lives only in `finalize_diff_key`. Don't re-derive virtual-ness by comparing sentinel oids at call sites; ask `CommitKind::of` (or `is_real_commit`, which delegates to it).
  The **range** row is virtual for the same reason the other two are: its sentinel is fixed while its endpoints move with `HEAD`, so content keying and every existing eviction path cover it without a second rule. Its endpoints ride on its own `CommitInfo::source` (a `DiffSource::Range`, resolved by `range_ends`), the way `--follow`'s per-commit path rides on `follow_path` — per-row scope data recomputed on every rebuild, never held beside the list it describes.
  **The endpoints live inside the variant, not beside the kind.** `DiffSource` is `Commit(oid) | Uncommitted | Staged | Range(RangeEnds)`, and it is what `get_diff_data`, `commit_stats` and `ApplyRequest` all receive. They used to receive an oid plus a loose `Option<RangeEnds>`, which made `Range` with no endpoints representable at three layer boundaries — and each invented its own answer for a state none of them could produce: an empty diff, a synthetic `git2::Error`, and an `Unsupported` refusal, none compiler-checked. `CommitInfo` stores a source and derives its `oid` field from it (`DiffSource::oid`, cached because the row render, the graph layout and the per-keystroke search all read it), so the two cannot disagree and nothing downstream has anything left to check. `CommitKind` remains the *payload-free* question — classify from an oid alone, no row lookup — which is what the row tint, `ApplyAction::of` and the cache-key rules want; `DiffSource::kind` bridges the two.
  **Which** value gets keyed in is a separate question from virtual-ness, and `CommitKind::content_hashed_after_diff` is where it lives. `DiffCacheKey::content` exists to pin what a row shows; a real commit's oid pins it (so `content` stays 0), the range row's ENDPOINTS pin it (two fixed oids naming two immutable trees — `hash_range_ends`, mixed in by `KeyBasis::key` *before* the diff exists), and only the uncommitted/staged rows have nothing but their diff text to pin them, so `finalize_diff_key` hashes theirs afterwards. That split is what lets the range row take the synchronous cache hit: revisiting it would otherwise regenerate a patch for every file the range touched, every time. Virtual-ness is still the eviction question and still answers "yes" for all three — `StatsLedger::pane_installed` and `stash_current_diff`'s `retain_keys` read `content` moving, which under endpoint keying happens exactly when the endpoints do. (Adoption of an in-flight worker and caching a superseded result stay gated on `is_real_commit`; the range row could join both now, but they are optimisations for the common navigation case, not correctness.) It carries **no parents**: it contains the head commit rather than descending from it, so a lane down to it would draw the opposite. It cannot co-occur with the uncommitted/staged rows, because `show_local` needs `scope.all || scope.revs.is_empty()` and a range scope has revs — which is what makes its index-0 position unambiguous
