//! Color themes bundled with the app, on top of the kit's default light and dark.
//!
//! The files are the kit's own theme format, taken from the `themes` folder of the `gpui-kit`
//! repository, and are registered from memory rather than watched from a directory: the kit's
//! directory reload rebuilds the registry from disk and would drop themes registered this way.

use std::path::Path;

use gpui_kit::component::{ThemeMode, ThemeRegistry};
use gpui_kit::{App, SharedString};

/// Every bundled theme file. A file may hold several variants (Catppuccin has four).
const BUNDLED: [&str; 7] = [
    include_str!("../assets/themes/ayu.json"),
    include_str!("../assets/themes/catppuccin.json"),
    include_str!("../assets/themes/everforest.json"),
    include_str!("../assets/themes/flexoki.json"),
    include_str!("../assets/themes/gruvbox.json"),
    include_str!("../assets/themes/solarized.json"),
    include_str!("../assets/themes/tokyonight.json"),
];

/// Adds the bundled themes to the kit's registry. Safe to call again: the registry keeps the first
/// theme of a name.
pub fn register(cx: &mut App) {
    let registry = ThemeRegistry::global_mut(cx);
    for file in BUNDLED {
        // The files are compiled in and checked by a test, so a failure here is a build problem,
        // not something a user can act on.
        let _ = registry.load_themes_from_str(file);
    }
}

/// The themes a user can pick, light ones first, then by name. The kit's two defaults are left
/// out: choosing no theme already means them.
pub fn choices(cx: &App) -> Vec<(SharedString, ThemeMode)> {
    let registry = ThemeRegistry::global(cx);
    let defaults: Vec<&SharedString> = registry
        .default_themes()
        .values()
        .map(|t| &t.name)
        .collect();
    registry
        .sorted_themes()
        .into_iter()
        .filter(|theme| !defaults.contains(&&theme.name))
        .map(|theme| (theme.name.clone(), theme.mode))
        .collect()
}

/// The remembered theme name, or `None` for the kit's defaults. A missing or unreadable file means
/// the default, so a bad file cannot stop the application.
pub fn load(path: &Path) -> Option<SharedString> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str::<Option<String>>(&text)
        .ok()
        .flatten()
        .map(SharedString::from)
}

/// Writes through a temporary file so a crash cannot leave half a choice behind. Callers run this
/// off the UI thread; a failed write only loses the choice for the next run.
pub fn save(path: &Path, name: Option<&str>) {
    let Ok(text) = serde_json::to_string(&name) else {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_choice_round_trips_and_a_bad_file_means_default() {
        let dir = std::env::temp_dir().join(format!("esdeck-themes-{}", std::process::id()));
        let path = dir.join("color_theme.json");
        assert_eq!(load(&path), None, "missing file");
        save(&path, Some("Tokyo Night"));
        assert_eq!(load(&path).as_deref(), Some("Tokyo Night"));
        save(&path, None);
        assert_eq!(load(&path), None);
        std::fs::write(&path, "blue").unwrap();
        assert_eq!(load(&path), None, "unreadable choice");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn every_bundled_file_parses_as_a_theme_set() {
        for file in BUNDLED {
            let set: serde_json::Value = serde_json::from_str(file).unwrap();
            assert!(set["themes"].as_array().is_some_and(|t| !t.is_empty()));
        }
    }
}
