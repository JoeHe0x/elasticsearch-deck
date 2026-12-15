//! The Scores view of a search response: every hit with the explanation of its score.
//!
//! The left column lists the hits with their scores; the right one shows the selected hit's
//! explanation as a collapsible tree. A row is a value on the right and, on the left, what the
//! value is: the name stands out and the formula behind it is muted, because a Lucene
//! description is one long sentence and the part worth scanning is its first words.
//!
//! A bar behind a row shows its share of the parent, but only where the parent adds or takes the
//! maximum of its parts (`sum of`, `max of`). Under a product (`boost * idf * tf`) a part's share
//! of the whole means nothing, so no bar is drawn there.

use std::sync::Arc;

use es_client::explain::ScoreNode;
use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::component::list::ListItem;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tree::{TreeItem, TreeState, tree};
use gpui_kit::component::{ActiveTheme as _, Theme};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, TestSupportExt as _, Window, div, px, relative, rems,
};
use rust_i18n::t;

/// Rows of the static list in the table's detail panel. A score of a large query can have
/// thousands of lines; the panel shows the top of it and says how many were left out.
const MAX_ROWS: usize = 300;

/// Levels that start expanded: the hit's score, its clauses, and what each clause is made of.
/// Deeper levels are the formulas, which are worth reading only on demand.
const OPEN_DEPTH: usize = 3;

/// One hit of the list.
struct Hit {
    id: SharedString,
    score: SharedString,
    /// The hit as pretty JSON; its explanation is read when the hit is selected.
    doc: String,
}

pub struct ScoresView {
    hits: Vec<Hit>,
    selected: usize,
    root: Option<Arc<ScoreNode>>,
    nodes: Entity<TreeState>,
}

impl ScoresView {
    /// `rows` are `(id, score text, hit JSON)` in response order.
    pub fn new(rows: Vec<(String, String, String)>, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            hits: rows
                .into_iter()
                .map(|(id, score, doc)| Hit {
                    id: id.into(),
                    score: score.into(),
                    doc,
                })
                .collect(),
            selected: 0,
            root: None,
            nodes: cx.new(|cx| TreeState::new(cx)),
        };
        this.select(0, cx);
        this
    }

    fn select(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(hit) = self.hits.get(ix) else {
            return;
        };
        self.selected = ix;
        self.root = es_client::explain::parse_hit_explanation(&hit.doc).map(Arc::new);
        let items: Vec<TreeItem> = self
            .root
            .iter()
            .map(|root| node_item(root, "0".into(), 0))
            .collect();
        self.nodes
            .update(cx, |state, cx| state.set_items(items, cx));
        cx.notify();
    }

    fn render_list(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (border, muted, accent) = (theme.border, theme.muted_foreground, theme.accent);
        let (primary, mono) = (theme.primary, theme.mono_font_family.clone());
        let best = self
            .hits
            .iter()
            .filter_map(|h| h.score.parse::<f64>().ok())
            .fold(0., f64::max);
        let rows: Vec<AnyElement> = self
            .hits
            .iter()
            .enumerate()
            .map(|(ix, hit)| {
                let share = hit
                    .score
                    .parse::<f64>()
                    .ok()
                    .filter(|_| best > 0.)
                    .map_or(0., |s| (s / best) as f32);
                div()
                    .id(("score-hit", ix))
                    .test_support()
                    .relative()
                    .flex()
                    .items_center()
                    .gap_2()
                    .h(rems(1.75))
                    .px_2()
                    .rounded_md()
                    .text_xs()
                    .cursor_pointer()
                    .when(ix == self.selected, |this| this.bg(accent))
                    .on_click(cx.listener(move |this, _, _, cx| this.select(ix, cx)))
                    // The score as a bar too, so the order of the hits reads without numbers.
                    .child(bar(share, primary, 0.15))
                    .child(
                        div()
                            .w(px(22.))
                            .flex_none()
                            .text_color(muted)
                            .child(SharedString::from((ix + 1).to_string())),
                    )
                    .child(div().flex_1().min_w_0().truncate().child(hit.id.clone()))
                    .child(
                        div()
                            .flex_none()
                            .font_family(mono.clone())
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(hit.score.clone()),
                    )
                    .into_any_element()
            })
            .collect();
        div()
            .id("score-hits")
            .w(rems(15.))
            .flex_none()
            .h_full()
            .border_r_1()
            .border_color(border)
            .overflow_y_scrollbar()
            .child(div().flex().flex_col().p_1().children(rows))
            .into_any_element()
    }

    fn render_tree(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(root) = self.root.clone() else {
            return div()
                .p_3()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(t!("app.explain.no_explanation").to_string())
                .into_any_element();
        };
        let theme = cx.theme();
        let (border, muted) = (theme.border, theme.muted_foreground);
        let hit = &self.hits[self.selected.min(self.hits.len().saturating_sub(1))];
        let header = div()
            .flex_none()
            .flex()
            .items_center()
            .gap_2()
            .h(rems(1.75))
            .px_3()
            .border_b_1()
            .border_color(border)
            .text_xs()
            .child(
                div()
                    .text_color(muted)
                    .child(t!("app.explain.heading").to_string()),
            )
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(hit.id.clone()),
            );
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(
                div().flex_1().min_h_0().child(
                    tree(&self.nodes, move |_, entry, selected, _, cx| {
                        let id = entry.item().id.clone();
                        let Some((node, parent)) = node_at(&root, id.as_ref()) else {
                            return ListItem::new(id.to_string());
                        };
                        let chevron = if !entry.is_folder() {
                            None
                        } else if entry.is_expanded() {
                            Some(IconName::ChevronDown)
                        } else {
                            Some(IconName::ChevronRight)
                        };
                        ListItem::new(SharedString::from(id.to_string()))
                            .selected(selected)
                            .accessibility_label(row_summary(node, parent))
                            .text_sm()
                            .p_0()
                            .child(score_row(node, parent, entry.depth(), chevron, cx.theme()))
                    })
                    .size_full(),
                ),
            )
            .into_any_element()
    }
}

