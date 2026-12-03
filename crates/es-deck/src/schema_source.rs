//! The completion index for the connected cluster's version: a cached copy of the matching
//! `elasticsearch-specification` branch, downloaded on first use. The bundled index stands in until
//! then and whenever the download fails.

use std::path::{Path, PathBuf};
use std::time::Duration;

use es_client::{Client, Config, Request};
use es_dsl_core::{Index, Version};

/// `{branch}` is replaced by a branch name such as `8.19`. The user can point this at a mirror by
/// putting another template in `schema-url.txt` in the config directory.
pub const DEFAULT_URL: &str = "https://raw.githubusercontent.com/elastic/elasticsearch-specification/{branch}/output/schema/schema.json";

/// How many minors below the cluster's to try. The spec has no branch for every minor (7.17 is the
/// last 7.x), so a cluster on 7.19 uses 7.17.
const MINORS_BACK: u32 = 6;

/// Branches to try for a cluster, best first: its own `major.minor`, then lower minors of the same major.
pub fn candidates(version: Version) -> Vec<String> {
    let [major, minor, _] = version;
    (0..=MINORS_BACK.min(minor))
        .map(|back| format!("{major}.{}", minor - back))
        .collect()
}

/// The template in `schema-url.txt`, or the default when there is none.
pub fn url_template(dir: &Path) -> String {
    let custom = std::fs::read_to_string(dir.join("schema-url.txt")).unwrap_or_default();
    let custom = custom.trim();
    if custom.contains("{branch}") {
        custom.to_string()
    } else {
        DEFAULT_URL.to_string()
    }
}

/// Splits `https://host/a/b` into `https://host` and `a/b`.
fn split_url(url: &str) -> Option<(&str, &str)> {
    let rest = url.find("://")? + 3;
    let slash = rest + url[rest..].find('/')?;
    Some((&url[..slash], &url[slash + 1..]))
}

/// The branch whose descriptions older branches borrow (see [`es_deck_schema::fill_docs`]). Newer
/// branches describe about twice as many properties as 7.17 does.
pub const DOC_DONOR: &str = "8.19";

/// Whether the index for `branch` borrows descriptions from [`DOC_DONOR`]: the branches before 8.
fn needs_donor(branch: &str) -> bool {
    branch
        .split('.')
        .next()
        .and_then(|major| major.parse::<u32>().ok())
        .is_some_and(|major| major < 8)
}

/// Bumped when the index gains something an older cached one lacks, so those are rebuilt instead of
/// read: 2 added reference links and whole descriptions.
const CACHE_GEN: u32 = 2;

fn cache_path(dir: &Path, branch: &str) -> PathBuf {
    dir.join(format!("index-{branch}-{CACHE_GEN}.json"))
}

/// Where the index with borrowed descriptions is kept. A different file from [`cache_path`], so an
/// index cached before descriptions were borrowed is never mistaken for a finished one.
fn enriched_path(dir: &Path, branch: &str) -> PathBuf {
    dir.join(format!("index-{branch}-{CACHE_GEN}-docs.json"))
}

fn read_index(path: &Path) -> Option<Index> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// The cached index of the best candidate that has a finished one: with borrowed descriptions
/// where the branch borrows them.
fn cached(dir: &Path, branches: &[String]) -> Option<Index> {
    branches.iter().find_map(|branch| {
        read_index(&if needs_donor(branch) {
            enriched_path(dir, branch)
        } else {
            cache_path(dir, branch)
        })
    })
}

/// The cached index of the best candidate, with its branch, whether or not it borrowed anything.
fn cached_plain(dir: &Path, branches: &[String]) -> Option<(String, Index)> {
    branches
        .iter()
        .find_map(|branch| Some((branch.clone(), read_index(&cache_path(dir, branch))?)))
}

/// What asking the server for one branch's spec came to.
enum Fetched {
    Found(Index),
    /// No branch of that name: the caller can try another.
    Missing,
    Failed,
}

/// The index of `branch`, converted and cached as is. Blocking work inside.
async fn fetch(dir: &Path, template: &str, branch: &str) -> Fetched {
    let url = template.replace("{branch}", branch);
    let Some((base, path)) = split_url(&url) else {
        return Fetched::Failed;
    };
    let mut config = Config::new(base);
    config.timeout = Duration::from_secs(120);
    let Ok(client) = Client::new(config) else {
        return Fetched::Failed;
    };
    let request = Request {
        method: "GET".into(),
        path: path.into(),
        body: None,
    };
    let Ok(response) = client.send(request).await else {
        return Fetched::Failed;
    };
    match response.status {
        200 => match es_deck_schema::convert(&response.body) {
            Ok(index) => {
                write_cache(&cache_path(dir, branch), &index);
                Fetched::Found(index)
            }
            Err(_) => Fetched::Failed,
        },
        404 => Fetched::Missing,
        _ => Fetched::Failed,
    }
}

