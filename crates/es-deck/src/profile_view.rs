//! The Profile view of a search response: shards on the left, the selected shard's timed tree in
//! the middle, the selected node's breakdown on the right.
//!
//! The view owns what the user picks (shard, section, node, whether zero counters show) and
//! nothing about the request: it is built from a parsed [`ProfileReport`] and replaced as a whole
//! by the next response. Parsing happens off the UI thread, in `es-client`.
//!
//! Heat is the width of a bar behind a row, relative to the hottest self time of the same
//! section over the whole report, so folding rows or switching shards never changes a bar. It is
//! drawn in the theme's primary color rather than a red/green pair: a slow node is not an error.

use std::sync::Arc;

use es_client::profile::{ProfileNode, ProfileReport, Section, ShardProfile};
use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::list::ListItem;
use gpui_kit::component::popover::Popover;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::tree::{TreeItem, TreeState, tree};
use gpui_kit::component::{ActiveTheme as _, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, App, AppContext as _, Context, Entity, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, Styled as _, Subscription, Window, div,
    relative, rems,
};
use rust_i18n::t;

/// The sections in tab order.
const SECTIONS: [Section; 4] = [
    Section::Query,
    Section::Aggregations,
    Section::Collectors,
    Section::Fetch,
];

pub struct ProfileView {
    report: Arc<ProfileReport>,
    /// Index into `report.shards`, which is ordered slowest first.
    shard: usize,
    section: Section,
    /// One flat row per shard; its selection is the shard.
    shards: Entity<TreeState>,
    /// The selected shard's tree for the selected section.
    nodes: Entity<TreeState>,
    /// Id of the selected node, `0.1.2`: root index, then child indexes. Stable across a re-send
    /// of the same request, so a fold or a selection does not depend on the row's position.
    selected: Option<SharedString>,
    show_zeros: bool,
    /// The user's choice for the detail panel. `None` follows the window: open when it is wide
    /// enough. Once the user picks, the window no longer decides.
    detail_open: Option<bool>,
    _subscriptions: Vec<Subscription>,
}

impl ProfileView {
    pub fn new(report: ProfileReport, cx: &mut Context<Self>) -> Self {
        let report = Arc::new(report);
        let shards = cx.new(|cx| TreeState::new(cx));
        let nodes = cx.new(|cx| TreeState::new(cx));
        let subscriptions = vec![
            cx.observe(&shards, |this, state, cx| {
                let picked = state
                    .read(cx)
                    .selected_item()
                    .and_then(|item| item.id.parse::<usize>().ok());
                if let Some(ix) = picked.filter(|ix| *ix != this.shard) {
                    this.select_shard(ix, cx);
                }
            }),
            cx.observe(&nodes, |this, state, cx| {
                let picked = state.read(cx).selected_item().map(|item| item.id.clone());
                if picked != this.selected {
                    this.selected = picked;
                    cx.notify();
                }
            }),
        ];
        let mut this = Self {
            report,
            shard: 0,
            section: Section::Query,
            shards,
            nodes,
            selected: None,
            show_zeros: false,
            detail_open: None,
            _subscriptions: subscriptions,
        };
        this.build_shards(cx);
        this.select_shard(0, cx);
        this
    }

    fn build_shards(&mut self, cx: &mut Context<Self>) {
        let items: Vec<TreeItem> = self
            .report
            .shards
            .iter()
            .enumerate()
            .map(|(ix, shard)| TreeItem::new(ix.to_string(), shard_label(shard, ix)))
            .collect();
        self.shards
            .update(cx, |state, cx| state.set_items(items, cx));
    }

    fn select_shard(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix >= self.report.shards.len() {
            return;
        }
        self.shard = ix;
        // Keep the section when the new shard has it; the Query tab is the way back otherwise.
        if self.report.shards[ix].roots(self.section).is_empty() {
            self.section = Section::Query;
        }
        self.shards.update(cx, |state, cx| {
            if state.selected_index() != Some(ix) {
                state.set_selected_index(Some(ix), cx);
            }
        });
        self.rebuild_nodes(cx);
    }

    fn select_section(&mut self, section: Section, cx: &mut Context<Self>) {
        if self.section != section {
            self.section = section;
            self.rebuild_nodes(cx);
        }
    }

