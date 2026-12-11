//! What a config file MEANS to the running app, and what changed between two of them.
//!
//! `config.rs` is the TOML layer: sections as written. This module turns a parsed
//! `Config` into the values the app actually holds ([`ConfigSettings::of`]) — the span
//! settings, the diff settings merged with what the toolbar owns, the commit-list
//! column, the file layout, the store threshold and the fonts — and is the ONE place
//! that does it, for startup and for every reload. A reload is then [`plan`]: the same
//! derivation applied to the config last applied and the one just saved, compared
//! field by field into a [`Reload`] that names only what moved. Carrying a plan out is
//! the app's (`GitkApp::apply_reload`); nothing here touches it.
//!
//! Pure: no egui context, no logging. Warnings come back as text for the caller to log.

use std::time::Duration;

use crate::config::{self, CommitListSection, FileListLayout, Fonts, FontsSection};
use crate::diff::DiffSettings;
use crate::highlight;
use crate::{SpanSettings, ToolbarDiffSettings};

/// What the fonts are built from: the role map (sizes and families, from `[text]`) and
/// the faces (`[fonts]`, what `config::build_fonts` reads). One value, because either
/// half moving means the same thing to the app — new glyphs or new metrics, so the
/// font definitions are rebuilt and every cached galley dropped.
#[derive(Clone, PartialEq)]
pub struct FontSettings {
    pub roles: Fonts,
    pub faces: FontsSection,
}

/// Where a warning came from, so a reload raises it only on the save that changed its
/// source — a misspelt theme warns when it is written, not on every save after.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Source {
    Theme,
    Bands,
}

/// A config value that did not take effect as written.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Warning {
    source: Source,
    pub text: String,
}

/// A config, read into the values the app holds.
#[derive(Clone, PartialEq)]
pub struct ConfigSettings {
    pub fonts: FontSettings,
    pub spans: SpanSettings,
    /// The config's own fields merged with the toolbar's (`config_diff_settings`).
    pub diff: DiffSettings,
    pub commit_list: CommitListSection,
    pub file_list: FileListLayout,
    /// `[cache] min_build_ms`.
    pub min_build: Duration,
    /// Every value that did not take effect as written. Startup reports all of them;
    /// a reload, those whose source it changed (`plan`).
    pub warnings: Vec<Warning>,
}

impl ConfigSettings {
    /// Read `cfg` into the values the app holds, with the toolbar's settings for the
    /// `DiffSettings` fields config has no key for.
    ///
    /// The theme and the bands are resolved here at the boundary, so everything
    /// downstream — the palette, the prewarm, the cache keys — carries values already
    /// known to be valid, whether or not syntax highlighting is on.
    pub fn of(cfg: &config::Config, toolbar: ToolbarDiffSettings) -> Self {
        let mut warnings = Vec::new();
        let (theme, theme_warning) = highlight::resolve_theme(cfg.diff.theme.as_deref());
        warnings.extend(theme_warning.map(|text| Warning {
            source: Source::Theme,
            text,
        }));
        let (diff_bg, band_warnings) = config::resolve_diff_bg(&cfg.diff.bands);
        warnings.extend(band_warnings.into_iter().map(|text| Warning {
            source: Source::Bands,
            text,
        }));
        Self {
            fonts: FontSettings {
                roles: Fonts::from_config(cfg),
                faces: cfg.fonts.clone(),
            },
            spans: SpanSettings {
                enabled: cfg.diff.syntax,
                theme,
                diff_bg,
                languages: cfg.diff.languages.clone(),
            },
            diff: config_diff_settings(&cfg.diff, toolbar),
            commit_list: cfg.commit_list,
            file_list: cfg.diff.file_list,
            min_build: Duration::from_millis(cfg.cache.min_build_ms),
            warnings,
        }
    }
}

/// What a reload changes: each field `Some` only when the value it carries differs from
/// what the config last applied meant. An unchanged save is `Reload::default()`.
#[derive(Default)]
pub struct Reload {
    pub fonts: Option<FontSettings>,
    pub spans: Option<SpanSettings>,
    pub diff: Option<DiffSettings>,
    pub commit_list: Option<CommitListSection>,
    pub file_list: Option<FileListLayout>,
    pub min_build: Option<Duration>,
    /// The new config's warnings whose source this save changed.
    pub warnings: Vec<String>,
}

