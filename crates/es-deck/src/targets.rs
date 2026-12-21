//! The connection's tree: saved items and cluster objects as filterable, collapsible folders.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName;
use gpui_kit::component::list::{ListDelegate, ListItem, ListState};
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Icon, IndexPath, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ClickEvent, Context, FontWeight, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, Pixels, Role, SharedString, StatefulInteractiveElement as _, Styled as _,
    Task, TestSupportExt as _, Window, div, px, rems,
};

use gpui_kit::actions;
use rust_i18n::t;

use es_client::monitoring::HealthStatus;

use crate::assets::tree_icon_path;
use crate::connect::row_id;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Folder {
    Consoles,
    Indices,
    Aliases,
    DataStreams,
    Nodes,
    Templates,
    Tasks,
    Pipelines,
}

/// Display order.
const FOLDERS: [Folder; 8] = [
    Folder::Consoles,
    Folder::Indices,
    Folder::Aliases,
    Folder::DataStreams,
    Folder::Nodes,
    Folder::Templates,
    Folder::Tasks,
    Folder::Pipelines,
];

impl Folder {
    fn slot(self) -> usize {
        FOLDERS.iter().position(|f| *f == self).unwrap_or(0)
    }

    pub fn title(self) -> SharedString {
        match self {
            Self::Consoles => t!("app.targets.folders.consoles").to_string().into(),
            Self::Indices => t!("app.targets.folders.indices").to_string().into(),
            Self::Aliases => t!("app.targets.folders.aliases").to_string().into(),
            Self::DataStreams => t!("app.targets.folders.data_streams").to_string().into(),
            Self::Nodes => t!("app.targets.folders.nodes").to_string().into(),
            Self::Templates => t!("app.targets.folders.templates").to_string().into(),
            Self::Tasks => t!("app.targets.folders.tasks").to_string().into(),
            Self::Pipelines => t!("app.targets.folders.pipelines").to_string().into(),
        }
    }

    /// The icon of a row in this folder.
    pub fn icon(self) -> IconName {
        match self {
            Self::Consoles => IconName::SquareTerminal,
            Self::Indices => IconName::Table2,
            Self::Aliases => IconName::Link2,
            Self::DataStreams => IconName::Waypoints,
            Self::Nodes => IconName::Server,
            Self::Tasks => IconName::Clock,
            Self::Pipelines => IconName::ListTree,
            Self::Templates => IconName::FileText,
        }
    }

    /// The user's own bucket stays listed while empty, so it is visible where saved items go.
    fn always_shown(self) -> bool {
        matches!(self, Self::Consoles)
    }
}

actions!(targets, [OpenInDataBrowser, OpenInRestConsole]);

/// What the right-click menu of a row asks for, and the one command a click on a chevron sends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConsoleOp {
    Rename,
    Delete,
    /// Index and alias rows only.
    OpenBrowser,
    OpenConsole,
    /// Index, alias and data stream rows: show or hide the row's mapping fields. The folder tells
    /// an index apart from an alias row that shares its name.
    ToggleFields(Folder),
    /// Index rows only: put the index's settings request in the console.
    ShowSettings,
    /// Index rows only: add an alias, typed in a dialog, to the named index.
    AddAlias,
    /// Index rows only: remove `alias` from the named index.
    RemoveAlias(String),
    /// Alias rows only: remove the named alias from every index that answers it.
    RemoveAliasEverywhere,
    /// Index rows only.
    OpenIndex,
    /// Index rows only; the console asks before sending it.
    CloseIndex,
    /// The Indices heading: create an index, named in a dialog. The row name is empty.
    CreateIndex,
    /// Index rows only; the console asks before sending it, because the documents go with it.
    DeleteIndex,
    /// Template rows only: read the template and show it in a read-only dialog. The row name is
    /// the request line the row already carries, so a composable and a legacy template that share
    /// a name are told apart.
    ShowTemplate,
    /// Task rows only: read the task and show it in a read-only dialog. The row name is the
    /// row's request line.
    ShowTask,
    /// Task rows only: ask the cluster to cancel the task. The row name is the request line; the
    /// console asks first.
    CancelTask,
    /// Index rows and the Indices heading: show the shard recoveries of the named index, or of
    /// every index when the row name is empty. Read-only.
    ShowRecovery,
    /// Alias chips: narrow the tree to the rows that answer the alias named by the row.
    FilterByAlias,
    /// Alias chips: put the name in the clipboard.
    CopyName,
}

impl ConsoleOp {
    /// Whether the operation changes the cluster. Read-only mode blocks these, and the console
    /// checks again when the operation runs so a menu opened before the mode changed cannot write.
    pub fn is_write(&self) -> bool {
        matches!(
            self,
            Self::AddAlias
                | Self::RemoveAlias(_)
                | Self::RemoveAliasEverywhere
                | Self::OpenIndex
                | Self::CloseIndex
                | Self::CreateIndex
                | Self::DeleteIndex
                | Self::CancelTask
        )
    }
}

/// Called with the operation and the console's name; the owner of the tree performs it.
pub type ConsoleMenu = std::rc::Rc<dyn Fn(ConsoleOp, String, &mut Window, &mut App)>;

/// A run of index rows sharing an alias: a hairline above the first row marks where the run
/// starts and a small elbow under the last row names the alias. Indices stay the primary rows;
/// the group only explains that they answer the same name.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Group {
    pub alias: String,
    /// Every index in the run, sorted; the label's tooltip and accessible name list them.
    pub members: Vec<String>,
}

/// One entry in a folder.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Row {
    pub label: String,
    /// What a click puts in the editor.
    pub text: String,
    /// A closed index: listed, but drawn dimmed.
    pub closed: bool,
    /// Bytes on disk, drawn as a badge at the end of the row; `None` draws no badge.
    pub size: Option<u64>,
    /// The index's or data stream's health, drawn as a dot before the badges; `None` draws none.
    pub health: Option<HealthStatus>,
    /// Documents in the index, drawn as a badge before the size; `None` draws no badge.
    pub docs: Option<u64>,
    /// Aliases bound to an index, sorted; drawn on a line of their own under the row. Empty for
    /// every other kind of row, which gets no such line.
    pub aliases: Vec<String>,
    /// The shared alias this index row belongs to, when several indices answer it. The group's
    /// alias is left out of `aliases`, so it is not repeated as a chip.
    pub group: Option<Group>,
}

/// How many aliases the line under an index names before the rest collapse into `+N`.
const ALIASES_SHOWN: usize = 3;

/// What the alias line's tooltip lists: every alias of the index on its own line, since the line
/// itself names only the first few.
fn alias_tooltip(aliases: &[String]) -> String {
    t!("app.targets.aliases_tooltip", aliases = aliases.join("\n")).to_string()
}

/// What the alias line under an index draws.
struct AliasLine<'a> {
    id: usize,
    index: &'a str,
    aliases: &'a [String],
    radius: Pixels,
    glyph: Hsla,
    muted: Hsla,
    /// Runs a chip's commands. Without it the chips are plain tags.
    menu: Option<ConsoleMenu>,
    writes_allowed: bool,
}

/// The aliases bound to an index as one line of quiet chips, in the icon column's alignment:
/// the first [`ALIASES_SHOWN`] by name and, when there are more, how many others. Aliases are
/// plain metadata, so each chip is the kit's neutral outline tag. A chip gives way (and cuts its
/// name) before the line overflows. A click on a chip narrows the tree to that alias and its
/// right-click menu has the rest; `+N` carries the tooltip listing every alias.
fn alias_line(line: AliasLine<'_>) -> impl IntoElement {
    let AliasLine {
        id,
        index,
        aliases,
        radius,
        glyph,
        muted,
        menu,
        writes_allowed,
    } = line;
    let others = aliases.len().saturating_sub(ALIASES_SHOWN);
    let tip = SharedString::from(alias_tooltip(aliases));
    let chips = aliases
        .iter()
        .take(ALIASES_SHOWN)
        .map(move |alias| alias_chip(index, alias, radius, muted, menu.clone(), writes_allowed));
    div()
        .id(("tree-aliases", id))
        .test_support()
        .aria_label(
            t!(
                "app.targets.aliases_of",
                index = index,
                aliases = aliases.join(", ")
            )
            .to_string(),
        )
        .w_full()
        .h(rems(1.75))
        // The chevron column, then the icon column the index's own icon sits in.
        .pl_6()
        .pr_4()
        .flex()
        .items_center()
        .gap_1p5()
        .min_w_0()
        .overflow_hidden()
        .child(div().size_4().flex_none())
        .child(tree_icon(IconName::Link2).text_color(glyph))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap_1()
                .overflow_hidden()
                .children(chips)
                .children((others > 0).then(|| {
                    div()
                        .id(("tree-aliases-more", id))
                        .flex_none()
                        .text_xs()
                        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                        .child(format!("+{others}"))
                })),
        )
}

/// One alias of an index. It is a small target, so it says it is one: a pointer cursor and a
/// hover fill, and the tooltip names what the click does.
fn alias_chip(
    index: &str,
    alias: &str,
    radius: Pixels,
    muted: Hsla,
    menu: Option<ConsoleMenu>,
    writes_allowed: bool,
) -> AnyElement {
    let tag = Tag::secondary()
        .outline()
        .small()
        .rounded(radius)
        .min_w_0()
        .max_w_full()
        .text_xs()
        .child(
            div()
                .min_w_0()
                .truncate()
                .child(SharedString::from(alias.to_string())),
        );
    let Some(menu) = menu else {
        return div()
            .min_w_0()
            .max_w(rems(10.))
            .child(tag)
            .into_any_element();
    };
    let tip = SharedString::from(t!("app.targets.alias_points_to", alias = alias).to_string());
    let (click_menu, click_alias) = (menu.clone(), alias.to_string());
    let (index, name) = (index.to_string(), alias.to_string());
    div()
        .id(("tree-alias", row_id(&format!("{index}/{alias}")) as usize))
        .test_support()
        .role(Role::Button)
        .aria_label(t!("app.targets.filter_by_alias_named", alias = alias).to_string())
        .min_w_0()
        .max_w(rems(10.))
        .rounded(radius)
        .cursor_pointer()
        .hover(|hover| hover.bg(muted.opacity(0.15)))
        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
        .on_click(move |_, window, cx| {
            // The chip is its own control: the row under it must not see the click.
            cx.stop_propagation();
            click_menu(ConsoleOp::FilterByAlias, click_alias.clone(), window, cx);
        })
        .child(tag)
        .context_menu(move |popup, _, _| {
            alias_menu(popup, &index, &name, writes_allowed, menu.clone())
        })
        .into_any_element()
}

/// The right-click menu of an alias chip. Removing is the only write, and it names the index it
/// leaves: the alias itself stays on every other index.
fn alias_menu(
    popup: PopupMenu,
    index: &str,
    alias: &str,
    writes_allowed: bool,
    menu: ConsoleMenu,
) -> PopupMenu {
    popup
        .item(
            PopupMenuItem::new(t!("app.targets.filter_by_alias"))
                .icon(IconName::Search)
                .on_click(op_handler(
                    menu.clone(),
                    ConsoleOp::FilterByAlias,
                    alias.to_string(),
                )),
        )
        .item(
            PopupMenuItem::new(t!("app.targets.open_data_browser"))
                .icon(IconName::Table2)
                .on_click(op_handler(
                    menu.clone(),
                    ConsoleOp::OpenBrowser,
                    alias.to_string(),
                )),
        )
        .item(
            PopupMenuItem::new(t!("app.targets.copy_alias"))
                .icon(IconName::Copy)
                .on_click(op_handler(
                    menu.clone(),
                    ConsoleOp::CopyName,
                    alias.to_string(),
                )),
        )
        .separator()
        .item(
            PopupMenuItem::new(t!("app.targets.remove_from_index"))
                .icon(IconName::Unlink)
                .danger()
                .disabled(!writes_allowed)
                .on_click(op_handler(
                    menu,
                    ConsoleOp::RemoveAlias(alias.to_string()),
                    index.to_string(),
                )),
        )
}

/// The column an index's icon starts in, in rems: the row's indent, the chevron's width and the
/// gap after it. Alias chips, the group label and the rules under a run share this column.
const ICON_COLUMN_X: f32 = 1.5 + 1.0 + 0.375;

/// The alias label's connector starts in the chevron column and turns into the icon column, so
/// it reads as a small elbow under the last index rather than a bracket around the whole run.
const GROUP_LINE_X: f32 = 1.5;
const GROUP_LINE_RADIUS: f32 = 0.25;

/// The row under a group's last index: a short elbow down to the label's icon.
fn group_label_rule(color: Hsla) -> impl IntoElement {
    div()
        .absolute()
        .left(rems(GROUP_LINE_X))
        // From the row boundary above down to the label's center.
        .top(rems(-0.25))
        .w(rems(ICON_COLUMN_X - GROUP_LINE_X))
        .h(rems(1.125))
        .border_l_1()
        .border_b_1()
        .border_color(color)
        .rounded_bl(rems(GROUP_LINE_RADIUS))
}

/// A byte count as the badge shows it: three significant digits and the largest unit that keeps
/// the number at 1 or more, in the kibibyte steps Elasticsearch itself uses (`2.68MB`, `80KB`).
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        return format!("{bytes}B");
    }
    loop {
        // Three significant digits. The thresholds sit where rounding would add a fourth.
        let digits: usize = if value < 9.995 {
            2
        } else if value < 99.95 {
            1
        } else {
            0
        };
        let scale = 10f64.powi(digits as i32);
        let rounded = (value * scale).round() / scale;
        // A value that rounds up to 1000 steps to the next unit instead of reading `1000KB`.
        if rounded >= 1000.0 && unit < UNITS.len() - 1 {
            value = rounded / 1024.0;
            unit += 1;
            continue;
        }
        return format!("{rounded:.digits$}{}", UNITS[unit]);
    }
}