    /// Rebuilds the tree and selects its hottest node, so the detail panel opens on the answer to
    /// "where did the time go" instead of an empty prompt.
    fn rebuild_nodes(&mut self, cx: &mut Context<Self>) {
        let roots = self.report.shards[self.shard].roots(self.section);
        let items: Vec<TreeItem> = roots
            .iter()
            .enumerate()
            .map(|(ix, node)| node_item(node, ix.to_string()))
            .collect();
        let hottest = hottest_id(roots);
        self.nodes.update(cx, |state, cx| {
            state.set_items(items, cx);
            let ix = hottest.as_ref().and_then(|id| state.index_of(id));
            state.set_selected_index(ix, cx);
        });
        self.selected = self
            .nodes
            .read(cx)
            .selected_item()
            .map(|item| item.id.clone());
        self.show_zeros = false;
        cx.notify();
    }

    fn selected_node(&self) -> Option<&ProfileNode> {
        let id = self.selected.as_ref()?;
        node_at(
            self.report.shards[self.shard].roots(self.section),
            id.as_ref(),
        )
    }

    fn render_summary(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let report = &self.report;
        let shard = &report.shards[self.shard];
        let mut stats = vec![
            t!("app.profile.shards", count = report.shards.len()).to_string(),
            t!(
                "app.profile.cumulative",
                value = format_ns(report.cumulative_query_ns())
            )
            .to_string(),
            t!("app.profile.rewrite", value = format_ns(shard.rewrite_ns)).to_string(),
        ];
        if let Some(ms) = report.took_ms {
            stats.insert(0, t!("app.profile.took", value = ms).to_string());
        }
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap_3()
            .px_2()
            .py_1()
            .text_xs()
            .text_color(theme.muted_foreground)
            .child(Tag::secondary().child(t!("app.profile.badge").to_string()))
            .children(stats)
            .child(div().flex_1())
            .child(self.render_help())
    }

    /// The standing caveat about profiled timings, behind a help button: it is the same on every
    /// response, so it is read once rather than taking a line of the view each time.
    fn render_help(&self) -> impl IntoElement {
        let label = t!("app.profile.help").to_string();
        Popover::new("profile-help")
            .anchor(Anchor::TopRight)
            .trigger(
                Button::new("profile-help-button")
                    .ghost()
                    .small()
                    .icon(IconName::CircleQuestionMark)
                    .tooltip(label.clone())
                    .accessibility_label(label),
            )
            .content(|_, _, _| {
                div()
                    .w(rems(24.))
                    .text_sm()
                    .child(t!("app.profile.notice").to_string())
            })
    }

    /// A line for what is wrong with this particular response. The standing caveat is behind
    /// the help button; a response with no timings, or with nodes that lack one, changes how the
    /// numbers should be read, so that stays in view.
    fn render_notice(&self, cx: &App) -> Option<impl IntoElement> {
        let theme = cx.theme();
        let text = if !self.report.has_timings() {
            t!("app.profile.no_timings").to_string()
        } else if self.report.untimed_nodes() > 0 {
            t!("app.profile.untimed", count = self.report.untimed_nodes()).to_string()
        } else {
            return None;
        };
        Some(
            div()
                .flex_none()
                .flex()
                .items_start()
                .gap_1()
                .px_2()
                .pb_1()
                .text_xs()
                .text_color(theme.warning)
                .child(Icon::new(IconName::TriangleAlert).size_3().mt_0p5())
                .child(div().min_w_0().child(text)),
        )
    }

    fn render_shards(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let report = self.report.clone();
        div()
            .w(rems(11.))
            .flex_none()
            .flex()
            .flex_col()
            .border_r_1()
            .border_color(cx.theme().border)
            .child(heading(t!("app.profile.shards_title").to_string(), cx))
            .child(
                div().flex_1().min_h_0().child(
                    tree(&self.shards, move |_, entry, selected, _, cx| {
                        let theme = cx.theme();
                        let ix = entry.item().id.parse::<usize>().unwrap_or(0);
                        let Some(shard) = report.shards.get(ix) else {
                            return ListItem::new(entry.item().id.to_string());
                        };
                        let heat = ratio(shard.query_ns, report.slowest_shard_ns);
                        let label = entry.item().label.clone();
                        ListItem::new(SharedString::from(entry.item().id.to_string()))
                            .selected(selected)
                            .accessibility_label(label.clone())
                            .text_xs()
                            .p_0()
                            .child(
                                div()
                                    .relative()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .h(rems(1.75))
                                    .px_2()
                                    .child(heat_bar(heat, heat_color(heat, theme)))
                                    .child(div().flex_1().min_w_0().truncate().child(label))
                                    .child(
                                        div()
                                            .flex_none()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(format_ns(shard.query_ns)),
                                    ),
                            )
                    })
                    .size_full(),
                ),
            )
    }

