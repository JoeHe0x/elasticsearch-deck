//! The Monitoring page: cluster health, the charts it feeds, and the node and index tables.
//!
//! Sampling is owned here rather than by [`crate::console::Console`] so the page can stop its
//! in-flight work and its clock in one place. A tick asks its endpoints in parallel, parses on the
//! background executor, and then applies each result independently. Cluster health and node stats
//! run at the fast pace; the heavier index stats and per-index health run every sixth tick. The
//! page is sampled while it is the current page, a cluster is connected, and sampling is not
//! paused; losing any of those drops the task, which cancels the HTTP call as well as the timer.
//! Window focus and minimizing do not stop it, so a backgrounded dashboard still fills the local
//! history.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use es_client::monitoring::{
    ClusterSample, HealthSample, HealthStatus, IndexHealth, IndexRate, IndexRow, NodeSample, Rates,
    ShardRow, ShardState, StatsSample, cluster_rejections, health_request, index_health_request,
    index_rates, max_cpu_percent, max_disk_used_percent, max_heap_used_percent, merge_indices,
    merge_shards, node_rates, nodes_request, parse_health, parse_index_health, parse_nodes_stats,
    parse_shard_health, parse_shard_stats, parse_stats, pool_rejections, rates,
    shard_health_request, shard_stats_request, stats_request,
};
use es_client::monitoring_alerts::{Alert, AlertConfig, AlertRule};
use es_client::monitoring_history::{HistoryPoint, connection_key, from_unix_millis, unix_millis};
use es_client::{Client, Request, Response};
use futures::StreamExt as _;
use gpui_kit::assets::IconName;
use gpui_kit::base::PresencePhase;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::chart::AreaChart;
use gpui_kit::component::dialog::AlertDialog;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::table::{Column, DataTable, TableDelegate, TableEvent, TableState};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Side, Sizable as _, WindowExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, App, AppContext as _, AsyncApp, ClipboardItem, Context, Entity, FontWeight, Hsla,
    InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Render, Role, SharedString,
    StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, WeakEntity, Window, div,
    linear_color_stop, linear_gradient, px, rems,
};
use rust_i18n::t;

use crate::dashboard_alerts::{self, AlertCenter};
use crate::dashboard_history::{self, Range as HistoryRange};
use crate::surface::Surfaces;

/// The default sampling pace. The cluster and node endpoints are cheap enough to poll this often
/// without turning the Monitoring page into a load generator.
const DEFAULT_INTERVAL: Duration = Duration::from_secs(5);
/// How often the age clock checks whether the header's relative ages changed.
const CLOCK_EVERY: Duration = Duration::from_secs(1);

/// The paces offered by the page header.
const INTERVALS: [u64; 4] = [2, 5, 10, 30];

/// The hard cap on the fast sample ring. Retention runs by age (see `push_sample`), so a slower
/// pace holds fewer samples; this only bounds memory if the clock stops advancing and the ages
/// never grow. It allows the widest window at the fastest pace plus a few spare points.
const MAX_SAMPLES: usize = 2_000;

/// The slow samples kept for an index detail page: an hour at the fastest slow pace, so the
/// widest overview window is full there too.
const MAX_INDEX_SAMPLES: usize = 300;

/// The number of indices whose rate history is retained. Rows are sorted by store size, so a
/// cluster with thousands of indices keeps the ones most likely to be opened; the open index is
/// always kept. At a few hundred points each this bounds the history to a few megabytes.
const MAX_TRACKED_INDICES: usize = 400;

/// How many fast ticks separate two slow ticks. Index stats and per-index health are much larger
/// responses than health and node stats, so they are polled a sixth as often: 30 seconds at the
/// default pace, 12 seconds at the fastest.
const SLOW_EVERY: u32 = 6;

/// The chart windows offered by the page. The sample ring covers the widest of them, so every
/// window fills once the page has sampled that long.
const WINDOWS: [u64; 5] = [60, 300, 900, 1_800, 3_600];

/// The widest window above; the sample ring must always cover it.
const WIDEST_WINDOW: Duration = Duration::from_secs(WINDOWS[WINDOWS.len() - 1]);

/// How far past the widest window the ring keeps its oldest point, so the first rate in the
/// window still has a predecessor at the slowest pace.
const SAMPLE_MARGIN: Duration = Duration::from_secs(30);

/// The default chart window.
const DEFAULT_WINDOW: Duration = Duration::from_secs(3_600);

/// The most points a live chart draws. A longer window aggregates more samples into each point
/// instead of drawing every sample: an hour is roughly one point per two minutes, while a
/// five-minute window is roughly one point per ten seconds. A short history keeps its samples
/// until it reaches this budget, so a freshly opened page does not hide its first points in one
/// bucket.
const MAX_LIVE_CHART_POINTS: usize = 30;

/// Below this window width the tables drop their secondary columns: the node table loses roles,
/// and the index table loses both shard counts. The remaining columns still fit, so neither table
/// needs horizontal scrolling for information that rarely decides anything on this page.
const COMPACT_WIDTH: Pixels = px(960.);

/// One point in a chart: the instant it was sampled and the metric's value then.
#[derive(Clone, Debug, PartialEq)]
struct ChartPoint {
    at: SystemTime,
    value: f64,
}

/// One slow sample of an index's rates. Only the values the detail charts draw are kept, so the
/// history does not retain a full [`IndexRow`] per index per tick.
#[derive(Clone, Debug, PartialEq)]
struct IndexPoint {
    at: SystemTime,
    indexing_per_sec: Option<f64>,
    search_per_sec: Option<f64>,
    indexing_latency_ms: Option<f64>,
    search_latency_ms: Option<f64>,
}

/// The series the metrics draw. Percentages are the worst node's value, because a single hot
/// node matters more than the cluster average; throughput is summed, because the charts answer
/// how much work the cluster did. Latency is the interval's total operation time over its total
/// operation count, so each operation weighs the same.
#[derive(Default)]
struct ChartSeries {
    cpu: Vec<ChartPoint>,
    heap: Vec<ChartPoint>,
    disk: Vec<ChartPoint>,
    indexing: Vec<ChartPoint>,
    search: Vec<ChartPoint>,
    indexing_latency: Vec<ChartPoint>,
    search_latency: Vec<ChartPoint>,
}

impl ChartSeries {
    fn aggregate(&mut self) {
        aggregate_live(&mut [
            (&mut self.cpu, Bucket::Max),
            (&mut self.heap, Bucket::Max),
            (&mut self.disk, Bucket::Max),
            (&mut self.indexing, Bucket::Mean),
            (&mut self.search, Bucket::Mean),
            (&mut self.indexing_latency, Bucket::Mean),
            (&mut self.search_latency, Bucket::Mean),
        ]);
    }
}

/// How a chart's values are written in its latest-value label, tooltip and axis.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Unit {
    Percent,
    PerSecond,
    Milliseconds,
}

impl Unit {
    fn value_text(self, value: f64) -> SharedString {
        let (number, unit) = self.figure(value);
        format!("{number}{unit}").into()
    }

    /// The number and unit separately, for the metrics band where the unit is smaller.
    fn figure(self, value: f64) -> (String, &'static str) {
        match self {
            Self::Percent => (format!("{value:.0}"), "%"),
            Self::PerSecond if value >= 1000.0 => (format!("{:.1}k", value / 1000.0), "/s"),
            Self::PerSecond if value < 10.0 => (format!("{value:.1}"), "/s"),
            Self::PerSecond => (format!("{value:.0}"), "/s"),
            Self::Milliseconds if value < 10.0 => (format!("{value:.1}"), " ms"),
            Self::Milliseconds => (format!("{value:.0}"), " ms"),
        }
    }

    /// The top of a chart whose scale is fixed by the metric rather than by the data.
    fn domain_max(self) -> Option<f64> {
        matches!(self, Self::Percent).then_some(100.0)
    }
}

/// The metrics the page draws. The variants own the labels so a chart cannot be added with a
/// title but no aggregation, or a rate rendered as a percentage.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ChartKind {
    Cpu,
    Heap,
    Disk,
    Indexing,
    Search,
    IndexingLatency,
    SearchLatency,
}

impl ChartKind {
    /// The metrics band: one card each, sharing the page's width.
    const VITALS: [Self; 5] = [
        Self::Cpu,
        Self::Heap,
        Self::Disk,
        Self::Indexing,
        Self::Search,
    ];

    /// The larger charts below the band, which keep axes.
    const LATENCY: [Self; 2] = [Self::IndexingLatency, Self::SearchLatency];

    fn title(self) -> String {
        match self {
            Self::Cpu => t!("app.monitoring.chart.cpu").to_string(),
            Self::Heap => t!("app.monitoring.chart.jvm_heap").to_string(),
            Self::Disk => t!("app.monitoring.chart.disk").to_string(),
            Self::Indexing => t!("app.monitoring.chart.indexing").to_string(),
            Self::Search => t!("app.monitoring.chart.search").to_string(),
            Self::IndexingLatency => t!("app.monitoring.chart.indexing_latency").to_string(),
            Self::SearchLatency => t!("app.monitoring.chart.search_latency").to_string(),
        }
    }

    fn aggregation(self) -> String {
        match self {
            Self::Cpu | Self::Heap | Self::Disk => {
                t!("app.monitoring.chart.aggregation_max_node").to_string()
            }
            Self::Indexing | Self::Search => t!("app.monitoring.chart.aggregation_sum").to_string(),
            Self::IndexingLatency | Self::SearchLatency => {
                t!("app.monitoring.chart.aggregation_avg").to_string()
            }
        }
    }

    fn unit(self) -> Unit {
        match self {
            Self::Cpu | Self::Heap | Self::Disk => Unit::Percent,
            Self::Indexing | Self::Search => Unit::PerSecond,
            Self::IndexingLatency | Self::SearchLatency => Unit::Milliseconds,
        }
    }

    fn slug(self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::Heap => "heap",
            Self::Disk => "disk",
            Self::Indexing => "indexing",
            Self::Search => "search",
            Self::IndexingLatency => "indexing-latency",
            Self::SearchLatency => "search-latency",
        }
    }

    /// This kind's slot in the chart palette (`crate::appearance::chart_tone`). Every kind has
    /// its own, so a rate and its latency never draw in the same colour.
    fn palette_index(self) -> usize {
        match self {
            Self::Cpu => 0,
            Self::Heap => 1,
            Self::Disk => 2,
            Self::Indexing => 3,
            Self::Search => 4,
            Self::IndexingLatency => 5,
            Self::SearchLatency => 6,
        }
    }

    fn heading(self) -> String {
        t!(
            "app.monitoring.chart.heading",
            title = self.title(),
            aggregation = self.aggregation()
        )
        .to_string()
    }

    fn points(self, series: &ChartSeries) -> &[ChartPoint] {
        match self {
            Self::Cpu => &series.cpu,
            Self::Heap => &series.heap,
            Self::Disk => &series.disk,
            Self::Indexing => &series.indexing,
            Self::Search => &series.search,
            Self::IndexingLatency => &series.indexing_latency,
            Self::SearchLatency => &series.search_latency,
        }
    }
}

/// The pair of charts the trends panel shows. One panel with a switch keeps both rate and
/// latency history reachable without stacking four charts on every page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ChartMode {
    #[default]
    Throughput,
    Latency,
}

/// One node as the table draws it. Rates and pressure ratios are absent when the node has no
/// earlier counter value, either because it joined recently or because only one node sample has
/// arrived.
#[derive(Clone, Debug, PartialEq)]
struct NodeRow {
    /// The node id; names are not guaranteed to be unique.
    id: String,
    name: SharedString,
    roles: SharedString,
    cpu: Option<f64>,
    load: Option<f64>,
    heap: Option<f64>,
    disk: Option<f64>,
    gc: Option<f64>,
    rejected: Option<f64>,
    indexing: Option<f64>,
    search: Option<f64>,
}

/// The node table's columns, in display order. Compact mode drops the metadata and the pressure
/// history, keeping the values a narrow window is most often opened for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NodeColumn {
    Name,
    Roles,
    Cpu,
    Load,
    Heap,
    Disk,
    Gc,
    Rejected,
    Indexing,
    Search,
}

impl NodeColumn {
    const ALL: [Self; 10] = [
        Self::Name,
        Self::Roles,
        Self::Cpu,
        Self::Load,
        Self::Heap,
        Self::Disk,
        Self::Gc,
        Self::Rejected,
        Self::Indexing,
        Self::Search,
    ];

    fn key(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Roles => "roles",
            Self::Cpu => "cpu",
            Self::Load => "load",
            Self::Heap => "heap",
            Self::Disk => "disk",
            Self::Gc => "gc",
            Self::Rejected => "rejected",
            Self::Indexing => "indexing",
            Self::Search => "search",
        }
    }

    fn title(self) -> String {
        match self {
            Self::Name => t!("app.monitoring.columns.node").to_string(),
            Self::Roles => t!("app.monitoring.columns.roles").to_string(),
            Self::Cpu => t!("app.monitoring.columns.cpu").to_string(),
            Self::Load => t!("app.monitoring.columns.load").to_string(),
            Self::Heap => t!("app.monitoring.columns.heap").to_string(),
            Self::Disk => t!("app.monitoring.columns.disk").to_string(),
            Self::Gc => t!("app.monitoring.columns.gc").to_string(),
            Self::Rejected => t!("app.monitoring.columns.rejected_rate").to_string(),
            Self::Indexing => t!("app.monitoring.columns.indexing_rate").to_string(),
            Self::Search => t!("app.monitoring.columns.search_rate").to_string(),
        }
    }

    /// Fixed widths keep the numeric columns on the same axis from row to row; they are table
    /// geometry rather than page layout, so they do not use the rem scale.
    fn width(self) -> Pixels {
        match self {
            Self::Name => px(200.),
            Self::Roles => px(150.),
            Self::Cpu | Self::Load | Self::Heap | Self::Disk => px(56.),
            Self::Gc => px(64.),
            Self::Rejected => px(72.),
            Self::Indexing | Self::Search => px(84.),
        }
    }

    fn is_numeric(self) -> bool {
        !matches!(self, Self::Name | Self::Roles)
    }

    fn text(self, row: &NodeRow) -> SharedString {
        match self {
            Self::Name => row.name.clone(),
            Self::Roles => row.roles.clone(),
            Self::Cpu => percent_text(row.cpu),
            Self::Load => load_text(row.load),
            Self::Heap => percent_text(row.heap),
            Self::Disk => percent_text(row.disk),
            Self::Gc => percent_text(row.gc),
            Self::Rejected => rate_text(row.rejected),
            Self::Indexing => rate_text(row.indexing),
            Self::Search => rate_text(row.search),
        }
    }
}

/// The delegate behind the node table. It owns no polling state: [`Monitoring`] hands it finished
/// rows after each tick, so rendering never recomputes rates or re-parses a response.
struct NodeTable {
    columns: Vec<NodeColumn>,
    rows: Vec<NodeRow>,
    empty: SharedString,
}

impl NodeTable {
    fn new(compact: bool, empty: SharedString) -> Self {
        Self {
            columns: node_columns(compact),
            rows: Vec::new(),
            empty,
        }
    }

    fn set_rows(&mut self, rows: Vec<NodeRow>, empty: SharedString) {
        self.rows = rows;
        self.empty = empty;
    }

    fn set_empty(&mut self, empty: SharedString) {
        self.empty = empty;
    }

    /// Switches the columns for a narrow window. Returns whether anything changed, so the caller
    /// refreshes only then: a refresh rebuilds the table's column layout.
    fn set_compact(&mut self, compact: bool) -> bool {
        let columns = node_columns(compact);
        if self.columns == columns {
            return false;
        }
        self.columns = columns;
        true
    }
}

fn node_columns(compact: bool) -> Vec<NodeColumn> {
    NodeColumn::ALL
        .into_iter()
        .filter(|column| {
            !(compact
                && matches!(
                    column,
                    NodeColumn::Roles | NodeColumn::Gc | NodeColumn::Rejected
                ))
        })
        .collect()
}

impl TableDelegate for NodeTable {
    fn columns_count(&self, _: &App) -> usize {
        self.columns.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rows.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        let column = self.columns[col_ix];
        let base = Column::new(column.key(), column.title())
            .width(column.width())
            .resizable(false)
            .movable(false);
        if column.is_numeric() {
            base.text_right()
        } else {
            base
        }
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let column = self.columns[col_ix];
        let text = column.text(&self.rows[row_ix]);
        // Names and roles are the only columns wide enough to lose text to ellipsis. Offer the
        // whole value on hover where it may have been cut.
        let cut = matches!(column, NodeColumn::Name | NodeColumn::Roles)
            && text.chars().count() as f32 * 8.0 > f32::from(column.width());
        let tip = cut.then(|| text.clone());
        let cell = div()
            .id(("node-cell", row_ix * 16 + col_ix))
            .w_full()
            .min_w_0()
            .overflow_hidden()
            .text_ellipsis()
            .whitespace_nowrap()
            .when(column == NodeColumn::Roles, |cell| {
                cell.text_color(cx.theme().muted_foreground)
            })
            .child(text);
        cell.when_some(tip, |cell, tip| {
            cell.tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
        })
    }

    fn cell_label(&self, row_ix: usize, col_ix: usize, _: &App) -> Option<SharedString> {
        let row = self.rows.get(row_ix)?;
        Some(self.columns.get(col_ix)?.text(row))
    }

    fn cell_text(&self, row_ix: usize, col_ix: usize, cx: &App) -> String {
        self.cell_label(row_ix, col_ix, cx)
            .map(|text| text.to_string())
            .unwrap_or_default()
    }

    fn render_empty(
        &mut self,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        div()
            .id("monitoring-nodes-empty")
            .aria_label(self.empty.clone())
            .test_support()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .text_color(cx.theme().muted_foreground)
            .child(self.empty.clone())
    }
}

fn percent_text(value: Option<f64>) -> SharedString {
    match value {
        Some(value) => format!("{value:.0}%").into(),
        None => "—".into(),
    }
}

/// A load average is a count of runnable tasks, not a percentage: it has no fixed top, and on a
/// multi-core node 4 is not "full". Two decimals, as `uptime` prints it.
fn load_text(value: Option<f64>) -> SharedString {
    match value {
        Some(value) => format!("{value:.2}").into(),
        None => "—".into(),
    }
}

fn rate_text(value: Option<f64>) -> SharedString {
    match value {
        Some(value) => Unit::PerSecond.value_text(value),
        None => "—".into(),
    }
}

/// The index table's columns, in display order. Compact mode drops the shard counts and keeps
/// name, health, docs, storage and both throughput columns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IndexColumn {
    Name,
    Health,
    Docs,
    Storage,
    Search,
    Indexing,
    Primaries,
    Replicas,
}

impl IndexColumn {
    const ALL: [Self; 8] = [
        Self::Name,
        Self::Health,
        Self::Docs,
        Self::Storage,
        Self::Search,
        Self::Indexing,
        Self::Primaries,
        Self::Replicas,
    ];

    fn key(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Health => "health",
            Self::Docs => "docs",
            Self::Storage => "storage",
            Self::Search => "search",
            Self::Indexing => "indexing",
            Self::Primaries => "primaries",
            Self::Replicas => "replicas",
        }
    }

    fn title(self) -> String {
        match self {
            Self::Name => t!("app.monitoring.columns.index").to_string(),
            Self::Health => t!("app.monitoring.columns.health").to_string(),
            Self::Docs => t!("app.monitoring.columns.docs").to_string(),
            Self::Storage => t!("app.monitoring.columns.storage").to_string(),
            Self::Search => t!("app.monitoring.columns.search_rate").to_string(),
            Self::Indexing => t!("app.monitoring.columns.indexing_rate").to_string(),
            Self::Primaries => t!("app.monitoring.columns.primary_shards").to_string(),
            Self::Replicas => t!("app.monitoring.columns.replica_shards").to_string(),
        }
    }

    /// Fixed widths keep the numeric columns aligned from row to row; these are table geometry
    /// rather than page layout, so they do not use the rem scale.
    fn width(self) -> Pixels {
        match self {
            Self::Name => px(220.),
            Self::Health => px(80.),
            Self::Docs | Self::Storage => px(96.),
            Self::Search | Self::Indexing => px(84.),
            Self::Primaries | Self::Replicas => px(96.),
        }
    }

    fn is_numeric(self) -> bool {
        !matches!(self, Self::Name | Self::Health)
    }

    fn text(self, row: &IndexRow) -> SharedString {
        match self {
            Self::Name => row.name.clone().into(),
            Self::Health => health_text(row.health).into(),
            Self::Docs => count_text(row.docs),
            Self::Storage => row
                .store_bytes
                .map(crate::targets::format_size)
                .unwrap_or_else(|| "—".to_string())
                .into(),
            Self::Search => rate_text(row.search_per_sec),
            Self::Indexing => rate_text(row.indexing_per_sec),
            Self::Primaries => shard_text(row.primary_shards),
            Self::Replicas => shard_text(row.replica_shards),
        }
    }
}

/// The delegate behind the index table. Like [`NodeTable`] it owns no polling state: the page
/// merges and filters the slow responses and hands it finished rows.
struct IndexTable {
    columns: Vec<IndexColumn>,
    rows: Vec<IndexRow>,
    empty: SharedString,
}

impl IndexTable {
    fn new(compact: bool, empty: SharedString) -> Self {
        Self {
            columns: index_columns(compact),
            rows: Vec::new(),
            empty,
        }
    }

    fn set_rows(&mut self, rows: Vec<IndexRow>, empty: SharedString) {
        self.rows = rows;
        self.empty = empty;
    }

    /// Switches the columns for a narrow window. Returns whether anything changed, so the caller
    /// refreshes only then: a refresh rebuilds the table's column layout.
    fn set_compact(&mut self, compact: bool) -> bool {
        let columns = index_columns(compact);
        if self.columns == columns {
            return false;
        }
        self.columns = columns;
        true
    }
}

fn index_columns(compact: bool) -> Vec<IndexColumn> {
    IndexColumn::ALL
        .into_iter()
        .filter(|column| {
            !(compact && matches!(column, IndexColumn::Primaries | IndexColumn::Replicas))
        })
        .collect()
}

impl TableDelegate for IndexTable {
    fn columns_count(&self, _: &App) -> usize {
        self.columns.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rows.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        let column = self.columns[col_ix];
        let base = Column::new(column.key(), column.title())
            .width(column.width())
            .resizable(false)
            .movable(false);
        if column.is_numeric() {
            base.text_right()
        } else {
            base
        }
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let column = self.columns[col_ix];
        let row = &self.rows[row_ix];
        let text = column.text(row);
        let color = match column {
            IndexColumn::Health => Some(match row.health {
                HealthStatus::Green => cx.theme().success,
                HealthStatus::Yellow => cx.theme().warning,
                HealthStatus::Red => cx.theme().danger,
                HealthStatus::Unknown => cx.theme().muted_foreground,
            }),
            _ => None,
        };
        // The name is the only column wide enough to lose text to ellipsis; reading the full name
        // on hover also helps before a filter narrows the table to it.
        let cut = column == IndexColumn::Name
            && text.chars().count() as f32 * 8.0 > f32::from(column.width());
        let tip = cut.then(|| text.clone());
        let cell = div()
            .id(("index-cell", row_ix * 16 + col_ix))
            .w_full()
            .min_w_0()
            .overflow_hidden()
            .text_ellipsis()
            .whitespace_nowrap()
            .when_some(color, |cell, color| cell.text_color(color))
            .child(text);
        cell.when_some(tip, |cell, tip| {
            cell.tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
        })
    }

    fn cell_label(&self, row_ix: usize, col_ix: usize, _: &App) -> Option<SharedString> {
        let row = self.rows.get(row_ix)?;
        Some(self.columns.get(col_ix)?.text(row))
    }

    fn cell_text(&self, row_ix: usize, col_ix: usize, cx: &App) -> String {
        self.cell_label(row_ix, col_ix, cx)
            .map(|text| text.to_string())
            .unwrap_or_default()
    }

    fn render_empty(
        &mut self,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        div()
            .id("monitoring-indices-empty")
            .aria_label(self.empty.clone())
            .test_support()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .text_color(cx.theme().muted_foreground)
            .child(self.empty.clone())
    }
}

/// Which row a detail page was opened for. The id or name is kept rather than the row itself, so
/// the page keeps showing the current sample instead of the values it had when it opened.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Detail {
    Node(String),
    Index(String),
}

impl NodeTable {
    fn row(&self, row_ix: usize) -> Option<&NodeRow> {
        self.rows.get(row_ix)
    }
}

impl IndexTable {
    fn row(&self, row_ix: usize) -> Option<&IndexRow> {
        self.rows.get(row_ix)
    }
}

/// The index detail's shard table. One row is one shard copy; unassigned copies have no node,
/// documents or store size.
struct ShardTable {
    rows: Vec<ShardRow>,
    empty: SharedString,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShardColumn {
    Shard,
    Kind,
    State,
    Node,
    Docs,
    Store,
}

impl ShardColumn {
    const ALL: [Self; 6] = [
        Self::Shard,
        Self::Kind,
        Self::State,
        Self::Node,
        Self::Docs,
        Self::Store,
    ];

    fn key(self) -> &'static str {
        match self {
            Self::Shard => "shard",
            Self::Kind => "kind",
            Self::State => "state",
            Self::Node => "node",
            Self::Docs => "docs",
            Self::Store => "store",
        }
    }

    fn title(self) -> String {
        match self {
            Self::Shard => t!("app.monitoring.columns.shard").to_string(),
            Self::Kind => t!("app.monitoring.columns.copy").to_string(),
            Self::State => t!("app.monitoring.columns.state").to_string(),
            Self::Node => t!("app.monitoring.columns.node").to_string(),
            Self::Docs => t!("app.monitoring.columns.docs").to_string(),
            Self::Store => t!("app.monitoring.columns.storage").to_string(),
        }
    }

    fn width(self) -> Pixels {
        match self {
            Self::Shard => px(64.),
            Self::Kind => px(80.),
            Self::State => px(100.),
            Self::Node => px(180.),
            Self::Docs | Self::Store => px(96.),
        }
    }

    fn is_numeric(self) -> bool {
        matches!(self, Self::Shard | Self::Docs | Self::Store)
    }

    fn text(self, row: &ShardRow) -> SharedString {
        match self {
            Self::Shard => row.shard.to_string().into(),
            Self::Kind => {
                if row.primary {
                    t!("app.monitoring.index.kind_primary").to_string().into()
                } else {
                    t!("app.monitoring.index.kind_replica").to_string().into()
                }
            }
            Self::State => shard_state_text(row.state).into(),
            Self::Node => row.node.clone().unwrap_or_else(|| "—".to_string()).into(),
            Self::Docs => count_text(row.docs),
            Self::Store => row
                .store_bytes
                .map(crate::targets::format_size)
                .unwrap_or_else(|| "—".to_string())
                .into(),
        }
    }
}

impl ShardTable {
    fn new(empty: SharedString) -> Self {
        Self {
            rows: Vec::new(),
            empty,
        }
    }

    fn set_rows(&mut self, rows: Vec<ShardRow>, empty: SharedString) {
        self.rows = rows;
        self.empty = empty;
    }
}

impl TableDelegate for ShardTable {
    fn columns_count(&self, _: &App) -> usize {
        ShardColumn::ALL.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rows.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        let column = ShardColumn::ALL[col_ix];
        let base = Column::new(column.key(), column.title())
            .width(column.width())
            .resizable(false)
            .movable(false);
        if column.is_numeric() {
            base.text_right()
        } else {
            base
        }
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let column = ShardColumn::ALL[col_ix];
        let row = &self.rows[row_ix];
        let text = column.text(row);
        let color = (column == ShardColumn::State).then(|| match row.state {
            ShardState::Unassigned => cx.theme().danger,
            ShardState::Initializing | ShardState::Relocating => cx.theme().warning,
            ShardState::Started | ShardState::Unknown => cx.theme().muted_foreground,
        });
        div()
            .id(("shard-cell", row_ix * 8 + col_ix))
            .w_full()
            .min_w_0()
            .overflow_hidden()
            .text_ellipsis()
            .whitespace_nowrap()
            .when_some(color, |cell, color| cell.text_color(color))
            .child(text)
    }

    fn cell_label(&self, row_ix: usize, col_ix: usize, _: &App) -> Option<SharedString> {
        let row = self.rows.get(row_ix)?;
        Some(ShardColumn::ALL.get(col_ix)?.text(row))
    }

    fn cell_text(&self, row_ix: usize, col_ix: usize, cx: &App) -> String {
        self.cell_label(row_ix, col_ix, cx)
            .map(|text| text.to_string())
            .unwrap_or_default()
    }

    fn render_empty(
        &mut self,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        div()
            .id("monitoring-shards-empty")
            .aria_label(self.empty.clone())
            .test_support()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .text_color(cx.theme().muted_foreground)
            .child(self.empty.clone())
    }
}

/// Shard states are Elasticsearch protocol values; they stay in English in every locale.
fn shard_state_text(state: ShardState) -> &'static str {
    match state {
        ShardState::Started => "Started",
        ShardState::Initializing => "Initializing",
        ShardState::Relocating => "Relocating",
        ShardState::Unassigned => "Unassigned",
        ShardState::Unknown => "Unknown",
    }
}

/// The localized name of a cluster health status. The wire values stay English in requests and
/// responses; only what the page displays is translated.
fn health_text(status: HealthStatus) -> String {
    match status {
        HealthStatus::Green => t!("app.health.green"),
        HealthStatus::Yellow => t!("app.health.yellow"),
        HealthStatus::Red => t!("app.health.red"),
        HealthStatus::Unknown => t!("app.health.unknown"),
    }
    .to_string()
}

fn shard_text(shards: Option<u32>) -> SharedString {
    match shards {
        Some(shards) => shards.to_string().into(),
        None => "—".into(),
    }
}

/// A document count with the largest unit that keeps the cell readable. Exact counts matter below
/// ten thousand; above that a rounded count is what a table row can use.
fn count_text(count: Option<u64>) -> SharedString {
    let Some(count) = count else {
        return "—".into();
    };
    match count {
        0..=9_999 => count.to_string().into(),
        10_000..=999_999 => format!("{:.1}k", count as f64 / 1_000.0).into(),
        1_000_000..=999_999_999 => format!("{:.1}M", count as f64 / 1_000_000.0).into(),
        _ => format!("{:.1}B", count as f64 / 1_000_000_000.0).into(),
    }
}

/// One card in a detail page's band. Built with [`stat_card`] for a plain total, or inline when
/// the card also draws a metric's history.
struct DetailMetric {
    id: String,
    label: SharedString,
    figure: String,
    suffix: &'static str,
    reading: SharedString,
    color: Hsla,
    meter: Option<gpui_kit::AnyElement>,
}

/// One larger chart on a detail page.
struct DetailChart<'a> {
    id: String,
    title: SharedString,
    points: &'a [ChartPoint],
    unit: Unit,
    color: Hsla,
    reading: SharedString,
    empty: SharedString,
}

/// The contents of one Trends card. Grouped because the card is built the same way on the
/// overview, both detail pages and the History view, and passing the pieces separately made the
/// builder easy to call with the wrong pairing of empty text and data.
struct TrendsPanel {
    slots: Vec<gpui_kit::AnyElement>,
    has_data: bool,
    empty: SharedString,
    switch: Option<gpui_kit::AnyElement>,
}

/// The active-shard cell's one line. States that are usually zero are shown only when they are
/// not, so a healthy index reads "1 total · 0 unassigned" instead of a row of zeros.
fn shard_reading(total: u32, initializing: u32, relocating: u32, unassigned: u32) -> SharedString {
    let mut reading = t!(
        "app.monitoring.index.shard_reading",
        total = total,
        unassigned = unassigned
    )
    .to_string();
    if initializing > 0 {
        reading.push_str(
            t!(
                "app.monitoring.index.shard_reading_initializing",
                count = initializing
            )
            .as_ref(),
        );
    }
    if relocating > 0 {
        reading.push_str(
            t!(
                "app.monitoring.index.shard_reading_relocating",
                count = relocating
            )
            .as_ref(),
        );
    }
    reading.into()
}

fn stat_card(
    id: &'static str,
    label: impl Into<SharedString>,
    figure: SharedString,
    reading: &str,
    color: Hsla,
) -> DetailMetric {
    DetailMetric {
        id: id.to_string(),
        label: label.into(),
        figure: figure.to_string(),
        suffix: "",
        reading: reading.to_string().into(),
        color,
        meter: None,
    }
}

/// The figure and its smaller unit for a metric, or a dash when the value is missing.
fn unit_figure(unit: Unit, value: Option<f64>) -> (String, &'static str) {
    value
        .filter(|value| value.is_finite())
        .map(|value| unit.figure(value))
        .unwrap_or_else(|| ("—".to_string(), ""))
}

/// Warning and danger take over a meter as pressure climbs; the base chart colour otherwise keeps
/// each card identifiable. The numeric value is always visible, so colour is not the only signal.
fn pressure_color(value: f64, theme: &gpui_kit::component::Theme, base: Hsla) -> Hsla {
    if value >= 90.0 {
        theme.danger
    } else if value >= 75.0 {
        theme.warning
    } else {
        base
    }
}

fn percent_meter(
    id: &'static str,
    label: &str,
    value: f64,
    base: Hsla,
    theme: &gpui_kit::component::Theme,
) -> gpui_kit::AnyElement {
    Progress::new(id)
        .xsmall()
        .value(value as f32)
        .color(pressure_color(value, theme, base))
        .accessibility_label(
            t!(
                "app.monitoring.chart.meter_label",
                label = label,
                value = format!("{value:.0}")
            )
            .to_string(),
        )
        .into_any_element()
}

fn rate_latency_reading(rate: Option<f64>, latency: Option<f64>) -> SharedString {
    t!(
        "app.monitoring.chart.rate_latency",
        rate = rate_text(rate),
        latency = millis_text(latency)
    )
    .to_string()
    .into()
}

fn ops_figure(value: Option<f64>) -> (String, &'static str) {
    match value.filter(|value| value.is_finite()) {
        Some(value) if value >= 1000.0 => (format!("{:.1}k", value / 1000.0), "op/s"),
        Some(value) => (format!("{value:.1}"), "op/s"),
        None => ("—".to_string(), ""),
    }
}

fn kilobytes_rate_text(value: Option<f64>) -> SharedString {
    match value.filter(|value| value.is_finite()) {
        Some(value) => format!("{value:.1} KB/s").into(),
        None => "—".into(),
    }
}

fn health_color(status: HealthStatus, theme: &gpui_kit::component::Theme) -> Hsla {
    match status {
        HealthStatus::Green => theme.success,
        HealthStatus::Yellow => theme.warning,
        HealthStatus::Red => theme.danger,
        HealthStatus::Unknown => theme.muted_foreground,
    }
}

/// The status chip shared by the index detail header. The status word is always shown; the tint
/// only reinforces it.
fn health_chip(status: HealthStatus, theme: &gpui_kit::component::Theme) -> gpui_kit::AnyElement {
    let color = health_color(status, theme);
    div()
        .id("monitoring-detail-health")
        .test_support()
        .px_2()
        .py_1()
        .rounded(theme.radius)
        .bg(color.opacity(0.16))
        .text_color(color)
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .child(health_text(status))
        .into_any_element()
}