/// A document count as a row badge shows it: exact up to five digits, then one decimal and a
/// magnitude, so a badge stays narrow next to the size.
pub fn format_count(count: u64) -> String {
    match count {
        0..=9_999 => count.to_string(),
        10_000..=999_999 => format!("{:.1}k", count as f64 / 1_000.0),
        1_000_000..=999_999_999 => format!("{:.1}M", count as f64 / 1_000_000.0),
        _ => format!("{:.1}B", count as f64 / 1_000_000_000.0),
    }
}

/// The localized word a health dot's tooltip and accessible name use.
fn health_text(status: HealthStatus) -> String {
    match status {
        HealthStatus::Green => t!("app.targets.health_green"),
        HealthStatus::Yellow => t!("app.targets.health_yellow"),
        HealthStatus::Red => t!("app.targets.health_red"),
        HealthStatus::Unknown => t!("app.targets.health_unknown"),
    }
    .to_string()
}

/// The colour of the health dot. Unknown stays quiet instead of borrowing a real status's colour.
fn health_color(status: HealthStatus, theme: &gpui_kit::component::Theme) -> Hsla {
    match status {
        HealthStatus::Green => theme.success,
        HealthStatus::Yellow => theme.warning,
        HealthStatus::Red => theme.danger,
        HealthStatus::Unknown => theme.muted_foreground,
    }
}

/// A small health dot for an index or data stream row. The status is in its tooltip rather than a
/// second label: the colour is the glance value, and the word is one hover away.
fn health_dot(status: HealthStatus, color: Hsla, id: usize) -> impl IntoElement {
    let word = health_text(status);
    let tip = t!("app.targets.health", word = word).to_string();
    div()
        .id(("tree-health", id))
        .flex_none()
        .size(px(6.))
        .rounded_full()
        .bg(color)
        .aria_label(tip.clone())
        .tooltip(move |window, cx| Tooltip::new(SharedString::from(tip.clone())).build(window, cx))
}

/// How much of an index row's metadata fits beside its name at the tree's current width.
///
/// The name is what identifies a row, so it keeps its space first and the badges give way in
/// order of how little they tell at a glance: the size, then the document count. The health dot
/// is tiny and stays. What is dropped is still in the name's tooltip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowDetail {
    /// Health, document count and size.
    Full,
    /// Health and document count.
    NoSize,
    /// Health only.
    DotOnly,
}

/// The least width, in rems, a row's name keeps while badges are still drawn.
const NAME_MIN_WIDTH: f32 = 5.0;

/// Tree width, in rems, from which the size badge fits next to a readable name. These are
/// budgets for the row's fixed parts (indent, chevron, icon, dot, badges) plus a name of about
/// ten characters; they are estimates from the row layout, not measurements.
const SIZE_BADGE_MIN_WIDTH: f32 = 21.0;
/// Tree width, in rems, from which the document count fits.
const DOCS_BADGE_MIN_WIDTH: f32 = 16.5;

impl RowDetail {
    /// The detail a tree `width_rems` wide can carry. An unknown width draws everything.
    fn for_width(width_rems: Option<f32>) -> Self {
        match width_rems {
            Some(w) if w < DOCS_BADGE_MIN_WIDTH => Self::DotOnly,
            Some(w) if w < SIZE_BADGE_MIN_WIDTH => Self::NoSize,
            _ => Self::Full,
        }
    }

    fn shows_docs(self) -> bool {
        self != Self::DotOnly
    }

    fn shows_size(self) -> bool {
        self == Self::Full
    }
}

/// The name's tooltip: the whole name and, when the row has had to drop badges, what they said.
fn name_tooltip(
    label: &str,
    detail: RowDetail,
    docs: Option<u64>,
    size: Option<u64>,
) -> SharedString {
    let mut lines = vec![label.to_string()];
    if !detail.shows_docs() {
        lines.extend(docs.map(|count| t!("app.targets.documents", count = count).to_string()));
    }
    if !detail.shows_size() {
        lines.extend(size.map(format_size));
    }
    SharedString::from(lines.join("\n"))
}

/// How many trailing characters of a long name always stay visible.
const NAME_TAIL: usize = 10;

/// Splits a name into the part that may be cut with an ellipsis and the tail that is always shown.
/// Generated names share a long prefix and differ at the end (`…-000001`, `…-000002`), so the tail
/// is what a cut must keep. A name no longer than twice the tail stays in one piece.
fn split_name(name: &str) -> (&str, &str) {
    let len = name.chars().count();
    if len <= NAME_TAIL * 2 {
        return (name, "");
    }
    let at = name
        .char_indices()
        .nth(len - NAME_TAIL)
        .map_or(name.len(), |(at, _)| at);
    name.split_at(at)
}

/// One mapping field of an index or alias, as an expanded row lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldRow {
    pub name: String,
    /// The mapping type (`text`, `keyword`, `long`, ...), shown beside the name.
    pub ty: String,
    /// What the type holds, which picks the row's icon.
    pub kind: es_dsl_core::FieldKind,
}

impl FieldRow {
    /// Builds a row from a mapping type name, classified the same way completion classifies it.
    pub fn new(name: impl Into<String>, ty: impl Into<String>) -> Self {
        let ty = ty.into();
        Self {
            kind: es_dsl_core::FieldKind::of(&ty),
            name: name.into(),
            ty,
        }
    }
}

/// A field of an expanded row as the list nests it: an object holds the fields below it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FieldNode {
    /// The last path segment, shown in the row (`realm`).
    name: String,
    /// The full dotted path (`access_token.realm`); the expansion key and the breadcrumb name.
    path: String,
    ty: String,
    kind: es_dsl_core::FieldKind,
    children: Vec<FieldNode>,
}

/// One visible row of a field tree, flattened for the list.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FieldLine {
    /// The text shown: a leaf's last segment, or the whole dotted name for a row that stays flat.
    name: String,
    /// The full dotted path.
    path: String,
    ty: String,
    kind: es_dsl_core::FieldKind,
    depth: usize,
    /// An object or nested field that holds the rows below it.
    expandable: bool,
    open: bool,
}

/// Groups a mapping's flat, dotted fields into the tree the list shows. A field nests under its
/// parent only when that parent is itself a listed object or nested field; a multi-field such as
/// `title.keyword` and a field whose parent is not listed keep their whole dotted name at the top.
fn field_tree(rows: &[FieldRow]) -> Vec<FieldNode> {
    use es_dsl_core::FieldKind;
    let containers: HashSet<&str> = rows
        .iter()
        .filter(|row| matches!(row.kind, FieldKind::Object | FieldKind::Nested))
        .map(|row| row.name.as_str())
        .collect();
    let mut children: HashMap<&str, Vec<&FieldRow>> = HashMap::new();
    let mut roots: Vec<&FieldRow> = Vec::new();
    for row in rows {
        match row.name.rsplit_once('.') {
            Some((parent, _)) if containers.contains(parent) => {
                children.entry(parent).or_default().push(row);
            }
            _ => roots.push(row),
        }
    }
    fn node(row: &FieldRow, name: String, children: &HashMap<&str, Vec<&FieldRow>>) -> FieldNode {
        let kids = children.get(row.name.as_str());
        FieldNode {
            name,
            path: row.name.clone(),
            ty: row.ty.clone(),
            kind: row.kind,
            children: kids
                .map(|kids| {
                    kids.iter()
                        .map(|kid| {
                            let name = kid.name.rsplit('.').next().unwrap_or(&kid.name);
                            node(kid, name.to_string(), children)
                        })
                        .collect()
                })
                .unwrap_or_default(),
        }
    }
    roots
        .iter()
        .map(|row| node(row, row.name.clone(), &children))
        .collect()
}

/// Flattens the open part of a field tree into the rows the list draws.
fn flatten_fields(
    nodes: &[FieldNode],
    key: &(usize, String),
    expanded: &HashSet<(usize, String, String)>,
    depth: usize,
    out: &mut Vec<FieldLine>,
) {
    for node in nodes {
        let expandable = !node.children.is_empty();
        let open = expandable && expanded.contains(&(key.0, key.1.clone(), node.path.clone()));
        out.push(FieldLine {
            name: node.name.clone(),
            path: node.path.clone(),
            ty: node.ty.clone(),
            kind: node.kind,
            depth,
            expandable,
            open,
        });
        if open {
            flatten_fields(&node.children, key, expanded, depth + 1, out);
        }
    }
}

/// Whether the node at `path` holds rows to open.
fn holds_fields(nodes: &[FieldNode], path: &str) -> bool {
    nodes.iter().any(|node| {
        (node.path == path && !node.children.is_empty()) || holds_fields(&node.children, path)
    })
}

/// The selected line as the title bar names it: its folder, the row's label, and for a field line
/// the field's name and kind.
pub type SelectedPath<'a> = (
    Folder,
    Option<&'a str>,
    Option<(&'a str, es_dsl_core::FieldKind)>,
);

/// The icon for a field's type: the shape of the value at a glance, not just its name.
pub(crate) fn field_icon(kind: es_dsl_core::FieldKind) -> IconName {
    use es_dsl_core::FieldKind;
    match kind {
        FieldKind::Text => IconName::Type,
        FieldKind::Keyword => IconName::Tag,
        FieldKind::Numeric => IconName::Hash,
        FieldKind::Date => IconName::Calendar,
        FieldKind::Boolean => IconName::ToggleLeft,
        FieldKind::Ip => IconName::Globe,
        FieldKind::Geo => IconName::MapPin,
        FieldKind::Object | FieldKind::Nested => IconName::Boxes,
        FieldKind::Version | FieldKind::Other => IconName::CircleSmall,
    }
}

/// An icon of the tree: one 16px size and the lighter stroke, so every glyph in a row is drawn on
/// whole device pixels. Mixing 12, 14 and 16px icons put each at a different scale of the 24-unit
/// grid, and the thin ones came out blurred and uneven next to the folder.
fn tree_icon(icon: IconName) -> Icon {
    Icon::default().path(tree_icon_path(icon)).size_4()
}

fn chevron_icon(open: bool) -> Icon {
    tree_icon(if open {
        IconName::ChevronDown
    } else {
        IconName::ChevronRight
    })
}

/// How strongly the tree's glyphs are drawn, as a share of the text color. The kit's
/// `muted_foreground` is too pale for a 1.5 stroke: the line is thin and the tone is faint, so the
/// icon read as washed out next to the label.
const ICON_STRENGTH: f32 = 0.7;
const CHEVRON_STRENGTH: f32 = 0.55;

/// The request a click on an index or alias inserts.
pub fn search_text(name: &str) -> String {
    format!("GET {name}/_search\n{{\n  \"query\": {{\n    \"match_all\": {{}}\n  }}\n}}\n")
}

/// What a field's path becomes in the editor when it is inserted at `at`, a byte offset into
/// `text`. Inside a JSON string the path goes in as it is; anywhere else it is a quoted JSON
/// string, so the result is a key or a value without the user typing the quotes. A string cannot
/// span lines, so the text before `at` on its own line decides which of the two it is.
pub fn field_insertion(text: &str, at: usize, path: &str) -> String {
    let quoted = serde_json::to_string(path).unwrap_or_else(|_| format!("\"{path}\""));
    let line_start = text
        .get(..at)
        .map_or(0, |head| head.rfind('\n').map_or(0, |n| n + 1));
    let inside = text.get(line_start..at).is_some_and(is_inside_string);
    if inside {
        quoted[1..quoted.len() - 1].to_string()
    } else {
        quoted
    }
}

/// Whether the end of `prefix`, which starts at the start of a line, is inside a JSON string.
fn is_inside_string(prefix: &str) -> bool {
    let (mut inside, mut escaped) = (false, false);
    for c in prefix.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' if inside => escaped = true,
            '"' => inside = !inside,
            _ => {}
        }
    }
    inside
}

/// One visible line of the tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Line {
    /// A folder, by slot.
    Folder(usize),
    /// The folded header over the closed indices at the end of a folder: folder slot.
    Closed(usize),
    /// A row of a folder, by slot and position in `shown`.
    Item(usize, usize),
    /// The aliases bound to an index row, under it: slot and row.
    Aliases(usize, usize),
    /// The shared alias under the last index of a group: slot and row.
    GroupLabel(usize, usize),
    /// An expanded row whose mapping has not arrived yet, by slot and row.
    Loading(usize, usize),
    /// An expanded row whose mapping read failed, by slot and row.
    Failed(usize, usize),
    /// A mapping field of an expanded row: slot, row, field.
    Field(usize, usize, usize),
    /// The first read of the cluster is still running. It is the last line, so nothing above it
    /// moves when it goes away.
    Status,
}

/// What a selected line is, independent of the position it happened to occupy. A relayout
/// rebuilds `lines`, so the index path alone would point at whatever line moved into its place.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Anchor {
    Folder(usize),
    Closed(usize),
    Item(usize, String),
    Aliases(usize, String),
    GroupLabel(usize, String),
    Loading(usize, String),
    Failed(usize, String),
    Field(usize, String, String),
}

/// How long a pointer release may precede the confirm it causes. The list emits one confirm for
/// a click and another for Enter, so the release is what tells the two apart.
const POINTER_CONFIRM: Duration = Duration::from_millis(500);

/// Two clicks on the same line within this time open it; the first only selects.
const DOUBLE_CLICK: Duration = Duration::from_millis(400);

