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

### CI (`.github/workflows/ci.yml`)

Push/PR to master → release build, tests, then the clippy gate above.

- **The tests run in the DEV profile, deliberately**, though the build beside them is
  release. There is no `[profile.release]`, so release means `debug-assertions = false`
  and `overflow-checks = false`: every `debug_assert!` — including `layout_graph`'s two
  pipe-invariant guards — is compiled out and integer overflow wraps silently. The
  shipped configuration is still covered: `release.yml`, `packaging/gitkay.spec`'s
  `%check`, `PKGBUILD`'s `check()` and `debian/rules` run the suite under `--release`.
  Those verify the artifact; CI is the gate that holds the assertions. `./build.sh` runs
  no tests, so CI is the only automatic run of either profile's suite.

### Release (`.github/workflows/release.yml`)

**Actions ▸ Release ▸ Run workflow** with a version, or a hand-pushed
`vMAJOR.MINOR.PATCH` tag — two entry points into one pipeline, so a job's version comes
from the `version` job's outputs, never `github.ref_name`. It builds x86_64 + aarch64
Linux tarballs, repacks the x86_64 binary into an RPM and a deb, and uploads all four.

- **The repacks are `packaging/build-rpm.sh` and `packaging/build-deb.sh`**, distinct
  from the source-build files (`rpmbuild` over `gitkay.spec`, `dpkg-buildpackage` over
  `debian/`, `PKGBUILD`) — a prebuilt binary has no `%build`, `%check` or
  `BuildRequires` — but their metadata is READ from those files (Summary, License, URL,
  `%description` from the spec; Section, Priority, Maintainer, Homepage, Description
  from `debian/control`), so nothing needs keeping in sync and both run locally without
  a tag.
- **Dependencies are computed, never empty.** The deb runs `dpkg-shlibdeps` off the ELF
  and DIES rather than ship an empty `Depends`; the RPM keeps rpm's auto-requires on.
- **Reading the ELF is not enough**: winit/glutin/wayland-sys **dlopen** everything
  windowing-related, so `NEEDED` is only glibc and libgcc and both generators omit
  Wayland, EGL and xkbcommon — the package installs on a minimal desktop and aborts at
  launch on `dlopen("libxkbcommon.so.0")`. So the sonames the binary names
  (`strings target/release/gitkay`) are stated by hand, in TWO places — the spec and
  `debian/control` — that the repack scripts read; an empty reading is a REFUSAL (the
  parser stopped early). Wayland + EGL + xkbcommon are `Depends`/`Requires`; the X11
  fallback set is `Recommends`, as is `libfontconfig.so.1` (egui's `system_fonts`
  dlopens it to fill missing glyphs). Two lists, not one: the rpm side states
  **sonames** (package names differ per distro; every rpm distro auto-provides the
  soname) with a hardcoded `()(64bit)` suffix, which no macro renders for both widths.

### Versioning

**This fork numbers from 0.0.1**, below the original project's 1.x line. The version
lives in five places — `Cargo.toml`, `Cargo.lock`, `packaging/gitkay.spec`,
`packaging/PKGBUILD`, `packaging/debian/changelog` — and **is never edited by hand**:
`./packaging/set-version.sh <version>` rewrites all five and generates both changelog
entries from the commit subjects since the previous tag, so the two formats tell one
story.

