//! The request history of the current connection, newest first, as a searchable list.

use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use es_client::history::Entry;
use gpui_kit::assets::IconName;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::empty::{
    Empty, EmptyDescription, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle,
};
use gpui_kit::component::list::{ListDelegate, ListEvent, ListItem, ListState};
use gpui_kit::component::{Icon, IndexPath, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
// Available in every build: it observes the row for UI tests when the kit's `test-support`
// feature is on, and returns the element unchanged otherwise.
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::{
    App, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, Task, Window, div, rems,
};
use rust_i18n::t;

use crate::connect::row_id;
use crate::paint;

/// What pressing a row's delete button does with the entry.
type DeleteHandler = Rc<dyn Fn(&Entry, &mut App)>;

/// The height of every row, in rems. The list sizes all rows like the first one it measures, so a
/// row of another height is clipped or leaves a gap; the Open button is a small button, which
/// fits.
const ROW_HEIGHT: f32 = 1.5;

/// How many lines of a request's body an expanded row shows before it says how many more there
/// are; opening the request shows the rest.
const DETAIL_LINES: usize = 12;

/// How many characters of a body the collapsed row previews; the row truncates it further to fit.
const PREVIEW_CHARS: usize = 160;

/// One row of the list. An expanded request is followed by rows of its own, so it grows below its
/// row even though the list gives every row the same height.
enum Row {
    /// The request, as an index into `shown`.
    Entry(usize),
    /// One line of the expanded request's body.
    Body {
        entry: usize,
        key: String,
        line: SharedString,
        /// The line is a note rather than the body, e.g. that there is none.
        note: bool,
    },
    /// The end of an expanded request: how much of the body was left out, and the way to open it.
    Footer { entry: usize, more: usize },
}

impl Row {
    fn entry(&self) -> usize {
        match self {
            Row::Entry(entry) | Row::Body { entry, .. } | Row::Footer { entry, .. } => *entry,
        }
    }
}

#[derive(Default)]
pub struct HistoryList {
    all: Vec<Entry>,
    query: String,
    shown: Vec<Entry>,
    rows: Vec<Row>,
    selected: Option<IndexPath>,
    /// The row the pointer is over, which is the only one that shows its delete button.
    hovered: Option<IndexPath>,
    on_delete: Option<DeleteHandler>,
    /// The request shown in full below its row, by `entry_key`. Kept by key so a refresh or a
    /// search that still lists the request does not collapse it.
    expanded: Option<String>,
}

/// Identifies an entry across refreshes: an entry has no id of its own.
fn entry_key(e: &Entry) -> String {
    format!("{}{}{}{:?}", e.at, e.method, e.path, e.body)
}

impl HistoryList {
    /// `entries` are in recording order; the list shows them newest first.
    pub fn set(&mut self, entries: impl Iterator<Item = Entry>) {
        self.all = entries.collect();
        self.all.reverse();
        self.refilter();
    }

    /// How many requests the connection has recorded, whatever the search currently shows.
    pub fn total(&self) -> usize {
        self.all.len()
    }

    /// The request a row belongs to: its own row, or one of the rows that expand it.
    pub fn entry(&self, ix: IndexPath) -> Option<&Entry> {
        self.shown.get(self.rows.get(ix.row)?.entry())
    }

    fn toggle_expanded(&mut self, key: String) {
        self.expanded = (self.expanded.as_deref() != Some(key.as_str())).then_some(key);
        self.rebuild_rows();
    }

    /// Sets what the row's delete button does. The list does not touch the history file itself:
    /// the file belongs to the library, and only the console knows which connection is shown.
    pub fn set_on_delete(&mut self, f: impl Fn(&Entry, &mut App) + 'static) {
        self.on_delete = Some(Rc::new(f));
    }

    fn refilter(&mut self) {
        let q = self.query.trim().to_lowercase();
        self.shown = self
            .all
            .iter()
            .filter(|e| {
                format!(
                    "{} {} {} {}",
                    e.method,
                    e.path,
                    e.body.as_deref().unwrap_or_default(),
                    e.console.as_deref().unwrap_or_default()
                )
                .to_lowercase()
                .contains(&q)
            })
            .cloned()
            .collect();
        self.rebuild_rows();
    }

    /// Lays out the rows: each shown request, and under the expanded one its body. Rows move, so
    /// the selection and the hover, which are row positions, are dropped.
    fn rebuild_rows(&mut self) {
        self.rows.clear();
        for (ix, e) in self.shown.iter().enumerate() {
            self.rows.push(Row::Entry(ix));
            let key = entry_key(e);
            if self.expanded.as_deref() != Some(key.as_str()) {
                continue;
            }
            let body = e.body.as_deref().map(str::trim).filter(|b| !b.is_empty());
            let Some(body) = body else {
                self.rows.push(Row::Body {
                    entry: ix,
                    key,
                    line: t!("app.history.no_body").to_string().into(),
                    note: true,
                });
                self.rows.push(Row::Footer { entry: ix, more: 0 });
                continue;
            };
            let pretty = pretty_body(body);
            let total = pretty.lines().count();
            for (n, line) in pretty.lines().take(DETAIL_LINES).enumerate() {
                self.rows.push(Row::Body {
                    entry: ix,
                    key: format!("{key}#{n}"),
                    line: SharedString::from(line.to_string()),
                    note: false,
                });
            }
            self.rows.push(Row::Footer {
                entry: ix,
                more: total.saturating_sub(DETAIL_LINES),
            });
        }
        self.selected = None;
        self.hovered = None;
    }
}

impl ListDelegate for HistoryList {
    type Item = ListItem;

    fn perform_search(
        &mut self,
        query: &str,
        _: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> Task<()> {
        self.query = query.to_string();
        self.refilter();
        cx.notify();
        Task::ready(())
    }

    fn items_count(&self, _: usize, _: &App) -> usize {
        self.rows.len()
    }

    fn render_item(
        &mut self,
        ix: IndexPath,
        _: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> Option<Self::Item> {
        let row = self.rows.get(ix.row)?;
        let e = self.shown.get(row.entry())?;
        let theme = cx.theme();
        let (muted, radius, surface) = (theme.muted_foreground, theme.radius, theme.muted);
        let chip_radius = theme.radius;
        let mono = theme.mono_font_family.clone();
        let list = cx.entity();
        // A request's rows share one background, so the body reads as part of the request above
        // it rather than as more history.
        let expanded_surface = |item: ListItem| item.bg(surface);
        match row {
            Row::Body {
                key, line, note, ..
            } => {
                let (line, note) = (line.clone(), *note);
                return Some(expanded_surface(
                    ListItem::new(("history-body", row_id(key)))
                        .p_0()
                        .accessibility_label(line.clone())
                        .child(
                            div()
                                .w_full()
                                .h(rems(ROW_HEIGHT))
                                .pl(rems(4.5))
                                .pr_2()
                                .flex()
                                .items_center()
                                .min_w_0()
                                .truncate()
                                .text_xs()
                                .font_family(mono)
                                .when(note, |this| this.text_color(muted))
                                // Spaces keep their width, so the body's indentation survives.
                                .child(line),
                        ),
                ));
            }
            Row::Footer { entry, more } => {
                let more = *more;
                let request = self
                    .rows
                    .iter()
                    .position(|r| matches!(r, Row::Entry(i) if i == entry))
                    .map(IndexPath::new)?;
                let key = entry_key(e);
                return Some(expanded_surface(
                    ListItem::new(("history-end", row_id(&key))).p_0().child(
                        div()
                            .w_full()
                            .h(rems(ROW_HEIGHT))
                            .pl(rems(4.5))
                            .pr_2()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(div().text_xs().text_color(muted).when(more > 0, |this| {
                                this.child(t!("app.history.more_lines", count = more).to_string())
                            }))
                            .child(
                                Button::new(("history-open", row_id(&key)))
                                    .small()
                                    .label(t!("app.history.open_request").to_string())
                                    .on_click(move |_, _, cx| {
                                        // The row underneath takes any click as "open this
                                        // request" too; this one is explicit.
                                        cx.stop_propagation();
                                        list.update(cx, |_, cx| {
                                            cx.emit(ListEvent::Confirm(request))
                                        });
                                    }),
                            ),
                    ),
                ));
            }
            Row::Entry(_) => {}
        }
        // The same Postman method colors the title-bar crumb uses, so a row reads as the request
        // it reopens.
        let method_color =
            paint::method_color(&e.method, theme.is_dark()).unwrap_or(theme.muted_foreground);
        let key = entry_key(e);
        let open = self.expanded.as_deref() == Some(key.as_str());
        let (method, path) = (e.method.clone(), e.path.clone());
        let preview = body_preview(e.body.as_deref());
        let console = e.console.clone();
        let age = age_label(e.at, now_secs());
        let count = e.count;
        let label = format!("{method} {path}");
        let row = row_id(&key);
        let toggle_key = key.clone();
        let hovered = self.hovered == Some(ix);
        // The slot below is kept whether or not the button is in it, so entering or leaving a row
        // does not move the age and the path under the pointer.
        let delete = (hovered && self.on_delete.is_some()).then(|| {
            let entry = e.clone();
            let on_delete = self.on_delete.clone();
            Button::new(("history-delete", row))
                .ghost()
                .small()
                .icon(IconName::Trash)
                .tooltip(t!("app.history.delete_request"))
                .accessibility_label(t!("app.history.delete_request"))
                .on_click(move |_, _, cx| {
                    // The row underneath takes any click as "open this request".
                    cx.stop_propagation();
                    if let Some(f) = &on_delete {
                        f(&entry, cx);
                    }
                })
                .into_any_element()
        });
        let hover_list = list.clone();
        let (disclose_label, disclose_icon) = if open {
            (t!("app.history.hide_details"), IconName::ChevronDown)
        } else {
            (t!("app.history.show_details"), IconName::ChevronRight)
        };
        Some(
            ListItem::new(("history", row))
                .selected(self.selected == Some(ix))
                .when(open, expanded_surface)
                .p_0()
                .rounded(radius)
                .accessibility_label(label)
                .child(
                    div()
                        .id(("history-row", row))
                        .test_support()
                        .w_full()
                        .h(rems(ROW_HEIGHT))
                        .px_2()
                        .flex()
                        .items_center()
                        .gap_2()
                        .min_w_0()
                        .on_hover(move |&is_hovered, _, cx| {
                            hover_list.update(cx, |state, cx| {
                                let delegate = state.delegate_mut();
                                // The row being left and the row being entered arrive in either
                                // order, so a leave only clears the state this row owns.
                                let next = if is_hovered {
                                    Some(ix)
                                } else if delegate.hovered == Some(ix) {
                                    None
                                } else {
                                    return;
                                };
                                if delegate.hovered != next {
                                    delegate.hovered = next;
                                    cx.notify();
                                }
                            });
                        })
                        .child(
                            div()
                                .flex_none()
                                .w(rems(3.5))
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .font_family(mono.clone())
                                .text_color(method_color)
                                .child(SharedString::from(method)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .items_center()
                                .gap_2()
                                .overflow_hidden()
                                .child(
                                    div()
                                        .flex_shrink(1.)
                                        .min_w_0()
                                        .truncate()
                                        .text_sm()
                                        .font_family(mono.clone())
                                        .child(SharedString::from(path)),
                                )
                                // What was sent with it, dimmed and the first to give way.
                                .when(!preview.is_empty(), |this| {
                                    this.child(
                                        div()
                                            .flex_shrink(8.)
                                            .min_w_0()
                                            .truncate()
                                            .text_xs()
                                            .text_color(muted)
                                            .font_family(mono.clone())
                                            .child(SharedString::from(preview)),
                                    )
                                }),
                        )
                        // The console the request returns to. Older records have none: they open
                        // in the console that is current.
                        .when_some(console, |this, name| {
                            this.child(
                                div()
                                    .flex_none()
                                    .max_w(rems(8.))
                                    .truncate()
                                    .px_1()
                                    .rounded(chip_radius)
                                    .bg(surface)
                                    .text_xs()
                                    .text_color(muted)
                                    .child(SharedString::from(name)),
                            )
                        })
                        .child(
                            div()
                                .flex_none()
                                .flex()
                                .items_center()
                                .gap_1()
                                // Only a repeated request carries a count; a single send is the
                                // unremarkable case.
                                .when(count > 1, |this| {
                                    this.child(
                                        div()
                                            .text_xs()
                                            .text_color(muted)
                                            .font_family(mono.clone())
                                            .child(SharedString::from(format!("×{count}"))),
                                    )
                                })
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(muted)
                                        .child(SharedString::from(age)),
                                )
                                .child(
                                    div()
                                        .w_6()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .children(delete),
                                )
                                .child(
                                    Button::new(("history-details", row))
                                        .ghost()
                                        .small()
                                        .icon(disclose_icon)
                                        .tooltip(disclose_label.clone())
                                        .accessibility_label(disclose_label)
                                        .on_click(move |_, _, cx| {
                                            // The row underneath takes any click as "open this
                                            // request".
                                            cx.stop_propagation();
                                            let key = toggle_key.clone();
                                            list.update(cx, |state, cx| {
                                                state.delegate_mut().toggle_expanded(key);
                                                cx.notify();
                                            });
                                        }),
                                ),
                        ),
                ),
        )
    }

    fn render_empty(
        &mut self,
        _: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let (title, hint) = if self.all.is_empty() {
            (
                t!("app.history.none_title").to_string(),
                t!("app.history.none_detail").to_string(),
            )
        } else {
            (
                t!("app.status.no_matches").to_string(),
                t!("app.history.filter_empty").to_string(),
            )
        };
        Empty::new().border_0().header(
            EmptyHeader::new()
                .media(
                    EmptyMedia::new()
                        .with_variant(EmptyMediaVariant::Icon)
                        .child(Icon::new(IconName::Clock).text_color(muted)),
                )
                .title(EmptyTitle::new().child(title))
                .description(EmptyDescription::new().child(hint)),
        )
    }

    fn set_selected_index(
        &mut self,
        ix: Option<IndexPath>,
        _: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) {
        self.selected = ix;
        cx.notify();
    }
}

/// The body as the editor would hold it after formatting. A body that is not one JSON value
/// (NDJSON, comments) is shown as recorded.
fn pretty_body(body: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body.trim())
        .ok()
        .and_then(|v| serde_json::to_string_pretty(&v).ok())
        .unwrap_or_else(|| body.trim().to_string())
}

/// The body on one line, for the room a collapsed row has: whitespace runs collapse, so a
/// pretty-printed body reads as compact JSON and NDJSON lines join with a space.
fn body_preview(body: Option<&str>) -> String {
    let Some(body) = body else {
        return String::new();
    };
    let mut out = String::new();
    for word in body.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
        if out.chars().count() >= PREVIEW_CHARS {
            return out.chars().take(PREVIEW_CHARS).collect();
        }
    }
    out
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// How long ago `at` was, in the compact form a row's right edge has room for.
fn age_label(at: u64, now: u64) -> String {
    let s = now.saturating_sub(at);
    match s {
        0..60 => t!("app.history.age_now").to_string(),
        60..3_600 => format!("{}m", s / 60),
        3_600..86_400 => format!("{}h", s / 3_600),
        86_400..2_592_000 => format!("{}d", s / 86_400),
        2_592_000..31_536_000 => format!("{}mo", s / 2_592_000),
        _ => format!("{}y", s / 31_536_000),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use crate::test_support::WaitForWindow as _;
    use gpui_kit::component::list::List;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, Entity, Render, TestAppContext, px};

    use super::*;

    #[test]
    fn age_is_compact_and_never_negative() {
        let now = 1_700_000_000;
        let cases = [
            (now, "now"),
            (now - 10, "now"),
            (now - 59, "now"),
            (now - 60, "1m"),
            (now - 3_599, "59m"),
            (now - 3_600, "1h"),
            (now - 86_399, "23h"),
            (now - 86_400, "1d"),
            (now - 2_592_000, "1mo"),
            (now - 31_536_000, "1y"),
            (now + 60, "now"),
        ];
        for (at, want) in cases {
            assert_eq!(age_label(at, now), want, "at: {at}");
        }
    }

    #[test]
    fn a_body_previews_on_one_line_and_expands_below_its_row() {
        assert_eq!(body_preview(None), "");
        assert_eq!(
            body_preview(Some("{\n  \"query\": {\n    \"match_all\": {}\n  }\n}")),
            "{ \"query\": { \"match_all\": {} } }"
        );
        assert_eq!(
            body_preview(Some(&"a ".repeat(500))).chars().count(),
            PREVIEW_CHARS
        );
        assert_eq!(pretty_body("{\"a\":1}"), "{\n  \"a\": 1\n}");
        let ndjson = "{\"index\":{}}\n{\"a\":1}";
        assert_eq!(
            pretty_body(ndjson),
            ndjson,
            "not one JSON value: as recorded"
        );

        let mut list = HistoryList::default();
        let mut with_body = entry("a/_search", 1);
        with_body.body = Some("{\"query\":{\"term\":{\"Status\":1}}}".into());
        list.set([with_body.clone(), entry("b/_search", 2)].into_iter());
        assert_eq!(list.rows.len(), 2, "collapsed: one row per request");

        list.query = "status".into();
        list.refilter();
        assert_eq!(list.shown.len(), 1, "the search matches the body");
        list.all[1].console = Some("Orders".into()); // newest first
        list.query = "orders".into();
        list.refilter();
        assert_eq!(list.shown.len(), 1, "and the console it was sent from");
        list.query = "status".into();
        list.refilter();

        list.toggle_expanded(entry_key(&with_body));
        // The request, its seven body lines, and the footer.
        assert_eq!(list.rows.len(), 1 + 7 + 1);
        assert!(matches!(list.rows[1], Row::Body { .. }));
        assert!(matches!(list.rows[8], Row::Footer { more: 0, .. }));
        let owner = list.entry(IndexPath::new(3)).map(|e| e.path.as_str());
        assert_eq!(owner, Some("a/_search"), "a body row opens its request");

        list.query = "b/_".into();
        list.refilter();
        assert_eq!(list.rows.len(), 1, "hidden by the search");
        list.query.clear();
        list.refilter();
        assert_eq!(list.rows.len(), 2 + 8, "and back when it is listed again");
        list.toggle_expanded(entry_key(&with_body));
        assert_eq!(list.rows.len(), 2, "toggled off");
    }

    #[test]
    fn a_long_body_stops_at_the_limit_and_says_how_much_is_left() {
        let mut long = entry("a/_search", 1);
        let items: Vec<String> = (0..30).map(|i| format!("\"f{i}\":{i}")).collect();
        long.body = Some(format!("{{{}}}", items.join(",")));
        let mut list = HistoryList::default();
        list.set([long.clone()].into_iter());
        list.toggle_expanded(entry_key(&long));
        // 30 fields plus the two braces.
        let want = 32 - DETAIL_LINES;
        assert!(matches!(list.rows.last(), Some(Row::Footer { more, .. }) if *more == want));
        assert_eq!(list.rows.len(), 1 + DETAIL_LINES + 1);

        let none = entry("b/_search", 2);
        list.set([none.clone()].into_iter());
        list.toggle_expanded(entry_key(&none));
        assert!(
            matches!(list.rows[1], Row::Body { note: true, .. }),
            "a note, not a body"
        );
    }
    fn entry(path: &str, at: u64) -> Entry {
        Entry {
            connection: "c".into(),
            method: "GET".into(),
            path: path.into(),
            body: None,
            console: None,
            at,
            count: 1,
        }
    }

    /// The row id the list derives from an entry, so a test can address the row it wants.
    fn row_of(e: &Entry) -> u64 {
        row_id(&entry_key(e))
    }

    struct Page {
        list: Entity<ListState<HistoryList>>,
    }

    impl Page {
        fn new(
            list: Entity<ListState<HistoryList>>,
            confirms: Rc<Cell<usize>>,
            cx: &mut Context<Self>,
        ) -> Self {
            cx.subscribe(&list, move |_, _, ev: &ListEvent, _| {
                if let ListEvent::Confirm(_) = ev {
                    confirms.set(confirms.get() + 1);
                }
            })
            .detach();
            Self { list }
        }
    }

    impl Render for Page {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size(px(600.)).p_4().child(List::new(&self.list))
        }
    }

    /// Entering a row reveals its delete button; pressing it alone asks for the deletion and
    /// does not also open the request, which is what clicking anywhere else on the row does.
    #[gpui_kit::test]
    fn a_row_is_deleted_from_its_button_without_opening_the_request(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (old, new) = (entry("a/_search", 10), entry("b/_search", 20));
        let (deleted, confirms) = (Rc::new(RefCell::new(None)), Rc::new(Cell::new(0)));
        let (open_old, open_new) = (old.clone(), new.clone());
        let open_deleted = deleted.clone();
        let open_confirms = confirms.clone();
        let (window, page) = cx
            .update(move |cx| {
                gpui_kit::open_window(Default::default(), cx, move |window, cx| {
                    let list = cx.new(|cx| {
                        let mut delegate = HistoryList::default();
                        delegate.set([open_old, open_new].into_iter());
                        let deleted = open_deleted.clone();
                        delegate.set_on_delete(move |entry, _| {
                            *deleted.borrow_mut() = Some(entry.clone())
                        });
                        ListState::new(delegate, window, cx)
                    });
                    let confirms = open_confirms.clone();
                    cx.new(|cx| Page::new(list, confirms, cx))
                })
            })
            .wait(cx);
        let list = page.read_with(cx, |page, _| page.list.clone());
        // Newest first, so the row under the test is row 0.
        let (row, button) = (
            ("history-row", row_of(&new)),
            ("history-delete", row_of(&new)),
        );

        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find(button).is_none(),
                "the button is hidden until the row is entered"
            );
            window.hover(row, cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.update(|cx| {
            assert_eq!(list.read(cx).delegate().hovered, Some(IndexPath::new(0)));
        });

        cx.update_window(window, |_, window, cx| window.click(button, cx))
            .unwrap();
        assert_eq!(deleted.borrow().as_ref(), Some(&new));
        assert_eq!(
            confirms.get(),
            0,
            "deleting a row must not open its request"
        );

        // The rest of the row still opens the request.
        cx.update_window(window, |_, window, cx| window.click(row, cx))
            .unwrap();
        assert_eq!(confirms.get(), 1);
        assert!(
            deleted.borrow().as_ref() == Some(&new),
            "still the same entry"
        );
    }
}