/// One chip in a detail page's metadata row. Roles and ids are short labels, so they sit on
/// their own quiet surfaces instead of trailing the title as one comma-separated string.
fn meta_chip(
    label: impl Into<SharedString>,
    surfaces: Surfaces,
    theme: &gpui_kit::component::Theme,
) -> gpui_kit::AnyElement {
    div()
        .px_1p5()
        .py_0p5()
        .rounded(theme.radius)
        .bg(surfaces.inset)
        .text_xs()
        .text_color(theme.muted_foreground)
        .whitespace_nowrap()
        .child(label.into())
        .into_any_element()
}

/// The metadata row under a node's name: the id as a mono chip that copies itself, then one chip
/// per role. The id is what node-level APIs take, so it keeps the full token and a copy action
/// rather than being truncated behind the roles.
fn node_meta(
    id: &str,
    roles: &[String],
    surfaces: Surfaces,
    theme: &gpui_kit::component::Theme,
) -> Vec<gpui_kit::AnyElement> {
    let copy = id.to_owned();
    let id_chip = div()
        .id("monitoring-node-id")
        .test_support()
        .role(Role::Button)
        .aria_label(t!("app.monitoring.node.copy_id_label", id = id).to_string())
        .px_1p5()
        .py_0p5()
        .rounded(theme.radius)
        .bg(surfaces.inset)
        .font_family(theme.mono_font_family.clone())
        .text_xs()
        .text_color(theme.muted_foreground)
        .cursor_pointer()
        .hover(|hover| hover.bg(surfaces.elevated))
        .tooltip(|window, cx| {
            Tooltip::new(t!("app.monitoring.node.copy_id").to_string()).build(window, cx)
        })
        .on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(copy.clone())))
        .child(SharedString::from(id.to_owned()))
        .into_any_element();
    let mut meta = Vec::with_capacity(roles.len() + 1);
    meta.push(id_chip);
    meta.extend(roles.iter().map(|role| meta_chip(role, surfaces, theme)));
    meta
}

/// A one-line proportional bar. Segments keep their order and take width by count; an empty bar
/// shows only the track, so an index with no shards still has a visible geometry.
fn mix_bar(
    id: &'static str,
    parts: &[(u32, Hsla)],
    theme: &gpui_kit::component::Theme,
) -> gpui_kit::AnyElement {
    let total: u32 = parts.iter().map(|(count, _)| *count).sum();
    let mut bar = div()
        .id(id)
        .test_support()
        .h(px(8.))
        .w_full()
        .rounded_full()
        .overflow_hidden()
        .bg(theme.border);
    if total > 0 {
        bar = bar.children(
            parts
                .iter()
                .filter(|(count, _)| *count > 0)
                .map(|(count, color)| {
                    div()
                        .h_full()
                        .flex_grow(*count as f32)
                        .flex_basis(px(0.))
                        .bg(*color)
                }),
        );
    }
    bar.into_any_element()
}

/// A table viewport that fits its rows until the cap, where it scrolls instead of stretching the
/// page. The fixed 240pt viewport left one-node clusters looking at a mostly empty panel.
fn table_viewport_height(rows: usize) -> Pixels {
    const HEADER: f32 = 28.;
    const ROW: f32 = 30.;
    const SLACK: f32 = 12.;
    (HEADER + ROW * rows as f32 + SLACK).clamp(96., 240.).into()
}

fn bytes_text(value: Option<u64>) -> SharedString {
    value
        .map(crate::targets::format_size)
        .unwrap_or_else(|| "—".to_string())
        .into()
}

/// A cumulative millisecond duration in the largest unit that stays readable. GC and merge times
/// are lifetime totals, so seconds and minutes are common.
fn duration_text(value: Option<u64>) -> SharedString {
    let Some(ms) = value else {
        return "—".into();
    };
    match ms {
        0..=999 => format!("{ms} ms").into(),
        1_000..=59_999 => format!("{:.1} s", ms as f64 / 1_000.0).into(),
        60_000..=3_599_999 => format!("{:.1} min", ms as f64 / 60_000.0).into(),
        _ => format!("{:.1} h", ms as f64 / 3_600_000.0).into(),
    }
}

/// An interval latency in milliseconds. One decimal below 10 ms, whole milliseconds above it;
/// more digits than that are noise from a five-second sample.
fn millis_text(value: Option<f64>) -> SharedString {
    match value.filter(|value| value.is_finite()) {
        Some(value) if value < 10.0 => format!("{value:.1} ms").into(),
        Some(value) => format!("{value:.0} ms").into(),
        None => "—".into(),
    }
}

/// The rejections between two node responses. A node that appears in only one has no earlier
/// counter, so it contributes nothing instead of its whole lifetime total.
fn rejections_between(
    previous: &[NodeSample],
    current: &[NodeSample],
    span: Duration,
) -> Rejections {
    let before: HashMap<&str, &NodeSample> = previous.iter().map(|n| (n.id.as_str(), n)).collect();
    let pools = current
        .iter()
        .filter_map(|node| {
            let earlier = before.get(node.id.as_str())?;
            Some((node.id.clone(), pool_rejections(earlier, node)))
        })
        .collect();
    Rejections {
        span,
        pools,
        cluster: cluster_rejections(previous, current),
    }
}

/// A rejection count for a table cell. A count is written with a sign so it reads differently from
/// the cumulative column beside it, and zero stays plain; the colour only repeats what the text
/// says.
fn rejected_new_text(count: Option<u64>) -> SharedString {
    match count {
        Some(0) => "0".into(),
        Some(count) => format!("+{count}").into(),
        None => "—".into(),
    }
}

/// The "New" cell of a thread pool row: the header, or one pool's count since the previous sample.
enum PoolNew {
    Header,
    Cell {
        pool: SharedString,
        text: SharedString,
        color: Hsla,
        label: SharedString,
    },
}

fn thread_pool_row(
    name: SharedString,
    active: SharedString,
    queue: SharedString,
    rejected: SharedString,
    rejected_new: PoolNew,
    completed: SharedString,
    color: Hsla,
) -> gpui_kit::AnyElement {
    div()
        .flex()
        .items_center()
        .gap_2()
        .text_sm()
        .text_color(color)
        .child(
            div()
                .w(rems(9.))
                .min_w_0()
                .overflow_hidden()
                .text_ellipsis()
                .child(name),
        )
        .child(
            div()
                .w(rems(4.))
                .text_right()
                .whitespace_nowrap()
                .child(active),
        )
        .child(
            div()
                .w(rems(4.))
                .text_right()
                .whitespace_nowrap()
                .child(queue),
        )
        .child(
            div()
                .w(rems(4.5))
                .text_right()
                .whitespace_nowrap()
                .child(rejected),
        )
        .child(match rejected_new {
            PoolNew::Header => div()
                .w(rems(4.))
                .text_right()
                .whitespace_nowrap()
                .child(t!("app.monitoring.thread_pools.new").to_string())
                .into_any_element(),
            PoolNew::Cell {
                pool,
                text,
                color,
                label,
            } => div()
                .id(format!("monitoring-pool-{pool}-new"))
                .aria_label(label)
                .test_support()
                .w(rems(4.))
                .text_right()
                .whitespace_nowrap()
                .text_color(color)
                .child(text)
                .into_any_element(),
        })
        // "Completed" is wider than the other counters; without its own width it wraps to a
        // second line and the header row grows taller than the rows below it.
        .child(
            div()
                .w(rems(5.5))
                .text_right()
                .whitespace_nowrap()
                .child(completed),
        )
        .into_any_element()
}

/// Orders the index table by storage, largest first, as the design specifies. An index whose size
/// is unknown sorts last; names break ties so the order is stable between slow ticks.
fn sort_indices(rows: &mut [IndexRow]) {
    rows.sort_by(|a, b| {
        b.store_bytes
            .unwrap_or(0)
            .cmp(&a.store_bytes.unwrap_or(0))
            .then_with(|| a.name.cmp(&b.name))
    });
}

/// The rows the filter shows. Only already-fetched rows are searched; the filter never starts a
/// request.
fn filtered_indices(rows: &[IndexRow], query: &str) -> Vec<IndexRow> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return rows.to_vec();
    }
    rows.iter()
        .filter(|row| row.name.to_lowercase().contains(&query))
        .cloned()
        .collect()
}

/// A failed endpoint call. A forbidden response is permanent for this connection until the user
/// retries; a transient failure is retried on the next tick while the previous data stays visible.
#[derive(Clone, Debug, PartialEq, Eq)]
enum FetchFailure {
    Forbidden(SharedString),
    Transient(SharedString),
}

impl FetchFailure {
    fn is_forbidden(&self) -> bool {
        matches!(self, Self::Forbidden(_))
    }

    fn reason(&self) -> SharedString {
        match self {
            Self::Forbidden(reason) | Self::Transient(reason) => reason.clone(),
        }
    }
}

/// Tasks the thread pools turned away between the last two node samples. Counts rather than rates:
/// one rejection in five seconds is an event a reader wants to see, and "0.2/s" hides it.
struct Rejections {
    /// The time between the two samples, so the page can say what the counts cover. A resumed page
    /// compares against a sample from before the pause, and the label must not call that an
    /// interval.
    span: Duration,
    /// Every node's pools, keyed by node id.
    pools: HashMap<String, BTreeMap<String, u64>>,
    /// The cluster-wide sum, when any node reports thread pool counters.
    cluster: Option<u64>,
}

/// The last value and last failure of one endpoint. Data is kept when a later tick fails so a
/// momentary timeout does not blank the page; `last_success` is what tells the UI it is old.
struct Endpoint<T> {
    data: Option<T>,
    last_success: Option<SystemTime>,
    error: Option<FetchFailure>,
}

impl<T> Default for Endpoint<T> {
    fn default() -> Self {
        Self {
            data: None,
            last_success: None,
            error: None,
        }
    }
}

impl<T> Endpoint<T> {
    /// A forbidden endpoint is not polled again until the user retries; every other failure,
    /// including a malformed response, is worth another tick.
    fn requestable(&self) -> bool {
        !matches!(self.error, Some(FetchFailure::Forbidden(_)))
    }

    fn apply(&mut self, result: Result<T, FetchFailure>, at: SystemTime) {
        match result {
            Ok(value) => {
                self.data = Some(value);
                self.last_success = Some(at);
                self.error = None;
            }
            Err(error) => self.error = Some(error),
        }
    }
}

/// The results of one tick. `None` means the endpoint was not requested: either it is disabled
/// after a forbidden response, or its slower rhythm has not come round yet.
struct Fetched {
    health: Option<Result<HealthSample, FetchFailure>>,
    nodes: Option<Result<Vec<NodeSample>, FetchFailure>>,
    stats: Option<Result<StatsSample, FetchFailure>>,
    index_health: Option<Result<HashMap<String, IndexHealth>, FetchFailure>>,
    /// Whether this tick tried either slow endpoint, and so resets the slow clock.
    slow_attempted: bool,
}

/// Which endpoints one tick should call. Health and node stats run every tick; index stats and
/// per-index health only when the slow clock says so.
#[derive(Clone, Copy, Debug)]
struct Wants {
    health: bool,
    nodes: bool,
    stats: bool,
    index_health: bool,
}

/// The most points the History charts keep after downsampling. A week at the default pace is far
/// more than a chart can draw distinguishably; bucketing keeps the line readable and the redraw
/// cheap.
const MAX_HISTORY_CHART_POINTS: usize = 240;

/// The raw samples held for the open History view. Beyond this the oldest are dropped; reaching it
/// needs a 2-second interval across the full seven-day retention, which is already an unusual
/// setup.
const MAX_HISTORY_POINTS: usize = 200_000;

/// One file operation for the history writer. Sending commands through one task keeps a prune or
/// clear from rewriting the file underneath an append.
enum HistoryCommand {
    Append(Box<HistoryPoint>),
    Prune(Duration),
    Clear(String),
}

/// Owns the history file's writer task. `_task` is kept alive with the page; dropping it ends the
/// task and any commands still queued.
struct HistoryWriter {
    tx: futures::channel::mpsc::UnboundedSender<HistoryCommand>,
    _task: gpui_kit::Task<()>,
    error: Arc<Mutex<Option<SharedString>>>,
}

impl HistoryWriter {
    fn send(&self, command: HistoryCommand) {
        // A closed channel means the page is going away; losing the write is acceptable.
        let _ = self.tx.unbounded_send(command);
    }

    fn error(&self) -> Option<SharedString> {
        self.error.lock().ok().and_then(|error| error.clone())
    }
}

fn start_history_writer(path: PathBuf, cx: &mut Context<Monitoring>) -> HistoryWriter {
    let (tx, mut rx) = futures::channel::mpsc::unbounded();
    let error = Arc::new(Mutex::new(None));
    let seen = error.clone();
    let task = cx.background_spawn(async move {
        while let Some(command) = rx.next().await {
            let outcome = match command {
                HistoryCommand::Append(point) => {
                    es_client::monitoring_history::append(&path, &point)
                }
                HistoryCommand::Prune(retention) => {
                    let before = SystemTime::now()
                        .checked_sub(retention)
                        .unwrap_or(SystemTime::UNIX_EPOCH);
                    es_client::monitoring_history::prune(&path, before)
                }
                HistoryCommand::Clear(cluster) => {
                    es_client::monitoring_history::clear(&path, &cluster)
                }
            };
            if let Ok(mut slot) = seen.lock() {
                *slot = outcome
                    .err()
                    .map(|error| SharedString::from(error.to_string()));
            }
        }
    });
    HistoryWriter {
        tx,
        _task: task,
        error,
    }
}

/// The History view's state: settings, the samples loaded from disk, and the background work that
/// reads and writes them. The samples are kept as they were written; downsampling happens when the
/// charts are built.
struct HistoryState {
    paths: Option<dashboard_history::Paths>,
    config: dashboard_history::Config,
    writer: Option<HistoryWriter>,
    /// The key of the connection whose samples this view shows.
    cluster: Option<String>,
    points: Vec<HistoryPoint>,
    range: HistoryRange,
    mode: dashboard_history::Mode,
    loaded: bool,
    loading: bool,
    skipped: usize,
    /// Guards a late read from a previous range or connection from replacing fresher data.
    load_id: u64,
    load_task: Option<gpui_kit::Task<()>>,
    error: Option<SharedString>,
}

impl HistoryState {
    fn new(cx: &mut Context<Monitoring>) -> Self {
        let paths = dashboard_history::Paths::platform();
        let config = paths
            .as_ref()
            .map_or_else(dashboard_history::Config::default, |paths| {
                dashboard_history::Config::load(&paths.config)
            });
        let writer = paths
            .as_ref()
            .map(|paths| start_history_writer(paths.samples.clone(), cx));
        Self {
            paths,
            config,
            writer,
            cluster: None,
            points: Vec::new(),
            range: HistoryRange::default(),
            mode: dashboard_history::Mode::default(),
            loaded: false,
            loading: false,
            skipped: 0,
            load_id: 0,
            load_task: None,
            error: None,
        }
    }

    fn save_config(&self) {
        if let Some(paths) = &self.paths {
            let config = self.config;
            let path = paths.config.clone();
            // Small file; doing it inline keeps the change durable before the next sample.
            config.save(&path);
        }
    }

    fn prune(&self) {
        if let (Some(writer), true) = (&self.writer, self.config.enabled) {
            writer.send(HistoryCommand::Prune(self.config.retention()));
        }
    }

    fn writer_error(&self) -> Option<SharedString> {
        self.writer.as_ref().and_then(HistoryWriter::error)
    }

    fn reset(&mut self, cluster: Option<String>) {
        self.cluster = cluster;
        self.points.clear();
        self.loaded = false;
        self.loading = false;
        self.skipped = 0;
        self.load_id = self.load_id.wrapping_add(1);
        self.load_task = None;
        self.error = None;
    }
}

/// The Monitoring page state. It owns the sampling task, the last values from each endpoint, the
/// in-memory sample window and the index table's rows. Rendering reads only already-computed
/// values.
pub struct Monitoring {
    http: Option<Arc<Client>>,
    /// The connected connection's local name, the identity under which history is filed.
    connection: Option<String>,
    /// Whether Monitoring is the page on screen.
    active: bool,
    paused: bool,
    interval: Duration,
    /// How much of the sample buffer the charts show.
    window: Duration,
    /// Which pair of charts the trends panel shows.
    chart_mode: ChartMode,
    /// The polling task; replacing or dropping it cancels the timer and any request in flight.
    task: Option<gpui_kit::Task<()>>,
    /// Wakes the header's age text when it would read differently. Independent of `task`: a paused
    /// page and a request that never returns still grow older. Held only while the page is the
    /// visible one.
    clock: Option<gpui_kit::Task<()>>,
    /// The header's "Updated 12s ago". A view of its own so the clock redraws this text and not
    /// the page: a page-wide redraw every second also moved every chart's relative time labels.
    age: Entity<AgeStatus>,
    /// Whether a request is in flight right now, for the first-load indicator.
    in_flight: bool,
    health: Endpoint<HealthSample>,
    nodes: Endpoint<Vec<NodeSample>>,
    stats: Endpoint<StatsSample>,
    index_health: Endpoint<HashMap<String, IndexHealth>>,
    /// How many fast ticks remain before the next slow tick. Zero means the next tick is slow,
    /// which is how a start, resume or interval change gets index data immediately. Counting ticks
    /// rather than wall-clock time keeps the slow rhythm tied to the fast one, as designed.
    slow_countdown: u32,
    samples: VecDeque<es_client::monitoring::ClusterSample>,
    /// Per-index throughput from the last two slow samples, keyed by index name. Kept beside the
    /// merged rows because a failed slow call must not erase the last known rates.
    index_rates: HashMap<String, IndexRate>,
    /// The rate history behind an index detail page's charts, keyed by index name. Bounded by
    /// [`MAX_INDEX_SAMPLES`] points per index and [`MAX_TRACKED_INDICES`] indices.
    index_history: HashMap<String, VecDeque<IndexPoint>>,
    /// Merged index rows from the last slow tick, before the filter is applied. The index table
    /// reads the filtered subset so a keystroke never re-merges the two responses.
    index_rows: Vec<IndexRow>,
    /// The node table's rows and column layout. Its own Entity so table focus, scrolling and
    /// column geometry survive the page's five-second redraw.
    node_table: Entity<TableState<NodeTable>>,
    /// The index table's rows and the filter that narrows them.
    index_table: Entity<TableState<IndexTable>>,
    index_filter: Entity<InputState>,
    /// The open detail page, if any. Selecting a row does not leave the overview; opening it does.
    detail: Option<Detail>,
    /// The selected row's stable id, kept across ticks so a re-sorted table does not retarget the
    /// Details button. The table's own selection index is only a view coordinate.
    selected_node: Option<String>,
    selected_index: Option<String>,
    /// Per-node rates from the last two node samples, used by the node detail page.
    node_rates: HashMap<String, Rates>,
    /// Rejections since the previous node sample; `None` until two samples exist.
    rejections: Option<Rejections>,
    /// The index detail's shard request. It is independent of the polling loop and only runs while
    /// an index detail is open.
    shards: Endpoint<Vec<ShardRow>>,
    shards_for: Option<String>,
    shards_in_flight: bool,
    shard_task: Option<gpui_kit::Task<()>>,
    shard_table: Entity<TableState<ShardTable>>,
    /// Local, cross-restart samples and the history view's controls.
    history: HistoryState,
    /// In-app alert rules and the alerts raised this session. Never leaves the application.
    alerts: AlertCenter,
}

