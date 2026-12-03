//! The full documentation page behind a hover card.
//!
//! The Elastic docs site answers a page address with the page's Markdown when asked for
//! `text/markdown` (<https://www.elastic.co/docs/get-started/machine-readable-docs>), so the page is
//! rendered by the same Markdown view the card already uses. The site's Markdown covers the current
//! documentation (9.0 and later); the old `/guide/` address of a release redirects only for
//! `current`, so every cluster is shown the current page, and the card says so when the cluster is
//! older. Pages are kept on this machine for a while and never shipped with the application: the
//! documentation is Elastic's, and the product fetches it as a browser would.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use es_client::Client;

/// The only site pages are fetched from: a schema can name any address, and a mirror may be set in
/// `schema-url.txt`, so an address that is not here is never requested.
pub const SITE: &str = "https://www.elastic.co";

const GUIDE: &str = "https://www.elastic.co/guide/en/elasticsearch/reference/";
const GUIDE_ROOT: &str = "https://www.elastic.co/guide/en/";
const DOCS: &str = "https://www.elastic.co/docs/";

/// Longest page shown. A very long reference page is parsed and laid out on the UI thread, so the
/// card shows its start and points to the rest.
const MAX_CHARS: usize = 30_000;

/// How long a kept page is used before the site is asked again.
const MAX_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// The path to ask the docs site for, for a documentation `link` (a release's `/guide/` page of
/// any product, or a page of the current docs); `None` for any other address. The release in the
/// link is replaced by `current`, which the site redirects to the page that replaced it. The
/// schema still links some pages with `http://`, which the site redirects to `https://`, so both
/// are taken.
pub fn page_path(link: &str) -> Option<String> {
    let link = link.split('#').next().unwrap_or(link);
    let link = match link.strip_prefix("http://") {
        Some(rest) => format!("https://{rest}"),
        None => link.to_string(),
    };
    if let Some(rest) = link.strip_prefix(GUIDE_ROOT) {
        // `elasticsearch/reference/<release>/<page>` or `<product>/<release>/<page>`
        let (prefix, skip) = match rest.strip_prefix("elasticsearch/reference/") {
            Some(_) => ("elasticsearch/reference", 3),
            None => (rest.split('/').next().filter(|p| !p.is_empty())?, 2),
        };
        let page = rest.splitn(skip + 1, '/').nth(skip)?;
        return (!page.is_empty()).then(|| format!("/guide/en/{prefix}/current/{page}"));
    }
    let page = link.strip_prefix(DOCS)?;
    (!page.is_empty()).then(|| format!("/docs/{page}"))
}

/// The release a `/guide/` link is for, when it is older than the docs the site shows (before 9):
/// `7.17` for `.../reference/7.17/...`. `None` for `current`, `master` and the new docs.
pub fn older_release(link: &str) -> Option<&str> {
    let release = link.strip_prefix(GUIDE)?.split('/').next()?;
    let major: u32 = release.split('.').next()?.parse().ok()?;
    (major < 9).then_some(release)
}

/// What the card renders for a fetched page: without the site's frontmatter, the title linking to
/// the page `link` points at, a note when the cluster's release is older than the page, and cut at
/// a paragraph when very long.
pub fn prepare(raw: &str, link: &str) -> String {
    let body = raw.trim_start_matches('\u{feff}');
    let body = match body.strip_prefix("---") {
        // The frontmatter ends at the next line that is only `---`.
        Some(rest) => rest.split_once("\n---").map_or(body, |(_, after)| {
            after.trim_start_matches(['-', '\r']).trim_start()
        }),
        None => body,
    };
    let (body, cut) = cut_at_paragraph(body.trim());
    let mut out = String::new();
    let mut lines = body.lines();
    let first = lines.next().unwrap_or_default();
    match first.strip_prefix("# ") {
        Some(title) => out.push_str(&format!("# [{title}]({link})\n")),
        None => {
            out.push_str(first);
            out.push('\n');
        }
    }
    if let Some(release) = older_release(link) {
        out.push_str(&format!(
            "\n*This is the current documentation. This cluster runs {release}: [the {release} page]({link}) may differ.*\n"
        ));
    }
    for line in lines {
        out.push_str(line);
        out.push('\n');
    }
    if cut {
        out.push_str(&format!("\n[Continue reading online]({link})\n"));
    }
    out
}

