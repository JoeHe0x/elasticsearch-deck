//! The Monitoring page: cluster health, the charts it feeds, and the node and index tables.
//!
//! Sampling is owned here rather than by [`crate::console::Console`] so the page can stop its
//! in-flight work and its clock in one place. A tick asks its endpoints in parallel, parses on the
//! background executor, and then applies each result independently. Cluster health and node stats
//! run at the fast pace; the heavier index stats and per-index health run every sixth tick. The
//! page is sampled only while it is the visible page, a cluster is connected, the window is active
//! and sampling is not paused; losing any of those drops the task, which cancels the HTTP call as
//! well as the timer.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use es_client::monitoring::{
    ClusterSample, HealthSample, HealthStatus, IndexHealth, IndexRow, IndexStatsRow, NodeSample,
    health_request, index_health_request, max_cpu_percent, max_disk_used_percent,
    max_heap_used_percent, merge_indices, node_rates, nodes_request, parse_health,
    parse_index_health, parse_indices_stats, parse_nodes_stats, rates, stats_request,
};
use es_client::{Client, Request, Response};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::chart::LineChart;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::table::{Column, DataTable, TableDelegate, TableState};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Icon, Side, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, App, AppContext as _, AsyncApp, Context, Entity, FontWeight, Hsla,
    InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, Window, div, px,
};

use crate::surface::Surfaces;

/// The default sampling pace. The cluster and node endpoints are cheap enough to poll this often
/// without turning the Monitoring page into a load generator.
const DEFAULT_INTERVAL: Duration = Duration::from_secs(5);

/// The paces offered by the page header.
const INTERVALS: [u64; 4] = [2, 5, 10, 30];

/// The number of fast samples kept in memory, independent of how long the app runs.
const MAX_SAMPLES: usize = 300;

/// How many fast ticks separate two slow ticks. Index stats and per-index health are much larger
/// responses than health and node stats, so they are polled a sixth as often: 30 seconds at the
/// default pace, 12 seconds at the fastest.
const SLOW_EVERY: u32 = 6;

/// The chart windows offered by the page. The buffer holds about twenty-five minutes at the
/// default pace, so fifteen is the widest span that is always full.
const WINDOWS: [(u64, &str); 3] = [
    (60, "Last 1 minute"),
    (300, "Last 5 minutes"),
    (900, "Last 15 minutes"),
];

/// The default chart window.
const DEFAULT_WINDOW: Duration = Duration::from_secs(300);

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

/// The series the chart grid draws. Percentages are the worst node's value, because a single hot
/// node matters more than the cluster average; throughput is summed, because the charts answer
/// how much work the cluster did.
#[derive(Default)]
struct ChartSeries {
    cpu: Vec<ChartPoint>,
    heap: Vec<ChartPoint>,
    disk: Vec<ChartPoint>,
    indexing: Vec<ChartPoint>,
    search: Vec<ChartPoint>,
}

/// How a chart's values are written in its latest-value label, tooltip and axis.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Unit {
    Percent,
    PerSecond,
}

impl Unit {
    fn value_text(self, value: f64) -> SharedString {
        match self {
            Self::Percent => format!("{value:.0}%").into(),
            Self::PerSecond if value >= 1000.0 => format!("{:.1}k/s", value / 1000.0).into(),
            Self::PerSecond if value < 10.0 => format!("{value:.1}/s").into(),
            Self::PerSecond => format!("{value:.0}/s").into(),
        }
    }

    fn axis_text(self, value: f64) -> String {
        match self {
            Self::Percent => format!("{value:.0}%"),
            Self::PerSecond if value >= 1000.0 => format!("{:.1}k", value / 1000.0),
            Self::PerSecond if value < 10.0 => format!("{value:.1}"),
            Self::PerSecond => format!("{value:.0}"),
        }
    }
}

/// The five charts, in grid order. The variants own the labels so a chart cannot be added with a
/// title but no aggregation, or a rate rendered as a percentage.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ChartKind {
    Cpu,
    Heap,
    Disk,
    Indexing,
    Search,
}

impl ChartKind {
    const ALL: [Self; 5] = [
        Self::Cpu,
        Self::Heap,
        Self::Disk,
        Self::Indexing,
        Self::Search,
    ];

    fn title(self) -> &'static str {
        match self {
            Self::Cpu => "CPU",
            Self::Heap => "JVM heap",
            Self::Disk => "Disk",
            Self::Indexing => "Indexing",
            Self::Search => "Search",
        }
    }

    fn aggregation(self) -> &'static str {
        match self {
            Self::Cpu | Self::Heap | Self::Disk => "max node",
            Self::Indexing | Self::Search => "sum",
        }
    }

    fn unit(self) -> Unit {
        match self {
            Self::Cpu | Self::Heap | Self::Disk => Unit::Percent,
            Self::Indexing | Self::Search => Unit::PerSecond,
        }
    }

    fn slug(self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::Heap => "heap",
            Self::Disk => "disk",
            Self::Indexing => "indexing",
            Self::Search => "search",
        }
    }

    fn heading(self) -> String {
        format!("{} ({})", self.title(), self.aggregation())
    }

    fn points(self, series: &ChartSeries) -> &[ChartPoint] {
        match self {
            Self::Cpu => &series.cpu,
            Self::Heap => &series.heap,
            Self::Disk => &series.disk,
            Self::Indexing => &series.indexing,
            Self::Search => &series.search,
        }
    }
}