/// The tree is one flat list: a folder line followed by its rows while it is open. The kit's list
/// draws no header for an empty section, so real sections would make a collapsed folder vanish.
pub struct Targets {
    all: [Vec<Row>; 8],
    query: String,
    shown: [Vec<Row>; 8],
    lines: Vec<Line>,
    selected: Option<IndexPath>,
    /// Folders the user collapsed, by slot; everything but the indices starts closed.
    collapsed: [bool; 8],
    /// Whether the closed indices at the end of the Indices folder are open.
    closed_open: bool,
    /// Index, alias and data stream rows whose fields are shown, by slot and label.
    expanded: HashSet<(usize, String)>,
    /// The mapping fields of rows that have been read, as trees. A missing entry under an
    /// expanded row means the mapping is still on its way.
    trees: HashMap<(usize, String), Vec<FieldNode>>,
    /// The open part of those trees, flattened for the list. Rebuilt on every relayout.
    fields: HashMap<(usize, String), Vec<FieldLine>>,
    /// Expanded rows whose mapping read failed: they show an error line instead of loading until
    /// the row is collapsed and reopened.
    failed: HashSet<(usize, String)>,
    /// Object fields opened inside an expanded row, by slot, row label and full path.
    expanded_fields: HashSet<(usize, String, String)>,
    /// The last activated line and when, to tell a double click from two clicks.
    last_click: Option<(usize, Instant)>,
    /// When the pointer was last released over the list. A confirm that follows soon after is a
    /// click; one without a release is the keyboard, which always opens.
    pointer_click: Option<Instant>,
    menu: Option<ConsoleMenu>,
    /// Whether the row menus offer operations that write to the cluster. Read-only mode turns
    /// them off, and the console checks again when one runs.
    writes_allowed: bool,
    /// Whether the first read of the cluster is still running, which adds a line saying so.
    loading: bool,
    /// The tree's current width, which decides how many badges a row draws. `None` until the
    /// console reports one.
    width: Option<Pixels>,
}

impl Default for Targets {
    fn default() -> Self {
        let mut t = Self {
            all: Default::default(),
            query: String::new(),
            shown: Default::default(),
            lines: Vec::new(),
            selected: None,
            collapsed: FOLDERS.map(|f| f != Folder::Indices),
            closed_open: false,
            expanded: HashSet::new(),
            trees: HashMap::new(),
            fields: HashMap::new(),
            failed: HashSet::new(),
            expanded_fields: HashSet::new(),
            last_click: None,
            pointer_click: None,
            menu: None,
            writes_allowed: true,
            loading: false,
            width: None,
        };
        t.relayout();
        t
    }
}

impl Targets {
    /// Replaces a folder's rows. Returns whether anything changed, so the caller can skip a redraw.
    pub fn set(&mut self, folder: Folder, rows: Vec<Row>) -> bool {
        let slot = folder.slot();
        if self.all[slot] == rows {
            return false;
        }
        self.all[slot] = rows;
        // A row that is gone takes its expansion and cached mapping with it.
        let labels: Vec<&str> = self.all[slot].iter().map(|r| r.label.as_str()).collect();
        self.expanded
            .retain(|(s, label)| *s != slot || labels.contains(&label.as_str()));
        // A closed index has no readable mapping, so an expansion it had while open is closed
        // with it. The cached fields stay, for reopening without another round trip.
        if folder == Folder::Indices {
            let closed: HashSet<&str> = self.all[slot]
                .iter()
                .filter(|row| row.closed)
                .map(|row| row.label.as_str())
                .collect();
            self.expanded
                .retain(|(s, label)| *s != slot || !closed.contains(label.as_str()));
        }
        self.trees
            .retain(|(s, label), _| *s != slot || labels.contains(&label.as_str()));
        self.fields
            .retain(|(s, label), _| *s != slot || labels.contains(&label.as_str()));
        self.failed
            .retain(|(s, label)| *s != slot || labels.contains(&label.as_str()));
        self.expanded_fields
            .retain(|(s, label, _)| *s != slot || labels.contains(&label.as_str()));
        self.refilter();
        true
    }

    /// Every row of a folder as last set, before the filter box narrows what the tree shows.
    pub fn rows(&self, folder: Folder) -> &[Row] {
        &self.all[folder.slot()]
    }

    /// Whether `name` is a closed index. Its document APIs answer 400 until it is reopened, so
    /// the row has no Data Browser.
    pub fn is_closed_index(&self, name: &str) -> bool {
        self.all[Folder::Indices.slot()]
            .iter()
            .any(|row| row.closed && row.label == name)
    }

    /// Gives the console rows a right-click menu and the index rows their expand control.
    pub fn set_menu(&mut self, menu: ConsoleMenu) {
        self.menu = Some(menu);
    }

    /// Tells the tree how wide it is drawn, so rows can drop badges before they crowd the name.
    /// Returns whether the detail level changed, so the caller redraws only then.
    pub fn set_width(&mut self, width: Pixels, rem: Pixels) -> bool {
        let before = self.row_detail(rem);
        self.width = Some(width);
        before != self.row_detail(rem)
    }

    fn row_detail(&self, rem: Pixels) -> RowDetail {
        let rem = f32::from(rem);
        RowDetail::for_width(self.width.filter(|_| rem > 0.0).map(|w| f32::from(w) / rem))
    }

    /// Whether the row menus may offer writes. The console also guards the operation itself, so a
    /// menu that was already open when read-only mode was turned on cannot write.
    pub fn set_writes_allowed(&mut self, allowed: bool) {
        self.writes_allowed = allowed;
    }

    /// Shows or hides the line that says the cluster's first read is running. Returns whether
    /// anything changed.
    pub fn set_loading(&mut self, loading: bool) -> bool {
        if self.loading == loading {
            return false;
        }
        self.loading = loading;
        self.relayout();
        true
    }

    /// Drops every row, e.g. on disconnect.
    pub fn clear(&mut self) {
        self.all = Default::default();
        self.expanded.clear();
        self.trees.clear();
        self.fields.clear();
        self.failed.clear();
        self.expanded_fields.clear();
        self.refilter();
    }

    /// Opens or closes an index, alias or data stream row's disclosure. A row shows its fields
    /// (`fields` is the mapping when it is already known; `None` leaves a loading line until
    /// [`Targets::set_fields`] or [`Targets::set_fields_failed`] reports the outcome). Returns
    /// whether the row is now expanded.
    pub fn toggle_fields_in(
        &mut self,
        folder: Folder,
        label: &str,
        fields: Option<Vec<FieldRow>>,
    ) -> bool {
        if !matches!(
            folder,
            Folder::Indices | Folder::Aliases | Folder::DataStreams
        ) {
            return false;
        }
        let slot = folder.slot();
        let Some(row) = self.all[slot].iter().find(|r| r.label == label) else {
            return false;
        };
        // A closed index has no readable mapping.
        if folder == Folder::Indices && row.closed {
            return false;
        }
        let key = (slot, label.to_string());
        if self.expanded.remove(&key) {
            self.relayout();
            return false;
        }
        // Reopening is how the user retries a failed read.
        self.failed.remove(&key);
        if let Some(fields) = fields {
            self.trees.insert(key.clone(), field_tree(&fields));
        }
        self.expanded.insert(key);
        self.relayout();
        true
    }

    /// Replaces the fields of an expanded row. `None` means the mapping is still missing, which
    /// keeps the loading line. Returns whether the tree changed.
    pub fn set_fields(
        &mut self,
        folder: Folder,
        target: &str,
        fields: Option<Vec<FieldRow>>,
    ) -> bool {
        let key = (folder.slot(), target.to_string());
        if !self.expanded.contains(&key) {
            return false;
        }
        let Some(fields) = fields else { return false };
        let tree = field_tree(&fields);
        let recovered = self.failed.remove(&key);
        if !recovered && self.trees.get(&key) == Some(&tree) {
            return false;
        }
        self.trees.insert(key, tree);
        self.relayout();
        true
    }

    /// Shows that an expanded row's mapping read failed. The error line stays until the row is
    /// collapsed and reopened, which asks again, or a later read succeeds. Returns whether the
    /// tree changed.
    pub fn set_fields_failed(&mut self, folder: Folder, target: &str) -> bool {
        let key = (folder.slot(), target.to_string());
        if !self.expanded.contains(&key) || self.trees.contains_key(&key) {
            return false;
        }
        if !self.failed.insert(key) {
            return false;
        }
        self.relayout();
        true
    }

    /// Opens or closes an object field's children inside an expanded row. Returns whether it is
    /// now open; false when the path does not hold fields.
    pub fn toggle_field(&mut self, label: &str, path: &str) -> bool {
        let Some(slot) = self
            .expanded
            .iter()
            .find(|(_, row)| row == label)
            .map(|(slot, _)| *slot)
        else {
            return false;
        };
        let nodes = self.trees.get(&(slot, label.to_string()));
        if !nodes.is_some_and(|nodes| holds_fields(nodes, path)) {
            return false;
        }
        let key = (slot, label.to_string(), path.to_string());
        let open = if self.expanded_fields.remove(&key) {
            false
        } else {
            self.expanded_fields.insert(key);
            true
        };
        self.relayout();
        open
    }

    /// The rows whose mapping the caller should supply to [`Targets::set_fields`]. The folder
    /// keeps an index in Indices apart from an alias row with the same name in Aliases.
    pub fn expanded_targets(&self) -> Vec<(Folder, String)> {
        self.expanded
            .iter()
            .map(|(slot, label)| (FOLDERS[*slot], label.clone()))
            .collect()
    }

    /// The mapping field shown at `slot`/`i`/`f`, when its row is expanded and loaded.
    fn field_line(&self, slot: usize, i: usize, f: usize) -> Option<&FieldLine> {
        let label = &self.shown[slot].get(i)?.label;
        self.fields.get(&(slot, label.clone()))?.get(f)
    }

    /// Whether rows of this folder expand to show fields.
    fn expandable(slot: usize) -> bool {
        matches!(
            FOLDERS[slot],
            Folder::Indices | Folder::Aliases | Folder::DataStreams
        )
    }