    fn render_tree(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let section = self.section;
        let shard_ix = self.shard;
        let report = self.report.clone();
        let hottest = report.hottest_self_ns(section);
        let shard = &report.shards[shard_ix];
        let sections: Vec<Section> = SECTIONS
            .into_iter()
            .filter(|s| *s == Section::Query || !shard.roots(*s).is_empty())
            .collect();
        let selected = sections.iter().position(|s| *s == section).unwrap_or(0);
        let tabs = TabBar::new("profile-sections")
            .segmented()
            .small()
            .selected_index(selected)
            .on_click({
                let sections = sections.clone();
                cx.listener(move |this, ix: &usize, _, cx| {
                    if let Some(section) = sections.get(*ix) {
                        this.select_section(*section, cx);
                    }
                })
            })
            .children(sections.iter().map(|s| Tab::new().label(section_label(*s))));
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let column = || div().w(rems(5.5)).flex_none().text_right();
        div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .child(tabs)
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(rewrite_note(section, shard)),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap_2()
                    .h(rems(1.5))
                    .px_2()
                    .text_xs()
                    .text_color(muted)
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .flex_1()
                            .child(t!("app.profile.column_node").to_string()),
                    )
                    .child(column().child(t!("app.profile.column_self").to_string()))
                    .child(
                        div()
                            .w(rems(3.25))
                            .flex_none()
                            .text_right()
                            .child(t!("app.profile.column_share").to_string()),
                    )
                    .child(column().child(t!("app.profile.column_total").to_string())),
            )
            .child(
                div().flex_1().min_h_0().child(
                    tree(&self.nodes, move |_, entry, selected, _, cx| {
                        let theme = cx.theme();
                        let id = entry.item().id.clone();
                        let roots = report.shards[shard_ix].roots(section);
                        let Some(node) = node_at(roots, id.as_ref()) else {
                            return ListItem::new(id.to_string());
                        };
                        let heat = ratio(node.self_ns, hottest);
                        let chevron = if !entry.is_folder() {
                            None
                        } else if entry.is_expanded() {
                            Some(IconName::ChevronDown)
                        } else {
                            Some(IconName::ChevronRight)
                        };
                        let name = node_name(node);
                        let root = root_total(roots, id.as_ref());
                        let described = node_summary(node, root);
                        ListItem::new(SharedString::from(id.to_string()))
                            .selected(selected)
                            .accessibility_label(described)
                            .text_xs()
                            .p_0()
                            .child(
                                div()
                                    .relative()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .h(rems(1.75))
                                    .px_2()
                                    .child(heat_bar(heat, heat_color(heat, theme)))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            // Clips what does not fit: without it a long type
                                            // name ran over the numbers to its right.
                                            .overflow_hidden()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            // Plain indent: guide lines on every level made the
                                            // tree busier than the timings it is there to show.
                                            .child(
                                                div()
                                                    .flex_none()
                                                    .w(rems(0.875 * entry.depth() as f32)),
                                            )
                                            .child(match chevron {
                                                Some(icon) => Icon::new(icon)
                                                    .size_3()
                                                    .text_color(theme.muted_foreground)
                                                    .into_any_element(),
                                                None => div().size_3().into_any_element(),
                                            })
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .truncate()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .child(node.kind.clone()),
                                            )
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .truncate()
                                                    .font_family(theme.mono_font_family.clone())
                                                    .text_xs()
                                                    .text_color(theme.muted_foreground)
                                                    .child(name),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .w(rems(5.5))
                                            .flex_none()
                                            .text_right()
                                            .font_weight(if heat >= 0.4 {
                                                FontWeight::BOLD
                                            } else {
                                                FontWeight::NORMAL
                                            })
                                            // Same color as the bar, so the eye can follow a hot
                                            // row from the bar to its number.
                                            .text_color(if heat >= 0.15 {
                                                heat_color(heat, theme)
                                            } else {
                                                theme.foreground
                                            })
                                            .child(time_cell(node, node.self_ns)),
                                    )
                                    .child(
                                        div()
                                            .w(rems(3.25))
                                            .flex_none()
                                            .text_right()
                                            .child(share_cell(node, root)),
                                    )
                                    .child(
                                        div()
                                            .w(rems(5.5))
                                            .flex_none()
                                            .text_right()
                                            .text_color(theme.muted_foreground)
                                            .child(time_cell(node, node.total_ns)),
                                    ),
                            )
                    })
                    .size_full(),
                ),
            )
    }

    fn set_detail_open(&mut self, open: bool, cx: &mut Context<Self>) {
        self.detail_open = Some(open);
        cx.notify();
    }

    /// The panel with its collapse button in the top right corner.
    fn render_detail_open(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tip = t!("app.profile.detail_collapse").to_string();
        div()
            .relative()
            .flex_none()
            .flex()
            .child(self.render_detail(cx))
            .child(
                div().absolute().top_1().right_1().child(
                    Button::new("profile-detail-collapse")
                        .ghost()
                        .small()
                        .icon(IconName::ChevronRight)
                        .tooltip(tip.clone())
                        .accessibility_label(tip)
                        .on_click(cx.listener(|this, _, _, cx| this.set_detail_open(false, cx))),
                ),
            )
    }

    /// What is left of a collapsed panel: a narrow edge that brings it back.
    fn render_detail_closed(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tip = t!("app.profile.detail_expand").to_string();
        div()
            .flex_none()
            .flex()
            .flex_col()
            .items_center()
            .px_1()
            .pt_1()
            .border_l_1()
            .border_color(cx.theme().border)
            .child(
                Button::new("profile-detail-expand")
                    .ghost()
                    .small()
                    .icon(IconName::ChevronLeft)
                    .tooltip(tip.clone())
                    .accessibility_label(tip)
                    .on_click(cx.listener(|this, _, _, cx| this.set_detail_open(true, cx))),
            )
    }

    fn render_detail(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (border, muted) = (theme.border, theme.muted_foreground);
        let mono = theme.mono_font_family.clone();
        let panel = div()
            .w(rems(17.))
            .flex_none()
            .flex()
            .flex_col()
            .border_l_1()
            .border_color(border);
        let Some(node) = self.selected_node() else {
            return panel
                .p_3()
                .text_xs()
                .text_color(muted)
                .child(t!("app.profile.select_node").to_string());
        };
        let id = self.selected.clone().unwrap_or_default();
        let roots = self.report.shards[self.shard].roots(self.section);
        let share = ratio(node.total_ns, root_total(roots, id.as_ref()));
        let row = |label: String, value: SharedString| {
            div()
                .flex()
                .items_start()
                .gap_2()
                .child(div().w(rems(7.)).flex_none().text_color(muted).child(label))
                .child(div().min_w_0().child(value))
        };
        let rows = breakdown_rows(&node.breakdown);
        let hidden = rows.iter().filter(|r| r.is_zero()).count();
        let shown: Vec<&BreakdownRow> = rows
            .iter()
            .filter(|r| self.show_zeros || !r.is_zero())
            .collect();
        let timing = |ns: u64| -> SharedString {
            if node.timed {
                format!("{} ({} ns)", format_ns(ns), group_digits(ns)).into()
            } else {
                t!("app.profile.no_timing").to_string().into()
            }
        };
        panel.child(
            div()
                .id("profile-detail")
                .flex_1()
                .min_h_0()
                // The scroll owner is the whole panel; the padding sits inside it so the bar
                // runs along the panel's edge.
                .overflow_y_scrollbar()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .p_3()
                        .text_xs()
                        .child(
                            div()
                                // Room for the collapse button in the corner.
                                .pr_8()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(node.kind.clone()),
                        )
                        .child(
                            div()
                                .font_family(mono.clone())
                                .text_xs()
                                .text_color(muted)
                                .child(SharedString::from(node.description.clone())),
                        )
                        .child(row(
                            t!("app.profile.self_time").to_string(),
                            timing(node.self_ns),
                        ))
                        .child(row(
                            t!("app.profile.total_time").to_string(),
                            timing(node.total_ns),
                        ))
                        .when(node.timed, |this| {
                            this.child(row(
                                t!("app.profile.share").to_string(),
                                format!("{:.1}%", share * 100.).into(),
                            ))
                        })
                        .when(!shown.is_empty() || hidden > 0, |this| {
                            this.child(heading_text(t!("app.profile.breakdown").to_string(), muted))
                        })
                        .children(shown.into_iter().map(|r| {
                            let value = match (r.ns, r.calls) {
                                (Some(ns), Some(n)) => format!(
                                    "{}  {}",
                                    format_ns(ns),
                                    t!("app.profile.calls", count = group_digits(n))
                                ),
                                (Some(ns), None) => format_ns(ns),
                                (None, Some(n)) => {
                                    t!("app.profile.calls", count = group_digits(n)).to_string()
                                }
                                (None, None) => String::new(),
                            };
                            row(r.name.clone(), value.into())
                        }))
                        .when(hidden > 0, |this| {
                            let label = if self.show_zeros {
                                t!("app.profile.hide_zeros").to_string()
                            } else {
                                t!("app.profile.show_zeros", count = hidden).to_string()
                            };
                            this.child(
                                Button::new("profile-zeros")
                                    .ghost()
                                    .small()
                                    .label(label)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.show_zeros = !this.show_zeros;
                                        cx.notify();
                                    })),
                            )
                        })
                        .when(!node.debug.is_empty(), |this| {
                            this.child(heading_text(t!("app.profile.debug").to_string(), muted))
                                .children(
                                    node.debug.iter().map(|(k, v)| {
                                        row(k.clone(), SharedString::from(v.clone()))
                                    }),
                                )
                        }),
                ),
        )
    }
}