impl Render for ScoresView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div().size_full().flex().child(self.render_list(cx)).child(
            div()
                .id("score-explanation")
                .test_support()
                .flex_1()
                .min_w_0()
                .h_full()
                .child(self.render_tree(cx)),
        )
    }
}

/// Item ids are paths: `0` is the hit's score, `0.1` its second part, `0.1.0` that part's first.
fn node_item(node: &ScoreNode, id: String, depth: usize) -> TreeItem {
    TreeItem::new(id.clone(), node.description.clone())
        .expanded(depth < OPEN_DEPTH)
        .children(
            node.details
                .iter()
                .enumerate()
                .map(|(ix, child)| node_item(child, format!("{id}.{ix}"), depth + 1)),
        )
}

/// The node an id names, with its parent.
fn node_at<'a>(root: &'a ScoreNode, id: &str) -> Option<(&'a ScoreNode, Option<&'a ScoreNode>)> {
    let mut parts = id.split('.');
    if parts.next()?.parse::<usize>().ok()? != 0 {
        return None;
    }
    let (mut node, mut parent) = (root, None);
    for part in parts {
        parent = Some(node);
        node = node.details.get(part.parse::<usize>().ok()?)?;
    }
    Some((node, parent))
}

/// Whether a node's value is made of its parts' values by adding them or taking the largest, so
/// that a part's share of it is meaningful.
fn is_additive(node: &ScoreNode) -> bool {
    let d = node.description.trim_start();
    d.starts_with("sum of") || d.starts_with("max of") || d.starts_with("max plus")
}

/// A part's share of its parent, between 0 and 1; `None` where it means nothing.
fn share_of_parent(node: &ScoreNode, parent: Option<&ScoreNode>) -> Option<f32> {
    let parent = parent.filter(|p| is_additive(p) && p.value > 0.)?;
    Some((node.value / parent.value).clamp(0., 1.) as f32)
}

