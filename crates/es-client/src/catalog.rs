//! Read-only listings of cluster objects beyond indices and aliases: nodes, index templates,
//! running tasks and ingest pipelines. Each item carries the request that inspects it.

use serde_json::Value;

use crate::{Client, Request};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub label: String,
    /// The request that shows this object.
    pub request: String,
    /// Bytes the object occupies, where the listing reports it (a node's disk use).
    pub size: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Catalog {
    pub nodes: Vec<Item>,
    pub templates: Vec<Item>,
    pub tasks: Vec<Item>,
    pub pipelines: Vec<Item>,
}

fn escape(name: &str) -> String {
    let mut path = String::new();
    for b in name.bytes() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b':' | b'*' => {
                path.push(b as char)
            }
            _ => path.push_str(&format!("%{b:02X}")),
        }
    }
    path
}

/// `GET {prefix}{name}` with the name escaped, so spaces or `/` in it stay inside one path segment.
fn item(label: &str, prefix: &str, name: &str) -> Item {
    let path = escape(name);
    Item {
        label: label.into(),
        request: format!("GET {prefix}{path}"),
        size: None,
    }
}

fn json(body: &str) -> Value {
    serde_json::from_str(body).unwrap_or(Value::Null)
}

fn sorted(mut items: Vec<Item>) -> Vec<Item> {
    items.sort_by(|a, b| a.label.cmp(&b.label));
    items
}

/// A byte count from a `_cat` column read with `bytes=b`: a JSON number or a string of digits,
/// and nothing for a missing, null or unparsable cell (a closed index has no size).
pub(crate) fn bytes(cell: &Value) -> Option<u64> {
    cell.as_u64()
        .or_else(|| cell.as_str().and_then(|s| s.trim().parse().ok()))
}

/// From `GET _cat/nodes?format=json&bytes=b&h=name,disk.used`.
pub fn parse_nodes(body: &str) -> Vec<Item> {
    let rows = json(body);
    let rows = rows.as_array().into_iter().flatten();
    let items = rows
        .filter_map(|n| Some((n["name"].as_str()?, bytes(&n["disk.used"]))))
        .map(|(name, size)| Item {
            size,
            ..item(name, "_nodes/", name)
        })
        .collect();
    sorted(items)
}

/// From `GET _index_template` (composable) and `GET _template` (legacy); either may be empty.
pub fn parse_templates(composable: &str, legacy: &str) -> Vec<Item> {
    let composable = json(composable);
    let new = composable["index_templates"]
        .as_array()
        .into_iter()
        .flatten();
    let mut items: Vec<Item> = new
        .filter_map(|t| t["name"].as_str())
        .map(|n| item(n, "_index_template/", n))
        .collect();
    if let Some(old) = json(legacy).as_object() {
        items.extend(old.keys().map(|n| item(n, "_template/", n)));
    }
    sorted(items)
}

/// From `GET _tasks`: one item per running task, labelled with its action.
pub fn parse_tasks(body: &str) -> Vec<Item> {
    let body = json(body);
    let nodes = body["nodes"].as_object().into_iter().flatten();
    let mut items = Vec::new();
    for tasks in nodes.filter_map(|(_, n)| n["tasks"].as_object()) {
        for (id, t) in tasks {
            let action = t["action"].as_str().unwrap_or("task");
            items.push(item(&format!("{action} · {id}"), "_tasks/", id));
        }
    }
    sorted(items)
}

/// From `GET _ingest/pipeline`.
pub fn parse_pipelines(body: &str) -> Vec<Item> {
    let body = json(body);
    let names = body.as_object().into_iter().flat_map(|o| o.keys());
    sorted(names.map(|n| item(n, "_ingest/pipeline/", n)).collect())
}

/// Columns asked of `_cat/recovery`, in the order [`Recovery::render`] shows them.
const RECOVERY_COLUMNS: [&str; 9] = [
    "index",
    "shard",
    "type",
    "stage",
    "source_node",
    "target_node",
    "files_percent",
    "bytes_percent",
    "time",
];

/// Most rows [`Recovery::render`] shows; a cluster with many shards would otherwise fill the
/// view with finished recoveries.
const RECOVERY_ROWS: usize = 500;

/// The request that lists shard recoveries, for one index or for all of them. Read-only.
pub fn recovery_request(index: Option<&str>) -> Request {
    let scope = index.map(|i| format!("/{}", escape(i))).unwrap_or_default();
    Request {
        method: "GET".into(),
        path: format!(
            "_cat/recovery{scope}?format=json&h={}",
            RECOVERY_COLUMNS.join(",")
        ),
        body: None,
    }
}

/// Shard recoveries from `GET _cat/recovery?format=json`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Recovery {
    /// One row per recovery, in [`RECOVERY_COLUMNS`] order, unfinished ones first.
    pub rows: Vec<Vec<String>>,
}

impl Recovery {
    pub fn parse(body: &str) -> Self {
        let mut rows: Vec<Vec<String>> = json(body)
            .as_array()
            .into_iter()
            .flatten()
            .map(|r| {
                RECOVERY_COLUMNS
                    .iter()
                    .map(|c| r[*c].as_str().unwrap_or("-").to_string())
                    .collect()
            })
            .collect();
        // A recovery still in progress is what the view is for, so it leads.
        rows.sort_by(|a, b| {
            let done = |r: &Vec<String>| r[3] == "done";
            (done(a), &a[0], a[1].parse::<u32>().unwrap_or(0)).cmp(&(
                done(b),
                &b[0],
                b[1].parse::<u32>().unwrap_or(0),
            ))
        });
        Self { rows }
    }