    /// The selected line as the title bar names it: its folder, the row's label, and for a field
    /// line the field's name and type. A folder line has neither name, so selecting `Nodes` reads
    /// as the folder alone.
    pub fn selected_path(&self) -> Option<SelectedPath<'_>> {
        match self.lines.get(self.selected?.row)? {
            Line::Folder(slot) | Line::Closed(slot) => Some((FOLDERS[*slot], None, None)),
            Line::Status => None,
            Line::Item(slot, i) => {
                let row = self.shown[*slot].get(*i)?;
                Some((FOLDERS[*slot], Some(row.label.as_str()), None))
            }
            Line::Field(slot, i, j) => {
                let row = self.shown[*slot].get(*i)?;
                let field = self.field_line(*slot, *i, *j)?;
                Some((
                    FOLDERS[*slot],
                    Some(row.label.as_str()),
                    Some((field.path.as_str(), field.kind)),
                ))
            }
            Line::GroupLabel(slot, i) => {
                let group = self.shown[*slot].get(*i)?.group.as_ref()?;
                Some((FOLDERS[*slot], Some(group.alias.as_str()), None))
            }
            Line::Aliases(slot, i) | Line::Loading(slot, i) | Line::Failed(slot, i) => {
                let row = self.shown[*slot].get(*i)?;
                Some((FOLDERS[*slot], Some(row.label.as_str()), None))
            }
        }
    }

    /// Records that the next confirm comes from a pointer release rather than the keyboard. The
    /// list emits the same event for both, and only a click may be a select-only first click.
    pub fn note_pointer_click(&mut self) {
        self.pointer_click = Some(Instant::now());
    }

    /// Whether this confirm opens the line. Enter always does: the keyboard has no second
    /// gesture. A pointer click only selects the first time; a second click on the same line
    /// within the double-click interval opens it.
    pub fn activation(&mut self, ix: IndexPath) -> bool {
        let now = Instant::now();
        let pointer = self
            .pointer_click
            .take()
            .is_some_and(|at| now.duration_since(at) < POINTER_CONFIRM);
        if !pointer {
            self.last_click = None;
            return true;
        }
        let double = self
            .last_click
            .is_some_and(|(row, at)| row == ix.row && now.duration_since(at) < DOUBLE_CLICK);
        self.last_click = (!double).then_some((ix.row, now));
        double
    }

    /// The count on a folder heading: the total, or the matches out of the total while a filter
    /// is narrowing the tree. The slash keeps the heading from reading as if the folder shrank.
    fn folder_count(&self, slot: usize) -> String {
        let shown = self.shown[slot].len();
        let total = self.all[slot].len();
        if self.query.trim().is_empty() || shown == total {
            total.to_string()
        } else {
            format!("{shown}/{total}")
        }
    }

    /// The line the list should highlight, as the list addresses it. Relayouts move lines, so
    /// the app hands this back to the list after a structural change.
    pub fn selected_index(&self) -> Option<IndexPath> {
        self.selected
    }

    /// The folder and name the shortcuts act on. A field or alias line belongs to the index above
    /// it, and a group label names its alias, so selecting any of them still has a target.
    pub fn selected_name(&self) -> Option<(Folder, String)> {
        match self.lines.get(self.selected?.row)? {
            Line::Item(slot, i)
            | Line::Aliases(slot, i)
            | Line::Loading(slot, i)
            | Line::Failed(slot, i) => {
                Some((FOLDERS[*slot], self.shown[*slot].get(*i)?.label.clone()))
            }
            Line::Field(slot, i, _) => {
                Some((FOLDERS[*slot], self.shown[*slot].get(*i)?.label.clone()))
            }
            Line::GroupLabel(slot, i) => Some((
                FOLDERS[*slot],
                self.shown[*slot].get(*i)?.group.as_ref()?.alias.clone(),
            )),
            Line::Folder(_) | Line::Closed(_) | Line::Status => None,
        }
    }

    /// The full path of the mapping field on line `ix`, which Enter or a double click puts in the
    /// editor. `None` for every other kind of line.
    pub fn field_path(&self, ix: IndexPath) -> Option<String> {
        let Line::Field(slot, i, f) = *self.lines.get(ix.row)? else {
            return None;
        };
        Some(self.field_line(slot, i, f)?.path.clone())
    }

    /// Enter or click: a folder line opens or closes, a row or a group's alias returns its folder
    /// and text.
    pub fn activate(&mut self, ix: IndexPath) -> Option<(Folder, String)> {
        match *self.lines.get(ix.row)? {
            Line::Folder(slot) => {
                self.collapsed[slot] = !self.collapsed[slot];
                self.relayout();
                None
            }
            Line::Closed(_) => {
                self.closed_open = !self.closed_open;
                self.relayout();
                None
            }
            Line::Item(slot, i) => Some((FOLDERS[slot], self.shown[slot].get(i)?.text.clone())),
            Line::GroupLabel(slot, i) => {
                let alias = &self.shown[slot].get(i)?.group.as_ref()?.alias;
                Some((FOLDERS[slot], search_text(alias)))
            }
            Line::Aliases(_, _)
            | Line::Loading(_, _)
            | Line::Failed(_, _)
            | Line::Field(_, _, _)
            | Line::Status => None,
        }
    }

    /// Whether the row at `row` opens or closes its alias run among the rows currently shown. A
    /// filter can remove neighbours, so the edges are read from `shown`, not from the folder.
    fn group_edges(&self, slot: usize, row: usize) -> (bool, bool) {
        let Some(group) = self.shown[slot].get(row).and_then(|row| row.group.as_ref()) else {
            return (false, false);
        };
        let alias = group.alias.as_str();
        let previous = row
            .checked_sub(1)
            .and_then(|previous| self.shown[slot][previous].group.as_ref())
            .map(|group| group.alias.as_str());
        let next = self.shown[slot]
            .get(row + 1)
            .and_then(|row| row.group.as_ref())
            .map(|group| group.alias.as_str());
        (previous != Some(alias), next != Some(alias))
    }

    /// A filter opens folders so matches are not hidden behind a collapsed one.
    fn is_open(&self, slot: usize) -> bool {
        !self.collapsed[slot] || !self.query.trim().is_empty()
    }

    /// Closed indices stay folded until the user opens them, or a filter is searching.
    fn is_closed_open(&self) -> bool {
        self.closed_open || !self.query.trim().is_empty()
    }

    /// What the line at `ix` is, so [`Targets::relayout`] can put the selection back on it.
    fn anchor(&self, ix: IndexPath) -> Option<Anchor> {
        match *self.lines.get(ix.row)? {
            Line::Folder(slot) => Some(Anchor::Folder(slot)),
            Line::Closed(slot) => Some(Anchor::Closed(slot)),
            Line::Status => None,
            Line::Item(slot, i) => Some(Anchor::Item(slot, self.shown[slot].get(i)?.label.clone())),
            Line::Aliases(slot, i) => Some(Anchor::Aliases(
                slot,
                self.shown[slot].get(i)?.label.clone(),
            )),
            Line::Loading(slot, i) => Some(Anchor::Loading(
                slot,
                self.shown[slot].get(i)?.label.clone(),
            )),
            Line::Failed(slot, i) => {
                Some(Anchor::Failed(slot, self.shown[slot].get(i)?.label.clone()))
            }
            Line::GroupLabel(slot, i) => Some(Anchor::GroupLabel(
                slot,
                self.shown[slot].get(i)?.group.as_ref()?.alias.clone(),
            )),
            Line::Field(slot, i, f) => {
                let row = self.shown[slot].get(i)?;
                let field = self.fields.get(&(slot, row.label.clone()))?.get(f)?;
                Some(Anchor::Field(slot, row.label.clone(), field.path.clone()))
            }
        }
    }

    /// The line `anchor` moved to, or `None` when the row, field or folder it names is gone.
    fn locate(&self, anchor: &Anchor) -> Option<IndexPath> {
        self.lines
            .iter()
            .position(|line| match (line, anchor) {
                (Line::Folder(slot), Anchor::Folder(found)) => slot == found,
                (Line::Closed(slot), Anchor::Closed(found)) => slot == found,
                (Line::Item(slot, i), Anchor::Item(found, label))
                | (Line::Aliases(slot, i), Anchor::Aliases(found, label))
                | (Line::Loading(slot, i), Anchor::Loading(found, label))
                | (Line::Failed(slot, i), Anchor::Failed(found, label)) => {
                    slot == found
                        && self.shown[*slot]
                            .get(*i)
                            .is_some_and(|row| row.label.as_str() == label.as_str())
                }
                (Line::GroupLabel(slot, i), Anchor::GroupLabel(found, alias)) => {
                    slot == found
                        && self.shown[*slot]
                            .get(*i)
                            .and_then(|row| row.group.as_ref())
                            .is_some_and(|group| group.alias.as_str() == alias.as_str())
                }
                (Line::Field(slot, i, f), Anchor::Field(found, label, path)) => {
                    slot == found
                        && self.shown[*slot]
                            .get(*i)
                            .is_some_and(|row| row.label.as_str() == label.as_str())
                        && self
                            .fields
                            .get(&(*slot, label.clone()))
                            .and_then(|fields| fields.get(*f))
                            .is_some_and(|line| line.path.as_str() == path.as_str())
                }
                _ => false,
            })
            .map(IndexPath::new)
    }

    fn refilter(&mut self) {
        self.shown = self.all.clone().map(|rows| {
            let mut rows = matching(rows, &self.query);
            // Closed rows go after the open ones (stable, so each part keeps its order). The
            // `CLOSED` header is emitted once, in front of the first closed row; without this
            // a closed index between open ones would repeat it.
            rows.sort_by_key(|row| row.closed);
            rows
        });
        self.relayout();
    }

    fn relayout(&mut self) {
        // The selection belongs to a row, field or folder, not to the position it had. Read its
        // anchor before the lines move, then follow it through the new layout.
        let anchor = self.selected.and_then(|ix| self.anchor(ix));
        self.lines.clear();
        // Re-flatten the open part of every expanded mapping; rows without a tree keep loading.
        let keys: Vec<(usize, String)> = self.expanded.iter().cloned().collect();
        for key in keys {
            match self.trees.get(&key) {
                Some(nodes) => {
                    let mut fields = Vec::new();
                    flatten_fields(nodes, &key, &self.expanded_fields, 0, &mut fields);
                    self.fields.insert(key, fields);
                }
                None => {
                    self.fields.remove(&key);
                }
            }
        }
        for (slot, folder) in FOLDERS.iter().enumerate() {
            let rows = self.shown[slot].len();
            // Other empty folders are noise; the tree only lists what exists. A filter hides all of them.
            if rows == 0 && !(folder.always_shown() && self.query.trim().is_empty()) {
                continue;
            }
            self.lines.push(Line::Folder(slot));
            if !self.is_open(slot) {
                continue;
            }
            let mut closed_header = false;
            for row in 0..rows {
                if self.shown[slot][row].closed {
                    if !closed_header {
                        closed_header = true;
                        self.lines.push(Line::Closed(slot));
                    }
                    if !self.is_closed_open() {
                        continue;
                    }
                }
                self.lines.push(Line::Item(slot, row));
                if !self.shown[slot][row].aliases.is_empty() {
                    self.lines.push(Line::Aliases(slot, row));
                }
                if self.group_edges(slot, row).1 {
                    self.lines.push(Line::GroupLabel(slot, row));
                }
                if !Self::expandable(slot) {
                    continue;
                }
                let Some(label) = self.shown[slot].get(row).map(|r| r.label.clone()) else {
                    continue;
                };
                if !self.expanded.contains(&(slot, label.clone())) {
                    continue;
                }
                match self
                    .fields
                    .get(&(slot, label.clone()))
                    .map(|fields| fields.len())
                {
                    Some(count) => self
                        .lines
                        .extend((0..count).map(|f| Line::Field(slot, row, f))),
                    None if self.failed.contains(&(slot, label.clone())) => {
                        self.lines.push(Line::Failed(slot, row))
                    }
                    None => self.lines.push(Line::Loading(slot, row)),
                }
            }
        }
        if self.loading {
            self.lines.push(Line::Status);
        }
        // A row that was loading has turned into its fields; the row itself is still there.
        self.selected = anchor.and_then(|anchor| {
            let fallback = match &anchor {
                Anchor::Loading(slot, label) | Anchor::Failed(slot, label) => {
                    Some(Anchor::Item(*slot, label.clone()))
                }
                _ => None,
            };
            self.locate(&anchor)
                .or_else(|| fallback.and_then(|anchor| self.locate(&anchor)))
        });
    }
}

/// Case-insensitive substring match on the label or one of its aliases; an empty query keeps
/// everything.
fn matching(rows: Vec<Row>, query: &str) -> Vec<Row> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return rows;
    }
    rows.into_iter()
        .filter(|row| {
            row.label.to_lowercase().contains(&q)
                || row
                    .aliases
                    .iter()
                    .any(|alias| alias.to_lowercase().contains(&q))
                || row
                    .group
                    .as_ref()
                    .is_some_and(|group| group.alias.to_lowercase().contains(&q))
        })
        .collect()
}

/// A menu item handler that runs `op` on `name` through the console that owns the tree.
fn op_handler(
    menu: ConsoleMenu,
    op: ConsoleOp,
    name: String,
) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    move |_, window, cx| menu(op.clone(), name.clone(), window, cx)
}

/// The row state a right-click menu depends on, so the builder takes one value instead of six.
struct TargetMenuRow {
    folder: Folder,
    label: String,
    closed: bool,
    expanded: bool,
    aliases: Vec<String>,
    writes_allowed: bool,
}

/// The right-click menu of an index or alias row: open it, show its mapping, and, for an index,
/// manage its aliases and open/closed state. Writes are disabled in read-only mode; the console
/// checks again when the operation runs.
fn target_menu(
    popup: PopupMenu,
    row: TargetMenuRow,
    menu: ConsoleMenu,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let TargetMenuRow {
        folder,
        label,
        closed,
        expanded,
        aliases,
        writes_allowed,
    } = row;
    let mut popup = popup;
    // A closed index cannot back a Data Browser: its document APIs answer 400 until it is
    // reopened. Offer the request in the REST console instead.
    if folder != Folder::Indices || !closed {
        popup = popup.item(
            PopupMenuItem::new(t!("app.targets.open_data_browser"))
                .icon(IconName::Table2)
                .action(Box::new(OpenInDataBrowser))
                .on_click(op_handler(
                    menu.clone(),
                    ConsoleOp::OpenBrowser,
                    label.clone(),
                )),
        );
    }
    let mut popup = popup.item(
        PopupMenuItem::new(t!("app.targets.open_rest_console"))
            .icon(IconName::SquareTerminal)
            .action(Box::new(OpenInRestConsole))
            .on_click(op_handler(
                menu.clone(),
                ConsoleOp::OpenConsole,
                label.clone(),
            )),
    );
    // A closed index has no readable mapping, so the row does not offer to show one.
    if folder == Folder::Aliases || folder == Folder::DataStreams || !closed {
        popup = popup.separator().item(
            PopupMenuItem::new(if expanded {
                t!("app.targets.hide_mapping")
            } else {
                t!("app.targets.show_mapping")
            })
            .icon(if expanded {
                IconName::EyeOff
            } else {
                IconName::Eye
            })
            .on_click(op_handler(
                menu.clone(),
                ConsoleOp::ToggleFields(folder),
                label.clone(),
            )),
        );
    }
    // A data stream row stops at the read-only commands: aliases and open/close are index
    // operations, and the settings request is an index endpoint.
    if folder == Folder::DataStreams {
        return popup;
    }
    if folder == Folder::Indices {
        popup = popup.item(
            PopupMenuItem::new(t!("app.targets.show_settings"))
                .icon(IconName::Settings)
                .on_click(op_handler(
                    menu.clone(),
                    ConsoleOp::ShowSettings,
                    label.clone(),
                )),
        );
        // A closed index has no shards in recovery to show.
        if !closed {
            popup = popup.item(
                PopupMenuItem::new(t!("app.targets.show_recovery"))
                    .icon(IconName::Eye)
                    .on_click(op_handler(
                        menu.clone(),
                        ConsoleOp::ShowRecovery,
                        label.clone(),
                    )),
            );
        }
    }
    if folder == Folder::Aliases {
        return popup.separator().item(
            PopupMenuItem::new(t!("app.targets.remove_alias_ellipsis"))
                .icon(IconName::Unlink)
                .danger()
                .disabled(!writes_allowed)
                .on_click(op_handler(menu, ConsoleOp::RemoveAliasEverywhere, label)),
        );
    }
    popup = popup.separator().item(
        PopupMenuItem::new(t!("app.targets.add_alias"))
            .icon(IconName::Plus)
            .disabled(!writes_allowed)
            .on_click(op_handler(menu.clone(), ConsoleOp::AddAlias, label.clone())),
    );
    if aliases.is_empty() || !writes_allowed {
        popup = popup.item(PopupMenuItem::new(t!("app.targets.remove_alias")).disabled(true));
    } else {
        let (index, remove) = (label.clone(), menu.clone());
        popup = popup.submenu(
            t!("app.targets.remove_alias"),
            window,
            cx,
            move |sub, _, _| {
                aliases.clone().into_iter().fold(sub, |sub, alias| {
                    let (remove, index) = (remove.clone(), index.clone());
                    let name = alias.clone();
                    sub.item(PopupMenuItem::new(alias).on_click(move |_, window, cx| {
                        remove(
                            ConsoleOp::RemoveAlias(name.clone()),
                            index.clone(),
                            window,
                            cx,
                        );
                    }))
                })
            },
        );
    }
    popup = popup.separator();
    let popup = if closed {
        popup.item(
            PopupMenuItem::new(t!("app.targets.open_index"))
                .icon(IconName::LockOpen)
                .disabled(!writes_allowed)
                .on_click(op_handler(
                    menu.clone(),
                    ConsoleOp::OpenIndex,
                    label.clone(),
                )),
        )
    } else {
        popup.item(
            PopupMenuItem::new(t!("app.targets.close_index"))
                .icon(IconName::Lock)
                .danger()
                .disabled(!writes_allowed)
                .on_click(op_handler(
                    menu.clone(),
                    ConsoleOp::CloseIndex,
                    label.clone(),
                )),
        )
    };
    popup.item(
        PopupMenuItem::new(t!("app.targets.delete_index"))
            .icon(IconName::Trash)
            .danger()
            .disabled(!writes_allowed)
            .on_click(op_handler(menu, ConsoleOp::DeleteIndex, label)),
    )
}