impl Monitoring {
    /// Builds the page with no connection. `Console` supplies one with [`Self::set_client`].
    pub(crate) fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let compact = is_compact(window.viewport_size().width);
        let node_table = cx.new(|cx| {
            TableState::new(
                NodeTable::new(
                    compact,
                    t!("app.monitoring.empty.waiting_nodes").to_string().into(),
                ),
                window,
                cx,
            )
            .row_selectable(true)
            .col_selectable(false)
            .sortable(false)
            .col_movable(false)
            .col_resizable(false)
        });
        let index_filter = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t!("app.monitoring.filter.placeholder").to_string())
        });
        cx.subscribe_in(
            &index_filter,
            window,
            |this, _filter, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.refresh_index_rows(cx);
                    cx.notify();
                }
            },
        )
        .detach();
        let index_table = cx.new(|cx| {
            TableState::new(
                IndexTable::new(
                    compact,
                    t!("app.monitoring.empty.waiting_indices")
                        .to_string()
                        .into(),
                ),
                window,
                cx,
            )
            .row_selectable(true)
            .col_selectable(false)
            .sortable(false)
            .col_movable(false)
            .col_resizable(false)
        });
        let shard_table = cx.new(|cx| {
            TableState::new(
                ShardTable::new(t!("app.monitoring.empty.open_index").to_string().into()),
                window,
                cx,
            )
            .row_selectable(false)
            .col_selectable(false)
            .sortable(false)
            .col_movable(false)
            .col_resizable(false)
        });
        let history = HistoryState::new(cx);
        let this = Self {
            http: None,
            connection: None,
            active: false,
            paused: false,
            interval: DEFAULT_INTERVAL,
            window: DEFAULT_WINDOW,
            chart_mode: ChartMode::default(),
            task: None,
            clock: None,
            age: {
                let page = cx.weak_entity();
                cx.new(|_| AgeStatus::new(page))
            },
            in_flight: false,
            health: Endpoint::default(),
            nodes: Endpoint::default(),
            stats: Endpoint::default(),
            index_health: Endpoint::default(),
            slow_countdown: 0,
            samples: VecDeque::new(),
            index_rates: HashMap::new(),
            index_history: HashMap::new(),
            index_rows: Vec::new(),
            node_table: node_table.clone(),
            index_table: index_table.clone(),
            index_filter,
            detail: None,
            selected_node: None,
            selected_index: None,
            node_rates: HashMap::new(),
            rejections: None,
            shards: Endpoint::default(),
            shards_for: None,
            shards_in_flight: false,
            shard_task: None,
            shard_table,
            history,
            alerts: AlertCenter::load(dashboard_alerts::config_path()),
        };
        // The node table drops a column instead of scrolling for it when the window is narrow.
        cx.observe_window_bounds(window, |this, window, cx| {
            this.set_compact(is_compact(window.viewport_size().width), cx);
        })
        .detach();
        // A click selects a row; a double click opens its detail page. The header's Details
        // button covers the keyboard path without making arrow-key navigation switch pages.
        cx.subscribe_in(
            &node_table,
            window,
            |this, table, event: &TableEvent, _window, cx| match event {
                TableEvent::SelectRow(ix) => {
                    this.selected_node =
                        table.read(cx).delegate().row(*ix).map(|row| row.id.clone());
                    cx.notify();
                }
                TableEvent::DoubleClickedRow(ix) => {
                    if let Some(id) = table.read(cx).delegate().row(*ix).map(|row| row.id.clone()) {
                        this.selected_node = Some(id.clone());
                        this.open_node(id, cx);
                    }
                }
                _ => {}
            },
        )
        .detach();
        cx.subscribe_in(
            &index_table,
            window,
            |this, table, event: &TableEvent, _window, cx| match event {
                TableEvent::SelectRow(ix) => {
                    this.selected_index = table
                        .read(cx)
                        .delegate()
                        .row(*ix)
                        .map(|row| row.name.clone());
                    cx.notify();
                }
                TableEvent::DoubleClickedRow(ix) => {
                    if let Some(name) = table
                        .read(cx)
                        .delegate()
                        .row(*ix)
                        .map(|row| row.name.clone())
                    {
                        this.selected_index = Some(name.clone());
                        this.open_index(name, cx);
                    }
                }
                _ => {}
            },
        )
        .detach();
        this
    }

    /// Points the page at a connection. Switching to a different client or connection clears
    /// every sample and error so data from two clusters never share a chart; the same pair is left
    /// untouched.
    pub(crate) fn set_client(
        &mut self,
        http: Option<Arc<Client>>,
        connection: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let unchanged = match (&self.http, &http, &self.connection) {
            (None, None, existing) => existing.as_deref() == connection,
            (Some(old), Some(new), existing) => {
                Arc::ptr_eq(old, new) && existing.as_deref() == connection
            }
            _ => false,
        };
        if unchanged {
            return;
        }
        self.http = http;
        self.connection = connection.map(str::to_string);
        self.task = None;
        self.in_flight = false;
        self.paused = false;
        self.health = Endpoint::default();
        self.nodes = Endpoint::default();
        self.stats = Endpoint::default();
        self.index_health = Endpoint::default();
        self.slow_countdown = 0;
        self.samples.clear();
        self.index_rates.clear();
        self.index_history.clear();
        self.index_rows.clear();
        self.detail = None;
        self.selected_node = None;
        self.selected_index = None;
        self.node_rates.clear();
        self.rejections = None;
        self.shards = Endpoint::default();
        self.shards_for = None;
        self.shards_in_flight = false;
        self.shard_task = None;
        // The history file is keyed by the local connection name, so a switch stops showing and
        // writing the previous cluster's samples before the new one starts.
        self.history.reset(connection.map(connection_key));
        self.history.prune();
        self.ensure_history_loaded(cx);
        // Alerts describe one cluster; the previous sample and cooldowns mean nothing for another.
        self.alerts.reset_connection();
        let empty = self.node_empty_message();
        self.node_table.update(cx, |state, cx| {
            state.delegate_mut().set_rows(Vec::new(), empty);
            cx.notify();
        });
        self.refresh_index_rows(cx);
        self.start(cx);
    }

    /// Tells the page whether it is the current page. Sampled only while it is.
    pub(crate) fn set_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.active == active {
            return;
        }
        self.active = active;
        if active {
            self.start(cx);
            self.start_clock(cx);
            self.ensure_history_loaded(cx);
        } else {
            self.stop(cx);
            self.clock = None;
        }
    }

    /// Starts the age clock. It wakes every second but only redraws when the header's text would
    /// change: once a minute for old data, every second while the data is fresh.
    fn start_clock(&mut self, cx: &mut Context<Self>) {
        if self.clock.is_some() {
            return;
        }
        self.clock = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(CLOCK_EVERY).await;
                let alive = this.update(cx, |this, cx| this.clock_tick(SystemTime::now(), cx));
                if alive.is_err() {
                    break;
                }
            }
        }));
    }

    /// One beat of the age clock. Takes `now` so a test can move time without sleeping. Only the
    /// age text is told, and only when it would change; the page itself is not redrawn.
    fn clock_tick(&mut self, now: SystemTime, cx: &mut Context<Self>) {
        let status = self.header_status(now);
        self.age.update(cx, |age, cx| age.tick(&status, cx));
    }

    /// Drops the connection and all data. Used when the console disconnects.
    pub(crate) fn reset(&mut self, cx: &mut Context<Self>) {
        self.set_client(None, None, cx);
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        if self.paused {
            self.stop(cx);
            return;
        }
        self.spawn(true, cx);
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        self.task = None;
        self.in_flight = false;
        // The shard table is an on-demand request beside the polling loop; a hidden page has no
        // reason to keep it in flight. Its last rows stay, so returning shows them again.
        self.shard_task = None;
        self.shards_in_flight = false;
        cx.notify();
    }

    /// Whether a sampling tick is between its first request and the moment its responses have been
    /// applied. A test waits on this: a mock server counts a request when it arrives, well before
    /// the page has handled the response or armed the timer for the next tick.
    #[cfg(test)]
    pub(crate) fn is_sampling(&self) -> bool {
        self.in_flight
    }

    fn is_requestable(&self) -> bool {
        self.health.requestable()
            || self.nodes.requestable()
            || self.stats.requestable()
            || self.index_health.requestable()
    }

    /// Consumes one tick from the slow clock and says whether this is the slow tick. A slow tick
    /// resets the countdown after it runs; the other ticks step it down.
    fn take_slow_tick(&mut self) -> bool {
        if self.slow_countdown == 0 {
            true
        } else {
            self.slow_countdown -= 1;
            false
        }
    }

    /// Starts a fetch now. `repeat` keeps the timer going; a manual refresh while paused uses a
    /// single fetch but leaves the page paused.
    fn spawn(&mut self, repeat: bool, cx: &mut Context<Self>) {
        self.task = None;
        self.in_flight = false;
        // A fresh loop samples the slow endpoints on its first tick.
        self.slow_countdown = 0;
        let Some(http) = self.http.clone() else {
            cx.notify();
            return;
        };
        if !self.active || (repeat && self.paused) || !self.is_requestable() {
            cx.notify();
            return;
        }
        self.in_flight = true;
        self.task = Some(cx.spawn(async move |this, cx| {
            loop {
                let plan = this.update(cx, |this, _| {
                    if !this.is_requestable() {
                        return None;
                    }
                    this.in_flight = true;
                    let slow = this.take_slow_tick();
                    Some(Wants {
                        health: this.health.requestable(),
                        nodes: this.nodes.requestable(),
                        stats: slow && this.stats.requestable(),
                        index_health: slow && this.index_health.requestable(),
                    })
                });
                let Ok(Some(wants)) = plan else {
                    break;
                };
                let fetched = fetch(http.clone(), wants, cx).await;
                let next = this.update(cx, |this, cx| {
                    this.in_flight = false;
                    this.apply(fetched, cx);
                    this.is_requestable().then_some(this.interval)
                });
                let Ok(Some(interval)) = next else {
                    break;
                };
                if !repeat {
                    break;
                }
                cx.background_executor().timer(interval).await;
            }
        }));
        cx.notify();
    }

    fn apply(&mut self, fetched: Fetched, cx: &mut Context<Self>) {
        let fresh = match (&fetched.health, &fetched.nodes) {
            (Some(Ok(health)), Some(Ok(nodes))) => Some((health.clone(), nodes.clone())),
            _ => None,
        };
        let nodes_arrived = fetched.nodes.is_some();
        let previous_nodes = self.nodes.data.clone();
        let previous_at = self.nodes.last_success;
        let stats_arrived = fetched.stats.as_ref().is_some_and(Result::is_ok);
        let previous_stats = self.stats.data.clone();
        let previous_stats_at = self.stats.last_success;
        let at = SystemTime::now();
        if let Some(result) = fetched.health {
            self.health.apply(result, at);
        }
        if let Some(result) = fetched.nodes {
            self.nodes.apply(result, at);
        }
        if let Some(result) = fetched.stats {
            self.stats.apply(result, at);
        }
        if let Some(result) = fetched.index_health {
            self.index_health.apply(result, at);
        }
        // A sample is one instant where both fast endpoints agreed. Partial ticks update their own
        // endpoint but do not invent a sample with a value left over from an older response.
        if let Some((health, nodes)) = fresh {
            let sample = es_client::monitoring::ClusterSample { at, health, nodes };
            self.alerts.observe(&sample);
            self.record_history(&sample);
            self.push_sample(sample);
        }
        if nodes_arrived {
            self.sync_nodes(previous_nodes.as_deref(), previous_at, at, cx);
        }
        if stats_arrived {
            let elapsed = previous_stats_at.and_then(|previous| at.duration_since(previous).ok());
            self.index_rates = match (previous_stats.as_ref(), elapsed, self.stats.data.as_ref()) {
                (Some(previous), Some(elapsed), Some(current)) => {
                    index_rates(&previous.rows, &current.rows, elapsed)
                }
                _ => HashMap::new(),
            };
        }
        if fetched.slow_attempted {
            // The slow tick itself counts as tick zero; the next one is six fast ticks away.
            self.slow_countdown = SLOW_EVERY - 1;
            self.sync_indices(cx);
        }
        cx.notify();
    }

    /// Rebuilds the node rows from the newest node stats response. `previous` is the response
    /// before it; rates compare the two, so the first response has values but no rates.
    fn sync_nodes(
        &mut self,
        previous: Option<&[NodeSample]>,
        previous_at: Option<SystemTime>,
        at: SystemTime,
        cx: &mut Context<Self>,
    ) {
        let empty = self.node_empty_message();
        let Some(nodes) = self.nodes.data.as_ref() else {
            self.node_table.update(cx, |state, cx| {
                state.delegate_mut().set_rows(Vec::new(), empty);
                cx.notify();
            });
            return;
        };
        let elapsed = previous_at.and_then(|previous_at| at.duration_since(previous_at).ok());
        let per_node = match (previous, elapsed) {
            (Some(previous), Some(elapsed)) => node_rates(previous, nodes, elapsed),
            _ => Default::default(),
        };
        let rows = node_rows(nodes, &per_node);
        // A failed node-stats call leaves the data unchanged and still reaches here; comparing it
        // with itself would report "no rejections" and wipe the last real count.
        if self.nodes.last_success == Some(at)
            && let (Some(previous), Some(elapsed)) = (previous, elapsed)
        {
            self.rejections = Some(rejections_between(previous, nodes, elapsed));
        }
        self.node_rates = per_node;
        if let Some(id) = &self.selected_node
            && !nodes.iter().any(|node| node.id == *id)
        {
            self.selected_node = None;
        }
        self.node_table.update(cx, |state, cx| {
            state.delegate_mut().set_rows(rows, empty);
            cx.notify();
        });
    }

    /// Rebuilds the merged index rows after a slow tick. Each endpoint's last good response is
    /// kept independently, so one failing slow call still leaves the other side of the table
    /// visible; the columns the failed call would supply read `—`.
    fn sync_indices(&mut self, cx: &mut Context<Self>) {
        let stats = self.stats.data.clone().unwrap_or_default();
        let mut rows = merge_indices(
            stats.rows,
            self.index_health.data.clone().unwrap_or_default(),
        );
        // The merge rebuilds rows from the responses; the rates belong to the last two slow
        // samples and are attached after it, so one failed `_stats` call keeps the previous ones.
        for row in &mut rows {
            if let Some(rate) = self.index_rates.get(&row.name) {
                row.indexing_per_sec = rate.indexing_per_sec;
                row.search_per_sec = rate.search_per_sec;
                row.indexing_latency_ms = rate.indexing_latency_ms;
                row.search_latency_ms = rate.search_latency_ms;
            }
        }
        sort_indices(&mut rows);
        if let Some(at) = self.stats.last_success {
            record_index_points(
                &mut self.index_history,
                &rows,
                at,
                self.selected_index.as_deref(),
            );
        }
        if let Some(name) = &self.selected_index
            && !rows.iter().any(|row| row.name == *name)
        {
            self.selected_index = None;
        }
        self.index_rows = rows;
        self.refresh_index_rows(cx);
    }

    /// Applies the current filter to the cached rows. Called when the filter changes and after a
    /// slow tick; it never starts a request.
    fn refresh_index_rows(&mut self, cx: &mut Context<Self>) {
        let query = self.index_filter.read(cx).value().trim().to_string();
        let rows = filtered_indices(&self.index_rows, &query);
        let empty = self.index_empty_message(&query);
        self.index_table.update(cx, |state, cx| {
            state.delegate_mut().set_rows(rows, empty);
            cx.notify();
        });
    }

    /// Opens a node's detail page. The page keeps the node id rather than its row, so the next
    /// sample updates the values in place.
    fn open_node(&mut self, id: String, cx: &mut Context<Self>) {
        self.detail = Some(Detail::Node(id));
        cx.notify();
    }

    /// Opens an index's detail page and loads its shard table. Shards are not part of the polling
    /// loop: they are fetched only while this page is open and can be refreshed by hand.
    fn open_index(&mut self, name: String, cx: &mut Context<Self>) {
        self.detail = Some(Detail::Index(name.clone()));
        self.load_shards(name, cx);
        cx.notify();
    }

    fn close_detail(&mut self, cx: &mut Context<Self>) {
        self.detail = None;
        self.shards = Endpoint::default();
        self.shards_for = None;
        self.shards_in_flight = false;
        self.shard_task = None;
        cx.notify();
    }

    /// Fetches one index's shard health and shard stats in parallel. The health response supplies
    /// unassigned copies (which have no stats) and the stats response supplies their nodes,
    /// documents and store sizes. Either side alone still produces a table.
    fn load_shards(&mut self, index: String, cx: &mut Context<Self>) {
        self.shard_task = None;
        self.shards = Endpoint::default();
        self.shards_for = Some(index.clone());
        self.shards_in_flight = true;
        let Some(http) = self.http.clone() else {
            self.shards_in_flight = false;
            self.shards.error = Some(FetchFailure::Transient(
                t!("app.monitoring.errors.not_connected").to_string().into(),
            ));
            self.sync_shard_rows(cx);
            cx.notify();
            return;
        };
        self.shard_task = Some(cx.spawn(async move |this, cx| {
            let (health, stats) = futures::join!(
                http.send(shard_health_request(&index)),
                http.send(shard_stats_request(&index)),
            );
            let cluster_privilege = t!("app.monitoring.errors.cluster_privilege").to_string();
            let index_privilege = t!("app.monitoring.errors.index_privilege").to_string();
            let health = classify(health, &cluster_privilege);
            let stats = classify(stats, &index_privilege);
            let (health, stats) = cx
                .background_spawn(async move {
                    (
                        health.map(|body| parse_shard_health(&body)),
                        stats.map(|body| parse_shard_stats(&body)),
                    )
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.shards_for.as_deref() != Some(index.as_str()) {
                    return;
                }
                this.shards_in_flight = false;
                let at = SystemTime::now();
                match (health, stats) {
                    (Err(health), Err(stats)) => this.shards.apply(
                        Err(FetchFailure::Transient(
                            format!("{}; {}", health.reason(), stats.reason()).into(),
                        )),
                        at,
                    ),
                    (health, stats) => {
                        let mut issues = Vec::new();
                        let health = match health {
                            Ok(mut map) => map.remove(&index).unwrap_or_default(),
                            Err(error) => {
                                issues.push(error.reason());
                                Default::default()
                            }
                        };
                        let stats = match stats {
                            Ok(rows) => rows
                                .into_iter()
                                .filter(|row| row.index == index)
                                .collect::<Vec<_>>(),
                            Err(error) => {
                                issues.push(error.reason());
                                Vec::new()
                            }
                        };
                        let rows = merge_shards(&index, stats, health);
                        this.shards.apply(Ok(rows), at);
                        if !issues.is_empty() {
                            this.shards.error =
                                Some(FetchFailure::Transient(issues.join("; ").into()));
                        }
                    }
                }
                this.sync_shard_rows(cx);
                cx.notify();
            });
        }));
        self.sync_shard_rows(cx);
        cx.notify();
    }

    /// Copies the shard rows into the table, resolving node ids to the names the rest of the page
    /// uses. The empty text distinguishes a pending load from an index with no shards.
    fn sync_shard_rows(&mut self, cx: &mut Context<Self>) {
        let empty = if self.shards_in_flight {
            t!("app.monitoring.empty.shards_loading").to_string()
        } else if self.shards.error.is_some() && self.shards.data.is_none() {
            t!("app.monitoring.empty.shards_unavailable").to_string()
        } else {
            t!("app.monitoring.empty.shards_none").to_string()
        };
        let names: HashMap<String, String> = self
            .nodes
            .data
            .as_ref()
            .map(|nodes| {
                nodes
                    .iter()
                    .map(|node| {
                        (
                            node.id.clone(),
                            node.name.clone().unwrap_or_else(|| node.id.clone()),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let rows = self
            .shards
            .data
            .clone()
            .unwrap_or_default()
            .into_iter()
            .map(|mut row| {
                if let Some(node) = &row.node {
                    row.node = Some(names.get(node).cloned().unwrap_or_else(|| node.clone()));
                }
                row
            })
            .collect();
        self.shard_table.update(cx, |state, cx| {
            state.delegate_mut().set_rows(rows, empty.into());
            cx.notify();
        });
    }

    /// Switches both tables between their full and narrow column sets.
    fn set_compact(&mut self, compact: bool, cx: &mut Context<Self>) {
        self.node_table.update(cx, |state, cx| {
            if state.delegate_mut().set_compact(compact) {
                state.refresh(cx);
                cx.notify();
            }
        });
        self.index_table.update(cx, |state, cx| {
            if state.delegate_mut().set_compact(compact) {
                state.refresh(cx);
                cx.notify();
            }
        });
    }

    /// Keeps the window bounded. The buffer is a ring, not a log: it holds the widest chart
    /// window and drops anything older, so memory follows the sampling pace rather than uptime.
    fn push_sample(&mut self, sample: es_client::monitoring::ClusterSample) {
        self.samples.push_back(sample);
        while self.samples.len() > MAX_SAMPLES {
            self.samples.pop_front();
        }
        while let Some((oldest, newest)) = self.samples.front().zip(self.samples.back()) {
            let span = newest.at.duration_since(oldest.at).unwrap_or_default();
            if span <= WIDEST_WINDOW + SAMPLE_MARGIN {
                break;
            }
            self.samples.pop_front();
        }
    }

    /// Writes one cluster-level sample to the local history, when it is enabled and the page knows
    /// which connection produced it. The point is also added to the open History view so the chart
    /// does not wait for a reload after every tick.
    fn record_history(&mut self, sample: &ClusterSample) {
        if !self.history.config.enabled {
            return;
        }
        let Some(cluster) = self.history.cluster.clone() else {
            return;
        };
        let elapsed = self
            .samples
            .back()
            .map(|previous| sample.at.duration_since(previous.at).unwrap_or_default());
        let cluster_rates = self
            .samples
            .back()
            .zip(elapsed)
            .map(|(previous, elapsed)| rates(&previous.nodes, &sample.nodes, elapsed));
        let totals = self.stats.data.as_ref();
        let point = HistoryPoint {
            at: unix_millis(sample.at),
            cluster,
            status: sample.health.status,
            nodes: sample.health.nodes,
            active_shards: sample.health.active_shards,
            unassigned_shards: sample.health.unassigned_shards,
            active_shards_percent: sample.health.active_shards_percent,
            docs: totals.and_then(|stats| stats.total_docs),
            store_bytes: totals.and_then(|stats| stats.total_store_bytes),
            cpu_percent: max_cpu_percent(&sample.nodes),
            heap_percent: max_heap_used_percent(&sample.nodes),
            disk_percent: max_disk_used_percent(&sample.nodes),
            indexing_per_sec: cluster_rates.and_then(|rates| rates.indexing_per_sec),
            search_per_sec: cluster_rates.and_then(|rates| rates.search_per_sec),
            indexing_latency_ms: cluster_rates.and_then(|rates| rates.indexing_latency_ms),
            search_latency_ms: cluster_rates.and_then(|rates| rates.search_latency_ms),
            gc_percent: cluster_rates.and_then(|rates| rates.gc_percent),
            rejected_per_sec: cluster_rates.and_then(|rates| rates.rejected_per_sec),
        };
        if let Some(writer) = &self.history.writer {
            writer.send(HistoryCommand::Append(Box::new(point.clone())));
        }
        // While the view is open, the sample belongs there immediately. A sample that arrives
        // while a read is in flight is left to the next tick's read instead of being shown twice.
        if self.history.loaded {
            let since = SystemTime::now()
                .checked_sub(self.history.range.duration())
                .map_or(0, unix_millis);
            if point.at >= since {
                self.history.points.push(point);
                if self.history.points.len() > MAX_HISTORY_POINTS {
                    let excess = self.history.points.len() - MAX_HISTORY_POINTS;
                    self.history.points.drain(..excess);
                }
            }
        }
    }

    /// Reads the stored samples once per connection and range. The section is part of the
    /// overview, so the read happens when the page is shown rather than on a button press; a
    /// second visit reuses the points already in memory.
    fn ensure_history_loaded(&mut self, cx: &mut Context<Self>) {
        if self.active && !self.history.loaded && !self.history.loading {
            self.reload_history(cx);
        }
    }

    fn reload_history(&mut self, cx: &mut Context<Self>) {
        let Some(paths) = self.history.paths.clone() else {
            self.history.points.clear();
            self.history.loaded = true;
            self.history.loading = false;
            cx.notify();
            return;
        };
        let Some(cluster) = self.history.cluster.clone() else {
            self.history.points.clear();
            self.history.loaded = true;
            self.history.loading = false;
            cx.notify();
            return;
        };
        let since = SystemTime::now()
            .checked_sub(self.history.range.duration())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let path = paths.samples;
        self.history.load_id = self.history.load_id.wrapping_add(1);
        let id = self.history.load_id;
        self.history.loading = true;
        self.history.loaded = false;
        self.history.error = None;
        self.history.load_task = Some(cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_spawn(async move {
                    es_client::monitoring_history::load(&path, &cluster, since)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.history.load_id != id {
                    return;
                }
                this.history.loading = false;
                this.history.loaded = true;
                match loaded {
                    Ok(loaded) => {
                        let mut points = loaded.points;
                        if points.len() > MAX_HISTORY_POINTS {
                            let excess = points.len() - MAX_HISTORY_POINTS;
                            points.drain(..excess);
                        }
                        this.history.points = points;
                        this.history.skipped = loaded.skipped;
                        this.history.error = None;
                    }
                    Err(error) => this.history.error = Some(error.to_string().into()),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn set_history_range(&mut self, range: HistoryRange, cx: &mut Context<Self>) {
        if self.history.range == range {
            return;
        }
        self.history.range = range;
        self.reload_history(cx);
        cx.notify();
    }

    fn set_history_mode(&mut self, mode: dashboard_history::Mode, cx: &mut Context<Self>) {
        if self.history.mode == mode {
            return;
        }
        self.history.mode = mode;
        cx.notify();
    }

    fn toggle_history(&mut self, cx: &mut Context<Self>) {
        self.history.config.enabled = !self.history.config.enabled;
        self.history.save_config();
        self.history.prune();
        cx.notify();
    }

    fn set_history_retention(&mut self, days: u64, cx: &mut Context<Self>) {
        if !dashboard_history::RETENTIONS.contains(&days)
            || self.history.config.retention_days == days
        {
            return;
        }
        self.history.config.retention_days = days;
        self.history.save_config();
        self.history.prune();
        cx.notify();
    }

    /// Clears only this connection's samples, after asking. Other connections' histories are
    /// untouched; the settings stay as they are.
    fn confirm_clear_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity();
        window.open_alert_dialog(cx, move |alert: AlertDialog, _, _| {
            let this = this.clone();
            alert
                .title(t!("app.monitoring.history.clear_title").to_string())
                .description(t!("app.monitoring.history.clear_description").to_string())
                .ok_text(t!("app.monitoring.history.clear_confirm").to_string())
                .show_cancel(true)
                .on_ok(move |_, _, cx| {
                    this.update(cx, |this, cx| this.clear_history(cx));
                    true
                })
        });
    }

    fn clear_history(&mut self, cx: &mut Context<Self>) {
        if let (Some(writer), Some(cluster)) = (&self.history.writer, &self.history.cluster) {
            writer.send(HistoryCommand::Clear(cluster.clone()));
        }
        self.history.points.clear();
        self.history.skipped = 0;
        self.history.loaded = true;
        self.history.error = None;
        cx.notify();
    }

    fn toggle_paused(&mut self, cx: &mut Context<Self>) {
        self.paused = !self.paused;
        if self.paused {
            self.stop(cx);
        } else {
            self.start(cx);
        }
        let empty = self.node_empty_message();
        self.node_table.update(cx, |state, cx| {
            state.delegate_mut().set_empty(empty);
            cx.notify();
        });
        self.refresh_index_rows(cx);
        cx.notify();
    }

    fn set_interval(&mut self, interval: Duration, cx: &mut Context<Self>) {
        if self.interval == interval {
            return;
        }
        self.interval = interval;
        if self.paused {
            cx.notify();
        } else {
            // The change takes effect immediately instead of after the old interval.
            self.start(cx);
        }
    }

    /// How much history the charts show. This reads the existing buffer, so changing it never
    /// starts a request.
    fn set_window(&mut self, window: Duration, cx: &mut Context<Self>) {
        if self.window == window {
            return;
        }
        self.window = window;
        cx.notify();
    }

    /// Switches the trends panel between rates and latencies. Both come from the same samples.
    fn set_chart_mode(&mut self, mode: ChartMode, cx: &mut Context<Self>) {
        if self.chart_mode == mode {
            return;
        }
        self.chart_mode = mode;
        cx.notify();
    }

    /// Clears a forbidden endpoint and tries it again. Forbidden responses stop the automatic
    /// ticks for that endpoint, so this is the only way back without reconnecting.
    fn retry(&mut self, cx: &mut Context<Self>) {
        self.health.error = None;
        self.nodes.error = None;
        self.stats.error = None;
        self.index_health.error = None;
        self.slow_countdown = 0;
        if self.paused {
            self.spawn(false, cx);
        } else {
            self.start(cx);
        }
        cx.notify();
    }

    fn refresh_now(&mut self, cx: &mut Context<Self>) {
        if self.paused {
            self.spawn(false, cx);
        } else {
            self.start(cx);
        }
    }

    fn last_update(&self) -> Option<SystemTime> {
        match (self.health.last_success, self.nodes.last_success) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(at), None) | (None, Some(at)) => Some(at),
            (None, None) => None,
        }
    }

    fn is_stale(&self, now: SystemTime) -> bool {
        if self.paused {
            return false;
        }
        self.last_update()
            .is_some_and(|at| now.duration_since(at).unwrap_or_default() > self.interval * 2)
    }

    fn header_status(&self, now: SystemTime) -> SharedString {
        let Some(at) = self.last_update() else {
            if self.paused {
                return t!("app.monitoring.status.paused").to_string().into();
            }
            if self.in_flight {
                return t!("app.monitoring.status.sampling").to_string().into();
            }
            return t!("app.monitoring.status.no_data_yet").to_string().into();
        };
        let age = age_text(at, now);
        if self.paused {
            t!("app.monitoring.status.paused_updated", age = age)
                .to_string()
                .into()
        } else if self.is_stale(now) {
            t!("app.monitoring.status.stale_updated", age = age)
                .to_string()
                .into()
        } else {
            t!("app.monitoring.age.updated", age = age)
                .to_string()
                .into()
        }
    }

    fn issues(&self) -> Vec<SharedString> {
        let mut issues = Vec::new();
        if let Some(issue) = issue(
            t!("app.monitoring.health.cluster_health").as_ref(),
            &self.health,
        ) {
            issues.push(issue);
        }
        if let Some(issue) = issue(t!("app.monitoring.health.node_stats").as_ref(), &self.nodes) {
            issues.push(issue);
        }
        issues
    }

    fn has_forbidden(&self) -> bool {
        [&self.health.error, &self.nodes.error]
            .into_iter()
            .flatten()
            .any(FetchFailure::is_forbidden)
    }

    /// What the node table says while it has no rows.
    fn node_empty_message(&self) -> SharedString {
        if self.paused {
            t!("app.monitoring.empty.paused").to_string().into()
        } else if self.nodes.data.is_some() {
            // The endpoint answered; it just had no node to report.
            t!("app.monitoring.empty.no_nodes").to_string().into()
        } else {
            t!("app.monitoring.empty.waiting_nodes").to_string().into()
        }
    }

    /// What the index table says while it has no rows. A filter that matches nothing is different
    /// from a cluster with no indices, and both are different from the slow endpoints never having
    /// answered.
    fn index_empty_message(&self, query: &str) -> SharedString {
        if !query.is_empty() && !self.index_rows.is_empty() {
            t!("app.monitoring.empty.no_match", query = query)
                .to_string()
                .into()
        } else if self.paused {
            t!("app.monitoring.empty.paused").to_string().into()
        } else if self.stats.data.is_some() || self.index_health.data.is_some() {
            t!("app.monitoring.empty.no_indices").to_string().into()
        } else {
            t!("app.monitoring.empty.waiting_indices")
                .to_string()
                .into()
        }
    }

    /// The newest successful slow response. Used for the index table's freshness line.
    fn indices_at(&self) -> Option<SystemTime> {
        match (self.stats.last_success, self.index_health.last_success) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(at), None) | (None, Some(at)) => Some(at),
            (None, None) => None,
        }
    }

    /// The slow endpoints' failures, each naming the last time it succeeded. The health band
    /// reports the fast endpoints; the index table reports its own, because a broken `_stats` does
    /// not stop health or node stats from updating.
    fn index_issues(&self, now: SystemTime) -> Vec<SharedString> {
        let mut issues = Vec::new();
        if let Some(issue) = endpoint_issue(
            t!("app.monitoring.health.index_stats").as_ref(),
            &self.stats,
            now,
        ) {
            issues.push(issue);
        }
        if let Some(issue) = endpoint_issue(
            t!("app.monitoring.health.index_health").as_ref(),
            &self.index_health,
            now,
        ) {
            issues.push(issue);
        }
        issues
    }

    fn slow_forbidden(&self) -> bool {
        [&self.stats.error, &self.index_health.error]
            .into_iter()
            .flatten()
            .any(FetchFailure::is_forbidden)
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let entity = cx.entity();
        let current = self.interval;
        let interval_label = format!("{}s", current.as_secs());
        let interval = Button::new("monitoring-interval")
            .ghost()
            .small()
            .icon(IconName::Clock)
            .label(interval_label.clone())
            .dropdown_caret(true)
            .tooltip(t!("app.monitoring.header.sampling_interval").to_string())
            .accessibility_label(
                t!(
                    "app.monitoring.header.sampling_interval_seconds",
                    seconds = current.as_secs()
                )
                .to_string(),
            )
            .dropdown_menu_with_anchor(Anchor::BottomRight, move |menu, _, _| {
                let menu = INTERVALS.iter().fold(menu, |menu, seconds| {
                    let entity = entity.clone();
                    let seconds = *seconds;
                    menu.item(
                        PopupMenuItem::new(
                            t!("app.monitoring.header.seconds_count", count = seconds).to_string(),
                        )
                        .checked(Duration::from_secs(seconds) == current)
                        .on_click(move |_, _, cx| {
                            entity.update(cx, |this, cx| {
                                this.set_interval(Duration::from_secs(seconds), cx)
                            })
                        }),
                    )
                });
                menu.check_side(Side::Right)
            });
        let (pause_icon, pause_label) = if self.paused {
            (
                IconName::Play,
                t!("app.monitoring.actions.resume_sampling").to_string(),
            )
        } else {
            (
                IconName::Pause,
                t!("app.monitoring.actions.pause_sampling").to_string(),
            )
        };
        let pause = Button::new("monitoring-pause")
            .ghost()
            .small()
            .icon(pause_icon)
            .label(if self.paused {
                t!("app.monitoring.actions.resume").to_string()
            } else {
                t!("app.monitoring.actions.pause").to_string()
            })
            .tooltip(pause_label.clone())
            .accessibility_label(pause_label)
            .on_click(cx.listener(|this, _, _, cx| this.toggle_paused(cx)));
        let refresh = Button::new("monitoring-refresh")
            .ghost()
            .small()
            .icon(IconName::RefreshCw)
            .tooltip(t!("app.monitoring.actions.refresh_now").to_string())
            .accessibility_label(t!("app.monitoring.actions.refresh_now").to_string())
            .on_click(cx.listener(|this, _, _, cx| this.refresh_now(cx)));
        div()
            .id("monitoring-header")
            .test_support()
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .child(match &self.detail {
                // On a detail page the back control takes the label's place. Kept out of the
                // content area, it leaves the title at the page's left edge, in the same column
                // as the cards below, instead of indenting everything past a button.
                Some(_) => Button::new("monitoring-detail-back")
                    .ghost()
                    .small()
                    .icon(IconName::ChevronLeft)
                    .label(t!("app.monitoring.actions.overview").to_string())
                    .tooltip(t!("app.monitoring.actions.back_to_dashboard").to_string())
                    .accessibility_label(t!("app.monitoring.actions.back_to_dashboard").to_string())
                    .on_click(cx.listener(|this, _, _, cx| this.close_detail(cx)))
                    .into_any_element(),
                // A label for the controls beside it, not a page title: the page is named in the
                // title bar and detail pages carry their own heading.
                None => div()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(muted)
                    .child(t!("app.monitoring.header.sampling").to_string())
                    .into_any_element(),
            })
            .child(div().flex_1())
            .child(self.render_alerts_button(cx))
            .child(interval)
            .child(pause)
            .child(refresh)
            .child(self.age.clone())
    }

    /// Changes the alert settings and saves them.
    fn update_alert_config(
        &mut self,
        change: impl FnOnce(&mut AlertConfig),
        cx: &mut Context<Self>,
    ) {
        self.alerts.update_config(change);
        cx.notify();
    }

    fn mark_alerts_read(&mut self, cx: &mut Context<Self>) {
        self.alerts.mark_read();
        cx.notify();
    }

    fn clear_alerts(&mut self, cx: &mut Context<Self>) {
        self.alerts.clear();
        cx.notify();
    }

    /// The bell: an unread count beside it, and a menu with the alerts and their settings. A menu
    /// rather than a panel because it already has the keyboard model, focus return and dismissal
    /// the page would otherwise have to rebuild.
    fn render_alerts_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity();
        let unread = self.alerts.unread();
        let config = *self.alerts.config();
        let total = self.alerts.alerts().len();
        let shown: Vec<Alert> = self.alerts.alerts().take(ALERTS_IN_MENU).cloned().collect();
        let label = if unread > 0 {
            t!("app.monitoring.alerts.unread", count = unread).to_string()
        } else {
            t!("app.monitoring.alerts.title").to_string()
        };
        Button::new("monitoring-alerts")
            .ghost()
            .small()
            .icon(IconName::Bell)
            .when(unread > 0, |button| button.label(unread.to_string()))
            .dropdown_caret(true)
            .tooltip(label.clone())
            .accessibility_label(label)
            .dropdown_menu_with_anchor(Anchor::BottomRight, move |menu, window, cx| {
                alerts_menu(menu, &entity, config, &shown, total, unread, window, cx)
            })
    }

    fn render_health(&self, surfaces: Surfaces, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let data = self.health.data.as_ref();
        let totals = self.stats.data.as_ref();
        let (status, color) = match data.map(|h| h.status).unwrap_or(HealthStatus::Unknown) {
            HealthStatus::Green => (health_text(HealthStatus::Green), theme.success),
            HealthStatus::Yellow => (health_text(HealthStatus::Yellow), theme.warning),
            HealthStatus::Red => (health_text(HealthStatus::Red), theme.danger),
            HealthStatus::Unknown => (health_text(HealthStatus::Unknown), muted),
        };
        let mut metrics: Vec<gpui_kit::AnyElement> = Vec::new();
        // The cluster's new rejections and the span they cover, only when there are any.
        let rejected_now = self.rejections.as_ref().and_then(|rejections| {
            Some((
                rejections.cluster.filter(|count| *count > 0)?,
                rejections.span,
            ))
        });
        if let Some(health) = data {
            if let Some(nodes) = health.nodes {
                let value = match health.data_nodes {
                    Some(data_nodes) => t!(
                        "app.monitoring.health.nodes_with_data",
                        nodes = nodes,
                        data = data_nodes
                    )
                    .to_string(),
                    None => nodes.to_string(),
                };
                metrics.push(metric(
                    t!("app.monitoring.health.nodes").to_string(),
                    value,
                    theme.foreground,
                    muted,
                ));
            }
            if let Some(shards) = health.active_shards {
                metrics.push(metric(
                    t!("app.monitoring.health.shards").to_string(),
                    t!("app.monitoring.health.shards_active", count = shards).to_string(),
                    theme.foreground,
                    muted,
                ));
            }
            if let Some(percent) = health.active_shards_percent {
                metrics.push(metric(
                    t!("app.monitoring.health.active").to_string(),
                    format!("{percent:.0}%"),
                    theme.foreground,
                    muted,
                ));
            }
            if let Some(unassigned) = health.unassigned_shards {
                let color = if unassigned > 0 {
                    theme.warning
                } else {
                    theme.foreground
                };
                metrics.push(metric("Unassigned", unassigned.to_string(), color, muted));
            }
            // A moving shard is a notable event; zero is the normal state and would only add
            // noise to a band that is already dense.
            for (label, count) in [
                ("Relocating", health.relocating_shards),
                ("Initializing", health.initializing_shards),
            ] {
                if let Some(count) = count.filter(|count| *count > 0) {
                    metrics.push(metric(label, count.to_string(), theme.warning, muted));
                }
            }
            if let Some(docs) = totals.and_then(|stats| stats.total_docs) {
                metrics.push(metric(
                    t!("app.monitoring.health.docs").to_string(),
                    count_text(Some(docs)).to_string(),
                    theme.foreground,
                    muted,
                ));
            }
            if let Some(bytes) = totals.and_then(|stats| stats.total_store_bytes) {
                metrics.push(metric(
                    t!("app.monitoring.columns.storage").to_string(),
                    crate::targets::format_size(bytes),
                    theme.foreground,
                    muted,
                ));
            }
            if let Some(pending) = health.pending_tasks.filter(|pending| *pending > 0) {
                metrics.push(metric(
                    t!("app.monitoring.health.pending_tasks").to_string(),
                    pending.to_string(),
                    theme.warning,
                    muted,
                ));
            }
            // Like a moving shard, a rejection is an event: nothing is shown while the last
            // interval had none. It stays on screen for as long as that interval is the newest.
            if let Some(rejected) = rejected_now {
                metrics.push(metric(
                    t!("app.monitoring.health.rejected").to_string(),
                    t!(
                        "app.monitoring.health.rejected_in",
                        count = rejected.0,
                        span = span_figure(rejected.1)
                    )
                    .to_string(),
                    theme.warning,
                    muted,
                ));
            }
        }
        let summary = match data {
            Some(health) => {
                let mut parts =
                    vec![t!("app.monitoring.health.summary_status", status = status).to_string()];
                if let Some(nodes) = health.nodes {
                    parts
                        .push(t!("app.monitoring.health.summary_nodes", count = nodes).to_string());
                }
                if let Some(shards) = health.active_shards {
                    parts.push(
                        t!(
                            "app.monitoring.health.summary_active_shards",
                            count = shards
                        )
                        .to_string(),
                    );
                }
                if let Some(percent) = health.active_shards_percent {
                    parts.push(
                        t!(
                            "app.monitoring.health.summary_percent_active",
                            percent = format!("{percent:.0}%")
                        )
                        .to_string(),
                    );
                }
                if let Some(unassigned) = health.unassigned_shards {
                    parts.push(
                        t!(
                            "app.monitoring.health.summary_unassigned",
                            count = unassigned
                        )
                        .to_string(),
                    );
                }
                if let Some(docs) = totals.and_then(|stats| stats.total_docs) {
                    parts.push(
                        t!(
                            "app.monitoring.health.summary_documents",
                            count = count_text(Some(docs))
                        )
                        .to_string(),
                    );
                }
                if let Some(bytes) = totals.and_then(|stats| stats.total_store_bytes) {
                    parts.push(
                        t!(
                            "app.monitoring.health.summary_stored",
                            count = crate::targets::format_size(bytes)
                        )
                        .to_string(),
                    );
                }
                if let Some((count, span)) = rejected_now {
                    parts.push(
                        t!(
                            "app.monitoring.health.summary_rejected",
                            count = count,
                            span = span_figure(span)
                        )
                        .to_string(),
                    );
                }
                parts.join(&t!("app.common.clause_separator"))
            }
            None => t!("app.monitoring.health.summary_status", status = status).to_string(),
        };
        let empty_message = data.is_none().then(|| {
            if self.paused {
                t!("app.monitoring.empty.paused").to_string()
            } else {
                t!("app.monitoring.empty.first_sample").to_string()
            }
        });
        let issues = self.issues();
        div()
            .id("monitoring-health")
            .aria_label(summary)
            .test_support()
            .flex()
            .flex_none()
            .flex_col()
            .gap_2()
            .p_3()
            .rounded(theme.radius_lg)
            .bg(surfaces.panel)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .id("monitoring-health-status")
                            .aria_label(status.clone())
                            .test_support()
                            .px_2()
                            .py_1()
                            .rounded(theme.radius)
                            .bg(color.opacity(0.16))
                            .text_color(color)
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(status),
                    )
                    .when_some(empty_message, |row, message| {
                        row.child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .text_sm()
                                .text_color(muted)
                                .when(self.in_flight, |row| {
                                    row.child(Spinner::new().xsmall().color(muted))
                                })
                                .child(message),
                        )
                    })
                    .children(metrics),
            )
            .when(!issues.is_empty(), |card| {
                card.child(
                    div()
                        .id("monitoring-issues")
                        .aria_label(issues.join(" · "))
                        .test_support()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            Icon::new(IconName::TriangleAlert)
                                .xsmall()
                                .text_color(theme.warning),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(muted)
                                .child(issues.join(" · ")),
                        )
                        .when(self.has_forbidden(), |row| {
                            row.child(
                                Button::new("monitoring-retry")
                                    .ghost()
                                    .xsmall()
                                    .label(t!("app.monitoring.actions.retry").to_string())
                                    .on_click(cx.listener(|this, _, _, cx| this.retry(cx))),
                            )
                        }),
                )
            })
    }

    /// The overview's rate and latency history in one panel, the same switch the detail pages
    /// use. The vitals band carries each metric's current value and sparkline; this card is where
    /// the two throughput series can be read against axes.
    fn render_overview_trends(
        &self,
        series: &ChartSeries,
        now: SystemTime,
        surfaces: Surfaces,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let theme = cx.theme();
        let kinds: Vec<ChartKind> = match self.chart_mode {
            ChartMode::Throughput => vec![ChartKind::Indexing, ChartKind::Search],
            ChartMode::Latency => ChartKind::LATENCY.to_vec(),
        };
        let charts: Vec<DetailChart<'_>> = kinds
            .into_iter()
            .map(|kind| {
                let points = kind.points(series);
                DetailChart {
                    id: format!("monitoring-trend-{}", kind.slug()),
                    title: kind.title().into(),
                    points,
                    unit: kind.unit(),
                    color: chart_color(kind, theme),
                    reading: points
                        .last()
                        .map(|point| kind.unit().value_text(point.value))
                        .unwrap_or_else(|| "—".into()),
                    empty: self.empty_chart_message(kind, points),
                }
            })
            .collect();
        let has_data = charts.iter().any(|chart| chart.points.len() >= 2);
        let empty = charts
            .first()
            .map(|chart| chart.empty.clone())
            .unwrap_or_default();
        let slots = charts
            .into_iter()
            .map(|chart| self.render_trend_slot(chart, now, cx))
            .collect();
        self.render_trends_panel(
            "monitoring-trends",
            TrendsPanel {
                slots,
                has_data,
                empty,
                switch: Some(self.render_chart_mode_switch(cx).into_any_element()),
            },
            surfaces,
            cx,
        )
    }

    fn render_details(&self, surfaces: Surfaces, cx: &mut Context<Self>) -> impl IntoElement {
        let series = chart_series(&self.samples, self.window);
        // Ages are measured from now, not from the newest sample: a paused page must not keep
        // calling its last point "just now".
        let now = SystemTime::now();
        div()
            .id("monitoring-details")
            .test_support()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_2()
            .child(self.render_chart_toolbar(cx))
            .child(
                div()
                    .id("monitoring-scroll")
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    // The charts and the node table together are taller than most windows, so
                    // the page scrolls instead of squeezing either region.
                    .overflow_y_scrollbar()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(self.render_vitals(&series, now, surfaces, cx))
                            .child(self.render_overview_trends(&series, now, surfaces, cx))
                            .child(self.render_node_table(surfaces, cx))
                            .child(self.render_index_table(surfaces, cx))
                            .child(self.render_history_section(surfaces, cx)),
                    ),
            )
    }

    /// A detail page's heading. The back control lives in the page header (see `render_header`),
    /// so this block starts at the page's left edge and the title shares its column with the
    /// cards below.
    ///
    /// The title owns the first line and `meta` wraps beneath it. Trailing short labels after the
    /// title as one string ran the full window width, where the roles read as a paragraph and the
    /// id was easy to lose at the end of it.
    fn render_detail_header(
        &self,
        title: SharedString,
        meta: Vec<gpui_kit::AnyElement>,
        badge: Option<gpui_kit::AnyElement>,
    ) -> impl IntoElement {
        div()
            .id("monitoring-detail-header")
            .test_support()
            .flex()
            .flex_none()
            .flex_col()
            .gap_1()
            .min_w_0()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .child(
                        div()
                            .id("monitoring-detail-title")
                            .test_support()
                            .text_lg()
                            .font_weight(FontWeight::SEMIBOLD)
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(title),
                    )
                    .when_some(badge, |row, badge| {
                        row.child(div().flex_none().child(badge))
                    }),
            )
            .when(!meta.is_empty(), |column| {
                column.child(
                    div()
                        .id("monitoring-detail-meta")
                        .test_support()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_1()
                        .min_w_0()
                        .children(meta),
                )
            })
    }

    /// One cell in a strip of metrics: a small label, the figure and one reading, with an
    /// optional meter. History lives in the trends panel below, so a cell is a number to read at
    /// a glance, not a chart of its own.
    fn render_detail_metric(
        &self,
        metric: DetailMetric,
        _now: SystemTime,
        cx: &Context<Self>,
    ) -> gpui_kit::AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let DetailMetric {
            id,
            label,
            figure,
            suffix,
            reading,
            color,
            meter,
        } = metric;
        div()
            .id(id.clone())
            .aria_label(
                t!(
                    "app.monitoring.detail.metric_label",
                    label = label,
                    figure = figure,
                    suffix = suffix,
                    reading = reading
                )
                .to_string(),
            )
            .test_support()
            .flex()
            .flex_col()
            .gap_1()
            .flex_1()
            .min_w_0()
            .h_full()
            .px_3()
            .py_2()
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .child(div().flex_none().size(px(6.)).rounded_full().bg(color))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(muted)
                            .child(label),
                    ),
            )
            .child(
                div()
                    .id(format!("{id}-value"))
                    .flex()
                    .flex_none()
                    .items_baseline()
                    .gap_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_size(px(28.))
                            .font_weight(FontWeight(330.))
                            .child(figure),
                    )
                    .child(div().text_sm().text_color(muted).child(suffix)),
            )
            .when_some(meter, |card, meter| {
                card.child(div().flex_none().child(meter))
            })
            .child(
                div()
                    .flex_none()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .text_color(muted)
                    .child(reading),
            )
            .into_any_element()
    }

    /// The rate/latency charts in one card with a switch. Keeping both pairs behind a switch
    /// gives the page one chart area instead of four stacked cards, and a window with no history
    /// yet collapses to a single line rather than two empty plot areas.
    fn render_trends_panel(
        &self,
        id: &'static str,
        panel: TrendsPanel,
        surfaces: Surfaces,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let TrendsPanel {
            slots,
            has_data,
            empty,
            switch,
        } = panel;
        let theme = cx.theme();
        let border = theme.border;
        let radius = theme.radius_lg;
        let muted = theme.muted_foreground;
        div()
            .id(id)
            .test_support()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .rounded(radius)
            .bg(surfaces.panel)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(t!("app.monitoring.chart.trends").to_string()),
                    )
                    .child(div().flex_1())
                    .when_some(switch, |row, switch| row.child(switch)),
            )
            .when(has_data, |panel| {
                panel.child(div().flex().w_full().h(px(136.)).children(
                    slots.into_iter().enumerate().map(|(index, slot)| {
                        div()
                            .flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .when(index > 0, |cell| {
                                cell.border_l_1().border_color(border).pl_3()
                            })
                            .when(index == 0, |cell| cell.pr_3())
                            .child(slot)
                    }),
                ))
            })
            .when(!has_data, |panel| {
                panel.child(
                    div()
                        .id(format!("{id}-empty"))
                        .aria_label(empty.clone())
                        .test_support()
                        .text_xs()
                        .text_color(muted)
                        .child(empty),
                )
            })
            .into_any_element()
    }

    /// The switch between rate and latency history. Both read the same samples.
    fn render_chart_mode_switch(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mode = self.chart_mode;
        let button = |id: &'static str, label: SharedString, value: ChartMode| {
            Button::new(id)
                .xsmall()
                .label(label)
                .when(mode == value, |button| button.secondary())
                .when(mode != value, |button| button.ghost())
                .on_click(cx.listener(move |this, _, _, cx| this.set_chart_mode(value, cx)))
        };
        div()
            .flex()
            .items_center()
            .gap_1()
            .child(button(
                "monitoring-chart-mode-throughput",
                t!("app.monitoring.chart.throughput").to_string().into(),
                ChartMode::Throughput,
            ))
            .child(button(
                "monitoring-chart-mode-latency",
                t!("app.monitoring.chart.latency").to_string().into(),
                ChartMode::Latency,
            ))
    }

    /// The History view's switch between the three groups of stored metrics.
    fn render_history_mode_switch(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mode = self.history.mode;
        let button = |value: dashboard_history::Mode| {
            Button::new(format!("monitoring-history-mode-{}", value.key()))
                .xsmall()
                .label(value.label())
                .when(mode == value, |button| button.secondary())
                .when(mode != value, |button| button.ghost())
                .on_click(cx.listener(move |this, _, _, cx| this.set_history_mode(value, cx)))
        };
        div()
            .flex()
            .items_center()
            .gap_1()
            .child(button(dashboard_history::Mode::Pressure))
            .child(button(dashboard_history::Mode::Throughput))
            .child(button(dashboard_history::Mode::Latency))
    }

    /// One chart inside the trends panel. The newest reading sits beside the title so the line
    /// can be read without hovering.
    fn render_trend_slot(
        &self,
        chart: DetailChart<'_>,
        now: SystemTime,
        cx: &Context<Self>,
    ) -> gpui_kit::AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let DetailChart {
            id,
            title,
            points,
            unit,
            color,
            reading,
            empty,
        } = chart;
        let body = if points.len() >= 2 {
            let data = points.to_vec();
            let max = unit.domain_max().unwrap_or_else(|| rate_domain_max(&data));
            let latest = points
                .last()
                .map(|point| unit.value_text(point.value))
                .unwrap_or_else(|| "—".into());
            // The same area and curve as the vitals band's sparklines, so history here reads as
            // one visual family with the cards above. The x axis stays on: this chart is the
            // place the history is read against time, which the cards do not offer.
            let plot = AreaChart::new(data)
                .id(format!("{id}-line"))
                .accessibility_label(format!("{title}: {latest}"))
                .name(title.clone())
                .interactive(true)
                .x(move |point| ago_label(point.at, now))
                .y(|point| point.value)
                .tooltip_title(move |point| age_text(point.at, now).into())
                .tooltip_value(move |_, _, value| unit.value_text(value))
                .stroke(color)
                .fill(linear_gradient(
                    180.,
                    linear_color_stop(color.opacity(0.28), 0.0),
                    linear_color_stop(color.opacity(0.0), 1.0),
                ))
                .natural()
                .x_axis(true)
                .x_tick_count(3)
                .y_axis(false)
                .grid(false)
                .appear_key((self.window.as_secs(), id.clone()));
            let plot = match unit {
                Unit::Percent => plot.y_domain(0.0, 100.0),
                Unit::PerSecond | Unit::Milliseconds => plot.y_domain(0.0, max),
            };
            div()
                .id(format!("{id}-plot"))
                .test_support()
                .flex_1()
                .min_h_0()
                .child(plot)
                .into_any_element()
        } else {
            div()
                .id(format!("{id}-empty"))
                .aria_label(empty.clone())
                .test_support()
                .flex_1()
                .min_h_0()
                .flex()
                .items_center()
                .justify_center()
                .child(div().text_xs().text_color(muted).child(empty))
                .into_any_element()
        };
        div()
            .id(id.clone())
            .test_support()
            .flex()
            .flex_col()
            .gap_1()
            .flex_1()
            .min_w_0()
            .h(px(136.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(title),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .flex_none()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(muted)
                            .child(reading),
                    ),
            )
            .child(body)
            .into_any_element()
    }

    /// A row of cards sharing one panel surface, separated by hairlines: the detail page's
    /// equivalent of the overview's vitals band.
    fn render_detail_band(
        &self,
        id: &'static str,
        height: Pixels,
        cards: Vec<gpui_kit::AnyElement>,
        surfaces: Surfaces,
        cx: &Context<Self>,
    ) -> gpui_kit::AnyElement {
        let theme = cx.theme();
        let border = theme.border;
        div()
            .id(id)
            .test_support()
            .flex()
            .flex_none()
            .h(height)
            .min_w_0()
            .rounded(theme.radius_lg)
            .bg(surfaces.panel)
            .overflow_hidden()
            .children(cards.into_iter().enumerate().map(|(index, card)| {
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .when(index > 0, |cell| cell.border_l_1().border_color(border))
                    .child(card)
            }))
            .into_any_element()
    }

    fn detail_empty_message(&self, has_history: bool) -> SharedString {
        if self.paused {
            t!("app.monitoring.empty.paused").to_string().into()
        } else if has_history {
            t!("app.monitoring.empty.more_samples").to_string().into()
        } else {
            t!("app.monitoring.chart.no_history").to_string().into()
        }
    }

    fn render_node_detail(
        &self,
        id: &str,
        surfaces: Surfaces,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let Some(node) = self
            .nodes
            .data
            .as_ref()
            .and_then(|nodes| nodes.iter().find(|node| node.id == id))
        else {
            return div()
                .id("monitoring-node-detail")
                .test_support()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .gap_2()
                .child(self.render_detail_header(id.to_owned().into(), Vec::new(), None))
                .child(
                    div()
                        .p_3()
                        .text_sm()
                        .text_color(muted)
                        .child(t!("app.monitoring.node.gone").to_string()),
                );
        };
        let rates = self.node_rates.get(id);
        let series = node_series(&self.samples, id, self.window);
        let now = SystemTime::now();
        let title: SharedString = node.name.clone().unwrap_or_else(|| id.to_owned()).into();
        let meta = node_meta(id, &node.roles, surfaces, theme);
        let cpu = finite(node.cpu_percent);
        let heap = finite(node.heap_used_percent());
        let disk = finite(node.disk_used_percent());
        let gc = rates.and_then(|rates| finite(rates.gc_percent));
        let disk_used = match (node.disk_total_bytes, node.disk_available_bytes) {
            (Some(total), Some(available)) => Some(total.saturating_sub(available)),
            _ => None,
        };
        let (cpu_figure, cpu_suffix) = unit_figure(Unit::Percent, cpu);
        let (heap_figure, heap_suffix) = unit_figure(Unit::Percent, heap);
        let (disk_figure, disk_suffix) = unit_figure(Unit::Percent, disk);
        let (gc_figure, gc_suffix) = unit_figure(Unit::Percent, gc);
        let resources = vec![
            self.render_detail_metric(
                DetailMetric {
                    id: "monitoring-node-cpu".into(),
                    label: t!("app.monitoring.chart.cpu").to_string().into(),
                    figure: cpu_figure,
                    suffix: cpu_suffix,
                    reading: t!(
                        "app.monitoring.node.load",
                        one = load_text(node.load_average),
                        five = load_text(node.load_average_5m),
                        fifteen = load_text(node.load_average_15m)
                    )
                    .to_string()
                    .into(),
                    color: theme.chart_1,
                    meter: cpu.map(|value| {
                        percent_meter(
                            "monitoring-node-cpu-meter",
                            t!("app.monitoring.chart.cpu").as_ref(),
                            value,
                            theme.chart_1,
                            theme,
                        )
                    }),
                },
                now,
                cx,
            ),
            self.render_detail_metric(
                DetailMetric {
                    id: "monitoring-node-heap".into(),
                    label: t!("app.monitoring.columns.heap").to_string().into(),
                    figure: heap_figure,
                    suffix: heap_suffix,
                    reading: format!(
                        "{} / {}",
                        bytes_text(node.heap_used_bytes),
                        bytes_text(node.heap_max_bytes)
                    )
                    .into(),
                    color: theme.chart_2,
                    meter: heap.map(|value| {
                        percent_meter(
                            "monitoring-node-heap-meter",
                            t!("app.monitoring.columns.heap").as_ref(),
                            value,
                            theme.chart_2,
                            theme,
                        )
                    }),
                },
                now,
                cx,
            ),
            self.render_detail_metric(
                DetailMetric {
                    id: "monitoring-node-disk".into(),
                    label: t!("app.monitoring.columns.disk").to_string().into(),
                    figure: disk_figure,
                    suffix: disk_suffix,
                    reading: t!(
                        "app.monitoring.node.disk_reading",
                        used = bytes_text(disk_used),
                        total = bytes_text(node.disk_total_bytes),
                        free = bytes_text(node.disk_available_bytes)
                    )
                    .to_string()
                    .into(),
                    color: theme.chart_3,
                    meter: disk.map(|value| {
                        percent_meter(
                            "monitoring-node-disk-meter",
                            t!("app.monitoring.columns.disk").as_ref(),
                            value,
                            theme.chart_3,
                            theme,
                        )
                    }),
                },
                now,
                cx,
            ),
            self.render_detail_metric(
                DetailMetric {
                    id: "monitoring-node-gc".into(),
                    label: t!("app.monitoring.node.gc_share").to_string().into(),
                    figure: gc_figure,
                    suffix: gc_suffix,
                    reading: t!(
                        "app.monitoring.node.gc_reading",
                        young =
                            percent_text(rates.and_then(|rates| finite(rates.gc_young_percent))),
                        old = percent_text(rates.and_then(|rates| finite(rates.gc_old_percent)))
                    )
                    .to_string()
                    .into(),
                    color: theme.chart_5,
                    meter: gc.map(|value| {
                        percent_meter(
                            "monitoring-node-gc-meter",
                            t!("app.monitoring.columns.gc").as_ref(),
                            value,
                            theme.chart_5,
                            theme,
                        )
                    }),
                },
                now,
                cx,
            ),
        ];
        let charts: Vec<DetailChart<'_>> = match self.chart_mode {
            ChartMode::Throughput => vec![
                DetailChart {
                    id: "monitoring-node-chart-indexing".into(),
                    title: t!("app.monitoring.chart.indexing_rate").to_string().into(),
                    points: &series.indexing,
                    unit: Unit::PerSecond,
                    color: chart_color(ChartKind::Indexing, theme),
                    reading: rate_latency_reading(
                        rates.and_then(|rates| finite(rates.indexing_per_sec)),
                        rates.and_then(|rates| finite(rates.indexing_latency_ms)),
                    ),
                    empty: self.detail_empty_message(!series.indexing.is_empty()),
                },
                DetailChart {
                    id: "monitoring-node-chart-search".into(),
                    title: t!("app.monitoring.chart.search_rate").to_string().into(),
                    points: &series.search,
                    unit: Unit::PerSecond,
                    color: chart_color(ChartKind::Search, theme),
                    reading: rate_latency_reading(
                        rates.and_then(|rates| finite(rates.search_per_sec)),
                        rates.and_then(|rates| finite(rates.search_latency_ms)),
                    ),
                    empty: self.detail_empty_message(!series.search.is_empty()),
                },
            ],
            ChartMode::Latency => vec![
                DetailChart {
                    id: "monitoring-node-chart-indexing-latency".into(),
                    title: t!("app.monitoring.chart.indexing_latency")
                        .to_string()
                        .into(),
                    points: &series.indexing_latency,
                    unit: Unit::Milliseconds,
                    color: chart_color(ChartKind::IndexingLatency, theme),
                    reading: millis_text(rates.and_then(|rates| finite(rates.indexing_latency_ms))),
                    empty: self.detail_empty_message(!series.indexing_latency.is_empty()),
                },
                DetailChart {
                    id: "monitoring-node-chart-search-latency".into(),
                    title: t!("app.monitoring.chart.search_latency").to_string().into(),
                    points: &series.search_latency,
                    unit: Unit::Milliseconds,
                    color: chart_color(ChartKind::SearchLatency, theme),
                    reading: millis_text(rates.and_then(|rates| finite(rates.search_latency_ms))),
                    empty: self.detail_empty_message(!series.search_latency.is_empty()),
                },
            ],
        };
        let has_chart_data = charts.iter().any(|chart| chart.points.len() >= 2);
        let empty = charts
            .first()
            .map(|chart| chart.empty.clone())
            .unwrap_or_default();
        let charts: Vec<gpui_kit::AnyElement> = charts
            .into_iter()
            .map(|chart| self.render_trend_slot(chart, now, cx))
            .collect();
        let totals = vec![
            self.render_detail_metric(
                stat_card(
                    "monitoring-node-total-docs",
                    t!("app.monitoring.detail.documents").to_string(),
                    count_text(node.docs_count),
                    t!("app.monitoring.node.on_this_node").as_ref(),
                    theme.chart_1,
                ),
                now,
                cx,
            ),
            self.render_detail_metric(
                stat_card(
                    "monitoring-node-total-storage",
                    t!("app.monitoring.detail.storage").to_string(),
                    bytes_text(node.store_bytes),
                    &format!(
                        "{} {}",
                        count_text(node.segments_count),
                        if node.segments_count == Some(1) {
                            t!("app.monitoring.detail.segment_one").to_string()
                        } else {
                            t!("app.monitoring.detail.segment_other").to_string()
                        }
                    ),
                    theme.chart_2,
                ),
                now,
                cx,
            ),
            self.render_detail_metric(
                stat_card(
                    "monitoring-node-total-segments",
                    t!("app.monitoring.detail.segments").to_string(),
                    count_text(node.segments_count),
                    t!(
                        "app.monitoring.detail.merges_count",
                        count = count_text(node.merges_total)
                    )
                    .as_ref(),
                    theme.chart_3,
                ),
                now,
                cx,
            ),
            self.render_detail_metric(
                stat_card(
                    "monitoring-node-total-merges",
                    t!("app.monitoring.detail.merges").to_string(),
                    count_text(node.merges_total),
                    &duration_text(node.merges_time_millis),
                    theme.chart_4,
                ),
                now,
                cx,
            ),
            self.render_detail_metric(
                stat_card(
                    "monitoring-node-total-refresh",
                    t!("app.monitoring.node.refresh").to_string(),
                    count_text(node.refresh_total),
                    &duration_text(node.refresh_time_millis),
                    theme.chart_5,
                ),
                now,
                cx,
            ),
            self.render_detail_metric(
                stat_card(
                    "monitoring-node-total-flush",
                    t!("app.monitoring.node.flush").to_string(),
                    count_text(node.flush_total),
                    &duration_text(node.flush_time_millis),
                    theme.chart_1,
                ),
                now,
                cx,
            ),
        ];
        let has_io = node.io_read_operations.is_some()
            || node.io_write_operations.is_some()
            || !series.io_read_ops.is_empty()
            || !series.io_write_ops.is_empty();
        let io_cards = vec![
            self.render_detail_metric(
                DetailMetric {
                    id: "monitoring-node-io-read".into(),
                    label: t!("app.monitoring.node.read").to_string().into(),
                    figure: ops_figure(rates.and_then(|rates| finite(rates.io_read_ops_per_sec))).0,
                    suffix: ops_figure(rates.and_then(|rates| finite(rates.io_read_ops_per_sec))).1,
                    reading: t!(
                        "app.monitoring.node.io_total",
                        rate = kilobytes_rate_text(
                            rates.and_then(|rates| finite(rates.io_read_kilobytes_per_sec))
                        ),
                        total = count_text(node.io_read_operations)
                    )
                    .to_string()
                    .into(),
                    color: theme.chart_1,
                    meter: None,
                },
                now,
                cx,
            ),
            self.render_detail_metric(
                DetailMetric {
                    id: "monitoring-node-io-write".into(),
                    label: t!("app.monitoring.node.write").to_string().into(),
                    figure: ops_figure(rates.and_then(|rates| finite(rates.io_write_ops_per_sec)))
                        .0,
                    suffix: ops_figure(rates.and_then(|rates| finite(rates.io_write_ops_per_sec)))
                        .1,
                    reading: t!(
                        "app.monitoring.node.io_total",
                        rate = kilobytes_rate_text(
                            rates.and_then(|rates| finite(rates.io_write_kilobytes_per_sec))
                        ),
                        total = count_text(node.io_write_operations)
                    )
                    .to_string()
                    .into(),
                    color: theme.chart_3,
                    meter: None,
                },
                now,
                cx,
            ),
        ];
        div()
            .id("monitoring-node-detail")
            .test_support()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_2()
            .child(self.render_detail_header(title, meta, None))
            .child(
                div()
                    .id("monitoring-node-detail-scroll")
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .overflow_y_scrollbar()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(self.render_detail_band(
                                "monitoring-node-resources",
                                px(112.),
                                resources,
                                surfaces,
                                cx,
                            ))
                            .child(self.render_trends_panel(
                                "monitoring-node-charts",
                                TrendsPanel {
                                    slots: charts,
                                    has_data: has_chart_data,
                                    empty,
                                    switch: Some(
                                        self.render_chart_mode_switch(cx).into_any_element(),
                                    ),
                                },
                                surfaces,
                                cx,
                            ))
                            .child(self.render_detail_band(
                                "monitoring-node-totals",
                                px(96.),
                                totals,
                                surfaces,
                                cx,
                            ))
                            .when(has_io, |body| {
                                body.child(self.render_detail_band(
                                    "monitoring-node-io",
                                    px(96.),
                                    io_cards,
                                    surfaces,
                                    cx,
                                ))
                            })
                            .child(self.render_thread_pools(node, surfaces, cx)),
                    ),
            )
    }

    fn render_thread_pools(
        &self,
        node: &NodeSample,
        surfaces: Surfaces,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let header = thread_pool_row(
            t!("app.monitoring.thread_pools.pool").to_string().into(),
            t!("app.monitoring.thread_pools.active").to_string().into(),
            t!("app.monitoring.thread_pools.queue").to_string().into(),
            t!("app.monitoring.thread_pools.rejected")
                .to_string()
                .into(),
            PoolNew::Header,
            t!("app.monitoring.thread_pools.completed")
                .to_string()
                .into(),
            theme.foreground,
        );
        // Counts for this node's pools, when two samples exist and the node was in both.
        let new_counts = self
            .rejections
            .as_ref()
            .and_then(|rejections| Some((rejections.span, rejections.pools.get(&node.id)?)));
        let covers = new_counts.map(|(span, _)| span_figure(span));
        let rows: Vec<gpui_kit::AnyElement> = if node.thread_pools.is_empty() {
            vec![
                div()
                    .text_sm()
                    .text_color(muted)
                    .child(t!("app.monitoring.thread_pools.no_stats").to_string())
                    .into_any_element(),
            ]
        } else {
            node.thread_pools
                .iter()
                .map(|(name, pool)| {
                    let new = new_counts.and_then(|(_, pools)| pools.get(name).copied());
                    let (color, label) = match (new, covers.as_deref()) {
                        (Some(count), Some(covers)) if count > 0 => (
                            theme.warning,
                            t!(
                                "app.monitoring.thread_pools.rejected_note",
                                name = name,
                                count = count,
                                covers = covers
                            )
                            .to_string(),
                        ),
                        (Some(_), Some(covers)) => (
                            muted,
                            t!(
                                "app.monitoring.thread_pools.none_rejected_note",
                                name = name,
                                covers = covers
                            )
                            .to_string(),
                        ),
                        _ => (
                            muted,
                            t!("app.monitoring.thread_pools.no_earlier", name = name).to_string(),
                        ),
                    };
                    thread_pool_row(
                        name.clone().into(),
                        count_text(pool.active),
                        count_text(pool.queue),
                        count_text(pool.rejected),
                        PoolNew::Cell {
                            pool: name.clone().into(),
                            text: rejected_new_text(new),
                            color,
                            label: label.into(),
                        },
                        count_text(pool.completed),
                        muted,
                    )
                })
                .collect()
        };
        div()
            .id("monitoring-thread-pools")
            .test_support()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .rounded(theme.radius_lg)
            .bg(surfaces.panel)
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(t!("app.monitoring.thread_pools.title").to_string()),
                    )
                    .when_some(covers, |row, covers| {
                        row.child(
                            div()
                                .id("monitoring-pool-new-span")
                                .test_support()
                                .text_xs()
                                .text_color(muted)
                                .child(
                                    t!("app.monitoring.thread_pools.new_span", covers = covers)
                                        .to_string(),
                                ),
                        )
                    }),
            )
            .child(header)
            .child(
                div()
                    .id("monitoring-thread-pools-scroll")
                    .max_h(px(240.))
                    .overflow_y_scrollbar()
                    .child(div().flex().flex_col().gap_1().children(rows)),
            )
    }

    fn render_index_detail(
        &self,
        name: &str,
        surfaces: Surfaces,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let Some(row) = self.index_rows.iter().find(|row| row.name == name) else {
            return div()
                .id("monitoring-index-detail")
                .test_support()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .gap_2()
                .child(self.render_detail_header(name.to_owned().into(), Vec::new(), None))
                .child(
                    div()
                        .p_3()
                        .text_sm()
                        .text_color(muted)
                        .child(t!("app.monitoring.index.stats_pending").to_string()),
                );
        };
        let subtitle: SharedString = match (row.primary_shards, row.replica_shards) {
            (Some(primary), Some(replica)) => t!(
                "app.monitoring.index.subtitle_primary_replica",
                primary = primary,
                primary_word = if primary == 1 {
                    t!("app.monitoring.index.primary_shard_one").to_string()
                } else {
                    t!("app.monitoring.index.primary_shard_other").to_string()
                },
                replica = replica,
                replica_word = if replica == 1 {
                    t!("app.monitoring.index.replica_one").to_string()
                } else {
                    t!("app.monitoring.index.replica_other").to_string()
                }
            )
            .to_string(),
            (Some(primary), None) => t!(
                "app.monitoring.index.subtitle_primary",
                primary = primary,
                primary_word = if primary == 1 {
                    t!("app.monitoring.index.primary_shard_one").to_string()
                } else {
                    t!("app.monitoring.index.primary_shard_other").to_string()
                }
            )
            .to_string(),
            _ => t!("app.monitoring.index.shard_count_unknown").to_string(),
        }
        .into();
        let title: SharedString = row.name.clone().into();
        let meta = vec![
            div()
                .text_xs()
                .text_color(muted)
                .child(subtitle)
                .into_any_element(),
        ];
        let series = index_series(self.index_history.get(name), self.window);
        let now = SystemTime::now();
        let active = row.active_shards.unwrap_or(0);
        let unassigned = row.unassigned_shards.unwrap_or(0);
        let initializing = row.initializing_shards.unwrap_or(0);
        let relocating = row.relocating_shards.unwrap_or(0);
        let total_shards = match (row.primary_shards, row.replica_shards) {
            (Some(primary), Some(replica)) => primary + replica,
            _ => active + unassigned,
        };
        let health = row.health;
        let health_color = health_color(health, theme);
        let cards = vec![
            self.render_detail_metric(
                stat_card(
                    "monitoring-index-docs",
                    t!("app.monitoring.detail.documents").to_string(),
                    count_text(row.docs),
                    t!(
                        "app.monitoring.index.on_active_shards",
                        active = active,
                        word = if active == 1 {
                            t!("app.monitoring.index.shard_one").to_string()
                        } else {
                            t!("app.monitoring.index.shard_other").to_string()
                        }
                    )
                    .as_ref(),
                    theme.chart_1,
                ),
                now,
                cx,
            ),
            self.render_detail_metric(
                stat_card(
                    "monitoring-index-storage",
                    t!("app.monitoring.detail.storage").to_string(),
                    bytes_text(row.store_bytes),
                    &format!(
                        "{} {}",
                        count_text(row.segments_count),
                        if row.segments_count == Some(1) {
                            t!("app.monitoring.detail.segment_one").to_string()
                        } else {
                            t!("app.monitoring.detail.segment_other").to_string()
                        }
                    ),
                    theme.chart_2,
                ),
                now,
                cx,
            ),
            self.render_detail_metric(
                DetailMetric {
                    id: "monitoring-index-shard-count".into(),
                    label: t!("app.monitoring.index.active_shards").to_string().into(),
                    figure: shard_text(row.active_shards).to_string(),
                    suffix: "",
                    reading: shard_reading(total_shards, initializing, relocating, unassigned),
                    color: health_color,
                    meter: Some(mix_bar(
                        "monitoring-index-shard-mix",
                        &[
                            (active, theme.success),
                            (initializing, theme.warning),
                            (relocating, theme.warning),
                            (unassigned, theme.danger),
                        ],
                        theme,
                    )),
                },
                now,
                cx,
            ),
            self.render_detail_metric(
                stat_card(
                    "monitoring-index-segments",
                    t!("app.monitoring.detail.segments").to_string(),
                    count_text(row.segments_count),
                    t!(
                        "app.monitoring.detail.merges_count",
                        count = count_text(row.merges_total)
                    )
                    .as_ref(),
                    theme.chart_3,
                ),
                now,
                cx,
            ),
        ];
        let charts: Vec<DetailChart<'_>> = match self.chart_mode {
            ChartMode::Throughput => vec![
                DetailChart {
                    id: "monitoring-index-chart-indexing".into(),
                    title: t!("app.monitoring.chart.indexing_rate").to_string().into(),
                    points: &series.indexing,
                    unit: Unit::PerSecond,
                    color: chart_color(ChartKind::Indexing, theme),
                    reading: rate_latency_reading(
                        finite(row.indexing_per_sec),
                        finite(row.indexing_latency_ms),
                    ),
                    empty: self.detail_empty_message(!series.indexing.is_empty()),
                },
                DetailChart {
                    id: "monitoring-index-chart-search".into(),
                    title: t!("app.monitoring.chart.search_rate").to_string().into(),
                    points: &series.search,
                    unit: Unit::PerSecond,
                    color: chart_color(ChartKind::Search, theme),
                    reading: rate_latency_reading(
                        finite(row.search_per_sec),
                        finite(row.search_latency_ms),
                    ),
                    empty: self.detail_empty_message(!series.search.is_empty()),
                },
            ],
            ChartMode::Latency => vec![
                DetailChart {
                    id: "monitoring-index-chart-indexing-latency".into(),
                    title: t!("app.monitoring.chart.indexing_latency")
                        .to_string()
                        .into(),
                    points: &series.indexing_latency,
                    unit: Unit::Milliseconds,
                    color: chart_color(ChartKind::IndexingLatency, theme),
                    reading: millis_text(finite(row.indexing_latency_ms)),
                    empty: self.detail_empty_message(!series.indexing_latency.is_empty()),
                },
                DetailChart {
                    id: "monitoring-index-chart-search-latency".into(),
                    title: t!("app.monitoring.chart.search_latency").to_string().into(),
                    points: &series.search_latency,
                    unit: Unit::Milliseconds,
                    color: chart_color(ChartKind::SearchLatency, theme),
                    reading: millis_text(finite(row.search_latency_ms)),
                    empty: self.detail_empty_message(!series.search_latency.is_empty()),
                },
            ],
        };
        let has_chart_data = charts.iter().any(|chart| chart.points.len() >= 2);
        let empty = charts
            .first()
            .map(|chart| chart.empty.clone())
            .unwrap_or_default();
        let charts: Vec<gpui_kit::AnyElement> = charts
            .into_iter()
            .map(|chart| self.render_trend_slot(chart, now, cx))
            .collect();
        div()
            .id("monitoring-index-detail")
            .test_support()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_2()
            .child(self.render_detail_header(title, meta, Some(health_chip(health, theme))))
            .child(
                div()
                    .id("monitoring-index-detail-scroll")
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .overflow_y_scrollbar()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(self.render_detail_band(
                                "monitoring-index-summary",
                                px(112.),
                                cards,
                                surfaces,
                                cx,
                            ))
                            .child(self.render_trends_panel(
                                "monitoring-index-charts",
                                TrendsPanel {
                                    slots: charts,
                                    has_data: has_chart_data,
                                    empty,
                                    switch: Some(
                                        self.render_chart_mode_switch(cx).into_any_element(),
                                    ),
                                },
                                surfaces,
                                cx,
                            ))
                            .child(self.render_shards(name, surfaces, cx)),
                    ),
            )
    }

    fn render_shards(
        &self,
        name: &str,
        surfaces: Surfaces,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let now = SystemTime::now();
        let issue = issue(
            t!("app.monitoring.health.shard_data").as_ref(),
            &self.shards,
        );
        let loading = self.shards_in_flight && self.shards.data.is_none();
        let index = name.to_owned();
        div()
            .id("monitoring-shards")
            .test_support()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .rounded(theme.radius_lg)
            .bg(surfaces.panel)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(t!("app.monitoring.shards.title").to_string()),
                    )
                    .child(div().flex_1())
                    .when_some(issue, |row, issue| {
                        row.child(
                            div()
                                .id("monitoring-shards-status")
                                .aria_label(issue.clone())
                                .test_support()
                                .text_xs()
                                .text_color(muted)
                                .child(issue),
                        )
                    })
                    .child(
                        Button::new("monitoring-shards-refresh")
                            .ghost()
                            .xsmall()
                            .icon(IconName::RefreshCw)
                            .tooltip(t!("app.monitoring.actions.reload_shards").to_string())
                            .accessibility_label(
                                t!("app.monitoring.actions.reload_shards").to_string(),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.load_shards(index.clone(), cx)
                            })),
                    ),
            )
            .when(loading, |card| {
                card.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_sm()
                        .text_color(muted)
                        .child(Spinner::new().xsmall().color(muted))
                        .child(t!("app.monitoring.empty.shards_loading").to_string()),
                )
            })
            .when(!loading, |card| {
                card.child(
                    div()
                        .id("monitoring-shards-table")
                        .test_support()
                        .h(table_viewport_height(
                            self.shard_table.read(cx).delegate().rows.len(),
                        ))
                        .child(
                            DataTable::new(&self.shard_table)
                                .small()
                                .header_row_height(px(28.))
                                .stripe(true)
                                .accessibility_label(
                                    t!("app.monitoring.shards.table_label", name = name)
                                        .to_string(),
                                )
                                .scrollbar_visible(true, true),
                        ),
                )
            })
            .child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child(match self.shards.last_success {
                        Some(at) => {
                            t!("app.monitoring.age.updated", age = age_text(at, now)).to_string()
                        }
                        None => t!("app.monitoring.shards.not_loaded").to_string(),
                    }),
            )
    }

    /// The local history section at the bottom of the overview: what has been kept across
    /// restarts, with the controls that decide what is kept. Samples are read from disk when the
    /// page is shown; while the overview is visible each new sample is appended in memory as well.
    fn render_history_section(
        &self,
        surfaces: Surfaces,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let radius_lg = theme.radius_lg;
        let warning = theme.warning;
        let now = SystemTime::now();
        let since = now
            .checked_sub(self.history.range.duration())
            .map_or(0, unix_millis);
        let mut count = 0usize;
        let mut oldest = None;
        let mut newest = None;
        let mut yellow = 0usize;
        let mut red = 0usize;
        for point in self.history.points.iter().filter(|point| point.at >= since) {
            count += 1;
            oldest.get_or_insert(point.at);
            newest = Some(point.at);
            match point.status {
                HealthStatus::Yellow => yellow += 1,
                HealthStatus::Red => red += 1,
                HealthStatus::Green | HealthStatus::Unknown => {}
            }
        }
        let span = oldest
            .zip(newest)
            .map(|(oldest, newest)| {
                from_unix_millis(newest).duration_since(from_unix_millis(oldest))
            })
            .and_then(Result::ok)
            .unwrap_or_default();
        let (attention, attention_color) = if count > 0 && red > 0 {
            (
                t!(
                    "app.monitoring.history.red_yellow",
                    red = red,
                    yellow = yellow
                )
                .to_string(),
                theme.danger,
            )
        } else if count > 0 && yellow > 0 {
            (
                t!("app.monitoring.history.yellow_only", yellow = yellow).to_string(),
                theme.warning,
            )
        } else if count == 0 {
            (t!("app.monitoring.history.no_samples").to_string(), muted)
        } else {
            (
                t!("app.monitoring.history.all_green").to_string(),
                theme.success,
            )
        };
        let coverage = if count > 0 {
            span_figure(span)
        } else {
            "—".into()
        };
        let latest = newest.map_or_else(
            || SharedString::from("—"),
            |at| SharedString::from(age_text(from_unix_millis(at), now)),
        );
        let cards = vec![
            self.render_detail_metric(
                stat_card(
                    "monitoring-history-samples",
                    t!("app.monitoring.history.samples").to_string(),
                    count_text(Some(count as u64)),
                    t!(
                        "app.monitoring.history.in_range",
                        range = self.history.range.label().to_lowercase()
                    )
                    .as_ref(),
                    theme.chart_1,
                ),
                now,
                cx,
            ),
            self.render_detail_metric(
                stat_card(
                    "monitoring-history-coverage",
                    t!("app.monitoring.history.coverage").to_string(),
                    coverage.into(),
                    t!("app.monitoring.history.oldest_to_newest").as_ref(),
                    theme.chart_2,
                ),
                now,
                cx,
            ),
            self.render_detail_metric(
                stat_card(
                    "monitoring-history-latest",
                    t!("app.monitoring.history.last_sample").to_string(),
                    latest,
                    t!("app.monitoring.history.on_this_computer").as_ref(),
                    theme.chart_3,
                ),
                now,
                cx,
            ),
            self.render_detail_metric(
                stat_card(
                    "monitoring-history-attention",
                    t!("app.monitoring.history.health").to_string(),
                    attention.into(),
                    &if self.history.config.enabled {
                        t!("app.monitoring.history.saving_locally").to_string()
                    } else {
                        t!("app.monitoring.history.saving_is_off").to_string()
                    },
                    attention_color,
                ),
                now,
                cx,
            ),
        ];
        let series = history_series(&self.history.points, self.history.range, now);
        let kinds: Vec<ChartKind> = match self.history.mode {
            dashboard_history::Mode::Pressure => {
                vec![ChartKind::Cpu, ChartKind::Heap, ChartKind::Disk]
            }
            dashboard_history::Mode::Throughput => vec![ChartKind::Indexing, ChartKind::Search],
            dashboard_history::Mode::Latency => ChartKind::LATENCY.to_vec(),
        };
        let charts: Vec<DetailChart<'_>> = kinds
            .into_iter()
            .map(|kind| {
                let points = kind.points(&series);
                DetailChart {
                    id: format!("monitoring-history-chart-{}", kind.slug()),
                    title: kind.title().into(),
                    points,
                    unit: kind.unit(),
                    color: chart_color(kind, theme),
                    reading: points
                        .last()
                        .map(|point| kind.unit().value_text(point.value))
                        .unwrap_or_else(|| "—".into()),
                    empty: self.history_chart_empty(count),
                }
            })
            .collect();
        let has_data = charts.iter().any(|chart| chart.points.len() >= 2);
        let empty = charts
            .first()
            .map(|chart| chart.empty.clone())
            .unwrap_or_default();
        let slots: Vec<gpui_kit::AnyElement> = charts
            .into_iter()
            .map(|chart| self.render_trend_slot(chart, now, cx))
            .collect();
        let mut meta = vec![
            meta_chip(self.history.range.label(), surfaces, theme),
            meta_chip(
                if self.history.config.enabled {
                    t!("app.monitoring.history.stored_here").to_string()
                } else {
                    t!("app.monitoring.history.saving_is_off").to_string()
                },
                surfaces,
                theme,
            ),
        ];
        if self.history.skipped > 0 {
            meta.push(meta_chip(
                t!(
                    "app.monitoring.history.skipped",
                    count = self.history.skipped
                )
                .to_string(),
                surfaces,
                theme,
            ));
        }
        let mut issues: Vec<SharedString> = Vec::new();
        if let Some(error) = &self.history.error {
            issues.push(
                t!("app.monitoring.history.read_error", error = error)
                    .to_string()
                    .into(),
            );
        }
        if let Some(error) = self.history.writer_error() {
            issues.push(
                t!("app.monitoring.history.write_error", error = error)
                    .to_string()
                    .into(),
            );
        }
        if !self.history.config.enabled {
            issues.push(
                t!("app.monitoring.history.saving_off_description")
                    .to_string()
                    .into(),
            );
        }
        div()
            .id("monitoring-history")
            .test_support()
            .flex()
            .flex_col()
            .flex_none()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .child(
                        div()
                            .flex_none()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(t!("app.monitoring.history.title").to_string()),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_end()
                            .gap_1()
                            .min_w_0()
                            .children(meta),
                    ),
            )
            .child(self.render_detail_band(
                "monitoring-history-summary",
                px(112.),
                cards,
                surfaces,
                cx,
            ))
            .child(self.render_history_toolbar(cx))
            .when(!issues.is_empty(), |column| {
                column.child(
                    div()
                        .id("monitoring-history-issues")
                        .aria_label(
                            issues
                                .iter()
                                .map(SharedString::as_ref)
                                .collect::<Vec<_>>()
                                .join(" · "),
                        )
                        .test_support()
                        .flex()
                        .items_center()
                        .gap_2()
                        .px_3()
                        .py_2()
                        .rounded(radius_lg)
                        .bg(surfaces.panel)
                        .child(
                            Icon::new(IconName::TriangleAlert)
                                .xsmall()
                                .text_color(warning),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(muted)
                                .children(issues),
                        ),
                )
            })
            .child(self.render_trends_panel(
                "monitoring-history-trends",
                TrendsPanel {
                    slots,
                    has_data,
                    empty,
                    switch: Some(self.render_history_mode_switch(cx).into_any_element()),
                },
                surfaces,
                cx,
            ))
            .into_any_element()
    }

    fn history_chart_empty(&self, count: usize) -> SharedString {
        if self.history.loading {
            t!("app.monitoring.history.reading").to_string().into()
        } else if count == 0 {
            t!("app.monitoring.history.no_range").to_string().into()
        } else {
            t!("app.monitoring.empty.more_samples").to_string().into()
        }
    }

    /// The History view's controls: range, retention, whether saving is on, and a clear action.
    fn render_history_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let radius_lg = theme.radius_lg;
        let panel = Surfaces::new(theme).panel;
        let entity = cx.entity();
        let range = self.history.range;
        let range_buttons = HistoryRange::ALL.into_iter().map(|value| {
            Button::new(format!("monitoring-history-range-{}", value.key()))
                .xsmall()
                .label(value.short())
                .tooltip(value.label())
                .accessibility_label(value.label())
                .when(range == value, |button| button.secondary())
                .when(range != value, |button| button.ghost())
                .on_click(cx.listener(move |this, _, _, cx| this.set_history_range(value, cx)))
        });
        let retention = self.history.config.retention_days;
        let retention_button = Button::new("monitoring-history-retention")
            .ghost()
            .xsmall()
            .icon(IconName::Clock)
            .label(t!("app.monitoring.history.keep", retention = retention).to_string())
            .dropdown_caret(true)
            .tooltip(t!("app.monitoring.history.retention").to_string())
            .accessibility_label(
                t!("app.monitoring.history.keep_days", retention = retention).to_string(),
            )
            .dropdown_menu_with_anchor(Anchor::BottomRight, move |menu, _, _| {
                let menu = dashboard_history::RETENTIONS
                    .iter()
                    .fold(menu, |menu, days| {
                        let entity = entity.clone();
                        let days = *days;
                        menu.item(
                            PopupMenuItem::new(if days == 1 {
                                t!("app.monitoring.history.one_day").to_string()
                            } else {
                                t!("app.monitoring.history.days", days = days).to_string()
                            })
                            .checked(days == retention)
                            .on_click(move |_, _, cx| {
                                entity.update(cx, |this, cx| this.set_history_retention(days, cx))
                            }),
                        )
                    });
                menu.check_side(Side::Right)
            });
        let enabled = self.history.config.enabled;
        let saving = Button::new("monitoring-history-saving")
            .xsmall()
            .icon(IconName::ToggleLeft)
            .label(if enabled {
                t!("app.monitoring.history.saving").to_string()
            } else {
                t!("app.monitoring.history.off").to_string()
            })
            .tooltip(if enabled {
                t!("app.monitoring.history.stop_saving").to_string()
            } else {
                t!("app.monitoring.history.start_saving").to_string()
            })
            .accessibility_label(if enabled {
                t!("app.monitoring.history.saving_on").to_string()
            } else {
                t!("app.monitoring.history.saving_off_label").to_string()
            })
            .when(enabled, |button| button.secondary())
            .when(!enabled, |button| button.ghost())
            .on_click(cx.listener(|this, _, _, cx| this.toggle_history(cx)));
        let clear = Button::new("monitoring-history-clear")
            .ghost()
            .xsmall()
            .icon(IconName::Trash)
            .label(t!("app.monitoring.actions.clear").to_string())
            .tooltip(t!("app.monitoring.actions.remove_history").to_string())
            .accessibility_label(t!("app.monitoring.history.clear_local").to_string())
            .disabled(self.history.points.is_empty())
            .on_click(cx.listener(|this, _, window, cx| this.confirm_clear_history(window, cx)));
        div()
            .id("monitoring-history-toolbar")
            .test_support()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .px_3()
            .py_2()
            .rounded(radius_lg)
            .bg(panel)
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(t!("app.monitoring.history.local_samples").to_string()),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child(t!("app.monitoring.history.numeric_note").to_string()),
            )
            .child(div().flex_1())
            .children(range_buttons)
            .child(retention_button)
            .child(saving)
            .child(clear)
    }

    fn render_node_table(&self, surfaces: Surfaces, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let count = self.nodes.data.as_ref().map(|nodes| nodes.len());
        let rows = self.node_table.read(cx).delegate().rows.len();
        let summary = count.map(|count| {
            if count == 1 {
                t!("app.monitoring.tables.node_one").to_string()
            } else {
                t!("app.monitoring.tables.node_count", count = count).to_string()
            }
        });
        div()
            .id("monitoring-nodes")
            .test_support()
            .flex()
            .flex_col()
            .flex_none()
            .gap_2()
            .p_3()
            .rounded(theme.radius_lg)
            .bg(surfaces.panel)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(t!("app.monitoring.tables.nodes").to_string()),
                    )
                    .child(div().flex_1())
                    .child({
                        let selected = self.selected_node.clone();
                        Button::new("monitoring-node-details")
                            .ghost()
                            .xsmall()
                            .label(t!("app.monitoring.actions.details").to_string())
                            .tooltip(t!("app.monitoring.actions.open_selected_node").to_string())
                            .accessibility_label(
                                t!("app.monitoring.actions.open_selected_node").to_string(),
                            )
                            .disabled(selected.is_none())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(id) = selected.clone() {
                                    this.open_node(id, cx);
                                }
                            }))
                    })
                    .when_some(summary, |row, summary| {
                        row.child(
                            div()
                                .id("monitoring-nodes-count")
                                .aria_label(summary.clone())
                                .test_support()
                                .text_xs()
                                .text_color(muted)
                                .child(summary),
                        )
                    }),
            )
            .child(
                div()
                    .id("monitoring-nodes-table")
                    .test_support()
                    // A bounded viewport for the virtualized rows; the table scrolls, not the
                    // page, when a cluster has more nodes than this shows.
                    .h(table_viewport_height(rows))
                    .child(
                        DataTable::new(&self.node_table)
                            .small()
                            .header_row_height(px(28.))
                            .stripe(true)
                            .accessibility_label(t!("app.monitoring.tables.nodes").to_string())
                            .scrollbar_visible(true, true),
                    ),
            )
    }

    /// The index table: merged slow-tick rows, largest first, filtered by name. It reports its own
    /// endpoint failures so a broken `_stats` does not hide the fast panels or the other half of
    /// the table.
    fn render_index_table(&self, surfaces: Surfaces, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let filtering = !self.index_filter.read(cx).value().trim().is_empty();
        let shown = self.index_table.read(cx).delegate().rows.len();
        let summary = index_summary(self.index_rows.len(), shown, filtering);
        let now = SystemTime::now();
        let issues = self.index_issues(now);
        let status = if issues.is_empty() {
            self.indices_at()
                .map(|at| t!("app.monitoring.age.updated", age = age_text(at, now)).to_string())
        } else {
            Some(issues.join(" · "))
        };
        let retry = self.slow_forbidden();
        div()
            .id("monitoring-indices")
            .test_support()
            .flex()
            .flex_col()
            .flex_none()
            .gap_2()
            .p_3()
            .rounded(theme.radius_lg)
            .bg(surfaces.panel)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(t!("app.monitoring.tables.indices").to_string()),
                    )
                    .child(div().flex_1())
                    .child({
                        let selected = self.selected_index.clone();
                        Button::new("monitoring-index-details")
                            .ghost()
                            .xsmall()
                            .label(t!("app.monitoring.actions.details").to_string())
                            .tooltip(t!("app.monitoring.actions.open_selected_index").to_string())
                            .accessibility_label(
                                t!("app.monitoring.actions.open_selected_index").to_string(),
                            )
                            .disabled(selected.is_none())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(name) = selected.clone() {
                                    this.open_index(name, cx);
                                }
                            }))
                    })
                    .child(
                        div()
                            .id("monitoring-indices-count")
                            .aria_label(summary.clone())
                            .test_support()
                            .text_xs()
                            .text_color(muted)
                            .child(summary),
                    )
                    .child(
                        div().w(px(180.)).child(
                            Input::new(&self.index_filter)
                                .small()
                                .prefix(Icon::new(IconName::Search).text_color(muted))
                                .cleanable(true)
                                .aria_label(t!("app.monitoring.filter.placeholder").to_string()),
                        ),
                    ),
            )
            .child(
                div()
                    .id("monitoring-indices-table")
                    .test_support()
                    // The rows scroll inside this viewport; the page itself scrolls through the
                    // charts and the two tables.
                    .h(table_viewport_height(shown))
                    .child(
                        DataTable::new(&self.index_table)
                            .small()
                            .header_row_height(px(28.))
                            .stripe(true)
                            .accessibility_label(t!("app.monitoring.tables.indices").to_string())
                            .scrollbar_visible(true, true),
                    ),
            )
            .when(status.is_some() || retry, |card| {
                card.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .id("monitoring-indices-status")
                                .aria_label(status.clone().unwrap_or_default())
                                .test_support()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(muted)
                                .child(status.unwrap_or_default()),
                        )
                        .when(retry, |row| {
                            row.child(
                                Button::new("monitoring-indices-retry")
                                    .ghost()
                                    .xsmall()
                                    .label(t!("app.monitoring.actions.retry").to_string())
                                    .accessibility_label(
                                        t!("app.monitoring.actions.retry_index_stats").to_string(),
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| this.retry(cx))),
                            )
                        }),
                )
            })
    }

    fn render_chart_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity();
        let current = self.window;
        let label = window_label(current);
        let window = Button::new("monitoring-window")
            .ghost()
            .small()
            .icon(IconName::ChartLine)
            .label(
                t!(
                    "app.monitoring.window.last_prefix",
                    span = window_short(current)
                )
                .to_string(),
            )
            .dropdown_caret(true)
            .tooltip(t!("app.monitoring.window.chart_window").to_string())
            .accessibility_label(
                t!("app.monitoring.window.chart_window_label", label = label).to_string(),
            )
            .dropdown_menu_with_anchor(Anchor::BottomRight, move |menu, _, _| {
                let menu = WINDOWS.iter().fold(menu, |menu, seconds| {
                    let entity = entity.clone();
                    let seconds = *seconds;
                    menu.item(
                        PopupMenuItem::new(window_text(seconds))
                            .checked(Duration::from_secs(seconds) == current)
                            .on_click(move |_, _, cx| {
                                entity.update(cx, |this, cx| {
                                    this.set_window(Duration::from_secs(seconds), cx)
                                })
                            }),
                    )
                });
                menu.check_side(Side::Right)
            });
        div()
            .id("monitoring-charts-header")
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(t!("app.monitoring.chart.performance").to_string()),
            )
            .child(div().flex_1())
            .child(window)
    }

    /// The metrics band: five equal cards in one rounded strip, separated by hairlines. Each card
    /// carries the same hierarchy — a colour dot and name, the newest figure, one secondary
    /// reading, then a sparkline that fills the card's lower half. The curves deliberately have no
    /// axes: the band answers "how is the cluster doing at a glance"; the latency charts below
    /// keep axes for reading exact values.
    fn render_vitals(
        &self,
        series: &ChartSeries,
        now: SystemTime,
        surfaces: Surfaces,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let theme = cx.theme();
        let border = theme.border;
        div()
            .id("monitoring-vitals")
            .test_support()
            .flex()
            .flex_none()
            .h(px(190.))
            .min_w_0()
            .rounded(theme.radius_lg)
            .bg(surfaces.panel)
            .overflow_hidden()
            .children(
                ChartKind::VITALS
                    .into_iter()
                    .enumerate()
                    .map(|(index, kind)| {
                        div()
                            .id(format!("monitoring-chart-{}", kind.slug()))
                            .test_support()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .when(index > 0, |card| card.border_l_1().border_color(border))
                            .child(self.render_vital_face(kind, series, cx))
                            .child(self.render_sparkline(kind, series, now, cx))
                    }),
            )
            .into_any_element()
    }

    /// A card's text: dot + name, the newest figure with a smaller unit, and one reading that
    /// gives the figure context (load under CPU, used/max under heap, and so on).
    fn render_vital_face(
        &self,
        kind: ChartKind,
        series: &ChartSeries,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let color = chart_color(kind, theme);
        let unit = kind.unit();
        let points = kind.points(series);
        let latest = points.last().map(|point| point.value);
        let latest_text = latest
            .map(|value| unit.value_text(value))
            .unwrap_or_else(|| "—".into());
        let (figure, suffix) = latest
            .map(|value| unit.figure(value))
            .unwrap_or_else(|| ("—".to_string(), ""));
        let reading = self.vital_reading(kind, series);
        div()
            .flex()
            .flex_col()
            .gap_1()
            .px_3()
            .pt_3()
            .min_w_0()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .child(div().flex_none().size(px(6.)).rounded_full().bg(color))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(muted)
                            .child(kind.title()),
                    ),
            )
            .child(
                div()
                    .id(format!("monitoring-vital-{}-value", kind.slug()))
                    .aria_label(latest_text)
                    .test_support()
                    .flex()
                    .items_baseline()
                    .gap_1()
                    .min_w_0()
                    .overflow_hidden()
                    .child(
                        div()
                            .text_size(px(30.))
                            .font_weight(FontWeight(330.))
                            .text_color(theme.foreground)
                            .child(figure),
                    )
                    .child(div().text_sm().text_color(muted).child(suffix)),
            )
            .child(
                div()
                    .id(format!("monitoring-vital-{}-reading", kind.slug()))
                    .aria_label(reading.clone())
                    .test_support()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .text_color(muted)
                    .child(reading),
            )
            .into_any_element()
    }

    /// The line under a card's figure. Percent cards read from the node that is under the most
    /// pressure for that metric, matching the curve; throughput cards state the average latency
    /// of the interval, which the rate alone does not show.
    fn vital_reading(&self, kind: ChartKind, series: &ChartSeries) -> SharedString {
        let nodes = self.nodes.data.as_deref().unwrap_or_default();
        match kind {
            ChartKind::Cpu => worst_node(nodes, |node| node.cpu_percent)
                .and_then(|node| node.load_average)
                .map(|load| {
                    t!("app.monitoring.vital.load", load = format!("{load:.2}")).to_string()
                })
                .unwrap_or_else(|| t!("app.monitoring.vital.load_none").to_string())
                .into(),
            ChartKind::Heap => worst_node(nodes, NodeSample::heap_used_percent)
                .and_then(|node| Some((node.heap_used_bytes?, node.heap_max_bytes?)))
                .map(|(used, max)| {
                    format!(
                        "{} / {}",
                        crate::targets::format_size(used),
                        crate::targets::format_size(max)
                    )
                })
                .unwrap_or_else(|| "—".to_string())
                .into(),
            ChartKind::Disk => worst_node(nodes, NodeSample::disk_used_percent)
                .and_then(|node| node.disk_available_bytes)
                .map(|free| {
                    t!(
                        "app.monitoring.vital.free",
                        size = crate::targets::format_size(free)
                    )
                    .to_string()
                })
                .unwrap_or_else(|| "—".to_string())
                .into(),
            ChartKind::Indexing => latency_reading(&series.indexing_latency),
            ChartKind::Search => latency_reading(&series.search_latency),
            ChartKind::IndexingLatency | ChartKind::SearchLatency => "".into(),
        }
    }

    /// The sparkline under a card's text. Two points are the minimum for a curve; with fewer the
    /// card says why, exactly as the charts did before the band existed.
    fn render_sparkline(
        &self,
        kind: ChartKind,
        series: &ChartSeries,
        now: SystemTime,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let color = chart_color(kind, theme);
        let unit = kind.unit();
        let points = kind.points(series);
        let latest_text = points
            .last()
            .map(|point| unit.value_text(point.value))
            .unwrap_or_else(|| "—".into());
        let message = self.empty_chart_message(kind, points);
        let chart = (points.len() >= 2).then(|| {
            let data = points.to_vec();
            let max = unit.domain_max().unwrap_or_else(|| rate_domain_max(&data));
            AreaChart::new(data)
                .id(format!("monitoring-chart-{}-line", kind.slug()))
                .accessibility_label(chart_label(kind, self.window, &latest_text))
                .name(kind.title())
                .interactive(true)
                .x(move |point| ago_label(point.at, now))
                .y(|point| point.value)
                .tooltip_title(move |point| age_text(point.at, now).into())
                .tooltip_value(move |_, _, value| unit.value_text(value))
                .stroke(color)
                .fill(linear_gradient(
                    180.,
                    linear_color_stop(color.opacity(0.28), 0.0),
                    linear_color_stop(color.opacity(0.0), 1.0),
                ))
                .natural()
                .x_axis(false)
                .y_axis(false)
                .grid(false)
                .y_domain(0.0, max)
                .appear_key(self.window.as_secs())
        });
        let scale_line = div().flex_none().mx_2().h(px(1.)).bg(linear_gradient(
            90.,
            linear_color_stop(color.opacity(0.0), 0.0),
            linear_color_stop(color.opacity(0.22), 1.0),
        ));
        let body = match chart {
            Some(chart) => div()
                .id(format!("monitoring-chart-{}-plot", kind.slug()))
                .test_support()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .px_2()
                .pb_2()
                .child(chart)
                .into_any_element(),
            None => div()
                .id(format!("monitoring-chart-{}-empty", kind.slug()))
                .aria_label(message.clone())
                .test_support()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .flex()
                .items_center()
                .justify_center()
                .child(div().text_xs().text_color(muted).child(message))
                .into_any_element(),
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .child(scale_line)
            .child(body)
            .into_any_element()
    }

    fn empty_chart_message(&self, kind: ChartKind, points: &[ChartPoint]) -> SharedString {
        if self.paused {
            return t!("app.monitoring.empty.paused").to_string().into();
        }
        if points.is_empty() {
            if self.samples.is_empty() {
                t!("app.monitoring.empty.first_sample").to_string()
            } else if kind.unit() != Unit::Percent && self.samples.len() == 1 {
                // A rate or an interval latency needs the sample before this one; a single
                // counter value has neither.
                t!("app.monitoring.empty.two_samples").to_string()
            } else {
                t!("app.monitoring.chart.no_data").to_string()
            }
        } else {
            t!("app.monitoring.empty.more_samples").to_string()
        }
        .into()
    }
}

