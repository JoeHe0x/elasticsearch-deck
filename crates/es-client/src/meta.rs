//! Cluster metadata for completion: index/alias names and per-target mappings.
//!
//! [`Fields`] is called synchronously from the completion path, so it only reads the cache and
//! records which targets it lacked; [`ClusterMeta::refresh`] (async) fills them in.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use es_dsl_core::{Field, Fields, parse_aliases, parse_mapping, parse_names};
use tokio::sync::Notify;

use crate::monitoring::{HealthStatus, status_of};
use crate::{Client, Request};

/// A cached mapping and when it was read. `at` is `None` after [`ClusterMeta::invalidate`]: the
/// fields are still served, so completion keeps working while they are re-read.
struct Mapping {
    fields: Arc<[Field]>,
    at: Option<Instant>,
}

/// One data stream from `GET _data_stream`, as the tree and index-name completion need it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataStream {
    pub name: String,
    pub health: HealthStatus,
}

#[derive(Default)]
struct State {
    names: Vec<String>,
    aliases: Vec<String>,
    closed: Vec<String>,
    /// Bytes on disk by index name, from the same listing as the names.
    sizes: HashMap<String, u64>,
    /// Health by index name, from the same listing as the names. A closed index has none.
    health: HashMap<String, HealthStatus>,
    /// Document count by index name, from the same listing as the names.
    docs: HashMap<String, u64>,
    /// Aliases bound to each index, sorted, from the `_alias` read that also yields the names.
    /// An index with no alias has no entry.
    bound: HashMap<String, Vec<String>>,
    /// Data streams, sorted by name. Every data stream is also offered as an index expression in
    /// `names`, but the tree lists the two apart.
    streams: Vec<DataStream>,
    mappings: HashMap<String, Mapping>,
    /// Targets whose mapping read did not return a mapping. They stay out of `mappings` so a later
    /// read can succeed, but the tree can say the read failed instead of loading forever.
    failed: HashSet<String>,
    wanted: HashSet<String>,
    names_at: Option<Instant>,
}

/// Index and alias names are re-read at most this often.
const NAMES_TTL: Duration = Duration::from_secs(60);

/// Mappings change much less often than names. A cached mapping older than this is still served,
/// but a completion that uses it also asks for a background re-read.
const MAPPING_TTL: Duration = Duration::from_secs(60);

/// Shared cache; clones see the same data.
#[derive(Clone, Default)]
pub struct ClusterMeta {
    state: Arc<Mutex<State>>,
    /// Wakes the refresh loop when a completion asked for a mapping that is missing or stale, so
    /// the first request against a new target does not wait for the next periodic tick.
    wake: Arc<Notify>,
}

