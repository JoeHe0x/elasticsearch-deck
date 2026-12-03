//! Cluster monitoring samples: request builders, tolerant response parsing and rate calculation.
//!
//! This module holds no UI and performs no I/O. The console owns the polling clock and asks for a
//! [`Request`] per endpoint; parsers turn the response body into plain values so the same numbers
//! can be shown as cards, charts or tables. Missing fields are normal in monitoring responses:
//! a node may not expose JVM stats, a closed index has no size, and older or newer versions may
//! add keys. Every parsed value is therefore optional rather than defaulted to zero.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, SystemTime};

use serde_json::Value;

use crate::Request;

/// A cluster health colour. `Unknown` is separate from every real status so a failed or partial
/// response never reads as healthy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum HealthStatus {
    Green,
    Yellow,
    Red,
    #[default]
    Unknown,
}

/// The fields of `GET /_cluster/health` used by the Monitoring page.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HealthSample {
    pub status: HealthStatus,
    pub nodes: Option<u32>,
    pub data_nodes: Option<u32>,
    pub active_primary_shards: Option<u32>,
    pub active_shards: Option<u32>,
    pub relocating_shards: Option<u32>,
    pub initializing_shards: Option<u32>,
    pub unassigned_shards: Option<u32>,
    pub pending_tasks: Option<u32>,
    pub active_shards_percent: Option<f64>,
}

/// One node's slice of `GET /_nodes/stats`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NodeSample {
    pub id: String,
    pub name: Option<String>,
    pub roles: Vec<String>,
    pub cpu_percent: Option<f64>,
    /// The one-minute load average, where the platform reports one.
    pub load_average: Option<f64>,
    /// The percentage ES reports for heap use; [`NodeSample::heap_used_percent`] falls back to the
    /// used and maximum byte counts when this is absent.
    pub heap_percent: Option<f64>,
    pub heap_used_bytes: Option<u64>,
    pub heap_max_bytes: Option<u64>,
    pub disk_total_bytes: Option<u64>,
    pub disk_available_bytes: Option<u64>,
    /// Cumulative counters since the node started; [`rates`] turns differences into per-second
    /// values.
    pub indexing_total: Option<u64>,
    pub search_total: Option<u64>,
    /// The sum of `rejected` over all thread pools, when the response has a `thread_pool` object.
    pub rejected_total: Option<u64>,
}

impl NodeSample {
    /// Heap use as a percentage: the reported value, or used ÷ maximum when only the byte counts
    /// are present.
    pub fn heap_used_percent(&self) -> Option<f64> {
        self.heap_percent.or_else(|| {
            let used = self.heap_used_bytes? as f64;
            let max = self.heap_max_bytes? as f64;
            (max > 0.0).then(|| used / max * 100.0)
        })
    }

    /// Disk use as a percentage of the node's data paths. A total of zero (no data path, or a
    /// platform that reports no size) has no meaningful percentage.
    pub fn disk_used_percent(&self) -> Option<f64> {
        let total = self.disk_total_bytes?;
        if total == 0 {
            return None;
        }
        let available = self.disk_available_bytes?;
        Some(total.saturating_sub(available) as f64 / total as f64 * 100.0)
    }
}

/// One polling instant: the health response and the node stats taken with it.
#[derive(Debug, Clone, PartialEq)]
pub struct ClusterSample {
    pub at: SystemTime,
    pub health: HealthSample,
    pub nodes: Vec<NodeSample>,
}

/// The per-index fields from `GET /_stats` used by the index table.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexStatsRow {
    pub name: String,
    pub docs: Option<u64>,
    pub store_bytes: Option<u64>,
}

/// The per-index part of `GET /_cluster/health?level=indices`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IndexHealth {
    pub status: HealthStatus,
    pub primary_shards: Option<u32>,
    pub replica_shards: Option<u32>,
}

