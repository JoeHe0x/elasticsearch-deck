//! Hover and diagnostics: the same request -> endpoint -> body-root -> type-table walk as completion,
//! applied to the keys that are already in the text.
//!
//! Diagnostics only report what the schema can prove. A key under a type the index cannot see into
//! (enum, user-defined value, unresolved path) is never flagged.

use std::ops::Range;

use crate::candidate::describe;
use crate::complete::{
    Root, body_root, field_keyed, match_endpoint, resolve, takes_field, target_index,
};
use crate::request::{Block, split_blocks};
use crate::schema::{doc_url, visible};
use crate::{Endpoint, Fields, Index, Prop, Seg, Token, TypeRef, Version, keys};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
}

/// A problem in the text; `range` is a non-empty byte range into it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub range: Range<usize>,
    pub severity: Severity,
    pub message: String,
}

/// Markdown documentation for the token under the cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hover {
    pub range: Range<usize>,
    pub markdown: String,
    /// The reference page the card ends with, resolved for the cluster's version.
    pub url: Option<String>,
}

/// What an object type says about one key.
#[derive(Default)]
struct Lookup<'a> {
    props: Vec<&'a Prop>,
    /// The reference page of the first type that declared the key.
    type_url: Option<&'a str>,
    /// The key is accepted without being declared (`AdditionalProperty`, dictionaries).
    open: bool,
    /// Some type on the way cannot be inspected, so absence proves nothing.
    opaque: bool,
}

impl<'a> Lookup<'a> {
    fn add(&mut self, index: &'a Index, ty: &'a TypeRef, key: &str) {
        match ty {
            TypeRef::Named(n) => match index.types.get(n) {
                Some(ps) => {
                    let before = self.props.len();
                    self.props.extend(ps.iter().filter(|p| p.name == key));
                    if self.props.len() > before {
                        self.type_url =
                            self.type_url.or(index.type_urls.get(n).map(String::as_str));
                    }
                    self.open |= index.open.contains_key(n);
                }
                None => self.opaque = true,
            },
            TypeRef::Array(t) => self.add(index, t, key),
            TypeRef::Union(ts) => ts.iter().for_each(|t| self.add(index, t, key)),
            TypeRef::Dict(_) | TypeRef::FieldDict(_) => self.open = true,
            _ => self.opaque = true,
        }
    }

    fn of(
        index: &'a Index,
        root: &Root<'a>,
        parent: &[Seg],
        key: &str,
        version: Option<Version>,
    ) -> Self {
        let mut l = Self::default();
        if let (Root::Props(ps), true) = (root, parent.is_empty()) {
            l.props.extend(ps.iter().filter(|p| p.name == key));
            return l;
        }
        let tys = match root {
            Root::Types(ts) if parent.is_empty() => ts.clone(),
            _ => resolve(index, root, parent, version),
        };
        if tys.is_empty() {
            l.opaque = true;
        }
        for t in tys {
            l.add(index, t, key);
        }
        l
    }
}

/// One JSON document the schema applies to: a whole body, or one NDJSON line.
struct Unit<'a> {
    root: Root<'a>,
    /// Document text and its byte offset in the editor text.
    text: String,
    base: usize,
}

/// The body with comment lines blanked out (same byte length), so offsets stay valid.
fn mask_comments(body: &str) -> String {
    body.split_inclusive('\n')
        .map(|l| {
            let t = l.trim_start();
            if t.starts_with('#') || t.starts_with("//") {
                l.chars()
                    .map(|c| {
                        if c == '\n' {
                            "\n".into()
                        } else {
                            " ".repeat(c.len_utf8())
                        }
                    })
                    .collect()
            } else {
                l.to_string()
            }
        })
        .collect()
}

fn units<'a>(text: &str, block: &Block, endpoint: &'a Endpoint) -> Vec<Unit<'a>> {
    let body = mask_comments(&text[block.body.clone()]);
    let ends: Vec<usize> = if endpoint.lines.is_empty() {
        vec![body.len()]
    } else {
        body.match_indices('\n')
            .map(|(i, _)| i)
            .chain([body.len()])
            .collect()
    };
    ends.into_iter()
        .filter_map(move |end| {
            let prefix = &body[..end];
            let (root, current) = body_root(endpoint, prefix).ok()?;
            (!current.trim().is_empty()).then(|| Unit {
                root,
                base: block.body.start + end - current.len(),
                text: current.to_string(),
            })
        })
        .collect()
}

/// Classifies object keys by the schema: `Property` for keywords the DSL declares, `Field` for names
/// the user chose (a field under `match`, an aggregation name). Other keys are left out.
pub fn key_tokens(
    index: &Index,
    text: &str,
    version: Option<Version>,
) -> Vec<(Range<usize>, Token)> {
    let mut out = Vec::new();
    for block in split_blocks(text) {
        let Some(endpoint) = match_endpoint(index, &block.method, &block.path, version) else {
            continue;
        };
        for unit in units(text, &block, endpoint) {
            for tok in keys(&unit.text) {
                let l = Lookup::of(index, &unit.root, &tok.parent, &tok.name, version);
                let kind = if !l.props.is_empty() {
                    Token::Property
                } else if l.open {
                    Token::Field
                } else {
                    continue;
                };
                out.push((unit.base + tok.range.start..unit.base + tok.range.end, kind));
            }
        }
    }
    out
}

