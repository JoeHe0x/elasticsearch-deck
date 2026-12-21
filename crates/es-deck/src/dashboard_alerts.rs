//! The Dashboard's in-app alerts: where the rule settings live, and the list of alerts raised in
//! this session. Rule evaluation is [`es_client::monitoring_alerts`]; this module only keeps the
//! results. Nothing here sends a request or leaves the computer, and the list is not persisted:
//! an alert is about the live cluster, and a stale one on the next launch would only mislead.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use es_client::monitoring::ClusterSample;
use es_client::monitoring_alerts::{Alert, AlertConfig, AlertEngine};

/// The most alerts kept. Older ones fall off the end; edge triggering and the cooldown keep a
/// healthy session far below this, so reaching it means something is badly wrong.
pub const MAX_ALERTS: usize = 50;

/// Where the rule settings are stored: the per-user config directory, or `None` when the platform
/// does not report one. Tests run without a path, so a headless run never touches real settings.
pub fn config_path() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    Some(
        dirs::config_dir()?
            .join("elasticsearch-deck")
            .join("dashboard-alerts.json"),
    )
}

/// A missing or unreadable file falls back to the defaults: alerts are an extra, not a
/// prerequisite for the Dashboard.
fn load_config(path: &Path) -> AlertConfig {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<AlertConfig>(&text).ok())
        .unwrap_or_default()
        .sanitized()
}

/// Writes through a temporary file so a crash cannot leave half a config behind.
fn save_config(path: &Path, config: &AlertConfig) {
    let Ok(text) = serde_json::to_string(config) else {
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

/// The rule settings, the engine that applies them, and the alerts raised so far.
#[derive(Debug)]
pub struct AlertCenter {
    path: Option<PathBuf>,
    config: AlertConfig,
    engine: AlertEngine,
    /// Newest first.
    alerts: VecDeque<Alert>,
    unread: usize,
}

impl AlertCenter {
    pub fn load(path: Option<PathBuf>) -> Self {
        let config = path.as_deref().map(load_config).unwrap_or_default();
        Self {
            path,
            config,
            engine: AlertEngine::new(),
            alerts: VecDeque::new(),
            unread: 0,
        }
    }

    pub fn config(&self) -> &AlertConfig {
        &self.config
    }

    /// The raised alerts, newest first.
    pub fn alerts(&self) -> impl ExactSizeIterator<Item = &Alert> {
        self.alerts.iter()
    }

    /// How many alerts arrived since the list was last marked as read.
    pub fn unread(&self) -> usize {
        self.unread
    }

    /// Applies one polled sample and returns how many alerts it raised.
    pub fn observe(&mut self, sample: &ClusterSample) -> usize {
        let started = self.engine.evaluate(&self.config, sample);
        let count = started.len();
        for alert in started {
            self.alerts.push_front(alert);
        }
        self.alerts.truncate(MAX_ALERTS);
        self.unread = (self.unread + count).min(self.alerts.len());
        count
    }

    /// Starts over for another connection. The alerts and the comparison state belong to one
    /// cluster; the settings do not and stay.
    pub fn reset_connection(&mut self) {
        self.engine.reset();
        self.alerts.clear();
        self.unread = 0;
    }

    pub fn mark_read(&mut self) {
        self.unread = 0;
    }

    pub fn clear(&mut self) {
        self.alerts.clear();
        self.unread = 0;
    }

    /// Changes the settings and saves them. The values are sanitized first, so a menu choice and
    /// a hand-edited file go through the same limits.
    pub fn update_config(&mut self, change: impl FnOnce(&mut AlertConfig)) {
        let mut config = self.config;
        change(&mut config);
        self.config = config.sanitized();
        if let Some(path) = &self.path {
            save_config(path, &self.config);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use es_client::monitoring::{HealthSample, HealthStatus};
    use es_client::monitoring_alerts::AlertRule;

    use super::*;

    fn red(seconds: u64) -> ClusterSample {
        ClusterSample {
            at: UNIX_EPOCH + Duration::from_secs(1_700_000_000 + seconds),
            health: HealthSample {
                status: HealthStatus::Red,
                ..HealthSample::default()
            },
            nodes: Vec::new(),
        }
    }

    fn green(seconds: u64) -> ClusterSample {
        let mut sample = red(seconds);
        sample.health.status = HealthStatus::Green;
        sample
    }

    #[test]
    fn a_new_alert_is_unread_until_marked() {
        let mut center = AlertCenter::load(None);
        assert_eq!(center.observe(&green(0)), 0);
        assert_eq!(center.observe(&red(5)), 1);
        assert_eq!(center.unread(), 1);
        assert_eq!(center.alerts().len(), 1);
        center.mark_read();
        assert_eq!(center.unread(), 0);
        assert_eq!(center.alerts().len(), 1, "reading does not remove");
        center.clear();
        assert_eq!(center.alerts().len(), 0);
    }

    #[test]
    fn newest_alert_comes_first_and_the_list_is_bounded() {
        let mut center = AlertCenter::load(None);
        // A zero-length cooldown is raised to the minimum, so alternate over more than a
        // cooldown to raise one alert per red phase.
        let mut seconds = 0;
        for _ in 0..(MAX_ALERTS + 5) {
            center.observe(&red(seconds));
            seconds += 2 * 3600;
            center.observe(&green(seconds));
            seconds += 2 * 3600;
        }
        assert_eq!(center.alerts().len(), MAX_ALERTS);
        assert_eq!(center.unread(), MAX_ALERTS, "unread never exceeds the list");
        let times: Vec<_> = center.alerts().map(|alert| alert.at).collect();
        assert!(times.windows(2).all(|pair| pair[0] >= pair[1]));
    }

    #[test]
    fn switching_connection_drops_alerts_but_keeps_settings() {
        let mut center = AlertCenter::load(None);
        center.update_config(|config| config.heap_percent = 75.0);
        center.observe(&red(0));
        center.reset_connection();
        assert_eq!(center.alerts().len(), 0);
        assert_eq!(center.unread(), 0);
        assert_eq!(center.config().heap_percent, 75.0);
        // The engine forgot the active condition, so the same red alerts again.
        assert_eq!(center.observe(&red(10)), 1);
    }

    #[test]
    fn settings_round_trip_and_are_sanitized() {
        let dir =
            std::env::temp_dir().join(format!("esdeck-dashboard-alerts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("dashboard-alerts.json");

        let mut center = AlertCenter::load(Some(path.clone()));
        assert_eq!(*center.config(), AlertConfig::default());
        center.update_config(|config| {
            config.set_rule_enabled(AlertRule::Rejections, true);
            config.disk_percent = 80.0;
            config.heap_percent = 500.0;
        });
        assert_eq!(center.config().heap_percent, 99.0, "clamped before saving");

        let reloaded = AlertCenter::load(Some(path.clone()));
        assert_eq!(reloaded.config(), center.config());
        assert!(reloaded.config().rejections);

        std::fs::write(&path, "not json").expect("write");
        assert_eq!(
            *AlertCenter::load(Some(path)).config(),
            AlertConfig::default()
        );
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn a_muted_center_records_nothing() {
        let mut center = AlertCenter::load(None);
        center.update_config(|config| config.enabled = false);
        assert_eq!(center.observe(&red(0)), 0);
        assert_eq!(center.unread(), 0);
    }
}
