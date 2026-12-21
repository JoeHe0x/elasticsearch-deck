//! Data Browser: a tab that shows one index or alias as a table, with paging, header sorting and
//! a filter box. Reads are `_search` requests; row changes are staged in memory and sent as one
//! `_bulk` request only after the user confirms.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use es_client::browse::{self, Change, Order, Page, Span};
use es_client::{Client, ClusterMeta, Hits, value_text};
use es_dsl_core::{Fields as _, Token};
use gpui_kit::HighlightStyle;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::dialog::DialogFooter;
use gpui_kit::component::input::{
    Editor, EditorState, Input, InputEvent, InputState, TextDecoration, TextDecorationCollection,
};
use gpui_kit::component::menu::DropdownMenu as _;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::table::{ColumnSort, TableDelegate as _, TableEvent, TableState};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _};
use gpui_kit::{
    AppContext as _, ClipboardItem, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, Role, SharedString, StatefulInteractiveElement as _, Styled as _,
    Task, Window, div, px,
};
use rust_i18n::t;

use crate::completion::{FieldCompletion, highlight_subsequence};
use crate::hits_table::{self, HitsTable};
use crate::paint::Paint;

/// The notification id of a failed page load. One per browser, so a retry replaces the last toast
/// instead of stacking another.
struct LoadFailure;

/// The notification ids of a staged write: one for an outcome and one for a refusal, each per
/// browser, so repeated actions replace their last toast.
struct WriteNotice;
struct WriteFailure;

/// The choices of the page-size button, which cycles through them.
const SIZES: [u64; 4] = [25, 50, 100, 200];
const DEFAULT_SIZE: u64 = 50;

/// A pause between edits starts a new undo step. Without a limit, compatible edits coalesce
/// regardless of elapsed time, so a whole typing session undoes as one.
const UNDO_GROUP_INTERVAL: Duration = Duration::from_millis(300);

enum State {
    Loading,
    Ready {
        rows: usize,
        took: Duration,
        server_ms: Option<u64>,
    },
    Failed(SharedString),
}

/// What the side panel shows: the editable new document, or the selected hit.
#[derive(Clone)]
enum Panel {
    /// The new document's editor. Carried in the panel so a closing panel keeps the draft it was
    /// showing after the live one is dropped.
    New(Entity<EditorState>),
    Document(SharedString),
}

/// The cell preview dialog: the full value as JSON, plus enough of the hit to stage a
/// whole-document replace if the user edits it.
struct CellEdit {
    /// `(_index, _id)` of the document the cell belongs to.
    key: (String, String),
    field: String,
    /// `_id`, `_index` and `_score` name the hit itself; a document write cannot change them.
    metadata: bool,
    /// Whether the cell holds a string, so plain text that is not JSON is still a valid edit.
    text: bool,
    editor: Entity<EditorState>,
    /// Keeps the editor's syntax colors alive for as long as the dialog reads them.
    _paint: Paint,
    /// The document's `_source`, so a staged edit can send the whole document.
    source: serde_json::Map<String, serde_json::Value>,
}

/// The whole-document dialog: the document's `_source` as editable JSON. Staging it queues one
/// whole-document replace, exactly like a cell edit does.
struct DocEdit {
    /// `(_index, _id)` of the document being edited.
    key: (String, String),
    editor: Entity<EditorState>,
    /// Keeps the editor's syntax colors alive for as long as the dialog reads them.
    _paint: Paint,
}

pub struct DataBrowser {
    client: Arc<Client>,
    meta: Option<ClusterMeta>,
    target: String,
    filter: Entity<EditorState>,
    /// The filter box's syntax colors, kept so text set from code is painted like typed text.
    filter_colors: TextDecorationCollection,
    /// The filter in effect; the box may hold text that was not applied yet.
    applied: String,
    /// Zero-based.
    page: u64,
    size: u64,
    /// The clicked column and its direction. The column, not the field sorted on: a text column
    /// sorts on its `.keyword` sub-field but the arrow belongs to the column.
    sort: Option<(String, Order)>,
    window_limit: u64,
    total: Option<u64>,
    table: Option<Entity<TableState<HitsTable>>>,
    /// The page as parsed, so hiding a column rebuilds the table without a request.
    hits: Option<Hits>,
    /// Columns the user hid; kept across pages and reloads of this tab.
    hidden: HashSet<String>,
    /// Whether cluster writes are allowed. Mirrors the Console's Readonly switch.
    readonly: bool,
    /// Rows staged for deletion, as `(_index, _id)`. A set, so staging the same row twice does
    /// not send two deletes, and ordered, so the bulk body is deterministic.
    deleted: BTreeSet<(String, String)>,
    /// The new document being written in the side panel. It becomes one `Create` on Submit.
    draft: Option<Entity<EditorState>>,
    /// Whole documents rewritten by a staged cell edit, as `(_index, _id)` -> `_source`.
    edits: BTreeMap<(String, String), serde_json::Value>,
    /// The cell preview dialog, while it is open.
    cell: Option<CellEdit>,
    /// The whole-document dialog, while it is open.
    document: Option<DocEdit>,
    /// The optional `_id` of the new document. Empty lets Elasticsearch assign one.
    draft_id: Entity<InputState>,
    /// Set by "open by _id": once the lookup arrives, its only hit opens in the side panel.
    open_hit: bool,
    /// The row whose whole document the side panel shows.
    detail: Option<usize>,
    /// The panel that just closed, drawn while its exit transition runs. It holds the content
    /// the live fields no longer have, so the document fades out instead of vanishing.
    closing: Option<Panel>,
    /// The side panel's text. A read-only editor rather than a text element, so the document has
    /// line numbers, folding, selection and the same colors as the Console's response.
    doc_view: Entity<EditorState>,
    doc_paint: Paint,
    state: State,
    /// Dropping a task cancels its request, so a newer one replaces the older.
    load: Option<Task<()>>,
    /// A bulk write in flight. Kept apart from `load` so a page reload cannot cancel a write.
    write: Option<Task<()>>,
    _window: Option<Task<()>>,
}

/// Colors the filter's fields, operators and values with the console's palette.
fn paint_filter(colors: &TextDecorationCollection, text: &str, cx: &mut gpui_kit::App) {
    let dark = cx.theme().is_dark();
    let spans = browse::kql_spans(text).into_iter().map(|(range, span)| {
        let token = match span {
            Span::Field => Token::Property,
            Span::Operator => Token::Target,
            Span::Number => Token::Number,
            Span::Value => Token::Field,
        };
        let style = HighlightStyle {
            color: Some(crate::paint::color(token, dark)),
            ..Default::default()
        };
        TextDecoration::new(range, style)
    });
    colors.set(spans.collect(), cx);
}

/// Why a page did not load when the request never produced a response: the cluster address, which
/// transport errors drop, and the cause hidden under reqwest's top-level "error sending request".
fn transport_failure(base: &str, e: &es_client::Error) -> String {
    match e {
        es_client::Error::Cancelled => t!("app.browse.cancelled").to_string(),
        e => t!("app.browse.unreachable", base = base, reason = e.reason()).to_string(),
    }
}

/// What a Copy button puts on the clipboard: a JSON string without its quotes, anything else as
/// written.
fn copy_text(text: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(value) => value_text(&value),
        Err(_) => text.to_string(),
    }
}