/// Everything wrong that can be told without a cluster.
pub fn diagnostics(index: &Index, text: &str, version: Option<Version>) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    for block in split_blocks(text) {
        let line = &text[block.line.clone()];
        let line_range = block.line.start..block.line.start + line.trim_end().len();
        let Some(endpoint) = match_endpoint(index, &block.method, &block.path, version) else {
            if block.path.is_empty() {
                continue;
            }
            let message = if match_endpoint(index, &block.method, &block.path, None).is_some() {
                format!(
                    "`{} {}` is not available in this version",
                    block.method, block.path
                )
            } else {
                format!("No endpoint matches `{} {}`", block.method, block.path)
            };
            out.push(Diagnostic {
                range: line_range,
                severity: Severity::Warning,
                message,
            });
            continue;
        };
        query_params(&block, line, endpoint, version, &mut out);
        for unit in units(text, &block, endpoint) {
            if let Some(d) = syntax_error(&unit) {
                out.push(d);
            }
            for tok in keys(&unit.text) {
                let l = Lookup::of(index, &unit.root, &tok.parent, &tok.name, version);
                let range = unit.base + tok.range.start..unit.base + tok.range.end;
                let (severity, message) =
                    if let Some(p) = l.props.iter().find(|p| visible(p.since, version)) {
                        if !p.deprecated {
                            continue;
                        }
                        (Severity::Warning, format!("`{}` is deprecated", tok.name))
                    } else if let Some(p) = l.props.first() {
                        let since = p
                            .since
                            .map(|v| v.map(|n| n.to_string()).join("."))
                            .unwrap_or_default();
                        (
                            Severity::Warning,
                            format!("`{}` needs version {since} or later", tok.name),
                        )
                    } else if l.open || l.opaque {
                        continue;
                    } else {
                        (
                            Severity::Warning,
                            format!("Unknown property `{}`", tok.name),
                        )
                    };
                out.push(Diagnostic {
                    range,
                    severity,
                    message,
                });
            }
        }
    }
    out
}

fn query_params(
    block: &Block,
    line: &str,
    endpoint: &Endpoint,
    version: Option<Version>,
    out: &mut Vec<Diagnostic>,
) {
    let (Some(q), Some(at)) = (&block.query, line.find('?')) else {
        return;
    };
    // An endpoint with no listed parameters is one the spec has no request type for.
    if endpoint.query.is_empty() {
        return;
    }
    let mut offset = block.line.start + at + 1;
    for kv in q.trim_end().split('&') {
        let name = kv.split('=').next().unwrap_or_default();
        if name.is_empty() {
            offset += kv.len() + 1;
            continue;
        }
        let found = endpoint.query.iter().find(|p| p.name == name);
        let (severity, message) = match found {
            Some(p) if visible(p.since, version) => {
                offset += kv.len() + 1;
                continue;
            }
            Some(p) => {
                let since = p
                    .since
                    .map(|v| v.map(|n| n.to_string()).join("."))
                    .unwrap_or_default();
                (
                    Severity::Warning,
                    format!("`{name}` needs version {since} or later"),
                )
            }
            None => (Severity::Warning, format!("Unknown parameter `{name}`")),
        };
        out.push(Diagnostic {
            range: offset..offset + name.len(),
            severity,
            message,
        });
        offset += kv.len() + 1;
    }
}

fn syntax_error(unit: &Unit) -> Option<Diagnostic> {
    let err = serde_json::from_str::<serde::de::IgnoredAny>(&unit.text).err()?;
    let line_start: usize = unit
        .text
        .split_inclusive('\n')
        .take(err.line().saturating_sub(1))
        .map(str::len)
        .sum();
    let mut at = (line_start + err.column().saturating_sub(1)).min(unit.text.len());
    if at == unit.text.len() {
        at = unit.text.trim_end().len().saturating_sub(1);
    }
    while !unit.text.is_char_boundary(at) {
        at -= 1;
    }
    let width = unit.text[at..].chars().next().map_or(0, char::len_utf8);
    let message = err.to_string();
    let message = message.split(" at line ").next().unwrap_or(&message);
    Some(Diagnostic {
        range: unit.base + at..unit.base + at + width.max(1),
        severity: Severity::Error,
        message: message.to_string(),
    })
}

/// Documentation for the key (or request line) at byte offset `cursor`.
pub fn hover(index: &Index, text: &str, cursor: usize, version: Option<Version>) -> Option<Hover> {
    let block = split_blocks(text)
        .into_iter()
        .find(|b| cursor >= b.line.start && cursor <= b.body.end)?;
    let endpoint = match_endpoint(index, &block.method, &block.path, version)?;
    let endpoint_url = endpoint.doc_url.as_deref().map(|u| doc_url(u, version));
    if block.line.contains(&cursor) {
        return Some(Hover {
            range: block.line.start..block.line.start + text[block.line.clone()].trim_end().len(),
            markdown: endpoint_doc(endpoint, endpoint_url.as_deref()),
            url: endpoint_url,
        });
    }
    for unit in units(text, &block, endpoint) {
        for tok in keys(&unit.text) {
            let range = unit.base + tok.range.start..unit.base + tok.range.end;
            if !range.contains(&cursor) {
                continue;
            }
            let l = Lookup::of(index, &unit.root, &tok.parent, &tok.name, version);
            let p = l
                .props
                .iter()
                .find(|p| p.doc.is_some())
                .or(l.props.first())?;
            // The property's own page, else its type's (`boost` in a `match` query is described
            // on the match query's page), else the request's.
            let url = l
                .props
                .iter()
                .find_map(|p| p.doc_url.as_deref())
                .or(l.type_url)
                .map(|u| doc_url(u, version))
                .or(endpoint_url);
            return Some(Hover {
                range,
                markdown: prop_doc(&l.props, p, url.as_deref()),
                url,
            });
        }
    }
    None
}