/// Splits a Lucene description into what the value is and how it was made. `weight(f:x in 12)
/// [PerFieldSimilarity], result of:` becomes `weight(f:x in 12)` and `PerFieldSimilarity, result
/// of`; `idf, computed as log(..) from:` becomes `idf` and `computed as log(..) from`.
fn split_description(description: &str) -> (String, Option<String>) {
    let text = description.trim().trim_end_matches(':').trim_end();
    let (head, tail) = ["computed as ", "result of", "product of", "sum of"]
        .iter()
        .filter_map(|marker| text.find(&format!(", {marker}")))
        .min()
        .map_or((text, None), |at| (&text[..at], Some(&text[at + 2..])));
    // A bracketed model name only counts when it is what follows a split: a query such as
    // `ConstantScore(DocValuesFieldExistsQuery [field=a])` keeps its brackets.
    let (head, similarity) = match (tail.is_some(), head.rfind(" ["), head.ends_with(']')) {
        (true, Some(at), true) => (&head[..at], Some(&head[at + 2..head.len() - 1])),
        _ => (head, None),
    };
    let note = [similarity, tail]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
    (head.to_owned(), (!note.is_empty()).then_some(note))
}

/// The text a screen reader gets for a row, which carries what the bar shows.
fn row_summary(node: &ScoreNode, parent: Option<&ScoreNode>) -> String {
    let (title, _) = split_description(&node.description);
    match share_of_parent(node, parent) {
        Some(share) => format!(
            "{title}, {}, {:.0}% of its parent",
            format_value(node.value),
            share * 100.
        ),
        None => format!("{title}, {}", format_value(node.value)),
    }
}

/// The bar behind a row. A part that counts for anything keeps a sliver.
fn bar(share: f32, color: gpui_kit::Hsla, opacity: f32) -> gpui_kit::Div {
    let width = if share > 0. { share.max(0.02) } else { 0. };
    div()
        .absolute()
        .top_0()
        .left_0()
        .h_full()
        .w(relative(width))
        .bg(color.opacity(opacity))
}

/// One row of an explanation. The value is a fixed column on the right in the monospace font so
/// the numbers line up; the name leads and the formula trails in muted small text.
fn score_row(
    node: &ScoreNode,
    parent: Option<&ScoreNode>,
    depth: usize,
    chevron: Option<IconName>,
    theme: &Theme,
) -> AnyElement {
    let (title, note) = split_description(&node.description);
    let share = share_of_parent(node, parent);
    let large = share.is_some_and(|s| s >= 0.4);
    div()
        .relative()
        .flex()
        .items_center()
        .gap_2()
        .min_h(rems(1.75))
        .px_2()
        .children(share.map(|s| bar(s, theme.primary, 0.22)))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .flex()
                .items_center()
                .gap_1()
                .child(div().flex_none().w(rems(0.875 * depth.min(12) as f32)))
                .child(match chevron {
                    Some(icon) => Icon::new(icon)
                        .size_3()
                        .text_color(theme.muted_foreground)
                        .into_any_element(),
                    None => div().size_3().flex_none().into_any_element(),
                })
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::MEDIUM)
                        .child(SharedString::from(title)),
                )
                .children(note.map(|note| {
                    div()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(SharedString::from(note))
                })),
        )
        .child(
            div()
                .w(rems(5.))
                .flex_none()
                .text_right()
                .font_family(theme.mono_font_family.clone())
                .font_weight(if large {
                    FontWeight::BOLD
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if large {
                    theme.primary
                } else {
                    theme.foreground
                })
                .child(SharedString::from(format_value(node.value))),
        )
        .into_any_element()
}

fn flatten<'a>(
    node: &'a ScoreNode,
    parent: Option<&'a ScoreNode>,
    depth: usize,
    out: &mut Vec<(usize, &'a ScoreNode, Option<&'a ScoreNode>)>,
) -> usize {
    let hidden = out.len() >= MAX_ROWS;
    if !hidden {
        out.push((depth, node, parent));
    }
    let rest: usize = node
        .details
        .iter()
        .map(|d| flatten(d, Some(node), depth + 1, out))
        .sum();
    rest + usize::from(hidden)
}