/// The width reserved for the age text: room for the longest, "Stale · updated 59m ago".
const AGE_WIDTH_REMS: f32 = 10.5;

/// The header's age text, as its own view so a one-second tick redraws only it.
///
/// It reads its text from the page whenever it renders, so any page redraw and any tick agree. The
/// width is fixed: the text changes length as it ages, and a text that sized itself pushed the
/// controls beside it sideways each time.
struct AgeStatus {
    page: WeakEntity<Monitoring>,
    /// The text the last render drew, so a tick can tell whether anything would change.
    drawn: SharedString,
}

impl AgeStatus {
    fn new(page: WeakEntity<Monitoring>) -> Self {
        Self {
            page,
            drawn: SharedString::default(),
        }
    }

    /// Redraws only when `status` is not what is on screen.
    fn tick(&mut self, status: &SharedString, cx: &mut Context<Self>) {
        if *status != self.drawn {
            cx.notify();
        }
    }
}

impl Render for AgeStatus {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let status = self
            .page
            .read_with(cx, |page, _| page.header_status(SystemTime::now()))
            .unwrap_or_default();
        self.drawn = status.clone();
        div()
            .id("monitoring-updated")
            .aria_label(status.clone())
            .test_support()
            .flex_none()
            .w(rems(AGE_WIDTH_REMS))
            .whitespace_nowrap()
            .overflow_hidden()
            .text_xs()
            .text_color(cx.theme().muted_foreground)
            .child(status)
    }
}