/// One node as the table draws it. Rates are absent when the node has no earlier counter value,
/// either because it joined recently or because only one node sample has arrived.
#[derive(Clone, Debug, PartialEq)]
struct NodeRow {
    /// The node id; names are not guaranteed to be unique.
    id: String,
    name: SharedString,
    roles: SharedString,
    cpu: Option<f64>,
    heap: Option<f64>,
    disk: Option<f64>,
    indexing: Option<f64>,
    search: Option<f64>,
}

/// The node table's columns, in display order. Compact mode drops [`Self::Roles`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NodeColumn {
    Name,
    Roles,
    Cpu,
    Heap,
    Disk,
    Indexing,
    Search,
}

impl NodeColumn {
    const ALL: [Self; 7] = [
        Self::Name,
        Self::Roles,
        Self::Cpu,
        Self::Heap,
        Self::Disk,
        Self::Indexing,
        Self::Search,
    ];

    fn key(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Roles => "roles",
            Self::Cpu => "cpu",
            Self::Heap => "heap",
            Self::Disk => "disk",
            Self::Indexing => "indexing",
            Self::Search => "search",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Name => "Node",
            Self::Roles => "Roles",
            Self::Cpu => "CPU",
            Self::Heap => "Heap",
            Self::Disk => "Disk",
            Self::Indexing => "Indexing/s",
            Self::Search => "Search/s",
        }
    }

    /// Fixed widths keep the numeric columns on the same axis from row to row; they are table
    /// geometry rather than page layout, so they do not use the rem scale.
    fn width(self) -> Pixels {
        match self {
            Self::Name => px(200.),
            Self::Roles => px(150.),
            Self::Cpu | Self::Heap | Self::Disk => px(64.),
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
            Self::Heap => percent_text(row.heap),
            Self::Disk => percent_text(row.disk),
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
        .filter(|column| !(compact && *column == NodeColumn::Roles))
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

fn rate_text(value: Option<f64>) -> SharedString {
    match value {
        Some(value) => Unit::PerSecond.value_text(value),
        None => "—".into(),
    }
}

/// The index table's columns, in display order. Compact mode drops both shard-count columns and
/// keeps name, health, docs and storage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IndexColumn {
    Name,
    Health,
    Docs,
    Storage,
    Primaries,
    Replicas,
}

impl IndexColumn {
    const ALL: [Self; 6] = [
        Self::Name,
        Self::Health,
        Self::Docs,
        Self::Storage,
        Self::Primaries,
        Self::Replicas,
    ];

    fn key(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Health => "health",
            Self::Docs => "docs",
            Self::Storage => "storage",
            Self::Primaries => "primaries",
            Self::Replicas => "replicas",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Name => "Index",
            Self::Health => "Health",
            Self::Docs => "Docs",
            Self::Storage => "Storage",
            Self::Primaries => "Primary shards",
            Self::Replicas => "Replica shards",
        }
    }

    /// Fixed widths keep the numeric columns aligned from row to row; these are table geometry
    /// rather than page layout, so they do not use the rem scale.
    fn width(self) -> Pixels {
        match self {
            Self::Name => px(240.),
            Self::Health => px(80.),
            Self::Docs => px(96.),
            Self::Storage => px(96.),
            Self::Primaries | Self::Replicas => px(110.),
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

fn health_text(status: HealthStatus) -> &'static str {
    match status {
        HealthStatus::Green => "Green",
        HealthStatus::Yellow => "Yellow",
        HealthStatus::Red => "Red",
        HealthStatus::Unknown => "Unknown",
    }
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
    stats: Option<Result<Vec<IndexStatsRow>, FetchFailure>>,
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

/// The Monitoring page state. It owns the sampling task, the last values from each endpoint, the
/// in-memory sample window and the index table's rows. Rendering reads only already-computed
/// values.
pub struct Monitoring {
    http: Option<Arc<Client>>,
    /// Whether Monitoring is the page on screen.
    active: bool,
    /// Whether the window is active. Kept beside `active` so a page switch can decide without
    /// waiting for the next activation event.
    window_active: bool,
    paused: bool,
    interval: Duration,
    /// How much of the sample buffer the charts show.
    window: Duration,
    /// The polling task; replacing or dropping it cancels the timer and any request in flight.
    task: Option<gpui_kit::Task<()>>,
    /// Whether a request is in flight right now, for the first-load indicator.
    in_flight: bool,
    health: Endpoint<HealthSample>,
    nodes: Endpoint<Vec<NodeSample>>,
    stats: Endpoint<Vec<IndexStatsRow>>,
    index_health: Endpoint<HashMap<String, IndexHealth>>,
    /// How many fast ticks remain before the next slow tick. Zero means the next tick is slow,
    /// which is how a start, resume or interval change gets index data immediately. Counting ticks
    /// rather than wall-clock time keeps the slow rhythm tied to the fast one, as designed.
    slow_countdown: u32,
    samples: VecDeque<es_client::monitoring::ClusterSample>,
    /// Merged index rows from the last slow tick, before the filter is applied. The index table
    /// reads the filtered subset so a keystroke never re-merges the two responses.
    index_rows: Vec<IndexRow>,
    /// The node table's rows and column layout. Its own Entity so table focus, scrolling and
    /// column geometry survive the page's five-second redraw.
    node_table: Entity<TableState<NodeTable>>,
    /// The index table's rows and the filter that narrows them.
    index_table: Entity<TableState<IndexTable>>,
    index_filter: Entity<InputState>,
}

impl Monitoring {
    /// Builds the page with no connection. `Console` supplies one with [`Self::set_client`].
    pub(crate) fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let compact = is_compact(window.viewport_size().width);
        let node_table = cx.new(|cx| {
            TableState::new(
                NodeTable::new(compact, "Waiting for node stats.".into()),
                window,
                cx,
            )
            .row_selectable(false)
            .col_selectable(false)
            .sortable(false)
            .col_movable(false)
            .col_resizable(false)
        });
        let index_filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter indices"));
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
                IndexTable::new(compact, "Waiting for index stats.".into()),
                window,
                cx,
            )
            .row_selectable(false)
            .col_selectable(false)
            .sortable(false)
            .col_movable(false)
            .col_resizable(false)
        });
        let this = Self {
            http: None,
            active: false,
            window_active: window.is_window_active(),
            paused: false,
            interval: DEFAULT_INTERVAL,
            window: DEFAULT_WINDOW,
            task: None,
            in_flight: false,
            health: Endpoint::default(),
            nodes: Endpoint::default(),
            stats: Endpoint::default(),
            index_health: Endpoint::default(),
            slow_countdown: 0,
            samples: VecDeque::new(),
            index_rows: Vec::new(),
            node_table,
            index_table,
            index_filter,
        };
        // The window is the authority on foreground/background; the page cannot sample while it
        // is inactive, and comes back with one immediate tick when it returns.
        cx.observe_window_activation(window, |this, window, cx| {
            let active = window.is_window_active();
            if this.window_active == active {
                return;
            }
            this.window_active = active;
            if active {
                this.start(cx);
            } else {
                this.stop(cx);
            }
            cx.notify();
        })
        .detach();
        // The node table drops a column instead of scrolling for it when the window is narrow.
        cx.observe_window_bounds(window, |this, window, cx| {
            this.set_compact(is_compact(window.viewport_size().width), cx);
        })
        .detach();
        this
    }

    /// Points the page at a connection. Switching to a different client clears every sample and
    /// error so data from two clusters never share a chart; the same client is left untouched.
    pub(crate) fn set_client(&mut self, http: Option<Arc<Client>>, cx: &mut Context<Self>) {
        let unchanged = match (&self.http, &http) {
            (None, None) => true,
            (Some(old), Some(new)) => Arc::ptr_eq(old, new),
            _ => false,
        };
        if unchanged {
            return;
        }
        self.http = http;
        self.task = None;
        self.in_flight = false;
        self.paused = false;
        self.health = Endpoint::default();
        self.nodes = Endpoint::default();
        self.stats = Endpoint::default();
        self.index_health = Endpoint::default();
        self.slow_countdown = 0;
        self.samples.clear();
        self.index_rows.clear();
        let empty = self.node_empty_message();
        self.node_table.update(cx, |state, cx| {
            state.delegate_mut().set_rows(Vec::new(), empty);
            cx.notify();
        });
        self.refresh_index_rows(cx);
        self.start(cx);
    }

    /// Tells the page whether it is the visible page. Sampled only while it is.
    pub(crate) fn set_active(&mut self, active: bool, window: &Window, cx: &mut Context<Self>) {
        self.window_active = window.is_window_active();
        if self.active == active {
            return;
        }
        self.active = active;
        if active {
            self.start(cx);
        } else {
            self.stop(cx);
        }
    }

    /// Drops the connection and all data. Used when the console disconnects.
    pub(crate) fn reset(&mut self, cx: &mut Context<Self>) {
        self.set_client(None, cx);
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
        cx.notify();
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
        if !self.active || !self.window_active || (repeat && self.paused) || !self.is_requestable()
        {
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
            self.push_sample(es_client::monitoring::ClusterSample { at, health, nodes });
        }
        if nodes_arrived {
            self.sync_nodes(previous_nodes.as_deref(), previous_at, at, cx);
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
        self.node_table.update(cx, |state, cx| {
            state.delegate_mut().set_rows(rows, empty);
            cx.notify();
        });
    }

    /// Rebuilds the merged index rows after a slow tick. Each endpoint's last good response is
    /// kept independently, so one failing slow call still leaves the other side of the table
    /// visible; the columns the failed call would supply read `—`.
    fn sync_indices(&mut self, cx: &mut Context<Self>) {
        let mut rows = merge_indices(
            self.stats.data.clone().unwrap_or_default(),
            self.index_health.data.clone().unwrap_or_default(),
        );
        sort_indices(&mut rows);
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

    /// Keeps the window bounded. The buffer is a ring, not a log: the oldest point leaves when
    /// the newest arrives, so memory does not grow with uptime.
    fn push_sample(&mut self, sample: es_client::monitoring::ClusterSample) {
        self.samples.push_back(sample);
        while self.samples.len() > MAX_SAMPLES {
            self.samples.pop_front();
        }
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
                return "Paused".into();
            }
            if self.in_flight {
                return "Sampling…".into();
            }
            return "No data yet".into();
        };
        let age = age_text(at, now);
        if self.paused {
            format!("Paused · updated {age}").into()
        } else if self.is_stale(now) {
            format!("Stale · updated {age}").into()
        } else {
            format!("Updated {age}").into()
        }
    }

    fn issues(&self) -> Vec<SharedString> {
        let mut issues = Vec::new();
        if let Some(issue) = issue("Cluster health", &self.health) {
            issues.push(issue);
        }
        if let Some(issue) = issue("Node stats", &self.nodes) {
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
            "Sampling is paused.".into()
        } else if self.nodes.data.is_some() {
            // The endpoint answered; it just had no node to report.
            "The cluster reported no nodes.".into()
        } else {
            "Waiting for node stats.".into()
        }
    }

    /// What the index table says while it has no rows. A filter that matches nothing is different
    /// from a cluster with no indices, and both are different from the slow endpoints never having
    /// answered.
    fn index_empty_message(&self, query: &str) -> SharedString {
        if !query.is_empty() && !self.index_rows.is_empty() {
            format!("No index matches \"{query}\".").into()
        } else if self.paused {
            "Sampling is paused.".into()
        } else if self.stats.data.is_some() || self.index_health.data.is_some() {
            "The cluster reported no indices.".into()
        } else {
            "Waiting for index stats.".into()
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
        if let Some(issue) = endpoint_issue("Index stats", &self.stats, now) {
            issues.push(issue);
        }
        if let Some(issue) = endpoint_issue("Index health", &self.index_health, now) {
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
            .tooltip("Sampling interval")
            .accessibility_label(format!("Sampling interval: {} seconds", current.as_secs()))
            .dropdown_menu_with_anchor(Anchor::BottomRight, move |menu, _, _| {
                let menu = INTERVALS.iter().fold(menu, |menu, seconds| {
                    let entity = entity.clone();
                    let seconds = *seconds;
                    menu.item(
                        PopupMenuItem::new(format!("{seconds} seconds"))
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
            (IconName::Play, "Resume sampling")
        } else {
            (IconName::Pause, "Pause sampling")
        };
        let pause = Button::new("monitoring-pause")
            .ghost()
            .small()
            .icon(pause_icon)
            .label(if self.paused { "Resume" } else { "Pause" })
            .tooltip(pause_label)
            .accessibility_label(pause_label)
            .on_click(cx.listener(|this, _, _, cx| this.toggle_paused(cx)));
        let refresh = Button::new("monitoring-refresh")
            .ghost()
            .small()
            .icon(IconName::RefreshCw)
            .tooltip("Refresh now")
            .accessibility_label("Refresh now")
            .on_click(cx.listener(|this, _, _, cx| this.refresh_now(cx)));
        let status = self.header_status(SystemTime::now());
        div()
            .id("monitoring-header")
            .test_support()
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Sampling"),
            )
            .child(div().flex_1())
            .child(interval)
            .child(pause)
            .child(refresh)
            .child(
                div()
                    .id("monitoring-updated")
                    .aria_label(status.clone())
                    .test_support()
                    .text_xs()
                    .text_color(muted)
                    .child(status),
            )
    }

    fn render_health(&self, surfaces: Surfaces, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let data = self.health.data.as_ref();
        let (status, color) = match data.map(|h| h.status).unwrap_or(HealthStatus::Unknown) {
            HealthStatus::Green => ("Green", theme.success),
            HealthStatus::Yellow => ("Yellow", theme.warning),
            HealthStatus::Red => ("Red", theme.danger),
            HealthStatus::Unknown => ("Unknown", muted),
        };
        let mut metrics: Vec<gpui_kit::AnyElement> = Vec::new();
        if let Some(health) = data {
            if let Some(nodes) = health.nodes {
                let value = match health.data_nodes {
                    Some(data_nodes) => format!("{nodes} ({data_nodes} data)"),
                    None => nodes.to_string(),
                };
                metrics.push(metric("Nodes", value, theme.foreground, muted));
            }
            if let Some(shards) = health.active_shards {
                metrics.push(metric(
                    "Shards",
                    format!("{shards} active"),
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
            if let Some(pending) = health.pending_tasks.filter(|pending| *pending > 0) {
                metrics.push(metric(
                    "Pending tasks",
                    pending.to_string(),
                    theme.warning,
                    muted,
                ));
            }
        }
        let summary = match data {
            Some(health) => {
                let mut parts = vec![format!("Cluster health: {status}")];
                if let Some(nodes) = health.nodes {
                    parts.push(format!("{nodes} nodes"));
                }
                if let Some(shards) = health.active_shards {
                    parts.push(format!("{shards} active shards"));
                }
                if let Some(unassigned) = health.unassigned_shards {
                    parts.push(format!("{unassigned} unassigned"));
                }
                parts.join("; ")
            }
            None => format!("Cluster health: {status}"),
        };
        let empty_message = data.is_none().then_some({
            if self.paused {
                "Sampling is paused."
            } else {
                "Waiting for the first sample."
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
                            .aria_label(status)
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
                                    .label("Retry")
                                    .on_click(cx.listener(|this, _, _, cx| this.retry(cx))),
                            )
                        }),
                )
            })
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
                            .child(
                                div()
                                    .id("monitoring-charts")
                                    .flex()
                                    .flex_wrap()
                                    .gap_2()
                                    .children(ChartKind::ALL.map(|kind| {
                                        self.render_chart(kind, &series, now, surfaces, cx)
                                    })),
                            )
                            .child(self.render_node_table(surfaces, cx))
                            .child(self.render_index_table(surfaces, cx)),
                    ),
            )
    }

    /// The node table: one row per node in the newest node stats response, sorted by name. The
    /// table scrolls its own rows so a large cluster does not make the page unbounded.
    fn render_node_table(&self, surfaces: Surfaces, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let count = self.nodes.data.as_ref().map(|nodes| nodes.len());
        let summary = count.map(|count| {
            if count == 1 {
                "1 node".to_string()
            } else {
                format!("{count} nodes")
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
                            .child("Nodes"),
                    )
                    .child(div().flex_1())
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
                    .h(px(240.))
                    .child(
                        DataTable::new(&self.node_table)
                            .small()
                            .header_row_height(px(28.))
                            .stripe(true)
                            .accessibility_label("Nodes")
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
                .map(|at| format!("Updated {}", age_text(at, now)))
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
                            .child("Indices"),
                    )
                    .child(div().flex_1())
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
                                .aria_label("Filter indices"),
                        ),
                    ),
            )
            .child(
                div()
                    .id("monitoring-indices-table")
                    .test_support()
                    // The rows scroll inside this viewport; the page itself scrolls through the
                    // charts and the two tables.
                    .h(px(240.))
                    .child(
                        DataTable::new(&self.index_table)
                            .small()
                            .header_row_height(px(28.))
                            .stripe(true)
                            .accessibility_label("Indices")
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
                                    .label("Retry")
                                    .accessibility_label("Retry index stats")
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
            .label(format!("Last {}", window_short(current)))
            .dropdown_caret(true)
            .tooltip("Chart window")
            .accessibility_label(format!("Chart window: {label}"))
            .dropdown_menu_with_anchor(Anchor::BottomRight, move |menu, _, _| {
                let menu = WINDOWS.iter().fold(menu, |menu, (seconds, label)| {
                    let entity = entity.clone();
                    let seconds = *seconds;
                    let label = *label;
                    menu.item(
                        PopupMenuItem::new(label)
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
                    .child("Performance"),
            )
            .child(div().flex_1())
            .child(window)
    }

    /// One card: the heading names the metric and aggregation, the top-right corner the newest
    /// value, and the plot fills the rest. A chart is only drawn from two points; with fewer it
    /// shows why, so a single sample never looks like a flat trend.
    fn render_chart(
        &self,
        kind: ChartKind,
        series: &ChartSeries,
        now: SystemTime,
        surfaces: Surfaces,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let color = match kind {
            ChartKind::Cpu => theme.chart_1,
            ChartKind::Heap => theme.chart_2,
            ChartKind::Disk => theme.chart_3,
            ChartKind::Indexing => theme.chart_4,
            ChartKind::Search => theme.chart_5,
        };
        let points = kind.points(series);
        let unit = kind.unit();
        let latest_text = points
            .last()
            .map(|point| unit.value_text(point.value))
            .unwrap_or_else(|| "—".into());
        let message = self.empty_chart_message(kind, points);
        let chart = (points.len() >= 2).then(|| {
            let data = points.to_vec();
            let max = rate_domain_max(&data);
            let chart = LineChart::new(data)
                .id(format!("monitoring-chart-{}-line", kind.slug()))
                .accessibility_label(chart_label(kind, self.window, &latest_text))
                .name(kind.title())
                .interactive(true)
                .x(move |point| ago_label(point.at, now))
                .y(|point| point.value)
                .tooltip_title(move |point| age_text(point.at, now).into())
                .tooltip_value(move |_, value| unit.value_text(value))
                .stroke(color)
                .linear()
                .x_axis(true)
                .x_tick_count(4)
                .y_axis(true)
                .y_tick_count(4)
                .y_tick_format(move |value| unit.axis_text(value))
                .appear_key(self.window.as_secs());
            match unit {
                Unit::Percent => chart.y_domain(0.0, 100.0),
                // Throughput has no natural ceiling; fit the window's peak from a zero baseline
                // so an idle cluster still has a visible scale.
                Unit::PerSecond => chart.y_domain(0.0, max),
            }
        });
        let body = match chart {
            Some(chart) => div()
                .id(format!("monitoring-chart-{}-plot", kind.slug()))
                .test_support()
                .flex_1()
                .min_h_0()
                .child(chart)
                .into_any_element(),
            None => div()
                .id(format!("monitoring-chart-{}-empty", kind.slug()))
                .aria_label(message.clone())
                .test_support()
                .flex_1()
                .min_h_0()
                .flex()
                .items_center()
                .justify_center()
                .child(div().text_xs().text_color(muted).child(message))
                .into_any_element(),
        };
        div()
            .id(format!("monitoring-chart-{}", kind.slug()))
            .test_support()
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(300.))
            .h(px(200.))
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
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(kind.heading()),
                    )
                    .child(div().flex_1())
                    .child(div().text_xs().text_color(muted).child(latest_text)),
            )
            .child(body)
            .into_any_element()
    }

    fn empty_chart_message(&self, kind: ChartKind, points: &[ChartPoint]) -> SharedString {
        if self.paused {
            return "Sampling is paused.".into();
        }
        if points.is_empty() {
            if self.samples.is_empty() {
                "Waiting for the first sample."
            } else if kind.unit() == Unit::PerSecond && self.samples.len() == 1 {
                // A rate needs the sample before this one; a single counter value has no rate.
                "Waiting for two samples."
            } else {
                "No data in this window."
            }
        } else {
            "Waiting for more samples."
        }
        .into()
    }
}

impl Render for Monitoring {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let surfaces = Surfaces::new(theme);
        div()
            .size_full()
            .id("monitoring-page")
            .test_support()
            .flex()
            .flex_col()
            .gap_2()
            .child(self.render_header(cx))
            .child(self.render_health(surfaces, cx))
            .child(self.render_details(surfaces, cx))
    }
}

/// The failure text for one endpoint, naming whether old data is still on screen.
fn issue<T>(label: &str, endpoint: &Endpoint<T>) -> Option<SharedString> {
    let error = endpoint.error.as_ref()?;
    let state = if endpoint.data.is_some() {
        "is stale"
    } else {
        "is unavailable"
    };
    Some(format!("{label} {state}: {}", error.reason()).into())
}

/// The failure text for one slow endpoint, including when it last succeeded so the index table
/// can say how old the half of its data is.
fn endpoint_issue<T>(label: &str, endpoint: &Endpoint<T>, now: SystemTime) -> Option<SharedString> {
    let error = endpoint.error.as_ref()?;
    let state = if endpoint.data.is_some() {
        "is stale"
    } else {
        "is unavailable"
    };
    let last = endpoint
        .last_success
        .map(|at| format!("; last success {}", age_text(at, now)))
        .unwrap_or_default();
    Some(format!("{label} {state}: {}{last}", error.reason()).into())
}

/// The row count above the index table. While filtering it also states the total, so a narrowed
/// table does not look like a smaller cluster.
fn index_summary(total: usize, shown: usize, filtering: bool) -> String {
    let word = if total == 1 { "index" } else { "indices" };
    if filtering {
        format!("{shown} of {total} {word}")
    } else {
        format!("{total} {word}")
    }
}

fn metric(label: &'static str, value: String, color: Hsla, muted: Hsla) -> gpui_kit::AnyElement {
    div()
        .flex()
        .items_center()
        .gap_1()
        .child(div().text_xs().text_color(muted).child(label))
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
        "just now".to_string()
    } else if seconds < 60 {
        format!("{seconds}s ago")
    } else if seconds < 3_600 {
        format!("{}m ago", seconds / 60)
    } else {
        format!("{}h ago", seconds / 3_600)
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
            }
        }
        previous = Some(sample);
    }
    series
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
                heap: finite(node.heap_used_percent()),
                disk: finite(node.disk_used_percent()),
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

fn window_label(window: Duration) -> &'static str {
    WINDOWS
        .iter()
        .find(|(seconds, _)| Duration::from_secs(*seconds) == window)
        .map(|(_, label)| *label)
        .unwrap_or("Last 5 minutes")
}

