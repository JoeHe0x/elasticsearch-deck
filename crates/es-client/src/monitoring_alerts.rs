//! In-app alert rules for the Monitoring page.
//!
//! The engine looks at one [`ClusterSample`] at a time and reports the alerts that just started.
//! It holds no UI and performs no I/O: it never sends a request and never leaves the application.
//! Delivery (a list and a badge) belongs to the page.
//!
//! Rules are edge triggered. A condition raises one alert when it begins and stays quiet while it
//! lasts; once it clears, the next occurrence raises a new alert, unless the same rule and subject
//! fired within the cooldown. Edge triggering plus a cooldown is what keeps a value that hovers
//! around its threshold from filling the list every few seconds.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::monitoring::{ClusterSample, HealthStatus, NodeSample, cluster_rejections};

/// Lowest and highest percentage accepted for the heap and disk thresholds. Below the floor an
/// ordinary cluster would alert constantly; at 100 the rule could never fire.
pub const MIN_THRESHOLD_PERCENT: f64 = 50.0;
pub const MAX_THRESHOLD_PERCENT: f64 = 99.0;
pub const DEFAULT_HEAP_PERCENT: f64 = 90.0;
pub const DEFAULT_DISK_PERCENT: f64 = 90.0;
/// The shortest and longest cooldown offered, in minutes.
pub const MIN_COOLDOWN_MINUTES: u64 = 1;
pub const MAX_COOLDOWN_MINUTES: u64 = 24 * 60;
pub const DEFAULT_COOLDOWN_MINUTES: u64 = 15;

/// What an alert is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AlertRule {
    /// Cluster health turned red.
    ClusterRed,
    /// At least one shard is unassigned.
    UnassignedShards,
    /// A node that was in the previous sample is gone.
    NodeMissing,
    /// A node's heap use is above the threshold.
    HeapHigh,
    /// A node's fullest data path is above the threshold.
    DiskHigh,
    /// Thread pools rejected tasks since the previous sample.
    Rejections,
}

impl AlertRule {
    /// Every rule, in the order the settings list them.
    pub const ALL: [Self; 6] = [
        Self::ClusterRed,
        Self::UnassignedShards,
        Self::NodeMissing,
        Self::HeapHigh,
        Self::DiskHigh,
        Self::Rejections,
    ];

    /// A stable identifier for element ids and translation keys.
    pub fn slug(self) -> &'static str {
        match self {
            Self::ClusterRed => "cluster_red",
            Self::UnassignedShards => "unassigned_shards",
            Self::NodeMissing => "node_missing",
            Self::HeapHigh => "heap_high",
            Self::DiskHigh => "disk_high",
            Self::Rejections => "rejections",
        }
    }
}

/// Which rules are on and where their thresholds sit. Stored locally by the application; it holds
/// no cluster address and no credentials.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AlertConfig {
    /// The master switch. Off, nothing is evaluated and nothing is recorded.
    pub enabled: bool,
    pub cluster_red: bool,
    pub unassigned_shards: bool,
    pub node_missing: bool,
    pub heap_high: bool,
    pub disk_high: bool,
    /// Off by default: a busy cluster rejects a few tasks routinely, and a rule that fires on
    /// every such burst teaches people to ignore the list.
    pub rejections: bool,
    pub heap_percent: f64,
    pub disk_percent: f64,
    pub cooldown_minutes: u64,
}

impl Default for AlertConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            cluster_red: true,
            unassigned_shards: true,
            node_missing: true,
            heap_high: true,
            disk_high: true,
            rejections: false,
            heap_percent: DEFAULT_HEAP_PERCENT,
            disk_percent: DEFAULT_DISK_PERCENT,
            cooldown_minutes: DEFAULT_COOLDOWN_MINUTES,
        }
    }
}

impl AlertConfig {
    /// Whether one rule is switched on. The master switch is separate and checked by the engine.
    pub fn is_rule_enabled(&self, rule: AlertRule) -> bool {
        match rule {
            AlertRule::ClusterRed => self.cluster_red,
            AlertRule::UnassignedShards => self.unassigned_shards,
            AlertRule::NodeMissing => self.node_missing,
            AlertRule::HeapHigh => self.heap_high,
            AlertRule::DiskHigh => self.disk_high,
            AlertRule::Rejections => self.rejections,
        }
    }