impl Render for Monitoring {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Sampled before the theme borrows: the sample needs the app mutably.
        let sample = crate::motion::page_body("monitoring-body", self.detail.is_some(), window, cx);
        let offset = {
            let motion = cx.theme().motion_tokens();
            motion.distance_medium.to_pixels(window.rem_size())
        };
        let theme = cx.theme();
        let surfaces = Surfaces::new(theme);
        let body = match &self.detail {
            // The body must take the height the header leaves. Sized by its content instead, the
            // details' scroll area would be as tall as what it holds: nothing to scroll, no
            // scrollbar, and the page runs past the window's bottom.
            None => div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .gap_2()
                .child(self.render_health(surfaces, cx))
                .child(self.render_details(surfaces, cx))
                .into_any_element(),
            Some(Detail::Node(id)) => self.render_node_detail(id, surfaces, cx).into_any_element(),
            Some(Detail::Index(name)) => self
                .render_index_detail(name, surfaces, cx)
                .into_any_element(),
        };
        // A detail page rises into place; going back, the overview rises from the opposite side.
        // Only the body moves, so the header does not shift and the layout never changes. Each
        // curve ends exactly where the resting sample sits, so neither direction pops at the end.
        let (opacity, lift) = match sample.phase {
            PresencePhase::Entering => (sample.progress, offset * (1.0 - sample.progress)),
            PresencePhase::Exiting => (1.0 - sample.progress, -offset * sample.progress),
            // Present on a detail page and Absent on the overview are both at rest.
            _ => (1.0, px(0.0)),
        };
        div()
            .size_full()
            .id("monitoring-page")
            .test_support()
            .flex()
            .flex_col()
            .gap_2()
            .child(self.render_header(cx))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .top(lift)
                    .opacity(opacity)
                    .child(body),
            )
    }
}

/// The most alerts the bell's menu lists; the rest stay in the count line below them.
const ALERTS_IN_MENU: usize = 12;
/// The threshold and cooldown choices in the alert settings.
const ALERT_PERCENTS: [u32; 4] = [80, 85, 90, 95];
const ALERT_COOLDOWNS: [u64; 4] = [5, 15, 30, 60];

/// One alert as a sentence. The value is rounded: a threshold on a percentage needs no decimals.
fn alert_text(alert: &Alert) -> String {
    let node = alert.subject.as_deref().unwrap_or_default();
    let value = alert.value.unwrap_or_default();
    match alert.rule {
        AlertRule::ClusterRed => t!("app.monitoring.alerts.message.cluster_red").to_string(),
        AlertRule::UnassignedShards => t!(
            "app.monitoring.alerts.message.unassigned_shards",
            count = format!("{value:.0}")
        )
        .to_string(),
        AlertRule::NodeMissing => {
            t!("app.monitoring.alerts.message.node_missing", node = node).to_string()
        }
        AlertRule::HeapHigh => t!(
            "app.monitoring.alerts.message.heap_high",
            node = node,
            percent = format!("{value:.0}")
        )
        .to_string(),
        AlertRule::DiskHigh => t!(
            "app.monitoring.alerts.message.disk_high",
            node = node,
            percent = format!("{value:.0}")
        )
        .to_string(),
        AlertRule::Rejections => t!(
            "app.monitoring.alerts.message.rejections",
            count = format!("{value:.0}")
        )
        .to_string(),
    }
}

fn alert_rule_label(rule: AlertRule) -> String {
    match rule {
        AlertRule::ClusterRed => t!("app.monitoring.alerts.rule.cluster_red").to_string(),
        AlertRule::UnassignedShards => {
            t!("app.monitoring.alerts.rule.unassigned_shards").to_string()
        }
        AlertRule::NodeMissing => t!("app.monitoring.alerts.rule.node_missing").to_string(),
        AlertRule::HeapHigh => t!("app.monitoring.alerts.rule.heap_high").to_string(),
        AlertRule::DiskHigh => t!("app.monitoring.alerts.rule.disk_high").to_string(),
        AlertRule::Rejections => t!("app.monitoring.alerts.rule.rejections").to_string(),
    }
}

/// The bell's menu: recent alerts, then the actions on them, then the settings in a submenu.
#[allow(
    clippy::too_many_arguments,
    reason = "the menu builder is handed its inputs by value"
)]
fn alerts_menu(
    menu: PopupMenu,
    entity: &Entity<Monitoring>,
    config: AlertConfig,
    shown: &[Alert],
    total: usize,
    unread: usize,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let now = SystemTime::now();
    let mut menu = menu.scrollable(true).check_side(Side::Right);
    if shown.is_empty() {
        menu = menu.label(if config.enabled {
            t!("app.monitoring.alerts.none").to_string()
        } else {
            t!("app.monitoring.alerts.off").to_string()
        });
    }
    for alert in shown {
        menu = menu.label(format!(
            "{} · {}",
            alert_text(alert),
            age_text(alert.at, now)
        ));
    }
    if total > shown.len() {
        menu =
            menu.label(t!("app.monitoring.alerts.more", count = total - shown.len()).to_string());
    }
    let read = {
        let entity = entity.clone();
        PopupMenuItem::new(t!("app.monitoring.alerts.mark_read").to_string())
            .disabled(unread == 0)
            .on_click(move |_, _, cx| entity.update(cx, |this, cx| this.mark_alerts_read(cx)))
    };
    let clear = {
        let entity = entity.clone();
        PopupMenuItem::new(t!("app.monitoring.alerts.clear").to_string())
            .disabled(total == 0)
            .on_click(move |_, _, cx| entity.update(cx, |this, cx| this.clear_alerts(cx)))
    };
    let settings_entity = entity.clone();
    menu.separator().item(read).item(clear).separator().submenu(
        t!("app.monitoring.alerts.settings").to_string(),
        window,
        cx,
        move |menu, window, cx| alert_settings_menu(menu, &settings_entity, config, window, cx),
    )
}

fn alert_settings_menu(
    menu: PopupMenu,
    entity: &Entity<Monitoring>,
    config: AlertConfig,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let master = {
        let entity = entity.clone();
        PopupMenuItem::new(t!("app.monitoring.alerts.enabled").to_string())
            .checked(config.enabled)
            .on_click(move |_, _, cx| {
                entity.update(cx, |this, cx| {
                    this.update_alert_config(|config| config.enabled = !config.enabled, cx)
                })
            })
    };
    let mut menu = menu.check_side(Side::Right).item(master).separator();
    for rule in AlertRule::ALL {
        let entity = entity.clone();
        menu = menu.item(
            PopupMenuItem::new(alert_rule_label(rule))
                .checked(config.is_rule_enabled(rule))
                .disabled(!config.enabled)
                .on_click(move |_, _, cx| {
                    entity.update(cx, |this, cx| {
                        this.update_alert_config(
                            |config| {
                                let on = config.is_rule_enabled(rule);
                                config.set_rule_enabled(rule, !on);
                            },
                            cx,
                        )
                    })
                }),
        );
    }
    let heap_entity = entity.clone();
    let disk_entity = entity.clone();
    let cooldown_entity = entity.clone();
    menu.separator()
        .submenu(
            t!(
                "app.monitoring.alerts.heap_threshold",
                percent = config.heap_percent
            )
            .to_string(),
            window,
            cx,
            move |menu, _, _| {
                percent_menu(menu, &heap_entity, config.heap_percent, |config, value| {
                    config.heap_percent = value
                })
            },
        )
        .submenu(
            t!(
                "app.monitoring.alerts.disk_threshold",
                percent = config.disk_percent
            )
            .to_string(),
            window,
            cx,
            move |menu, _, _| {
                percent_menu(menu, &disk_entity, config.disk_percent, |config, value| {
                    config.disk_percent = value
                })
            },
        )
        .submenu(
            t!(
                "app.monitoring.alerts.cooldown",
                minutes = config.cooldown_minutes
            )
            .to_string(),
            window,
            cx,
            move |menu, _, _| {
                let menu = menu.check_side(Side::Right);
                ALERT_COOLDOWNS.iter().fold(menu, |menu, minutes| {
                    let entity = cooldown_entity.clone();
                    let minutes = *minutes;
                    menu.item(
                        PopupMenuItem::new(
                            t!("app.monitoring.alerts.minutes", count = minutes).to_string(),
                        )
                        .checked(config.cooldown_minutes == minutes)
                        .on_click(move |_, _, cx| {
                            entity.update(cx, |this, cx| {
                                this.update_alert_config(
                                    |config| config.cooldown_minutes = minutes,
                                    cx,
                                )
                            })
                        }),
                    )
                })
            },
        )
}

/// A list of percentages to pick a threshold from. `set` writes the choice into the config.
fn percent_menu(
    menu: PopupMenu,
    entity: &Entity<Monitoring>,
    current: f64,
    set: fn(&mut AlertConfig, f64),
) -> PopupMenu {
    ALERT_PERCENTS
        .iter()
        .fold(menu.check_side(Side::Right), |menu, percent| {
            let entity = entity.clone();
            let value = f64::from(*percent);
            menu.item(
                PopupMenuItem::new(format!("{percent}%"))
                    .checked((current - value).abs() < f64::EPSILON)
                    .on_click(move |_, _, cx| {
                        entity.update(cx, |this, cx| {
                            this.update_alert_config(|config| set(config, value), cx)
                        })
                    }),
            )
        })
}

/// The failure text for one endpoint, naming whether old data is still on screen.
fn issue<T>(label: &str, endpoint: &Endpoint<T>) -> Option<SharedString> {
    let error = endpoint.error.as_ref()?;
    let state = if endpoint.data.is_some() {
        t!("app.monitoring.status.is_stale")
    } else {
        t!("app.monitoring.status.is_unavailable")
    };
    Some(
        t!(
            "app.monitoring.errors.issue",
            label = label,
            state = state,
            reason = error.reason()
        )
        .to_string()
        .into(),
    )
}

/// The failure text for one slow endpoint, including when it last succeeded so the index table
/// can say how old the half of its data is.
fn endpoint_issue<T>(label: &str, endpoint: &Endpoint<T>, now: SystemTime) -> Option<SharedString> {
    let error = endpoint.error.as_ref()?;
    let state = if endpoint.data.is_some() {
        t!("app.monitoring.status.is_stale")
    } else {
        t!("app.monitoring.status.is_unavailable")
    };
    let last = endpoint
        .last_success
        .map(|at| {
            t!(
                "app.monitoring.errors.last_success",
                age = age_text(at, now)
            )
            .to_string()
        })
        .unwrap_or_default();
    Some(
        t!(
            "app.monitoring.errors.issue",
            label = label,
            state = state,
            reason = format!("{}{last}", error.reason())
        )
        .to_string()
        .into(),
    )
}

/// The row count above the index table. While filtering it also states the total, so a narrowed
/// table does not look like a smaller cluster.
fn index_summary(total: usize, shown: usize, filtering: bool) -> String {
    let word = if total == 1 {
        t!("app.monitoring.tables.index_one").to_string()
    } else {
        t!("app.monitoring.tables.index_other").to_string()
    };
    if filtering {
        t!(
            "app.monitoring.tables.summary_shown",
            shown = shown,
            total = total,
            word = word
        )
        .to_string()
    } else {
        t!(
            "app.monitoring.tables.summary_total",
            total = total,
            word = word
        )
        .to_string()
    }
}

fn metric(
    label: impl Into<SharedString>,
    value: String,
    color: Hsla,
    muted: Hsla,
) -> gpui_kit::AnyElement {
    div()
        .flex()
        .items_center()
        .gap_1()
        .child(div().text_xs().text_color(muted).child(label.into()))
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .text_color(color)
                .child(value),
        )
        .into_any_element()
}

/// How long ago `at` was, short enough for the header's right edge.
fn age_text(at: SystemTime, now: SystemTime) -> String {
    let seconds = now.duration_since(at).unwrap_or_default().as_secs();
    if seconds == 0 {
        t!("app.monitoring.age.just_now").to_string()
    } else if seconds < 60 {
        t!("app.monitoring.age.seconds_ago", seconds = seconds).to_string()
    } else if seconds < 3_600 {
        t!("app.monitoring.age.minutes_ago", minutes = seconds / 60).to_string()
    } else {
        t!("app.monitoring.age.hours_ago", hours = seconds / 3_600).to_string()
    }
}

/// How a bucket of stored samples collapses into one chart point.
#[derive(Clone, Copy)]
enum Bucket {
    /// Percentages keep the worst node's value over the bucket.
    Max,
    /// Throughput and latency are averaged, so a single bucket does not read like a burst.
    Mean,
}

/// Applies the live chart budget to a set of series. The budget is shared, so every chart in a
/// card keeps the same time granularity.
fn aggregate_live(fields: &mut [(&mut Vec<ChartPoint>, Bucket)]) {
    for (points, bucket) in fields {
        **points = downsample(std::mem::take(*points), MAX_LIVE_CHART_POINTS, *bucket);
    }
}

/// Reduces a series to at most `max` points. The first and last samples are always inside the
/// result, so the chart still covers the selected range.
fn downsample(points: Vec<ChartPoint>, max: usize, bucket: Bucket) -> Vec<ChartPoint> {
    let max = max.max(2);
    if points.len() <= max {
        return points;
    }
    let first = points[0].at;
    let span = points
        .last()
        .and_then(|last| last.at.duration_since(first).ok())
        .unwrap_or_default();
    let width = (span.as_millis() as f64 / (max - 1) as f64).max(1.0);
    let mut out = Vec::with_capacity(max);
    let mut slot = 0usize;
    let (mut sum, mut peak, mut count) = (0.0_f64, f64::MIN, 0usize);
    let flush = |out: &mut Vec<ChartPoint>, slot: usize, sum: f64, peak: f64, count: usize| {
        if count == 0 {
            return;
        }
        let value = match bucket {
            Bucket::Max => peak,
            Bucket::Mean => sum / count as f64,
        };
        let offset = slot as f64 * width;
        let at = first + Duration::from_millis(offset as u64);
        out.push(ChartPoint { at, value });
    };
    for point in points {
        let offset = point
            .at
            .duration_since(first)
            .unwrap_or_default()
            .as_millis() as f64;
        let next = ((offset / width).floor() as usize).min(max - 1);
        if next != slot {
            flush(&mut out, slot, sum, peak, count);
            slot = next;
            sum = 0.0;
            peak = f64::MIN;
            count = 0;
        }
        sum += point.value;
        peak = peak.max(point.value);
        count += 1;
    }
    flush(&mut out, slot, sum, peak, count);
    out
}

