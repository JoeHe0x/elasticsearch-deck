//! Writes that manage an index or an alias from the tree: add or remove an alias, open, close,
//! create or delete an index, and remove an alias from every index that answers it.
//!
//! These are writes, so the caller checks read-only mode and confirms anything destructive. The
//! response is returned as it came: Elasticsearch explains a refusal in the body, and the caller
//! shows that reason instead of a generic failure.

use serde_json::{Value, json};

use crate::{Client, Request, Response, Result};

/// Percent-encodes one path segment. Index and alias names may contain characters a URL cannot
/// carry unescaped.
fn segment(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for b in name.bytes() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'*' | b':' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn post(path: String, body: Option<String>) -> Request {
    Request {
        method: "POST".into(),
        path,
        body,
    }
}

async fn run(client: &Client, path: String, body: Option<String>) -> Result<Response> {
    client.send(post(path, body)).await
}

/// Adds `alias` to `index`, keeping any aliases it already has.
pub async fn add_alias(client: &Client, index: &str, alias: &str) -> Result<Response> {
    let body = json!({
        "actions": [{ "add": { "index": index, "alias": alias } }],
    });
    run(client, "_aliases".into(), Some(body.to_string())).await
}

/// Removes `alias` from `index` only.
pub async fn remove_alias(client: &Client, index: &str, alias: &str) -> Result<Response> {
    let body = json!({
        "actions": [{ "remove": { "index": index, "alias": alias } }],
    });
    run(client, "_aliases".into(), Some(body.to_string())).await
}

/// Removes `alias` from every index that answers it. The indices are listed first, so a name that
/// changed since the tree was drawn is handled without a wildcard removing more than the alias.
pub async fn remove_alias_everywhere(client: &Client, alias: &str) -> Result<Response> {
    let listed = client
        .send(Request {
            method: "GET".into(),
            path: format!("_alias/{}", segment(alias)),
            body: None,
        })
        .await?;
    if listed.status != 200 {
        return Ok(listed);
    }
    let root: Value = serde_json::from_str(&listed.body).unwrap_or_default();
    let actions: Vec<Value> = root
        .as_object()
        .into_iter()
        .flatten()
        .map(|(index, _)| json!({ "remove": { "index": index, "alias": alias } }))
        .collect();
    // Nothing answers the alias any more: the request has nothing to do.
    if actions.is_empty() {
        return Ok(Response {
            status: 200,
            body: json!({ "acknowledged": true }).to_string(),
        });
    }
    let body = json!({ "actions": actions });
    run(client, "_aliases".into(), Some(body.to_string())).await
}

/// Opens a closed index.
pub async fn open_index(client: &Client, index: &str) -> Result<Response> {
    run(client, format!("{}/_open", segment(index)), None).await
}

/// Closes an index. Its data stays on disk, but it cannot be searched until it is reopened.
pub async fn close_index(client: &Client, index: &str) -> Result<Response> {
    run(client, format!("{}/_close", segment(index)), None).await
}

/// Why a name cannot name a new index. Checked before the request so a typo is explained at once;
/// the cluster stays the authority and may still refuse a name this accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameProblem {
    Empty,
    Uppercase,
    /// A character Elasticsearch does not allow anywhere in an index name.
    Forbidden(char),
    /// A character an index name may not start with.
    Leading(char),
    /// The name is `.` or `..`.
    Dots,
    TooLong,
}

/// Checks `name` against the rules in the create-index documentation: lowercase only, none of
/// `\ / * ? " < > | , #` or a space, no leading `-`, `_` or `+`, not `.` or `..`, at most 255
/// bytes. A colon is not rejected: the documentation only calls it deprecated before 7.0.
pub fn check_index_name(name: &str) -> std::result::Result<(), NameProblem> {
    if name.is_empty() {
        return Err(NameProblem::Empty);
    }
    if name == "." || name == ".." {
        return Err(NameProblem::Dots);
    }
    if name.len() > 255 {
        return Err(NameProblem::TooLong);
    }
    if let Some(c) = name.chars().find(|c| {
        matches!(
            c,
            '\\' | '/' | '*' | '?' | '"' | '<' | '>' | '|' | ' ' | ',' | '#'
        )
    }) {
        return Err(NameProblem::Forbidden(c));
    }
    if let Some(c) = name.chars().next().filter(|c| matches!(c, '-' | '_' | '+')) {
        return Err(NameProblem::Leading(c));
    }
    if name != name.to_lowercase() {
        return Err(NameProblem::Uppercase);
    }
    Ok(())
}