- `Cargo.lock` is in the list because it pins `gitkay`'s own version: bump `Cargo.toml`
  alone and every `--locked` build fails. It is rewritten by
  `cargo update -p gitkay --offline`, which reads the registry INDEX cache — empty on a
  fresh runner — so the `version` job carries a toolchain (pinned like the build jobs')
  and a `cargo fetch` no other step there needs. `ci.yml` caches `~/.cargo/registry` and
  never meets this.
- **A mismatched tag fails in seconds**: the `version` job runs `set-version.sh --check`
  against the version it resolved, and every job needs it (v0.0.1–v0.0.4 all shipped a
  binary reporting `gitkay 1.2.0`). One script owns both directions.
- **The dispatch path bumps before it builds**, so there is no hand step to skip. It runs
  on the **default branch only**, read off the repository rather than named: the run
  pushes a commit and a tag, and `workflow_dispatch` takes the WORKFLOW FILE from the ref
  it started on, so without the guard a dispatch is the way around the default branch's
  requirements.
- **Nothing is written until every build has passed.** The `version` job COMPUTES the
  bump and emits it as a patch artifact; every building job checks out the pre-bump sha
  and applies it through one composite action (`.github/actions/apply-version-bump` — a
  job that forgot it would build and ship the old version); the `release` job applies it
  once more, commits, pushes the branch, and only then tags with
  `gh release create --target`. A failure anywhere leaves the repository as it was, and
  re-dispatching is the same run again.
  - The patch is generated **once** and handed on verbatim (each job re-running the
    script would stamp its own `date -R`); the built tree and the committed tree are both
    `--check`ed against one version, and were verified byte-identical when this landed.
  - The push is **not forced**: a branch that moved mid-build is refused, and the answer
    is to re-dispatch.
  - The write half lives in one job: only `release` holds `contents: write` and a
    persisted token, so jobs compiling third-party build scripts hold no credentials.
  - A tree already at the requested version has no patch; the release job tags that sha
    (the hand flow: `set-version.sh`, commit, dispatch). The tag trigger remains for
    running the script, committing and tagging by hand.
- The drift is not cosmetic: `CARGO_PKG_VERSION` is folded into `StoreContext`
  (`diff_store.rs`) so a release invalidates the persistent diff store.

### Build dependencies

**A C compiler and `pkg-config`, nothing more.** Not GTK, graphene, OpenSSL or cmake —
inherited from the original project and matching nothing in the tree: no such crate is in
`Cargo.lock`, `git2` has `default-features = []` (no `openssl-sys`), and `libgit2-sys`
builds its bundled libgit2 with `cc`. libgit2 and zlib are compiled in unless
`pkg-config` finds system copies. Mirrored by the spec's `BuildRequires`, debian's
`Build-Depends`, the README's build-dependencies and `dpkg-buildpackage` notes, and
`install.sh`'s header — six sites that move together.

**The MSRV is 1.95, and it is the first one gitkay does not set itself.** gitkay's own
floor is **1.91** (edition 2024 needs 1.85, the let-chains 1.88, `diff_store.rs`'s const
`Duration::from_hours` 1.91); eframe/egui 0.38 declares 1.95, as 0.36 and 0.37 did.

- **Read the dependency's floor, do not guess it**:
  `grep rust-version ~/.cargo/registry/src/*/egui-*/Cargo.toml`. Every 0.34.x and 0.35.0
  declare 1.92, so dropping back to 0.34 makes 1.92 correct, not 1.91.
- **Keep the two numbers distinct.** The language floor is what
  `clippy::incompatible_msrv` checks — raise `rust-version` and let clippy confirm. With
  `rust-version` at 1.95 for a dependency, nothing checks gitkay's own 1.91 any more:
  code needing 1.92–1.95 lands silently, and the egui-0.34 escape hatch needs the floor
  re-derived by hand.

Design specs for larger features live in `docs/superpowers/specs/` (untracked).

## Architecture

One egui/eframe immediate-mode app. All app state lives in the `GitkApp` struct in
`src/main.rs`, with the frame loop and the rendering; every subsystem it drives is its
own module beside it, so what remains in `main.rs` is the UI and the wiring.

- **The commit-graph layout (`src/graph.rs`) is the subtle part**: lane/pipe tracking
  with a load-bearing "first parent always continues straight" invariant. Change it only
  with its fake-oid suite green. See **Graph Layout**.
- **Startup is latency-critical**: the window should be up before anything expensive
  finishes, so heavy or IO-bound work runs on threads or is deferred, never inline in
  `GitkApp::new`. See **Startup & timing**.
- **Immediate mode means explicit virtualization**: the commit list and the diff pane
  both virtualize with egui `show_rows`, and diffs are built and coloured off the UI
  thread.
- **A bound lives in the module that enforces it**, with the compile-time consistency
  block that checks it: `diff_highlight` the highlight budgets and prewarm caps,
  `prefetch` the `PREFETCH_*` bounds, `workers` the pre-highlight ceiling, `diff_store`
  the entry-cap divisor both caches share. The root keeps only the UI's own samples and
  the diff-cache budget the pool's bounds are fractions of.
- **Pure state modules.** Several modules hold one part of the app's state and are pure
  — no `Ui`, no repository, no threads: events go in, and what the app must carry out
  comes back as a value (`stats_ledger`, `commit_list`, `history_loader`, `pane_loader`,
  `diff_pane` over `pane_position`, `pane_colour` and `shown_diff`, `config_reload`).
  Each owns its state privately, so a rule cannot be bypassed by a writer that reaches
  the field, and each suite drives it through its events alone.

### Modules

**The diff, as data** — git2-facing and egui-free.

- **`src/diff.rs`** — the diff data layer: `DiffLine` (the INPUT row a build pushes, its
  fields private to `diff`), `DiffData`, `FileEntry`, `DiffSettings`, `CommitKind` and
  the sentinel oids, `DiffSource` + `RowScope` (what a row's diff is over, and the
  pathspec — the one value every diff entry point receives), `BuildEnv` (what a build
  MAY use: textconv drivers, the progress sink, and `may_split`, set only by the
  foreground load's `BuildEnv::tracked`), `DiffProgress`/`DiffPhase` (see **Diff-load
  progress**), `BuildOutcome` (see **Data Layer**), and `get_diff_data`. All builders run
  through one `build_diff_data` pipeline whose prologue (options, build,
  `detect_similar`) is `scoped_diff`, shared with `commit_stats` so the commit-list column
  cannot drift from the pane; every "commit vs its first parent" diff goes through
  `commit_parent_diff`. Also the content hash, the file-boundary lookups, `order_files`
  (see **Bottom panel**), `DiffRows` (below), `LineNoGutter`, and `PerRow` with its
  aliases `RowSpans`/`RowEmphasis`: what the DISPLAY derives per row, held beside the rows
  so the row array can be shared with the highlight worker rather than copied, and
  CHUNKED so what is allocated follows what was computed (one slot per row is 1.84GB on a
  76.5M-line diff). Cache keying and rendering stay out of it.
- **`src/diff/lines.rs`** — `DiffLines`, how a built diff's rows are READ: `line(i)` (a
  `Copy` `LineRef` view keeping `DiffLine`'s field names), `text`, `kind`, `linenos`,
  `rendered_len`, `tab_count`, `iter`/`range`, and the summary (`max_linenos`,
  `wrap_blocks`). Nothing outside `diff` reads a stored row any other way, which is what
  lets the representation change unnoticed. **The iteration contract**: `iter`/`range`
  return `Lines`, whose `nth`/`count`/`size_hint` delegate to the slice iterator, so
  reaching row k is O(1) — reach a start with `range(start..end)`, never `.skip(start)`
  over a mapped iterator (`Map` does not forward `nth`; the per-file pending scan went
  O(files × lines)). A pass that needs no text reads `kind`/`linenos`/`lineno_on`/
  `anchor_point`/`rendered_len`, never a `LineRef`, which touches the text through
  `str`'s boundary check. The test-only `diff::views()` counts views per thread, and the
  suite pins the jump, the range and the pending scan by it rather than by a clock.
- **`src/diff/arena.rs`** — the chunked text arena a diff's rows point into; see **The
  row representation** below.
- **`src/diff/patch.rs`** — the patch pass: every delta's rows into a build's `DiffRows`
  and its counts into its `FileEntry` (`append_diff_body`, streaming `Diff::print` with
  the textconv substitution and sweep), and the split pass (`parallel_patch_workers`,
  `parallel_delta_patches`, `merge_delta_patches`; see **Startup & timing**).
- **`src/diff/convert.rs`** — turning a driven delta into a readable patch body: the
  substitution point, the synthesized header, the `ignore_ws` sweep, the two mode
  sources. See **Textconv**.
- **`src/diff/cost.rs`** — what a row's diff will cost: `RowCostProbe`, measured off odb
  headers before a build (`probe_row_cost`, `probe_deltas`) and read off the pass's own
  sizes after one (`from_built_sizes`); `measured_row_diff` for the stats job;
  `BLOB_HOLD_MULTIPLE`; `parallel_ceiling`. See **Startup & timing** for why cost tracks
  bytes.
- **`src/diff/worktree.rs`** — the two virtual rows' diffs: working tree vs index
  (`worktree_git_diff`, the one definition the pane, the stats column and the cost probe
  share; its listing and the untracked tally; `worktree_has_changes` for the row's
  existence; `worktree_tracked_diff` for the Stage write) and index vs HEAD
  (`staged_git_diff`/`staged_diff_against`). See **Write actions** for the untracked
  rules.
- **`src/diff/emphasis.rs`** — the word-diff DRIVER, `emphasize_rows`: which rows get
  emphasis, when, and at what cost (`MAX_PASS_CELLS`). See `word_diff.rs` below.
- **`src/diff/anchor.rs`** — the scroll anchor (`DiffAnchor`, `capture_anchor`,
  `resolve_anchor`), pure so all five rungs are unit-testable. See **Bottom panel**.
- **`src/diff/wrap.rs`** — `WrapIndex`/`RowSlice`. See **Soft wrapping**.
- **`src/diff/side.rs`** — `DiffSide`/`SideIndex`, and `RowMap`, where wrapping and the
  side filter compose. See **Reading one side**.
- **`src/diffstat.rs`** — the `--stat` block above a patch, a port of libgit2's
  formatter over counts the build already has, so `Diff::stats` (a second pass over every
  blob, 38% of a build) never runs. See **Diffstat block**.
- **`src/textconv.rs`** — `diff.<driver>.textconv`: driver resolution, the runner and its
  watchdog, reading git's `cachetextconv` notes. The one place gitkay runs an external
  program; it writes nothing to the repo. See **Textconv**.
- **`src/word_diff.rs`** — pure word diff, tokenizer and LCS alignment; the rules are
  under **Word diff** below.

**Getting a diff** — keys, caches, workers.

- **`src/diff_key.rs`** — `DiffCacheKey`, what a built diff is keyed by in the LRU, the
  claim map and a worker's result, and `KeyBasis`, everything a key is made of apart from
  the row: `GitkApp::key_basis().key(oid)` is the one way a key is made before its diff
  exists. The re-keying rules live beside it: `respan`, `spans_alone_moved`,
  `spans_outlived`, `finalize_diff_key`.
- **`src/diff_provider.rs`** — `DiffProvider`, the ONE way a row's diff is obtained:
  loaded from the persistent store, or built and — when slow and faithful
  (`worth_persisting`) — written there. It holds the store slot and the textconv drivers,
  which every builder shares and none may own; `build_or_load` takes the settings once and
  derives the drivers from them. The pool and the foreground workers call it, each
  naming who the build is for (`BuildFor::Speculative`/`Reader`); the frame loop's
  no-worker fallback runs the foreground's own job, so it builds as a `Reader` too.
- **`src/diff_store.rs`** — the persistent layer: a hand-rolled codec (store `VERSION` 8:
  header, file table, 13 B row records, the rows' text as one block — validated by one
  UTF-8 pass, tab-counted by one `memchr` pass, copied into one arena chunk). An entry is
  untrusted: decode also refuses what would only panic later on the frame loop (a row
  split inside a code point, an Add/Del row with no one-byte marker, a file pointing past
  the rows). Also key derivation (see **Startup & timing** — a commit oid does not
  determine its diff), atomic load/save under `MAX_ENTRY_BYTES` (an entry the budget
  could never keep is refused before it is encoded), and the budget-and-temp-sweep
  pruner.
- **`src/diff_cache.rs`** — the weight-budget LRU. A diff weighs `DiffData::heap_bytes`
  (rows read off their arena in O(chunks), spans as `PerRow` writes them) under
  `diff_cache_byte_budget`, the line budget at `BYTES_PER_CACHED_LINE`, so the prefetch
  bounds and the cache turn on one dial. **The UI thread never frees a diff**: a free was
  3.24s on the frame loop for a 76.5M-line diff, and though the rows are now a few
  `munmap`s, a coloured diff's spans are still a free per row. So `insert` and
  `retain_keys` hand back what they evict, overwrite or purge, and every place the app
  lets a diff go (those values, a dropped arrival, a declined copy, replaced content,
  blanked spans, `order_files`' replaced rows) passes it to `reaper::dispose`,
  unconditionally — a send is ~100ns and a size threshold would be one more rule.
  `dispose_all` skips an empty list. The exit-time `forget` in `GitkApp`'s `Drop` is the
  same rule. The cost is a brief overshoot after a bulk purge, bounded by about one cache
  budget.
- **`src/reaper.rs`** — the `gitkay-drop` thread: `dispose` boxes any `Send` value onto
  one long-lived thread that drops it, spawned on first use and never joined. A failed
  spawn or a dead thread means dropping inline, never a panic.
- **`src/claims.rs`** — `ClaimMap`, the claim map: which diffs a worker is building right
  now, shared by the pool, the foreground workers and the pane loader. A build claims its
  key first (`try_claim`, which never overwrites a holder) and the `InflightClaim`
  releases it on drop, a panicking holder included. A claim is a `ClaimKind`
  (`Foreground`, or `Warm { adoptable, adopted }`): `adopt`/`InflightClaim::adopted` are
  the UI's and the holder's sides of the adoption flag, `unadopt` the way back. The state
  is private, so nothing outside can hold the lock across other work.
- **`src/epoch.rs`** — `Epoch`, the supersession token a dispatcher bumps and its workers
  only compare.
- **`src/workers.rs`** — the four persistent foreground workers and their three jobs: a
  clicked diff, a history extension, the reload's driver re-resolution. What separates it
  from `prefetch` is that someone is waiting. See **Startup & timing**.
- **`src/prefetch.rs`** — the speculative pool: the `Coordinator` actor and its
  `Job`/`Outcome`/`CoordMsg` protocol, the workers, `run_stats_job` and `warm_row`.
  `PoolHandle` is the only way in. See **Startup & timing**. Its claim rules:
  - A warm's `InflightClaim` travels in its `Job::Warm` and is released when the warm
    ends, on whichever thread ends it — except that an outcome the coordinator must
    RECORD (`TooBig`, `Oversized`, `Unconverted`) carries the claim back, and `finish`
    drops it only after the record, so a re-submitted band can never find the row free
    and unrecorded.
  - **Every warm path sends its result before its claim is released.** `pane_loader`'s
    fallback rests on it.
  - A warm is claimed adoptable when its `RowCost::parallel_ceiling` is under
    `ADOPT_MAX_CEILING`: one blob dominates, so the foreground's split pass cannot beat
    it.
  - **A warm the reader adopted skips speculative colour and is delivered even when it
    cannot be cached**: sent at once, uncoloured (the highlight thread colours it on
    install), and an oversized or unconverted row is sent too as
    `WarmResult { cacheable: false }`. An uncacheable result is installed if still
    awaited and otherwise dropped, never cached by the drain (`arrival`, row 10); an
    adopted `Unconverted` result is installed as the raw-content fallback
    (`BuildOutcome::Incomplete`), not retried. A warm nobody adopted still drops those
    rows on the worker.
  - A warm's colour pass is handed to the tokenizer with the built diff and its claim,
    and the worker returns at once.
- **`src/prefetch/tokenizer.rs`** — the `gitkay-colour-{k}` threads
  (`SPECULATIVE_TOKENIZERS`) a warm's colour pass is handed to:
  - It keeps up to `TOKENIZER_QUEUE_CAP` warms ranked nearest to where the reader is NOW
    — `prefetch_anchor`, published every frame by `PoolHandle::aim` through an atomic read
    at each decision. Ranked at queueing instead, each arrow-key band's far-edge rows
    would outrank the previous band's near ones (and arrow-keying inside a band submits
    nothing, so a value sent with the band goes stale).
  - It colours the nearest and DELIVERS each warm itself — result first, claim after —
    so a row waiting for colour is never built twice. Past the cap the farthest is
    delivered uncoloured; an exiting thread delivers what it holds uncoloured
    (best-effort: a warm handed off in the instant before a panic outside a pass can be
    lost, and the next band re-offers the row).
  - It honours adoption: a job adopted after hand-off is delivered uncoloured on accept
    or before the next pass.
  - The pass's time budget starts when the tokenizer starts it. A tokenizer that is gone
    means colouring inline on the worker. Why a fixed set of threads: the tokenizing-threads
    rule under `diff_highlight.rs`.
- **`src/mem.rs`** — what the system says about memory (`/proc/meminfo` plus the cgroup
  limit, Linux only, advisory: `None` ⇒ the caller's static default; one consumer,
  `diff_cache_line_budget`), and `pin_mmap_threshold`, the crate's one `unsafe`, called
  first in `main` — see **Common Pitfalls**.

**Colour.**

- **`src/highlight.rs`** — the syntect highlighter: theme/palette resolution, grammar
  selection, per-line tokenization. No diff knowledge.
- **`src/diff_highlight.rs`** — applying a `Highlighter` to a built diff: which rows, in
  what order, on which thread, and how much one pass colours before it stops. It knows
  `DiffLines`, `FileEntry` and the viewport, and is about ORDER rather than colour.
  - **Every colour pass answers to two bounds**, lines (`HIGHLIGHT_LINE_BUDGET`, memory)
    and a clock (`HIGHLIGHT_TIME_BUDGET`, a core): a line costs 3µs or 5.6ms depending
    on the grammar, so no line count stands in for a clock (a speculative pass under a
    line cap alone once ran 29.6s). Both, plus `until_row`, are one `HighlightBudget`,
    checked at one place (`exhausted`) at every chunk boundary. No unbounded budget
    exists outside the tests: `HighlightBudget::UNBOUNDED` is `#[cfg(test)]` and the type
    has no `Default`.
  - A pass REPORTS what it did (`ColourPass`: how much, which bound stopped it); no
    caller compares clocks or rescans spans.
  - **A line budget cannot bound one line**, so `highlight::MAX_TOKENIZE_CHARS` (20,000)
    caps what syntect sees of a line (one minified line took ~750ms). The tail past it
    takes one flat span — `append_body` draws only spanned text — and the parser state is
    SNAPSHOTTED across the truncated line, so the cut costs that line's colour and not
    the rest of the file's. It is deliberately not `MAX_ROW_RENDER_CHARS`, which bounds
    an unwrapped row's vertices and which soft wrapping removes.
  - The worker SHARES the rows with the UI (two `Arc` clones and the pending list; a
    copy measured 12.0s on the frame loop) and REPORTS its own end
    (`HighlightMsg::Settled`, from a drop guard, so a superseded or panicking pass says
    so too). The prefetch band waits on that.
  - **Tokenizing happens on a fixed set of long-lived threads** — `gitkay-highlight`
    (`HighlightService`: every visible pass, and the startup prewarm) and the pool's
    `gitkay-colour-{k}` — because fancy-regex keeps its caches per thread-id slot for
    the life of the process, ~30 MiB per extra tokenizing thread. The foreground
    pre-highlight (≤ `PREHIGHLIGHT_CEILING`, on every same-oid rebuild) still tokenizes
    on `gitkay-fg-*` — or, with no foreground worker at all, inline on the frame loop
    (`dispatch_diff_load` runs `workers::diff_load_job` itself).
  - The UI thread tokenizes only as the last fallback (the highlight thread gone and a
    thread of its own refused; or no foreground worker, where the inline
    `diff_load_job` pre-highlights ≤ `PREHIGHLIGHT_CEILING` and may split the patch pass
    as `BuildFor::Reader`), under the line budget and a frame loop's clock
    (`FRAME_LOOP_HIGHLIGHT_BUDGET`, 50ms) from the file in view. What it does not reach is
    left PENDING, not sliced across frames — a resumed file restarts from its first line,
    so one longer than a frame would never finish — and a later pass finds it through
    `pending_files`.
- **`src/pane_colour.rs`** — `PaneColour`, the pane's colour pass and whether it has
  settled: the generation passes are checked against, the visible-file window the
  running pass reads, the highlighter's lifecycle (prewarm, synchronous fallback,
  rebuild on a span-settings change), and the prefetch band's gate. Pure, and reached
  only through `DiffPane`: told `content_changed`, `installed`, `span_changed`,
  `pass_ended`, `ran_inline`; asked `begin` (as `DiffPane::begin_colour`, which hands it
  the shown diff's rows) and `band`. RUNNING a pass stays in `main`. **One answer to
  "may this job tokenize"**: `job_highlighter`, `None` with syntax off. The highlighter
  is KEPT across syntax off, which is exactly why the answer has to be one place (the
  band was once handed it unasked and went on tokenizing).

**The diff pane's state** — pure; the app carries out what they answer.

- **`src/diff_pane.rs`** — `DiffPane`, the one owner of the next two and of
  `PaneColour`, held privately and lending no `&mut` to any of the three modules (`colour_parts()`
  lends only `&mut RowSpans`): the app has no
  other way to reach them, so it is their only caller. They were always driven
  together and only the app joined them. Now every event that crosses them is one
  method here, and each reads the pane's OWN rows as they stand when it is told. That
  covers `replace` (`content_replaced`, then `ShownDiff::replace`, then
  `content_changed`), `relay`, `take_for_stash` (`stash`, then `take`), `select`,
  `installed`, `frame`, `sidebar`, `top_line`, `row_map`, `pending_line`,
  `page_file`/`page_screen`, `begin_colour` and `span_changed` (the new palette, and the
  spans blanked). So no caller can hand a position or colour event the
  wrong diff's rows. **What stays the caller's is WHEN**: `select` reads the OUTGOING
  rows, so it is told before the install replaces them; `installed` reads the INCOMING
  rows, so it is told after `replace` (see **Bottom panel**). A single-module event
  (spans landing, a pass's end, the band, a jump, a kept install) is forwarded one
  method each (`set_spans`, `pass_ended`, `band`, `jump`, `kept`, `colour_installed`, …),
  and anything that reads another module's state must be a joined method instead. The
  read-only `shown`/`position`/`colour` lend `&` alone; what moves through them moves
  by design — the viewport and priority window the render publishes into, and the
  colour generation's `Epoch`, which the highlight job clones and only compares.
- **`src/shown_diff.rs`** — `ShownDiff`, the shown diff: the `DiffData` on screen, held
  WHOLE so no field can be lost at the display boundary, plus its word-diff emphasis and
  the file list laid out from it (sidebar rows, each file's line range, its test flag, a
  layout generation). `replace` swaps a diff in and lays it out, `take` hands it back
  whole, `relay` re-lays under a changed `[diff] file_list` and answers whether rows
  MOVED. One `lay_out` derives the whole layout and re-lays the rows into the sidebar's
  order (`build_file_rows`, then `diff::order_files`), so no caller can replace the diff
  and forget the layout. It calls nothing — `DiffPane` tells `PaneColour` and
  `PanePosition` — and frees nothing on the frame loop. `SidebarCache` keys on the layout
  generation.
- **`src/pane_loader.rs`** — `PaneLoader`, the pane's wait: which diff is shown (and
  whether it is still right — `git_reloaded` stales a fallback on screen, which
  `install` records off the copy that lands there: the arrival, unless the LRU's
  faithful copy is shown instead), which one it waits for (`Wait`: start instant,
  progress handle, rebuild flag, row, and the adopted warm's key — the key it was
  CLAIMED with — when the wait is on one), the foreground loads running per key, and
  the epoch. **The adopted key lives on the wait and nowhere else**, so no adoption can
  outlive the wait on it (`an_adopted_key_never_outlives_its_wait`). Events in (`select`, `dispatch`/`queued`,
  `arrive`, `install`, `fail`, `abandon`, `open_warm_drain`/`close_warm_drain`,
  `respan_shown`, `git_reloaded`); values out (`Select`, `Dispatch`/`Ticket`, `Arrival`,
  `Installed`). It names WHICH diff; the app moves the bytes, the scroll and the colour.
  The rules:
  - **A click adopts an adoptable warm instead of building the diff twice**: `dispatch`,
    after checking for a foreground load of the key still running, calls `ClaimMap::adopt`
    for a real commit and, if it adopts, arms an adopted wait with a fresh progress
    handle and answers `Dispatch::Waiting`. Only rows one blob dominates are adoptable;
    elsewhere the foreground's split pass gains up to 4.5x and the duplicate is
    accepted.
  - **The fallback is structural**: `open_warm_drain` reads whether the adopted key is
    still claimed BEFORE the app drains `prefetch_rx`, and `close_warm_drain` decides
    AFTER, on a token only `open_warm_drain` makes. Since every warm sends before it
    releases, a claim seen gone means its result has been drained; a reader still
    waiting means it ended undelivered, and the real foreground load is dispatched.
    Reading the claim after the drain races a warm that sends and releases in between.
  - **"Still waiting" is read off the wait, never off a key** (`waiting_on_adopted`): a
    span-settings reload moves the current key without dispatching anything.
  - **A key moved in span fields alone is the same diff** — one predicate,
    `spans_alone_moved`, used everywhere: `awaiting` accepts such a result and
    `install` re-keys it; the adoption is kept, and `dispatch` asks `adopt` for the
    ADOPTED key. A key moved in anything diff-shaping is another diff. `awaiting` does
    NOT ask whether the wait is for that row: during the search debounce a stale result
    for the newly selected row must install (it supersedes the old row's worker).
  - **Every re-key of a built diff goes through `respan`**: span fields follow the
    current state, and what the rows were BUILT under (settings, drivers, content hash)
    stays. `respan` destructures the key exhaustively, so a new field must be classified
    there to compile.
  - **What happens to a finished diff is one decision**: `arrive` answers from
    `arrival`, one table — read it in `src/pane_loader.rs`, where each row gives its
    reason. The rows travel through it: `Arriving` carries them in and the `Arrival`
    answer hands them back on its arm, so the app never re-pairs a decision with its
    rows, and both drains carry it out in one place (`take_arrival`). A dropped result
    carries its `DropReason` out, and the drains log from that, in one wording
    (`DropReason::why`). A foreground result stops being tracked as it arrives, before
    anything its answer leads to can re-dispatch.
  - **Every install goes through `GitkApp::install`**, and every finished foreground
    build reaches it through `arrive` first, the synchronous fallback included — placed
    on screen directly, a failed build became the key on screen and was never rebuilt.
    **The fallback runs the job it could not send**: a failed send hands the
    `DiffLoadJob` back (as does no pool at all), and `dispatch_diff_load` runs it inline
    (`workers::diff_load_job`), so its key and settings are the dispatched ones, never
    re-derived. It reports through `diff_load_tx` like a worker, exactly once, under its
    own dispatch's epoch, and `drain_diff_loads` hands that to `take_foreground` in the
    same call. `install`: `PaneLoader::install`
    re-keys, supersedes every other load and ends the wait; `show_installed` moves the
    content (an identical key on screen keeps that copy; else an LRU copy is preferred,
    the outgoing diff stashed and a pending anchor resolved); and colour is marked
    unsettled while `ensure_diff_highlighted` has yet to look (`PaneColour::installed`) —
    because the prefetch drain runs after it, and the old diff's settled state would let
    the band dispatch that frame. Conditional, since a kept identical copy gives
    `ensure_diff_highlighted` nothing to write `true` back for.
  - **Every end of a wait goes through `end_wait`**, which takes the wait and ends its
    adoption too (`end_adoption` unadopts a warm adopted for any diff but the one
    installed): install,
    `Installed::Kept`, `fail`, a selection finding its diff on screen or nothing
    selected, `abandon`. When `select` finds the reader LEFT an adopted warm, it
    `unadopt`s it, so the warm goes back to colouring and to dropping oversized rows on
    the worker (a return re-adopts it). The wait's adopted key is otherwise taken off
    it by `dispatch` finding a foreground load of the key still running, and by
    `close_warm_drain` falling back. While waiting on an adopted warm the drain repaints every `LOADING_TICK`,
    since a claim released without a send wakes nothing.
- **`src/pane_position.rs`** — `PanePosition`, the pane's reading position: the pending
  scroll target, the anchor across a same-row rebuild, each commit's remembered
  position, the sidebar's restore/offset/followed file, the published `DiffViewport`,
  and the wrap and side indices behind the one `RowMap`. The rows come in on the events
  that read them, handed in by `DiffPane` from the shown diff. See **Bottom panel**.

**History.**

- **`src/history.rs`** — walking history into the `CommitInfo` rows the app draws, and
  the ref map that labels them: `history_revwalk` and the loaders, the provisional walk
  and `topo_window`, the resumable tail extension, the local probes, `build_ref_map`, and
  `scope_notice` + `TipPaths` (why the list holds less than the scope asked for). It
  answers "which rows are there", never how they are drawn. See **Data Layer** and
  **Startup & timing**.
- **`src/commitgraph.rs`** — reading git's commit-graph file: generation numbers and
  PARENTS (`OIDF`/`OIDL`/`CDAT` by `pread`, plus `EDGE` for an octopus) and the
  changed-path Bloom filters (`BIDX`/`BDAT` through `ChangedPaths`, loaded into memory
  since it is asked once per commit examined). Malformed input is refused, not guessed
  at. Parent positions are **global across a split chain** (`bases`); verified against a
  two-layer chain git wrote.
- **`src/topo.rs`** — the lazy topological walk those numbers allow. See **The commit
  order**.
- **`src/graph.rs`** — the lane/pipe layout: `CommitInfo`s in, per-row node columns and
  segments out, pure and egui-free (a colour is an INDEX the renderer resolves), so its
  suite runs on fake oids. See **Graph Layout**.
- **`src/commit_list.rs`** — `CommitList`: the rows and everything derived from them
  (graph rows, oid → row and first-child maps, the layout's resume state — `derive`, run
  on the history worker), the selection and its branch highlight, the search query and
  its matches, whether the list is provisional, and the startup pick. Scope flags are
  fixed at construction. It answers the real-commit count the history loader budgets,
  whether a selection MOVED, the match to jump to, and the `Rows` snapshot the history
  loader reads. Which row stays selected across a whole-list replacement is ONE rule
  (`reselect_row`, plus the startup carry-over); a query is matched by ONE predicate
  (`commit_matches`).
- **`src/history_loader.rs`** — `HistoryLoader`, the list's background loads (epoch,
  in-flight flag, cached walk, whether the list is complete) and the reveal riding on
  them. See **Top panel**.
- **`src/stats_ledger.rs`** — `StatsLedger`, the commit-list column's numbers and every
  rule about when an answer stands. See **Commit-list stats column**.
- **`src/datefmt.rs`** — a commit timestamp, absolute or as an age; the relative form is
  a port of git's `show_date_relative`, whose rounding is the whole of it.

**Config, command line, writes.**

- **`src/config.rs`** — `[fonts]`/`[text]`/`[diff]`/`[cache]`: TOML parsing, `[diff.bands]`
  (`resolve_diff_bg`), `[diff.languages]`, fontdb resolution, the role → FontId map.
- **`src/config_reload.rs`** — what a config MEANS to the running app:
  `ConfigSettings::of` is the ONE derivation (fonts, span settings, the `DiffSettings`
  merged with the toolbar's, the commit-list column, the file layout, the store
  threshold, and what did not take effect as written), used by `GitkApp::new` and every
  reload. A reload is `plan(old, new, toolbar)`: both configs derived and compared on
  what each means, into a `Reload` that sets a field only for what moved — so an
  unrelated or reformatted save plans nothing. A warning is raised by the save that
  changed its SOURCE key, not its resolved value (a misspelt theme typed over the default
  resolves to the default, and that save must say so). `GitkApp::apply_reload` carries a
  plan out in a stated order; two orderings are load-bearing: spans before the shown
  diff is re-keyed, the layout before the re-diff. `[cache] min_build_ms` reaches the
  store through a cell the app owns (`store_min_build`), because the store opens on the
  prune thread after a prune that can take seconds, and a save in that window would
  otherwise be lost.
- **`src/cli.rs`** — the argv parser, rev-vs-path classification, pathspec resolution,
  the window-title suffix, help and version text. See **Build / Test / Run**.
- **`src/testcode.rs`** — which files are test code, and the Maven `src/main/` /
  `src/test/` directories, from the path alone. See **Bottom panel**.
- **`src/apply.rs`** — the write layer. See **Write actions**.

### The row representation (`src/diff/arena.rs`, `src/diff/lines.rs`)

A built diff's rows are 20 B `Copy` records (`arena::Row`: chunk, offset, length, kind,
line numbers, and the row's TAB count, saturating at `u8::MAX`) pointing into ONE text
arena per diff, cut into chunks of at most `CHUNK_CAP` (64 MiB), shared as
`DiffLines { rows: Vec<Row>, text: Arc<TextArena>, summary }`. **Why**: one allocation
per row was 3 GB of overhead on the 76.5M-line diff, and per-row frees stayed in glibc's
arenas (~4 GB resident after the diff was gone); 64 MiB chunks sit above the mmap
threshold and are unmapped when freed. A patch row and a decoded store row are copied
straight into the arena's tail, so neither a build nor a decode allocates per row; only
the handful of `DiffLine`s a builder assembles itself (header, file-name rows) own a
`String`.

- **The tab count** is taken in `ArenaWriter::write_row`, the one door every row with
  text passes (a truncated row too, so it counts what was KEPT), and `append` carries it
  across the split merge. Only the store's decoder hands the count in (`push_counted`),
  from one `memchr` pass over the entry's text block. It counts the STORED text, so an
  Add/Del row's includes its marker: it can over-count `rendered()`, the direction `wrap`
  tolerates. `DiffLines::tab_count` recounts a saturated row.
- **The summary** replaces two O(rows) frame-loop scans (`LineNoGutter::measure`,
  `WrapIndex::build`): the largest old/new line number, and per `WRAP_BLOCK` (1024) rows
  the widest any can draw (`rendered_len + 3 × tabs`, or `stored_len × TAB_COLS` for a
  saturated count). It is kept by the constructors, `from_arena` and `gather`, through
  one `summarize`, so no `DiffLines` exists whose summary was not taken from its own
  rows; `gather` retakes it because a permutation moves rows between blocks. Its cost
  is a pass over the rows where they are handed over — the build's worker, the store's
  decode, `order_files`' re-lay.
- **The arena's invariants**, each pinned in `arena`'s suite:
  - The tail takes its chunk index when its first byte is written and is sealed into
    that same slot; anything else that adds a chunk (an oversized row, an adopted part
    chunk) takes the next free index WITHOUT sealing the tail — sealing there grows
    chunk and VMA counts with the alternations of a split merge rather than the text.
  - A tail past the first chunk is reserved whole at the cap (doubling up reallocs by
    memcpy below the mmap threshold), asked by CAPACITY so a tail a rewind brought back
    from a sealed chunk is topped up the same way.
  - A row over the cap gets its own exactly-sized chunk.
  - `set` fills only a `reserve_blank` row, never one older than an outstanding mark.
  - `rewind` drops the chunks indexed since the mark and takes a tail sealed since back
    out of the slot the mark recorded, leaving chunks indexed before the mark where they
    are (rewound into the first chunk, the tail grows as a `String` does).
  - A split part's chunks of at least `ADOPT_MIN` are ADOPTED by the merge while two
    indices of headroom remain; anything else is copied into the merge's tail.
  - A chunk index past `u16::MAX` FAILS the build rather than wrapping onto another
    file's text: `build_diff_data` returns `DiffData::empty()` with a `warn`, a split
    worker abandons the split, the store's decode misses.
- `DiffLines::heap_bytes` is `rows.capacity() × 20 + Σ chunk bytes` plus 4 B a summary
  block — exact and O(chunks), which is why `finish` shrinks the rows.
- **`DiffRows`** (`diff.rs`) is the rows a build is accumulating plus the widest row,
  measured AS PUSHED for `DiffData::max_chars` (the pane's horizontal scroll range). A
  type rather than a counter beside a `Vec`, so no row can be added unmeasured — every
  writer goes through `push_parts`/`push`/`extend`/`set`, and a missed row
  under-reports, truncating the scroll range. A patch row is written from its PARTS
  (`push_parts(kind, linenos, &[prefix, piece])`), so no caller assembles a row.
  `finish` hands back `DiffLines` or `ArenaFull`. A split worker hands back an opaque
  `RowsPart` (`finish_part`), merged by `extend_measured`. `mark`/`rewind` rather than
  `truncate`: the mark carries an arena position and the widest row as it stood, since
  a running maximum cannot be un-maxed — `emit_converted` abandons a half-written
  converted patch. `DiffData::new`, which rescans, is `#[cfg(test)]`.

### Word diff (`src/word_diff.rs`, `src/diff/emphasis.rs`)

- **A change block is aligned WHOLE**: both sides' rows concatenated, every whitespace
  run collapsed to one separator token (the line break included), so where the breaks
  fall never reaches the alignment — rewrapped prose emphasizes the words that changed,
  and runs of unequal length get emphasis at all. The cost: a whitespace run that merges
  with a break (trailing spaces, the next row's indent) goes canonical; a run inside a
  row keeps its text.
- **Emphasis must be a minority of the block**: where less than half the larger side
  aligned it is dropped whole, or a lone `}` against hundreds of inserted rows draws them
  all as changed. That guard is about AREA, so **a single row a side is exempt**.
- **A refused block comes back as `None`, not as empty ranges**, because the
  whole-block path is an upgrade on pairing rows 1:1 and must never draw LESS: on `None`
  `emphasize_rows` falls back to the pair path, where each row is judged alone.
  (Collapsed into one value, an ordinary two-row rewrite drew nothing.) The fallback
  decides pair 0 whether or not the window reaches it, or the block stays undecided and
  is re-aligned every frame.
- **Cost is bounded by ONE question, `word_diff::alignment_fits`, over a `SideWeight`
  per side**, gathered from row LENGTHS in one short-circuiting pass, never from tokens.
  Three numbers, three costs: `MAX_CELLS` (the table — time first, a 1M-cell fill is a
  frame), `MAX_SIDE_WEIGHT` (one side, since tokenizing is O(side) — a blank line deleted
  above a huge insertion would clear a product budget), and `MAX_ROW_BYTES` (readability,
  the one per-row rule). **A PAIR takes a larger budget** (`MAX_PAIR_CELLS`, sized from
  `MAX_ROW_BYTES`): its worst case is fixed and lands on the row being read; under the
  block budget the widest pair that aligned was 1023 bytes a side. Which budget applies
  is decided inside `alignment_fits`. A side of NO ROWS (a pure deletion) is refused
  there too, so the predicate really is the whole question. The constants live together
  with the `const _: () = assert!` block that keeps them consistent.
- **The driver asks through one `alignable` predicate** (the O(1) floor over row counts
  included), so the block and pair paths cannot disagree. It returns the COST:
  affording one alignment is not affording every one a window asks for, so
  `MAX_PASS_CELLS` bounds one `emphasize_rows` pass at about one maximal table. The
  first alignment of a pass is always allowed. A block over the pass budget is left
  ENTIRELY undecided for a later frame — falling through to pairs would let a per-frame
  budget decide how a block is rendered.
- A block that cannot afford one table falls back to pairing equal-length runs (an
  uneven oversized block gets nothing and is marked decided), computed only for the
  pairs the window reaches, derived arithmetically. Because the weight bounds the table
  exactly, an alignment never refuses for size (a `debug_assert` in `block_emphasis`).
  The common prefix and suffix are matched off before the table is built.
- **Lazy per viewport**: each row's emphasis is a `RowEmphasis` slot (unset = not
  computed), and `ensure_visible_word_emphasis` fills only the rows around the window
  and any pending target, every frame. No whole-diff pass ever runs. **The block SCAN is
  not bounded by that**: an added file is one block, and a viewport inside it walks the
  block's full length in kind checks every frame (a window with no `Del`/`Add` returns
  first). Bounding it needs a per-diff block-boundary index, in `WrapIndex`'s sparse
  shape, which does not exist.

### Data Layer (`src/history.rs` + `src/diff.rs`)
- **`load_commits` — two walks, one order.** The plain scope and `--all` go through
  `topo::TopoWalk` when the repo has a commit-graph it can use (`topo_oids`): 200 rows
  off a 1.47M-commit kernel clone in 1.0s instead of 45s. Every other scope, every repo
  without the file, and every graph the walk refuses falls back to the `git2` revwalk.
  **Whether the lazy path was taken is only knowable from inside that choice** — a graph
  existing does not mean the walk accepted it. Both produce `git log --graph`'s order
  (see **The commit order**), with a precomputed ref map (`build_ref_map`, one pass over
  all refs).
- **A path filter is its own walk on top** (`filtered_walk`, driven by
  `lazy_filtered_walk` then `sorted_filtered_walk`): keep the commits whose diff against
  their FIRST parent touches the pathspec, then rewrite each survivor's parents to its
  nearest surviving ancestor, or every kept commit lands on its own lane. The two drivers
  differ only in where the oids come from, so they keep the same rows.
  - **The keep rule is neither of git's**: `--full-history` keeps a commit differing from
    ANY parent, the default simplification drops a merge treesame to any parent (both
    checked against git). gitkay's rule matches the DIFF PANE: every row in a filtered
    view has a non-empty diff under that pathspec.
  - The lazy driver runs to completion: with parents read from `CDAT` its per-commit work
    equals the sorted driver's, and it skips libgit2's ordering pass (on the kernel
    clone, 9.5s against 89.6s on a real path, 43.1s against 170.3s on a mistyped one; see
    `lazy_filtered_walk` for the table).
  - A ruled-out commit's object is **never read**: the lazy walk hands its parents over
    with the oid (`TopoWalk::next`).
  - Both drivers consult the **changed-path Bloom filters** where the repo has them
    (`PathBloom` → `commitgraph::ChangedPaths`; on the kernel clone, 190,618 of 191,485
    commits ruled out). Keys are built once, so `--follow` and a glob decline, and so does
    a graph without `BIDX`/`BDAT` (what plain `git gc` writes).
- **`load_commits_tail` — the incremental extension** for the plain scope (no path
  filter, not reflog): re-runs the same walk (`history_revwalk` is the single walk
  config), skips the loaded prefix by oid anchored on the last loaded real commit, and
  builds only the tail. `None` for scopes whose parent rewrite or `@{n}` numbering is a
  whole-list computation, or when the anchor moved — callers then walk in full.
- **What a finished build is worth is ONE question, `DiffData::outcome()`**
  (`BuildOutcome`): `Faithful`; `Failed` — a git error returned `DiffData::empty()`, no
  rows; `Incomplete` — rows, but a textconv driver could not be run or looked up, or an
  unreadable blob cut the patch pass short. Every consumer matches all three with no `_`
  arm (`cache_diff`, `worth_persisting`, `warm_row`, `built_stats`, the two arrival
  sites, the git reload), so a fourth kind does not compile until each decides; both
  caches log a refusal in one wording, `BuildOutcome::reason`.
  - A failed build is kept out of the LRU, the persistent store and every stats harvest
    — served from any of them, a transient error (EMFILE, a pack replaced under
    `git gc`) became a blank pane on every revisit and a "0 files" cell. **Nor is one
    installed**: a failed build the reader waits on clears the pane (`arrival`, rows 2
    and 8), or `load_selected_diff`'s identical-key return would refuse every retry.
  - Two reactions differ on purpose: `built_stats` counts an `Incomplete` diff (the
    sidebar shows the same fallback), and `warm_row` latches only an `Incomplete` row as
    unconverted (a `Failed` one says nothing about the next try).
- **`hide_deleted` (toolbar) drops a fully deleted file's ROWS, never its entry.**
  `hidden_deletions` answers once per build — `Deleted`, with no other delta on its path
  (libgit2 splits a typechange into a delete and an add sharing one) — and every emit
  site applies it through one `DeltaEmit` (`src/diff/patch.rs`): the sequential print, a
  split worker and the textconv sweep. A hidden delta counts its lines without keeping
  them, leaving the bodyless entry `ignore_ws` already produces, so the sidebar's `-N`,
  the diffstat block and the stats column do not move with the toggle.
  - **The two generators stay two**: the sequential pass streams `Diff::print`, where
    `Patch::from_diff` (what a split worker must use) holds a delta's every line in
    libgit2 first.
  - **The merge takes a worker's entry through `FileEntry::absorb_patch`, which
    destructures it exhaustively**, so a new `FileEntry` field does not compile until it
    is classified there.
  - With rename detection off a rename's old half IS hidden, as git shows it: only a
    SHARED path is spared.
  - `both_patch_passes_hide_a_deletion_alike` builds with `BuildEnv::SPLITTABLE`; without
    `may_split` the "split" iteration silently runs the sequential pass.

### Startup & timing
The window paints as soon as possible; heavy and IO-bound work runs off the
window-creation path. Threads: `gitkay-history` (+ `gitkay-history-quick`,
`gitkay-slow-walk`), `gitkay-probes`, `gitkay-fonts`, `gitkay-prewarm`,
`gitkay-highlight` (one, long-lived; `gitkay-highlight-pass` only as its fallback),
`gitkay-fg-{i}`, `gitkay-prefetch-coord` / `-{i}` / `-heavy-{k}`, `gitkay-colour-{k}`,
`gitkay-cache-prune`, `gitkay-drop`.

**> Most of what follows was found by MEASUREMENT, and several plausible
"simplifications" have already been tried and were wrong. Treat each invariant below as
the whole of the evidence, and change the startup path, either work pool or the diff
store only with a fresh measurement in hand.**

**The history walk**

- **No IO runs inline in `GitkApp::new`** — window creation blocks until it returns.
  Everything expensive is prefetched on a thread or deferred to a later frame
  (`pending_fonts` / `apply_pending_history` / `StartupDiff`).
- **The FALLBACK history walk must never be awaited.** Any sorted libgit2 revwalk parses
  the whole history before yielding row one — 1.6s on 67k commits, **45s and 1.79GB peak
  RSS on 1.47M**, whatever the row limit. Do not turn the deferred install back into a
  blocking `recv()`.
- **libgit2 cannot be made lazy, and a commit-graph does not help it ORDER** (45.1s
  without the file, 45.3s with). Hence `commitgraph.rs` parses it and `topo.rs` walks
  with it. **libgit2 does read the file for parents**, so a test fixture graph must
  describe its commits truthfully (`test_repo::write_graph_of` fills every column from
  the real commit; a lying one truncated `git2`'s own revwalk to one commit).
- **`Sort::NONE` is WRONG — do not retry it.** ~150× faster, and it emits parents before
  children on git.git past row 252. Test any ordering change against git.git at 700+
  rows, checking parent-before-child.
- **gitkay writes no commit-graph and keeps no generation cache** — it says the file is
  absent and names the command (`commit_graph_advice`, its own `warn` under its own latch,
  `GRAPH_ADVICE_REPORTED`). A cache would make the first open of a graph-less repo slower
  than doing nothing (computing generations through `git2` is 62.8s against the 45s walk,
  `find_commit` parsing every object), and pay only from the second launch, when one
  `git commit-graph write` would have paid faster and for every tool.
  - The line quotes no measurement and says what the file IS (standard, written by
    `git gc` unasked), because "no commit-graph" is not a fault the reader caused. The
    figures stay in that function's doc.
  - **Each half of the advice is gated by the code that would gain**: `topo_scope` gates
    the laziness, `PathBloom::applicable` the changed-path index (`--changed-paths`). A
    range uses the filters as readily as the plain scope; `--follow` and a glob use
    neither. Neither gate is re-derived from the scope, so a fourth decline reason in
    `PathBloom` reaches the advice by construction.
- **A slow walk says so WHILE it runs**: the end-of-walk report lands 57s after the
  window on the kernel clone. `arm_slow_walk_notice` is a thread the two slow branches arm
  (`SLOW_ORDERING_NOTICE`, `SLOW_FILTER_NOTICE`) that waits out `SLOW_HISTORY_WALK` and
  speaks only if the walk is still going; the walk's stack frame owns the sender, so every
  exit, panic included, cancels it. It can only be timed, not predicted.
  - The advice goes to whichever reporter gets there first; its latch is taken only when
    there is something to print.
  - **No early sentence may describe the window**: a stand-in lands 300ms before the
    notice (`PROVISIONAL_HISTORY_DELAY`), and a watcher rebuild keeps the PREVIOUS list
    up for the whole walk — the reporting thread knows neither. Each sentence names the
    work, plus the stand-in where one was arranged.
  - **Which sentence is the WALK KIND's answer**: a branch declares a `WalkKind` where it
    begins, which arms the notice (`early_notice`, `None` for the lazy walk) and builds
    its `Walked` at the end. A branch that declares no kind fails to compile.
- **Every input to the walk report is a fact the walk RECORDED, never the scope.**
  `WalkCost::of` takes a `Walked` and `stood_in`. `Walked` is produced by the branch chain
  as an expression, not a `let mut` default a new strategy would inherit.
  `Walked::Lazily` answers `None` (a lazy walk can cross the 500ms threshold, and has no
  lever to name). `stood_in` is whether a provisional list was actually arranged —
  `provisional_scope(scope)` is also true of a rebuild that runs none.
- **The provisional walk is an approximation, and it is TOLD when it is needed.** A
  provisional list (`CommitList::is_provisional`, unmarked in the UI) blocks the scroll
  extension until the real walk lands. Racing an exact, fast walk could only reintroduce
  the reshuffle it exists to avoid, and whether the real walk is lazy cannot be answered
  from the side (`TopoWalk` can refuse a graph that exists). So `load_commits_inner`
  sends a `ProvisionalGo` as it enters the sorted branch, and the quick thread blocks on
  it; a dropped sender ends that thread having sent nothing. Only the scope gate is asked
  ahead (`provisional_scope`, where the channel is created). **The sender exists only
  once the quick thread really spawned**, so `Some(go)` means something is waiting to
  stand in. That thread opens its `Repository` BEFORE it waits, overlapping the real
  walk's prelude.
- **A scroll extension must come from the same walk as the prefix it extends** — a
  topological prefix resumed from a date-ordered walk draws a parent above its child.
  `load_commits_tail` picks its walk as `load_commits` does; the anchor check is a second
  line.

**The work pools**

- **Speculative work stands down until the first diff is on screen**
  (`awaiting_first_diff`), and the predicate must ask `StartupDiff` too, not just the
  pane loader's wait: the first frame paints the list before dispatching any diff.
- **The pool is an actor.** One `Coordinator` thread owns every scheduling decision and
  its fields are private; `PoolHandle` is the only way in. No mutexes, no lock ordering.
  Do not spawn a pool per dispatch — concurrency was unbounded that way.
- **The heavy lane is separate threads, admitted against memory**, by two bounds that
  fail differently: our own commitments against a budget fixed at startup (stops a
  stampede), and one row's need against a live reading (notices a busy machine). Do not
  swap the pairings — each has been a bug. The startup budget is `HEAVY_SHARE_PERCENT`
  (25%) of `mem::usable_bytes` (with all of it, eight single-blob warms peaked at 9.1 GB
  on a 23 GB-spare machine); the thread count follows it (`prefetch_heavy_workers`).
  **A row that does not RUN must still log** — `report_outstanding` (queue depth, on
  change) and a line for each way `next_heavy` declines — or a commit left cold is
  indistinguishable from one never queued.
- **Every diff-load worker exit reports a `DiffLoadResult`** — success, failure,
  supersession or panic; the pane loader's wait depends on it. An adopted wait relies on
  the warm's claim instead (see `pane_loader.rs`).

**The cost of a diff**

- **A diff's cost tracks bytes read, not changed lines** — a 3-line patch inside a 265MB
  file is ~11s. Rows are probed (`diff::probe_row_cost`) before being built, and a driven
  (textconv) row is costly whatever its size. **Rename detection reads those bytes a
  SECOND time** (`find_similar` hashes add/delete pairs: ~25ms/MB on a commit made of
  them, ~300ns on one that only modifies), so the dimension is `total_blob_bytes`, not
  `deltas`. `scoped_diff` logs the split past `SLOW_DETECT_SIMILAR`. **One type carries
  the measurement both ways**: `RowCostProbe` from odb headers before a build
  (`probe_deltas`) and from the pass's own sizes after (`from_built_sizes`), accumulated
  in one place (`charge_delta`). `max_delta_bytes` counts a DELTA, not a side: what xdiff
  holds at once, and what a split pass cannot divide.
- **A commit oid does NOT determine its diff.** The store's `StoreContext` folds in the
  git dir, an attributes fingerprint, the diff-affecting config and the crate version.
  That list has been wrong three times — extend it, don't trust it.
- **The patch pass splits across threads for the build a reader is waiting on**, and
  only there. Each worker opens its own `Repository` and rebuilds the diff (git2's `Diff`
  is not `Sync`), then generates its deltas with `Patch::from_diff(i)`, byte-for-byte what
  `Diff::print` emits (pinned over a binary, a rename, a typechange and an
  `ignore_ws`-suppressed delta, though git2 documents `Ok(None)` for a binary). Measured:
  80.1s → 17.9s (4.5x) on a 37-file 3.2GB commit, 3.7x on a 16-file 2.5GB one, 1.00x on a
  single blob, which cannot gain and does not lose.
  - **Workers CLAIM their next delta from a counter**, not a fixed share: delta costs
    vary enormously, and round-robin measured 2.75x where claiming measures 3.67x
    against a floor of 3.76x.
  - `RowCostProbe::parallel_ceiling` (`total / max` over bytes) is a **lower bound** on
    what is available: cost also tracks changed lines, so the largest blob is not the
    slowest delta. The real floor is the slowest delta.
  - **Every clause of `parallel_patch_workers` is load-bearing.** The source must be a
    TREE (a commit or a range): a rebuild over a moving worktree could see another delta
    list and give one file's rows to another. The rebuild re-runs `detect_similar` (6.29s
    on a commit of large add/delete pairs), so the pass hands its measured cost forward
    (`DETECT_SIMILAR_COST`) and a build that paid it does not split. A worker that cannot
    reproduce the delta list abandons the split for the sequential pass.
  - **The split doubles peak memory** (3.82GB sequential against 7.59GB on a 2.49GB
    commit), and `workers_within_memory` scales it to the machine: each worker is charged
    the largest delta × `diff::BLOB_HOLD_MULTIPLE` (the heavy lane's charge too) against
    the live `mem::usable_bytes`. **It is not a cap on the peak** — six workers and eight
    both peaked at 7.59GB; capping that needs admission per delta.
  - **The size gate reads every delta.** A 64-delta cap was tried and removed: it
    declined thinly spread diffs that gain (the kernel's 11,139-file SPDX sweep splits
    2.60x) to save 58ms of a 3.58s build. Uncapped, the probe scales with the build.
  - A split pass carries back what the sequential one reads off the shared diff: the
    per-file counts, and the **binary sizes** the diffstat prints, which exist only in
    the copy of the diff that loaded the blob.

### The commit order

**Both walks show `git log --graph`'s order, which is `--topo-order`, not date
order.** Date order stacks a maintainer's merges together and pushes what they merged
hundreds of rows below; topological order shows each merge followed by the commits it
brought in. The evidence is git itself, and any change here owes the same: gitkay's old
`TIME | TOPOLOGICAL` matched `git rev-list --date-order` exactly on the kernel clone,
and shared only 82 of the first 120 commits with `--topo-order`.

Two implementations produce it and they must not disagree:

- `history_revwalk` sets **`Sort::TOPOLOGICAL` alone** — adding `Sort::TIME` is what
  produced date order. Verified against `git rev-list --topo-order` on five
  repositories, including two where the sortings differ.
- `topo::TopoWalk` is Kahn's algorithm with a **LIFO** ready-queue, which is git's: a
  merge pushes parent 1 then parent 2, so parent 2 pops first and the walk descends into
  the merged branch. A date-ordered queue gives `--date-order` back.

**Speed may depend on a cache file; order may not.** A `git gc` writing a commit-graph
must change how fast the list appears and nothing about what it says.

- **`TopoWalk` takes parents from `CDAT` where the graph holds the commit**, and from
  the object only for the tip region a stale graph does not cover (24.1s → 4.5s on a
  filtered kernel pass). Verified after the change: 2,000 and 10,000 rows of the plain
  scope and 2,000 of `--all` (945 refs) byte-identical to `git rev-list --topo-order`,
  and a filtered walk's kept rows a strict subsequence of git's full order.
- **It gave up the ancestry-closure check, deliberately**: read from `CDAT` a parent is
  in the graph by construction, so a file missing a commit's parent reads as a root and
  the walk stops short — never an ancestor above its descendant. git writes no such file
  and trusts these columns the same way. A record that cannot be READ (a position past
  the chain, an `EDGE` run that never ends) is refused, all-or-nothing.
- **Under `--all` the tips are the order**: git's starting points sorted by COMMITTER
  date, newest first, refname as the only tiebreak. `history::topo_tips` reproduces
  that, sorting refnames itself, over the ref set `history_revwalk` pushes
  (`refs/heads/*`, `refs/remotes/*`, `refs/tags/*`, HEAD when detached). That is
  narrower than `git rev-list --all`, so an oracle run on a repo with `refs/stash` or
  `refs/notes/*` must name the tips (`--stdin`).
- **A tip that is another tip's ancestor is not a starting point.** git drops those up
  front, a whole-history pass on a repo with an old tag; `TopoWalk` seeds them anyway and
  filters one when POPPED, when the generation floor has made its indegree final — the
  emitted sequence is unchanged. Verified byte-identical over the whole history of four
  repos with 156–452 tags, and at 200/1,000/10,000 rows on the kernel.

`topo_scope` is deliberately narrow — the current-branch scope and `--all`, with or
without a path filter. Nothing about a range or `--follow` is beyond the walk; what is
missing is the VERIFICATION, and widening it owes an oracle run against `git rev-list
--topo-order` for that scope. A path filter's oracle is one step removed (its keep rule
is not git's): the kept oids must be a SUBSEQUENCE of `--topo-order`, and both drivers
must keep the same rows with the same rewritten parents.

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

#### Top panel

The search bar matches SHA, author, message and ref. Enter cycles matches, any keypress
focuses the search, and the graph auto-scrolls to the match. A changed keystroke selects
and centres its match at once but defers the diff load behind `DIFF_LOAD_DEBOUNCE`
(120ms of input pause); Enter/arrow match-cycling and clicks load immediately, and any
direct `load_selected_diff` cancels the pending debounced load. **That timer is one
mechanism, not the search bar's own** — the toolbar's context wheel arms it too
(`defer_diff_load`), because supersession drops a stale result but never cancels a
running build: a burst would start several complete `get_diff_data` runs on the one path
deliberately unguarded by `probe_row_cost`, then refuse to cache any of them.

**A hash reaches past the loaded rows — the reveal.** Its state and the history-load
protocol it rides on (epoch, in-flight flag, cached walk, whether the list is complete)
are `src/history_loader.rs` (`HistoryLoader`): pure, told events with a `Rows` snapshot
— `query_changed`, `page`, `look`, `dispatch`, `arrive`/`settle` around a landed
result's install, `loaded`, `rebuilt`, `installed_startup` — and answering
`HistoryDispatch`es to send and a `Settle` saying whether to jump. Its suite drives every
rule below with fake oids; `main`'s keeps what needs a real walk (the target found and
centred on both routes, the cap, a walk that moved, an abandoned walk's rows never
appended, a kept walk's rows found).

- **Four gates** (`HistoryLoader::look`): the query is SHA-shaped (`sha_query`: 7–40
  hex — seven is git's abbreviation, and the floor stops a hash being typed from loading
  per keystroke), no loaded row matched (a loaded match always wins), the scope is plain
  or `--all`, and the list is the real one (not provisional, not pending). Whatever
  installs a new list looks again: `install_startup_history`, and the `Rebuild` arm of
  `drain_history_results` (a watcher reload can retire the startup walk before it
  lands).
- **Two routes, because the lazy walk caches no oids.** With oids cached,
  `history_position` looks the hash up and `next_history_page` serves the page. Without
  — most repos, having a usable commit-graph — `HistoryJobKind::Seek` resumes the walk
  on a worker (`history::seek_commits_tail`), skipping and anchoring through
  `skip_to_anchor`, the step `load_commits_tail`'s resume also takes, so the two cannot
  count the loaded prefix differently.
- **Either answer is an ordinary `Extend` through the match and up to `LOAD_BATCH` past
  it**, so `CommitList::append` installs it and the pending reveal centres it — a match
  on the last row cannot be centred. The margin's `max_new` is the whole ask, so only a
  load cut short by the true end of the history latches `all_loaded`. The cap bounds the
  search, not the margin: a page cut at the cap would read as the end of a history that
  goes on.
- **Both routes stop at `HISTORY_OID_CAP` and say why they missed**, where the match
  count goes: `not in this history`, `not in the first 200,000 commits`, or
  `searching history…` in flight — one field, `ShaReveal`. An absent prefix is
  remembered until the list is replaced (a `Rebuilt` landing or the startup install),
  so typing the rest of a missing hash walks nothing; the SHORTEST absent prefix is
  kept, so backspacing to it walks nothing either. A capped answer is not remembered
  that way (it says nothing past the cap). A miss stays on screen until the text or the
  history changes. A rebuild searches an absent hash again (new commits may hold it)
  but keeps a capped answer (asking again walks to the cap on every `.git` change). Any
  miss gives way to a loaded match, which a rebuild jumps to.
- **A reveal never supersedes another history load.** A watcher rebuild superseded by it
  would be lost with nothing to re-arm it, so the reveal waits (`Queued`) and looks again
  once that load lands; a load dispatched over a reveal sends it back to waiting. A
  reveal whose own load is lost (worker failed, or a rebuild came back) looks again once
  (`Retrying`); a second loss ends it. A path filter and the reflog keep plain "no
  match": no prefix to resume.
- **A search the reader abandons drops its own load; one still being typed keeps it**
  (`HistoryLoader::query_changed`). The loader's `walk` holds the prefix the reveal's own
  load in flight is for, and any other dispatch clears it. The walk is kept when the new
  query still needs a load and it and the walk's prefix are prefixes of one another —
  the reveal goes `Queued` behind it; a miss for the walk's prefix answers a query
  extending it. Anything else abandons the walk (appended, a walk toward the cap for a
  hash since cleared would grow the list by 200k rows for nothing): the epoch is bumped
  and the in-flight flag cleared, so the scroll extension's gate does not stay shut. A
  load the reveal merely waits on is never abandoned. The deep loads also stop
  themselves: `history_job` checks its own `current_epoch` per oid in a `Seek` and in a
  `Hydrate` page and sends `load: None`. **Every history job reports exactly once**,
  superseded or not, which lets a test wait for an abandoned job's end rather than a
  clock.
- **The landing is O(tail) on the frame loop**, as every append is: 1.6ms for 2,627
  rows, so ~120ms for a reveal 200k rows deep.

#### Central panel

The commit graph and list (`show_commit_list`), virtualized with `show_rows`. Lazy
loading: 200 rows initially, +500 on scroll-near-bottom, computed on a
`gitkay-history-load` worker — appended through `load_commits_tail` in the plain scope,
a full background rebuild otherwise; the debounced git-watcher reload takes the same
path. The history loader's epoch supersedes stale results; both land in
`drain_history_results`.

- **An append is O(tail)** (`CommitList::append`): the graph layout resumes from the
  stored `GraphLayoutState` (pipes + colour counter) and the maps and matches extend in
  place, leaving selection and scroll alone. The resume is unsound when a previously
  out-of-scope merge parent lands in the tail — its merge row would need a diagonal only
  a relayout adds — so `deferred_parents` tracks those and forces a whole relayout;
  `layout_resume_matches_full_layout` pins the parity.
- **A rebuild arrives with its `DerivedHistory` computed on the worker**
  (`rebuild_load`); the frame loop installs it and restores the selection
  (`CommitList::rebuild`, through the one `reselect_row` rule).

#### Scope notice

Why the view holds less than the command line asked for — `history::scope_notice`,
pure, one phrasing for the log line and the screen (`refresh_scope_notice`, logging only
on a CHANGE). An invalid command line never gets here (`cli::classify`/`validate` exit
first); what does is a scope that parsed and selected nothing — a path filter no commit
touches, an empty range, an empty reflog, an unborn HEAD — plus one shortfall that is
not an empty window: a lone-range scope whose combined row `range_ends` refused.

- **Derived from the installed list**, so it cannot outlive the situation; **not
  computed for the provisional list** (empty there means "still walking"); **not
  dismissible** (it states what is on screen now). Recomputed where a whole real list is
  installed (`install_startup_history`, the `Rebuild` arm); an append cannot reach one.
- **Whether a path filter is even right is the WALK's answer** (`TipPaths`, on
  `HistoryWalk` and `HistoryLoad::Rebuild`): one `Pathspec::match_tree` against the tip,
  only when the filter kept nothing, on the walk's thread (the frame loop has no
  `Repository`). libgit2's matcher, so directories and globs answer as they did for the
  filter. `Missing` replaces the sentence ("nothing at 'x' is tracked here"); a partial
  `Missing` names only the wrong half; `AllTracked` says the revisions exclude it;
  `Unknown` falls back to the plain message. The loader supplies the fact, `scope_notice`
  writes the sentence.