/// The right-click menu of the Indices heading: the one place an index can be created from.
fn indices_heading_menu(popup: PopupMenu, writes_allowed: bool, menu: ConsoleMenu) -> PopupMenu {
    popup
        .item(
            PopupMenuItem::new(t!("app.targets.create_index"))
                .icon(IconName::Plus)
                .disabled(!writes_allowed)
                .on_click(op_handler(
                    menu.clone(),
                    ConsoleOp::CreateIndex,
                    String::new(),
                )),
        )
        .separator()
        .item(
            PopupMenuItem::new(t!("app.targets.show_recovery_all"))
                .icon(IconName::Eye)
                .on_click(op_handler(menu, ConsoleOp::ShowRecovery, String::new())),
        )
}

impl ListDelegate for Targets {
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

    fn sections_count(&self, _: &App) -> usize {
        1
    }

    fn items_count(&self, _: usize, _: &App) -> usize {
        self.lines.len()
    }

    /// The list has no lines only while a filter matches nothing (Consoles keeps the tree
    /// non-empty otherwise), so say that instead of leaving a bare icon with no explanation.
    fn render_empty(
        &mut self,
        _: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> impl IntoElement {
        let (title, detail) = if self.query.trim().is_empty() {
            (
                t!("app.targets.nothing_here").to_string(),
                t!("app.targets.cluster_listed_nothing").to_string(),
            )
        } else {
            (
                t!("app.targets.no_matches_for", query = self.query.trim()).to_string(),
                t!("app.targets.clear_filter").to_string(),
            )
        };
        let theme = cx.theme();
        div()
            .id("tree-empty")
            .test_support()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_2()
            .px_4()
            .child(
                Icon::new(IconName::Search)
                    .size_8()
                    .text_color(theme.muted_foreground.opacity(0.6)),
            )
            .child(
                div()
                    .text_sm()
                    .text_center()
                    .text_color(theme.foreground)
                    .child(title),
            )
            .child(
                div()
                    .text_xs()
                    .text_center()
                    .text_color(theme.muted_foreground)
                    .child(detail),
            )
    }

    fn render_item(
        &mut self,
        ix: IndexPath,
        window: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> Option<Self::Item> {
        let detail = self.row_detail(window.rem_size());
        let theme = cx.theme();
        let (muted, radius) = (theme.muted_foreground, theme.radius);
        let (glyph, arrow) = (
            theme.foreground.opacity(ICON_STRENGTH),
            theme.foreground.opacity(CHEVRON_STRENGTH),
        );
        let divider = theme.foreground.opacity(0.07);
        // The connector under a run stays quieter than a border: it is a relationship, not a
        // surface.
        let rule = muted.opacity(0.3);
        let mono = theme.mono_font_family.clone();
        let line = *self.lines.get(ix.row)?;
        // The kit paints hover and selection on the item, from the list tokens the appearance
        // setup points at the island surfaces. Painting a second fill here would double the tint.
        let row = move || {
            div()
                .w_full()
                .h(rems(1.75))
                .pl_2()
                // The list's scrollbar overlays the right edge; keep the row's text clear of it.
                .pr_4()
                .rounded(radius)
                .flex()
                .items_center()
                .gap_1p5()
                .min_w_0()
        };
        let item = |id: (&'static str, usize)| ListItem::new(id).p_0().rounded(radius).text_sm();
        Some(match line {
            Line::Folder(slot) => {
                let open = self.is_open(slot);
                let empty = self.shown[slot].is_empty();
                // An empty group keeps the chevron's width so titles line up.
                let chevron = div()
                    .size_4()
                    .flex_none()
                    .children((!empty).then(|| chevron_icon(open).text_color(arrow)));
                // A group heading, not a directory: Elasticsearch objects are not files, and a
                // folder icon in front of `Indices` made the tree read as a file explorer. The
                // label is small, upper case and dark, so the group is easy to find without
                // competing with the rows under it.
                let heading = row()
                    .relative()
                    // A hairline between one group and the one above it. Every row of the
                    // list has to keep one height, so the gap cannot be extra padding.
                    .children((ix.row > 0).then(|| {
                        div()
                            .absolute()
                            .top_0()
                            .left_2()
                            .right_2()
                            .h(px(1.))
                            .bg(divider)
                    }))
                    .child(chevron)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child(FOLDERS[slot].title().to_uppercase()),
                    )
                    .children((!empty).then(|| {
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(self.folder_count(slot))
                    }));
                // Only the Indices heading creates anything: a button for finding it and the same
                // command in the right-click menu.
                let heading = match (&self.menu, FOLDERS[slot]) {
                    (Some(menu), Folder::Indices) => {
                        let writes_allowed = self.writes_allowed;
                        let (button_menu, menu) = (menu.clone(), menu.clone());
                        let create = div()
                            .id(("tree-create-index", slot))
                            .test_support()
                            .role(Role::Button)
                            .aria_label(t!("app.targets.create_index").to_string())
                            .flex_none()
                            .size_4()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(radius)
                            .child(tree_icon(IconName::Plus).text_color(muted));
                        let create = if writes_allowed {
                            create
                                .cursor_pointer()
                                .hover(|hover| hover.bg(muted.opacity(0.15)))
                                .tooltip(move |window, cx| {
                                    Tooltip::new(SharedString::from(
                                        t!("app.targets.create_index").to_string(),
                                    ))
                                    .build(window, cx)
                                })
                                .on_click(move |_, window, cx| {
                                    // The button is its own control: the heading under it
                                    // would otherwise fold the group.
                                    cx.stop_propagation();
                                    button_menu(ConsoleOp::CreateIndex, String::new(), window, cx);
                                })
                        } else {
                            create.opacity(0.4)
                        };
                        heading
                            .child(create)
                            .id(("tree-folder-row", slot))
                            .test_support()
                            .context_menu(move |popup, _, _| {
                                indices_heading_menu(popup, writes_allowed, menu.clone())
                            })
                            .occlude(true)
                            .into_any_element()
                    }
                    _ => heading.into_any_element(),
                };
                item(("tree-folder", slot)).child(heading)
            }
            Line::Closed(slot) => {
                let open = self.is_closed_open();
                let count = self.shown[slot].iter().filter(|row| row.closed).count();
                item(("tree-closed", slot)).child(
                    row()
                        .pl_6()
                        .child(chevron_icon(open).text_color(arrow))
                        .child(tree_icon(IconName::EyeOff).text_color(muted))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(11.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(muted)
                                .child(t!("app.targets.closed")),
                        )
                        .child(div().text_xs().text_color(muted).child(count.to_string())),
                )
            }
            Line::Item(slot, i) => {
                let (label, text, closed, size, health, docs, group, mut aliases) = {
                    let r = self.shown[slot].get(i)?;
                    (
                        r.label.clone(),
                        r.text.clone(),
                        r.closed,
                        r.size,
                        r.health,
                        r.docs,
                        r.group.clone(),
                        r.aliases.clone(),
                    )
                };
                // A shared alias is drawn as the group's label rather than as a chip, but it is
                // still bound to the index and removable from this row.
                if let Some(group) = &group {
                    aliases.push(group.alias.clone());
                    aliases.sort();
                }
                let id = row_id(&format!("{slot}/{label}"));
                let (group_first, _) = self.group_edges(slot, i);
                // A closed index has no readable mapping, so it does not offer to expand.
                let expandable = Self::expandable(slot) && !closed;
                let open = self.expanded.contains(&(slot, label.clone()));
                let writes_allowed = self.writes_allowed;
                let toggle = self.menu.clone();
                let owner = cx.entity();
                let chevron = div()
                    .size_4()
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .children(expandable.then(|| {
                        let (menu, name, open, folder) =
                            (toggle, label.clone(), open, FOLDERS[slot]);
                        let owner = owner.clone();
                        div()
                            .id(("tree-expand", id as usize))
                            .test_support()
                            .role(Role::Button)
                            .aria_label(if open {
                                t!("app.targets.hide_fields", name = name).to_string()
                            } else {
                                t!("app.targets.show_fields", name = name).to_string()
                            })
                            .size_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(radius)
                            .cursor_pointer()
                            .hover(|hover| hover.bg(muted.opacity(0.15)))
                            .on_click(move |_, window, cx| {
                                // The chevron is its own control: a click here must not count as
                                // a click on the row, or two quick expands would open the index.
                                // It still selects the row, the way a tree's disclosure does.
                                cx.stop_propagation();
                                owner.update(cx, |list, cx| {
                                    list.set_selected_index(Some(ix), window, cx);
                                    cx.notify();
                                });
                                if let Some(menu) = &menu {
                                    menu(ConsoleOp::ToggleFields(folder), name.clone(), window, cx);
                                }
                            })
                            .child(chevron_icon(open).text_color(arrow))
                    }));
                let inner = row()
                    .relative()
                    // A hairline above the first row of a run marks where its shared alias
                    // starts; the label under the last row names the alias.
                    .children((group.is_some() && group_first).then(|| {
                        div()
                            .absolute()
                            .top_0()
                            // From the chevron column to the row's right inset: as wide as the
                            // content it separates, without running to the panel edges.
                            .left_6()
                            .right_2()
                            .h(px(1.))
                            .bg(divider)
                    }))
                    // The chevron column keeps every row's icon in one line whether or not the
                    // row can expand.
                    .pl_6()
                    .child(chevron)
                    .child(
                        tree_icon(if closed {
                            IconName::EyeOff
                        } else {
                            FOLDERS[slot].icon()
                        })
                        .text_color(if closed { muted } else { glyph }),
                    )
                    // Health is a dot rather than a word: the colour is the glance value and the
                    // tooltip has the name. It sits next to the name because the name stretches
                    // to fill the row, which would leave a trailing dot far from what it describes.
                    .children(
                        health.map(|status| {
                            health_dot(status, health_color(status, theme), id as usize)
                        }),
                    )
                    .child({
                        // The tail is what tells `…-000001` from `…-000002`, so a name that does
                        // not fit loses its middle: the head is cut with an ellipsis and the
                        // tail stays whole. The whole name is also one hover away.
                        let tip = name_tooltip(&label, detail, docs, size);
                        let (head, tail) = split_name(&label);
                        div()
                            .id(("tree-name", id as usize))
                            .flex_1()
                            // A floor, so a crowded row still names its index.
                            .min_w(rems(NAME_MIN_WIDTH))
                            .flex()
                            .overflow_hidden()
                            .when(closed, |d| d.text_color(muted))
                            .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .child(SharedString::from(head.to_string())),
                            )
                            .children((!tail.is_empty()).then(|| {
                                div()
                                    .flex_none()
                                    .whitespace_nowrap()
                                    .child(SharedString::from(tail.to_string()))
                            }))
                    })
                    // The document count sits beside the size in the same mono badge treatment,
                    // so the two readings line up down a column.
                    .children(docs.filter(|_| detail.shows_docs()).map(|count| {
                        let tip = SharedString::from(
                            t!("app.targets.documents", count = count).to_string(),
                        );
                        div()
                            .id(("tree-docs", id as usize))
                            .flex_none()
                            .px_1()
                            .rounded(radius)
                            .bg(muted.opacity(0.12))
                            .text_xs()
                            .font_family(mono.clone())
                            .text_color(muted)
                            .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                            .child(format_count(count))
                    }))
                    .children(size.filter(|_| detail.shows_size()).map(|bytes| {
                        div()
                            .flex_none()
                            .px_1()
                            .rounded(radius)
                            .bg(muted.opacity(0.12))
                            .text_xs()
                            .font_family(mono.clone())
                            .text_color(muted)
                            .child(format_size(bytes))
                    }));
                let entry = item(("tree-item", id as usize));
                match (&self.menu, FOLDERS[slot]) {
                    (Some(menu), Folder::Indices | Folder::Aliases | Folder::DataStreams) => {
                        let (menu, folder) = (menu.clone(), FOLDERS[slot]);
                        entry.child(
                            inner
                                .id(("tree-target", id as usize))
                                .test_support()
                                .context_menu(move |popup, window, cx| {
                                    target_menu(
                                        popup,
                                        TargetMenuRow {
                                            folder,
                                            label: label.clone(),
                                            closed,
                                            expanded: open,
                                            aliases: aliases.clone(),
                                            writes_allowed,
                                        },
                                        menu.clone(),
                                        window,
                                        cx,
                                    )
                                })
                                .occlude(true),
                        )
                    }
                    (Some(menu), Folder::Templates) => {
                        let menu = menu.clone();
                        entry.child(
                            inner
                                .id(("tree-template", id as usize))
                                .test_support()
                                .context_menu(move |popup, _, _| {
                                    popup.item(
                                        PopupMenuItem::new(t!("app.targets.show_template"))
                                            .icon(IconName::Eye)
                                            .on_click(op_handler(
                                                menu.clone(),
                                                ConsoleOp::ShowTemplate,
                                                text.clone(),
                                            )),
                                    )
                                })
                                .occlude(true),
                        )
                    }
                    (Some(menu), Folder::Tasks) => {
                        let menu = menu.clone();
                        entry.child(
                            inner
                                .id(("tree-task", id as usize))
                                .test_support()
                                .context_menu(move |popup, _, _| {
                                    popup
                                        .item(
                                            PopupMenuItem::new(t!("app.targets.show_task"))
                                                .icon(IconName::Eye)
                                                .on_click(op_handler(
                                                    menu.clone(),
                                                    ConsoleOp::ShowTask,
                                                    text.clone(),
                                                )),
                                        )
                                        .separator()
                                        .item(
                                            PopupMenuItem::new(t!("app.targets.cancel_task"))
                                                .icon(IconName::Trash)
                                                .danger()
                                                .disabled(!writes_allowed)
                                                .on_click(op_handler(
                                                    menu.clone(),
                                                    ConsoleOp::CancelTask,
                                                    text.clone(),
                                                )),
                                        )
                                })
                                .occlude(true),
                        )
                    }
                    (Some(menu), Folder::Consoles) if label != es_client::saved::AUTO_CONSOLE => {
                        let menu = menu.clone();
                        entry.child(
                            inner
                                .id(("tree-console", id as usize))
                                .context_menu(move |popup, _, _| {
                                    let (rename, delete) = (menu.clone(), menu.clone());
                                    let (rename_name, delete_name) = (label.clone(), label.clone());
                                    popup
                                        .item(
                                            PopupMenuItem::new(t!("app.targets.rename")).on_click(
                                                move |_, window, cx| {
                                                    rename(
                                                        ConsoleOp::Rename,
                                                        rename_name.clone(),
                                                        window,
                                                        cx,
                                                    )
                                                },
                                            ),
                                        )
                                        .item(
                                            PopupMenuItem::new(t!("app.action.delete"))
                                                .danger()
                                                .on_click(move |_, window, cx| {
                                                    delete(
                                                        ConsoleOp::Delete,
                                                        delete_name.clone(),
                                                        window,
                                                        cx,
                                                    )
                                                }),
                                        )
                                })
                                .occlude(true),
                        )
                    }
                    _ => entry.child(inner),
                }
            }
            Line::Aliases(slot, i) => {
                let r = self.shown[slot].get(i)?;
                let id = row_id(&format!("{slot}/{}", r.label)) as usize;
                item(("tree-alias-line", id)).child(alias_line(AliasLine {
                    id,
                    index: &r.label,
                    aliases: &r.aliases,
                    radius,
                    glyph,
                    muted,
                    menu: self.menu.clone(),
                    writes_allowed: self.writes_allowed,
                }))
            }
            Line::Status => item(("tree-status", 0)).disabled(true).child(
                div()
                    .id("tree-status")
                    .test_support()
                    .aria_label(t!("app.status.loading").to_string())
                    .w_full()
                    // Every line of the list has one height.
                    .h(rems(1.75))
                    .pl_6()
                    .pr_4()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .text_xs()
                    .text_color(muted)
                    .child(Spinner::new().xsmall().color(muted))
                    .child(t!("app.status.loading")),
            ),
            Line::GroupLabel(slot, i) => {
                let (alias, members) = {
                    let group = self.shown[slot].get(i)?.group.as_ref()?;
                    (group.alias.clone(), group.members.clone())
                };
                let id = row_id(&format!("{slot}/group/{alias}")) as usize;
                let tip = SharedString::from(
                    t!(
                        "app.targets.alias_group_tooltip",
                        alias = alias,
                        members = members.join("\n")
                    )
                    .to_string(),
                );
                item(("tree-group-label", id)).child(
                    div()
                        .relative()
                        .w_full()
                        .h(rems(1.75))
                        // The chevron column, then the icon column the index rows use, so the
                        // label and the alias chips under the run share one left edge.
                        .pl_6()
                        .pr_4()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .min_w_0()
                        .overflow_hidden()
                        .child(div().size_4().flex_none())
                        .child(group_label_rule(rule))
                        .child(tree_icon(IconName::Link2).text_color(muted))
                        .child(
                            div()
                                .id(("tree-group-name", id))
                                .test_support()
                                .aria_label(
                                    t!(
                                        "app.targets.alias_members",
                                        alias = alias,
                                        members = members.join(", ")
                                    )
                                    .to_string(),
                                )
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_xs()
                                .text_color(muted)
                                .tooltip(move |window, cx| {
                                    Tooltip::new(tip.clone()).build(window, cx)
                                })
                                .child(SharedString::from(alias)),
                        ),
                )
            }
            Line::Loading(slot, i) => {
                let label = self.shown[slot].get(i)?.label.clone();
                item(("tree-loading", row_id(&format!("{slot}/{label}")) as usize)).child(
                    div()
                        .relative()
                        .w_full()
                        // The list measures one row and gives every item that height, so every
                        // kind of row has to be the same height or the slots drift apart.
                        .h(rems(1.75))
                        .pl_16()
                        .pr_4()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .text_xs()
                        .text_color(muted)
                        .child(t!("app.targets.loading_fields")),
                )
            }
            Line::Failed(slot, i) => {
                let label = self.shown[slot].get(i)?.label.clone();
                let id = row_id(&format!("{slot}/{label}")) as usize;
                let tip =
                    SharedString::from(t!("app.targets.mapping_failed", label = label).to_string());
                item(("tree-failed", id)).child(
                    div()
                        .id(("tree-failed-note", id))
                        .relative()
                        .w_full()
                        // The list measures one row and gives every item that height, so every
                        // kind of row has to be the same height or the slots drift apart.
                        .h(rems(1.75))
                        .pl_16()
                        .pr_4()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .text_xs()
                        .text_color(muted)
                        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                        .child(tree_icon(IconName::CircleAlert).text_color(theme.danger))
                        .child(t!("app.targets.could_not_load_fields")),
                )
            }
            Line::Field(slot, i, f) => {
                let label = self.shown[slot].get(i)?.label.clone();
                let field = self.field_line(slot, i, f)?.clone();
                let list = cx.entity();
                let mut chevron = div().size_4().flex_none().flex().items_center();
                if field.expandable {
                    let (list, row, path, open) =
                        (list, label.clone(), field.path.clone(), field.open);
                    chevron = chevron.justify_center().child(
                        div()
                            .id(("tree-field-expand", row_id(&path) as usize))
                            .test_support()
                            .role(Role::Button)
                            .aria_label(if open {
                                t!("app.targets.hide_fields", path = path).to_string()
                            } else {
                                t!("app.targets.show_fields", path = path).to_string()
                            })
                            .size_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(radius)
                            .cursor_pointer()
                            .hover(|hover| hover.bg(muted.opacity(0.15)))
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                list.update(cx, |list, cx| {
                                    // A disclosure click selects its field line as well, so the
                                    // title bar names the depth the user is working at.
                                    list.set_selected_index(Some(ix), window, cx);
                                    list.delegate_mut().toggle_field(&row, &path);
                                    // The click toggled a row that may be selected; keep the
                                    // list's highlight on the line the delegate still names.
                                    let selected = list.delegate().selected_index();
                                    list.set_selected_index(selected, window, cx);
                                    cx.notify();
                                });
                            })
                            .child(chevron_icon(open).text_color(arrow)),
                    );
                }
                item((
                    "tree-field",
                    row_id(&format!("{slot}/{label}/{}", field.path)) as usize,
                ))
                .child(
                    div()
                        .relative()
                        .w_full()
                        .h(rems(1.75))
                        // Each level of an object steps right by the chevron's width.
                        .pl(rems(4.0 + field.depth as f32))
                        .pr_4()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .min_w_0()
                        // A hairline per enclosing object, under that object's chevron, so rows at
                        // the same level line up across a long mapping. An open container also
                        // draws its own level, but only from below its chevron: a full-height
                        // line there would strike the expand icon. The list item pads 4px above
                        // and below, so the other segments reach past that padding to meet their
                        // neighbours instead of leaving a gap at every row boundary.
                        .children((0..field.depth + usize::from(field.open)).map(|level| {
                            let top = if level < field.depth {
                                rems(-0.25)
                            } else {
                                rems(1.375)
                            };
                            div()
                                .absolute()
                                .top(top)
                                .bottom(rems(-0.25))
                                .left(rems(4.5 + level as f32))
                                .w(px(1.))
                                .bg(muted.opacity(0.2))
                        }))
                        .child(chevron)
                        .child(tree_icon(field_icon(field.kind)).text_color(glyph))
                        .child({
                            // The full dotted path, since the name is cut at the type column.
                            let tip = SharedString::from(field.path.clone());
                            div()
                                .id((
                                    "tree-field-name",
                                    row_id(&format!("{slot}/{label}/{}", field.path)) as usize,
                                ))
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .font_family(mono.clone())
                                .text_xs()
                                .tooltip(move |window, cx| {
                                    Tooltip::new(tip.clone()).build(window, cx)
                                })
                                .child(SharedString::from(field.name))
                        })
                        .child(
                            div()
                                .flex_none()
                                .font_family(mono)
                                .text_xs()
                                .text_color(muted)
                                .child(SharedString::from(field.ty)),
                        ),
                )
            }
        })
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

#[cfg(test)]
mod tests {
    use super::*;