/// `text` whole when it fits, else up to the last blank line inside the limit; whether it was cut.
fn cut_at_paragraph(text: &str) -> (&str, bool) {
    if text.chars().count() <= MAX_CHARS {
        return (text, false);
    }
    let end = text
        .char_indices()
        .nth(MAX_CHARS)
        .map_or(text.len(), |(at, _)| at);
    let head = &text[..end];
    // A cut inside a code fence would leave it open and swallow the rest of the card.
    let head = head.rsplit_once("\n\n").map_or(head, |(before, _)| before);
    let fences = head
        .lines()
        .filter(|l| l.trim_start().starts_with("```"))
        .count();
    if fences % 2 == 1 {
        let close = head.rfind("```").unwrap_or(head.len());
        return (head[..close].trim_end(), true);
    }
    (head, true)
}

fn cache_file(dir: &Path, path: &str) -> PathBuf {
    let name: String = path
        .trim_matches('/')
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    dir.join(format!("{name}.md"))
}

fn read_cached(dir: &Path, path: &str) -> Option<String> {
    let file = cache_file(dir, path);
    let age = SystemTime::now().duration_since(std::fs::metadata(&file).ok()?.modified().ok()?);
    // A clock set back reads as fresh rather than as an error.
    if age.is_ok_and(|age| age > MAX_AGE) {
        return None;
    }
    std::fs::read_to_string(file).ok()
}

pub(crate) fn write_cached(dir: &Path, path: &str, page: &str) {
    // A failed write only means the next request asks the site again.
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let file = cache_file(dir, path);
    let tmp = file.with_extension("tmp");
    if std::fs::write(&tmp, page).is_ok() {
        let _ = std::fs::rename(&tmp, &file);
    }
}

/// A client for the docs site. Made when the first page is wanted: it owns a runtime thread.
pub fn site_client() -> Result<Arc<Client>, String> {
    let mut config = es_client::Config::new(SITE);
    config.timeout = Duration::from_secs(20);
    Client::new(config).map(Arc::new).map_err(|e| e.reason())
}