impl Render for ProfileView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let detail = self
            .detail_open
            .unwrap_or_else(|| show_detail(window.viewport_size().width, window.rem_size()));
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(self.render_summary(cx))
            .children(self.render_notice(cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    // The columns fill the row's height; without this the shard list would be
                    // centered and its header clipped.
                    .items_stretch()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(self.render_shards(cx))
                    .child(self.render_tree(cx))
                    .child(if detail {
                        self.render_detail_open(cx).into_any_element()
                    } else {
                        self.render_detail_closed(cx).into_any_element()
                    }),
            )
    }
}

/// The window width below which the detail panel is left out. The view sits inside the console,
/// next to the object tree, so the window is wider than the room the view has; the threshold
/// leaves that margin, and is in rems so a larger font size narrows the layout in step.
const DETAIL_MIN_WINDOW_REMS: f32 = 80.;

/// Whether the window is wide enough for the detail panel next to the shards and the tree. When
/// it is not, the tree keeps the room: the rows already print every number the panel repeats,
/// except the breakdown, which comes back when the window grows.
fn show_detail(window_width: gpui_kit::Pixels, rem: gpui_kit::Pixels) -> bool {
    window_width >= rem * DETAIL_MIN_WINDOW_REMS
}

fn heading(text: String, cx: &Context<ProfileView>) -> impl IntoElement {
    heading_text(text, cx.theme().muted_foreground)
        .px_2()
        .py_1()
}