    fn row(label: &str) -> Row {
        Row {
            label: label.into(),
            text: format!("GET {label}"),
            ..Default::default()
        }
    }

    #[test]
    fn the_alias_tooltip_lists_every_alias_on_its_own_line() {
        let aliases = ["logs".to_string(), "logs-write".to_string()];
        assert_eq!(alias_tooltip(&aliases), "Aliases\nlogs\nlogs-write");
        assert_eq!(alias_tooltip(&aliases[..1]), "Aliases\nlogs");
    }

    /// The dot names the status with the localized word; the English locale reads the same as
    /// the value the cluster reports.
    #[test]
    fn a_narrow_tree_drops_the_size_badge_before_the_document_count() {
        let cases = [
            (None, RowDetail::Full),
            (Some(30.0), RowDetail::Full),
            (Some(SIZE_BADGE_MIN_WIDTH), RowDetail::Full),
            (Some(SIZE_BADGE_MIN_WIDTH - 0.1), RowDetail::NoSize),
            (Some(DOCS_BADGE_MIN_WIDTH), RowDetail::NoSize),
            (Some(DOCS_BADGE_MIN_WIDTH - 0.1), RowDetail::DotOnly),
            (Some(14.0), RowDetail::DotOnly),
        ];
        for (width, want) in cases {
            assert_eq!(RowDetail::for_width(width), want, "width {width:?}");
        }
    }

    #[test]
    fn dropped_badges_move_into_the_name_tooltip() {
        let full = name_tooltip("logs", RowDetail::Full, Some(33), Some(2048));
        assert_eq!(full.as_ref(), "logs");
        let no_size = name_tooltip("logs", RowDetail::NoSize, Some(33), Some(2048));
        assert_eq!(no_size.as_ref(), "logs\n2.00KB");
        let dot = name_tooltip("logs", RowDetail::DotOnly, Some(33), Some(2048));
        assert!(
            dot.starts_with("logs\n") && dot.ends_with("\n2.00KB"),
            "{dot}"
        );
        assert_eq!(dot.lines().count(), 3);
    }

    #[test]
    fn set_width_reports_only_a_change_of_detail() {
        let (rem, mut t) = (px(16.), Targets::default());
        assert!(t.set_width(rem * 14.0, rem), "full -> dot only");
        assert!(!t.set_width(rem * 15.0, rem), "still dot only");
        assert!(t.set_width(rem * 20.0, rem), "dot only -> no size");
        assert!(t.set_width(rem * 25.0, rem), "no size -> full");
    }

    #[test]
    fn health_dots_use_the_localized_status_words() {
        assert_eq!(health_text(HealthStatus::Green), "green");
        assert_eq!(health_text(HealthStatus::Yellow), "yellow");
        assert_eq!(health_text(HealthStatus::Red), "red");
        assert_eq!(health_text(HealthStatus::Unknown), "unknown");
    }

    /// The aliases take a line of their own right under their index, ahead of its fields, and an
    /// index without any gets none.
    #[test]
    fn aliases_sit_on_a_line_under_their_index() {
        let mut t = Targets::default();
        let bound = Row {
            aliases: vec!["logs".into()],
            ..row("logs-1")
        };
        t.set(Folder::Indices, vec![bound, row("plain")]);
        assert_eq!(
            t.lines,
            [
                Line::Folder(0),
                Line::Folder(1),
                Line::Item(1, 0),
                Line::Aliases(1, 0),
                Line::Item(1, 1),
            ]
        );
        t.toggle_fields_in(Folder::Indices, "logs-1", None);
        assert_eq!(t.lines[3..5], [Line::Aliases(1, 0), Line::Loading(1, 0)]);
        // The line belongs to its index: selecting it names the index, and it opens nothing.
        t.selected = Some(at(3));
        assert_eq!(
            t.selected_path(),
            Some((Folder::Indices, Some("logs-1"), None))
        );
        assert_eq!(
            t.selected_name(),
            Some((Folder::Indices, "logs-1".into())),
            "the alias line belongs to its index"
        );
        assert_eq!(t.activate(at(3)), None);
    }

    #[test]
    fn a_new_alias_binding_is_a_change_that_redraws_the_row() {
        let mut t = Targets::default();
        t.set(Folder::Indices, vec![row("logs-1")]);
        let bound = Row {
            aliases: vec!["logs".into()],
            ..row("logs-1")
        };
        assert!(t.set(Folder::Indices, vec![bound.clone()]));
        assert!(!t.set(Folder::Indices, vec![bound]));
    }

    #[test]
    fn a_long_name_keeps_its_last_characters_out_of_the_cut() {
        // Short names stay whole.
        assert_eq!(split_name("logs"), ("logs", ""));
        assert_eq!(
            split_name("12345678901234567890"),
            ("12345678901234567890", "")
        );
        // The three generated indices of one family differ only in the tail.
        for (name, tail) in [
            (".kibana-event-log-7.17.29-000001", "29-000001"),
            (".kibana-event-log-7.17.29-000002", "29-000002"),
        ] {
            let (head, kept) = split_name(name);
            assert_eq!(format!("{head}{kept}"), name);
            assert!(kept.ends_with(tail) && kept.chars().count() == NAME_TAIL);
        }
        // The cut falls on a character boundary.
        let name = "索引".repeat(12);
        let (head, kept) = split_name(&name);
        assert_eq!(format!("{head}{kept}"), name);
        assert_eq!(kept.chars().count(), NAME_TAIL);
    }

