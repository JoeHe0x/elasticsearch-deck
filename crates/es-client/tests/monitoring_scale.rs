//! Parse time on payloads the size of a large cluster.
//!
//! Monitoring parses on a background task, so this is not a frame budget; the point is to notice
//! a parser that became accidentally quadratic before it reaches a real cluster. The test always
//! reports its measurements and does not assert a duration: machine speeds differ too much for a
//! wall-clock bound to be a useful gate. The measured numbers are recorded in
//! `docs/monitoring.md` §11.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::time::Instant;

use es_client::monitoring::{
    HealthStatus, IndexHealth, merge_indices, parse_index_health, parse_indices_stats,
    parse_nodes_stats,
};

const NODE_COUNT: usize = 1_000;
const INDEX_COUNT: usize = 5_000;

fn nodes_payload() -> String {
    let mut body = String::from(r#"{"cluster_name":"scale","nodes":{"#);
    for n in 0..NODE_COUNT {
        if n > 0 {
            body.push(',');
        }
        let _ = write!(
            body,
            r#""node-{n:04}":{{"name":"node-{n:04}","roles":["data","ingest"],"os":{{"cpu":{{"percent":{cpu},"load_average":{{"1m":1.5}}}}}},"jvm":{{"mem":{{"heap_used_percent":50,"heap_used_in_bytes":1000,"heap_max_in_bytes":2000}}}},"fs":{{"total":{{"total_in_bytes":100000,"available_in_bytes":40000}}}},"indices":{{"indexing":{{"index_total":{n}}},"search":{{"query_total":{n}}}}},"thread_pool":{{"write":{{"rejected":0}},"search":{{"rejected":0}}}}}}"#,
            cpu = n % 100,
        );
    }
    body.push_str("}}");
    body
}

fn stats_payload() -> String {
    let mut body = String::from(r#"{"indices":{"#);
    for n in 0..INDEX_COUNT {
        if n > 0 {
            body.push(',');
        }
        let _ = write!(
            body,
            r#""index-{n:05}":{{"total":{{"docs":{{"count":{docs}}},"store":{{"size_in_bytes":{size}}},"indexing":{{"index_total":{n}}},"search":{{"query_total":{n}}}}}}}"#,
            docs = n * 10,
            size = n * 1024,
        );
    }
    body.push_str("}}");
    body
}

fn index_health_payload() -> String {
    let mut body = String::from(r#"{"indices":{"#);
    for n in 0..INDEX_COUNT {
        if n > 0 {
            body.push(',');
        }
        let _ = write!(
            body,
            r#""index-{n:05}":{{"status":"green","number_of_shards":1,"number_of_replicas":0}}"#
        );
    }
    body.push_str("}}");
    body
}

#[test]
fn a_large_cluster_payload_parses_in_one_pass() {
    let nodes = nodes_payload();
    let stats = stats_payload();
    let health = index_health_payload();

    let started = Instant::now();
    let parsed_nodes = parse_nodes_stats(&nodes);
    let node_time = started.elapsed();

    let started = Instant::now();
    let parsed_stats = parse_indices_stats(&stats);
    let stats_time = started.elapsed();

    let started = Instant::now();
    let parsed_health: HashMap<String, IndexHealth> = parse_index_health(&health);
    let health_time = started.elapsed();

    let started = Instant::now();
    let merged = merge_indices(parsed_stats, parsed_health);
    let merge_time = started.elapsed();

    assert_eq!(parsed_nodes.len(), NODE_COUNT);
    assert_eq!(merged.len(), INDEX_COUNT);
    assert_eq!(
        merged[0].health,
        HealthStatus::Green,
        "merge lost the health status"
    );
    assert_eq!(merged[0].docs, Some(0));
    assert_eq!(
        merged[INDEX_COUNT - 1].docs,
        Some((INDEX_COUNT as u64 - 1) * 10)
    );

    println!(
        "nodes: {} bytes, {NODE_COUNT} nodes, {node_time:?}\n\
         stats: {} bytes, {INDEX_COUNT} indices, {stats_time:?}\n\
         index health: {} bytes, {INDEX_COUNT} indices, {health_time:?}\n\
         merge: {INDEX_COUNT} rows, {merge_time:?}",
        nodes.len(),
        stats.len(),
        health.len(),
    );
}
