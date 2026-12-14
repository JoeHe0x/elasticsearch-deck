//! The interface language. The choice is remembered in `language.json` next to the other config
//! files.
//!
//! The translations themselves live in `locales/ui.yml`; this module only decides which locale
//! rust-i18n uses. Switching is global and GPUI does not track it, so callers must redraw the
//! windows and rebuild any menu text they cached.

use std::path::Path;

use serde::{Deserialize, Serialize};

/// What the user chose. English is the default so an unreadable file leaves the shipped language.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Language {
    #[default]
    #[serde(rename = "en")]
    English,
    #[serde(rename = "zh-CN")]
    Chinese,
}

impl Language {
    /// The value the choice is stored and offered under, in the file and in Settings.
    pub fn key(self) -> &'static str {
        match self {
            Self::English => "en",
            Self::Chinese => "zh-CN",
        }
    }

    /// The choice `key` names, or `None` for anything else.
    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "en" => Some(Self::English),
            "zh-CN" => Some(Self::Chinese),
            _ => None,
        }
    }

    /// How the choice reads to the user. A language is named in its own language, so this is not
    /// translated.
    pub fn label(self) -> &'static str {
        match self {
            Self::English => "English",
            Self::Chinese => "简体中文",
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

    /// Makes `self` the locale the component strings and this crate's `t!` calls use.
    pub fn apply(self) {
        gpui_kit::component::set_locale(self.key());
    }
}

#[cfg(test)]
mod tests {
    use rust_i18n::t;

    use super::*;

    fn dir() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("esdeck-language-{}", std::process::id()))
    }

    #[test]
    fn the_choice_round_trips_and_a_bad_file_means_english() {
        let dir = dir();
        let path = dir.join("language.json");
        assert_eq!(Language::load(&path), Language::English, "missing file");
        for language in [Language::English, Language::Chinese] {
            language.save(&path);
            assert_eq!(Language::load(&path), language);
        }
        std::fs::write(&path, "\"fr\"").unwrap();
        assert_eq!(Language::load(&path), Language::English, "unknown choice");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_settings_key_round_trips() {
        for language in [Language::English, Language::Chinese] {
            assert_eq!(Language::from_key(language.key()), Some(language));
        }
        assert_eq!(Language::from_key("fr"), None);
    }

    /// The locale file is compiled into the binary; a missing or misspelled key would otherwise
    /// fall back silently to English, including in the language picker itself.
    #[test]
    fn the_skeleton_keys_exist_in_both_languages() {
        assert_eq!(&*t!("app.settings.title", locale = "en"), "Settings");
        assert_eq!(&*t!("app.settings.title", locale = "zh-CN"), "设置");
        assert_eq!(&*t!("app.settings.language", locale = "zh-CN"), "语言");
        assert_eq!(&*t!("app.menu.file", locale = "zh-CN"), "文件");
        assert_eq!(
            &*t!("app.menu.about", locale = "zh-CN", app = "es-deck"),
            "关于 es-deck"
        );
    }
}
