//! Local monitoring history: numeric samples appended to a JSONL file on this computer.
//!
//! The file never holds a raw response, a cluster URL, a user name or a credential. Samples are
//! keyed by a hash of the local connection name, so the file cannot be read as a list of the
//! clusters someone connects to. A malformed line (a crash can leave one at the end) is skipped
//! instead of making the whole history unreadable.

use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::monitoring::HealthStatus;
use crate::{Error, Result};

/// The default number of days a sample is kept. Exposed for the settings UI and documentation.
pub const DEFAULT_RETENTION_DAYS: u64 = 7;

/// One sample of the cluster-level values the Dashboard charts draw. Node and index detail
/// histories stay in memory: they are larger and only useful while their page is open.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HistoryPoint {
    /// Unix milliseconds.
    pub at: u64,
    /// [`connection_key`] of the connection that produced the sample.
    pub cluster: String,
    pub status: HealthStatus,
    pub nodes: Option<u32>,
    pub active_shards: Option<u32>,
    pub unassigned_shards: Option<u32>,
    pub active_shards_percent: Option<f64>,
    pub docs: Option<u64>,
    pub store_bytes: Option<u64>,
    pub cpu_percent: Option<f64>,
    pub heap_percent: Option<f64>,
    pub disk_percent: Option<f64>,
    pub indexing_per_sec: Option<f64>,
    pub search_per_sec: Option<f64>,
    pub indexing_latency_ms: Option<f64>,
    pub search_latency_ms: Option<f64>,
    pub gc_percent: Option<f64>,
    pub rejected_per_sec: Option<f64>,
}

/// A stable, non-reversible key for a saved connection name. FNV-1a is used instead of the
/// standard hasher because the latter is not guaranteed to keep its output across Rust releases,
/// and the key has to survive an application upgrade.
pub fn connection_key(name: &str) -> String {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in name.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Unix milliseconds, saturating at zero for a clock before the epoch.
pub fn unix_millis(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// The inverse of [`unix_millis`].
pub fn from_unix_millis(ms: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(ms)
}

/// What one read of the file produced. `skipped` counts lines that did not parse, so the page can
/// say the file is partly unreadable instead of pretending the gap is missing data.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Loaded {
    pub points: Vec<HistoryPoint>,
    pub skipped: usize,
}

/// Appends one sample. The file is opened per write: at the Dashboard's five-second default pace
/// this is a handful of bytes every few seconds, and keeping no handle open means a crash cannot
/// leave an unflushed buffer behind.
pub fn append(path: &Path, point: &HistoryPoint) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| Error::Config(e.to_string()))?;
    }
    let mut line = serde_json::to_string(point).map_err(|e| Error::Config(e.to_string()))?;
    line.push('\n');
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)
        .map_err(|e| Error::Config(e.to_string()))?;
    // A crash during an earlier append can leave a line without its newline. Adding one first
    // keeps this sample from being glued to the broken tail.
    let len = file
        .metadata()
        .map_err(|e| Error::Config(e.to_string()))?
        .len();
    if len > 0 {
        file.seek(SeekFrom::End(-1))
            .map_err(|e| Error::Config(e.to_string()))?;
        let mut last = [0_u8; 1];
        file.read_exact(&mut last)
            .map_err(|e| Error::Config(e.to_string()))?;
        if last[0] != b'\n' {
            file.write_all(b"\n")
                .map_err(|e| Error::Config(e.to_string()))?;
        }
    }
    file.write_all(line.as_bytes())
        .map_err(|e| Error::Config(e.to_string()))
}

/// Reads the samples of one connection at or after `since`.
pub fn load(path: &Path, cluster: &str, since: SystemTime) -> Result<Loaded> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Loaded::default()),
        Err(e) => return Err(Error::Config(e.to_string())),
    };
    let since = unix_millis(since);
    let mut loaded = Loaded::default();
    for line in BufReader::new(file).lines() {
        let line = line.map_err(|e| Error::Config(e.to_string()))?;
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<HistoryPoint>(&line) {
            Ok(point) if point.cluster == cluster && point.at >= since => {
                loaded.points.push(point);
            }
            Ok(_) => {}
            Err(_) => loaded.skipped += 1,
        }
    }
    loaded.points.sort_by_key(|point| point.at);
    Ok(loaded)
}

/// Drops every sample older than `before` from every connection. The file is rewritten through a
/// temporary file, so a crash in the middle cannot lose the samples that are kept.
pub fn prune(path: &Path, before: SystemTime) -> Result<()> {
    let before = unix_millis(before);
    rewrite(path, |point| point.at >= before)
}

/// Removes one connection's samples and keeps every other connection's.
pub fn clear(path: &Path, cluster: &str) -> Result<()> {
    rewrite(path, |point| point.cluster != cluster)
}

