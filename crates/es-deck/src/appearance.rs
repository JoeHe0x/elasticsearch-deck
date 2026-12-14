//! The window appearance: light, dark, or whatever the system uses. The choice is remembered in
//! `appearance.json` next to the other config files.

use std::path::Path;
use std::sync::Arc;

use gpui_kit::component::highlighter::ThemeStyle;
use gpui_kit::component::scroll::ScrollbarMode;
use gpui_kit::component::{Theme, ThemeMode, ThemeRegistry};
use gpui_kit::{App, Hsla, SharedString, Window, px, rgb};
use serde::{Deserialize, Serialize};

use crate::fonts;
use crate::surface::Surfaces;

/// What the user chose. `System` follows the OS now and whenever it changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Pref {
    #[default]
    System,
    Light,
    Dark,
}

impl Pref {
    /// The value the choice is stored and offered under, in the file and in Settings.
    pub fn key(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    /// The choice `key` names, or `None` for anything else.
    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "system" => Some(Self::System),
            "light" => Some(Self::Light),
            "dark" => Some(Self::Dark),
            _ => None,
        }
    }

    /// A missing or unreadable file leaves the default; the file holds only this one choice, so a
    /// failed read must not stop the application.
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    /// Writes through a temporary file so a crash cannot leave half a choice behind. Callers run
    /// this off the UI thread; a failed write only loses the choice for the next run.
    pub fn save(self, path: &Path) {
        let Ok(text) = serde_json::to_string(&self) else {
            return;
        };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

/// Applies `pref` and the bundled color theme `color` (the kit's default when `None` or unknown),
/// then the look the rest of the app expects: the bundled fonts, the radii the kit resets on every
/// theme load, the island surfaces, and scrollbars that show a long response has more.
///
/// A named theme carries its own mode, so it wins over `pref`. Its text color, chart hues and
/// punctuation are the theme author's choices, so only the default theme gets the app's own.
pub fn apply(pref: Pref, color: Option<&SharedString>, window: Option<&mut Window>, cx: &mut App) {
    let named = color.and_then(|name| ThemeRegistry::global(cx).themes().get(name).cloned());
    let custom = named.is_some();
    match named {
        Some(config) => Theme::update(cx, |theme| theme.apply_config(&config)),
        None => {
            match pref {
                Pref::System => Theme::sync_system_appearance(window, cx),
                Pref::Light => Theme::change(ThemeMode::Light, window, cx),
                Pref::Dark => Theme::change(ThemeMode::Dark, window, cx),
            }
            // `change` keeps whichever theme the mode slot holds, so a theme chosen earlier would
            // survive being unchosen; put the kit's default back in the slot in use.
            let registry = ThemeRegistry::global(cx);
            let default = if Theme::global(cx).is_dark() {
                registry.default_dark_theme().clone()
            } else {
                registry.default_light_theme().clone()
            };
            Theme::update(cx, |theme| theme.apply_config(&default));
        }
    }
    Theme::set_scrollbar_mode(ScrollbarMode::Always, cx);
    let families = fonts::families(cx);
    Theme::update(cx, |theme| {
        if let Some((sans, mono)) = families {
            theme.font_family = sans;
            theme.mono_font_family = mono;
        }
        // Controls use the small radius; islands and dialogs use the large one. Sharing a single
        // 8px radius made a row, a tab and a whole panel read as the same kind of object.
        theme.radius = px(6.0);
        theme.radius_lg = px(10.0);
        let surfaces = Surfaces::new(theme);
        let dark = theme.is_dark();
        // The kit's chart_1..5 are five lightness steps of the same blue, so a band of metrics
        // reads as one colour. Point them at the first five metric hues; the latency charts ask
        // `chart_tone` for their own two.
        if !custom {
            theme.chart_1 = chart_tone(0, dark);
            theme.chart_2 = chart_tone(1, dark);
            theme.chart_3 = chart_tone(2, dark);
            theme.chart_4 = chart_tone(3, dark);
            theme.chart_5 = chart_tone(4, dark);
        }
        // The kit's primary text is neutral-50 / neutral-950: nearly pure white or black. At that
        // contrast every row, cell and key is equally loud and strokes bloom against the ground,
        // so nothing leads. One step softer, with `muted_foreground` below it, gives the tiers.
        if !custom {
            theme.foreground = rgb(if dark { TEXT_DARK } else { TEXT_LIGHT }).into();
        }
        // The kit's default row line and stripe are indistinguishable from the panel (measured:
        // the same RGB), so rows were separated by padding alone.
        theme.tokens.table_row_border = theme.foreground.opacity(0.08).into();
        theme.tokens.table_even = theme.foreground.opacity(0.025).into();
        // The kit paints the title bar, status bar, table and popovers from these tokens. Point
        // them at the same surfaces the hand-built islands use, or the chrome drifts from the
        // cards it sits next to.
        theme.tokens.title_bar = surfaces.ground.into();
        theme.tokens.status_bar = surfaces.ground.into();
        theme.tokens.status_bar_border = surfaces.ground.into();
        theme.tokens.table = surfaces.panel.into();
        theme.tokens.table_head = surfaces.header.into();
        theme.tokens.table_head_foreground = theme.muted_foreground.into();
        theme.tokens.popover = surfaces.elevated.into();
        // The kit paints a list row's hover and selection itself. Point both at the island tones
        // so a selected tree row is one fill rather than the kit's blue plus the tree's own.
        theme.list_active = surfaces.selected;
        theme.list_hover = surfaces.hover;
        theme.tokens.list_active = surfaces.selected.into();
        theme.tokens.list_hover = surfaces.hover.into();
        // The editor paints its own background from the highlight theme. If it keeps the theme
        // background, the editor becomes a dark well inside a lighter panel instead of sharing
        // the panel's surface.
        let highlight = Arc::make_mut(&mut theme.highlight_theme);
        highlight.style.editor_background = Some(surfaces.panel);
        highlight.style.editor_gutter_background = Some(surfaces.panel);
        highlight.style.editor_active_line = Some(surfaces.header);
        // Braces, colons and commas are structure, not content. At full text brightness they
        // compete with the keys and values the highlight colors are meant to lead with.
        if let Some(style) = punctuation_style(dark).filter(|_| !custom) {
            let syntax = &mut highlight.style.syntax;
            syntax.punctuation = Some(style);
            syntax.punctuation_bracket = Some(style);
            syntax.punctuation_delimiter = Some(style);
        }
        theme.mono_font_size = px(MONO_SIZE);
    });
}

/// Primary text in dark mode: neutral-200. The kit's neutral-50 is nearly pure white.
pub(crate) const TEXT_DARK: u32 = 0xE5E5E5;
/// Primary text in light mode: neutral-800. The kit's neutral-950 is nearly pure black.
pub(crate) const TEXT_LIGHT: u32 = 0x262626;
/// One hue per chart series, in `ChartKind` order: CPU, heap, disk, indexing, search, indexing
/// latency, search latency. The kit's chart palette is one blue at five lightnesses, which makes
/// a row of metrics look like one series. These stay apart in hue so the dot, the line and the
/// fill name the same metric at a glance, and no two chart lines share a colour.
const CHART_LIGHT: [u32; 7] = [
    0x2563EB, 0x7C3AED, 0xCA8A04, 0x16A34A, 0xA21CAF, 0x0F766E, 0x65A30D,
];
/// The same seven hues one step lighter, for contrast against the dark panel.
const CHART_DARK: [u32; 7] = [
    0x60A5FA, 0xA78BFA, 0xFACC15, 0x4ADE80, 0xE879F9, 0x2DD4BF, 0xA3E635,
];

/// The colour of chart series `index`, one of the seven hues in [`CHART_LIGHT`].
///
/// Charts outside the monitoring page read the first five from the theme's `chart_1..chart_5`;
/// the two latency series come from the same palette but have no theme slot of their own.
pub(crate) fn chart_tone(index: usize, dark: bool) -> Hsla {
    let palette = if dark { CHART_DARK } else { CHART_LIGHT };
    rgb(palette[index]).into()
}
/// Editor punctuation. Quieter than the keys and values, but still text: each is at least 4.5:1
/// on the lightest (dark) or darkest (light) ground it sits on. One value cannot do both; a grey
/// bright enough on near-black is too pale on white.
const PUNCTUATION_DARK: u32 = 0x929292;
const PUNCTUATION_LIGHT: u32 = 0x6B6B6B;
/// Code size. Geist Mono's advance is wider than Consolas's, so the kit's 13px reads loose.
const MONO_SIZE: f32 = 12.5;

/// The kit keeps a syntax style's fields private; its theme files are the supported way to build
/// one, so this goes through the same deserializer.
fn punctuation_style(dark: bool) -> Option<ThemeStyle> {
    let hex = if dark {
        PUNCTUATION_DARK
    } else {
        PUNCTUATION_LIGHT
    };
    serde_json::from_value(serde_json::json!({ "color": format!("#{hex:06X}") })).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("esdeck-appearance-{}", std::process::id()))
    }

    #[test]
    fn the_choice_round_trips_and_a_bad_file_means_system() {
        let dir = dir();
        let path = dir.join("appearance.json");
        assert_eq!(Pref::load(&path), Pref::System, "missing file");
        for pref in [Pref::Light, Pref::Dark, Pref::System] {
            pref.save(&path);
            assert_eq!(Pref::load(&path), pref);
        }
        std::fs::write(&path, "blue").unwrap();
        assert_eq!(Pref::load(&path), Pref::System, "unreadable choice");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The style is built by deserializing a color string; a format the kit stops accepting would
    /// silently leave punctuation at full brightness.
    #[test]
    fn the_punctuation_style_builds() {
        assert!(punctuation_style(true).is_some());
        assert!(punctuation_style(false).is_some());
    }

    /// Punctuation is dimmed on purpose, but not below AA: it is still read to find a bracket.
    #[test]
    fn punctuation_stays_readable_in_both_modes() {
        use crate::paint::{DARK_LIGHTEST_GROUND, LIGHT_DARKEST_GROUND, contrast};
        let dark = contrast(PUNCTUATION_DARK, DARK_LIGHTEST_GROUND);
        let light = contrast(PUNCTUATION_LIGHT, LIGHT_DARKEST_GROUND);
        assert!(dark >= 4.5, "dark punctuation is {dark:.2}:1");
        assert!(light >= 4.5, "light punctuation is {light:.2}:1");
    }

    /// The kit's palette is one blue at five lightnesses; each metric must instead read as its
    /// own hue. Compare hue angles rather than raw values so five shades of blue fail.
    #[test]
    fn each_metric_series_has_its_own_hue() {
        fn hue(color: u32) -> f32 {
            let [r, g, b] = [(color >> 16) & 0xFF, (color >> 8) & 0xFF, color & 0xFF]
                .map(|channel| channel as f32 / 255.);
            let max = r.max(g).max(b);
            let min = r.min(g).min(b);
            let span = max - min;
            if span == 0. {
                return 0.;
            }
            let turn = if max == r {
                (g - b) / span
            } else if max == g {
                (b - r) / span + 2.
            } else {
                (r - g) / span + 4.
            };
            (turn * 60. + 360.) % 360.
        }

        for palette in [CHART_LIGHT, CHART_DARK] {
            for (ix, a) in palette.iter().enumerate() {
                for b in &palette[ix + 1..] {
                    let apart = (hue(*a) - hue(*b)).abs();
                    let apart = apart.min(360. - apart);
                    assert!(
                        apart >= 30.,
                        "{a:06X} and {b:06X} are only {apart:.0}° apart"
                    );
                }
            }
        }
    }

    #[test]
    fn the_settings_key_round_trips() {
        for pref in [Pref::System, Pref::Light, Pref::Dark] {
            assert_eq!(Pref::from_key(pref.key()), Some(pref));
        }
        assert_eq!(Pref::from_key("blue"), None);
    }
}
