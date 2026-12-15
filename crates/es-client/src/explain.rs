//! Explain: asking a search for the explanation of every hit's score, and reading it.
//!
//! Elasticsearch explains a score when the body has `"explain": true`; each hit then carries an
//! `_explanation` tree. The derived request is the user's request with that one key set.

use serde_json::{Map, Value};

use crate::Request;

/// Why a request cannot be explained. The console sends such a request unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    /// Only the plain `_search` endpoint has hits with scores.
    #[error("only _search requests have scores to explain")]
    NotQuery,
    /// The body is not one JSON object, for instance while it is still being typed.
    #[error("the request body is not a JSON object")]
    BodyNotObject,
}

/// The same search with `"explain": true` in its body, so every hit carries the explanation of
/// its score. Other keys and their order are kept; a request without a body gets
/// `{"explain": true}`. Only the plain `_search` endpoint is changed, like Profile.
pub fn derive_scores(req: &Request) -> Result<Request, Refusal> {
    if !crate::profile::can_profile(&req.method, &req.path) {
        return Err(Refusal::NotQuery);
    }
    let mut body = match req.body.as_deref().map(str::trim) {
        None | Some("") => Map::new(),
        Some(text) => match serde_json::from_str::<Value>(text) {
            Ok(Value::Object(map)) => map,
            _ => return Err(Refusal::BodyNotObject),
        },
    };
    body.insert("explain".into(), Value::Bool(true));
    let mut text =
        serde_json::to_string_pretty(&Value::Object(body)).map_err(|_| Refusal::BodyNotObject)?;
    text.push('\n');
    Ok(Request {
        method: req.method.clone(),
        path: req.path.clone(),
        body: Some(text),
    })
}

/// One line of a hit's score explanation: a value, what it is, and the parts it is made of.
#[derive(Debug, Clone, PartialEq)]
pub struct ScoreNode {
    pub value: f64,
    pub description: String,
    pub details: Vec<ScoreNode>,
}

fn score_node(value: &Value, depth: usize) -> Option<ScoreNode> {
    let map = value.as_object()?;
    // A hit is never nested this deep; the bound keeps a hostile document from recursing.
    let details = if depth < 64 {
        map.get("details")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(|d| score_node(d, depth + 1))
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    Some(ScoreNode {
        value: map.get("value").and_then(Value::as_f64).unwrap_or(0.),
        description: map
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        details,
    })
}

/// The explanation of a hit given as its JSON text (the `_explanation` key); `None` when the hit
/// has none.
pub fn parse_hit_explanation(hit: &str) -> Option<ScoreNode> {
    let root: Value = serde_json::from_str(hit).ok()?;
    score_node(root.get("_explanation")?, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(method: &str, path: &str, body: Option<&str>) -> Request {
        Request {
            method: method.into(),
            path: path.into(),
            body: body.map(str::to_owned),
        }
    }

    #[test]
    fn scores_add_one_key_and_keep_the_rest() {
        let got = derive_scores(&req(
            "POST",
            "logs/_search",
            Some(r#"{"size": 1, "query": {"match_all": {}}}"#),
        ))
        .unwrap();
        let text = got.body.unwrap();
        assert!(text.find("size").unwrap() < text.find("query").unwrap());
        let sent: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(sent["explain"], true);
        assert_eq!(sent["size"], 1);
        assert_eq!(got.path, "logs/_search");
        let bare = derive_scores(&req("GET", "_search", None)).unwrap();
        assert_eq!(bare.body.unwrap().trim(), "{\n  \"explain\": true\n}");
        for (method, path) in [
            ("POST", "logs/_count"),
            ("GET", "_cat/indices"),
            ("POST", "_msearch"),
        ] {
            assert_eq!(
                derive_scores(&req(method, path, None)).err(),
                Some(Refusal::NotQuery)
            );
        }
        assert_eq!(
            derive_scores(&req("GET", "_search", Some("[1]"))).err(),
            Some(Refusal::BodyNotObject)
        );
    }

    #[test]
    fn a_hits_explanation_is_a_tree() {
        let hit = r#"{"_id": "1", "_explanation": {"value": 3.5, "description": "sum of:",
            "details": [{"value": 1.5, "description": "a", "details": []},
                        {"value": 2.0, "description": "b",
                         "details": [{"value": 2.0, "description": "c"}]}]}}"#;
        let root = parse_hit_explanation(hit).unwrap();
        assert_eq!(root.value, 3.5);
        assert_eq!(root.details.len(), 2);
        assert_eq!(root.details[1].details[0].description, "c");
        assert_eq!(parse_hit_explanation(r#"{"_id": "1"}"#), None);
        assert_eq!(parse_hit_explanation("not json"), None);
    }
}
