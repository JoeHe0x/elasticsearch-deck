//! `_search` profiling: turning a request into a profiled one, and reading the `profile` section
//! of the response.
//!
//! Elasticsearch has no URL switch for profiling, only `"profile": true` in the body, so the
//! derived request is the user's request with that one key set. The response parser is tolerant on
//! purpose: the field set differs between versions, and the documentation calls the `debug` output
//! mostly unstable. A missing or mistyped field never drops a node; it only loses that field.

use serde_json::{Map, Value};

use crate::Request;

/// Why a request cannot be profiled. The console sends such a request unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    /// Only the plain `_search` endpoint is profiled. Templates, `_msearch`, async search and
    /// scroll are left alone: the profile documentation does not describe them.
    #[error("only _search requests can be profiled")]
    NotSearch,
    /// The body is not one JSON object, for instance while it is still being typed.
    #[error("the request body is not a JSON object")]
    BodyNotObject,
}

/// Whether [`derive_profile`] accepts the request's method and path.
pub fn can_profile(method: &str, path: &str) -> bool {
    if !matches!(method.to_ascii_uppercase().as_str(), "GET" | "POST") {
        return false;
    }
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let last = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    if last != "_search" {
        return false;
    }
    // A scroll answers one page per call; whether the profile is per page is not documented.
    !query
        .split('&')
        .any(|pair| pair.split('=').next() == Some("scroll"))
}

/// The same request with `"profile": true` in its body. Other keys, and their order, are kept;
/// a request without a body gets `{"profile": true}`.
pub fn derive_profile(req: &Request) -> Result<Request, Refusal> {
    if !can_profile(&req.method, &req.path) {
        return Err(Refusal::NotSearch);
    }
    let mut body = match req.body.as_deref().map(str::trim) {
        None | Some("") => Map::new(),
        Some(text) => match serde_json::from_str::<Value>(text) {
            Ok(Value::Object(map)) => map,
            _ => return Err(Refusal::BodyNotObject),
        },
    };
    body.insert("profile".into(), Value::Bool(true));
    let mut text =
        serde_json::to_string_pretty(&Value::Object(body)).map_err(|_| Refusal::BodyNotObject)?;
    text.push('\n');
    Ok(Request {
        method: req.method.clone(),
        path: req.path.clone(),
        body: Some(text),
    })
}

/// The parts of a shard's profile that are trees of timed nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Section {
    Query,
    Aggregations,
    Collectors,
    Fetch,
}

/// One timed node of a profile tree: a query, a collector, an aggregator or a fetch phase.
#[derive(Debug, Clone, PartialEq)]
pub struct ProfileNode {
    /// `type` of a query, aggregator or fetch phase; `name` of a collector.
    pub kind: String,
    /// `description` of a query; `reason` of a collector.
    pub description: String,
    /// `time_in_nanos`, which includes the children. Zero when the response had none.
    pub total_ns: u64,
    /// Whether the response carried a time for this node.
    pub timed: bool,
    /// Time not accounted for by the children, never negative.
    ///
    /// The documentation makes the parent's time include the children's, but does not promise the
    /// two are measured so that the difference is exact, hence the floor at zero.
    pub self_ns: u64,
    /// In the order of the response; keys are not interpreted, so a key from a newer version
    /// shows up as it is.
    pub breakdown: Vec<(String, u64)>,
    /// The `debug` section as text. It is mostly unstable across versions.
    pub debug: Vec<(String, String)>,
    pub children: Vec<ProfileNode>,
}

/// One shard's profile.
#[derive(Debug, Clone, PartialEq)]
pub struct ShardProfile {
    /// `[node][index][shard]`, as the response names the shard.
    pub id: String,
    pub query: Vec<ProfileNode>,
    pub aggregations: Vec<ProfileNode>,
    pub collectors: Vec<ProfileNode>,
    pub fetch: Option<ProfileNode>,
    /// Total time of all rewrite rounds; the response has no per-round tree.
    pub rewrite_ns: u64,
    /// Sum of the root queries' times; the shard list is ordered by it.
    pub query_ns: u64,
}