/// A hit's explanation as a plain list, for the table's detail panel, which has room for a
/// short list under the document but not for a tree with its own selection.
pub fn scores(root: &ScoreNode, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let mut rows = Vec::new();
    let hidden = flatten(root, None, 0, &mut rows);
    div()
        .flex()
        .flex_col()
        .py_1()
        .text_xs()
        .children(
            rows.into_iter()
                .map(|(depth, node, parent)| score_row(node, parent, depth, None, theme)),
        )
        .when(hidden > 0, |this| {
            this.child(
                div()
                    .px_3()
                    .py_1()
                    .text_color(theme.muted_foreground)
                    .child(t!("app.explain.more_lines", count = hidden).to_string()),
            )
        })
        .into_any_element()
}

/// Scores print with up to four decimals and no trailing zeros, like the server's own text.
fn format_value(value: f64) -> String {
    let text = format!("{value:.4}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(value: f64, description: &str, details: Vec<ScoreNode>) -> ScoreNode {
        ScoreNode {
            value,
            description: description.into(),
            details,
        }
    }

    #[test]
    fn scores_print_without_trailing_zeros() {
        assert_eq!(format_value(1.0), "1");
        assert_eq!(format_value(0.28768207), "0.2877");
        assert_eq!(format_value(12.5), "12.5");
    }

    #[test]
    fn a_description_splits_into_a_name_and_how_it_was_made() {
        let cases = [
            (
                "weight(mkpl:Y in 106918) [PerFieldSimilarity], result of:",
                "weight(mkpl:Y in 106918)",
                Some("PerFieldSimilarity · result of"),
            ),
            (
                "score(freq=1.0), computed as boost * idf * tf from:",
                "score(freq=1.0)",
                Some("computed as boost * idf * tf from"),
            ),
            (
                "idf, computed as log(1 + (N - n + 0.5) / (n + 0.5)) from:",
                "idf",
                Some("computed as log(1 + (N - n + 0.5) / (n + 0.5)) from"),
            ),
            ("sum of:", "sum of", None),
            ("boost", "boost", None),
            (
                "ConstantScore(DocValuesFieldExistsQuery [field=a])",
                "ConstantScore(DocValuesFieldExistsQuery [field=a])",
                None,
            ),
        ];
        for (input, title, note) in cases {
            let (got_title, got_note) = split_description(input);
            assert_eq!(got_title, title, "{input}");
            assert_eq!(got_note.as_deref(), note, "{input}");
        }
    }

    #[test]
    fn only_the_parts_of_a_sum_have_a_share() {
        let sum = node(
            4.0,
            "sum of:",
            vec![node(1.0, "a", vec![]), node(3.0, "b", vec![])],
        );
        assert_eq!(share_of_parent(&sum.details[1], Some(&sum)), Some(0.75));
        assert_eq!(share_of_parent(&sum, None), None);
        let product = node(
            2.0,
            "score(freq=1.0), computed as boost * idf * tf from:",
            vec![],
        );
        let part = node(4.0, "idf", vec![]);
        assert_eq!(share_of_parent(&part, Some(&product)), None);
    }

    #[test]
    fn a_path_names_a_node_and_its_parent() {
        let root = node(
            3.0,
            "sum of:",
            vec![
                node(1.0, "a", vec![]),
                node(2.0, "b", vec![node(2.0, "c", vec![])]),
            ],
        );
        let (c, parent) = node_at(&root, "0.1.0").unwrap();
        assert_eq!(c.description, "c");
        assert_eq!(parent.unwrap().description, "b");
        assert!(node_at(&root, "0.5").is_none());
        assert!(node_at(&root, "1").is_none());
        assert!(node_at(&root, "0").unwrap().1.is_none());
    }
}