/// What moving from `old` (the config last applied) to `new` (the one just saved)
/// changes, with the toolbar as it stands now.
///
/// Compared on what each config MEANS, not on its text — so a theme name that does not
/// resolve compares equal to the default it falls back to, and reformatting a section
/// changes nothing. The toolbar is the same on both sides, which is what keeps every
/// toolbar-owned `DiffSettings` field out of the comparison: config has no key for
/// them, so a reload can never move one.
///
/// A warning is raised when its source key changed, not when the value it resolved to
/// did: typing a misspelt theme over the default resolves to the default again, and
/// that save is exactly the one that must say so.
pub fn plan(old: &config::Config, new: &config::Config, toolbar: ToolbarDiffSettings) -> Reload {
    let was = ConfigSettings::of(old, toolbar);
    let now = ConfigSettings::of(new, toolbar);
    let moved = |source: Source| match source {
        Source::Theme => old.diff.theme != new.diff.theme,
        Source::Bands => old.diff.bands != new.diff.bands,
    };
    Reload {
        warnings: now
            .warnings
            .iter()
            .filter(|w| moved(w.source))
            .map(|w| w.text.clone())
            .collect(),
        fonts: changed(&was.fonts, now.fonts),
        spans: changed(&was.spans, now.spans),
        diff: changed(&was.diff, now.diff),
        commit_list: changed(&was.commit_list, now.commit_list),
        file_list: changed(&was.file_list, now.file_list),
        min_build: changed(&was.min_build, now.min_build),
    }
}

fn changed<T: PartialEq>(was: &T, now: T) -> Option<T> {
    (*was != now).then_some(now)
}