    #[test]
    fn sizes_read_in_three_digits_and_the_unit_that_keeps_them_at_one_or_more() {
        for (bytes, shown) in [
            (0, "0B"),
            (512, "512B"),
            (1024, "1.00KB"),
            (80 * 1024, "80.0KB"),
            (12 * 1024, "12.0KB"),
            (1_274_000, "1.21MB"),
            (2_810_000, "2.68MB"),
            (150 * 1024 * 1024, "150MB"),
            // Rounding must not read as four digits: 1023.9KB is 1.00MB.
            (1023 * 1024 + 950, "1.00MB"),
            // No unit above TB: the largest value still prints and does not overflow the loop.
            (u64::MAX, "16777216TB"),
        ] {
            assert_eq!(format_size(bytes), shown, "{bytes} bytes");
        }
    }

    fn at(row: usize) -> IndexPath {
        IndexPath::new(row)
    }

    #[test]
    fn filters_by_case_insensitive_substring() {
        let rows = vec![row("Logs-1"), row("orders"), row(".kibana")];
        assert_eq!(matching(rows.clone(), "log"), [row("Logs-1")]);
        assert_eq!(matching(rows.clone(), "  "), rows);
        assert!(matching(rows, "zzz").is_empty());
    }

    /// A row is found by any alias bound to it, including the alias a run is named after.
    #[test]
    fn a_filter_matches_aliases_as_well_as_the_row_name() {
        let bound = Row {
            aliases: vec!["logs".into()],
            ..row("logs-1")
        };
        let grouped = Row {
            group: Some(Group {
                alias: "events".into(),
                members: vec!["a".into(), "b".into()],
            }),
            ..row("a")
        };
        let rows = vec![bound, grouped, row("metrics")];
        assert_eq!(
            matching(rows.clone(), "logs")
                .iter()
                .map(|r| &r.label)
                .collect::<Vec<_>>(),
            ["logs-1"]
        );
        assert_eq!(
            matching(rows.clone(), "EVENT")
                .iter()
                .map(|r| &r.label)
                .collect::<Vec<_>>(),
            ["a"]
        );
        assert!(matching(rows, "nothing").is_empty());
    }

    #[test]
    fn only_folders_with_rows_show_and_only_the_indices_start_open() {
        let mut t = Targets::default();
        // Only the user's own bucket is listed while empty.
        assert_eq!(t.lines, [Line::Folder(0)]);
        assert!(t.set(Folder::Indices, vec![row("a"), row("b")]));
        assert!(!t.set(Folder::Indices, vec![row("a"), row("b")]));
        assert!(t.set(Folder::Nodes, vec![row("n1")]));
        // Consoles, indices open with two rows, nodes closed.
        assert_eq!(t.lines.len(), 5);
        assert_eq!(t.activate(at(4)), None, "a folder line toggles");
        assert_eq!(t.lines.len(), 6, "nodes opened");
        assert_eq!(t.activate(at(4)), None);
        assert_eq!(t.lines.len(), 5, "nodes closed again");
        assert_eq!(t.activate(at(2)), Some((Folder::Indices, "GET a".into())));
    }

    #[test]
    fn a_second_click_on_the_same_line_opens_it() {
        let mut t = Targets::default();
        // Enter arrives without a pointer release and opens on the first press.
        assert!(t.activation(at(1)));
        t.note_pointer_click();
        assert!(!t.activation(at(1)), "the first click only selects");
        t.note_pointer_click();
        assert!(t.activation(at(1)), "the second click opens");
        t.note_pointer_click();
        assert!(!t.activation(at(1)), "a third click starts over");
        t.note_pointer_click();
        assert!(!t.activation(at(2)), "another line resets it");
    }

    #[test]
    fn a_filter_opens_folders_and_hides_the_ones_without_matches() {
        let mut t = Targets::default();
        t.set(Folder::Nodes, vec![row("node-1"), row("other")]);
        t.query = "node".into();
        t.refilter();
        assert_eq!(t.lines, [Line::Folder(4), Line::Item(4, 0)]);
        t.query.clear();
        t.refilter();
        assert_eq!(t.lines, [Line::Folder(0), Line::Folder(4)]);
    }

    #[test]
    fn the_selected_line_reads_as_a_folder_then_a_row() {
        let mut t = Targets::default();
        t.set(Folder::Nodes, vec![row("n1")]);
        // Selecting the folder line names the folder alone; its row adds the name, and a field
        // line adds the field below both.
        t.selected = Some(at(1));
        assert_eq!(t.selected_path(), Some((Folder::Nodes, None, None)));
        t.activate(at(1));
        t.selected = Some(at(2));
        assert_eq!(t.selected_path(), Some((Folder::Nodes, Some("n1"), None)));
        t.selected = None;
        assert_eq!(t.selected_path(), None);
    }

    /// A relayout rebuilds the lines; the selection has to follow its row, not its old index.
    #[test]
    fn a_relayout_keeps_the_selected_row() {
        let mut t = Targets::default();
        t.set(Folder::Indices, vec![row("logs")]);
        // Lines: the Consoles heading, the Indices heading, then the index.
        t.selected = Some(at(2));
        t.toggle_fields_in(
            Folder::Indices,
            "logs",
            Some(vec![
                field("access", "object"),
                field("access.token", "keyword"),
            ]),
        );
        assert_eq!(t.selected, Some(at(2)), "the index keeps its line");
        assert_eq!(
            t.selected_path(),
            Some((Folder::Indices, Some("logs"), None))
        );

        // Selecting the object field and opening it moves no line above the field.
        t.selected = Some(at(3));
        assert_eq!(t.selected_name(), Some((Folder::Indices, "logs".into())));
        assert!(t.toggle_field("logs", "access"));
        assert_eq!(t.selected, Some(at(3)), "the field keeps its line");

        // Collapsing the row removes the field it selected.
        t.toggle_fields_in(Folder::Indices, "logs", None);
        assert_eq!(t.selected, None, "a line that is gone takes the selection");
    }

    /// When the selected loading line turns into fields, the selection returns to its row rather
    /// than disappearing with the placeholder.
    #[test]
    fn a_loading_line_becomes_its_row() {
        let mut t = Targets::default();
        t.set(Folder::Indices, vec![row("logs")]);
        t.toggle_fields_in(Folder::Indices, "logs", None);
        // Consoles, Indices, the row, then the loading line.
        t.selected = Some(at(3));
        assert!(t.set_fields(Folder::Indices, "logs", Some(vec![field("msg", "text")])));
        assert_eq!(t.selected, Some(at(2)));
        assert_eq!(
            t.selected_path(),
            Some((Folder::Indices, Some("logs"), None))
        );
    }

    /// A folder heading keeps the selection when its rows are shown or hidden under it.
    #[test]
    fn collapsing_a_folder_keeps_its_heading_selected() {
        let mut t = Targets::default();
        t.set(Folder::Indices, vec![row("logs")]);
        t.selected = Some(at(1));
        assert_eq!(t.activate(at(1)), None, "the folder closes");
        assert_eq!(t.selected, Some(at(1)));
        assert_eq!(t.selected_path(), Some((Folder::Indices, None, None)));
    }

    /// The shortcuts act on the index that owns a field or alias line.
    #[test]
    fn a_field_or_alias_line_names_its_index() {
        let mut t = Targets::default();
        let bound = Row {
            aliases: vec!["logs".into()],
            ..row("logs-1")
        };
        t.set(Folder::Indices, vec![bound]);
        t.toggle_fields_in(Folder::Indices, "logs-1", Some(vec![field("msg", "text")]));
        // Consoles, Indices, the row, its alias line, its field.
        t.selected = Some(at(3));
        assert_eq!(
            t.selected_name(),
            Some((Folder::Indices, "logs-1".into())),
            "the alias line belongs to its index"
        );
        t.selected = Some(at(4));
        assert_eq!(
            t.selected_name(),
            Some((Folder::Indices, "logs-1".into())),
            "the field line belongs to its index"
        );
        t.selected = Some(at(1));
        assert_eq!(t.selected_name(), None, "a folder heading has no target");
    }

    /// While filtering, a heading counts what matched out of what the folder holds.
    #[test]
    fn a_folder_count_shows_matches_out_of_the_total() {
        let mut t = Targets::default();
        t.set(
            Folder::Indices,
            vec![row("logs-1"), row("metrics-1"), row("logs-2")],
        );
        assert_eq!(t.folder_count(1), "3");
        t.query = "logs".into();
        t.refilter();
        assert_eq!(t.folder_count(1), "2/3");
        // Clearing the filter goes back to the total.
        t.query.clear();
        t.refilter();
        assert_eq!(t.folder_count(1), "3");
    }

    fn field(name: &str, ty: &str) -> FieldRow {
        FieldRow::new(name, ty)
    }

    #[test]
    fn fields_take_an_icon_from_their_type() {
        use es_dsl_core::FieldKind;
        assert_eq!(field_icon(FieldKind::of("text")), IconName::Type);
        assert_eq!(field_icon(FieldKind::of("date_nanos")), IconName::Calendar);
        assert_eq!(field_icon(FieldKind::of("long")), IconName::Hash);
        assert_eq!(field_icon(FieldKind::of("geo_point")), IconName::MapPin);
        // A type this build does not know still gets a row.
        assert_eq!(
            field_icon(FieldKind::of("unheard_of")),
            IconName::CircleSmall
        );
    }

    #[test]
    fn an_expanded_index_lists_its_fields_after_a_loading_line() {
        let mut t = Targets::default();
        t.set(Folder::Indices, vec![row("logs")]);
        // Consoles (always shown), Indices with its row.
        assert_eq!(
            t.lines,
            [Line::Folder(0), Line::Folder(1), Line::Item(1, 0)]
        );
        assert!(
            t.toggle_fields_in(Folder::Indices, "logs", None),
            "a miss expands with a placeholder"
        );
        assert_eq!(
            t.lines,
            [
                Line::Folder(0),
                Line::Folder(1),
                Line::Item(1, 0),
                Line::Loading(1, 0)
            ]
        );
        assert_eq!(
            t.expanded_targets(),
            [(Folder::Indices, "logs".to_string())]
        );
        assert!(t.set_fields(Folder::Indices, "logs", Some(vec![field("msg", "text")])));
        assert_eq!(t.lines.last(), Some(&Line::Field(1, 0, 0)));
        assert!(!t.set_fields(Folder::Indices, "logs", Some(vec![field("msg", "text")])));
        assert!(
            !t.toggle_fields_in(Folder::Indices, "logs", None),
            "a second click collapses"
        );
        assert!(!t.lines.contains(&Line::Field(1, 0, 0)));
        // Reopening shows the mapping that is already cached instead of loading again.
        assert!(t.toggle_fields_in(Folder::Indices, "logs", Some(vec![field("msg", "text")])));
        assert_eq!(t.lines.last(), Some(&Line::Field(1, 0, 0)));
    }

    /// A run of index rows stays index-led; the shared alias is named once under the run and
    /// opens the alias when activated.
    #[test]
    fn a_group_names_its_alias_after_the_last_index() {
        let mut t = Targets::default();
        let grouped = |label: &str| Row {
            label: label.into(),
            text: search_text(label),
            group: Some(Group {
                alias: "logs".into(),
                members: vec!["logs-1".into(), "logs-2".into()],
            }),
            ..Default::default()
        };
        t.set(
            Folder::Indices,
            vec![grouped("logs-1"), grouped("logs-2"), row("orders")],
        );
        assert_eq!(
            t.lines,
            [
                Line::Folder(0),
                Line::Folder(1),
                Line::Item(1, 0),
                Line::Item(1, 1),
                Line::GroupLabel(1, 1),
                Line::Item(1, 2),
            ]
        );
        assert_eq!(t.group_edges(1, 0), (true, false));
        assert_eq!(t.group_edges(1, 1), (false, true));
        t.selected = Some(at(4));
        assert_eq!(
            t.selected_path(),
            Some((Folder::Indices, Some("logs"), None))
        );
        assert_eq!(
            t.selected_name(),
            Some((Folder::Indices, "logs".into())),
            "the label names its alias"
        );
        assert_eq!(
            t.activate(at(4)),
            Some((Folder::Indices, search_text("logs")))
        );
    }

    /// A filter that leaves one index of a run keeps the alias label, and the elbow hangs from
    /// the surviving row instead of the full run.
    #[test]
    fn a_filter_recomputes_a_groups_edges() {
        let mut t = Targets::default();
        let grouped = |label: &str| Row {
            label: label.into(),
            text: search_text(label),
            group: Some(Group {
                alias: "logs".into(),
                members: vec!["logs-1".into(), "logs-2".into()],
            }),
            ..Default::default()
        };
        t.set(Folder::Indices, vec![grouped("logs-1"), grouped("logs-2")]);
        t.query = "logs-2".into();
        t.refilter();
        assert_eq!(
            t.lines,
            [Line::Folder(1), Line::Item(1, 0), Line::GroupLabel(1, 0),]
        );
        assert_eq!(t.group_edges(1, 0), (true, true));
    }

    #[test]
    fn closed_indices_are_folded_under_a_header_at_the_end() {
        let mut t = Targets::default();
        t.set(
            Folder::Indices,
            vec![
                row("open"),
                Row {
                    closed: true,
                    ..row("closed")
                },
            ],
        );
        assert_eq!(
            t.lines,
            [
                Line::Folder(0),
                Line::Folder(1),
                Line::Item(1, 0),
                Line::Closed(1),
            ]
        );

        t.activate(at(3));
        assert_eq!(
            t.lines,
            [
                Line::Folder(0),
                Line::Folder(1),
                Line::Item(1, 0),
                Line::Closed(1),
                Line::Item(1, 1),
            ]
        );

        t.activate(at(3));
        assert_eq!(t.lines.len(), 4);

        // A filter opens the closed group so a matching closed index is not hidden.
        t.query = "closed".into();
        t.refilter();
        assert_eq!(
            t.lines,
            [Line::Folder(1), Line::Closed(1), Line::Item(1, 0)]
        );
        t.query.clear();
        t.refilter();
        assert_eq!(t.lines.len(), 4);
    }