- **Two forms, decided by `commits.is_empty()`** (a path filter can leave the
  working-tree rows while selecting no commit): with rows, a bar at the top of the list,
  in the flow so it never covers a row; with none, a centred empty state
  (`show_empty_scope_notice`, a non-interactable `Area`) carrying
  `cli::scope_title_suffix` as a dim second line — a strip over a blank window reads as
  "still loading". Both wrap rather than elide.
- **Only a FAILURE takes the warning colour** (`ScopeNotice::failed`, today the refused
  combined row): a filter matching nothing is gitkay doing what it was told. Severity is
  the notice's property, the placement the list's — they coincide today and must not be
  collapsed.

#### Commit-list stats column

Each row's files-changed and `+`/`-` counts, from `diff::commit_stats` — the
`scoped_diff` prologue the pane's `build_diff_data` runs, so the column cannot disagree
with the sidebar. Computed on the shared pool as one `Job::Stats` per row, in its **top
tier** (a blank cell is visible, a cold cache entry is not), and recorded in
`StatsLedger` (`src/stats_ledger.rs`), an oid-keyed map that survives rebuilds because a
real commit's diff is immutable.

- **The ledger is the only writer of the column's numbers.** A dispatch, a landed job, a
  harvest, a pane install, a settings/driver/config change and a `.git` reload are each
  an event on it, answered by a value — a `Submission` to turn into jobs, a `#[must_use]`
  `Invalidated` that empties the pool's stats queue. Writers reaching the map without
  the rule blanked the column for the session; owning the state makes that write
  impossible.
