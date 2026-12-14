//! Parsers checked against responses captured from real single-node clusters.
//!
//! The raw captures are sanitized by `sanitize.py` at capture time (see the fixture README):
//! node identity and paths are replaced, and only the two test indices are kept. The fixtures
//! are committed so the parser is exercised against response shapes that were not written by
//! hand. The cluster integration test in `it_cluster.rs` checks the same endpoints live.
#![allow(clippy::expect_used, reason = "test helpers assert by panicking")]

use es_client::monitoring::{
    HealthStatus, merge_indices, parse_health, parse_index_health, parse_indices_stats,
    parse_nodes_stats,
};

const HEALTH_7X: &str = include_str!("fixtures/monitoring/7x/health.json");
const NODES_7X: &str = include_str!("fixtures/monitoring/7x/nodes.json");
const STATS_7X: &str = include_str!("fixtures/monitoring/7x/stats.json");
const INDEX_HEALTH_7X: &str = include_str!("fixtures/monitoring/7x/index_health.json");

const HEALTH_8X: &str = include_str!("fixtures/monitoring/8x/health.json");
const NODES_8X: &str = include_str!("fixtures/monitoring/8x/nodes.json");
const STATS_8X: &str = include_str!("fixtures/monitoring/8x/stats.json");
const INDEX_HEALTH_8X: &str = include_str!("fixtures/monitoring/8x/index_health.json");

/// Every field the Monitoring page reads is present in both captured versions. The values differ
/// between clusters, so this checks presence and the one-document index that was set up before the
/// capture, not absolute numbers.
fn check_cluster(label: &str, health: &str, nodes: &str, stats: &str, index_health: &str) {
    let health = parse_health(health).unwrap_or_else(|| panic!("{label}: health did not parse"));
    assert_eq!(health.status, HealthStatus::Green, "{label}");
    assert_eq!(health.nodes, Some(1), "{label}");
    assert_eq!(health.data_nodes, Some(1), "{label}");
    assert!(health.active_shards.is_some(), "{label}");
    assert!(health.active_shards_percent.is_some(), "{label}");

    let nodes = parse_nodes_stats(nodes);
    assert_eq!(nodes.len(), 1, "{label}");
    let node = &nodes[0];
    assert_eq!(node.id, "it-node-1", "{label}");
    assert_eq!(node.name.as_deref(), Some("it-node-1"), "{label}");
    assert!(!node.roles.is_empty(), "{label}: no roles");
    assert!(node.cpu_percent.is_some(), "{label}: no cpu");
    assert!(
        node.heap_used_percent().is_some(),
        "{label}: no heap percent"
    );
    assert!(
        node.disk_used_percent().is_some(),
        "{label}: no disk percent"
    );
    assert!(node.indexing_total.is_some(), "{label}: no indexing count");
    assert!(node.search_total.is_some(), "{label}: no search count");
    assert!(node.rejected_total.is_some(), "{label}: no thread pools");

    let stats = parse_indices_stats(stats);
    assert_eq!(
        stats
            .iter()
            .map(|row| row.name.as_str())
            .collect::<Vec<_>>(),
        ["it-cluster-a", "it-cluster-b"],
        "{label}"
    );
    assert_eq!(stats[0].docs, Some(2), "{label}");
    assert!(
        stats[0].store_bytes.is_some_and(|bytes| bytes > 0),
        "{label}"
    );
    assert_eq!(stats[1].docs, Some(0), "{label}");

    let index_health = parse_index_health(index_health);
    assert_eq!(index_health.len(), 2, "{label}");
    let a = index_health.get("it-cluster-a").expect("it-cluster-a");
    assert_eq!(a.status, HealthStatus::Green, "{label}");
    assert_eq!(a.primary_shards, Some(1), "{label}");
    assert_eq!(a.replica_shards, Some(0), "{label}");
    let b = index_health.get("it-cluster-b").expect("it-cluster-b");
    assert_eq!(b.primary_shards, Some(2), "{label}");

    let rows = merge_indices(stats, index_health);
    assert_eq!(rows.len(), 2, "{label}");
    let a = rows
        .iter()
        .find(|row| row.name == "it-cluster-a")
        .expect("it-cluster-a row");
    assert_eq!(a.health, HealthStatus::Green, "{label}");
    assert_eq!(a.docs, Some(2), "{label}");
    assert!(a.store_bytes.is_some_and(|bytes| bytes > 0), "{label}");
    assert_eq!(a.primary_shards, Some(1), "{label}");
    assert_eq!(a.replica_shards, Some(0), "{label}");
    let b = rows
        .iter()
        .find(|row| row.name == "it-cluster-b")
        .expect("it-cluster-b row");
    assert_eq!(b.docs, Some(0), "{label}");
    assert_eq!(b.primary_shards, Some(2), "{label}");
}

#[test]
fn a_real_7x_cluster_response_parses() {
    check_cluster("7.x", HEALTH_7X, NODES_7X, STATS_7X, INDEX_HEALTH_7X);
}

#[test]
fn a_real_8x_cluster_response_parses() {
    check_cluster("8.x", HEALTH_8X, NODES_8X, STATS_8X, INDEX_HEALTH_8X);
}

/// The captures really come from different code paths. 8.x reports vector, bulk and mapping
/// counters in `_nodes/stats` that 7.17 does not, and 8.x health gained
/// `unassigned_primary_shards`. The parsers ignore all of these, but if both fixture sets ever
/// became one version printed twice, this would catch it before the tests started agreeing with
/// themselves.
#[test]
fn the_two_fixture_sets_are_really_different_versions() {
    let seven_nodes: serde_json::Value = serde_json::from_str(NODES_7X).expect("7.x nodes");
    let eight_nodes: serde_json::Value = serde_json::from_str(NODES_8X).expect("8.x nodes");
    let counters = |body: &serde_json::Value| {
        body["nodes"]["it-node-1"]["indices"]
            .as_object()
            .expect("indices counters")
            .keys()
            .cloned()
            .collect::<Vec<_>>()
    };
    let seven_counters = counters(&seven_nodes);
    let eight_counters = counters(&eight_nodes);
    assert!(!seven_counters.iter().any(|key| key == "sparse_vector"));
    assert!(eight_counters.iter().any(|key| key == "sparse_vector"));

    let seven_health: serde_json::Value = serde_json::from_str(HEALTH_7X).expect("7.x health");
    let eight_health: serde_json::Value = serde_json::from_str(HEALTH_8X).expect("8.x health");
    assert!(seven_health.get("unassigned_primary_shards").is_none());
    assert!(eight_health.get("unassigned_primary_shards").is_some());
}