    #[test]
    fn interleaved_closed_indices_share_one_header() {
        let closed = |name: &str| Row {
            closed: true,
            ..row(name)
        };
        let mut t = Targets::default();
        t.set(
            Folder::Indices,
            vec![closed("a"), row("b"), closed("c"), row("d"), closed("e")],
        );
        t.activate(at(4));
        let headers = t
            .lines
            .iter()
            .filter(|line| matches!(line, Line::Closed(_)))
            .count();
        assert_eq!(headers, 1);
        assert_eq!(t.lines.len(), 1 + 1 + 2 + 1 + 3);
    }

    #[test]
    fn only_a_closed_index_row_is_not_browsable() {
        let mut t = Targets::default();
        t.set(
            Folder::Indices,
            vec![
                row("open"),
                Row {
                    closed: true,
                    ..row("closed")
                },
            ],
        );
        assert!(!t.is_closed_index("open"));
        assert!(t.is_closed_index("closed"));
        assert!(!t.is_closed_index("missing"));
    }

    /// The rows shown under an expanded index, as (label, depth, open).
    fn shown_fields(t: &Targets, label: &str) -> Vec<(String, usize, bool)> {
        let key = (Folder::Indices.slot(), label.to_string());
        t.fields
            .get(&key)
            .map(|fields| {
                fields
                    .iter()
                    .map(|field| (field.name.clone(), field.depth, field.open))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn objects_nest_and_open_level_by_level() {
        let mut t = Targets::default();
        t.set(Folder::Indices, vec![row("logs")]);
        t.toggle_fields_in(
            Folder::Indices,
            "logs",
            Some(vec![
                field("access", "object"),
                field("access.token", "object"),
                field("access.token.realm", "keyword"),
                field("name", "text"),
                // A multi-field address is not a child of the field it names.
                field("name.keyword", "keyword"),
            ]),
        );
        // Objects start closed, so an index shows its top-level fields only.
        assert_eq!(
            shown_fields(&t, "logs"),
            [
                ("access".into(), 0, false),
                ("name".into(), 0, false),
                ("name.keyword".into(), 0, false),
            ]
        );
        assert!(t.toggle_field("logs", "access"));
        assert_eq!(
            shown_fields(&t, "logs"),
            [
                ("access".into(), 0, true),
                ("token".into(), 1, false),
                ("name".into(), 0, false),
                ("name.keyword".into(), 0, false),
            ]
        );
        assert!(t.toggle_field("logs", "access.token"));
        assert_eq!(
            shown_fields(&t, "logs")[..3],
            [
                ("access".into(), 0, true),
                ("token".into(), 1, true),
                ("realm".into(), 2, false),
            ]
        );
        assert!(
            !t.toggle_field("logs", "name"),
            "a leaf has nothing to open"
        );
        assert!(!t.toggle_field("logs", "other"), "a row that is not there");
        // Closing an outer object hides its children but remembers which ones were open.
        assert!(!t.toggle_field("logs", "access"));
        assert_eq!(shown_fields(&t, "logs").len(), 3);
        assert!(t.toggle_field("logs", "access"));
        assert_eq!(shown_fields(&t, "logs")[2], ("realm".into(), 2, false));
    }

    #[test]
    fn only_index_and_alias_rows_expand() {
        let mut t = Targets::default();
        t.set(Folder::Nodes, vec![row("n1")]);
        assert!(!t.toggle_fields_in(Folder::Nodes, "n1", None));
        t.set(Folder::Indices, vec![row("logs")]);
        t.selected = Some(at(2));
        assert_eq!(
            t.selected_path(),
            Some((Folder::Indices, Some("logs"), None))
        );
        // A field line keeps its index and names the field under it, rather than replacing it.
        t.toggle_fields_in(Folder::Indices, "logs", Some(vec![field("msg", "text")]));
        t.selected = Some(at(3));
        assert_eq!(
            t.selected_path(),
            Some((
                Folder::Indices,
                Some("logs"),
                Some(("msg", es_dsl_core::FieldKind::of("text")))
            ))
        );
        assert_eq!(
            t.selected_name(),
            Some((Folder::Indices, "logs".into())),
            "a field belongs to its index"
        );
        assert_eq!(t.activate(at(3)), None, "activating a field does nothing");
    }

    #[test]
    fn a_refreshed_folder_forgets_rows_that_are_gone() {
        let mut t = Targets::default();
        t.set(Folder::Indices, vec![row("logs")]);
        t.toggle_fields_in(Folder::Indices, "logs", Some(vec![field("msg", "text")]));
        assert_eq!(
            t.expanded_targets(),
            [(Folder::Indices, "logs".to_string())]
        );
        t.set(Folder::Indices, vec![row("other")]);
        assert!(t.expanded_targets().is_empty());
        assert!(!t.set_fields(Folder::Indices, "logs", Some(vec![field("msg", "text")])));
    }

    /// Closing an index hides the fields it had open; reopening shows the cached mapping again
    /// without asking the cluster a second time.
    #[test]
    fn a_closed_index_drops_its_expansion_and_reopening_keeps_the_cached_fields() {
        let mut t = Targets::default();
        t.set(Folder::Indices, vec![row("logs")]);
        t.toggle_fields_in(Folder::Indices, "logs", Some(vec![field("msg", "text")]));
        assert!(!t.expanded_targets().is_empty());

        t.set(
            Folder::Indices,
            vec![Row {
                closed: true,
                ..row("logs")
            }],
        );
        assert!(t.expanded_targets().is_empty());
        assert!(!t.lines.contains(&Line::Field(1, 0, 0)));
        assert!(!t.toggle_fields_in(Folder::Indices, "logs", None), "closed");
        t.set(Folder::Indices, vec![row("logs")]);
        assert!(t.toggle_fields_in(Folder::Indices, "logs", None));
        assert_eq!(t.lines.last(), Some(&Line::Field(1, 0, 0)));
    }

    #[test]
    fn a_data_stream_row_expands_to_its_mapping() {
        let mut t = Targets::default();
        t.set(
            Folder::DataStreams,
            vec![Row {
                health: Some(HealthStatus::Yellow),
                ..row("logs-stream")
            }],
        );
        assert!(t.toggle_fields_in(Folder::DataStreams, "logs-stream", None));
        // Data streams start folded; open the folder before looking at the row's fields.
        assert_eq!(t.activate(at(1)), None, "a folder line toggles");
        assert_eq!(
            t.lines.last(),
            Some(&Line::Loading(3, 0)),
            "the data streams folder sits after aliases"
        );
        assert!(t.set_fields(
            Folder::DataStreams,
            "logs-stream",
            Some(vec![field("msg", "text")])
        ));
        assert_eq!(t.lines.last(), Some(&Line::Field(3, 0, 0)));
        assert_eq!(
            t.selected_name(),
            None,
            "the selection did not move to the new row"
        );
        assert_eq!(
            t.expanded_targets(),
            [(Folder::DataStreams, "logs-stream".into())]
        );
    }

    #[test]
    fn a_failed_mapping_shows_an_error_line_until_the_row_is_reopened() {
        let mut t = Targets::default();
        t.set(Folder::Indices, vec![row("logs")]);
        t.toggle_fields_in(Folder::Indices, "logs", None);
        assert_eq!(t.lines.last(), Some(&Line::Loading(1, 0)));
        assert!(t.set_fields_failed(Folder::Indices, "logs"));
        assert_eq!(t.lines.last(), Some(&Line::Failed(1, 0)));
        assert!(!t.set_fields_failed(Folder::Indices, "logs"), "no change");
        assert!(
            !t.set_fields(Folder::Indices, "logs", None),
            "a miss does not clear the error"
        );
        assert_eq!(t.lines.last(), Some(&Line::Failed(1, 0)));

        // Reopening retries, so the error line gives way to the loading line.
        assert!(!t.toggle_fields_in(Folder::Indices, "logs", None));
        assert!(t.toggle_fields_in(Folder::Indices, "logs", None));
        assert_eq!(t.lines.last(), Some(&Line::Loading(1, 0)));
        assert!(t.set_fields_failed(Folder::Indices, "logs"));
        assert!(t.set_fields(Folder::Indices, "logs", Some(vec![field("msg", "text")])));
        assert_eq!(
            t.lines.last(),
            Some(&Line::Field(1, 0, 0)),
            "a later success replaces the error"
        );
    }

    #[test]
    fn a_failed_mapping_is_dropped_with_its_row() {
        let mut t = Targets::default();
        t.set(Folder::Indices, vec![row("logs")]);
        t.toggle_fields_in(Folder::Indices, "logs", None);
        t.set_fields_failed(Folder::Indices, "logs");
        t.set(Folder::Indices, vec![row("other")]);
        assert!(t.failed.is_empty());
        assert!(!t.set_fields_failed(Folder::Indices, "logs"));
    }

    #[test]
    fn counts_stay_exact_then_shorten_by_magnitude() {
        for (count, shown) in [
            (0, "0"),
            (9_999, "9999"),
            (10_000, "10.0k"),
            (999_999, "1000.0k"),
            (1_000_000, "1.0M"),
            (2_500_000_000, "2.5B"),
        ] {
            assert_eq!(format_count(count), shown, "{count}");
        }
    }

    #[test]
    fn only_cluster_changes_count_as_writes() {
        for op in [
            ConsoleOp::AddAlias,
            ConsoleOp::RemoveAlias("logs".into()),
            ConsoleOp::RemoveAliasEverywhere,
            ConsoleOp::OpenIndex,
            ConsoleOp::CloseIndex,
            ConsoleOp::CreateIndex,
            ConsoleOp::DeleteIndex,
            ConsoleOp::CancelTask,
        ] {
            assert!(op.is_write(), "{op:?}");
        }
        for op in [
            ConsoleOp::Rename,
            ConsoleOp::Delete,
            ConsoleOp::OpenBrowser,
            ConsoleOp::OpenConsole,
            ConsoleOp::ToggleFields(Folder::Indices),
            ConsoleOp::ShowSettings,
            ConsoleOp::ShowTemplate,
            ConsoleOp::ShowTask,
            ConsoleOp::ShowRecovery,
            ConsoleOp::FilterByAlias,
            ConsoleOp::CopyName,
        ] {
            assert!(!op.is_write(), "{op:?}");
        }
    }

    /// Inside a string the path goes in bare; anywhere else it is a quoted string, so the editor
    /// ends up with valid JSON either way. `|` marks the caret.
    #[test]
    fn a_field_is_quoted_unless_the_caret_is_inside_a_string() {
        for (text, inserted, expected) in [
            // Between the quotes of a key or a value.
            ("{\"match\": {\"|\": 1}}", "user.name", "user.name"),
            ("{\"match\": {\"us|\": 1}}", "user.name", "user.name"),
            ("{\"field\": \"|\"}", "user.name", "user.name"),
            // Between tokens, at the start of a line, after a colon.
            ("{\n  |\n}", "user.name", "\"user.name\""),
            ("{\"field\": |}", "user.name", "\"user.name\""),
            ("|", "user.name", "\"user.name\""),
            // A closed string earlier on the line does not count; a string on a line above
            // cannot be open, because JSON strings do not span lines.
            ("{\"a\": \"b\", |}", "x", "\"x\""),
            ("{\"a\": \"b\n|}", "x", "\"x\""),
            // An escaped quote does not close the string.
            ("{\"a\": \"b\\\"|\"}", "x", "x"),
            // Characters JSON escapes are escaped either way.
            ("{\"|\"}", "a\"b\\c", "a\\\"b\\\\c"),
            ("{|}", "a\"b", "\"a\\\"b\""),
        ] {
            let at = text.find('|').expect("caret");
            let text = text.replacen('|', "", 1);
            assert_eq!(field_insertion(&text, at, inserted), expected, "{text:?}");
        }
    }

    /// An offset that is not a character boundary quotes the path instead of panicking.
    #[test]
    fn a_bad_offset_quotes_the_field() {
        assert_eq!(field_insertion("\u{e9}\"", 1, "a"), "\"a\"");
        assert_eq!(field_insertion("{}", 99, "a"), "\"a\"");
    }

    /// Only a field line has a path to insert, and it is the full dotted one.
    #[test]
    fn a_field_line_names_its_path() {
        let mut t = Targets::default();
        t.set(Folder::Indices, vec![row("logs")]);
        t.toggle_fields_in(
            Folder::Indices,
            "logs",
            Some(vec![
                FieldRow::new("user", "object"),
                FieldRow::new("user.name", "text"),
                FieldRow::new("user.name.keyword", "keyword"),
            ]),
        );
        assert!(t.toggle_field("logs", "user"));
        // Consoles, Indices, the row, then the fields.
        assert_eq!(t.field_path(at(1)), None, "a folder");
        assert_eq!(t.field_path(at(2)), None, "an index");
        assert_eq!(t.field_path(at(3)).as_deref(), Some("user"), "an object");
        assert_eq!(t.field_path(at(4)).as_deref(), Some("user.name"));
        assert_eq!(t.field_path(at(5)).as_deref(), Some("user.name.keyword"));
        assert_eq!(t.field_path(at(6)), None, "past the end");
    }

    /// The first read adds one line at the end of the list; nothing above it moves and the
    /// selection stays where it was.
    #[test]
    fn the_loading_line_is_last_and_inert() {
        let mut t = Targets::default();
        t.set(Folder::Indices, vec![row("a")]);
        t.selected = Some(at(2));
        let before = t.lines.clone();
        assert!(t.set_loading(true));
        assert!(!t.set_loading(true), "already showing");
        assert_eq!(t.lines[..before.len()], before[..]);
        assert_eq!(t.lines.last(), Some(&Line::Status));
        assert_eq!(t.selected, Some(at(2)), "the selection stays on its row");
        // Selecting the line names nothing and activating it does nothing.
        let status = at(t.lines.len() - 1);
        t.selected = Some(status);
        assert_eq!(t.selected_path(), None);
        assert_eq!(t.selected_name(), None);
        assert_eq!(t.activate(status), None);
        t.selected = Some(at(2));
        assert!(t.set_loading(false));
        assert_eq!(t.lines, before);
    }
}
