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
/// re-keying install (`PaneLoader::install`).
pub fn spans_outlived(from: &DiffCacheKey, to: &DiffCacheKey) -> bool {
    from.theme != to.theme || from.enabled != to.enabled || from.languages != to.languages
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff;
    use crate::diff::tests::base_settings as ds;
    use crate::diff_cache::DiffCache;
    use crate::tests::oid;

    /// The invariant the range row's synchronous cache hit rests on: the key its worker
    /// caches a result under is the key the UI already built before dispatching. Taking
    /// its `content` from the computed diff would break that — the UI cannot know that
    /// value — which is exactly why the working-tree rows miss on every visit.
    #[test]
    fn finalize_only_re_keys_the_rows_that_had_nothing_else_to_pin_them() {
        use highlight::EmbeddedThemeName as T;
        let data = DiffData::new(
            vec![diff::DiffLine::new("+x", diff::LineKind::Add)],
            Vec::new(),
        );
        let key = |o: git2::Oid, content: u64| DiffCacheKey {
            oid: o,
            settings: ds(),
            theme: T::CatppuccinMocha,
            enabled: true,
            content,
            drivers: 0,
            languages: 0,
        };

        let ends = diff::RangeEnds {
            base: oid(1),
            head: oid(2),
        };
        let pinned = diff::hash_range_ends(ends);
        assert_eq!(
            finalize_diff_key(key(diff::oid_range(), pinned), CommitKind::Range, &data).content,
            pinned,
            "the endpoints already pinned it — finalize must leave the key alone"
        );
        assert_eq!(
            finalize_diff_key(key(oid(3), 0), CommitKind::Real, &data).content,
            0,
            "a real commit's oid pins it"
        );
        assert_ne!(
            finalize_diff_key(
                key(diff::oid_uncommitted(), 0),
                CommitKind::Uncommitted,
                &data
            )
            .content,
            0,
            "nothing but the diff pins a working-tree row"
        );
    }

    /// A diff's span fields follow a reload; what it was BUILT under does not. The
    /// regression: a toolbar toggle had already moved `diff_settings` while its rebuild
    /// was in flight, a theme reload re-keyed the displayed (old-settings) diff with the
    /// NEW settings, and the rebuild then looked "already shown" and was dropped — the
    /// old content stayed on screen under the new settings' key.
    #[test]
    fn respan_moves_only_the_span_fields_of_a_built_diffs_key() {
        use highlight::EmbeddedThemeName as T;
        let built = DiffCacheKey {
            oid: oid(1),
            settings: ds(),
            theme: T::CatppuccinMocha,
            enabled: true,
            content: 5,
            drivers: 6,
            languages: 0,
        };
        let mut now = ds();
        now.context += 1; // the toolbar moved the settings; the rebuild is in flight
        let fresh = DiffCacheKey {
            oid: oid(1),
            settings: now,
            theme: T::CatppuccinLatte,
            enabled: false,
            content: 0,
            drivers: 9,
            languages: 7,
        };
        let respanned = respan(&built, &fresh);
        assert!(respanned.settings == built.settings, "built under, so kept");
        assert_eq!(respanned.drivers, built.drivers, "built under, so kept");
        assert_eq!(respanned.content, built.content, "its content, so kept");
        assert_eq!(respanned.oid, built.oid);
        assert_eq!(respanned.theme, T::CatppuccinLatte, "span field follows");
        assert!(!respanned.enabled, "span field follows");
        assert_eq!(respanned.languages, 7, "span field follows");
    }

    #[test]
    fn only_a_key_moved_by_span_settings_alone_is_rekeyed_for_an_adopted_wait() {
        use highlight::EmbeddedThemeName as T;
        let current = DiffCacheKey {
            oid: oid(1),
            settings: ds(),
            theme: T::CatppuccinMocha,
            enabled: true,
            content: 0,
            drivers: 0,
            languages: 0,
        };
        let moved = |f: fn(&mut DiffCacheKey)| {
            let mut k = current.clone();
            f(&mut k);
            k
        };
        assert!(spans_alone_moved(&current, &current));
        assert!(spans_alone_moved(
            &moved(|k| k.theme = T::CatppuccinLatte),
            &current
        ));
        assert!(spans_alone_moved(&moved(|k| k.enabled = false), &current));
        assert!(spans_alone_moved(&moved(|k| k.languages = 7), &current));
        assert!(!spans_alone_moved(
            &moved(|k| k.settings.context += 1),
            &current
        ));
        assert!(!spans_alone_moved(&moved(|k| k.drivers = 7), &current));
        assert!(!spans_alone_moved(&moved(|k| k.content = 7), &current));
        assert!(!spans_alone_moved(&moved(|k| k.oid = oid(2)), &current));

        // Which re-keys blank the arriving spans: the foreground drain's rule, shared.
        assert!(spans_outlived(
            &moved(|k| k.theme = T::CatppuccinLatte),
            &current
        ));
        assert!(spans_outlived(&moved(|k| k.enabled = false), &current));
        // A grammar-map change alone: spans tokenized with the old grammar are wrong.
        assert!(spans_outlived(&moved(|k| k.languages = 7), &current));
        assert!(!spans_outlived(&current, &current));
    }

    #[test]
    fn diff_cache_key_includes_theme_enabled_show_stats_and_content() {
        use highlight::EmbeddedThemeName as T;
        let key = |theme: T, enabled: bool, show_stats: bool, content: u64| DiffCacheKey {
            oid: git2::Oid::ZERO_SHA1,
            settings: DiffSettings { show_stats, ..ds() },
            theme,
            enabled,
            content,
            drivers: 0,
            languages: 0,
        };
        let dark = T::CatppuccinMocha;
        let mut c: DiffCache<DiffCacheKey, u32> = DiffCache::new(100);
        assert_eq!(c.insert(key(dark, true, true, 0), 1, 1), [] as [u32; 0]);
        assert_eq!(
            c.remove(&key(T::CatppuccinLatte, true, true, 0)),
            None,
            "different theme ⇒ miss"
        );
        assert_eq!(
            c.remove(&key(dark, false, true, 0)),
            None,
            "different enabled ⇒ miss"
        );
        assert_eq!(
            c.remove(&key(dark, true, false, 0)),
            None,
            "different show_stats ⇒ miss"
        );
        // content distinguishes virtual diffs whose working-tree content changed.
        assert_eq!(
            c.remove(&key(dark, true, true, 7)),
            None,
            "different content ⇒ miss"
        );
        assert_eq!(
            c.remove(&key(dark, true, true, 0)),
            Some(1),
            "same key ⇒ hit"
        );
    }

    /// An edited `diff.<name>.textconv` replaces a driven file's whole body without
    /// moving the oid or any setting, so the driver fingerprint has to be in the key.
    ///
    /// Three things rest on it, and none of them is an eviction sweep: a warm still
    /// running under the pre-edit map now MISSES instead of landing back in the cache
    /// the edit just cleared, `load_selected_diff` rebuilds the pane the reader is
    /// looking at instead of early-returning on an identical key, and
    /// the install puts that rebuild on screen instead of keeping the old copy.
    /// The grammar map decides which syntax a file is tokenized with, so an edited
    /// `[diff.languages]` changes a cached diff's SPANS without moving its oid or any
    /// `DiffSettings` field. In the key it simply misses.
    ///
    /// This replaced a `span_gen` epoch stamped on every warm job and threaded through
    /// the pool's whole protocol. Without the field, a warm dispatched under the old
    /// map comes back passing `key_is_current`, is cached carrying plain-text spans,
    /// and is then skipped by every later dispatch via `diff_cache.contains` — flat for
    /// the rest of the session.
    #[test]
    fn diff_cache_key_includes_the_language_map() {
        let key = |languages: u64| DiffCacheKey {
            oid: git2::Oid::ZERO_SHA1,
            settings: ds(),
            theme: highlight::DEFAULT_THEME,
            enabled: true,
            content: 0,
            drivers: 0,
            languages,
        };
        let mut c: DiffCache<DiffCacheKey, u32> = DiffCache::new(100);
        assert_eq!(c.insert(key(0), 1, 1), [] as [u32; 0]);
        assert_eq!(c.remove(&key(7)), None, "different language map ⇒ miss");
        assert_eq!(c.remove(&key(0)), Some(1), "same key ⇒ hit");
        assert!(
            !key(0).same_modulo_content(&key(7)),
            "and it is row identity, not a content hash: the virtual rows' eviction \
             sweep must not treat two grammar maps as one row"
        );
    }

    #[test]
    fn diff_cache_key_includes_the_driver_fingerprint() {
        let key = |drivers: u64| DiffCacheKey {
            oid: git2::Oid::ZERO_SHA1,
            settings: ds(),
            theme: highlight::DEFAULT_THEME,
            enabled: true,
            content: 0,
            drivers,
            languages: 0,
        };
        let mut c: DiffCache<DiffCacheKey, u32> = DiffCache::new(100);
        assert_eq!(c.insert(key(0), 1, 1), [] as [u32; 0]);
        assert_eq!(c.remove(&key(7)), None, "different drivers ⇒ miss");
        assert_eq!(c.remove(&key(0)), Some(1), "same key ⇒ hit");
        assert!(
            !key(0).same_modulo_content(&key(7)),
            "and it is row identity, not a content hash: the virtual rows' eviction \
             sweep must not treat two driver maps as one row"
        );
    }

    #[test]
    fn diff_cache_key_includes_detect_toggles() {
        let key = |detect_renames: bool, detect_copies: bool| DiffCacheKey {
            oid: git2::Oid::ZERO_SHA1,
            settings: DiffSettings {
                show_stats: true,
                detect_renames,
                detect_copies,
                ..ds()
            },
            theme: highlight::DEFAULT_THEME,
            enabled: true,
            content: 0,
            drivers: 0,
            languages: 0,
        };
        let mut c: DiffCache<DiffCacheKey, u32> = DiffCache::new(100);
        assert_eq!(c.insert(key(false, false), 1, 1), [] as [u32; 0]);
        assert_eq!(
            c.remove(&key(true, false)),
            None,
            "different detect_renames ⇒ miss"
        );
        assert_eq!(
            c.remove(&key(false, true)),
            None,
            "different detect_copies ⇒ miss"
        );
        assert_eq!(c.remove(&key(false, false)), Some(1), "same key ⇒ hit");
    }
}