- **The coordinator owns the claim** (`busy_stats`), released when the worker reports,
  and every job reports exactly once, a panicking one included. A UI-owned claim set
  doubling as a batch gate (the retired `gitkay-stats` worker) stranded the column
  whenever an exit skipped its report.
- **Do not reintroduce a dispatch gate.** What stops per-frame resubmission is comparing
  the target list against the ledger's last submission — recomputed every frame from the
  state it gates on, so it cannot go stale. A cheaper precondition ("skip unless the view
  or map moved") must enumerate every way the list can change and strands the column
  when it misses one. On a moving view the ~18-row list is resubmitted per frame,
  deliberately: `submit_stats` replaces the tier, putting the rows now in view first.
  So the last submission is CLEARED by: an invalidation; a result dropped as stale
  (`StatsLedger::landed` — the old job still holds `busy_stats`, so the fresh one was
  refused); a current result that leaves its row still owed (`stats_satisfy`, shared
  with `targets` — judged on the landed ANSWER, not the entry, or a failing
  `FilesAndLines` beside an old `FilesOnly` entry rebuilt the failing diff every frame);
  and both evictions below.
- **Two-phase dispatch** (`StatsLedger::dispatch`): visible rows first, then
  `warm_band` (the diff prefetch's band) once those are all known.
- **Stats come off a built diff wherever one exists** (`diff::stats_from_data`):
  `cache_diff` on every real commit it caches, `show_installed` on every real commit it
  installs (`Held::Shown`), and `run_stats_job` off a persistent-store hit — consulted BEFORE the cost probe, which runs a whole `scoped_diff` (10.2s on a
  1317-delta commit with rename detection). A warm sends them itself as soon as its diff
  exists, **before it colours** (a speculative pass can take tens of seconds, and a
  blob-heavy row deferred its stats job on that promise). Summing `FileEntry` equals
  `commit_stats`, pinned by `commit_stats_agrees_with_the_panes_own_per_file_counts`
  (binary and mode-only changes, both `detect_renames` settings).
- **That send bypasses `diff_held`'s gate, so the epoch carries the rule**: a warm is
  stamped with `Coordinator::band_stats_epoch`, the epoch when its BAND was submitted,
  because its counts come off a diff built under the band's `key.settings`; stamped at
  claim time, pre-toggle counts installed under the current epoch and stood. Sound only
  while every queued target belongs to the band — `take_band` replaces both queues
  wholesale — so the one hole — `finish`'s `TooBig` arm requeuing a row probed under an earlier band — is
  guarded by `Coordinator::band_settings`: a mismatched row is dropped, not requeued (and
  not recorded in `measured`, which `note_settings` just cleared).
- **A diff the app holds is ONE event, `StatsLedger::diff_held(key, data, Held)`** —
  `Held::Shown` from each arm of `show_installed` with the copy kept on screen (the
  `Kept` arm the copy already there, `ShownDiff::data`, never the arrival — a key does
  not record a build's outcome, so the two can differ; a second hold changes nothing.
  The `Replaces` arm the LRU's copy where it had one, told after the outgoing stash so a
  same-commit `Incomplete` outgoing cannot overwrite it), `Held::Cached` from
  `cache_diff` (the outgoing diff of a stash, a warm landing) BEFORE its refusal of an
  `Incomplete` diff, which is counted deliberately because the column then sums the
  fallback the sidebar beside it shows. The ledger reads `built_under` off the key and
  sums the diff only when it keeps the sum
  (`a_diff_the_ledger_would_not_count_is_never_summed`).
- **A real commit's counts are harvested only when the diff's `stats_relevant` settings
  and drivers match the ledger's**, held either way, because `stash_current_diff`
  reaches `cache_diff` with the OUTGOING diff of a toggle. The ledger compares against
  the settings it was last told (`settings_changed`) and reads the drivers off the one
  shared cell (`GitkApp::diff_drivers`), so the order of toggle and harvest does not
  matter (`a_toggle_told_before_or_after_the_outgoing_harvest_leaves_the_same_ledger`).
  A harvested row stops being owed, so the next submission drops its queued job.
- **The install rule**: a result whose `LineStats` has not `answered()` never replaces
  one that has. `run_stats_job`'s deferral sends `FilesOnly` (`NotAsked`) on the premise
  the diff supplies the rest, and puts the oid in `measured`, so a downgrade landing
  after the harvest would leave the cell blank for the session. `Withheld` is an answer
  and installs — never over real counts.
- **The pathspec (`paths`; under `--follow`, `CommitInfo::follow_path`) is an input to
  the value but in neither the map's key nor `stats_relevant`**, and `DiffCacheKey` has
  the same gap (`diff_store::entry_key` folds it in, the LRU key does not). Sound only
  because a plain scope's pathspec is fixed for the process and a `--follow` path is a
  function of the oid; a scope-mutating feature must classify it deliberately. Not a key
  field because recomputing it is an O(commits) scan ~54 times a dispatch.
- **A failed diff is recorded as failed**, not unknown, or it is re-queued every frame.
- **Invalidation is keyed on `stats_relevant`** — `ignore_ws`, `ignore_blank_lines`,
  `detect_renames`, `detect_copies`, `textconv` — so the context width and
  `hide_deleted` do not blank the column. It clears the ledger and last submission and
  bumps the epoch; a job running across it keeps its claim and lands stale.
- **The two virtual rows keep one sentinel oid forever**, and a worktree edit never
  touches `.git`. `StatsLedger::diff_held`, told `Held::Shown` where a freshly computed
  diff installs, evicts a virtual row whose content hash moved, **whatever else moved
  with it** — ambiguity resolves toward recomputing, so those two rows blank briefly on a
  context change. In the same step it installs that diff's own counts when built under
  the settings and drivers the column counts under (`counts_match`). A virtual row held
  `Held::Cached` does neither: that harvest is real-commits-only (it also sees the diff
  being REPLACED, which may predate an edit). While the pane is loading a
  virtual row (`Wait::oid`) the dispatch leaves it out (`pane_loading`).
- **An eviction supersedes that row's job in flight and that row's alone**: the epoch is
  monotone with three floors — one an invalidation raises for every row, one a `.git`
  reload (`StatsLedger::git_reloaded`) raises for every virtual row, one per virtual row
  an eviction raises. A global bump would drop every real commit's job too.
- **Rendering** (`draw_stats_cells`): fixed-width cells (`STATS_CELL_CHARS`) between
  summary and SHA, so a landing number never reflows the row. **A blank cell means "not
  computed yet" and nothing else**: a zero side is drawn `+0`/`-0` in its own colour, as
  in the sidebar. `compact_count` caps a number at five characters (`123k`, `12M`, up to
  `E`).
- **`[commit_list] file_count` / `line_count`** choose the cells (`stats_cell_count`).
  `line_count = false` is only modestly cheaper (`StatsWant`; 15.4ms vs 19.7ms a commit,
  warm): both build the same diff, so the file count does not "come from the tree walk".
  "Already computed" is relative to the want: `targets` skips an entry only when it
  satisfies it (`LineStats::NotAsked` = only `FilesOnly` was asked), so switching
  `line_count` on re-queues rows without blanking them. Switching the column OFF clears
  the ledger (`StatsLedger::configure`).
- **`LineStats::Withheld`** is the third state, asked and nothing to give — only the
  driven-virtual arm of `run_stats_job` (see **Textconv**) — distinct from `NotAsked`
  because one is still owed and the other is not; collapsed, the row stayed a target
  forever. Neither blank state draws as `+0 -0`.

#### Commit-list right-hand columns

`MetaCols`, measured once a frame in `show_commit_list` and handed to `draw_row_text`:
stats cells, short SHA, author, date. **Each width is a property of the font and the
config, never of the row** — a width taken off each row's text made every column left of
it step in and out down the list. `SHA_SAMPLE`, `STATS_CELL_CHARS`, `DateCol::sample`,
and the author at `[commit_list] author_chars` (default 20) `'0'` glyphs, clamped as it
parses (`clamped_author_chars`).

- A row lays its text INTO the columns: a long author is `right_elide`d (colour hashes
  the FULL name), and a missing field (virtual rows have no SHA) leaves a gap. **All
  three fields draw from their column's left edge**, the date included — relative dates
  vary in width.
- `MetaCols::origins` sums the gaps in one place (`MetaOrigins`, whose `sha` is where
  the stats cells stop), pinned by `meta_origins_lay_the_columns_out_right_to_left`. The
  author is laid out first and re-elided only on overflow. The group is **clipped** to
  what the ref chips leave, or on a narrow window the SHA lands over the graph.

#### The date column

`DateCol`, on `MetaCols` because the style and the width (`DateCol::sample`) must answer
for the same frame; `[commit_list] date = "absolute" | "relative"`.

- **Both styles format in `DateCol::text`** from the raw `time` + `tz_offset_min` — the
  date is NOT pre-formatted on `CommitInfo` (an age moves). `now` is sampled once per
  frame into `Relative`.
- **The relative form is a port of git's `show_date_relative`**: each rung rounds into
  the next unit before testing it and every threshold overshoots, so `90s` reads
  `2 minutes ago`, `36h` `2 days ago`, and 1–5 years takes the two-part form. **Its test
  expectations come from real git output** (2.55.0, `%ar` over one commit per boundary
  age); re-derive them that way. `datefmt::RELATIVE_DATE_SAMPLE` bounds the width for
  every `i64`; the arithmetic saturates; a future time reads `in the future`. Relative
  has no blank case: an unrepresentable offset blanks only the absolute form.
- **The two working-tree rows show no date** in either style: their `now()` stamp is the
  walk's clock, and a relative age would grow beside a fresh edit. `DateCol::text`
  classifies through `CommitKind`, `Range` grouped with `Real` (it has a real
  timestamp).
- Relative mode repaints every `RELATIVE_DATE_TICK` (30s), having nothing else to prompt
  one.

#### Diff toolbar

- **The row wraps** (`horizontal_wrapped` under a stated `set_max_width`): it is an
  `Area`, whose default `constrain` clips what does not fit, leaving controls
  unreachable. The width is stated because a bare `Area` reports a tiny
  `available_width` (see **Common Pitfalls**). A taller toolbar stays revealed because
  `show_toolbar` also tests its own last rect.
- **Whether anything moved is decided by comparing the whole `DiffSettings` against a
  snapshot** taken before the widgets ran, not a per-widget flag: a control that forgot
  its flag would skip `StatsLedger::settings_changed` and `load_selected_diff`, and read
  as deliberate beside `word_diff`. The comparison is also exact (`-` at context 0
  changes nothing).
- **Every toolbar control is persisted and none has a config key** — this is the one
  home of that rule. A setting the reader flips while reading is owned by the place they
  flipped it; a `[diff]` key beside it is a second state an unrelated config save
  silently reverts (as `detect_renames`/`detect_copies`/`line_numbers` once did), and a
  key with no control (`wrap`, once) puts the decision outside the app. It is
  **compiled**: the six diff-shaping fields — `context`, `ignore_ws`,
  `ignore_blank_lines`, `detect_renames`, `detect_copies`, `hide_deleted` — are
  `ToolbarDiffSettings`, the four render-only ones — `word_diff`, `line_numbers`, `wrap`,
  `side` — `ToolbarViewSettings`, and both `load`s are exhaustive struct literals and
  both `save`s exhaustive destructures, so a new control fails to build rather than
  resetting every launch. Two structs because diff-shaping vs render-only is a real
  split. A non-boolean (`side`) adds one failure exhaustiveness cannot catch, a wrong
  serde derive — `the_toolbar_view_settings_round_trip_through_storage`.
- **The context width takes the wheel** over the whole `Context: - N +` group
  (`wheel_steps`). It reads raw `MouseWheel` events, **never `smooth_scroll_delta`**
  (smoothed across frames, so one notch is a tail a threshold splits or swallows); only
  `Point` devices are paced. It takes the **plain** half (`Wheel::Plain`), the zoom the
  modified half, split on `Options::input_options.zoom_modifier` **read off the live
  `Context`** — the value `InputState` partitions on; a hardcoded `Modifiers::COMMAND`
  lets a moved option zoom *and* scroll, the `SCROLL_SOURCE` pitfall again — and read OUTSIDE the `input`
  closure (nested `Context` reads deadlock). The group is **deliberately unlabelled**: a
  tooltip layer under the pointer would swallow the wheel (see **Common Pitfalls**). All
  three adjusters clamp at one site, within `MAX_DIFF_CONTEXT`. A wheel step **defers**
  its re-diff (`defer_diff_load`, see **Top panel**).

#### UI zoom

Ctrl/cmd-scroll scales the window, `ZOOM_STEP` (0.1) per notch between `ZOOM_MIN` and
`ZOOM_MAX` — egui's own Ctrl+± step and range, restated because `gui_zoom`'s constants
are private.

- **Wheel and keyboard are one setting** and `apply_zoom` holds none of it: it writes
  `Context::set_zoom_factor`, counting every step from the LIVE factor (the write lands
  next pass, so counting off this frame's would swallow a notch). The arithmetic is
  `zoom_target` (pure), clamping then snapping with egui's own expression —
  `(z / ZOOM_STEP).round() * ZOOM_STEP` differs in the last ulp at 1.3, 1.8, …, and
  `SidebarCache` keys on `pixels_per_point` by exact equality. The constants are pinned
  against `egui::gui_zoom::zoom_in`/`zoom_out` (`the_zoom_constants_are_egui_s_own`).
- **It scales rather than resizing text**, so every length in points scales with the
  glyphs and no font-measured width (wrap index, `MetaCols`, `LineNoGutter`) is
  invalidated.
- **The sidebar's cached galleys are keyed on `pixels_per_point` at
  `SidebarCache::ensure`**, not reset by the zoom: a monitor of another DPI moves the
  same value and nothing tells us. A font swap stays an explicit reset
  (`apply_pending_fonts`, the config reload), since it moves no value a cache could
  poll.
- **It reads the wheel window-wide**, not occlusion-tested: egui routes a wheel event
  carrying the `zoom_modifier` into `zoom_factor_delta` and leaves `smooth_scroll_delta`
  at zero. Raw events rather than `zoom_delta`, which is exponentiated after the line
  speed (a 22% jump a notch).
- **Persisted, because of the WINDOW**: eframe saves the window size divided by the zoom
  factor and rebuilds it multiplied by the restored one, so a factor reset to 1.0 reopens
  a zoom-2 session in a half-size window, compounding every launch. It rides in egui's
  memory blob (`persist_egui_memory`), the only thing loaded before the window; the
  blob's other content (`ScrollArea` offsets) is cleared in `GitkApp::new` (`Memory::data`
  cleared, `options` kept). The `[text]` sizes remain the per-role knob this scales.

#### Diff-load progress

Past `DIFF_PLACEHOLDER_DELAY` a commit switch blanks the pane to what the build is doing
— `loading_diff_text` (pure), fed by a `diff::DiffProgress` the build writes into. Two
phases (`DiffPhase`), each one libgit2 call or loop; only the patch pass has a
denominator (`Loading diff… 143/2310 files · src/…/Foo.java (11.5s)`).

- **The counter and the clock cover opposite shapes**: thousands of files advance the
  counter; a three-line patch in a 265MB blob sits on `1/1`, where the file NAME and the
  clock say it is moving. Seconds appear past `LOADING_ELAPSED_FLOOR`.
- A split pass writes from several threads: the count (`fetch_add` over deltas STARTED)
  survives; the name becomes one of the files in flight.
- Atomics, not a channel (the reader wants the current state); `Relaxed` throughout, and
  a poisoned path lock drops the name rather than panicking. **Only the foreground load
  carries a sink**; the pool passes `BuildEnv::of(..)`.
- **The placeholder asks for its own repaints** (`LOADING_TICK`), the worker repainting
  only when it finishes. **The handle lives on the pane loader's `Wait` beside the start
  instant and the rebuild flag, in one `Option`**, so "the pane is waiting" is one
  answer; the loader maps each running foreground key to its handle so a bounce-back
  takes over the worker and its progress. Every dispatch re-aims all three, keeping the
  start instant.

#### Diffstat block (`src/diffstat.rs`)

The `--stat` summary above the patch, formatted from counts the build already has:
`Diff::stats` is a complete second pass (38% of a build). A port of libgit2's
`diff_stats.c` under `GIT_DIFF_STATS_FULL`, **quirks included** (each run of a scaled bar
is `max(n, 1)`); renames and copies share libgit2's path comparison (`dir/{old => new}`
or `old => new`).

- **libgit2 stays the ORACLE**: the tests assert byte-for-byte `Diff::stats().to_buf()`
  over modify/add/delete/rename/copy/binary/mode-change, bar scaling, a squeezed bar and
  all four rename/copy settings — with a control that the fixture really makes a copy.
- **Reserved before the patch pass, written after it**: `files.len() + 1` placeholder
  rows keep every `diff_line_idx` right. Two deliberate divergences: a driven file counts
  its converted patch (agreeing with the sidebar), and a swept driven file misses its
  counts.

#### Bottom panel

The diff view (left) and the file-list sidebar (right).

- **Both read in the sidebar's order** — decided once in `build_file_rows` (grouped:
  directories alphabetical, root-level files last). `ShownDiff::lay_out` derives the
  permutation and hands it to `diff::order_files`, which re-lays the patch bodies,
  permutes `files` and rewrites each `diff_line_idx`, then renumbers the rows: the k-th
  file row IS the k-th file. `files`' order is the pane's order — the textconv sweep's
  `move_to_end` and `resolve_anchor`'s rung 4 rest on it.
