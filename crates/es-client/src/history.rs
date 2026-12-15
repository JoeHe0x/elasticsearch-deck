//! Request history: a capped JSON file of what was sent, per connection. Credentials never get here,
//! since they live in the connection, not in the request text; requests to the security APIs are
//! skipped because their bodies carry passwords and API keys.

use std::path::Path;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::{Error, Result};

/// Oldest entries are dropped beyond this many.
pub const MAX_ENTRIES: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub connection: String,
    pub method: String,
    /// Includes the query string, as typed.
    pub path: String,
    pub body: Option<String>,
    /// The console the request was sent from, by name. Files written before it was recorded have
    /// none, and so does a request sent from somewhere that is not a console.
    #[serde(default)]
    pub console: Option<String>,
    /// Unix seconds of the latest send.
    pub at: u64,
    /// How many times this request was sent. Files written before the count existed read as 1.
    #[serde(default = "one")]
    pub count: u32,
}

fn one() -> u32 {
    1
}

/// Appends `entry` (newest last). An earlier send of the same request on the same connection is
/// folded into it: the older entry is dropped and its count carried over, so each request appears
/// once, at the position of its latest send, and under the console of its latest send. Returns false when it was not recorded: a request
/// whose body may hold credentials.
pub fn record(entries: &mut Vec<Entry>, mut entry: Entry) -> bool {
    let sensitive = entry
        .path
        .split(['/', '?'])
        .any(|s| s == "_security" || s == "_xpack");
    if sensitive {
        return false;
    }
    let same = |e: &Entry| {
        (&e.connection, &e.method, &e.path, &e.body)
            == (&entry.connection, &entry.method, &entry.path, &entry.body)
    };
    let earlier: u32 = entries.iter().filter(|e| same(e)).map(|e| e.count).sum();
    entries.retain(|e| !same(e));
    entry.count = entry.count.max(1).saturating_add(earlier);
    entries.push(entry);
    if entries.len() > MAX_ENTRIES {
        entries.drain(..entries.len() - MAX_ENTRIES);
    }
    true
}

/// A missing file is an empty list; an unreadable one is moved aside and reported (see `store::read_json`).
/// Also used for the saved-item file.
pub fn load<T: DeserializeOwned>(path: &Path) -> Result<Vec<T>> {
    Ok(crate::store::read_json(path)?.unwrap_or_default())
}

pub fn save<T: Serialize>(path: &Path, entries: &[T]) -> Result<()> {
    let text = serde_json::to_string(entries).map_err(|e| Error::Config(e.to_string()))?;
    crate::store::write_atomic(path, &text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str) -> Entry {
        Entry {
            connection: "c".into(),
            method: "GET".into(),
            path: path.into(),
            body: None,
            console: None,
            at: 0,
            count: 1,
        }
    }

    #[test]
    fn folds_repeats_keeps_the_latest_and_skips_security_requests() {
        let mut list = Vec::new();
        assert!(record(&mut list, entry("a")));
        assert!(record(&mut list, entry("a")));
        assert!(record(&mut list, entry("b")));
        assert!(record(&mut list, entry("a")));
        let shown: Vec<_> = list.iter().map(|e| (e.path.as_str(), e.count)).collect();
        assert_eq!(
            shown,
            [("b", 1), ("a", 3)],
            "a is last, and counted 3 times"
        );
        let mut other = entry("b");
        other.connection = "d".into();
        assert!(record(&mut list, other));
        assert_eq!(list.len(), 3, "another connection's request is separate");
        let mut with_body = entry("b");
        with_body.body = Some("{}".into());
        assert!(record(&mut list, with_body));
        assert_eq!(list.len(), 4, "a different body is a different request");
        assert!(!record(&mut list, entry("_security/user/x")));
        assert!(!record(&mut list, entry("/_security")));
        for i in 0..MAX_ENTRIES + 10 {
            record(&mut list, entry(&format!("p{i}")));
        }
        assert_eq!(list.len(), MAX_ENTRIES);
        assert_eq!(list.last().unwrap().path, format!("p{}", MAX_ENTRIES + 9));
    }

    #[test]
    fn an_entry_without_a_count_reads_as_one_send() {
        let text = r#"{"connection":"c","method":"GET","path":"a","body":null,"at":5}"#;
        let e: Entry = serde_json::from_str(text).unwrap();
        assert_eq!(e.count, 1);
        assert_eq!(e.console, None, "and from no console");
    }

    #[test]
    fn file_round_trip() {
        let dir = std::env::temp_dir().join(format!("esdeck-hist-{}", std::process::id()));
        let path = dir.join("history.json");
        assert!(load::<Entry>(&path).unwrap().is_empty());
        save(&path, &[entry("a")]).unwrap();
        assert_eq!(load::<Entry>(&path).unwrap(), [entry("a")]);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