    pub fn set_rule_enabled(&mut self, rule: AlertRule, enabled: bool) {
        match rule {
            AlertRule::ClusterRed => self.cluster_red = enabled,
            AlertRule::UnassignedShards => self.unassigned_shards = enabled,
            AlertRule::NodeMissing => self.node_missing = enabled,
            AlertRule::HeapHigh => self.heap_high = enabled,
            AlertRule::DiskHigh => self.disk_high = enabled,
            AlertRule::Rejections => self.rejections = enabled,
        }
    }

    /// Replaces values a hand-edited file could make harmful: a non-finite or out-of-range
    /// threshold, or a cooldown of zero, which would let a flapping value alert on every sample.
    pub fn sanitized(mut self) -> Self {
        self.heap_percent = clamp_percent(self.heap_percent, DEFAULT_HEAP_PERCENT);
        self.disk_percent = clamp_percent(self.disk_percent, DEFAULT_DISK_PERCENT);
        self.cooldown_minutes = self
            .cooldown_minutes
            .clamp(MIN_COOLDOWN_MINUTES, MAX_COOLDOWN_MINUTES);
        self
    }

    pub fn cooldown(&self) -> Duration {
        Duration::from_secs(self.cooldown_minutes * 60)
    }
}

fn clamp_percent(value: f64, default: f64) -> f64 {
    if value.is_finite() {
        value.clamp(MIN_THRESHOLD_PERCENT, MAX_THRESHOLD_PERCENT)
    } else {
        default
    }
}

/// One alert that has just started.
#[derive(Debug, Clone, PartialEq)]
pub struct Alert {
    pub rule: AlertRule,
    pub at: SystemTime,
    /// The node the alert is about, by name (or id when it has no name). `None` for cluster-wide
    /// rules.
    pub subject: Option<String>,
    /// The measured value: a percentage, a shard count or a rejection count, depending on the
    /// rule. `None` when the rule has no number to show.
    pub value: Option<f64>,
}

/// The identity of one condition: a rule, and the node it is about when it is per-node.
type Key = (AlertRule, String);

/// Evaluates samples in order. One engine belongs to one connection; make a new one (or call
/// [`AlertEngine::reset`]) when the connection changes, because the previous sample and the
/// cooldowns are meaningless for another cluster.
#[derive(Debug, Default)]
pub struct AlertEngine {
    previous: Option<Vec<NodeSample>>,
    /// Conditions that were true in the last sample, to tell a new one from a continuing one.
    active: HashSet<Key>,
    last_fired: HashMap<Key, SystemTime>,
}

impl AlertEngine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Forgets everything seen so far.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Looks at one sample and returns the alerts that started with it.
    ///
    /// With the master switch off the sample is still remembered as the previous one, so turning
    /// alerts on does not raise a "node missing" for a node that left while they were off, and no
    /// condition is carried over from before.
    pub fn evaluate(&mut self, config: &AlertConfig, sample: &ClusterSample) -> Vec<Alert> {
        let config = config.sanitized();
        let previous = self.previous.replace(sample.nodes.clone());
        if !config.enabled {
            self.active.clear();
            return Vec::new();
        }

        let mut conditions = Vec::new();
        collect(&config, sample, previous.as_deref(), &mut conditions);

        let cooldown = config.cooldown();
        let mut active = HashSet::with_capacity(conditions.len());
        let mut started = Vec::new();
        for (key, alert) in conditions {
            let is_new = !self.active.contains(&key);
            active.insert(key.clone());
            if !is_new {
                continue;
            }
            // A clock that went backwards must not silence a real alert, so an error counts as
            // "long enough ago".
            let cooled = self.last_fired.get(&key).is_none_or(|fired| {
                sample
                    .at
                    .duration_since(*fired)
                    .is_ok_and(|d| d >= cooldown)
                    || sample.at < *fired
            });
            if cooled {
                self.last_fired.insert(key, sample.at);
                started.push(alert);
            }
        }
        self.active = active;
        // Cooldown entries older than the cooldown are dead weight; dropping them bounds the map
        // by the number of conditions seen within one cooldown.
        self.last_fired
            .retain(|_, fired| sample.at.duration_since(*fired).is_ok_and(|d| d < cooldown));
        started
    }
}