impl ClusterMeta {
    /// Reloads the names and fetches the mapping of every target requested since the last refresh.
    /// A failed call leaves the previous data in place; the first error is returned.
    pub async fn refresh(&self, client: &Client) -> crate::Result<()> {
        let get = |path: &str| {
            client.send(Request {
                method: "GET".into(),
                path: path.into(),
                body: None,
            })
        };
        let stale = self.lock().names_at.is_none_or(|t| t.elapsed() > NAMES_TTL);
        if stale {
            // The size, health and document count ride on the request that already lists the
            // names; a second round trip per refresh would double the load for columns the tree
            // shows.
            let cat =
                get("_cat/indices?format=json&bytes=b&h=index,status,store.size,health,docs.count")
                    .await?;
            let alias = get("_alias").await?;
            // Data streams are optional: a cluster older than 7.9, or a user without the read
            // privilege, still gets the index tree. A refused read keeps the previous list
            // instead of failing the whole refresh or blanking the folder.
            let streams = match get("_data_stream").await {
                Ok(response) if response.status == 200 => Some(parse_data_streams(&response.body)),
                _ => None,
            };
            // Both reads build one picture of the cluster. A refused or failed read must not
            // replace the previous names with an empty tree, and must not refresh the TTL: the
            // next tick retries instead of showing an empty, "online" cluster for a minute.
            let failed = [("_cat/indices", &cat), ("_alias", &alias)]
                .into_iter()
                .find(|(_, r)| r.status != 200);
            if let Some((path, response)) = failed {
                return Err(crate::Error::Response(format!(
                    "{path} returned HTTP {}",
                    response.status
                )));
            }
            let (cat, alias) = (cat.body, alias.body);
            let (names, aliases) = (parse_names(&cat, &alias), parse_aliases(&alias));
            let (closed, sizes) = (parse_closed(&cat), parse_sizes(&cat));
            let health = parse_health(&cat);
            let docs = parse_docs(&cat);
            let bound = parse_bound_aliases(&alias);
            let mut s = self.lock();
            s.closed = closed;
            s.sizes = sizes;
            s.health = health;
            s.docs = docs;
            s.bound = bound;
            s.names = names;
            s.aliases = aliases;
            if let Some(streams) = streams {
                s.streams = streams;
            }
            s.names_at = Some(Instant::now());
        }
        let wanted: Vec<String> = self.lock().wanted.drain().collect();
        let mut first_err = None;
        for target in wanted {
            match get(&format!("{target}/_mapping")).await {
                Ok(r) if r.status == 200 => {
                    let mapping = Mapping {
                        fields: Arc::from(parse_mapping(&r.body)),
                        at: Some(Instant::now()),
                    };
                    let mut s = self.lock();
                    s.mappings.insert(target.clone(), mapping);
                    s.failed.remove(&target);
                }
                Ok(_) => {
                    self.lock().failed.insert(target);
                }
                Err(e) => {
                    self.lock().failed.insert(target);
                    first_err.get_or_insert(e);
                }
            }
        }
        first_err.map_or(Ok(()), Err)
    }

    /// Resolves when completion asked for a mapping that is missing or stale. The owner should call
    /// [`ClusterMeta::refresh`] when this returns instead of waiting for its periodic tick.
    pub async fn wanted(&self) {
        self.wake.notified().await;
    }

    /// The indices that are closed, from the last name read.
    pub fn closed(&self) -> Vec<String> {
        self.lock().closed.clone()
    }

    /// Bytes on disk by index name, from the last name read. A closed index, or one the cluster
    /// did not report a size for, is absent.
    pub fn sizes(&self) -> HashMap<String, u64> {
        self.lock().sizes.clone()
    }

    /// Health by index name, from the last name read. A closed index, or one the cluster did not
    /// report a health for, is absent.
    pub fn health(&self) -> HashMap<String, HealthStatus> {
        self.lock().health.clone()
    }

    /// Document count by index name, from the last name read. A closed index is absent.
    pub fn docs(&self) -> HashMap<String, u64> {
        self.lock().docs.clone()
    }

    /// The data streams the cluster last reported, sorted by name. Empty before the first read,
    /// after a cluster that does not support them, and for a user who cannot read them.
    pub fn data_streams(&self) -> Vec<DataStream> {
        self.lock().streams.clone()
    }

    /// Whether the last mapping read for `target` failed. The target is not cached either way;
    /// this only lets a display tell a failure apart from a read that is still in flight.
    pub fn failed(&self, target: &str) -> bool {
        self.lock().failed.contains(target)
    }

    /// The aliases bound to each index, sorted by name, from the last name read. An index that has
    /// none is absent.
    pub fn bound_aliases(&self) -> HashMap<String, Vec<String>> {
        self.lock().bound.clone()
    }

    /// The mapping fields of `target` when they have been read; `None` when they have not
    /// arrived yet. Unlike [`Fields::fields`] this never asks for a fetch, so a display that
    /// repaints can read it every frame without keeping the refresh loop awake. A cached mapping
    /// may still be stale.
    pub fn cached(&self, target: &str) -> Option<Arc<[Field]>> {
        self.lock()
            .mappings
            .get(target)
            .map(|mapping| mapping.fields.clone())
    }