/// One row of the index table, merged from the slow `_stats` and per-index health responses.
/// An index that appears in only one response still gets a row.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexRow {
    pub name: String,
    pub health: HealthStatus,
    pub docs: Option<u64>,
    pub store_bytes: Option<u64>,
    pub primary_shards: Option<u32>,
    pub replica_shards: Option<u32>,
}

/// Cluster-wide indexing and search rates from two node samples.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Rates {
    pub indexing_per_sec: Option<f64>,
    pub search_per_sec: Option<f64>,
}

/// `GET /_cluster/health`.
pub fn health_request() -> Request {
    get("_cluster/health")
}

/// Node-level metrics needed for the overview. The default `level=node` keeps per-index detail out
/// of a response that is polled every few seconds.
pub fn nodes_request() -> Request {
    get("_nodes/stats/os,jvm,fs,indices,thread_pool")
}

/// Per-index document, storage and throughput counters. Polled less often than [`nodes_request`].
pub fn stats_request() -> Request {
    get("_stats/docs,store,indexing,search")
}

/// Per-index health, shaped as `{ "indices": { "<name>": { ... } } }`.
pub fn index_health_request() -> Request {
    get("_cluster/health?level=indices&filter_path=indices")
}

fn get(path: &str) -> Request {
    Request {
        method: "GET".into(),
        path: path.into(),
        body: None,
    }
}

/// Reads `GET /_cluster/health`. A non-object body is not a health response and returns `None`;
/// an object with missing fields returns a sample with those fields absent.
pub fn parse_health(body: &str) -> Option<HealthSample> {
    let value: Value = serde_json::from_str(body).ok()?;
    if !value.is_object() {
        return None;
    }
    Some(HealthSample {
        status: status_of(value.get("status")),
        nodes: u32_at(&value, "number_of_nodes"),
        data_nodes: u32_at(&value, "number_of_data_nodes"),
        active_primary_shards: u32_at(&value, "active_primary_shards"),
        active_shards: u32_at(&value, "active_shards"),
        relocating_shards: u32_at(&value, "relocating_shards"),
        initializing_shards: u32_at(&value, "initializing_shards"),
        unassigned_shards: u32_at(&value, "unassigned_shards"),
        pending_tasks: u32_at(&value, "number_of_pending_tasks"),
        active_shards_percent: f64_at(&value, "active_shards_percent_as_number"),
    })
}

/// Reads the `nodes` object of `GET /_nodes/stats`, sorted by node id so a response's object order
/// cannot make the UI jump between polls. A missing or non-object `nodes` key yields no rows.
pub fn parse_nodes_stats(body: &str) -> Vec<NodeSample> {
    let value: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let Some(nodes) = value.get("nodes").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut samples: Vec<NodeSample> = nodes
        .iter()
        .map(|(id, node)| node_sample(id, node))
        .collect();
    samples.sort_by(|a, b| a.id.cmp(&b.id));
    samples
}