fn heading_text(text: String, muted: gpui_kit::Hsla) -> gpui_kit::Div {
    div()
        .flex_none()
        .text_xs()
        .text_color(muted)
        .font_weight(FontWeight::MEDIUM)
        .child(text)
}

/// The bar behind a row. It carries no information the row's text does not: the numbers are
/// always printed, so the color is an aid, not the only channel.
fn heat_bar(heat: f32, color: gpui_kit::Hsla) -> gpui_kit::Div {
    // A node that took any time keeps a sliver, so it never looks the same as one that took none.
    let width = if heat > 0. { heat.max(0.02) } else { 0. };
    div()
        .absolute()
        .top_0()
        .left_0()
        .h_full()
        .w(relative(width))
        .bg(color.opacity(0.3))
}

/// Three steps, so a glance separates "where the time went" from the rest: cool for the bulk,
/// warm for what is noticeable, hot for the few rows that dominate. The thresholds are about how
/// far a node is from the hottest one in its section, not a verdict that it is slow.
fn heat_color(heat: f32, theme: &gpui_kit::component::Theme) -> gpui_kit::Hsla {
    if heat >= 0.6 {
        theme.danger
    } else if heat >= 0.3 {
        theme.warning
    } else {
        theme.info
    }
}

/// A node's self time as a share of its tree's root, `<1%` for a sliver.
fn share_cell(node: &ProfileNode, root_ns: u64) -> String {
    if !node.timed || root_ns == 0 {
        return "–".to_string();
    }
    let pct = node.self_ns as f64 / root_ns as f64 * 100.;
    if node.self_ns == 0 {
        "0%".to_string()
    } else if pct < 1. {
        "<1%".to_string()
    } else {
        format!("{pct:.0}%")
    }
}

fn time_cell(node: &ProfileNode, ns: u64) -> String {
    if node.timed {
        format_ns(ns)
    } else {
        "–".to_string()
    }
}

fn section_label(section: Section) -> String {
    match section {
        Section::Query => t!("app.profile.section_query"),
        Section::Aggregations => t!("app.profile.section_aggregations"),
        Section::Collectors => t!("app.profile.section_collectors"),
        Section::Fetch => t!("app.profile.section_fetch"),
    }
    .to_string()
}

/// The rewrite time belongs to the query, so it is said above the query tree only.
fn rewrite_note(section: Section, shard: &ShardProfile) -> String {
    match section {
        Section::Query => {
            t!("app.profile.rewrite", value = format_ns(shard.rewrite_ns)).to_string()
        }
        _ => String::new(),
    }
}