    /// Makes the next refresh re-read index and alias names and re-fetch every mapping, while
    /// keeping the cached mappings usable until the new ones arrive.
    pub fn invalidate(&self) {
        let mut s = self.lock();
        s.names_at = None;
        for mapping in s.mappings.values_mut() {
            mapping.at = None;
        }
    }

    /// Wakes the loop that awaits [`ClusterMeta::wanted`], so a refresh runs now instead of on the
    /// next tick. A wake sent while a refresh is running is kept, and the loop runs once more.
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    /// Records `target` for the next refresh and wakes the loop. Callers that show a mapping
    /// without completing a request — the tree's expanded rows — ask the same way completion
    /// does; a miss is served on the next refresh instead of leaving the callers blank.
    pub fn request(&self, target: &str) {
        let wake = self.request_locked(&mut self.lock(), target);
        // Wake only after the lock is dropped: the loop takes it on its first line.
        if wake {
            self.wake.notify_one();
        }
    }

    /// Records `target` for the next refresh; true when it was not already recorded.
    fn request_locked(&self, s: &mut State, target: &str) -> bool {
        fetchable(target) && s.wanted.insert(target.into())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// From `GET _cat/indices?format=json&bytes=b&h=index,status,store.size,health,docs.count`.
fn parse_sizes(cat: &str) -> HashMap<String, u64> {
    let rows: Vec<serde_json::Value> = serde_json::from_str(cat).unwrap_or_default();
    rows.iter()
        .filter_map(|r| {
            Some((
                r["index"].as_str()?.to_string(),
                crate::catalog::bytes(&r["store.size"])?,
            ))
        })
        .collect()
}

/// From the same listing: health by index name. A closed index reports none, which is not the
/// same as an unknown health, so it is left out rather than stored as `Unknown`.
fn parse_health(cat: &str) -> HashMap<String, HealthStatus> {
    let rows: Vec<serde_json::Value> = serde_json::from_str(cat).unwrap_or_default();
    rows.iter()
        .filter_map(|r| {
            let health = status_of(r.get("health"));
            (health != HealthStatus::Unknown).then_some(())?;
            Some((r["index"].as_str()?.to_string(), health))
        })
        .collect()
}

/// From the same listing: document count by index name. A closed index reports none.
fn parse_docs(cat: &str) -> HashMap<String, u64> {
    let rows: Vec<serde_json::Value> = serde_json::from_str(cat).unwrap_or_default();
    rows.iter()
        .filter_map(|r| {
            Some((
                r["index"].as_str()?.to_string(),
                crate::catalog::bytes(&r["docs.count"])?,
            ))
        })
        .collect()
}

/// From `GET _data_stream`: the streams the cluster has, sorted by name. A body that is not a
/// data-stream response has no `data_streams` array and contributes nothing.
fn parse_data_streams(body: &str) -> Vec<DataStream> {
    let root: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
    let mut streams: Vec<DataStream> = root["data_streams"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|stream| {
            Some(DataStream {
                name: stream["name"].as_str()?.to_string(),
                health: status_of(stream.get("status")),
            })
        })
        .collect();
    streams.sort_by(|a, b| a.name.cmp(&b.name));
    streams
}

/// From `GET _alias` (`{index: {aliases: {name: {...}}}}`): the aliases of each index, sorted.
/// Indices without any are left out, and malformed input gives an empty map.
fn parse_bound_aliases(alias: &str) -> HashMap<String, Vec<String>> {
    let root: serde_json::Value = serde_json::from_str(alias).unwrap_or_default();
    let indices = root.as_object().into_iter().flatten();
    indices
        .filter_map(|(index, v)| {
            let mut names: Vec<String> = v.get("aliases")?.as_object()?.keys().cloned().collect();
            names.sort();
            (!names.is_empty()).then(|| (index.clone(), names))
        })
        .collect()
}

/// From the same listing: the names whose status is `close`.
fn parse_closed(cat: &str) -> Vec<String> {
    let rows: Vec<serde_json::Value> = serde_json::from_str(cat).unwrap_or_default();
    rows.iter()
        .filter(|r| r["status"] == "close")
        .filter_map(|r| r["index"].as_str().map(String::from))
        .collect()
}

/// Only plain index expressions are fetched, so a typed path can never smuggle in other segments.
fn fetchable(target: &str) -> bool {
    !target.is_empty()
        && target
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.*,".contains(c))
}

impl Fields for ClusterMeta {
    fn fields(&self, target: &str) -> Arc<[Field]> {
        let (fields, wake) = {
            let mut s = self.lock();
            match s.mappings.get(target) {
                Some(mapping) => {
                    let fields = mapping.fields.clone();
                    let fresh = mapping.at.is_some_and(|at| at.elapsed() <= MAPPING_TTL);
                    let wake = if fresh {
                        false
                    } else {
                        self.request_locked(&mut s, target)
                    };
                    (fields, wake)
                }
                None => (Arc::from([]), self.request_locked(&mut s, target)),
            }
        };
        // Wake only after the lock is dropped: the loop takes it on its first line.
        if wake {
            self.wake.notify_one();
        }
        fields
    }

    fn names(&self) -> Vec<String> {
        let s = self.lock();
        let mut names = s.names.clone();
        // A data stream is a valid index expression, so completion offers it beside the indices
        // and aliases even though the tree lists it in a folder of its own.
        names.extend(s.streams.iter().map(|stream| stream.name.clone()));
        names.sort();
        names.dedup();
        names
    }

    fn aliases(&self) -> Vec<String> {
        self.lock().aliases.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_indices_are_those_with_status_close() {
        let cat = r#"[{"index":"a","status":"open"},{"index":"b","status":"close"}]"#;
        assert_eq!(parse_closed(cat), ["b"]);
        assert!(parse_closed("nope").is_empty());
    }

    /// With `bytes=b` the size is a string of digits; a closed index reports none.
    #[test]
    fn sizes_are_read_by_index_and_skip_what_has_none() {
        let cat = r#"[{"index":"a","status":"open","store.size":"2048"},
            {"index":"b","status":"close","store.size":null},
            {"index":"c","status":"open","store.size":7}, {"index":"d","status":"open"}]"#;
        let sizes = parse_sizes(cat);
        assert_eq!(sizes.len(), 2);
        assert_eq!((sizes["a"], sizes["c"]), (2048, 7));
        assert!(parse_sizes("nope").is_empty());
    }
    /// Each index keeps its own aliases, sorted; one without any is not listed, and an alias that
    /// spans several indices shows up on every one of them.
    #[test]
    fn aliases_are_kept_per_index() {
        let alias = r#"{"logs-2":{"aliases":{"logs-write":{"is_write_index":true},"logs":{}}},
            "logs-1":{"aliases":{"logs":{}}},"plain":{"aliases":{}},"odd":{}}"#;
        let bound = parse_bound_aliases(alias);
        assert_eq!(bound.len(), 2);
        assert_eq!(bound["logs-2"], ["logs", "logs-write"]);
        assert_eq!(bound["logs-1"], ["logs"]);
        assert!(parse_bound_aliases("nope").is_empty());
        assert!(parse_bound_aliases("[]").is_empty());
    }

    /// A closed index reports no health and no document count, so it has neither; an unknown
    /// health is not a value the tree should paint.
    #[test]
    fn health_and_docs_are_read_by_index_and_skip_what_is_missing() {
        let cat = r#"[{"index":"a","status":"open","health":"green","docs.count":"12"},
            {"index":"b","status":"close","health":null,"docs.count":null},
            {"index":"c","status":"open","health":"RED","docs.count":7},
            {"index":"d","status":"open","health":"blue","docs.count":""}]"#;
        let health = parse_health(cat);
        let docs = parse_docs(cat);
        assert_eq!(health.len(), 2);
        assert_eq!(
            (health["a"], health["c"]),
            (HealthStatus::Green, HealthStatus::Red)
        );
        assert!(!health.contains_key("b"), "closed has no health");
        assert!(!health.contains_key("d"), "unknown is not stored");
        assert_eq!(docs, HashMap::from([("a".into(), 12), ("c".into(), 7)]));
        assert!(parse_health("nope").is_empty());
        assert!(parse_docs("nope").is_empty());
    }