- **The rows' SPANS move with them** over the same blocks (`RowSpans` is indexed by row),
  pinned by `order_files_moves_each_rows_spans_with_it`. **The re-lay never writes the
  rows it was handed**: it `gather`s the permuted rows into a NEW `Arc<DiffLines>` over
  the same `Arc<TextArena>`, so a highlight worker holding the old `Arc` keeps its order;
  `Arc::make_mut` stays only on `files`, after every refusal, so an identity re-lay
  clones nothing. Emphasis is dropped (one viewport, refilled next frame).
- **A re-lay that moves rows invalidates the highlight generation, at the
  permutation** — results are named by row index. That invalidation is
  `DiffPane::relay`'s own, as the replace side's is `DiffPane::replace`'s; only the
  layout-only config reload reaches the relay.
- **Not part of the diff build**: `[diff] file_list` stays out of `DiffSettings` and both
  cache keys, because `order_files` is **idempotent** — over an already-laid-out diff it
  returns before touching anything, so a cache hit or store load pays an O(files) scan
  and only a new grouped diff pays one O(lines) pass of row copies.
- **Test code is marked, not separated.** `testcode::is_test_path` classifies each file
  once, in `build_file_rows`, and the flags are read back off the renumbered rows into
  `ShownDiff::is_test` (beside `line_starts`, for the same reason). A test file gets a
  `TEST_STRIPE` bar on its sidebar row and beside its rows in the pane. A Maven/Gradle
  source set is authoritative where there is one (a `test` package under `src/main/` is
  production code); a custom set (`integrationTest`) counts only with a JVM source dir
  under it (`src/testimonials/` is an app folder). File-name rules (`*.spec.ts`, `*_test.go`, …) apply only in their
  language's extensions (`api_spec.yaml`, `test_plan.md` are not tests). In `grouped`, `dir_header` (over `testcode::maven_dir`) gives `src/test/` its `src/main/` mirror's
  key (`core · org/example/match/`; the root module reads `src ·`), and a name in both
  sets lists main first and the test as `name (test)` — decided from the merge, not by
  asking the classifier again. Only main↔test pair. The pane's bar is in
  `DIFF_BAR_GUTTER`, painted OUTSIDE the `ScrollArea` (whose clip would erase it), and as margin
  already gone from the width `wrap_cols` measures —
  `the_test_bar_marks_only_a_test_files_rows_in_the_gutter`.
