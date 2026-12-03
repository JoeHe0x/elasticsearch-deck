//! Live-cluster checks for the monitoring endpoints, run only with `--features it-cluster`.
//!
//! Both clusters must be throwaway: the test creates and deletes `es-deck-it-cluster`. See
//! `tests/it-cluster/README.md` for the Docker Compose setup. The parsers are also checked
//! offline against captured responses in `monitoring_fixtures.rs`; this test is what proves the
//! request paths, permissions and live field shapes across 7.x and 8.x.
#![cfg(feature = "it-cluster")]

use std::env;
use std::time::Duration;

use es_client::monitoring::{
    HealthStatus, health_request, index_health_request, merge_indices, nodes_request, parse_health,
    parse_index_health, parse_indices_stats, parse_nodes_stats, stats_request,
};
use es_client::{Auth, Client, Config, Request, Response};

const INDEX: &str = "es-deck-it-cluster";

/// Reads `<PREFIX>_URL` and, when present, `<PREFIX>_USER` / `<PREFIX>_PASS`.
fn client_for(prefix: &str) -> Client {
    let url = env::var(format!("{prefix}_URL")).unwrap_or_else(|_| {
        panic!("{prefix}_URL is not set; see tests/it-cluster/README.md for the two-cluster setup")
    });
    let mut config = Config::new(url);
    config.timeout = Duration::from_secs(10);
    if let Ok(user) = env::var(format!("{prefix}_USER")) {
        let password = env::var(format!("{prefix}_PASS"))
            .unwrap_or_else(|_| panic!("{prefix}_USER is set but {prefix}_PASS is not"));
        config.auth = Auth::Basic { user, password };
    }
    Client::new(config).unwrap_or_else(|error| panic!("{prefix}: {error}"))
}

async fn get(client: &Client, request: Request) -> Response {
    let response = client.send(request).await.expect("request failed");
    assert_eq!(response.status, 200, "{}", response.body);
    response
}

async fn check_cluster(label: &str, expected_major: u32, client: Client) {
    let version = client.version().await.expect("version request failed");
    assert_eq!(version[0], expected_major, "{label}: unexpected version");

    // A previous failed run may have left the index behind; start from a clean slate.
    let _ = client
        .send(Request {
            method: "DELETE".into(),
            path: INDEX.into(),
            body: None,
        })
        .await;
    let created = client
        .send(Request {
            method: "PUT".into(),
            path: INDEX.into(),
            body: Some(r#"{"settings":{"number_of_shards":2,"number_of_replicas":0}}"#.into()),
        })
        .await
        .expect("create request failed");
    assert_eq!(created.status, 200, "{}", created.body);
    let indexed = client
        .send(Request {
            method: "PUT".into(),
            path: format!("{INDEX}/_doc/1?refresh=true"),
            body: Some(r#"{"name":"one"}"#.into()),
        })
        .await
        .expect("index request failed");
    assert_eq!(indexed.status, 201, "{}", indexed.body);
    // The two shards have to be active before `_stats` reports the index consistently.
    let _ = get(
        &client,
        Request {
            method: "GET".into(),
            path: format!("_cluster/health/{INDEX}?wait_for_status=green&timeout=10s"),
            body: None,
        },
    )
    .await;

    let health = get(&client, health_request()).await;
    let health =
        parse_health(&health.body).unwrap_or_else(|| panic!("{label}: health did not parse"));
    assert_eq!(health.status, HealthStatus::Green, "{label}");
    assert_eq!(health.nodes, Some(1), "{label}");

    let nodes = get(&client, nodes_request()).await;
    let nodes = parse_nodes_stats(&nodes.body);
    assert_eq!(nodes.len(), 1, "{label}");
    assert!(!nodes[0].roles.is_empty(), "{label}: no node roles");
    assert!(
        nodes[0].heap_used_percent().is_some(),
        "{label}: no heap percent"
    );
    assert!(
        nodes[0].indexing_total.is_some() && nodes[0].search_total.is_some(),
        "{label}: no node counters"
    );

    let stats = get(&client, stats_request()).await;
    let stats = parse_indices_stats(&stats.body);
    let row = stats
        .iter()
        .find(|row| row.name == INDEX)
        .unwrap_or_else(|| panic!("{label}: {INDEX} missing from _stats"));
    assert_eq!(row.docs, Some(1), "{label}");
    assert!(row.store_bytes.is_some_and(|bytes| bytes > 0), "{label}");

    let index_health = get(&client, index_health_request()).await;
    let index_health = parse_index_health(&index_health.body);
    let entry = index_health
        .get(INDEX)
        .unwrap_or_else(|| panic!("{label}: {INDEX} missing from index health"));
    assert_eq!(entry.status, HealthStatus::Green, "{label}");
    assert_eq!(entry.primary_shards, Some(2), "{label}");
    assert_eq!(entry.replica_shards, Some(0), "{label}");

    let rows = merge_indices(stats, index_health);
    let merged = rows
        .iter()
        .find(|row| row.name == INDEX)
        .unwrap_or_else(|| panic!("{label}: {INDEX} missing after merge"));
    assert_eq!(merged.health, HealthStatus::Green, "{label}");
    assert_eq!(merged.docs, Some(1), "{label}");
    assert!(merged.store_bytes.is_some_and(|bytes| bytes > 0), "{label}");
    assert_eq!(merged.primary_shards, Some(2), "{label}");
    assert_eq!(merged.replica_shards, Some(0), "{label}");

    let deleted = client
        .send(Request {
            method: "DELETE".into(),
            path: INDEX.into(),
            body: None,
        })
        .await
        .expect("delete request failed");
    assert_eq!(deleted.status, 200, "{}", deleted.body);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_monitoring_endpoints_work_on_7x_and_8x() {
    check_cluster("7.x", 7, client_for("ES_DECK_IT_7X")).await;
    check_cluster("8.x", 8, client_for("ES_DECK_IT_8X")).await;
}