fn collect(
    config: &AlertConfig,
    sample: &ClusterSample,
    previous: Option<&[NodeSample]>,
    out: &mut Vec<(Key, Alert)>,
) {
    let at = sample.at;
    let cluster = |rule: AlertRule, value: Option<f64>| {
        (
            (rule, String::new()),
            Alert {
                rule,
                at,
                subject: None,
                value,
            },
        )
    };

    if config.cluster_red && sample.health.status == HealthStatus::Red {
        out.push(cluster(AlertRule::ClusterRed, None));
    }
    if config.unassigned_shards
        && let Some(count) = sample.health.unassigned_shards.filter(|count| *count > 0)
    {
        out.push(cluster(AlertRule::UnassignedShards, Some(f64::from(count))));
    }
    if config.rejections
        && let Some(previous) = previous
        && let Some(count) = cluster_rejections(previous, &sample.nodes).filter(|count| *count > 0)
    {
        out.push(cluster(AlertRule::Rejections, Some(count as f64)));
    }
    if config.node_missing
        && let Some(previous) = previous
    {
        for gone in previous
            .iter()
            .filter(|old| !sample.nodes.iter().any(|now| now.id == old.id))
        {
            out.push((
                (AlertRule::NodeMissing, gone.id.clone()),
                Alert {
                    rule: AlertRule::NodeMissing,
                    at,
                    subject: Some(node_label(gone)),
                    value: None,
                },
            ));
        }
    }
    for node in &sample.nodes {
        let per_node = |rule: AlertRule, value: f64| {
            (
                (rule, node.id.clone()),
                Alert {
                    rule,
                    at,
                    subject: Some(node_label(node)),
                    value: Some(value),
                },
            )
        };
        if config.heap_high
            && let Some(heap) = node
                .heap_used_percent()
                .filter(|heap| *heap > config.heap_percent)
        {
            out.push(per_node(AlertRule::HeapHigh, heap));
        }
        if config.disk_high
            && let Some(disk) = node
                .disk_used_percent()
                .filter(|disk| *disk > config.disk_percent)
        {
            out.push(per_node(AlertRule::DiskHigh, disk));
        }
    }
}

fn node_label(node: &NodeSample) -> String {
    node.name
        .as_deref()
        .filter(|name| !name.is_empty())
        .unwrap_or(&node.id)
        .to_string()
}

#[cfg(test)]
mod tests {
    use std::time::UNIX_EPOCH;

    use super::*;
    use crate::monitoring::{HealthSample, ThreadPoolStats};