/// What a screen reader hears for a chart. It names the metric, its aggregation, the visible span
/// and the newest value, none of which the drawn line conveys without sight.
fn chart_label(kind: ChartKind, window: Duration, latest: &str) -> String {
    format!(
        "{}, {}, latest {latest}",
        kind.heading(),
        window_span(window)
    )
}

fn window_short(window: Duration) -> &'static str {
    match window.as_secs() {
        60 => "1m",
        900 => "15m",
        _ => "5m",
    }
}

/// The span as it reads inside a sentence, such as the chart's accessibility label.
fn window_span(window: Duration) -> &'static str {
    match window.as_secs() {
        60 => "last 1 minute",
        900 => "last 15 minutes",
        _ => "last 5 minutes",
    }
}

/// The x-axis label of a point, relative to now. Relative labels match the header and keep the
/// chart free of a timezone/date-formatting dependency; the exact age is repeated in the tooltip.
fn ago_label(at: SystemTime, now: SystemTime) -> SharedString {
    let seconds = now.duration_since(at).unwrap_or_default().as_secs();
    if seconds == 0 {
        "now".into()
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

/// The endpoints of one tick. They are independent: a failed health call still lets node stats
/// update, and a failed `_stats` still leaves per-index health on screen.
async fn fetch(http: Arc<Client>, wants: Wants, cx: &mut AsyncApp) -> Fetched {
    let slow_attempted = wants.stats || wants.index_health;
    let (health, nodes, stats, index_health) = futures::join!(
        fetch_endpoint(
            http.clone(),
            wants.health,
            health_request(),
            "the cluster monitor privilege"
        ),
        fetch_endpoint(
            http.clone(),
            wants.nodes,
            nodes_request(),
            "the cluster monitor privilege"
        ),
        fetch_endpoint(
            http.clone(),
            wants.stats,
            stats_request(),
            // `_stats` is an index-level endpoint and needs monitor on the indices, not only on
            // the cluster.
            "the index monitor privilege"
        ),
        fetch_endpoint(
            http.clone(),
            wants.index_health,
            index_health_request(),
            "the cluster monitor privilege"
        ),
    );
    // Parsing runs off the UI thread. The bodies are moved, not borrowed, so the await can cross
    // back to the entity update without keeping the response alive.
    let (health, nodes, stats, index_health) = cx
        .background_spawn(async move {
            let health = health.map(|result| {
                result.and_then(|body| {
                    parse_health(&body).ok_or_else(|| {
                        FetchFailure::Transient("the response was not cluster health JSON".into())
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
    privilege: &'static str,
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
    privilege: &'static str,
) -> Result<String, FetchFailure> {
    match result {
        Ok(response) if (200..300).contains(&response.status) => Ok(response.body),
        Ok(response) if response.status == 401 => Err(FetchFailure::Forbidden(
            "HTTP 401; sign in again or check the credentials".into(),
        )),
        // Which privilege is missing depends on the endpoint, so the caller names it.
        Ok(response) if response.status == 403 => Err(FetchFailure::Forbidden(
            format!("HTTP 403; this connection needs {privilege}").into(),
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
    let value: serde_json::Value = serde_json::from_str(body)
        .map_err(|_| FetchFailure::Transient("the node stats response was not JSON".into()))?;
    if !value.get("nodes").is_some_and(serde_json::Value::is_object) {
        return Err(FetchFailure::Transient(
            "the node stats response had no nodes".into(),
        ));
    }
    Ok(parse_nodes_stats(body))
}

/// An index stats response always carries an `indices` object, empty on a cluster with no index.
/// Requiring it keeps a malformed body from reading as a cluster with no indices.
fn parse_stats_body(body: &str) -> Result<Vec<IndexStatsRow>, FetchFailure> {
    let value: serde_json::Value = serde_json::from_str(body)
        .map_err(|_| FetchFailure::Transient("the index stats response was not JSON".into()))?;
    if !value
        .get("indices")
        .is_some_and(serde_json::Value::is_object)
    {
        return Err(FetchFailure::Transient(
            "the index stats response had no indices".into(),
        ));
    }
    Ok(parse_indices_stats(body))
}

/// Per-index health is filtered to `indices`, so that key is the whole body. The same shape check
/// as the other slow endpoint keeps a bad response from looking like an empty cluster.
fn parse_index_health_body(body: &str) -> Result<HashMap<String, IndexHealth>, FetchFailure> {
    let value: serde_json::Value = serde_json::from_str(body)
        .map_err(|_| FetchFailure::Transient("the index health response was not JSON".into()))?;
    if !value
        .get("indices")
        .is_some_and(serde_json::Value::is_object)
    {
        return Err(FetchFailure::Transient(
            "the index health response had no indices".into(),
        ));
    }
    Ok(parse_index_health(body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
    use gpui_kit::{AnyWindowHandle, Entity, TestAppContext, size};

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
        .unwrap()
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
                page.window_active = true;
                page.health.apply(Ok(sample()), SystemTime::now());
                page.nodes.apply(Ok(Vec::new()), SystemTime::now());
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
                page.window_active = true;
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
                page.window_active = true;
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
                "CPU (max node), last 5 minutes, latest 80%"
            );
            assert_eq!(
                chart_label(ChartKind::Indexing, DEFAULT_WINDOW, "10/s"),
                "Indexing (sum), last 5 minutes, latest 10/s"
            );
            assert!(
                window.try_find("monitoring-chart-cpu-empty").is_none(),
                "samples replace the empty state"
            );
        })
        .unwrap();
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
                    .try_find_by_label("Chart window: Last 5 minutes")
                    .is_some()
            );

            window.click("monitoring-window", cx);
            window.render_frame(cx);
            assert!(
                window.try_find_by_label("Last 1 minute").is_some(),
                "the menu offers the shorter window"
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

    #[test]
    fn the_compact_columns_drop_only_roles() {
        assert_eq!(node_columns(false), NodeColumn::ALL.to_vec());
        assert_eq!(
            node_columns(true),
            vec![
                NodeColumn::Name,
                NodeColumn::Cpu,
                NodeColumn::Heap,
                NodeColumn::Disk,
                NodeColumn::Indexing,
                NodeColumn::Search,
            ]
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
                assert_eq!(delegate.cell_label(0, 5, cx).as_deref(), Some("10/s"));
                assert_eq!(delegate.cell_label(0, 6, cx).as_deref(), Some("4.0/s"));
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
            ]
        );
    }

    #[test]
    fn bad_index_bodies_are_failures_not_empty_clusters() {
        assert!(parse_stats_body("not json").is_err());
        assert!(parse_stats_body("{}").is_err());
        assert_eq!(parse_stats_body(r#"{"indices":{}}"#).unwrap().len(), 0);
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
                    stats: Some(Ok(Vec::new())),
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
                    Ok(vec![
                        IndexStatsRow {
                            name: "logs-000001".into(),
                            docs: Some(2_500_000),
                            store_bytes: Some(2 * 1024 * 1024),
                        },
                        IndexStatsRow {
                            name: "metrics".into(),
                            docs: Some(15_000),
                            store_bytes: Some(1024),
                        },
                    ]),
                    now,
                );
                let mut health = HashMap::new();
                health.insert(
                    "logs-000001".to_string(),
                    IndexHealth {
                        status: HealthStatus::Yellow,
                        primary_shards: Some(3),
                        replica_shards: Some(1),
                    },
                );
                health.insert(
                    "metrics".to_string(),
                    IndexHealth {
                        status: HealthStatus::Green,
                        primary_shards: Some(1),
                        replica_shards: Some(0),
                    },
                );
                health.insert(
                    "orphan".to_string(),
                    IndexHealth {
                        status: HealthStatus::Red,
                        primary_shards: None,
                        replica_shards: None,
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
                assert_eq!(delegate.cell_label(0, 4, cx).as_deref(), Some("3"));
                assert_eq!(delegate.cell_label(0, 5, cx).as_deref(), Some("1"));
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
                assert_eq!(delegate.cell_label(0, 4, cx).as_deref(), Some("1"));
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
                assert_eq!(page.node_table.read(cx).delegate().columns_count(cx), 7);
                assert_eq!(page.index_table.read(cx).delegate().columns_count(cx), 6);
            });
        })
        .unwrap();

        cx.simulate_window_resize(window, size(px(800.), px(600.)));
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            page.read_with(cx, |page, cx| {
                let state = page.node_table.read(cx);
                assert_eq!(state.delegate().columns_count(cx), 6);
                assert_eq!(
                    state.delegate().column(1, cx).key.to_string(),
                    "cpu",
                    "roles is the column that leaves"
                );
                let state = page.index_table.read(cx);
                assert_eq!(state.delegate().columns_count(cx), 4);
                assert_eq!(
                    state.delegate().column(3, cx).key.to_string(),
                    "storage",
                    "both shard columns leave before storage"
                );
            });
        })
        .unwrap();

        cx.simulate_window_resize(window, size(px(1400.), px(900.)));
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            page.read_with(cx, |page, cx| {
                assert_eq!(page.node_table.read(cx).delegate().columns_count(cx), 7);
                assert_eq!(page.index_table.read(cx).delegate().columns_count(cx), 6);
            });
        })
        .unwrap();
    }
}