fn push_history_point(target: &mut Vec<ChartPoint>, at: SystemTime, value: Option<f64>) {
    if let Some(value) = finite(value) {
        target.push(ChartPoint { at, value });
    }
}

/// Builds the History view's chart series from stored samples. The points were filtered by range
/// when read, and live points are filtered again here; bucketing happens after both so the shape
/// does not depend on whether the view was opened before or after the samples were written.
fn history_series(points: &[HistoryPoint], range: HistoryRange, now: SystemTime) -> ChartSeries {
    let since = now.checked_sub(range.duration()).map_or(0, unix_millis);
    let mut series = ChartSeries::default();
    for point in points.iter().filter(|point| point.at >= since) {
        let at = from_unix_millis(point.at);
        push_history_point(&mut series.cpu, at, point.cpu_percent);
        push_history_point(&mut series.heap, at, point.heap_percent);
        push_history_point(&mut series.disk, at, point.disk_percent);
        push_history_point(&mut series.indexing, at, point.indexing_per_sec);
        push_history_point(&mut series.search, at, point.search_per_sec);
        push_history_point(&mut series.indexing_latency, at, point.indexing_latency_ms);
        push_history_point(&mut series.search_latency, at, point.search_latency_ms);
    }
    let max = MAX_HISTORY_CHART_POINTS;
    series.cpu = downsample(std::mem::take(&mut series.cpu), max, Bucket::Max);
    series.heap = downsample(std::mem::take(&mut series.heap), max, Bucket::Max);
    series.disk = downsample(std::mem::take(&mut series.disk), max, Bucket::Max);
    series.indexing = downsample(std::mem::take(&mut series.indexing), max, Bucket::Mean);
    series.search = downsample(std::mem::take(&mut series.search), max, Bucket::Mean);
    series.indexing_latency = downsample(
        std::mem::take(&mut series.indexing_latency),
        max,
        Bucket::Mean,
    );
    series.search_latency = downsample(
        std::mem::take(&mut series.search_latency),
        max,
        Bucket::Mean,
    );
    series
}

/// A compact duration for the History summary: `45s`, `12m`, `3h 10m`, `2d 4h`.
fn span_figure(span: Duration) -> String {
    let seconds = span.as_secs();
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3_600 {
        format!("{}m", seconds / 60)
    } else if seconds < 48 * 3_600 {
        let (hours, minutes) = (seconds / 3_600, (seconds % 3_600) / 60);
        if minutes > 0 {
            format!("{hours}h {minutes}m")
        } else {
            format!("{hours}h")
        }
    } else {
        let (days, hours) = (seconds / 86_400, (seconds % 86_400) / 3_600);
        if hours > 0 {
            format!("{days}d {hours}h")
        } else {
            format!("{days}d")
        }
    }
}

/// Builds the five chart series from the sample buffer.
///
/// The window is measured back from the newest sample rather than from now, so pausing keeps
/// the sampled span on screen instead of sliding into an empty window as wall-clock time passes.
/// A rate at the window's first sample still uses the sample before it, so the line does not
/// start with a gap that the buffer could have filled.
fn chart_series(samples: &VecDeque<ClusterSample>, window: Duration) -> ChartSeries {
    let mut series = ChartSeries::default();
    let Some(latest) = samples.back() else {
        return series;
    };
    let start = latest.at.checked_sub(window);
    let mut previous: Option<&ClusterSample> = None;
    for sample in samples {
        let in_window = start.is_none_or(|start| sample.at >= start);
        if in_window {
            if let Some(value) = max_cpu_percent(&sample.nodes) {
                series.cpu.push(ChartPoint {
                    at: sample.at,
                    value,
                });
            }
            if let Some(value) = max_heap_used_percent(&sample.nodes) {
                series.heap.push(ChartPoint {
                    at: sample.at,
                    value,
                });
            }
            if let Some(value) = max_disk_used_percent(&sample.nodes) {
                series.disk.push(ChartPoint {
                    at: sample.at,
                    value,
                });
            }
        }
        if let Some(previous) = previous {
            let elapsed = sample.at.duration_since(previous.at).unwrap_or_default();
            let rates = rates(&previous.nodes, &sample.nodes, elapsed);
            if in_window {
                if let Some(value) = rates.indexing_per_sec {
                    series.indexing.push(ChartPoint {
                        at: sample.at,
                        value,
                    });
                }
                if let Some(value) = rates.search_per_sec {
                    series.search.push(ChartPoint {
                        at: sample.at,
                        value,
                    });
                }
                if let Some(value) = rates.indexing_latency_ms {
                    series.indexing_latency.push(ChartPoint {
                        at: sample.at,
                        value,
                    });
                }
                if let Some(value) = rates.search_latency_ms {
                    series.search_latency.push(ChartPoint {
                        at: sample.at,
                        value,
                    });
                }
            }
        }
        previous = Some(sample);
    }
    series.aggregate();
    series
}

/// The values one node's detail page draws over the retained fast samples. Rates come from each
/// consecutive pair, so the first sample contributes no rate point.
#[derive(Default)]
struct NodeSeries {
    cpu: Vec<ChartPoint>,
    heap: Vec<ChartPoint>,
    disk: Vec<ChartPoint>,
    gc: Vec<ChartPoint>,
    indexing: Vec<ChartPoint>,
    search: Vec<ChartPoint>,
    indexing_latency: Vec<ChartPoint>,
    search_latency: Vec<ChartPoint>,
    io_read_ops: Vec<ChartPoint>,
    io_write_ops: Vec<ChartPoint>,
}

impl NodeSeries {
    fn aggregate(&mut self) {
        aggregate_live(&mut [
            (&mut self.cpu, Bucket::Max),
            (&mut self.heap, Bucket::Max),
            (&mut self.disk, Bucket::Max),
            (&mut self.gc, Bucket::Max),
            (&mut self.indexing, Bucket::Mean),
            (&mut self.search, Bucket::Mean),
            (&mut self.indexing_latency, Bucket::Mean),
            (&mut self.search_latency, Bucket::Mean),
            (&mut self.io_read_ops, Bucket::Mean),
            (&mut self.io_write_ops, Bucket::Mean),
        ]);
    }
}

/// Builds one node's series. The window is measured back from the newest sample, matching the
/// overview charts, so pausing keeps the sampled span on screen.
fn node_series(samples: &VecDeque<ClusterSample>, id: &str, window: Duration) -> NodeSeries {
    let mut series = NodeSeries::default();
    let Some(latest) = samples.back() else {
        return series;
    };
    let start = latest.at.checked_sub(window);
    let mut previous: Option<&ClusterSample> = None;
    for sample in samples {
        let in_window = start.is_none_or(|start| sample.at >= start);
        let node = sample.nodes.iter().find(|node| node.id == id);
        if in_window && let Some(node) = node {
            if let Some(value) = finite(node.cpu_percent) {
                series.cpu.push(ChartPoint {
                    at: sample.at,
                    value,
                });
            }
            if let Some(value) = finite(node.heap_used_percent()) {
                series.heap.push(ChartPoint {
                    at: sample.at,
                    value,
                });
            }
            if let Some(value) = finite(node.disk_used_percent()) {
                series.disk.push(ChartPoint {
                    at: sample.at,
                    value,
                });
            }
        }
        if in_window && let Some(previous) = previous {
            let rates = node_rates(
                &previous.nodes,
                &sample.nodes,
                sample.at.duration_since(previous.at).unwrap_or_default(),
            );
            if let Some(rate) = rates.get(id) {
                for (target, value) in [
                    (&mut series.indexing, rate.indexing_per_sec),
                    (&mut series.search, rate.search_per_sec),
                    (&mut series.indexing_latency, rate.indexing_latency_ms),
                    (&mut series.search_latency, rate.search_latency_ms),
                    (&mut series.gc, rate.gc_percent),
                    (&mut series.io_read_ops, rate.io_read_ops_per_sec),
                    (&mut series.io_write_ops, rate.io_write_ops_per_sec),
                ] {
                    if let Some(value) = finite(value) {
                        target.push(ChartPoint {
                            at: sample.at,
                            value,
                        });
                    }
                }
            }
        }
        previous = Some(sample);
    }
    series.aggregate();
    series
}

/// One index's rate series, built from its retained slow-sample points.
#[derive(Default)]
struct IndexSeries {
    indexing: Vec<ChartPoint>,
    search: Vec<ChartPoint>,
    indexing_latency: Vec<ChartPoint>,
    search_latency: Vec<ChartPoint>,
}

impl IndexSeries {
    fn aggregate(&mut self) {
        aggregate_live(&mut [
            (&mut self.indexing, Bucket::Mean),
            (&mut self.search, Bucket::Mean),
            (&mut self.indexing_latency, Bucket::Mean),
            (&mut self.search_latency, Bucket::Mean),
        ]);
    }
}

fn index_series(points: Option<&VecDeque<IndexPoint>>, window: Duration) -> IndexSeries {
    let mut series = IndexSeries::default();
    let Some(points) = points else {
        return series;
    };
    let Some(latest) = points.back() else {
        return series;
    };
    let start = latest.at.checked_sub(window);
    for point in points {
        if start.is_some_and(|start| point.at < start) {
            continue;
        }
        for (target, value) in [
            (&mut series.indexing, point.indexing_per_sec),
            (&mut series.search, point.search_per_sec),
            (&mut series.indexing_latency, point.indexing_latency_ms),
            (&mut series.search_latency, point.search_latency_ms),
        ] {
            if let Some(value) = finite(value) {
                target.push(ChartPoint {
                    at: point.at,
                    value,
                });
            }
        }
    }
    series.aggregate();
    series
}

/// Appends the rows' rates to the retained history. A repeated call for the same slow sample is
/// ignored, entries for indices that disappeared are dropped, and the number of tracked indices
/// and points per index stay bounded. The open index is always tracked, even when a very large
/// cluster would otherwise leave it out.
fn record_index_points(
    history: &mut HashMap<String, VecDeque<IndexPoint>>,
    rows: &[IndexRow],
    at: SystemTime,
    selected: Option<&str>,
) {
    let live: HashSet<&str> = rows.iter().map(|row| row.name.as_str()).collect();
    history.retain(|name, _| live.contains(name.as_str()));
    for (rank, row) in rows.iter().enumerate() {
        if rank >= MAX_TRACKED_INDICES && selected != Some(row.name.as_str()) {
            continue;
        }
        let point = IndexPoint {
            at,
            indexing_per_sec: finite(row.indexing_per_sec),
            search_per_sec: finite(row.search_per_sec),
            indexing_latency_ms: finite(row.indexing_latency_ms),
            search_latency_ms: finite(row.search_latency_ms),
        };
        if point.indexing_per_sec.is_none()
            && point.search_per_sec.is_none()
            && point.indexing_latency_ms.is_none()
            && point.search_latency_ms.is_none()
        {
            // The first slow sample has counters but no earlier sample to compare with, so there
            // is no rate to draw yet.
            continue;
        }
        let points = history.entry(row.name.clone()).or_default();
        if points.back().is_some_and(|point| point.at == at) {
            continue;
        }
        points.push_back(point);
        while points.len() > MAX_INDEX_SAMPLES {
            points.pop_front();
        }
    }
}

/// Turns one node stats response into table rows. Names, roles and percentages come straight from
/// the response; rates come from compare-with-the-previous-sample and are absent for a node
/// without counter history. Rows are sorted by name so a response's object order cannot make the
/// table jump between ticks.
fn node_rows(
    nodes: &[NodeSample],
    rates: &HashMap<String, es_client::monitoring::Rates>,
) -> Vec<NodeRow> {
    let mut rows: Vec<NodeRow> = nodes
        .iter()
        .map(|node| {
            let rate = rates.get(&node.id);
            NodeRow {
                id: node.id.clone(),
                name: node.name.clone().unwrap_or_else(|| node.id.clone()).into(),
                roles: node.roles.join(", ").into(),
                cpu: finite(node.cpu_percent),
                load: finite(node.load_average),
                heap: finite(node.heap_used_percent()),
                disk: finite(node.disk_used_percent()),
                gc: rate.and_then(|rate| finite(rate.gc_percent)),
                rejected: rate.and_then(|rate| finite(rate.rejected_per_sec)),
                indexing: rate.and_then(|rate| finite(rate.indexing_per_sec)),
                search: rate.and_then(|rate| finite(rate.search_per_sec)),
            }
        })
        .collect();
    rows.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
    rows
}

/// Keeps a metric from making a cell say `NaN` or `inf`.
fn finite(value: Option<f64>) -> Option<f64> {
    value.filter(|value| value.is_finite())
}

/// Whether the node table should use its narrow column set.
fn is_compact(viewport_width: Pixels) -> bool {
    viewport_width < COMPACT_WIDTH
}

fn window_label(window: Duration) -> String {
    window_text(window.as_secs())
}

/// The dropdown label for a chart window.
fn window_text(seconds: u64) -> String {
    match seconds {
        60 => t!("app.monitoring.window.last_1_minute").to_string(),
        300 => t!("app.monitoring.window.last_5_minutes").to_string(),
        900 => t!("app.monitoring.window.last_15_minutes").to_string(),
        1_800 => t!("app.monitoring.window.last_30_minutes").to_string(),
        _ => t!("app.monitoring.window.last_1_hour").to_string(),
    }
}

/// What a screen reader hears for a chart. It names the metric, its aggregation, the visible span
/// and the newest value, none of which the drawn line conveys without sight.
fn chart_label(kind: ChartKind, window: Duration, latest: &str) -> String {
    t!(
        "app.monitoring.chart.label",
        heading = kind.heading(),
        span = window_span(window),
        latest = latest
    )
    .to_string()
}

fn window_short(window: Duration) -> &'static str {
    match window.as_secs() {
        60 => "1m",
        900 => "15m",
        1_800 => "30m",
        3_600 => "1h",
        _ => "1h",
    }
}

/// The span as it reads inside a sentence, such as the chart's accessibility label.
fn window_span(window: Duration) -> String {
    match window.as_secs() {
        60 => t!("app.monitoring.window.span_1_minute").to_string(),
        900 => t!("app.monitoring.window.span_15_minutes").to_string(),
        1_800 => t!("app.monitoring.window.span_30_minutes").to_string(),
        _ => t!("app.monitoring.window.span_1_hour").to_string(),
    }
}

/// The x-axis label of a point, relative to now. Relative labels match the header and keep the
/// chart free of a timezone/date-formatting dependency; the exact age is repeated in the tooltip.
fn ago_label(at: SystemTime, now: SystemTime) -> SharedString {
    let seconds = now.duration_since(at).unwrap_or_default().as_secs();
    if seconds == 0 {
        t!("app.monitoring.window.now").to_string().into()
    } else if seconds < 60 {
        format!("-{seconds}s").into()
    } else if seconds < 3_600 {
        format!("-{}m", seconds / 60).into()
    } else {
        format!("-{}h", seconds / 3_600).into()
    }
}

/// The throughput axis ceiling. Zero rates would collapse a fitted domain to nothing, so the
/// axis always has at least one unit of height.
fn rate_domain_max(points: &[ChartPoint]) -> f64 {
    points
        .iter()
        .map(|point| point.value)
        .filter(|value| value.is_finite())
        .fold(0.0, f64::max)
        .max(1.0)
}

/// Each metric keeps one theme colour across the band and its latency chart, so a green line
/// always means indexing and a pink one always means search.
fn chart_color(kind: ChartKind, theme: &gpui_kit::component::Theme) -> Hsla {
    crate::appearance::chart_tone(kind.palette_index(), theme.is_dark())
}

/// The node with the highest value for `metric`, ignoring missing and non-finite values. The
/// band's readings use the same "worst node" rule as its curves.
fn worst_node(
    nodes: &[NodeSample],
    metric: impl Fn(&NodeSample) -> Option<f64>,
) -> Option<&NodeSample> {
    nodes
        .iter()
        .filter_map(|node| {
            metric(node)
                .filter(|value| value.is_finite())
                .map(|value| (value, node))
        })
        .max_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, node)| node)
}

fn latency_reading(points: &[ChartPoint]) -> SharedString {
    match points.last() {
        Some(point) => t!(
            "app.monitoring.chart.avg",
            value = Unit::Milliseconds.value_text(point.value)
        )
        .to_string()
        .into(),
        None => t!("app.monitoring.chart.avg_none").to_string().into(),
    }
}

/// The endpoints of one tick. They are independent: a failed health call still lets node stats
/// update, and a failed `_stats` still leaves per-index health on screen.
async fn fetch(http: Arc<Client>, wants: Wants, cx: &mut AsyncApp) -> Fetched {
    let slow_attempted = wants.stats || wants.index_health;
    let cluster_privilege = t!("app.monitoring.errors.cluster_privilege").to_string();
    let index_privilege = t!("app.monitoring.errors.index_privilege").to_string();
    let (health, nodes, stats, index_health) = futures::join!(
        fetch_endpoint(
            http.clone(),
            wants.health,
            health_request(),
            &cluster_privilege
        ),
        fetch_endpoint(
            http.clone(),
            wants.nodes,
            nodes_request(),
            &cluster_privilege
        ),
        fetch_endpoint(
            http.clone(),
            wants.stats,
            stats_request(),
            // `_stats` is an index-level endpoint and needs monitor on the indices, not only on
            // the cluster.
            &index_privilege
        ),
        fetch_endpoint(
            http.clone(),
            wants.index_health,
            index_health_request(),
            &cluster_privilege
        ),
    );
    // Parsing runs off the UI thread. The bodies are moved, not borrowed, so the await can cross
    // back to the entity update without keeping the response alive.
    let (health, nodes, stats, index_health) = cx
        .background_spawn(async move {
            let health = health.map(|result| {
                result.and_then(|body| {
                    parse_health(&body).ok_or_else(|| {
                        FetchFailure::Transient(
                            t!("app.monitoring.errors.health_not_json")
                                .to_string()
                                .into(),
                        )
                    })
                })
            });
            let nodes = nodes.map(|result| result.and_then(|body| parse_nodes_body(&body)));
            let stats = stats.map(|result| result.and_then(|body| parse_stats_body(&body)));
            let index_health =
                index_health.map(|result| result.and_then(|body| parse_index_health_body(&body)));
            (health, nodes, stats, index_health)
        })
        .await;
    Fetched {
        health,
        nodes,
        stats,
        index_health,
        slow_attempted,
    }
}

/// One endpoint call, or `None` when this tick does not want it.
async fn fetch_endpoint(
    http: Arc<Client>,
    wanted: bool,
    request: Request,
    privilege: &str,
) -> Option<Result<String, FetchFailure>> {
    if !wanted {
        return None;
    }
    Some(classify(http.send(request).await, privilege))
}

/// Turns the transport result into a body or a classified failure. Non-2xx responses are not
/// transport errors in `es-client`, so the status has to be read here.
fn classify(
    result: Result<Response, es_client::Error>,
    privilege: &str,
) -> Result<String, FetchFailure> {
    match result {
        Ok(response) if (200..300).contains(&response.status) => Ok(response.body),
        Ok(response) if response.status == 401 => Err(FetchFailure::Forbidden(
            t!("app.monitoring.errors.http_401").to_string().into(),
        )),
        // Which privilege is missing depends on the endpoint, so the caller names it.
        Ok(response) if response.status == 403 => Err(FetchFailure::Forbidden(
            t!("app.monitoring.errors.http_403", privilege = privilege)
                .to_string()
                .into(),
        )),
        Ok(response) => Err(FetchFailure::Transient(
            format!("HTTP {}", response.status).into(),
        )),
        Err(error) => Err(FetchFailure::Transient(error.reason().into())),
    }
}

/// A node stats response always carries a `nodes` object. The parser maps a malformed body to an
/// empty list, which would otherwise read as a healthy cluster with no nodes.
fn parse_nodes_body(body: &str) -> Result<Vec<NodeSample>, FetchFailure> {
    let value: serde_json::Value = serde_json::from_str(body).map_err(|_| {
        FetchFailure::Transient(
            t!("app.monitoring.errors.nodes_not_json")
                .to_string()
                .into(),
        )
    })?;
    if !value.get("nodes").is_some_and(serde_json::Value::is_object) {
        return Err(FetchFailure::Transient(
            t!("app.monitoring.errors.nodes_no_nodes")
                .to_string()
                .into(),
        ));
    }
    Ok(parse_nodes_stats(body))
}

/// An index stats response always carries an `indices` object, empty on a cluster with no index.
/// Requiring it keeps a malformed body from reading as a cluster with no indices.
fn parse_stats_body(body: &str) -> Result<StatsSample, FetchFailure> {
    let value: serde_json::Value = serde_json::from_str(body).map_err(|_| {
        FetchFailure::Transient(
            t!("app.monitoring.errors.stats_not_json")
                .to_string()
                .into(),
        )
    })?;
    if !value
        .get("indices")
        .is_some_and(serde_json::Value::is_object)
    {
        return Err(FetchFailure::Transient(
            t!("app.monitoring.errors.stats_no_indices")
                .to_string()
                .into(),
        ));
    }
    Ok(parse_stats(body))
}

