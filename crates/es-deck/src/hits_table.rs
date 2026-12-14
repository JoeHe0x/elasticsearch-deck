//! The hits of a search response as a virtualized table.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use es_client::{CellKind, Hits, cell_value, value_text};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::component::table::{Column, ColumnSort, DataTable, TableDelegate, TableState};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, Background, ClickEvent, ClipboardItem, Context, Entity, FontWeight,
    InteractiveElement as _, IntoElement, MouseButton, MouseDownEvent, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, Window, div,
    px,
};
use rust_i18n::t;

/// The table as the Console result and the Data Browser both show it.
pub fn view(table: &Entity<TableState<HitsTable>>) -> impl IntoElement {
    div().size_full().text_sm().child(
        DataTable::new(table)
            .small()
            .header_row_height(px(28.))
            .stripe(true),
    )
}

/// Called with a column's name when the column menu is used.
pub type OnColumn = Rc<dyn Fn(&str, &mut Window, &mut App)>;

/// Called when the column menu asks for every hidden column back.
pub type OnShowAll = Rc<dyn Fn(&mut Window, &mut App)>;

/// The body of a "show or hide columns" menu, shared by the Console result and the Data Browser:
/// every column ticked or unticked, and a way back to all of them.
pub fn columns_menu(
    menu: PopupMenu,
    columns: &[String],
    hidden: &HashSet<String>,
    toggle: OnColumn,
    show_all: OnShowAll,
) -> PopupMenu {
    // Wide indexes have up to 60 columns; the list must scroll.
    let menu = menu.scrollable(true).max_h(px(360.));
    let menu = if hidden.is_empty() {
        menu
    } else {
        menu.item(
            PopupMenuItem::new(t!("app.hits.show_all"))
                .on_click(move |_, window, cx| show_all(window, cx)),
        )
        .separator()
    };
    columns.iter().fold(menu, |menu, name| {
        let (toggle, n) = (toggle.clone(), name.clone());
        menu.item(
            PopupMenuItem::new(name.clone())
                .checked(!hidden.contains(name))
                .on_click(move |_, window, cx| toggle(&n, window, cx)),
        )
    })
}

/// Called with a column's name and the sort a header click asked for.
pub type OnSort = Rc<dyn Fn(&str, ColumnSort, &mut Window, &mut App)>;

/// Called with a row and table column when the user asks to open a cell.
pub type OnOpenCell = Rc<dyn Fn(usize, usize, &mut Window, &mut App)>;

pub struct HitsTable {
    names: Vec<String>,
    /// The row-number column, then one column per name.
    columns: Vec<Column>,
    rows: Vec<Vec<SharedString>>,
    kinds: Vec<Vec<CellKind>>,
    docs: Vec<String>,
    /// The mapping type of each column, where the mapping knows it.
    types: Vec<Option<SharedString>>,
    /// The tint of each field column's header, or `None` for the header ground.
    header_tints: Vec<Option<f32>>,
    on_sort: Option<OnSort>,
    on_open_cell: Option<OnOpenCell>,
    /// The field cell last right-clicked, so its menu can offer cell actions. Set by the cell's
    /// own mouse handler; the table's built-in cell menu hook only reports rows.
    right_cell: Option<(usize, usize)>,
}

/// Width of the row-number column: enough for four digits and their padding.
const ROW_NUMBER_WIDTH: f32 = 56.;

impl HitsTable {
    pub fn new(hits: Hits) -> Self {
        let names = hits.columns;
        let mut columns = Vec::with_capacity(names.len() + 1);
        // The numbers stay put while the fields scroll: they answer "which row", which does not
        // depend on which field is in view.
        columns.push(
            Column::new("#", "#")
                .width(px(ROW_NUMBER_WIDTH))
                .fixed_left()
                .resizable(false)
                .movable(false)
                // A row number is not a field: its header does not select a column, and its cells
                // select the row rather than themselves.
                .selectable(false)
                .p_0(),
        );
        columns.extend(names.iter().enumerate().map(|(ix, name)| {
            let column = Column::new(name.clone(), name.clone())
                .resizable(true)
                .movable(true)
                .width(width_for(name, ix, &hits.rows));
            if is_numeric(ix, &hits.kinds) {
                column.text_right()
            } else {
                column
            }
        }));
        let kinds = hits.kinds;
        let docs = hits.docs;
        let rows = hits
            .rows
            .into_iter()
            .map(|r| r.into_iter().map(SharedString::from).collect())
            .collect();
        Self {
            columns,
            rows,
            kinds,
            types: vec![None; names.len()],
            header_tints: header_tints(&names),
            names,
            docs,
            on_sort: None,
            on_open_cell: None,
            right_cell: None,
        }
    }