fn node_sample(id: &str, node: &Value) -> NodeSample {
    let rejected_total = node
        .get("thread_pool")
        .and_then(Value::as_object)
        .map(|pools| {
            pools
                .values()
                .filter_map(|pool| as_u64(pool.get("rejected")))
                .sum()
        });
    NodeSample {
        id: id.to_owned(),
        name: node.get("name").and_then(Value::as_str).map(str::to_owned),
        roles: node
            .get("roles")
            .and_then(Value::as_array)
            .map(|roles| {
                roles
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        cpu_percent: path_f64(node, &["os", "cpu", "percent"]),
        load_average: path_f64(node, &["os", "cpu", "load_average", "1m"]),
        heap_percent: path_f64(node, &["jvm", "mem", "heap_used_percent"]),
        heap_used_bytes: path_u64(node, &["jvm", "mem", "heap_used_in_bytes"]),
        heap_max_bytes: path_u64(node, &["jvm", "mem", "heap_max_in_bytes"]),
        disk_total_bytes: path_u64(node, &["fs", "total", "total_in_bytes"]),
        disk_available_bytes: path_u64(node, &["fs", "total", "available_in_bytes"]),
        indexing_total: path_u64(node, &["indices", "indexing", "index_total"]),
        search_total: path_u64(node, &["indices", "search", "query_total"]),
        rejected_total,
    }
}

/// Reads the `indices` object of `GET /_stats`, sorted by name. Counters are read from `total`
/// when present and fall back to `primaries`; a missing or non-object `indices` key yields no rows.
pub fn parse_indices_stats(body: &str) -> Vec<IndexStatsRow> {
    let value: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let Some(indices) = value.get("indices").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut rows: Vec<IndexStatsRow> = indices
        .iter()
        .map(|(name, index)| IndexStatsRow {
            name: name.clone(),
            docs: index_metric(index, &["docs", "count"]).and_then(number_u64),
            store_bytes: index_metric(index, &["store", "size_in_bytes"]).and_then(number_u64),
        })
        .collect();
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    rows
}

/// `_stats` reports both aggregations; prefer the one that includes replicas.
fn index_metric<'a>(index: &'a Value, path: &[&str]) -> Option<&'a Value> {
    ["total", "primaries"].into_iter().find_map(|scope| {
        let mut value = index.get(scope)?;
        for key in path {
            value = value.get(*key)?;
        }
        Some(value)
    })
}

/// Reads the per-index `indices` object of `GET /_cluster/health?level=indices`.
pub fn parse_index_health(body: &str) -> HashMap<String, IndexHealth> {
    let value: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let Some(indices) = value.get("indices").and_then(Value::as_object) else {
        return HashMap::new();
    };
    indices
        .iter()
        .map(|(name, index)| {
            (
                name.clone(),
                IndexHealth {
                    status: status_of(index.get("status")),
                    primary_shards: u32_at(index, "number_of_shards"),
                    replica_shards: u32_at(index, "number_of_replicas"),
                },
            )
        })
        .collect()
}

/// Joins the two slow responses by index name and sorts the result. An index missing from either
/// response is kept, with the fields that response would have supplied left empty.
pub fn merge_indices(
    stats: Vec<IndexStatsRow>,
    health: HashMap<String, IndexHealth>,
) -> Vec<IndexRow> {
    let mut rows: BTreeMap<String, IndexRow> = BTreeMap::new();
    for stat in stats {
        rows.insert(
            stat.name.clone(),
            IndexRow {
                name: stat.name,
                docs: stat.docs,
                store_bytes: stat.store_bytes,
                ..IndexRow::default()
            },
        );
    }
    for (name, index_health) in health {
        match rows.entry(name) {
            Entry::Occupied(mut row) => {
                let row = row.get_mut();
                row.health = index_health.status;
                row.primary_shards = index_health.primary_shards;
                row.replica_shards = index_health.replica_shards;
            }
            Entry::Vacant(slot) => {
                let name = slot.key().clone();
                slot.insert(IndexRow {
                    name,
                    health: index_health.status,
                    primary_shards: index_health.primary_shards,
                    replica_shards: index_health.replica_shards,
                    ..IndexRow::default()
                });
            }
        }
    }
    rows.into_values().collect()
}

/// Turns the counters of two node samples into per-second rates. Nodes present in only one sample
/// are ignored, and a counter that went backwards (a node restarted, or its stats were reset) is
/// treated as no change instead of a negative rate. The elapsed time is the wall-clock difference
/// between the samples, so a paused page does not invent traffic when it resumes.
pub fn rates(prev: &[NodeSample], cur: &[NodeSample], elapsed: Duration) -> Rates {
    let mut indexing: Option<f64> = None;
    let mut search: Option<f64> = None;
    for rate in node_rates(prev, cur, elapsed).into_values() {
        if let Some(value) = rate.indexing_per_sec {
            indexing = Some(indexing.unwrap_or(0.0) + value);
        }
        if let Some(value) = rate.search_per_sec {
            search = Some(search.unwrap_or(0.0) + value);
        }
    }
    Rates {
        indexing_per_sec: indexing,
        search_per_sec: search,
    }
}