- **A bodyless file row is drawn dim** (`file_row_name_color`), with no hover fill: it
  keeps its counts and menu, and has nowhere to scroll to.
- **The line-number gutter** (`diff::LineNoGutter`, a toolbar checkbox) is render-only:
  the numbers are `LineRef::old_lineno`/`new_lineno`, which every diff and the store
  already carry. Its widths come from the rows' summary (`max_linenos`), so `measure` is
  O(1) (a scan was 183ms on the 76.5M-row diff); not a `DiffData` field. Per-diff, so
  the column does not step as the pane scrolls. `chars()` and `write` share
  `side_chars`, and a side no row carries is dropped whole. `diff_row_job` prepends it
  **above the structural early return** — a header is `in_patch` and keeps the column
  blank, the
  message and diffstat take none. It scrolls with the content; a pinned gutter is
  deliberately not built.
- **Each file's line range (`ShownDiff::line_starts`) is derived by the same lay-out as
  the rows**: a layout-only reload reaches `DiffPane::relay` and nothing else.

**Where the reader is lives in `src/pane_position.rs`** (`PanePosition`): the pending
target, the anchor, each commit's remembered position, the sidebar's restore, offset and
followed file, the published `DiffViewport`, and the wrap and side indices — the only
place a `RowMap` is built. Told `select`, `stash`, `content_replaced`, `installed`,
`kept`, `relaid`, `jump`, `page_file`/`page_screen`; asked `frame` (resync both indices,
where to scroll) and `sidebar` (restore, current file, follow). Rows and files come in as
arguments, never kept, and `DiffPane` is what passes them: the shown diff's own, read
when the event is told. Each rule below has a test in its suite.

- **Both panes remember their position per commit** (`stash` as the diff is replaced,
  restore queued by `select` on a switch; an unvisited commit opens at the top). **A diff
  that never reached the render is stashed where it was about to open** (`landing`, the
  pending target at install, cleared by the first frame that draws it).
- **A same-oid rebuild anchors instead of restoring**, since every toolbar setting
  reshapes the content under a fixed offset. `select` captures a `DiffAnchor` (path,
  side, git line number, rows below the top) and `installed` resolves it through five
  rungs: the line, the next surviving line, its file's header, the nearest surviving
  file's header, the top.
  - **Rung 4 takes the last entry whose PATH precedes the anchor's and steps one past its
    POSITION**: `files` is not sorted (the sweep moves driven entries to the end), and a
    `partition_point` walked into the swept entry on every toggle.
  - **The bearing is taken mid-viewport** (`diff_visible_rows / 2`), where attention is
    and a header is unlikely to sit; `delta` is still measured from the top, which is
    what the restore rebuilds. A `visible_rows` of 0 collapses onto the top. A header
    parked at the top still moves on a context change and cannot not: pinning it is
    deliberately not built.
  - **`DiffPane::select` reads the rows on screen, so it must be told BEFORE the incoming
    diff replaces them**, and **`DiffPane::installed` reads them too, so it must be told
    AFTER `replace`** (`show_installed` calls it after `set_diff_content`). Which rows
    each reads is `DiffPane`'s rule. When each is told is the caller's.
    `select` is told in `load_selected_diff`, the choke point every rebuild passes, and
    must stay ABOVE the synchronous cache-hit install, which installs, and resolves
    the anchor, in the same call. `ScrollPlan::of` is
    the one switch-vs-rebuild decision. Every `select` and `kept` drops the anchor and
    pending targets, and `installed` drops an anchor tagged with another oid. A resolve
    writes the target only when it resolved, and rewrites that oid's remembered line.
- **The sidebar keeps its pixel offset** and can drift under `ignore_ws` — not built.
- **The sidebar follows the diff** (`follow_tracked_file`, through `sidebar`), firing on
  the tracked file CHANGING, so scrolling the sidebar alone does nothing. The scroll is
  MINIMAL (`Align::None`) over the row expanded by `FILE_LIST_FOLLOW_MARGIN_ROWS`, so the
  list settles instead of creeping at every boundary, and a click on a visible row is a
  no-op; the margin is capped at half the viewport. **A suppressed frame (a load in
  flight, a restore) still advances the tracked file**, or the next frame undoes the
  restore — and **advances it off the pending target** where there is one (the live
  viewport names line 0 on the restore frame), off the live top line only while a load
  is in flight. Where the row IS comes from `SidebarFrame::current_rect`, filled by
  `draw_file_row` (the list is not virtualized nor uniform).
- **What makes the anchor possible** is `LineRef::old_lineno`/`new_lineno`, recorded in
  `append_diff_body` from git2's **origin char**, not `LineKind` — EOF markers carry a
  line number and are folded into `Context` by then.

#### Reading one side

The toolbar's "Side" (`Both` until changed — `src/diff/side.rs`; also **Alt+B / Alt+O /
Alt+N**): `Old` hides the `+` lines, leaving the pre-image within the hunks; `New` hides
the `-` lines. Headers stay in both. A toolbar control with no config key (see **Diff
toolbar**).

- **Render-only, as a CORRECTNESS property**: everything above the renderer —
  `hunk_at_line`, `file_line_starts`, the highlight and word-diff windows, every write in
  `apply.rs` — addresses the diff by LINE, so confined to the row map the filter reaches
  none of them. `a_filtered_pane_lays_out_fewer_rows_and_still_reports_lines` pins the
  menu target.