impl ShardProfile {
    /// The roots of one section.
    pub fn roots(&self, section: Section) -> &[ProfileNode] {
        match section {
            Section::Query => &self.query,
            Section::Aggregations => &self.aggregations,
            Section::Collectors => &self.collectors,
            Section::Fetch => self.fetch.as_slice(),
        }
    }
}

/// The `profile` of a search response.
#[derive(Debug, Clone, PartialEq)]
pub struct ProfileReport {
    /// Shards by root query time, slowest first.
    pub shards: Vec<ShardProfile>,
    /// `took` of the response, in milliseconds.
    pub took_ms: Option<u64>,
    /// The largest self time per section, over every shard. Heat is relative to it so that
    /// folding rows or switching shards does not change a row's color, and the query,
    /// aggregation, collector and fetch trees are not compared with each other: collector time
    /// is measured independently of query time.
    hottest: [u64; 4],
    /// The longest root query time among the shards.
    pub slowest_shard_ns: u64,
}

impl ProfileReport {
    /// The largest self time in `section` across the report; the denominator of that section's heat.
    pub fn hottest_self_ns(&self, section: Section) -> u64 {
        self.hottest[section as usize]
    }

    /// Sum of the shards' root query times. Shards run in parallel, so this is cumulative work,
    /// not wall-clock time.
    pub fn cumulative_query_ns(&self) -> u64 {
        self.shards.iter().map(|s| s.query_ns).sum()
    }

    /// Whether any node had a time. A response without one still shows its structure.
    pub fn has_timings(&self) -> bool {
        self.shards.iter().any(|shard| {
            [
                Section::Query,
                Section::Aggregations,
                Section::Collectors,
                Section::Fetch,
            ]
            .iter()
            .any(|s| shard.roots(*s).iter().any(any_timed))
        })
    }

    /// How many nodes had no `time_in_nanos`.
    pub fn untimed_nodes(&self) -> usize {
        fn count(node: &ProfileNode) -> usize {
            usize::from(!node.timed) + node.children.iter().map(count).sum::<usize>()
        }
        self.shards
            .iter()
            .flat_map(|shard| {
                [
                    Section::Query,
                    Section::Aggregations,
                    Section::Collectors,
                    Section::Fetch,
                ]
                .into_iter()
                .flat_map(move |s| shard.roots(s).iter())
            })
            .map(count)
            .sum()
    }
}

fn any_timed(node: &ProfileNode) -> bool {
    node.timed || node.children.iter().any(any_timed)
}

/// The profile in a search response body; `None` when the body is not JSON or has no
/// `profile.shards`.
pub fn parse_profile(body: &str) -> Option<ProfileReport> {
    let root: Value = serde_json::from_str(body).ok()?;
    let shards = root.get("profile")?.get("shards")?.as_array()?;
    let mut shards: Vec<ShardProfile> = shards.iter().map(parse_shard).collect();
    // Stable, so shards with equal times stay in the order the cluster listed them.
    shards.sort_by_key(|s| std::cmp::Reverse(s.query_ns));
    let mut hottest = [0u64; 4];
    for shard in &shards {
        for section in [
            Section::Query,
            Section::Aggregations,
            Section::Collectors,
            Section::Fetch,
        ] {
            let slot = &mut hottest[section as usize];
            for node in shard.roots(section) {
                *slot = (*slot).max(max_self(node));
            }
        }
    }
    let slowest_shard_ns = shards.iter().map(|s| s.query_ns).max().unwrap_or(0);
    Some(ProfileReport {
        shards,
        took_ms: root.get("took").and_then(Value::as_u64),
        hottest,
        slowest_shard_ns,
    })
}

fn max_self(node: &ProfileNode) -> u64 {
    node.children
        .iter()
        .map(max_self)
        .fold(node.self_ns, u64::max)
}

fn parse_shard(shard: &Value) -> ShardProfile {
    let mut query = Vec::new();
    let mut collectors = Vec::new();
    let mut rewrite_ns = 0u64;
    // One entry per search context; a plain search has one, a search with a global aggregation
    // or a suggester can have more. Their trees are shown together.
    for search in array(shard.get("searches")) {
        query.extend(nodes(search.get("query")));
        collectors.extend(nodes(search.get("collector")));
        rewrite_ns = rewrite_ns.saturating_add(nanos(search.get("rewrite_time")).unwrap_or(0));
    }
    let query_ns = query.iter().map(|n| n.total_ns).sum();
    ShardProfile {
        id: shard
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        aggregations: nodes(shard.get("aggregations")),
        fetch: shard.get("fetch").filter(|v| v.is_object()).map(node),
        query,
        collectors,
        rewrite_ns,
        query_ns,
    }
}