fn shard_label(shard: &ShardProfile, ix: usize) -> String {
    if shard.id.is_empty() {
        format!("#{ix}")
    } else {
        shard.id.clone()
    }
}

/// The text after a node's type: its description, or nothing when the response had none.
fn node_name(node: &ProfileNode) -> String {
    node.description.clone()
}

/// What a screen reader says for a row: the numbers the colors stand for.
fn node_summary(node: &ProfileNode, root_ns: u64) -> String {
    if !node.timed {
        return format!("{} {}", node.kind, node.description);
    }
    format!(
        "{} {}, self {}, total {}, {:.0}%",
        node.kind,
        node.description,
        format_ns(node.self_ns),
        format_ns(node.total_ns),
        ratio(node.total_ns, root_ns) * 100.
    )
}

fn node_item(node: &ProfileNode, id: String) -> TreeItem {
    TreeItem::new(id.clone(), format!("{} {}", node.kind, node.description))
        .expanded(true)
        .children(
            node.children
                .iter()
                .enumerate()
                .map(|(ix, child)| node_item(child, format!("{id}.{ix}"))),
        )
}

/// The node an id such as `0.2.1` names: root 0, its child 2, that child's child 1.
fn node_at<'a>(roots: &'a [ProfileNode], id: &str) -> Option<&'a ProfileNode> {
    let mut path = id.split('.').map(|part| part.parse::<usize>().ok());
    let mut node = roots.get(path.next()??)?;
    for part in path {
        node = node.children.get(part?)?;
    }
    Some(node)
}

/// The total time of the root the id sits under; the share in the detail panel is of that tree.
fn root_total(roots: &[ProfileNode], id: &str) -> u64 {
    id.split('.')
        .next()
        .and_then(|root| root.parse::<usize>().ok())
        .and_then(|ix| roots.get(ix))
        .map_or(0, |root| root.total_ns)
}

/// The id of the node with the largest self time; the first one when several tie.
fn hottest_id(roots: &[ProfileNode]) -> Option<SharedString> {
    fn walk(node: &ProfileNode, id: String, best: &mut Option<(u64, String)>) {
        if best.as_ref().is_none_or(|(ns, _)| node.self_ns > *ns) {
            *best = Some((node.self_ns, id.clone()));
        }
        for (ix, child) in node.children.iter().enumerate() {
            walk(child, format!("{id}.{ix}"), best);
        }
    }
    let mut best = None;
    for (ix, root) in roots.iter().enumerate() {
        walk(root, ix.to_string(), &mut best);
    }
    best.map(|(_, id)| id.into())
}

fn ratio(value: u64, of: u64) -> f32 {
    if of == 0 {
        0.
    } else {
        (value as f64 / of as f64).clamp(0., 1.) as f32
    }
}

/// `1.2 µs`, `3.4 ms`: the unit changes by factors of 1000 and keeps three significant digits at
/// most. The detail panel prints the raw nanoseconds next to it.
pub fn format_ns(ns: u64) -> String {
    fn trim(value: f64) -> String {
        let text = format!("{value:.2}");
        let text = text.trim_end_matches('0').trim_end_matches('.');
        text.to_string()
    }
    match ns {
        0..=999 => format!("{ns} ns"),
        1_000..=999_999 => format!("{} µs", trim(ns as f64 / 1e3)),
        1_000_000..=999_999_999 => format!("{} ms", trim(ns as f64 / 1e6)),
        _ => format!("{} s", trim(ns as f64 / 1e9)),
    }
}

fn group_digits(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// One line of a node's breakdown: a timer and, when the response has it, how often it ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BreakdownRow {
    pub name: String,
    pub ns: Option<u64>,
    pub calls: Option<u64>,
}

impl BreakdownRow {
    fn is_zero(&self) -> bool {
        self.ns.unwrap_or(0) == 0 && self.calls.unwrap_or(0) == 0
    }
}