/// The `DiffSettings` a config yields: its own fields, plus the toolbar's.
///
/// Toolbar-owned fields are set while reading a diff, persisted across runs, and never
/// overwritten by a config reload — there is no key to overwrite them with. Listing
/// every field in one literal is what makes a new `DiffSettings` field choose a side
/// to compile.
pub const fn config_diff_settings(
    diff: &config::DiffSection,
    toolbar: ToolbarDiffSettings,
) -> DiffSettings {
    DiffSettings {
        context: toolbar.context,
        ignore_ws: toolbar.ignore_ws,
        ignore_blank_lines: toolbar.ignore_blank_lines,
        detect_renames: toolbar.detect_renames,
        detect_copies: toolbar.detect_copies,
        hide_deleted: toolbar.hide_deleted,
        // Config-owned: no toolbar control, so config is the only source.
        show_stats: diff.show_stats,
        textconv: diff.textconv,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn parse(text: &str) -> Config {
        toml::from_str(text).unwrap_or_else(|e| panic!("{text}: {e}"))
    }

    fn toolbar() -> ToolbarDiffSettings {
        ToolbarDiffSettings::load(None)
    }

    /// The fields a plan sets, by name.
    fn moved(r: &Reload) -> Vec<&'static str> {
        [
            ("fonts", r.fonts.is_some()),
            ("spans", r.spans.is_some()),
            ("diff", r.diff.is_some()),
            ("commit_list", r.commit_list.is_some()),
            ("file_list", r.file_list.is_some()),
            ("min_build", r.min_build.is_some()),
        ]
        .into_iter()
        .filter_map(|(name, set)| set.then_some(name))
        .collect()
    }

    /// Every field a plan sets carries what the new config means.
    fn carries(r: &Reload, now: &ConfigSettings) -> bool {
        r.fonts.as_ref().is_none_or(|v| *v == now.fonts)
            && r.spans.as_ref().is_none_or(|v| *v == now.spans)
            && r.diff.is_none_or(|v| v == now.diff)
            && r.commit_list.is_none_or(|v| v == now.commit_list)
            && r.file_list.is_none_or(|v| v == now.file_list)
            && r.min_build.is_none_or(|v| v == now.min_build)
    }

    /// One key changed from the defaults moves exactly the one field that key feeds,
    /// to the value the new config means, and warns about nothing.
    #[test]
    fn each_key_moves_exactly_its_own_field() {
        let rows = [
            ("[fonts]\nmonospace = \"Some Mono\"", "fonts"),
            ("[fonts]\nproportional = \"Some Sans\"", "fonts"),
            ("[fonts]\nmonospace_path = \"/x.ttf\"", "fonts"),
            ("[fonts]\nproportional_path = \"/y.ttf\"", "fonts"),
            ("[text]\ndiff = { size = 20 }", "fonts"),
            ("[text]\nui = { font = \"proportional\" }", "fonts"),
            ("[diff]\ntheme = \"dracula\"", "spans"),
            ("[diff]\nsyntax = false", "spans"),
            ("[diff.bands]\nsource = \"theme\"", "spans"),
            ("[diff.bands]\nadded = \"#0a300a\"", "spans"),
            ("[diff.languages]\noml = \"xml\"", "spans"),
            ("[diff]\nshow_stats = false", "diff"),
            ("[diff]\ntextconv = false", "diff"),
            ("[diff]\nfile_list = \"full\"", "file_list"),
            ("[commit_list]\nfile_count = false", "commit_list"),
            ("[commit_list]\nline_count = false", "commit_list"),
            ("[commit_list]\nauthor_chars = 31", "commit_list"),
            ("[commit_list]\ndate = \"relative\"", "commit_list"),
            ("[cache]\nmin_build_ms = 123457", "min_build"),
        ];
        for (text, field) in rows {
            let new = parse(text);
            let r = plan(&Config::default(), &new, toolbar());
            assert_eq!(moved(&r), [field], "{text}");
            assert!(carries(&r, &ConfigSettings::of(&new, toolbar())), "{text}");
            assert_eq!(r.warnings, [] as [String; 0], "{text}");
            // And back again.
            let back = plan(&new, &Config::default(), toolbar());
            assert_eq!(moved(&back), [field], "{text}, reverted");
        }
    }

    /// A save that changes nothing plans nothing — reformatted, or spelling out a
    /// default — and a value that does not take effect is not re-reported.
    #[test]
    fn a_save_that_means_the_same_plans_nothing() {
        let base = "[diff]\ntheme = \"no-such-theme\"\nshow_stats = false\n\
                    [commit_list]\nauthor_chars = 31\n";
        let same = [
            base,
            "[commit_list]\nauthor_chars=31\n[diff]\nshow_stats=false\ntheme=\"no-such-theme\"",
        ];
        for text in same {
            let r = plan(&parse(base), &parse(text), toolbar());
            assert_eq!(moved(&r), [] as [&str; 0], "{text}");
            assert_eq!(r.warnings, [] as [String; 0], "{text}");
        }
        let defaults = "[diff]\ntheme = \"catppuccin-mocha\"\nsyntax = true\n\
                        [text]\ndiff = { size = 13 }\n";
        let r = plan(&Config::default(), &parse(defaults), toolbar());
        assert_eq!(moved(&r), [] as [&str; 0], "spelt-out defaults");
    }

    /// The toolbar's `DiffSettings` fields come from the toolbar on both sides: no
    /// config change moves one, and a diff change carries the toolbar's as they stand.
    #[test]
    fn toolbar_owned_settings_are_never_the_configs() {
        let tb = ToolbarDiffSettings {
            context: 9,
            ignore_ws: true,
            ignore_blank_lines: true,
            detect_renames: false,
            detect_copies: true,
            hide_deleted: true,
        };
        let r = plan(&Config::default(), &parse("[diff]\nshow_stats = false"), tb);
        let d = r.diff.expect("show_stats moved");
        assert!(!d.show_stats);
        assert_eq!(
            (d.context, d.ignore_ws, d.ignore_blank_lines),
            (9, true, true)
        );
        assert_eq!(
            (d.detect_renames, d.detect_copies, d.hide_deleted),
            (false, true, true)
        );
        let r = plan(&Config::default(), &Config::default(), tb);
        assert!(r.diff.is_none(), "a non-default toolbar is not a change");
    }

    /// A misspelt theme warns on the save that wrote it — even though it resolves to
    /// the default the old config already meant — and not on the saves after it.
    /// Startup, which has no earlier config, reports it too.
    #[test]
    fn a_warning_is_raised_by_the_save_that_changed_its_source() {
        let typo = parse("[diff]\ntheme = \"no-such-theme\"");
        assert_eq!(ConfigSettings::of(&typo, toolbar()).warnings.len(), 1);

        let r = plan(&Config::default(), &typo, toolbar());
        assert_eq!(r.warnings.len(), 1, "the save that wrote it");
        assert!(r.spans.is_none(), "it means the default it falls back to");

        let later = parse("[diff]\ntheme = \"no-such-theme\"\nshow_stats = false");
        let r = plan(&typo, &later, toolbar());
        assert_eq!(r.warnings, [] as [String; 0], "an unrelated save after it");

        let bands = parse("[diff]\ntheme = \"no-such-theme\"\n[diff.bands]\nadded = \"nope\"");
        let r = plan(&typo, &bands, toolbar());
        assert_eq!(
            r.warnings.len(),
            1,
            "only the band warning: {:?}",
            r.warnings
        );
        assert!(r.warnings[0].contains("nope"), "{:?}", r.warnings);
    }
}
