//! The Aggregations view of a search response: each aggregation as a card with a chart.
//!
//! Single-value metrics are figures; bucket aggregations are charts. A ranking (`terms`) opens as
//! horizontal bars, a time series (`date_histogram`) as an area, a scale (`histogram`) as columns;
//! the switch on the card changes the shape, and, when the buckets hold metric sub-aggregations,
//! what the chart measures. Selecting a bucket opens the sub-aggregations inside it as cards of
//! their own, so a response nested three levels deep is read one level at a time.

use std::collections::HashMap;
use std::sync::Arc;

use es_client::aggs::{Agg, AggBody, Bucket, Buckets, Order, metric_names};
use gpui_kit::assets::IconName;
use gpui_kit::component::chart::{AreaChart, BarChart, PieChart};
use gpui_kit::component::plot::shape::BarAlignment;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    TestSupportExt as _, Window, div, linear_color_stop, linear_gradient, px, relative, rems,
};
use rust_i18n::t;

/// Buckets of a ranking a chart draws. A terms aggregation is already the top of the ranking,
/// and thirty bars is as many as a card's height can label.
const MAX_RANKED: usize = 30;
/// Points of a time series or a scale. Beyond this a line is no more readable and the redraw is
/// slower.
const MAX_SERIES: usize = 500;
/// Slices a pie keeps before the rest is folded into one.
const MAX_SLICES: usize = 12;
/// Rows of the bucket list before "show all".
const ROWS_SHOWN: usize = 8;
/// Palette slots (`appearance::chart_tone`) the cards cycle through.
const TONES: usize = 7;

/// The shape a bucket aggregation is drawn in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    Bar,
    Line,
    Pie,
}

impl Shape {
    const ALL: [Shape; 3] = [Shape::Bar, Shape::Line, Shape::Pie];

    fn icon(self) -> IconName {
        match self {
            Shape::Bar => IconName::ChartColumn,
            Shape::Line => IconName::ChartLine,
            Shape::Pie => IconName::ChartPie,
        }
    }

    fn label(self) -> String {
        match self {
            Shape::Bar => t!("app.aggs.chart_bar").to_string(),
            Shape::Line => t!("app.aggs.chart_line").to_string(),
            Shape::Pie => t!("app.aggs.chart_pie").to_string(),
        }
    }
}

/// What the user changed on one card. A card nobody touched has none of it, so it follows the
/// defaults.
#[derive(Clone, Default)]
struct Card {
    shape: Option<Shape>,
    /// The sub-aggregation the chart measures; the document count when `None`.
    measure: Option<String>,
    /// The bucket whose sub-aggregations are open below the list.
    selected: Option<usize>,
    all_rows: bool,
}

/// One bar, point or slice.
#[derive(Clone, Debug, PartialEq)]
struct Point {
    key: String,
    value: f64,
    /// Slice colour; unused by the other shapes.
    color: Hsla,
}

pub struct AggsView {
    aggs: Arc<Vec<Agg>>,
    /// Card state by path: `name` for a top-level aggregation, `name/3/sub` for the aggregation
    /// `sub` inside the fourth bucket of `name`.
    cards: HashMap<String, Card>,
}

impl AggsView {
    pub fn new(aggs: Vec<Agg>) -> Self {
        Self {
            aggs: Arc::new(aggs),
            cards: HashMap::new(),
        }
    }

    fn edit(&mut self, path: &str, cx: &mut Context<Self>, change: impl FnOnce(&mut Card)) {
        change(self.cards.entry(path.to_string()).or_default());
        cx.notify();
    }

    /// Picks a shape for a card, as its switch does.
    #[cfg(test)]
    pub(crate) fn pick_shape(&mut self, path: &str, shape: &str, cx: &mut Context<Self>) {
        let shape = Shape::ALL.into_iter().find(|s| s.label() == shape);
        self.edit(path, cx, |card| card.shape = shape);
    }