/// The reference page for what is at `cursor`: the key's, else the request's. Unlike [`hover`] it
/// answers anywhere in a request, so a shortcut can open the docs without aiming at a token.
pub fn doc_link(
    index: &Index,
    text: &str,
    cursor: usize,
    version: Option<Version>,
) -> Option<String> {
    if let Some(url) = hover(index, text, cursor, version).and_then(|h| h.url) {
        return Some(url);
    }
    let block = crate::request::block_at(text, cursor)?;
    let endpoint = match_endpoint(index, &block.method, &block.path, version)?;
    endpoint.doc_url.as_deref().map(|u| doc_url(u, version))
}

/// The card's closing line: where the full reference is.
fn docs_link(url: Option<&str>) -> Option<String> {
    url.map(|u| format!("[Open documentation]({u})"))
}

fn endpoint_doc(e: &Endpoint, url: Option<&str>) -> String {
    let mut s = format!("**{}**", e.name);
    if let Some(d) = &e.doc {
        s.push_str(&format!("\n\n{d}"));
    }
    for u in &e.urls {
        s.push_str(&format!("\n\n`{} {}`", u.methods.join("|"), u.path));
    }
    if let Some(v) = e.since {
        s.push_str(&format!("\n\nSince {}", join_version(v)));
    }
    if let Some(link) = docs_link(url) {
        s.push_str(&format!("\n\n{link}"));
    }
    s
}

fn prop_doc(all: &[&Prop], p: &Prop, url: Option<&str>) -> String {
    let mut types: Vec<String> = all.iter().filter_map(|p| describe(&p.ty)).collect();
    types.dedup();
    let mut s = format!("**{}**", p.name);
    if !types.is_empty() {
        s.push_str(&format!(": `{}`", types.join(" | ")));
    }
    if let Some(d) = &p.doc {
        s.push_str(&format!("\n\n{d}"));
    }
    if let Some(d) = &p.default {
        s.push_str(&format!("\n\nDefault: `{d}`"));
    }
    if let Some(v) = p.since {
        s.push_str(&format!("\n\nSince {}", join_version(v)));
    }
    if p.deprecated {
        s.push_str("\n\nDeprecated");
    }
    if let Some(link) = docs_link(url) {
        s.push_str(&format!("\n\n{link}"));
    }
    s
}

fn join_version(v: Version) -> String {
    v.map(|n| n.to_string()).join(".")
}

/// An inline annotation: `label` is drawn at byte offset `at` of the text without becoming part
/// of it. Unlike a hover it needs no pointing, so it serves reading a request at a glance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlayHint {
    pub at: usize,
    pub label: String,
}

/// The longest allowed-values annotation; anything longer would cover more of the line than the
/// values it explains.
const MAX_VALUES_HINT: usize = 48;
/// Enums larger than this say too little in the space of a hint; completion and hover still list them.
const MAX_VALUES: usize = 4;

/// Annotations for the request text: the mapping type of each field the request names, and the
/// allowed values of each property whose enum is short enough to spell out.
///
/// The type is parenthesized rather than written after a colon (`"title" (text): "x"`), because a
/// JSON key already has a colon and a second one reads as part of the value. Field annotations
/// follow the name in a field-keyed clause such as `match`, and follow the value in a slot that
/// names a field (`"field": "title" (text)`). Nothing is annotated when the mapping does not know
/// the field, so a request against an index without mappings stays quiet.
pub fn inlay_hints(
    index: &Index,
    text: &str,
    version: Option<Version>,
    fields: &dyn Fields,
) -> Vec<InlayHint> {
    let mut out = Vec::new();
    for block in split_blocks(text) {
        let Some(endpoint) = match_endpoint(index, &block.method, &block.path, version) else {
            continue;
        };
        let mapping = fields.fields(target_index(endpoint, &block.path));
        for unit in units(text, &block, endpoint) {
            for tok in keys(&unit.text) {
                let l = Lookup::of(index, &unit.root, &tok.parent, &tok.name, version);
                let key_end = unit.base + tok.range.end;
                // A key under an object the schema keys by field (`match`, `term`, `sort`) names a
                // mapping field. A user-chosen name elsewhere (`aggs.<name>`) is not a field, even
                // when it happens to match one.
                if l.props.is_empty() && l.open {
                    let parent_types = resolve(index, &unit.root, &tok.parent, version);
                    if parent_types.iter().any(|t| field_keyed(index, t)) {
                        if let Some(f) = mapping.iter().find(|f| f.name == tok.name) {
                            out.push(InlayHint {
                                at: key_end,
                                label: format!(" ({})", f.ty),
                            });
                        }
                        continue;
                    }
                }
                let Some(p) = l
                    .props
                    .iter()
                    .find(|p| visible(p.since, version))
                    .or_else(|| l.props.first())
                else {
                    continue;
                };
                // A value slot the schema types as a field name (`field`, `sort`, `_source`).
                let mut path = tok.parent.clone();
                path.push(Seg::Key(tok.name.clone()));
                if resolve(index, &unit.root, &path, version)
                    .iter()
                    .any(|t| takes_field(t))
                    && let Some((end, name)) = string_value_at(&unit.text, tok.range.end)
                    && let Some(f) = mapping.iter().find(|f| f.name == name)
                {
                    out.push(InlayHint {
                        at: unit.base + end,
                        label: format!(" ({})", f.ty),
                    });
                }
                let Some(values) = allowed_values(index, &p.ty, version) else {
                    continue;
                };
                let label = format!(" ({})", values.join(" | "));
                if label.len() > MAX_VALUES_HINT {
                    continue;
                }
                if let Some(end) = value_end(&unit.text, tok.range.end) {
                    out.push(InlayHint {
                        at: unit.base + end,
                        label,
                    });
                }
            }
        }
    }
    out.sort_by_key(|h| h.at);
    out
}

