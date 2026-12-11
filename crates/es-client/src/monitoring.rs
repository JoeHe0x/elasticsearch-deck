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

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::Value;

use crate::Request;

/// Characters left unescaped in one path segment. An index name is user data, so everything else
/// (including `+`, `*` and `%`) is percent-encoded rather than interpreted by the URL.
const PATH_SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');
/// A cluster health colour. `Unknown` is separate from every real status so a failed or partial
/// response never reads as healthy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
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

/// One thread pool's counters from `_nodes/stats/thread_pool`. Rejected tasks are cumulative, so
/// the page compares two samples for the interval rate; active and queue are instantaneous.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThreadPoolStats {
    pub active: Option<u64>,
    pub queue: Option<u64>,
    pub rejected: Option<u64>,
    pub completed: Option<u64>,
    pub threads: Option<u64>,
}

/// One node's slice of `GET /_nodes/stats`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NodeSample {
    pub id: String,
    pub name: Option<String>,
    pub roles: Vec<String>,
    pub cpu_percent: Option<f64>,
    /// Load averages where the platform reports them. The one-minute value drives the overview;
    /// the longer windows are shown on the node detail page.
    pub load_average: Option<f64>,
    pub load_average_5m: Option<f64>,
    pub load_average_15m: Option<f64>,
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
    /// Cumulative time spent indexing and answering search requests. Together with the counters
    /// above they give the average latency of the operations in one sampling interval.
    pub indexing_time_millis: Option<u64>,
    pub search_time_millis: Option<u64>,
    /// The sum of `rejected` over all thread pools, when the response has a `thread_pool` object.
    pub rejected_total: Option<u64>,
    /// The instantaneous load of every pool, and the sums the node table can show in one cell.
    pub thread_active: Option<u64>,
    pub thread_queue: Option<u64>,
    pub thread_pools: BTreeMap<String, ThreadPoolStats>,
    /// Total GC time and count over every collector. Collector names differ between JVMs and ES
    /// versions, so the parser sums the object instead of naming collectors.
    pub gc_time_millis: Option<u64>,
    pub gc_count: Option<u64>,
    /// The same totals split into young and old collections when the collector names identify
    /// them. A JVM with unfamiliar names leaves these empty and the page falls back to the sums.
    pub gc_young_time_millis: Option<u64>,
    pub gc_young_count: Option<u64>,
    pub gc_old_time_millis: Option<u64>,
    pub gc_old_count: Option<u64>,
    /// Cumulative file-system I/O counters. They are kept as raw counters so the page can show
    /// both the node's lifetime totals and the interval rate.
    pub io_read_operations: Option<u64>,
    pub io_write_operations: Option<u64>,
    pub io_read_kilobytes: Option<u64>,
    pub io_write_kilobytes: Option<u64>,
    /// Node-level index stats: the detail page shows these without a second request.
    pub docs_count: Option<u64>,
    pub store_bytes: Option<u64>,
    pub segments_count: Option<u64>,
    pub merges_total: Option<u64>,
    pub merges_time_millis: Option<u64>,
    pub refresh_total: Option<u64>,
    pub refresh_time_millis: Option<u64>,
    pub flush_total: Option<u64>,
    pub flush_time_millis: Option<u64>,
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

/// The per-index fields from `GET /_stats` used by the index table and its detail page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexStatsRow {
    pub name: String,
    pub docs: Option<u64>,
    pub store_bytes: Option<u64>,
    /// Cumulative counters, kept so a later slow sample can compute the index's own throughput
    /// and average operation latency.
    pub indexing_total: Option<u64>,
    pub search_total: Option<u64>,
    pub indexing_time_millis: Option<u64>,
    pub search_time_millis: Option<u64>,
    pub merges_total: Option<u64>,
    pub merges_time_millis: Option<u64>,
    pub refresh_total: Option<u64>,
    pub refresh_time_millis: Option<u64>,
    pub flush_total: Option<u64>,
    pub flush_time_millis: Option<u64>,
    pub segments_count: Option<u64>,
}

/// One `_stats` response: the per-index rows plus the cluster-wide totals under `_all`. The totals
/// cost no extra request and fill the health band's documents and storage figures.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatsSample {
    pub rows: Vec<IndexStatsRow>,
    pub total_docs: Option<u64>,
    pub total_store_bytes: Option<u64>,
}

/// Per-index throughput and latency computed from two slow samples.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct IndexRate {
    pub indexing_per_sec: Option<f64>,
    pub search_per_sec: Option<f64>,
    pub indexing_latency_ms: Option<f64>,
    pub search_latency_ms: Option<f64>,
}

/// The per-index part of `GET /_cluster/health?level=indices`, and the same fields at shard level.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IndexHealth {
    pub status: HealthStatus,
    pub primary_shards: Option<u32>,
    pub replica_shards: Option<u32>,
    pub active_shards: Option<u32>,
    pub unassigned_shards: Option<u32>,
    pub unassigned_primary_shards: Option<u32>,
    pub relocating_shards: Option<u32>,
    pub initializing_shards: Option<u32>,
}

/// One row of the index table, merged from the slow `_stats` and per-index health responses.
/// An index that appears in only one response still gets a row. Throughput is filled by the UI
/// from [`index_rates`], because it needs the previous slow sample.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct IndexRow {
    pub name: String,
    pub health: HealthStatus,
    pub docs: Option<u64>,
    pub store_bytes: Option<u64>,
    pub primary_shards: Option<u32>,
    pub replica_shards: Option<u32>,
    pub active_shards: Option<u32>,
    pub unassigned_shards: Option<u32>,
    pub unassigned_primary_shards: Option<u32>,
    pub relocating_shards: Option<u32>,
    pub initializing_shards: Option<u32>,
    pub indexing_per_sec: Option<f64>,
    pub search_per_sec: Option<f64>,
    pub indexing_latency_ms: Option<f64>,
    pub search_latency_ms: Option<f64>,
    pub merges_total: Option<u64>,
    pub merges_time_millis: Option<u64>,
    pub refresh_total: Option<u64>,
    pub refresh_time_millis: Option<u64>,
    pub flush_total: Option<u64>,
    pub flush_time_millis: Option<u64>,
    pub segments_count: Option<u64>,
}

/// The state of one shard copy in `_stats?level=shards` or `_cluster/health?level=shards`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ShardState {
    Started,
    Initializing,
    Relocating,
    Unassigned,
    #[default]
    Unknown,
}

/// One shard copy in the index detail's shard table. `docs` and `store_bytes` are absent for an
/// unassigned copy, which has no stats yet.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShardRow {
    pub index: String,
    pub shard: u32,
    pub primary: bool,
    pub state: ShardState,
    pub node: Option<String>,
    pub docs: Option<u64>,
    pub store_bytes: Option<u64>,
}