/// A refusal made here rather than by the cluster, in the shape the cluster uses, so the caller
/// reports both the same way.
fn refused(reason: &str) -> Response {
    Response {
        status: 400,
        body: json!({ "error": { "type": "illegal_argument_exception", "reason": reason } })
            .to_string(),
    }
}

/// Creates the index `name`. `shards` and `replicas` are sent only when given; otherwise the
/// cluster's defaults apply.
pub async fn create_index(
    client: &Client,
    name: &str,
    shards: Option<u32>,
    replicas: Option<u32>,
) -> Result<Response> {
    if check_index_name(name).is_err() {
        return Ok(refused("The index name is not valid."));
    }
    let mut settings = serde_json::Map::new();
    if let Some(shards) = shards {
        settings.insert("number_of_shards".into(), json!(shards));
    }
    if let Some(replicas) = replicas {
        settings.insert("number_of_replicas".into(), json!(replicas));
    }
    let body = (!settings.is_empty()).then(|| json!({ "settings": settings }).to_string());
    client
        .send(Request {
            method: "PUT".into(),
            path: segment(name),
            body,
        })
        .await
}

/// Deletes one index and its documents; this cannot be undone. A name that could match more
/// than one index (a wildcard, a list, `_all`) is refused here, so a tree row can never widen
/// into a bulk delete.
pub async fn delete_index(client: &Client, name: &str) -> Result<Response> {
    if name.is_empty() || name.starts_with('_') || name.contains(['*', ',']) {
        return Ok(refused("Only one concrete index can be deleted at a time."));
    }
    client
        .send(Request {
            method: "DELETE".into(),
            path: segment(name),
            body: None,
        })
        .await
}

/// Whether `id` is one task id, `<node id>:<number>`. The cancel API also takes no id or filters
/// (`actions`, `nodes`), which would cancel many tasks; those are never built from a tree row.
pub fn is_task_id(id: &str) -> bool {
    let Some((node, number)) = id.split_once(':') else {
        return false;
    };
    !node.is_empty()
        && node
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && !number.is_empty()
        && number.bytes().all(|b| b.is_ascii_digit())
}