fn rewrite(path: &Path, keep: impl Fn(&HistoryPoint) -> bool) -> Result<()> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(Error::Config(e.to_string())),
    };
    let mut kept = String::new();
    for line in BufReader::new(file).lines() {
        let line = line.map_err(|e| Error::Config(e.to_string()))?;
        let Ok(point) = serde_json::from_str::<HistoryPoint>(&line) else {
            continue;
        };
        if keep(&point) {
            let line = serde_json::to_string(&point).map_err(|e| Error::Config(e.to_string()))?;
            kept.push_str(&line);
            kept.push('\n');
        }
    }
    if kept.is_empty() {
        // There is nothing left to read; removing the file also removes the connection key.
        if let Err(e) = std::fs::remove_file(path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(Error::Config(e.to_string()));
        }
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| Error::Config(e.to_string()))?;
    }
    let tmp = path.with_extension("jsonl.tmp");
    std::fs::write(&tmp, kept).map_err(|e| Error::Config(e.to_string()))?;
    std::fs::rename(&tmp, path).map_err(|e| Error::Config(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "esdeck-monitoring-history-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn point(cluster: &str, at: u64) -> HistoryPoint {
        HistoryPoint {
            at,
            cluster: cluster.into(),
            status: HealthStatus::Green,
            cpu_percent: Some(31.5),
            indexing_per_sec: Some(12.0),
            ..HistoryPoint::default()
        }
    }

    #[test]
    fn a_key_is_stable_and_does_not_contain_the_name() {
        let key = connection_key("production");
        assert_eq!(key, connection_key("production"));
        assert_ne!(key, connection_key("staging"));
        assert!(!key.contains("production"));
        assert_eq!(key.len(), 16);
    }

    #[test]
    fn samples_round_trip_one_connection_at_a_time() {
        let dir = dir("round-trip");
        let path = dir.join("monitoring-history.jsonl");
        append(&path, &point("a", 1_000)).unwrap();
        append(&path, &point("b", 1_500)).unwrap();
        append(&path, &point("a", 2_000)).unwrap();

        let loaded = load(&path, "a", SystemTime::UNIX_EPOCH).unwrap();
        assert_eq!(loaded.points.len(), 2);
        assert_eq!(loaded.points[0].at, 1_000);
        assert_eq!(loaded.points[0].cpu_percent, Some(31.5));
        assert_eq!(loaded.points[1].at, 2_000);
        assert_eq!(loaded.skipped, 0);

        let since = from_unix_millis(1_100);
        let loaded = load(&path, "a", since).unwrap();
        assert_eq!(loaded.points.len(), 1);
        assert_eq!(loaded.points[0].at, 2_000);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_broken_tail_is_skipped_and_does_not_swallow_the_next_sample() {
        let dir = dir("broken");
        let path = dir.join("monitoring-history.jsonl");
        append(&path, &point("a", 1_000)).unwrap();
        // A crash during an append can leave a partial object with no newline.
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(br#"{"at":2000,"cluster":"a""#)
            .unwrap();
        append(&path, &point("a", 3_000)).unwrap();

        let loaded = load(&path, "a", SystemTime::UNIX_EPOCH).unwrap();
        assert_eq!(loaded.points.len(), 2);
        assert_eq!(loaded.skipped, 1);
        assert_eq!(loaded.points[1].at, 3_000);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pruning_keeps_recent_samples_and_clear_keeps_other_connections() {
        let dir = dir("prune");
        let path = dir.join("monitoring-history.jsonl");
        append(&path, &point("a", 1_000)).unwrap();
        append(&path, &point("a", 3_000)).unwrap();
        append(&path, &point("b", 4_000)).unwrap();

        prune(&path, from_unix_millis(2_000)).unwrap();
        let loaded = load(&path, "a", SystemTime::UNIX_EPOCH).unwrap();
        assert_eq!(loaded.points.len(), 1);
        assert_eq!(loaded.points[0].at, 3_000);
        let other = load(&path, "b", SystemTime::UNIX_EPOCH).unwrap();
        assert_eq!(other.points.len(), 1);

        clear(&path, "a").unwrap();
        assert!(
            load(&path, "a", SystemTime::UNIX_EPOCH)
                .unwrap()
                .points
                .is_empty()
        );
        assert_eq!(
            load(&path, "b", SystemTime::UNIX_EPOCH)
                .unwrap()
                .points
                .len(),
            1
        );

        clear(&path, "b").unwrap();
        assert!(!path.exists(), "the empty file is removed");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_missing_file_is_an_empty_history() {
        let dir = dir("missing");
        let path = dir.join("monitoring-history.jsonl");
        let loaded = load(&path, "a", SystemTime::UNIX_EPOCH).unwrap();
        assert!(loaded.points.is_empty());
        prune(&path, SystemTime::UNIX_EPOCH).unwrap();
        clear(&path, "a").unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn timestamps_round_trip_through_milliseconds() {
        let at = UNIX_EPOCH + Duration::from_millis(1_765_000_000_123);
        assert_eq!(unix_millis(at), 1_765_000_000_123);
        assert_eq!(
            unix_millis(from_unix_millis(1_765_000_000_123)),
            1_765_000_000_123
        );
    }
}