/// One shard's counts from `_cluster/health?level=shards`. A shard can have several copies, so
/// these are counts rather than a single state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ShardHealth {
    pub primary_active: bool,
    pub active_shards: Option<u32>,
    pub unassigned_shards: Option<u32>,
    pub unassigned_primary_shards: Option<u32>,
    pub relocating_shards: Option<u32>,
    pub initializing_shards: Option<u32>,
}

/// Cluster-wide rates and pressure ratios from two node samples.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Rates {
    pub indexing_per_sec: Option<f64>,
    pub search_per_sec: Option<f64>,
    /// Average time per operation over the interval, in milliseconds. Undefined when no operation
    /// ran in the interval, so it is left empty rather than reported as zero.
    pub indexing_latency_ms: Option<f64>,
    pub search_latency_ms: Option<f64>,
    /// The share of wall-clock time spent in garbage collection, in percent.
    pub gc_percent: Option<f64>,
    pub gc_young_percent: Option<f64>,
    pub gc_old_percent: Option<f64>,
    pub rejected_per_sec: Option<f64>,
    /// File-system I/O rates from the node's cumulative read and write counters.
    pub io_read_ops_per_sec: Option<f64>,
    pub io_write_ops_per_sec: Option<f64>,
    pub io_read_kilobytes_per_sec: Option<f64>,
    pub io_write_kilobytes_per_sec: Option<f64>,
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

/// Per-index document, storage, throughput and merge/refresh/segment counters. Polled less often
/// than [`nodes_request`]; the extra metrics enlarge the response but stay on the slow tick.
pub fn stats_request() -> Request {
    get("_stats/docs,store,indexing,search,merge,refresh,flush,segments")
}

/// Per-index health, shaped as `{ "indices": { "<name>": { ... } } }`.
pub fn index_health_request() -> Request {
    get("_cluster/health?level=indices&filter_path=indices")
}

/// Shard-level health for one index: one entry per shard with the counts of active, relocating,
/// initializing and unassigned copies. Used by the index detail page, not by the polling loop.
pub fn shard_health_request(index: &str) -> Request {
    get(&format!(
        "_cluster/health/{}?level=shards&filter_path=indices",
        encode_path_segment(index)
    ))
}

/// Shard-level statistics for one index: routing (node, primary, state) plus documents and store
/// size. Used with [`shard_health_request`] so unassigned copies, which have no stats, still
/// appear in the table.
pub fn shard_stats_request(index: &str) -> Request {
    get(&format!(
        "{}/_stats?level=shards",
        encode_path_segment(index)
    ))
}

fn encode_path_segment(segment: &str) -> String {
    utf8_percent_encode(segment, PATH_SEGMENT).to_string()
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
    let pools = node.get("thread_pool").and_then(Value::as_object);
    let thread_pools: BTreeMap<String, ThreadPoolStats> = pools
        .map(|pools| {
            pools
                .iter()
                .map(|(name, pool)| {
                    (
                        name.clone(),
                        ThreadPoolStats {
                            active: as_u64(pool.get("active")),
                            queue: as_u64(pool.get("queue")),
                            rejected: as_u64(pool.get("rejected")),
                            completed: as_u64(pool.get("completed")),
                            threads: as_u64(pool.get("threads")),
                        },
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let rejected_total = pools.map(|pools| {
        sum_option(pools.values().map(|pool| as_u64(pool.get("rejected")))).unwrap_or(0)
    });
    let collectors = node
        .get("jvm")
        .and_then(|jvm| jvm.get("gc"))
        .and_then(|gc| gc.get("collectors"))
        .and_then(Value::as_object);
    let gc_time_millis =
        collectors.and_then(|collectors| sum_option(collectors.values().map(collector_time)));
    let gc_count =
        collectors.and_then(|collectors| sum_option(collectors.values().map(collector_count)));
    let (gc_young_time_millis, gc_young_count) =
        collectors.map(young_or_old("young")).unwrap_or_default();
    let (gc_old_time_millis, gc_old_count) =
        collectors.map(young_or_old("old")).unwrap_or_default();
    let io = node
        .get("fs")
        .and_then(|fs| fs.get("io_stats"))
        .and_then(|io| io.get("total"));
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
        load_average_5m: path_f64(node, &["os", "cpu", "load_average", "5m"]),
        load_average_15m: path_f64(node, &["os", "cpu", "load_average", "15m"]),
        heap_percent: path_f64(node, &["jvm", "mem", "heap_used_percent"]),
        heap_used_bytes: path_u64(node, &["jvm", "mem", "heap_used_in_bytes"]),
        heap_max_bytes: path_u64(node, &["jvm", "mem", "heap_max_in_bytes"]),
        disk_total_bytes: path_u64(node, &["fs", "total", "total_in_bytes"]),
        disk_available_bytes: path_u64(node, &["fs", "total", "available_in_bytes"]),
        indexing_total: path_u64(node, &["indices", "indexing", "index_total"]),
        search_total: path_u64(node, &["indices", "search", "query_total"]),
        indexing_time_millis: path_u64(node, &["indices", "indexing", "index_time_in_millis"]),
        search_time_millis: path_u64(node, &["indices", "search", "query_time_in_millis"]),
        rejected_total,
        thread_active: sum_option(thread_pools.values().map(|pool| pool.active)),
        thread_queue: sum_option(thread_pools.values().map(|pool| pool.queue)),
        thread_pools,
        gc_time_millis,
        gc_count,
        gc_young_time_millis,
        gc_young_count,
        gc_old_time_millis,
        gc_old_count,
        io_read_operations: io.and_then(|io| as_u64(io.get("read_operations"))),
        io_write_operations: io.and_then(|io| as_u64(io.get("write_operations"))),
        io_read_kilobytes: io.and_then(|io| as_u64(io.get("read_kilobytes"))),
        io_write_kilobytes: io.and_then(|io| as_u64(io.get("write_kilobytes"))),
        docs_count: path_u64(node, &["indices", "docs", "count"]),
        store_bytes: path_u64(node, &["indices", "store", "size_in_bytes"]),
        segments_count: path_u64(node, &["indices", "segments", "count"]),
        merges_total: path_u64(node, &["indices", "merges", "total"]),
        merges_time_millis: path_u64(node, &["indices", "merges", "total_time_in_millis"]),
        refresh_total: path_u64(node, &["indices", "refresh", "total"]),
        refresh_time_millis: path_u64(node, &["indices", "refresh", "total_time_in_millis"]),
        flush_total: path_u64(node, &["indices", "flush", "total"]),
        flush_time_millis: path_u64(node, &["indices", "flush", "total_time_in_millis"]),
    }
}

fn collector_time(collector: &Value) -> Option<u64> {
    as_u64(collector.get("collection_time_in_millis"))
}

fn collector_count(collector: &Value) -> Option<u64> {
    as_u64(collector.get("collection_count"))
}

/// Sums the collectors whose names identify a young or old generation. Names vary by JVM and ES
/// version, so this is a best-effort split; callers fall back to the totals when both are absent.
fn young_or_old(
    generation: &'static str,
) -> impl Fn(&serde_json::Map<String, Value>) -> (Option<u64>, Option<u64>) {
    move |collectors| {
        let matching: Vec<&Value> = collectors
            .iter()
            .filter(|(name, _)| name.to_ascii_lowercase().contains(generation))
            .map(|(_, collector)| collector)
            .collect();
        (
            sum_option(matching.iter().map(|collector| collector_time(collector))),
            sum_option(matching.iter().map(|collector| collector_count(collector))),
        )
    }
}

fn sum_option(values: impl Iterator<Item = Option<u64>>) -> Option<u64> {
    values.fold(None, |total, value| match value {
        Some(value) => Some(total.unwrap_or(0).saturating_add(value)),
        None => total,
    })
}

/// Reads the `indices` object of `GET /_stats`, sorted by name. Counters are read from `total`
/// when present and fall back to `primaries`; a missing or non-object `indices` key yields no rows.
pub fn parse_indices_stats(body: &str) -> Vec<IndexStatsRow> {
    parse_stats(body).rows
}

/// Reads a whole `_stats` response: the per-index rows and the `_all` totals. The cluster totals
/// are taken from `_all.total` (replicas included) so they agree with the rows, which also prefer
/// `total`.
pub fn parse_stats(body: &str) -> StatsSample {
    let value: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let Some(indices) = value.get("indices").and_then(Value::as_object) else {
        return StatsSample::default();
    };
    let mut rows: Vec<IndexStatsRow> = indices
        .iter()
        .map(|(name, index)| IndexStatsRow {
            name: name.clone(),
            docs: index_metric(index, &["docs", "count"]).and_then(number_u64),
            store_bytes: index_metric(index, &["store", "size_in_bytes"]).and_then(number_u64),
            indexing_total: index_metric(index, &["indexing", "index_total"]).and_then(number_u64),
            search_total: index_metric(index, &["search", "query_total"]).and_then(number_u64),
            indexing_time_millis: index_metric(index, &["indexing", "index_time_in_millis"])
                .and_then(number_u64),
            search_time_millis: index_metric(index, &["search", "query_time_in_millis"])
                .and_then(number_u64),
            merges_total: index_metric(index, &["merges", "total"]).and_then(number_u64),
            merges_time_millis: index_metric(index, &["merges", "total_time_in_millis"])
                .and_then(number_u64),
            refresh_total: index_metric(index, &["refresh", "total"]).and_then(number_u64),
            refresh_time_millis: index_metric(index, &["refresh", "total_time_in_millis"])
                .and_then(number_u64),
            flush_total: index_metric(index, &["flush", "total"]).and_then(number_u64),
            flush_time_millis: index_metric(index, &["flush", "total_time_in_millis"])
                .and_then(number_u64),
            segments_count: index_metric(index, &["segments", "count"]).and_then(number_u64),
        })
        .collect();
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    let all = value.get("_all").and_then(|all| all.get("total"));
    StatsSample {
        rows,
        total_docs: all
            .and_then(|all| all.get("docs"))
            .and_then(|docs| docs.get("count"))
            .and_then(number_u64),
        total_store_bytes: all
            .and_then(|all| all.get("store"))
            .and_then(|store| store.get("size_in_bytes"))
            .and_then(number_u64),
    }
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
                    active_shards: u32_at(index, "active_shards"),
                    unassigned_shards: u32_at(index, "unassigned_shards"),
                    unassigned_primary_shards: u32_at(index, "unassigned_primary_shards"),
                    relocating_shards: u32_at(index, "relocating_shards"),
                    initializing_shards: u32_at(index, "initializing_shards"),
                },
            )
        })
        .collect()
}

