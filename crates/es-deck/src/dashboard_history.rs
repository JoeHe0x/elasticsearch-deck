//! Settings for the Dashboard's local history. The file holds only whether saving is on and how
//! long samples are kept; the samples themselves live in the application data directory and are
//! managed by [`es_client::monitoring_history`].

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use es_client::monitoring_history::DEFAULT_RETENTION_DAYS;
use gpui_kit::SharedString;
use rust_i18n::t;

/// The retention choices offered by the History view, in days.
pub const RETENTIONS: [u64; 5] = [1, 3, 7, 14, 30];

/// Whether to keep samples, and for how long. Local only: this never leaves the computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub enabled: bool,
    pub retention_days: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: true,
            retention_days: DEFAULT_RETENTION_DAYS,
        }
    }
}

impl Config {
    /// A missing or unreadable file falls back to the defaults; history is an extra, not a
    /// prerequisite for the Dashboard.
    pub fn load(path: &Path) -> Self {
        let mut config = std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<Self>(&text).ok())
            .unwrap_or_default();
        // A hand-edited zero would delete every sample on the next prune.
        if !RETENTIONS.contains(&config.retention_days) {
            config.retention_days = DEFAULT_RETENTION_DAYS;
        }
        config
    }

    /// Writes through a temporary file so a crash cannot leave half a config behind.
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

    pub fn retention(self) -> Duration {
        Duration::from_secs(self.retention_days * 86_400)
    }
}

/// Where the history settings and samples live. The samples go under the application data
/// directory, not the config directory: they are data, and can grow to tens of megabytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    pub config: PathBuf,
    pub samples: PathBuf,
}

impl Paths {
    /// The per-user locations, or `None` when the platform does not report them. Tests run with
    /// no paths, so a headless run never touches the real history.
    pub fn platform() -> Option<Self> {
        if cfg!(test) {
            return None;
        }
        Some(Self {
            config: dirs::config_dir()?
                .join("elasticsearch-deck")
                .join("dashboard.json"),
            // Local rather than roaming data: a week of samples can reach tens of megabytes and
            // has no reason to follow a roaming profile between machines.
            samples: dirs::data_local_dir()?
                .join("elasticsearch-deck")
                .join("monitoring-history.jsonl"),
        })
    }
}

/// The span a History view shows. The widest option is bounded by the default retention; a shorter
/// retention shows whatever is left.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Range {
    Hour,
    SixHours,
    #[default]
    Day,
    SevenDays,
}

impl Range {
    pub const ALL: [Self; 4] = [Self::Hour, Self::SixHours, Self::Day, Self::SevenDays];

    pub fn key(self) -> &'static str {
        match self {
            Self::Hour => "1h",
            Self::SixHours => "6h",
            Self::Day => "24h",
            Self::SevenDays => "7d",
        }
    }

    pub fn label(self) -> SharedString {
        match self {
            Self::Hour => t!("app.history.last_hour").into(),
            Self::SixHours => t!("app.history.last_six_hours").into(),
            Self::Day => t!("app.history.last_day").into(),
            Self::SevenDays => t!("app.history.last_week").into(),
        }
    }

    pub fn short(self) -> &'static str {
        match self {
            Self::Hour => "1h",
            Self::SixHours => "6h",
            Self::Day => "24h",
            Self::SevenDays => "7d",
        }
    }

    pub fn duration(self) -> Duration {
        match self {
            Self::Hour => Duration::from_secs(3_600),
            Self::SixHours => Duration::from_secs(6 * 3_600),
            Self::Day => Duration::from_secs(24 * 3_600),
            Self::SevenDays => Duration::from_secs(7 * 24 * 3_600),
        }
    }
}

/// The metrics the History view's one chart panel can show.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Pressure,
    Throughput,
    Latency,
}

impl Mode {
    pub fn key(self) -> &'static str {
        match self {
            Self::Pressure => "pressure",
            Self::Throughput => "throughput",
            Self::Latency => "latency",
        }
    }

    pub fn label(self) -> SharedString {
        match self {
            Self::Pressure => t!("app.history.pressure").into(),
            Self::Throughput => t!("app.history.throughput").into(),
            Self::Latency => t!("app.history.latency").into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "esdeck-dashboard-history-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn config_round_trips_and_bad_values_fall_back() {
        let dir = dir("config");
        let path = dir.join("dashboard.json");
        assert_eq!(Config::load(&path), Config::default());
        let config = Config {
            enabled: false,
            retention_days: 30,
        };
        config.save(&path);
        assert_eq!(Config::load(&path), config);

        std::fs::write(&path, r#"{"enabled":false,"retention_days":0}"#).unwrap();
        assert_eq!(Config::load(&path).retention_days, DEFAULT_RETENTION_DAYS);
        assert!(!Config::load(&path).enabled, "the valid half is kept");
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(Config::load(&path), Config::default());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ranges_and_modes_have_distinct_keys() {
        let keys: std::collections::HashSet<&str> =
            Range::ALL.iter().map(|range| range.key()).collect();
        assert_eq!(keys.len(), Range::ALL.len());
        assert_eq!(Range::SevenDays.duration(), Duration::from_secs(604_800));
        assert_ne!(Mode::Pressure.key(), Mode::Throughput.key());
    }
}