    /// The aggregations of one level: the figures first, in a wrapping row, then the charts.
    fn render_level(
        &self,
        aggs: &[Agg],
        prefix: &str,
        depth: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut figures = Vec::new();
        let mut cards = Vec::new();
        for (ix, agg) in aggs.iter().enumerate() {
            let path = if prefix.is_empty() {
                agg.name.clone()
            } else {
                format!("{prefix}/{}", agg.name)
            };
            match &agg.body {
                AggBody::Value { .. } | AggBody::Values(_) => {
                    figures.push(self.render_figure(agg, &path, cx));
                }
                AggBody::Buckets(buckets) => {
                    cards.push(self.render_buckets(agg, buckets, &path, depth + ix, cx));
                }
                AggBody::Single { doc_count, subs } => {
                    cards.push(self.render_single(agg, *doc_count, subs, &path, depth, cx));
                }
            }
        }
        div()
            .flex()
            .flex_col()
            .gap_3()
            .when(!figures.is_empty(), |level| {
                level.child(div().flex().flex_wrap().gap_3().children(figures))
            })
            .children(cards)
            .into_any_element()
    }

    /// A metric as a tile: the name small, the figure large. A metric with several numbers
    /// (`stats`, `percentiles`) lists them under the name.
    fn render_figure(&self, agg: &Agg, path: &str, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (muted, border, panel) = (theme.muted_foreground, theme.border, theme.background);
        let mono = theme.mono_font_family.clone();
        let body = match &agg.body {
            AggBody::Value { value, text } => {
                let figure = text
                    .clone()
                    .or_else(|| value.map(format_number))
                    .unwrap_or_else(|| "—".to_string());
                div()
                    .font_family(mono.clone())
                    .text_xl()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(SharedString::from(figure))
                    .into_any_element()
            }
            AggBody::Values(values) => div()
                .flex()
                .flex_col()
                .gap_0p5()
                .children(values.iter().map(|(name, value)| {
                    div()
                        .flex()
                        .justify_between()
                        .gap_4()
                        .text_xs()
                        .child(
                            div()
                                .text_color(muted)
                                .child(SharedString::from(name.clone())),
                        )
                        .child(
                            div()
                                .font_family(mono.clone())
                                .child(SharedString::from(format_number(*value))),
                        )
                }))
                .into_any_element(),
            _ => div().into_any_element(),
        };
        div()
            .id(format!("agg-figure-{path}"))
            .test_support()
            .flex()
            .flex_col()
            .gap_1()
            .min_w(rems(9.))
            .p_3()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(border)
            .bg(panel)
            .child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child(SharedString::from(title_of(agg))),
            )
            .child(body)
            .into_any_element()
    }

    /// `filter`, `nested` and the like: one bucket, drawn as a card around what is inside it.
    fn render_single(
        &self,
        agg: &Agg,
        doc_count: u64,
        subs: &[Agg],
        path: &str,
        depth: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let docs = t!("app.aggs.docs", count = format_number(doc_count as f64)).to_string();
        let inner = self.render_level(subs, path, depth + 1, cx);
        self.shell(
            path,
            title_of(agg),
            Some(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child(docs)
                    .into_any_element(),
            ),
            inner,
            cx,
        )
    }

    /// The frame every card shares: a header with the name and the controls, then the body.
    fn shell(
        &self,
        path: &str,
        title: String,
        controls: Option<AnyElement>,
        body: AnyElement,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let (muted, border, panel) = (theme.muted_foreground, theme.border, theme.background);
        div()
            .id(format!("agg-card-{path}"))
            .test_support()
            .flex()
            .flex_col()
            .gap_3()
            .p_3()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(border)
            .bg(panel)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(muted.opacity(1.0))
                            .child(SharedString::from(title)),
                    )
                    .children(controls),
            )
            .child(body)
            .into_any_element()
    }

    fn render_buckets(
        &self,
        agg: &Agg,
        buckets: &Buckets,
        path: &str,
        tone_ix: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let state = self.cards.get(path).cloned().unwrap_or_default();
        let shape = state.shape.unwrap_or(default_shape(buckets.order));
        let names = metric_names(buckets);
        let measure = state.measure.clone().filter(|m| names.contains(m));
        let theme = cx.theme();
        let (muted, border, mono) = (
            theme.muted_foreground,
            theme.border,
            theme.mono_font_family.clone(),
        );
        let dark = theme.is_dark();
        let tone = crate::appearance::chart_tone(tone_ix % TONES, dark);

        let all = series(buckets, measure.as_deref());
        let cap = match buckets.order {
            Order::Ranked => MAX_RANKED,
            _ => MAX_SERIES,
        };
        let drawn: Vec<Point> = all.iter().take(cap).cloned().collect();
        let by_count = measure.is_none();
        let total: f64 = all.iter().map(|p| p.value).sum::<f64>() + buckets.other as f64;

        // Switch of shape, and of measure when the buckets have metrics to measure by.
        let shapes = TabBar::new(SharedString::from(format!("agg-shape-{path}")))
            .segmented()
            .small()
            .selected_index(
                Shape::ALL
                    .iter()
                    .position(|s| *s == shape)
                    .unwrap_or_default(),
            )
            .on_click({
                let path = path.to_string();
                cx.listener(move |this, ix: &usize, _, cx| {
                    if let Some(shape) = Shape::ALL.get(*ix) {
                        let shape = *shape;
                        this.edit(&path, cx, |card| card.shape = Some(shape));
                    }
                })
            })
            .children(Shape::ALL.iter().map(|s| {
                Tab::new()
                    .icon(Icon::new(s.icon()).xsmall())
                    .aria_label(s.label())
            }));
        let measures = (!names.is_empty()).then(|| {
            let mut labels = vec![t!("app.aggs.measure_count").to_string()];
            labels.extend(names.iter().cloned());
            let selected = measure
                .as_ref()
                .and_then(|m| names.iter().position(|n| n == m))
                .map_or(0, |ix| ix + 1);
            let choices = names.clone();
            TabBar::new(SharedString::from(format!("agg-measure-{path}")))
                .segmented()
                .small()
                .selected_index(selected)
                .on_click({
                    let path = path.to_string();
                    cx.listener(move |this, ix: &usize, _, cx| {
                        let pick = ix.checked_sub(1).and_then(|i| choices.get(i)).cloned();
                        this.edit(&path, cx, |card| card.measure = pick);
                    })
                })
                .children(
                    labels
                        .into_iter()
                        .map(|l| Tab::new().label(SharedString::from(l))),
                )
        });
        let controls = div()
            .flex()
            .items_center()
            .gap_2()
            .children(measures)
            .child(shapes)
            .into_any_element();

        // The chart.
        let n = drawn.len();
        let plot = match shape {
            Shape::Bar => self.bar_plot(&drawn, buckets.order, tone, by_count, path),
            Shape::Line => self.line_plot(&drawn, tone, by_count, path),
            Shape::Pie => self.pie_plot(&drawn, buckets.other, by_count, path, dark, cx),
        };
        let horizontal = shape == Shape::Bar && buckets.order == Order::Ranked;
        let height = if horizontal {
            rems((n as f32 * 1.7 + 2.5).clamp(9., 40.))
        } else {
            rems(14.)
        };
        let chart = div()
            .id(format!("agg-chart-{path}"))
            .test_support()
            .h(height)
            .min_w_0()
            .child(plot);

        // The list under the chart: the numbers the chart shows, and the way into a bucket.
        let slices = if shape == Shape::Pie {
            pie_slices(&drawn, buckets.other, by_count, dark)
        } else {
            drawn.clone()
        };
        let peak = slices.iter().map(|p| p.value).fold(0., f64::max);
        let shown_rows = if state.all_rows {
            slices.len()
        } else {
            ROWS_SHOWN
        };
        let rows: Vec<AnyElement> = slices
            .iter()
            .take(shown_rows)
            .enumerate()
            .map(|(ix, point)| {
                let bucket = buckets.buckets.get(ix).filter(|_| ix < drawn.len());
                let nested = bucket.is_some_and(|b| b.subs.iter().any(|a| !is_metric(a)));
                let open = state.selected == Some(ix);
                let share = if peak > 0. {
                    (point.value / peak) as f32
                } else {
                    0.
                };
                let swatch = if shape == Shape::Pie {
                    point.color
                } else {
                    tone
                };
                let percent =
                    (by_count && total > 0.).then(|| format!("{:.1}%", point.value / total * 100.));
                let path = path.to_string();
                div()
                    .id(format!("agg-row-{path}-{ix}"))
                    .test_support()
                    .relative()
                    .flex()
                    .items_center()
                    .gap_2()
                    .h(rems(1.75))
                    .px_2()
                    .rounded_md()
                    .text_xs()
                    .when(nested, |row| row.cursor_pointer())
                    .when(open, |row| row.bg(swatch.opacity(0.10)))
                    .child(
                        div()
                            .absolute()
                            .left_0()
                            .top_0()
                            .bottom_0()
                            .w(relative(share))
                            .rounded_md()
                            .bg(swatch.opacity(0.14)),
                    )
                    .child(div().flex_none().size_2().rounded_full().bg(swatch))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(SharedString::from(point.key.clone())),
                    )
                    .child(
                        div()
                            .flex_none()
                            .font_family(mono.clone())
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(SharedString::from(format_number(point.value))),
                    )
                    .child(
                        div()
                            .flex_none()
                            .w(rems(3.5))
                            .text_right()
                            .text_color(muted)
                            .children(percent.map(SharedString::from)),
                    )
                    .child(div().flex_none().w(rems(1.)).children(nested.then(|| {
                        Icon::new(if open {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .xsmall()
                        .text_color(muted)
                    })))
                    .when(nested, |row| {
                        row.on_click(cx.listener(move |this, _, _, cx| {
                            this.edit(&path, cx, |card| {
                                card.selected = if card.selected == Some(ix) {
                                    None
                                } else {
                                    Some(ix)
                                };
                            });
                        }))
                    })
                    .into_any_element()
            })
            .collect();
        let more = slices.len().saturating_sub(ROWS_SHOWN);
        let toggle = (more > 0).then(|| {
            let label = if state.all_rows {
                t!("app.aggs.show_fewer").to_string()
            } else {
                t!("app.aggs.show_all", count = slices.len()).to_string()
            };
            let path = path.to_string();
            div()
                .id(format!("agg-rows-toggle-{path}"))
                .px_2()
                .py_1()
                .text_xs()
                .text_color(muted)
                .cursor_pointer()
                .hover(|style| style.text_color(cx.theme().foreground))
                .child(SharedString::from(label))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.edit(&path, cx, |card| card.all_rows = !card.all_rows)
                }))
        });
        let capped = (all.len() > drawn.len()).then(|| {
            div()
                .px_2()
                .text_xs()
                .text_color(muted)
                .child(SharedString::from(
                    t!("app.aggs.capped", shown = drawn.len(), count = all.len()).to_string(),
                ))
        });

        // What is inside the selected bucket.
        let inside = state
            .selected
            .and_then(|ix| buckets.buckets.get(ix).map(|b| (ix, b)))
            .filter(|(_, b)| !b.subs.is_empty())
            .map(|(ix, bucket)| {
                let prefix = format!("{path}/{ix}");
                let level = self.render_level(&bucket.subs, &prefix, tone_ix + 1, cx);
                div()
                    .id(format!("agg-inside-{path}"))
                    .test_support()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .ml_2()
                    .pl_3()
                    .border_l_2()
                    .border_color(tone)
                    .child(div().text_xs().text_color(muted).child(SharedString::from(
                        t!("app.aggs.in_bucket", key = bucket.key.clone()).to_string(),
                    )))
                    .child(level)
            });

        let body = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(chart)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .border_t_1()
                    .border_color(border)
                    .pt_2()
                    .children(rows)
                    .children(toggle)
                    .children(capped),
            )
            .children(inside)
            .into_any_element();
        self.shell(path, title_of(agg), Some(controls), body, cx)
    }

    fn bar_plot(
        &self,
        points: &[Point],
        order: Order,
        tone: Hsla,
        by_count: bool,
        path: &str,
    ) -> AnyElement {
        let horizontal = order == Order::Ranked;
        let step = (points.len() / 8).max(1);
        let chart = BarChart::new(points.to_vec())
            .id(format!("agg-bars-{path}"))
            .accessibility_label(format!("{path}: {} buckets", points.len()))
            .band(move |p: &Point| {
                if order == Order::Time {
                    short_time(&p.key)
                } else {
                    p.key.clone()
                }
            })
            .value(|p: &Point| p.value)
            .fill(move |_, _, _, _| tone)
            .tooltip_title(|p| SharedString::from(p.key.clone()))
            .tooltip_value(|_, v| SharedString::from(format_number(v)))
            .value_tick_format(|v| SharedString::from(compact(v)))
            .value_tick_count(4)
            .corner_radii(px(3.))
            .padding_inner(0.3)
            .grid_dashed(true)
            .appear_key((path.to_string(), by_count, points.len()));
        let chart = if horizontal {
            chart.alignment(BarAlignment::Left)
        } else {
            chart.tick_margin(step)
        };
        div().size_full().child(chart).into_any_element()
    }

    fn line_plot(&self, points: &[Point], tone: Hsla, by_count: bool, path: &str) -> AnyElement {
        let chart = AreaChart::new(points.to_vec())
            .id(format!("agg-line-{path}"))
            .accessibility_label(format!("{path}: {} points", points.len()))
            .interactive(true)
            .x(|p: &Point| short_time(&p.key))
            .y(|p: &Point| p.value)
            .tooltip_title(|p| SharedString::from(p.key.clone()))
            .tooltip_value(|_, _, v| SharedString::from(format_number(v)))
            .stroke(tone)
            .fill(linear_gradient(
                180.,
                linear_color_stop(tone.opacity(0.28), 0.0),
                linear_color_stop(tone.opacity(0.0), 1.0),
            ))
            .natural()
            .x_axis(true)
            .x_tick_count(5)
            .y_axis(true)
            .y_tick_format(|v| SharedString::from(compact(v)))
            .grid(true)
            .appear_key((path.to_string(), by_count, points.len()));
        div().size_full().child(chart).into_any_element()
    }

    fn pie_plot(
        &self,
        points: &[Point],
        other: u64,
        by_count: bool,
        path: &str,
        dark: bool,
        _cx: &mut Context<Self>,
    ) -> AnyElement {
        let slices = pie_slices(points, other, by_count, dark);
        let chart = PieChart::new(slices)
            .id(format!("agg-pie-{path}"))
            .accessibility_label(format!("{path}: {} slices", points.len()))
            .value(|s: &Point| s.value as f32)
            .color(|s: &Point| s.color)
            .tooltip_name(|s| SharedString::from(s.key.clone()))
            .tooltip_value(|_, v, share| {
                SharedString::from(format!("{} ({share:.1}%)", format_number(v as f64)))
            })
            .inner_radius_ratio(0.6)
            .outer_radius(96.)
            .pad_angle(0.02)
            .appear_key((path.to_string(), by_count, points.len()));
        div().size_full().child(chart).into_any_element()
    }
}