/// The members of the enum `ty` when the whole set is short enough to be worth showing inline.
fn allowed_values<'a>(
    index: &'a Index,
    ty: &TypeRef,
    version: Option<Version>,
) -> Option<Vec<&'a str>> {
    let TypeRef::Named(name) = ty else {
        return None;
    };
    let members: Vec<&str> = index
        .enums
        .get(name)?
        .iter()
        .filter(|m| visible(m.since, version))
        .map(|m| m.name.as_str())
        .collect();
    (2..=MAX_VALUES).contains(&members.len()).then_some(members)
}

/// Where the value for the key ending at `after` starts, if only whitespace sits between the key
/// and its colon.
fn value_start(text: &str, after: usize) -> Option<usize> {
    let rest = text.get(after..)?;
    let colon = rest.find(':')?;
    if !rest[..colon].trim().is_empty() {
        return None;
    }
    let tail = &rest[colon + 1..];
    Some(after + colon + 1 + (tail.len() - tail.trim_start().len()))
}

/// The end of a scalar value written after the key ending at `after`: a closed string, a number,
/// or a keyword. Containers and values still being typed have no stable end, so they get `None`.
fn value_end(text: &str, after: usize) -> Option<usize> {
    let at = value_start(text, after)?;
    let first = text.get(at..)?.chars().next()?;
    if first == '"' {
        let mut escaped = false;
        for (i, c) in text[at + 1..].char_indices() {
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => return Some(at + 1 + i + 1),
                _ => {}
            }
        }
        return None;
    }
    if first.is_alphanumeric() || matches!(first, '-' | '+') {
        return Some(
            text[at..]
                .find(|c: char| c.is_whitespace() || matches!(c, ',' | '}' | ']'))
                .map_or(text.len(), |i| at + i),
        );
    }
    None
}