impl DataBrowser {
    pub fn new(
        target: String,
        client: Arc<Client>,
        meta: Option<ClusterMeta>,
        readonly: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let known = meta.clone().zip(Some(target.clone()));
        // The mapping loads on first use and that first call answers empty; ask now so it is there
        // by the time the user types.
        if let Some(meta) = &meta {
            meta.fields(&target);
        }
        let filter = cx.new(|cx| {
            // The editor widget is the one that takes completion; one row that submits on Enter
            // makes it a single-line box.
            let mut state = EditorState::new(window, cx)
                .line_number(false)
                .soft_wrap(false)
                .submit_on_enter(true)
                .undo_group_interval(UNDO_GROUP_INTERVAL)
                .placeholder(t!("app.browse.filter_placeholder").to_string());
            state.lsp_mut().completion_provider =
                Some(Rc::new(FieldCompletion(Rc::new(move || match &known {
                    Some((meta, target)) => meta.fields(target),
                    None => Arc::from([]),
                }))));
            state
                .lsp_mut()
                .set_completion_highlighter(Rc::new(highlight_subsequence));
            // A row that never scrolls vertically should not show a scrollbar.
            state.set_scrollbar_renderer(Some(Rc::new(|_, _, _| div().into_any_element())));
            state
        });
        let colors = filter.update(cx, |state, cx| {
            state.create_decorations_collection(Vec::new(), cx)
        });
        let filter_colors = colors.clone();
        cx.subscribe_in(
            &filter,
            window,
            move |this, filter, ev: &InputEvent, window, cx| match ev {
                InputEvent::PressEnter { .. } => this.apply(window, cx),
                InputEvent::Change => {
                    let text = filter.read(cx).value().to_string();
                    paint_filter(&colors, &text, cx);
                }
                _ => {}
            },
        )
        .detach();
        let call = client.send(browse::window_request(&target));
        let reading = cx.spawn(async move |this, cx| {
            let limit = match call.await {
                Ok(r) if r.status < 300 => browse::parse_window(&r.body),
                _ => browse::DEFAULT_WINDOW,
            };
            let _ = this.update(cx, |this, cx| {
                this.window_limit = limit;
                cx.notify();
            });
        });
        let doc_view = cx.new(|cx| {
            // The panel is narrow; a long string wraps instead of scrolling sideways.
            EditorState::new(window, cx)
                .language("json")
                .soft_wrap(true)
        });
        let doc_paint = Paint::new(&doc_view, true, cx);
        let draft_id = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t!("app.browse.draft_id_placeholder").to_string())
        });
        let mut this = Self {
            client,
            meta,
            target,
            doc_view,
            doc_paint,
            filter,
            filter_colors,
            applied: String::new(),
            page: 0,
            size: DEFAULT_SIZE,
            sort: None,
            window_limit: browse::DEFAULT_WINDOW,
            total: None,
            table: None,
            detail: None,
            closing: None,
            hits: None,
            hidden: HashSet::new(),
            readonly,
            deleted: BTreeSet::new(),
            draft: None,
            edits: BTreeMap::new(),
            cell: None,
            document: None,
            draft_id,
            open_hit: false,
            state: State::Loading,
            load: None,
            write: None,
            _window: Some(reading),
        };
        this.load(window, cx);
        this
    }

    fn fields(&self) -> Arc<[es_dsl_core::Field]> {
        match &self.meta {
            Some(meta) => meta.fields(&self.target),
            None => Arc::from([]),
        }
    }

    fn paging(&self) -> Page {
        Page {
            target: self.target.clone(),
            from: self.page * self.size,
            size: self.size,
            filter: self.applied.clone(),
            sort: None,
        }
    }

    /// The request for the page on screen.
    fn current(&self) -> Page {
        let fields = self.fields();
        let sort = self
            .sort
            .as_ref()
            .and_then(|(column, order)| Some((browse::sort_field(column, &fields)?, *order)));
        Page {
            sort,
            ..self.paging()
        }
    }

    /// Records a failed page load and reports it as a toast rather than filling the table: the
    /// failure needs no decision. A page already on screen stays, so a failed refresh does not
    /// throw it away.
    fn fail(&mut self, message: String, window: &mut Window, cx: &mut Context<Self>) {
        self.state = State::Failed(message.clone().into());
        window.push_notification(
            Notification::error(message)
                .title(t!("app.browse.load_failed_title").to_string())
                // One toast per browser: retrying replaces the failure it repeats instead of
                // stacking another copy.
                .id1::<LoadFailure>(self.target.clone()),
            cx,
        );
    }

    fn load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let call = self.client.send(self.current().request());
        // Transport errors drop the URL, so the cluster is named from here.
        let base = self.client.base_url().to_string();
        let started = Instant::now();
        self.state = State::Loading;
        self.load = Some(cx.spawn_in(window, async move |this, cx| {
            let result = call.await;
            let took = started.elapsed();
            // Parsing a big page is not UI work.
            let parsed = match &result {
                Ok(r) if r.status < 300 => {
                    let body = r.body.clone();
                    cx.background_spawn(async move { es_client::parse_hits(&body) })
                        .await
                }
                _ => None,
            };
            let _ = this.update_in(cx, |this, window, cx| {
                this.load = None;
                match (result, parsed) {
                    (Ok(r), Some(hits)) if r.status < 300 => {
                        // A successful page makes the failure it replaces stale.
                        window.remove_notification1::<LoadFailure>(this.target.clone(), cx);
                        this.total = hits
                            .total
                            .as_deref()
                            .and_then(|t| t.trim_end_matches('+').parse().ok());
                        let rows = hits.rows.len();
                        let server_ms = hits.took_ms;
                        this.detail = None;
                        this.closing = None;
                        this.hits = Some(hits);
                        this.rebuild(window, cx);
                        this.state = State::Ready {
                            rows,
                            took,
                            server_ms,
                        };
                        // An id lookup answers with the document itself: show it.
                        if std::mem::take(&mut this.open_hit) && rows > 0 {
                            this.show_detail(0, window, cx);
                        }
                    }
                    (Ok(r), _) => {
                        this.open_hit = false;
                        let reason = browse::error_reason(&r.body)
                            .unwrap_or_else(|| r.body.chars().take(300).collect());
                        this.fail(format!("{}: {reason}", r.status), window, cx);
                    }
                    (Err(e), _) => {
                        this.open_hit = false;
                        this.fail(transport_failure(&base, &e), window, cx)
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Builds the table from the last page, leaving out the hidden columns.
    fn rebuild(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(hits) = &self.hits else { return };
        let keep: Vec<usize> = (0..hits.columns.len())
            .filter(|ix| !self.hidden.contains(&hits.columns[*ix]))
            .collect();
        fn pick<T: Clone>(row: &[T], keep: &[usize]) -> Vec<T> {
            keep.iter().map(|ix| row[*ix].clone()).collect()
        }
        let shown = Hits {
            columns: pick(&hits.columns, &keep),
            rows: hits.rows.iter().map(|r| pick(r, &keep)).collect(),
            kinds: hits.kinds.iter().map(|r| pick(r, &keep)).collect(),
            ..hits.clone()
        };
        let this_entity = cx.entity().downgrade();
        let open_entity = cx.entity().downgrade();
        let fields = self.fields();
        let current = self
            .sort
            .as_ref()
            .map(|(c, o)| (c.clone(), column_sort(*o)));
        let table = HitsTable::new(shown)
            .types(fields.iter())
            .open_cell(Rc::new(move |row, col, window, cx| {
                let _ = open_entity.update(cx, |this, cx| this.open_cell(row, col, window, cx));
            }))
            .sorting(
                |name| browse::sort_field(name, &fields).is_some(),
                current.as_ref().map(|(c, s)| (c.as_str(), *s)),
                Rc::new(move |name, sort, window, cx| {
                    let _ = this_entity.update(cx, |this, cx| this.sort_by(name, sort, window, cx));
                }),
            );
        let table = cx.new(|cx| {
            TableState::new(table, window, cx)
                // Field cells select themselves; the `#` column selects the whole row.
                .cell_selectable(true)
                .row_selectable(false)
                .row_header(false)
        });
        cx.subscribe_in(
            &table,
            window,
            |this, _table, ev: &TableEvent, window, cx| {
                match ev {
                    // Only the row-number column opens the document; selecting a field cell
                    // leaves the side panel as it is.
                    TableEvent::SelectRow(row) => {
                        let row = *row;
                        // Selecting the same row again keeps the panel's selection and scroll
                        // position.
                        if this.detail == Some(row) {
                            return;
                        }
                        this.show_detail(row, window, cx);
                    }
                    // A double click on a field cell opens its full value.
                    TableEvent::DoubleClickedCell(row, col) => {
                        this.open_cell(*row, *col, window, cx)
                    }
                    _ => {}
                }
            },
        )
        .detach();
        self.table = Some(table);
        cx.notify();
    }

    /// Shows the whole document of `row` in the side panel.
    fn show_detail(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(table) = self.table.as_ref() else {
            return;
        };
        let text = table
            .read(cx)
            .delegate()
            .doc(row)
            .unwrap_or_default()
            .to_string();
        // A new selection replaces whatever was fading out.
        self.closing = None;
        self.detail = Some(row);
        // `set_value` emits no change event, so the colors are refreshed by hand.
        self.doc_view
            .update(cx, |state, cx| state.set_value(text.clone(), window, cx));
        self.doc_paint.refresh(&text, cx);
        cx.notify();
    }

    fn show_all_columns(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.hidden.clear();
        self.rebuild(window, cx);
    }

    fn toggle_column(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.hidden.remove(name) {
            self.hidden.insert(name.to_string());
        }
        self.rebuild(window, cx);
    }

    fn apply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.applied = self.filter.read(cx).value().to_string();
        self.page = 0;
        self.load(window, cx);
    }

    fn sort_by(
        &mut self,
        column: &str,
        sort: ColumnSort,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sort = match sort {
            ColumnSort::Ascending => Some((column.to_string(), Order::Asc)),
            ColumnSort::Descending => Some((column.to_string(), Order::Desc)),
            ColumnSort::Default => None,
        };
        self.page = 0;
        self.load(window, cx);
    }

    fn go(&mut self, page: u64, window: &mut Window, cx: &mut Context<Self>) {
        self.page = page;
        self.load(window, cx);
    }

    fn resize(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let at = SIZES.iter().position(|s| *s == self.size).unwrap_or(0);
        self.size = SIZES[(at + 1) % SIZES.len()];
        self.page = 0;
        self.load(window, cx);
    }

    /// Mirrors the Console's Readonly switch. Staged changes stay, but nothing can be added,
    /// deleted or submitted until writes are allowed again.
    pub fn set_readonly(&mut self, readonly: bool) {
        self.readonly = readonly;
    }

    /// The row the table has selected, or the one its document panel shows. Both are set by a
    /// click on the `#` column; the fallback keeps the action useful if the table rebuilt.
    fn selected_row(&self, cx: &gpui_kit::App) -> Option<usize> {
        self.table
            .as_ref()
            .and_then(|table| table.read(cx).selected_row())
            .or(self.detail)
    }

    fn notice(
        &mut self,
        message: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.push_notification(
            Notification::info(message)
                .title(t!("app.browse.title").to_string())
                .id1::<WriteNotice>(self.target.clone()),
            cx,
        );
    }

    fn readonly_notice(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.push_notification(
            Notification::warning(t!("app.browse.readonly_warning").to_string())
                .title(t!("app.browse.readonly_title").to_string())
                .id1::<WriteNotice>(self.target.clone()),
            cx,
        );
    }

    fn write_error(&mut self, message: String, window: &mut Window, cx: &mut Context<Self>) {
        window.push_notification(
            Notification::error(message)
                .title(t!("app.browse.submit_failed_title").to_string())
                .id1::<WriteFailure>(self.target.clone()),
            cx,
        );
    }

    /// Closes the side panel. The content it was showing is kept until its exit transition ends;
    /// the live fields are cleared here and would otherwise take the panel away at once.
    fn close_panel(&mut self, cx: &mut Context<Self>) {
        let closing = if let Some(draft) = self.draft.take() {
            Some(Panel::New(draft))
        } else {
            self.detail.take().and_then(|ix| {
                let table = self.table.as_ref()?.read(cx);
                table
                    .delegate()
                    .doc(ix)
                    .map(|d| Panel::Document(SharedString::from(d.to_string())))
            })
        };
        if closing.is_some() {
            self.closing = closing;
        }
        cx.notify();
    }

    /// Opens an editable JSON document in the side panel. It is staged in memory; Submit turns it
    /// into one bulk `Create`, so nothing reaches the cluster before the confirmation.
    fn add_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.readonly {
            self.readonly_notice(window, cx);
            return;
        }
        if self.draft.is_some() {
            // The open draft is already the feedback; a toast here would cover the toolbar.
            self.detail = None;
            self.closing = None;
            cx.notify();
            return;
        }
        let draft = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("json")
                .soft_wrap(true)
                .line_number(false)
                .undo_group_interval(UNDO_GROUP_INTERVAL)
        });
        // Braces only: submitting an untouched draft creates an empty document, which is legal
        // but rarely intended, while the user still sees where to type.
        draft.update(cx, |state, cx| state.set_value("{\n  \n}", window, cx));
        self.draft_id
            .update(cx, |state, cx| state.set_value("", window, cx));
        self.draft = Some(draft);
        self.detail = None;
        self.closing = None;
        cx.notify();
    }

    /// Stages the selected row for deletion, or takes it back out. The `_index` comes from the
    /// hit, so a row reached through an alias deletes from the concrete index it lives in.
    fn delete_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.readonly {
            self.readonly_notice(window, cx);
            return;
        }
        let Some(row) = self.selected_row(cx) else {
            self.notice(t!("app.browse.select_row_first").to_string(), window, cx);
            return;
        };
        let Some(doc) = self.hits.as_ref().and_then(|hits| hits.docs.get(row)) else {
            return;
        };
        let Ok(hit) = serde_json::from_str::<serde_json::Value>(doc) else {
            return;
        };
        let (Some(index), Some(id)) = (
            hit.get("_index").and_then(|v| v.as_str()),
            hit.get("_id").and_then(|v| v.as_str()),
        ) else {
            self.notice(t!("app.browse.no_id_delete").to_string(), window, cx);
            return;
        };
        let key = (index.to_string(), id.to_string());
        if !self.deleted.remove(&key) {
            self.edits.remove(&key);
            self.deleted.insert(key);
        }
        // The side panel and the staged count show the result; a toast here would slide over the
        // toolbar and swallow the click on Submit that naturally follows.
        cx.notify();
    }

    /// Opens the full value of a cell in a dialog wide enough to read and edit, with Copy and a
    /// Stage action. Staging writes into `edits`; Submit later sends one whole-document replace.
    fn open_cell(&mut self, row: usize, col: usize, window: &mut Window, cx: &mut Context<Self>) {
        // The row-number column selects the row instead of opening a cell.
        if col == 0 {
            return;
        }
        let Some(table) = self.table.clone() else {
            return;
        };
        let table = table.read(cx);
        if col >= table.delegate().columns_count(cx) {
            return;
        }
        let field = table.delegate().column(col, cx).name.to_string();
        let Some(doc) = self
            .hits
            .as_ref()
            .and_then(|hits| hits.docs.get(row))
            .cloned()
        else {
            return;
        };
        let Ok(hit) = serde_json::from_str::<serde_json::Value>(&doc) else {
            return;
        };
        let (Some(index), Some(id)) = (
            hit.get("_index").and_then(|v| v.as_str()),
            hit.get("_id").and_then(|v| v.as_str()),
        ) else {
            self.notice(t!("app.browse.no_id_edit").to_string(), window, cx);
            return;
        };
        let key = (index.to_string(), id.to_string());
        let metadata = matches!(field.as_str(), "_id" | "_index" | "_score");
        let source = match self.edits.get(&key) {
            Some(serde_json::Value::Object(source)) => source.clone(),
            _ => hit
                .get("_source")
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default(),
        };
        let value = if metadata {
            hit.get(&field).cloned()
        } else {
            source.get(&field).cloned()
        };
        let missing = !metadata && value.is_none();
        let value = value.unwrap_or(serde_json::Value::Null);
        let text_value = value.is_string();
        let text = serde_json::to_string_pretty(&value).unwrap_or_default();
        let editor = cx.new(|cx| {
            // JSON keeps the type explicit: a string keeps its quotes, a number does not.
            EditorState::new(window, cx)
                .language("json")
                .soft_wrap(true)
                .undo_group_interval(UNDO_GROUP_INTERVAL)
        });
        editor.update(cx, |state, cx| state.set_value(text.clone(), window, cx));
        let paint = Paint::new(&editor, true, cx);
        paint.refresh(&text, cx);
        self.cell = Some(CellEdit {
            key,
            field: field.clone(),
            metadata,
            text: text_value,
            editor: editor.clone(),
            _paint: paint,
            source,
        });

        let readonly = self.readonly;
        let locked = readonly || metadata;
        let target = self.target.clone();
        let hint = if metadata {
            t!("app.browse.cell_hint_metadata", field = field).to_string()
        } else if readonly {
            t!("app.browse.cell_hint_readonly").to_string()
        } else if missing {
            t!("app.browse.cell_hint_missing", field = field).to_string()
        } else {
            t!("app.browse.cell_hint_edit", target = target).to_string()
        };
        let muted = cx.theme().muted_foreground;
        let this = cx.entity().downgrade();
        let stage_this = this.clone();
        let stage_field = field.clone();
        let copy_editor = editor.clone();
        let close_this = this.clone();
        let focus = editor.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            let (copy_editor, stage_this, stage_field, close_this) = (
                copy_editor.clone(),
                stage_this.clone(),
                stage_field.clone(),
                close_this.clone(),
            );
            dialog
                .title(t!("app.browse.cell_title", field = field).to_string())
                .w(px(640.))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child(SharedString::from(hint.clone())),
                        )
                        .child(
                            div().h(px(320.)).child(
                                Editor::new(&editor)
                                    .bordered(false)
                                    .readonly(locked)
                                    .h_full(),
                            ),
                        ),
                )
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("cell-copy")
                                .ghost()
                                .small()
                                .icon(IconName::Copy)
                                .label(t!("app.action.copy").to_string())
                                .on_click(move |_, _, cx| {
                                    let text = copy_editor.read(cx).value().to_string();
                                    cx.write_to_clipboard(ClipboardItem::new_string(copy_text(
                                        &text,
                                    )))
                                }),
                        )
                        .child(
                            Button::new("cell-stage")
                                .primary()
                                .small()
                                .label(t!("app.browse.stage_change").to_string())
                                .tooltip(t!("app.browse.stage_change_tooltip").to_string())
                                .disabled(locked)
                                .on_click(move |_, window, cx| {
                                    let staged = stage_this
                                        .update(cx, |this, cx| {
                                            this.stage_cell(&stage_field, window, cx)
                                        })
                                        .unwrap_or(false);
                                    if staged {
                                        window.close_dialog(cx);
                                    }
                                }),
                        )
                        .child(
                            Button::new("cell-close")
                                .small()
                                .label(t!("app.action.close").to_string())
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        ),
                )
                .on_close(move |_, _, cx| {
                    let _ = close_this.update(cx, |this, cx| {
                        this.cell = None;
                        cx.notify();
                    });
                })
        });
        window.defer(cx, move |window, cx| {
            // Typing replaces the value; nothing is written until Stage.
            focus.update(cx, |state, cx| {
                state.focus(window, cx);
                state.select_all(window, cx);
            })
        });
    }

    /// Turns the dialog's text into a whole-document replace, staged until Submit. Returns whether
    /// the value was staged; on a JSON error the dialog stays open so the text can be fixed.
    fn stage_cell(&mut self, field: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(cell) = self.cell.as_ref() else {
            return false;
        };
        if cell.field != field {
            return false;
        }
        let text = cell.editor.read(cx).value().to_string();
        let metadata = cell.metadata;
        let text_value = cell.text;
        let key = cell.key.clone();
        let mut source = cell.source.clone();
        if metadata {
            self.notice(t!("app.browse.metadata_notice").to_string(), window, cx);
            return false;
        }
        if self.readonly {
            self.readonly_notice(window, cx);
            return false;
        }
        let value = match serde_json::from_str::<serde_json::Value>(text.trim()) {
            Ok(value) => value,
            // Typing into a text cell should not require JSON quotes.
            Err(_) if text_value => serde_json::Value::String(text),
            Err(e) => {
                window.push_notification(
                    Notification::error(t!("app.browse.invalid_cell_json", error = e).to_string())
                        .title(t!("app.browse.stage_failed_title").to_string())
                        .id1::<WriteFailure>(self.target.clone()),
                    cx,
                );
                return false;
            }
        };
        let field = cell.field.clone();
        source.insert(field, value);
        // An edit supersedes a staged deletion of the same document.
        self.deleted.remove(&key);
        self.edits.insert(key, serde_json::Value::Object(source));
        self.cell = None;
        cx.notify();
        true
    }

    /// Looks a document up by `_id`: puts `_id : "<id>"` in the filter box, which the filter turns
    /// into an `ids` query, and opens the hit in the side panel when it arrives. Going through the
    /// filter keeps one read path, so an alias or a wildcard target works the same way.
    fn find_id(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let id = id.trim();
        if id.is_empty() {
            return;
        }
        // The filter's quoted form has no escape for a quote, so such an id cannot be expressed.
        if id.contains('"') {
            self.notice(t!("app.browse.id_has_quote").to_string(), window, cx);
            return;
        }
        let text = format!("_id : \"{id}\"");
        self.filter
            .update(cx, |state, cx| state.set_value(text.clone(), window, cx));
        paint_filter(&self.filter_colors, &text, cx);
        self.applied = text;
        self.page = 0;
        self.open_hit = true;
        self.load(window, cx);
    }

    /// Asks for an `_id`, then looks the document up. Enter does what the button does.
    fn open_id_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t!("app.browse.open_id_placeholder").to_string())
        });
        let browser = cx.entity();
        cx.subscribe_in(
            &input,
            window,
            move |this, input, ev: &InputEvent, window, cx| {
                if matches!(ev, InputEvent::PressEnter { .. }) {
                    let id = input.read(cx).value().to_string();
                    window.close_dialog(cx);
                    this.find_id(&id, window, cx);
                }
            },
        )
        .detach();
        let focus = input.clone();
        let target = self.target.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            let (input, browser) = (input.clone(), browser.clone());
            dialog
                .title(t!("app.browse.open_id_title", target = target.as_str()).to_string())
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            Input::new(&input)
                                .aria_label(t!("app.browse.open_id_aria").to_string()),
                        )
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap_2()
                                .child(
                                    Button::new("open-id-cancel")
                                        .small()
                                        .label(t!("app.console.dialogs.cancel").to_string())
                                        .on_click(|_, window, cx| window.close_dialog(cx)),
                                )
                                .child(
                                    Button::new("open-id-ok")
                                        .primary()
                                        .small()
                                        .label(t!("app.browse.open_id_button").to_string())
                                        .on_click(move |_, window, cx| {
                                            let id = input.read(cx).value().to_string();
                                            window.close_dialog(cx);
                                            browser.update(cx, |this, cx| {
                                                this.find_id(&id, window, cx)
                                            });
                                        }),
                                ),
                        ),
                )
        });
        window.defer(cx, move |window, cx| {
            focus.update(cx, |state, cx| state.focus(window, cx))
        });
    }

    /// Opens the selected document's whole `_source` as editable JSON. Stage turns it into one
    /// whole-document replace, sent only by Submit after its confirmation.
    fn open_document(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.detail else {
            return;
        };
        let Some(doc) = self
            .hits
            .as_ref()
            .and_then(|hits| hits.docs.get(row))
            .cloned()
        else {
            return;
        };
        let Ok(hit) = serde_json::from_str::<serde_json::Value>(&doc) else {
            return;
        };
        let (Some(index), Some(id)) = (
            hit.get("_index").and_then(|v| v.as_str()),
            hit.get("_id").and_then(|v| v.as_str()),
        ) else {
            self.notice(t!("app.browse.no_id_edit").to_string(), window, cx);
            return;
        };
        let key = (index.to_string(), id.to_string());
        // A staged edit is shown, so a second edit builds on the first instead of undoing it.
        let source = match self.edits.get(&key) {
            Some(staged) => staged.clone(),
            None => match hit.get("_source") {
                Some(source) => source.clone(),
                None => {
                    self.notice(t!("app.browse.no_source_edit").to_string(), window, cx);
                    return;
                }
            },
        };
        let text = serde_json::to_string_pretty(&source).unwrap_or_default();
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("json")
                .soft_wrap(true)
                .undo_group_interval(UNDO_GROUP_INTERVAL)
        });
        editor.update(cx, |state, cx| state.set_value(text.clone(), window, cx));
        let paint = Paint::new(&editor, true, cx);
        paint.refresh(&text, cx);
        self.document = Some(DocEdit {
            key: key.clone(),
            editor: editor.clone(),
            _paint: paint,
        });

        let locked = self.readonly;
        let hint = if locked {
            t!("app.browse.document_hint_readonly").to_string()
        } else {
            t!("app.browse.document_hint_edit", id = key.1.as_str()).to_string()
        };
        let muted = cx.theme().muted_foreground;
        let this = cx.entity().downgrade();
        let close_this = this.clone();
        let focus = editor.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            let (this, close_this, editor) = (this.clone(), close_this.clone(), editor.clone());
            dialog
                .title(t!("app.browse.document_title", id = key.1.as_str()).to_string())
                .w(px(720.))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child(SharedString::from(hint.clone())),
                        )
                        .child(
                            div().h(px(420.)).child(
                                Editor::new(&editor)
                                    .bordered(false)
                                    .readonly(locked)
                                    .h_full(),
                            ),
                        ),
                )
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("document-stage")
                                .primary()
                                .small()
                                .label(t!("app.browse.stage_change").to_string())
                                .tooltip(t!("app.browse.stage_change_tooltip").to_string())
                                .disabled(locked)
                                .on_click(move |_, window, cx| {
                                    let staged = this
                                        .update(cx, |this, cx| this.stage_document(window, cx))
                                        .unwrap_or(false);
                                    if staged {
                                        window.close_dialog(cx);
                                    }
                                }),
                        )
                        .child(
                            Button::new("document-close")
                                .small()
                                .label(t!("app.action.close").to_string())
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        ),
                )
                .on_close(move |_, _, cx| {
                    let _ = close_this.update(cx, |this, cx| {
                        this.document = None;
                        cx.notify();
                    });
                })
        });
        window.defer(cx, move |window, cx| {
            focus.update(cx, |state, cx| state.focus(window, cx))
        });
    }

    /// Stages the dialog's text as a whole-document replace. Returns whether it was staged; on a
    /// JSON error the dialog stays open so the text can be fixed.
    fn stage_document(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(document) = self.document.as_ref() else {
            return false;
        };
        if self.readonly {
            self.readonly_notice(window, cx);
            return false;
        }
        let text = document.editor.read(cx).value().to_string();
        let key = document.key.clone();
        let value = match serde_json::from_str::<serde_json::Value>(text.trim()) {
            Ok(value) if value.is_object() => value,
            Ok(_) => {
                self.stage_error(t!("app.browse.document_not_object").to_string(), window, cx);
                return false;
            }
            Err(e) => {
                self.stage_error(
                    t!("app.browse.invalid_document_json", error = e).to_string(),
                    window,
                    cx,
                );
                return false;
            }
        };
        // An edit supersedes a staged deletion of the same document.
        self.deleted.remove(&key);
        self.edits.insert(key, value);
        self.document = None;
        cx.notify();
        true
    }

    fn stage_error(&mut self, message: String, window: &mut Window, cx: &mut Context<Self>) {
        window.push_notification(
            Notification::error(message)
                .title(t!("app.browse.stage_failed_title").to_string())
                .id1::<WriteFailure>(self.target.clone()),
            cx,
        );
    }

    /// The draft as a document source. `None` when no draft is open; an error when the text is
    /// not a JSON object, because a bulk `index` action needs an object.
    fn draft_source(&self, cx: &gpui_kit::App) -> Result<Option<serde_json::Value>, String> {
        let Some(draft) = &self.draft else {
            return Ok(None);
        };
        let text = draft.read(cx).value().to_string();
        let value: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| t!("app.browse.draft_invalid_json", error = e).to_string())?;
        if !value.is_object() {
            return Err(t!("app.browse.draft_not_object").to_string());
        }
        Ok(Some(value))
    }

    /// The one bulk request the staged state adds up to. Deletions, then whole-document
    /// replacements, in `_index`/`_id` order, then the new document, so the body is the same
    /// every time it is built.
    fn staged_changes(&self, cx: &gpui_kit::App) -> Result<Vec<Change>, String> {
        let source = self.draft_source(cx)?;
        let mut changes: Vec<Change> = self
            .deleted
            .iter()
            .map(|(index, id)| Change::Delete {
                index: index.clone(),
                id: id.clone(),
            })
            .collect();
        changes.extend(
            self.edits
                .iter()
                .map(|((index, id), source)| Change::Replace {
                    index: index.clone(),
                    id: id.clone(),
                    source: source.clone(),
                }),
        );
        if let Some(source) = source {
            let id = self.draft_id.read(cx).value().trim().to_string();
            changes.push(Change::Create {
                index: self.target.clone(),
                id: (!id.is_empty()).then_some(id),
                source,
            });
        }
        Ok(changes)
    }

    /// Asks before anything is sent. The dialog carries the counts and target; only its confirm
    /// button calls [`DataBrowser::send_bulk`].
    fn confirm_submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.readonly {
            self.readonly_notice(window, cx);
            return;
        }
        let changes = match self.staged_changes(cx) {
            Ok(changes) => changes,
            Err(reason) => {
                window.push_notification(
                    Notification::error(reason)
                        .title(t!("app.browse.new_doc_not_ready").to_string())
                        .id1::<WriteFailure>(self.target.clone()),
                    cx,
                );
                cx.notify();
                return;
            }
        };
        if changes.is_empty() {
            self.notice(t!("app.browse.nothing_staged").to_string(), window, cx);
            return;
        }
        let creates = usize::from(self.draft.is_some());
        let edits = self.edits.len();
        let deletes = self.deleted.len();
        let count = changes.len();
        let target = self.target.clone();
        let description = match (creates, edits, deletes) {
            (1, 0, 0) => t!("app.browse.add_one", target = target).to_string(),
            (0, 1, 0) => t!("app.browse.replace_one", target = target).to_string(),
            (0, 0, 1) => t!("app.browse.delete_one", target = target).to_string(),
            (c, e, d) => {
                let mut parts = Vec::new();
                if e > 0 {
                    parts.push(if e == 1 {
                        t!("app.browse.part_replaces_one", count = e).to_string()
                    } else {
                        t!("app.browse.part_replaces_many", count = e).to_string()
                    });
                }
                if c > 0 {
                    parts.push(if c == 1 {
                        t!("app.browse.part_adds_one", count = c).to_string()
                    } else {
                        t!("app.browse.part_adds_many", count = c).to_string()
                    });
                }
                if d > 0 {
                    parts.push(if d == 1 {
                        t!("app.browse.part_deletes_one", count = d).to_string()
                    } else {
                        t!("app.browse.part_deletes_many", count = d).to_string()
                    });
                }
                t!(
                    "app.browse.summary",
                    parts = parts.join(&t!("app.common.list_separator")),
                    target = target
                )
                .to_string()
            }
        };
        let whole = if edits > 0 {
            t!("app.browse.whole_note").to_string()
        } else {
            String::new()
        };
        let description = format!("{description}{whole}{}", t!("app.browse.irreversible_note"));
        let this = cx.entity();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (this, changes) = (this.clone(), changes.clone());
            alert
                .title(if count == 1 {
                    t!("app.browse.submit_one", count = count).to_string()
                } else {
                    t!("app.browse.submit_many", count = count).to_string()
                })
                .description(description.clone())
                .ok_text(t!("app.action.submit").to_string())
                .ok_variant(if deletes > 0 {
                    ButtonVariant::Danger
                } else {
                    ButtonVariant::Primary
                })
                .show_cancel(true)
                .on_ok(move |_, window, cx| {
                    this.update(cx, |this, cx| this.send_bulk(changes.clone(), window, cx));
                    true
                })
        });
    }

    fn send_bulk(&mut self, changes: Vec<Change>, window: &mut Window, cx: &mut Context<Self>) {
        if self.readonly {
            self.readonly_notice(window, cx);
            return;
        }
        if changes.is_empty() {
            return;
        }
        // A double click on the dialog's OK must not send the same bulk twice.
        if self.write.is_some() {
            return;
        }
        let call = self.client.send(browse::bulk_request(&changes));
        let base = self.client.base_url().to_string();
        self.write = Some(cx.spawn_in(window, async move |this, cx| {
            let result = call.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.write = None;
                match result {
                    // The cluster took the request. An item error still means another item may
                    // have been written, so the staged state is dropped and the page is re-read
                    // instead of leaving the screen and the cluster to disagree.
                    Ok(r) if (200..300).contains(&r.status) => {
                        match browse::parse_bulk(&r.body) {
                            Ok(n) => window.push_notification(
                                Notification::success(if n == 1 {
                                    t!("app.browse.applied_one", count = n, target = this.target)
                                        .to_string()
                                } else {
                                    t!("app.browse.applied_many", count = n, target = this.target)
                                        .to_string()
                                })
                                .title(t!("app.browse.changes_submitted").to_string())
                                .id1::<WriteNotice>(this.target.clone()),
                                cx,
                            ),
                            Err(reason) => window.push_notification(
                                Notification::warning(
                                    t!("app.browse.bulk_warning", reason = reason).to_string(),
                                )
                                .title(t!("app.browse.check_refreshed").to_string())
                                .id1::<WriteFailure>(this.target.clone()),
                                cx,
                            ),
                        }
                        this.deleted.clear();
                        this.edits.clear();
                        this.cell = None;
                        this.document = None;
                        this.draft = None;
                        this.draft_id
                            .update(cx, |state, cx| state.set_value("", window, cx));
                        this.load(window, cx);
                    }
                    // The request itself was refused, so nothing is known to have been written;
                    // keep the staged rows for a retry.
                    Ok(r) => {
                        let reason = browse::error_reason(&r.body)
                            .unwrap_or_else(|| r.body.chars().take(300).collect());
                        this.write_error(format!("{}: {reason}", r.status), window, cx);
                    }
                    Err(e) => this.write_error(transport_failure(&base, &e), window, cx),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }
}

fn column_sort(order: Order) -> ColumnSort {
    match order {
        Order::Asc => ColumnSort::Ascending,
        Order::Desc => ColumnSort::Descending,
    }
}

impl Render for DataBrowser {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let present = self.detail.is_some() || self.draft.is_some();
        let sample =
            crate::motion::side_panel(("browse-detail", self.target.clone()), present, window, cx);
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let staged = self.deleted.len() + self.edits.len() + usize::from(self.draft.is_some());
        let can_write = !self.readonly;
        let toolbar = div()
            .flex()
            .items_center()
            .gap_1()
            .pb_1p5()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(Editor::new(&self.filter).h(px(32.))),
            )
            .child(
                Button::new("browse-apply")
                    .ghost()
                    .small()
                    .icon(IconName::Search)
                    .tooltip(t!("app.browse.apply_filter").to_string())
                    .on_click(cx.listener(|this, _, window, cx| this.apply(window, cx))),
            )
            .child(
                Button::new("browse-reload")
                    .ghost()
                    .small()
                    .icon(IconName::RefreshCw)
                    .tooltip(t!("app.browse.reload_page").to_string())
                    .on_click(cx.listener(|this, _, window, cx| this.load(window, cx))),
            )
            .child(
                Button::new("browse-open-id")
                    .ghost()
                    .small()
                    .icon(IconName::Hash)
                    .tooltip(t!("app.browse.open_id_tooltip").to_string())
                    .on_click(cx.listener(|this, _, window, cx| this.open_id_dialog(window, cx))),
            )
            .child(div().w(px(1.)).h_4().bg(theme.border))
            .child(
                Button::new("browse-add")
                    .ghost()
                    .small()
                    .icon(IconName::Plus)
                    .label(t!("app.browse.add_row").to_string())
                    .tooltip(t!("app.browse.write_new_document").to_string())
                    .disabled(!can_write)
                    .on_click(cx.listener(|this, _, window, cx| this.add_row(window, cx))),
            )
            .child(
                Button::new("browse-delete")
                    .ghost()
                    .small()
                    .icon(IconName::Trash)
                    .label(t!("app.browse.delete_row").to_string())
                    .tooltip(t!("app.browse.delete_row_tooltip").to_string())
                    .disabled(!can_write)
                    .on_click(cx.listener(|this, _, window, cx| this.delete_row(window, cx))),
            )
            .child(
                Button::new("browse-submit")
                    .primary()
                    .small()
                    .icon(IconName::Upload)
                    .label(t!("app.action.submit").to_string())
                    .tooltip(t!("app.browse.submit_tooltip").to_string())
                    .disabled(!can_write || staged == 0 || self.write.is_some())
                    .on_click(cx.listener(|this, _, window, cx| this.confirm_submit(window, cx))),
            )
            .children((staged > 0).then(|| {
                div().text_xs().text_color(muted).child(SharedString::from(
                    t!("app.browse.staged", count = staged).to_string(),
                ))
            }))
            .child({
                let columns = self
                    .hits
                    .as_ref()
                    .map(|h| h.columns.clone())
                    .unwrap_or_default();
                let hidden = self.hidden.clone();
                let this = cx.entity();
                Button::new("browse-columns")
                    .ghost()
                    .small()
                    .icon(IconName::Columns3)
                    .tooltip(t!("app.browse.columns_tooltip").to_string())
                    .disabled(columns.is_empty())
                    .dropdown_menu(move |menu, _, _| {
                        let toggle: hits_table::OnColumn = {
                            let this = this.clone();
                            Rc::new(move |name, window, cx| {
                                this.update(cx, |t, cx| t.toggle_column(name, window, cx));
                            })
                        };
                        let show_all: hits_table::OnShowAll = {
                            let this = this.clone();
                            Rc::new(move |window, cx| {
                                this.update(cx, |t, cx| t.show_all_columns(window, cx));
                            })
                        };
                        hits_table::columns_menu(menu, &columns, &hidden, toggle, show_all)
                    })
            });
        let body = match (&self.state, &self.table) {
            // The toast reports the failure; the table area stays empty instead of repeating it.
            // The alert node carries the reason to assistive technology, invisibly.
            (State::Failed(message), None) if self.draft.is_none() => div()
                .id("browse-failed")
                .role(Role::Alert)
                .aria_label(message.clone())
                .into_any_element(),
            (State::Loading, None) if self.draft.is_none() => div()
                .p_2()
                .text_color(muted)
                .child(t!("app.status.loading"))
                .into_any_element(),
            (state, table) => {
                let live = if let Some(draft) = self.draft.clone() {
                    Some(Panel::New(draft))
                } else {
                    self.detail
                        .and_then(|ix| table.as_ref()?.read(cx).delegate().doc(ix))
                        .map(|d| Panel::Document(SharedString::from(d.to_string())))
                };
                // During the exit transition the live fields are already clear, so draw the
                // snapshot taken when the panel closed.
                let exiting = live.is_none();
                let panel = if present {
                    live
                } else if sample.should_render() {
                    self.closing.clone()
                } else {
                    None
                };
                let empty = matches!(state, State::Ready { rows: 0, .. });
                let area = if empty {
                    div()
                        .p_2()
                        .text_color(muted)
                        .child(t!("app.browse.no_matching_docs"))
                        .into_any_element()
                } else {
                    match table {
                        Some(table) => hits_table::view(table).into_any_element(),
                        None => div().into_any_element(),
                    }
                };
                let border = theme.border;
                div()
                    .size_full()
                    .flex()
                    .child(div().flex_1().min_w_0().child(area))
                    .children(panel.map(|panel| {
                        let (title, editor, editable, copied, staged_delete) = match &panel {
                            Panel::New(editor) => (
                                SharedString::from(t!("app.browse.new_document").to_string()),
                                editor.clone(),
                                true,
                                editor.read(cx).value().to_string(),
                                false,
                            ),
                            Panel::Document(doc) => {
                                let staged = serde_json::from_str::<serde_json::Value>(doc)
                                    .ok()
                                    .is_some_and(|hit| {
                                        let index = hit.get("_index").and_then(|v| v.as_str());
                                        let id = hit.get("_id").and_then(|v| v.as_str());
                                        match (index, id) {
                                            (Some(index), Some(id)) => self
                                                .deleted
                                                .contains(&(index.to_string(), id.to_string())),
                                            _ => false,
                                        }
                                    });
                                (
                                    SharedString::from(t!("app.browse.document").to_string()),
                                    self.doc_view.clone(),
                                    false,
                                    doc.to_string(),
                                    staged,
                                )
                            }
                        };
                        div()
                            .w(px(380.))
                            .flex_none()
                            .flex()
                            .flex_col()
                            .border_l_1()
                            .border_color(border)
                            // Opacity only: animating the width would re-lay out the table on
                            // every frame.
                            .opacity(sample.progress)
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .px_2()
                                    .child(div().flex_1().text_xs().text_color(muted).child(title))
                                    .children(staged_delete.then(|| {
                                        div()
                                            .text_xs()
                                            .text_color(theme.danger)
                                            .child(t!("app.browse.staged_for_deletion"))
                                    }))
                                    .children((!editable).then(|| {
                                        Button::new("detail-edit")
                                            .ghost()
                                            .small()
                                            .icon(IconName::Pencil)
                                            .tooltip(t!("app.browse.edit_document").to_string())
                                            .disabled(exiting)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.open_document(window, cx)
                                            }))
                                    }))
                                    .child(
                                        Button::new("detail-copy")
                                            .ghost()
                                            .small()
                                            .icon(IconName::Copy)
                                            .tooltip(t!("app.browse.copy_document").to_string())
                                            .on_click(move |_, _, cx| {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    copied.clone(),
                                                ))
                                            }),
                                    )
                                    .child(
                                        Button::new("detail-close")
                                            .ghost()
                                            .small()
                                            .icon(IconName::Close)
                                            .tooltip(t!("app.action.close").to_string())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.close_panel(cx);
                                            })),
                                    ),
                            )
                            .children(editable.then(|| {
                                div().px_2().pb_1().text_xs().text_color(muted).child(
                                    SharedString::from(
                                        t!("app.browse.draft_hint", target = self.target)
                                            .to_string(),
                                    ),
                                )
                            }))
                            .children(editable.then(|| {
                                div()
                                    .px_2()
                                    .pb_1()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        Input::new(&self.draft_id)
                                            .disabled(self.readonly || exiting)
                                            .aria_label(t!("app.browse.draft_id_aria").to_string()),
                                    )
                                    .child(div().text_xs().text_color(muted).child(
                                        SharedString::from(
                                            t!("app.browse.draft_id_hint").to_string(),
                                        ),
                                    ))
                            }))
                            .child(
                                div().flex_1().min_h_0().child(
                                    Editor::new(&editor)
                                        .bordered(false)
                                        // A draft that is fading out accepts no more typing: its
                                        // text is no longer going to be submitted.
                                        .readonly(!editable || self.readonly || exiting)
                                        .h_full(),
                                ),
                            )
                    }))
                    .into_any_element()
            }
        };
        let paging = self.paging();
        let has_prev = self.page > 0;
        let has_next = paging.has_next(self.total, self.window_limit);
        // Stopped by the window rather than by the hits: say why, rather than just disabling.
        let capped = !has_next && self.total.is_none_or(|t| paging.from + paging.size < t);
        let summary = match (&self.state, self.total) {
            (
                State::Ready {
                    rows,
                    took,
                    server_ms,
                },
                total,
            ) if *rows > 0 => {
                let first = paging.from + 1;
                let last = paging.from + *rows as u64;
                let of = total
                    .map(|t| t!("app.browse.summary_of", total = t).to_string())
                    .unwrap_or_default();
                let server = server_ms
                    .map(|ms| t!("app.browse.summary_cluster_ms", ms = ms).to_string())
                    .unwrap_or_default();
                format!("{first}–{last}{of} · {} ms{server}", took.as_millis())
            }
            (State::Loading, _) => t!("app.status.loading").to_string(),
            _ => String::new(),
        };
        let footer = div()
            .flex()
            .items_center()
            .gap_2()
            .pt_1p5()
            .child(
                Button::new("browse-prev")
                    .ghost()
                    .small()
                    .icon(IconName::ChevronLeft)
                    .tooltip(t!("app.browse.previous_page").to_string())
                    .disabled(!has_prev)
                    .on_click(cx.listener(|this, _, window, cx| {
                        let page = this.page.saturating_sub(1);
                        this.go(page, window, cx)
                    })),
            )
            .child(
                Button::new("browse-next")
                    .ghost()
                    .small()
                    .icon(IconName::ChevronRight)
                    .tooltip(t!("app.browse.next_page").to_string())
                    .disabled(!has_next)
                    .on_click(cx.listener(|this, _, window, cx| {
                        let page = this.page + 1;
                        this.go(page, window, cx)
                    })),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child(SharedString::from(summary)),
            )
            .children(capped.then(|| {
                div().text_color(muted).child(SharedString::from(
                    t!("app.browse.paging_capped", limit = self.window_limit).to_string(),
                ))
            }))
            .child(div().flex_1())
            .child(
                Button::new("browse-size")
                    .ghost()
                    .small()
                    .label(t!("app.browse.page_size", size = self.size).to_string())
                    .tooltip(t!("app.browse.change_page_size").to_string())
                    .on_click(cx.listener(|this, _, window, cx| this.resize(window, cx))),
            );
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(toolbar)
            .child(div().flex_1().min_h_0().child(body))
            .child(footer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::WaitForWindow as _;
    use gpui_kit::ElementId;
    use gpui_kit::TestAppContext;
    use gpui_kit::test::TestQueryExt as _;
    use gpui_kit::test::TestWindowExt as _;
    use httpmock::prelude::*;

    const HITS: &str = r#"{"hits":{"total":{"value":500,"relation":"eq"},"hits":[
        {"_id":"1","_index":"logs","_score":1.0,"_source":{"msg":"a"}},
        {"_id":"2","_index":"logs","_score":1.0,"_source":{"msg":"b"}}]}}"#;

    /// Lets the client's own runtime answer while the test executor waits for it.
    fn settle(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(25));
            cx.run_until_parked();
        }
    }

    /// Opens a browser on `logs` against a mock cluster with a result window of 100.
    #[gpui_kit::test]
    fn paging_and_filtering_send_the_request_and_stop_at_the_window(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        // The mock cluster answers on another thread, possibly before the first `settle`.
        cx.executor().allow_parking();
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET).path("/logs/_settings");
            then.status(200)
                .body(r#"{"logs":{"settings":{"index":{"max_result_window":"100"}}}}"#);
        });
        let first = server.mock(|when, then| {
            when.method(POST)
                .path("/logs/_search")
                .body_includes("\"from\":0");
            then.status(200).body(HITS);
        });
        let second = server.mock(|when, then| {
            when.method(POST)
                .path("/logs/_search")
                .body_includes("\"from\":50")
                .body_includes("\"status\":\"active\"");
            then.status(200).body(HITS);
        });
        let client = Arc::new(Client::new(es_client::Config::new(server.base_url())).unwrap());
        let (window, browser) = cx
            .update(|cx| {
                gpui_kit::open_window(Default::default(), cx, |window, cx| {
                    cx.new(|cx| DataBrowser::new("logs".into(), client, None, false, window, cx))
                })
            })
            .wait(cx);
        settle(cx);
        first.assert();
        cx.update(|cx| {
            let b = browser.read(cx);
            assert!(matches!(b.state, State::Ready { rows: 2, .. }));
            assert_eq!((b.total, b.window_limit), (Some(500), 100));
            assert!(b.table.is_some());
            assert_eq!(b.detail, None);
            // Rows 50..100 are the last page the window of 100 allows.
            assert!(b.paging().has_next(b.total, b.window_limit));
        });
        cx.update(|cx| {
            let table = browser.read(cx).table.clone().unwrap();
            table.update(cx, |t, cx| t.set_selected_row(1, cx));
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let b = browser.read(cx);
            assert_eq!(b.detail, Some(1));
            let doc = b.table.as_ref().unwrap().read(cx).delegate().doc(1);
            assert!(doc.is_some());
            // The side panel's editor holds the selected row's whole document.
            assert_eq!(b.doc_view.read(cx).value().as_ref(), doc.unwrap());
        });
        // The `#` cell takes the whole row and opens its document; a field cell takes only that
        // cell and leaves the document alone.
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click(("row-number", 0usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let b = browser.read(cx);
            let table = b.table.as_ref().unwrap().read(cx);
            assert_eq!(table.selected_row(), Some(0));
            assert_eq!(table.selected_cell(), None);
            assert_eq!(b.detail, Some(0), "the row opens its document");
        });
        cx.update_window(window, |_, window, cx| {
            // Row 1, the `_index` column: the row-number column shifts every field by one.
            let cell = ElementId::from(("table-cell", (1u64 << 32) | 2));
            window.click(cell, cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let b = browser.read(cx);
            let table = b.table.as_ref().unwrap().read(cx);
            assert_eq!(table.selected_row(), None);
            assert_eq!(table.selected_cell(), Some((1, 2)));
            assert_eq!(
                b.detail,
                Some(0),
                "a field cell does not change the open document"
            );
        });
        cx.update_window(window, |_, window, cx| {
            browser.update(cx, |b, cx| {
                let all = b
                    .table
                    .as_ref()
                    .unwrap()
                    .read(cx)
                    .delegate()
                    .columns_count(cx);
                b.toggle_column("_index", window, cx);
                let table = b.table.as_ref().unwrap().read(cx).delegate();
                assert_eq!(table.columns_count(cx), all - 1);
                b.toggle_column("_index", window, cx);
                let table = b.table.as_ref().unwrap().read(cx).delegate();
                assert_eq!(table.columns_count(cx), all);
                b.toggle_column("_index", window, cx);
                b.show_all_columns(window, cx);
                let table = b.table.as_ref().unwrap().read(cx).delegate();
                assert_eq!(table.columns_count(cx), all);
            })
        })
        .unwrap();
        cx.update_window(window, |_, window, cx| {
            browser.update(cx, |b, cx| {
                b.filter
                    .update(cx, |f, cx| f.set_value("status:active", window, cx));
                b.applied = "status:active".into();
                b.go(1, window, cx)
            })
        })
        .unwrap();
        settle(cx);
        second.assert();
        cx.update(|cx| {
            let b = browser.read(cx);
            assert!(!b.paging().has_next(b.total, b.window_limit));
        });
    }

    /// An error answer shows the server's reason instead of a table.
    #[gpui_kit::test]
    fn a_rejected_filter_shows_the_servers_reason(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        // The mock cluster answers on another thread, possibly before the first `settle`.
        cx.executor().allow_parking();
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET).path("/logs/_settings");
            then.status(200).body("{}");
        });
        server.mock(|when, then| {
            when.method(POST).path("/logs/_search");
            then.status(400).body(
                r#"{"error":{"root_cause":[{"type":"x","reason":"Failed to parse query [a:]"}]},"status":400}"#,
            );
        });
        let client = Arc::new(Client::new(es_client::Config::new(server.base_url())).unwrap());
        let (_, browser) = cx
            .update(|cx| {
                gpui_kit::open_window(Default::default(), cx, |window, cx| {
                    cx.new(|cx| DataBrowser::new("logs".into(), client, None, false, window, cx))
                })
            })
            .wait(cx);
        settle(cx);
        cx.update(|cx| match &browser.read(cx).state {
            State::Failed(m) => assert_eq!(m.as_ref(), "400: Failed to parse query [a:]"),
            _ => panic!("expected a failure"),
        });
    }

    /// A cluster that is down is named, with the cause, instead of a bare transport error.
    #[gpui_kit::test]
    fn an_unreachable_cluster_is_named_with_the_cause(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        // Bind and drop a port, so nothing listens there when the request goes out.
        let port = {
            let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            probe.local_addr().unwrap().port()
        };
        let url = format!("http://127.0.0.1:{port}");
        let client = Arc::new(Client::new(es_client::Config::new(url.clone())).unwrap());
        let (_, browser) = cx
            .update(|cx| {
                gpui_kit::open_window(Default::default(), cx, |window, cx| {
                    cx.new(|cx| DataBrowser::new("logs".into(), client, None, false, window, cx))
                })
            })
            .wait(cx);
        // A refused connection to a closed local port can take a couple of seconds to be reported
        // on Windows, so wait for the request to finish rather than for a fixed time.
        cx.executor().allow_parking();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline
            && cx.update(|cx| matches!(browser.read(cx).state, State::Loading))
        {
            std::thread::sleep(Duration::from_millis(25));
            cx.run_until_parked();
        }
        cx.update(|cx| match &browser.read(cx).state {
            State::Failed(m) => {
                assert!(m.starts_with(&format!("Could not reach {url}: ")), "{m}");
                // The useful cause, not reqwest's phase name.
                assert!(!m.contains("error sending request"), "{m}");
            }
            _ => panic!("expected a failure"),
        });
    }

    /// A staged add and delete do not reach the cluster until the confirmation's OK. Cancel
    /// leaves both the page and the staged rows exactly as they were.
    #[gpui_kit::test]
    fn a_bulk_write_asks_first_and_sends_one_ndjson_request(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        // The mock cluster answers on another thread, possibly before the first `settle`.
        cx.executor().allow_parking();
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET).path("/logs/_settings");
            then.status(200).body("{}");
        });
        server.mock(|when, then| {
            when.method(POST).path("/logs/_search");
            then.status(200).body(HITS);
        });
        let bulk = server.mock(|when, then| {
            when.method(POST)
                .path("/_bulk")
                .query_param("refresh", "true")
                .header("content-type", "application/x-ndjson")
                .body_includes(r#"{"index":{"_index":"logs"}}"#)
                .body_includes(r#"{"delete":{"_index":"logs","_id":"1"}}"#);
            then.status(200).body(
                r#"{"errors":false,"items":[{"delete":{"status":200}},{"index":{"status":201}}]}"#,
            );
        });
        let client = Arc::new(Client::new(es_client::Config::new(server.base_url())).unwrap());
        let (window, browser) = cx
            .update(|cx| {
                gpui_kit::open_window(Default::default(), cx, |window, cx| {
                    cx.new(|cx| DataBrowser::new("logs".into(), client, None, false, window, cx))
                })
            })
            .wait(cx);
        settle(cx);

        // Delete row 1 and stage a new document. Both live only in this browser.
        cx.update_window(window, |_, window, cx| {
            browser.update(cx, |browser, cx| {
                let table = browser.table.clone().expect("the page loaded");
                table.update(cx, |table, cx| table.set_selected_row(0, cx));
                browser.delete_row(window, cx);
            });
            window.render_frame(cx);
            window.click("browse-add", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            let draft = browser
                .read(cx)
                .draft
                .clone()
                .expect("Add row opened the draft panel");
            draft.update(cx, |state, cx| {
                state.set_value(r#"{"msg":"new"}"#, window, cx)
            });
        })
        .unwrap();
        cx.update(|cx| {
            let browser = browser.read(cx);
            assert_eq!(browser.deleted.len(), 1, "the row is staged");
            assert!(browser.draft.is_some(), "the new document is staged");
            let draft = browser.draft.as_ref().unwrap();
            assert_eq!(
                draft.read(cx).value().to_string(),
                r#"{"msg":"new"}"#,
                "the draft text is what the test typed"
            );
        });

        // Submit asks first and Cancel sends nothing.
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
            let submit = window.try_find("browse-submit").expect("submit");
            assert_ne!(submit.disabled(), Some(true), "Submit is enabled");
            window.click("browse-submit", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("dialog").is_some(),
                "the confirmation dialog opened"
            );
            assert!(
                window.try_find_by_label("Submit 2 changes?").is_some(),
                "the dialog names what will be sent"
            );
            window.within("dialog").click("cancel", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(bulk.calls(), 0, "Cancel sends nothing");

        // Confirming sends exactly one bulk request, then clears the staged state.
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
            window.click("browse-submit", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("dialog").is_some(),
                "the confirmation dialog opened again"
            );
            window.within("dialog").click("ok", cx);
        })
        .unwrap();
        settle(cx);
        assert_eq!(bulk.calls(), 1);
        cx.update(|cx| {
            let browser = browser.read(cx);
            assert!(browser.deleted.is_empty());
            assert!(browser.draft.is_none());
        });
    }

    /// A typed `_id` is written with `create`, so an existing document is rejected rather than
    /// replaced; the id box is cleared once the write is accepted.
    #[gpui_kit::test]
    fn a_new_document_can_carry_its_own_id(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        // The mock cluster answers on another thread, possibly before the first `settle`.
        cx.executor().allow_parking();
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET).path("/logs/_settings");
            then.status(200).body("{}");
        });
        server.mock(|when, then| {
            when.method(POST).path("/logs/_search");
            then.status(200).body(HITS);
        });
        let bulk = server.mock(|when, then| {
            when.method(POST)
                .path("/_bulk")
                .body_includes(r#"{"create":{"_index":"logs","_id":"doc-9"}}"#)
                .body_includes(r#"{"msg":"new"}"#);
            then.status(200)
                .body(r#"{"errors":false,"items":[{"create":{"status":201}}]}"#);
        });
        let client = Arc::new(Client::new(es_client::Config::new(server.base_url())).unwrap());
        let (window, browser) = cx
            .update(|cx| {
                gpui_kit::open_window(Default::default(), cx, |window, cx| {
                    cx.new(|cx| DataBrowser::new("logs".into(), client, None, false, window, cx))
                })
            })
            .wait(cx);
        settle(cx);

        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
            window.click("browse-add", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            browser.update(cx, |browser, cx| {
                let draft = browser.draft.clone().expect("Add row opened the draft");
                draft.update(cx, |state, cx| {
                    state.set_value(r#"{"msg":"new"}"#, window, cx)
                });
                browser
                    .draft_id
                    .update(cx, |state, cx| state.set_value(" doc-9 ", window, cx));
            });
            window.render_frame(cx);
            window.click("browse-submit", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.within("dialog").click("ok", cx);
        })
        .unwrap();
        settle(cx);
        assert_eq!(bulk.calls(), 1);
        cx.update(|cx| {
            let browser = browser.read(cx);
            assert!(browser.draft.is_none());
            assert_eq!(browser.draft_id.read(cx).value().as_ref(), "");
        });
    }

    /// Opening by `_id` goes through the filter as an `ids` query and shows the one hit in the
    /// side panel.
    #[gpui_kit::test]
    fn opening_by_id_looks_the_document_up_and_shows_it(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        // The mock cluster answers on another thread, possibly before the first `settle`.
        cx.executor().allow_parking();
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET).path("/logs/_settings");
            then.status(200).body("{}");
        });
        // The more specific mock first: the lookup must not be answered with the whole page.
        let lookup = server.mock(|when, then| {
            when.method(POST)
                .path("/logs/_search")
                .body_includes(r#""ids":{"values":["2"]}"#);
            then.status(200).body(
                r#"{"hits":{"total":{"value":1,"relation":"eq"},"hits":[
                    {"_id":"2","_index":"logs","_score":1.0,"_source":{"msg":"b"}}]}}"#,
            );
        });
        server.mock(|when, then| {
            when.method(POST).path("/logs/_search");
            then.status(200).body(HITS);
        });
        let client = Arc::new(Client::new(es_client::Config::new(server.base_url())).unwrap());
        let (window, browser) = cx
            .update(|cx| {
                gpui_kit::open_window(Default::default(), cx, |window, cx| {
                    cx.new(|cx| DataBrowser::new("logs".into(), client, None, false, window, cx))
                })
            })
            .wait(cx);
        settle(cx);

        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
            assert!(window.try_find("browse-open-id").is_some());
            browser.update(cx, |browser, cx| browser.find_id(" 2 ", window, cx));
        })
        .unwrap();
        settle(cx);
        assert_eq!(lookup.calls(), 1);
        cx.update(|cx| {
            let browser = browser.read(cx);
            assert_eq!(browser.detail, Some(0), "the hit is open in the side panel");
            assert_eq!(browser.applied, r#"_id : "2""#);
            assert_eq!(browser.filter.read(cx).value().as_ref(), r#"_id : "2""#);
            assert!(!browser.open_hit, "the request is consumed");
        });

        // A quote cannot be written in the filter's quoted form, so nothing is sent.
        cx.update_window(window, |_, window, cx| {
            browser.update(cx, |browser, cx| browser.find_id("a\"b", window, cx));
        })
        .unwrap();
        settle(cx);
        assert_eq!(lookup.calls(), 1);
    }

    /// The whole `_source` is editable from the side panel; staging queues one whole-document
    /// replace that only Submit sends.
    #[gpui_kit::test]
    fn editing_the_whole_document_stages_one_replace(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        // The mock cluster answers on another thread, possibly before the first `settle`.
        cx.executor().allow_parking();
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET).path("/logs/_settings");
            then.status(200).body("{}");
        });
        server.mock(|when, then| {
            when.method(POST).path("/logs/_search");
            then.status(200).body(HITS);
        });
        let bulk = server.mock(|when, then| {
            when.method(POST)
                .path("/_bulk")
                .body_includes(r#"{"index":{"_index":"logs","_id":"1"}}"#)
                // Key order is not part of the contract, so each field is matched on its own.
                .body_includes(r#""msg":"whole""#)
                .body_includes(r#""extra":1"#);
            then.status(200)
                .body(r#"{"errors":false,"items":[{"index":{"status":200}}]}"#);
        });
        let client = Arc::new(Client::new(es_client::Config::new(server.base_url())).unwrap());
        let (window, browser) = cx
            .update(|cx| {
                gpui_kit::open_window(Default::default(), cx, |window, cx| {
                    cx.new(|cx| DataBrowser::new("logs".into(), client, None, false, window, cx))
                })
            })
            .wait(cx);
        settle(cx);

        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            browser.update(cx, |browser, cx| browser.show_detail(0, window, cx));
            window.render_frame(cx);
            window.click("detail-edit", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let document = browser
                .read(cx)
                .document
                .as_ref()
                .expect("the dialog state");
            assert_eq!(document.key, ("logs".to_string(), "1".to_string()));
            let shown: serde_json::Value =
                serde_json::from_str(document.editor.read(cx).value().as_ref()).unwrap();
            assert_eq!(shown, serde_json::json!({ "msg": "a" }));
        });

        // Text that is not an object is refused and the dialog stays open.
        cx.update_window(window, |_, window, cx| {
            // The dialog is drawn one frame after it opens.
            window.render_frame(cx);
            browser.update(cx, |browser, cx| {
                let editor = browser.document.as_ref().unwrap().editor.clone();
                editor.update(cx, |state, cx| state.set_value("[1]", window, cx));
            });
            window.render_frame(cx);
            window.within("dialog").click("document-stage", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let browser = browser.read(cx);
            assert!(browser.document.is_some(), "the dialog stays open");
            assert!(browser.edits.is_empty());
        });

        // A valid object is staged; nothing is sent yet.
        cx.update_window(window, |_, window, cx| {
            browser.update(cx, |browser, cx| {
                let editor = browser.document.as_ref().unwrap().editor.clone();
                editor.update(cx, |state, cx| {
                    state.set_value(r#"{"msg":"whole","extra":1}"#, window, cx)
                });
            });
            window.render_frame(cx);
            window.within("dialog").click("document-stage", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(bulk.calls(), 0, "staging sends nothing");
        cx.update(|cx| {
            let browser = browser.read(cx);
            assert!(browser.document.is_none());
            assert_eq!(
                browser.edits[&("logs".to_string(), "1".to_string())],
                serde_json::json!({ "msg": "whole", "extra": 1 })
            );
        });

        cx.update_window(window, |_, window, cx| {
            // The refusal's toast sits over the toolbar and would take the click.
            window.remove_notification1::<WriteFailure>("logs".to_string(), cx);
            window.render_frame(cx);
            window.click("browse-submit", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.within("dialog").click("ok", cx);
        })
        .unwrap();
        settle(cx);
        assert_eq!(bulk.calls(), 1);
    }

    /// Double-clicking a cell opens its uncut value. Copy takes the value itself, and Stage turns
    /// an edited value into one whole-document replace after the usual Submit confirmation.
    #[gpui_kit::test]
    fn a_double_click_previews_copies_and_stages_a_cell(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        // The mock cluster answers on another thread, possibly before the first `settle`.
        cx.executor().allow_parking();
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET).path("/logs/_settings");
            then.status(200).body("{}");
        });
        server.mock(|when, then| {
            when.method(POST).path("/logs/_search");
            then.status(200).body(HITS);
        });
        let bulk = server.mock(|when, then| {
            when.method(POST)
                .path("/_bulk")
                .body_includes(r#"{"index":{"_index":"logs","_id":"1"}}"#)
                .body_includes(r#"{"msg":"changed"}"#);
            then.status(200)
                .body(r#"{"errors":false,"items":[{"index":{"status":200}}]}"#);
        });
        let client = Arc::new(Client::new(es_client::Config::new(server.base_url())).unwrap());
        let (window, browser) = cx
            .update(|cx| {
                gpui_kit::open_window(Default::default(), cx, |window, cx| {
                    cx.new(|cx| DataBrowser::new("logs".into(), client, None, false, window, cx))
                })
            })
            .wait(cx);
        settle(cx);

        // Row 0, the `msg` field: _id, _index, _score come first.
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
            window.double_click(ElementId::from(("table-cell", 4u64)), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let browser = browser.read(cx);
            let cell = browser.cell.as_ref().expect("the cell dialog state");
            assert_eq!(cell.field, "msg");
            assert_eq!(cell.editor.read(cx).value().as_ref(), "\"a\"");
        });

        // Copy is the value, not its JSON quoting.
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find_by_label("Cell · msg").is_some(),
                "the dialog names the cell"
            );
            window.within("dialog").click("cell-copy", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let copied = cx.read_from_clipboard().and_then(|item| item.text());
            assert_eq!(copied.as_deref(), Some("a"));
        });

        // Edit the JSON value and stage it. Nothing reaches the cluster yet.
        cx.update_window(window, |_, window, cx| {
            browser.update(cx, |browser, cx| {
                let editor = browser.cell.as_ref().unwrap().editor.clone();
                // Plain text is enough for a text cell; JSON quotes are not required.
                editor.update(cx, |state, cx| state.set_value("changed", window, cx));
            });
            window.render_frame(cx);
            window.within("dialog").click("cell-stage", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(bulk.calls(), 0, "staging sends nothing");
        cx.update(|cx| {
            let browser = browser.read(cx);
            assert!(browser.cell.is_none(), "the dialog state is cleared");
            let source = browser
                .edits
                .get(&("logs".into(), "1".into()))
                .expect("the document is staged");
            assert_eq!(source["msg"], "changed");
        });

        // Submit asks first, then sends one replace for the whole document.
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click("browse-submit", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find_by_label("Submit 1 change?").is_some(),
                "the confirmation names the edit"
            );
            window.within("dialog").click("ok", cx);
        })
        .unwrap();
        settle(cx);
        assert_eq!(bulk.calls(), 1);
        cx.update(|cx| {
            assert!(browser.read(cx).edits.is_empty());
        });
    }

    /// Readonly disables the write controls and refuses a submit even when rows were staged
    /// before the mode changed.
    #[gpui_kit::test]
    fn read_only_disables_and_refuses_the_write_controls(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        // The mock cluster answers on another thread, possibly before the first `settle`.
        cx.executor().allow_parking();
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET).path("/logs/_settings");
            then.status(200).body("{}");
        });
        server.mock(|when, then| {
            when.method(POST).path("/logs/_search");
            then.status(200).body(HITS);
        });
        let bulk = server.mock(|when, then| {
            when.method(POST).path("/_bulk");
            then.status(200)
                .body(r#"{"errors":false,"items":[{"delete":{"status":200}}]}"#);
        });
        let client = Arc::new(Client::new(es_client::Config::new(server.base_url())).unwrap());
        let (window, browser) = cx
            .update(|cx| {
                gpui_kit::open_window(Default::default(), cx, |window, cx| {
                    cx.new(|cx| DataBrowser::new("logs".into(), client, None, true, window, cx))
                })
            })
            .wait(cx);
        settle(cx);
        // A cell can still be read and copied, but not staged.
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
            window.double_click(ElementId::from(("table-cell", 4u64)), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                window
                    .within("dialog")
                    .try_find("cell-stage")
                    .expect("the stage button")
                    .disabled(),
                Some(true)
            );
            window.within("dialog").click("cell-close", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            for id in ["browse-add", "browse-delete", "browse-submit"] {
                assert_eq!(
                    window.try_find(id).expect(id).disabled(),
                    Some(true),
                    "{id}"
                );
            }
        })
        .unwrap();

        // A mode change racing the dialog is checked again at the request site.
        cx.update_window(window, |_, window, cx| {
            browser.update(cx, |browser, cx| {
                browser.deleted.insert(("logs".into(), "1".into()));
                browser.confirm_submit(window, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("dialog").is_none(), "nothing to confirm");
        })
        .unwrap();
        assert_eq!(bulk.calls(), 0);
    }
}