/// Reads the `indices.<name>.shards` object of `GET /{index}/_stats?level=shards`. One row is one
/// shard copy; the routing object supplies its node, primary flag and state.
pub fn parse_shard_stats(body: &str) -> Vec<ShardRow> {
    let value: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let Some(indices) = value.get("indices").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for (index, details) in indices {
        let Some(shards) = details.get("shards").and_then(Value::as_object) else {
            continue;
        };
        for (shard, copies) in shards {
            let Ok(shard) = shard.parse::<u32>() else {
                continue;
            };
            let Some(copies) = copies.as_array() else {
                continue;
            };
            for copy in copies {
                let routing = copy.get("routing");
                rows.push(ShardRow {
                    index: index.clone(),
                    shard,
                    primary: routing
                        .and_then(|routing| routing.get("primary"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    state: shard_state(routing.and_then(|routing| routing.get("state"))),
                    node: routing
                        .and_then(|routing| routing.get("node"))
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    docs: copy
                        .get("docs")
                        .and_then(|docs| docs.get("count"))
                        .and_then(number_u64),
                    store_bytes: copy
                        .get("store")
                        .and_then(|store| store.get("size_in_bytes"))
                        .and_then(number_u64),
                });
            }
        }
    }
    sort_shards(&mut rows);
    rows
}

/// Reads the `indices.<name>.shards` object of `GET /_cluster/health/{index}?level=shards`.
/// The inner map is keyed by shard number.
pub fn parse_shard_health(body: &str) -> BTreeMap<String, BTreeMap<u32, ShardHealth>> {
    let value: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let Some(indices) = value.get("indices").and_then(Value::as_object) else {
        return BTreeMap::new();
    };
    indices
        .iter()
        .map(|(index, details)| {
            let shards = details
                .get("shards")
                .and_then(Value::as_object)
                .map(|shards| {
                    shards
                        .iter()
                        .filter_map(|(shard, details)| {
                            Some((
                                shard.parse::<u32>().ok()?,
                                ShardHealth {
                                    primary_active: details
                                        .get("primary_active")
                                        .and_then(Value::as_bool)
                                        .unwrap_or(false),
                                    active_shards: u32_at(details, "active_shards"),
                                    unassigned_shards: u32_at(details, "unassigned_shards"),
                                    unassigned_primary_shards: u32_at(
                                        details,
                                        "unassigned_primary_shards",
                                    ),
                                    relocating_shards: u32_at(details, "relocating_shards"),
                                    initializing_shards: u32_at(details, "initializing_shards"),
                                },
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default();
            (index.clone(), shards)
        })
        .collect()
}

/// Joins shard stats with shard health. `_stats` only reports copies that exist, so the health
/// response supplies the unassigned ones: they are added as rows without a node, documents or
/// store size. When stats are unavailable the health counts still produce one row per shard so a
/// partial response is visible rather than an empty table.
pub fn merge_shards(
    index: &str,
    stats: Vec<ShardRow>,
    health: BTreeMap<u32, ShardHealth>,
) -> Vec<ShardRow> {
    let mut by_shard: BTreeMap<u32, Vec<ShardRow>> = BTreeMap::new();
    for row in stats {
        by_shard.entry(row.shard).or_default().push(row);
    }
    let mut rows = Vec::new();
    let mut shards: Vec<u32> = by_shard
        .keys()
        .copied()
        .chain(health.keys().copied())
        .collect();
    shards.sort_unstable();
    shards.dedup();
    for shard in shards {
        let copies = by_shard.remove(&shard).unwrap_or_default();
        let health = health.get(&shard).copied();
        if copies.is_empty() {
            if let Some(health) = health {
                rows.push(ShardRow {
                    index: index.to_owned(),
                    shard,
                    primary: true,
                    state: shard_state_from_health(health),
                    ..ShardRow::default()
                });
            }
            continue;
        }
        let mut primary_unassigned = health
            .and_then(|h| h.unassigned_primary_shards)
            .unwrap_or(0);
        let unassigned = health.and_then(|h| h.unassigned_shards).unwrap_or(0);
        for copy in &copies {
            if copy.state == ShardState::Unassigned && copy.primary {
                primary_unassigned = primary_unassigned.saturating_sub(1);
            }
        }
        rows.extend(copies);
        for _ in 0..primary_unassigned {
            rows.push(ShardRow {
                index: index.to_owned(),
                shard,
                primary: true,
                state: ShardState::Unassigned,
                ..ShardRow::default()
            });
        }
        let replica_unassigned = unassigned.saturating_sub(
            health
                .and_then(|h| h.unassigned_primary_shards)
                .unwrap_or(0),
        );
        for _ in 0..replica_unassigned {
            rows.push(ShardRow {
                index: index.to_owned(),
                shard,
                primary: false,
                state: ShardState::Unassigned,
                ..ShardRow::default()
            });
        }
    }
    sort_shards(&mut rows);
    rows
}

fn shard_state(value: Option<&Value>) -> ShardState {
    match value.and_then(Value::as_str) {
        Some(name) if name.eq_ignore_ascii_case("STARTED") => ShardState::Started,
        Some(name) if name.eq_ignore_ascii_case("INITIALIZING") => ShardState::Initializing,
        Some(name) if name.eq_ignore_ascii_case("RELOCATING") => ShardState::Relocating,
        Some(name) if name.eq_ignore_ascii_case("UNASSIGNED") => ShardState::Unassigned,
        _ => ShardState::Unknown,
    }
}

fn shard_state_from_health(health: ShardHealth) -> ShardState {
    if health.initializing_shards.unwrap_or(0) > 0 {
        ShardState::Initializing
    } else if health.relocating_shards.unwrap_or(0) > 0 {
        ShardState::Relocating
    } else if health.unassigned_shards.unwrap_or(0) > 0 && health.active_shards.unwrap_or(0) == 0 {
        ShardState::Unassigned
    } else if health.active_shards.unwrap_or(0) > 0 || health.primary_active {
        ShardState::Started
    } else {
        ShardState::Unknown
    }
}

fn sort_shards(rows: &mut [ShardRow]) {
    rows.sort_by(|a, b| {
        a.shard
            .cmp(&b.shard)
            .then_with(|| b.primary.cmp(&a.primary))
            // Unassigned copies sort after the copies that have a node and stats.
            .then_with(|| {
                (a.state == ShardState::Unassigned).cmp(&(b.state == ShardState::Unassigned))
            })
            .then_with(|| a.node.cmp(&b.node))
    });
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
                merges_total: stat.merges_total,
                merges_time_millis: stat.merges_time_millis,
                refresh_total: stat.refresh_total,
                refresh_time_millis: stat.refresh_time_millis,
                flush_total: stat.flush_total,
                flush_time_millis: stat.flush_time_millis,
                segments_count: stat.segments_count,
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
                row.active_shards = index_health.active_shards;
                row.unassigned_shards = index_health.unassigned_shards;
                row.unassigned_primary_shards = index_health.unassigned_primary_shards;
                row.relocating_shards = index_health.relocating_shards;
                row.initializing_shards = index_health.initializing_shards;
            }
            Entry::Vacant(slot) => {
                let name = slot.key().clone();
                slot.insert(IndexRow {
                    name,
                    health: index_health.status,
                    primary_shards: index_health.primary_shards,
                    replica_shards: index_health.replica_shards,
                    active_shards: index_health.active_shards,
                    unassigned_shards: index_health.unassigned_shards,
                    unassigned_primary_shards: index_health.unassigned_primary_shards,
                    relocating_shards: index_health.relocating_shards,
                    initializing_shards: index_health.initializing_shards,
                    ..IndexRow::default()
                });
            }
        }
    }
    rows.into_values().collect()
}

/// Turns the counters of two node samples into cluster-wide rates and pressure ratios. Nodes
/// present in only one sample are ignored, and a counter that went backwards (a node restarted, or
/// its stats were reset) is treated as no change instead of a negative rate. The elapsed time is
/// the wall-clock difference between the samples, so a paused page does not invent traffic when it
/// resumes.
///
/// Latency is weighted by operation count: the interval's total time is divided by its total
/// count, not averaged per node, so a busy node's latency is not diluted by idle ones.
pub fn rates(prev: &[NodeSample], cur: &[NodeSample], elapsed: Duration) -> Rates {
    let seconds = elapsed.as_secs_f64();
    if !seconds.is_finite() || seconds <= 0.0 {
        return Rates::default();
    }
    let before: HashMap<&str, &NodeSample> = prev.iter().map(|n| (n.id.as_str(), n)).collect();
    let mut indexing = Counter::default();
    let mut search = Counter::default();
    let mut gc_time = None;
    let mut gc_young_time = None;
    let mut gc_old_time = None;
    let mut rejected = None;
    let mut io_read_operations = None;
    let mut io_write_operations = None;
    let mut io_read_kilobytes = None;
    let mut io_write_kilobytes = None;
    for node in cur {
        let Some(previous) = before.get(node.id.as_str()) else {
            continue;
        };
        indexing.add(node.indexing_total, previous.indexing_total);
        indexing.add_time(node.indexing_time_millis, previous.indexing_time_millis);
        search.add(node.search_total, previous.search_total);
        search.add_time(node.search_time_millis, previous.search_time_millis);
        add_total(
            &mut gc_time,
            delta(node.gc_time_millis, previous.gc_time_millis),
        );
        add_total(
            &mut gc_young_time,
            delta(node.gc_young_time_millis, previous.gc_young_time_millis),
        );
        add_total(
            &mut gc_old_time,
            delta(node.gc_old_time_millis, previous.gc_old_time_millis),
        );
        add_total(
            &mut rejected,
            delta(node.rejected_total, previous.rejected_total),
        );
        add_total(
            &mut io_read_operations,
            delta(node.io_read_operations, previous.io_read_operations),
        );
        add_total(
            &mut io_write_operations,
            delta(node.io_write_operations, previous.io_write_operations),
        );
        add_total(
            &mut io_read_kilobytes,
            delta(node.io_read_kilobytes, previous.io_read_kilobytes),
        );
        add_total(
            &mut io_write_kilobytes,
            delta(node.io_write_kilobytes, previous.io_write_kilobytes),
        );
    }
    Rates {
        indexing_per_sec: indexing.per_second(seconds),
        search_per_sec: search.per_second(seconds),
        indexing_latency_ms: indexing.latency_ms(),
        search_latency_ms: search.latency_ms(),
        gc_percent: gc_percent(gc_time, elapsed),
        gc_young_percent: gc_percent(gc_young_time, elapsed),
        gc_old_percent: gc_percent(gc_old_time, elapsed),
        rejected_per_sec: per_second(rejected, seconds),
        io_read_ops_per_sec: per_second(io_read_operations, seconds),
        io_write_ops_per_sec: per_second(io_write_operations, seconds),
        io_read_kilobytes_per_sec: per_second(io_read_kilobytes, seconds),
        io_write_kilobytes_per_sec: per_second(io_write_kilobytes, seconds),
    }
}

/// The same rate calculation as [`rates`], kept per node id. A node table shows one row per node,
/// so the cluster total alone cannot fill its throughput and pressure columns. Nodes whose ids do
/// not appear in both samples have no rate: a node that just joined has no counter history yet.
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
            let indexing = delta(node.indexing_total, previous.indexing_total);
            let search = delta(node.search_total, previous.search_total);
            Some((
                node.id.clone(),
                Rates {
                    indexing_per_sec: per_second(indexing, seconds),
                    search_per_sec: per_second(search, seconds),
                    indexing_latency_ms: latency(
                        delta(node.indexing_time_millis, previous.indexing_time_millis),
                        indexing,
                    ),
                    search_latency_ms: latency(
                        delta(node.search_time_millis, previous.search_time_millis),
                        search,
                    ),
                    gc_percent: gc_percent(
                        delta(node.gc_time_millis, previous.gc_time_millis),
                        elapsed,
                    ),
                    gc_young_percent: gc_percent(
                        delta(node.gc_young_time_millis, previous.gc_young_time_millis),
                        elapsed,
                    ),
                    gc_old_percent: gc_percent(
                        delta(node.gc_old_time_millis, previous.gc_old_time_millis),
                        elapsed,
                    ),
                    rejected_per_sec: per_second(
                        delta(node.rejected_total, previous.rejected_total),
                        seconds,
                    ),
                    io_read_ops_per_sec: per_second(
                        delta(node.io_read_operations, previous.io_read_operations),
                        seconds,
                    ),
                    io_write_ops_per_sec: per_second(
                        delta(node.io_write_operations, previous.io_write_operations),
                        seconds,
                    ),
                    io_read_kilobytes_per_sec: per_second(
                        delta(node.io_read_kilobytes, previous.io_read_kilobytes),
                        seconds,
                    ),
                    io_write_kilobytes_per_sec: per_second(
                        delta(node.io_write_kilobytes, previous.io_write_kilobytes),
                        seconds,
                    ),
                },
            ))
        })
        .collect()
}

/// Per-index throughput between two slow samples. Indices present in only one sample have no
/// rate; the same counter-reset and zero-elapsed rules as [`rates`] apply.
pub fn index_rates(
    prev: &[IndexStatsRow],
    cur: &[IndexStatsRow],
    elapsed: Duration,
) -> HashMap<String, IndexRate> {
    let seconds = elapsed.as_secs_f64();
    if !seconds.is_finite() || seconds <= 0.0 {
        return HashMap::new();
    }
    let before: HashMap<&str, &IndexStatsRow> = prev.iter().map(|n| (n.name.as_str(), n)).collect();
    cur.iter()
        .filter_map(|index| {
            let previous = before.get(index.name.as_str())?;
            let indexing = delta(index.indexing_total, previous.indexing_total);
            let search = delta(index.search_total, previous.search_total);
            Some((
                index.name.clone(),
                IndexRate {
                    indexing_per_sec: per_second(indexing, seconds),
                    search_per_sec: per_second(search, seconds),
                    indexing_latency_ms: latency(
                        delta(index.indexing_time_millis, previous.indexing_time_millis),
                        indexing,
                    ),
                    search_latency_ms: latency(
                        delta(index.search_time_millis, previous.search_time_millis),
                        search,
                    ),
                },
            ))
        })
        .collect()
}

/// One counter pair's deltas over an interval: enough to compute both a rate and an average
/// latency that weights each operation equally.
#[derive(Default)]
struct Counter {
    count: Option<u64>,
    time: Option<u64>,
}

impl Counter {
    fn add(&mut self, now: Option<u64>, then: Option<u64>) {
        add_total(&mut self.count, delta(now, then));
    }

    fn add_time(&mut self, now: Option<u64>, then: Option<u64>) {
        add_total(&mut self.time, delta(now, then));
    }

    fn per_second(&self, seconds: f64) -> Option<f64> {
        per_second(self.count, seconds)
    }

    fn latency_ms(&self) -> Option<f64> {
        latency(self.time, self.count)
    }
}

/// How many tasks each thread pool of one node rejected between two samples of that node. The
/// counters are cumulative since the node started, so this is a difference: a pool whose counter
/// went backwards (the node restarted) counts as no rejections instead of a wrapped number, and a
/// pool missing from either sample, or without a `rejected` counter, is left out rather than
/// reported as zero.
pub fn pool_rejections(previous: &NodeSample, current: &NodeSample) -> BTreeMap<String, u64> {
    current
        .thread_pools
        .iter()
        .filter_map(|(name, pool)| {
            let before = previous.thread_pools.get(name)?;
            Some((name.clone(), delta(pool.rejected, before.rejected)?))
        })
        .collect()
}

/// The rejections of every node present in both samples, summed. `None` when no such node reports
/// a thread pool, so a cluster that does not expose the counters is not shown as having none.
pub fn cluster_rejections(previous: &[NodeSample], current: &[NodeSample]) -> Option<u64> {
    let before: HashMap<&str, &NodeSample> = previous.iter().map(|n| (n.id.as_str(), n)).collect();
    let mut total = None;
    for node in current {
        if let Some(earlier) = before.get(node.id.as_str()) {
            add_total(
                &mut total,
                delta(node.rejected_total, earlier.rejected_total),
            );
        }
    }
    total
}

fn add_total(total: &mut Option<u64>, value: Option<u64>) {
    if let Some(value) = value {
        *total = Some(total.unwrap_or(0).saturating_add(value));
    }
}

fn delta(now: Option<u64>, then: Option<u64>) -> Option<u64> {
    Some(now?.saturating_sub(then?))
}

fn per_second(count: Option<u64>, seconds: f64) -> Option<f64> {
    Some(count? as f64 / seconds)
}

/// Average time per operation. An interval with no operation has no meaningful average, so it
/// stays empty; a zero would draw a latency drop that did not happen.
fn latency(time_millis: Option<u64>, count: Option<u64>) -> Option<f64> {
    let count = count?;
    if count == 0 {
        return None;
    }
    Some(time_millis? as f64 / count as f64)
}

fn gc_percent(time_millis: Option<u64>, elapsed: Duration) -> Option<f64> {
    let elapsed_millis = elapsed.as_secs_f64() * 1000.0;
    if !elapsed_millis.is_finite() || elapsed_millis <= 0.0 {
        return None;
    }
    Some(time_millis? as f64 / elapsed_millis * 100.0)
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

pub(crate) fn status_of(value: Option<&Value>) -> HealthStatus {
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
                "os": { "cpu": { "percent": 42, "load_average": { "1m": 1.5, "5m": 1.2, "15m": 0.8 } } },
                "jvm": {
                    "mem": {
                        "heap_used_percent": 55,
                        "heap_used_in_bytes": 100,
                        "heap_max_in_bytes": 200
                    },
                    "gc": { "collectors": {
                        "young": { "collection_count": 3, "collection_time_in_millis": 40 },
                        "old": { "collection_count": 1, "collection_time_in_millis": 10 },
                        "G1 Concurrent GC": { "collection_count": 2, "collection_time_in_millis": 5 }
                    } }
                },
                "fs": {
                    "total": {
                        "total_in_bytes": 1000,
                        "available_in_bytes": 250
                    },
                    "io_stats": { "total": {
                        "read_operations": 20,
                        "write_operations": 30,
                        "read_kilobytes": 400,
                        "write_kilobytes": 500
                    } }
                },
                "indices": {
                    "indexing": { "index_total": 100, "index_time_in_millis": 250 },
                    "search": { "query_total": 50, "query_time_in_millis": 100 },
                    "docs": { "count": 77 },
                    "store": { "size_in_bytes": 888 },
                    "segments": { "count": 4 },
                    "merges": { "total": 6, "total_time_in_millis": 60 },
                    "refresh": { "total": 7, "total_time_in_millis": 70 },
                    "flush": { "total": 8, "total_time_in_millis": 80 }
                },
                "thread_pool": {
                    "write": { "active": 2, "queue": 1, "rejected": 2, "completed": 10, "threads": 4 },
                    "search": { "active": 3, "queue": 2, "rejected": 3, "completed": 20, "threads": 6 }
                }
            },
            "n2": { "name": "node-2" }
        }
    }"#;

    const INDICES: &str = r#"{
        "_all": { "total": {
            "docs": { "count": 15 },
            "store": { "size_in_bytes": 150 }
        } },
        "indices": {
            "b": { "primaries": {
                "docs": { "count": 5 },
                "store": { "size_in_bytes": "50" }
            } },
            "a": { "total": {
                "docs": { "count": 10 },
                "store": { "size_in_bytes": 100 },
                "indexing": { "index_total": 7, "index_time_in_millis": 70 },
                "search": { "query_total": 3, "query_time_in_millis": 30 },
                "merges": { "total": 2, "total_time_in_millis": 20 },
                "refresh": { "total": 4, "total_time_in_millis": 40 },
                "flush": { "total": 5, "total_time_in_millis": 50 },
                "segments": { "count": 6 }
            } }
        }
    }"#;

    const INDEX_HEALTH: &str = r#"{
        "indices": {
            "a": {
                "status": "green",
                "number_of_shards": 2,
                "number_of_replicas": 1,
                "active_shards": 3,
                "unassigned_shards": 0,
                "unassigned_primary_shards": 0,
                "relocating_shards": 0,
                "initializing_shards": 0
            },
            "c": { "status": "red", "unassigned_shards": 2, "unassigned_primary_shards": 1 }
        }
    }"#;

    const SHARD_STATS: &str = r#"{
        "indices": {
            "a": { "shards": {
                "0": [
                    { "routing": { "node": "n1", "primary": true, "state": "STARTED" },
                      "docs": { "count": 10 }, "store": { "size_in_bytes": 100 } },
                    { "routing": { "node": "n2", "primary": false, "state": "STARTED" },
                      "docs": { "count": 10 }, "store": { "size_in_bytes": 100 } }
                ],
                "1": [
                    { "routing": { "node": "n1", "primary": true, "state": "STARTED" },
                      "docs": { "count": 5 }, "store": { "size_in_bytes": 50 } }
                ]
            } }
        }
    }"#;

    const SHARD_HEALTH: &str = r#"{
        "indices": {
            "a": { "shards": {
                "0": { "primary_active": true, "active_shards": 2, "unassigned_shards": 1,
                       "unassigned_primary_shards": 0, "relocating_shards": 0, "initializing_shards": 0 },
                "1": { "primary_active": true, "active_shards": 1, "unassigned_shards": 0,
                       "unassigned_primary_shards": 0, "relocating_shards": 0, "initializing_shards": 0 }
            } }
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
            (
                stats_request(),
                "_stats/docs,store,indexing,search,merge,refresh,flush,segments",
            ),
            (
                index_health_request(),
                "_cluster/health?level=indices&filter_path=indices",
            ),
            (
                shard_health_request("a+b"),
                "_cluster/health/a%2Bb?level=shards&filter_path=indices",
            ),
            (shard_stats_request("a+b"), "a%2Bb/_stats?level=shards"),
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
        assert_eq!(first.load_average_5m, Some(1.2));
        assert_eq!(first.load_average_15m, Some(0.8));
        assert_eq!(first.heap_percent, Some(55.0));
        assert_eq!(first.heap_used_percent(), Some(55.0));
        assert_eq!(first.heap_used_bytes, Some(100));
        assert_eq!(first.heap_max_bytes, Some(200));
        assert_eq!(first.disk_total_bytes, Some(1000));
        assert_eq!(first.disk_available_bytes, Some(250));
        assert_eq!(first.disk_used_percent(), Some(75.0));
        assert_eq!(first.indexing_total, Some(100));
        assert_eq!(first.search_total, Some(50));
        assert_eq!(first.indexing_time_millis, Some(250));
        assert_eq!(first.search_time_millis, Some(100));
        assert_eq!(first.rejected_total, Some(5));
        assert_eq!(
            first.gc_time_millis,
            Some(55),
            "every collector counts, whatever the JVM names them"
        );
        assert_eq!(first.gc_count, Some(6));
        assert_eq!(first.gc_young_time_millis, Some(40));
        assert_eq!(first.gc_young_count, Some(3));
        assert_eq!(first.gc_old_time_millis, Some(10));
        assert_eq!(first.gc_old_count, Some(1));
        assert_eq!(first.thread_active, Some(5));
        assert_eq!(first.thread_queue, Some(3));
        assert_eq!(first.thread_pools["write"].completed, Some(10));
        assert_eq!(first.thread_pools["search"].threads, Some(6));
        assert_eq!(first.io_read_operations, Some(20));
        assert_eq!(first.io_write_operations, Some(30));
        assert_eq!(first.io_read_kilobytes, Some(400));
        assert_eq!(first.io_write_kilobytes, Some(500));
        assert_eq!(first.docs_count, Some(77));
        assert_eq!(first.store_bytes, Some(888));
        assert_eq!(first.segments_count, Some(4));
        assert_eq!(first.merges_total, Some(6));
        assert_eq!(first.merges_time_millis, Some(60));
        assert_eq!(first.refresh_total, Some(7));
        assert_eq!(first.refresh_time_millis, Some(70));
        assert_eq!(first.flush_total, Some(8));
        assert_eq!(first.flush_time_millis, Some(80));

        let second = &nodes[1];
        assert_eq!(second.id, "n2");
        assert!(second.roles.is_empty());
        assert_eq!(second.cpu_percent, None);
        assert_eq!(second.heap_used_percent(), None);
        assert_eq!(second.disk_used_percent(), None);
        assert_eq!(second.rejected_total, None);
        assert_eq!(second.gc_time_millis, None);
        assert_eq!(second.gc_count, None);
        assert_eq!(second.gc_young_time_millis, None);
        assert_eq!(second.thread_pools.len(), 0);
        assert_eq!(second.io_read_operations, None);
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
        assert_eq!(rows[0].indexing_total, Some(7));
        assert_eq!(rows[0].search_total, Some(3));
        assert_eq!(rows[0].indexing_time_millis, Some(70));
        assert_eq!(rows[0].search_time_millis, Some(30));
        assert_eq!(rows[0].merges_total, Some(2));
        assert_eq!(rows[0].merges_time_millis, Some(20));
        assert_eq!(rows[0].refresh_total, Some(4));
        assert_eq!(rows[0].refresh_time_millis, Some(40));
        assert_eq!(rows[0].flush_total, Some(5));
        assert_eq!(rows[0].flush_time_millis, Some(50));
        assert_eq!(rows[0].segments_count, Some(6));
        assert_eq!(rows[1].name, "b");
        assert_eq!(rows[1].docs, Some(5));
        assert_eq!(rows[1].store_bytes, Some(50));
        assert_eq!(rows[1].indexing_total, None);
    }

    #[test]
    fn parses_the_cluster_totals_beside_the_rows() {
        let stats = parse_stats(INDICES);
        assert_eq!(stats.rows.len(), 2);
        assert_eq!(stats.total_docs, Some(15));
        assert_eq!(stats.total_store_bytes, Some(150));

        let without_all = parse_stats(r#"{"indices":{}}"#);
        assert!(without_all.rows.is_empty());
        assert_eq!(without_all.total_docs, None);
        assert_eq!(without_all.total_store_bytes, None);
        assert_eq!(parse_stats("not json"), StatsSample::default());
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
        assert_eq!(a.active_shards, Some(3));
        assert_eq!(a.unassigned_shards, Some(0));
        let c = health.get("c").unwrap();
        assert_eq!(c.status, HealthStatus::Red);
        assert_eq!(c.primary_shards, None);
        assert_eq!(c.unassigned_shards, Some(2));
        assert_eq!(c.unassigned_primary_shards, Some(1));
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
        assert_eq!(rows[0].active_shards, Some(3));
        assert_eq!(rows[0].unassigned_shards, Some(0));

        assert_eq!(rows[1].health, HealthStatus::Unknown);
        assert_eq!(rows[1].docs, Some(5));
        assert_eq!(rows[1].primary_shards, None);

        assert_eq!(rows[2].health, HealthStatus::Red);
        assert_eq!(rows[2].docs, None);
        assert_eq!(rows[2].store_bytes, None);
    }

    #[test]
    fn parses_and_merges_shards() {
        let stats = parse_shard_stats(SHARD_STATS);
        assert_eq!(stats.len(), 3);
        assert_eq!(stats[0].shard, 0);
        assert!(stats[0].primary);
        assert_eq!(stats[0].state, ShardState::Started);
        assert_eq!(stats[0].node.as_deref(), Some("n1"));
        assert_eq!(stats[0].docs, Some(10));
        assert_eq!(stats[0].store_bytes, Some(100));

        let health = parse_shard_health(SHARD_HEALTH);
        let rows = merge_shards("a", stats, health.get("a").cloned().unwrap_or_default());
        assert_eq!(rows.len(), 4, "two copies plus one unassigned replica");
        assert_eq!(rows[2].shard, 0);
        assert!(!rows[2].primary);
        assert_eq!(rows[2].state, ShardState::Unassigned);
        assert_eq!(rows[2].node, None);
        assert_eq!(rows[2].docs, None);

        // A failed stats request still leaves the health counts visible.
        let health_only = merge_shards(
            "a",
            Vec::new(),
            health.get("a").cloned().unwrap_or_default(),
        );
        assert_eq!(health_only.len(), 2);
        assert_eq!(health_only[0].state, ShardState::Started);
        assert!(health_only[0].node.is_none());

        assert!(parse_shard_stats("not json").is_empty());
        assert!(parse_shard_health("not json").is_empty());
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

    /// Latency is the interval's total time over its total operation count. Averaging the nodes'
    /// own averages would let a busy but fast node hide behind an idle one.
    #[test]
    fn latency_is_weighted_by_operation_count() {
        let before = [
            NodeSample {
                id: "a".into(),
                indexing_total: Some(0),
                indexing_time_millis: Some(0),
                search_total: Some(0),
                search_time_millis: Some(0),
                ..NodeSample::default()
            },
            NodeSample {
                id: "b".into(),
                indexing_total: Some(0),
                indexing_time_millis: Some(0),
                search_total: Some(0),
                search_time_millis: Some(0),
                ..NodeSample::default()
            },
        ];
        let after = [
            NodeSample {
                id: "a".into(),
                // 10 operations, 100 ms: 10 ms each.
                indexing_total: Some(10),
                indexing_time_millis: Some(100),
                // 10 searches, 100 ms.
                search_total: Some(10),
                search_time_millis: Some(100),
                ..NodeSample::default()
            },
            NodeSample {
                id: "b".into(),
                // 90 operations, 90 ms: 1 ms each.
                indexing_total: Some(90),
                indexing_time_millis: Some(90),
                // 90 searches, 90 ms.
                search_total: Some(90),
                search_time_millis: Some(90),
                ..NodeSample::default()
            },
        ];
        let rates = rates(&before, &after, Duration::from_secs(5));
        assert_eq!(rates.indexing_latency_ms, Some(1.9));
        assert_eq!(rates.search_latency_ms, Some(1.9));
        assert_eq!(rates.indexing_per_sec, Some(20.0));

        let per_node = node_rates(&before, &after, Duration::from_secs(5));
        assert_eq!(per_node["a"].indexing_latency_ms, Some(10.0));
        assert_eq!(per_node["b"].indexing_latency_ms, Some(1.0));
    }

    /// No operation in the interval has no average latency; zero would draw a dip that did not
    /// happen.
    #[test]
    fn latency_is_absent_when_nothing_ran() {
        let before = [NodeSample {
            id: "a".into(),
            indexing_total: Some(10),
            indexing_time_millis: Some(100),
            ..NodeSample::default()
        }];
        let after = [NodeSample {
            id: "a".into(),
            indexing_total: Some(10),
            indexing_time_millis: Some(100),
            ..NodeSample::default()
        }];
        let rates = rates(&before, &after, Duration::from_secs(5));
        assert_eq!(rates.indexing_per_sec, Some(0.0));
        assert_eq!(rates.indexing_latency_ms, None);
    }

    #[test]
    fn gc_and_rejections_are_ratios_over_the_interval() {
        let before = [NodeSample {
            id: "a".into(),
            gc_time_millis: Some(100),
            gc_count: Some(1),
            rejected_total: Some(10),
            ..NodeSample::default()
        }];
        let after = [NodeSample {
            id: "a".into(),
            gc_time_millis: Some(600),
            gc_count: Some(4),
            rejected_total: Some(30),
            ..NodeSample::default()
        }];
        let rates = rates(&before, &after, Duration::from_secs(5));
        assert_eq!(rates.gc_percent, Some(10.0), "500 ms of GC in 5000 ms");
        assert_eq!(rates.rejected_per_sec, Some(4.0));

        let per_node = node_rates(&before, &after, Duration::from_secs(5));
        assert_eq!(per_node["a"].gc_percent, Some(10.0));
        assert_eq!(per_node["a"].rejected_per_sec, Some(4.0));
    }

    fn pools(entries: &[(&str, Option<u64>)]) -> BTreeMap<String, ThreadPoolStats> {
        entries
            .iter()
            .map(|(name, rejected)| {
                (
                    (*name).to_string(),
                    ThreadPoolStats {
                        rejected: *rejected,
                        ..ThreadPoolStats::default()
                    },
                )
            })
            .collect()
    }

    #[test]
    fn pool_rejections_are_the_difference_per_pool() {
        let before = NodeSample {
            thread_pools: pools(&[("write", Some(5)), ("search", Some(0)), ("get", Some(9))]),
            ..NodeSample::default()
        };
        let after = NodeSample {
            thread_pools: pools(&[
                ("write", Some(17)),
                ("search", Some(0)),
                // The counter went backwards: the node restarted, so nothing was rejected here.
                ("get", Some(2)),
                // No earlier value and no counter: neither is a zero.
                ("flush", Some(4)),
                ("snapshot", None),
            ]),
            ..NodeSample::default()
        };
        let changes = pool_rejections(&before, &after);
        assert_eq!(changes.get("write"), Some(&12));
        assert_eq!(changes.get("search"), Some(&0));
        assert_eq!(changes.get("get"), Some(&0));
        assert_eq!(
            changes.get("flush"),
            None,
            "a new pool has no earlier value"
        );
        assert_eq!(changes.get("snapshot"), None, "no counter is not zero");
        assert!(pool_rejections(&NodeSample::default(), &after).is_empty());
    }

    #[test]
    fn cluster_rejections_sum_the_nodes_present_in_both_samples() {
        let node = |id: &str, rejected| NodeSample {
            id: id.into(),
            rejected_total: rejected,
            ..NodeSample::default()
        };
        let before = [
            node("a", Some(10)),
            node("b", Some(3)),
            node("gone", Some(99)),
        ];
        let after = [
            node("a", Some(14)),
            node("b", Some(3)),
            node("new", Some(50)),
        ];
        assert_eq!(
            cluster_rejections(&before, &after),
            Some(4),
            "a node that joined or left has no difference"
        );
        assert_eq!(
            cluster_rejections(&[node("a", None)], &[node("a", None)]),
            None,
            "nodes without thread pool stats are not a cluster with no rejections"
        );
        assert_eq!(cluster_rejections(&[], &after), None);
    }

    #[test]
    fn index_rates_compare_two_slow_samples() {
        let stats = parse_stats(INDICES);
        let later = StatsSample {
            rows: vec![
                IndexStatsRow {
                    name: "a".into(),
                    indexing_total: Some(17),
                    search_total: Some(13),
                    indexing_time_millis: Some(170),
                    search_time_millis: Some(80),
                    ..IndexStatsRow::default()
                },
                IndexStatsRow {
                    name: "b".into(),
                    indexing_total: Some(15),
                    search_total: Some(5),
                    ..IndexStatsRow::default()
                },
                IndexStatsRow {
                    name: "new".into(),
                    indexing_total: Some(100),
                    search_total: Some(100),
                    ..IndexStatsRow::default()
                },
            ],
            ..StatsSample::default()
        };
        let rates = index_rates(&stats.rows, &later.rows, Duration::from_secs(5));
        assert_eq!(rates["a"].indexing_per_sec, Some(2.0));
        assert_eq!(rates["a"].search_per_sec, Some(2.0));
        assert_eq!(rates["a"].indexing_latency_ms, Some(10.0));
        assert_eq!(rates["a"].search_latency_ms, Some(5.0));
        assert_eq!(
            rates["b"].indexing_per_sec, None,
            "b had no indexing counter in the first sample"
        );
        assert_eq!(rates["b"].search_per_sec, None);
        assert!(!rates.contains_key("new"), "a new index has no history");
        assert!(index_rates(&stats.rows, &later.rows, Duration::ZERO).is_empty());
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
                let _ = parse_stats(&text);
                let _ = parse_index_health(&text);
                let _ = parse_shard_stats(&text);
                let _ = parse_shard_health(&text);
                for end in 0..=text.len() {
                    if text.is_char_boundary(end) {
                        let prefix = &text[..end];
                        let _ = parse_health(prefix);
                        let _ = parse_nodes_stats(prefix);
                        let _ = parse_indices_stats(prefix);
                        let _ = parse_stats(prefix);
                        let _ = parse_index_health(prefix);
                        let _ = parse_shard_stats(prefix);
                        let _ = parse_shard_health(prefix);
                    }
                }
            }

            #[test]
            fn parsers_never_panic_on_arbitrary_json(value in any_json()) {
                let text = value.to_string();
                let _ = parse_health(&text);
                let _ = parse_nodes_stats(&text);
                let _ = parse_indices_stats(&text);
                let _ = parse_stats(&text);
                let _ = parse_index_health(&text);
                let _ = parse_shard_stats(&text);
                let _ = parse_shard_health(&text);
            }
        }
    }
}