/// Joins `xxx` with `xxx_count` into one row, in the order the response lists them. The suffix is
/// the only rule: a key this version has never seen is shown as it is, so a newer cluster's
/// counters are not lost. A `_count` without its timer keeps its own row.
pub fn breakdown_rows(pairs: &[(String, u64)]) -> Vec<BreakdownRow> {
    let value = |key: &str| pairs.iter().find(|(k, _)| k == key).map(|(_, v)| *v);
    let mut rows = Vec::new();
    for (key, ns) in pairs {
        match key.strip_suffix("_count") {
            Some(base) if !base.is_empty() && value(base).is_some() => {}
            Some(base) if !base.is_empty() => rows.push(BreakdownRow {
                name: base.to_string(),
                ns: None,
                calls: Some(*ns),
            }),
            _ => rows.push(BreakdownRow {
                name: key.clone(),
                ns: Some(*ns),
                calls: value(&format!("{key}_count")),
            }),
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use es_client::profile::parse_profile;

    #[test]
    fn nanoseconds_get_a_unit_that_keeps_the_number_short() {
        let cases = [
            (0, "0 ns"),
            (999, "999 ns"),
            (1_000, "1 µs"),
            (1_500, "1.5 µs"),
            (999_999, "1000 µs"),
            (1_000_000, "1 ms"),
            (3_204_000, "3.2 ms"),
            (999_999_999, "1000 ms"),
            (2_500_000_000, "2.5 s"),
            (u64::MAX, "18446744073.71 s"),
        ];
        for (ns, want) in cases {
            assert_eq!(format_ns(ns), want, "{ns}");
        }
    }

    #[test]
    fn the_detail_panel_needs_a_wide_window() {
        use gpui_kit::px;
        let rem = px(16.);
        assert!(show_detail(px(1280.), rem), "80 rems exactly fits");
        assert!(!show_detail(px(1279.), rem));
        assert!(
            !show_detail(px(1280.), px(18.)),
            "a larger font narrows the layout"
        );
    }

    #[test]
    fn digits_are_grouped_in_threes() {
        for (n, want) in [
            (0, "0"),
            (999, "999"),
            (1000, "1,000"),
            (1234567, "1,234,567"),
        ] {
            assert_eq!(group_digits(n), want);
        }
    }

    #[test]
    fn a_timer_and_its_count_share_a_row() {
        let pairs: Vec<(String, u64)> = [
            ("score", 10),
            ("score_count", 4),
            ("next_doc", 0),
            ("next_doc_count", 0),
            ("collect_count", 7),
            ("brand_new_timer", 5),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        let rows = breakdown_rows(&pairs);
        let want = [
            ("score", Some(10), Some(4)),
            ("next_doc", Some(0), Some(0)),
            ("collect", None, Some(7)),
            ("brand_new_timer", Some(5), None),
        ];
        assert_eq!(rows.len(), want.len(), "{rows:?}");
        for (row, (name, ns, calls)) in rows.iter().zip(want) {
            assert_eq!((row.name.as_str(), row.ns, row.calls), (name, ns, calls));
        }
        assert!(rows[1].is_zero() && !rows[0].is_zero());
    }

    fn report() -> ProfileReport {
        parse_profile(
            r#"{"took": 3, "profile": {"shards": [
              {"id": "[n][a][0]", "searches": [{"query": [
                {"type": "Bool", "description": "a b", "time_in_nanos": 100, "children": [
                  {"type": "Term", "description": "a", "time_in_nanos": 20},
                  {"type": "Term", "description": "b", "time_in_nanos": 30}]}],
                "rewrite_time": 5, "collector": [
                  {"name": "TopDocs", "reason": "search_top_hits", "time_in_nanos": 9}]}]},
              {"id": "[n][a][1]", "searches": [{"query": [
                {"type": "MatchAll", "description": "*:*", "time_in_nanos": 400}],
                "rewrite_time": 1, "collector": []}]}
            ]}}"#,
        )
        .expect("a profile")
    }

    #[test]
    fn ids_name_nodes_by_their_path() {
        let report = report();
        let roots = report.shards[1].roots(Section::Query);
        assert_eq!(node_at(roots, "0").map(|n| n.kind.as_str()), Some("Bool"));
        assert_eq!(
            node_at(roots, "0.1").map(|n| n.description.as_str()),
            Some("b")
        );
        for bad in ["", "1", "0.2", "0.0.0", "x", "0..1", "-1"] {
            assert!(node_at(roots, bad).is_none(), "{bad:?}");
        }
        assert_eq!(root_total(roots, "0.1"), 100);
        assert_eq!(root_total(roots, "9"), 0);
        assert_eq!(
            hottest_id(roots).as_deref(),
            Some("0"),
            "Bool: 100 - 50 self"
        );
    }

    #[gpui_kit::test]
    fn the_slowest_shard_opens_with_its_hottest_node_selected(cx: &mut gpui_kit::TestAppContext) {
        let view = cx.new(|cx| ProfileView::new(report(), cx));
        view.read_with(cx, |view, cx| {
            assert_eq!(view.shard, 0);
            assert_eq!(view.report.shards[0].id, "[n][a][1]", "slowest first");
            assert_eq!(view.selected.as_deref(), Some("0"));
            assert_eq!(
                view.selected_node().map(|n| n.kind.as_str()),
                Some("MatchAll")
            );
            assert_eq!(view.shards.read(cx).selected_index(), Some(0));
        });
    }

    #[gpui_kit::test]
    fn picking_a_shard_or_section_rebuilds_the_tree(cx: &mut gpui_kit::TestAppContext) {
        let view = cx.new(|cx| ProfileView::new(report(), cx));
        view.update(cx, |view, cx| view.select_shard(1, cx));
        view.read_with(cx, |view, cx| {
            assert_eq!(view.shard, 1);
            assert_eq!(view.selected_node().map(|n| n.kind.as_str()), Some("Bool"));
            assert_eq!(view.shards.read(cx).selected_index(), Some(1));
        });
        view.update(cx, |view, cx| view.select_section(Section::Collectors, cx));
        view.read_with(cx, |view, _| {
            assert_eq!(view.section, Section::Collectors);
            assert_eq!(
                view.selected_node().map(|n| n.kind.as_str()),
                Some("TopDocs")
            );
        });
        // The first shard has no collectors, so the view falls back to Query rather than showing
        // an empty tree under a tab that no longer exists.
        view.update(cx, |view, cx| view.select_shard(0, cx));
        view.read_with(cx, |view, _| assert_eq!(view.section, Section::Query));
        view.update(cx, |view, cx| view.select_shard(9, cx));
        view.read_with(cx, |view, _| {
            assert_eq!(view.shard, 0, "out of range is ignored")
        });
    }

    /// The detail panel folds to the right and comes back from its edge, with the buttons the
    /// user would press; a choice made there outlasts the window width.
    #[gpui_kit::test]
    fn the_detail_panel_collapses_to_the_right_and_back(cx: &mut gpui_kit::TestAppContext) {
        use crate::test_support::WaitForWindow as _;
        use gpui_kit::test::TestWindowExt as _;
        cx.update(gpui_kit::init);
        let view = cx
            .update(|cx| {
                gpui_kit::open_window(Default::default(), cx, |_, cx| {
                    cx.new(|cx| ProfileView::new(report(), cx))
                })
            })
            .wait(cx);
        let (window, view) = view;
        let render = |cx: &mut gpui_kit::TestAppContext| {
            cx.update_window(window, |_, window, cx| window.render_frame(cx))
                .unwrap();
        };
        render(cx);
        cx.update_window(window, |_, window, _| {
            assert!(window.try_find("profile-detail-collapse").is_some());
            assert!(window.try_find("profile-detail-expand").is_none());
        })
        .unwrap();
        cx.update_window(window, |_, window, cx| {
            window.click("profile-detail-collapse", cx)
        })
        .unwrap();
        render(cx);
        cx.update_window(window, |_, window, _| {
            assert!(window.try_find("profile-detail-collapse").is_none());
            assert!(window.try_find("profile-detail-expand").is_some());
        })
        .unwrap();
        view.read_with(cx, |view, _| assert_eq!(view.detail_open, Some(false)));
        cx.update_window(window, |_, window, cx| {
            window.click("profile-detail-expand", cx)
        })
        .unwrap();
        render(cx);
        cx.update_window(window, |_, window, _| {
            assert!(window.try_find("profile-detail-collapse").is_some());
        })
        .unwrap();
    }

    /// The standing caveat is behind a help button rather than a line of the view, and opening
    /// it works.
    #[gpui_kit::test]
    fn the_overhead_notice_is_behind_a_help_button(cx: &mut gpui_kit::TestAppContext) {
        use crate::test_support::WaitForWindow as _;
        use gpui_kit::test::TestWindowExt as _;
        cx.update(gpui_kit::init);
        let (window, view) = cx
            .update(|cx| {
                gpui_kit::open_window(Default::default(), cx, |_, cx| {
                    cx.new(|cx| ProfileView::new(report(), cx))
                })
            })
            .wait(cx);
        cx.update_window(window, |_, window, cx| window.render_frame(cx))
            .unwrap();
        cx.update_window(window, |_, window, _| {
            assert!(window.try_find("profile-help-button").is_some());
        })
        .unwrap();
        // A complete response has nothing to warn about, so no warning line takes room.
        view.read_with(cx, |view, cx| {
            assert!(view.report.has_timings() && view.report.untimed_nodes() == 0);
            assert!(view.render_notice(cx).is_none());
        });
        cx.update_window(window, |_, window, cx| {
            window.click("profile-help-button", cx);
            window.render_frame(cx);
        })
        .unwrap();
    }
}