    /// Names each column's mapping type in its header tooltip.
    pub fn types<'a>(mut self, fields: impl IntoIterator<Item = &'a es_dsl_core::Field>) -> Self {
        for f in fields {
            if let Some(ix) = self.names.iter().position(|n| *n == f.name) {
                self.types[ix] = Some(f.ty.clone().into());
            }
        }
        self
    }

    /// The whole hit of a row as pretty JSON.
    pub fn doc(&self, row_ix: usize) -> Option<&str> {
        self.docs.get(row_ix).map(String::as_str)
    }

    /// Makes a cell's menu offer its preview and copy actions. Without this the menu only has
    /// the row actions the delegate adds itself.
    pub fn open_cell(mut self, on_open: OnOpenCell) -> Self {
        self.on_open_cell = Some(on_open);
        self
    }

    /// The full value of a cell, for a preview or a copy that is not cut like the drawn text.
    /// The row-number column is not a field, so it has no value.
    pub fn cell(&self, row_ix: usize, col_ix: usize) -> Option<(String, serde_json::Value)> {
        let field = self.names.get(col_ix.checked_sub(1)?)?.clone();
        let value = cell_value(self.docs.get(row_ix)?, &field)?;
        Some((field, value))
    }

    /// Makes the columns `sortable` accepts clickable and marks `current` (a column and its
    /// direction). Sorting is the caller's: the table only reports the click through `on_sort`.
    pub fn sorting(
        mut self,
        sortable: impl Fn(&str) -> bool,
        current: Option<(&str, ColumnSort)>,
        on_sort: OnSort,
    ) -> Self {
        for (name, column) in self.names.iter().zip(self.columns.iter_mut().skip(1)) {
            if !sortable(name) {
                continue;
            }
            *column = match current {
                Some((c, sort)) if c == name => column.clone().sort(sort),
                _ => column.clone().sortable(),
            };
        }
        self.on_sort = Some(on_sort);
        self
    }
}

/// Characters of the longest value among the first rows, so the cost stays flat on a big page.
const WIDTH_SAMPLE: usize = 50;
/// Rough width of one character at the table's font size, plus the cell padding and the sort icon.
const CHAR_PX: f32 = 8.0;
const PADDING_PX: f32 = 36.0;

fn width_for(name: &str, ix: usize, rows: &[Vec<String>]) -> gpui_kit::Pixels {
    let longest = rows
        .iter()
        .take(WIDTH_SAMPLE)
        .map(|r| r[ix].chars().count())
        .max()
        .unwrap_or(0)
        .max(name.chars().count());
    px((longest as f32 * CHAR_PX + PADDING_PX).clamp(80.0, 360.0))
}

/// Right-aligned when every cell is a number (or empty) and at least one is a number.
fn is_numeric(ix: usize, kinds: &[Vec<CellKind>]) -> bool {
    let mut any = false;
    for row in kinds {
        match row[ix] {
            CellKind::Number => any = true,
            CellKind::Null | CellKind::Missing => {}
            _ => return false,
        }
    }
    any
}

/// Below this many columns the header fits on screen and needs no help tracking a row across it.
const GROUP_TINT_MIN_COLUMNS: usize = 12;
/// Strength of the two alternating tints, as the alpha of the foreground blended into the header
/// ground. Low enough to read as a shade rather than as a selection.
const GROUP_TINT_ALPHAS: [f32; 2] = [0.045, 0.09];

/// Gives each field column the tint its header takes, or `None`.
///
/// Columns whose names share a top-level segment (`user.name`, `user.age`) come from one object,
/// and a wide mapping puts several of them side by side; tinting those runs alternately lets the
/// eye tell where one object's columns end. A segment used by a single column groups nothing, and
/// small tables keep the plain header.
fn header_tints(names: &[String]) -> Vec<Option<f32>> {
    if names.len() < GROUP_TINT_MIN_COLUMNS {
        return vec![None; names.len()];
    }
    let mut sizes: HashMap<&str, usize> = HashMap::new();
    let prefixes: Vec<&str> = names
        .iter()
        .map(|n| n.split_once('.').map_or(n.as_str(), |(p, _)| p))
        .collect();
    for prefix in &prefixes {
        *sizes.entry(prefix).or_default() += 1;
    }
    let mut tints: HashMap<&str, Option<f32>> = HashMap::new();
    let mut group = 0;
    for prefix in &prefixes {
        tints.entry(prefix).or_insert_with(|| {
            if sizes[prefix] < 2 {
                return None;
            }
            let alpha = GROUP_TINT_ALPHAS[group % GROUP_TINT_ALPHAS.len()];
            group += 1;
            Some(alpha)
        });
    }
    prefixes.into_iter().map(|prefix| tints[prefix]).collect()
}