/// The same rate calculation as [`rates`], kept per node id. A node table shows one row per node,
/// so the cluster total alone cannot fill its throughput columns. Nodes whose ids do not appear in
/// both samples have no rate: a node that just joined has no counter history yet.
pub fn node_rates(
    prev: &[NodeSample],
    cur: &[NodeSample],
    elapsed: Duration,
) -> HashMap<String, Rates> {
    let seconds = elapsed.as_secs_f64();
    if !seconds.is_finite() || seconds <= 0.0 {
        return HashMap::new();
    }
    let before: HashMap<&str, &NodeSample> = prev.iter().map(|n| (n.id.as_str(), n)).collect();
    cur.iter()
        .filter_map(|node| {
            let previous = before.get(node.id.as_str())?;
            let rate = |now: Option<u64>, then: Option<u64>| {
                Some(now?.saturating_sub(then?) as f64 / seconds)
            };
            Some((
                node.id.clone(),
                Rates {
                    indexing_per_sec: rate(node.indexing_total, previous.indexing_total),
                    search_per_sec: rate(node.search_total, previous.search_total),
                },
            ))
        })
        .collect()
}

/// The highest CPU percentage among nodes, ignoring missing and non-finite values. Overview charts
/// use the worst node rather than the average so a single hot node is not hidden.
pub fn max_cpu_percent(nodes: &[NodeSample]) -> Option<f64> {
    max_finite(nodes.iter().filter_map(|node| node.cpu_percent))
}

/// The highest heap percentage among nodes; see [`NodeSample::heap_used_percent`].
pub fn max_heap_used_percent(nodes: &[NodeSample]) -> Option<f64> {
    max_finite(nodes.iter().filter_map(NodeSample::heap_used_percent))
}

/// The fullest data path among nodes, as a percentage; see [`NodeSample::disk_used_percent`].
pub fn max_disk_used_percent(nodes: &[NodeSample]) -> Option<f64> {
    max_finite(nodes.iter().filter_map(NodeSample::disk_used_percent))
}

fn max_finite(values: impl Iterator<Item = f64>) -> Option<f64> {
    values.filter(|value| value.is_finite()).reduce(f64::max)
}

fn status_of(value: Option<&Value>) -> HealthStatus {
    match value.and_then(Value::as_str) {
        Some(name) if name.eq_ignore_ascii_case("green") => HealthStatus::Green,
        Some(name) if name.eq_ignore_ascii_case("yellow") => HealthStatus::Yellow,
        Some(name) if name.eq_ignore_ascii_case("red") => HealthStatus::Red,
        _ => HealthStatus::Unknown,
    }
}

fn u32_at(value: &Value, key: &str) -> Option<u32> {
    as_u64(value.get(key)).and_then(|number| u32::try_from(number).ok())
}

fn f64_at(value: &Value, key: &str) -> Option<f64> {
    as_f64(value.get(key))
}

fn path_u64(value: &Value, path: &[&str]) -> Option<u64> {
    as_u64(at(value, path))
}

fn path_f64(value: &Value, path: &[&str]) -> Option<f64> {
    as_f64(at(value, path))
}

fn at<'a>(value: &'a Value, path: &[&str]) -> Option<&'a Value> {
    path.iter().try_fold(value, |value, key| value.get(*key))
}

/// Monitoring responses normally use JSON numbers. Strings of digits are accepted too because a
/// proxy or a `human` form on a different version should not turn a metric into a missing value.
fn as_u64(value: Option<&Value>) -> Option<u64> {
    value.and_then(number_u64)
}