/// The quoted value for the key ending at `after` and its end offset. Field names carry no escapes
/// worth unquoting, so one with a backslash is skipped rather than annotated with half a name.
fn string_value_at(text: &str, after: usize) -> Option<(usize, &str)> {
    let at = value_start(text, after)?;
    let body = text.get(at..)?.strip_prefix('"')?;
    let mut escaped = false;
    for (i, c) in body.char_indices() {
        match c {
            _ if escaped => return None,
            '\\' => escaped = true,
            '"' => return Some((at + 1 + i + 1, &body[..i])),
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::OpenKey;
    use std::collections::BTreeMap;

    fn named(n: &str) -> TypeRef {
        TypeRef::Named(n.into())
    }

    fn index() -> Index {
        let mut old = Prop::new("old", TypeRef::Bool);
        old.deprecated = true;
        let mut query = Prop::new("query", named("Query"));
        query.doc = Some("The query to run.".into());
        query.default = Some("{}".into());
        let mut new = Prop::new("fresh", TypeRef::Bool);
        new.since = Some([8, 5, 0]);
        let mut new_param = Prop::new("fresh", TypeRef::Bool);
        new_param.since = Some([8, 5, 0]);
        Index {
            endpoints: vec![
                Endpoint {
                    name: "search".into(),
                    urls: vec![crate::Url {
                        path: "/{index}/_search".into(),
                        methods: vec!["POST".into()],
                    }],
                    body: vec![query, Prop::new("size", TypeRef::Other), old, new],
                    query: vec![Prop::new("pretty", TypeRef::Bool), new_param],
                    ..Endpoint::default()
                },
                Endpoint {
                    name: "bulk".into(),
                    urls: vec![crate::Url {
                        path: "/_bulk".into(),
                        methods: vec!["POST".into()],
                    }],
                    lines: vec![named("Action"), TypeRef::Other],
                    ..Endpoint::default()
                },
            ],
            types: BTreeMap::from([
                (
                    "Query".into(),
                    vec![
                        Prop::new("match", TypeRef::FieldDict(Box::new(TypeRef::Other))),
                        Prop::new("bool", named("Bool")),
                        Prop::new("field", TypeRef::Field),
                        Prop::new("order", named("Order")),
                    ],
                ),
                (
                    "Bool".into(),
                    vec![Prop::new("must", TypeRef::Array(Box::new(named("Query"))))],
                ),
                ("Action".into(), vec![Prop::new("index", TypeRef::Other)]),
                ("Free".into(), Vec::new()),
            ]),
            enums: BTreeMap::from([(
                "Order".into(),
                vec![
                    crate::EnumMember {
                        name: "asc".into(),
                        since: None,
                    },
                    crate::EnumMember {
                        name: "desc".into(),
                        since: None,
                    },
                ],
            )]),
            open: BTreeMap::from([(
                "Free".into(),
                OpenKey {
                    is_field: false,
                    value: TypeRef::Other,
                },
            )]),
            ..Index::default()
        }
    }

    /// Diagnostic messages with the text each one underlines.
    fn found(text: &str, version: Option<Version>) -> Vec<(String, String)> {
        diagnostics(&index(), text, version)
            .into_iter()
            .map(|d| (d.message, text[d.range].to_string()))
            .collect()
    }

    fn pair(m: &str, t: &str) -> (String, String) {
        (m.to_string(), t.to_string())
    }

    #[test]
    fn valid_requests_are_clean() {
        let ok = [
            "POST i/_search?pretty\n{\"query\":{\"bool\":{\"must\":[{\"match\":{\"any_field\":\"x\"}}]}},\"size\":1}",
            "POST i/_search\n# a comment\n{\"size\": 1}",
            "POST _bulk\n{\"index\":{}}\n{\"anything\":1}\n",
            "",
        ];
        for text in ok {
            assert_eq!(found(text, None), vec![], "{text:?}");
        }
    }

    #[test]
    fn reports_unknown_deprecated_and_newer_properties() {
        let text = "POST i/_search\n{\"qeury\":{},\"old\":true,\"fresh\":true,\"query\":{\"bool\":{\"shuld\":[]}}}";
        assert_eq!(
            found(text, Some([8, 0, 0])),
            vec![
                pair("Unknown property `qeury`", "\"qeury\""),
                pair("`old` is deprecated", "\"old\""),
                pair("`fresh` needs version 8.5.0 or later", "\"fresh\""),
                pair("Unknown property `shuld`", "\"shuld\""),
            ]
        );
        assert_eq!(found(text, Some([8, 5, 0])).len(), 3);
    }

    #[test]
    fn reports_unknown_endpoints_and_parameters() {
        assert_eq!(
            found("POST a/_nope", None),
            vec![pair("No endpoint matches `POST a/_nope`", "POST a/_nope")]
        );
        assert_eq!(
            found("POST a/_search?pretty&bad=1&x", None),
            vec![
                pair("Unknown parameter `bad`", "bad"),
                pair("Unknown parameter `x`", "x"),
            ]
        );
    }

    /// A parameter introduced later is reported as too new for the cluster, not as unknown.
    #[test]
    fn reports_parameters_the_cluster_does_not_have_yet() {
        assert_eq!(
            found("POST a/_search?fresh=1", Some([8, 0, 0])),
            vec![pair("`fresh` needs version 8.5.0 or later", "fresh")]
        );
        assert_eq!(found("POST a/_search?fresh=1", Some([8, 5, 0])), vec![]);
        assert_eq!(found("POST a/_search?fresh=1", None), vec![]);
    }

    #[test]
    fn reports_syntax_errors_per_document() {
        let got = found("POST i/_search\n{\"size\": }", None);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].1, "}");
        let got = found(
            "POST _bulk\n{\"index\":{}}\n{\"a\":\n{\"index\":{}}\n",
            None,
        );
        assert_eq!(got.len(), 1, "{got:?}");
        // EOF inside the line: the underline lands on its last character.
        assert_eq!(got[0].1, ":");
    }

    #[test]
    fn hover_shows_the_property_card() {
        let text = "POST i/_search\n{\"query\":{}}";
        let at = text.find("query").unwrap() + 1;
        let h = hover(&index(), text, at, None).unwrap();
        assert_eq!(&text[h.range], "\"query\"");
        assert_eq!(
            h.markdown,
            "**query**: `Query`\n\nThe query to run.\n\nDefault: `{}`"
        );
        assert!(hover(&index(), text, text.len() - 1, None).is_none());
        let line = hover(&index(), text, 2, None).unwrap();
        assert!(
            line.markdown
                .starts_with("**search**\n\n`POST /{index}/_search`")
        );
    }

    #[test]
    fn hover_ends_with_the_reference_page_of_the_key_its_type_or_the_request() {
        let mut idx = index();
        idx.endpoints[0].doc = Some("Run a search.\n\nHits come back ranked.".into());
        idx.endpoints[0].doc_url = Some("https://docs/{branch}/search.html".into());
        idx.type_urls
            .insert("Bool".into(), "https://docs/{branch}/bool.html".into());
        idx.endpoints[0].body[1].doc_url = Some("https://docs/{branch}/size.html".into());
        let text = "POST i/_search\n{\"size\":1,\"query\":{\"bool\":{\"must\":[]}}}";
        let at = |key: &str| text.find(key).unwrap() + 1;
        let v = Some([7, 17, 3]);
        // The key's own page.
        let size = hover(&idx, text, at("size"), v).unwrap();
        assert_eq!(size.url.as_deref(), Some("https://docs/7.17/size.html"));
        assert!(
            size.markdown
                .ends_with("[Open documentation](https://docs/7.17/size.html)")
        );
        // No page of its own: the page of the type that declares it.
        let must = hover(&idx, text, at("must"), v).unwrap();
        assert_eq!(must.url.as_deref(), Some("https://docs/7.17/bool.html"));
        // Neither: the request's page.
        let query = hover(&idx, text, at("query"), v).unwrap();
        assert_eq!(query.url.as_deref(), Some("https://docs/7.17/search.html"));
        // The request line shows the whole description, not its first paragraph.
        let line = hover(&idx, text, 2, None).unwrap();
        assert!(
            line.markdown
                .contains("Run a search.\n\nHits come back ranked.")
        );
        // Without a version the docs site's `current` is used.
        assert_eq!(
            line.url.as_deref(),
            Some("https://docs/current/search.html")
        );
        // The shortcut answers anywhere in the request, even off any key.
        assert_eq!(
            doc_link(&idx, text, text.len() - 1, v).as_deref(),
            Some("https://docs/7.17/search.html")
        );
        assert_eq!(doc_link(&idx, "not a request", 3, v), None);
    }

    #[test]
    fn reference_pages_follow_the_cluster_branch_even_where_the_spec_says_master() {
        let page = "https://e.co/guide/en/elasticsearch/reference/master/search-search.html";
        assert_eq!(
            doc_url(page, Some([7, 17, 3])),
            "https://e.co/guide/en/elasticsearch/reference/7.17/search-search.html"
        );
        assert_eq!(
            doc_url("https://e.co/reference/{branch}/x.html", None),
            "https://e.co/reference/current/x.html"
        );
    }

    /// Mapping types are annotated after the names the request picks, and a short enum after the
    /// value; a mapping that does not know a name leaves it unannotated.
    #[test]
    fn hints_field_types_and_short_enums() {
        struct Mapping;
        impl crate::Fields for Mapping {
            fn fields(&self, _: &str) -> std::sync::Arc<[crate::Field]> {
                std::sync::Arc::from([
                    crate::Field {
                        name: "title".into(),
                        ty: "text".into(),
                        nested: false,
                    },
                    crate::Field {
                        name: "n".into(),
                        ty: "long".into(),
                        nested: false,
                    },
                ])
            }
        }
        let text = "POST i/_search\n{\"query\":{\"match\":{\"title\":\"x\"},\"field\":\"n\",\"order\":\"asc\"}}";
        let hints = inlay_hints(&index(), text, None, &Mapping);
        let token = |at: usize| {
            let before = &text[..at];
            let close = before.rfind('"').unwrap();
            let open = before[..close].rfind('"').unwrap();
            &text[open..=close]
        };
        let got: Vec<(&str, &str)> = hints
            .iter()
            .map(|h| (token(h.at), h.label.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("\"title\"", " (text)"),
                ("\"n\"", " (long)"),
                ("\"asc\"", " (asc | desc)"),
            ]
        );

        // Without a mapping the field hints go, but the schema's own enum hint stays.
        let without_mapping = inlay_hints(&index(), text, None, &crate::NoFields);
        let only_enum: Vec<&str> = without_mapping.iter().map(|h| h.label.as_str()).collect();
        assert_eq!(only_enum, [" (asc | desc)"]);

        // A user-chosen name (`aggs.<name>`) is not a field even when it matches one: only an
        // object the schema keys by field says its keys are fields.
        let mut index = index();
        index.endpoints[0]
            .body
            .push(Prop::new("aggs", TypeRef::Dict(Box::new(TypeRef::Other))));
        let text = "POST i/_search\n{\"aggs\":{\"title\":{}}}";
        assert!(inlay_hints(&index, text, None, &Mapping).is_empty());
    }

    #[test]
    fn hints_never_panic_on_a_prefix() {
        struct Mapping;
        impl crate::Fields for Mapping {
            fn fields(&self, _: &str) -> std::sync::Arc<[crate::Field]> {
                std::sync::Arc::from([crate::Field {
                    name: "title".into(),
                    ty: "text".into(),
                    nested: false,
                }])
            }
        }
        let doc = "POST i/_search\n{\"query\":{\"match\":{\"title\":\"x\"}},\"field\":\"t\",\"order\":\"asc\"}\nPOST _bulk\n{\"index\":{}}\n{\"a\":1}\n";
        let idx = index();
        for (i, _) in doc.char_indices().chain([(doc.len(), ' ')]) {
            inlay_hints(&idx, &doc[..i], None, &Mapping);
            inlay_hints(&idx, &doc[..i], Some([8, 0, 0]), &crate::NoFields);
        }
    }

    /// The kind of every classified key, with the text it covers.
    fn kinds(idx: &Index, text: &str) -> Vec<(String, Token)> {
        key_tokens(idx, text, None)
            .into_iter()
            .map(|(range, kind)| (text[range].to_string(), kind))
            .collect()
    }

    #[test]
    fn keys_are_classified_as_keywords_or_chosen_names_at_their_own_offsets() {
        let text = "POST i/_search\n{\"size\":1,\"query\":{\"match\":{\"title\":\"x\"}}}";
        assert_eq!(
            kinds(&index(), text),
            [
                ("\"size\"".to_string(), Token::Property),
                ("\"query\"".to_string(), Token::Property),
                ("\"match\"".to_string(), Token::Property),
                ("\"title\"".to_string(), Token::Field),
            ]
        );
        // A key the schema does not know is left unclassified.
        assert_eq!(kinds(&index(), "POST i/_search\n{\"nope\":1}"), []);
    }

    #[test]
    fn keys_below_an_array_slot_or_a_union_are_checked_against_the_element_type() {
        // `must` holds an array of queries, and the schema also accepts a single object there.
        for text in [
            "POST i/_search\n{\"query\":{\"bool\":{\"must\":[{\"mtch\":{}}]}}}",
            "POST i/_search\n{\"query\":{\"bool\":{\"must\":{\"mtch\":{}}}}}",
        ] {
            assert_eq!(
                found(text, None),
                vec![pair("Unknown property `mtch`", "\"mtch\"")],
                "{text}"
            );
        }
        let mut idx = index();
        idx.endpoints[0].body.push(Prop::new(
            "either",
            TypeRef::Union(vec![named("Bool"), named("Query")]),
        ));
        let text = "POST i/_search\n{\"either\":{\"must\":[],\"match\":{}}}";
        assert_eq!(
            kinds(&idx, text),
            [
                ("\"either\"".to_string(), Token::Property),
                ("\"must\"".to_string(), Token::Property),
                ("\"match\"".to_string(), Token::Property),
            ]
        );
    }

    #[test]
    fn a_type_that_accepts_any_key_marks_them_as_chosen_names_and_stays_quiet() {
        let mut idx = index();
        idx.endpoints[0].body.push(Prop::new("free", named("Free")));
        let text = "POST i/_search\n{\"free\":{\"anything\":1}}";
        assert_eq!(
            kinds(&idx, text),
            [
                ("\"free\"".to_string(), Token::Property),
                ("\"anything\"".to_string(), Token::Field),
            ]
        );
        assert_eq!(diagnostics(&idx, text, None), vec![]);
    }

    /// A key is looked up in the type it sits under, not in the request's top level.
    #[test]
    fn a_top_level_keyword_is_unknown_one_level_down() {
        assert_eq!(
            found("POST i/_search\n{\"query\":{\"size\":1}}", None),
            vec![pair("Unknown property `size`", "\"size\"")]
        );
    }

    /// The page of a key comes from the type that declared it, not from an earlier type in a union
    /// that never mentioned the key.
    #[test]
    fn the_type_page_comes_from_the_type_that_declares_the_key() {
        let mut idx = index();
        idx.type_urls
            .insert("Query".into(), "https://docs/{branch}/query.html".into());
        idx.type_urls
            .insert("Bool".into(), "https://docs/{branch}/bool.html".into());
        idx.endpoints[0].body.push(Prop::new(
            "either",
            TypeRef::Union(vec![named("Query"), named("Bool")]),
        ));
        let text = "POST i/_search\n{\"either\":{\"must\":[]}}";
        let at = text.find("must").unwrap() + 1;
        let h = hover(&idx, text, at, None).unwrap();
        assert_eq!(h.url.as_deref(), Some("https://docs/current/bool.html"));
    }

    /// Masking a comment keeps every later offset valid, including after multibyte characters.
    #[test]
    fn a_multibyte_comment_does_not_shift_later_ranges() {
        assert_eq!(
            found("POST i/_search\n# 中文 é\n{\"qeury\":1}", None),
            vec![pair("Unknown property `qeury`", "\"qeury\"")]
        );
    }

    #[test]
    fn empty_query_segments_do_not_shift_the_underline_of_the_next_parameter() {
        assert_eq!(
            found("POST a/_search?&bad=1&&x", None),
            vec![
                pair("Unknown parameter `bad`", "bad"),
                pair("Unknown parameter `x`", "x")
            ]
        );
    }

    /// Hover picks the request the cursor is in, and the request line's range is the line itself.
    #[test]
    fn hover_works_in_a_later_request_and_covers_its_request_line() {
        let text = "POST i/_search\n{\"size\":1}\nPOST i/_search\n{\"query\":{}}";
        let at = text.rfind("query").unwrap() + 1;
        let h = hover(&index(), text, at, None).unwrap();
        assert_eq!(&text[h.range], "\"query\"");
        for line_start in [0, text.rfind("POST").unwrap()] {
            let h = hover(&index(), text, line_start + 1, None).unwrap();
            assert_eq!(&text[h.range], "POST i/_search", "line at {line_start}");
        }
    }

    #[test]
    fn hover_cards_state_the_version_a_request_or_property_arrived_in() {
        let mut idx = index();
        idx.endpoints[0].since = Some([8, 5, 0]);
        let text = "POST i/_search\n{\"fresh\":true}";
        let line = hover(&idx, text, 2, None).unwrap();
        assert!(
            line.markdown.contains("\n\nSince 8.5.0"),
            "{}",
            line.markdown
        );
        let at = text.find("fresh").unwrap() + 1;
        let prop = hover(&idx, text, at, None).unwrap();
        assert!(
            prop.markdown.contains("\n\nSince 8.5.0"),
            "{}",
            prop.markdown
        );
    }

    fn mapping_of(names: &'static [(&'static str, &'static str)]) -> impl crate::Fields {
        struct Fixed(&'static [(&'static str, &'static str)]);
        impl crate::Fields for Fixed {
            fn fields(&self, _: &str) -> std::sync::Arc<[crate::Field]> {
                self.0
                    .iter()
                    .map(|(name, ty)| crate::Field {
                        name: (*name).into(),
                        ty: (*ty).into(),
                        nested: false,
                    })
                    .collect()
            }
        }
        Fixed(names)
    }

    /// A hint sits right after the value, wherever whitespace puts it.
    #[test]
    fn enum_hints_land_after_the_value_whatever_surrounds_it() {
        let cases = [
            ("{\"query\":{\"order\":\"asc\"}}", "\"asc\""),
            ("{\"query\":{\"order\" :   \"asc\"}}", "\"asc\""),
            ("{\"query\":{\"order\":\n  \"asc\" }}", "\"asc\""),
            // A value still being typed, unquoted, ends at the next delimiter.
            ("{\"query\":{\"order\": asc,\"field\":\"n\"}}", "asc"),
            ("{\"query\":{\"order\": asc }}", "asc"),
            ("{\"query\":{\"order\":+asc}}", "+asc"),
            // An escaped quote does not end the string.
            ("{\"query\":{\"order\":\"a\\\"b\"}}", "\"a\\\"b\""),
        ];
        for (body, value) in cases {
            let text = format!("POST i/_search\n{body}");
            let hints = inlay_hints(&index(), &text, None, &crate::NoFields);
            let got: Vec<&str> = hints
                .iter()
                .map(|h| &text[..h.at])
                .map(|t| &t[t.len() - value.len()..])
                .collect();
            assert_eq!(got, [value], "{body}");
        }
        // A container has no end worth marking.
        let text = "POST i/_search\n{\"query\":{\"order\":{}}}";
        assert_eq!(inlay_hints(&index(), text, None, &crate::NoFields), vec![]);
    }

    /// The longest label that still fits is shown; one character more is not.
    #[test]
    fn enum_hints_stop_at_the_length_limit() {
        let member = |name: String| crate::EnumMember { name, since: None };
        let mut idx = index();
        // " (" + a + " | " + b + ")" is 6 characters around the two names.
        idx.enums.insert(
            "Fits".into(),
            vec![member("a".repeat(21)), member("b".repeat(21))],
        );
        idx.enums.insert(
            "TooLong".into(),
            vec![member("a".repeat(22)), member("b".repeat(21))],
        );
        idx.endpoints[0].body.push(Prop::new("fits", named("Fits")));
        idx.endpoints[0]
            .body
            .push(Prop::new("long", named("TooLong")));
        let text = "POST i/_search\n{\"fits\":\"x\",\"long\":\"x\"}";
        let hints = inlay_hints(&idx, text, None, &crate::NoFields);
        assert_eq!(hints.len(), 1, "{hints:?}");
        assert_eq!(hints[0].label.len(), MAX_VALUES_HINT);
        assert_eq!(&text[..hints[0].at], "POST i/_search\n{\"fits\":\"x\"");
    }

    /// A field name with an escape is skipped rather than annotated with half a name, even when the
    /// mapping happens to hold that half.
    #[test]
    fn a_field_name_with_an_escape_is_not_annotated() {
        let text = "POST i/_search\n{\"query\":{\"field\":\"a\\\"b\"}}";
        let mapping = mapping_of(&[("a\\", "text")]);
        assert_eq!(inlay_hints(&index(), text, None, &mapping), vec![]);
        // Without the escape the same slot is annotated.
        let plain = "POST i/_search\n{\"query\":{\"field\":\"a\"}}";
        let mapping = mapping_of(&[("a", "text")]);
        let hints = inlay_hints(&index(), plain, None, &mapping);
        assert_eq!(hints.len(), 1);
        assert_eq!(
            &plain[..hints[0].at],
            "POST i/_search\n{\"query\":{\"field\":\"a\""
        );
    }

    /// In an NDJSON line the root is a type, not a property set; a nested key is looked up under the
    /// value it sits in, not under the line's own type.
    #[test]
    fn a_nested_key_in_an_ndjson_line_is_not_checked_against_the_line_type() {
        // `index` is declared by `Action`, but its value is an unstructured object.
        assert_eq!(
            found("POST _bulk\n{\"index\":{\"_id\":\"1\"}}\n{\"a\":1}\n", None),
            vec![]
        );
        // The line's own keys are still checked.
        assert_eq!(
            found("POST _bulk\n{\"indx\":{}}\n{\"a\":1}\n", None),
            vec![pair("Unknown property `indx`", "\"indx\"")]
        );
    }

    /// A body that ends in the middle of a value, with the line break after it, underlines the last
    /// character that was written rather than pointing past the end of the text.
    #[test]
    fn an_unfinished_body_underlines_its_last_character() {
        for text in [
            "POST i/_search\n{\"size\":\n",
            "POST i/_search\n{\"size\":\n\n",
        ] {
            let got = found(text, None);
            assert_eq!(got.len(), 1, "{got:?}");
            assert_eq!(got[0].1, ":", "{text:?}");
        }
    }

    #[test]
    fn never_panics_on_any_prefix() {
        let doc = "POST i/_search?pretty&x\n# c\n{\"query\":{\"bool\":{\"must\":[{\"match\":{\"f\":\"é\\\"b\"}}]}},\"size\":1}\nPOST _bulk\n{\"index\":{}}\n{\"中\":1}\n";
        let idx = index();
        for (i, _) in doc.char_indices().chain([(doc.len(), ' ')]) {
            let text = &doc[..i];
            diagnostics(&idx, text, None);
            hover(&idx, text, i, None);
        }
    }
}