/// Per-index health is filtered to `indices`, so that key is the whole body. The same shape check
/// as the other slow endpoint keeps a bad response from looking like an empty cluster.
fn parse_index_health_body(body: &str) -> Result<HashMap<String, IndexHealth>, FetchFailure> {
    let value: serde_json::Value = serde_json::from_str(body).map_err(|_| {
        FetchFailure::Transient(
            t!("app.monitoring.errors.index_health_not_json")
                .to_string()
                .into(),
        )
    })?;
    if !value
        .get("indices")
        .is_some_and(serde_json::Value::is_object)
    {
        return Err(FetchFailure::Transient(
            t!("app.monitoring.errors.index_health_no_indices")
                .to_string()
                .into(),
        ));
    }
    Ok(parse_index_health(body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::WaitForWindow as _;
    use es_client::monitoring::IndexStatsRow;
    use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
    use gpui_kit::{AnyWindowHandle, Entity, TestAppContext, size};
    use httpmock::prelude::*;
    use std::cell::Cell;
    use std::rc::Rc;

    fn sample() -> HealthSample {
        HealthSample {
            status: HealthStatus::Green,
            nodes: Some(3),
            data_nodes: Some(3),
            active_primary_shards: Some(21),
            active_shards: Some(42),
            relocating_shards: Some(0),
            initializing_shards: Some(0),
            unassigned_shards: Some(0),
            pending_tasks: Some(0),
            active_shards_percent: Some(100.0),
        }
    }

    fn node(
        id: &str,
        cpu: f64,
        heap: f64,
        disk_used: u64,
        disk_total: u64,
        indexing: u64,
        search: u64,
    ) -> NodeSample {
        NodeSample {
            id: id.into(),
            cpu_percent: Some(cpu),
            heap_percent: Some(heap),
            heap_used_bytes: None,
            heap_max_bytes: None,
            disk_total_bytes: Some(disk_total),
            disk_available_bytes: Some(disk_total - disk_used),
            indexing_total: Some(indexing),
            search_total: Some(search),
            ..NodeSample::default()
        }
    }

    fn cluster_sample(at: SystemTime, nodes: Vec<NodeSample>) -> ClusterSample {
        ClusterSample {
            at,
            health: sample(),
            nodes,
        }
    }

    /// A node with every column present, for the table tests.
    fn named(id: &str, name: &str) -> NodeSample {
        NodeSample {
            id: id.into(),
            name: Some(name.into()),
            roles: vec!["data".into(), "ingest".into()],
            cpu_percent: Some(40.0),
            heap_percent: Some(50.0),
            disk_total_bytes: Some(100),
            disk_available_bytes: Some(40),
            indexing_total: Some(100),
            search_total: Some(50),
            ..NodeSample::default()
        }
    }

    fn page(cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<Monitoring>) {
        cx.update(gpui_kit::init);
        cx.update(|cx| {
            gpui_kit::open_window(Default::default(), cx, |window, cx| {
                cx.new(|cx| Monitoring::new(window, cx))
            })
        })
        .wait(cx)
    }

    /// A node's id and roles sit on their own row under its name, not trailing it as one string
    /// that runs across the window.
    #[gpui_kit::test]
    fn a_node_header_lists_the_roles_under_the_name(cx: &mut TestAppContext) {
        let (window, page) = page(cx);
        cx.simulate_window_resize(window, size(px(1280.), px(801.)));
        cx.update_window(window, |_, window, cx| {
            let now = SystemTime::now();
            page.update(cx, |page, cx| {
                let mut node = named("n1", "Alpha");
                node.roles = ["data", "data_hot", "ingest", "master", "ml"]
                    .into_iter()
                    .map(str::to_owned)
                    .collect();
                page.nodes.apply(Ok(vec![node]), now);
                page.sync_nodes(Some(&[]), None, now, cx);
                page.open_node("n1".into(), cx);
                cx.notify();
            });
            window.render_frame(cx);
            let header = window.find("monitoring-detail-header").bounds();
            let title = window.find("monitoring-detail-title").bounds();
            let meta = window.find("monitoring-detail-meta").bounds();
            let id = window.find("monitoring-node-id").bounds();
            assert!(
                meta.origin.y >= title.bottom(),
                "the metadata row starts below the title: title bottom {:?}, meta top {:?}",
                title.bottom(),
                meta.origin.y
            );
            assert!(meta.bottom() <= header.bottom());
            assert_eq!(
                meta.origin.x, title.origin.x,
                "the metadata row shares the title's left edge"
            );
            assert!(
                id.size.width < meta.size.width,
                "the id is one chip, not a string across the row"
            );
        })
        .unwrap();
    }

    /// A long index name gives way to the health chip instead of pushing it out of the header.
    #[gpui_kit::test]
    fn a_long_index_name_truncates_before_the_health_chip(cx: &mut TestAppContext) {
        let (window, page) = page(cx);
        cx.simulate_window_resize(window, size(px(1280.), px(801.)));
        let long = format!("logs-{}", "x".repeat(260));
        cx.update_window(window, |_, window, cx| {
            page.update(cx, |page, cx| {
                page.detail = Some(Detail::Index(long.clone()));
                page.index_rows = vec![IndexRow {
                    name: long.clone(),
                    health: HealthStatus::Green,
                    primary_shards: Some(1),
                    replica_shards: Some(0),
                    ..IndexRow::default()
                }];
                cx.notify();
            });
            window.render_frame(cx);
            let header = window.find("monitoring-detail-header").bounds();
            let title = window.find("monitoring-detail-title").bounds();
            let chip = window.find("monitoring-detail-health").bounds();
            assert!(
                title.right() <= chip.left(),
                "the name yields to the chip: title right {:?}, chip left {:?}",
                title.right(),
                chip.left()
            );
            assert!(
                title.size.width < header.size.width,
                "a name longer than the header is truncated"
            );
            assert!(
                chip.right() <= header.right(),
                "the chip stays inside the header"
            );
        })
        .unwrap();
    }

    /// The dashboard scrolls inside the window: the body takes the height the header leaves, so
    /// the details' scroll area has a range and the page does not run past the window's bottom.
    #[gpui_kit::test]
    fn the_dashboard_fits_its_scroll_area_to_the_window(cx: &mut TestAppContext) {
        let (window, page) = page(cx);
        // A short window leaves the node and index tables taller than the body, which is the
        // setup this test needs; a tall window would fit everything and prove nothing.
        cx.simulate_window_resize(window, size(px(1280.), px(600.)));
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            page.update(cx, |page, cx| {
                page.active = true;
                page.health.apply(Ok(sample()), SystemTime::now());
                page.nodes.apply(
                    Ok((0..30)
                        .map(|i| named(&format!("n{i}"), &format!("node-{i}")))
                        .collect()),
                    SystemTime::now(),
                );
                cx.notify();
            });
            window.render_frame(cx);
            let page = window.find("monitoring-page").bounds();
            let details = window.find("monitoring-details").bounds();
            assert!(
                details.bottom() <= page.bottom(),
                "the details must stay inside the page: page bottom {:?}, details bottom {:?}",
                page.bottom(),
                details.bottom()
            );
            // The content is taller than the details' viewport, so the page must offer a scroll
            // range; the index card's layout bounds reach below the visible scroll area.
            let indices = window.find("monitoring-indices").bounds();
            assert!(
                indices.bottom() > details.bottom(),
                "the details must overflow their viewport: details bottom {:?}, indices bottom {:?}",
                details.bottom(),
                indices.bottom()
            );
        })
        .unwrap();
    }

    /// The band shows the real status and counts, keeps them when one endpoint fails, and offers
    /// Retry only when an endpoint is permanently forbidden.
    #[gpui_kit::test]
    fn the_health_band_names_the_status_and_keeps_old_data_on_failure(cx: &mut TestAppContext) {
        let (window, page) = page(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            page.update(cx, |page, cx| {
                page.active = true;
                page.health.apply(Ok(sample()), SystemTime::now());
                page.nodes.apply(Ok(Vec::new()), SystemTime::now());
                page.stats.apply(
                    Ok(StatsSample {
                        total_docs: Some(15),
                        total_store_bytes: Some(150),
                        ..StatsSample::default()
                    }),
                    SystemTime::now(),
                );
                cx.notify();
            });
            window.render_frame(cx);
            assert_eq!(
                window.find("monitoring-health-status").label(),
                Some("Green")
            );
            let summary = window
                .find("monitoring-health")
                .label()
                .unwrap_or_default()
                .to_string();
            assert!(summary.contains("3 nodes"), "{summary}");
            assert!(summary.contains("42 active shards"), "{summary}");
            assert!(summary.contains("100% active"), "{summary}");
            assert!(summary.contains("15 documents"), "{summary}");
            assert!(summary.contains("150B stored"), "{summary}");
            assert!(window.try_find("monitoring-issues").is_none());

            page.update(cx, |page, cx| {
                page.nodes.error = Some(FetchFailure::Transient("timed out".into()));
                cx.notify();
            });
            window.render_frame(cx);
            let issue = window
                .find("monitoring-issues")
                .label()
                .unwrap_or_default()
                .to_string();
            assert!(issue.contains("Node stats is stale: timed out"), "{issue}");
            assert!(
                window.try_find("monitoring-retry").is_none(),
                "a transient failure retries on its own"
            );
            assert_eq!(
                window.find("monitoring-health-status").label(),
                Some("Green")
            );

            page.update(cx, |page, cx| {
                page.health.error = Some(FetchFailure::Forbidden(
                    "HTTP 403; this connection needs the cluster monitor privilege".into(),
                ));
                cx.notify();
            });
            window.render_frame(cx);
            assert!(
                window.try_find("monitoring-retry").is_some(),
                "a forbidden endpoint needs a manual retry"
            );
            assert_eq!(
                window.find("monitoring-health-status").label(),
                Some("Green"),
                "a failed request must not erase the last good health"
            );
        })
        .unwrap();
    }

    /// No response yet is Unknown, never Green; a paused page says so instead of looking live.
    #[gpui_kit::test]
    fn an_empty_sample_is_unknown_and_not_green(cx: &mut TestAppContext) {
        let (window, page) = page(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            page.update(cx, |page, cx| {
                page.active = true;
                page.in_flight = true;
                cx.notify();
            });
            window.render_frame(cx);
            assert_eq!(
                window.find("monitoring-health-status").label(),
                Some("Unknown")
            );
            assert_eq!(window.find("monitoring-updated").label(), Some("Sampling…"));

            page.update(cx, |page, cx| {
                page.paused = true;
                page.in_flight = false;
                cx.notify();
            });
            window.render_frame(cx);
            assert_eq!(window.find("monitoring-updated").label(), Some("Paused"));
            assert_eq!(
                window.find("monitoring-health-status").label(),
                Some("Unknown")
            );
        })
        .unwrap();
    }

    /// The header exposes pause, refresh and the sampling paces to keyboard and pointer users.
    #[gpui_kit::test]
    fn the_header_controls_are_reachable(cx: &mut TestAppContext) {
        let (window, page) = page(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            page.update(cx, |page, cx| {
                page.active = true;
                page.health.apply(Ok(sample()), SystemTime::now());
                page.nodes.apply(Ok(Vec::new()), SystemTime::now());
                cx.notify();
            });
            window.render_frame(cx);
            assert!(window.try_find_by_label("Pause sampling").is_some());
            assert!(window.try_find_by_label("Refresh now").is_some());
            assert!(
                window
                    .try_find_by_label("Sampling interval: 5 seconds")
                    .is_some()
            );

            window.click("monitoring-interval", cx);
            window.render_frame(cx);
            assert!(
                window.try_find_by_label("10 seconds").is_some(),
                "the interval menu offers the other paces"
            );
            window.press("escape", cx);
            window.render_frame(cx);

            window.click("monitoring-pause", cx);
            window.render_frame(cx);
            assert!(
                window.try_find_by_label("Resume sampling").is_some(),
                "pausing turns the control into Resume"
            );
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn the_header_says_when_the_data_is_stale(cx: &mut TestAppContext) {
        let (_window, page) = page(cx);
        let now = SystemTime::now();
        page.update(cx, |page, _| {
            assert_eq!(page.header_status(now), "No data yet");
            page.in_flight = true;
            assert_eq!(page.header_status(now), "Sampling…");

            page.in_flight = false;
            page.health.last_success = Some(now);
            assert!(page.header_status(now).starts_with("Updated "));

            page.health.last_success = Some(now - Duration::from_secs(11));
            assert!(
                page.header_status(now).starts_with("Stale · updated "),
                "{}",
                page.header_status(now)
            );

            page.paused = true;
            assert!(
                page.header_status(now).starts_with("Paused · updated "),
                "{}",
                page.header_status(now)
            );
        });
        assert_eq!(age_text(now, now), "just now");
        assert_eq!(age_text(now - Duration::from_secs(5), now), "5s ago");
        assert_eq!(age_text(now - Duration::from_secs(120), now), "2m ago");
    }

    /// A node with the given pools' cumulative `rejected` counters.
    fn pooled(id: &str, pools: &[(&str, u64)]) -> NodeSample {
        let mut node = named(id, "Alpha");
        node.thread_pools = pools
            .iter()
            .map(|(name, rejected)| {
                (
                    (*name).to_string(),
                    es_client::monitoring::ThreadPoolStats {
                        rejected: Some(*rejected),
                        ..Default::default()
                    },
                )
            })
            .collect();
        node.rejected_total = Some(pools.iter().map(|(_, rejected)| rejected).sum());
        node
    }

    /// Feeds one node response through the same path a tick takes.
    fn feed(
        page: &mut Monitoring,
        nodes: Vec<NodeSample>,
        previous: Option<(Vec<NodeSample>, SystemTime)>,
        at: SystemTime,
        cx: &mut Context<Monitoring>,
    ) {
        page.nodes.apply(Ok(nodes), at);
        let (earlier, earlier_at) = match &previous {
            Some((nodes, at)) => (Some(nodes.as_slice()), Some(*at)),
            None => (Some(&[][..]), None),
        };
        page.sync_nodes(earlier, earlier_at, at, cx);
    }

    /// The thread pool table says how many tasks each pool rejected since the previous sample, and
    /// the overview band says so for the cluster only while that is more than none.
    #[gpui_kit::test]
    fn rejections_show_as_a_change_since_the_previous_sample(cx: &mut TestAppContext) {
        let (window, page) = page(cx);
        cx.simulate_window_resize(window, size(px(1280.), px(801.)));
        cx.update_window(window, |_, window, cx| {
            let t0 = SystemTime::now();
            let t1 = t0 + Duration::from_secs(5);
            let t2 = t1 + Duration::from_secs(5);
            let first = vec![pooled("n1", &[("write", 5), ("search", 0)])];
            let second = vec![pooled("n1", &[("write", 17), ("search", 0)])];
            page.update(cx, |page, cx| {
                page.health.apply(Ok(sample()), t0);
                feed(page, first.clone(), None, t0, cx);
                assert!(
                    page.rejections.is_none(),
                    "one sample has nothing to compare"
                );
                feed(page, second.clone(), Some((first.clone(), t0)), t1, cx);
                page.open_node("n1".into(), cx);
                cx.notify();
            });
            window.render_frame(cx);
            assert_eq!(
                window.find("monitoring-pool-write-new").label(),
                Some("write: 12 rejected in the last 5s")
            );
            assert_eq!(
                window.find("monitoring-pool-search-new").label(),
                Some("search: none rejected in the last 5s")
            );
            assert!(window.try_find("monitoring-pool-new-span").is_some());

            page.update(cx, |page, cx| {
                page.close_detail(cx);
            });
            window.render_frame(cx);
            let summary = window
                .find("monitoring-health")
                .label()
                .unwrap_or_default()
                .to_string();
            assert!(
                summary.contains("12 tasks rejected in the last 5s"),
                "the overview names the cluster's new rejections: {summary}"
            );

            // A failed node-stats call re-runs the sync with unchanged data. It must not turn
            // the last real count into "none".
            page.update(cx, |page, cx| {
                page.nodes
                    .apply(Err(FetchFailure::Transient("timed out".into())), t2);
                page.sync_nodes(Some(&second), Some(t1), t2, cx);
            });
            assert_eq!(
                page.read_with(cx, |page, _| page
                    .rejections
                    .as_ref()
                    .and_then(|r| r.cluster)),
                Some(12),
                "a failed call keeps the last count"
            );

            // The next good sample with no new rejections clears the band entry.
            page.update(cx, |page, cx| {
                feed(page, second.clone(), Some((second.clone(), t1)), t2, cx);
                cx.notify();
            });
            window.render_frame(cx);
            let summary = window
                .find("monitoring-health")
                .label()
                .unwrap_or_default()
                .to_string();
            assert!(
                !summary.contains("rejected"),
                "no rejections in the interval, nothing to report: {summary}"
            );
        })
        .unwrap();
    }

    #[test]
    fn rejection_counts_read_differently_from_the_cumulative_column() {
        assert_eq!(rejected_new_text(Some(12)), "+12");
        assert_eq!(rejected_new_text(Some(0)), "0");
        assert_eq!(rejected_new_text(None), "—");
    }

    /// The age labels move on their own: a paused page and a request that never returns still
    /// grow older. A tick redraws only the age text, and only when that text would differ; the
    /// page, with its charts and their relative time labels, is left alone.
    #[gpui_kit::test]
    fn the_age_clock_redraws_only_the_age_and_only_when_it_changes(cx: &mut TestAppContext) {
        let (window, page) = page(cx);
        let age = page.read_with(cx, |page, _| page.age.clone());
        let page_redraws = Rc::new(Cell::new(0));
        let age_redraws = Rc::new(Cell::new(0));
        let (pages, ages) = (page_redraws.clone(), age_redraws.clone());
        cx.update(|cx| {
            cx.observe(&page, move |_, _| pages.set(pages.get() + 1))
                .detach();
            cx.observe(&age, move |_, _| ages.set(ages.get() + 1))
                .detach();
        });
        let at = SystemTime::now();
        let tick = |cx: &mut TestAppContext, now: SystemTime| {
            page.update(cx, |page, cx| page.clock_tick(now, cx));
            cx.run_until_parked();
            cx.update_window(window, |_, window, cx| window.render_frame(cx))
                .unwrap();
        };
        let label = |cx: &mut TestAppContext| {
            cx.update_window(window, |_, window, _| {
                window.find("monitoring-updated").label().map(str::to_owned)
            })
            .unwrap()
        };

        page.update(cx, |page, _| page.health.last_success = Some(at));
        tick(cx, at);
        assert_eq!(age_redraws.get(), 1, "the first beat shows the label");
        assert_eq!(label(cx).as_deref(), Some("Updated just now"));

        tick(cx, at);
        assert_eq!(age_redraws.get(), 1, "an unchanged label costs no redraw");

        page.update(cx, |page, _| page.paused = true);
        tick(cx, at + Duration::from_secs(3));
        assert_eq!(age_redraws.get(), 2, "a paused page still ages");
        // A render reads the wall clock, not the instant the test passed to the tick, so only the
        // part of the text that does not depend on the age can be compared.
        assert!(
            label(cx)
                .unwrap_or_default()
                .starts_with("Paused · updated ")
        );

        page.update(cx, |page, _| page.paused = false);
        tick(cx, at + Duration::from_secs(11));
        let stale = page.read_with(cx, |page, _| {
            page.header_status(at + Duration::from_secs(11))
        });
        assert!(
            stale.starts_with("Stale · "),
            "a hung request turns the page stale without a response: {stale}"
        );
        assert_eq!(
            page_redraws.get(),
            0,
            "the clock must not redraw the page: its charts' time labels would move every second"
        );
    }

    /// The status text changes width every few seconds ("just now", "3s ago", "Stale · updated
    /// 12s ago"). It must not push the controls beside it: they would visibly twitch each time.
    #[gpui_kit::test]
    fn a_changing_age_does_not_move_the_header_controls(cx: &mut TestAppContext) {
        let (window, page) = page(cx);
        cx.simulate_window_resize(window, size(px(1280.), px(801.)));
        cx.update_window(window, |_, window, cx| {
            let controls = |window: &Window| {
                [
                    "monitoring-interval",
                    "monitoring-pause",
                    "monitoring-refresh",
                ]
                .map(|id| window.find(id).bounds().origin.x)
            };
            let mut seen = Vec::new();
            for age in [0, 3, 12, 130, 4_000] {
                page.update(cx, |page, cx| {
                    page.health.last_success = Some(SystemTime::now() - Duration::from_secs(age));
                    cx.notify();
                });
                window.render_frame(cx);
                seen.push((
                    window.find("monitoring-updated").label().map(str::to_owned),
                    controls(window),
                ));
            }
            let labels: Vec<_> = seen.iter().map(|(label, _)| label.clone()).collect();
            for pair in seen.windows(2) {
                assert_eq!(
                    pair[0].1, pair[1].1,
                    "the controls moved when the status went from {:?} to {:?}",
                    pair[0].0, pair[1].0
                );
            }
            assert!(
                labels.windows(2).all(|pair| pair[0] != pair[1]),
                "the test must actually change the text: {labels:?}"
            );
        })
        .unwrap();
    }

    /// The clock runs only while the Dashboard is the visible page.
    #[gpui_kit::test]
    fn the_age_clock_follows_the_visible_page(cx: &mut TestAppContext) {
        let (window, page) = page(cx);
        cx.update_window(window, |_, _, cx| {
            page.update(cx, |page, cx| page.set_active(true, cx));
            assert!(page.read(cx).clock.is_some());
            page.update(cx, |page, cx| page.set_active(false, cx));
            assert!(page.read(cx).clock.is_none());
        })
        .unwrap();
    }

    #[test]
    fn a_bad_node_stats_body_is_a_failure_not_an_empty_cluster() {
        assert!(parse_nodes_body("not json").is_err());
        assert!(parse_nodes_body("{}").is_err());
        assert_eq!(parse_nodes_body(r#"{"nodes":{}}"#).unwrap().len(), 0);
    }

    #[gpui_kit::test]
    fn the_sample_window_stops_at_its_limit(cx: &mut TestAppContext) {
        let (_window, page) = page(cx);
        let now = SystemTime::now();
        page.update(cx, |page, _| {
            for _ in 0..(MAX_SAMPLES + 25) {
                page.push_sample(es_client::monitoring::ClusterSample {
                    at: now,
                    health: sample(),
                    nodes: Vec::new(),
                });
            }
            assert_eq!(page.samples.len(), MAX_SAMPLES);
        });
    }

    #[gpui_kit::test]
    fn the_sample_ring_keeps_the_widest_window(cx: &mut TestAppContext) {
        let (_window, page) = page(cx);
        let start = SystemTime::now();
        page.update(cx, |page, _| {
            for minute in 0..=180 {
                page.push_sample(cluster_sample(
                    start + Duration::from_secs(minute * 60),
                    Vec::new(),
                ));
            }
            let newest = page.samples.back().expect("samples were pushed").at;
            let oldest = page.samples.front().expect("samples were pushed").at;
            let span = newest.duration_since(oldest).unwrap_or_default();
            assert!(
                span >= WIDEST_WINDOW,
                "three hours of samples keep at least the widest window"
            );
            assert!(
                span <= WIDEST_WINDOW + SAMPLE_MARGIN,
                "nothing older than the widest window plus the rate margin is kept"
            );
        });
    }

    #[test]
    fn forbidden_and_transient_statuses_are_told_apart() {
        let forbidden = classify(
            Ok(Response {
                status: 403,
                body: String::new(),
            }),
            "the index monitor privilege",
        )
        .unwrap_err();
        assert!(forbidden.is_forbidden());
        assert_eq!(
            forbidden.reason(),
            "HTTP 403; this connection needs the index monitor privilege"
        );
        assert!(matches!(
            classify(
                Ok(Response {
                    status: 503,
                    body: String::new()
                }),
                "the cluster monitor privilege"
            ),
            Err(FetchFailure::Transient(_))
        ));
        assert_eq!(
            classify(
                Ok(Response {
                    status: 200,
                    body: "ok".into()
                }),
                "the cluster monitor privilege"
            ),
            Ok("ok".to_string())
        );
    }

    #[test]
    fn charts_take_the_worst_node_and_sum_the_throughput() {
        let now = SystemTime::now();
        let later = now + Duration::from_secs(5);
        let mut samples = VecDeque::new();
        samples.push_back(cluster_sample(
            now,
            vec![
                node("a", 10.0, 20.0, 50, 100, 100, 1_000),
                node("b", 80.0, 60.0, 90, 100, 200, 2_000),
            ],
        ));
        samples.push_back(cluster_sample(
            later,
            vec![
                node("a", 20.0, 30.0, 50, 100, 150, 1_500),
                node("b", 90.0, 70.0, 90, 100, 300, 2_500),
            ],
        ));

        let series = chart_series(&samples, Duration::from_secs(300));
        assert_eq!(
            series.cpu.iter().map(|p| p.value).collect::<Vec<_>>(),
            vec![80.0, 90.0],
            "the hot node, not the average"
        );
        assert_eq!(
            series.heap.iter().map(|p| p.value).collect::<Vec<_>>(),
            vec![60.0, 70.0]
        );
        assert_eq!(
            series.disk.iter().map(|p| p.value).collect::<Vec<_>>(),
            vec![90.0, 90.0]
        );
        assert_eq!(series.indexing.len(), 1, "a rate needs a pair of samples");
        assert_eq!(series.indexing[0].at, later);
        assert_eq!(
            series.indexing[0].value, 30.0,
            "(150 - 100 + 300 - 200) / 5s"
        );
        assert_eq!(
            series.search[0].value, 200.0,
            "(1500 - 1000 + 2500 - 2000) / 5s"
        );
    }

    #[test]
    fn a_node_detail_series_keeps_only_its_node_and_its_rates() {
        let now = SystemTime::now();
        let later = now + Duration::from_secs(5);
        let mut samples = VecDeque::new();
        samples.push_back(cluster_sample(
            now,
            vec![
                node("a", 10.0, 20.0, 50, 100, 100, 1_000),
                node("b", 80.0, 60.0, 90, 100, 200, 2_000),
            ],
        ));
        samples.push_back(cluster_sample(
            later,
            vec![
                node("a", 20.0, 30.0, 50, 100, 150, 1_500),
                node("b", 90.0, 70.0, 90, 100, 300, 2_500),
            ],
        ));

        let a = node_series(&samples, "a", Duration::from_secs(300));
        assert_eq!(
            a.cpu.iter().map(|point| point.value).collect::<Vec<_>>(),
            vec![10.0, 20.0],
            "one node's own values, not the cluster's worst"
        );
        assert_eq!(
            a.heap.iter().map(|point| point.value).collect::<Vec<_>>(),
            vec![20.0, 30.0]
        );
        assert_eq!(
            a.disk.iter().map(|point| point.value).collect::<Vec<_>>(),
            vec![50.0, 50.0]
        );
        assert_eq!(a.indexing[0].value, 10.0, "(150 - 100) / 5s");
        assert_eq!(a.search[0].value, 100.0, "(1500 - 1000) / 5s");
        assert_eq!(a.indexing[0].at, later);

        let b = node_series(&samples, "b", Duration::from_secs(300));
        assert_eq!(
            b.cpu.iter().map(|point| point.value).collect::<Vec<_>>(),
            vec![80.0, 90.0]
        );
        assert_eq!(b.indexing[0].value, 20.0, "(300 - 200) / 5s");
        assert_eq!(b.search[0].value, 100.0, "(2500 - 2000) / 5s");

        // A window that starts at the newest sample keeps that sample but still draws its rate,
        // which needs the sample before the window.
        let narrow = node_series(&samples, "a", Duration::ZERO);
        assert_eq!(narrow.cpu.len(), 1);
        assert_eq!(narrow.indexing.len(), 1);
        assert_eq!(narrow.indexing[0].value, 10.0);
    }

    #[test]
    fn index_history_is_bounded_and_forgets_dropped_indices() {
        let now = SystemTime::now();
        let mut rows: Vec<IndexRow> = (0..MAX_TRACKED_INDICES + 5)
            .map(|i| IndexRow {
                name: format!("index-{i}"),
                indexing_per_sec: Some(i as f64),
                ..IndexRow::default()
            })
            .collect();
        let mut history = HashMap::new();
        let selected = format!("index-{}", MAX_TRACKED_INDICES + 3);
        record_index_points(&mut history, &rows, now, Some(&selected));
        assert_eq!(
            history.len(),
            MAX_TRACKED_INDICES + 1,
            "the largest indices plus the open one"
        );
        assert!(history.contains_key(&selected), "the open index is kept");
        assert!(
            !history.contains_key(&format!("index-{}", MAX_TRACKED_INDICES + 4)),
            "an index beyond the cap and not open is skipped"
        );

        // The same slow sample does not append twice.
        record_index_points(&mut history, &rows, now, None);
        assert_eq!(history["index-0"].len(), 1);

        for step in 1..=MAX_INDEX_SAMPLES + 3 {
            let at = now + Duration::from_secs(step as u64);
            record_index_points(&mut history, &rows, at, None);
        }
        assert_eq!(
            history["index-0"].len(),
            MAX_INDEX_SAMPLES,
            "the oldest points fall out of the buffer"
        );

        // An index that disappears from the response loses its history; a row without a rate
        // does not create an empty series.
        rows.truncate(1);
        rows[0].indexing_per_sec = None;
        record_index_points(&mut history, &rows, now, None);
        assert_eq!(history.len(), 1);
        assert!(history.contains_key("index-0"));
    }

    #[test]
    fn charts_weight_latency_by_operation_count() {
        let now = SystemTime::now();
        let later = now + Duration::from_secs(5);
        let zeros = |id: &str| NodeSample {
            id: id.into(),
            indexing_total: Some(0),
            indexing_time_millis: Some(0),
            search_total: Some(0),
            search_time_millis: Some(0),
            ..NodeSample::default()
        };
        let mut samples = VecDeque::new();
        samples.push_back(cluster_sample(now, vec![zeros("a"), zeros("b")]));
        samples.push_back(cluster_sample(
            later,
            vec![
                NodeSample {
                    // 10 operations in 100 ms.
                    indexing_total: Some(10),
                    indexing_time_millis: Some(100),
                    search_total: Some(10),
                    search_time_millis: Some(100),
                    ..zeros("a")
                },
                NodeSample {
                    // 90 operations in 90 ms.
                    indexing_total: Some(90),
                    indexing_time_millis: Some(90),
                    search_total: Some(90),
                    search_time_millis: Some(90),
                    ..zeros("b")
                },
            ],
        ));

        let series = chart_series(&samples, Duration::from_secs(300));
        assert_eq!(series.indexing_latency.len(), 1);
        assert_eq!(
            series.indexing_latency[0].value, 1.9,
            "190 ms over 100 operations, not the mean of the nodes' averages"
        );
        assert_eq!(series.search_latency[0].value, 1.9);
    }

    /// The band's figures and readings come from the newest sample: the worst node for
    /// percentages, the cluster sum for throughput, and the previous interval for latency.
    #[gpui_kit::test]
    fn the_band_shows_the_newest_figure_and_one_reading(cx: &mut TestAppContext) {
        let (window, page) = page(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            let now = SystemTime::now();
            page.update(cx, |page, cx| {
                let nodes = vec![NodeSample {
                    id: "a".into(),
                    cpu_percent: Some(80.0),
                    load_average: Some(2.5),
                    heap_percent: Some(60.0),
                    heap_used_bytes: Some(100),
                    heap_max_bytes: Some(200),
                    disk_total_bytes: Some(100),
                    disk_available_bytes: Some(10),
                    indexing_total: Some(100),
                    search_total: Some(1_000),
                    ..NodeSample::default()
                }];
                page.health.apply(Ok(sample()), now);
                page.nodes.apply(Ok(nodes.clone()), now);
                page.push_sample(cluster_sample(now, nodes.clone()));
                page.push_sample(cluster_sample(
                    now + Duration::from_secs(5),
                    vec![NodeSample {
                        indexing_total: Some(150),
                        search_total: Some(1_020),
                        ..nodes[0].clone()
                    }],
                ));
                cx.notify();
            });
            window.render_frame(cx);
            assert_eq!(
                window.find("monitoring-vital-cpu-value").label(),
                Some("80%")
            );
            assert_eq!(
                window.find("monitoring-vital-heap-value").label(),
                Some("60%")
            );
            assert_eq!(
                window.find("monitoring-vital-disk-value").label(),
                Some("90%")
            );
            assert_eq!(
                window.find("monitoring-vital-indexing-value").label(),
                Some("10/s")
            );
            assert_eq!(
                window.find("monitoring-vital-search-value").label(),
                Some("4.0/s")
            );
            assert_eq!(
                window.find("monitoring-vital-cpu-reading").label(),
                Some("load 2.50")
            );
            assert_eq!(
                window.find("monitoring-vital-heap-reading").label(),
                Some("100B / 200B")
            );
            assert_eq!(
                window.find("monitoring-vital-disk-reading").label(),
                Some("10B free")
            );
            assert_eq!(
                window.find("monitoring-vital-indexing-reading").label(),
                Some("avg —"),
                "one rate point has no service time to average"
            );

            // The five cards share a band; the two latency charts sit below it.
            let cpu = window.find("monitoring-chart-cpu");
            let search = window.find("monitoring-chart-search");
            assert_eq!(
                cpu.bounds().origin.y,
                search.bounds().origin.y,
                "the band is one row"
            );
            assert!(search.bounds().origin.x > cpu.bounds().origin.x);
            for (slug, id) in [
                ("cpu", "monitoring-chart-cpu"),
                ("heap", "monitoring-chart-heap"),
                ("disk", "monitoring-chart-disk"),
                ("indexing", "monitoring-chart-indexing"),
                ("search", "monitoring-chart-search"),
            ] {
                let card = window.find(id);
                assert!(
                    card.bounds().size.width >= px(100.),
                    "{slug} collapses in the band"
                );
                assert_eq!(
                    card.bounds().size.height,
                    px(190.),
                    "{slug} fills the band's height"
                );
            }
            assert!(
                window
                    .try_find("monitoring-trend-indexing-latency")
                    .is_none(),
                "throughput history is the default"
            );
            window.click("monitoring-chart-mode-latency", cx);
            window.render_frame(cx);
            assert_eq!(
                window.find("monitoring-trends-empty").label(),
                Some("No data in this window."),
                "these nodes report no service-time counters"
            );
        })
        .unwrap();
    }

    #[test]
    fn the_chart_window_is_measured_from_the_newest_sample() {
        let start = SystemTime::now();
        let second = start + Duration::from_secs(5);
        let third = start + Duration::from_secs(10);
        let mut samples = VecDeque::new();
        for (at, indexing) in [(start, 100), (second, 200), (third, 300)] {
            samples.push_back(cluster_sample(
                at,
                vec![node("a", 10.0, 20.0, 50, 100, indexing, 0)],
            ));
        }

        let series = chart_series(&samples, Duration::from_secs(6));
        assert_eq!(series.cpu.len(), 2);
        assert_eq!(series.cpu[0].at, second);
        assert_eq!(
            series.indexing[0].at, second,
            "the first in-window rate still uses the previous sample"
        );
        assert_eq!(series.indexing[0].value, 20.0, "100 increments / 5s");

        let paused = chart_series(&samples, Duration::from_secs(60 * 60));
        assert_eq!(
            paused.cpu.len(),
            3,
            "the window is anchored to the newest sample, not to wall-clock now"
        );
    }

    /// A full hour of five-second samples is grouped into minute-scale buckets, while a short
    /// window keeps every sample because it has not reached the point budget yet.
    #[test]
    fn live_charts_aggregate_as_the_window_grows() {
        let start = SystemTime::now();
        let mut samples = VecDeque::new();
        for step in 0..=720 {
            let at = start + Duration::from_secs(step * 5);
            samples.push_back(cluster_sample(
                at,
                vec![node("a", 10.0, 20.0, 50, 100, step * 10, step * 10)],
            ));
        }

        let hour = chart_series(&samples, Duration::from_secs(3_600));
        assert_eq!(hour.cpu.len(), MAX_LIVE_CHART_POINTS);
        assert_eq!(hour.indexing.len(), MAX_LIVE_CHART_POINTS);
        assert_eq!(
            node_series(&samples, "a", Duration::from_secs(3_600))
                .cpu
                .len(),
            MAX_LIVE_CHART_POINTS
        );

        let five = chart_series(&samples, Duration::from_secs(300));
        assert_eq!(
            five.cpu.len(),
            MAX_LIVE_CHART_POINTS,
            "a five-minute window fits the same budget"
        );

        let minute = chart_series(&samples, Duration::from_secs(60));
        assert_eq!(
            minute.cpu.len(),
            13,
            "a short window keeps every five-second sample"
        );

        let mut points = VecDeque::new();
        for step in 0..=720 {
            points.push_back(IndexPoint {
                at: start + Duration::from_secs(step * 5),
                indexing_per_sec: Some(step as f64),
                search_per_sec: None,
                indexing_latency_ms: None,
                search_latency_ms: None,
            });
        }
        assert_eq!(
            index_series(Some(&points), Duration::from_secs(3_600))
                .indexing
                .len(),
            MAX_LIVE_CHART_POINTS
        );
    }

    /// The overview's trends card draws the moment a rate pair exists, and before that it collapses
    /// to one line instead of two empty plots.
    #[gpui_kit::test]
    fn the_overview_trends_wait_for_two_rates(cx: &mut TestAppContext) {
        let (window, page) = page(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            let now = SystemTime::now();
            page.update(cx, |page, cx| {
                page.health.apply(Ok(sample()), now);
                page.nodes.apply(Ok(Vec::new()), now);
                for step in 0..2 {
                    page.push_sample(cluster_sample(
                        now + Duration::from_secs(5 * step),
                        vec![node("a", 80.0, 60.0, 90, 100, 100 * (step + 1), 1_000)],
                    ));
                }
                cx.notify();
            });
            window.render_frame(cx);
            assert_eq!(
                window.find("monitoring-trends-empty").label(),
                Some("Waiting for more samples."),
                "one rate point is not a line"
            );
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn the_overview_trends_draw_when_rates_exist(cx: &mut TestAppContext) {
        let (window, page) = page(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            let now = SystemTime::now();
            page.update(cx, |page, cx| {
                page.health.apply(Ok(sample()), now);
                page.nodes.apply(Ok(Vec::new()), now);
                for step in 0..3 {
                    page.push_sample(cluster_sample(
                        now + Duration::from_secs(5 * step),
                        vec![node("a", 80.0, 60.0, 90, 100, 100 * (step + 1), 1_000)],
                    ));
                }
                cx.notify();
            });
            window.render_frame(cx);
            assert!(window.try_find("monitoring-trend-indexing-plot").is_some());
            assert!(window.try_find("monitoring-trend-search-plot").is_some());
        })
        .unwrap();
    }

    /// One sample is not a curve: each card says what it is waiting for, and two samples draw the
    /// chart with its metric, window and latest value in the accessibility label.
    #[gpui_kit::test]
    fn a_chart_waits_for_two_samples_before_drawing(cx: &mut TestAppContext) {
        let (window, page) = page(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            let now = SystemTime::now();
            page.update(cx, |page, cx| {
                page.health.apply(Ok(sample()), now);
                page.nodes.apply(Ok(Vec::new()), now);
                page.push_sample(cluster_sample(
                    now,
                    vec![node("a", 80.0, 60.0, 90, 100, 100, 1_000)],
                ));
                cx.notify();
            });
            window.render_frame(cx);
            assert_eq!(
                window.find("monitoring-chart-cpu-empty").label(),
                Some("Waiting for more samples.")
            );
            assert_eq!(
                window.find("monitoring-chart-indexing-empty").label(),
                Some("Waiting for two samples.")
            );
            assert!(
                window.try_find("monitoring-chart-cpu-plot").is_none(),
                "a single sample must not render a chart"
            );

            page.update(cx, |page, cx| {
                let later = now + Duration::from_secs(5);
                page.push_sample(cluster_sample(
                    later,
                    vec![node("a", 80.0, 60.0, 90, 100, 150, 1_500)],
                ));
                cx.notify();
            });
            window.render_frame(cx);
            assert!(
                window.try_find("monitoring-chart-cpu-plot").is_some(),
                "two samples draw the CPU chart"
            );
            assert_eq!(
                window.find("monitoring-chart-indexing-empty").label(),
                Some("Waiting for more samples."),
                "the first rate is a single point, not a line"
            );

            page.update(cx, |page, cx| {
                let later = now + Duration::from_secs(10);
                page.push_sample(cluster_sample(
                    later,
                    vec![node("a", 80.0, 60.0, 90, 100, 200, 2_000)],
                ));
                cx.notify();
            });
            window.render_frame(cx);
            assert!(
                window.try_find("monitoring-chart-indexing-plot").is_some(),
                "two rate points draw the indexing chart"
            );
            let cpu = window.find("monitoring-chart-cpu-plot");
            assert!(
                cpu.bounds().size.width > px(0.) && cpu.bounds().size.height > px(0.),
                "the chart gets real space inside its card"
            );
            let heap = window.find("monitoring-chart-heap-plot");
            assert_eq!(
                cpu.bounds().origin.y,
                heap.bounds().origin.y,
                "a wide window puts two charts on one row"
            );
            assert!(heap.bounds().origin.x > cpu.bounds().origin.x);
            assert_eq!(
                chart_label(ChartKind::Cpu, DEFAULT_WINDOW, "80%"),
                "CPU (max node), last hour, latest 80%"
            );
            assert_eq!(
                chart_label(ChartKind::Indexing, DEFAULT_WINDOW, "10/s"),
                "Indexing (sum), last hour, latest 10/s"
            );
            assert!(
                window.try_find("monitoring-chart-cpu-empty").is_none(),
                "samples replace the empty state"
            );
        })
        .unwrap();
    }

    /// Every kind takes its own palette slot, so a rate and its latency never draw the same line
    /// colour, and no two metrics share one.
    #[test]
    fn every_chart_kind_has_its_own_colour() {
        let kinds = [
            ChartKind::Cpu,
            ChartKind::Heap,
            ChartKind::Disk,
            ChartKind::Indexing,
            ChartKind::Search,
            ChartKind::IndexingLatency,
            ChartKind::SearchLatency,
        ];
        let mut slots = std::collections::HashSet::new();
        for kind in kinds {
            assert!(
                slots.insert(kind.palette_index()),
                "{} reuses another metric's colour",
                kind.title()
            );
        }
        assert_eq!(slots.len(), kinds.len());
    }

    /// The ring buffer is designed for 300 points; the chart must lay that many out and paint
    /// them without stalling or panicking.
    #[gpui_kit::test]
    fn a_full_sample_buffer_draws(cx: &mut TestAppContext) {
        let (window, page) = page(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            let start = SystemTime::now() - Duration::from_secs(299);
            page.update(cx, |page, cx| {
                page.health.apply(Ok(sample()), start);
                page.nodes.apply(Ok(Vec::new()), start);
                for second in 0..MAX_SAMPLES {
                    let at = start + Duration::from_secs(second as u64);
                    let indexing = second as u64 * 10;
                    page.push_sample(cluster_sample(
                        at,
                        vec![node("a", 40.0, 50.0, 60, 100, indexing, indexing)],
                    ));
                }
                cx.notify();
            });
            window.render_frame(cx);
            let cpu = window.find("monitoring-chart-cpu-plot");
            assert!(cpu.bounds().size.width > px(0.));
            assert!(
                window.try_find("monitoring-chart-cpu-empty").is_none(),
                "a full buffer is not an empty state"
            );
        })
        .unwrap();
    }

    /// The window control states the span and reads the existing buffer; switching it changes
    /// which points are drawn without starting another request.
    #[gpui_kit::test]
    fn the_chart_window_control_switches_the_span(cx: &mut TestAppContext) {
        let (window, page) = page(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            let start = SystemTime::now();
            page.update(cx, |page, cx| {
                page.health.apply(Ok(sample()), start);
                page.nodes.apply(Ok(Vec::new()), start);
                for (offset, indexing) in [(0, 100), (5, 150), (10, 200)] {
                    page.push_sample(cluster_sample(
                        start + Duration::from_secs(offset),
                        vec![node("a", 80.0, 60.0, 90, 100, indexing, 1_000)],
                    ));
                }
                cx.notify();
            });
            window.render_frame(cx);
            assert!(
                window
                    .try_find_by_label("Chart window: Last 1 hour")
                    .is_some()
            );

            window.click("monitoring-window", cx);
            window.render_frame(cx);
            assert!(
                window.try_find_by_label("Last 1 minute").is_some(),
                "the menu offers the shorter window"
            );
            assert!(
                window.try_find_by_label("Last 1 hour").is_some(),
                "the menu offers the widest window"
            );
            window.press("escape", cx);
            window.render_frame(cx);

            page.update(cx, |page, cx| page.set_window(Duration::from_secs(60), cx));
            window.render_frame(cx);
            assert!(
                window
                    .try_find_by_label("Chart window: Last 1 minute")
                    .is_some()
            );
        })
        .unwrap();
    }

    /// Values, units and per-node rates are put in their columns; the table sorts by name so a
    /// response's object order cannot reorder the rows between ticks.
    #[test]
    fn node_rows_show_values_per_node_and_sort_by_name() {
        let before = vec![named("b", "beta"), named("a", "Alpha")];
        let after = vec![
            NodeSample {
                indexing_total: Some(150),
                search_total: Some(70),
                ..named("a", "Alpha")
            },
            NodeSample {
                indexing_total: Some(200),
                search_total: Some(100),
                ..named("b", "beta")
            },
            NodeSample {
                id: "c".into(),
                name: Some("gamma".into()),
                cpu_percent: Some(f64::NAN),
                ..NodeSample::default()
            },
        ];
        let rates = node_rates(&before, &after, Duration::from_secs(5));
        let rows = node_rows(&after, &rates);
        assert_eq!(
            rows.iter()
                .map(|row| row.name.to_string())
                .collect::<Vec<_>>(),
            ["Alpha", "beta", "gamma"]
        );
        assert_eq!(NodeColumn::Roles.text(&rows[0]), "data, ingest");
        assert_eq!(NodeColumn::Cpu.text(&rows[0]), "40%");
        assert_eq!(NodeColumn::Heap.text(&rows[0]), "50%");
        assert_eq!(NodeColumn::Disk.text(&rows[0]), "60%");
        assert_eq!(
            NodeColumn::Indexing.text(&rows[0]),
            "10/s",
            "(150 - 100) / 5s"
        );
        assert_eq!(NodeColumn::Search.text(&rows[0]), "4.0/s", "(70 - 50) / 5s");
        assert_eq!(rows[2].cpu, None, "a non-finite metric is not a number");
        assert_eq!(NodeColumn::Indexing.text(&rows[2]), "—");
        assert_eq!(NodeColumn::Name.text(&rows[2]), "gamma");
    }

    /// Load comes straight from the sample; GC and rejections are interval ratios, so the first
    /// sample has neither and says so instead of showing a zero.
    #[test]
    fn node_rows_report_load_gc_and_rejections() {
        let before = vec![NodeSample {
            gc_time_millis: Some(100),
            rejected_total: Some(10),
            ..named("a", "Alpha")
        }];
        let after = vec![NodeSample {
            load_average: Some(1.5),
            gc_time_millis: Some(600),
            rejected_total: Some(30),
            ..named("a", "Alpha")
        }];
        let rates = node_rates(&before, &after, Duration::from_secs(5));
        let rows = node_rows(&after, &rates);
        assert_eq!(NodeColumn::Load.text(&rows[0]), "1.50");
        assert_eq!(NodeColumn::Gc.text(&rows[0]), "10%", "500 ms in 5000 ms");
        assert_eq!(NodeColumn::Rejected.text(&rows[0]), "4.0/s");

        let first = node_rows(&after, &HashMap::new());
        assert_eq!(NodeColumn::Load.text(&first[0]), "1.50");
        assert_eq!(NodeColumn::Gc.text(&first[0]), "—");
        assert_eq!(NodeColumn::Rejected.text(&first[0]), "—");
    }

    #[test]
    fn the_compact_columns_drop_the_pressure_history() {
        assert_eq!(node_columns(false), NodeColumn::ALL.to_vec());
        assert_eq!(
            node_columns(true),
            vec![
                NodeColumn::Name,
                NodeColumn::Cpu,
                NodeColumn::Load,
                NodeColumn::Heap,
                NodeColumn::Disk,
                NodeColumn::Indexing,
                NodeColumn::Search,
            ],
            "roles, GC and rejections give way; load stays beside CPU"
        );
    }

    /// The table gets real space, reports the node count and exposes every cell to assistive
    /// technology from the same values it draws.
    #[gpui_kit::test]
    fn the_node_table_lists_nodes_and_their_rates(cx: &mut TestAppContext) {
        let (window, page) = page(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
            assert_eq!(
                window.find("monitoring-nodes-empty").label(),
                Some("Waiting for node stats."),
                "the first frame is an empty state, not a table of zeros"
            );
            page.update(cx, |page, cx| page.toggle_paused(cx));
            window.render_frame(cx);
            assert_eq!(
                window.find("monitoring-nodes-empty").label(),
                Some("Sampling is paused.")
            );
            page.update(cx, |page, cx| page.toggle_paused(cx));
            window.render_frame(cx);

            let now = SystemTime::now();
            page.update(cx, |page, cx| {
                let before = vec![named("b", "beta"), named("a", "Alpha")];
                page.nodes.apply(Ok(before.clone()), now);
                let after = vec![
                    NodeSample {
                        indexing_total: Some(150),
                        search_total: Some(70),
                        ..named("a", "Alpha")
                    },
                    NodeSample {
                        indexing_total: Some(200),
                        search_total: Some(100),
                        ..named("b", "beta")
                    },
                ];
                page.nodes
                    .apply(Ok(after.clone()), now + Duration::from_secs(5));
                page.sync_nodes(Some(&before), Some(now), now + Duration::from_secs(5), cx);
                cx.notify();
            });
            window.render_frame(cx);
            assert!(
                window.try_find_by_label("Nodes").is_some(),
                "the table has an accessibility name"
            );
            assert_eq!(
                window.find("monitoring-nodes-count").label(),
                Some("2 nodes")
            );
            let table = window.find("monitoring-nodes-table");
            assert!(table.bounds().size.width > px(0.));
            assert!(table.bounds().size.height > px(0.));
            page.read_with(cx, |page, cx| {
                let state = page.node_table.read(cx);
                let delegate = state.delegate();
                assert_eq!(delegate.rows_count(cx), 2);
                assert_eq!(delegate.cell_label(0, 0, cx).as_deref(), Some("Alpha"));
                assert_eq!(
                    delegate.cell_label(0, 1, cx).as_deref(),
                    Some("data, ingest")
                );
                assert_eq!(delegate.cell_label(0, 8, cx).as_deref(), Some("10/s"));
                assert_eq!(delegate.cell_label(0, 9, cx).as_deref(), Some("4.0/s"));
            });
        })
        .unwrap();
    }

    /// The index table is ordered by storage, largest first, and the filter searches only the
    /// rows already on hand. Names break size ties so the order is stable between slow ticks.
    #[test]
    fn index_rows_sort_by_storage_and_filter_by_name() {
        let rows = vec![
            IndexRow {
                name: "small".into(),
                store_bytes: Some(1),
                ..IndexRow::default()
            },
            IndexRow {
                name: "unknown".into(),
                ..IndexRow::default()
            },
            IndexRow {
                name: "logs-000001".into(),
                store_bytes: Some(200),
                ..IndexRow::default()
            },
            IndexRow {
                name: "logs-000002".into(),
                store_bytes: Some(200),
                ..IndexRow::default()
            },
        ];
        let mut sorted = rows.clone();
        sort_indices(&mut sorted);
        let names: Vec<&str> = sorted.iter().map(|row| row.name.as_str()).collect();
        assert_eq!(
            names,
            ["logs-000001", "logs-000002", "small", "unknown"],
            "largest first, unknown size last, ties by name"
        );

        let filtered = filtered_indices(&sorted, " LOGS ");
        assert_eq!(filtered.len(), 2);
        assert!(filtered_indices(&sorted, "zzz").is_empty());
        assert_eq!(filtered_indices(&sorted, "").len(), 4);
    }

    #[test]
    fn the_compact_index_columns_drop_the_shard_columns() {
        assert_eq!(index_columns(false), IndexColumn::ALL.to_vec());
        assert_eq!(
            index_columns(true),
            vec![
                IndexColumn::Name,
                IndexColumn::Health,
                IndexColumn::Docs,
                IndexColumn::Storage,
                IndexColumn::Search,
                IndexColumn::Indexing,
            ],
            "throughput is what a narrow window is most often opened for"
        );
    }

    #[test]
    fn bad_index_bodies_are_failures_not_empty_clusters() {
        assert!(parse_stats_body("not json").is_err());
        assert!(parse_stats_body("{}").is_err());
        assert_eq!(parse_stats_body(r#"{"indices":{}}"#).unwrap().rows.len(), 0);
        assert!(parse_index_health_body("[]").is_err());
        assert!(parse_index_health_body(r#"{"cluster_name":"x"}"#).is_err());
        assert!(
            parse_index_health_body(r#"{"indices":{}}"#)
                .unwrap()
                .is_empty()
        );
    }

    /// The index endpoints are on their own slower clock: a fresh page asks for them at once, then
    /// waits six fast ticks, and Retry makes them due again.
    #[gpui_kit::test]
    fn the_slow_tick_waits_six_fast_ticks(cx: &mut TestAppContext) {
        let (_window, page) = page(cx);
        page.update(cx, |page, cx| {
            assert_eq!(page.slow_countdown, 0);
            assert!(
                page.take_slow_tick(),
                "a fresh page fetches index data with its first tick"
            );
            page.apply(
                Fetched {
                    health: None,
                    nodes: None,
                    stats: Some(Ok(StatsSample::default())),
                    index_health: Some(Ok(HashMap::new())),
                    slow_attempted: true,
                },
                cx,
            );
            assert_eq!(page.slow_countdown, SLOW_EVERY - 1);
            for _ in 0..(SLOW_EVERY - 1) {
                assert!(
                    !page.take_slow_tick(),
                    "the fast ticks between slow ones only step the clock"
                );
            }
            assert!(
                page.take_slow_tick(),
                "the sixth fast tick is the next slow tick"
            );

            page.retry(cx);
            assert_eq!(
                page.slow_countdown, 0,
                "Retry asks for index data without waiting out the slow clock"
            );
        });
    }

    /// The table gets real space, reports the index count, merges both slow responses into one
    /// row per index, and the filter narrows the rows without a request.
    #[gpui_kit::test]
    fn the_index_table_lists_indices_and_filters_by_name(cx: &mut TestAppContext) {
        let (window, page) = page(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
            assert_eq!(
                window.find("monitoring-indices-empty").label(),
                Some("Waiting for index stats."),
                "the first frame is an empty state, not a table of zeros"
            );
            page.update(cx, |page, cx| page.toggle_paused(cx));
            window.render_frame(cx);
            assert_eq!(
                window.find("monitoring-indices-empty").label(),
                Some("Sampling is paused.")
            );
            page.update(cx, |page, cx| page.toggle_paused(cx));
            window.render_frame(cx);

            let now = SystemTime::now();
            page.update(cx, |page, cx| {
                page.stats.apply(
                    Ok(StatsSample {
                        rows: vec![
                            IndexStatsRow {
                                name: "logs-000001".into(),
                                docs: Some(2_500_000),
                                store_bytes: Some(2 * 1024 * 1024),
                                ..IndexStatsRow::default()
                            },
                            IndexStatsRow {
                                name: "metrics".into(),
                                docs: Some(15_000),
                                store_bytes: Some(1024),
                                ..IndexStatsRow::default()
                            },
                        ],
                        ..StatsSample::default()
                    }),
                    now,
                );
                let mut health = HashMap::new();
                health.insert(
                    "logs-000001".to_string(),
                    IndexHealth {
                        status: HealthStatus::Yellow,
                        primary_shards: Some(3),
                        replica_shards: Some(1),
                        ..IndexHealth::default()
                    },
                );
                health.insert(
                    "metrics".to_string(),
                    IndexHealth {
                        status: HealthStatus::Green,
                        primary_shards: Some(1),
                        replica_shards: Some(0),
                        ..IndexHealth::default()
                    },
                );
                health.insert(
                    "orphan".to_string(),
                    IndexHealth {
                        status: HealthStatus::Red,
                        primary_shards: None,
                        replica_shards: None,
                        ..IndexHealth::default()
                    },
                );
                page.index_health.apply(Ok(health), now);
                page.sync_indices(cx);
                cx.notify();
            });
            window.render_frame(cx);
            assert!(
                window.try_find_by_label("Indices").is_some(),
                "the table has an accessibility name"
            );
            assert_eq!(
                window.find("monitoring-indices-count").label(),
                Some("3 indices")
            );
            let table = window.find("monitoring-indices-table");
            assert!(table.bounds().size.width > px(0.));
            assert!(table.bounds().size.height > px(0.));
            page.read_with(cx, |page, cx| {
                let delegate = page.index_table.read(cx).delegate();
                assert_eq!(delegate.rows_count(cx), 3);
                assert_eq!(
                    delegate.cell_label(0, 0, cx).as_deref(),
                    Some("logs-000001")
                );
                assert_eq!(delegate.cell_label(0, 1, cx).as_deref(), Some("Yellow"));
                assert_eq!(delegate.cell_label(0, 2, cx).as_deref(), Some("2.5M"));
                assert_eq!(delegate.cell_label(0, 3, cx).as_deref(), Some("2.00MB"));
                assert_eq!(
                    delegate.cell_label(0, 4, cx).as_deref(),
                    Some("—"),
                    "no slow sample has paired yet, so there is no rate"
                );
                assert_eq!(delegate.cell_label(0, 6, cx).as_deref(), Some("3"));
                assert_eq!(delegate.cell_label(0, 7, cx).as_deref(), Some("1"));
                assert_eq!(delegate.cell_label(2, 0, cx).as_deref(), Some("orphan"));
                assert_eq!(delegate.cell_label(2, 1, cx).as_deref(), Some("Red"));
                assert_eq!(
                    delegate.cell_label(2, 2, cx).as_deref(),
                    Some("—"),
                    "an index only in the health response has no doc count"
                );
            });
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(window, |_, window, cx| {
            page.update(cx, |page, cx| {
                page.index_filter
                    .update(cx, |state, cx| state.focus(window, cx));
            });
            // Typing goes through the entity's InputEvent, not a direct state write, so this
            // exercises the filter's subscription.
            window.input("metrics", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                window.find("monitoring-indices-count").label(),
                Some("1 of 3 indices")
            );
            page.read_with(cx, |page, cx| {
                assert_eq!(page.index_table.read(cx).delegate().rows_count(cx), 1);
            });

            page.update(cx, |page, cx| {
                page.index_filter
                    .update(cx, |state, cx| state.set_value("", window, cx));
                page.index_filter
                    .update(cx, |state, cx| state.focus(window, cx));
            });
            window.input("nope", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                window.find("monitoring-indices-empty").label(),
                Some("No index matches \"nope\".")
            );
        })
        .unwrap();
    }

    /// Either slow endpoint can fail alone: the table keeps the side that answered and says which
    /// half is missing. A forbidden slow endpoint offers its own Retry.
    #[gpui_kit::test]
    fn the_index_table_keeps_the_last_known_throughput(cx: &mut TestAppContext) {
        let (window, page) = page(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            let now = SystemTime::now();
            page.update(cx, |page, cx| {
                page.stats.apply(
                    Ok(StatsSample {
                        rows: vec![IndexStatsRow {
                            name: "logs".into(),
                            docs: Some(10),
                            ..IndexStatsRow::default()
                        }],
                        ..StatsSample::default()
                    }),
                    now,
                );
                page.index_rates.insert(
                    "logs".into(),
                    IndexRate {
                        indexing_per_sec: Some(4.0),
                        search_per_sec: Some(2.0),
                        ..IndexRate::default()
                    },
                );
                page.sync_indices(cx);
                cx.notify();
            });
            window.render_frame(cx);
            page.read_with(cx, |page, cx| {
                let delegate = page.index_table.read(cx).delegate();
                assert_eq!(delegate.cell_label(0, 4, cx).as_deref(), Some("2.0/s"));
                assert_eq!(delegate.cell_label(0, 5, cx).as_deref(), Some("4.0/s"));
            });

            page.update(cx, |page, cx| {
                page.stats
                    .apply(Err(FetchFailure::Transient("HTTP 500".into())), now);
                page.sync_indices(cx);
                cx.notify();
            });
            window.render_frame(cx);
            page.read_with(cx, |page, cx| {
                let delegate = page.index_table.read(cx).delegate();
                assert_eq!(
                    delegate.cell_label(0, 4, cx).as_deref(),
                    Some("2.0/s"),
                    "a failed slow call must not erase the last interval's rates"
                );
            });
        })
        .unwrap();
    }

    /// Either slow endpoint can fail alone: the table keeps the side that answered and says which
    /// half is missing. A forbidden slow endpoint offers its own Retry.
    #[gpui_kit::test]
    fn a_broken_slow_endpoint_leaves_the_other_half_of_the_index_table(cx: &mut TestAppContext) {
        let (window, page) = page(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            let now = SystemTime::now();
            page.update(cx, |page, cx| {
                let mut health = HashMap::new();
                health.insert(
                    "logs".to_string(),
                    IndexHealth {
                        status: HealthStatus::Red,
                        primary_shards: Some(1),
                        replica_shards: Some(1),
                        ..IndexHealth::default()
                    },
                );
                page.index_health.apply(Ok(health), now);
                page.stats
                    .apply(Err(FetchFailure::Transient("HTTP 500".into())), now);
                page.sync_indices(cx);
                cx.notify();
            });
            window.render_frame(cx);
            assert_eq!(
                window.find("monitoring-indices-count").label(),
                Some("1 index")
            );
            page.read_with(cx, |page, cx| {
                let delegate = page.index_table.read(cx).delegate();
                assert_eq!(delegate.cell_label(0, 0, cx).as_deref(), Some("logs"));
                assert_eq!(delegate.cell_label(0, 1, cx).as_deref(), Some("Red"));
                assert_eq!(
                    delegate.cell_label(0, 2, cx).as_deref(),
                    Some("—"),
                    "no doc count without _stats"
                );
                assert_eq!(delegate.cell_label(0, 6, cx).as_deref(), Some("1"));
            });
            let status = window
                .find("monitoring-indices-status")
                .label()
                .unwrap_or_default()
                .to_string();
            assert!(
                status.contains("Index stats is unavailable: HTTP 500"),
                "{status}"
            );

            page.update(cx, |page, cx| {
                page.stats
                    .apply(Err(FetchFailure::Forbidden("HTTP 403".into())), now);
                cx.notify();
            });
            window.render_frame(cx);
            assert!(window.try_find("monitoring-indices-retry").is_some());

            page.update(cx, |page, cx| page.retry(cx));
            window.render_frame(cx);
            assert!(
                window.try_find("monitoring-indices-retry").is_none(),
                "Retry clears the forbidden state"
            );
        })
        .unwrap();
    }

    /// Resizing the window switches both tables to their narrow columns and back without
    /// rebuilding the page or losing the rows.
    #[gpui_kit::test]
    fn a_narrow_window_drops_the_secondary_columns(cx: &mut TestAppContext) {
        let (window, page) = page(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
            page.read_with(cx, |page, cx| {
                assert_eq!(page.node_table.read(cx).delegate().columns_count(cx), 10);
                assert_eq!(page.index_table.read(cx).delegate().columns_count(cx), 8);
            });
        })
        .unwrap();

        cx.simulate_window_resize(window, size(px(800.), px(600.)));
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            page.read_with(cx, |page, cx| {
                let state = page.node_table.read(cx);
                assert_eq!(state.delegate().columns_count(cx), 7);
                assert_eq!(
                    state.delegate().column(1, cx).key.to_string(),
                    "cpu",
                    "roles, GC and rejections leave first; load stays"
                );
                let state = page.index_table.read(cx);
                assert_eq!(state.delegate().columns_count(cx), 6);
                assert_eq!(
                    state.delegate().column(3, cx).key.to_string(),
                    "storage",
                    "the shard columns leave before throughput"
                );
            });
        })
        .unwrap();

        cx.simulate_window_resize(window, size(px(1400.), px(900.)));
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            page.read_with(cx, |page, cx| {
                assert_eq!(page.node_table.read(cx).delegate().columns_count(cx), 10);
                assert_eq!(page.index_table.read(cx).delegate().columns_count(cx), 8);
            });
        })
        .unwrap();
    }

    /// Every state the shard APIs can report has a stable label; none fall through to an empty
    /// cell, which would look like a layout bug rather than a state.
    #[test]
    fn every_shard_state_has_a_label() {
        assert_eq!(shard_state_text(ShardState::Started), "Started");
        assert_eq!(shard_state_text(ShardState::Initializing), "Initializing");
        assert_eq!(shard_state_text(ShardState::Relocating), "Relocating");
        assert_eq!(shard_state_text(ShardState::Unassigned), "Unassigned");
        assert_eq!(shard_state_text(ShardState::Unknown), "Unknown");
    }

    /// The tables and the status tile show the localized status words; the English locale
    /// reads the same as the values the cluster reports.
    #[test]
    fn cluster_health_uses_the_localized_status_words() {
        assert_eq!(health_text(HealthStatus::Green), "Green");
        assert_eq!(health_text(HealthStatus::Yellow), "Yellow");
        assert_eq!(health_text(HealthStatus::Red), "Red");
        assert_eq!(health_text(HealthStatus::Unknown), "Unknown");
    }

    /// Selecting a row only arms the Details button; a double click opens the detail. Going back
    /// returns to the overview without dropping the samples the page already has.
    #[gpui_kit::test]
    fn a_double_click_opens_a_node_detail_and_back_keeps_the_samples(cx: &mut TestAppContext) {
        let (window, page) = page(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            let now = SystemTime::now();
            page.update(cx, |page, cx| {
                page.nodes.apply(Ok(vec![named("n1", "Alpha")]), now);
                page.sync_nodes(Some(&[]), None, now, cx);
                cx.notify();
            });
            window.render_frame(cx);
        })
        .unwrap();

        // Effects raised inside a window update are flushed when it returns, so the events are
        // sent from the test context where the subscription has already been delivered.
        page.update(cx, |page, cx| {
            page.node_table
                .update(cx, |_, cx| cx.emit(TableEvent::SelectRow(0)));
        });
        page.read_with(cx, |page, _| {
            assert_eq!(page.selected_node.as_deref(), Some("n1"));
            assert_eq!(page.detail, None, "selection alone stays on the overview");
        });

        page.update(cx, |page, cx| {
            page.node_table
                .update(cx, |_, cx| cx.emit(TableEvent::DoubleClickedRow(0)));
        });
        page.read_with(cx, |page, _| {
            assert_eq!(page.detail, Some(Detail::Node("n1".into())));
            assert_eq!(
                page.nodes.data.as_ref().map(Vec::len),
                Some(1),
                "opening the detail does not discard the samples"
            );
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("monitoring-node-detail").is_some());
            assert!(
                window.try_find("monitoring-node-resources").is_some(),
                "the resources band replaces the fact grid"
            );
            assert!(window.try_find("monitoring-node-totals").is_some());
            assert!(
                window.try_find("monitoring-node-io").is_none(),
                "a node without IO stats does not get an empty IO band"
            );
            let cpu = window
                .find("monitoring-node-cpu")
                .label()
                .unwrap_or_default()
                .to_string();
            assert!(cpu.contains("CPU: 40%"), "{cpu}");
            assert!(
                window.try_find("monitoring-nodes-table").is_none(),
                "the detail replaces the overview body"
            );

            window.click("monitoring-detail-back", cx);
            window.render_frame(cx);
            assert!(window.try_find("monitoring-node-detail").is_none());
            assert!(window.try_find("monitoring-nodes-table").is_some());
        })
        .unwrap();
        page.read_with(cx, |page, _| assert_eq!(page.detail, None));
    }

    /// A node that reports IO counters keeps the read/write band.
    #[gpui_kit::test]
    fn a_node_with_io_counters_shows_the_io_band(cx: &mut TestAppContext) {
        let (window, page) = page(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            let now = SystemTime::now();
            page.update(cx, |page, cx| {
                let mut node = named("n1", "Alpha");
                node.io_read_operations = Some(12);
                page.nodes.apply(Ok(vec![node]), now);
                page.sync_nodes(Some(&[]), None, now, cx);
                page.open_node("n1".into(), cx);
                cx.notify();
            });
            window.render_frame(cx);
            assert!(window.try_find("monitoring-node-io").is_some());
            assert!(window.try_find("monitoring-node-io-read").is_some());
        })
        .unwrap();
    }

    /// Shards are fetched only when an index detail opens, and node ids are resolved to the names
    /// the rest of the page uses. Closing the detail throws the rows away.
    #[gpui_kit::test]
    fn opening_an_index_fetches_shards_on_demand(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let server = MockServer::start();
        let health = server.mock(|when, then| {
            when.method(GET)
                .path("/_cluster/health/logs")
                .query_param("level", "shards")
                .query_param("filter_path", "indices");
            then.status(200).body(
                r#"{"indices":{"logs":{"shards":{"0":[{"primary_active":true,
                    "active_shards":1,"unassigned_shards":0}]}}}}"#,
            );
        });
        let stats = server.mock(|when, then| {
            when.method(GET)
                .path("/logs/_stats")
                .query_param("level", "shards");
            then.status(200).body(
                r#"{"indices":{"logs":{"shards":{"0":[{"routing":{"node":"n1","primary":true,
                    "state":"STARTED"},"docs":{"count":10},
                    "store":{"size_in_bytes":2048}}]}}}}"#,
            );
        });
        let http = Arc::new(Client::new(es_client::Config::new(server.base_url())).unwrap());

        let (window, page) = page(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            let now = SystemTime::now();
            page.update(cx, |page, cx| {
                page.http = Some(http);
                page.nodes.apply(Ok(vec![named("n1", "Alpha")]), now);
                page.sync_nodes(Some(&[]), None, now, cx);
                page.index_rows = vec![IndexRow {
                    name: "logs".into(),
                    ..IndexRow::default()
                }];
                page.refresh_index_rows(cx);
                cx.notify();
            });
            window.render_frame(cx);
        })
        .unwrap();

        assert_eq!(health.calls(), 0, "shards are not part of the polling loop");
        assert_eq!(stats.calls(), 0);

        page.update(cx, |page, cx| page.open_index("logs".into(), cx));
        wait_for(cx, |_| health.calls() == 1 && stats.calls() == 1);
        wait_for(cx, |cx| {
            page.read_with(cx, |page, cx| {
                page.shard_table.read(cx).delegate().rows_count(cx) == 1
            })
        });
        page.read_with(cx, |page, cx| {
            assert_eq!(page.detail, Some(Detail::Index("logs".into())));
            assert!(!page.shards_in_flight);
            assert_eq!(page.shards_for.as_deref(), Some("logs"));
            let delegate = page.shard_table.read(cx).delegate();
            assert_eq!(delegate.cell_label(0, 0, cx).as_deref(), Some("0"));
            assert_eq!(delegate.cell_label(0, 1, cx).as_deref(), Some("Primary"));
            assert_eq!(delegate.cell_label(0, 2, cx).as_deref(), Some("Started"));
            assert_eq!(
                delegate.cell_label(0, 3, cx).as_deref(),
                Some("Alpha"),
                "the shard table shows the node name, not its id"
            );
        });

        page.update(cx, |page, cx| page.close_detail(cx));
        page.read_with(cx, |page, _| {
            assert_eq!(page.detail, None);
            assert_eq!(page.shards_for, None);
            assert!(page.shards.data.is_none());
        });
    }

    /// The index detail draws summary cards and a shard-state bar, not a grid of labelled values.
    #[gpui_kit::test]
    fn an_index_detail_shows_cards_and_a_shard_mix(cx: &mut TestAppContext) {
        let (window, page) = page(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            page.update(cx, |page, cx| {
                page.index_rows = vec![IndexRow {
                    name: "logs".into(),
                    health: HealthStatus::Yellow,
                    docs: Some(42),
                    store_bytes: Some(2_048),
                    primary_shards: Some(1),
                    replica_shards: Some(1),
                    active_shards: Some(1),
                    unassigned_shards: Some(1),
                    segments_count: Some(1),
                    ..IndexRow::default()
                }];
                page.refresh_index_rows(cx);
                page.open_index("logs".into(), cx);
                cx.notify();
            });
            window.render_frame(cx);
            assert!(window.try_find("monitoring-index-summary").is_some());
            assert!(
                window.try_find("monitoring-index-shard-state").is_none(),
                "shard health lives in the summary, not in a second panel"
            );
            assert!(window.try_find("monitoring-index-shard-mix").is_some());
            let shards = window
                .find("monitoring-index-shard-count")
                .label()
                .unwrap_or_default()
                .to_string();
            assert_eq!(shards, "Active shards: 1. 2 total · 1 unassigned");
            let docs = window
                .find("monitoring-index-docs")
                .label()
                .unwrap_or_default()
                .to_string();
            assert!(docs.contains("42"), "{docs}");
            assert!(docs.contains("1 active shard"), "{docs}");
            let storage = window
                .find("monitoring-index-storage")
                .label()
                .unwrap_or_default()
                .to_string();
            assert!(storage.contains("1 segment"), "{storage}");
        })
        .unwrap();
    }

    /// The shard table's empty text distinguishes a load in progress from an index that really has
    /// no shards; both would otherwise look like an empty table.
    #[gpui_kit::test]
    fn shard_empty_text_distinguishes_loading_from_no_rows(cx: &mut TestAppContext) {
        let (_window, page) = page(cx);
        page.update(cx, |page, cx| {
            page.shards_in_flight = true;
            page.sync_shard_rows(cx);
            assert_eq!(
                page.shard_table.read(cx).delegate().empty.as_ref(),
                "Loading shards…"
            );

            page.shards_in_flight = false;
            page.shards.error = Some(FetchFailure::Transient("boom".into()));
            page.sync_shard_rows(cx);
            assert_eq!(
                page.shard_table.read(cx).delegate().empty.as_ref(),
                "Shard data is unavailable."
            );

            page.shards.error = None;
            page.sync_shard_rows(cx);
            assert_eq!(
                page.shard_table.read(cx).delegate().empty.as_ref(),
                "No shards reported for this index."
            );
        });
    }

    /// Downsampling keeps the range's ends, keeps peaks for percentages and averages throughput.
    #[test]
    fn history_downsampling_keeps_peaks_and_the_range() {
        let start = SystemTime::UNIX_EPOCH + Duration::from_secs(10_000);
        let points: Vec<ChartPoint> = (0..1_000)
            .map(|step| ChartPoint {
                at: start + Duration::from_secs(step),
                value: step as f64,
            })
            .collect();
        let peaks = downsample(points.clone(), 100, Bucket::Max);
        assert!(peaks.len() <= 100);
        assert_eq!(peaks.first().unwrap().at, start);
        assert_eq!(
            peaks.last().unwrap().value,
            999.0,
            "the newest peak survives"
        );

        let means = downsample(points, 100, Bucket::Mean);
        assert!(
            means.first().unwrap().value < peaks.first().unwrap().value,
            "an averaged bucket sits below its peak"
        );
    }

    #[test]
    fn history_series_ignores_points_outside_the_range() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(100_000);
        let point = |ago: u64, cpu: f64| HistoryPoint {
            at: unix_millis(now - Duration::from_secs(ago)),
            cluster: "c".into(),
            status: HealthStatus::Green,
            cpu_percent: Some(cpu),
            heap_percent: Some(cpu + 1.0),
            indexing_per_sec: Some(cpu),
            ..HistoryPoint::default()
        };
        let points = vec![point(2 * 3_600, 10.0), point(30, 20.0), point(10, 30.0)];
        let series = history_series(&points, HistoryRange::Hour, now);
        assert_eq!(series.cpu.len(), 2);
        assert_eq!(series.cpu[0].value, 20.0);
        assert_eq!(series.cpu[1].value, 30.0);
        assert_eq!(series.indexing.len(), 2);
        assert_eq!(history_series(&points, HistoryRange::Day, now).cpu.len(), 3);
    }

    #[test]
    fn history_spans_read_in_the_largest_useful_unit() {
        assert_eq!(span_figure(Duration::from_secs(45)), "45s");
        assert_eq!(span_figure(Duration::from_secs(12 * 60)), "12m");
        assert_eq!(
            span_figure(Duration::from_secs(3 * 3_600 + 10 * 60)),
            "3h 10m"
        );
        assert_eq!(
            span_figure(Duration::from_secs(2 * 86_400 + 4 * 3_600)),
            "2d 4h"
        );
    }

    /// A connection's name is what files its history; switching or dropping it discards the view's
    /// old samples so two clusters never share a chart.
    #[gpui_kit::test]
    fn switching_connections_resets_the_history_view(cx: &mut TestAppContext) {
        let (_window, page) = page(cx);
        page.update(cx, |page, cx| {
            page.set_client(None, Some("alpha"), cx);
            assert_eq!(page.history.cluster, Some(connection_key("alpha")));
            page.history.points.push(HistoryPoint::default());
            page.set_client(None, Some("beta"), cx);
            assert_eq!(page.history.cluster, Some(connection_key("beta")));
            assert!(page.history.points.is_empty());
            page.set_client(None, None, cx);
            assert_eq!(page.history.cluster, None);
        });
    }

    /// The overview's History section reports the kept samples, offers its range and retention
    /// controls, and draws a chart once there are two points.
    #[gpui_kit::test]
    fn the_history_section_shows_samples_and_controls(cx: &mut TestAppContext) {
        let (window, page) = page(cx);
        cx.simulate_window_resize(window, size(px(1280.), px(801.)));
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            let now = SystemTime::now();
            page.update(cx, |page, cx| {
                page.history.cluster = Some(connection_key("c1"));
                page.history.loaded = true;
                let first = unix_millis(now - Duration::from_secs(4 * 60));
                page.history.points = (0..5)
                    .map(|step| HistoryPoint {
                        at: first + step * 60_000,
                        cluster: connection_key("c1"),
                        status: if step == 4 {
                            HealthStatus::Yellow
                        } else {
                            HealthStatus::Green
                        },
                        cpu_percent: Some(10.0 + step as f64),
                        heap_percent: Some(40.0),
                        disk_percent: Some(60.0),
                        indexing_per_sec: Some(5.0 + step as f64),
                        search_per_sec: Some(2.0),
                        ..HistoryPoint::default()
                    })
                    .collect();
                cx.notify();
            });
            window.render_frame(cx);
            assert!(window.try_find("monitoring-history").is_some());
            let samples = window
                .find("monitoring-history-samples")
                .label()
                .unwrap_or_default()
                .to_string();
            assert!(samples.starts_with("Samples: 5."), "{samples}");
            let coverage = window
                .find("monitoring-history-coverage")
                .label()
                .unwrap_or_default()
                .to_string();
            assert!(
                coverage.contains("4m"),
                "coverage shows the span: {coverage}"
            );
            let attention = window
                .find("monitoring-history-attention")
                .label()
                .unwrap_or_default()
                .to_string();
            assert!(attention.contains("1 yellow"), "{attention}");
            for id in [
                "monitoring-history-range-1h",
                "monitoring-history-range-6h",
                "monitoring-history-range-24h",
                "monitoring-history-range-7d",
            ] {
                assert!(!window.find_all(id).is_empty(), "{id} exists");
            }
            assert!(
                !window.find_all("monitoring-history-retention").is_empty(),
                "retention is configurable from the view"
            );
            assert!(
                !window
                    .find_all("monitoring-history-chart-cpu-plot")
                    .is_empty(),
                "five points draw the pressure chart"
            );

            page.update(cx, |page, cx| {
                page.set_history_range(HistoryRange::Hour, cx);
                page.toggle_history(cx);
            });
            assert_eq!(page.read(cx).history.range, HistoryRange::Hour);
            assert!(!page.read(cx).history.config.enabled);
        })
        .unwrap();
    }

    /// A recorded sample reaches the file through the writer task, and the stored point keeps the
    /// derived values the History charts need after a restart.
    #[gpui_kit::test]
    fn recording_a_sample_appends_it_to_the_local_history(cx: &mut TestAppContext) {
        let dir =
            std::env::temp_dir().join(format!("esdeck-monitoring-writer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let paths = dashboard_history::Paths {
            config: dir.join("dashboard.json"),
            samples: dir.join("monitoring-history.jsonl"),
        };
        let (window, page) = page(cx);
        let cluster = connection_key("c1");
        cx.update_window(window, |_, _, cx| {
            page.update(cx, |page, cx| {
                page.history.config = dashboard_history::Config::default();
                page.history.paths = Some(paths.clone());
                page.history.writer = Some(start_history_writer(paths.samples.clone(), cx));
                page.history.cluster = Some(cluster.clone());
                let first = SystemTime::now() - Duration::from_secs(5);
                let mut before = node("n1", 10.0, 20.0, 10, 100, 0, 0);
                before.indexing_time_millis = Some(1_000);
                before.search_time_millis = Some(500);
                page.samples.push_back(cluster_sample(first, vec![before]));
                let mut after = node("n1", 40.0, 30.0, 10, 100, 50, 25);
                after.indexing_time_millis = Some(1_100);
                after.search_time_millis = Some(550);
                let second = cluster_sample(first + Duration::from_secs(5), vec![after]);
                page.record_history(&second);
            });
        })
        .unwrap();
        for _ in 0..200 {
            cx.run_until_parked();
            if paths.samples.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let loaded =
            es_client::monitoring_history::load(&paths.samples, &cluster, SystemTime::UNIX_EPOCH)
                .unwrap();
        assert_eq!(loaded.points.len(), 1);
        let point = &loaded.points[0];
        assert_eq!(point.status, HealthStatus::Green);
        assert_eq!(point.cpu_percent, Some(40.0));
        assert_eq!(point.indexing_per_sec, Some(10.0));
        assert!(
            point.search_latency_ms.is_some(),
            "rates are computed when the sample is written"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Runs the test app until `done` holds, allowing a real HTTP response to arrive.
    fn wait_for(cx: &mut TestAppContext, mut done: impl FnMut(&mut TestAppContext) -> bool) {
        for _ in 0..500 {
            cx.run_until_parked();
            if done(cx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the shard request did not arrive");
    }
    /// A polled sample that starts an alert reaches the bell: the count appears on the button, the
    /// header still fits the window, and a later healthy sample adds nothing.
    #[gpui_kit::test]
    fn a_polled_alert_reaches_the_bell(cx: &mut TestAppContext) {
        let (window, page) = page(cx);
        cx.simulate_window_resize(window, size(px(1280.), px(801.)));
        cx.update_window(window, |_, window, cx| {
            page.update(cx, |page, cx| {
                let mut red = sample();
                red.status = HealthStatus::Red;
                red.unassigned_shards = Some(2);
                page.apply(
                    Fetched {
                        health: Some(Ok(red)),
                        nodes: Some(Ok(vec![node("n1", 10.0, 50.0, 10, 100, 1, 1)])),
                        stats: None,
                        index_health: None,
                        slow_attempted: false,
                    },
                    cx,
                );
                assert_eq!(page.alerts.unread(), 2, "red health and unassigned shards");
            });
            window.render_frame(cx);
            let bell = window.find("monitoring-alerts").bounds();
            let header = window.find("monitoring-header").bounds();
            assert!(bell.size.width > px(0.));
            assert!(
                bell.right() <= header.right(),
                "the bell stays inside the header"
            );

            page.update(cx, |page, cx| {
                page.apply(
                    Fetched {
                        health: Some(Ok(sample())),
                        nodes: Some(Ok(vec![node("n1", 10.0, 50.0, 10, 100, 2, 2)])),
                        stats: None,
                        index_health: None,
                        slow_attempted: false,
                    },
                    cx,
                );
                assert_eq!(page.alerts.unread(), 2, "a healthy sample adds nothing");
                page.mark_alerts_read(cx);
                assert_eq!(page.alerts.unread(), 0);
                page.clear_alerts(cx);
                assert_eq!(page.alerts.alerts().len(), 0);
            });
        })
        .unwrap();
    }

    /// Every alert sentence and rule label resolves to text: a missing translation key would show
    /// the key itself in the menu.
    #[test]
    fn alert_texts_resolve_for_every_rule() {
        for rule in AlertRule::ALL {
            let alert = Alert {
                rule,
                at: SystemTime::UNIX_EPOCH,
                subject: Some("node-1".into()),
                value: Some(92.4),
            };
            for text in [alert_text(&alert), alert_rule_label(rule)] {
                assert!(
                    !text.is_empty() && !text.starts_with("app."),
                    "{rule:?} resolves to {text:?}"
                );
            }
        }
        let heap = Alert {
            rule: AlertRule::HeapHigh,
            at: SystemTime::UNIX_EPOCH,
            subject: Some("node-1".into()),
            value: Some(92.4),
        };
        let text = alert_text(&heap);
        assert!(text.contains("node-1") && text.contains("92"), "{text}");
    }
}