fn array(v: Option<&Value>) -> &[Value] {
    v.and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

fn nodes(v: Option<&Value>) -> Vec<ProfileNode> {
    array(v)
        .iter()
        .filter(|n| n.is_object())
        .map(node)
        .collect()
}

/// A non-negative whole number; a float is accepted when it is one.
fn nanos(v: Option<&Value>) -> Option<u64> {
    let v = v?;
    v.as_u64().or_else(|| {
        v.as_f64()
            .filter(|f| f.is_finite() && *f >= 0.0)
            .map(|f| f as u64)
    })
}

fn text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn node(v: &Value) -> ProfileNode {
    let kind = v.get("type").or_else(|| v.get("name"));
    let description = v.get("description").or_else(|| v.get("reason"));
    let time = nanos(v.get("time_in_nanos"));
    let children = nodes(v.get("children"));
    let total_ns = time.unwrap_or(0);
    let below: u64 = children.iter().map(|c| c.total_ns).sum();
    ProfileNode {
        kind: text(kind),
        description: text(description),
        total_ns,
        timed: time.is_some(),
        self_ns: total_ns.saturating_sub(below),
        breakdown: v
            .get("breakdown")
            .and_then(Value::as_object)
            .map(|o| {
                o.iter()
                    .filter_map(|(k, n)| nanos(Some(n)).map(|n| (k.clone(), n)))
                    .collect()
            })
            .unwrap_or_default(),
        debug: v
            .get("debug")
            .and_then(Value::as_object)
            .map(|o| o.iter().map(|(k, d)| (k.clone(), text(Some(d)))).collect())
            .unwrap_or_default(),
        children,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn req(method: &str, path: &str, body: Option<&str>) -> Request {
        Request {
            method: method.into(),
            path: path.into(),
            body: body.map(str::to_string),
        }
    }

    #[test]
    fn which_requests_can_be_profiled() {
        let cases = [
            ("GET", "_search", true),
            ("POST", "logs-*/_search", true),
            ("post", "/logs/_search?size=5", true),
            ("POST", "logs/_search/", true),
            ("POST", "logs/_search?scroll=1m", false),
            (
                "POST",
                "logs/_search?rest_total_hits_as_int=true&scroll=1m",
                false,
            ),
            ("POST", "logs/_search/template", false),
            ("POST", "_msearch", false),
            ("POST", "logs/_async_search", false),
            ("POST", "logs/_count", false),
            ("GET", "_cat/indices", false),
            ("PUT", "logs/_search", false),
            ("DELETE", "logs/_search", false),
        ];
        for (method, path, want) in cases {
            assert_eq!(can_profile(method, path), want, "{method} {path}");
        }
    }

    #[test]
    fn derive_sets_profile_and_keeps_the_rest_in_order() {
        let r = req(
            "POST",
            "logs/_search",
            Some("{\"size\": 3, \"query\": {\"match_all\": {}}, \"aggs\": {}}\n"),
        );
        let out = derive_profile(&r).unwrap();
        assert_eq!(out.method, "POST");
        assert_eq!(out.path, "logs/_search");
        let body: Value = serde_json::from_str(out.body.as_deref().unwrap()).unwrap();
        let keys: Vec<&str> = body
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, ["size", "query", "aggs", "profile"]);
        assert_eq!(body["profile"], Value::Bool(true));
    }

    #[test]
    fn derive_overrides_an_existing_profile_flag() {
        let r = req("POST", "_search", Some("{\"profile\": false, \"size\": 1}"));
        let out = derive_profile(&r).unwrap();
        let body: Value = serde_json::from_str(out.body.as_deref().unwrap()).unwrap();
        assert_eq!(body["profile"], Value::Bool(true));
        assert_eq!(body["size"], 1);
    }

    #[test]
    fn derive_without_a_body_sends_only_the_flag() {
        for body in [None, Some(""), Some("  \n")] {
            let out = derive_profile(&req("GET", "logs/_search?q=error", body)).unwrap();
            assert_eq!(out.path, "logs/_search?q=error");
            let body: Value = serde_json::from_str(out.body.as_deref().unwrap()).unwrap();
            assert_eq!(body, serde_json::json!({ "profile": true }));
        }
    }

    #[test]
    fn derive_refuses_what_it_cannot_profile() {
        let cases = [
            (
                req("POST", "_msearch", Some("{}\n{}\n")),
                Refusal::NotSearch,
            ),
            (req("POST", "logs/_count", None), Refusal::NotSearch),
            (
                req("POST", "_search", Some("{\"query\": ")),
                Refusal::BodyNotObject,
            ),
            (req("POST", "_search", Some("[1]")), Refusal::BodyNotObject),
            (
                req("POST", "_search", Some("{}\n{}\n")),
                Refusal::BodyNotObject,
            ),
        ];
        for (r, want) in cases {
            assert_eq!(
                derive_profile(&r).err(),
                Some(want),
                "{} {}",
                r.method,
                r.path
            );
        }
    }

    /// Shaped after the fields the Profile API page lists (`type`, `description`,
    /// `time_in_nanos`, `breakdown`, `children`, collector `name` / `reason`, `rewrite_time`,
    /// `aggregations`, `fetch`); the numbers are made up. It is not the page's own example and
    /// no cluster produced it, so it proves the reader follows the documented shape, not that a
    /// real 7.x or 8.x response parses.
    const FIXTURE: &str = r#"{
      "took": 25, "timed_out": false,
      "hits": {"total": {"value": 1, "relation": "eq"}, "hits": []},
      "profile": {"shards": [
        {"id": "[n1][logs][1]",
         "searches": [{
           "query": [{
             "type": "BooleanQuery", "description": "message:error message:timeout",
             "time_in_nanos": 1000,
             "breakdown": {"score": 10, "score_count": 4, "next_doc": 0},
             "children": [
               {"type": "TermQuery", "description": "message:error", "time_in_nanos": 300,
                "breakdown": {"score": 30}},
               {"type": "TermQuery", "description": "message:timeout", "time_in_nanos": 200,
                "breakdown": {}}
             ]}],
           "rewrite_time": 70,
           "collector": [{"name": "SimpleTopScoreDocCollector", "reason": "search_top_hits",
                          "time_in_nanos": 80}]
         }],
         "aggregations": [{
           "type": "NumericTermsAggregator", "description": "by_status", "time_in_nanos": 90,
           "breakdown": {"collect": 50}, "debug": {"total_buckets": 3, "result_strategy": "terms"}
         }],
         "fetch": {"type": "fetch", "description": "", "time_in_nanos": 40,
                   "children": [{"type": "FetchSourcePhase", "time_in_nanos": 15}]}},
        {"id": "[n2][logs][0]",
         "searches": [{"query": [{"type": "MatchAllDocsQuery", "description": "*:*",
                                  "time_in_nanos": 2500}], "rewrite_time": 5, "collector": []}],
         "aggregations": []}
      ]}
    }"#;

    #[test]
    fn parses_the_trees_and_computes_self_time() {
        let report = parse_profile(FIXTURE).unwrap();
        assert_eq!(report.took_ms, Some(25));
        // The slower root query comes first.
        let ids: Vec<&str> = report.shards.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["[n2][logs][0]", "[n1][logs][1]"]);
        assert_eq!(report.slowest_shard_ns, 2500);
        assert_eq!(report.cumulative_query_ns(), 3500);

        let shard = &report.shards[1];
        assert_eq!(shard.rewrite_ns, 70);
        let boolean = &shard.query[0];
        assert_eq!(boolean.kind, "BooleanQuery");
        assert_eq!(boolean.total_ns, 1000);
        assert_eq!(
            boolean.self_ns, 500,
            "1000 minus the two children's 300 and 200"
        );
        assert_eq!(
            boolean.breakdown,
            [
                ("score".to_string(), 10),
                ("score_count".into(), 4),
                ("next_doc".into(), 0)
            ],
            "breakdown keeps the response order and every key"
        );
        assert_eq!(
            boolean.children[0].self_ns, 300,
            "a leaf's self time is its total"
        );

        let collector = &shard.collectors[0];
        assert_eq!(collector.kind, "SimpleTopScoreDocCollector");
        assert_eq!(collector.description, "search_top_hits");

        let agg = &shard.aggregations[0];
        assert_eq!(agg.kind, "NumericTermsAggregator");
        assert_eq!(
            agg.debug,
            [
                ("total_buckets".to_string(), "3".to_string()),
                ("result_strategy".into(), "terms".into())
            ]
        );
        let fetch = shard.fetch.as_ref().unwrap();
        assert_eq!(fetch.children[0].kind, "FetchSourcePhase");
        assert_eq!(fetch.self_ns, 25);
    }

    #[test]
    fn heat_is_relative_to_the_hottest_node_of_its_own_section() {
        let report = parse_profile(FIXTURE).unwrap();
        // 2500 (MatchAllDocsQuery) beats the Boolean query's 500 self time.
        assert_eq!(report.hottest_self_ns(Section::Query), 2500);
        assert_eq!(report.hottest_self_ns(Section::Collectors), 80);
        assert_eq!(report.hottest_self_ns(Section::Aggregations), 90);
        assert_eq!(report.hottest_self_ns(Section::Fetch), 25);
    }

    #[test]
    fn a_child_longer_than_its_parent_floors_self_time_at_zero() {
        let body = r#"{"profile": {"shards": [{"id": "s", "searches": [{"query": [
            {"type": "A", "time_in_nanos": 10,
             "children": [{"type": "B", "time_in_nanos": 30}]}]}]}]}}"#;
        let report = parse_profile(body).unwrap();
        assert_eq!(report.shards[0].query[0].self_ns, 0);
    }

    #[test]
    fn nodes_without_a_time_stay_in_the_tree() {
        let body = r#"{"profile": {"shards": [{"id": "s", "searches": [{"query": [
            {"type": "A", "description": "x", "children": [{"type": "B"}]}]}]}]}}"#;
        let report = parse_profile(body).unwrap();
        assert!(!report.has_timings());
        assert_eq!(report.untimed_nodes(), 2);
        let a = &report.shards[0].query[0];
        assert!(!a.timed && a.children.len() == 1);
    }

    #[test]
    fn bodies_without_a_profile_are_not_reports() {
        for body in [
            "",
            "not json",
            "{}",
            "[]",
            r#"{"profile": 1}"#,
            r#"{"profile": {"shards": "x"}}"#,
            r#"{"hits": {"hits": []}}"#,
        ] {
            assert!(parse_profile(body).is_none(), "{body:?}");
        }
    }

    #[test]
    fn odd_field_types_lose_the_field_not_the_node() {
        let body = r#"{"profile": {"shards": [{"id": 7, "searches": [{"query": [
            {"type": 3, "description": null, "time_in_nanos": "slow",
             "breakdown": {"a": "x", "b": 2.0, "c": -1}, "debug": {"d": [1, 2]},
             "children": [5, null, {"type": "ok", "time_in_nanos": 4}]}],
            "rewrite_time": "soon"}]}]}}"#;
        let report = parse_profile(body).unwrap();
        let node = &report.shards[0].query[0];
        assert_eq!(node.kind, "3");
        assert!(!node.timed);
        assert_eq!(node.breakdown, [("b".to_string(), 2)]);
        assert_eq!(node.debug, [("d".to_string(), "[1,2]".to_string())]);
        assert_eq!(node.children.len(), 1);
        assert_eq!(report.shards[0].rewrite_ns, 0);
    }

    #[test]
    fn every_prefix_of_a_response_is_handled() {
        for end in 0..=FIXTURE.len() {
            if FIXTURE.is_char_boundary(end) {
                let _ = parse_profile(&FIXTURE[..end]);
            }
        }
    }

    proptest! {
        #[test]
        fn arbitrary_text_never_panics(s in ".{0,200}") {
            let _ = parse_profile(&s);
        }

        #[test]
        fn arbitrary_bodies_never_panic_when_deriving(body in ".{0,120}") {
            let _ = derive_profile(&req("POST", "_search", Some(&body)));
        }
    }
}