    #[test]
    fn data_streams_are_sorted_and_keep_their_health() {
        let body = r#"{"data_streams":[
            {"name":"logs-b","status":"YELLOW"},
            {"name":"logs-a","status":"green"},
            {"name":"older"}
        ]}"#;
        let streams = parse_data_streams(body);
        assert_eq!(
            streams
                .iter()
                .map(|s| (s.name.as_str(), s.health))
                .collect::<Vec<_>>(),
            [
                ("logs-a", HealthStatus::Green),
                ("logs-b", HealthStatus::Yellow),
                ("older", HealthStatus::Unknown),
            ]
        );
        assert!(parse_data_streams("nope").is_empty());
        assert!(parse_data_streams("[]").is_empty());
    }

    use crate::Config;
    use httpmock::prelude::*;

    fn names_mocks(server: &MockServer) {
        server.mock(|when, then| {
            when.method(GET).path("/_cat/indices");
            then.status(200).body(r#"[{"index":"logs-1"}]"#);
        });
        server.mock(|when, then| {
            when.method(GET).path("/_alias");
            then.status(200)
                .body(r#"{"logs-1":{"aliases":{"logs":{}}}}"#);
        });
    }

    fn mapping_mock(server: &MockServer) -> httpmock::Mock<'_> {
        server.mock(|when, then| {
            when.method(GET).path("/logs/_mapping");
            then.status(200)
                .body(r#"{"logs-1":{"mappings":{"properties":{"msg":{"type":"text"}}}}}"#);
        })
    }

    #[tokio::test]
    async fn fills_names_and_mappings_after_a_miss() {
        let server = MockServer::start_async().await;
        names_mocks(&server);
        mapping_mock(&server);
        let client = Client::new(Config::new(server.base_url())).unwrap();
        let meta = ClusterMeta::default();

        assert!(meta.fields("logs").is_empty(), "a miss never blocks");
        assert!(meta.cached("logs").is_none(), "a miss is not a read");
        assert!(meta.fields("../x?").is_empty());
        meta.refresh(&client).await.unwrap();

        assert!(
            meta.cached("logs").is_some(),
            "the refresh filled the mapping in"
        );
        assert_eq!(meta.names(), ["logs", "logs-1"]);
        assert_eq!(meta.aliases(), ["logs"]);
        assert_eq!(meta.bound_aliases()["logs-1"], ["logs"]);
        let f = meta.fields("logs");
        assert_eq!((f[0].name.as_str(), f[0].ty.as_str()), ("msg", "text"));
        assert!(!meta.lock().wanted.contains("../x?"));
    }

    #[tokio::test]
    async fn data_streams_join_the_names_but_stay_a_separate_list() {
        let server = MockServer::start_async().await;
        names_mocks(&server);
        server.mock(|when, then| {
            when.method(GET).path("/_data_stream");
            then.status(200)
                .body(r#"{"data_streams":[{"name":"logs-stream","status":"GREEN"}]}"#);
        });
        let client = Client::new(Config::new(server.base_url())).unwrap();
        let meta = ClusterMeta::default();
        meta.refresh(&client).await.unwrap();

        assert_eq!(meta.names(), ["logs", "logs-1", "logs-stream"]);
        assert_eq!(
            meta.data_streams(),
            [DataStream {
                name: "logs-stream".into(),
                health: HealthStatus::Green,
            }]
        );
        assert_eq!(
            meta.aliases(),
            ["logs"],
            "a data stream is not an alias row"
        );
    }

    /// Older clusters and restricted users have no data-stream endpoint; the index tree still has
    /// to load.
    #[tokio::test]
    async fn a_failed_data_stream_read_does_not_fail_the_refresh() {
        let server = MockServer::start_async().await;
        names_mocks(&server);
        server.mock(|when, then| {
            when.method(GET).path("/_data_stream");
            then.status(403).body("");
        });
        let client = Client::new(Config::new(server.base_url())).unwrap();
        let meta = ClusterMeta::default();
        meta.refresh(&client).await.unwrap();
        assert_eq!(meta.names(), ["logs", "logs-1"]);
        assert!(meta.data_streams().is_empty());
    }

    #[tokio::test]
    async fn a_refused_mapping_read_is_recorded_as_failed() {
        let server = MockServer::start_async().await;
        names_mocks(&server);
        server.mock(|when, then| {
            when.method(GET).path("/logs/_mapping");
            then.status(403).body("");
        });
        let client = Client::new(Config::new(server.base_url())).unwrap();
        let meta = ClusterMeta::default();
        meta.request("logs");
        meta.refresh(&client).await.unwrap();
        assert!(meta.cached("logs").is_none());
        assert!(meta.failed("logs"));
        assert!(!meta.failed("other"));
    }

    #[tokio::test]
    async fn a_refused_name_read_keeps_the_previous_names() {
        let server = MockServer::start_async().await;
        names_mocks(&server);
        let client = Client::new(Config::new(server.base_url())).unwrap();
        let meta = ClusterMeta::default();
        meta.refresh(&client).await.unwrap();
        assert_eq!(meta.names(), ["logs", "logs-1"]);

        let refused = MockServer::start_async().await;
        refused.mock(|when, then| {
            when.method(GET).path("/_cat/indices");
            then.status(403).body("");
        });
        refused.mock(|when, then| {
            when.method(GET).path("/_alias");
            then.status(403).body("");
        });
        let refused_client = Client::new(Config::new(refused.base_url())).unwrap();
        // Make the cached names stale without waiting a minute.
        meta.lock().names_at = Some(Instant::now() - NAMES_TTL);
        let err = meta.refresh(&refused_client).await.unwrap_err();
        assert!(matches!(err, crate::Error::Response(_)), "{err:?}");
        assert_eq!(
            meta.names(),
            ["logs", "logs-1"],
            "a failure keeps the old names"
        );
        assert_eq!(meta.aliases(), ["logs"]);
    }

    #[tokio::test]
    async fn an_explicit_request_fetches_the_mapping() {
        let server = MockServer::start_async().await;
        names_mocks(&server);
        let mapping = mapping_mock(&server);
        let client = Client::new(Config::new(server.base_url())).unwrap();
        let meta = ClusterMeta::default();

        // A caller that only asks whether the mapping is cached must not be stuck waiting for
        // someone else to request it: the explicit request is the fetch.
        assert!(meta.cached("logs").is_none());
        meta.request("logs");
        meta.refresh(&client).await.unwrap();
        assert!(meta.cached("logs").is_some());
        assert_eq!(meta.fields("logs")[0].name, "msg");
        assert_eq!(mapping.calls(), 1);

        // Only plain index expressions are requested.
        meta.request("../x?");
        meta.refresh(&client).await.unwrap();
        assert!(meta.cached("../x?").is_none());
        assert_eq!(mapping.calls(), 1);
    }

    #[tokio::test]
    async fn a_miss_wakes_the_refresh_loop() {
        let meta = ClusterMeta::default();
        assert!(meta.fields("logs").is_empty());
        // The permission is stored, so the loop's next wait returns without another miss.
        tokio::time::timeout(Duration::from_millis(100), meta.wanted())
            .await
            .expect("a miss must wake the loop even when it was not waiting yet");
    }

    #[tokio::test]
    async fn invalidate_keeps_serving_and_refetches() {
        let server = MockServer::start_async().await;
        names_mocks(&server);
        let mapping = mapping_mock(&server);
        let client = Client::new(Config::new(server.base_url())).unwrap();
        let meta = ClusterMeta::default();
        let _ = meta.fields("logs");
        meta.refresh(&client).await.unwrap();
        assert_eq!(mapping.calls(), 1);

        meta.invalidate();
        // The stale table is still served, so completion does not go blank during the reload.
        assert_eq!(meta.fields("logs")[0].name, "msg");
        meta.refresh(&client).await.unwrap();
        assert_eq!(mapping.calls(), 2);
    }
}