fn number_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) => number.as_u64().or_else(|| {
            let number = number.as_f64()?;
            (number.is_finite()
                && number >= 0.0
                && number.fract() == 0.0
                && number <= u64::MAX as f64)
                .then_some(number as u64)
        }),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn as_f64(value: Option<&Value>) -> Option<f64> {
    value.and_then(number_f64)
}

fn number_f64(value: &Value) -> Option<f64> {
    let number = match value {
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => text.trim().parse().ok()?,
        _ => return None,
    };
    number.is_finite().then_some(number)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEALTH: &str = r#"{
        "cluster_name": "testcluster",
        "status": "yellow",
        "timed_out": false,
        "number_of_nodes": 1,
        "number_of_data_nodes": 1,
        "active_primary_shards": 1,
        "active_shards": 1,
        "relocating_shards": 0,
        "initializing_shards": 0,
        "unassigned_shards": 1,
        "delayed_unassigned_shards": 0,
        "number_of_pending_tasks": 0,
        "number_of_in_flight_fetch": 0,
        "task_max_waiting_in_queue_millis": 0,
        "active_shards_percent_as_number": 50.0
    }"#;

    const NODES: &str = r#"{
        "nodes": {
            "n1": {
                "name": "node-1",
                "roles": ["data", "ingest"],
                "os": { "cpu": { "percent": 42, "load_average": { "1m": 1.5 } } },
                "jvm": { "mem": {
                    "heap_used_percent": 55,
                    "heap_used_in_bytes": 100,
                    "heap_max_in_bytes": 200
                } },
                "fs": { "total": {
                    "total_in_bytes": 1000,
                    "available_in_bytes": 250
                } },
                "indices": {
                    "indexing": { "index_total": 100 },
                    "search": { "query_total": 50 }
                },
                "thread_pool": {
                    "write": { "rejected": 2 },
                    "search": { "rejected": 3 }
                }
            },
            "n2": { "name": "node-2" }
        }
    }"#;

    const INDICES: &str = r#"{
        "indices": {
            "b": { "primaries": {
                "docs": { "count": 5 },
                "store": { "size_in_bytes": "50" }
            } },
            "a": { "total": {
                "docs": { "count": 10 },
                "store": { "size_in_bytes": 100 },
                "indexing": { "index_total": 7 },
                "search": { "query_total": 3 }
            } }
        }
    }"#;

    const INDEX_HEALTH: &str = r#"{
        "indices": {
            "a": { "status": "green", "number_of_shards": 2, "number_of_replicas": 1 },
            "c": { "status": "red" }
        }
    }"#;

    fn node(id: &str, indexing_total: Option<u64>, search_total: Option<u64>) -> NodeSample {
        NodeSample {
            id: id.into(),
            indexing_total,
            search_total,
            ..NodeSample::default()
        }
    }

    #[test]
    fn requests_are_read_only_and_fixed() {
        for (request, path) in [
            (health_request(), "_cluster/health"),
            (
                nodes_request(),
                "_nodes/stats/os,jvm,fs,indices,thread_pool",
            ),
            (stats_request(), "_stats/docs,store,indexing,search"),
            (
                index_health_request(),
                "_cluster/health?level=indices&filter_path=indices",
            ),
        ] {
            assert_eq!(request.method, "GET");
            assert_eq!(request.path, path);
            assert!(request.body.is_none(), "{path}");
        }
    }

    #[test]
    fn parses_the_official_health_example() {
        let health = parse_health(HEALTH).unwrap();
        assert_eq!(health.status, HealthStatus::Yellow);
        assert_eq!(health.nodes, Some(1));
        assert_eq!(health.data_nodes, Some(1));
        assert_eq!(health.active_primary_shards, Some(1));
        assert_eq!(health.active_shards, Some(1));
        assert_eq!(health.relocating_shards, Some(0));
        assert_eq!(health.initializing_shards, Some(0));
        assert_eq!(health.unassigned_shards, Some(1));
        assert_eq!(health.pending_tasks, Some(0));
        assert_eq!(health.active_shards_percent, Some(50.0));
    }

    #[test]
    fn health_status_is_case_insensitive_and_unknown_when_absent() {
        for (name, expected) in [
            ("green", HealthStatus::Green),
            ("YELLOW", HealthStatus::Yellow),
            ("red", HealthStatus::Red),
            ("blue", HealthStatus::Unknown),
            ("", HealthStatus::Unknown),
        ] {
            let body = format!(r#"{{"status":"{name}"}}"#);
            assert_eq!(parse_health(&body).unwrap().status, expected, "{name}");
        }
        let missing = parse_health("{}").unwrap();
        assert_eq!(missing.status, HealthStatus::Unknown);
        assert_eq!(missing.nodes, None);
    }

    #[test]
    fn health_rejects_non_objects() {
        assert!(parse_health("[]").is_none());
        assert!(parse_health(r#""green""#).is_none());
        assert!(parse_health("not json").is_none());
    }

    #[test]
    fn parses_node_stats() {
        let nodes = parse_nodes_stats(NODES);
        assert_eq!(nodes.len(), 2);
        let first = &nodes[0];
        assert_eq!(first.id, "n1");
        assert_eq!(first.name.as_deref(), Some("node-1"));
        assert_eq!(first.roles, ["data", "ingest"]);
        assert_eq!(first.cpu_percent, Some(42.0));
        assert_eq!(first.load_average, Some(1.5));
        assert_eq!(first.heap_percent, Some(55.0));
        assert_eq!(first.heap_used_percent(), Some(55.0));
        assert_eq!(first.heap_used_bytes, Some(100));
        assert_eq!(first.heap_max_bytes, Some(200));
        assert_eq!(first.disk_total_bytes, Some(1000));
        assert_eq!(first.disk_available_bytes, Some(250));
        assert_eq!(first.disk_used_percent(), Some(75.0));
        assert_eq!(first.indexing_total, Some(100));
        assert_eq!(first.search_total, Some(50));
        assert_eq!(first.rejected_total, Some(5));

        let second = &nodes[1];
        assert_eq!(second.id, "n2");
        assert!(second.roles.is_empty());
        assert_eq!(second.cpu_percent, None);
        assert_eq!(second.heap_used_percent(), None);
        assert_eq!(second.disk_used_percent(), None);
        assert_eq!(second.rejected_total, None);
    }

    #[test]
    fn node_fallbacks_and_edges() {
        let computed = NodeSample {
            heap_used_bytes: Some(50),
            heap_max_bytes: Some(200),
            ..NodeSample::default()
        };
        assert_eq!(computed.heap_used_percent(), Some(25.0));

        let zero_total = NodeSample {
            disk_total_bytes: Some(0),
            disk_available_bytes: Some(0),
            ..NodeSample::default()
        };
        assert_eq!(zero_total.disk_used_percent(), None);

        let available_over_total = NodeSample {
            disk_total_bytes: Some(100),
            disk_available_bytes: Some(150),
            ..NodeSample::default()
        };
        assert_eq!(available_over_total.disk_used_percent(), Some(0.0));

        let string_numbers = r#"{"nodes":{"n":{"os":{"cpu":{"percent":"42.5"}}}}}"#;
        assert_eq!(parse_nodes_stats(string_numbers)[0].cpu_percent, Some(42.5));
    }

    #[test]
    fn node_stats_tolerates_missing_or_wrong_shapes() {
        assert!(parse_nodes_stats("{}").is_empty());
        assert!(parse_nodes_stats(r#"{"nodes":[]}"#).is_empty());
        assert!(parse_nodes_stats("not json").is_empty());
    }

    #[test]
    fn parses_indices_stats_from_total_or_primaries() {
        let rows = parse_indices_stats(INDICES);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "a");
        assert_eq!(rows[0].docs, Some(10));
        assert_eq!(rows[0].store_bytes, Some(100));
        assert_eq!(rows[1].name, "b");
        assert_eq!(rows[1].docs, Some(5));
        assert_eq!(rows[1].store_bytes, Some(50));
    }

    #[test]
    fn indices_stats_tolerate_missing_or_wrong_shapes() {
        assert!(parse_indices_stats("{}").is_empty());
        assert!(parse_indices_stats(r#"{"indices":[]}"#).is_empty());
        assert!(parse_indices_stats("not json").is_empty());
    }

    #[test]
    fn parses_per_index_health() {
        let health = parse_index_health(INDEX_HEALTH);
        let a = health.get("a").unwrap();
        assert_eq!(a.status, HealthStatus::Green);
        assert_eq!(a.primary_shards, Some(2));
        assert_eq!(a.replica_shards, Some(1));
        let c = health.get("c").unwrap();
        assert_eq!(c.status, HealthStatus::Red);
        assert_eq!(c.primary_shards, None);
        assert!(parse_index_health("{}").is_empty());
        assert!(parse_index_health("not json").is_empty());
    }

    #[test]
    fn merges_indices_from_both_responses() {
        let stats = parse_indices_stats(INDICES);
        let health = parse_index_health(INDEX_HEALTH);
        let rows = merge_indices(stats, health);
        let names: Vec<&str> = rows.iter().map(|row| row.name.as_str()).collect();
        assert_eq!(names, ["a", "b", "c"]);

        assert_eq!(rows[0].health, HealthStatus::Green);
        assert_eq!(rows[0].docs, Some(10));
        assert_eq!(rows[0].primary_shards, Some(2));
        assert_eq!(rows[0].replica_shards, Some(1));

        assert_eq!(rows[1].health, HealthStatus::Unknown);
        assert_eq!(rows[1].docs, Some(5));
        assert_eq!(rows[1].primary_shards, None);

        assert_eq!(rows[2].health, HealthStatus::Red);
        assert_eq!(rows[2].docs, None);
        assert_eq!(rows[2].store_bytes, None);
    }

    #[test]
    fn rates_sum_deltas_and_ignore_unknown_nodes() {
        let before = [
            node("a", Some(100), Some(50)),
            node("gone", Some(1), Some(1)),
        ];
        let after = [
            node("a", Some(150), Some(70)),
            node("new", Some(1000), Some(1000)),
        ];
        let rates = rates(&before, &after, Duration::from_secs(5));
        assert_eq!(rates.indexing_per_sec, Some(10.0));
        assert_eq!(rates.search_per_sec, Some(4.0));
    }

    #[test]
    fn rates_treat_a_counter_reset_as_no_change() {
        let before = [node("a", Some(100), Some(50))];
        let after = [node("a", Some(20), Some(10))];
        let rates = rates(&before, &after, Duration::from_secs(2));
        assert_eq!(rates.indexing_per_sec, Some(0.0));
        assert_eq!(rates.search_per_sec, Some(0.0));
    }

    #[test]
    fn rates_need_both_samples_and_time() {
        let nodes = [node("a", Some(100), Some(50))];
        assert_eq!(rates(&[], &nodes, Duration::from_secs(5)), Rates::default());
        assert_eq!(rates(&nodes, &[], Duration::from_secs(5)), Rates::default());
        assert_eq!(rates(&nodes, &nodes, Duration::ZERO), Rates::default());
        let missing = [node("a", None, None)];
        assert_eq!(
            rates(&nodes, &missing, Duration::from_secs(5)),
            Rates::default()
        );
    }

    #[test]
    fn rates_are_summed_across_nodes() {
        let before = [node("a", Some(0), Some(0)), node("b", Some(10), Some(10))];
        let after = [node("a", Some(10), Some(10)), node("b", Some(30), Some(30))];
        let rates = rates(&before, &after, Duration::from_secs(4));
        assert_eq!(rates.indexing_per_sec, Some(7.5));
        assert_eq!(rates.search_per_sec, Some(7.5));
    }

    #[test]
    fn node_rates_keep_each_nodes_deltas() {
        let before = [
            node("a", Some(100), Some(50)),
            node("gone", Some(1), Some(1)),
        ];
        let after = [
            node("a", Some(150), Some(70)),
            node("b", Some(10), Some(20)),
        ];
        let rates = node_rates(&before, &after, Duration::from_secs(5));
        assert_eq!(
            rates.len(),
            1,
            "a node without a previous sample has no rate"
        );
        assert_eq!(rates["a"].indexing_per_sec, Some(10.0));
        assert_eq!(rates["a"].search_per_sec, Some(4.0));

        let reset = node_rates(
            &[node("a", Some(100), Some(50))],
            &[node("a", Some(20), Some(10))],
            Duration::from_secs(2),
        );
        assert_eq!(reset["a"].indexing_per_sec, Some(0.0));
        assert_eq!(reset["a"].search_per_sec, Some(0.0));

        assert!(node_rates(&before, &after, Duration::ZERO).is_empty());
    }

    #[test]
    fn max_helpers_pick_the_worst_node() {
        let nodes = [
            NodeSample {
                cpu_percent: Some(10.0),
                heap_used_bytes: Some(50),
                heap_max_bytes: Some(200),
                disk_total_bytes: Some(100),
                disk_available_bytes: Some(50),
                ..NodeSample::default()
            },
            NodeSample {
                cpu_percent: Some(80.0),
                heap_percent: Some(60.0),
                disk_total_bytes: Some(100),
                disk_available_bytes: Some(10),
                ..NodeSample::default()
            },
            NodeSample {
                cpu_percent: Some(f64::NAN),
                ..NodeSample::default()
            },
        ];
        assert_eq!(max_cpu_percent(&nodes), Some(80.0));
        assert_eq!(max_heap_used_percent(&nodes), Some(60.0));
        assert_eq!(max_disk_used_percent(&nodes), Some(90.0));
        assert_eq!(max_cpu_percent(&[]), None);
    }

    mod properties {
        use super::*;
        use proptest::prelude::*;

        fn any_json() -> impl Strategy<Value = Value> {
            let leaf = prop_oneof![
                Just(Value::Null),
                any::<bool>().prop_map(Value::Bool),
                any::<i64>().prop_map(|number| Value::Number(number.into())),
                ".{0,12}".prop_map(Value::String),
            ];
            leaf.prop_recursive(3, 32, 4, |inner| {
                prop_oneof![
                    prop::collection::vec(inner.clone(), 0..3).prop_map(Value::Array),
                    prop::collection::vec((".{0,6}", inner), 0..3)
                        .prop_map(|entries| Value::Object(entries.into_iter().collect())),
                ]
            })
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(64))]

            #[test]
            fn parsers_never_panic_on_arbitrary_text(text in ".{0,200}") {
                let _ = parse_health(&text);
                let _ = parse_nodes_stats(&text);
                let _ = parse_indices_stats(&text);
                let _ = parse_index_health(&text);
                for end in 0..=text.len() {
                    if text.is_char_boundary(end) {
                        let prefix = &text[..end];
                        let _ = parse_health(prefix);
                        let _ = parse_nodes_stats(prefix);
                        let _ = parse_indices_stats(prefix);
                        let _ = parse_index_health(prefix);
                    }
                }
            }

            #[test]
            fn parsers_never_panic_on_arbitrary_json(value in any_json()) {
                let text = value.to_string();
                let _ = parse_health(&text);
                let _ = parse_nodes_stats(&text);
                let _ = parse_indices_stats(&text);
                let _ = parse_index_health(&text);
            }
        }
    }
}
