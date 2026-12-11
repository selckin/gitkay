//! What a built diff is keyed by — in the LRU, in the prefetch pool's claims, and in a
//! worker's result — and the rules for comparing and re-keying one.

use crate::diff::{CommitKind, DiffData, DiffSettings, hash_diff_content};
use crate::highlight;
use crate::stats_ledger::BuiltUnder;

/// Everything a cached diff's content + spans depend on. `diff_bg` is excluded
/// (it's a render-time tint, not baked into spans). `content` is what pins the row's
/// contents when its oid does not: 0 for real commits (the immutable oid already
/// pins it), a hash of the ENDPOINTS for the combined range row (two fixed oids naming
/// two immutable trees), and a hash of the generated diff text for the uncommitted and
/// staged entries — whose content tracks the working tree, so the same sentinel oid
/// must not serve a stale highlighted diff. Only that last pair can be hashed after
/// the fact; see `CommitKind::content_hashed_after_diff`.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct DiffCacheKey {
    pub oid: git2::Oid,
    /// The diff-shaping options (context, whitespace, stats, rename/copy detection).
    /// Embedding the whole `DiffSettings` — rather than copying its fields out — keeps a
    /// new diff-affecting setting to a single edit site and stops the cache key from
    /// drifting out of sync with the diff it keys.
    pub settings: DiffSettings,
    pub theme: highlight::EmbeddedThemeName,
    pub enabled: bool,
    pub content: u64,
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
    pub drivers: u64,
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
    pub languages: u64,
}

/// What `key`'s diff was built under, as far as its counts go — the facts the stats
/// ledger asks of a diff before it lets it speak for a row.
pub const fn built_under(key: &DiffCacheKey) -> BuiltUnder {
    BuiltUnder {
        settings: key.settings,
        drivers: key.drivers,
    }
}

impl DiffCacheKey {
    /// True when the keys are identical apart from their content hash — i.e. they name
    /// the same (virtual) diff at possibly different working-tree states. Destructures
    /// exhaustively so a newly added key field can't silently be left out.
    pub fn same_modulo_content(&self, other: &Self) -> bool {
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

/// Everything a row's key is made of apart from the row: the state `key` reads. A
/// value rather than a callback, so "a key depends on these and nothing else" is a fact
/// of the types, and a test states the state it runs under in one literal.
#[derive(Clone)]
pub struct KeyBasis {
    pub settings: DiffSettings,
    pub theme: highlight::EmbeddedThemeName,
    pub enabled: bool,
    pub drivers: u64,
    pub languages: u64,
    /// The combined range row's endpoints, hashed (`diff::hash_range_ends`); 0 when the
    /// list holds no range row.
    pub range_content: u64,
}

impl KeyBasis {
    /// The key for a row, as complete as it can be before the diff exists.
    ///
    /// `content` is what pins the row's contents when its oid does not. A real
    /// commit's oid already does, so it stays 0; the range row's endpoints do, and are
    /// known here; only the working-tree rows have to wait for their diff, and
    /// `finalize_diff_key` fills theirs in afterwards. See
    /// `CommitKind::content_hashed_after_diff`.
    pub fn key(&self, oid: git2::Oid) -> DiffCacheKey {
        DiffCacheKey {
            oid,
            settings: self.settings,
            theme: self.theme,
            enabled: self.enabled,
            content: if CommitKind::of(oid) == CommitKind::Range {
                self.range_content
            } else {
                0
            },
            drivers: self.drivers,
            languages: self.languages,
        }
    }
}

/// Finalize a freshly computed diff's cache key. The working-tree rows are the only
/// ones whose `content` could not be filled in when the key was built, so mix a hash of
/// the diff text in here — a working-tree edit then re-keys and can't be served a stale
/// cached diff. A real commit's oid pins its content and the range row's endpoints pin
/// its own (`KeyBasis::key` hashed them already), so both are left alone. The
/// single place the "content only knowable from the diff" rule lives.
pub fn finalize_diff_key(mut key: DiffCacheKey, kind: CommitKind, data: &DiffData) -> DiffCacheKey {
    if kind.content_hashed_after_diff() {
        key.content = hash_diff_content(data);
    }
    key
}

/// Whether `arrived` differs from `current` in the span fields alone — theme, syntax
/// on/off, the grammar map — which decide a diff's colours and nothing about its rows.
/// Such a result is still the diff its key's row shows today, once re-keyed.
///
/// Built by overwriting exactly those fields, so a key field added later counts as
/// diff-shaping until someone shows otherwise — the safe direction.
pub fn spans_alone_moved(arrived: &DiffCacheKey, current: &DiffCacheKey) -> bool {
    DiffCacheKey {
        theme: current.theme,
        enabled: current.enabled,
        languages: current.languages,
        ..arrived.clone()
    } == *current
}

/// `built` — the key a diff was built (or last re-keyed) under — with its SPAN fields
/// (theme, syntax on/off, grammar map) taken from `fresh`, the key the current state
/// would give. Everything the content was built under (settings, drivers, its content
/// hash) stays `built`'s: re-keying the displayed diff from `diff_cache_key` wholesale
/// gave old-settings rows the settings a still-pending toolbar rebuild was for, and
/// that rebuild then looked "already shown" and was dropped. Exhaustive on purpose — a
/// field added to `DiffCacheKey` fails to compile here until it is classified.
pub const fn respan(built: &DiffCacheKey, fresh: &DiffCacheKey) -> DiffCacheKey {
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
pub fn spans_outlived(from: &DiffCacheKey, to: &DiffCacheKey) -> bool {
    from.theme != to.theme || from.enabled != to.enabled || from.languages != to.languages
}