impl TableDelegate for HitsTable {
    fn columns_count(&self, _: &App) -> usize {
        self.columns.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rows.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        self.columns[col_ix].clone()
    }

    /// Tints the header cells of wide tables by the object their fields come from, so a header
    /// scanned left to right shows where `user.*` stops and `http.*` starts.
    fn th_bg(&self, col_ix: usize, cx: &App) -> Option<Background> {
        let alpha = (*self.header_tints.get(col_ix.checked_sub(1)?)?)?;
        let theme = cx.theme();
        Some(
            theme
                .table_head
                .blend(theme.foreground.opacity(alpha))
                .into(),
        )
    }

    fn perform_sort(
        &mut self,
        col_ix: usize,
        sort: ColumnSort,
        window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) {
        if col_ix == 0 {
            return;
        }
        if let (Some(on_sort), Some(name)) = (&self.on_sort, self.names.get(col_ix - 1)) {
            on_sort(name, sort, window, cx);
        }
    }

    fn context_menu(
        &mut self,
        row_ix: usize,
        mut menu: PopupMenu,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> PopupMenu {
        if let Some((right_row, col_ix)) = self.right_cell.filter(|(row, _)| *row == row_ix)
            && let Some((field, value)) = self.cell(right_row, col_ix)
        {
            let shown = value_text(&value);
            let (copy_row, copy_col) = (right_row, col_ix);
            menu =
                menu.item(PopupMenuItem::new(t!("app.hits.copy_cell")).on_click(
                    move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(shown.clone())),
                ))
                .separator();
            if let Some(open) = self.on_open_cell.clone() {
                menu = menu.item(
                    PopupMenuItem::new(t!("app.hits.preview_or_edit", field = field))
                        .on_click(move |_, window, cx| open(copy_row, copy_col, window, cx)),
                );
            }
        }
        let Some(doc) = self.docs.get(row_ix).cloned() else {
            return menu;
        };
        menu.item(
            PopupMenuItem::new(t!("app.hits.copy_row")).on_click(move |_, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(doc.clone()))
            }),
        )
    }

    fn render_th(
        &mut self,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        if col_ix == 0 {
            return div()
                .id("th-row-number")
                .w_full()
                .h_full()
                .flex()
                .items_center()
                .px(px(8.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(cx.theme().muted_foreground)
                .child("#");
        }
        let data_ix = col_ix - 1;
        let name = SharedString::from(self.names[data_ix].clone());
        let tip = self.types[data_ix]
            .as_ref()
            .map(|ty| SharedString::from(format!("{name} · {ty}")));
        div()
            .id(("th", col_ix))
            .w_full()
            .overflow_hidden()
            .text_ellipsis()
            .whitespace_nowrap()
            .font_weight(FontWeight::MEDIUM)
            .child(name)
            .when_some(tip, |d, tip| {
                d.tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
            })
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        // The row-number cell is the row selector: a click there takes the whole row, while a
        // click on a field's cell takes only that cell.
        if col_ix == 0 {
            let number = (row_ix + 1).to_string();
            let muted = cx.theme().muted_foreground;
            return div()
                .id(("row-number", row_ix))
                .size_full()
                .flex()
                .items_center()
                .px(px(8.))
                .text_color(muted)
                .child(SharedString::from(number))
                .on_click(cx.listener(move |table, _: &ClickEvent, _window, cx| {
                    cx.stop_propagation();
                    table.set_selected_row(row_ix, cx);
                }))
                // Cell selection otherwise swallows the right click that opens the row menu.
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |table, _: &MouseDownEvent, _window, cx| {
                        cx.stop_propagation();
                        table.delegate_mut().right_cell = None;
                        table.set_right_clicked_row(Some(row_ix), cx);
                    }),
                )
                .test_support();
        }
        let data_ix = col_ix - 1;
        let text = self.rows[row_ix][data_ix].clone();
        let kind = self.kinds[row_ix][data_ix];
        let theme = cx.theme();
        // Values that line up by character (ids, numbers, structures) read better in mono. Words
        // do not: a whole column of long names in a wide mono face is a wall of grey.
        let name = self.names[data_ix].as_str();
        let mono = matches!(
            kind,
            CellKind::Number | CellKind::Array(_) | CellKind::Object
        ) || name == "_id";
        // Metadata (`_index`, `_score`, ...) repeats down the column and rarely decides what to
        // read; quieting it lets the document's own fields lead. `_id` stays: it is the key.
        let meta = name.starts_with('_') && name != "_id";
        let cell = div()
            .id(("cell", row_ix * self.columns.len() + col_ix))
            .w_full()
            .min_w_0()
            .overflow_hidden()
            .text_ellipsis()
            .whitespace_nowrap()
            .when(mono, |c| {
                c.font_family(theme.mono_font_family.clone())
                    .text_size(theme.mono_font_size)
            })
            .when(meta, |c| c.text_color(theme.muted_foreground));
        let cell = match kind {
            CellKind::Null => cell.text_color(theme.muted_foreground).child("null"),
            CellKind::Missing => cell,
            CellKind::Array(n) => cell.child(
                div()
                    .flex()
                    .gap_1p5()
                    .child(
                        div()
                            .flex_none()
                            .text_color(theme.muted_foreground)
                            .child(SharedString::from(n.to_string())),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(text.clone()),
                    ),
            ),
            _ => cell.child(text.clone()),
        };
        // A hover shows the whole value, but only where it can have been cut.
        let cut = text.chars().count() as f32 * CHAR_PX > 120.0;
        cell.when(cut, |c| {
            c.tooltip(move |window, cx| Tooltip::new(text.clone()).build(window, cx))
        })
        // Cell selection otherwise swallows the right click that opens the row menu.
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |table, _: &MouseDownEvent, _window, cx| {
                cx.stop_propagation();
                table.delegate_mut().right_cell = Some((row_ix, col_ix));
                table.set_right_clicked_row(Some(row_ix), cx);
            }),
        )
        .test_support()
    }

    fn cell_text(&self, row_ix: usize, col_ix: usize, _: &App) -> String {
        if col_ix == 0 {
            return (row_ix + 1).to_string();
        }
        self.rows[row_ix][col_ix - 1].to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::TestAppContext;
    use gpui_kit::component::table::ColumnFixed;

    fn hits() -> Hits {
        Hits {
            columns: vec!["a".into(), "n".into()],
            rows: vec![vec!["x".into(), "1".into()], vec!["y".into(), "2".into()]],
            kinds: vec![
                vec![CellKind::Text, CellKind::Number],
                vec![CellKind::Text, CellKind::Number],
            ],
            total: None,
            took_ms: None,
            docs: vec!["{}".into(), "{}".into()],
        }
    }

    /// The `#` column leads, stays put while the fields scroll, and counts from one; the field
    /// columns keep their data and indices behind it.
    #[gpui_kit::test]
    fn the_row_number_column_leads_and_counts_from_one(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let table = HitsTable::new(hits());
        cx.update(|cx| {
            assert_eq!(table.columns_count(cx), 3);
            let number = table.column(0, cx);
            assert_eq!(number.name, "#");
            assert_eq!(number.fixed, Some(ColumnFixed::Left));
            assert!(!number.resizable, "a row number has nothing to resize");
            assert!(!number.movable, "the numbers stay left of the fields");
            assert!(!number.selectable, "the header does not select a column");
            assert_eq!(number.sort, None, "there is nothing to sort by");

            assert_eq!(table.cell_text(0, 0, cx), "1");
            assert_eq!(table.cell_text(1, 0, cx), "2");
            assert_eq!(table.cell_text(0, 1, cx), "x", "field cells shift by one");
            assert_eq!(table.cell_text(1, 2, cx), "2");
        });
    }

    /// Sorting marks only field columns; the row-number column never grows a sort arrow.
    #[gpui_kit::test]
    fn only_field_columns_are_sortable(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let table = HitsTable::new(hits()).sorting(
            |name| name == "n",
            None,
            Rc::new(|_: &str, _: ColumnSort, _: &mut Window, _: &mut App| {}),
        );
        cx.update(|cx| {
            assert_eq!(table.column(0, cx).sort, None);
            assert_eq!(table.column(1, cx).sort, None, "a is not sortable");
            assert_eq!(table.column(2, cx).sort, Some(ColumnSort::Default));
        });
    }

    /// On a wide mapping, headers of fields that share an object alternate between two tints;
    /// a lone field has no group to show, and a narrow table is left plain.
    #[test]
    fn wide_headers_group_fields_by_their_top_level_object() {
        let names = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let wide = header_tints(&names(&[
            "user.name",
            "user.age",
            "http.method",
            "http.status",
            "title",
            "n",
            "a",
            "b",
            "c",
            "d",
            "e",
            "f",
        ]));
        assert_eq!(
            &wide[..4],
            &[Some(0.045), Some(0.045), Some(0.09), Some(0.09)]
        );
        assert!(
            wide[4..].iter().all(Option::is_none),
            "singletons group nothing"
        );

        let narrow = header_tints(&names(&["user.name", "user.age"]));
        assert_eq!(narrow, [None, None], "a narrow header needs no grouping");
    }
}