/// A finished cached index when one exists for any candidate, else the first branch the server has,
/// converted and cached. A branch before 8 also borrows [`DOC_DONOR`]'s descriptions; when that
/// download fails the plain index is returned and the next connection tries again. `None` leaves
/// the caller on the bundled index. Blocking work inside: run it off the UI thread.
pub async fn load(dir: PathBuf, version: Version) -> Option<Index> {
    let branches = candidates(version);
    if let Some(index) = cached(&dir, &branches) {
        return Some(index);
    }
    let template = url_template(&dir);
    let (branch, mut index) = match cached_plain(&dir, &branches) {
        Some(found) => found,
        None => {
            let mut found = None;
            for branch in &branches {
                match fetch(&dir, &template, branch).await {
                    Fetched::Found(index) => {
                        found = Some((branch.clone(), index));
                        break;
                    }
                    // No branch for this minor: try the next lower one.
                    Fetched::Missing => continue,
                    Fetched::Failed => return None,
                }
            }
            found?
        }
    };
    if needs_donor(&branch) {
        let donor = match read_index(&cache_path(&dir, DOC_DONOR)) {
            Some(donor) => Some(donor),
            None => match fetch(&dir, &template, DOC_DONOR).await {
                Fetched::Found(donor) => Some(donor),
                Fetched::Missing | Fetched::Failed => None,
            },
        };
        if let Some(donor) = donor {
            es_deck_schema::fill_docs(&mut index, &donor);
            write_cache(&enriched_path(&dir, &branch), &index);
        }
    }
    Some(index)
}

fn write_cache(path: &Path, index: &Index) {
    let tmp = path.with_extension("tmp");
    // A failed write only means the next connection downloads again.
    let Ok(bytes) = serde_json::to_vec(index) else {
        return;
    };
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cluster_tries_its_own_minor_then_lower_ones_of_the_same_major() {
        assert_eq!(candidates([8, 11, 3])[..2], ["8.11", "8.10"]);
        assert_eq!(
            candidates([7, 19, 0]),
            ["7.19", "7.18", "7.17", "7.16", "7.15", "7.14", "7.13"]
        );
        assert_eq!(candidates([9, 0, 1]), ["9.0"]);
    }

    #[test]
    fn urls_split_into_host_and_path() {
        assert_eq!(
            split_url("https://mirror.corp/spec/8.19/schema.json"),
            Some(("https://mirror.corp", "spec/8.19/schema.json"))
        );
        assert_eq!(split_url("not a url"), None);
        assert_eq!(split_url("https://host-only"), None);
    }

    #[test]
    fn a_template_without_the_branch_placeholder_is_ignored() {
        let dir = std::env::temp_dir().join("esdeck-schema-url");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("schema-url.txt"),
            "https://mirror/x/{branch}/s.json\n",
        )
        .unwrap();
        assert_eq!(url_template(&dir), "https://mirror/x/{branch}/s.json");
        std::fs::write(dir.join("schema-url.txt"), "https://mirror/x/s.json").unwrap();
        assert_eq!(url_template(&dir), DEFAULT_URL);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_cached_index_is_used_without_the_network() {
        let dir = std::env::temp_dir().join("esdeck-schema-cache");
        std::fs::create_dir_all(&dir).unwrap();
        write_cache(
            &enriched_path(&dir, "7.17"),
            &crate::lsp_client::sample_index(),
        );
        // 7.19 has no branch, so its candidates reach the cached 7.17.
        assert!(cached(&dir, &candidates([7, 19, 0])).is_some());
        assert!(cached(&dir, &candidates([8, 5, 0])).is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_branch_before_8_is_not_finished_until_it_has_borrowed_descriptions() {
        assert!(needs_donor("7.17"));
        assert!(!needs_donor("8.0"));
        assert!(!needs_donor("9.0"));
        let dir = std::env::temp_dir().join("esdeck-schema-plain");
        std::fs::create_dir_all(&dir).unwrap();
        // An index cached before descriptions were borrowed: usable as a base, not as the answer.
        write_cache(
            &cache_path(&dir, "7.17"),
            &crate::lsp_client::sample_index(),
        );
        let branches = candidates([7, 17, 0]);
        assert!(cached(&dir, &branches).is_none());
        assert_eq!(cached_plain(&dir, &branches).unwrap().0, "7.17");
        // An 8.x index has nothing to borrow, so the plain one is the finished one.
        write_cache(&cache_path(&dir, "8.5"), &crate::lsp_client::sample_index());
        assert!(cached(&dir, &candidates([8, 5, 0])).is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