impl Render for AggsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let aggs = self.aggs.clone();
        let level = self.render_level(&aggs, "", 0, cx);
        // The id sits on a plain wrapper: the scrollbar wrapper does not keep its element's id.
        div().id("aggs-view").test_support().size_full().child(
            div()
                .size_full()
                .overflow_y_scrollbar()
                .child(div().p_3().child(level)),
        )
    }
}

/// A ranking reads best as bars to the side, a time series as an area, a scale as columns.
fn default_shape(order: Order) -> Shape {
    match order {
        Order::Time => Shape::Line,
        Order::Ranked | Order::Scale => Shape::Bar,
    }
}

/// A metric figure (`avg`, `stats`) as opposed to something with buckets in it.
fn is_metric(agg: &Agg) -> bool {
    matches!(agg.body, AggBody::Value { .. } | AggBody::Values(_))
}

/// The card title: the aggregation's name, with its type when the request had `typed_keys`.
fn title_of(agg: &Agg) -> String {
    match &agg.type_name {
        Some(ty) => format!("{} · {ty}", agg.name),
        None => agg.name.clone(),
    }
}

/// What a chart draws, one point per bucket: the document count, or the metric `measure` names.
/// A bucket that has no value for the metric counts as zero, which keeps the buckets aligned
/// with the list below the chart.
fn series(buckets: &Buckets, measure: Option<&str>) -> Vec<Point> {
    buckets
        .buckets
        .iter()
        .map(|b: &Bucket| Point {
            key: b.key.clone(),
            value: match measure {
                Some(name) => b.metric(name).unwrap_or(0.),
                None => b.doc_count as f64,
            },
            color: Hsla::default(),
        })
        .collect()
}