    /// How many recoveries are not `done`.
    pub fn active(&self) -> usize {
        self.rows.iter().filter(|r| r[3] != "done").count()
    }

    /// An aligned plain-text table with a header, capped at a few hundred rows.
    pub fn render(&self) -> String {
        let shown = &self.rows[..self.rows.len().min(RECOVERY_ROWS)];
        let widths: Vec<usize> = (0..RECOVERY_COLUMNS.len())
            .map(|i| {
                shown
                    .iter()
                    .map(|r| r[i].chars().count())
                    .chain([RECOVERY_COLUMNS[i].chars().count()])
                    .max()
                    .unwrap_or(0)
            })
            .collect();
        let line = |cells: Vec<&str>| {
            let cells: Vec<String> = cells
                .iter()
                .zip(&widths)
                .map(|(c, w)| format!("{c:<w$}"))
                .collect();
            cells.join("  ").trim_end().to_string()
        };
        let mut out = vec![line(RECOVERY_COLUMNS.to_vec())];
        out.extend(
            shown
                .iter()
                .map(|r| line(r.iter().map(String::as_str).collect())),
        );
        out.join("\n")
    }
}

impl Catalog {
    /// Reads every listing; one that fails (no permission, old version) is left empty.
    pub async fn fetch(client: &Client) -> Self {
        let get = async |path: &str| {
            let sent = client
                .send(Request {
                    method: "GET".into(),
                    path: path.into(),
                    body: None,
                })
                .await;
            match sent {
                Ok(r) if r.status == 200 => r.body,
                _ => String::new(),
            }
        };
        let (composable, legacy) = (get("_index_template").await, get("_template").await);
        Self {
            nodes: parse_nodes(&get("_cat/nodes?format=json&bytes=b&h=name,disk.used").await),
            templates: parse_templates(&composable, &legacy),
            tasks: parse_tasks(&get("_tasks").await),
            pipelines: parse_pipelines(&get("_ingest/pipeline").await),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(items: &[Item]) -> Vec<&str> {
        items.iter().map(|i| i.label.as_str()).collect()
    }

    #[test]
    fn nodes_and_pipelines() {
        let nodes = parse_nodes(r#"[{"name":"n2"},{"name":"n1"}]"#);
        assert_eq!(labels(&nodes), ["n1", "n2"]);
        assert_eq!(nodes[0].request, "GET _nodes/n1");
        let p = parse_pipelines(r#"{"b":{},"a":{}}"#);
        assert_eq!(p[0].request, "GET _ingest/pipeline/a");
        assert!(parse_nodes("not json").is_empty());
        let spaced = parse_nodes(r#"[{"name":"my node/1"}]"#);
        assert_eq!(spaced[0].request, "GET _nodes/my%20node%2F1");
    }

    /// A node's size is its disk use, read with `bytes=b`; a node that does not report it still
    /// lists, without one.
    #[test]
    fn nodes_carry_their_disk_use() {
        let nodes = parse_nodes(
            r#"[{"name":"a","disk.used":"1048576"},{"name":"b","disk.used":null},{"name":"c"},
                {"name":"d","disk.used":2048}]"#,
        );
        let sizes: Vec<_> = nodes.iter().map(|n| n.size).collect();
        assert_eq!(sizes, [Some(1_048_576), None, None, Some(2048)]);
    }

    #[test]
    fn templates_come_from_both_apis() {
        let t = parse_templates(
            r#"{"index_templates":[{"name":"new"}]}"#,
            r#"{"old":{"index_patterns":["x*"]}}"#,
        );
        assert_eq!(labels(&t), ["new", "old"]);
        assert_eq!(t[0].request, "GET _index_template/new");
        assert_eq!(t[1].request, "GET _template/old");
    }

    #[test]
    fn tasks_are_flattened_across_nodes() {
        let t = parse_tasks(
            r#"{"nodes":{"n":{"tasks":{"n:7":{"action":"indices:data/read/search"}}}}}"#,
        );
        assert_eq!(labels(&t), ["indices:data/read/search · n:7"]);
        assert_eq!(t[0].request, "GET _tasks/n:7");
    }

    #[test]
    fn recovery_lists_unfinished_shards_first_and_aligns_columns() {
        let body = r#"[
          {"index":"b","shard":"0","type":"peer","stage":"done","source_node":"n1","target_node":"n2","files_percent":"100.0%","bytes_percent":"100.0%","time":"1s"},
          {"index":"a","shard":"1","type":"peer","stage":"index","source_node":"n1","target_node":"n2","files_percent":"40.0%","bytes_percent":"12.5%","time":"3s"}
        ]"#;
        let r = Recovery::parse(body);
        assert_eq!(r.active(), 1);
        assert_eq!(r.rows[0][0], "a");
        let text = r.render();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].starts_with("index  shard"));
        assert!(lines[1].starts_with("a      1"));
        assert!(Recovery::parse("not json").rows.is_empty());
    }

    #[test]
    fn the_recovery_request_is_a_get_that_escapes_the_index() {
        let all = recovery_request(None);
        assert_eq!(all.method, "GET");
        assert!(
            all.path
                .starts_with("_cat/recovery?format=json&h=index,shard")
        );
        let one = recovery_request(Some("my index"));
        assert!(one.path.starts_with("_cat/recovery/my%20index?"));
    }
}