- **Three coordinate systems**: a **line**, a **wrap row** (`WrapIndex`), a **view row**
  (wrap rows less hidden lines' rows). `diff::RowMap` is the ONE place they compose and
  the pane addresses rows through nothing else — `DiffView`, `DiffScrollTo::line`/`row`,
  and `PanePosition::row_map` for callers outside the render. It carries the line count,
  so `DiffView` does not.
- **The index is sparse**, one entry per maximal run of hidden lines (per change block),
  each with its line range, collapse row and running total — both directions one binary
  search. One O(lines) pass over `kind`, consulting the wrap index once per run boundary.
  **Runs are strictly increasing in view row** (asserted). A hidden line maps to its
  run's collapse point. `lines_of_rows` stays contiguous, spanning hidden lines.
- **The span must not become a read-ahead magnitude**: `DiffViewport::store` clamps
  `lines` to `rows` — a hidden run is unbounded, and `ensure_visible_word_emphasis`
  multiplies `lines` by 3.
- `resync_side_index` mirrors `resync_wrap_index`: four transitions, and **dropping an
  index is a move as much as building one**, reported once via `take()`. Invalidation is
  ONE channel — `SideIndex::covers` compares `WrapIndex::key` (`WrapKey`: line count,
  columns, gutter), so a re-wrap fails it without the caller threading a report down. A
  re-wrap under the same diff and mode re-measures in place (`SideIndex::rewrap`, ~4% of
  a resize frame against ~50% for a rebuild), pinned by
  `rewrap_agrees_with_a_full_build_at_the_new_width`. `PanePosition::frame` combines the
  two resyncs with a bitwise `|` (both must RUN) into a `DiffScrollTo::Line(top_line)`.
  Dropped where the wrap index is (`content_replaced`, `relaid`).
- **Past `MAX_HIDDEN_RUNS` the index goes inactive** (the `Both` rendering), and **not
  silently**: the toolbar reads `SideIndex::active()` and says
  `(too many change blocks)`.
- **The key is `Alt`+letter and has to be**: a printable key focuses the search, and
  `Event::Text` carries no modifiers, so the focus test refuses `i.modifiers.alt`.
- Untouched: `diff_row_job` (the marker and tint say which side), `LineNoGutter::measure`
  (all lines, so the width holds across modes), emphasis and spans, and `wrapping`.

#### Soft wrapping

The toolbar's "Soft wrap" (`src/diff/wrap.rs`): a long line folds to the pane's width. A
toolbar checkbox with no config key (see **Diff toolbar**), render-only — not a
`DiffSettings` field and in neither cache key.

- **The pane slices lines itself and never asks egui to wrap.** egui lays a whole
  `LayoutJob` out before culling, so an 8.3M-character line would be ~40,000 galley rows
  on one frame — the cost `MAX_ROW_RENDER_CHARS` bounds for an unwrapped row, which
  still applies to whatever a slice leaves (see **Common Pitfalls**). One visual row is one job of at most `cols` characters, so layout,
  tessellation and memory follow the viewport. Every row stays `row_h` tall, so **the
  pane stays on `show_rows`** — a predicted height is wrong silently (a short guess
  overlaps the next row). Lines break mid-word; columns stay aligned.
- **Widths are COLUMNS, and BYTES stand in for them**: a UTF-8 character's byte length is
  never less than its monospace columns, so byte wrapping can only break early, never
  overflow. The index needs one `len()` a line; a slice boundary is arithmetic plus at
  most three bytes back.
- **TAB is the exception, the unsafe way**: one byte, `TAB_COLS` (4) columns (epaint's
  `tab_size × space_width`; gitkay sets no tweak). A line holding a tab is measured and
  sliced by a walk (`column_rows`) — **once**, its row starts kept (`MAX_ROW_STARTS`) for
  `slice` to index, since re-walking per row is quadratic in the scroll depth.
- **Nothing about tabs is found by reading the text** (the index is built on the install
  frame): each row's tab count is taken where it is WRITTEN (`Row::tabs`) and read as
  `DiffLines::tab_count`. A line whose worst case fits (`len() + 3×tabs ≤ width`) takes
  one row with no walk. Per `WRAP_BLOCK` the summary holds the widest drawable row, and
  a block no wider than `min_body` (the narrowest body over every `LineKind`,
  `min_body_is_the_narrowest_body`) is counted whole — the fit test applied to a block,
  not a second way out. 220ms → 7.6ms on the 76.5M-row diff, so a resize simply
  rebuilds. `block_skip_agrees_with_the_per_line_measure` pins it. The count is of the
  STORED text, so it can only over-count, which sends a fitting line to the walk.
- **The index is sparse** — only wrapping lines are stored — and past
  `MAX_WRAPPED_LINES` it goes **inactive** (the unwrapped rendering, logged; the
  horizontal scroll returns).
- **A tick builds and an untick drops, and both report a move**: the offset is in visual
  rows, so after an untick it names another line. The drop reports once
  (`Option::take`). Measured lazily in the render ("off" and "not measured" are one
  `None`) and dropped at `PanePosition::content_replaced`, `relaid` (a permutation keeps
  the line count), and `covers` (width, gutter, checkbox). `resync_wrap_index` reports
  the move and `frame` pins the reader's line; it is a free function over
  `Option<WrapIndex>` so its four transitions are testable.
- **Lines vs rows is the risk of the feature.** `DiffViewport` publishes both
  (`top_line`/`top_row`, `rows`/`lines`) and `store` takes the whole `VisibleDiff`
  (`top_line` is `lines.start` by construction). Everything indexing the diff wants
  LINES; only the Space half-screen step wants rows. `DiffScrollTo::Line` for every
  request naming content (resolved against the current index, so it survives a
  re-wrap), `Row` only for Space, where a sub-line position cannot round to a line.

#### Rename/copy detection

`detect_similar` (`git2::Diff::find_similar`) post-passes every builder, coalescing an
add+delete pair into one `old → new` entry. `detect_renames` (default on, `-M`) and
`detect_copies` (default off, `-C`) are toolbar checkboxes with no config key (see
**Diff toolbar**). A copy source is not required to be modified: `is_rename_source`
takes a deleted or typechanged delta outright, a modified one under `-C`, an unmodified
one only under `--find-copies-harder`, and rejects added, untracked, ignored,
unreadable, conflicted and non-blob deltas. The sidebar draws `rename_brace`
(`ui/{foo ⇒ baz}/Bar.java`); `Grouped` files it under the common directory.
**Limitations**: the worktree never pairs a deletion with an UNTRACKED file (libgit2
only does under `GIT_DIFF_FIND_FOR_UNTRACKED`, not set), and a rename whose old path is
outside the pathspec is undetectable (`apply_pathspec` filters first). The `--follow`
tracer (`rename_source`) walks trees directly and is unaffected.

#### Graph rendering

- **Lane columns saturate into the reserved width** (`graph_cols` =
  `graph_max_cols.min(max_graph_cols)`, cap 20) in `GitkApp::graph_col_x`, the single
  source of every x in `draw_graph_cell`. The cap bounds the width, not the lanes (git.git
  puts nodes past column 20), and clipping alone erased those nodes; saturating collapses
  them onto the last column and keeps the node. Only the x mapping saturates. The
  right-edge clip stays as a second line —
  `a_lane_past_the_reserved_width_is_drawn_at_its_edge_not_off_it`.
- Each edge `(from, to, color)` is one segment; lines touching a node split around the
  dot; a first commit has no incoming line.
- The summary is clipped via `with_clip_rect`; authors and refs are coloured by name hash
  (12-colour palette). Clicking a SHA copies it to the clipboard and the primary
  selection.

### Textconv (`src/textconv.rs`, `src/diff/convert.rs`)
A repo setting `*.zip diff=archive` + `[diff "archive"] textconv = bsdtar -xOf` gets a
readable diff from `git show` and `Binary files … differ` from gitkay, because **libgit2
does not implement textconv** — there is no option to turn on, so honouring it means
running the command ourselves. This is the **only** place gitkay runs an external
program.

**> The hazards here are not obvious from the code. Take the invariants below as the
whole of it before changing driver resolution, the conversion memo, or the caches in
front of them.**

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
  copy of that fingerprint (`GitkApp::diff_drivers`, an `Arc<AtomicU64>` handed to
  `DiffStore::open` and the stats ledger) — a mirror is the bug this replaced.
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

**> This code can destroy uncommitted work, and each guard below exists because of a
specific libgit2 behaviour rather than out of caution. The guard's own test — each one
demonstrated to fail without it — is where that argument survives. Read the test before
removing a guard.**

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
  `DiffSettings::showing_all_content` clears ignore-whitespace and ignore-blank-lines for
  every action diff: a diff that hides real changes does not describe the file. That is
  the whole of `hunk_fit`'s correctness argument — those are the ONLY options that
  diverge from the display, and hiding a change can only make the generated hunk WIDER
  (a hidden change reads as context, splitting the display's hunks, never merging
  them), so an overlapping-but-wider hunk is never "more of what the reader clicked".
  - Such a click is refused as `HiddenByOption`, diagnosed by regenerating the diff
    **as shown** and asking whether the clicked hunk fits there — `Exceeds` alone cannot
    tell "the toggle hid this" from "the file moved on". One list in one place
    (`showing_all_content`, `hiding_options`): an option added to `diff_opts` but not
    there makes both the write and the refusal wrong.
  - `hide_deleted` is NOT on that list: it drops ROWS, never a delta from the raw
    `git2::Diff` every action diff is, so listed it would name a refusal no hidden file
    can cause.
  - **Which option is named is asked, not guessed**: `hiding_options` pairs each option
    that is ON with `self` carrying just that one cleared, and the refusal names the one
    whose absence stops the hunk fitting ("the first that is on" blamed the wrong one).
    Every probe is an `as_shown_diff`, so this costs nothing outside a refusal.
  - **The clearing is `action_diff`'s own, not a flag it takes**, and the diagnosis diff
    is a second entry point (`as_shown_diff`) returning the diff ALONE, with no
    `ActionTarget` to apply it through — so the forbidden shape is unapplyable, where a
    `bool` parameter beside `reversed` could be passed `true` or swapped.
- **Refusals name an action that works, and exist because the alternative is a
  permanently false reason**: `RenameNeedsWholeFile`, `CopyNeedsWholeFile`,
  `TextconvNotApplicable`, `HiddenByOption`, and symlinks/gitlinks on the worktree
  routes. Modes are read
  from the **trees** via `TreeEntry::filemode` — `DiffFile::mode()` `panic!`s outside
  git2's canonical seven and a tree-to-tree diff carries the tree's mode verbatim.
- **The uncommitted row lists UNTRACKED files** (`worktree_git_diff`, shared by the pane,
  the stats column and the cost probe; ignored files, nested repositories and anything
  but files and symlinks stay out, and `status.showUntrackedFiles = no` gets none),
  **under a budget**: `MAX_UNTRACKED_FILES` (1000) and `MAX_UNTRACKED_BYTES` (16 MB).
  Past either, EVERY untracked file is withheld — the tracked changes still show — and the
  pane's header says so (`UntrackedTally::notice`), or an unignored `node_modules/` is
  read whole into a sidebar that is not virtualized.
  - **libgit2 is never asked to walk untracked files**: its recursion has no budget;
    without recursion a new directory is ONE entry (`fresh/`) that a pathspec — and a
    Stage's one-file action diff — matches nothing inside; and deciding a new directory
    is wholly ignored scans it unless `enable_fast_untracked_dirs` is set.
  - So `worktree_diff_reporting` is an UNSCOPED listing (`worktree_listing`: no content,
    no recursion, fast dirs), then `tally_untracked`, OUR walk of the new directories:
    the user pathspec applied through libgit2's own `Pathspec` matcher (`path_matcher`),
    unreachable directories pruned, ignored entries and nested repos skipped, stopping at
    the first file past a limit or past `MAX_UNTRACKED_WALK` entries LOOKED AT (ignored
    ones included; the notice's counts are lower bounds). **Running out of walk is
    "over" only once a file has been found**, or a big gitignored tree puts a row on a
    clean worktree.
  - **The listing is the ONE walk of the worktree** (`git status`'s own cost); the diff is
    then taken over exactly the changed tracked paths the pathspec covers plus the
    untracked files found, reached by path. The listing cannot be the diff (a new
    directory is one entry with no content, and a `git2::Diff` cannot drop entries). An
    empty pathspec means everything, so "no paths" is answered with an empty diff; an
    unfiltered view with nothing untracked takes the listing as it is. `source_diff`
    therefore takes the settings. The Stage write's action diff is tracked-only
    (`worktree_tracked_diff`).
  - **The row's EXISTENCE asks `worktree_has_changes`** (the listing plus a tally that
    stops at the first file), so an over-budget tree still gets the row and its pane
    explains the withheld files — hence `build_diff_data`'s header is a closure, built
    after the diff.
  - **A hunk click on an untracked file cannot go through `repo.apply`** (it wants an
    index preimage), and nothing in the hunk says whether the file still holds what was
    shown (`hunk_fit` reads the absent OLD side; the header is a line count). So the
    check is the CONTENT: `FileEntry::new_blob`, the displayed id, recorded at print
    time. `stage_untracked_as_shown` stages through `add_path` (`git add`'s filters,
    `core.fileMode` and symlink rules, which the displayed id was computed under), reads
    the id back off the staged entry and writes the index only if it matches, re-reading
    from disk otherwise
    (`staging_an_untracked_files_hunk_refuses_content_changed_since_it_was_shown`, a
    same-line-count rewrite included, and `…_follows_git_adds_rules`). Whole-file Stage
    is `index.add_path`.
  - The cost probe charges any side whose blob is not in the odb — the worktree side of
    every uncommitted delta — at its `stat` size.
- **The context menu takes its oid from the diff on screen (`PaneLoader::shown`), never `selected_oid()`**, and
  is pinned to the diff it was opened over by `diff_menu_salt` — otherwise an open menu
  survives the diff being replaced and writes a file the user never right-clicked. The
  salt is the row-shaping key fields AND `ShownDiff::layout_gen`, because the key alone
  does not name the rows: a `.git` reload rebuilds a textconv fallback under the
  identical key, and a `[diff] file_list` re-lay reorders files without re-keying
  (`the_menu_salt_changes_when_the_rows_move_under_one_key`).
- **Each destructive guard is pinned by a test demonstrated to fail without it.** A new
  guard without one is not covered. Assert through a **reopened** `Repository` when
  testing that a mutation reached `.git/index`.

## Tests

Each module carries its own `#[cfg(test)]` suite; `cargo test -- --list` is the catalogue,
and the test names say what each pins. What the names cannot say:

- **The pure state modules' suites drive them through their events alone**, never their
  fields — `commit_list`, `diff_pane` (sharing `pane_position`'s `diff` fixture),
  `shown_diff`, `pane_colour`, `pane_loader` (over a real
  `ClaimMap`), `history_loader`, `pane_position`, `stats_ledger`, `config_reload` — with
  fake oids or hand-built rows and no repository, and **each rule there was demonstrated
  caught by breaking it**. `pane_loader`'s `arrival` table is tested row by row, each row
  a baseline with its one deciding fact flipped; `config_reload` has one row per config
  key, moving exactly the field it feeds.
- **Oracles, where an independent answer exists**:
  - `arena` against a `Vec<String>` model driven by random pushes, `set`s, nested
    marks/rewinds and split-pass parts, under 8-to-100-BYTE caps so the shapes a 64 MiB
    cap meets happen within a few rows; `heap_bytes` held to exactly the rows' text (the
    one check that sees dead text a rewind left behind), and each row's tab count to a
    recount of the model's text.
  - `lines`' summary against a brute-force recount, including over a `gather`ed
    permutation.
  - `wrap` against a brute-force layout over widths straddling the boundary, the TAB
    case against an independent column count (demonstrated to fail under a byte
    measure), and the block skip against the per-line measure.
  - `side` composed with a real `WrapIndex` where the hidden run wraps too.
  - `diffstat` against libgit2's `Diff::stats().to_buf()`, byte for byte, with a control
    that the fixture really makes a copy.
  - `datefmt` against real git `%ar` output.
  - `topo` against a brute-force topological order — **but the parity that matters is
    against `git rev-list --topo-order` on the kernel, outside the suite**; re-run it
    for any change to the walk (see **The commit order**).
  - `commitgraph` writes its own fixtures (no `git` binary), and pins the Bloom hash
    against murmur3's published vectors and git's seeds, since a writer and reader
    sharing a WRONG hash agree perfectly. **The check against git's own filters needs a
    `git` binary and lives outside the suite**: run by hand over two repos git wrote with
    `--changed-paths` (13,424 and 4,336 commits, both hash versions), asserting no
    changed path of 223,910 was ruled out. Re-run it before trusting a hashing change.
- **A control beside each assertion whose failure would be silent**: the progress sink
  untouched before a build (a `BuildEnv` dropped mid-pipeline leaves the placeholder
  frozen rather than failing); each `scope_notice` case asserting what the list still
  holds (a notice firing on a healthy view is the failure worth catching), driven
  through a whole `load_commits_inner` so its `TipPaths` is the loader's own; the soft
  wrap seam's `wrap: None` pinning the default as the identity.
- **Build limits can be shrunk** (`tests::with_build_limits`, a thread-local
  `build_limits` reads on the building thread), so running out of `u16` chunk indices is
  tested through a real build on both patch passes and a split worker.
- **Each `BuildOutcome` reaction is pinned where it lives** — the LRU
  (`the_diff_cache_keeps_only_a_faithful_build`), the store, the warm, a failed warm's
  arrival, the git reload — and `a_built_diff_answers_one_question` pins the precedence.
- **`history`'s suite shares `main`'s `scope`/`summaries`/`real_commits` fixtures**, and
  the graph suite shares `main`'s `oid(n)` and `commit(id, parents)` (`pub` there), rather
  than keeping copies that drift. The graph-layout suite runs on fake oids and pins lane
  stability, merge diagonals, convergence and out-of-scope-parent continuation lines,
  plus `layout_resume_matches_full_layout` for the append contract. **Change
  `layout_graph` only with that suite green.**
- `textconv`'s every driver fixture is a `/bin/sh` script, so the suite depends on
  nothing else; its notes cache is read out of fixtures in git's own layout, flat and
  fanned out.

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

The same machine's `diff.noprefix` is why `header_prefixes` exists rather than a
hardcoded `a/` — a real-world case the app must handle, not merely a test hazard.

`src/test_repo.rs` (`#[cfg(test)]`) holds the temp-repo helpers the suites share. Add
fixtures there rather than re-rolling them per module:

- `temp_repo`, `open_repo`, `confine_config_to_the_repo` — the isolation above.
- `write_file`, `stage`, `commit_index`, `commit_file`, `commit_bytes`, `commit_rename`
  build history; `rename_file` moves a worktree file (separate, because tests edit
  between the move and the commit).
- `commit_at`/`commit_file_at` state a commit's TIME and parents: the others stamp every
  commit with the same `now()` second, which makes the time-ordered shapes that break
  the provisional heap walk (a parent newer than its child, a merge base newer than the
  side branch) unreachable.
- `stage_gitlink`/`write_conflict_stages` hand-roll the two `git2::IndexEntry` shapes: a
  submodule entry and a path unmerged at stages 1/2/3.
- `remove_loose_object`/`corrupt_head` break a repo as a pruned odb or bad HEAD does,
  for the failure-to-read guards.
- `write_attributes` changes a fixed commit's diff without touching the commit (libgit2
  reads `.gitattributes` from the worktree; the store key depends on it).
- `set_config`, `write_driver`, `driver_script` stand up a textconv fixture: the
  `[diff "<name>"]` section, the attributes line, a `/bin/sh` script.
- `write_commit_graph`, `_exact`, `_with_changed_paths`, `_with_bad_parent` put a
  commit-graph beside a real repo, every column filled from the real commit — **libgit2
  reads this file**, and a lying one truncated `git2`'s own revwalk to one commit.
  `_exact` writes an ancestry-UNCLOSED file (the walk stops at it); `_with_bad_parent`
  writes a position past the chain (the walk refuses it), usable **only where nothing
  afterwards walks the repo through libgit2**, which HANGS on it.
- `read_file`/`index_blob` assert on the worktree and the index separately.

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
reached `.git/index`: `repo.index()` is the cached in-memory index the write just
mutated, so reading it back passes with or without the `index.write()`.
`stage_file_persists_to_the_index_file_on_disk` and its unstage twin are the ones that
fail when the write is removed.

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

### Memory

- **glibc's mmap threshold is pinned at 4 MiB** (`mem::pin_mmap_threshold`, the first
  line of `main`). Left alone, glibc raises it to the size of every mapped block freed,
  up to 32 MiB; libgit2's blob and patch buffers trip that on the first large diff and are
  then carved from per-thread arenas and never returned (1.10–1.48 GB resident once idle
  after a 76.5M-line commit; pinned, 0.27 GB, with build, decode and frame times
  unchanged).
  - **mimalloc does not fix it**: libgit2 allocates through glibc's `malloc` whatever
    Rust's allocator is (and it built 58% slower). Nor does a periodic `malloc_trim`
    (about half returned).
  - **A headless `GitkApp` test does not go through `main`**, so a memory measurement
    taken there describes the unpinned app unless it calls `pin_mmap_threshold` itself.

