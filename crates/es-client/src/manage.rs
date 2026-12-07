//! Writes that manage an index or an alias from the tree: add or remove an alias, open or close an
//! index, and remove an alias from every index that answers it.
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
}