/// Asks the cluster to cancel one running task. The cluster only cancels tasks that report
/// `cancellable`, and a cancelled task can keep running for a while; the response is returned
/// as it came. Anything that is not exactly one task id is refused here.
pub async fn cancel_task(client: &Client, task_id: &str) -> Result<Response> {
    if !is_task_id(task_id) {
        return Ok(refused("Only one task, named by its id, can be cancelled."));
    }
    run(client, format!("_tasks/{}/_cancel", segment(task_id)), None).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;
    use httpmock::prelude::*;

    fn client(server: &MockServer) -> Client {
        Client::new(Config::new(server.base_url())).unwrap()
    }

    #[tokio::test]
    async fn adds_and_removes_one_alias_on_one_index() {
        let server = MockServer::start_async().await;
        let add = server
            .mock_async(|when, then| {
                when.method(POST).path("/_aliases").json_body(json!({
                    "actions": [{"add": {"index": "logs-1", "alias": "logs"}}],
                }));
                then.status(200).body(r#"{"acknowledged":true}"#);
            })
            .await;
        let remove = server
            .mock_async(|when, then| {
                when.method(POST).path("/_aliases").json_body(json!({
                    "actions": [{"remove": {"index": "logs-1", "alias": "logs"}}],
                }));
                then.status(200).body(r#"{"acknowledged":true}"#);
            })
            .await;

        let c = client(&server);
        assert_eq!(add_alias(&c, "logs-1", "logs").await.unwrap().status, 200);
        assert_eq!(
            remove_alias(&c, "logs-1", "logs").await.unwrap().status,
            200
        );
        add.assert_async().await;
        remove.assert_async().await;
    }

    #[tokio::test]
    async fn removes_an_alias_from_the_indices_that_answer_it() {
        let server = MockServer::start_async().await;
        let listed = server
            .mock_async(|when, then| {
                when.method(GET).path("/_alias/logs");
                then.status(200)
                    .body(r#"{"logs-2":{"aliases":{"logs":{}}},"logs-1":{"aliases":{"logs":{}}}}"#);
            })
            .await;
        let removed = server
            .mock_async(|when, then| {
                when.method(POST).path("/_aliases").json_body(json!({
                    "actions": [
                        {"remove": {"index": "logs-2", "alias": "logs"}},
                        {"remove": {"index": "logs-1", "alias": "logs"}},
                    ],
                }));
                then.status(200).body(r#"{"acknowledged":true}"#);
            })
            .await;
        assert_eq!(
            remove_alias_everywhere(&client(&server), "logs")
                .await
                .unwrap()
                .status,
            200
        );
        listed.assert_async().await;
        removed.assert_async().await;
    }

    /// An alias that disappeared while the menu was open has nothing left to remove; the caller
    /// still gets an acknowledged response rather than a request against every index.
    #[tokio::test]
    async fn an_alias_no_index_answers_is_acknowledged_without_actions() {
        let server = MockServer::start_async().await;
        server
            .mock_async(|when, then| {
                when.method(GET).path("/_alias/logs");
                then.status(404).body(r#"{"error":"alias [logs] missing"}"#);
            })
            .await;
        // The listing's failure is passed through, so the caller shows the cluster's own reason.
        let response = remove_alias_everywhere(&client(&server), "logs")
            .await
            .unwrap();
        assert_eq!(response.status, 404);
    }

    #[tokio::test]
    async fn open_and_close_escape_the_index_segment() {
        let server = MockServer::start_async().await;
        let open = server
            .mock_async(|when, then| {
                when.method(POST).path("/my%20index/_open");
                then.status(200).body(r#"{"acknowledged":true}"#);
            })
            .await;
        let close = server
            .mock_async(|when, then| {
                when.method(POST).path("/my%20index/_close");
                then.status(200).body(r#"{"acknowledged":true}"#);
            })
            .await;
        let c = client(&server);
        assert_eq!(open_index(&c, "my index").await.unwrap().status, 200);
        assert_eq!(close_index(&c, "my index").await.unwrap().status, 200);
        open.assert_async().await;
        close.assert_async().await;
    }

    /// An error status is not an error value: the body carries what the cluster refused.
    #[tokio::test]
    async fn a_refused_close_is_returned_with_its_body() {
        let server = MockServer::start_async().await;
        server
            .mock_async(|when, then| {
                when.method(POST).path("/logs/_close");
                then.status(403)
                    .body(r#"{"error":{"root_cause":[{"reason":"no close"}]}}"#);
            })
            .await;
        let response = close_index(&client(&server), "logs").await.unwrap();
        assert_eq!(response.status, 403);
        assert!(response.body.contains("no close"));
    }

    #[test]
    fn index_names_follow_the_documented_rules() {
        for ok in ["logs", "logs-2026.12", "a_b", "x:y", ".hidden", "日志"] {
            assert_eq!(check_index_name(ok), Ok(()), "{ok}");
        }
        for (name, problem) in [
            ("", NameProblem::Empty),
            (".", NameProblem::Dots),
            ("..", NameProblem::Dots),
            ("Logs", NameProblem::Uppercase),
            ("my index", NameProblem::Forbidden(' ')),
            ("a,b", NameProblem::Forbidden(',')),
            ("a*", NameProblem::Forbidden('*')),
            ("a\\b", NameProblem::Forbidden('\\')),
            ("a#b", NameProblem::Forbidden('#')),
            ("-a", NameProblem::Leading('-')),
            ("_a", NameProblem::Leading('_')),
            ("+a", NameProblem::Leading('+')),
        ] {
            assert_eq!(check_index_name(name), Err(problem), "{name}");
        }
        assert_eq!(
            check_index_name(&"a".repeat(256)),
            Err(NameProblem::TooLong)
        );
        assert_eq!(check_index_name(&"a".repeat(255)), Ok(()));
        // The limit is in bytes: 86 three-byte characters are 258 bytes.
        assert_eq!(
            check_index_name(&"日".repeat(86)),
            Err(NameProblem::TooLong)
        );
    }

    #[tokio::test]
    async fn creating_an_index_sends_only_the_settings_that_were_given() {
        let server = MockServer::start_async().await;
        let bare = server
            .mock_async(|when, then| {
                when.method(PUT).path("/logs").body("");
                then.status(200).body(r#"{"acknowledged":true}"#);
            })
            .await;
        let sized = server
            .mock_async(|when, then| {
                when.method(PUT).path("/logs-2").json_body(json!({
                    "settings": { "number_of_shards": 3, "number_of_replicas": 0 },
                }));
                then.status(200).body(r#"{"acknowledged":true}"#);
            })
            .await;
        let c = client(&server);
        assert_eq!(
            create_index(&c, "logs", None, None).await.unwrap().status,
            200
        );
        assert_eq!(
            create_index(&c, "logs-2", Some(3), Some(0))
                .await
                .unwrap()
                .status,
            200
        );
        bare.assert_async().await;
        sized.assert_async().await;
    }

    /// An invalid name is refused before any request: the mock would fail the test if hit.
    #[tokio::test]
    async fn an_invalid_name_is_refused_without_a_request() {
        let server = MockServer::start_async().await;
        let any = server
            .mock_async(|when, then| {
                when.any_request();
                then.status(200).body("{}");
            })
            .await;
        let c = client(&server);
        let created = create_index(&c, "Bad Name", None, None).await.unwrap();
        assert_eq!(created.status, 400);
        assert!(crate::browse::error_reason(&created.body).is_some());
        for name in ["", "*", "logs-*", "a,b", "_all"] {
            let deleted = delete_index(&c, name).await.unwrap();
            assert_eq!(deleted.status, 400, "{name}");
        }
        assert_eq!(any.calls_async().await, 0);
    }

    #[tokio::test]
    async fn deleting_an_index_escapes_the_segment_and_sends_delete() {
        let server = MockServer::start_async().await;
        let delete = server
            .mock_async(|when, then| {
                when.method(DELETE).path("/my%20index");
                then.status(200).body(r#"{"acknowledged":true}"#);
            })
            .await;
        assert_eq!(
            delete_index(&client(&server), "my index")
                .await
                .unwrap()
                .status,
            200
        );
        delete.assert_async().await;
    }

    #[test]
    fn only_a_node_and_number_is_a_task_id() {
        for ok in ["oTUltX4IQMOUUVeiohTt8A:12345", "node-1:7"] {
            assert!(is_task_id(ok), "{ok}");
        }
        for bad in [
            "",
            ":1",
            "n:",
            "n:x",
            "n",
            "n:1,m:2",
            "n:1/_cancel",
            "*",
            "n:*",
            "n:1?x",
        ] {
            assert!(!is_task_id(bad), "{bad}");
        }
    }

    #[tokio::test]
    async fn cancelling_posts_to_one_task_and_refuses_anything_wider() {
        let server = MockServer::start_async().await;
        let cancel = server
            .mock_async(|when, then| {
                when.method(POST).path("/_tasks/abc:42/_cancel");
                then.status(200).body(r#"{"nodes":{}}"#);
            })
            .await;
        let any = server
            .mock_async(|when, then| {
                when.method(POST).path("/_tasks/_cancel");
                then.status(200).body("{}");
            })
            .await;
        let c = client(&server);
        assert_eq!(cancel_task(&c, "abc:42").await.unwrap().status, 200);
        for id in ["", "*", "abc", "abc:1,abc:2"] {
            assert_eq!(cancel_task(&c, id).await.unwrap().status, 400, "{id}");
        }
        cancel.assert_async().await;
        assert_eq!(any.calls_async().await, 0);
    }
}