### egui

- **An egui upgrade's real cost is in defaults that moved**, not the renames the compiler
  points at. Known ones:
  - **Every `ScrollArea` passes `SCROLL_SOURCE` (`ScrollSource::ALL`), none the
    default**: 0.36 made `drag` `DragScroll::OnTouch`, false on a desktop, so every list
    silently stopped drag-scrolling — decided from live input, so nothing catches it.
  - **0.37 salts a `Panel`'s id with its parent's `scope_id()`**, so the hand-built
    resize-handle id `persist_on_resize_drag` reads named nothing and the panel sizes
    never saved. `panel_resize_id` restates egui's private derivation, proved by
    `the_panel_resize_id_is_the_handle_egui_registers` (old derivation as control).
  - **0.37's kinetic drag scrolling is OFF** (`KineticScrollStyle`, in `gitkay_style`):
    every jump writes `vertical_scroll_offset`, which keeps the coast's velocity, so a
    jump mid-coast slid off its target. The sidebar's remembered offset is read through
    `clamped_offset()` all the same.
  - 0.37 nests saved window geometry under `normal_geometry` and ignores the 0.36 entry,
    so the first launch after that upgrade opened at the 1200×800 fallback.
  - 0.38 moved none that gitkay reads: `gui_zoom`, `input_state` and `window_settings`
    are byte-identical to 0.37's, the scroll and panel changes are a fade-in on hover,
    and kinetic scrolling still defaults on. Diff those sources, not only the
    changelog, on the next upgrade.
- **eframe's restore-time size clamp is OFF under Wayland**
  (`with_clamp_size_to_monitor_size`, keyed on `wayland_session`, winit's own backend
  rule; X11 keeps it). It divides the largest monitor by `scale_factor()`, which on
  Wayland is the integer `wl_output` scale — a 1.5 output advertises 2 — so every larger
  window came back shrunk. The flag also dropped eframe's 64pt floor, restated by
  `floor_window_size` as the `window_builder` hook; the first-run 1200×800 is not capped
  (nothing before the window sees a monitor).
- **`show_rows` is used for both lists, with no manual spacers** (the early-egui
  bottom-gap bug is fixed as of 0.34). **Its row pitch is `row_height` PLUS the item
  spacing**, so both lists zero `item_spacing.y`: the commit list did not, and every
  scroll to a row landed 3/23 of its distance short —
  `a_search_jump_centres_its_row_on_screen`.
- `layout_no_wrap` + `with_clip_rect` for text truncation (egui's `layout()` wraps).
- **A clip rect does NOT reduce what is tessellated**: `layout_no_wrap` makes a line one
  galley row and epaint culls by row, so a frame's vertex buffer grows with the longest
  LINE. One 8.3M-character line asked wgpu for 666MB against its 256MB limit and
  panicked inside `paint_and_update_textures`. `MAX_ROW_RENDER_CHARS` (10,000) caps what
  `diff_row_job` lays out, and `window_spans`/`window_ranges` cut the spans and emphasis
  with it — a straddling span TRUNCATED, not dropped, since `append_body` draws only
  spanned text. **Render-only** (word diff, the anchor, the store and the write layer see
  the whole line), never silent (`append_clip_marker`), and `content_chars` is capped to
  match. It composes with soft wrapping — the clip applies to whatever a slice left — so
  there is one windowing path.
- **Tooltips (`show_tooltip_text`/`on_hover_*`) live on an interactable layer**: one
  landing under the pointer wins the hit-test and the `ScrollArea` beneath drops the
  wheel until the mouse moves. The file-list path tooltip is a hand-rolled `Area` with
  `.interactable(false)` (and an `is_scrolling` guard); the context-width group carries
  no tooltip at all.
- **A bare `Area` reports a tiny `available_width`**, shredding a wrapped label into one
  word per line. Use `Label::new(..).extend()`, or state the width.
- **`Response::context_menu` commits on secondary-click, and `Frame::popup` paints even
  when the closure draws nothing** — gate the ATTACHMENT (`row_menu_target` returning
  `None`), not the contents. It is also **not cheap when closed** (a style modifier and
  several `Context` locks before it checks), so both row lists attach only on
  `resp.hovered() || any_menu_open` (probed once a frame): a menu opens only on a hovered
  row, and while one is open every row must keep attaching or egui closes it.
- Inert rows (diff padding, directory headers) use `ui.allocate_space`, not
  `allocate_exact_size`, which registers a widget.
- **egui's auto ids are positional**, so an open menu migrates when the list under it
  changes. Rows interact with `ui.id().with(("diff_row", menu_salt, line, sub))`: the
  LINE (not the visual row, which re-points after a re-wrap) stops the row moving, and
  `diff_menu_salt` stops the diff or its layout changing (see **Write actions**). `sub` only separates
  two rows of one wrapped line.

### The commit list and graph

- Lane colours are tracked per pipe, not per column, or they change on shifts.
- Two branches → same parent: both keep lanes, converging at the parent's row.
- New merge lanes skip the vertical (the diagonal connects; nothing is above).
- `collect_refs` per commit is O(commits × refs): precompute the ref map once.
- Branch highlighting walks first-parent children upward but all parents downward, so a
  merge keeps its merged history highlighted.
- Working-tree edits do not touch `.git`: refresh on selection changes to keep the
  virtual rows current without a recursive worktree watcher.

### The file-list sidebar

- **Not row-virtualized**, so per-row text goes through `SidebarCache`: elided labels
  (laid out in `Color32::PLACEHOLDER`, coloured at paint time) and `+n`/`-n` stat galleys
  built once per (diff, width, scale, font). A font reload resets it; `ensure` re-keys on
  `ShownDiff::layout_gen`, the row width and `pixels_per_point` (see **UI zoom**). Both
  stat galleys always exist, zero included, so the stats block sits a fixed distance from
  the edge.
- `shown_diff::build_file_rows` (pure) is the one decision of reading order, the pane
  included (see **Bottom panel**): `grouped` is one header per directory, files sorted by
  label, root-level files last, renames under their `rename_brace` common directory, a
  Maven `src/test/` under its `src/main/` mirror (`dir_header`). `left_elide` measures
  once and binary-searches only on overflow.
- `grouped` headers are breadcrumbs (`draw_dir_header` + `diff::common_dir_prefix_len`,
  shared with the diffstat's `dir/{old => new}`): the prefix shared with the header above
  — over the LABELS — is `SUBTEXT_DIM`, the tail `SUBTEXT`.

### Settings, keys and the caches

- **A diff-DATA-affecting setting goes in `DiffSettings` only.** `GitkApp` holds one;
  `DiffCacheKey` embeds it; so a new field is automatically part of the key and of the
  reload plan's whole-struct comparison (`config_reload::plan`), and the pool reads it
  back as `key.settings`. Six of its fields are toolbar-owned (see **Diff toolbar**);
  `show_stats`/`textconv` come from `[diff]`. The key's `drivers` fingerprint is NOT a
  setting but sits there for the same reason (see **Textconv**).
- **Every other setting has one of three shapes, and a new one must choose**:
  - *Span* settings (`theme`, syntax on/off, `diff_bg`, `[diff.languages]`) are one
    struct, `SpanSettings` (`GitkApp::span_settings`), compared and assigned whole — a
    missed field would keep yesterday's colours for the session.
  - *Config render* settings (`file_list`) have their own field of `config_reload::Reload`;
    `file_list` is a re-lay, not a re-diff, because `order_files` is idempotent.
  - *Toolbar render* settings (`word_diff`, `line_numbers`, `wrap`, `side`) have no reload
    branch, having no config key; `wrap` and `side` resync their own indices (see **Soft
    wrapping**, **Reading one side**).
- **Three of the four span settings are in `DiffCacheKey`, and the fourth shapes no
  span** — so a stale entry misses, and a reload neither clears the cache nor carries an
  epoch. `theme` and `enabled` are fields; `[diff.languages]` is a `u64` from
  `highlight::languages_fingerprint`, cached on `GitkApp` (`key_basis` runs on every load,
  arrival and band) and written only by `set_span_settings`, beside the map, so it cannot
  describe a map that is gone. `diff_bg` must NOT be keyed: `diff_row_job` reads
  `DiffPalette::added_bg`/`deleted_bg` live, and the one palette-derived span takes the
  theme's `foreground`.
  - This replaced a cache clear plus a `span_gen` epoch threaded through seven layers:
    the clear could not reach warms already queued under the old settings, which landed
    back and stood for the session. Keyed, such a warm fails `key_is_current` like any
    other. **A span setting added later joins the KEY**, unless it provably reaches no
    span.

### Highlighting

- **A missing grammar is invisible unless something reports it.**
  `Highlighter::new_file_state` falls back to syntect's plain text, which still spans
  every line, so the diff counts as highlighted and renders flat for the session.
  - `highlight::DEFAULT_LANGUAGES` maps suffixes syntect has a grammar for but does not
    claim (`.mjs`/`.cjs`); an extension where plain text is CORRECT (`.pem`) is absent,
    or `has_grammar` would answer true for plain text. `[diff.languages]`
    (`highlight::LanguageMap`, `oml = "xml"`) is consulted first, lower-cased and
    dot-insensitive; the built-in lookup gets the extension as written (`.C` ≠ `.c`).
    First-line sniffing cannot work: a diff holds hunks.
  - `warm_row` logs `Highlighted` / `PlainText` / `DiffOnly` with a **count** where mixed
    (`Highlighted 1/501, rest PlainText`), binary files excluded from the denominator.
  - The gap is announced at **`info`** (below the default filter: normal operation, not a
    defect), from `new_file_state`, **once per extension per session**
    (`note_missing_grammar`). The dedup set is shared by `Arc` and passed through
    `reconfigured`, so pool workers dedupe against each other and a theme change
    re-announces nothing. A path with no extension is silent (nothing to configure). A
    poisoned lock drops the report.
  - **A file git calls binary never reports**: `FileEntry::is_binary` (from libgit2's
    `'B'` origin at print time — `DiffDelta::flags()` is not settled earlier) drops it
    from `highlight_ranges`. **Every highlight-side consumer derives from
    `highlight_ranges`**, `pending_files` included: the `'B'` row is a `Context` row, so a
    pending list built off `file_line_ranges` keeps offering a file every pass skips, and
    each install spawns a pass for it —
    `a_binary_file_is_never_reported_as_a_missing_grammar` fails on that.

### Virtual rows

- **The uncommitted, staged and combined-range rows are virtual**: each has a fixed
  sentinel oid (`oid_uncommitted`/`oid_staged`/`oid_range`) the graph needs as a node id,
  and is classified by `CommitKind::of(oid)`, the one oid → kind map. `get_diff_data`
  dispatches on the kind exhaustively, and "virtual ⇒ content-keyed" lives only in
  `finalize_diff_key`. Ask `CommitKind::of` or `is_real_commit`; never compare sentinels
  at a call site.
- **The endpoints live inside the variant**: `DiffSource` is
  `Commit(oid) | Uncommitted | Staged | Range(RangeEnds)`, what `get_diff_data`,
  `commit_stats` and `ApplyRequest` receive, so a range with no endpoints is
  unrepresentable (an oid plus a loose `Option` gave three layers three invented
  answers). `CommitInfo` stores a source and derives its cached `oid` from it;
  `CommitKind` stays the payload-free question, bridged by `DiffSource::kind`. The range
  row's endpoints are resolved by `range_ends` and recomputed every rebuild, like
  `follow_path`.
- **What pins a row's content is `CommitKind::content_hashed_after_diff`'s question**: a
  real commit's oid pins it (`content` 0); the range row's ENDPOINTS do
  (`hash_range_ends`, mixed in by `KeyBasis::key` before the diff exists, which is what
  lets it take the synchronous cache hit); only uncommitted/staged are hashed after the
  diff. All three are still virtual for eviction — `StatsLedger::diff_held` and
  `stash_current_diff`'s `retain_keys` read `content` moving. Adoption and caching a
  superseded result stay gated on `is_real_commit` (optimisations, not correctness).
- **The range row carries no parents** (it contains the head rather than descending
  from it) and cannot co-occur with the other two (`show_local` needs
  `scope.all || scope.revs.is_empty()`), which makes its index-0 position unambiguous.