/// The slices of a pie: the first [`MAX_SLICES`] buckets, each in its own colour, and the rest
/// folded into one. The fold only makes sense for counts, which add up; for a metric the rest
/// is dropped.
fn pie_slices(points: &[Point], other: u64, by_count: bool, dark: bool) -> Vec<Point> {
    let mut slices: Vec<Point> = points
        .iter()
        .take(MAX_SLICES)
        .enumerate()
        .map(|(ix, p)| Point {
            color: crate::appearance::chart_tone(ix % TONES, dark),
            ..p.clone()
        })
        .collect();
    if by_count {
        let rest: f64 = points.iter().skip(MAX_SLICES).map(|p| p.value).sum::<f64>() + other as f64;
        if rest > 0. {
            slices.push(Point {
                key: t!("app.aggs.other").to_string(),
                value: rest,
                // Neutral, because the fold is not a bucket.
                color: Hsla {
                    h: 0.,
                    s: 0.,
                    l: if dark { 0.45 } else { 0.62 },
                    a: 1.,
                },
            });
        }
    }
    slices
}

/// A number as a person reads it: whole numbers with thousands separators, others to at most
/// three decimals with trailing zeros trimmed.
fn format_number(value: f64) -> String {
    if !value.is_finite() {
        return "—".to_string();
    }
    if value.fract() == 0. && value.abs() < 1e15 {
        let digits = format!("{}", value.abs() as u64);
        let mut out = String::new();
        for (ix, ch) in digits.chars().enumerate() {
            if ix > 0 && (digits.len() - ix) % 3 == 0 {
                out.push(',');
            }
            out.push(ch);
        }
        return if value < 0. { format!("-{out}") } else { out };
    }
    let text = format!("{value:.3}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    text.to_string()
}

/// A number for an axis tick, where there is room for a few characters: `1.2k`, `3M`.
fn compact(value: f64) -> String {
    let abs = value.abs();
    let (scaled, suffix) = if abs >= 1e12 {
        (value / 1e12, "T")
    } else if abs >= 1e9 {
        (value / 1e9, "B")
    } else if abs >= 1e6 {
        (value / 1e6, "M")
    } else if abs >= 1e3 {
        (value / 1e3, "k")
    } else {
        (value, "")
    };
    let text = format!("{scaled:.1}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    format!("{text}{suffix}")
}

/// An axis label for a date key: the date alone when the instant is midnight UTC, else the date
/// and the minute. Anything that is not an ISO timestamp is returned as it came.
fn short_time(key: &str) -> String {
    let bytes = key.as_bytes();
    let iso = key.len() >= 16 && bytes[4] == b'-' && bytes[7] == b'-' && bytes[10] == b'T';
    if !iso {
        return key.to_string();
    }
    if key[11..].starts_with("00:00:00") {
        key[..10].to_string()
    } else {
        format!("{} {}", &key[..10], &key[11..16])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_read_the_way_a_person_writes_them() {
        assert_eq!(format_number(1234567.0), "1,234,567");
        assert_eq!(format_number(-1500.0), "-1,500");
        assert_eq!(format_number(12.5), "12.5");
        assert_eq!(format_number(0.12345), "0.123");
        assert_eq!(format_number(f64::NAN), "—");
        assert_eq!(format_number(999.0), "999");
    }

    #[test]
    fn ticks_are_compact() {
        assert_eq!(compact(0.0), "0");
        assert_eq!(compact(1500.0), "1.5k");
        assert_eq!(compact(2_000_000.0), "2M");
        assert_eq!(compact(12.0), "12");
    }

    #[test]
    fn time_keys_drop_what_the_axis_has_no_room_for() {
        assert_eq!(short_time("2024-01-02T00:00:00.000Z"), "2024-01-02");
        assert_eq!(short_time("2024-01-02T13:30:00.000Z"), "2024-01-02 13:30");
        assert_eq!(short_time("2024-01-02"), "2024-01-02");
        assert_eq!(short_time("blue"), "blue");
    }

    #[test]
    fn the_default_shape_follows_the_keys() {
        assert_eq!(default_shape(Order::Time), Shape::Line);
        assert_eq!(default_shape(Order::Ranked), Shape::Bar);
        assert_eq!(default_shape(Order::Scale), Shape::Bar);
    }

    fn terms(counts: &[u64]) -> Buckets {
        Buckets {
            buckets: counts
                .iter()
                .enumerate()
                .map(|(ix, c)| Bucket {
                    key: format!("k{ix}"),
                    doc_count: *c,
                    subs: Vec::new(),
                })
                .collect(),
            order: Order::Ranked,
            other: 0,
        }
    }

    #[test]
    fn a_pie_folds_the_tail_into_one_slice_for_counts_only() {
        let b = terms(&[5; 15]);
        let points = series(&b, None);
        let folded = pie_slices(&points, 10, true, false);
        assert_eq!(folded.len(), MAX_SLICES + 1);
        assert_eq!(folded.last().map(|s| s.value), Some(3. * 5. + 10.));
        // A metric does not add up, so its tail is dropped rather than summed.
        assert_eq!(pie_slices(&points, 10, false, false).len(), MAX_SLICES);
    }
}