/// The page at `path` (see [`page_path`]) as the site's Markdown: kept on this machine when it is
/// fresh, else asked for. The error is a sentence for the card.
pub async fn load(dir: PathBuf, client: Arc<Client>, path: String) -> Result<String, String> {
    if let Some(page) = read_cached(&dir, &path) {
        return Ok(page);
    }
    let resp = client.markdown(&path).await.map_err(|e| {
        format!(
            "The documentation site could not be reached: {}.",
            e.reason()
        )
    })?;
    if resp.status != 200 {
        return Err(format!(
            "The documentation site answered {} for this page.",
            resp.status
        ));
    }
    // A page the site has no Markdown for comes back as 200 HTML, which the card would show as
    // markup.
    let head = resp
        .body
        .trim_start()
        .get(..15)
        .unwrap_or_default()
        .to_ascii_lowercase();
    if head.starts_with("<!doctype") || head.starts_with("<html") {
        return Err("The documentation site has no readable version of this page.".into());
    }
    write_cached(&dir, &path, &resp.body);
    Ok(resp.body)
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str =
        "https://www.elastic.co/guide/en/elasticsearch/reference/7.17/query-dsl-bool-query.html";
    const NEW: &str =
        "https://www.elastic.co/docs/reference/query-languages/query-dsl/query-dsl-bool-query";

    #[test]
    fn a_release_page_is_asked_for_as_the_current_one_and_other_hosts_are_never_asked() {
        assert_eq!(
            page_path(OLD).as_deref(),
            Some("/guide/en/elasticsearch/reference/current/query-dsl-bool-query.html")
        );
        assert_eq!(
            page_path(&format!("{OLD}#bool")).as_deref(),
            page_path(OLD).as_deref()
        );
        assert_eq!(
            page_path(NEW).as_deref(),
            Some("/docs/reference/query-languages/query-dsl/query-dsl-bool-query")
        );
        assert_eq!(
            page_path("http://www.elastic.co/guide/en/elasticsearch/reference/current/cat-datafeeds.html#x").as_deref(),
            Some("/guide/en/elasticsearch/reference/current/cat-datafeeds.html")
        );
        assert_eq!(
            page_path("https://www.elastic.co/guide/en/machine-learning/7.12/dfa-regression.html")
                .as_deref(),
            Some("/guide/en/machine-learning/current/dfa-regression.html")
        );
        assert_eq!(
            page_path("https://www.elastic.co/guide/en/machine-learning/current/"),
            None
        );
        for other in [
            "https://evil.example/guide/en/elasticsearch/reference/7.17/x.html",
            "https://www.elastic.co.evil.example/docs/x",
            "https://www.elastic.co/guide/en/elasticsearch/reference/7.17/",
            "",
        ] {
            assert_eq!(page_path(other), None, "{other}");
        }
    }

    #[test]
    fn only_releases_before_9_are_older_than_the_page_shown() {
        assert_eq!(older_release(OLD), Some("7.17"));
        assert_eq!(older_release(&OLD.replace("7.17", "8.19")), Some("8.19"));
        assert_eq!(older_release(&OLD.replace("7.17", "9.1")), None);
        assert_eq!(older_release(&OLD.replace("7.17", "current")), None);
        assert_eq!(older_release(NEW), None);
    }

    #[test]
    fn a_page_loses_its_frontmatter_and_links_its_title() {
        let raw = "\u{feff}---\ntitle: Boolean query\nurl: x\nproducts:\n  - Elasticsearch\n---\n\n# Boolean query\nA query.\n\n| a | b |\n";
        let shown = prepare(raw, NEW);
        assert!(
            shown.starts_with(&format!("# [Boolean query]({NEW})\n")),
            "{shown}"
        );
        assert!(shown.contains("A query."));
        assert!(!shown.contains("products:") && !shown.contains("---"));
        // No note for the current docs.
        assert!(!shown.contains("may differ"));
    }

    #[test]
    fn an_older_cluster_is_told_the_page_is_the_current_one() {
        let shown = prepare("# T\nBody.\n", OLD);
        assert!(shown.contains("This cluster runs 7.17"), "{shown}");
        assert!(shown.contains(&format!("[the 7.17 page]({OLD})")));
        // The note sits under the title, above the body.
        assert!(shown.find("7.17").unwrap() < shown.find("Body.").unwrap());
    }

    #[test]
    fn a_long_page_is_cut_at_a_paragraph_and_never_inside_a_code_fence() {
        let para = format!("{}\n\n", "word ".repeat(100));
        let long = format!(
            "# T\n{}\n```json\n{}\n```\n\n{}",
            para.repeat(55),
            "x".repeat(300),
            para.repeat(5)
        );
        let shown = prepare(&long, NEW);
        assert!(shown.contains("[Continue reading online]"));
        assert!(shown.chars().count() < MAX_CHARS + 200);
        assert_eq!(shown.matches("```").count() % 2, 0, "{shown}");
        let fenced = format!("# T\n\n{}\n```json\n{}", para.repeat(58), "y\n".repeat(900));
        assert_eq!(prepare(&fenced, NEW).matches("```").count() % 2, 0);
    }

    #[test]
    fn pages_are_kept_and_expire() {
        let dir = std::env::temp_dir().join("esdeck-docs-cache");
        let _ = std::fs::remove_dir_all(&dir);
        let path = "/guide/en/elasticsearch/reference/current/x.html";
        assert_eq!(read_cached(&dir, path), None);
        write_cached(&dir, path, "# kept");
        assert_eq!(read_cached(&dir, path).as_deref(), Some("# kept"));
        // The file name is the page's, flattened: nothing in it can leave the directory.
        let file = cache_file(&dir, "/../../etc/passwd");
        assert_eq!(file.parent(), Some(dir.as_path()));
        // A page older than the limit is asked for again.
        let old = SystemTime::now() - MAX_AGE - Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(cache_file(&dir, path))
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert_eq!(read_cached(&dir, path), None);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