    fn at(seconds: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_700_000_000 + seconds)
    }

    fn node(
        id: &str,
        heap: Option<f64>,
        disk_used: Option<u64>,
        rejected: Option<u64>,
    ) -> NodeSample {
        let mut node = NodeSample {
            id: id.into(),
            name: Some(format!("name-{id}")),
            heap_percent: heap,
            rejected_total: rejected,
            ..NodeSample::default()
        };
        if let Some(used) = disk_used {
            node.disk_total_bytes = Some(100);
            node.disk_available_bytes = Some(100 - used);
        }
        if rejected.is_some() {
            node.thread_pools
                .insert("write".into(), ThreadPoolStats::default());
        }
        node
    }

    fn sample(
        seconds: u64,
        status: HealthStatus,
        unassigned: u32,
        nodes: Vec<NodeSample>,
    ) -> ClusterSample {
        ClusterSample {
            at: at(seconds),
            health: HealthSample {
                status,
                unassigned_shards: Some(unassigned),
                ..HealthSample::default()
            },
            nodes,
        }
    }

    fn healthy(seconds: u64) -> ClusterSample {
        sample(
            seconds,
            HealthStatus::Green,
            0,
            vec![node("a", Some(40.0), Some(40), None)],
        )
    }

    fn rules(alerts: &[Alert]) -> Vec<AlertRule> {
        alerts.iter().map(|alert| alert.rule).collect()
    }

    #[test]
    fn a_healthy_cluster_raises_nothing() {
        let mut engine = AlertEngine::new();
        let config = AlertConfig::default();
        assert!(engine.evaluate(&config, &healthy(0)).is_empty());
        assert!(engine.evaluate(&config, &healthy(5)).is_empty());
    }

    #[test]
    fn each_rule_fires_on_its_condition() {
        // (name, sample, rule that must fire)
        let cases: Vec<(&str, ClusterSample, AlertRule)> = vec![
            (
                "red",
                sample(0, HealthStatus::Red, 0, vec![]),
                AlertRule::ClusterRed,
            ),
            (
                "unassigned",
                sample(0, HealthStatus::Yellow, 3, vec![]),
                AlertRule::UnassignedShards,
            ),
            (
                "heap above threshold",
                sample(
                    0,
                    HealthStatus::Green,
                    0,
                    vec![node("a", Some(91.0), None, None)],
                ),
                AlertRule::HeapHigh,
            ),
            (
                "disk above threshold",
                sample(
                    0,
                    HealthStatus::Green,
                    0,
                    vec![node("a", None, Some(95), None)],
                ),
                AlertRule::DiskHigh,
            ),
        ];
        for (name, input, expected) in cases {
            let mut engine = AlertEngine::new();
            let fired = engine.evaluate(&AlertConfig::default(), &input);
            assert_eq!(rules(&fired), vec![expected], "{name}");
        }
    }

    #[test]
    fn thresholds_are_strictly_greater_than() {
        let mut engine = AlertEngine::new();
        let at_limit = sample(
            0,
            HealthStatus::Green,
            0,
            vec![node("a", Some(90.0), Some(90), None)],
        );
        assert!(
            engine
                .evaluate(&AlertConfig::default(), &at_limit)
                .is_empty()
        );
    }

    #[test]
    fn unknown_health_and_missing_values_are_not_alerts() {
        let mut engine = AlertEngine::new();
        let input = ClusterSample {
            at: at(0),
            health: HealthSample::default(),
            nodes: vec![node("a", None, None, None)],
        };
        assert!(engine.evaluate(&AlertConfig::default(), &input).is_empty());
    }

    #[test]
    fn a_continuing_condition_alerts_once() {
        let mut engine = AlertEngine::new();
        let config = AlertConfig::default();
        let red = |s| sample(s, HealthStatus::Red, 0, vec![]);
        assert_eq!(
            rules(&engine.evaluate(&config, &red(0))),
            vec![AlertRule::ClusterRed]
        );
        assert!(engine.evaluate(&config, &red(5)).is_empty());
        assert!(engine.evaluate(&config, &red(10)).is_empty());
    }

    #[test]
    fn a_cleared_condition_alerts_again_after_the_cooldown() {
        let mut engine = AlertEngine::new();
        let config = AlertConfig {
            cooldown_minutes: 1,
            ..AlertConfig::default()
        };
        // Same node as `healthy`, so a node leaving does not add its own alert.
        let red = |s| {
            sample(
                s,
                HealthStatus::Red,
                0,
                vec![node("a", Some(40.0), Some(40), None)],
            )
        };
        assert_eq!(engine.evaluate(&config, &red(0)).len(), 1);
        assert!(engine.evaluate(&config, &healthy(10)).is_empty());
        // Back to red inside the cooldown: flapping, so quiet.
        assert!(engine.evaluate(&config, &red(20)).is_empty());
        assert!(engine.evaluate(&config, &healthy(30)).is_empty());
        // Red again once a minute has passed since the first alert.
        assert_eq!(engine.evaluate(&config, &red(61)).len(), 1);
    }

    #[test]
    fn a_node_is_missing_only_when_it_was_in_the_previous_sample() {
        let mut engine = AlertEngine::new();
        let config = AlertConfig::default();
        let two = |s| {
            sample(
                s,
                HealthStatus::Green,
                0,
                vec![node("a", None, None, None), node("b", None, None, None)],
            )
        };
        let one = |s| sample(s, HealthStatus::Green, 0, vec![node("a", None, None, None)]);
        // The first sample has no previous one to compare with.
        assert!(engine.evaluate(&config, &one(0)).is_empty());
        assert!(engine.evaluate(&config, &two(5)).is_empty());
        let fired = engine.evaluate(&config, &one(10));
        assert_eq!(rules(&fired), vec![AlertRule::NodeMissing]);
        assert_eq!(fired[0].subject.as_deref(), Some("name-b"));
        // The node stays gone, but the previous sample no longer has it: no repeat.
        assert!(engine.evaluate(&config, &one(15)).is_empty());
    }

    #[test]
    fn rejections_need_two_samples_and_are_off_by_default() {
        let with = |rejected| {
            move |s| {
                sample(
                    s,
                    HealthStatus::Green,
                    0,
                    vec![node("a", None, None, Some(rejected))],
                )
            }
        };
        let on = AlertConfig {
            rejections: true,
            ..AlertConfig::default()
        };

        let mut engine = AlertEngine::new();
        assert!(engine.evaluate(&on, &with(5)(0)).is_empty());
        let fired = engine.evaluate(&on, &with(9)(5));
        assert_eq!(rules(&fired), vec![AlertRule::Rejections]);
        assert_eq!(fired[0].value, Some(4.0));

        // No new rejections: the counter did not move.
        let mut engine = AlertEngine::new();
        assert!(engine.evaluate(&on, &with(5)(0)).is_empty());
        assert!(engine.evaluate(&on, &with(5)(5)).is_empty());

        // Default config: the rule is off.
        let mut engine = AlertEngine::new();
        assert!(
            engine
                .evaluate(&AlertConfig::default(), &with(5)(0))
                .is_empty()
        );
        assert!(
            engine
                .evaluate(&AlertConfig::default(), &with(50)(5))
                .is_empty()
        );
    }

    #[test]
    fn a_restarted_node_is_not_a_rejection_burst() {
        let mut engine = AlertEngine::new();
        let on = AlertConfig {
            rejections: true,
            ..AlertConfig::default()
        };
        let one = |s, rejected| {
            sample(
                s,
                HealthStatus::Green,
                0,
                vec![node("a", None, None, Some(rejected))],
            )
        };
        assert!(engine.evaluate(&on, &one(0, 500)).is_empty());
        // The counter went backwards: the node restarted.
        assert!(engine.evaluate(&on, &one(5, 3)).is_empty());
    }

    #[test]
    fn a_disabled_rule_is_skipped_and_the_master_switch_silences_everything() {
        let input = sample(
            0,
            HealthStatus::Red,
            2,
            vec![node("a", Some(99.0), Some(99), None)],
        );

        let mut config = AlertConfig::default();
        config.set_rule_enabled(AlertRule::ClusterRed, false);
        let fired = AlertEngine::new().evaluate(&config, &input);
        assert!(!rules(&fired).contains(&AlertRule::ClusterRed));
        assert_eq!(fired.len(), 3);

        let off = AlertConfig {
            enabled: false,
            ..AlertConfig::default()
        };
        assert!(AlertEngine::new().evaluate(&off, &input).is_empty());
    }

    #[test]
    fn switching_alerts_on_does_not_replay_what_happened_while_off() {
        let mut engine = AlertEngine::new();
        let off = AlertConfig {
            enabled: false,
            ..AlertConfig::default()
        };
        let on = AlertConfig::default();
        let two = sample(
            0,
            HealthStatus::Green,
            0,
            vec![node("a", None, None, None), node("b", None, None, None)],
        );
        let one = |s| sample(s, HealthStatus::Green, 0, vec![node("a", None, None, None)]);
        assert!(engine.evaluate(&off, &two).is_empty());
        assert!(engine.evaluate(&off, &one(5)).is_empty());
        assert!(engine.evaluate(&on, &one(10)).is_empty());
    }

    #[test]
    fn thresholds_come_from_the_config_and_are_clamped() {
        let input = sample(
            0,
            HealthStatus::Green,
            0,
            vec![node("a", Some(80.0), None, None)],
        );
        let lower = AlertConfig {
            heap_percent: 75.0,
            ..AlertConfig::default()
        };
        assert_eq!(
            rules(&AlertEngine::new().evaluate(&lower, &input)),
            vec![AlertRule::HeapHigh]
        );

        let hostile = AlertConfig {
            heap_percent: f64::NAN,
            disk_percent: -5.0,
            cooldown_minutes: 0,
            ..AlertConfig::default()
        }
        .sanitized();
        assert_eq!(hostile.heap_percent, DEFAULT_HEAP_PERCENT);
        assert_eq!(hostile.disk_percent, MIN_THRESHOLD_PERCENT);
        assert_eq!(hostile.cooldown_minutes, MIN_COOLDOWN_MINUTES);
    }

    #[test]
    fn config_reads_a_partial_file_with_defaults() {
        let config: AlertConfig = serde_json::from_str(r#"{"heap_percent": 80}"#).expect("parse");
        assert_eq!(config.heap_percent, 80.0);
        assert!(config.enabled);
        assert!(!config.rejections);
    }

    #[test]
    fn a_node_without_a_name_is_labelled_by_id() {
        let mut nameless = node("abc", Some(95.0), None, None);
        nameless.name = None;
        let input = sample(0, HealthStatus::Green, 0, vec![nameless]);
        let fired = AlertEngine::new().evaluate(&AlertConfig::default(), &input);
        assert_eq!(fired[0].subject.as_deref(), Some("abc"));
    }
}
