//! The request editor: a GPUI Kit code editor whose completions come from the in-process LSP.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use es_client::catalog::{Catalog, Item};
use es_client::history::Entry;
use es_client::monitoring::HealthStatus;
use es_client::saved::{self, Kind, Saved};
use es_client::{Client, Request};
use es_dsl_core::Index;
use gpui_kit::assets::IconName;
use gpui_kit::base::input::RopeExt as _;
use gpui_kit::component::Icon;
use gpui_kit::component::TitleBar;
use gpui_kit::component::button::{
    Button, ButtonCustomVariant, ButtonRounded, ButtonVariant, ButtonVariants as _,
};
use gpui_kit::component::command::{Command, CommandState};
use gpui_kit::component::dialog::{AlertDialog, DialogFooter, DialogId};
use gpui_kit::component::input::{
    Copy as CopyText, Cut as CutText, Editor, EditorState, Enter, GutterStyle, Input,
    InputEditsEvent, InputEvent, InputState, Paste as PasteText, SelectAll, ShowCompletions,
    ShowHover,
};
use gpui_kit::component::kbd::Kbd;
use gpui_kit::component::list::{List, ListEvent, ListState};
use gpui_kit::component::live_region::LiveRegion;
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::native_menu::NativeMenu;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::resizable::{ResizableState, h_resizable, resizable_panel, v_resizable};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::status_bar::StatusBar;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::table::{ColumnSort, TableEvent, TableState};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::toolbar::Toolbar;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, GlobalState, IndexPath, Selectable as _, Side,
    Sizable as _, Theme, WindowExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Action, Anchor, AnyElement, App, AppContext as _, ClipboardItem, Context, Div, Entity,
    Focusable as _, FontWeight, Hsla, InteractiveElement as _, IntoElement, KeyBinding,
    KeyDownEvent, Keystroke, Menu, MenuItem, MouseButton, MouseDownEvent, ObjectFit, OwnedMenu,
    ParentElement as _, Pixels, Render, Role, ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled as _, StyledImage as _, Task, TestSupportExt as _,
    Window, actions, div, img, point, px, rems,
};
use rust_i18n::t;

use crate::active_frame::HintLabels;
use crate::aggs_view;
use crate::appearance::{self, Pref};
use crate::completion::{LspCompletion, LspHover, LspInlayHints};
use crate::connect::{ConnectPanel, Connected, NeedsSecret, row_id};
use crate::data_browser::DataBrowser;
use crate::explain_view;
use crate::flagged_lines::FlaggedLines;
use crate::history_list::HistoryList;
use crate::hits_table::{self, HitsTable};
use crate::hover_card::{self, HoverCard};
use crate::language::Language;
use crate::library::{Changed, Library};
use crate::lsp_client::LspClient;
use crate::menu_bar::MenuBar;
use crate::menu_look;
use crate::monitoring::Monitoring;
use crate::navigation::{Page, RailFocus, ShowConsole, ShowMonitoring};
use crate::paint::{self, Paint};
use crate::palette;
use crate::profile_view::ProfileView;
use crate::schema_source;
use crate::surface::Surfaces;
use crate::targets::{
    ConsoleOp, FieldRow, Folder, Group, OpenInDataBrowser, OpenInRestConsole, Row, Targets,
    field_icon, field_insertion, search_text,
};
use crate::themes;

/// How often a connected console re-reads cluster metadata for targets it has not seen yet.
const REFRESH_EVERY: Duration = Duration::from_secs(2);

/// Nodes, templates, tasks and pipelines are re-read every this many metadata refreshes.
const CATALOG_EVERY: u32 = 30;

/// Quiet time after the last keystroke before the document is checked.
const LINT_DELAY: Duration = Duration::from_millis(400);

/// A pause between edits starts a new undo step. Without a limit, compatible edits coalesce
/// regardless of elapsed time, so a whole typing session undoes as one.
const UNDO_GROUP_INTERVAL: Duration = Duration::from_millis(300);

actions!(
    console,
    [
        Send,
        Format,
        FoldAll,
        UnfoldAll,
        Newline,
        AcceptCompletion,
        CancelRequest,
        ToggleTree,
        ToggleReadonly,
        ToggleProfile,
        ToggleExplain,
        ShowHistory,
        ShowShortcuts,
        OpenSettings,
        ShowAbout,
        Quit,
        NextTab,
        PreviousTab,
        NewConsole,
        CloseTab,
        ReopenTab,
        ShowPalette,
        OpenDocs,
        FocusTreeFilter
    ]
);

/// The product name, as the macOS application menu shows it.
const APP_NAME: &str = "elasticsearch-deck";

/// What the menus depend on besides their fixed layout: the readonly check mark, and the page the
/// window shows. Commands that act on the console's tabs, editor or tree are disabled while another
/// page is up, so the menu never offers something that would act on a hidden page.
#[derive(Clone, Copy, Debug, Default)]
pub struct MenuState {
    pub readonly: bool,
    pub profiling: bool,
    pub scoring: bool,
    pub page: Page,
}

impl MenuState {
    fn console_shown(self) -> bool {
        self.page == Page::Console
    }
}

/// Where each command lives. A command appears in exactly one menu: the toolbar, the tab strip and
/// the editor's right-click menu are shortcuts to these, not a second list. The appearance is not
/// here at all: it is a setting, and Settings is where it is chosen.
///
/// `desktop` adds the items the macOS application menu holds instead: Settings in File and About in
/// Help, for the platforms where the window draws the only menu bar.
fn file_menu(desktop: bool, state: MenuState) -> Menu {
    let off = !state.console_shown();
    let mut items = vec![
        MenuItem::action(t!("app.menu.new_console").to_string(), NewConsole).disabled(off),
        MenuItem::action(t!("app.menu.close_tab").to_string(), CloseTab).disabled(off),
        MenuItem::action(t!("app.menu.reopen_closed_tab").to_string(), ReopenTab).disabled(off),
    ];
    if desktop {
        items.push(MenuItem::separator());
        items.push(MenuItem::action(
            t!("app.menu.settings").to_string(),
            OpenSettings,
        ));
    }
    Menu::new(t!("app.menu.file").to_string()).items(items)
}

/// What acts on the request in the editor, and the one switch that decides whether a request may
/// change the cluster.
fn request_menu(state: MenuState) -> Menu {
    let off = !state.console_shown();
    Menu::new(t!("app.menu.request").to_string()).items([
        MenuItem::action(t!("app.menu.send").to_string(), Send).disabled(off),
        MenuItem::action(t!("app.menu.cancel").to_string(), CancelRequest).disabled(off),
        MenuItem::action(t!("app.menu.format_body").to_string(), Format).disabled(off),
        MenuItem::action(
            t!("app.menu.suggest_completions").to_string(),
            ShowCompletions,
        )
        .disabled(off),
        MenuItem::action(t!("app.menu.show_documentation").to_string(), ShowHover).disabled(off),
        MenuItem::action(t!("app.menu.show_full_documentation").to_string(), OpenDocs)
            .disabled(off),
        MenuItem::separator(),
        // Readonly is a connection-wide switch, so it stays available on every page.
        MenuItem::action(t!("app.menu.readonly").to_string(), ToggleReadonly)
            .checked(state.readonly),
        // Profile changes what Run sends, so it sits with the request commands and is only
        // meaningful while the console is up.
        MenuItem::action(t!("app.profile.menu_toggle").to_string(), ToggleProfile)
            .checked(state.profiling)
            .disabled(off),
        // Explain scores changes what Run sends too: every hit comes back with its explanation.
        MenuItem::action(t!("app.explain.menu_toggle").to_string(), ToggleExplain)
            .checked(state.scoring)
            .disabled(off),
    ])
}

/// What changes what the window shows: panels, folded blocks and which tab is up.
fn view_menu(state: MenuState) -> Menu {
    let off = !state.console_shown();
    Menu::new(t!("app.menu.view").to_string()).items([
        MenuItem::action(t!("app.menu.command_palette").to_string(), ShowPalette),
        MenuItem::separator(),
        MenuItem::action(t!("app.menu.toggle_tree").to_string(), ToggleTree).disabled(off),
        MenuItem::separator(),
        MenuItem::action(t!("app.menu.fold_all").to_string(), FoldAll).disabled(off),
        MenuItem::action(t!("app.menu.unfold_all").to_string(), UnfoldAll).disabled(off),
        MenuItem::separator(),
        MenuItem::action(t!("app.menu.next_tab").to_string(), NextTab).disabled(off),
        MenuItem::action(t!("app.menu.previous_tab").to_string(), PreviousTab).disabled(off),
    ])
}

fn help_menu(desktop: bool) -> Menu {
    let mut items = vec![MenuItem::action(
        t!("app.menu.shortcuts").to_string(),
        ShowShortcuts,
    )];
    if desktop {
        items.push(MenuItem::separator());
        items.push(MenuItem::action(
            t!("app.menu.about", app = APP_NAME).to_string(),
            ShowAbout,
        ));
    }
    Menu::new(t!("app.menu.help").to_string()).items(items)
}

/// The macOS application menu. AppKit shows the first menu under the application's name; without
/// one, the first menu (`File`) is taken for it and loses its title.
#[cfg(target_os = "macos")]
fn application_menu() -> Menu {
    Menu::new(APP_NAME).items([
        MenuItem::action(t!("app.menu.about", app = APP_NAME).to_string(), ShowAbout),
        MenuItem::separator(),
        MenuItem::action(t!("app.menu.settings").to_string(), OpenSettings),
        MenuItem::separator(),
        MenuItem::os_submenu(
            t!("app.menu.services").to_string(),
            gpui_kit::SystemMenuType::Services,
        ),
        MenuItem::separator(),
        MenuItem::action(t!("app.menu.quit", app = APP_NAME).to_string(), Quit),
    ])
}

/// The commands the window's own menu bar draws, used on Windows and Linux where there is no
/// application menu.
fn window_menus(state: MenuState) -> Vec<Menu> {
    vec![
        file_menu(true, state),
        request_menu(state),
        view_menu(state),
        help_menu(true),
    ]
}

/// The menus the platform shows. On macOS that starts with the application menu, which takes over
/// Settings and About; elsewhere the window draws the same commands itself.
fn platform_menus(state: MenuState) -> Vec<Menu> {
    #[cfg(target_os = "macos")]
    {
        vec![
            application_menu(),
            file_menu(false, state),
            request_menu(state),
            view_menu(state),
            help_menu(false),
        ]
    }
    #[cfg(not(target_os = "macos"))]
    {
        window_menus(state)
    }
}

/// [`window_menus`] in the form the window's menu bar takes.
fn owned_window_menus(state: MenuState) -> Vec<OwnedMenu> {
    window_menus(state).into_iter().map(|m| m.owned()).collect()
}

/// The icon in front of a command in the window's menu bar. Every command has one, so the gutter
/// the dropdown reserves for icons is never left half empty.
fn menu_icon(action: &dyn Action) -> Option<IconName> {
    let icons = [
        (NewConsole.name(), IconName::Plus),
        (CloseTab.name(), IconName::Close),
        (ReopenTab.name(), IconName::Undo2),
        (OpenSettings.name(), IconName::Settings),
        (Send.name(), IconName::Play),
        (CancelRequest.name(), IconName::X),
        (Format.name(), IconName::TextAlignStart),
        (ShowCompletions.name(), IconName::Lightbulb),
        (ShowHover.name(), IconName::BookOpen),
        (OpenDocs.name(), IconName::Globe),
        (ToggleReadonly.name(), IconName::Lock),
        (ToggleProfile.name(), IconName::ChartLine),
        (ToggleExplain.name(), IconName::ListTree),
        (ShowPalette.name(), IconName::Search),
        (ToggleTree.name(), IconName::PanelLeft),
        (ShowHistory.name(), IconName::Clock),
        (FoldAll.name(), IconName::FoldVertical),
        (UnfoldAll.name(), IconName::UnfoldVertical),
        (NextTab.name(), IconName::ChevronRight),
        (PreviousTab.name(), IconName::ChevronLeft),
        (ShowShortcuts.name(), IconName::Keyboard),
        (ShowAbout.name(), IconName::Info),
    ];
    icons
        .into_iter()
        .find(|(name, _)| *name == action.name())
        .map(|(_, icon)| icon)
}

/// Installs the menus in both places they appear: the platform menu bar and the window's own
/// (`MenuBar`, drawn off macOS). Every toggle that carries a check mark rebuilds them.
pub fn set_menus(cx: &mut App, state: MenuState) {
    cx.set_menus(platform_menus(state));
    GlobalState::global_mut(cx).set_app_menus(owned_window_menus(state));
}

/// Binds Ctrl/Cmd+Enter to [`Send`] and Ctrl/Cmd+Shift+F to [`Format`] inside editors. It must run
/// after `gpui_kit::init`: a later binding wins over the editor's own Ctrl/Cmd+Enter, which would
/// insert a newline. Ctrl+Space asks for completions where no character has been typed yet;
/// Ctrl+I is the same command, because the Chinese IME on Windows takes Ctrl+Space to switch
/// languages before the app sees it; an input method does not process Ctrl+letter chords. The kit gives [`ShowHover`] no key, so the chord that
/// opens the documentation at the caret is bound here.
pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new(SEND_KEY, Send, Some("Input")),
        KeyBinding::new(FORMAT_KEY, Format, Some("Input")),
        KeyBinding::new(HOVER_KEY, ShowHover, Some("Input && mode == editor")),
        KeyBinding::new(DOCS_KEY, OpenDocs, Some("Input && mode == editor")),
        KeyBinding::new(FOLD_KEY, FoldAll, Some("Input && mode == editor")),
        KeyBinding::new(UNFOLD_KEY, UnfoldAll, Some("Input && mode == editor")),
        KeyBinding::new("enter", Newline, Some("Input")),
        KeyBinding::new("tab", AcceptCompletion, Some("Input")),
        KeyBinding::new(
            COMPLETE_KEY,
            ShowCompletions,
            Some("Input && mode == editor"),
        ),
        KeyBinding::new("ctrl-i", ShowCompletions, Some("Input && mode == editor")),
        KeyBinding::new(OPEN_BROWSER_KEY, OpenInDataBrowser, Some("List")),
        KeyBinding::new(SEND_KEY, OpenInRestConsole, Some("List")),
        // Scoped to the tree panel, which holds the rows and the filter field: from the filter
        // itself the chord selects its text again instead of reaching the input's own binding.
        KeyBinding::new(FILTER_KEY, FocusTreeFilter, Some(TREE_CONTEXT)),
        KeyBinding::new(NEXT_TAB_KEY, NextTab, None),
        KeyBinding::new(PREVIOUS_TAB_KEY, PreviousTab, None),
        KeyBinding::new(NEW_CONSOLE_KEY, NewConsole, None),
        KeyBinding::new(CLOSE_TAB_KEY, CloseTab, None),
        KeyBinding::new(REOPEN_TAB_KEY, ReopenTab, None),
        KeyBinding::new(CONSOLE_PAGE_KEY, ShowConsole, None),
        KeyBinding::new(MONITORING_PAGE_KEY, ShowMonitoring, None),
        KeyBinding::new(HISTORY_PAGE_KEY, ShowHistory, None),
        KeyBinding::new(SETTINGS_PAGE_KEY, OpenSettings, None),
        KeyBinding::new(SETTINGS_KEY, OpenSettings, None),
        KeyBinding::new(PALETTE_KEY, ShowPalette, None),
        #[cfg(target_os = "macos")]
        KeyBinding::new(QUIT_KEY, Quit, None),
    ]);
}

/// Moves focus to the tree's filter field. Bound only inside the tree panel, so the editor and
/// the Data Browser keep Ctrl/Cmd+F for their own search.
#[cfg(target_os = "macos")]
const FILTER_KEY: &str = "cmd-f";
#[cfg(not(target_os = "macos"))]
const FILTER_KEY: &str = "ctrl-f";

/// The key context of the tree panel: its filter field and its list. Not `Tree`, which the
/// kit's own tree component binds keys under.
const TREE_CONTEXT: &str = "ConnectionTree";

#[cfg(target_os = "macos")]
const OPEN_BROWSER_KEY: &str = "cmd-down";
#[cfg(not(target_os = "macos"))]
const OPEN_BROWSER_KEY: &str = "ctrl-down";

#[cfg(target_os = "macos")]
pub(crate) const SEND_KEY: &str = "cmd-enter";
#[cfg(not(target_os = "macos"))]
pub(crate) const SEND_KEY: &str = "ctrl-enter";

#[cfg(target_os = "macos")]
pub(crate) const FORMAT_KEY: &str = "cmd-shift-f";
#[cfg(not(target_os = "macos"))]
pub(crate) const FORMAT_KEY: &str = "ctrl-shift-f";

/// Opens the completion list. Ctrl+I is a second binding for the same action.
const COMPLETE_KEY: &str = "ctrl-space";

/// A chord, as in VS Code: a single key would take one from the editor's own text editing.
#[cfg(target_os = "macos")]
const HOVER_KEY: &str = "cmd-k cmd-i";
#[cfg(not(target_os = "macos"))]
const HOVER_KEY: &str = "ctrl-k ctrl-i";

/// Opens the full documentation page for the key (or request) at the caret in the card.
#[cfg(target_os = "macos")]
const DOCS_KEY: &str = "cmd-/";
#[cfg(not(target_os = "macos"))]
const DOCS_KEY: &str = "ctrl-/";

/// Chords too, and the same ones VS Code uses for these two commands.
#[cfg(target_os = "macos")]
const FOLD_KEY: &str = "cmd-k cmd-0";
#[cfg(not(target_os = "macos"))]
const FOLD_KEY: &str = "ctrl-k ctrl-0";

#[cfg(target_os = "macos")]
const UNFOLD_KEY: &str = "cmd-k cmd-j";
#[cfg(not(target_os = "macos"))]
const UNFOLD_KEY: &str = "ctrl-k ctrl-j";

#[cfg(target_os = "macos")]
pub(crate) const NEW_CONSOLE_KEY: &str = "cmd-t";
#[cfg(not(target_os = "macos"))]
pub(crate) const NEW_CONSOLE_KEY: &str = "ctrl-t";

#[cfg(target_os = "macos")]
pub(crate) const CLOSE_TAB_KEY: &str = "cmd-w";
#[cfg(not(target_os = "macos"))]
pub(crate) const CLOSE_TAB_KEY: &str = "ctrl-w";

#[cfg(target_os = "macos")]
pub(crate) const REOPEN_TAB_KEY: &str = "cmd-shift-t";
#[cfg(not(target_os = "macos"))]
pub(crate) const REOPEN_TAB_KEY: &str = "ctrl-shift-t";

const NEXT_TAB_KEY: &str = "ctrl-tab";
const PREVIOUS_TAB_KEY: &str = "ctrl-shift-tab";

/// How many closed tabs are remembered for reopening.
const CLOSED_TABS_KEPT: usize = 10;

#[cfg(target_os = "macos")]
pub(crate) const SETTINGS_KEY: &str = "cmd-,";
#[cfg(not(target_os = "macos"))]
pub(crate) const SETTINGS_KEY: &str = "ctrl-,";

/// The rail's pages and dialogs, in rail order. These are window-wide, so they use no editor
/// context and are checked before any text input consumes the key.
#[cfg(target_os = "macos")]
const CONSOLE_PAGE_KEY: &str = "cmd-1";
#[cfg(not(target_os = "macos"))]
const CONSOLE_PAGE_KEY: &str = "ctrl-1";

#[cfg(target_os = "macos")]
const MONITORING_PAGE_KEY: &str = "cmd-2";
#[cfg(not(target_os = "macos"))]
const MONITORING_PAGE_KEY: &str = "ctrl-2";

#[cfg(target_os = "macos")]
const HISTORY_PAGE_KEY: &str = "cmd-3";
#[cfg(not(target_os = "macos"))]
const HISTORY_PAGE_KEY: &str = "ctrl-3";

#[cfg(target_os = "macos")]
const SETTINGS_PAGE_KEY: &str = "cmd-4";
#[cfg(not(target_os = "macos"))]
const SETTINGS_PAGE_KEY: &str = "ctrl-4";

/// Not Ctrl/Cmd+K: that starts the editor's chords (documentation, fold, unfold), and a binding
/// that is also the first stroke of a chord would wait for a second stroke before it fired.
#[cfg(target_os = "macos")]
const PALETTE_KEY: &str = "cmd-shift-p";
#[cfg(not(target_os = "macos"))]
const PALETTE_KEY: &str = "ctrl-shift-p";

#[cfg(target_os = "macos")]
const QUIT_KEY: &str = "cmd-q";

/// How a search response is shown; other responses are always JSON.
#[derive(Clone, Copy, Debug, PartialEq)]
enum View {
    Table,
    Json,
    /// Per-shard timings; offered whenever the response carries a `profile`, however the request
    /// got its `profile: true`.
    Profile,
    /// Each hit with the explanation of its score; offered when the hits carry `_explanation`.
    Scores,
    /// The aggregations as charts; offered whenever the response has `aggregations`.
    Aggs,
}

/// How the editor and the response share their height. Collapsed keeps the response's header
/// row so the way back stays one click away; maximized hides the editor while data is read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResultLayout {
    Split,
    Collapsed,
    Maximized,
}

/// What the tree is waiting for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TreeSync {
    Idle,
    /// The first read of a cluster, with nothing to show yet.
    Loading,
    /// The user asked for a reload; the rows on screen stay until the answer arrives.
    Refreshing,
}

impl TreeSync {
    /// The word the tree uses while it waits: `Loading…` before there is anything to show,
    /// `Refreshing…` once there is.
    fn label(self) -> Option<SharedString> {
        match self {
            Self::Idle => None,
            Self::Loading => Some(t!("app.console.tree.loading").to_string().into()),
            Self::Refreshing => Some(t!("app.console.tree.refreshing").to_string().into()),
        }
    }
}

/// Where the last request stands. The body itself lives in the response editor.
enum Run {
    Idle,
    Sending,
    Done {
        status: u16,
        took: Duration,
        bytes: usize,
        /// e.g. `50 of 10000+ hits`, for a search response.
        found: Option<String>,
    },
    Failed(SharedString),
}

/// One key cap per keystroke of a binding string such as `ctrl-k ctrl-i`. A stroke the keymap
/// would not parse is shown as written rather than dropped.
pub(crate) fn key_caps(keys: &'static str) -> Vec<Kbd> {
    keys.split_whitespace()
        .map(|stroke| match Keystroke::parse(stroke) {
            Ok(parsed) => Kbd::new(parsed),
            Err(_) => Kbd::label(stroke.to_string()),
        })
        .collect()
}

/// One command in an editor's right-click menu: what it says, the icon in front of it, the key
/// it already has (shown beside it where the menu can) and the action it runs.
struct MenuEntry {
    label: &'static str,
    icon: IconName,
    keys: &'static str,
    enabled: bool,
    action: Box<dyn Action>,
}

impl MenuEntry {
    fn new(
        label: &'static str,
        icon: IconName,
        keys: &'static str,
        action: impl Action,
    ) -> Option<Self> {
        Some(Self {
            label,
            icon,
            keys,
            enabled: true,
            action: Box::new(action),
        })
    }

    /// The same entry, greyed out unless `enabled`.
    fn when(mut entry: Option<Self>, enabled: bool) -> Option<Self> {
        if let Some(entry) = entry.as_mut() {
            entry.enabled = enabled;
        }
        entry
    }
}

/// What an editor's right-click menu leads with, `None` being a separator. The request editor
/// gets its own commands first; both get the folding pair. Every entry is an action that already
/// has a key and a menu-bar item, so the menu is another way to the same command.
fn editor_menu_entries(request: bool) -> Vec<Option<MenuEntry>> {
    let mut entries = Vec::new();
    if request {
        entries.extend([
            MenuEntry::new("Run request", IconName::Play, SEND_KEY, Send),
            MenuEntry::new("Format body", IconName::TextAlignStart, FORMAT_KEY, Format),
            MenuEntry::new(
                "Suggest completions",
                IconName::Lightbulb,
                COMPLETE_KEY,
                ShowCompletions,
            ),
            MenuEntry::new(
                "Show documentation",
                IconName::BookOpen,
                HOVER_KEY,
                ShowHover,
            ),
            MenuEntry::new(
                "Show full documentation",
                IconName::Globe,
                DOCS_KEY,
                OpenDocs,
            ),
            None,
        ]);
    }
    entries.extend([
        MenuEntry::new("Fold all", IconName::FoldVertical, FOLD_KEY, FoldAll),
        MenuEntry::new(
            "Unfold all",
            IconName::UnfoldVertical,
            UNFOLD_KEY,
            UnfoldAll,
        ),
        None,
    ]);
    entries
}

/// The text commands that follow, which a custom menu would otherwise drop. `editable` is whether
/// the text can change (a read-only editor, the response, still copies and selects),
/// `selection` whether there is something to copy, `live` whether the editor is enabled at all.
///
/// They are built here rather than taken from the kit's `default_context_menu` because that one
/// has no icons, and leads a code editor with Go to Definition and Show Code Actions: this
/// editor has neither, so those rows were permanently greyed.
fn text_menu_entries(editable: bool, selection: bool, live: bool) -> Vec<Option<MenuEntry>> {
    vec![
        MenuEntry::when(
            MenuEntry::new("Cut", IconName::Scissors, "ctrl-x", CutText),
            editable && selection,
        ),
        MenuEntry::when(
            MenuEntry::new("Copy", IconName::Copy, "ctrl-c", CopyText),
            selection,
        ),
        // Offered whenever the text can change, without peeking at the clipboard: an empty
        // clipboard pastes nothing, and the synchronous read is always empty on the web.
        MenuEntry::when(
            MenuEntry::new("Paste", IconName::ClipboardPaste, "ctrl-v", PasteText),
            editable,
        ),
        None,
        MenuEntry::when(
            MenuEntry::new("Select all", IconName::ScanText, "ctrl-a", SelectAll),
            live,
        ),
    ]
}

/// The icons of every row of both editor menus, for the test that they are bundled.
#[cfg(test)]
pub(crate) fn editor_menu_icons() -> Vec<IconName> {
    [true, false]
        .into_iter()
        .flat_map(editor_menu_entries)
        .chain(text_menu_entries(true, true, true))
        .flatten()
        .map(|entry| entry.icon)
        .collect()
}

/// The label of an editor menu entry, translated; on Windows the key follows it in the shortcut
/// column, as [`menu_look::labelled`] does for a static label.
fn menu_entry_label(label: &'static str, keys: &str) -> SharedString {
    let translated = match label {
        "Run request" => t!("app.console.menu.send_request").to_string(),
        "Format body" => t!("app.console.menu.format_body").to_string(),
        "Suggest completions" => t!("app.console.menu.suggest_completions").to_string(),
        "Show documentation" => t!("app.console.menu.show_documentation").to_string(),
        "Show full documentation" => t!("app.console.menu.show_full_documentation").to_string(),
        "Fold all" => t!("app.console.menu.fold_all").to_string(),
        "Unfold all" => t!("app.console.menu.unfold_all").to_string(),
        "Cut" => t!("app.console.menu.cut").to_string(),
        "Copy" => t!("app.console.menu.copy").to_string(),
        "Paste" => t!("app.console.menu.paste").to_string(),
        "Select all" => t!("app.console.menu.select_all").to_string(),
        // A label without a translation keeps the generic treatment.
        _ => return menu_look::labelled(label, Some(keys)),
    };
    if cfg!(target_os = "windows") {
        format!("{translated}\t{}", menu_look::key_label(keys)).into()
    } else {
        translated.into()
    }
}

/// The builder for an editor's right-click menu: [`editor_menu_entries`], then
/// [`text_menu_entries`].
fn editor_menu(
    state: Entity<EditorState>,
    request: bool,
) -> impl Fn(NativeMenu, &mut Window, &mut App) -> NativeMenu + 'static {
    move |menu, _, cx| {
        let dark = cx.theme().is_dark();
        let caps = state.read(cx).context_menu_capabilities();
        let editable = !caps.is_disabled() && !caps.is_readonly();
        editor_menu_entries(request)
            .into_iter()
            .chain(text_menu_entries(
                editable,
                caps.is_copyable(),
                !caps.is_disabled(),
            ))
            .fold(menu, |menu, entry| match entry {
                Some(e) => menu.menu_with_icon_disabled(
                    menu_entry_label(e.label, e.keys),
                    menu_look::icon(e.icon, dark, e.enabled),
                    !e.enabled,
                    e.action,
                ),
                None => menu.separator(),
            })
    }
}

/// A tab-menu item that runs `run` for the tab called `name`. The name, not an index, is what the
/// menu keeps: tabs can move between the right click and the choice.
fn tab_menu_item(
    label: impl Into<SharedString>,
    console: &Entity<Console>,
    name: &str,
    disabled: bool,
    run: fn(&mut Console, &str, &mut Context<Console>),
) -> PopupMenuItem {
    let (console, name) = (console.clone(), name.to_string());
    PopupMenuItem::new(label)
        .disabled(disabled)
        .on_click(move |_, _, cx| console.update(cx, |this, cx| run(this, &name, cx)))
}

/// What the status region tells a screen reader, and whether it is urgent. The bar draws the same
/// outcome as separate pieces (code, time, size), which a reader would meet one by one and never
/// as a change; this is the one sentence for it. A send that was stopped before it ran wins over
/// the last run, because it is what the user just did. Nothing to say is the empty string, which
/// announces nothing.
fn announcement(run: &Run, notice: Option<&SharedString>) -> (SharedString, bool) {
    if let Some(notice) = notice {
        return (notice.clone(), true);
    }
    match run {
        Run::Idle => (SharedString::default(), false),
        Run::Sending => (t!("app.console.status.sending").to_string().into(), false),
        Run::Failed(why) => (why.clone(), true),
        Run::Done {
            status,
            took,
            bytes,
            found,
        } => {
            let mut text = t!(
                "app.console.status.response",
                status = status,
                ms = took.as_millis(),
                size = human_size(*bytes)
            )
            .to_string();
            if let Some(found) = found {
                text.push_str(", ");
                text.push_str(found);
            }
            (text.into(), false)
        }
    }
}

/// The status bar's connection identity: the short text (`host · who`) and a spoken sentence
/// that adds the transport. Empty text means there is nothing worth showing yet.
fn identity_text(id: &es_client::Identity) -> (String, String) {
    use es_client::AuthKind;
    let who = match (id.auth, id.user.is_empty()) {
        (AuthKind::None, _) => t!("app.console.status.no_auth").to_string(),
        (AuthKind::Basic, false) => {
            t!("app.console.status.basic_user", user = id.user.as_str()).to_string()
        }
        (AuthKind::Basic, true) => t!("app.console.status.basic").to_string(),
        (AuthKind::ApiKey, _) => t!("app.console.status.api_key").to_string(),
        (AuthKind::Bearer, _) => t!("app.console.status.bearer").to_string(),
    };
    if id.host.is_empty() {
        return (String::new(), String::new());
    }
    let transport = match (id.https, id.insecure) {
        (true, false) => "HTTPS".to_string(),
        (true, true) => t!("app.console.status.https_unverified").to_string(),
        (false, _) => t!("app.console.status.http_unencrypted").to_string(),
    };
    let spoken = t!(
        "app.console.status.connected_over",
        host = id.host.as_str(),
        transport = transport.as_str(),
        who = who.as_str()
    )
    .to_string();
    (format!("{} · {who}", id.host), spoken)
}

/// The live region that carries [`announcement`] to assistive technology. It is drawn nowhere:
/// the bar already shows the outcome, and this node only reports it as a change of text. Its id
/// stays the same from frame to frame, since a new node would not count as a change.
fn status_region(run: &Run, notice: Option<&SharedString>) -> LiveRegion {
    let (said, urgent) = announcement(run, notice);
    let region = LiveRegion::new("run-announcement", said)
        .absolute()
        .size_0()
        .overflow_hidden();
    if urgent { region.assertive() } else { region }
}

/// The notification id of a request that was stopped before it ran; see [`Console::fail`].
struct FailureNote;

/// The corner radius of the request toolbar's buttons, in logical pixels: a soft rectangle, not a
/// capsule.
const TOOLBAR_RADIUS: f32 = 6.0;

/// The outline width of a hollow button, in logical pixels. A whole pixel is two device pixels on a
/// 2x display, which reads as heavy on a button this small.
const HOLLOW_BORDER: f32 = 0.5;

/// Width shared by Run and Stop, which take turns in one slot. At their natural widths the
/// buttons after them moved each time a request started or finished.
const RUN_SLOT_WIDTH: gpui_kit::Pixels = gpui_kit::px(72.);

/// A hollow button: a `tone` outline and label on no fill, which fills with `tone` under the pointer
/// and turns its label `on_tone`. The kit's outline variant tints its fill at rest and only deepens
/// it on hover, so the outline is the shell's border and the button inside is a custom variant that
/// is transparent until hovered.
fn hollow(button: Button, tone: Hsla, on_tone: Hsla, enabled: bool, cx: &App) -> Div {
    let variant = ButtonCustomVariant::new(cx)
        .foreground(tone)
        .hover(tone)
        .active(tone.opacity(0.85))
        .hover_foreground(on_tone);
    div()
        .flex_none()
        .rounded(gpui_kit::px(TOOLBAR_RADIUS))
        .border(gpui_kit::px(HOLLOW_BORDER))
        .border_color(tone)
        .when(!enabled, |shell| shell.opacity(0.5))
        .child(
            button
                .custom(variant)
                .xsmall()
                // One border width inside the shell, so the two curves stay concentric.
                .rounded(ButtonRounded::Size(gpui_kit::px(TOOLBAR_RADIUS - 1.0))),
        )
}

/// A switch in the request row. Off it is a hollow button like its neighbours; on it is filled
/// with `tone` at rest, the look a hollow button only has under the pointer, so the state reads
/// the same whether it was set with the mouse, the menu or the keyboard. The fill is the shell's:
/// the kit's custom variant tints its resting fill to 20%, which looked like "off" until hovered.
fn switch_button(
    button: Button,
    tone: Hsla,
    on_tone: Hsla,
    on: bool,
    enabled: bool,
    cx: &App,
) -> Div {
    if !on {
        // The same muted outline as Format.
        let theme = cx.theme();
        return hollow(
            button,
            theme.muted_foreground,
            theme.background,
            enabled,
            cx,
        );
    }
    // The button itself stays transparent; only the foreground and a faint press tint are its own.
    let variant = ButtonCustomVariant::new(cx)
        .foreground(on_tone)
        .hover_foreground(on_tone)
        .active(on_tone.opacity(0.15));
    div()
        .flex_none()
        .rounded(gpui_kit::px(TOOLBAR_RADIUS))
        .bg(tone)
        .border(gpui_kit::px(HOLLOW_BORDER))
        .border_color(tone)
        .when(!enabled, |shell| shell.opacity(0.5))
        .child(
            button
                .custom(variant)
                .xsmall()
                .rounded(ButtonRounded::Size(gpui_kit::px(TOOLBAR_RADIUS - 1.0))),
        )
}

/// The notification id of a send that failed with no response. One per window: a later failure
/// replaces the last toast instead of stacking another.
struct SendFailure;

/// Marks a tab key as a Data Browser's, so it cannot equal the name of a saved console.
const BROWSER_PREFIX: &str = "table:";

fn browser_key(target: &str) -> String {
    format!("{BROWSER_PREFIX}{target}")
}

/// The response area of a tab that is not shown, kept so switching back finds it as it was.
struct Pane {
    run: Run,
    hits: Option<Entity<TableState<HitsTable>>>,
    parsed: Option<es_client::Hits>,
    hidden: HashSet<String>,
    sort: Option<(String, ColumnSort)>,
    detail: Option<usize>,
    profile: Option<Entity<ProfileView>>,
    scores: Option<Entity<explain_view::ScoresView>>,
    aggs: Option<Entity<aggs_view::AggsView>>,
    full_body: Option<String>,
    view: View,
    /// The text of the response editor.
    shown: String,
}

/// What the toolbar shows about the cluster the console is talking to.
struct Summary {
    name: SharedString,
    version: SharedString,
    identity: es_client::Identity,
}

/// The rows of the Indices and Aliases folders.
///
/// Indices stay the primary rows. When several indices answer the same alias, their rows are kept
/// adjacent and tagged with a [`Group`], so the tree can rule them apart from the rows above and
/// name the alias once under the run. A single-index alias stays a chip under its index, and the
/// Aliases folder still lists every alias. If an index answers several shared aliases, the first
/// by name decides which run it joins; the others stay chips.
fn target_rows(
    names: Vec<String>,
    aliases: &[String],
    bound: &HashMap<String, Vec<String>>,
    closed: &[String],
    sizes: &HashMap<String, u64>,
    health: &HashMap<String, HealthStatus>,
    docs: &HashMap<String, u64>,
) -> (Vec<Row>, Vec<Row>) {
    let closed: HashSet<&str> = closed.iter().map(String::as_str).collect();
    let indices: Vec<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|n| aliases.binary_search_by(|a| a.as_str().cmp(*n)).is_err())
        .collect();

    // Which alias really joins indices. A one-index alias is just a chip on that index.
    let mut shared: HashMap<&str, Vec<&str>> = HashMap::new();
    for (index, index_aliases) in bound {
        // Closed indices are folded out of the list, so they do not join a visible run.
        if closed.contains(index.as_str()) {
            continue;
        }
        for alias in index_aliases {
            if aliases.binary_search(alias).is_ok() {
                shared
                    .entry(alias.as_str())
                    .or_default()
                    .push(index.as_str());
            }
        }
    }
    shared.retain(|_, members| members.len() >= 2);

    // The alias each index joins. `bound` lists aliases sorted, so the first shared one wins.
    let chosen: HashMap<&str, &str> = indices
        .iter()
        .filter_map(|index| {
            let alias = bound
                .get(*index)?
                .iter()
                .map(String::as_str)
                .find(|alias| shared.get(alias).is_some_and(|members| members.len() >= 2))?;
            Some((*index, alias))
        })
        .collect();

    // A run needs at least two indices after the choice above; the rest fall back to chips.
    let mut runs: HashMap<&str, Vec<&str>> = HashMap::new();
    for (index, alias) in &chosen {
        runs.entry(alias).or_default().push(index);
    }
    runs.retain(|_, members| members.len() >= 2);
    let grouped: HashSet<&str> = runs.keys().copied().collect();

    let rows: Vec<Row> = indices
        .iter()
        .map(|index| {
            let group_alias = chosen
                .get(index)
                .copied()
                .filter(|alias| grouped.contains(*alias));
            let aliases = bound
                .get(*index)
                .map(|all| {
                    all.iter()
                        .filter(|alias| Some(alias.as_str()) != group_alias)
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            let group = group_alias.map(|alias| {
                let mut members: Vec<String> = runs
                    .get(alias)
                    .map(|members| members.iter().map(|index| index.to_string()).collect())
                    .unwrap_or_default();
                members.sort();
                Group {
                    alias: alias.to_string(),
                    members,
                }
            });
            Row {
                label: (*index).to_string(),
                text: search_text(index),
                closed: closed.contains(index),
                size: sizes.get(*index).copied(),
                health: health.get(*index).copied(),
                docs: docs.get(*index).copied(),
                aliases,
                group,
            }
        })
        .collect();

    // Keep each run together at the position its first index would take. Group members are
    // index names, so the run reads in the same order as the rest of the list.
    let mut rows: Vec<(String, Row)> = rows
        .into_iter()
        .map(|row| {
            let key = row
                .group
                .as_ref()
                .and_then(|group| group.members.first())
                .cloned()
                .unwrap_or_else(|| row.label.clone());
            (key, row)
        })
        .collect();
    rows.sort_by(|a, b| (a.1.closed, &a.0, &a.1.label).cmp(&(b.1.closed, &b.0, &b.1.label)));
    let rows: Vec<Row> = rows.into_iter().map(|(_, row)| row).collect();

    let alias_rows = aliases
        .iter()
        .map(|alias| Row {
            label: alias.clone(),
            text: search_text(alias),
            ..Default::default()
        })
        .collect();
    (rows, alias_rows)
}

pub struct Console {
    editor: Entity<EditorState>,
    /// The documentation card for the token under the pointer or the caret in the request editor.
    hover_card: Entity<HoverCard>,
    panel: Entity<ConnectPanel>,
    summary: Option<Summary>,
    /// The connected cluster; `None` until a connection succeeds.
    http: Option<Arc<Client>>,
    /// Incremented whenever the connection changes or is dropped. Background work and dialogs
    /// started against a previous connection compare it before acting on the current one.
    generation: u64,
    response: Entity<EditorState>,
    /// The side panel's text. A read-only editor rather than a text element, so the document has
    /// line numbers, folding, selection and the same colors as the Data Browser's detail panel.
    detail_view: Entity<EditorState>,
    detail_paint: Paint,
    /// Set when the last response was a search; it is what the Table view shows.
    hits: Option<Entity<TableState<HitsTable>>>,
    /// The page as parsed, so hiding a column or sorting the table rebuilds it without a request.
    parsed: Option<es_client::Hits>,
    /// Columns the user hid in the Table view; kept across runs of this console.
    hidden: HashSet<String>,
    /// The clicked column and its direction. The console sorts the rows it already has: the
    /// request is the user's, so the rest of the index is not re-queried.
    sort: Option<(String, ColumnSort)>,
    /// The row whose whole document the side panel shows.
    detail: Option<usize>,
    /// The document the panel showed when it closed, drawn while its exit transition runs.
    closing_detail: Option<SharedString>,
    /// The timings in the last response; `None` when it had no `profile`.
    profile: Option<Entity<ProfileView>>,
    /// The score explanations in the last response; `None` when its hits have none.
    scores: Option<Entity<explain_view::ScoresView>>,
    aggs: Option<Entity<aggs_view::AggsView>>,
    /// The whole last response body, for Save; the viewers may show less.
    full_body: Option<String>,
    targets: Entity<ListState<Targets>>,
    /// The tree's filter field. It lives in the tree's header row beside the commands, so it is
    /// not the list's own search box, which can only sit on a row of its own.
    tree_filter: Entity<InputState>,
    /// Saved items and history, shared by every tab; the tree and the history list show the current connection's.
    library: Entity<Library>,
    /// The in-flight catalog read; replaced by the next one.
    catalog: Option<Task<()>>,
    history_list: Entity<ListState<HistoryList>>,
    /// The History dialog's id while it is open. A pick from its list lands asynchronously, and
    /// closing by id leaves any dialog opened above it alone.
    history_dialog: Option<DialogId>,
    view: View,
    /// The window-level page the rail shows. Tabs and the editor belong to `Console` and keep
    /// their state while another page is shown.
    page: Page,
    /// The rail buttons' focus handles, so a page switch can leave focus on the page's button.
    rail_focus: RailFocus,
    /// The Monitoring page. It owns its clock and requests, so hiding the page stops them without
    /// touching the console's tabs, editor or response.
    monitoring: Entity<Monitoring>,
    /// How the editor and the response share their height.
    result_layout: ResultLayout,
    /// The editor/response split, owned here so its sizes survive the other layouts.
    split: Entity<ResizableState>,
    /// Blocks every request that would change the cluster; per session, off at start.
    readonly: bool,
    /// Runs `_search` requests with `profile: true`; per session, off at start. The editor text
    /// is never changed: the flag is added to the copy that is sent.
    profiling: bool,
    /// Runs `_search` requests with `explain: true`; per session, off at start, like `profiling`.
    scoring: bool,
    /// The appearance the user chose; only `System` lets later OS changes through.
    theme: Pref,
    /// Where the choice is remembered, next to the other config files.
    appearance_file: PathBuf,
    /// The bundled color theme the user chose, or `None` for the kit's default light/dark.
    color_theme: Option<SharedString>,
    /// Where the color theme is remembered.
    color_theme_file: PathBuf,
    /// The interface language the user chose; menus and translated labels rebuild from it.
    language: Language,
    /// Where the choice is remembered, next to the other config files.
    language_file: PathBuf,
    /// Diagnostics in the editor text as of the last check; `None` before the first one.
    problems: Option<usize>,
    /// The rows of the editor text the last check flagged, painted as bands with a gutter icon.
    flagged: FlaggedLines,
    /// JSON path at the cursor, as shown in the status bar; empty outside a body.
    crumbs: Vec<es_dsl_core::Seg>,
    /// The request under the cursor, as framed in the editor.
    active_block: Option<Range<usize>>,
    /// Text length when the tint was set; the editor stretches a range when text is typed at its end.
    active_len: usize,
    /// Where each request's line starts (byte offsets), one run control each; the same list the
    /// editor's overlay places them by.
    request_starts: Vec<usize>,
    /// The request line under the cursor, as the title bar's context crumb shows it.
    request_line: SharedString,
    /// The caret the last editor notification reported, to tell a real move from a repaint.
    caret: usize,
    /// The tree line the user last picked. While it is set the title bar names that row's path,
    /// which is where the user just went; opening or switching a tab, or moving the caret to a
    /// request, hands the title bar back to the console.
    tree_crumb: Option<TreeCrumb>,
    run: Run,
    /// Why the last send was stopped before it ran, for the status region: the toast that says it
    /// too is not announced by the kit. Cleared when a request is sent or the tab changes.
    notice: Option<SharedString>,
    /// The in-flight request; dropping it aborts the call.
    sending: Option<Task<()>>,
    index: Arc<Index>,
    client: Arc<LspClient>,
    /// The connected cluster's version: it picks which release's reference pages are linked.
    cluster_version: Option<es_dsl_core::Version>,
    /// Whether the last metadata refresh reached the cluster; drives the connection crumb's dot.
    online: bool,
    /// The tree's width as last dragged. Kept here so closing the tree removes its splitter
    /// without forgetting where the user put it.
    sidebar_width: Pixels,
    /// Whether the tree panel is shown.
    sidebar_open: bool,
    /// The console split's sizes. Its own entity because the group indexes panels by position:
    /// when the tree appears in front of the editor the stored editor width would otherwise be
    /// read as the tree's, so the state is cleared whenever the panel count changes.
    tree_split: Entity<ResizableState>,
    /// Whether the console split currently includes the tree panel.
    tree_shown: bool,
    /// The connected cluster's completion cache, kept for the tree's refresh button.
    meta: Option<es_client::ClusterMeta>,
    /// Dropping it stops refreshing for the previous connection.
    refresh: Option<Task<()>>,
    /// Whether the tree is waiting for the cluster, for the refresh button and the tree's status
    /// line. The 2 second poll never sets it: a spinner every other second is noise.
    tree_sync: TreeSync,
    /// How many metadata passes the refresh loop has started on this connection.
    tree_passes: u64,
    /// The pass count when the wait began. The wait ends with the first pass started after it,
    /// since a pass already running may have read the cluster before the user asked.
    tree_sync_after: u64,
    /// A pending check; replaced (so cancelled) by the next edit.
    lint: Option<Task<()>>,
    /// The config directory, where downloaded indexes are cached.
    config_dir: PathBuf,
    /// Fetching the index of the connected version; replaced, so cancelled, by the next connection.
    schema_load: Option<Task<()>>,
    /// The console the editor shows, which the autosave writes to.
    active: String,
    /// The response area of every tab but the active one, by console name.
    panes: HashMap<String, Pane>,
    /// The Data Browser tabs, by tab key (see [`browser_key`]); each is also in `tabs`.
    browsers: HashMap<String, Entity<DataBrowser>>,
    /// The consoles shown as tabs above the editor, in opening order; `active` is one of them.
    tabs: Vec<String>,
    /// Scroll state of the tab strip, so the active tab can be kept in view when the tabs outgrow
    /// the width.
    tab_scroll: ScrollHandle,
    /// The tab the strip was last scrolled to. The strip follows the active tab only when it
    /// changes, so scrolling by hand or with the arrows is not undone by the next repaint.
    tab_scrolled_to: RefCell<String>,
    /// Whether the last paint showed the scroll arrows. The strip's overflow is only known after
    /// layout, so a frame later it is compared against this and the console repaints on a change.
    tab_overflow: Cell<bool>,
    /// Keys of the tabs closed since the connection was opened, the latest last, so a closed tab
    /// can be brought back. Only the key is kept: a console's text lives in the library and a Data
    /// Browser is rebuilt from its target.
    closed_tabs: Vec<String>,
    paint: Paint,
    /// Colors of the response editor's JSON.
    response_paint: Paint,
    menu_bar: Entity<MenuBar>,
}

impl Console {
    pub fn new(
        text: &str,
        index: Index,
        client: Arc<LspClient>,
        library: Entity<Library>,
        connections: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // `main` applies this before the window exists; doing it first here too keeps a console
        // built directly, as the tests and any future second entry point do, on the remembered
        // language before any component string is built.
        let language_file = connections.with_file_name("language.json");
        let language = Language::load(&language_file);
        language.apply();
        let docs_dir = connections
            .parent()
            .map(PathBuf::from)
            .unwrap_or_default()
            .join("docs");
        // The window button hides to the tray instead of exiting, as Argus does: the Dashboard
        // keeps sampling into the local history. The app menu's Quit (Cmd+Q on macOS) and the
        // tray menu remain the explicit exits.
        window.on_window_should_close(cx, |window, _| {
            #[cfg(windows)]
            if crate::tray::hide(window) {
                return false;
            }
            window.minimize_window();
            false
        });
        let hover_card = cx.new(|_| HoverCard::new(docs_dir));
        let editor = cx.new(|cx| {
            let mut state = EditorState::new(window, cx)
                .language("json")
                .soft_wrap(false)
                .undo_group_interval(UNDO_GROUP_INTERVAL)
                .default_value(text.to_string());
            install(
                &mut state,
                &client,
                &hover_card,
                hover_card.read(cx).hints(),
            );
            state
        });
        // The card is a child of this view's render, so it repaints when the card opens or closes.
        cx.observe(&hover_card, |_, _, cx| cx.notify()).detach();
        cx.subscribe(&editor, |this, _, ev: &InputEvent, cx| match ev {
            InputEvent::Change => {
                // An edit moves the offsets the card's token was found at.
                this.hover_card.update(cx, |card, cx| card.close(cx));
                this.lint(cx);
            }
            InputEvent::Blur => this.hover_card.update(cx, |card, cx| card.close(cx)),
            _ => {}
        })
        .detach();
        // The kit inserts a completion's text verbatim, so a completion that supplies `{}` or `[]`
        // leaves the caret after the closing bracket. Move it between the brackets, where the user
        // continues. Only the completion's own shape (`": {}"` / `": []"`) qualifies; typing `{`
        // already auto-closes with the caret inside and never produces this suffix.
        cx.subscribe(&editor, |this, _, ev: &InputEditsEvent, cx| {
            let Some((edit, after)) = ev.edits().last() else {
                return;
            };
            let inserted = after.slice(edit.start_byte..edit.new_end_byte).to_string();
            if edit.old_end_byte == edit.start_byte
                || !(inserted.ends_with(": {}") || inserted.ends_with(": []"))
            {
                return;
            }
            if this.editor.read(cx).cursor() != edit.new_end_byte {
                return;
            }
            let inside = edit.new_end_byte - 1;
            let editor = this.editor.clone();
            cx.spawn(async move |_, cx| {
                editor.update(cx, |state, cx| state.set_selected_range(inside..inside, cx));
            })
            .detach();
        })
        .detach();
        let paint = Paint::new(&editor, false, cx).with_hints(hover_card.read(cx).hints());
        paint.refresh(text, cx);
        // The collection lives as long as the editor, so its handle is not kept.
        let flagged = FlaggedLines::default();
        let _ = flagged.install(&editor, cx);
        // Any editor notification may be a cursor move, so what depends on the cursor is recomputed
        // and compared; setting a decoration notifies the editor again.
        cx.observe(&editor, |this, editor, cx| {
            let state = editor.read(cx);
            let (text, cursor) = (state.value(), state.cursor());
            let crumbs = es_dsl_core::path_at(&text, cursor);
            // The same resolution as `Request::at`: the request line under the cursor, else the
            // last one above it, else the first in the document. What is highlighted is what a
            // run would send, including when the caret sits above the first request line.
            let spans = es_dsl_core::block_spans(&text);
            let block = spans
                .iter()
                .rev()
                .find(|b| cursor >= b.start)
                .or_else(|| spans.first())
                .cloned();
            let line = block_request_line(&text, block.as_ref());
            // Every request has a run control, so they follow the requests, not only the caret.
            let starts: Vec<usize> = spans.iter().map(|span| span.start).collect();
            let moved_starts = starts != this.request_starts;
            if moved_starts || text.len() != this.active_len {
                this.paint.set_requests(&starts, &text, cx);
            }
            if moved_starts {
                // The controls are built in this view's render, one per start.
                this.request_starts = starts;
                cx.notify();
            }
            if block != this.active_block || text.len() != this.active_len {
                this.paint.set_active(block.clone(), &text, cx);
                this.active_block = block;
                this.active_len = text.len();
            }
            if crumbs != this.crumbs {
                this.crumbs = crumbs;
                cx.notify();
            }
            if line != this.request_line {
                this.request_line = line.into();
                cx.notify();
            }
            // A moved caret means the user is back in the request, even when it stays inside the
            // same block: the title bar follows the editor rather than a line picked in the tree.
            let moved = cursor != this.caret;
            this.caret = cursor;
            if moved && this.tree_crumb.take().is_some() {
                cx.notify();
            }
        })
        .detach();
        let response = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("json")
                .soft_wrap(false)
        });
        let response_paint = Paint::new(&response, true, cx);
        // The Data Browser's detail panel: JSON coloring and soft wrap in a narrow column.
        let detail_view = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("json")
                .soft_wrap(true)
        });
        let detail_paint = Paint::new(&detail_view, true, cx);
        cx.subscribe(&response, |this, response, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                let text = response.read(cx).value().to_string();
                this.response_paint.refresh(&text, cx);
            }
        })
        .detach();
        // The filter is a fixed field at the top of the tree, not a search mode behind an icon:
        // filtering is frequent enough that hiding its box behind a toggle costs a click a time.
        let targets = cx.new(|cx| ListState::new(Targets::default(), window, cx));
        // The tree opens at the console's default width; dragging the splitter reports the rest.
        targets.update(cx, |list, _| {
            list.delegate_mut()
                .set_width(rems(18.0).to_pixels(window.rem_size()), window.rem_size());
        });
        let tree_filter = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t!("app.console.tree.filter_placeholder").to_string())
        });
        cx.subscribe_in(
            &tree_filter,
            window,
            |this, filter, ev: &InputEvent, window, cx| match ev {
                InputEvent::Change => {
                    let query = filter.read(cx).value();
                    this.targets
                        .update(cx, |list, cx| list.set_query(&query, window, cx));
                    // A search highlights its first row without emitting a selection event, so
                    // the title bar would otherwise keep naming the row from before the filter.
                    let path = tree_crumb(this.targets.read(cx).delegate());
                    if path != this.tree_crumb {
                        this.tree_crumb = path;
                        cx.notify();
                    }
                }
                // The list's own search box confirms the highlighted row on Enter; this field is
                // outside the list, so Enter asks it to.
                InputEvent::PressEnter { .. } => {
                    this.targets.update(cx, |list, cx| {
                        if let Some(ix) = list.selected_index() {
                            cx.emit(ListEvent::Confirm(ix));
                        }
                    });
                }
                _ => {}
            },
        )
        .detach();
        let owner = cx.weak_entity();
        targets.update(cx, |list, _| {
            list.delegate_mut()
                .set_menu(std::rc::Rc::new(move |op, name, window, cx| {
                    let _ = owner.update(cx, |this, cx| this.run_tree_op(op, name, window, cx));
                }));
        });
        cx.subscribe_in(
            &targets,
            window,
            |this, list, ev: &ListEvent, window, cx| {
                // Every selection is a place the user went, so the title bar names it until a tab or
                // the editor takes over. A click arrives as `Confirm`, the arrow keys as `Select`.
                match ev {
                    ListEvent::Select(_) | ListEvent::Confirm(_) => {
                        let path = tree_crumb(list.read(cx).delegate());
                        if path != this.tree_crumb {
                            this.tree_crumb = path;
                            cx.notify();
                        }
                    }
                    // Escape drops the highlight; the title bar must not keep naming a line that no
                    // longer reads as selected.
                    ListEvent::Cancel => {
                        if this.tree_crumb.take().is_some() {
                            cx.notify();
                        }
                    }
                }
                if let ListEvent::Confirm(ix) = ev {
                    let (opened, picked, field) = list.update(cx, |list, cx| {
                        let opened = list.delegate_mut().activation(*ix);
                        let picked = if opened {
                            list.delegate_mut().activate(*ix)
                        } else {
                            None
                        };
                        // A field line opens nothing; Enter or a double click puts its path in
                        // the editor instead.
                        let field = if opened {
                            list.delegate().field_path(*ix)
                        } else {
                            None
                        };
                        // Expanding a row or toggling a folder moves the lines below it. Hand the
                        // list back the line the delegate still calls selected, so the highlight
                        // and the keyboard target do not drift apart.
                        let selected = list.delegate().selected_index();
                        list.set_selected_index(selected, window, cx);
                        cx.notify();
                        (opened, picked, field)
                    });
                    if let Some(path) = field {
                        this.insert_field(path, cx);
                    }
                    let label = list
                        .read(cx)
                        .delegate()
                        .selected_path()
                        .and_then(|(_, label, _)| label.map(str::to_string));
                    if let (true, Some((folder, text)), Some(label)) = (opened, picked, label) {
                        match folder {
                            Folder::Consoles => this.open_console(label, text, cx),
                            // A first click only selects; a second click or Enter opens the
                            // object. Indices, aliases and data streams have a Data Browser; the
                            // rest have only a request, which belongs in the REST console.
                            Folder::Indices | Folder::Aliases | Folder::DataStreams => {
                                this.open_browser(label, cx)
                            }
                            _ => this.append_request(text, None, false, cx),
                        }
                    }
                }
            },
        )
        .detach();
        // The kit does not follow the system appearance by itself: apply the remembered choice now
        // and, while it is `System`, on every change.
        let appearance_file = connections.with_file_name("appearance.json");
        let theme = Pref::load(&appearance_file);
        let color_theme_file = connections.with_file_name("color_theme.json");
        themes::register(cx);
        let color_theme = themes::load(&color_theme_file);
        appearance::apply(theme, color_theme.as_ref(), Some(window), cx);
        cx.observe_window_appearance(window, |this, window, cx| {
            if this.theme == Pref::System && this.color_theme.is_none() {
                appearance::apply(this.theme, None, Some(window), cx);
            }
        })
        .detach();
        cx.subscribe(&library, |this, _, ev: &Changed, cx| match ev {
            Changed::Saved => this.refresh_saved(cx),
            Changed::History => this.refresh_history(cx),
        })
        .detach();
        let history_list =
            cx.new(|cx| ListState::new(HistoryList::default(), window, cx).searchable(true));
        // The row's delete button asks the console: the history file belongs to the library, and
        // only the console knows which connection the open dialog shows.
        let owner = cx.entity().downgrade();
        history_list.update(cx, |list, _| {
            list.delegate_mut().set_on_delete(move |entry, cx| {
                if let Some(console) = owner.upgrade() {
                    console.update(cx, |this, cx| this.remove_history(entry.clone(), cx));
                }
            });
        });
        cx.subscribe(&history_list, |this, list, ev: &ListEvent, cx| {
            if let ListEvent::Confirm(ix) = ev {
                let entry = list.read(cx).delegate().entry(*ix).cloned();
                if let Some(e) = entry {
                    let body = e.body.clone().unwrap_or_default();
                    let dialog = this.history_dialog;
                    // Back to the console it was sent from; without one, the current console.
                    if let Some(name) = e.console.as_deref() {
                        this.show_named_console(name.to_string(), cx);
                    }
                    this.append_request(
                        format!("{} {}\n{body}", e.method, e.path),
                        dialog,
                        true,
                        cx,
                    );
                }
            }
        })
        .detach();
        let config_dir = connections.parent().map(PathBuf::from).unwrap_or_default();
        let panel = cx.new(|cx| ConnectPanel::new(connections, window, cx));
        let monitoring = cx.new(|cx| Monitoring::new(window, cx));
        cx.subscribe(&panel, |this, _, done: &Connected, cx| {
            this.connected(done, cx)
        })
        .detach();
        // A saved secret the keychain would not read brings the dialog up with the form filled,
        // so the secret can be typed there instead of the switch ending in a toast.
        cx.subscribe_in(
            &panel,
            window,
            |this, panel, _: &NeedsSecret, window, cx| {
                this.open_connections(None, window, cx);
                panel.update(cx, |panel, cx| panel.focus_secret(window, cx));
            },
        )
        .detach();
        // The editor's draft is restored on startup, so the connection it ran against is too.
        panel.update(cx, |p, cx| p.reconnect_last(window, cx));
        let split = cx.new(|_| ResizableState::default());
        let tree_split = cx.new(|_| ResizableState::default());
        // The editor was built with the restored text but has not notified yet, so the title bar's
        // request line comes from that same text rather than waiting for an event.
        let request_line: SharedString = es_dsl_core::block_at(text, 0)
            .map(|block| block_request_line(text, Some(&block.line)).into())
            .unwrap_or_default();
        Self {
            editor,
            hover_card,
            panel,
            summary: None,
            http: None,
            generation: 0,
            response,
            detail_view,
            detail_paint,
            hits: None,
            parsed: None,
            hidden: HashSet::new(),
            sort: None,
            detail: None,
            closing_detail: None,
            profile: None,
            scores: None,
            aggs: None,
            full_body: None,
            targets,
            tree_filter,
            library,
            catalog: None,
            history_list,
            history_dialog: None,
            view: View::Table,
            page: Page::default(),
            rail_focus: RailFocus::new(cx),
            monitoring,
            result_layout: ResultLayout::Split,
            split,
            tree_split,
            tree_shown: false,
            readonly: false,
            profiling: false,
            scoring: false,
            theme,
            appearance_file,
            color_theme,
            color_theme_file,
            language,
            language_file,
            problems: None,
            flagged,
            crumbs: Vec::new(),
            active_block: None,
            active_len: 0,
            request_starts: Vec::new(),
            request_line,
            caret: 0,
            tree_crumb: None,
            run: Run::Idle,
            notice: None,
            sending: None,
            index: Arc::new(index),
            client,
            cluster_version: None,
            online: false,
            // Narrow enough that the request editor keeps most of the width; the tree's own
            // filter and truncation handle long names.
            sidebar_width: rems(18.0).to_pixels(window.rem_size()),
            sidebar_open: true,
            meta: None,
            refresh: None,
            tree_sync: TreeSync::Idle,
            tree_passes: 0,
            tree_sync_after: 0,
            lint: None,
            config_dir,
            schema_load: None,
            active: saved::AUTO_CONSOLE.into(),
            panes: HashMap::new(),
            browsers: HashMap::new(),
            tabs: vec![saved::AUTO_CONSOLE.into()],
            tab_scroll: ScrollHandle::new(),
            tab_scrolled_to: RefCell::new(String::new()),
            tab_overflow: Cell::new(false),
            closed_tabs: Vec::new(),
            paint,
            response_paint,
            menu_bar: cx
                .new(|cx| MenuBar::new(owned_window_menus(MenuState::default()), menu_icon, cx)),
        }
    }

    /// The open completion menu of the focused editor, if any. Other inputs under the console (the
    /// tree filter, dialogs) keep their own Enter, so callers propagate when this is `None`.
    fn open_menu(&self, window: &Window, cx: &App) -> Option<bool> {
        let editor = self.editor.read(cx);
        editor
            .focus_handle(cx)
            .is_focused(window)
            .then(|| editor.completion_menu_state().open)
    }

    /// Enter takes the highlighted suggestion; with no menu open it is a plain newline.
    fn newline(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.take_suggestion(window, cx);
    }

    /// Tab takes the highlighted suggestion like Enter; with no menu open it indents as before.
    fn accept_completion(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.take_suggestion(window, cx);
    }

    /// Inserts the highlighted suggestion when the menu is open; otherwise the key goes on to the
    /// kit's own handler.
    fn take_suggestion(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.open_menu(window, cx) == Some(true) {
            let enter = Enter {
                secondary: false,
                shift: false,
            };
            let taken = self.editor.update(cx, |state, cx| {
                state.route_overlay_action(Box::new(enter), window, cx)
            });
            if taken {
                // The menu propagates while accepting so a key it ignores still reaches the
                // editor. Here it took the key: without this the same key would also run the
                // kit's newline or indent and change the line under the inserted completion.
                cx.stop_propagation();
                return;
            }
        }
        cx.propagate();
    }

    /// Re-checks the document shortly after the last edit and shows the result as underlines.
    fn lint(&mut self, cx: &mut Context<Self>) {
        // The editor opens its diagnostic bubble on mouse move and leaves it there; a key press
        // means the user is writing, so drop it before it covers the line being typed.
        self.editor
            .update(cx, |state, cx| state.clear_diagnostic_popover(cx));
        // Every text change, typed or set by code, ends up here, so the colors are redone too.
        let text = self.editor.read(cx).value().to_string();
        // Classified on the spot, not after the lint delay: keys would otherwise show the default
        // color first and change once the schema pass lands.
        let keys = es_dsl_core::key_tokens(&self.index, &text, None);
        self.paint.set_custom(&text, keys, cx);
        self.lint = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(LINT_DELAY).await;
            let Ok((text, client)) = this.update(cx, |this, cx| {
                let text = this.editor.read(cx).value().to_string();
                // This task is replaced by every edit, so the draft is saved once typing pauses.
                this.library
                    .update(cx, |library, cx| library.save_draft(text.clone(), cx));
                this.save_active(cx);
                (text, this.client.clone())
            }) else {
                return;
            };
            let sent = text.clone();
            // The client blocks on the server's answer, so keep it off the UI thread.
            let Ok(found) = cx
                .background_spawn(async move { client.diagnose(sent) })
                .await
            else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                let count = found.len();
                let flagged = this.flagged.clone();
                let current = this.editor.update(cx, |state, cx| {
                    // The text moved on while the server worked; the next edit schedules a fresh check.
                    if state.value() != text {
                        return false;
                    }
                    let rope = state.text().clone();
                    // The rows are replaced with the underlines, and the notify below repaints both.
                    flagged.set(&found);
                    if let Some(set) = state.diagnostics_mut() {
                        set.reset(&rope);
                        set.extend(found);
                    }
                    cx.notify();
                    true
                });
                if current {
                    this.problems = Some(count);
                    cx.notify();
                }
            });
        }));
    }

    /// Moves the caret to the first flagged range after it (wrapping around) and opens that
    /// diagnostic's message, so the status bar's problem count leads to the details.
    fn show_next_problem(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |state, cx| {
            let cursor = state.cursor();
            let Some(entry) = state.diagnostics().and_then(|set| {
                set.iter()
                    .find(|entry| entry.range.start > cursor)
                    .or_else(|| set.iter().next())
                    .cloned()
            }) else {
                return;
            };
            let position = state.text().offset_to_position(entry.range.start);
            state.set_cursor_position(position, window, cx);
            state.present_diagnostic(entry, cx);
        });
    }

    /// Runs the request whose line starts at byte `start`: the caret moves onto it, so the outline
    /// and the title bar show what is running, and then it is sent like any request under the caret.
    fn send_at(&mut self, start: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.editor
            .update(cx, |state, cx| state.set_selected_range(start..start, cx));
        self.send(window, cx);
    }

    /// Runs the request under the cursor; a request already in flight is cancelled first.
    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The console's commands stay bound window-wide, but a hidden page must not run a
        // request the user cannot see. Send is the one with side effects; the rest only edit
        // text the user has to reveal first.
        if self.page != Page::Console {
            return;
        }
        // The filter box of a Data Browser shares the key context; its keys are not console keys.
        if self.browsers.contains_key(&self.active) {
            return;
        }
        let Some(http) = self.http.clone() else {
            self.fail(
                window,
                t!("app.console.errors.not_connected").to_string(),
                t!("app.console.errors.choose_connection").to_string(),
                cx,
            );
            return;
        };
        let editor = self.editor.read(cx);
        let Some(mut req) = Request::at(&editor.value(), editor.cursor()) else {
            self.fail(
                window,
                t!("app.console.errors.no_request_title").to_string(),
                t!("app.console.errors.no_request_detail").to_string(),
                cx,
            );
            return;
        };
        if self.readonly && es_dsl_core::is_write(&req.method, &req.path) {
            self.fail(
                window,
                t!("app.console.errors.readonly_title").to_string(),
                t!("app.console.errors.readonly_detail").to_string(),
                cx,
            );
            return;
        }
        if self.scoring {
            match es_client::explain::derive_scores(&req) {
                Ok(scored) => req = scored,
                // Not a search: nothing has hits to explain, so it runs as written.
                Err(es_client::explain::Refusal::NotQuery) => {}
                Err(es_client::explain::Refusal::BodyNotObject) => {
                    self.fail(
                        window,
                        t!("app.explain.body_not_json_title").to_string(),
                        t!("app.explain.body_not_json_detail").to_string(),
                        cx,
                    );
                    return;
                }
            }
        }
        if self.profiling {
            match es_client::profile::derive_profile(&req) {
                Ok(profiled) => req = profiled,
                // Not a search, so there is nothing to time: it runs as written.
                Err(es_client::profile::Refusal::NotSearch) => {}
                Err(es_client::profile::Refusal::BodyNotObject) => {
                    self.fail(
                        window,
                        t!("app.profile.body_not_json_title").to_string(),
                        t!("app.profile.body_not_json_detail").to_string(),
                        cx,
                    );
                    return;
                }
            }
        }
        match es_dsl_core::danger(&req.method, &req.path, req.body.as_deref()) {
            Some(danger) => self.confirm(req, danger, window, cx),
            None => self.dispatch(http, req, window, cx),
        }
    }

    /// Why a request confirmed in a dialog can no longer run, or `None` when it still can. The
    /// dialog stays open across connection switches, page changes and tab changes, so the checks
    /// `send` made must be repeated against the state the confirm button sees.
    fn confirm_blocked(
        &self,
        generation: u64,
        tab: &str,
        req: &Request,
    ) -> Option<(String, String)> {
        if self.generation != generation {
            return Some((
                t!("app.console.errors.connection_changed_title").to_string(),
                t!("app.console.errors.connection_changed_detail").to_string(),
            ));
        }
        if self.page != Page::Console {
            return Some((
                t!("app.console.errors.console_hidden_title").to_string(),
                t!("app.console.errors.console_hidden_detail").to_string(),
            ));
        }
        if self.active != tab {
            return Some((
                t!("app.console.errors.console_changed_title").to_string(),
                t!("app.console.errors.console_changed_detail").to_string(),
            ));
        }
        if self.readonly && es_dsl_core::is_write(&req.method, &req.path) {
            return Some((
                t!("app.console.errors.readonly_title").to_string(),
                t!("app.console.errors.readonly_detail").to_string(),
            ));
        }
        None
    }

    /// Asks before a destructive request runs; the request is sent only on the confirm button.
    fn confirm(
        &mut self,
        req: Request,
        danger: es_dsl_core::Danger,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let this = cx.entity();
        let line = format!("{} {}", req.method, req.path);
        let generation = self.generation;
        let tab = self.active.clone();
        window.open_alert_dialog(cx, move |alert: AlertDialog, _, _| {
            let (this, req) = (this.clone(), req.clone());
            let tab = tab.clone();
            alert
                .title(danger.title.clone())
                .description(line.clone())
                .ok_text(danger.action)
                .show_cancel(true)
                .on_ok(move |_, window, cx| {
                    let req = req.clone();
                    let tab = tab.clone();
                    this.update(cx, |this, cx| {
                        if let Some((title, message)) = this.confirm_blocked(generation, &tab, &req)
                        {
                            this.fail(window, title, message, cx);
                            return;
                        }
                        let Some(http) = this.http.clone() else {
                            this.fail(
                                window,
                                t!("app.console.errors.not_connected").to_string(),
                                t!("app.console.errors.choose_connection").to_string(),
                                cx,
                            );
                            return;
                        };
                        this.dispatch(http, req, window, cx);
                    });
                    true
                })
        });
    }

    fn dispatch(
        &mut self,
        http: Arc<Client>,
        mut req: Request,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Let the server indent the JSON so the viewer never reorders keys.
        if !req.path.contains("pretty") {
            let sep = if req.path.contains('?') { '&' } else { '?' };
            req.path.push_str(&format!("{sep}pretty"));
        }
        self.remember(&req, cx);
        self.run = Run::Sending;
        self.notice = None;
        // A new send replaces the failure it may be repeating.
        window.remove_notification::<SendFailure>(cx);
        // A new answer should be visible even when the last one was folded away.
        self.result_layout = ResultLayout::Split;
        let started = Instant::now();
        let base = http.base_url().to_string();
        // The switch as it was when this request went out; flipping it while the request is in
        // flight must not change which view its answer opens.
        let profiled = self.profiling;
        let scored = self.scoring;
        let call = http.send(req);
        self.sending = Some(cx.spawn_in(window, async move |this, cx| {
            let result = call.await;
            let took = started.elapsed();
            let (parsed, timings, charts) = match &result {
                Ok(resp) => {
                    let body = resp.body.clone();
                    cx.background_spawn(async move {
                        (
                            es_client::parse_hits(&body),
                            es_client::profile::parse_profile(&body),
                            es_client::aggs::parse_aggs(&body),
                        )
                    })
                    .await
                }
                Err(_) => (None, None, None),
            };
            let _ = this.update_in(cx, |this, window, cx| {
                this.sending = None;
                match result {
                    Ok(resp) => {
                        let bytes = resp.body.len();
                        let shown = resp.body.clone();
                        this.full_body = Some(resp.body);
                        this.response
                            .update(cx, |state, cx| state.set_value(shown.clone(), window, cx));
                        // `set_value` emits no change event, which is what repaints the response;
                        // without this call the body kept the kit's own colors, with keys unpainted.
                        this.response_paint.refresh(&shown, cx);
                        let found = parsed.as_ref().map(|h| match &h.total {
                            Some(t) => t!(
                                "app.console.status.found_of",
                                count = h.rows.len(),
                                total = t
                            )
                            .to_string(),
                            None => {
                                t!("app.console.status.found", count = h.rows.len()).to_string()
                            }
                        });
                        this.parsed = parsed;
                        this.detail = None;
                        this.closing_detail = None;
                        this.rebuild_hits(window, cx);
                        this.profile =
                            timings.map(|report| cx.new(|cx| ProfileView::new(report, cx)));
                        // The timings are what was asked for when Profile is on; a response
                        // that has them without the switch (a hand-written `profile: true`) keeps
                        // its usual first view and offers the tab.
                        this.scores = this.build_scores(cx);
                        this.aggs = charts.map(|aggs| cx.new(|_| aggs_view::AggsView::new(aggs)));
                        // A search that returns no hits (`size: 0`) is asked for its aggregations
                        // alone, so they are what the answer opens on. With hits, the hits stay
                        // first and the charts are one tab away.
                        let only_aggs = this.aggs.is_some()
                            && this.parsed.as_ref().is_none_or(|h| h.rows.is_empty());
                        this.view = if this.profile.is_some() && profiled {
                            View::Profile
                        } else if scored && this.has_scores() {
                            View::Scores
                        } else if only_aggs {
                            View::Aggs
                        } else if this.hits.is_some() {
                            View::Table
                        } else {
                            View::Json
                        };
                        this.run = Run::Done {
                            status: resp.status,
                            took,
                            bytes,
                            found,
                        };
                    }
                    Err(e) => {
                        // The bar keeps a short status; the reason, including the cluster when the
                        // request never reached it, is reported as a toast like the Data Browser's.
                        let message = match e {
                            es_client::Error::Cancelled => {
                                t!("app.console.status.cancelled").to_string()
                            }
                            e => t!(
                                "app.console.status.unreachable",
                                base = base.as_str(),
                                reason = e.reason()
                            )
                            .to_string(),
                        };
                        this.run = Run::Failed(message.clone().into());
                        window.push_notification(
                            Notification::error(message)
                                .title(t!("app.console.status.request_failed").to_string())
                                .id::<SendFailure>(),
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Builds the Table view from the last parsed page: hidden columns left out, the clicked
    /// sort applied to the rows already loaded. The console shows the answer to the request the
    /// user wrote, so neither hiding a column nor sorting sends anything.
    fn rebuild_hits(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.hits = None;
        let Some(parsed) = &self.parsed else {
            return;
        };
        let keep: Vec<usize> = (0..parsed.columns.len())
            .filter(|ix| !self.hidden.contains(&parsed.columns[*ix]))
            .collect();
        let names: Vec<String> = keep.iter().map(|ix| parsed.columns[*ix].clone()).collect();
        let mut order: Vec<usize> = (0..parsed.rows.len()).collect();
        // The sort belongs to a visible column; hiding the sorted one drops it from the view.
        let sorted = self.sort.as_ref().and_then(|(column, sort)| {
            names
                .iter()
                .position(|n| n == column)
                .map(|ix| (keep[ix], *sort))
        });
        if let Some((ix, sort)) = sorted {
            order.sort_by(|a, b| {
                let (ka, kb) = (parsed.kinds[*a][ix], parsed.kinds[*b][ix]);
                let (va, vb) = (&parsed.rows[*a][ix], &parsed.rows[*b][ix]);
                // Two numbers compare as numbers; text ignores case so `Apple` and `apple` stay
                // together. Anything else falls back to the displayed text.
                let cmp = match (ka, kb) {
                    (es_client::CellKind::Number, es_client::CellKind::Number) => va
                        .parse::<f64>()
                        .ok()
                        .zip(vb.parse::<f64>().ok())
                        .and_then(|(a, b)| a.partial_cmp(&b))
                        .unwrap_or_else(|| va.cmp(vb)),
                    _ => va.to_lowercase().cmp(&vb.to_lowercase()),
                };
                match sort {
                    ColumnSort::Descending => cmp.reverse(),
                    _ => cmp,
                }
            });
        }
        let hits = es_client::Hits {
            columns: names,
            rows: order
                .iter()
                .map(|r| keep.iter().map(|c| parsed.rows[*r][*c].clone()).collect())
                .collect(),
            kinds: order
                .iter()
                .map(|r| keep.iter().map(|c| parsed.kinds[*r][*c]).collect())
                .collect(),
            total: parsed.total.clone(),
            took_ms: parsed.took_ms,
            docs: order.iter().map(|r| parsed.docs[*r].clone()).collect(),
        };
        let fields = self.hit_fields(parsed);
        let sort = self.sort.as_ref().map(|(c, s)| (c.clone(), *s));
        let table = HitsTable::new(hits).types(fields.iter()).sorting(
            |_| true,
            sort.as_ref().map(|(c, s)| (c.as_str(), *s)),
            Rc::new({
                let this = cx.entity().downgrade();
                move |name, sort, window, cx| {
                    let _ = this.update(cx, |this, cx| this.sort_hits_by(name, sort, window, cx));
                }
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
            |this, table, ev: &TableEvent, window, cx| {
                // Only the row-number column opens the document; selecting a field cell leaves
                // the side panel as it is.
                let TableEvent::SelectRow(row) = ev else {
                    return;
                };
                let row = *row;
                // Selecting the same row again keeps the panel's selection and scroll position.
                if this.detail == Some(row) {
                    return;
                }
                this.detail = Some(row);
                this.closing_detail = None;
                let text = table
                    .read(cx)
                    .delegate()
                    .doc(row)
                    .unwrap_or_default()
                    .to_string();
                // `set_value` emits no change event, so the colors are refreshed by hand.
                this.detail_view
                    .update(cx, |state, cx| state.set_value(text.clone(), window, cx));
                this.detail_paint.refresh(&text, cx);
                cx.notify();
            },
        )
        .detach();
        self.hits = Some(table);
        cx.notify();
    }

    /// The mapping fields of the indices the loaded hits came from, where they have been read.
    /// The tree's refresh loop fetches the rest, so this sends nothing; the headers gain their
    /// types on a later run rather than holding the table back.
    fn hit_fields(&self, hits: &es_client::Hits) -> Arc<[es_dsl_core::Field]> {
        use es_dsl_core::Fields as _;
        let Some(meta) = &self.meta else {
            return Arc::from([]);
        };
        let Some(ix) = hits.columns.iter().position(|c| c == "_index") else {
            return Arc::from([]);
        };
        let mut seen = HashSet::new();
        let mut fields: Vec<es_dsl_core::Field> = Vec::new();
        for index in hits.rows.iter().map(|r| &r[ix]) {
            if index.is_empty() || !seen.insert(index.clone()) {
                continue;
            }
            for field in meta.fields(index).iter() {
                if !fields.iter().any(|f| f.name == field.name) {
                    fields.push(field.clone());
                }
            }
        }
        Arc::from(fields)
    }

    fn toggle_column(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.hidden.remove(name) {
            self.hidden.insert(name.to_string());
        }
        self.rebuild_hits(window, cx);
    }

    fn show_all_columns(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.hidden.clear();
        self.rebuild_hits(window, cx);
    }

    fn sort_hits_by(
        &mut self,
        column: &str,
        sort: ColumnSort,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sort = (sort != ColumnSort::Default).then(|| (column.to_string(), sort));
        // The rows move, so the open document would belong to a different row.
        self.detail = None;
        self.closing_detail = None;
        self.rebuild_hits(window, cx);
    }

    /// Closes the result side panel, keeping the document it showed so the exit transition can
    /// still draw it after the live selection is gone.
    fn close_detail(&mut self, cx: &mut Context<Self>) {
        self.closing_detail = self.detail.and_then(|ix| {
            let table = self.hits.as_ref()?.read(cx);
            table
                .delegate()
                .doc(ix)
                .map(|d| SharedString::from(d.to_string()))
        });
        self.detail = None;
        cx.notify();
    }

    /// Re-indents the JSON body of the request under the cursor; one undo step reverts it.
    /// Opens the documentation card for the key at the caret, or for its request when the caret is
    /// on no key, already on the whole page: the same answer the pointer resting there gets, one
    /// step further.
    fn open_docs(&mut self, cx: &mut Context<Self>) {
        let (text, cursor) = {
            let state = self.editor.read(cx);
            (state.value(), state.cursor())
        };
        let version = self.cluster_version;
        let answer = es_dsl_core::hover(&self.index, &text, cursor, version).or_else(|| {
            let line = es_dsl_core::block_at(&text, cursor)?.line.start;
            es_dsl_core::hover(&self.index, &text, line, version)
        });
        match answer {
            Some(hover) => {
                let request = hover_card::request_lines(&text, hover.range.start);
                self.hover_card.update(cx, |card, cx| {
                    let asked_at = card.begin();
                    card.show(asked_at, hover.range, request, hover.markdown.into(), cx);
                    card.expand(cx);
                });
            }
            None => {
                // The status region says it; the next send replaces it.
                self.notice = Some(t!("app.console.errors.no_docs").to_string().into());
                cx.notify();
            }
        }
    }

    fn format(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.browsers.contains_key(&self.active) {
            return;
        }
        let editor = self.editor.clone();
        editor.update(cx, |state, cx| {
            let text = state.value().to_string();
            let Some(edit) = es_dsl_core::format_body(&text, state.cursor()) else {
                return;
            };
            let mut out = text;
            out.replace_range(edit.range.clone(), &edit.text);
            state.replace_all(out, window, cx);
            state.set_selected_range(edit.range.start..edit.range.start, cx);
        });
        self.lint(cx);
    }

    /// Asks for a file and writes the whole last response body to it.
    fn save_response(&mut self, cx: &mut Context<Self>) {
        let Some(body) = self.full_body.clone() else {
            return;
        };
        let dir = dirs::download_dir()
            .or_else(dirs::home_dir)
            .unwrap_or_default();
        cx.spawn(async move |this, cx| {
            let asked = cx.update(|cx| cx.prompt_for_new_path(&dir, Some("response.json")));
            // Cancelled, or no file dialog on this platform: nothing to write.
            let Ok(Ok(Some(path))) = asked.await else {
                return;
            };
            let path = Self::json_extension(path);
            let written = cx
                .background_spawn(async move { std::fs::write(&path, body) })
                .await;
            if let Err(e) = written {
                let _ = this.update_in(cx, |this, window, cx| {
                    this.fail(
                        window,
                        t!("app.console.errors.could_not_save_response").to_string(),
                        e.to_string(),
                        cx,
                    );
                });
            }
        })
        .detach();
    }

    /// The save panel keeps the name as typed, so a name without an extension would write a JSON
    /// file that neither the file manager nor other tools recognize. A name the user chose is
    /// left alone.
    fn json_extension(path: PathBuf) -> PathBuf {
        if path.extension().is_none_or(|e| e.is_empty()) {
            path.with_extension("json")
        } else {
            path
        }
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        self.sending = None;
        self.run = Run::Idle;
        cx.notify();
    }

    /// Reports a failure that is not a run outcome (a request stopped before it ran, or a response
    /// that could not be written) as a toast. The status bar tracks requests, and the last response
    /// should stay in the panel while the user fixes what the toast points at.
    fn fail(
        &mut self,
        window: &mut Window,
        title: impl Into<SharedString>,
        message: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        let title = title.into();
        let message = message.into();
        // Platforms announce a change of text, so the same failure twice in a row is heard once.
        self.notice = Some(format!("{title}. {message}").into());
        // One toast per kind of failure: pressing send again replaces the toast it already shows
        // rather than piling up copies of the same message.
        window.push_notification(
            Notification::error(message)
                .title(title.clone())
                .id1::<FailureNote>(title),
            cx,
        );
        cx.notify();
    }

    /// Shows the console called `name` in the editor and makes it the one that autosaves.
    fn open_console(&mut self, name: String, text: String, cx: &mut Context<Self>) {
        self.open_console_at(name, text, None, cx);
    }

    /// Opens a console with the caret on `cursor`, a byte offset into `text`. Without one the
    /// caret goes to the first request line, so the title bar names this tab's first request
    /// instead of whatever offset the previous tab's caret lands on. Opening a request from the
    /// tree passes its offset: the request that was just opened is what the title bar should name,
    /// even when the console already contained it and its text did not change.
    fn open_console_at(
        &mut self,
        name: String,
        text: String,
        cursor: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        let editor = self.editor.clone();
        let Some(window) = cx.active_window() else {
            return;
        };
        // The pause before the autosave would otherwise lose the last edits of the console being left.
        self.save_active(cx);
        // A tab is the location now, so the tree's selection no longer names the title bar.
        self.tree_crumb = None;
        if !self.tabs.contains(&name) {
            self.tabs.push(name.clone());
        }
        // A check still waiting would save the old text under the new name.
        self.lint = None;
        // The rows flagged in the old text mean nothing in the new one, and the editor does not
        // move them: they would sit on whatever lines the new text has there until the next check.
        self.flagged.clear();
        let leaving = std::mem::replace(&mut self.active, name.clone());
        let shown = (leaving != name).then(|| self.swap_pane(leaving, &name, cx));
        let response = self.response.clone();
        // Kept to repaint the response once it is written: `set_value` emits no change event.
        let shown_text = shown.clone();
        // The entering pane's open document, restored into the one shared detail editor.
        let doc = self.detail.and_then(|ix| {
            self.hits
                .as_ref()
                .and_then(|table| table.read(cx).delegate().doc(ix).map(str::to_string))
        });
        let detail_view = self.detail_view.clone();
        let shown_doc = doc.clone();
        let cursor = cursor
            .unwrap_or_else(|| es_dsl_core::block_at(&text, 0).map_or(0, |block| block.line.start));
        // Opened from a list click, the window is busy with that event and refuses a direct update,
        // which would leave the old text in the editor; a task runs once the event is done.
        cx.spawn(async move |this, cx| {
            let _ = window.update(cx, |_, window, cx| {
                if let Some(shown) = shown {
                    response.update(cx, |state, cx| state.set_value(shown, window, cx));
                }
                detail_view.update(cx, |state, cx| {
                    state.set_value(doc.unwrap_or_default(), window, cx);
                });
                editor.update(cx, |state, cx| {
                    state.set_value(text, window, cx);
                    state.set_selected_range(cursor..cursor, cx);
                    state.focus(window, cx);
                });
            });
            let _ = this.update(cx, |this, cx| {
                if let Some(text) = &shown_text {
                    this.response_paint.refresh(text, cx);
                }
                this.detail_paint
                    .refresh(shown_doc.as_deref().unwrap_or_default(), cx);
                this.lint(cx)
            });
        })
        .detach();
    }

    /// Parks the response area under `leaving` and brings back `entering`'s, or an empty one.
    /// Returns the text the response editor must show. A request still in flight is cancelled:
    /// its answer would otherwise land in the wrong tab.
    fn swap_pane(&mut self, leaving: String, entering: &str, cx: &mut Context<Self>) -> String {
        self.sending = None;
        self.notice = None;
        // The panel belongs to the tab that was showing it; the entering tab's own detail drives
        // the next frame.
        self.closing_detail = None;
        let run = match std::mem::replace(&mut self.run, Run::Idle) {
            Run::Sending => Run::Idle,
            run => run,
        };
        let pane = Pane {
            run,
            hits: self.hits.take(),
            parsed: self.parsed.take(),
            hidden: std::mem::take(&mut self.hidden),
            sort: self.sort.take(),
            detail: self.detail.take(),
            profile: self.profile.take(),
            scores: self.scores.take(),
            aggs: self.aggs.take(),
            full_body: self.full_body.take(),
            view: self.view,
            shown: self.response.read(cx).value().to_string(),
        };
        // A deleted console leaves nothing behind.
        if !leaving.is_empty() {
            self.panes.insert(leaving, pane);
        }
        let Some(next) = self.panes.remove(entering) else {
            self.view = View::Json;
            return String::new();
        };
        (self.run, self.hits) = (next.run, next.hits);
        (self.profile, self.scores) = (next.profile, next.scores);
        self.aggs = next.aggs;
        (self.parsed, self.sort, self.detail) = (next.parsed, next.sort, next.detail);
        self.hidden = next.hidden;
        (self.full_body, self.view) = (next.full_body, next.view);
        next.shown
    }

    /// Opens the console named after an index or alias: created when new, otherwise the search
    /// request is added at its end.
    fn open_named(&mut self, name: String, cx: &mut Context<Self>) {
        let search = search_text(&name);
        let conn = self.connection_name();
        let text = match self.library.read(cx).console(&conn, &name) {
            Some(old) if old.contains(&search) => old,
            Some(old) => format!("{}\n\n{search}", old.trim_end()),
            None => search.clone(),
        };
        // Put the caret on the request that was opened, not the first in the document: when the
        // console already held it the text does not change, and the title bar would otherwise keep
        // naming whatever request the old caret sat in.
        let at = text.find(&search);
        self.open_console_at(name, text, at, cx);
    }

    /// The index or alias selected in the tree, for the keyboard shortcuts.
    fn selected_target(&self, cx: &Context<Self>) -> Option<String> {
        let list = self.targets.read(cx);
        match list.delegate().selected_name()? {
            (Folder::Indices | Folder::Aliases | Folder::DataStreams, name) => Some(name),
            _ => None,
        }
    }

    /// Opens the Data Browser of an index or alias, or switches to the one already open.
    fn open_browser(&mut self, target: String, cx: &mut Context<Self>) {
        // A closed index has no Data Browser: its document APIs answer 400 until it is reopened.
        // Every entry point funnels here, so a hidden menu item is not the only guard.
        if self.targets.read(cx).delegate().is_closed_index(&target) {
            return;
        }
        let key = browser_key(&target);
        if self.browsers.contains_key(&key) {
            self.activate_browser(key, cx);
            return;
        }
        let (Some(http), Some(window)) = (self.http.clone(), cx.active_window()) else {
            return;
        };
        let meta = self.meta.clone();
        let generation = self.generation;
        // Opened from a list click, the window is busy with that event; see `open_console`.
        cx.spawn(async move |this, cx| {
            let _ = window.update(cx, |_, window, cx| {
                let _ = this.update(cx, |this, cx| {
                    // The connection may have changed before the window was free.
                    if this.generation != generation {
                        return;
                    }
                    let browser = cx
                        .new(|cx| DataBrowser::new(target, http, meta, this.readonly, window, cx));
                    this.browsers.insert(key.clone(), browser);
                    this.activate_browser(key, cx);
                });
            });
        })
        .detach();
    }

    /// Makes the Data Browser tab `key` the shown one; the console it replaces is saved and parked.
    fn activate_browser(&mut self, key: String, cx: &mut Context<Self>) {
        self.save_active(cx);
        // The tab shows a target now; the tree's selected line stops naming the title bar.
        self.tree_crumb = None;
        if !self.tabs.contains(&key) {
            self.tabs.push(key.clone());
        }
        // A check still waiting would save the editor text under the new name.
        self.lint = None;
        let leaving = std::mem::replace(&mut self.active, key.clone());
        if leaving != key {
            self.swap_pane(leaving, &key, cx);
        }
        cx.notify();
    }

    /// Pages the tab strip by most of its visible width; `dir` is -1 for left and 1 for right.
    fn scroll_tabs(&mut self, dir: f32, cx: &mut Context<Self>) {
        let (offset, max) = (self.tab_scroll.offset(), self.tab_scroll.max_offset());
        let step = self.tab_scroll.bounds().size.width * 0.8;
        // The offset runs from 0 (start) down to -max (end).
        let x = (offset.x - step * dir).clamp(-max.x, px(0.));
        self.tab_scroll.set_offset(point(x, offset.y));
        cx.notify();
    }

    /// Switches to the tab called `name`, from the list of all tabs.
    fn select_named_tab(&mut self, name: &str, cx: &mut Context<Self>) {
        if let Some(ix) = self.tabs.iter().position(|t| t == name) {
            self.select_tab(ix, cx);
        }
    }

    /// Switches to the tab at `ix`, loading its saved text.
    fn select_tab(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(name) = self.tabs.get(ix).cloned() else {
            return;
        };
        if self.browsers.contains_key(&name) {
            self.activate_browser(name, cx);
            return;
        }
        // Consoles are stored per connection; with none there is no text to load, and reloading
        // would clear the draft still in the editor.
        if self.summary.is_none() {
            return;
        }
        let text = self
            .library
            .read(cx)
            .console(&self.connection_name(), &name)
            .unwrap_or_default();
        self.open_console(name, text, cx);
    }

    /// Opens an empty console in a new tab. It is saved under its name once it holds a request: an
    /// empty console is never stored, so closing it unused leaves nothing behind.
    fn new_console(&mut self, cx: &mut Context<Self>) {
        // Consoles belong to a connection; without one there is nowhere to store the new one.
        if self.summary.is_none() {
            return;
        }
        let conn = self.connection_name();
        let library = self.library.read(cx);
        let name = next_console_name(|name| {
            self.tabs.iter().any(|t| t == name) || library.console(&conn, name).is_some()
        });
        self.open_console(name, String::new(), cx);
    }

    /// Closes the tab at `ix`; the last one stays. The console itself stays saved in the tree.
    fn close_tab(&mut self, ix: usize, cx: &mut Context<Self>) {
        if self.tabs.len() < 2 || ix >= self.tabs.len() {
            return;
        }
        let closed_active = self.tabs[ix] == self.active;
        self.save_active(cx);
        let closed = self.tabs.remove(ix);
        let browsing = self.browsers.remove(&closed).is_some();
        // A pane holds the whole response body, which is not bounded by the shown length, and a
        // closed tab is rebuilt empty when reopened. Keeping it would grow with every closed tab.
        self.panes.remove(&closed);
        self.remember_closed(closed, browsing, cx);
        if closed_active {
            // The tab is gone: while it is still `active`, the next save would store the editor's
            // text as a console named after it, and a closed Data Browser would show up in the tree.
            self.active.clear();
            self.select_tab(ix.saturating_sub(1), cx);
        } else {
            cx.notify();
        }
    }

    /// Notes a closed tab so it can be reopened. A console is worth bringing back only while its
    /// text is stored: an empty one is never saved, and reopening it would show nothing the user
    /// had.
    fn remember_closed(&mut self, key: String, browser: bool, cx: &Context<Self>) {
        let stored = browser
            || key == saved::AUTO_CONSOLE
            || self
                .library
                .read(cx)
                .console(&self.connection_name(), &key)
                .is_some();
        if !stored {
            return;
        }
        self.closed_tabs.retain(|k| *k != key);
        self.closed_tabs.push(key);
        if self.closed_tabs.len() > CLOSED_TABS_KEPT {
            self.closed_tabs.remove(0);
        }
    }

    /// Brings back the most recently closed tab that can still be shown. One already open again,
    /// or a console deleted or renamed since, is passed over rather than reported.
    fn reopen_closed_tab(&mut self, cx: &mut Context<Self>) {
        // Consoles are stored per connection, and the list is cleared with it.
        if self.summary.is_none() {
            return;
        }
        while let Some(key) = self.closed_tabs.pop() {
            if self.tabs.contains(&key) {
                continue;
            }
            if let Some(target) = key.strip_prefix(BROWSER_PREFIX) {
                self.open_browser(target.to_string(), cx);
                return;
            }
            let text = self.library.read(cx).console(&self.connection_name(), &key);
            if text.is_none() && key != saved::AUTO_CONSOLE {
                continue;
            }
            self.open_console(key, text.unwrap_or_default(), cx);
            return;
        }
    }

    /// Moves the tab called `from` to where `to` stands, so a drag reorders the strip. The shown
    /// tab stays the shown one: only the order changes.
    fn move_tab(&mut self, from: &str, to: &str, cx: &mut Context<Self>) {
        if reorder(&mut self.tabs, from, to) {
            cx.notify();
        }
    }

    /// Closes the tab called `name`; the lookup keeps a button press from depending on an index
    /// that moved since the frame was drawn.
    fn close_named_tab(&mut self, name: &str, cx: &mut Context<Self>) {
        if let Some(ix) = self.tabs.iter().position(|t| t == name) {
            self.close_tab(ix, cx);
        }
    }

    /// Closes every tab but `keep`, which becomes the shown one.
    fn close_other_tabs(&mut self, keep: &str, cx: &mut Context<Self>) {
        let closing = self.tabs.iter().filter(|t| *t != keep).cloned().collect();
        self.close_tabs(closing, keep, cx);
    }

    /// Closes every tab after `name`, which becomes the shown one when the shown tab was among them.
    fn close_tabs_right_of(&mut self, name: &str, cx: &mut Context<Self>) {
        let Some(ix) = self.tabs.iter().position(|t| t == name) else {
            return;
        };
        let closing = self.tabs[ix + 1..].to_vec();
        self.close_tabs(closing, name, cx);
    }

    /// Closes `closing` while `stay` remains. The shown tab is moved to `stay` first when it is
    /// among them: closing it directly would open its neighbour, which may be closed next.
    fn close_tabs(&mut self, closing: Vec<String>, stay: &str, cx: &mut Context<Self>) {
        if closing.contains(&self.active) {
            let Some(ix) = self.tabs.iter().position(|t| t == stay) else {
                return;
            };
            self.select_tab(ix, cx);
            // With no connection chosen there is no text to load and the selection stays put;
            // closing the shown tab then would leave the editor on a tab that is gone.
            if self.active != stay {
                return;
            }
        }
        for name in closing {
            self.close_named_tab(&name, cx);
        }
    }

    /// Moves the selection `step` tabs forward or back, wrapping around the ends.
    fn cycle_tab(&mut self, step: isize, cx: &mut Context<Self>) {
        if self.tabs.len() < 2 {
            return;
        }
        let Some(ix) = self.tabs.iter().position(|t| *t == self.active) else {
            return;
        };
        let next = (ix as isize + step).rem_euclid(self.tabs.len() as isize) as usize;
        self.select_tab(next, cx);
    }

    /// Closes the active tab, if another one remains.
    fn close_active_tab(&mut self, cx: &mut Context<Self>) {
        if let Some(ix) = self.tabs.iter().position(|t| *t == self.active) {
            self.close_tab(ix, cx);
        }
    }

    /// The toolbar switch, the menu item and the action all land here. The switch only decides
    /// what the next Run sends; a response that already has timings keeps its Profile view.
    /// The toolbar switch, the menu item and the action all land here. It only decides what the
    /// next Run sends; the explanations come back inside each hit.
    /// Whether the last response's hits carry explanations.
    fn has_scores(&self) -> bool {
        self.scores.is_some()
    }

    /// The Scores view of the last response, built when its hits carry explanations.
    fn build_scores(&self, cx: &mut Context<Self>) -> Option<Entity<explain_view::ScoresView>> {
        let parsed = self.parsed.as_ref()?;
        let column = |name: &str| parsed.columns.iter().position(|c| c == name);
        let (id, score) = (column("_id"), column("_explanation"));
        score?;
        let rows: Vec<(String, String, String)> = parsed
            .rows
            .iter()
            .zip(&parsed.docs)
            .map(|(row, doc)| {
                let at =
                    |ix: Option<usize>| ix.and_then(|ix| row.get(ix)).cloned().unwrap_or_default();
                (at(id), at(score), doc.clone())
            })
            .collect();
        Some(cx.new(|cx| explain_view::ScoresView::new(rows, cx)))
    }

    fn toggle_scoring(&mut self, cx: &mut Context<Self>) {
        self.scoring = !self.scoring;
        self.refresh_menus(cx);
        cx.notify();
    }

    fn toggle_profiling(&mut self, cx: &mut Context<Self>) {
        self.profiling = !self.profiling;
        self.refresh_menus(cx);
        cx.notify();
    }

    /// The menu item, the toolbar button and the action all land here, so the mode has a single
    /// way to change and every surface redraws together.
    fn toggle_readonly(&mut self, cx: &mut Context<Self>) {
        self.readonly = !self.readonly;
        // The row menus offer or hide cluster writes with the mode.
        let allowed = !self.readonly;
        self.targets.update(cx, |list, cx| {
            list.delegate_mut().set_writes_allowed(allowed);
            cx.notify();
        });
        // Every open Data Browser offers or hides its write controls with the mode too.
        let readonly = self.readonly;
        for browser in self.browsers.values() {
            browser.update(cx, |browser, cx| {
                browser.set_readonly(readonly);
                cx.notify();
            });
        }
        // The menu item carries a check mark for the mode, so it has to be rebuilt with it.
        self.refresh_menus(cx);
        cx.notify();
    }

    /// Folds the response away, leaving only its header row so the editor takes the freed height.
    fn toggle_result_collapsed(&mut self, cx: &mut Context<Self>) {
        self.result_layout = match self.result_layout {
            ResultLayout::Collapsed => ResultLayout::Split,
            _ => ResultLayout::Collapsed,
        };
        cx.notify();
    }

    /// Gives the response the whole height for reading data, or returns to the split.
    fn toggle_result_maximized(&mut self, cx: &mut Context<Self>) {
        self.result_layout = match self.result_layout {
            ResultLayout::Maximized => ResultLayout::Split,
            _ => ResultLayout::Maximized,
        };
        cx.notify();
    }

    fn menu_state(&self) -> MenuState {
        MenuState {
            readonly: self.readonly,
            profiling: self.profiling,
            scoring: self.scoring,
            page: self.page,
        }
    }

    /// Rebuilds both menu bars after anything they show as a check mark or enabled state changes.
    fn refresh_menus(&self, cx: &mut Context<Self>) {
        let state = self.menu_state();
        set_menus(cx, state);
        let menus = owned_window_menus(state);
        self.menu_bar.update(cx, |bar, cx| bar.set_menus(menus, cx));
    }

    /// The appearance currently applied; the Settings page shows it.
    pub(crate) fn appearance(&self) -> Pref {
        self.theme
    }

    /// The interface language currently applied; the Settings page shows it.
    pub(crate) fn language(&self) -> Language {
        self.language
    }

    /// Applies and remembers the interface language. The locale is global state GPUI does not
    /// track, so the menus are rebuilt and every window redrawn here; the dialog the change came
    /// from keeps the labels it was built with until it is reopened.
    pub(crate) fn set_language(&mut self, language: Language, cx: &mut Context<Self>) {
        if self.language == language {
            return;
        }
        self.language = language;
        language.apply();
        let path = self.language_file.clone();
        cx.background_spawn(async move { language.save(&path) })
            .detach();
        self.refresh_menus(cx);
        cx.refresh_windows();
        cx.notify();
    }

    /// Applies and remembers the appearance. The Settings field has no window to hand, which only
    /// matters for following the system on platforms that report the appearance per window.
    pub(crate) fn set_theme(
        &mut self,
        pref: Pref,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if self.theme == pref && self.color_theme.is_none() {
            return;
        }
        self.theme = pref;
        // Picking a mode puts the kit's default for it back: a named theme has a mode of its own.
        self.color_theme = None;
        appearance::apply(pref, None, window, cx);
        let color_path = self.color_theme_file.clone();
        cx.background_spawn(async move { themes::save(&color_path, None) })
            .detach();
        let path = self.appearance_file.clone();
        cx.background_spawn(async move { pref.save(&path) })
            .detach();
        cx.notify();
    }

    /// Shows the theme `key` (a [`Pref`] key or a bundled theme name) without remembering it, for
    /// the Settings dropdown's hover preview. [`Self::restore_theme`] undoes it.
    pub(crate) fn preview_theme(&self, key: &str, cx: &mut Context<Self>) {
        match Pref::from_key(key) {
            Some(pref) => appearance::apply(pref, None, None, cx),
            None => appearance::apply(
                self.theme,
                Some(&SharedString::from(key.to_owned())),
                None,
                cx,
            ),
        }
        cx.refresh_windows();
    }

    /// Puts back the theme the console has chosen, after a preview.
    pub(crate) fn restore_theme(&self, cx: &mut Context<Self>) {
        appearance::apply(self.theme, self.color_theme.as_ref(), None, cx);
        cx.refresh_windows();
    }

    /// The bundled color theme currently applied, if any; the Settings page shows it.
    pub(crate) fn color_theme(&self) -> Option<&SharedString> {
        self.color_theme.as_ref()
    }

    /// Applies and remembers a bundled color theme. Its mode becomes the remembered appearance, so
    /// the Theme field never shows "Follow system" over a dark palette.
    pub(crate) fn set_color_theme(
        &mut self,
        name: SharedString,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let Some(config) = gpui_kit::component::ThemeRegistry::global(cx)
            .themes()
            .get(&name)
            .cloned()
        else {
            return;
        };
        let pref = if config.mode.is_dark() {
            Pref::Dark
        } else {
            Pref::Light
        };
        self.theme = pref;
        self.color_theme = Some(name.clone());
        appearance::apply(pref, Some(&name), window, cx);
        let (appearance_path, color_path) =
            (self.appearance_file.clone(), self.color_theme_file.clone());
        cx.background_spawn(async move {
            pref.save(&appearance_path);
            themes::save(&color_path, Some(&name));
        })
        .detach();
        cx.notify();
    }

    /// Replaces the draft with `text` and focuses the editor, so the next keystroke or `Send`
    /// acts on the example the user picked.
    fn fill_editor(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |state, cx| {
            state.set_value(text, window, cx);
            state.set_selected_range(text.len()..text.len(), cx);
            state.focus(window, cx);
        });
    }

    /// One tab per console: icon, name and a close button. Right-click renames or deletes a saved
    /// console; the active one uses the inset surface, so the strip reads at a glance without a
    /// coloured border.
    fn render_tabs(
        &self,
        surfaces: Surfaces,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let closable = self.tabs.len() > 1;
        let console = cx.entity();
        let theme = cx.theme();
        let (muted, foreground, radius) = (theme.muted_foreground, theme.foreground, theme.radius);
        // Tabs past the width scroll sideways (wheel or trackpad) and the active one is brought
        // into view, so opening or switching to a tab never leaves it clipped.
        if *self.tab_scrolled_to.borrow() != self.active {
            if let Some(ix) = self.tabs.iter().position(|t| *t == self.active) {
                self.tab_scroll.scroll_to_item(ix);
            }
            self.tab_scrolled_to.replace(self.active.clone());
        }
        // The overflow is measured by the previous layout. A frame after this paint, once the
        // strip has been laid out with the current tabs, repaint if the answer changed.
        let overflowing = self.tab_scroll.max_offset().x > px(0.);
        self.tab_overflow.set(overflowing);
        let this = cx.entity();
        window.on_next_frame(move |_, cx| {
            this.update(cx, |this, cx| {
                if (this.tab_scroll.max_offset().x > px(0.)) != this.tab_overflow.get() {
                    cx.notify();
                }
            })
        });
        let strip = div()
            .id("console-tabs")
            .flex()
            .items_center()
            .gap_1()
            .overflow_x_scroll()
            .track_scroll(&self.tab_scroll)
            .children(self.tabs.iter().enumerate().map(|(ix, name)| {
                let browsing = self.browsers.contains_key(name);
                let shown = name.strip_prefix(BROWSER_PREFIX).unwrap_or(name);
                let label = shown.to_string();
                let active = *name == self.active;
                let tab = div()
                    .id(("console-tab", row_id(name)))
                    .test_support()
                    .flex_none()
                    .h(rems(1.75))
                    .px_2()
                    .text_sm()
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded(radius)
                    .text_color(if active { foreground } else { muted })
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| this.select_tab(ix, cx)))
                    // Dropping another tab here takes this tab's place; the lookup is by key because
                    // the strip may have changed since the drag began.
                    .on_drag(
                        DragTab {
                            key: name.clone(),
                            label: SharedString::from(shown.to_string()),
                            icon: if browsing {
                                IconName::Table2
                            } else {
                                IconName::SquareTerminal
                            },
                        },
                        |drag, _, _, cx| cx.new(|_| drag.clone()),
                    )
                    .drag_over::<DragTab>(|style, _, _, cx| style.bg(cx.theme().tokens.drop_target))
                    .on_drop(cx.listener({
                        let to = name.clone();
                        move |this, drag: &DragTab, _, cx| this.move_tab(&drag.key, &to, cx)
                    }))
                    .child(
                        Icon::new(if browsing {
                            IconName::Table2
                        } else {
                            IconName::SquareTerminal
                        })
                        .small()
                        .text_color(if active {
                            foreground
                        } else {
                            muted
                        }),
                    )
                    .child(div().whitespace_nowrap().child(SharedString::from(label)));
                let tab = if active {
                    tab.bg(surfaces.inset)
                } else {
                    tab.hover(|s| s.bg(surfaces.hover))
                };
                let (rename, delete) = (console.clone(), console.clone());
                let (rename_name, delete_name) = (name.clone(), name.clone());
                let target = name.clone();
                let tab = tab.children(closable.then(|| {
                    div()
                        .id(("close-tab", row_id(name)))
                        .test_support()
                        .size_4()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_sm()
                        .text_color(muted)
                        .hover(|s| s.bg(surfaces.hover))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.close_named_tab(&target, cx);
                        }))
                        .child(Icon::new(IconName::Close).size_3())
                }));
                // The default console can be neither renamed nor deleted, and a Data Browser is not
                // a saved console, so only the closing commands apply to them.
                let saved_console = name != saved::AUTO_CONSOLE && !browsing;
                let has_right = ix + 1 < self.tabs.len();
                let (close_menu, close_name) = (console.clone(), name.clone());
                tab.context_menu(move |menu, _, _| {
                    let (rename, rename_name) = (rename.clone(), rename_name.clone());
                    let (delete, delete_name) = (delete.clone(), delete_name.clone());
                    let menu = menu
                        .item(tab_menu_item(
                            t!("app.console.tabs.close").to_string(),
                            &close_menu,
                            &close_name,
                            !closable,
                            Console::close_named_tab,
                        ))
                        .item(tab_menu_item(
                            t!("app.console.tabs.close_others").to_string(),
                            &close_menu,
                            &close_name,
                            !closable,
                            Console::close_other_tabs,
                        ))
                        .item(tab_menu_item(
                            t!("app.console.tabs.close_right").to_string(),
                            &close_menu,
                            &close_name,
                            !has_right,
                            Console::close_tabs_right_of,
                        ));
                    if !saved_console {
                        return menu;
                    }
                    menu.separator()
                        .item(
                            PopupMenuItem::new(t!("app.console.tabs.rename").to_string()).on_click(
                                move |_, window, cx| {
                                    let name = rename_name.clone();
                                    rename.update(cx, |this, cx| {
                                        this.rename_console(name, window, cx)
                                    })
                                },
                            ),
                        )
                        .item(
                            PopupMenuItem::new(t!("app.console.tabs.delete").to_string())
                                .danger()
                                .on_click(move |_, window, cx| {
                                    let name = delete_name.clone();
                                    delete.update(cx, |this, cx| {
                                        this.confirm_delete_console(name, window, cx)
                                    })
                                }),
                        )
                })
                .occlude(true)
                .into_any_element()
            }));
        // The new-console button stays outside the scrolling strip, so it is still there when the
        // tabs outgrow the width. Without a connection there is no console to store a new one in.
        let new_console = Button::new("new-console")
            .ghost()
            .small()
            .icon(IconName::Plus)
            .disabled(self.summary.is_none())
            .tooltip(
                t!(
                    "app.console.tabs.new_console_shortcut",
                    shortcut = NEW_CONSOLE_SHORTCUT
                )
                .to_string(),
            )
            .accessibility_label(t!("app.console.tabs.new_console").to_string())
            .on_click(cx.listener(|this, _, _, cx| this.new_console(cx)));
        // Postman-style overflow controls: arrows that page the strip, and a list of every tab
        // for jumping straight to one. They exist only while the tabs do not fit.
        let page = |id: &'static str, icon: IconName, label: String, dir: f32| {
            Button::new(id)
                .ghost()
                .small()
                .icon(icon)
                .accessibility_label(label)
                .on_click(cx.listener(move |this, _, _, cx| this.scroll_tabs(dir, cx)))
        };
        let tab_list = {
            let (console, tabs, active) = (console.clone(), self.tabs.clone(), self.active.clone());
            Button::new("tab-list")
                .ghost()
                .small()
                .icon(IconName::ChevronDown)
                .tooltip(t!("app.console.tabs.all_tabs").to_string())
                .accessibility_label(t!("app.console.tabs.all_tabs").to_string())
                .dropdown_menu(move |menu, _, _| {
                    tabs.iter().fold(menu, |menu, name| {
                        let shown = name.strip_prefix(BROWSER_PREFIX).unwrap_or(name);
                        let item = tab_menu_item(
                            shown.to_string(),
                            &console,
                            name,
                            false,
                            Console::select_named_tab,
                        );
                        menu.item(if *name == active {
                            item.icon(IconName::Check)
                        } else {
                            item
                        })
                    })
                })
        };
        div()
            .flex()
            .items_center()
            .gap_1()
            // The strip takes its content width and only shrinks when the tabs run out of room,
            // so the button follows the last tab instead of sitting at the card's far edge.
            .when(overflowing, |row| {
                row.child(div().flex_none().child(page(
                    "tabs-left",
                    IconName::ChevronLeft,
                    t!("app.console.tabs.scroll_left").to_string(),
                    -1.,
                )))
            })
            .child(strip.min_w_0())
            .when(overflowing, |row| {
                row.child(div().flex_none().child(page(
                    "tabs-right",
                    IconName::ChevronRight,
                    t!("app.console.tabs.scroll_right").to_string(),
                    1.,
                )))
                .child(div().flex_none().child(tab_list))
            })
            .child(div().flex_none().child(new_console))
    }

    fn save_active(&mut self, cx: &mut Context<Self>) {
        let (name, text) = (self.connection_name(), self.editor.read(cx).value());
        // Before a connection is chosen, or after the open console was deleted, there is none to keep.
        // A Data Browser has no text; the editor still holds the console it replaced.
        if !name.is_empty() && !self.active.is_empty() && !self.browsers.contains_key(&self.active)
        {
            let active = self.active.clone();
            self.library.update(cx, |library, cx| {
                library.set_console(&name, &active, &text, cx)
            });
        }
    }

    /// Appends a request to the editor, puts the cursor on its first line and checks the document.
    /// `dialog` is the dialog the request was picked from, closed by id once the append runs. A
    /// Data Browser or the Dashboard in front of the editor gives way to the console first;
    /// appending to a hidden console would look like nothing happened.
    /// With `reuse`, a request the console already holds is not added again: the caret goes to it.
    fn append_request(
        &mut self,
        request: String,
        dialog: Option<DialogId>,
        reuse: bool,
        cx: &mut Context<Self>,
    ) {
        if self.browsers.contains_key(&self.active) {
            self.show_console(cx);
        }
        let editor = self.editor.clone();
        let Some(window) = cx.active_window() else {
            return;
        };
        // A list click delivers its event while the window is being updated, and an update from
        // inside that event would be refused; the task runs once the event is done.
        cx.spawn(async move |this, cx| {
            let _ = window.update(cx, |_, window, cx| {
                if let Some(id) = dialog {
                    window.close_dialog_by_id(id, cx);
                }
                // History can be opened from the Dashboard; the request lands in the console's
                // editor, so the page holding it must come back or the click is invisible.
                let _ = this.update(cx, |this, cx| {
                    if this.page != Page::Console {
                        this.show_page(Page::Console, window, cx);
                    }
                });
                editor.update(cx, |state, cx| {
                    let mut text = state.value().to_string();
                    let held = reuse
                        .then(|| es_client::Request::at(&request, 0))
                        .flatten()
                        .and_then(|wanted| wanted.position_in(&text));
                    if let Some(at) = held {
                        state.set_selected_range(at..at, cx);
                        state.focus(window, cx);
                        return;
                    }
                    if !text.is_empty() && !text.ends_with("\n\n") {
                        text.push_str(if text.ends_with('\n') { "\n" } else { "\n\n" });
                    }
                    let start = text.len();
                    text.push_str(&request);
                    if !request.ends_with('\n') {
                        text.push('\n');
                    }
                    state.set_value(text, window, cx);
                    state.set_selected_range(start..start, cx);
                    state.focus(window, cx);
                });
            });
            // `set_value` emits no change event, so ask for the check by hand.
            let _ = this.update(cx, |this, cx| this.lint(cx));
        })
        .detach();
    }

    /// Brings the console called `name` to the editor: its tab when one is open, otherwise the
    /// saved console opened in a new tab, and when it no longer exists, an empty one under the same
    /// name. The console already shown is left alone, so its unsaved text is not reloaded.
    fn show_named_console(&mut self, name: String, cx: &mut Context<Self>) {
        // Consoles belong to a connection; without one there is nothing to open.
        if self.summary.is_none() || self.browsers.contains_key(&name) || self.active == name {
            return;
        }
        if let Some(ix) = self.tabs.iter().position(|t| *t == name) {
            self.select_tab(ix, cx);
            return;
        }
        let text = self
            .library
            .read(cx)
            .console(&self.connection_name(), &name)
            .unwrap_or_default();
        self.open_console(name, text, cx);
    }

    /// Leaves the Data Browser for the last console tab, so the editor is visible again. A tab
    /// strip holding only browsers gets a fresh console to land in.
    fn show_console(&mut self, cx: &mut Context<Self>) {
        if let Some(ix) = self
            .tabs
            .iter()
            .rposition(|name| !self.browsers.contains_key(name))
        {
            self.select_tab(ix, cx);
            return;
        }
        let name = self.connection_name();
        let text = self
            .library
            .read(cx)
            .console(&name, saved::AUTO_CONSOLE)
            .unwrap_or_default();
        self.open_console(saved::AUTO_CONSOLE.into(), text, cx);
    }

    fn connection_name(&self) -> String {
        self.summary
            .as_ref()
            .map_or(String::new(), |s| s.name.to_string())
    }

    /// Pushes the current connection's history into the list.
    fn refresh_history(&mut self, cx: &mut Context<Self>) {
        let name = self.connection_name();
        let mine = self.library.read(cx).history(&name);
        self.history_list.update(cx, |list, cx| {
            list.delegate_mut().set(mine.into_iter());
            cx.notify();
        });
    }

    fn remember(&mut self, req: &Request, cx: &mut Context<Self>) {
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let entry = Entry {
            connection: self.connection_name(),
            method: req.method.clone(),
            path: req.path.clone(),
            body: req.body.clone(),
            // A Data Browser is not a console: its requests have none to return to.
            console: (!self.browsers.contains_key(&self.active) && !self.active.is_empty())
                .then(|| self.active.clone()),
            at,
            count: 1,
        };
        self.library
            .update(cx, |library, cx| library.record(entry, cx));
    }

    fn clear_history(&mut self, cx: &mut Context<Self>) {
        let name = self.connection_name();
        self.library
            .update(cx, |library, cx| library.clear_history(&name, cx));
    }

    /// Deletes one recorded request, leaving the rest of the connection's history in place.
    fn remove_history(&mut self, entry: Entry, cx: &mut Context<Self>) {
        let name = self.connection_name();
        self.library
            .update(cx, |library, cx| library.remove_history(&name, &entry, cx));
    }

    /// Pushes the current connection's saved items into the tree.
    fn refresh_saved(&mut self, cx: &mut Context<Self>) {
        let name = self.connection_name();
        let library = self.library.read(cx);
        let rows = |kind: Kind| -> Vec<Row> {
            library
                .saved(&name, kind)
                .map(|s| Row {
                    label: s.name.clone(),
                    text: s.text.clone(),
                    ..Default::default()
                })
                .collect()
        };
        let by_kind = [(Folder::Consoles, rows(Kind::Console))];
        self.targets.update(cx, |list, cx| {
            for (folder, rows) in by_kind {
                list.delegate_mut().set(folder, rows);
            }
            cx.notify();
        });
    }

    fn store(&mut self, kind: Kind, text: String, window: &mut Window, cx: &mut Context<Self>) {
        let item = Saved {
            connection: self.connection_name(),
            kind,
            name: saved::name_of(&text),
            text,
            at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
        };
        if !self
            .library
            .update(cx, |library, cx| library.add_saved(item, cx))
        {
            self.fail(
                window,
                t!("app.console.errors.not_saved").to_string(),
                t!("app.console.errors.nothing_to_save").to_string(),
                cx,
            );
        }
    }

    fn save_console(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.editor.read(cx).value().to_string();
        self.store(Kind::Console, text, window, cx);
    }

    /// What a choice in a tree row's menu does to the row called `name`.
    fn run_tree_op(
        &mut self,
        op: ConsoleOp,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The menu disables writes in read-only mode, but a menu opened before the mode changed
        // can still send one; the check belongs where the request would be made.
        if op.is_write() && self.readonly {
            self.fail(
                window,
                t!("app.console.errors.readonly_mode").to_string(),
                t!("app.console.errors.readonly_mode_detail").to_string(),
                cx,
            );
            return;
        }
        match op {
            ConsoleOp::Rename => self.rename_console(name, window, cx),
            ConsoleOp::Delete => self.confirm_delete_console(name, window, cx),
            ConsoleOp::OpenBrowser => self.open_browser(name, cx),
            ConsoleOp::OpenConsole => self.open_named(name, cx),
            ConsoleOp::ToggleFields(folder) => self.toggle_fields(folder, &name, window, cx),
            ConsoleOp::ShowSettings => {
                self.append_request(format!("GET {name}/_settings\n"), None, false, cx)
            }
            ConsoleOp::AddAlias => self.add_alias_dialog(name, window, cx),
            ConsoleOp::RemoveAlias(alias) => self.confirm_remove_alias(name, alias, window, cx),
            ConsoleOp::RemoveAliasEverywhere => {
                self.confirm_remove_alias_everywhere(name, window, cx)
            }
            ConsoleOp::OpenIndex => self.open_index(name, window, cx),
            ConsoleOp::CloseIndex => self.confirm_close_index(name, window, cx),
            ConsoleOp::CreateIndex => self.create_index_dialog(window, cx),
            ConsoleOp::DeleteIndex => self.confirm_delete_index(name, window, cx),
            ConsoleOp::ShowTemplate => self.show_catalog_json(name, false, window, cx),
            ConsoleOp::ShowTask => self.show_catalog_json(name, true, window, cx),
            ConsoleOp::CancelTask => self.confirm_cancel_task(name, window, cx),
            ConsoleOp::ShowRecovery => self.show_recovery(name, window, cx),
            ConsoleOp::FilterByAlias => self.set_tree_filter(&name, window, cx),
            ConsoleOp::CopyName => cx.write_to_clipboard(ClipboardItem::new_string(name)),
        }
    }

    /// Reads one index template or task and shows it in a read-only dialog. `request` is the
    /// row's own request line; anything that is not a read of that kind is refused, so a row can
    /// never turn this into another call.
    fn show_catalog_json(
        &mut self,
        request: String,
        task: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(path) = request.strip_prefix("GET ").map(str::trim) else {
            return;
        };
        let allowed: &[&str] = if task {
            &["_tasks/"]
        } else {
            &["_index_template/", "_template/"]
        };
        if !allowed.iter().any(|prefix| path.starts_with(prefix)) {
            return;
        }
        let Some(http) = self.http.clone() else {
            return;
        };
        let (path, title) = (
            path.to_string(),
            path.rsplit('/').next().unwrap_or_default().to_string(),
        );
        let generation = self.generation;
        cx.spawn_in(window, async move |this, cx| {
            let result = http
                .send(Request {
                    method: "GET".into(),
                    path,
                    body: None,
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.generation != generation {
                    return;
                }
                let failure = if task {
                    t!("app.console.tasks.could_not_read").to_string()
                } else {
                    t!("app.console.templates.could_not_read").to_string()
                };
                match result {
                    Ok(response) if (200..300).contains(&response.status) => {
                        let text = serde_json::from_str::<serde_json::Value>(&response.body)
                            .and_then(|v| serde_json::to_string_pretty(&v))
                            .unwrap_or(response.body);
                        let title = if task {
                            t!("app.console.tasks.title", id = title.as_str()).to_string()
                        } else {
                            t!("app.console.templates.title", name = title.as_str()).to_string()
                        };
                        this.open_read_only_dialog(title, text, "json", window, cx);
                    }
                    Ok(response) => {
                        let reason = es_client::browse::error_reason(&response.body)
                            .unwrap_or_else(|| response.body.chars().take(300).collect());
                        this.fail(
                            window,
                            failure,
                            format!("{}: {reason}", response.status),
                            cx,
                        );
                    }
                    Err(e) => this.fail(window, failure, e.reason(), cx),
                }
            });
        })
        .detach();
    }

    /// A dialog that shows `text` read-only, highlighted as `language`, with Copy and Close.
    fn open_read_only_dialog(
        &mut self,
        title: String,
        text: String,
        language: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .language(language)
                .soft_wrap(true)
        });
        editor.update(cx, |state, cx| state.set_value(text.clone(), window, cx));
        window.open_dialog(cx, move |dialog, _, _| {
            let (editor, copy) = (editor.clone(), text.clone());
            dialog
                .title(title.clone())
                .w(px(720.))
                .child(
                    div()
                        .h(px(420.))
                        .child(Editor::new(&editor).bordered(false).readonly(true).h_full()),
                )
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("template-copy")
                                .small()
                                .label(t!("app.action.copy").to_string())
                                .on_click(move |_, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()))
                                }),
                        )
                        .child(
                            Button::new("template-close")
                                .small()
                                .primary()
                                .label(t!("app.action.close").to_string())
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        ),
                )
        });
    }

    /// Reads the shard recoveries, for the index `name` or, when it is empty, for all of them,
    /// and shows them as a read-only table. It only reads: nothing here moves or retries a shard.
    fn show_recovery(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(http) = self.http.clone() else {
            return;
        };
        let request = es_client::catalog::recovery_request((!name.is_empty()).then_some(&name[..]));
        let generation = self.generation;
        cx.spawn_in(window, async move |this, cx| {
            let result = http.send(request).await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.generation != generation {
                    return;
                }
                let failure = t!("app.console.recovery.could_not_read").to_string();
                match result {
                    Ok(response) if (200..300).contains(&response.status) => {
                        let recovery = es_client::catalog::Recovery::parse(&response.body);
                        let title = if name.is_empty() {
                            t!("app.console.recovery.title_all").to_string()
                        } else {
                            t!("app.console.recovery.title", index = name.as_str()).to_string()
                        };
                        let text = if recovery.rows.is_empty() {
                            t!("app.console.recovery.empty").to_string()
                        } else {
                            let summary = t!(
                                "app.console.recovery.summary",
                                active = recovery.active(),
                                total = recovery.rows.len()
                            )
                            .to_string();
                            format!("{summary}\n\n{}", recovery.render())
                        };
                        this.open_read_only_dialog(title, text, "text", window, cx);
                    }
                    Ok(response) => {
                        let reason = es_client::browse::error_reason(&response.body)
                            .unwrap_or_else(|| response.body.chars().take(300).collect());
                        this.fail(
                            window,
                            failure,
                            format!("{}: {reason}", response.status),
                            cx,
                        );
                    }
                    Err(e) => this.fail(window, failure, e.reason(), cx),
                }
            });
        })
        .detach();
    }

    /// Asks before cancelling the task a row names; only the confirm button sends the request.
    fn confirm_cancel_task(
        &mut self,
        request: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = request
            .strip_prefix("GET _tasks/")
            .filter(|id| es_client::manage::is_task_id(id))
            .map(str::to_string)
        else {
            return;
        };
        let this = cx.entity();
        let generation = self.generation;
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (this, id) = (this.clone(), id.clone());
            alert
                .title(t!("app.console.tasks.cancel_title", id = id.as_str()).to_string())
                .description(t!("app.console.tasks.cancel_detail").to_string())
                .ok_text(t!("app.console.tasks.cancel_button").to_string())
                .ok_variant(ButtonVariant::Danger)
                .show_cancel(true)
                .on_ok(move |_, window, cx| {
                    this.update(cx, |this, cx| {
                        if this.generation == generation {
                            this.cancel_task(id.clone(), window, cx);
                        }
                    });
                    true
                })
        });
    }

    fn cancel_task(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(http) = self.http.clone() else {
            return;
        };
        let target = id.clone();
        let call = async move { es_client::manage::cancel_task(&http, &target).await };
        self.apply_write(
            call,
            t!("app.console.tasks.cancelled", id = id.as_str()).to_string(),
            t!("app.console.tasks.could_not_cancel").to_string(),
            window,
            cx,
        );
    }

    /// Puts `text` in the tree's filter field and narrows the tree to it. Setting a field's value
    /// emits no change event, so the list and the title bar are told by hand.
    fn set_tree_filter(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.tree_filter
            .update(cx, |state, cx| state.set_value(text, window, cx));
        self.targets
            .update(cx, |list, cx| list.set_query(text, window, cx));
        self.tree_crumb = tree_crumb(self.targets.read(cx).delegate());
        cx.notify();
    }

    /// Shows or hides the tree. Key bindings are dispatched from the focused node, so hiding the
    /// tree while it holds the focus would leave the window with none and every shortcut, the
    /// command palette included, would stop working; the focus goes back to the editor first.
    fn toggle_tree(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_open = !self.sidebar_open;
        if !self.sidebar_open {
            let in_tree = self
                .tree_filter
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
                || self.targets.read(cx).focus_handle(cx).is_focused(window);
            if in_tree {
                self.editor.update(cx, |state, cx| state.focus(window, cx));
            }
        }
        cx.notify();
    }

    /// Moves focus to the tree's filter field with its text selected, so typing replaces it.
    fn focus_tree_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.http.is_none() || !self.sidebar_open || self.page != Page::Console {
            return;
        }
        self.tree_filter.update(cx, |state, cx| {
            state.focus(window, cx);
            state.select_all(window, cx);
        });
    }

    /// Puts a mapping field's path in the editor, replacing the selection or, without one,
    /// inserting at the caret, and leaves the caret after it with the editor focused. The path
    /// is quoted unless the caret is already inside a string, see [`field_insertion`]. This is
    /// editor text only, so it stays available in readonly mode. A Data Browser or the Dashboard
    /// in front of the editor gives way to the console first.
    fn insert_field(&mut self, path: String, cx: &mut Context<Self>) {
        if self.browsers.contains_key(&self.active) {
            self.show_console(cx);
        }
        let editor = self.editor.clone();
        let Some(window) = cx.active_window() else {
            return;
        };
        // The click that sent this is still being delivered to the window; see `append_request`.
        cx.spawn(async move |this, cx| {
            let _ = window.update(cx, |_, window, cx| {
                let _ = this.update(cx, |this, cx| {
                    if this.page != Page::Console {
                        this.show_page(Page::Console, window, cx);
                    }
                });
                editor.update(cx, |state, cx| {
                    let text = field_insertion(&state.value(), state.selected_range().start, &path);
                    state.replace(text, window, cx);
                    state.focus(window, cx);
                });
            });
            let _ = this.update(cx, |this, cx| this.lint(cx));
        })
        .detach();
    }

    /// Asks for an alias name, then adds it to `index`. The dialog closes when the name is taken;
    /// the outcome arrives as a toast, so the tree stays usable while the request is in flight.
    fn add_alias_dialog(&mut self, index: String, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t!("app.console.dialogs.alias_placeholder").to_string())
        });
        // The dialog belongs to the connection it was opened on; a switch while it is open must
        // not add the alias to whatever cluster answers now.
        let generation = self.generation;
        // Enter has to do what the button does: the dialog has no footer to submit it.
        let enter_index = index.clone();
        cx.subscribe_in(
            &input,
            window,
            move |this, input, ev: &InputEvent, window, cx| {
                if !matches!(ev, InputEvent::PressEnter { .. }) {
                    return;
                }
                if this.generation != generation {
                    window.close_dialog(cx);
                    return;
                }
                let alias = input.read(cx).value().trim().to_string();
                if alias.is_empty() {
                    return;
                }
                this.add_alias(enter_index.clone(), alias, window, cx);
                window.close_dialog(cx);
            },
        )
        .detach();
        let console = cx.entity();
        let focus = input.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            let (input, console, index) = (input.clone(), console.clone(), index.clone());
            dialog
                .title(t!("app.console.aliases.add_title", index = index.as_str()).to_string())
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            Input::new(&input)
                                .aria_label(t!("app.console.dialogs.alias").to_string()),
                        )
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap_2()
                                .child(
                                    Button::new("add-alias-cancel")
                                        .small()
                                        .label(t!("app.console.dialogs.cancel").to_string())
                                        .on_click(|_, window, cx| window.close_dialog(cx)),
                                )
                                .child(
                                    Button::new("add-alias-ok")
                                        .primary()
                                        .small()
                                        .label(t!("app.console.aliases.add_button").to_string())
                                        .on_click({
                                            let (input, console, index) =
                                                (input.clone(), console.clone(), index.clone());
                                            move |_, window, cx| {
                                                let alias =
                                                    input.read(cx).value().trim().to_string();
                                                if alias.is_empty() {
                                                    return;
                                                }
                                                if console.read(cx).generation != generation {
                                                    window.close_dialog(cx);
                                                    return;
                                                }
                                                console.update(cx, |this, cx| {
                                                    this.add_alias(
                                                        index.clone(),
                                                        alias,
                                                        window,
                                                        cx,
                                                    );
                                                });
                                                window.close_dialog(cx);
                                            }
                                        }),
                                ),
                        ),
                )
        });
        window.defer(cx, move |window, cx| {
            focus.update(cx, |state, cx| state.focus(window, cx))
        });
    }

    /// Sends one write and reports the outcome. A success makes the tree re-read the names and
    /// mappings, so the row reflects the new state on the next refresh tick.
    fn apply_write(
        &mut self,
        call: impl std::future::Future<Output = es_client::Result<es_client::Response>> + 'static,
        success: String,
        failure_title: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let failure_title = failure_title.into();
        let generation = self.generation;
        cx.spawn_in(window, async move |this, cx| {
            let result = call.await;
            let _ = this.update_in(cx, |this, window, cx| {
                // A connection change owns the tree now; the answer is stale.
                if this.generation != generation {
                    return;
                }
                match result {
                    Ok(response) if (200..300).contains(&response.status) => {
                        if let Some(meta) = &this.meta {
                            meta.invalidate();
                        }
                        window.push_notification(Notification::success(success.clone()), cx);
                    }
                    Ok(response) => {
                        let reason = es_client::browse::error_reason(&response.body)
                            .unwrap_or_else(|| response.body.chars().take(300).collect());
                        this.fail(
                            window,
                            failure_title.clone(),
                            format!("{}: {reason}", response.status),
                            cx,
                        );
                    }
                    Err(e) => this.fail(window, failure_title, e.reason(), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn add_alias(
        &mut self,
        index: String,
        alias: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(http) = self.http.clone() else {
            return;
        };
        let (target, name) = (index.clone(), alias.clone());
        let call = async move { es_client::manage::add_alias(&http, &target, &name).await };
        self.apply_write(
            call,
            t!(
                "app.console.aliases.added",
                alias = alias.as_str(),
                index = index.as_str()
            )
            .to_string(),
            t!("app.console.aliases.could_not_add").to_string(),
            window,
            cx,
        );
    }

    /// Asks before removing one alias from one index; only the confirm button sends the request.
    fn confirm_remove_alias(
        &mut self,
        index: String,
        alias: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let this = cx.entity();
        let generation = self.generation;
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (this, index, alias) = (this.clone(), index.clone(), alias.clone());
            alert
                .title(
                    t!(
                        "app.console.aliases.remove_from_index_title",
                        alias = alias.as_str(),
                        index = index.as_str()
                    )
                    .to_string(),
                )
                .description(t!("app.console.aliases.remove_from_index_detail").to_string())
                .ok_text(t!("app.console.aliases.remove_button").to_string())
                .ok_variant(ButtonVariant::Danger)
                .show_cancel(true)
                .on_ok(move |_, window, cx| {
                    this.update(cx, |this, cx| {
                        if this.generation == generation {
                            this.remove_alias(index.clone(), alias.clone(), window, cx);
                        }
                    });
                    true
                })
        });
    }

    fn remove_alias(
        &mut self,
        index: String,
        alias: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(http) = self.http.clone() else {
            return;
        };
        let (target, name) = (index.clone(), alias.clone());
        let call = async move { es_client::manage::remove_alias(&http, &target, &name).await };
        self.apply_write(
            call,
            t!(
                "app.console.aliases.removed_from_index",
                alias = alias.as_str(),
                index = index.as_str()
            )
            .to_string(),
            t!("app.console.aliases.could_not_remove").to_string(),
            window,
            cx,
        );
    }

    /// Asks before removing an alias from every index that answers it, naming the alias once.
    fn confirm_remove_alias_everywhere(
        &mut self,
        alias: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let this = cx.entity();
        let generation = self.generation;
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (this, alias) = (this.clone(), alias.clone());
            alert
                .title(
                    t!(
                        "app.console.aliases.remove_everywhere_title",
                        alias = alias.as_str()
                    )
                    .to_string(),
                )
                .description(t!("app.console.aliases.remove_everywhere_detail").to_string())
                .ok_text(t!("app.console.aliases.remove_button").to_string())
                .ok_variant(ButtonVariant::Danger)
                .show_cancel(true)
                .on_ok(move |_, window, cx| {
                    this.update(cx, |this, cx| {
                        if this.generation == generation {
                            this.remove_alias_everywhere(alias.clone(), window, cx);
                        }
                    });
                    true
                })
        });
    }

    fn remove_alias_everywhere(
        &mut self,
        alias: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(http) = self.http.clone() else {
            return;
        };
        let name = alias.clone();
        let call = async move { es_client::manage::remove_alias_everywhere(&http, &name).await };
        self.apply_write(
            call,
            t!("app.console.aliases.removed", alias = alias.as_str()).to_string(),
            t!("app.console.aliases.could_not_remove").to_string(),
            window,
            cx,
        );
    }

    fn open_index(&mut self, index: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(http) = self.http.clone() else {
            return;
        };
        let target = index.clone();
        let call = async move { es_client::manage::open_index(&http, &target).await };
        self.apply_write(
            call,
            t!("app.console.indices.opened", index = index.as_str()).to_string(),
            t!("app.console.indices.could_not_open").to_string(),
            window,
            cx,
        );
    }

    /// Closing an index is destructive enough to ask first: it stops searches and writes until
    /// the index is reopened.
    fn confirm_close_index(&mut self, index: String, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity();
        let generation = self.generation;
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (this, index) = (this.clone(), index.clone());
            alert
                .title(t!("app.console.indices.close_title", index = index.as_str()).to_string())
                .description(t!("app.console.indices.close_detail").to_string())
                .ok_text(t!("app.console.indices.close_button").to_string())
                .ok_variant(ButtonVariant::Danger)
                .show_cancel(true)
                .on_ok(move |_, window, cx| {
                    this.update(cx, |this, cx| {
                        if this.generation == generation {
                            this.close_index(index.clone(), window, cx);
                        }
                    });
                    true
                })
        });
    }

    fn close_index(&mut self, index: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(http) = self.http.clone() else {
            return;
        };
        let target = index.clone();
        let call = async move { es_client::manage::close_index(&http, &target).await };
        self.apply_write(
            call,
            t!("app.console.indices.closed", index = index.as_str()).to_string(),
            t!("app.console.indices.could_not_close").to_string(),
            window,
            cx,
        );
    }

    /// Asks for the new index's name and, optionally, its shard and replica counts. A name or
    /// number that cannot be used is reported and the dialog stays, so the typing is not lost.
    fn create_index_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let field = |placeholder: String, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| InputState::new(window, cx).placeholder(placeholder))
        };
        let name = field(
            t!("app.console.indices.create_name_placeholder").to_string(),
            window,
            cx,
        );
        let shards = field(
            t!("app.console.indices.create_shards_placeholder").to_string(),
            window,
            cx,
        );
        let replicas = field(
            t!("app.console.indices.create_replicas_placeholder").to_string(),
            window,
            cx,
        );
        // The dialog belongs to the connection it was opened on; a switch while it is open must
        // not create the index on whatever cluster answers now.
        let generation = self.generation;
        let submit = {
            let (name, shards, replicas) = (name.clone(), shards.clone(), replicas.clone());
            move |console: &Entity<Self>, window: &mut Window, cx: &mut App| {
                let (name, shards, replicas) = (
                    name.read(cx).value().trim().to_string(),
                    shards.read(cx).value().trim().to_string(),
                    replicas.read(cx).value().trim().to_string(),
                );
                let close = console.update(cx, |this, cx| {
                    if this.generation != generation {
                        return true;
                    }
                    this.submit_create_index(&name, &shards, &replicas, window, cx)
                });
                if close {
                    window.close_dialog(cx);
                }
            }
        };
        let console = cx.entity();
        {
            let (submit, console) = (submit.clone(), console.clone());
            cx.subscribe_in(&name, window, move |_, _, ev: &InputEvent, window, cx| {
                if matches!(ev, InputEvent::PressEnter { .. }) {
                    submit(&console, window, cx);
                }
            })
            .detach();
        }
        let focus = name.clone();
        window.open_dialog(cx, move |dialog, _, cx| {
            let muted = cx.theme().muted_foreground;
            let (name, shards, replicas) = (name.clone(), shards.clone(), replicas.clone());
            let (submit, console) = (submit.clone(), console.clone());
            dialog
                .title(t!("app.console.indices.create_title").to_string())
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            Input::new(&name)
                                .aria_label(t!("app.console.indices.create_name").to_string()),
                        )
                        .child(
                            div()
                                .flex()
                                .gap_2()
                                .child(div().flex_1().child(Input::new(&shards).aria_label(
                                    t!("app.console.indices.create_shards").to_string(),
                                )))
                                .child(div().flex_1().child(Input::new(&replicas).aria_label(
                                    t!("app.console.indices.create_replicas").to_string(),
                                ))),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child(t!("app.console.indices.create_hint").to_string()),
                        )
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap_2()
                                .child(
                                    Button::new("create-index-cancel")
                                        .small()
                                        .label(t!("app.console.dialogs.cancel").to_string())
                                        .on_click(|_, window, cx| window.close_dialog(cx)),
                                )
                                .child(
                                    Button::new("create-index-ok")
                                        .primary()
                                        .small()
                                        .label(t!("app.console.indices.create_button").to_string())
                                        .on_click(move |_, window, cx| {
                                            submit(&console, window, cx)
                                        }),
                                ),
                        ),
                )
        });
        window.defer(cx, move |window, cx| {
            focus.update(cx, |state, cx| state.focus(window, cx))
        });
    }

    /// Checks what the create dialog holds and sends the request. Returns whether the dialog is
    /// done: `false` after a problem the user can fix by editing.
    fn submit_create_index(
        &mut self,
        name: &str,
        shards: &str,
        replicas: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        use es_client::manage::NameProblem;
        let title = t!("app.console.indices.could_not_create").to_string();
        if let Err(problem) = es_client::manage::check_index_name(name) {
            let detail = match problem {
                NameProblem::Empty => t!("app.console.indices.name_empty").to_string(),
                NameProblem::Uppercase => t!("app.console.indices.name_uppercase").to_string(),
                NameProblem::Forbidden(c) => {
                    t!("app.console.indices.name_forbidden", ch = c.to_string()).to_string()
                }
                NameProblem::Leading(c) => {
                    t!("app.console.indices.name_leading", ch = c.to_string()).to_string()
                }
                NameProblem::Dots => t!("app.console.indices.name_dots").to_string(),
                NameProblem::TooLong => t!("app.console.indices.name_too_long").to_string(),
            };
            self.fail(window, title, detail, cx);
            return false;
        }
        // Empty keeps the cluster's default; anything else must be a whole number in range.
        let count = |text: &str, least: u32| -> Result<Option<u32>, ()> {
            if text.is_empty() {
                return Ok(None);
            }
            text.parse::<u32>()
                .ok()
                .filter(|n| *n >= least)
                .map(Some)
                .ok_or(())
        };
        let Ok(shard_count) = count(shards, 1) else {
            self.fail(
                window,
                title,
                t!("app.console.indices.shards_invalid").to_string(),
                cx,
            );
            return false;
        };
        let Ok(replica_count) = count(replicas, 0) else {
            self.fail(
                window,
                title,
                t!("app.console.indices.replicas_invalid").to_string(),
                cx,
            );
            return false;
        };
        self.create_index(name.to_string(), shard_count, replica_count, window, cx);
        true
    }

    fn create_index(
        &mut self,
        index: String,
        shards: Option<u32>,
        replicas: Option<u32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(http) = self.http.clone() else {
            return;
        };
        let target = index.clone();
        let call =
            async move { es_client::manage::create_index(&http, &target, shards, replicas).await };
        self.apply_write(
            call,
            t!("app.console.indices.created", index = index.as_str()).to_string(),
            t!("app.console.indices.could_not_create").to_string(),
            window,
            cx,
        );
    }

    /// Deleting an index removes its documents for good, so it always asks first and names the
    /// index; only the confirm button sends the request.
    fn confirm_delete_index(&mut self, index: String, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity();
        let generation = self.generation;
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (this, index) = (this.clone(), index.clone());
            alert
                .title(t!("app.console.indices.delete_title", index = index.as_str()).to_string())
                .description(t!("app.console.indices.delete_detail").to_string())
                .ok_text(t!("app.console.indices.delete_button").to_string())
                .ok_variant(ButtonVariant::Danger)
                .show_cancel(true)
                .on_ok(move |_, window, cx| {
                    this.update(cx, |this, cx| {
                        if this.generation == generation {
                            this.delete_index(index.clone(), window, cx);
                        }
                    });
                    true
                })
        });
    }

    fn delete_index(&mut self, index: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(http) = self.http.clone() else {
            return;
        };
        let target = index.clone();
        let call = async move { es_client::manage::delete_index(&http, &target).await };
        self.apply_write(
            call,
            t!("app.console.indices.deleted", index = index.as_str()).to_string(),
            t!("app.console.indices.could_not_delete").to_string(),
            window,
            cx,
        );
    }

    /// Asks before removing the console called `name`: its text is kept nowhere else. Both menus
    /// that offer Delete come here; only the confirm button reaches [`Console::delete_console`].
    fn confirm_delete_console(
        &mut self,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The default console always exists.
        if name == saved::AUTO_CONSOLE {
            return;
        }
        let this = cx.entity();
        window.open_alert_dialog(cx, move |alert: AlertDialog, _, _| {
            let (this, name) = (this.clone(), name.clone());
            alert
                .title(t!("app.console.consoles.delete_title", name = name.as_str()).to_string())
                .description(t!("app.console.consoles.delete_detail").to_string())
                .ok_text(t!("app.console.consoles.delete_button").to_string())
                .show_cancel(true)
                .on_ok(move |_, _, cx| {
                    this.update(cx, |this, cx| this.delete_console(name.clone(), cx));
                    true
                })
        });
    }

    /// Removes the console called `name`, closing its tab.
    fn delete_console(&mut self, name: String, cx: &mut Context<Self>) {
        // The default console always exists.
        if name == saved::AUTO_CONSOLE {
            return;
        }
        let conn = self.connection_name();
        self.panes.remove(&name);
        let was_active = name == self.active;
        // Without this the autosave would write the open console straight back.
        if was_active {
            self.active.clear();
        }
        self.library.update(cx, |library, cx| {
            library.remove_saved(&conn, Kind::Console, &name, cx)
        });
        let Some(ix) = self.tabs.iter().position(|t| *t == name) else {
            return;
        };
        if self.tabs.len() > 1 {
            self.tabs.remove(ix);
            if was_active {
                self.select_tab(ix.saturating_sub(1), cx);
            }
        } else if was_active {
            // The only tab stays, empty; an empty console is never saved, so it stays deleted.
            self.open_console(name, String::new(), cx);
        }
        cx.notify();
    }

    /// Asks for a new name for the console called `old`.
    fn rename_console(&mut self, old: String, window: &mut Window, cx: &mut Context<Self>) {
        // The default console keeps its name, as the autosave and the connection's startup look for it.
        if old == saved::AUTO_CONSOLE {
            return;
        }
        let input = cx.new(|cx| InputState::new(window, cx));
        input.update(cx, |s, cx| s.set_value(old.clone(), window, cx));
        let console = cx.entity();
        window.open_dialog(cx, move |dialog, _, _| {
            let (input, console) = (input.clone(), console.clone());
            let old = old.clone();
            dialog
                .title(t!("app.console.dialogs.rename").to_string())
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            Input::new(&input)
                                .aria_label(t!("app.console.dialogs.name").to_string()),
                        )
                        .child(
                            div().flex().justify_end().child(
                                Button::new("rename-ok")
                                    .primary()
                                    .small()
                                    .label(t!("app.console.dialogs.rename").to_string())
                                    .on_click({
                                        let input = input.clone();
                                        move |_, window, cx| {
                                            let new = input.read(cx).value().trim().to_string();
                                            let new: String = new.chars().take(60).collect();
                                            let (console, old) = (console.clone(), old.clone());
                                            console.update(cx, |this, cx| {
                                                let conn = this.connection_name();
                                                let done =
                                                    this.library.update(cx, |library, cx| {
                                                        library.rename_saved(
                                                            &conn,
                                                            Kind::Console,
                                                            &old,
                                                            &new,
                                                            cx,
                                                        )
                                                    });
                                                // Tabs and the autosave follow the console by name.
                                                if done {
                                                    if let Some(pane) = this.panes.remove(&old) {
                                                        this.panes.insert(new.clone(), pane);
                                                    }
                                                    for t in this
                                                        .tabs
                                                        .iter_mut()
                                                        .chain([&mut this.active])
                                                    {
                                                        if *t == old {
                                                            *t = new.clone();
                                                        }
                                                    }
                                                }
                                                cx.notify();
                                            });
                                            window.close_dialog(cx);
                                        }
                                    }),
                            ),
                        ),
                )
        });
    }

    /// Opens the connections dialog; `start` first resets the form to a blank or copied connection.
    fn open_connections(
        &mut self,
        start: Option<bool>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let panel = self.panel.clone();
        if let Some(copy) = start {
            panel.update(cx, |p, cx| p.start_new(copy, window, cx));
        }
        let id = window.open_dialog(cx, move |dialog, window, _| {
            // The list (12rem) plus the form need more than the default 448px, or the two squeeze together.
            dialog
                .title(t!("app.console.dialogs.connections").to_string())
                .w(rems(45.).to_pixels(window.rem_size()))
                .child(panel.clone())
        });
        self.panel.update(cx, |panel, _| panel.set_dialog(id));
    }

    /// Drops the connection: stops refreshing and cancels whatever is in flight.
    fn disconnect(&mut self, cx: &mut Context<Self>) {
        self.generation = self.generation.wrapping_add(1);
        // Keep the text with the connection it was typed in while that name still exists.
        self.save_active(cx);
        (self.http, self.summary, self.meta) = (None, None, None);
        (self.refresh, self.catalog, self.sending, self.schema_load) = (None, None, None, None);
        self.monitoring
            .update(cx, |monitoring, cx| monitoring.reset(cx));
        (self.online, self.run) = (false, Run::Idle);
        // Tabs, panes and the response belong to the connection. Without one only the default tab
        // remains, so a click cannot load an empty console over the draft; the old response must
        // not linger either.
        self.tabs = vec![saved::AUTO_CONSOLE.into()];
        self.closed_tabs.clear();
        self.active = saved::AUTO_CONSOLE.into();
        self.tree_crumb = None;
        self.panes.clear();
        self.browsers.clear();
        (self.hits, self.full_body) = (None, None);
        (self.parsed, self.sort, self.detail) = (None, None, None);
        self.closing_detail = None;
        self.hidden.clear();
        self.view = View::Json;
        self.tree_sync = TreeSync::Idle;
        self.targets.update(cx, |list, cx| {
            list.delegate_mut().clear();
            list.delegate_mut().set_loading(false);
            cx.notify();
        });
        self.refresh_history(cx);
        cx.notify();
    }

    pub(crate) fn show_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let list = self.history_list.clone();
        let console = cx.entity();
        let dialog = window.open_dialog(cx, move |dialog, window, cx| {
            let console = console.clone();
            let count = list.read(cx).delegate().total();
            let muted = cx.theme().muted_foreground;
            let dialog =
                dialog
                    .title(t!("app.console.dialogs.history").to_string())
                    .w(rems(40.).to_pixels(window.rem_size()))
                    .child(div().h_80().child(List::new(&list).search_placeholder(
                        t!("app.console.dialogs.search_requests").to_string(),
                    )));
            // Clearing is offered only while there is something to clear.
            if count == 0 {
                return dialog;
            }
            dialog.footer(
                DialogFooter::new().child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(div().text_xs().text_color(muted).child(
                            t!("app.console.dialogs.history_count", count = count).to_string(),
                        ))
                        .child(
                            Button::new("clear-history")
                                .small()
                                .icon(IconName::Trash)
                                .label(t!("app.console.dialogs.clear_history").to_string())
                                .tooltip(
                                    t!("app.console.dialogs.clear_history_tooltip").to_string(),
                                )
                                .on_click(move |_, _, cx| {
                                    console.update(cx, |this, cx| this.clear_history(cx))
                                }),
                        ),
                ),
            )
        });
        self.history_dialog = Some(dialog);
    }

    /// Opens the command palette over a snapshot of the console: what it offers is read once, so
    /// a refresh behind the dialog cannot shift the rows under the highlight.
    fn show_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let connected = self.summary.is_some();
        let (indices, aliases) = {
            let list = self.targets.read(cx);
            let targets = list.delegate();
            let names = |folder, alias| {
                targets
                    .rows(folder)
                    .iter()
                    // A closed index cannot back a Data Browser, so do not offer it as a target.
                    .filter(|row| folder != Folder::Indices || !row.closed)
                    .map(|r| (r.label.clone(), alias))
                    .collect::<Vec<_>>()
            };
            (names(Folder::Indices, false), names(Folder::Aliases, true))
        };
        let inputs = palette::Inputs {
            connected,
            readonly: self.readonly,
            page: self.page,
            // A Data Browser fills the console page without a request editor; its keys are not
            // the console's either.
            editor: self.page == Page::Console && !self.browsers.contains_key(&self.active),
            tabs: self.tabs.clone(),
            can_reopen: !self.closed_tabs.is_empty(),
            active_tab: self.active.clone(),
            targets: indices.into_iter().chain(aliases).collect(),
            connections: self.panel.read(cx).names(),
            connection: self.summary.as_ref().map(|s| s.name.to_string()),
        };
        let groups = Rc::new(palette::groups(&inputs));
        let state = cx.new(|cx| CommandState::new(window, cx));
        let console = cx.entity();
        let focus = state.clone();
        window.open_dialog(cx, move |dialog, window, _| {
            let (groups, console) = (groups.clone(), console.clone());
            let picks = groups.clone();
            dialog
                .close_button(false)
                .w(rems(36.).to_pixels(window.rem_size()))
                .child(
                    palette::command_groups(&groups)
                        .into_iter()
                        .fold(Command::new(&state), |command, group| command.group(group))
                        .large()
                        .bordered(false)
                        .placeholder(t!("app.console.dialogs.palette_placeholder").to_string())
                        .max_h(rems(24.))
                        .highlight_matches(true)
                        .empty(|_, _, _| {
                            div()
                                .p_4()
                                .text_sm()
                                .child(t!("app.console.dialogs.nothing_matches").to_string())
                        })
                        .on_confirm(move |ix, window, cx| {
                            let Some(pick) = palette::pick_at(&picks, ix).cloned() else {
                                return;
                            };
                            window.close_dialog(cx);
                            console.update(cx, |this, cx| this.run_pick(pick, window, cx));
                        }),
                )
        });
        window.defer(cx, move |window, cx| {
            focus.update(cx, |state, cx| state.focus(window, cx))
        });
    }

    /// Switches the window between the rail's pages. The console is not torn down when hidden:
    /// its tabs, editor text and in-flight request are still there when the user comes back.
    /// Focus follows the rail button so keys cannot keep reaching the page that is no longer shown.
    pub(crate) fn show_page(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        if self.page == page {
            window.focus(self.rail_focus.page(page), cx);
            return;
        }
        self.page = page;
        // The page owns its sampling clock. Hand it the current connection on every switch (a
        // test or a reconnect may have changed it) and tell it whether it is now visible.
        let (page, http) = (self.page, self.http.clone());
        let name = self.connection_name();
        let connection = (!name.is_empty()).then_some(name.as_str());
        self.monitoring.update(cx, |monitoring, cx| {
            monitoring.set_client(http, connection, cx);
            monitoring.set_active(page == Page::Monitoring, cx);
        });
        // Console-only commands are disabled on the other pages.
        self.refresh_menus(cx);
        window.focus(self.rail_focus.page(page), cx);
        cx.notify();
    }

    /// Does what a confirmed palette row stands for, by calling the same methods the menu and the
    /// keys reach.
    fn run_pick(&mut self, pick: palette::Pick, window: &mut Window, cx: &mut Context<Self>) {
        use palette::{Cmd, Pick};
        // The palette is window-level and stays open across a page switch. A row that needs the
        // console brings it back first, so the result is visible instead of landing in a hidden
        // tab. Tabs and targets do this too: they are how the palette doubles as a switcher.
        if pick.needs_console() && self.page != Page::Console {
            self.show_page(Page::Console, window, cx);
        }
        match pick {
            Pick::Command(cmd) => match cmd {
                Cmd::Send => self.send(window, cx),
                Cmd::Cancel => self.cancel(cx),
                Cmd::Format => self.format(window, cx),
                Cmd::NewConsole => self.new_console(cx),
                Cmd::CloseTab => self.close_active_tab(cx),
                Cmd::ReopenTab => self.reopen_closed_tab(cx),
                Cmd::History => self.show_history(window, cx),
                Cmd::ToggleTree => self.toggle_tree(window, cx),
                Cmd::ToggleReadonly => self.toggle_readonly(cx),
                Cmd::Settings => self.show_settings(window, cx),
                Cmd::Shortcuts => self.show_help(window, cx),
            },
            Pick::Tab(ix) => self.select_tab(ix, cx),
            Pick::Target(name) => self.open_browser(name, cx),
            Pick::Connection(name) => {
                let panel = self.panel.clone();
                panel.update(cx, |p, cx| p.switch_to(&name, window, cx));
            }
        }
    }

    /// Folds or unfolds every block of the editor that has focus: the response when it does,
    /// otherwise the request editor, which is where the menu bar's commands land too.
    fn fold_editor(&mut self, fold: bool, window: &mut Window, cx: &mut Context<Self>) {
        // The filter box of a Data Browser shares the key context; its keys are not console keys.
        if self.browsers.contains_key(&self.active) {
            return;
        }
        let response_focused = self.response.read(cx).focus_handle(cx).is_focused(window);
        let editor = if response_focused {
            &self.response
        } else {
            &self.editor
        };
        editor.update(cx, |state, cx| {
            if fold {
                state.fold_all(cx)
            } else {
                state.unfold_all(cx)
            }
        });
    }

    fn show_help(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.open_dialog(cx, move |dialog, window, cx| {
            // The keys come from the strings the bindings were made with, so this list cannot
            // drift from what actually works.
            let muted = cx.theme().muted_foreground;
            let border = cx.theme().border;
            let surfaces = Surfaces::new(cx.theme());
            let line = |keys: &'static str, what: String| {
                div()
                    .flex()
                    .w_full()
                    .items_center()
                    .gap_3()
                    .py_1p5()
                    .child(div().flex_1().min_w_0().text_sm().child(what))
                    .child(div().flex_none().flex().gap_1().children(key_caps(keys)))
            };
            let group = |id: &'static str,
                         title: String,
                         icon: IconName,
                         rows: Vec<(&'static str, String)>| {
                let aria_label = title.clone();
                div()
                    .id(id)
                    .test_support()
                    .aria_label(aria_label)
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_3()
                    .rounded(cx.theme().radius_lg)
                    .border_1()
                    .border_color(border)
                    .bg(surfaces.header)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(Icon::new(icon).size_4().text_color(muted))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(muted)
                                    .child(title),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .children(rows.into_iter().map(|(keys, what)| line(keys, what))),
                    )
                    .into_any_element()
            };
            let column = |groups: Vec<AnyElement>| {
                div()
                    .w_full()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .children(groups)
            };
            let left = column(vec![
                group(
                    "shortcuts-request",
                    t!("app.console.shortcuts.groups.request").to_string(),
                    IconName::Play,
                    vec![
                        (SEND_KEY, t!("app.console.shortcuts.send").to_string()),
                        (FORMAT_KEY, t!("app.console.shortcuts.format").to_string()),
                        (
                            COMPLETE_KEY,
                            t!("app.console.menu.suggest_completions").to_string(),
                        ),
                    ],
                ),
                group(
                    "shortcuts-tabs",
                    t!("app.console.shortcuts.groups.tabs").to_string(),
                    IconName::SquareTerminal,
                    vec![
                        (
                            NEW_CONSOLE_KEY,
                            t!("app.console.shortcuts.new_console").to_string(),
                        ),
                        (CLOSE_TAB_KEY, t!("app.menu.close_tab").to_string()),
                        (
                            REOPEN_TAB_KEY,
                            t!("app.console.shortcuts.reopen_tab").to_string(),
                        ),
                        (NEXT_TAB_KEY, t!("app.menu.next_tab").to_string()),
                        (PREVIOUS_TAB_KEY, t!("app.menu.previous_tab").to_string()),
                    ],
                ),
            ]);
            let right = column(vec![
                group(
                    "shortcuts-navigation",
                    t!("app.console.shortcuts.groups.navigation").to_string(),
                    IconName::Keyboard,
                    vec![
                        (PALETTE_KEY, t!("app.console.shortcuts.palette").to_string()),
                        (
                            CONSOLE_PAGE_KEY,
                            t!("app.console.shortcuts.console_page").to_string(),
                        ),
                        (
                            MONITORING_PAGE_KEY,
                            t!("app.console.shortcuts.dashboard_page").to_string(),
                        ),
                        (
                            HISTORY_PAGE_KEY,
                            t!("app.console.shortcuts.history").to_string(),
                        ),
                        (
                            SETTINGS_PAGE_KEY,
                            t!("app.console.shortcuts.settings").to_string(),
                        ),
                    ],
                ),
                group(
                    "shortcuts-editor",
                    t!("app.console.shortcuts.groups.editor").to_string(),
                    IconName::TextAlignStart,
                    vec![
                        (HOVER_KEY, t!("app.console.shortcuts.docs").to_string()),
                        (DOCS_KEY, t!("app.console.shortcuts.full_docs").to_string()),
                        (FOLD_KEY, t!("app.console.shortcuts.fold").to_string()),
                        (UNFOLD_KEY, t!("app.console.shortcuts.unfold").to_string()),
                        (
                            FILTER_KEY,
                            t!("app.console.shortcuts.filter_tree").to_string(),
                        ),
                    ],
                ),
            ]);
            dialog
                .title(t!("app.palette.shortcuts").to_string())
                .w(rems(52.).to_pixels(window.rem_size()))
                .child(
                    div()
                        .id("shortcuts-panel")
                        .flex()
                        .w_full()
                        .items_start()
                        .gap_3()
                        .max_h(rems(30.))
                        .pr_1()
                        .overflow_y_scrollbar()
                        .child(left)
                        .child(right),
                )
                .footer(
                    DialogFooter::new().child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(Kbd::label("Esc"))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(t!("app.console.tabs.close")),
                            ),
                    ),
                )
        });
    }

    pub(crate) fn show_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        crate::settings::show(cx.weak_entity(), window, cx);
    }

    fn show_about(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.open_dialog(cx, |dialog, _, _| {
            dialog
                .title(t!("app.console.dialogs.about", app = APP_NAME).to_string())
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .text_sm()
                        .child(
                            t!(
                                "app.console.dialogs.version",
                                version = env!("CARGO_PKG_VERSION")
                            )
                            .to_string(),
                        )
                        .child(t!("app.console.dialogs.about_description").to_string()),
                )
        });
    }

    /// Re-reads the nodes, templates, tasks and pipelines.
    fn load_catalog(&mut self, cx: &mut Context<Self>) {
        let Some(http) = self.http.clone() else {
            return;
        };
        self.catalog = Some(cx.spawn(async move |this, cx| {
            let catalog = Catalog::fetch(&http).await;
            let _ = this.update(cx, |this, cx| {
                let rows = |items: Vec<Item>| -> Vec<Row> {
                    items
                        .into_iter()
                        .map(|i| Row {
                            label: i.label,
                            text: i.request,
                            size: i.size,
                            ..Default::default()
                        })
                        .collect()
                };
                this.targets.update(cx, |list, cx| {
                    let d = list.delegate_mut();
                    d.set(Folder::Nodes, rows(catalog.nodes));
                    d.set(Folder::Templates, rows(catalog.templates));
                    d.set(Folder::Tasks, rows(catalog.tasks));
                    d.set(Folder::Pipelines, rows(catalog.pipelines));
                    cx.notify();
                });
            });
        }));
    }

    /// Reloads everything the tree lists from the cluster.
    fn refresh_tree(&mut self, meta: &es_client::ClusterMeta, cx: &mut Context<Self>) {
        // A reload already under way answers this one; the button is inert meanwhile.
        if self.tree_sync != TreeSync::Idle {
            return;
        }
        meta.invalidate();
        // A manual refresh is also the retry for an expanded row whose mapping read failed.
        for (_, target) in self.targets.read(cx).delegate().expanded_targets() {
            meta.request(&target);
        }
        self.load_catalog(cx);
        self.begin_tree_sync(TreeSync::Refreshing, cx);
        // Without a wake the loop would read on its next tick, up to a poll interval away.
        meta.wake();
    }

    /// Starts waiting for the cluster; the refresh loop ends the wait, see [`Self::tree_pass_done`].
    /// The rows on screen and the selection stay while it lasts.
    fn begin_tree_sync(&mut self, sync: TreeSync, cx: &mut Context<Self>) {
        self.tree_sync = sync;
        self.tree_sync_after = self.tree_passes;
        self.targets.update(cx, |list, cx| {
            if list.delegate_mut().set_loading(sync == TreeSync::Loading) {
                cx.notify();
            }
        });
        cx.notify();
    }

    /// The refresh loop is about to read the cluster. Returns the pass's number.
    fn tree_pass_started(&mut self) -> u64 {
        self.tree_passes += 1;
        self.tree_passes
    }

    /// Pass number `pass` has reached the tree, whether or not the cluster answered. It ends the
    /// wait unless it began before the wait did, in which case the pass after it will.
    fn tree_pass_done(&mut self, pass: u64, cx: &mut Context<Self>) {
        if self.tree_sync == TreeSync::Idle || pass <= self.tree_sync_after {
            return;
        }
        self.tree_sync = TreeSync::Idle;
        self.targets.update(cx, |list, cx| {
            if list.delegate_mut().set_loading(false) {
                cx.notify();
            }
        });
        cx.notify();
    }

    /// Shows or hides an index or alias row's mapping fields. A cached mapping appears at once; a
    /// miss leaves a loading line and records the target, which wakes the metadata loop to fetch it.
    fn toggle_fields(
        &mut self,
        folder: Folder,
        target: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let fields = self
            .meta
            .as_ref()
            .and_then(|meta| match meta.cached(target) {
                Some(fields) => Some(field_rows(&fields)),
                None => {
                    // Reading the cache does not fetch; a miss has to be recorded to be served.
                    meta.request(target);
                    None
                }
            });
        self.targets.update(cx, |list, cx| {
            list.delegate_mut().toggle_fields_in(folder, target, fields);
            // Expanding or collapsing moves the lines below the row; put the highlight back on
            // the line the delegate still names.
            let selected = list.delegate().selected_index();
            list.set_selected_index(selected, window, cx);
            cx.notify();
        });
    }

    /// Switches completion to `index`, the one that matches the connected version.
    fn use_index(
        &mut self,
        index: Index,
        version: es_dsl_core::Version,
        fields: es_client::ClusterMeta,
        cx: &mut Context<Self>,
    ) {
        let shared = Arc::new(index);
        let Ok(client) = LspClient::start(Index::clone(&shared), Some(version), fields) else {
            return;
        };
        self.index = shared;
        self.client = client.clone();
        self.cluster_version = Some(version);
        let card = self.hover_card.clone();
        let hints = card.read(cx).hints();
        self.editor
            .update(cx, |state, _| install(state, &client, &card, hints));
        self.lint(cx);
    }

    /// Takes on `done`'s identity and returns the text its default console should show. `None`
    /// means this is a reconnect to the same cluster, so the open tabs stay.
    ///
    /// Tabs, panes and the response area belong to the connection that produced them: a tab of
    /// the previous connection would resolve its console against `done.name` and open empty.
    fn switch_to(&mut self, done: &Connected, cx: &mut Context<Self>) -> Option<String> {
        // The editor text belongs to the connection being left. Save it before the summary names
        // the new connection, or a pending autosave would store it under `done.name`.
        self.save_active(cx);
        let previous = self.summary.as_ref().map(|s| s.name.to_string());
        let [a, b, c] = done.version;
        self.summary = Some(Summary {
            name: done.name.clone().into(),
            version: format!("Elasticsearch {a}.{b}.{c}").into(),
            identity: done.identity.clone(),
        });
        if previous.as_deref() == Some(done.name.as_str()) {
            return None;
        }
        self.tabs = vec![saved::AUTO_CONSOLE.into()];
        self.closed_tabs.clear();
        self.panes.clear();
        self.browsers.clear();
        self.tree_crumb = None;
        // Empty until `open_console` names the tab, so it does not save the old text under the
        // new connection.
        self.active.clear();
        // The connection's own console comes back; a connection without one keeps the editor text.
        Some(
            match self
                .library
                .read(cx)
                .console(&done.name, saved::AUTO_CONSOLE)
            {
                Some(text) => text,
                None => self.editor.read(cx).value().to_string(),
            },
        )
    }

    /// Restarts completion against the cluster that just answered, and keeps its metadata fresh.
    fn connected(&mut self, done: &Connected, cx: &mut Context<Self>) {
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let started = LspClient::start(
            Index::clone(&self.index),
            Some(done.version),
            done.meta.clone(),
        );
        let Ok(client) = started else { return };
        let text = self.switch_to(done, cx);
        self.client = client.clone();
        self.cluster_version = Some(done.version);
        self.http = Some(done.client.clone());
        self.monitoring.update(cx, |monitoring, cx| {
            monitoring.set_client(Some(done.client.clone()), Some(done.name.as_str()), cx)
        });
        self.online = true;
        self.refresh_history(cx);
        self.refresh_saved(cx);
        self.load_catalog(cx);
        // The first read says `Loading…`; a reconnect that still has rows says `Refreshing…`.
        self.tree_passes = 0;
        let empty = [Folder::Indices, Folder::Aliases, Folder::DataStreams]
            .into_iter()
            .all(|folder| self.targets.read(cx).delegate().rows(folder).is_empty());
        self.begin_tree_sync(
            if empty {
                TreeSync::Loading
            } else {
                TreeSync::Refreshing
            },
            cx,
        );
        if let Some(text) = text {
            self.open_console(saved::AUTO_CONSOLE.into(), text, cx);
        }
        // `open_console` needs a window; without one the default console is still the one to save.
        if self.active.is_empty() {
            self.active = saved::AUTO_CONSOLE.into();
        }
        let card = self.hover_card.clone();
        let hints = card.read(cx).hints();
        self.editor
            .update(cx, |state, _| install(state, &client, &card, hints));
        self.lint(cx);
        let (dir, version, fields) = (self.config_dir.clone(), done.version, done.meta.clone());
        self.schema_load = Some(cx.spawn(async move |this, cx| {
            let loaded = cx.background_spawn(schema_source::load(dir, version)).await;
            let Some(index) = loaded else { return };
            let _ = this.update(cx, |this, cx| {
                // A connection made while the index was loading owns the completion state now.
                if this.generation == generation {
                    this.use_index(index, version, fields, cx);
                }
            });
        }));
        let (http, meta) = (done.client.clone(), done.meta.clone());
        self.meta = Some(meta.clone());
        self.refresh = Some(cx.spawn(async move |this, cx| {
            let mut tick = 0u32;
            loop {
                // Nothing is polled while the app is in the background or the Console page is
                // hidden; the first tick back catches up.
                if cx.update(|cx| cx.active_window().is_none()) {
                    cx.background_executor().timer(REFRESH_EVERY).await;
                    continue;
                }
                match this.update(cx, |this, _| this.page == Page::Console) {
                    Ok(true) => {}
                    Ok(false) => {
                        cx.background_executor().timer(REFRESH_EVERY).await;
                        continue;
                    }
                    Err(_) => return,
                }
                let Ok(pass) = this.update(cx, |this, _| this.tree_pass_started()) else {
                    return;
                };
                // A failed refresh keeps the previous data; the next tick retries.
                let reached = meta.refresh(&http).await.is_ok();
                let streams = meta.data_streams();
                let stream_names: HashSet<&str> =
                    streams.iter().map(|stream| stream.name.as_str()).collect();
                // `names` offers data streams too, because they are valid index expressions; the
                // tree lists them in a folder of their own, not among the indices.
                let names = es_dsl_core::Fields::names(&meta)
                    .into_iter()
                    .filter(|name| !stream_names.contains(name.as_str()))
                    .collect();
                let aliases = es_dsl_core::Fields::aliases(&meta);
                let closed = meta.closed();
                let sizes = meta.sizes();
                let health = meta.health();
                let docs = meta.docs();
                let bound = meta.bound_aliases();
                let (indices, aliases) =
                    target_rows(names, &aliases, &bound, &closed, &sizes, &health, &docs);
                let streams = streams
                    .into_iter()
                    .map(|stream| Row {
                        label: stream.name.clone(),
                        text: search_text(&stream.name),
                        health: Some(stream.health).filter(|h| *h != HealthStatus::Unknown),
                        ..Default::default()
                    })
                    .collect();
                let alive = this.update(cx, |this, cx| {
                    if this.online != reached {
                        this.online = reached;
                        cx.notify();
                    }
                    this.targets.update(cx, |list, cx| {
                        let d = list.delegate_mut();
                        let mut changed = d.set(Folder::Indices, indices)
                            | d.set(Folder::Aliases, aliases)
                            | d.set(Folder::DataStreams, streams);
                        // An expanded row shows the mapping the refresh loop fetched. Reading the
                        // cache does not ask for anything, so a failed fetch is retried only when
                        // the user collapses and reopens the row, not on every tick.
                        for (folder, target) in d.expanded_targets() {
                            let fields = meta.cached(&target).map(|fields| field_rows(&fields));
                            let failed = fields.is_none() && meta.failed(&target);
                            changed |= d.set_fields(folder, &target, fields);
                            if failed {
                                changed |= d.set_fields_failed(folder, &target);
                            }
                        }
                        if changed {
                            cx.notify();
                        }
                    });
                    this.tree_pass_done(pass, cx);
                });
                if alive.is_err() {
                    return;
                }
                tick += 1;
                if tick.is_multiple_of(CATALOG_EVERY) {
                    let _ = this.update(cx, |this, cx| this.load_catalog(cx));
                }
                // Completion wakes this loop when it asks for a mapping the cache lacks, so the
                // first request against a new target waits for a round trip, not a full tick.
                let timer = Box::pin(cx.background_executor().timer(REFRESH_EVERY));
                let _ = futures::future::select(timer, Box::pin(meta.wanted())).await;
            }
        }));
    }
}

/// A line of the tree as a path: its folder and, for a row, its name. The folder line itself has
/// no name, so the title bar shows the folder alone while it is selected.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TreeCrumb {
    folder: Folder,
    label: Option<SharedString>,
    /// The field under `label`: the selected line belongs to an expansion, so the index has to
    /// stay in the path instead of being replaced by the field.
    field: Option<(SharedString, es_dsl_core::FieldKind)>,
}

/// The selected line as the title bar names it. One place so the click, the keyboard and a filter
/// that moves the highlight all describe the path the same way.
fn tree_crumb(targets: &Targets) -> Option<TreeCrumb> {
    targets
        .selected_path()
        .map(|(folder, label, field)| TreeCrumb {
            folder,
            label: label.map(SharedString::from),
            field: field.map(|(name, kind)| (SharedString::from(name), kind)),
        })
}

/// What the title bar's path names: the Data Browser's target, or, under the Consoles folder, the
/// request under the cursor or the console's name.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TitleContext {
    Browser(String),
    Request(String),
    Console(String),
}

/// The context crumb for `active`: a Data Browser key becomes its target, otherwise the request at
/// the cursor, otherwise the console's name. `None` before a connection exists.
fn title_context(active: &str, request_line: &str) -> Option<TitleContext> {
    if active.is_empty() {
        return None;
    }
    if let Some(target) = active.strip_prefix(BROWSER_PREFIX) {
        return Some(TitleContext::Browser(target.to_owned()));
    }
    Some(if request_line.is_empty() {
        TitleContext::Console(active.to_owned())
    } else {
        TitleContext::Request(request_line.to_owned())
    })
}

/// The first `Console N` that no tab or saved console uses.
fn next_console_name(taken: impl Fn(&str) -> bool) -> String {
    (1..)
        .map(|n| t!("app.console.tabs.generated_name", n = n).to_string())
        .find(|name| !taken(name))
        .unwrap_or_default()
}

/// Moves `from` to the position `to` holds, which pushes `to` one step towards where `from` was:
/// dragging a tab right past a neighbour puts it after, dragging left puts it before. Returns
/// whether the order changed; a name that is not in the list, or the same name twice, changes
/// nothing.
fn reorder(tabs: &mut Vec<String>, from: &str, to: &str) -> bool {
    let (Some(a), Some(b)) = (
        tabs.iter().position(|t| t == from),
        tabs.iter().position(|t| t == to),
    ) else {
        return false;
    };
    if a == b {
        return false;
    }
    let tab = tabs.remove(a);
    tabs.insert(b, tab);
    true
}

/// A tab being dragged along the strip. It is both what a drop receives and the ghost that follows
/// the pointer, so the ghost looks like the tab it was picked up from.
#[derive(Clone)]
struct DragTab {
    /// The tab key, which a drop looks up again: an index could have moved by then.
    key: String,
    label: SharedString,
    icon: IconName,
}

impl Render for DragTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .h(rems(1.75))
            .px_2()
            .flex()
            .items_center()
            .gap_2()
            .text_sm()
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover)
            .text_color(theme.foreground)
            .shadow_md()
            .child(Icon::new(self.icon).small())
            .child(self.label.clone())
    }
}

/// The first line of `block`, which is the request line a run would send.
fn block_request_line(text: &str, block: Option<&Range<usize>>) -> String {
    let Some(block) = block else {
        return String::new();
    };
    text.get(block.start..)
        .and_then(|rest| rest.lines().next())
        .map_or_else(String::new, |line| line.trim_end().to_owned())
}

/// The colours and corner radius a crumb needs, copied out of the theme so building the path does
/// not keep a borrow of `cx` while a Data Browser crumb also needs it mutably.
#[derive(Clone, Copy)]
struct CrumbStyle {
    text: Hsla,
    current_text: Hsla,
    accent: Hsla,
    tint: Hsla,
    radius: Pixels,
    dark: bool,
}

impl CrumbStyle {
    fn new(theme: &Theme) -> Self {
        let dark = theme.is_dark();
        Self {
            text: theme.secondary_foreground,
            current_text: theme.foreground,
            accent: theme.blue,
            tint: theme.blue.opacity(if dark { 0.16 } else { 0.09 }),
            radius: theme.radius,
            dark,
        }
    }
}

/// The root of a REST console's path: the same folder crumb the tree's path starts with.
fn consoles_crumb(style: CrumbStyle) -> impl IntoElement {
    context_crumb(
        "crumb-consoles",
        Folder::Consoles.icon(),
        Folder::Consoles.title(),
        style,
        false,
    )
}

/// A read-only crumb: an icon and a label, truncated so a long target does not push the title
/// bar's commands off screen. Type is one step below the window's body text and uses text colors
/// rather than the disabled grey; the current step is marked by weight and a faint blue tint.
/// The id and accessible name let a test read the crumb without guessing which of the tree's
/// matching labels it found.
fn context_crumb(
    id: &'static str,
    icon: IconName,
    label: SharedString,
    style: CrumbStyle,
    current: bool,
) -> impl IntoElement {
    let name = label.clone();
    div()
        .id(id)
        .aria_label(name)
        .flex()
        .items_center()
        .gap_1()
        .h(rems(1.5))
        .min_w_0()
        .max_w(rems(20.))
        .px_1()
        .rounded(style.radius)
        .text_xs()
        .font_weight(if current {
            FontWeight::MEDIUM
        } else {
            FontWeight::NORMAL
        })
        .text_color(if current {
            style.current_text
        } else {
            style.text
        })
        .when(current, |this| this.bg(style.tint))
        .child(
            Icon::new(icon)
                .size_3p5()
                .flex_none()
                .text_color(style.accent.opacity(0.85)),
        )
        .child(div().min_w_0().truncate().child(label))
        // A plain div is not part of the native tree; observing it lets a test read the crumb's
        // name without matching the same text in the tree below.
        .test_support()
}

/// A request line split at its first space: the verb and the target. The verb is only a badge
/// when it is a method the crumb knows; otherwise the whole line is the target.
fn request_parts(line: &str) -> (&str, &str) {
    let line = line.trim_start();
    match line.split_once(char::is_whitespace) {
        Some((method, target)) if paint::is_method(method) => (method, target.trim_start()),
        // A method alone, while the target is still being typed, is still the method.
        None if paint::is_method(line) => (line, ""),
        _ => ("", line),
    }
}

/// A request in the title bar: the method as a badge in Postman's colors, the target as the path.
/// The accessible name stays the whole line.
fn request_crumb(id: &'static str, line: SharedString, style: CrumbStyle) -> impl IntoElement {
    let (method, target) = request_parts(line.as_ref());
    let (method, target) = (method.to_owned(), target.to_owned());
    let mut crumb = div()
        .id(id)
        .aria_label(line)
        .flex()
        .items_center()
        .gap_1()
        .h(rems(1.5))
        .min_w_0()
        .max_w(rems(20.))
        .px_1()
        .rounded(style.radius)
        .bg(style.tint)
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .text_color(style.current_text);
    if let Some(color) = paint::method_color(&method, style.dark) {
        crumb = crumb.child(
            Tag::custom(color.opacity(0.12), color, color.opacity(0.35))
                .flex_none()
                .child(SharedString::from(method)),
        );
    }
    crumb
        .when(!target.is_empty(), |this| {
            this.child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(style.current_text)
                    .child(SharedString::from(target)),
            )
        })
        .test_support()
}

/// A hairline between two groups of title-bar controls.
fn bar_divider(color: Hsla) -> Div {
    div().flex_none().w_px().h_4().bg(color)
}

/// Title-bar controls must not start a window drag, which would swallow their click.
fn no_drag(_: &MouseDownEvent, window: &mut Window, cx: &mut App) {
    window.prevent_default();
    cx.stop_propagation();
}

fn install(
    state: &mut EditorState,
    client: &Arc<LspClient>,
    card: &Entity<HoverCard>,
    hints: HintLabels,
) {
    let lsp = state.lsp_mut();
    lsp.completion_provider = Some(Rc::new(LspCompletion(client.clone())));
    lsp.hover_provider = Some(Rc::new(LspHover {
        client: client.clone(),
        card: card.clone(),
    }));
    lsp.inlay_hint_provider = Some(Rc::new(LspInlayHints(client.clone(), hints)));
    lsp.set_completion_highlighter(Rc::new(crate::completion::highlight_subsequence));
}

/// The project's home page.
const REPOSITORY_URL: &str = "https://github.com/JoeHe0x/elasticsearch-deck";

impl Console {
    fn render_titlebar(&self, surfaces: Surfaces, cx: &mut Context<Self>) -> impl IntoElement {
        let border = cx.theme().border;
        // The toolbar acts on the REST console (tree, save, history, readonly). Monitoring will
        // get its own page header; until then the command group would act on a page it cannot see.
        let toolbar =
            (self.page == Page::Console).then(|| self.render_toolbar(cx).into_any_element());
        // The title bar is window chrome, not an island: it uses the same ground as the gutters
        // so the top edge and the panels below read as one window.
        TitleBar::new()
            // Linux's custom close button bypasses the platform close request; send it to the
            // same minimize path. Other platforms ignore this hook.
            .on_close_window(|_, window, _| window.minimize_window())
            .bg(surfaces.ground)
            .border_0()
            // macOS draws the menus in the screen's menu bar; a second copy here would repeat
            // every command inside the window.
            .when(!cfg!(target_os = "macos"), |this| {
                // The logo leads the row, in front of the menus; it is decoration, so it has no
                // accessible name of its own. It is sized in rems like the rest of the chrome.
                this.child(
                    img(crate::assets::LOGO_PATH)
                        .flex_none()
                        .size_4()
                        .mr_2()
                        .object_fit(ObjectFit::Contain),
                )
                // The bar takes its content width; flex_none keeps it from growing so it
                // does not take the row and push the crumbs against the toolbar.
                .child(div().flex_none().child(self.menu_bar.clone()))
            })
            // The menus are commands, the crumbs say where the window is; a hairline keeps the
            // first crumb from reading as one more menu. With no crumbs there is nothing to
            // divide, so the hairline goes with them.
            .when_some(self.render_crumbs(cx), |this, crumbs| {
                this.when(!cfg!(target_os = "macos"), |this| {
                    this.child(bar_divider(border).mx_2())
                })
                .child(crumbs)
            })
            .child(div().flex_1())
            .when_some(toolbar, |this, toolbar| this.child(toolbar))
    }

    /// Where the window is: the active tab's target or request — or, while the user is picking a
    /// line in the tree, that line's folder and name. The context crumb changes with the tab or
    /// the tree, so the title bar names the place below it without adding another row inside the
    /// panes. The connection is not part of the path: it is in the status bar, see
    /// [`Self::render_connection_switcher`]. `None` when there is nothing to name.
    fn render_crumbs(&self, cx: &mut Context<Self>) -> Option<Div> {
        let style = CrumbStyle::new(cx.theme());
        let separator = || {
            Icon::new(IconName::ChevronRight)
                .size_2p5()
                .flex_none()
                .text_color(style.accent.opacity(0.45))
        };
        let connected = self.summary.is_some();
        let tree = connected.then(|| self.tree_crumb.clone()).flatten();
        let context = connected
            .then(|| title_context(&self.active, &self.request_line))
            .flatten();
        // The steps of the path, outermost first; separators go between them below so the path
        // never starts or ends on one.
        let mut steps: Vec<AnyElement> = Vec::new();
        if self.page == Page::Monitoring {
            // The page owns the body below the title bar, so its crumb replaces the console's
            // request path instead of extending it.
            steps.push(
                context_crumb(
                    "crumb-page",
                    Page::Monitoring.icon(),
                    Page::Monitoring.title(),
                    style,
                    true,
                )
                .into_any_element(),
            );
        } else if let Some(crumb) = tree {
            steps.push(
                context_crumb(
                    "crumb-folder",
                    crumb.folder.icon(),
                    crumb.folder.title(),
                    style,
                    crumb.label.is_none(),
                )
                .into_any_element(),
            );
            if let Some(label) = crumb.label {
                steps.push(match crumb.folder {
                    Folder::Indices | Folder::Aliases | Folder::DataStreams => self
                        .render_target_crumb(label.to_string(), crumb.field.is_none(), cx)
                        .into_any_element(),
                    _ => context_crumb(
                        "crumb-row",
                        crumb.folder.icon(),
                        label,
                        style,
                        crumb.field.is_none(),
                    )
                    .into_any_element(),
                });
            }
            if let Some((field, kind)) = crumb.field {
                steps.push(
                    context_crumb("crumb-field", field_icon(kind), field, style, true)
                        .into_any_element(),
                );
            }
        } else if let Some(context) = context {
            match context {
                TitleContext::Browser(target) => steps.push(
                    self.render_target_crumb(target, true, cx)
                        .into_any_element(),
                ),
                // A REST console starts at the Consoles folder, as the tree's path does, then
                // names the request under the caret. The console's own name is on the active tab
                // right below, so it is not repeated while a request is named.
                TitleContext::Request(line) => {
                    steps.push(consoles_crumb(style).into_any_element());
                    steps.push(
                        request_crumb("crumb-request", line.into(), style).into_any_element(),
                    );
                }
                // No request under the caret: the path falls back to the console's name instead
                // of ending at the folder.
                TitleContext::Console(name) => {
                    steps.push(consoles_crumb(style).into_any_element());
                    steps.push(
                        context_crumb(
                            "crumb-console",
                            Folder::Consoles.icon(),
                            name.into(),
                            style,
                            true,
                        )
                        .into_any_element(),
                    );
                }
            }
        }
        if steps.is_empty() {
            return None;
        }
        let mut row = div()
            .flex()
            .items_center()
            .gap_1()
            .min_w_0()
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, no_drag);
        for (ix, step) in steps.into_iter().enumerate() {
            if ix > 0 {
                row = row.child(separator());
            }
            row = row.child(step);
        }
        Some(row)
    }

    /// The connection switcher, first in the status bar: which cluster the window talks to is a
    /// fact about the session, not a step of the path in the title bar. Its status dot shows
    /// whether the cluster answered the last refresh, so the connection's health lives with the
    /// connection. The menu opens upward: the bar is at the bottom edge of the window.
    fn render_connection_switcher(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (dot, status) = if self.online {
            (
                theme.success,
                t!("app.console.status.connected").to_string(),
            )
        } else {
            (
                theme.danger,
                t!("app.console.status.refresh_failed").to_string(),
            )
        };
        let label = self.summary.as_ref().map_or(
            t!("app.console.status.connect_ellipsis").to_string().into(),
            |s| s.name.clone(),
        );
        let current = label.to_string();
        let panel = self.panel.clone();
        let console = cx.entity();
        let switcher = Button::new("connections")
            .ghost()
            .icon(IconName::Database)
            .xsmall()
            .label(label)
            .max_w(rems(16.))
            .dropdown_caret(true)
            .dropdown_menu_with_anchor(Anchor::BottomLeft, move |menu, _, cx| {
                let names = panel.read(cx).names();
                let empty = names.is_empty();
                let menu = names.into_iter().fold(menu, |menu, name| {
                    let panel = panel.clone();
                    let target = name.clone();
                    menu.item(
                        PopupMenuItem::new(name.clone())
                            .icon(IconName::Database)
                            .checked(name == current)
                            .on_click(move |_, window, cx| {
                                panel.update(cx, |p, cx| p.switch_to(&target, window, cx))
                            }),
                    )
                });
                let (add, manage) = (console.clone(), console.clone());
                // The check sits on the right so every entry keeps its connection icon.
                menu.check_side(Side::Right)
                    .when(empty, |menu| {
                        menu.item(PopupMenuItem::label(
                            t!("app.console.connection.no_saved").to_string(),
                        ))
                    })
                    .separator()
                    .item(
                        PopupMenuItem::new(t!("app.console.connection.add").to_string())
                            .icon(IconName::Plus)
                            .on_click(move |_, window, cx| {
                                add.update(cx, |this, cx| {
                                    this.open_connections(Some(false), window, cx)
                                })
                            }),
                    )
                    .item(
                        PopupMenuItem::new(t!("app.console.connection.manage").to_string())
                            .icon(IconName::Settings)
                            .on_click(move |_, window, cx| {
                                manage
                                    .update(cx, |this, cx| this.open_connections(None, window, cx))
                            }),
                    )
            });
        div()
            .flex()
            .items_center()
            .gap_1()
            .min_w_0()
            // Only a connection has a health to report; before one is open the button says
            // "Connect…" and a dot would have nothing to describe. The dot leads the name.
            .when(self.summary.is_some(), |row| {
                row.child(
                    div()
                        .id("connection-status")
                        .role(Role::Status)
                        .aria_label(status)
                        .flex_none()
                        .child(div().size_1p5().rounded_full().bg(dot)),
                )
            })
            .child(switcher)
    }

    /// The active Data Browser's target. Its menu leads to the REST console for the same target,
    /// where a request that the table cannot express belongs.
    fn render_target_crumb(
        &self,
        target: String,
        current: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let style = CrumbStyle::new(cx.theme());
        let console = cx.entity();
        let open_name = target.clone();
        let copy_name = target.clone();
        Button::new("crumb-target")
            .ghost()
            .xsmall()
            .h(rems(1.5))
            .px_1p5()
            .rounded(style.radius)
            .font_weight(if current {
                FontWeight::MEDIUM
            } else {
                FontWeight::NORMAL
            })
            .text_color(if current {
                style.current_text
            } else {
                style.text
            })
            .when(current, |this| this.bg(style.tint))
            .icon(IconName::Table2)
            .label(SharedString::from(target))
            .max_w(rems(16.))
            .dropdown_caret(true)
            .dropdown_menu(move |menu, _, _| {
                let (open, name) = (console.clone(), open_name.clone());
                menu.item(
                    PopupMenuItem::new(t!("app.console.connection.open_rest").to_string())
                        .icon(IconName::SquareTerminal)
                        .on_click(move |_, _, cx| {
                            let name = name.clone();
                            open.update(cx, |this, cx| this.open_named(name, cx))
                        }),
                )
                .item(
                    PopupMenuItem::new(t!("app.console.connection.copy_name").to_string())
                        .on_click({
                            let name = copy_name.clone();
                            move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(name.clone()))
                            }
                        }),
                )
            })
    }

    /// One run control per request, in the order of [`Self::request_starts`], which is the order
    /// the editor's overlay places them in.
    fn render_send_leads(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let sending = matches!(self.run, Run::Sending);
        let active = self.active_block.as_ref().map(|block| block.start);
        self.request_starts
            .iter()
            // Only the request under the caret stops what is in flight, as there is one Stop.
            .map(|&start| self.render_send_lead(start, sending && active == Some(start), cx))
            .collect()
    }

    /// Send, or Stop while `sending`, as an icon in the editor's gutter on the first line of the
    /// request that starts at byte `start`, where its URL starts. [`crate::active_frame`] places it;
    /// it is not in the layout. Sending runs that request, not the one under the caret.
    /// The same command is in the menus and has a key binding, for the request under the caret.
    fn render_send_lead(&self, start: usize, sending: bool, cx: &mut Context<Self>) -> AnyElement {
        let editor = self.editor.clone();
        // A bare icon in the gutter, like the line's other gutter marks: no fill, only the color
        // says it is a command.
        let (primary, danger) = (cx.theme().primary, cx.theme().danger);
        div()
            .flex()
            .on_mouse_down(MouseButton::Left, no_drag)
            // The editor decides what is under the pointer from its position alone, not from what
            // is drawn above it; clear it so the control does not open a token's documentation.
            .on_mouse_move(move |_, _, cx| {
                editor.update(cx, |state, cx| state.clear_hover_state(cx));
                cx.stop_propagation();
            })
            .child(if sending {
                // The same spot stops what it started, so the way out is where the pointer already is.
                Button::new(("send", start))
                    .xsmall()
                    .compact()
                    .ghost()
                    .icon(Icon::new(IconName::Square).text_color(danger))
                    .tooltip(t!("app.console.request.stop_tooltip").to_string())
                    .on_click(cx.listener(|this, _, _, cx| this.cancel(cx)))
            } else {
                Button::new(("send", start))
                    .xsmall()
                    .compact()
                    .ghost()
                    .icon(Icon::new(IconName::Play).text_color(primary))
                    .disabled(self.http.is_none())
                    .tooltip(
                        t!("app.console.request.send_tooltip", shortcut = SEND_SHORTCUT)
                            .to_string(),
                    )
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.send_at(start, window, cx)),
                    )
            })
            .into_any_element()
    }

    /// Send (Stop while a request is in flight) and Format as a fixed row above the editor, for a
    /// command that is always in the same place; [`Self::render_send_lead`] is the one at the request. The row does not move with
    /// the caret. The same commands are in the menus and have key bindings.
    fn render_request_toolbar(&self, cx: &mut Context<Self>) -> AnyElement {
        let sending = matches!(self.run, Run::Sending);
        // Run and Format act on a request: with an empty editor there is nothing for them to do.
        let usable = self.http.is_some() && !self.request_starts.is_empty();
        let border = cx.theme().border;
        // Softer than the card's own edges: the row is a quiet shelf for the commands, not a panel.
        let hairline = border.opacity(0.6);
        let theme = cx.theme();
        let (primary, on_primary) = (theme.primary, theme.primary_foreground);
        let (danger, on_danger) = (theme.danger, theme.danger_foreground);
        let (neutral, on_neutral) = (theme.muted_foreground, theme.background);
        let (warning, on_warning) = (theme.warning, theme.warning_foreground);
        // One slot for Run and Stop: while a request is in flight the same button stops it, so
        // the row never gains a control or shifts the ones after it.
        let run = if sending {
            let stop = Button::new("send-row")
                // The spinner is the icon, not `loading`: a loading button ignores clicks, and
                // this one has to stay clickable to stop.
                .icon(Spinner::new().xsmall())
                .w(RUN_SLOT_WIDTH)
                .label(t!("app.console.request.stop").to_string())
                .tooltip(t!("app.console.request.stop_tooltip").to_string())
                .on_click(cx.listener(|this, _, _, cx| this.cancel(cx)));
            hollow(stop, danger, on_danger, true, cx)
        } else {
            let run = Button::new("send-row")
                .icon(IconName::Play)
                .w(RUN_SLOT_WIDTH)
                .label(t!("app.console.request.send").to_string())
                .disabled(!usable)
                .tooltip(
                    t!("app.console.request.send_tooltip", shortcut = SEND_SHORTCUT).to_string(),
                )
                .on_click(cx.listener(|this, _, window, cx| this.send(window, cx)));
            hollow(run, primary, on_primary, usable, cx)
        };
        let format = Button::new("format")
            .icon(IconName::Braces)
            .label(t!("app.console.request.format").to_string())
            .disabled(!usable)
            .tooltip(
                t!(
                    "app.console.request.format_tooltip",
                    shortcut = FORMAT_SHORTCUT
                )
                .to_string(),
            )
            .on_click(cx.listener(|this, _, window, cx| this.format(window, cx)));
        // A switch, not a command: it stays pressed while on and only changes what Run sends, so
        // it is available even with nothing to run yet. Like Readonly it is a mode, and the same
        // pressed look says so.
        let (profile_label, profile_tip) = if self.profiling {
            (
                t!("app.profile.toggle_label").to_string(),
                t!("app.profile.toggle_on_tooltip").to_string(),
            )
        } else {
            (
                t!("app.profile.toggle_label").to_string(),
                t!("app.profile.toggle_off_tooltip").to_string(),
            )
        };
        let profile = Button::new("profile")
            .icon(IconName::ChartLine)
            .label(profile_label)
            .disabled(self.http.is_none())
            .accessibility_label(profile_tip.clone())
            .tooltip(profile_tip)
            .on_click(cx.listener(|this, _, _, cx| this.toggle_profiling(cx)));
        let (scores_label, scores_tip) = if self.scoring {
            (
                t!("app.explain.toggle_label").to_string(),
                t!("app.explain.toggle_on_tooltip").to_string(),
            )
        } else {
            (
                t!("app.explain.toggle_label").to_string(),
                t!("app.explain.toggle_off_tooltip").to_string(),
            )
        };
        let scores = Button::new("explain")
            .icon(IconName::ListTree)
            .label(scores_label)
            .disabled(self.http.is_none())
            .accessibility_label(scores_tip.clone())
            .tooltip(scores_tip)
            .on_click(cx.listener(|this, _, _, cx| this.toggle_scoring(cx)));
        let bar = Toolbar::new("request-toolbar")
            .content(run)
            .content(hollow(format, neutral, on_neutral, usable, cx));
        // The two modes sit at the right end of the row, apart from the commands: they change
        // what Run sends rather than doing anything themselves.
        let modes = Toolbar::new("request-modes")
            .content(switch_button(
                profile,
                warning,
                on_warning,
                self.profiling,
                self.http.is_some(),
                cx,
            ))
            .content(switch_button(
                scores,
                warning,
                on_warning,
                self.scoring,
                self.http.is_some(),
                cx,
            ));
        div()
            .flex_none()
            .flex()
            .items_center()
            // The left padding lines the first button up with the gutter below it, which starts
            // after the editor's own 6px of padding.
            .h_7()
            .pl_1p5()
            .pr_1p5()
            .pb_px()
            .border_b_1()
            .border_color(hairline)
            .child(bar.min_h_0().gap_1())
            .child(div().flex_1())
            .child(modes.min_h_0().gap_1())
            .into_any_element()
    }

    /// Always-visible commands, in the title bar next to the menus; the same ones are in the menus.
    /// Only window-level commands live here: layout, saving and the safety switch. History is on
    /// the rail, next to Settings. The request's own commands are a fixed row above the editor and Send in the gutter, see
    /// [`Self::render_request_toolbar`].
    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        // Without a connection there is no editor or tree for these commands to act on; leave
        // the connection switcher as the only live control.
        let connected = self.http.is_some();
        let border = cx.theme().border;
        // Groups: window layout, the console's own record, then the safety switch. The
        // gaps inside a group are tight; a hairline marks where one group ends.
        let divider = move || bar_divider(border).mx_1();
        div()
            .flex()
            .items_center()
            .gap_0p5()
            .ml_2()
            // Clear of the window controls on the right.
            .mr_2()
            .on_mouse_down(MouseButton::Left, no_drag)
            // The tree toggle leads the row: it sits at the edge of the window, next to the panel
            // it controls, where it reads as window layout rather than one of the request commands.
            .child(
                Button::new("toggle-tree")
                    .ghost()
                    .small()
                    .icon(IconName::PanelLeft)
                    .selected(self.sidebar_open)
                    .disabled(!connected)
                    .tooltip(t!("app.console.request.toggle_tree").to_string())
                    .accessibility_label(t!("app.console.request.toggle_tree").to_string())
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_tree(window, cx))),
            )
            .child(divider())
            .child(
                Button::new("save-console")
                    .ghost()
                    .small()
                    .icon(IconName::Save)
                    .disabled(!connected)
                    .tooltip(t!("app.console.request.save_console").to_string())
                    .on_click(cx.listener(|this, _, window, cx| this.save_console(window, cx))),
            )
            .child(divider())
            .child({
                // One of the icon commands: the lock changes shape with the mode and is pressed
                // while the mode is on, and the status bar repeats the state next to the response.
                let (icon, tip): (IconName, SharedString) = if self.readonly {
                    (
                        IconName::Lock,
                        t!("app.console.request.readonly_on_tooltip")
                            .to_string()
                            .into(),
                    )
                } else {
                    (
                        IconName::LockOpen,
                        t!("app.console.request.readonly_off_tooltip")
                            .to_string()
                            .into(),
                    )
                };
                Button::new("readonly")
                    .ghost()
                    .small()
                    .icon(icon)
                    .selected(self.readonly)
                    .accessibility_label(tip.clone())
                    .tooltip(tip)
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_readonly(cx)))
            })
    }

    /// Bottom bar: the connection and the last request's outcome on the left, the document check
    /// and the connection's identity on the right.
    fn render_status(&self, surfaces: Surfaces, cx: &mut Context<Self>) -> impl IntoElement {
        // Built before the theme is borrowed: it needs the context mutably.
        let switcher = self.render_connection_switcher(cx);
        let theme = cx.theme();
        let (muted, danger, warning, success) = (
            theme.muted_foreground,
            theme.danger,
            theme.warning,
            theme.success,
        );
        let mono = theme.mono_font_family.clone();
        let run = match &self.run {
            Run::Idle => None,
            Run::Sending => Some(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_1()
                    .text_color(muted)
                    .child(Spinner::new().xsmall().color(muted))
                    .child(t!("app.console.status.sending_label").to_string())
                    .into_any_element(),
            ),
            // A failed send is reported by its toast; the bar does not repeat it.
            Run::Failed(_) => None,
            Run::Done {
                status,
                took,
                bytes,
                found,
            } => {
                // The figures are separate pieces rather than one string: the status class has to
                // stand out, the numbers only need to be readable.
                let mut line = div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_2()
                    .font_family(mono);
                line = line.child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if *status >= 400 { danger } else { success })
                        .child(status.to_string()),
                );
                line = line.child(
                    div()
                        .text_color(muted)
                        .child(format!("{} ms", took.as_millis())),
                );
                line = line.child(div().text_color(muted).child(human_size(*bytes)));
                if let Some(found) = found {
                    line = line.child(div().text_color(muted).child(found.clone()));
                }
                Some(line.into_any_element())
            }
        };
        // Silence means no problems: the chip only appears when there is something to fix.
        let problems = self.problems.filter(|n| *n > 0).map(|n| {
            let (text, color, icon) = match n {
                1 => (
                    t!("app.console.status.one_problem").to_string(),
                    warning,
                    IconName::TriangleAlert,
                ),
                n => (
                    t!("app.console.status.problems", count = n).to_string(),
                    warning,
                    IconName::TriangleAlert,
                ),
            };
            // The count alone says nothing about what is wrong: a click takes the user to the
            // next flagged range and opens its message.
            div()
                .id("problems-chip")
                .test_support()
                .role(Role::Button)
                .aria_label(text.clone())
                .flex()
                .flex_none()
                .items_center()
                .gap_1()
                .cursor_pointer()
                .text_color(color)
                .child(Icon::new(icon).xsmall().text_color(color))
                .child(text)
                .on_click(cx.listener(|this, _, window, cx| this.show_next_problem(window, cx)))
        });
        // The bar is window chrome: it shares the ground with the gutters instead of introducing
        // a third grey between the panels and the window edge.
        // The switcher leads: it is the one control here, and it stays live without a connection.
        let mut bar = StatusBar::new()
            .bg(surfaces.ground)
            .border_0()
            .left(switcher);
        // The toolbar button shows the mode too, but the status bar sits next to the response it
        // protects: a write refused silently there would otherwise look like a bug.
        if self.readonly {
            bar = bar.left(
                div()
                    .id("readonly-badge")
                    .test_support()
                    .role(Role::Status)
                    .aria_label(t!("app.console.status.readonly_on_badge").to_string())
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_1()
                    // A tinted chip, not just colored text: the mode has to stand out from the
                    // status text next to it at a glance.
                    .rounded(theme.radius)
                    .bg(warning.opacity(0.14))
                    .border_1()
                    .border_color(warning.opacity(0.35))
                    .px_1p5()
                    .text_color(warning)
                    .child(Icon::new(IconName::Lock).small().text_color(warning))
                    .child(t!("app.console.status.readonly").to_string()),
            );
        }
        // The caret's JSON path is not here: it is docked under the request it describes, see
        // [`Self::render_json_path`]. The outcome of the last request answers "what happened" and
        // belongs at the far end, out of the way while editing.
        bar = bar.left(status_region(&self.run, self.notice.as_ref()));
        if let Some(run) = run {
            bar = bar.right(run);
        }
        if let Some(problems) = problems.filter(|_| self.http.is_some()) {
            bar = bar.right(problems);
        }
        // Who the console is talking to: the host and the identity it signs in as, never a
        // secret. The lock says whether the link is encrypted and warns when the certificate is
        // not checked.
        if let Some(summary) = self.summary.as_ref() {
            let id = &summary.identity;
            let (text, spoken) = identity_text(id);
            if !text.is_empty() {
                let (icon, color) = match (id.https, id.insecure) {
                    (true, false) => (IconName::Lock, muted),
                    (true, true) => (IconName::TriangleAlert, warning),
                    (false, _) => (IconName::LockOpen, muted),
                };
                bar = bar.right(
                    div()
                        .id("connection-identity")
                        .test_support()
                        .role(Role::Status)
                        .aria_label(spoken.clone())
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap_1()
                        .text_color(muted)
                        .tooltip(move |window, cx| Tooltip::new(spoken.clone()).build(window, cx))
                        .child(Icon::new(icon).xsmall().text_color(color))
                        .child(text),
                );
            }
        }
        // The cluster's version is a fact about the connection, not a command, so it sits with
        // the other status text instead of in the title bar's toolbar.
        if let Some(summary) = self.summary.as_ref().filter(|s| !s.version.is_empty()) {
            bar = bar.right(
                div()
                    .id("cluster-version")
                    .flex_none()
                    .text_color(muted)
                    .child(summary.version.clone()),
            );
        }
        // The project's home, at the far end: it is not about the connection, so it stays
        // available without one. The address is the repository the crate is built from.
        bar = bar.right(
            Button::new("project-repository")
                .ghost()
                .xsmall()
                .icon(IconName::Github)
                .tooltip(t!("app.console.status.repository").to_string())
                .accessibility_label(t!("app.console.status.repository").to_string())
                .on_click(cx.listener(|_, _, _, cx| cx.open_url(REPOSITORY_URL))),
        );
        bar
    }

    /// The JSON path at the caret as a trail of keys and index chips, in mono so it reads as code
    /// rather than as one grey sentence. The deepest keys say where the caret is, so a long path
    /// keeps its tail. The whole trail copies the path on click.
    ///
    /// It is docked below the outline of the request under the caret, left edges aligned (see
    /// [`crate::active_frame`]): the path says where in that request the caret is, so it belongs
    /// next to it, not at the far edge of the window. `None` when the caret is not in a body.
    fn render_json_path(&self, surfaces: Surfaces, cx: &mut Context<Self>) -> Option<AnyElement> {
        // The caret and the document belong to the editor, which is not shown without a
        // connection; its last path would otherwise outlive the editor.
        if self.http.is_none() || self.crumbs.is_empty() {
            return None;
        }
        let theme = cx.theme();
        let (muted, blue, radius) = (theme.muted_foreground, theme.blue, theme.radius);
        let border = theme.border;
        let full = path_text(&self.crumbs);
        const TAIL: usize = 5;
        let skip = self.crumbs.len().saturating_sub(TAIL);
        let mut parts: Vec<AnyElement> = Vec::new();
        if skip > 0 {
            parts.push(div().text_color(muted).child("…").into_any_element());
        }
        for (i, seg) in self.crumbs[skip..].iter().enumerate() {
            match seg {
                es_dsl_core::Seg::Key(key) => {
                    // A chevron between keys; an index chip hangs on the key it indexes instead
                    // of starting a new step.
                    if i > 0 {
                        parts.push(
                            Icon::new(IconName::ChevronRight)
                                .xsmall()
                                .text_color(muted.opacity(0.5))
                                .into_any_element(),
                        );
                    }
                    parts.push(
                        div()
                            .text_color(theme.foreground.opacity(0.9))
                            .child(SharedString::from(key.clone()))
                            .into_any_element(),
                    );
                }
                es_dsl_core::Seg::Index(n) => parts.push(
                    div()
                        .px_1()
                        .rounded(radius)
                        .bg(blue.opacity(0.14))
                        .text_color(blue)
                        .child(SharedString::from(format!("[{n}]")))
                        .into_any_element(),
                ),
            }
        }
        let copy = full.clone();
        let editor = self.editor.clone();
        let chip = div()
            .id("json-path")
            .test_support()
            .role(Role::Button)
            .aria_label(
                t!(
                    "app.console.result.copy_json_path_full",
                    path = full.as_str()
                )
                .to_string(),
            )
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .min_w_0()
            .overflow_hidden()
            // A tab hanging from the request's outline: it shares the outline's bottom edge
            // (no top border, no gap) and rounds only the corners that are free, so it reads as a
            // label of that box rather than as a second floating bar next to the toolbar above.
            .rounded_bl(radius)
            .rounded_br(radius)
            .border_1()
            .border_t_0()
            .border_color(border)
            .bg(surfaces.elevated)
            // No vertical padding: the strip below the editor is one line of this size, and a
            // taller chip would overlap the card's edge.
            .px_1()
            .font_family(theme.mono_font_family.clone())
            .text_xs()
            .cursor_pointer()
            .hover(|hover| hover.bg(muted.opacity(0.12)))
            .tooltip(|window, cx| {
                Tooltip::new(t!("app.console.result.copy_json_path").to_string()).build(window, cx)
            })
            .on_click(move |_, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()))
            })
            .child(Icon::new(IconName::Braces).xsmall().text_color(muted))
            .children(parts);
        Some(
            div()
                .flex()
                .on_mouse_down(MouseButton::Left, no_drag)
                // Same as the request toolbar: the editor reads the pointer from its position
                // alone, so over the chip it would open the documentation of the token behind it.
                .on_mouse_move(move |_, _, cx| {
                    editor.update(cx, |state, cx| state.clear_hover_state(cx));
                    cx.stop_propagation();
                })
                .child(chip)
                .into_any_element(),
        )
    }

    /// The Monitoring page. Without a connection it offers the same connections the console's
    /// disconnected state does; with one, the page's own view owns the sampling and rendering.
    fn render_monitoring(&self, surfaces: Surfaces, cx: &mut Context<Self>) -> AnyElement {
        if self.http.is_none() {
            return div()
                .size_full()
                .overflow_hidden()
                .rounded(cx.theme().radius_lg)
                .bg(surfaces.panel)
                .child(self.render_disconnected(cx))
                .into_any_element();
        }
        self.monitoring.clone().into_any_element()
    }

    /// Without a connection the editor is not shown at all: a live-looking console over a cluster
    /// that is not there reads as a working session and invites edits that cannot run. The saved
    /// connections are the next step, so they are the page.
    fn render_disconnected(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let names = self.panel.read(cx).names();
        let panel = self.panel.clone();
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            .p_6()
            .child(Icon::new(IconName::Unplug).large().text_color(muted))
            .child(
                div()
                    .text_base()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(t!("app.console.connection.not_connected").to_string()),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child(t!("app.console.connection.choose_saved").to_string()),
            )
            .children((!names.is_empty()).then(|| {
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .mt_2()
                    .w(rems(20.))
                    .children(names.into_iter().map(|name| {
                        let target = name.clone();
                        let panel = panel.clone();
                        Button::new(("connect-saved", row_id(&name)))
                            .outline()
                            .w_full()
                            .icon(IconName::Database)
                            .label(name.clone())
                            .accessibility_label(
                                t!("app.console.connection.connect_to", name = name.as_str())
                                    .to_string(),
                            )
                            .on_click(move |_, window, cx| {
                                panel.update(cx, |p, cx| p.switch_to(&target, window, cx));
                            })
                    }))
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .mt_2()
                    .child(
                        Button::new("add-connection")
                            .primary()
                            .icon(IconName::Plus)
                            .label(t!("app.console.connection.add").to_string())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_connections(Some(false), window, cx)
                            })),
                    )
                    .child(
                        Button::new("manage-connections")
                            .ghost()
                            .label(t!("app.console.connection.manage").to_string())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_connections(None, window, cx)
                            })),
                    ),
            )
    }

    /// Before the first response: a short hint and requests that show the shape without docs. A
    /// click fills the editor; the examples are only offered while the editor is empty, so a typed
    /// draft is never replaced.
    fn render_empty_response(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, foreground, radius, mono) = (
            theme.muted_foreground,
            theme.foreground,
            theme.radius,
            theme.mono_font_family.clone(),
        );
        let blank = self.editor.read(cx).value().trim().is_empty();
        let (title, hint) = if blank {
            (
                t!("app.console.result.nothing_run").to_string(),
                t!("app.console.result.write_request", shortcut = SEND_SHORTCUT).to_string(),
            )
        } else {
            (
                t!("app.console.result.nothing_run").to_string(),
                t!("app.console.result.press_send", shortcut = SEND_SHORTCUT).to_string(),
            )
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_2()
            .child(
                Icon::new(IconName::SquareTerminal)
                    .large()
                    .text_color(muted),
            )
            .child(
                div()
                    .text_base()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title),
            )
            .child(div().text_sm().text_color(muted).child(hint))
            .children(blank.then(|| {
                div()
                    .mt_2()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(SAMPLES.iter().enumerate().map(|(ix, (name, text))| {
                        let (name, text) = (*name, *text);
                        let label = match name {
                            "Cluster health" => {
                                t!("app.console.samples.cluster_health").to_string()
                            }
                            "List indices" => t!("app.console.samples.list_indices").to_string(),
                            "Search everything" => {
                                t!("app.console.samples.search_everything").to_string()
                            }
                            other => other.to_string(),
                        };
                        let head = text.lines().next().unwrap_or_default();
                        div()
                            .id(("sample-request", ix))
                            .test_support()
                            .role(Role::Button)
                            .aria_label(
                                t!("app.console.result.insert_sample", request = text).to_string(),
                            )
                            .flex()
                            .items_center()
                            .gap_3()
                            .px_2()
                            .py_1()
                            .rounded(radius)
                            .cursor_pointer()
                            .hover(|style| style.bg(foreground.opacity(0.06)))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.fill_editor(text, window, cx)
                            }))
                            .child(Icon::new(IconName::Play).xsmall().text_color(muted))
                            .child(div().text_sm().child(label))
                            .child(
                                div()
                                    .font_family(mono.clone())
                                    .text_xs()
                                    .text_color(muted)
                                    .child(head.to_string()),
                            )
                    }))
            }))
    }

    /// The response viewer: view tabs and actions above the body. Only built once a response
    /// exists. `show_body` is false while the response is collapsed to its header row.
    fn render_response(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
        show_body: bool,
    ) -> impl IntoElement {
        // Sampled before the theme borrow: the sample needs the app mutably.
        let sample = crate::motion::side_panel("result-detail", self.detail.is_some(), window, cx);
        let theme = cx.theme();
        let mut views = Vec::new();
        if self.hits.is_some() {
            views.push((
                View::Table,
                t!("app.console.result.view_table").to_string(),
                IconName::Table2,
            ));
        }
        views.push((
            View::Json,
            t!("app.console.result.view_json").to_string(),
            IconName::Braces,
        ));
        // The analysis views follow the data views, so the data stays where it always was.
        if self.has_scores() {
            views.push((
                View::Scores,
                t!("app.explain.scores_view").to_string(),
                IconName::Waypoints,
            ));
        }
        if self.aggs.is_some() {
            views.push((
                View::Aggs,
                t!("app.aggs.view").to_string(),
                IconName::ChartPie,
            ));
        }
        if self.profile.is_some() {
            views.push((
                View::Profile,
                t!("app.profile.view").to_string(),
                IconName::ChartLine,
            ));
        }
        let selected = views
            .iter()
            .position(|(v, ..)| *v == self.view)
            .unwrap_or(0);
        let order: Vec<View> = views.iter().map(|(v, ..)| *v).collect();
        let tabs = TabBar::new("response-views")
            .segmented()
            .small()
            .selected_index(selected)
            .on_click(cx.listener(move |this, ix: &usize, _, cx| {
                if let Some(view) = order.get(*ix) {
                    this.view = *view;
                    cx.notify();
                }
            }))
            .children(views.iter().map(|(_, label, icon)| {
                // `Tab::icon` draws the icon alone; the accessible name keeps the view's
                // meaning for tests and screen readers.
                Tab::new()
                    .icon(Icon::new(*icon).xsmall())
                    .aria_label(label.clone())
            }));
        let table = self.hits.as_ref().filter(|_| self.view == View::Table);
        let timings = self.profile.as_ref().filter(|_| self.view == View::Profile);
        let mut actions = div()
            .flex()
            .gap_1()
            .children(table.map(|_| {
                let columns = self
                    .parsed
                    .as_ref()
                    .map(|p| p.columns.clone())
                    .unwrap_or_default();
                let hidden = self.hidden.clone();
                let this = cx.entity();
                Button::new("result-columns")
                    .ghost()
                    .small()
                    .icon(IconName::Columns3)
                    .tooltip(t!("app.console.result.columns").to_string())
                    .accessibility_label(t!("app.console.result.columns").to_string())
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
            }))
            .child(
                Button::new("save-response")
                    .ghost()
                    .icon(IconName::Download)
                    .small()
                    .tooltip(t!("app.console.result.save").to_string())
                    .accessibility_label(t!("app.console.result.save").to_string())
                    .on_click(cx.listener(|this, _, _, cx| this.save_response(cx))),
            );
        // Maximized, the response already has the height; the way out is to restore the split.
        actions = if self.result_layout == ResultLayout::Maximized {
            actions.child(
                Button::new("minimize-result")
                    .ghost()
                    .small()
                    .icon(IconName::Minimize)
                    .tooltip(t!("app.console.result.restore_split").to_string())
                    .accessibility_label(t!("app.console.result.restore_split").to_string())
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_result_maximized(cx))),
            )
        } else {
            // The result lives below the editor: folding it moves the top edge down, and
            // expanding moves it back up, so the chevrons follow that direction.
            let (icon, tip): (IconName, SharedString) = if show_body {
                (
                    IconName::ChevronDown,
                    t!("app.console.result.collapse").to_string().into(),
                )
            } else {
                (
                    IconName::ChevronUp,
                    t!("app.console.result.expand").to_string().into(),
                )
            };
            actions
                .child(
                    Button::new("maximize-result")
                        .ghost()
                        .small()
                        .icon(IconName::Maximize)
                        .tooltip(t!("app.console.result.maximize").to_string())
                        .accessibility_label(t!("app.console.result.maximize").to_string())
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_result_maximized(cx))),
                )
                .child(
                    Button::new("collapse-result")
                        .ghost()
                        .small()
                        .icon(icon)
                        .tooltip(tip.clone())
                        .accessibility_label(tip)
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_result_collapsed(cx))),
                )
        };
        let mut viewer = div().size_full().flex().flex_col().gap_2().child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(tabs)
                .child(actions),
        );
        if show_body {
            viewer = viewer.child(
                div().flex_1().min_h_0().child(match (table, timings) {
                    _ if self.view == View::Scores && self.scores.is_some() => match &self.scores {
                        Some(view) => view.clone().into_any_element(),
                        None => div().into_any_element(),
                    },
                    _ if self.view == View::Aggs && self.aggs.is_some() => match &self.aggs {
                        Some(view) => view.clone().into_any_element(),
                        None => div().into_any_element(),
                    },
                    (_, Some(profile)) => profile.clone().into_any_element(),
                    (Some(t), _) => {
                        let doc = self
                            .detail
                            .and_then(|ix| t.read(cx).delegate().doc(ix))
                            .map(|d| SharedString::from(d.to_string()));
                        // During the exit transition the live selection is already gone, so draw
                        // the document the panel closed with.
                        let doc = match doc {
                            Some(doc) => Some(doc),
                            None if sample.should_render() => self.closing_detail.clone(),
                            None => None,
                        };
                        let border = theme.border;
                        div()
                            .size_full()
                            .flex()
                            .child(div().flex_1().min_w_0().child(hits_table::view(t)))
                            .children(doc.map(|doc| {
                                let copied = doc.clone();
                                let score_tree = es_client::explain::parse_hit_explanation(&doc);
                                div()
                                    .w(rems(23.75))
                                    .flex_none()
                                    .flex()
                                    .flex_col()
                                    .border_l_1()
                                    .border_color(border)
                                    // Opacity only: animating the width would re-lay out the
                                    // table on every frame.
                                    .opacity(sample.progress)
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .px_2()
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .text_xs()
                                                    .text_color(theme.muted_foreground)
                                                    .child(
                                                        t!("app.console.result.document")
                                                            .to_string(),
                                                    ),
                                            )
                                            .child(
                                                Button::new("result-detail-copy")
                                                    .ghost()
                                                    .small()
                                                    .icon(IconName::Copy)
                                                    .tooltip(
                                                        t!("app.console.result.copy_document")
                                                            .to_string(),
                                                    )
                                                    .on_click(move |_, _, cx| {
                                                        cx.write_to_clipboard(
                                                            ClipboardItem::new_string(
                                                                copied.to_string(),
                                                            ),
                                                        )
                                                    }),
                                            )
                                            .child(
                                                Button::new("result-detail-close")
                                                    .ghost()
                                                    .small()
                                                    .icon(IconName::Close)
                                                    .tooltip(
                                                        t!("app.console.result.close").to_string(),
                                                    )
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.close_detail(cx);
                                                    })),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id("result-detail")
                                            .test_support()
                                            .flex_1()
                                            .min_h_0()
                                            .child(
                                                Editor::new(&self.detail_view)
                                                    .bordered(false)
                                                    .readonly(true)
                                                    .h_full(),
                                            ),
                                    )
                                    .children(score_tree.map(|root| {
                                        // Under the document, with its own scroll, so a long
                                        // explanation never pushes the document out of view.
                                        div()
                                            .id("result-explanation")
                                            .test_support()
                                            .flex_none()
                                            .max_h(rems(16.))
                                            .flex()
                                            .flex_col()
                                            .border_t_1()
                                            .border_color(border)
                                            .child(
                                                div()
                                                    .px_2()
                                                    .pt_2()
                                                    .flex_none()
                                                    .text_xs()
                                                    .text_color(theme.muted_foreground)
                                                    .child(t!("app.explain.heading").to_string()),
                                            )
                                            .child(
                                                div()
                                                    .id("result-explanation-rows")
                                                    .flex_1()
                                                    .min_h_0()
                                                    .overflow_y_scrollbar()
                                                    .child(explain_view::scores(&root, cx)),
                                            )
                                    }))
                            }))
                            .into_any_element()
                    }
                    (None, None) => Editor::new(&self.response)
                        .bordered(false)
                        .readonly(true)
                        .h_full()
                        .context_menu(editor_menu(self.response.clone(), false))
                        .into_any_element(),
                }),
            );
        }
        viewer
    }
}

#[cfg(target_os = "macos")]
const FORMAT_SHORTCUT: &str = "Cmd+Shift+F";
#[cfg(not(target_os = "macos"))]
const FORMAT_SHORTCUT: &str = "Ctrl+Shift+F";

#[cfg(target_os = "macos")]
const NEW_CONSOLE_SHORTCUT: &str = "Cmd+T";
#[cfg(not(target_os = "macos"))]
const NEW_CONSOLE_SHORTCUT: &str = "Ctrl+T";

#[cfg(target_os = "macos")]
const SEND_SHORTCUT: &str = "Cmd+Enter";
#[cfg(not(target_os = "macos"))]
const SEND_SHORTCUT: &str = "Ctrl+Enter";

/// Requests offered before the first result: one shape per row, all read-only, so the examples
/// are safe on every connection.
const SAMPLES: [(&str, &str); 3] = [
    ("Cluster health", "GET _cluster/health\n"),
    ("List indices", "GET _cat/indices?v\n"),
    (
        "Search everything",
        "POST _search\n{\n  \"query\": {\n    \"match_all\": {}\n  }\n}\n",
    ),
];

/// The mapping fields of `target`, as the tree lists them under its row.
fn field_rows(fields: &[es_dsl_core::Field]) -> Vec<FieldRow> {
    fields
        .iter()
        .map(|f| FieldRow::new(f.name.clone(), f.ty.clone()))
        .collect()
}

fn human_size(bytes: usize) -> String {
    match bytes {
        0..1024 => format!("{bytes} B"),
        1024..1_048_576 => format!("{:.1} KB", bytes as f64 / 1024.0),
        _ => format!("{:.1} MB", bytes as f64 / 1_048_576.0),
    }
}

impl Render for Console {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Panel sizes are pixels; derive them from rems so they follow the theme's scale.
        let rem = window.rem_size();
        let size = |r: f32| rems(r).to_pixels(rem);
        let sidebar = self.http.is_some() && self.sidebar_open;
        // Both halves are always laid out: the panel library keeps the editor's full width when a hidden panel appears later.
        let response = matches!(self.run, Run::Done { .. });
        // Idle is the only state with neither a result nor a request in flight to report.
        let empty = matches!(self.run, Run::Idle);
        let sidebar_width = self.sidebar_width;
        let tool = |id: &'static str, icon: IconName, tip: SharedString| {
            // The tooltip describes the button; an icon-only button still needs a name.
            Button::new(id)
                .ghost()
                .small()
                .icon(icon)
                .tooltip(tip.clone())
                .accessibility_label(tip)
        };
        let meta = self.meta.clone();
        let sync = self.tree_sync;
        let theme = cx.theme();
        let surfaces = Surfaces::new(theme);
        // Islands: flat rounded panels on the window ground, separated by one gutter width. The
        // surface module owns the tone relationship, so this render does not need a mode-specific
        // blend of its own.
        let radius = theme.radius_lg;
        let card = move || div().overflow_hidden().rounded(radius).bg(surfaces.panel);
        // The sidebar only exists while a connection is open. Its name and health are in the
        // title bar's connection crumb, so the tree begins with its commands, right-aligned on a
        // full-width row; the list below keeps its filter field at the top at all times.
        // The tree's commands are a toolbar, not a bare row of buttons: the toolbar gives them
        // the Toolbar role and arrow-key focus between them, which a flex row does not.
        let actions = Toolbar::new("tree-toolbar")
            .child(
                tool(
                    "tree-refresh",
                    IconName::RefreshCw,
                    sync.label()
                        .unwrap_or_else(|| t!("app.console.tree.reload").to_string().into()),
                )
                .loading(sync != TreeSync::Idle)
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(meta) = &meta {
                        this.refresh_tree(meta, cx);
                    }
                })),
            )
            .child(
                tool(
                    "disconnect",
                    IconName::Unplug,
                    t!("app.console.tree.disconnect").to_string().into(),
                )
                .on_click(cx.listener(|this, _, _, cx| this.disconnect(cx))),
            );
        let muted = theme.muted_foreground;
        let targets = card()
            .key_context(TREE_CONTEXT)
            .size_full()
            .flex()
            .flex_col()
            // One header row: the filter takes what the commands leave. The filter used to sit on
            // a row of its own under a row holding only two icons, so the head was mostly air.
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .py_2()
                    .rounded_t(radius)
                    .border_b_1()
                    .border_color(theme.border)
                    // The field is outside the list, so the arrow into the rows is forwarded: the
                    // list's own search box gets it for free by being inside the list.
                    .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                        // Down and Escape both leave the field for the rows; Escape keeps the
                        // filter text, so the rows it narrowed stay narrowed.
                        let leaves = matches!(ev.keystroke.key.as_str(), "down" | "escape");
                        if leaves && !ev.keystroke.modifiers.modified() {
                            this.targets.update(cx, |list, cx| {
                                list.focus(window, cx);
                                if list.selected_index().is_none() {
                                    list.set_selected_index(Some(IndexPath::default()), window, cx);
                                }
                            });
                            cx.stop_propagation();
                        }
                    }))
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&self.tree_filter)
                                .small()
                                .prefix(Icon::new(IconName::Search).text_color(muted))
                                .cleanable(true),
                        ),
                    )
                    .child(actions),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .px_2()
                    .pb_2()
                    .pt_1()
                    // The list emits one confirm per click and one per Enter; a release just
                    // before it is what tells the two apart, so the tree can select on the
                    // first click and open on the second or on Enter.
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.targets
                                .update(cx, |list, _| list.delegate_mut().note_pointer_click());
                        }),
                    )
                    .child(List::new(&self.targets)),
            );
        // The splitter is the tree's trailing edge. A hidden panel (`visible(false)`) still
        // leaves the handle its neighbour draws, so a closed tree would keep a hairline at the
        // window's left edge; the group is built without the tree instead. The remembered width
        // reopens it where the user left it.
        if sidebar != self.tree_shown {
            self.tree_shown = sidebar;
            // The group keeps distances by panel index. Inserting the tree in front of the editor
            // would hand the tree whatever size the editor had stored, so start over and let the
            // remembered width below decide; closing does the same, keeping the state one-panel.
            self.tree_split.update(cx, |state, _| state.clear());
        }
        let mut split = h_resizable("console-split").with_state(&self.tree_split);
        if sidebar {
            split = split.child(
                resizable_panel()
                    .size(sidebar_width)
                    .fixed()
                    .size_range(size(14.0)..size(40.0))
                    .child(div().size_full().pr_1().child(targets)),
            );
        }
        let split = split.on_resize(cx.listener(
            |this, state: &Entity<ResizableState>, window, cx| {
                let sizes = state.read(cx).sizes();
                if sizes.len() > 1 {
                    this.sidebar_width = sizes[0];
                    // Rows drop or restore badges as the tree crosses a width threshold.
                    let (width, rem) = (sizes[0], window.rem_size());
                    this.targets.update(cx, |list, cx| {
                        if list.delegate_mut().set_width(width, rem) {
                            cx.notify();
                        }
                    });
                }
            },
        ));
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(surfaces.ground)
            .on_action(cx.listener(|this, _: &OpenInDataBrowser, _, cx| {
                if let Some(name) = this.selected_target(cx) {
                    this.open_browser(name, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &OpenInRestConsole, _, cx| {
                if let Some(name) = this.selected_target(cx) {
                    this.open_named(name, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &Send, window, cx| this.send(window, cx)))
            .on_action(cx.listener(|this, _: &Format, window, cx| this.format(window, cx)))
            .on_action(
                cx.listener(|this, _: &FoldAll, window, cx| this.fold_editor(true, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &UnfoldAll, window, cx| this.fold_editor(false, window, cx)),
            )
            .on_action(cx.listener(|this, _: &Newline, window, cx| this.newline(window, cx)))
            .on_action(cx.listener(|this, _: &AcceptCompletion, window, cx| {
                this.accept_completion(window, cx)
            }))
            .on_action(cx.listener(|this, _: &CancelRequest, _, cx| this.cancel(cx)))
            .on_action(cx.listener(|this, _: &OpenDocs, _, cx| this.open_docs(cx)))
            .on_action(cx.listener(|this, _: &FocusTreeFilter, window, cx| {
                this.focus_tree_filter(window, cx)
            }))
            .on_action(cx.listener(|this, _: &NextTab, _, cx| {
                if this.page == Page::Console {
                    this.cycle_tab(1, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &PreviousTab, _, cx| {
                if this.page == Page::Console {
                    this.cycle_tab(-1, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &NewConsole, _, cx| {
                if this.page == Page::Console {
                    this.new_console(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &CloseTab, _, cx| {
                if this.page == Page::Console {
                    this.close_active_tab(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ReopenTab, _, cx| {
                if this.page == Page::Console {
                    this.reopen_closed_tab(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleTree, window, cx| this.toggle_tree(window, cx)))
            .on_action(cx.listener(|this, _: &ToggleReadonly, _, cx| this.toggle_readonly(cx)))
            .on_action(cx.listener(|this, _: &ToggleProfile, _, cx| this.toggle_profiling(cx)))
            .on_action(cx.listener(|this, _: &ToggleExplain, _, cx| this.toggle_scoring(cx)))
            .on_action(
                cx.listener(|this, _: &ShowHistory, window, cx| this.show_history(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ShowConsole, window, cx| {
                    this.show_page(Page::Console, window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &ShowMonitoring, window, cx| {
                    this.show_page(Page::Monitoring, window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &ShowPalette, window, cx| this.show_palette(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ShowShortcuts, window, cx| this.show_help(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &OpenSettings, window, cx| this.show_settings(window, cx)),
            )
            .on_action(cx.listener(|this, _: &ShowAbout, window, cx| this.show_about(window, cx)))
            .on_action(cx.listener(|_, _: &Quit, _, cx| cx.quit()))
            .child(self.render_titlebar(surfaces, cx))
            .child(
                // The rail is window-level navigation; it stays put when the page below changes.
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .child(crate::navigation::rail(
                        self.page,
                        &self.rail_focus,
                        surfaces,
                        cx,
                    ))
                    .child(
                        // The tree keeps its width: a drag on another handle never takes space from it. Panels clip their content and the editors do not wrap, so a narrower panel
                        // hides text instead of reflowing it.
                        //
                        // The page takes what the rail leaves. Without `min_w_0`, a flex item's
                        // automatic minimum width is its content's min-content width: a wide
                        // table would push this container past the window instead of scrolling
                        // inside it, which also put the table's scrollbars off-screen.
                        div()
                            .flex_1()
                            .min_h_0()
                            .min_w_0()
                            .p_2()
                            .pl_1()
                            .child(if self.page == Page::Monitoring {
                                self.render_monitoring(surfaces, cx)
                            } else if self.http.is_some() {
                        split
                            .child(
                                // The tabs belong to the editor and the response together, so they
                                // get their own island above both. Sharing the panel background
                                // instead would make the strip read as part of the editor card.
                                resizable_panel().child(
                                    div()
                                        .size_full()
                                        .flex()
                                        .flex_col()
                                        .pl_1()
                                        .child(
                                            card()
                                                .flex_none()
                                                .p_1()
                                                .child(self.render_tabs(surfaces, window, cx)),
                                        )
                                        .child(
                                            div().flex_1().min_h_0().pt_2().child(
                                                match self.browsers.get(&self.active) {
                                                    Some(browser) => card()
                                                        .size_full()
                                                        .id("browser-card")
                                                        .test_support()
                                                        .p_2()
                                                        .child(browser.clone())
                                                        .into_any_element(),
                                                    None => {
                                                        // Nothing to analyze yet: the editor keeps the height.
                                                        let layout = if response {
                                                            self.result_layout
                                                        } else {
                                                            ResultLayout::Split
                                                        };
                                                        let show_body =
                                                            layout != ResultLayout::Collapsed;
                                                        let editor_card = card()
                                                            .size_full()
                                                            .id("editor-card")
                                                            .test_support()
                                                            .px_1()
                                                            .pb_2()
                                                            .child(
                                                                // The request toolbar is a fixed row above
                                                                // the editor. The overlay is a sibling after
                                                                // the editor, so it paints over this frame's
                                                                // layout, not the last one's.
                                                                div()
                                                                    .relative()
                                                                    .size_full()
                                                                    .flex()
                                                                    .flex_col()
                                                                    // A key closes the documentation card, as it
                                                                    // closed the kit's own: the caret moves, or
                                                                    // Escape. The key still reaches the editor.
                                                                    .on_key_down({
                                                                        let card = self.hover_card.clone();
                                                                        move |_, _, cx| {
                                                                            card.update(cx, |card, cx| {
                                                                                if card.is_open() {
                                                                                    card.close(cx);
                                                                                }
                                                                            });
                                                                        }
                                                                    })
                                                                    .child(self.render_request_toolbar(cx))
                                                                    .child(
                                                                        div()
                                                                            .flex_1()
                                                                            .min_h_0()
                                                                            .child(
                                                                                Editor::new(&self.editor)
                                                                                    .bordered(false)
                                                                                    .gutter_style(
                                                                                        GutterStyle::default()
                                                                                            .with_gap(gpui_kit::px(3.)),
                                                                                    )
                                                                                    .h_full()
                                                                                    .context_menu(editor_menu(
                                                                                        self.editor.clone(),
                                                                                        true,
                                                                                    )),
                                                                            ),
                                                                    )
                                                                    // The room the JSON path needs below the last request.
                                                                    .child(div().flex_none().h_5())
                                                                    .child(self.paint.frame_overlay(
                                                                        self.render_send_leads(cx),
                                                                        self.render_json_path(surfaces, cx),
                                                                    ))
                                                                    .child(hover_card::overlay(
                                                                        self.editor.clone(),
                                                                        self.hover_card.clone(),
                                                                    )),
                                                            );
                                                        let content = if response {
                                                            self.render_response(window, cx, show_body)
                                                                .into_any_element()
                                                        } else if empty {
                                                            self.render_empty_response(cx)
                                                                .into_any_element()
                                                        } else {
                                                            div().into_any_element()
                                                        };
                                                        let response_card = card()
                                                            .size_full()
                                                            .id("result-card")
                                                            .test_support()
                                                            .p_2()
                                                            .child(content);
                                                        match layout {
                                                            // Stacked by default: a request is wider than it is tall, and the
                                                            // response beneath it keeps the full width for tables. Each
                                                            // panel owns half the gutter, so the splitter's hover line
                                                            // sits in the middle of the gap rather than on a card edge.
                                                            ResultLayout::Split => v_resizable(
                                                                "editor-split",
                                                            )
                                                            .with_state(&self.split)
                                                            .child(
                                                                resizable_panel().child(
                                                                    div()
                                                                        .size_full()
                                                                        .pb_1()
                                                                        .child(editor_card),
                                                                ),
                                                            )
                                                            .child(
                                                                resizable_panel()
                                                                    .size_range(
                                                                        size(16.0)..size(120.0),
                                                                    )
                                                                    .child(
                                                                        div()
                                                                            .size_full()
                                                                            .pt_1()
                                                                            .child(response_card),
                                                                    ),
                                                            )
                                                            .into_any_element(),
                                                            // Folded away: only the response's header row stays, at the
                                                            // bottom, so the editor owns the rest of the height. Its
                                                            // card must size to that row rather than to the whole column.
                                                            ResultLayout::Collapsed => div()
                                                                .size_full()
                                                                .flex()
                                                                .flex_col()
                                                                .child(
                                                                    div()
                                                                        .flex_1()
                                                                        .min_h_0()
                                                                        .pb_1()
                                                                        .child(editor_card),
                                                                )
                                                                .child(
                                                                    div().flex_none().pt_1().child(
                                                                        response_card.h_auto(),
                                                                    ),
                                                                )
                                                                .into_any_element(),
                                                            // The response alone, for reading the data. The content
                                                            // already has its gutter below the tab island.
                                                            ResultLayout::Maximized => div()
                                                                .size_full()
                                                                .flex()
                                                                .flex_col()
                                                                .child(
                                                                    div()
                                                                        .flex_1()
                                                                        .min_h_0()
                                                                        .child(response_card),
                                                                )
                                                                .into_any_element(),
                                                        }
                                                    }
                                                },
                                            ),
                                        ),
                                ),
                            )
                            .into_any_element()
                    } else {
                        card()
                            .size_full()
                            .id("disconnected-card")
                            .test_support()
                            .p_2()
                            .child(self.render_disconnected(cx))
                            .into_any_element()
                    }),
                    ),
            )
            .child(self.render_status(surfaces, cx))
    }
}

/// `query.bool.must[0]`: the copy form of a JSON path. A key with a dot or a leading digit uses
/// brackets so the result stays unambiguous.
fn path_text(path: &[es_dsl_core::Seg]) -> String {
    let mut out = String::new();
    for seg in path {
        match seg {
            es_dsl_core::Seg::Key(key) => {
                let plain = !key.is_empty()
                    && !key.starts_with(|c: char| c.is_ascii_digit())
                    && key
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "_$-".contains(c));
                if plain {
                    if !out.is_empty() {
                        out.push('.');
                    }
                    out.push_str(key);
                } else {
                    out.push_str(&format!(
                        "[\"{}\"]",
                        key.replace('\\', "\\\\").replace('"', "\\\"")
                    ));
                }
            }
            es_dsl_core::Seg::Index(i) => out.push_str(&format!("[{i}]")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp_client::sample_index;
    use crate::test_support::WaitForWindow as _;
    use gpui_kit::component::ThemeMode;
    use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
    use gpui_kit::{TestAppContext, VisualTestContext, WindowVisibility};
    use httpmock::prelude::*;

    /// Indices stay the rows; a shared alias only tags them as one run and is named once. The
    /// members keep their own size and closed state, and the alias chip is not repeated.
    #[test]
    fn an_alias_over_several_indices_tags_their_rows_as_one_run() {
        let names = ["logs", "logs-1", "logs-2", "orders", "archived"]
            .map(String::from)
            .to_vec();
        let aliases = vec!["logs".to_string()];
        let bound = HashMap::from([
            ("logs-1".to_string(), vec!["logs".to_string()]),
            ("logs-2".to_string(), vec!["logs".to_string()]),
        ]);
        let closed = vec!["archived".to_string()];
        let sizes = HashMap::from([("logs-1".to_string(), 100), ("logs-2".to_string(), 200)]);
        let health = HashMap::from([("logs-1".to_string(), HealthStatus::Green)]);
        let docs = HashMap::from([("logs-2".to_string(), 42)]);
        let (indices, alias_rows) =
            target_rows(names, &aliases, &bound, &closed, &sizes, &health, &docs);
        let labels: Vec<&str> = indices.iter().map(|row| row.label.as_str()).collect();
        assert_eq!(labels, ["logs-1", "logs-2", "orders", "archived"]);

        let first = indices[0].group.as_ref().expect("logs-1 joins the run");
        assert_eq!(first.alias, "logs");
        assert_eq!(first.members, ["logs-1", "logs-2"]);
        assert!(
            indices[0].aliases.is_empty(),
            "the group alias is not repeated as a chip"
        );
        assert_eq!(indices[0].size, Some(100));
        assert_eq!(indices[0].health, Some(HealthStatus::Green));
        assert_eq!(indices[0].docs, None);
        assert_eq!(indices[1].docs, Some(42));

        let last = indices[1].group.as_ref().expect("logs-2 joins the run");
        assert_eq!(last.alias, "logs");
        assert_eq!(indices[1].size, Some(200));

        assert!(indices[2].group.is_none());
        assert!(indices[3].closed);
        assert_eq!(alias_rows.len(), 1);
        assert_eq!(alias_rows[0].label, "logs");
    }

    /// One index per alias is not a run: the index keeps its row and the alias stays a chip.
    #[test]
    fn a_single_index_alias_leaves_the_index_row_alone() {
        let names = ["logs", "logs-1"].map(String::from).to_vec();
        let aliases = vec!["logs".to_string()];
        let bound = HashMap::from([("logs-1".to_string(), vec!["logs".to_string()])]);
        let closed = Vec::new();
        let sizes = HashMap::from([("logs-1".to_string(), 100)]);
        let (indices, _) = target_rows(
            names,
            &aliases,
            &bound,
            &closed,
            &sizes,
            &HashMap::new(),
            &HashMap::new(),
        );
        assert_eq!(indices.len(), 1);
        assert_eq!(indices[0].label, "logs-1");
        assert!(indices[0].group.is_none());
        assert_eq!(indices[0].aliases, ["logs"]);
    }

    /// A closed index stays out of a run with open indices; it keeps its alias as a chip instead,
    /// so the alias label is not drawn twice around the fold.
    #[test]
    fn a_closed_index_does_not_join_an_open_alias_run() {
        let names = ["logs", "logs-1", "logs-2"].map(String::from).to_vec();
        let aliases = vec!["logs".to_string()];
        let bound = HashMap::from([
            ("logs-1".to_string(), vec!["logs".to_string()]),
            ("logs-2".to_string(), vec!["logs".to_string()]),
        ]);
        let closed = vec!["logs-2".to_string()];
        let (indices, _) = target_rows(
            names,
            &aliases,
            &bound,
            &closed,
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
        );
        assert_eq!(indices.len(), 2);
        assert!(indices.iter().all(|row| row.group.is_none()));
        assert_eq!(indices[0].aliases, ["logs"]);
        assert_eq!(indices[1].aliases, ["logs"]);
        assert!(indices[1].closed);
    }

    /// A run stays contiguous at its first index's place in the alphabetical list.
    #[test]
    fn a_run_sits_where_its_first_index_would() {
        let names = ["a", "m", "z", "shared"].map(String::from).to_vec();
        let aliases = vec!["shared".to_string()];
        let bound = HashMap::from([
            ("a".to_string(), vec!["shared".to_string()]),
            ("z".to_string(), vec!["shared".to_string()]),
        ]);
        let (indices, _) = target_rows(
            names,
            &aliases,
            &bound,
            &[],
            &HashMap::from([("a".to_string(), 1), ("z".to_string(), 1)]),
            &HashMap::new(),
            &HashMap::new(),
        );
        let labels: Vec<&str> = indices.iter().map(|row| row.label.as_str()).collect();
        assert_eq!(labels, ["a", "z", "m"]);
        assert!(indices[0].group.is_some());
        assert!(indices[1].group.is_some());
        assert!(indices[2].group.is_none());
    }

    /// Real editor, real provider, real server: typing a key prefix opens the menu and Enter inserts the key.
    #[gpui_kit::test]
    fn typing_a_key_prefix_completes_through_the_lsp(cx: &mut TestAppContext) {
        completes_with(cx, "enter");
    }

    /// Tab takes the highlighted suggestion exactly as Enter does.
    #[gpui_kit::test]
    fn tab_accepts_the_highlighted_completion(cx: &mut TestAppContext) {
        completes_with(cx, "tab");
    }

    fn completes_with(cx: &mut TestAppContext, key: &'static str) {
        cx.update(gpui_kit::init);
        // The app's own bindings, so Enter and Tab reach the console's handlers as they do there.
        cx.update(bind_keys);
        let client = LspClient::start(sample_index(), None, es_dsl_core::NoFields).unwrap();
        let (window, console) = cx
            .update(|cx| {
                gpui_kit::open_window(Default::default(), cx, |window, cx| {
                    let library = cx.new(|_| Library::blank());
                    cx.new(|cx| {
                        Console::new(
                            "",
                            sample_index(),
                            client,
                            library,
                            PathBuf::from("unused.json"),
                            window,
                            cx,
                        )
                    })
                })
            })
            .wait(cx);
        attach_cluster(cx, &console);
        let editor = cx.update(|cx| console.read(cx).editor.clone());
        let doc = "POST idx/_search\n{\n  \"";

        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            editor.update(cx, |state, cx| {
                state.focus(window, cx);
                state.set_value(doc, window, cx);
                state.set_selected_range(doc.len()..doc.len(), cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| window.input("q", cx))
            .unwrap();
        // The provider runs on a background task and answers asynchronously.
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("completion-menu").is_some(),
                "menu did not open"
            );
        })
        .unwrap();

        cx.update_window(window, |_, window, cx| window.press(key, cx))
            .unwrap();
        cx.run_until_parked();
        let value = cx.update(|cx| editor.read(cx).value().to_string());
        // The typed `"q` is replaced by the whole quoted key.
        assert_eq!(value, "POST idx/_search\n{\n  \"query\": ");
    }

    /// Accepting a key that the schema says takes an object inserts `{}` and puts the caret inside,
    /// so the next completion is already at the object's keys.
    #[gpui_kit::test]
    fn accepting_an_object_key_leaves_the_caret_inside_the_braces(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let mut index = sample_index();
        index.endpoints[0].body = vec![es_dsl_core::Prop::new(
            "query",
            es_dsl_core::TypeRef::Named("QueryContainer".into()),
        )];
        index.types.insert(
            "QueryContainer".into(),
            vec![es_dsl_core::Prop::new(
                "bool",
                es_dsl_core::TypeRef::Named("BoolQuery".into()),
            )],
        );
        index.types.insert(
            "BoolQuery".into(),
            vec![es_dsl_core::Prop::new("must", es_dsl_core::TypeRef::Other)],
        );
        let client = LspClient::start(index.clone(), None, es_dsl_core::NoFields).unwrap();
        let (window, console) = cx
            .update(|cx| {
                gpui_kit::open_window(Default::default(), cx, |window, cx| {
                    let library = cx.new(|_| Library::blank());
                    cx.new(|cx| {
                        Console::new(
                            "",
                            index,
                            client,
                            library,
                            PathBuf::from("unused.json"),
                            window,
                            cx,
                        )
                    })
                })
            })
            .wait(cx);
        attach_cluster(cx, &console);
        let editor = cx.update(|cx| console.read(cx).editor.clone());
        let doc = "POST idx/_search\n{\n  \"";

        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            editor.update(cx, |state, cx| {
                state.focus(window, cx);
                state.set_value(doc, window, cx);
                state.set_selected_range(doc.len()..doc.len(), cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| window.input("q", cx))
            .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("completion-menu").is_some(),
                "menu did not open"
            );
        })
        .unwrap();

        cx.update_window(window, |_, window, cx| window.press("enter", cx))
            .unwrap();
        cx.run_until_parked();
        let (value, cursor) = cx.update(|cx| {
            let state = editor.read(cx);
            (state.value().to_string(), state.cursor())
        });
        assert_eq!(value, "POST idx/_search\n{\n  \"query\": {}");
        assert_eq!(cursor, value.len() - 1, "caret is between the braces");
    }

    /// A bare quote must not open the menu: with nothing typed the kit preselects its first item,
    /// so the next Enter would insert it (and its `: `) instead of breaking the line. Typing a
    /// character still asks, and so do Ctrl+Space and Ctrl+I.
    #[gpui_kit::test]
    fn a_bare_quote_does_not_open_the_menu(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        cx.update(bind_keys);
        struct Fields;
        impl es_dsl_core::Fields for Fields {
            fn fields(&self, _target: &str) -> std::sync::Arc<[es_dsl_core::Field]> {
                std::sync::Arc::from(["sku", "title"].map(|n| es_dsl_core::Field {
                    name: n.into(),
                    ty: "keyword".into(),
                    nested: false,
                }))
            }
        }
        let mut index = sample_index();
        index.endpoints[0].body = vec![es_dsl_core::Prop::new(
            "query",
            es_dsl_core::TypeRef::Named("QueryContainer".into()),
        )];
        index.types.insert(
            "QueryContainer".into(),
            vec![es_dsl_core::Prop::new(
                "term",
                es_dsl_core::TypeRef::FieldDict(Box::new(es_dsl_core::TypeRef::Named(
                    "TermQuery".into(),
                ))),
            )],
        );
        index.types.insert(
            "TermQuery".into(),
            vec![es_dsl_core::Prop::new("value", es_dsl_core::TypeRef::Other)],
        );
        let client = LspClient::start(index.clone(), None, Fields).unwrap();
        let (window, console) = cx
            .update(|cx| {
                gpui_kit::open_window(Default::default(), cx, |window, cx| {
                    let library = cx.new(|_| Library::blank());
                    cx.new(|cx| {
                        Console::new(
                            "",
                            index,
                            client,
                            library,
                            PathBuf::from("unused.json"),
                            window,
                            cx,
                        )
                    })
                })
            })
            .wait(cx);
        attach_cluster(cx, &console);
        let editor = cx.update(|cx| console.read(cx).editor.clone());
        let doc = "POST idx/_search\n{\n  \n}";
        let at = doc.find("\n}").unwrap();

        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            editor.update(cx, |state, cx| {
                state.focus(window, cx);
                state.set_value(doc, window, cx);
                state.set_selected_range(at..at, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();

        let menu_open = |cx: &mut TestAppContext| {
            cx.update_window(window, |_, window, cx| {
                window.render_frame(cx);
                window.try_find("completion-menu").is_some()
            })
            .unwrap()
        };
        let input = |cx: &mut TestAppContext, text: &str| {
            cx.update_window(window, |_, window, cx| window.input(text, cx))
                .unwrap();
            cx.run_until_parked();
        };
        let enter = |cx: &mut TestAppContext| {
            cx.update_window(window, |_, window, cx| window.press("enter", cx))
                .unwrap();
            cx.run_until_parked();
        };

        // Ctrl+I is the same command, for keyboards where an input method takes Ctrl+Space;
        // with nothing typed it still lists every key of the current object.
        cx.update_window(window, |_, window, cx| window.press("ctrl-i", cx))
            .unwrap();
        cx.run_until_parked();
        assert!(menu_open(cx), "Ctrl+I did not open the menu");
        cx.update_window(window, |_, window, cx| window.press("escape", cx))
            .unwrap();
        cx.run_until_parked();
        assert!(!menu_open(cx), "Escape did not close the menu");
        // The Request menu and the right-click menu dispatch the same action; it has to reach the
        // focused editor, which is where the command lives.
        cx.update_window(window, |_, window, cx| {
            window.dispatch_action(Box::new(ShowCompletions), cx)
        })
        .unwrap();
        cx.run_until_parked();
        assert!(
            menu_open(cx),
            "Suggest completions did not reach the editor"
        );
        cx.update_window(window, |_, window, cx| window.press("escape", cx))
            .unwrap();
        cx.run_until_parked();

        // `query` and `term` in turn, each accepted from a typed prefix.
        for (prefix, key) in [("q", "query"), ("t", "term")] {
            input(cx, "\"");
            input(cx, prefix);
            assert!(menu_open(cx), "no menu for {key}");
            enter(cx);
        }
        // This is where the user typed a quote: the menu stays closed, so Enter breaks the line.
        input(cx, "\"");
        assert!(!menu_open(cx), "a bare quote opened the menu");

        // Ctrl+Space asks explicitly and offers the mapping fields.
        cx.update_window(window, |_, window, cx| window.press("ctrl-space", cx))
            .unwrap();
        cx.run_until_parked();
        assert!(menu_open(cx), "Ctrl+Space did not open the menu");
        enter(cx);

        let (value, cursor) = cx.update(|cx| {
            let state = editor.read(cx);
            (state.value().to_string(), state.cursor())
        });
        assert_eq!(
            value,
            "POST idx/_search\n{\n  \"query\": {\"term\": {\"sku\": }}\n}"
        );
        assert_eq!(cursor, value.find("\"sku\": ").unwrap() + "\"sku\": ".len());
    }

    /// Opening an index's console from inside a window update, as a list click does, replaces the editor text.
    #[gpui_kit::test]
    fn opening_a_new_console_shows_only_its_own_request(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let client = LspClient::start(sample_index(), None, es_dsl_core::NoFields).unwrap();
        let (window, console) = cx
            .update(|cx| {
                gpui_kit::open_window(Default::default(), cx, |window, cx| {
                    let library = cx.new(|_| Library::blank());
                    cx.new(|cx| {
                        Console::new(
                            "",
                            sample_index(),
                            client,
                            library,
                            PathBuf::from("unused.json"),
                            window,
                            cx,
                        )
                    })
                })
            })
            .wait(cx);
        attach_cluster(cx, &console);
        let editor = cx.update(|cx| console.read(cx).editor.clone());
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            console.update(cx, |this, _| {
                this.summary = Some(Summary {
                    name: "c".into(),
                    version: "".into(),
                    identity: Default::default(),
                });
            });
            editor.update(cx, |state, cx| {
                state.set_value("GET old/_search", window, cx)
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, _, cx| {
            console.update(cx, |this, cx| {
                this.open_console("idx".into(), search_text("idx"), cx)
            })
        })
        .unwrap();
        cx.run_until_parked();
        let value = cx.update(|cx| editor.read(cx).value().to_string());
        assert_eq!(value, search_text("idx"));
        // Let the autosave fire: the console that was left must keep its own text.
        cx.executor().advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
        let library = cx.update(|cx| console.read(cx).library.clone());
        let (left, new) = cx.update(|cx| {
            let l = library.read(cx);
            (l.console("c", saved::AUTO_CONSOLE), l.console("c", "idx"))
        });
        assert_eq!(left.as_deref(), Some("GET old/_search"));
        assert_eq!(new, Some(search_text("idx")));
    }

    /// Real editor and server: an unknown key is underlined once the typing pause has passed.
    #[gpui_kit::test]
    fn an_unknown_key_is_underlined_after_a_pause(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let client = LspClient::start(sample_index(), None, es_dsl_core::NoFields).unwrap();
        let (window, console) = cx
            .update(|cx| {
                gpui_kit::open_window(Default::default(), cx, |window, cx| {
                    let library = cx.new(|_| Library::blank());
                    cx.new(|cx| {
                        Console::new(
                            "",
                            sample_index(),
                            client,
                            library,
                            PathBuf::from("unused.json"),
                            window,
                            cx,
                        )
                    })
                })
            })
            .wait(cx);
        attach_cluster(cx, &console);
        let editor = cx.update(|cx| console.read(cx).editor.clone());
        let doc = "POST idx/_search\n{\"nope\": 1";
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            editor.update(cx, |state, cx| {
                state.focus(window, cx);
                // `set_value` emits no change event, so finish the document by typing.
                state.set_value(doc, window, cx);
                state.set_selected_range(doc.len()..doc.len(), cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| window.input("}", cx))
            .unwrap();
        cx.executor().advance_clock(LINT_DELAY * 2);
        cx.run_until_parked();
        let shown = cx.update(|cx| editor.read(cx).diagnostics().map(|d| d.len()));
        assert_eq!(shown, Some(1));
        assert_eq!(cx.update(|cx| console.read(cx).problems), Some(1));

        // Clicking the status-bar count leads to the details: the caret lands on the flagged
        // key and its message opens.
        cx.update_window(window, |_, window, cx| {
            editor.update(cx, |state, cx| state.set_selected_range(0..0, cx));
            console.update(cx, |this, cx| this.show_next_problem(window, cx));
        })
        .unwrap();
        assert!(cx.update(|cx| editor.read(cx).diagnostic_popover().is_some()));
        let cursor = cx.update(|cx| editor.read(cx).cursor());
        assert_eq!(cursor, doc.find("\"nope\"").unwrap());
    }

    /// The check that underlines an unknown key flags its row too, and the flag does not outlive
    /// the text: the editor keeps rows where they were, so another console would inherit it.
    #[gpui_kit::test]
    fn a_flagged_row_follows_the_check_and_leaves_with_the_text(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        let editor = cx.update(|cx| console.read(cx).editor.clone());
        let doc = "POST idx/_search\n{\"nope\": 1";
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            editor.update(cx, |state, cx| {
                state.focus(window, cx);
                state.set_value(doc, window, cx);
                state.set_selected_range(doc.len()..doc.len(), cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| window.input("}", cx))
            .unwrap();
        cx.executor().advance_clock(LINT_DELAY * 2);
        cx.run_until_parked();
        let flagged = cx.update(|cx| console.read(cx).flagged.clone());
        assert_eq!(flagged.get(0), None, "the request line is fine");
        assert!(flagged.get(1).is_some(), "the unknown key is on row 1");

        cx.update_window(window, |_, _, cx| {
            console.update(cx, |this, cx| {
                this.open_console("other".into(), String::new(), cx)
            })
        })
        .unwrap();
        assert_eq!(flagged.get(1), None);
    }

    /// The editor opens its diagnostic bubble when the pointer crosses a flagged range and does
    /// not close it on its own; typing over that text must take it away instead of covering it.
    #[gpui_kit::test]
    fn typing_dismisses_the_diagnostic_bubble(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        let editor = cx.update(|cx| console.read(cx).editor.clone());
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            editor.update(cx, |state, cx| {
                state.focus(window, cx);
                state.set_value("POST idx/_search\n{}", window, cx);
            });
        })
        .unwrap();
        cx.update(|cx| {
            editor.update(cx, |state, cx| {
                state.present_diagnostic(gpui_kit::base::input::DiagnosticEntry::default(), cx)
            })
        });
        assert!(cx.update(|cx| editor.read(cx).diagnostic_popover().is_some()));

        cx.update_window(window, |_, window, cx| window.input(" ", cx))
            .unwrap();

        assert!(cx.update(|cx| editor.read(cx).diagnostic_popover().is_none()));
    }

    /// A client that answers nothing; `switch_to` is handed a `Connected` directly, so the switch
    /// itself needs no request.
    fn cluster(name: &str) -> Connected {
        let client = Client::new(es_client::Config::new("http://127.0.0.1:1")).unwrap();
        Connected {
            client: Arc::new(client),
            version: [8, 19, 0],
            meta: es_client::ClusterMeta::default(),
            name: name.into(),
            identity: es_client::Identity::default(),
        }
    }

    /// A connection switch must not leave the previous connection's tabs behind: clicking one
    /// would resolve its console against the new connection and open empty. The outgoing text
    /// must also stay with the connection it was typed in.
    #[gpui_kit::test]
    fn switching_connections_drops_the_previous_tabs(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let client = LspClient::start(sample_index(), None, es_dsl_core::NoFields).unwrap();
        let (window, console) = cx
            .update(|cx| {
                gpui_kit::open_window(Default::default(), cx, |window, cx| {
                    let library = cx.new(|_| Library::blank());
                    cx.new(|cx| {
                        Console::new(
                            "",
                            sample_index(),
                            client,
                            library,
                            PathBuf::from("unused.json"),
                            window,
                            cx,
                        )
                    })
                })
            })
            .wait(cx);
        attach_cluster(cx, &console);
        let editor = cx.update(|cx| console.read(cx).editor.clone());
        let library = cx.update(|cx| console.read(cx).library.clone());
        // c2 has its own default console.
        cx.update(|cx| {
            library.update(cx, |library, cx| {
                library.set_console("c2", saved::AUTO_CONSOLE, "GET c2/_search", cx)
            });
        });
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            console.update(cx, |this, _| {
                this.summary = Some(Summary {
                    name: "c1".into(),
                    version: "".into(),
                    identity: Default::default(),
                });
                this.tabs = vec![saved::AUTO_CONSOLE.into(), "logs".into()];
                this.active = "logs".into();
            });
            editor.update(cx, |state, cx| {
                state.set_value("GET logs/_search", window, cx);
                state.set_selected_range(0..0, cx);
            });
        })
        .unwrap();
        let done = cluster("c2");
        // The switch hands `open_console` c2's own console and no inherited tab state.
        let text = cx.update(|cx| console.update(cx, |this, cx| this.switch_to(&done, cx)));
        assert_eq!(text.as_deref(), Some("GET c2/_search"));
        cx.update(|cx| {
            let console = console.read(cx);
            assert_eq!(console.tabs, vec![saved::AUTO_CONSOLE.to_string()]);
            assert!(console.active.is_empty());
            assert!(console.panes.is_empty());
            // The outgoing text stayed with c1 instead of moving to c2.
            assert_eq!(
                library.read(cx).console("c1", "logs").as_deref(),
                Some("GET logs/_search")
            );
        });
        // Finishing the switch opens c2's default console.
        let text = text.unwrap();
        cx.update(|cx| {
            console.update(cx, |this, cx| {
                this.open_console(saved::AUTO_CONSOLE.into(), text, cx)
            });
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let console = console.read(cx);
            assert_eq!(console.active, saved::AUTO_CONSOLE);
            assert_eq!(console.tabs, vec![saved::AUTO_CONSOLE.to_string()]);
        });
        assert_eq!(
            cx.update(|cx| editor.read(cx).value().to_string()),
            "GET c2/_search"
        );
        // Reconnecting the same cluster keeps the open tabs.
        cx.update(|cx| {
            console.update(cx, |this, _| {
                this.tabs = vec![saved::AUTO_CONSOLE.into(), "logs".into()];
                this.active = "logs".into();
            });
        });
        let again = cx.update(|cx| console.update(cx, |this, cx| this.switch_to(&done, cx)));
        assert_eq!(again, None);
        cx.update(|cx| {
            assert_eq!(
                console.read(cx).tabs,
                vec![saved::AUTO_CONSOLE.to_string(), "logs".to_string()]
            );
        });
    }

    /// The switcher is also the place to create a connection: adding one opens the dialog on a
    /// blank form, and managing the saved list stays reachable from the same menu.
    #[gpui_kit::test]
    fn the_connection_menu_offers_adding_a_connection(cx: &mut TestAppContext) {
        let (window, _console) = console_window(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
            window.click("connections", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find_by_label("Add connection…").is_some());
            assert!(window.try_find_by_label("Manage connections…").is_some());
        })
        .unwrap();
    }

    /// The dialog the switcher opens has the saved list on the left and every action on the right,
    /// including when no connection is saved yet.
    #[gpui_kit::test]
    fn the_connections_dialog_shows_the_saved_list_and_actions(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            console.update(cx, |this, cx| this.open_connections(None, window, cx));
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find_by_label("New connection").is_some());
            assert!(window.try_find_by_label("Test connection").is_some());
            assert!(window.try_find_by_label("Save").is_some());
            assert!(window.try_find_by_label("Connect").is_some());
        })
        .unwrap();
    }

    /// Nodes, templates, tasks and pipelines have no Data Browser, so a double-click on one puts
    /// its request in the REST console. A Data Browser that is in front has to give way, or the
    /// request would land in an editor the window does not show.
    #[gpui_kit::test]
    fn a_double_click_on_a_catalog_row_opens_the_rest_console(cx: &mut TestAppContext) {
        use gpui_kit::component::IndexPath;
        let (window, console) = console_window(cx);
        let (editor, targets) = cx.update(|cx| {
            let console = console.read(cx);
            (console.editor.clone(), console.targets.clone())
        });
        let http = Arc::new(Client::new(es_client::Config::new("http://127.0.0.1:1")).unwrap());
        let browser = cx
            .update_window(window, |_, window, cx| {
                window.activate_window();
                console.update(cx, |this, _| {
                    this.summary = Some(Summary {
                        name: "c1".into(),
                        version: "".into(),
                        identity: Default::default(),
                    });
                    this.http = Some(http.clone());
                });
                targets.update(cx, |list, cx| {
                    list.delegate_mut().set(
                        Folder::Nodes,
                        vec![Row {
                            label: "n1".into(),
                            text: "GET _nodes/n1".into(),
                            ..Default::default()
                        }],
                    );
                    cx.notify();
                });
                cx.new(|cx| DataBrowser::new("logs".into(), http.clone(), None, false, window, cx))
            })
            .unwrap();
        // As after opening an index: a browser tab in front of the editor.
        cx.update(|cx| {
            console.update(cx, |this, _| {
                this.browsers.insert("table:logs".into(), browser);
                this.tabs.push("table:logs".into());
                this.active = "table:logs".into();
            });
        });
        // The folder starts closed; opening it puts its only row on line 2, after the Consoles
        // and Nodes folder lines.
        cx.update(|cx| {
            targets.update(cx, |list, cx| {
                list.delegate_mut().activate(IndexPath::new(1));
                cx.notify();
            });
        });
        // A click is a pointer release followed by a confirm; the second release within the
        // double-click interval opens. Emitting both inside one window update keeps the pair
        // inside the interval whatever the machine is doing.
        let confirm = |window: &mut Window, cx: &mut App| {
            targets.update(cx, |list, cx| {
                let ix = IndexPath::new(2);
                list.set_selected_index(Some(ix), window, cx);
                list.delegate_mut().note_pointer_click();
                cx.emit(ListEvent::Confirm(ix));
            });
        };
        cx.update_window(window, |_, window, cx| {
            confirm(window, cx);
            confirm(window, cx);
        })
        .unwrap();
        cx.run_until_parked();
        // Exactly one copy: the first click only selected.
        assert_eq!(
            cx.update(|cx| editor.read(cx).value().to_string()),
            "GET _nodes/n1\n",
            "the request lands in the editor"
        );
        cx.update(|cx| {
            let console = console.read(cx);
            assert_eq!(
                console.active,
                saved::AUTO_CONSOLE,
                "the console is in front again"
            );
            assert_eq!(
                &*console.request_line, "GET _nodes/n1",
                "the title bar names the request the click opened"
            );
        });
    }

    /// Closing a Data Browser tab must not leave a saved console named after it: the editor still
    /// holds the console that the browser replaced, and that text is what a save would store.
    #[gpui_kit::test]
    fn closing_a_data_browser_saves_no_console_for_it(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        let (editor, library) = cx.update(|cx| {
            let console = console.read(cx);
            (console.editor.clone(), console.library.clone())
        });
        let http = Arc::new(Client::new(es_client::Config::new("http://127.0.0.1:1")).unwrap());
        let browser = cx
            .update_window(window, |_, window, cx| {
                window.activate_window();
                editor.update(cx, |state, cx| {
                    state.set_value("GET _cat/health", window, cx)
                });
                console.update(cx, |this, _| {
                    this.summary = Some(Summary {
                        name: "c1".into(),
                        version: "".into(),
                        identity: Default::default(),
                    });
                });
                cx.new(|cx| DataBrowser::new("logs".into(), http.clone(), None, false, window, cx))
            })
            .unwrap();
        cx.update(|cx| {
            console.update(cx, |this, cx| {
                this.tabs = vec![saved::AUTO_CONSOLE.into(), "table:logs".into()];
                this.active = "table:logs".into();
                this.browsers.insert("table:logs".into(), browser);
                this.close_tab(1, cx);
            });
        });
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(library.read(cx).console("c1", "table:logs").is_none());
        });
    }

    /// A closed index must not get a Data Browser: its document APIs answer 400 until it is
    /// reopened. The tree row, palette and shortcut all call `open_browser`.
    #[gpui_kit::test]
    fn a_closed_index_does_not_open_a_data_browser(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        attach_cluster(cx, &console);
        let targets = cx.update(|cx| console.read(cx).targets.clone());
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            targets.update(cx, |list, cx| {
                list.delegate_mut().set(
                    Folder::Indices,
                    vec![Row {
                        label: "closed".into(),
                        text: "GET closed/_search".into(),
                        closed: true,
                        ..Default::default()
                    }],
                );
                cx.notify();
            });
        })
        .unwrap();
        cx.update(|cx| {
            console.update(cx, |this, cx| this.open_browser("closed".into(), cx));
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let console = console.read(cx);
            assert!(console.browsers.is_empty(), "no Data Browser is created");
            assert!(
                !console.tabs.iter().any(|tab| tab == &browser_key("closed")),
                "no tab is added for the closed index"
            );
        });
    }

    /// The tree opens with its commands as one toolbar: assistive technology hears a toolbar,
    /// each icon-only button carries a name, and the arrow keys move along it. The filter is a
    /// field that is always there, not a search mode the toolbar would toggle on.
    #[gpui_kit::test]
    fn the_tree_commands_are_a_named_toolbar(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        // Connecting would start the refresh loops against a cluster; the toolbar only needs the
        // state that makes the sidebar visible.
        cx.update(|cx| {
            console.update(cx, |this, _| {
                this.summary = Some(Summary {
                    name: "c1".into(),
                    version: "".into(),
                    identity: Default::default(),
                });
                this.online = true;
                this.http = Some(Arc::new(
                    Client::new(es_client::Config::new("http://127.0.0.1:1")).unwrap(),
                ));
            });
        });
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
            assert!(!window.find_all_by_role(Role::Toolbar).is_empty());
            // The toggle that owns the tree leads the title bar row, next to the panel it shows
            // and hides; among the request commands it was easy to miss.
            let toggle = window
                .try_find("toggle-tree")
                .expect("the tree toggle is in the title bar");
            let save = window.try_find("save-console").expect("the save button");
            assert!(
                toggle.bounds().origin.x < save.bounds().origin.x,
                "the tree toggle comes before the other window commands ({} vs {})",
                toggle.bounds().origin.x.as_f32(),
                save.bounds().origin.x.as_f32()
            );
            for label in ["Reload the tree", "Disconnect"] {
                assert!(window.try_find_by_label(label).is_some(), "{label}");
            }
            // The filter field is a permanent row of the tree, so it is focusable and named
            // before the user asks for it.
            assert!(
                window.try_find_by_label("Filter").is_some(),
                "the tree shows its filter field without a toggle"
            );
        })
        .unwrap();
        // The toolbar owns the arrow keys: from the first button they move to the next.
        cx.update_window(window, |_, window, cx| {
            // Tab reaches the toolbar's buttons like any other control; stop on the first one.
            // A frame between steps matters: the tab order is built while painting.
            for _ in 0..80 {
                window.focus_next(cx);
                window.render_frame(cx);
                if window.find_by_label("Reload the tree").focused() == Some(true) {
                    break;
                }
            }
        })
        .unwrap();
        cx.simulate_keystrokes(window, "right");
        cx.update_window(window, |_, window, _| {
            assert_eq!(window.find_by_label("Disconnect").focused(), Some(true));
        })
        .unwrap();
        cx.update_window(window, |_, window, _| {
            assert_eq!(window.find_by_label("Disconnect").focused(), Some(true));
        })
        .unwrap();
    }

    /// The tree opens at its own width, not at the width the group held before the tree existed.
    /// The group tracks a size per panel index, and the editor had already recorded the full
    /// width when it was alone; inserting the tree in front must not adopt that number.
    #[gpui_kit::test]
    fn the_tree_opens_at_its_own_width(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        // One frame without a connection: the editor is not shown, so the split group records
        // nothing before the tree appears beside it.
        cx.update(|cx| {
            console.update(cx, |this, _| {
                this.summary = None;
                this.http = None;
            })
        });
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
        })
        .unwrap();
        cx.update(|cx| {
            console.update(cx, |this, _| {
                this.summary = Some(Summary {
                    name: "c1".into(),
                    version: "".into(),
                    identity: Default::default(),
                });
                this.http = Some(Arc::new(
                    Client::new(es_client::Config::new("http://127.0.0.1:1")).unwrap(),
                ));
            });
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let card = window.try_find("editor-card").expect("the editor card");
            let x = card.bounds().origin.x.as_f32();
            assert!(
                (200.0..400.0).contains(&x),
                "the tree keeps its own width; the editor starts at {x}"
            );
        })
        .unwrap();
    }

    /// The splitter is the tree's trailing edge. Closing the tree removes the group's handle with
    /// it, so the content takes the full width instead of keeping a hairline at the window's edge.
    #[gpui_kit::test]
    fn closing_the_tree_takes_its_splitter_away(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        cx.update(|cx| {
            console.update(cx, |this, _| {
                this.summary = Some(Summary {
                    name: "c1".into(),
                    version: "".into(),
                    identity: Default::default(),
                });
                this.http = Some(Arc::new(
                    Client::new(es_client::Config::new("http://127.0.0.1:1")).unwrap(),
                ));
            });
        });
        let open_x = cx
            .update_window(window, |_, window, cx| {
                window.activate_window();
                window.render_frame(cx);
                window.find("editor-card").bounds().origin.x
            })
            .unwrap();
        cx.update_window(window, |_, window, cx| window.click("toggle-tree", cx))
            .unwrap();
        cx.run_until_parked();
        let closed_x = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                assert!(
                    !console.read(cx).sidebar_open,
                    "the toggle should close the tree"
                );
                window.find("editor-card").bounds().origin.x
            })
            .unwrap();
        assert!(
            closed_x < open_x,
            "the editor takes the tree's width back ({closed_x:?} vs {open_x:?})"
        );
    }

    /// The chevron on an index row is its own control: it expands the row without opening the
    /// index, and names the row it would reveal or hide.
    #[gpui_kit::test]
    fn the_index_chevron_expands_the_row(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        let targets = cx.update(|cx| console.read(cx).targets.clone());
        cx.update(|cx| {
            console.update(cx, |this, _| {
                this.http = Some(Arc::new(
                    Client::new(es_client::Config::new("http://127.0.0.1:1")).unwrap(),
                ));
            });
            targets.update(cx, |list, cx| {
                list.delegate_mut().set(
                    Folder::Indices,
                    vec![Row {
                        label: "logs".into(),
                        text: "GET logs/_search".into(),
                        ..Default::default()
                    }],
                );
                cx.notify();
            });
        });
        // The row lives in the Indices slot, and the chevron's id hangs off the row's.
        let chevron = ("tree-expand", row_id("1/logs") as usize);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
            assert!(window.try_find_by_label("Show fields of logs").is_some());
            window.click(chevron, cx);
            window.render_frame(cx);
            assert!(
                window.try_find_by_label("Hide fields of logs").is_some(),
                "the chevron expands the row"
            );
            window.click(chevron, cx);
            window.render_frame(cx);
            assert!(
                window.try_find_by_label("Show fields of logs").is_some(),
                "the chevron collapses it again"
            );
        })
        .unwrap();
    }

    /// A shared alias is a subordinate label under its index run, not a parent row: both indices
    /// keep their own expandable rows and the alias is named once with its members.
    #[gpui_kit::test]
    fn a_shared_alias_is_a_label_under_its_index_run(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        let targets = cx.update(|cx| console.read(cx).targets.clone());
        cx.update(|cx| {
            console.update(cx, |this, _| {
                this.http = Some(Arc::new(
                    Client::new(es_client::Config::new("http://127.0.0.1:1")).unwrap(),
                ));
            });
            targets.update(cx, |list, cx| {
                let group = Group {
                    alias: "demo-shared".into(),
                    members: vec!["index1".into(), "index2".into()],
                };
                list.delegate_mut().set(
                    Folder::Indices,
                    vec![
                        Row {
                            label: "index1".into(),
                            text: "GET index1/_search".into(),
                            group: Some(group.clone()),
                            ..Default::default()
                        },
                        Row {
                            label: "index2".into(),
                            text: "GET index2/_search".into(),
                            group: Some(group),
                            ..Default::default()
                        },
                    ],
                );
                cx.notify();
            });
        });
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
            assert!(window.try_find_by_label("Show fields of index1").is_some());
            assert!(window.try_find_by_label("Show fields of index2").is_some());
            assert!(
                window
                    .try_find_by_label("Alias demo-shared: index1, index2")
                    .is_some(),
                "the run names its shared alias once"
            );
            assert!(
                window
                    .try_find_by_label("Show indices of demo-shared")
                    .is_none(),
                "the alias is not a parent row with a chevron"
            );
        })
        .unwrap();
    }

    /// An index shows the aliases bound to it, named in the accessibility tree; one with none, and
    /// every alias row, draws no chip.
    #[gpui_kit::test]
    fn an_index_row_shows_its_aliases(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        let targets = cx.update(|cx| console.read(cx).targets.clone());
        let row = |label: &str, aliases: &[&str]| Row {
            label: label.into(),
            text: format!("GET {label}/_search"),
            aliases: aliases.iter().map(|a| a.to_string()).collect(),
            ..Default::default()
        };
        cx.update(|cx| {
            targets.update(cx, |list, cx| {
                let d = list.delegate_mut();
                d.set(
                    Folder::Indices,
                    vec![
                        row("logs-1", &["logs"]),
                        row("logs-2", &["logs", "logs-write"]),
                        row("plain", &[]),
                    ],
                );
                d.set(Folder::Aliases, vec![row("logs", &[])]);
                cx.notify();
            });
        });
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
            assert!(
                window
                    .try_find_by_label("Aliases of logs-1: logs")
                    .is_some()
            );
            assert!(
                window
                    .try_find_by_label("Aliases of logs-2: logs, logs-write")
                    .is_some(),
                "several aliases share one chip"
            );
            assert!(window.try_find_by_label("Aliases of plain: ").is_none());
            assert!(window.try_find_by_label("Aliases of logs: ").is_none());
        })
        .unwrap();
    }

    /// Disconnecting collapses the tabs to the default console but keeps the draft; a click on the
    /// remaining tab must not load an empty console over it.
    #[gpui_kit::test]
    fn disconnecting_keeps_the_draft_and_collapses_the_tabs(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let client = LspClient::start(sample_index(), None, es_dsl_core::NoFields).unwrap();
        let (window, console) = cx
            .update(|cx| {
                gpui_kit::open_window(Default::default(), cx, |window, cx| {
                    let library = cx.new(|_| Library::blank());
                    cx.new(|cx| {
                        Console::new(
                            "",
                            sample_index(),
                            client,
                            library,
                            PathBuf::from("unused.json"),
                            window,
                            cx,
                        )
                    })
                })
            })
            .wait(cx);
        attach_cluster(cx, &console);
        let editor = cx.update(|cx| console.read(cx).editor.clone());
        let library = cx.update(|cx| console.read(cx).library.clone());
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            console.update(cx, |this, _| {
                this.summary = Some(Summary {
                    name: "c1".into(),
                    version: "".into(),
                    identity: Default::default(),
                });
                this.tabs = vec![saved::AUTO_CONSOLE.into(), "logs".into()];
                this.active = "logs".into();
            });
            editor.update(cx, |state, cx| {
                state.set_value("GET logs/_search", window, cx);
                state.set_selected_range(0..0, cx);
            });
        })
        .unwrap();
        cx.update(|cx| console.update(cx, |this, cx| this.disconnect(cx)));
        cx.run_until_parked();
        cx.update(|cx| {
            let console = console.read(cx);
            assert_eq!(console.tabs, vec![saved::AUTO_CONSOLE.to_string()]);
            assert_eq!(console.active, saved::AUTO_CONSOLE);
            assert!(console.panes.is_empty());
            assert_eq!(
                library.read(cx).console("c1", "logs").as_deref(),
                Some("GET logs/_search")
            );
        });
        // Without a connection the tab has nothing to load; the draft stays.
        cx.update(|cx| console.update(cx, |this, cx| this.select_tab(0, cx)));
        cx.run_until_parked();
        assert_eq!(
            cx.update(|cx| editor.read(cx).value().to_string()),
            "GET logs/_search"
        );
    }

    /// The editor and its tabs exist only inside a connection. After a disconnect — or a failed
    /// reconnect on startup, which leaves the same state — the window offers the connections
    /// instead of a console that looks ready to run.
    #[gpui_kit::test]
    fn a_disconnected_console_offers_connections_instead_of_the_editor(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
            assert!(window.try_find("editor-card").is_some());
        })
        .unwrap();
        cx.update(|cx| console.update(cx, |this, cx| this.disconnect(cx)));
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("editor-card").is_none(),
                "a disconnected console does not show the editor"
            );
            assert!(window.try_find("disconnected-card").is_some());
            assert!(window.try_find_by_label("Add connection…").is_some());
            assert!(window.try_find_by_label("Manage connections…").is_some());
            assert!(
                window
                    .try_find(("console-tab", row_id(saved::AUTO_CONSOLE)))
                    .is_none(),
                "the tab strip belongs to the connection"
            );
        })
        .unwrap();
    }

    #[test]
    fn a_json_path_copies_in_dot_and_bracket_form() {
        use es_dsl_core::Seg;
        let path = [
            Seg::Key("query".into()),
            Seg::Key("bool".into()),
            Seg::Key("must".into()),
            Seg::Index(0),
            Seg::Key("match".into()),
        ];
        assert_eq!(path_text(&path), "query.bool.must[0].match");
        // A key that would read as several steps, or as a bare number, takes brackets.
        assert_eq!(
            path_text(&[Seg::Key("a.b".into()), Seg::Key("2x".into())]),
            "[\"a.b\"][\"2x\"]"
        );
        assert_eq!(path_text(&[]), "");
    }

    /// The path at the caret is a trail, not one grey string, and the whole trail is a single
    /// copy target. It is docked below the request it describes, left edges aligned with the
    /// request toolbar above, and not in the status bar at the far edge of the window.
    #[gpui_kit::test]
    fn the_json_path_is_docked_below_the_request_as_a_copyable_trail(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        let editor = cx.update(|cx| console.read(cx).editor.clone());
        let text =
            "POST logs/_search\n{\"query\": {\"bool\": {\"must\": [{\"match_all\": {}}]}}}\n";
        let marker = "\"match_all\": {";
        let cursor = text.find(marker).unwrap() + marker.len();
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            editor.update(cx, |state, cx| {
                state.set_value(text, window, cx);
                state.set_selected_range(cursor..cursor, cx);
            });
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            // The accessible name is exact, so it also pins the copy form of the path.
            let path = window
                .try_find_by_label("Copy JSON path query.bool.must[0].match_all")
                .expect("the caret's path should be one copy target");
            let toolbar = window.find("request-toolbar").bounds();
            let editor_card = window.find("editor-card").bounds();
            let path = path.bounds();
            assert!(
                path.origin.y > toolbar.origin.y,
                "the path is below the request, the toolbar row above the editor"
            );
            assert!(
                path.origin.y + path.size.height <= editor_card.origin.y + editor_card.size.height,
                "the path stays inside the editor card"
            );
        })
        .unwrap();
    }

    #[test]
    fn the_title_bar_context_follows_the_active_tab() {
        // A Data Browser wins over whatever the hidden console still holds: its target is what
        // the tab shows.
        assert_eq!(
            title_context(&browser_key("logs"), "GET ignored"),
            Some(TitleContext::Browser("logs".into()))
        );
        assert_eq!(
            title_context("console", "POST logs/_search"),
            Some(TitleContext::Request("POST logs/_search".into()))
        );
        assert_eq!(
            title_context("console", ""),
            Some(TitleContext::Console("console".into()))
        );
        assert_eq!(title_context("", "GET a"), None);
    }

    #[test]
    fn the_request_line_is_the_first_line_of_the_active_block() {
        let text = "GET a/_search\n\nPOST b/_search?pretty\n{\"x\": 1}\n";
        let spans = es_dsl_core::block_spans(text);
        assert_eq!(block_request_line(text, None), "");
        assert_eq!(block_request_line(text, spans.first()), "GET a/_search");
        assert_eq!(
            block_request_line(text, spans.get(1)),
            "POST b/_search?pretty"
        );
    }

    /// The title bar answers "where am I": the connection, then the target the Data Browser shows.
    #[gpui_kit::test]
    fn the_title_bar_names_the_connection_and_the_open_target(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            console.update(cx, |this, _| {
                this.summary = Some(Summary {
                    name: "c1".into(),
                    version: "8.19.0".into(),
                    identity: Default::default(),
                });
                this.tabs = vec![saved::AUTO_CONSOLE.into(), browser_key("logs")];
                this.active = browser_key("logs");
            });
            window.render_frame(cx);
        })
        .unwrap();
        cx.update_window(window, |_, window, _| {
            assert_eq!(window.find("connections").label(), Some("c1"));
            assert_eq!(window.find("crumb-target").label(), Some("logs"));
        })
        .unwrap();
    }

    /// Moving the cursor into another request changes what the context crumb names.
    #[gpui_kit::test]
    fn the_title_bar_tracks_the_request_under_the_cursor(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        let editor = cx.update(|cx| console.read(cx).editor.clone());
        let doc = "GET a/_search\n\nPOST b/_search\n{\"x\": 1}\n";
        let at = doc.find("POST").unwrap();
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            editor.update(cx, |state, cx| {
                state.set_value(doc, window, cx);
                state.set_selected_range(at..at, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(&*console.read(cx).request_line, "POST b/_search");
        });
    }

    /// Opening a request the console already contained must move the caret to it: the title bar
    /// names the request that was opened, not the one the caret happened to sit in.
    #[gpui_kit::test]
    fn reopening_a_request_moves_the_title_bar_to_it(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        let (editor, library) = cx.update(|cx| {
            let console = console.read(cx);
            (console.editor.clone(), console.library.clone())
        });
        let text = format!("GET a/_search\n\n{}", search_text("logs"));
        cx.update(|cx| {
            console.update(cx, |this, _| {
                this.summary = Some(Summary {
                    name: "c1".into(),
                    version: "".into(),
                    identity: Default::default(),
                });
                this.tabs = vec![saved::AUTO_CONSOLE.into(), "logs".into()];
                this.active = "logs".into();
            });
            library.update(cx, |library, cx| {
                library.set_console("c1", "logs", &text, cx)
            });
        });
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            editor.update(cx, |state, cx| {
                state.set_value(&text, window, cx);
                state.set_selected_range(0..0, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(&*console.read(cx).request_line, "GET a/_search");
        });
        cx.update(|cx| console.update(cx, |this, cx| this.open_named("logs".into(), cx)));
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(&*console.read(cx).request_line, "GET logs/_search");
        });
    }

    /// Picking a line in the tree puts its path in the title bar: the folder, then the row. Going
    /// back to a tab hands the title bar back to the console.
    #[gpui_kit::test]
    fn selecting_a_tree_row_names_its_path_in_the_title_bar(cx: &mut TestAppContext) {
        use gpui_kit::component::IndexPath;
        let (window, console) = console_window(cx);
        let targets = cx.update(|cx| console.read(cx).targets.clone());
        cx.update(|cx| {
            console.update(cx, |this, _| {
                this.summary = Some(Summary {
                    name: "c1".into(),
                    version: "".into(),
                    identity: Default::default(),
                });
                this.http = Some(Arc::new(
                    Client::new(es_client::Config::new("http://127.0.0.1:1")).unwrap(),
                ));
            });
            targets.update(cx, |list, cx| {
                list.delegate_mut().set(
                    Folder::Nodes,
                    vec![Row {
                        label: "n1".into(),
                        text: "GET _nodes/n1".into(),
                        ..Default::default()
                    }],
                );
                // The folder starts closed; opening it puts its only row on line 2, after the
                // Consoles and Nodes folder lines.
                list.delegate_mut().activate(IndexPath::new(1));
                cx.notify();
            });
        });
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
            // A single click selects without opening anything; the row's path is the location.
            targets.update(cx, |list, cx| {
                let ix = IndexPath::new(2);
                list.set_selected_index(Some(ix), window, cx);
                list.delegate_mut().note_pointer_click();
                cx.emit(ListEvent::Confirm(ix));
            });
            window.render_frame(cx);
        })
        .unwrap();
        cx.update(|cx| {
            assert!(
                console.read(cx).tree_crumb.is_some(),
                "the click should set the tree crumb"
            );
        });
        cx.update_window(window, |_, window, _| {
            assert_eq!(window.find("crumb-folder").label(), Some("Nodes"));
            assert_eq!(window.find("crumb-row").label(), Some("n1"));
        })
        .unwrap();
        // A tab is the location again: the tree stops naming the title bar.
        cx.update(|cx| console.update(cx, |this, cx| this.select_tab(0, cx)));
        cx.run_until_parked();
        cx.update(|cx| assert!(console.read(cx).tree_crumb.is_none()));
    }

    /// A field line is one level below its index, so the title bar adds it instead of replacing
    /// the index with it.
    #[gpui_kit::test]
    fn selecting_a_field_names_it_under_its_index(cx: &mut TestAppContext) {
        use gpui_kit::component::IndexPath;
        let (window, console) = console_window(cx);
        let targets = cx.update(|cx| console.read(cx).targets.clone());
        cx.update(|cx| {
            console.update(cx, |this, _| {
                this.summary = Some(Summary {
                    name: "c1".into(),
                    version: "".into(),
                    identity: Default::default(),
                });
                this.http = Some(Arc::new(
                    Client::new(es_client::Config::new("http://127.0.0.1:1")).unwrap(),
                ));
            });
            targets.update(cx, |list, cx| {
                list.delegate_mut().set(
                    Folder::Indices,
                    vec![Row {
                        label: "logs".into(),
                        text: "GET logs/_search".into(),
                        ..Default::default()
                    }],
                );
                // The Consoles folder is always shown; Indices follows it and starts open, so the
                // index is on line 2 and its expanded field on line 3.
                list.delegate_mut().toggle_fields_in(
                    Folder::Indices,
                    "logs",
                    Some(vec![FieldRow::new("msg", "text")]),
                );
                cx.notify();
            });
        });
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
            targets.update(cx, |list, cx| {
                let ix = IndexPath::new(3);
                list.set_selected_index(Some(ix), window, cx);
                list.delegate_mut().note_pointer_click();
                cx.emit(ListEvent::Confirm(ix));
            });
            window.render_frame(cx);
        })
        .unwrap();
        cx.update_window(window, |_, window, _| {
            assert_eq!(window.find("crumb-folder").label(), Some("Indices"));
            // An index keeps its menu-bearing crumb; the field follows it.
            assert_eq!(window.find("crumb-target").label(), Some("logs"));
            assert_eq!(window.find("crumb-field").label(), Some("msg"));
        })
        .unwrap();
    }

    /// Moving the caret back into the request editor takes the title bar back from the tree, even
    /// when the caret stays inside the block the console was already showing. Without this, a
    /// single-request console keeps naming the tree row no matter where the user clicks.
    #[gpui_kit::test]
    fn moving_the_caret_takes_the_title_bar_back_from_the_tree(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        let editor = cx.update(|cx| console.read(cx).editor.clone());
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            editor.update(cx, |state, cx| {
                state.set_value("GET a/_search\n", window, cx);
                state.set_selected_range(0..0, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        // As after a click in the tree, while the console keeps its document and caret.
        cx.update(|cx| {
            console.update(cx, |this, _| {
                this.tree_crumb = Some(TreeCrumb {
                    folder: Folder::Nodes,
                    label: Some("n1".into()),
                    field: None,
                });
            });
        });
        cx.update_window(window, |_, _, cx| {
            editor.update(cx, |state, cx| state.set_selected_range(2..2, cx));
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(
                console.read(cx).tree_crumb.is_none(),
                "the caret is in the editor again"
            );
        });
    }

    /// A REST console's path starts at the Consoles folder, like the tree's. While a request is
    /// under the caret it follows; otherwise the console's own name does, so the path never ends
    /// at the folder and never goes empty.
    #[gpui_kit::test]
    fn the_title_bar_path_of_a_console_starts_at_consoles(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        let editor = cx.update(|cx| console.read(cx).editor.clone());
        cx.update(|cx| {
            console.update(cx, |this, _| {
                this.summary = Some(Summary {
                    name: "c1".into(),
                    version: "".into(),
                    identity: Default::default(),
                });
                this.tabs = vec!["ops".into()];
                this.active = "ops".into();
            });
        });
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            editor.update(cx, |state, cx| {
                state.set_value("\n\nGET _cluster/health\n", window, cx);
                state.set_selected_range(0..0, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| window.render_frame(cx))
            .unwrap();
        cx.update_window(window, |_, window, _| {
            assert_eq!(window.find("crumb-consoles").label(), Some("Consoles"));
            assert!(window.try_find("crumb-console").is_none());
        })
        .unwrap();

        // Off every request the name of the console takes the request's place.
        cx.update_window(window, |_, window, cx| {
            editor.update(cx, |state, cx| {
                state.set_value("", window, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| window.render_frame(cx))
            .unwrap();
        cx.update_window(window, |_, window, _| {
            assert_eq!(window.find("crumb-consoles").label(), Some("Consoles"));
            assert_eq!(window.find("crumb-console").label(), Some("ops"));
            assert!(window.try_find("crumb-request").is_none());
        })
        .unwrap();
    }

    /// The title bar names the request under the caret and not the console: the active tab right
    /// below already carries the console's name.
    #[gpui_kit::test]
    fn the_title_bar_names_the_request_and_leaves_the_console_to_the_tab(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        let editor = cx.update(|cx| console.read(cx).editor.clone());
        cx.update(|cx| {
            console.update(cx, |this, _| {
                this.summary = Some(Summary {
                    name: "c1".into(),
                    version: "".into(),
                    identity: Default::default(),
                });
                this.tabs = vec!["ops".into()];
                this.active = "ops".into();
            });
        });
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            editor.update(cx, |state, cx| {
                state.set_value("GET _cluster/health\n", window, cx);
                state.set_selected_range(0..0, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| window.render_frame(cx))
            .unwrap();
        cx.update_window(window, |_, window, _| {
            assert_eq!(
                window.find("crumb-request").label(),
                Some("GET _cluster/health")
            );
        })
        .unwrap();
    }

    /// The crumb badges only the verbs it knows; anything else stays one path, so a half-typed or
    /// malformed line never grows a fake method badge.
    #[test]
    fn a_request_crumb_badges_only_a_known_method() {
        assert_eq!(
            request_parts("GET _cluster/health"),
            ("GET", "_cluster/health")
        );
        assert_eq!(
            request_parts("  DELETE \t no-such-index-xyz"),
            ("DELETE", "no-such-index-xyz")
        );
        assert_eq!(
            request_parts("GET"),
            ("GET", ""),
            "the target is still typing"
        );
        assert_eq!(request_parts("grep foo"), ("", "grep foo"));
        assert_eq!(request_parts(""), ("", ""));
        assert!(paint::method_color("POST", false).is_some());
        assert!(
            paint::method_color("post", false).is_none(),
            "methods are upper case"
        );
    }

    /// Format is in a fixed row above the editor. Send is an icon in the gutter, left of the first
    /// line of every request, whether or not the caret is in it; with no request there is none.
    #[gpui_kit::test]
    fn send_is_in_the_gutter_of_the_request_and_format_in_a_fixed_row(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        let editor = cx.update(|cx| console.read(cx).editor.clone());
        cx.update(|cx| {
            console.update(cx, |this, _| {
                this.tabs = vec!["ops".into()];
                this.active = "ops".into();
            });
        });
        let doc = "GET a/_search\n{\n  \"query\": {\n    \"match_all\": {}\n  }\n}\n\n\
                   GET b/_search\n{\n  \"query\": {\n    \"match_all\": {}\n  }\n}\n";
        let second = doc.find("GET b").unwrap();
        let place = |cx: &mut TestAppContext, text: &'static str, caret: usize| {
            cx.update_window(window, |_, window, cx| {
                window.activate_window();
                editor.update(cx, |state, cx| {
                    state.set_value(text, window, cx);
                    state.set_selected_range(caret..caret, cx);
                });
            })
            .unwrap();
            cx.run_until_parked();
            for _ in 0..2 {
                cx.update_window(window, |_, window, cx| window.render_frame(cx))
                    .unwrap();
            }
        };
        let position = |cx: &mut TestAppContext, id: &'static str| {
            cx.update_window(window, |_, window, _| {
                window.try_find(id).map(|b| {
                    let origin = b.bounds().origin;
                    (origin.x.as_f32(), origin.y.as_f32())
                })
            })
            .unwrap()
        };
        let send_of = |cx: &mut TestAppContext, start: usize| {
            cx.update_window(window, |_, window, _| {
                window.try_find(("send", start)).map(|b| {
                    let origin = b.bounds().origin;
                    (origin.x.as_f32(), origin.y.as_f32())
                })
            })
            .unwrap()
        };
        place(cx, doc, 0);
        let title = position(cx, "save-console").expect("the window commands are in the title bar");
        let send = send_of(cx, 0).expect("send is in the gutter of the first request");
        let row_send = position(cx, "send-row").expect("send is in the request row too");
        let format = position(cx, "format").expect("format is in the request row");
        assert!(
            format.1 > title.1,
            "the row is in the editor, not the title bar"
        );
        assert_eq!(row_send.1, format.1, "one row");
        assert!(row_send.0 < format.0, "send leads the row");
        let (card_top, line_top, text_left) = cx
            .update_window(window, |_, window, cx| {
                use gpui_kit::EntityInputHandler as _;
                let card = window.find("editor-card").bounds().origin.y.as_f32();
                editor.update(cx, |state, cx| {
                    let at = state.text_bounds().unwrap();
                    let b = state.bounds_for_range(0..3, at, window, cx).unwrap();
                    (card, b.origin.y.as_f32(), b.origin.x.as_f32())
                })
            })
            .unwrap();
        assert!(format.1 >= card_top, "the row is inside the card");
        assert!(
            send.0 < text_left,
            "send is left of the URL ({} vs {})",
            send.0,
            text_left
        );
        let height = cx
            .update_window(window, |_, window, _| {
                window.find(("send", 0usize)).bounds().size.height.as_f32()
            })
            .unwrap();
        // Centered on the first line: its box overlaps the line's.
        assert!(
            send.1 + height > line_top && send.1 < line_top + 24.0,
            "send is on the first line ({} vs {})",
            send.1,
            line_top
        );
        // The second request has its own send while the caret is still in the first.
        let next = send_of(cx, second).expect("the second request has a send too");
        assert!(next.1 > send.1, "its send is below the first's");
        assert_eq!(next.0, send.0, "both requests share the gutter column");
        place(cx, doc, second);
        assert_eq!(
            send_of(cx, 0),
            Some(send),
            "the caret does not move the sends"
        );
        assert_eq!(send_of(cx, second), Some(next));
        assert_eq!(
            position(cx, "format"),
            Some(format),
            "the row does not follow the caret"
        );
        assert_eq!(position(cx, "send-row"), Some(row_send));
        place(cx, "", 0);
        assert!(send_of(cx, 0).is_none(), "no request, no send");
        // In flight, the spot under the caret is Stop and nothing is added to the row.
        place(cx, doc, 0);
        cx.update(|cx| console.update(cx, |this, _| this.run = Run::Sending));
        for _ in 0..2 {
            cx.update_window(window, |_, window, cx| window.render_frame(cx))
                .unwrap();
        }
        assert_eq!(send_of(cx, 0), Some(send), "stop takes send's place");
        assert_eq!(
            send_of(cx, second),
            Some(next),
            "the other request keeps its send"
        );
        assert_eq!(
            position(cx, "send-row"),
            Some(row_send),
            "the row's send stays put"
        );
        assert!(
            position(cx, "cancel").is_none(),
            "stop is not a second control"
        );
    }

    fn console_window(cx: &mut TestAppContext) -> (gpui_kit::AnyWindowHandle, Entity<Console>) {
        // Under the temp directory so the appearance choice this test saves stays out of the repo.
        // The process id keeps two test runs on one machine from sharing, and so overwriting, the
        // files the console keeps beside this path.
        console_window_at(
            cx,
            std::env::temp_dir()
                .join(format!("esdeck-test-{}", std::process::id()))
                .join("connections.json"),
        )
    }

    /// Marks a console as connected. The editor only exists inside a connection, so a test that
    /// renders it has to start connected; the address refuses every call, so nothing is sent.
    fn attach_cluster(cx: &mut TestAppContext, console: &Entity<Console>) {
        // The client sends real requests on a tokio thread, and even a refused one finishes there
        // and wakes this test. Without this the scheduler reports activity on another thread and
        // fails whichever test happened to be waiting, so it is a flaky failure, not a real one.
        cx.executor().allow_parking();
        let http = Arc::new(Client::new(es_client::Config::new("http://127.0.0.1:1")).unwrap());
        cx.update(|cx| {
            console.update(cx, |this, _| {
                this.summary = Some(Summary {
                    name: "c1".into(),
                    version: "".into(),
                    identity: Default::default(),
                });
                this.http = Some(http);
                this.online = true;
            });
        });
    }

    /// A console whose choices are written beside `connections`, so a test that changes them
    /// does not race the other tests over one file.
    fn console_window_at(
        cx: &mut TestAppContext,
        connections: PathBuf,
    ) -> (gpui_kit::AnyWindowHandle, Entity<Console>) {
        cx.update(gpui_kit::init);
        let client = LspClient::start(sample_index(), None, es_dsl_core::NoFields).unwrap();
        let opened = cx
            .update(|cx| {
                gpui_kit::open_window(Default::default(), cx, |window, cx| {
                    let library = cx.new(|_| Library::blank());
                    cx.new(|cx| {
                        Console::new("", sample_index(), client, library, connections, window, cx)
                    })
                })
            })
            .wait(cx);
        attach_cluster(cx, &opened.1);
        opened
    }

    /// A console with a connection and two indices in the tree, rendered once so the tree's header
    /// exists. Returns the tree list and its filter field.
    fn console_with_indices(
        cx: &mut TestAppContext,
    ) -> (
        gpui_kit::AnyWindowHandle,
        Entity<ListState<Targets>>,
        Entity<InputState>,
    ) {
        let (window, _, targets, filter) = console_and_tree(cx);
        (window, targets, filter)
    }

    /// [`console_with_indices`], also returning the console.
    fn console_and_tree(
        cx: &mut TestAppContext,
    ) -> (
        gpui_kit::AnyWindowHandle,
        Entity<Console>,
        Entity<ListState<Targets>>,
        Entity<InputState>,
    ) {
        let (window, console) = console_window(cx);
        let (targets, filter) = cx.update(|cx| {
            let console = console.read(cx);
            (console.targets.clone(), console.tree_filter.clone())
        });
        let http = Arc::new(Client::new(es_client::Config::new("http://127.0.0.1:1")).unwrap());
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            console.update(cx, |this, _| {
                this.summary = Some(Summary {
                    name: "c1".into(),
                    version: "".into(),
                    identity: Default::default(),
                });
                this.http = Some(http);
            });
            targets.update(cx, |list, cx| {
                let rows = ["logs-1", "metrics-1"]
                    .map(|name| Row {
                        label: name.into(),
                        text: format!("GET {name}/_search"),
                        ..Default::default()
                    })
                    .to_vec();
                list.delegate_mut().set(Folder::Indices, rows);
                cx.notify();
            });
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        (window, console, targets, filter)
    }

    fn visible_rows(cx: &mut TestAppContext, targets: &Entity<ListState<Targets>>) -> usize {
        use gpui_kit::component::list::ListDelegate as _;
        cx.update(|cx| targets.read(cx).delegate().items_count(0, cx))
    }

    /// The filter sits in the tree's header row, outside the list, so typing in it has to reach
    /// the list by hand.
    #[gpui_kit::test]
    fn typing_in_the_tree_filter_narrows_the_tree(cx: &mut TestAppContext) {
        let (window, targets, filter) = console_with_indices(cx);
        let before = visible_rows(cx, &targets);
        cx.update_window(window, |_, window, cx| {
            filter.update(cx, |state, cx| state.focus(window, cx));
            window.input("logs", cx);
        })
        .unwrap();
        cx.run_until_parked();
        let after = visible_rows(cx, &targets);
        assert!(
            after < before,
            "{before} rows before the filter, {after} after"
        );
        // Clearing the field brings the rows back.
        cx.update_window(window, |_, window, cx| {
            filter.update(cx, |state, cx| state.set_value("", window, cx));
            targets.update(cx, |list, cx| list.set_query("", window, cx));
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(visible_rows(cx, &targets), before);
    }

    /// A click selects, and a second click on the same line opens it. The folder heading is the
    /// simplest line to observe: selecting it changes nothing, activating it closes the folder.
    #[gpui_kit::test]
    fn a_click_selects_and_a_second_click_opens(cx: &mut TestAppContext) {
        let (window, targets, _filter) = console_with_indices(cx);
        let before = visible_rows(cx, &targets);
        cx.update_window(window, |_, window, cx| {
            window.click(("tree-folder", 1usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(visible_rows(cx, &targets), before, "one click only selects");
        assert_eq!(
            cx.update(|cx| targets.read(cx).delegate().selected_index()),
            Some(gpui_kit::component::IndexPath::new(1)),
            "the heading is selected"
        );
        cx.update_window(window, |_, window, cx| {
            window.click(("tree-folder", 1usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert!(
            visible_rows(cx, &targets) < before,
            "a second click on the heading closes the folder"
        );
    }

    /// Enter opens the selected line on the first press; only the pointer needs a second click.
    #[gpui_kit::test]
    fn enter_opens_the_selected_line_on_the_first_press(cx: &mut TestAppContext) {
        let (window, targets, _filter) = console_with_indices(cx);
        let before = visible_rows(cx, &targets);
        cx.update_window(window, |_, window, cx| {
            targets.update(cx, |list, cx| {
                list.set_selected_index(Some(gpui_kit::component::IndexPath::new(1)), window, cx);
                list.focus(window, cx);
            });
        })
        .unwrap();
        cx.simulate_keystrokes(window, "enter");
        cx.run_until_parked();
        assert!(
            visible_rows(cx, &targets) < before,
            "Enter toggles the folder on the first press"
        );
    }

    /// A filter that matches nothing explains the empty list; the kit's default is a bare icon
    /// with no text, which reads as a loading failure.
    #[gpui_kit::test]
    fn a_filter_with_no_matches_explains_itself(cx: &mut TestAppContext) {
        let (window, _targets, filter) = console_with_indices(cx);
        cx.update_window(window, |_, window, cx| {
            filter.update(cx, |state, cx| state.focus(window, cx));
            window.input("nothing-matches", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("tree-empty").is_some(),
                "the empty list names the failed filter"
            );
        })
        .unwrap();
    }

    /// Enter in the filter confirms the highlighted row, as the list's own search box did.
    #[gpui_kit::test]
    fn enter_in_the_tree_filter_confirms_the_highlighted_row(cx: &mut TestAppContext) {
        let (window, targets, filter) = console_with_indices(cx);
        let confirmed = std::rc::Rc::new(std::cell::Cell::new(None));
        let seen = confirmed.clone();
        cx.update(|cx| {
            cx.subscribe(&targets, move |_, ev: &ListEvent, _| {
                if let ListEvent::Confirm(ix) = ev {
                    seen.set(Some(*ix));
                }
            })
            .detach();
        });
        cx.update_window(window, |_, window, cx| {
            filter.update(cx, |state, cx| state.focus(window, cx));
            window.input("logs", cx);
        })
        .unwrap();
        cx.run_until_parked();
        let highlighted = cx.update(|cx| targets.read(cx).selected_index());
        assert!(highlighted.is_some(), "a search highlights its first row");
        cx.simulate_keystrokes(window, "enter");
        cx.run_until_parked();
        assert_eq!(confirmed.get(), highlighted);
    }

    /// The arrow down from the filter moves keyboard focus into the rows.
    #[gpui_kit::test]
    fn the_down_arrow_leaves_the_tree_filter_for_the_rows(cx: &mut TestAppContext) {
        let (window, targets, filter) = console_with_indices(cx);
        cx.update_window(window, |_, window, cx| {
            filter.update(cx, |state, cx| state.focus(window, cx));
        })
        .unwrap();
        cx.run_until_parked();
        cx.simulate_keystrokes(window, "down");
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            assert!(targets.read(cx).focus_handle(cx).is_focused(window));
        })
        .unwrap();
    }

    /// A console whose tree lists `logs-1` with an alias and three expanded fields, the way an
    /// open mapping reads, and whose editor holds `text` with `selection` selected. Lines:
    /// 0 Consoles, 1 Indices, 2 `logs-1`, 3 its alias line, 4 `user`, 5 `user.name`,
    /// 6 `user.name.keyword`, then `metrics-1` at 7.
    fn console_with_fields(
        cx: &mut TestAppContext,
        text: &str,
        selection: std::ops::Range<usize>,
    ) -> (
        gpui_kit::AnyWindowHandle,
        Entity<Console>,
        Entity<ListState<Targets>>,
        Entity<EditorState>,
    ) {
        let (window, console, targets, _filter) = console_and_tree(cx);
        let editor = cx.update(|cx| console.read(cx).editor.clone());
        cx.update_window(window, |_, window, cx| {
            targets.update(cx, |list, cx| {
                let d = list.delegate_mut();
                d.set(
                    Folder::Indices,
                    vec![
                        Row {
                            label: "logs-1".into(),
                            text: "GET logs-1/_search".into(),
                            aliases: vec!["logs".into()],
                            ..Default::default()
                        },
                        Row {
                            label: "metrics-1".into(),
                            text: "GET metrics-1/_search".into(),
                            aliases: vec!["metrics".into()],
                            ..Default::default()
                        },
                    ],
                );
                d.toggle_fields_in(
                    Folder::Indices,
                    "logs-1",
                    Some(vec![
                        FieldRow::new("user", "object"),
                        FieldRow::new("user.name", "text"),
                        FieldRow::new("user.name.keyword", "keyword"),
                    ]),
                );
                d.toggle_field("logs-1", "user");
                cx.notify();
            });
            editor.update(cx, |state, cx| {
                state.set_value(text, window, cx);
                state.set_selected_range(selection.clone(), cx);
            });
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        (window, console, targets, editor)
    }

    /// Selects a tree line and presses Enter on it, the keyboard way to activate it.
    fn press_enter_on_line(
        cx: &mut TestAppContext,
        window: gpui_kit::AnyWindowHandle,
        targets: &Entity<ListState<Targets>>,
        row: usize,
    ) {
        cx.update_window(window, |_, window, cx| {
            targets.update(cx, |list, cx| {
                list.set_selected_index(Some(gpui_kit::component::IndexPath::new(row)), window, cx);
                list.focus(window, cx);
            });
        })
        .unwrap();
        cx.simulate_keystrokes(window, "enter");
        cx.run_until_parked();
    }

    /// Enter on a field puts its whole dotted path where the caret is. Inside the quotes of a key
    /// the path goes in bare, and the caret lands after it in the editor.
    #[gpui_kit::test]
    fn enter_on_a_field_inserts_its_path_at_the_caret(cx: &mut TestAppContext) {
        let text = "POST logs-1/_search\n{\"query\": {\"match\": {\"\": \"x\"}}}";
        let caret = text.find("\"\"").unwrap() + 1;
        let (window, _console, targets, editor) = console_with_fields(cx, text, caret..caret);
        press_enter_on_line(cx, window, &targets, 5);
        cx.update_window(window, |_, window, cx| {
            let state = editor.read(cx);
            assert_eq!(
                state.value(),
                "POST logs-1/_search\n{\"query\": {\"match\": {\"user.name\": \"x\"}}}"
            );
            let end = caret + "user.name".len();
            assert_eq!(
                state.selected_range(),
                end..end,
                "the caret follows the path"
            );
            assert!(
                state.focus_handle(cx).is_focused(window),
                "typing can go on"
            );
        })
        .unwrap();
    }

    /// Outside a string the path is a quoted JSON string, and a selection is replaced by it.
    /// Readonly mode only protects the cluster, so it does not stop an edit to the editor.
    #[gpui_kit::test]
    fn a_field_path_is_quoted_outside_strings_and_replaces_the_selection(cx: &mut TestAppContext) {
        let text = "{\n  \n}";
        let (window, console, targets, editor) = console_with_fields(cx, text, 4..4);
        cx.update(|cx| console.update(cx, |this, cx| this.toggle_readonly(cx)));
        press_enter_on_line(cx, window, &targets, 6);
        assert_eq!(
            cx.update(|cx| editor.read(cx).value().to_string()),
            "{\n  \"user.name.keyword\"\n}"
        );
        // A selection inside a string is replaced, and stays bare.
        let text = "{\"field\": \"old\"}";
        let start = text.find("old").unwrap();
        cx.update_window(window, |_, window, cx| {
            editor.update(cx, |state, cx| {
                state.set_value(text, window, cx);
                state.set_selected_range(start..start + 3, cx);
            });
        })
        .unwrap();
        press_enter_on_line(cx, window, &targets, 4);
        assert_eq!(
            cx.update(|cx| editor.read(cx).value().to_string()),
            "{\"field\": \"user\"}",
            "an object field inserts its own path"
        );
    }

    /// A single click on a field only selects it; the second click of a double click inserts.
    #[gpui_kit::test]
    fn a_double_click_on_a_field_inserts_it_and_a_single_click_does_not(cx: &mut TestAppContext) {
        let (window, _console, _targets, editor) = console_with_fields(cx, "{\"\"}", 2..2);
        let id = ("tree-field", row_id("1/logs-1/user.name") as usize);
        cx.update_window(window, |_, window, cx| window.click(id, cx))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            cx.update(|cx| editor.read(cx).value().to_string()),
            "{\"\"}",
            "one click selects"
        );
        cx.update_window(window, |_, window, cx| window.click(id, cx))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            cx.update(|cx| editor.read(cx).value().to_string()),
            "{\"user.name\"}"
        );
    }

    /// A click on an alias chip narrows the tree to that alias without opening or selecting the
    /// row under it; the filter field shows what the tree is narrowed to.
    #[gpui_kit::test]
    fn clicking_an_alias_chip_filters_the_tree_by_it(cx: &mut TestAppContext) {
        let (window, console, targets, _editor) = console_with_fields(cx, "", 0..0);
        let filter = cx.update(|cx| console.read(cx).tree_filter.clone());
        let before = visible_rows(cx, &targets);
        cx.update_window(window, |_, window, cx| {
            window.click(("tree-alias", row_id("metrics-1/metrics") as usize), cx)
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            cx.update(|cx| filter.read(cx).value().to_string()),
            "metrics"
        );
        assert!(visible_rows(cx, &targets) < before);
        cx.update(|cx| {
            let rows = targets.read(cx).delegate().rows(Folder::Indices).len();
            assert_eq!(rows, 2, "the filter narrows the view, not the data");
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window
                    .try_find(("tree-alias", row_id("logs-1/logs") as usize))
                    .is_none(),
                "the other index's chip is filtered out"
            );
        })
        .unwrap();
    }

    /// The chip's right-click menu has the alias commands; removing is a write and is greyed in
    /// readonly mode while the reads stay.
    #[gpui_kit::test]
    fn an_alias_chip_has_a_menu_of_its_own(cx: &mut TestAppContext) {
        let (window, console, _targets, _editor) = console_with_fields(cx, "", 0..0);
        let chip = ("tree-alias", row_id("logs-1/logs") as usize);
        cx.update_window(window, |_, window, cx| window.right_click(chip, cx))
            .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let menu = window.within("popup-menu");
            assert_eq!(menu.find(0usize).label(), Some("Filter by alias"));
            assert_eq!(menu.find(1usize).label(), Some("Open in Data Browser"));
            assert_eq!(menu.find(2usize).label(), Some("Copy alias name"));
            assert_eq!(menu.find(4usize).label(), Some("Remove from index…"));
            assert_ne!(menu.find(4usize).disabled(), Some(true));
        })
        .unwrap();
        // Close the menu, then turn readonly on and open it again.
        cx.simulate_keystrokes(window, "escape");
        cx.update(|cx| console.update(cx, |this, cx| this.toggle_readonly(cx)));
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.right_click(chip, cx)
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let menu = window.within("popup-menu");
            assert_ne!(menu.find(0usize).disabled(), Some(true));
            assert_ne!(menu.find(2usize).disabled(), Some(true));
            assert_eq!(menu.find(4usize).disabled(), Some(true));
        })
        .unwrap();
    }

    /// Copying an alias puts its name, not the row's, on the clipboard.
    #[gpui_kit::test]
    fn copying_an_alias_name_fills_the_clipboard(cx: &mut TestAppContext) {
        let (window, console, _targets, _editor) = console_with_fields(cx, "", 0..0);
        cx.update_window(window, |_, window, cx| {
            console.update(cx, |this, cx| {
                this.run_tree_op(ConsoleOp::CopyName, "logs".into(), window, cx)
            });
        })
        .unwrap();
        let copied = cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()));
        assert_eq!(copied.as_deref(), Some("logs"));
    }

    /// Ctrl/Cmd+F in the tree moves focus to the filter and selects its text, so the next key
    /// replaces it. The editor keeps the chord for its own search.
    #[gpui_kit::test]
    fn the_find_key_focuses_the_tree_filter_only_from_the_tree(cx: &mut TestAppContext) {
        let (window, console, targets, editor) = console_with_fields(cx, "GET _search", 0..0);
        cx.update(bind_keys);
        let filter = cx.update(|cx| console.read(cx).tree_filter.clone());
        cx.update_window(window, |_, window, cx| {
            filter.update(cx, |state, cx| state.set_value("logs", window, cx));
            targets.update(cx, |list, cx| list.focus(window, cx));
        })
        .unwrap();
        cx.simulate_keystrokes(window, FILTER_KEY);
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            let state = filter.read(cx);
            assert!(state.focus_handle(cx).is_focused(window));
            assert_eq!(state.selected_range(), 0..4, "the text is selected");
        })
        .unwrap();
        // Already in the field, the chord selects it again.
        cx.update(|cx| filter.update(cx, |state, cx| state.set_selected_range(4..4, cx)));
        cx.simulate_keystrokes(window, FILTER_KEY);
        cx.update(|cx| assert_eq!(filter.read(cx).selected_range(), 0..4));
        // From the editor the chord is not the tree's.
        cx.update_window(window, |_, window, cx| {
            editor.update(cx, |state, cx| state.focus(window, cx));
        })
        .unwrap();
        cx.simulate_keystrokes(window, FILTER_KEY);
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            assert!(!filter.read(cx).focus_handle(cx).is_focused(window));
        })
        .unwrap();
    }

    /// Escape in the filter hands focus back to the rows and leaves the filter's text alone.
    #[gpui_kit::test]
    fn escape_leaves_the_tree_filter_for_the_rows(cx: &mut TestAppContext) {
        let (window, targets, filter) = console_with_indices(cx);
        cx.update_window(window, |_, window, cx| {
            filter.update(cx, |state, cx| state.set_value("logs", window, cx));
            filter.update(cx, |state, cx| state.focus(window, cx));
        })
        .unwrap();
        cx.run_until_parked();
        cx.simulate_keystrokes(window, "escape");
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            assert!(targets.read(cx).focus_handle(cx).is_focused(window));
            assert_eq!(filter.read(cx).value(), "logs");
        })
        .unwrap();
    }

    /// The first read of a cluster says so in the tree and on the reload button, and goes away
    /// with the first pass that reaches the tree.
    #[gpui_kit::test]
    fn the_first_read_shows_a_loading_line_until_a_pass_finishes(cx: &mut TestAppContext) {
        let (window, console, _targets, _editor) = console_with_fields(cx, "", 0..0);
        cx.update(|cx| {
            console.update(cx, |this, cx| {
                this.tree_passes = 0;
                this.begin_tree_sync(TreeSync::Loading, cx);
            })
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("tree-status").is_some(),
                "the tree says it loads"
            );
            assert_eq!(window.find("tree-refresh").label(), Some("Loading…"));
        })
        .unwrap();
        cx.update(|cx| {
            console.update(cx, |this, cx| {
                let pass = this.tree_pass_started();
                this.tree_pass_done(pass, cx);
            })
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("tree-status").is_none());
            assert_eq!(window.find("tree-refresh").label(), Some("Reload the tree"));
        })
        .unwrap();
    }

    /// A reload keeps every row and the selection, and ends only with a pass that began after
    /// it was asked for: a pass already running may have read the cluster before.
    #[gpui_kit::test]
    fn a_reload_shows_refreshing_and_keeps_the_rows(cx: &mut TestAppContext) {
        let (window, console, targets, _editor) = console_with_fields(cx, "", 0..0);
        let meta = es_client::ClusterMeta::default();
        let rows = visible_rows(cx, &targets);
        cx.update_window(window, |_, window, cx| {
            targets.update(cx, |list, cx| {
                list.set_selected_index(Some(gpui_kit::component::IndexPath::new(5)), window, cx)
            });
            console.update(cx, |this, cx| {
                // A pass is running when the user asks.
                this.tree_pass_started();
                this.refresh_tree(&meta, cx);
                assert_eq!(this.tree_sync, TreeSync::Refreshing);
                // Asking again while it runs changes nothing.
                this.refresh_tree(&meta, cx);
            });
            window.render_frame(cx);
            assert_eq!(window.find("tree-refresh").label(), Some("Refreshing…"));
            assert!(
                window.try_find("tree-status").is_none(),
                "no line for a reload"
            );
        })
        .unwrap();
        assert_eq!(
            visible_rows(cx, &targets),
            rows,
            "the rows stay while it reloads"
        );
        cx.update(|cx| {
            console.update(cx, |this, cx| {
                // The pass that was already running finishes: not the answer to the reload.
                this.tree_pass_done(1, cx);
                assert_eq!(this.tree_sync, TreeSync::Refreshing);
                // The next one is.
                let pass = this.tree_pass_started();
                this.tree_pass_done(pass, cx);
                assert_eq!(this.tree_sync, TreeSync::Idle);
            })
        });
        assert_eq!(
            cx.update(|cx| targets.read(cx).delegate().selected_index()),
            Some(gpui_kit::component::IndexPath::new(5)),
            "the selection stays on its field"
        );
    }

    /// `Ctrl+Tab` and `Ctrl+Shift+Tab` move the selection and wrap at the ends.
    #[gpui_kit::test]
    fn cycling_tabs_wraps_around(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            console.update(cx, |this, _| {
                this.summary = Some(Summary {
                    name: "c1".into(),
                    version: "".into(),
                    identity: Default::default(),
                });
                this.tabs = vec!["console".into(), "logs".into(), "metrics".into()];
                this.active = "console".into();
            });
        })
        .unwrap();
        let cycle = |cx: &mut TestAppContext, step: isize| {
            cx.update(|cx| console.update(cx, |this, cx| this.cycle_tab(step, cx)));
            cx.update(|cx| console.read(cx).active.clone())
        };
        assert_eq!(cycle(cx, 1), "logs");
        assert_eq!(cycle(cx, 1), "metrics");
        assert_eq!(cycle(cx, 1), "console", "wraps forward");
        assert_eq!(cycle(cx, -1), "metrics", "wraps back");
    }

    /// A tab's close button closes that tab without selecting it first.
    #[gpui_kit::test]
    fn a_tab_close_button_closes_without_selecting(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            console.update(cx, |this, _| {
                this.summary = Some(Summary {
                    name: "c1".into(),
                    version: "".into(),
                    identity: Default::default(),
                });
                this.tabs = vec!["console".into(), "logs".into(), "metrics".into()];
                this.active = "console".into();
            });
            window.render_frame(cx);
            window.click(("close-tab", row_id("logs")), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let console = console.read(cx);
            assert_eq!(
                console.tabs,
                vec!["console".to_string(), "metrics".to_string()]
            );
            assert_eq!(console.active, "console");
        });
    }

    /// Three tabs on a connection, `active` shown; the menu tests right-click `logs`.
    fn three_tabs(
        cx: &mut TestAppContext,
        active: &str,
    ) -> (gpui_kit::AnyWindowHandle, Entity<Console>) {
        let (window, console) = console_window(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            console.update(cx, |this, _| {
                this.summary = Some(Summary {
                    name: "c1".into(),
                    version: "".into(),
                    identity: Default::default(),
                });
                this.tabs = vec!["Default".into(), "logs".into(), "metrics".into()];
                this.active = active.into();
            });
            window.render_frame(cx);
        })
        .unwrap();
        (window, console)
    }

    /// Which of the window's menus is open (File, Request, View, Help are 0 to 3).
    #[cfg(not(target_os = "macos"))]
    fn open_menu(cx: &mut TestAppContext, console: &Entity<Console>) -> Option<usize> {
        cx.update(|cx| console.read(cx).menu_bar.read(cx).open_index())
    }

    // macOS uses the system menu bar, so the window bar and its tests exist only elsewhere.
    /// The window's own menu bar behaves like a menu bar: a press opens a menu, pointing at another
    /// moves the open one along, Right and Left step through them, and Escape closes it.
    #[cfg(not(target_os = "macos"))]
    #[gpui_kit::test]
    fn the_menu_bar_opens_on_press_follows_the_pointer_and_steps_with_the_arrows(
        cx: &mut TestAppContext,
    ) {
        let (window, console) = console_window(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
        })
        .unwrap();
        assert_eq!(open_menu(cx, &console), None);

        cx.update_window(window, |_, window, cx| {
            window.click(("menu-trigger", 1usize), cx)
        })
        .unwrap();
        assert_eq!(open_menu(cx, &console), Some(1), "a press opens the menu");

        // With one open, pointing at another opens that one instead.
        cx.update_window(window, |_, window, cx| {
            window.hover(("menu-trigger", 2usize), cx)
        })
        .unwrap();
        assert_eq!(open_menu(cx, &console), Some(2));

        for (key, expected) in [("right", 3), ("right", 0), ("left", 3)] {
            cx.update_window(window, |_, window, cx| window.press(key, cx))
                .unwrap();
            assert_eq!(open_menu(cx, &console), Some(expected), "{key}");
        }

        cx.update_window(window, |_, window, cx| window.press("escape", cx))
            .unwrap();
        assert_eq!(open_menu(cx, &console), None, "escape closes it");
    }

    /// Pointing at a closed bar opens nothing: hover only moves a menu that is already open.
    #[cfg(not(target_os = "macos"))]
    #[gpui_kit::test]
    fn hovering_the_closed_menu_bar_opens_nothing(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
            window.hover(("menu-trigger", 0usize), cx);
        })
        .unwrap();
        assert_eq!(open_menu(cx, &console), None);
    }

    /// A trigger is a tab stop: Enter on the focused one opens its menu, so the bar works without
    /// a pointer, as the kit's buttons did.
    #[cfg(not(target_os = "macos"))]
    #[gpui_kit::test]
    fn a_focused_menu_opens_from_the_keyboard(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            let focus = console.read(cx).menu_bar.read(cx).focus_handle_at(2);
            window.focus(&focus, cx);
            window.render_frame(cx);
            window.press("enter", cx);
        })
        .unwrap();
        assert_eq!(open_menu(cx, &console), Some(2));
    }

    /// Every command in the window's menus has an icon, so the gutter a dropdown reserves for
    /// icons is never half empty; and the icons are bundled.
    #[test]
    fn every_window_menu_command_has_a_bundled_icon() {
        use crate::assets::AppAssets;
        use gpui_kit::AssetSource as _;
        for menu in owned_window_menus(MenuState::default()) {
            for item in menu.items {
                if let gpui_kit::OwnedMenuItem::Action { name, action, .. } = item {
                    let icon =
                        menu_icon(action.as_ref()).unwrap_or_else(|| panic!("{name} has no icon"));
                    let path = icon.path();
                    assert!(
                        AppAssets.load(path.as_ref()).unwrap().is_some(),
                        "{path} for {name} is not bundled"
                    );
                }
            }
        }
    }

    /// The `+` after the tabs opens an empty console of its own, named so that no tab or saved
    /// console already has the name.
    #[gpui_kit::test]
    fn the_new_console_button_opens_an_empty_tab_with_a_free_name(cx: &mut TestAppContext) {
        let (window, console) = three_tabs(cx, "Default");
        for expected in ["Console 1", "Console 2"] {
            cx.update_window(window, |_, window, cx| window.click("new-console", cx))
                .unwrap();
            cx.run_until_parked();
            cx.update_window(window, |_, window, cx| window.render_frame(cx))
                .unwrap();
            cx.update(|cx| {
                let console = console.read(cx);
                assert_eq!(console.active, expected);
                assert_eq!(console.tabs.last().map(String::as_str), Some(expected));
            });
        }
        let editor = cx.update(|cx| console.read(cx).editor.clone());
        assert_eq!(cx.update(|cx| editor.read(cx).value().to_string()), "");
    }

    #[test]
    fn a_new_console_never_reuses_a_name() {
        let taken = ["Console 1", "Console 3"];
        assert_eq!(next_console_name(|name| taken.contains(&name)), "Console 2");
        assert_eq!(next_console_name(|_| false), "Console 1");
    }

    /// Without a connection there is no console to store a new one in.
    #[gpui_kit::test]
    fn the_new_console_command_needs_a_connection(cx: &mut TestAppContext) {
        let (_window, console) = console_window(cx);
        cx.update(|cx| console.update(cx, |this, cx| this.new_console(cx)));
        cx.update(|cx| assert_eq!(console.read(cx).tabs, vec!["Default".to_string()]));
    }

    /// Opens the context menu of the tab called `name`.
    fn open_tab_menu(cx: &mut TestAppContext, window: gpui_kit::AnyWindowHandle, name: &str) {
        cx.update_window(window, |_, window, cx| {
            window.right_click(("console-tab", row_id(name)), cx)
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| window.render_frame(cx))
            .unwrap();
    }

    /// The tab menu closes the tabs after the one clicked, and leaves the shown tab alone.
    #[gpui_kit::test]
    fn the_tab_menu_closes_the_tabs_to_the_right(cx: &mut TestAppContext) {
        let (window, console) = three_tabs(cx, "Default");
        open_tab_menu(cx, window, "logs");
        cx.update_window(window, |_, window, cx| {
            let menu = window.within("popup-menu");
            assert_eq!(menu.find(0usize).label(), Some("Close"));
            assert_eq!(menu.find(1usize).label(), Some("Close others"));
            assert_eq!(menu.find(2usize).label(), Some("Close tabs to the right"));
            window.within("popup-menu").click(2usize, cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let console = console.read(cx);
            assert_eq!(console.tabs, vec!["Default".to_string(), "logs".into()]);
            assert_eq!(console.active, "Default");
        });
    }

    /// Closing the others moves the shown tab to the one the menu belongs to first, so the editor
    /// never sits on a tab that was closed.
    #[gpui_kit::test]
    fn the_tab_menu_closes_the_others_and_shows_the_one_kept(cx: &mut TestAppContext) {
        let (window, console) = three_tabs(cx, "metrics");
        open_tab_menu(cx, window, "logs");
        cx.update_window(window, |_, window, cx| {
            window.within("popup-menu").click(1usize, cx)
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let console = console.read(cx);
            assert_eq!(console.tabs, vec!["logs".to_string()]);
            assert_eq!(console.active, "logs");
        });
    }

    /// Without a connection no tab can be loaded, so the shown tab cannot be moved; closing it
    /// anyway would leave the editor on a tab that is gone, so nothing closes.
    #[gpui_kit::test]
    fn closing_the_others_without_a_connection_closes_nothing(cx: &mut TestAppContext) {
        let (window, console) = three_tabs(cx, "metrics");
        cx.update(|cx| console.update(cx, |this, _| this.summary = None));
        cx.update(|cx| {
            console.update(cx, |this, cx| this.close_other_tabs("logs", cx));
        });
        cx.update(|cx| {
            let console = console.read(cx);
            assert_eq!(console.tabs.len(), 3);
            assert_eq!(console.active, "metrics");
        });
        let _ = window;
    }

    /// A tab takes the place of the one it is dropped on, from either direction; a name that is not
    /// there, or the same tab twice, leaves the order alone.
    #[test]
    fn reordering_moves_a_tab_to_where_another_stands() {
        let tabs = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let cases = [
            (["a", "b", "c"], "a", "c", ["b", "c", "a"], true),
            (["a", "b", "c"], "c", "a", ["c", "a", "b"], true),
            (["a", "b", "c"], "a", "b", ["b", "a", "c"], true),
            (["a", "b", "c"], "b", "b", ["a", "b", "c"], false),
            (["a", "b", "c"], "x", "b", ["a", "b", "c"], false),
            (["a", "b", "c"], "a", "x", ["a", "b", "c"], false),
        ];
        for (before, from, to, after, moved) in cases {
            let mut list = tabs(&before);
            assert_eq!(reorder(&mut list, from, to), moved, "{from} -> {to}");
            assert_eq!(list, tabs(&after), "{from} -> {to}");
        }
    }

    /// Dragging a tab across another reorders the strip and leaves the shown tab where it was: the
    /// drag is not a click, so it must not switch tabs.
    #[gpui_kit::test]
    fn dragging_a_tab_onto_another_reorders_the_strip(cx: &mut TestAppContext) {
        let (window, console) = three_tabs(cx, "Default");
        cx.update_window(window, |_, window, cx| {
            window.drag_to(
                ("console-tab", row_id("metrics")),
                ("console-tab", row_id("Default")),
                cx,
            )
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let console = console.read(cx);
            assert_eq!(
                console.tabs,
                vec!["metrics".to_string(), "Default".into(), "logs".into()]
            );
            assert_eq!(console.active, "Default");
        });
    }

    /// Stores `text` as the console `name` on `c1`, the connection `three_tabs` is on.
    fn store_console(cx: &mut TestAppContext, console: &Entity<Console>, name: &str) {
        cx.update(|cx| {
            let library = console.read(cx).library.clone();
            library.update(cx, |library, cx| {
                library.set_console("c1", name, "GET _cat/indices", cx)
            });
        });
    }

    /// The tab closed last comes back, shown, and a second press brings back the one before it.
    #[gpui_kit::test]
    fn the_reopen_command_brings_back_the_tab_closed_last(cx: &mut TestAppContext) {
        let (_window, console) = three_tabs(cx, "Default");
        store_console(cx, &console, "logs");
        store_console(cx, &console, "metrics");
        cx.update(|cx| {
            console.update(cx, |this, cx| {
                this.close_named_tab("logs", cx);
                this.close_named_tab("metrics", cx);
            })
        });
        cx.update(|cx| assert_eq!(console.read(cx).tabs, vec!["Default".to_string()]));

        cx.update(|cx| console.update(cx, |this, cx| this.reopen_closed_tab(cx)));
        cx.run_until_parked();
        cx.update(|cx| {
            let console = console.read(cx);
            assert_eq!(console.tabs, vec!["Default".to_string(), "metrics".into()]);
            assert_eq!(console.active, "metrics");
        });
        cx.update(|cx| console.update(cx, |this, cx| this.reopen_closed_tab(cx)));
        cx.run_until_parked();
        cx.update(|cx| {
            let console = console.read(cx);
            assert_eq!(console.active, "logs");
            assert!(console.closed_tabs.is_empty());
        });
    }

    /// A console that was never saved holds nothing to bring back, so closing it is not remembered;
    /// one deleted after it was closed is passed over rather than reopened empty.
    #[gpui_kit::test]
    fn the_reopen_command_skips_what_is_no_longer_there(cx: &mut TestAppContext) {
        let (_window, console) = three_tabs(cx, "Default");
        store_console(cx, &console, "logs");
        cx.update(|cx| {
            console.update(cx, |this, cx| {
                this.close_named_tab("metrics", cx);
                assert!(this.closed_tabs.is_empty(), "never saved");
                this.close_named_tab("logs", cx);
                assert_eq!(this.closed_tabs, vec!["logs".to_string()]);
                let library = this.library.clone();
                library.update(cx, |library, cx| {
                    library.remove_saved("c1", Kind::Console, "logs", cx)
                });
                this.reopen_closed_tab(cx);
                assert!(this.closed_tabs.is_empty());
                assert_eq!(this.tabs, vec!["Default".to_string()]);
            })
        });
    }

    /// A tab that is open again by other means is not opened twice.
    #[gpui_kit::test]
    fn the_reopen_command_does_not_duplicate_an_open_tab(cx: &mut TestAppContext) {
        let (_window, console) = three_tabs(cx, "Default");
        store_console(cx, &console, "logs");
        cx.update(|cx| {
            console.update(cx, |this, cx| {
                this.close_named_tab("logs", cx);
                this.tabs.push("logs".into());
                this.reopen_closed_tab(cx);
                assert_eq!(this.tabs.iter().filter(|t| *t == "logs").count(), 1);
                assert!(this.closed_tabs.is_empty());
            })
        });
    }

    /// The closed tabs belong to the connection they were closed on.
    #[gpui_kit::test]
    fn dropping_the_connection_forgets_the_closed_tabs(cx: &mut TestAppContext) {
        let (_window, console) = three_tabs(cx, "Default");
        cx.update(|cx| {
            console.update(cx, |this, cx| {
                this.closed_tabs.push("logs".into());
                this.disconnect(cx);
                assert!(this.closed_tabs.is_empty());
            })
        });
    }

    /// The default console and a lone tab have no rename or delete, and a tab that cannot close
    /// shows its closing commands as unavailable instead of hiding them.
    #[gpui_kit::test]
    fn the_tab_menu_offers_rename_and_delete_only_for_saved_consoles(cx: &mut TestAppContext) {
        let (window, _console) = three_tabs(cx, "Default");
        open_tab_menu(cx, window, "Default");
        cx.update_window(window, |_, window, _| {
            assert!(window.try_find_by_label("Close others").is_some());
            assert!(window.try_find_by_label("Rename…").is_none());
            assert!(window.try_find_by_label("Delete").is_none());
        })
        .unwrap();
        cx.update_window(window, |_, window, cx| {
            window.press("escape", cx);
        })
        .unwrap();
        cx.run_until_parked();
        open_tab_menu(cx, window, "logs");
        cx.update_window(window, |_, window, _| {
            assert!(window.try_find_by_label("Rename…").is_some());
            assert!(window.try_find_by_label("Delete").is_some());
        })
        .unwrap();
    }

    /// Whether the saved console `logs` is still stored, and whether its tab is still open.
    fn logs_state(cx: &mut TestAppContext, console: &Entity<Console>) -> (bool, bool) {
        cx.update(|cx| {
            let console = console.read(cx);
            let stored = console.library.read(cx).console("c1", "logs").is_some();
            (stored, console.tabs.iter().any(|t| t == "logs"))
        })
    }

    /// Delete in the tab menu asks first, naming the console; cancelling keeps it, and only the
    /// confirm button removes it and closes its tab.
    #[gpui_kit::test]
    fn deleting_a_console_from_the_tab_menu_asks_first(cx: &mut TestAppContext) {
        let (window, console) = three_tabs(cx, "Default");
        cx.update(|cx| {
            let library = console.read(cx).library.clone();
            library.update(cx, |library, cx| {
                library.set_console("c1", "logs", "GET _cat/indices", cx)
            });
        });
        assert_eq!(logs_state(cx, &console), (true, true));

        open_tab_menu(cx, window, "logs");
        cx.update_window(window, |_, window, cx| {
            assert_eq!(
                window.within("popup-menu").find(5usize).label(),
                Some("Delete")
            );
            window.within("popup-menu").click(5usize, cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window
                    .try_find_by_label("Delete console \"logs\"?")
                    .is_some(),
                "the dialog names the console"
            );
            // The toolbar has its own Cancel, so the button is looked up inside the dialog.
            window.within("dialog").click("cancel", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(logs_state(cx, &console), (true, true), "cancel keeps it");

        open_tab_menu(cx, window, "logs");
        cx.update_window(window, |_, window, cx| {
            window.within("popup-menu").click(5usize, cx)
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.within("dialog").click("ok", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            logs_state(cx, &console),
            (false, false),
            "confirm removes it"
        );
    }

    /// Delete in a tree row's menu asks first too, and the default console, which always exists,
    /// is never offered the question.
    #[gpui_kit::test]
    fn deleting_a_console_from_the_tree_asks_first(cx: &mut TestAppContext) {
        let (window, console) = three_tabs(cx, "Default");
        cx.update(|cx| {
            let library = console.read(cx).library.clone();
            library.update(cx, |library, cx| {
                library.set_console("c1", "logs", "GET _cat/indices", cx)
            });
        });
        cx.update_window(window, |_, window, cx| {
            console.update(cx, |this, cx| {
                this.run_tree_op(ConsoleOp::Delete, saved::AUTO_CONSOLE.into(), window, cx);
            });
            window.render_frame(cx);
            assert!(window.try_find("dialog").is_none(), "nothing to ask");
            console.update(cx, |this, cx| {
                this.run_tree_op(ConsoleOp::Delete, "logs".into(), window, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(logs_state(cx, &console), (true, true), "asked, not deleted");
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.within("dialog").click("ok", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(logs_state(cx, &console), (false, false));
    }

    /// A tree row's menu offers the mapping, alias and open/closed commands for an index.
    #[gpui_kit::test]
    fn the_index_menu_offers_mapping_alias_and_open_state_commands(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        let targets = cx.update(|cx| console.read(cx).targets.clone());
        cx.update(|cx| {
            targets.update(cx, |list, cx| {
                list.delegate_mut().set(
                    Folder::Indices,
                    vec![Row {
                        label: "logs-1".into(),
                        text: "GET logs-1/_search".into(),
                        aliases: vec!["logs".into()],
                        ..Default::default()
                    }],
                );
                cx.notify();
            });
        });
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
            window.right_click(("tree-target", row_id("1/logs-1") as usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let menu = window.within("popup-menu");
            assert_eq!(menu.find(0usize).label(), Some("Open in Data Browser"));
            assert_eq!(menu.find(1usize).label(), Some("Open in REST Console"));
            assert_eq!(menu.find(3usize).label(), Some("Show mapping"));
            assert_eq!(menu.find(4usize).label(), Some("Show settings"));
            assert_eq!(menu.find(5usize).label(), Some("Show shard recovery"));
            assert_eq!(menu.find(7usize).label(), Some("Add alias…"));
            assert_eq!(menu.find(8usize).label(), Some("Remove alias"));
            assert_eq!(menu.find(10usize).label(), Some("Close index…"));
            assert_eq!(menu.find(11usize).label(), Some("Delete index…"));
            // An enabled item reports no disabled state at all.
            assert_ne!(menu.find(7usize).disabled(), Some(true));
            assert_ne!(menu.find(10usize).disabled(), Some(true));
            assert_ne!(menu.find(11usize).disabled(), Some(true));
        })
        .unwrap();
    }

    /// Settings are a read, so the row menu can show them without a connection write.
    #[gpui_kit::test]
    fn show_settings_puts_the_index_settings_request_in_the_editor(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            console.update(cx, |this, cx| {
                this.run_tree_op(ConsoleOp::ShowSettings, "logs-1".into(), window, cx)
            });
        })
        .unwrap();
        cx.run_until_parked();
        let text = cx.update(|cx| console.read(cx).editor.read(cx).value().to_string());
        assert!(text.contains("GET logs-1/_settings"), "{text}");
    }

    /// Read-only mode greys the writes out in the row menu.
    #[gpui_kit::test]
    fn read_only_disables_the_index_write_items(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        let targets = cx.update(|cx| console.read(cx).targets.clone());
        cx.update(|cx| {
            targets.update(cx, |list, cx| {
                list.delegate_mut().set(
                    Folder::Indices,
                    vec![Row {
                        label: "logs-1".into(),
                        text: "GET logs-1/_search".into(),
                        ..Default::default()
                    }],
                );
                cx.notify();
            });
            console.update(cx, |this, cx| this.toggle_readonly(cx));
        });
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
            window.right_click(("tree-target", row_id("1/logs-1") as usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let menu = window.within("popup-menu");
            // The mapping is a read and stays available.
            assert_ne!(menu.find(3usize).disabled(), Some(true));
            assert_ne!(menu.find(4usize).disabled(), Some(true));
            assert_ne!(menu.find(5usize).disabled(), Some(true));
            assert_eq!(menu.find(7usize).disabled(), Some(true));
            assert_eq!(menu.find(8usize).disabled(), Some(true));
            assert_eq!(menu.find(10usize).disabled(), Some(true));
            assert_eq!(menu.find(11usize).disabled(), Some(true));
        })
        .unwrap();
    }

    /// A menu opened before the mode changed cannot write either: the console checks the
    /// operation itself.
    #[gpui_kit::test]
    fn read_only_refuses_a_tree_write(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        cx.update_window(window, |_, window, cx| {
            console.update(cx, |this, cx| {
                this.toggle_readonly(cx);
                for op in [
                    ConsoleOp::CloseIndex,
                    ConsoleOp::CreateIndex,
                    ConsoleOp::DeleteIndex,
                    ConsoleOp::CancelTask,
                ] {
                    this.notice = None;
                    this.run_tree_op(op, "logs".into(), window, cx);
                    assert!(this.readonly);
                    let notice = this.notice.clone().unwrap_or_default();
                    assert!(notice.contains("Read-only"), "{notice}");
                }
            });
        })
        .unwrap();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("dialog").is_none());
        })
        .unwrap();
    }

    /// The add-alias dialog names the index and cancels without sending anything.
    #[gpui_kit::test]
    fn the_add_alias_dialog_names_the_index(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        cx.update_window(window, |_, window, cx| {
            console.update(cx, |this, cx| {
                this.run_tree_op(ConsoleOp::AddAlias, "logs-1".into(), window, cx)
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window
                    .try_find_by_label("Add alias to \"logs-1\"")
                    .is_some()
            );
            window.within("dialog").click("add-alias-cancel", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("dialog").is_none());
        })
        .unwrap();
    }

    /// Adding an alias sends the one action that binds it to the index.
    #[gpui_kit::test]
    fn adding_an_alias_posts_the_binding(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let server = MockServer::start();
        let add = server.mock(|when, then| {
            when.method(POST)
                .path("/_aliases")
                .json_body(serde_json::json!({
                    "actions": [{"add": {"index": "logs-1", "alias": "logs"}}],
                }));
            then.status(200).body(r#"{"acknowledged":true}"#);
        });
        let (window, console) = console_window(cx);
        let http = Arc::new(Client::new(es_client::Config::new(server.base_url())).unwrap());
        cx.update(|cx| console.update(cx, |this, _| this.http = Some(http)));
        cx.update_window(window, |_, window, cx| {
            console.update(cx, |this, cx| {
                this.add_alias("logs-1".into(), "logs".into(), window, cx)
            });
        })
        .unwrap();
        wait_for(cx, || add.calls() == 1);
    }

    /// Removing an alias asks first and names the index it leaves.
    #[gpui_kit::test]
    fn removing_an_alias_asks_first(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        cx.update_window(window, |_, window, cx| {
            console.update(cx, |this, cx| {
                this.run_tree_op(
                    ConsoleOp::RemoveAlias("logs".into()),
                    "logs-1".into(),
                    window,
                    cx,
                )
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window
                    .try_find_by_label("Remove alias \"logs\" from \"logs-1\"?")
                    .is_some()
            );
            window.within("dialog").click("cancel", cx);
        })
        .unwrap();
    }

    /// Closing an index asks first; cancelling sends nothing, and confirming posts the close.
    #[gpui_kit::test]
    fn closing_an_index_asks_first_and_then_posts_the_close(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let server = MockServer::start();
        let close = server.mock(|when, then| {
            when.method(POST).path("/logs-1/_close");
            then.status(200).body(r#"{"acknowledged":true}"#);
        });
        let (window, console) = console_window(cx);
        let http = Arc::new(Client::new(es_client::Config::new(server.base_url())).unwrap());
        cx.update(|cx| console.update(cx, |this, _| this.http = Some(http)));

        let ask = |window: &mut Window, cx: &mut App| {
            console.update(cx, |this, cx| {
                this.run_tree_op(ConsoleOp::CloseIndex, "logs-1".into(), window, cx)
            });
        };
        cx.update_window(window, |_, window, cx| ask(window, cx))
            .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window
                    .try_find_by_label("Close index \"logs-1\"?")
                    .is_some()
            );
            window.within("dialog").click("cancel", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(close.calls(), 0, "cancel sends nothing");

        cx.update_window(window, |_, window, cx| ask(window, cx))
            .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.within("dialog").click("ok", cx);
        })
        .unwrap();
        wait_for(cx, || close.calls() == 1);
    }

    /// A template row reads the template and shows it read-only; a request line that is not a
    /// template read sends nothing.
    #[gpui_kit::test]
    fn show_template_reads_one_template_and_shows_it(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let server = MockServer::start();
        let read = server.mock(|when, then| {
            when.method(GET).path("/_index_template/t1");
            then.status(200)
                .body(r#"{"index_templates":[{"name":"t1","index_template":{"priority":5}}]}"#);
        });
        let other = server.mock(|when, then| {
            when.method(GET).path("/_cluster/settings");
            then.status(200).body("{}");
        });
        let (window, console) = console_window(cx);
        let http = Arc::new(Client::new(es_client::Config::new(server.base_url())).unwrap());
        cx.update(|cx| console.update(cx, |this, _| this.http = Some(http)));

        cx.update_window(window, |_, window, cx| {
            console.update(cx, |this, cx| {
                this.run_tree_op(
                    ConsoleOp::ShowTemplate,
                    "GET _cluster/settings".into(),
                    window,
                    cx,
                )
            });
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(other.calls(), 0, "only template reads are sent");

        cx.update_window(window, |_, window, cx| {
            console.update(cx, |this, cx| {
                this.run_tree_op(
                    ConsoleOp::ShowTemplate,
                    "GET _index_template/t1".into(),
                    window,
                    cx,
                )
            });
        })
        .unwrap();
        wait_for(cx, || read.calls() == 1);
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find_by_label("Template \"t1\"").is_some());
            assert!(window.within("dialog").try_find("template-copy").is_some());
        })
        .unwrap();
    }

    /// A task row reads the task read-only; cancelling asks first, names the task, and sends one
    /// POST for exactly that task only after confirming. Anything but one task id sends nothing.
    #[gpui_kit::test]
    fn a_task_can_be_read_and_cancelled_after_confirming(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let server = MockServer::start();
        let read = server.mock(|when, then| {
            when.method(GET).path("/_tasks/n1:42");
            then.status(200)
                .body(r#"{"completed":false,"task":{"id":42,"cancellable":true}}"#);
        });
        let cancel = server.mock(|when, then| {
            when.method(POST).path("/_tasks/n1:42/_cancel");
            then.status(200).body(r#"{"nodes":{}}"#);
        });
        let wide = server.mock(|when, then| {
            when.method(POST).path("/_tasks/_cancel");
            then.status(200).body("{}");
        });
        let (window, console) = console_window(cx);
        let http = Arc::new(Client::new(es_client::Config::new(server.base_url())).unwrap());
        cx.update(|cx| console.update(cx, |this, _| this.http = Some(http)));
        let run = |cx: &mut TestAppContext, op: ConsoleOp, row: &str| {
            let row = row.to_string();
            cx.update_window(window, |_, window, cx| {
                console.update(cx, |this, cx| this.run_tree_op(op, row, window, cx));
            })
            .unwrap();
            cx.run_until_parked();
        };

        run(cx, ConsoleOp::ShowTask, "GET _tasks/n1:42");
        wait_for(cx, || read.calls() == 1);
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find_by_label("Task \"n1:42\"").is_some());
            window.within("dialog").click("template-close", cx);
        })
        .unwrap();
        cx.run_until_parked();

        run(cx, ConsoleOp::CancelTask, "GET _tasks");
        run(cx, ConsoleOp::CancelTask, "GET _tasks/n1:1,n2:2");
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("dialog").is_none(),
                "no dialog for a wide id"
            );
        })
        .unwrap();

        run(cx, ConsoleOp::CancelTask, "GET _tasks/n1:42");
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find_by_label("Cancel task \"n1:42\"?").is_some());
            window.within("dialog").click("cancel", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(cancel.calls(), 0, "declining sends nothing");

        run(cx, ConsoleOp::CancelTask, "GET _tasks/n1:42");
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.within("dialog").click("ok", cx);
        })
        .unwrap();
        wait_for(cx, || cancel.calls() == 1);
        assert_eq!(wide.calls(), 0);
    }

    /// Shard recovery is a read: the heading and an index row both open one read-only table,
    /// scoped to the index when a row asked.
    #[gpui_kit::test]
    fn shard_recovery_is_read_and_shown_read_only(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let server = MockServer::start();
        let body = r#"[{"index":"logs-1","shard":"0","type":"peer","stage":"index","source_node":"n1","target_node":"n2","files_percent":"40.0%","bytes_percent":"12.5%","time":"3s"}]"#;
        let all = server.mock(|when, then| {
            when.method(GET)
                .path("/_cat/recovery")
                .query_param("format", "json");
            then.status(200).body(body);
        });
        let one = server.mock(|when, then| {
            when.method(GET).path("/_cat/recovery/logs-1");
            then.status(200).body("[]");
        });
        let (window, console) = console_window(cx);
        let http = Arc::new(Client::new(es_client::Config::new(server.base_url())).unwrap());
        cx.update(|cx| console.update(cx, |this, _| this.http = Some(http)));
        let run = |cx: &mut TestAppContext, name: &str| {
            let name = name.to_string();
            cx.update_window(window, |_, window, cx| {
                console.update(cx, |this, cx| {
                    this.run_tree_op(ConsoleOp::ShowRecovery, name, window, cx)
                });
            })
            .unwrap();
        };

        run(cx, "");
        wait_for(cx, || all.calls() == 1);
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find_by_label("Shard recovery").is_some());
            window.within("dialog").click("template-close", cx);
        })
        .unwrap();
        cx.run_until_parked();

        run(cx, "logs-1");
        wait_for(cx, || one.calls() == 1);
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window
                    .try_find_by_label("Shard recovery of \"logs-1\"")
                    .is_some()
            );
        })
        .unwrap();
    }

    /// Deleting an index asks first and names it; cancelling sends nothing and confirming sends
    /// one DELETE for exactly that index.
    #[gpui_kit::test]
    fn deleting_an_index_asks_first_and_then_sends_the_delete(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let server = MockServer::start();
        let delete = server.mock(|when, then| {
            when.method(DELETE).path("/logs-1");
            then.status(200).body(r#"{"acknowledged":true}"#);
        });
        let (window, console) = console_window(cx);
        let http = Arc::new(Client::new(es_client::Config::new(server.base_url())).unwrap());
        cx.update(|cx| console.update(cx, |this, _| this.http = Some(http)));

        let ask = |window: &mut Window, cx: &mut App| {
            console.update(cx, |this, cx| {
                this.run_tree_op(ConsoleOp::DeleteIndex, "logs-1".into(), window, cx)
            });
        };
        cx.update_window(window, |_, window, cx| ask(window, cx))
            .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window
                    .try_find_by_label("Delete index \"logs-1\"?")
                    .is_some()
            );
            window.within("dialog").click("cancel", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(delete.calls(), 0, "cancel sends nothing");

        cx.update_window(window, |_, window, cx| ask(window, cx))
            .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.within("dialog").click("ok", cx);
        })
        .unwrap();
        wait_for(cx, || delete.calls() == 1);
    }

    /// The Indices heading offers Create index from a button and from its right-click menu; both
    /// are greyed out in read-only mode.
    #[gpui_kit::test]
    fn the_indices_heading_offers_to_create_an_index(cx: &mut TestAppContext) {
        let (window, console, _targets, _filter) = console_and_tree(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
            window.right_click(("tree-folder-row", 1usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let menu = window.within("popup-menu");
            assert_eq!(menu.find(0usize).label(), Some("Create index…"));
            assert_ne!(menu.find(0usize).disabled(), Some(true));
        })
        .unwrap();

        // The button opens the dialog; Cancel leaves without a request.
        cx.update_window(window, |_, window, cx| {
            window.press("escape", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("popup-menu").is_none(), "the menu closed");
            window.click(("tree-create-index", 1usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find_by_label("Create index").is_some());
            window.within("dialog").click("create-index-cancel", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| console.update(cx, |this, cx| this.toggle_readonly(cx)));
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.right_click(("tree-folder-row", 1usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let menu = window.within("popup-menu");
            assert_eq!(menu.find(0usize).disabled(), Some(true));
        })
        .unwrap();
    }

    /// An unusable name or count is explained and nothing is sent; a usable one sends one PUT with
    /// only the settings that were typed.
    #[gpui_kit::test]
    fn creating_an_index_checks_the_input_and_then_puts_it(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let server = MockServer::start();
        let bare = server.mock(|when, then| {
            when.method(PUT).path("/logs-2").body("");
            then.status(200).body(r#"{"acknowledged":true}"#);
        });
        let sized = server.mock(|when, then| {
            when.method(PUT)
                .path("/logs-3")
                .json_body(serde_json::json!({
                    "settings": { "number_of_shards": 2, "number_of_replicas": 1 },
                }));
            then.status(200).body(r#"{"acknowledged":true}"#);
        });
        let (window, console) = console_window(cx);
        let http = Arc::new(Client::new(es_client::Config::new(server.base_url())).unwrap());
        cx.update(|cx| console.update(cx, |this, _| this.http = Some(http)));

        // Each of these stays in the dialog (`false`) and reaches no cluster.
        cx.update_window(window, |_, window, cx| {
            console.update(cx, |this, cx| {
                for (name, shards, replicas) in [
                    ("", "", ""),
                    ("Logs", "", ""),
                    ("a b", "", ""),
                    ("logs", "0", ""),
                    ("logs", "x", ""),
                    ("logs", "", "-1"),
                ] {
                    assert!(
                        !this.submit_create_index(name, shards, replicas, window, cx),
                        "{name:?} {shards:?} {replicas:?}"
                    );
                }
                assert!(this.submit_create_index("logs-2", "", "", window, cx));
                assert!(this.submit_create_index("logs-3", "2", "1", window, cx));
            });
        })
        .unwrap();
        wait_for(cx, || bare.calls() == 1 && sized.calls() == 1);
    }

    /// The dialog's Create button with an empty name keeps the dialog open.
    #[gpui_kit::test]
    fn the_create_dialog_stays_open_until_the_name_is_usable(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        cx.update_window(window, |_, window, cx| {
            console.update(cx, |this, cx| {
                this.run_tree_op(ConsoleOp::CreateIndex, String::new(), window, cx)
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.within("dialog").click("create-index-ok", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("dialog").is_some(), "the dialog stays");
        })
        .unwrap();
    }

    /// The last tab has nothing to its right, so that command is unavailable there.
    #[gpui_kit::test]
    fn the_last_tab_cannot_close_tabs_to_its_right(cx: &mut TestAppContext) {
        let (window, _console) = three_tabs(cx, "Default");
        open_tab_menu(cx, window, "metrics");
        cx.update_window(window, |_, window, _| {
            let menu = window.within("popup-menu");
            // An enabled item reports no disabled state at all.
            assert_ne!(menu.find(0usize).disabled(), Some(true));
            assert_eq!(menu.find(2usize).disabled(), Some(true));
        })
        .unwrap();
    }

    /// Every key the app binds parses, and a chord gets one cap per keystroke: the shortcuts
    /// dialog draws them from the same strings the bindings were made with.
    #[test]
    fn the_bound_keys_become_one_key_cap_per_keystroke() {
        let keys = [
            SEND_KEY,
            FORMAT_KEY,
            HOVER_KEY,
            FOLD_KEY,
            UNFOLD_KEY,
            NEW_CONSOLE_KEY,
            CLOSE_TAB_KEY,
            REOPEN_TAB_KEY,
        ];
        for keys in keys {
            for stroke in keys.split_whitespace() {
                assert!(Keystroke::parse(stroke).is_ok(), "{stroke:?} in {keys:?}");
            }
            assert_eq!(key_caps(keys).len(), keys.split_whitespace().count());
        }
        assert_eq!(key_caps(SEND_KEY).len(), 1);
        assert_eq!(key_caps(HOVER_KEY).len(), 2);
    }

    /// What each editor's right-click menu leads with: the request editor its own commands, both
    /// the folding pair, and every entry is the action that already has a key.
    #[test]
    fn the_editor_menus_lead_with_the_commands_the_editor_already_has() {
        fn shown(request: bool) -> Vec<Option<(&'static str, &'static str)>> {
            editor_menu_entries(request)
                .into_iter()
                .map(|entry| entry.map(|e| (e.label, e.action.name())))
                .collect()
        }
        assert_eq!(
            shown(true),
            vec![
                Some(("Run request", Send.name())),
                Some(("Format body", Format.name())),
                Some(("Suggest completions", ShowCompletions.name())),
                Some(("Show documentation", ShowHover.name())),
                Some(("Show full documentation", OpenDocs.name())),
                None,
                Some(("Fold all", FoldAll.name())),
                Some(("Unfold all", UnfoldAll.name())),
                None,
            ]
        );
        // The response is read, not run: nothing to send or format there.
        assert_eq!(
            shown(false),
            vec![
                Some(("Fold all", FoldAll.name())),
                Some(("Unfold all", UnfoldAll.name())),
                None,
            ]
        );
    }

    /// Each command shows a key, and it has to be a real one (the bindings use the same constants):
    /// a menu that advertised a key that does nothing would be worse than none.
    #[test]
    fn every_editor_menu_entry_shows_a_key_that_parses() {
        for request in [true, false] {
            for entry in editor_menu_entries(request)
                .into_iter()
                .chain(text_menu_entries(true, true, true))
                .flatten()
            {
                for stroke in entry.keys.split_whitespace() {
                    assert!(
                        Keystroke::parse(stroke).is_ok(),
                        "{stroke:?} for {}",
                        entry.label
                    );
                }
            }
        }
    }

    /// Whether the editor still hides a line: opening what covers it is the only way to ask, and
    /// it opens it, so this is only for the last look at a test.
    fn hides_line(cx: &mut TestAppContext, editor: &Entity<EditorState>, line: u32) -> bool {
        cx.update(|cx| {
            editor.update(cx, |state, cx| {
                state.unfold_at(lsp_types::Position::new(line, 0), cx)
            })
        })
    }

    /// The fold chords reach the request editor through the real bindings: one folds every block,
    /// the other opens them again.
    #[gpui_kit::test]
    fn the_fold_chords_fold_and_unfold_the_request_editor(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        cx.update(bind_keys);
        let (window, console) = console_window(cx);
        let editor = cx.update(|cx| console.read(cx).editor.clone());
        let doc = "POST idx/_search\n{\n  \"query\": {\n    \"match_all\": {}\n  }\n}";
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            editor.update(cx, |state, cx| {
                state.focus(window, cx);
                state.set_value(doc, window, cx);
                state.set_selected_range(0..0, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        assert!(
            cx.update(|cx| !editor.read(cx).fold_candidates().is_empty()),
            "the body has blocks to fold"
        );
        let press = |cx: &mut TestAppContext, keys: &'static str| {
            cx.update_window(window, |_, window, cx| {
                for key in keys.split_whitespace() {
                    window.press(key, cx);
                }
            })
            .unwrap();
            cx.run_until_parked();
        };
        // Line 3 sits inside two blocks; it is hidden only when they are folded.
        press(cx, FOLD_KEY);
        assert!(hides_line(cx, &editor, 3), "the chord folded the blocks");
        press(cx, FOLD_KEY);
        press(cx, UNFOLD_KEY);
        assert!(!hides_line(cx, &editor, 3), "the other chord opened them");
    }

    /// The same commands act on the response when that is what has focus, and on the request
    /// editor otherwise, so the menu bar's items have somewhere to land.
    #[gpui_kit::test]
    fn folding_follows_the_focused_editor(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        let (request, response) = cx.update(|cx| {
            (
                console.read(cx).editor.clone(),
                console.read(cx).response.clone(),
            )
        });
        let doc = "{\n  \"a\": {\n    \"b\": 1\n  }\n}";
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            // The response editor only parses once it is shown, which takes a finished request.
            console.update(cx, |this, _| {
                this.run = Run::Done {
                    status: 200,
                    took: Duration::from_millis(1),
                    bytes: doc.len(),
                    found: None,
                };
            });
            window.render_frame(cx);
            for editor in [&request, &response] {
                editor.update(cx, |state, cx| state.set_value(doc, window, cx));
            }
            response.update(cx, |state, cx| state.focus(window, cx));
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            console.update(cx, |this, cx| this.fold_editor(true, window, cx))
        })
        .unwrap();
        assert!(hides_line(cx, &response, 2), "the focused response folded");
        assert!(
            !hides_line(cx, &request, 2),
            "the request editor was left alone"
        );

        cx.update_window(window, |_, window, cx| {
            request.update(cx, |state, cx| state.focus(window, cx));
            console.update(cx, |this, cx| this.fold_editor(true, window, cx))
        })
        .unwrap();
        assert!(
            hides_line(cx, &request, 2),
            "without response focus it is the request editor"
        );
    }

    /// The chord asks the hover provider about the word at the caret and opens the documentation
    /// card, as resting the pointer on the word does, so the documentation needs no pointer.
    #[gpui_kit::test]
    fn the_hover_chord_opens_the_documentation_at_the_caret(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        // The app's own bindings, so the chord reaches the editor as it does there.
        cx.update(bind_keys);
        let documented = || {
            let mut index = sample_index();
            index.endpoints[0].body[0].doc = Some("The search definition".into());
            index
        };
        let client = LspClient::start(documented(), None, es_dsl_core::NoFields).unwrap();
        let (window, console) = cx
            .update(|cx| {
                let index = documented();
                gpui_kit::open_window(Default::default(), cx, move |window, cx| {
                    let library = cx.new(|_| Library::blank());
                    cx.new(|cx| {
                        Console::new(
                            "",
                            index,
                            client,
                            library,
                            PathBuf::from("unused.json"),
                            window,
                            cx,
                        )
                    })
                })
            })
            .wait(cx);
        attach_cluster(cx, &console);
        let editor = cx.update(|cx| console.read(cx).editor.clone());
        let doc = "POST idx/_search\n{\n  \"query\": {}\n}";
        let caret = doc.find("query").unwrap() + 2;
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            editor.update(cx, |state, cx| {
                state.focus(window, cx);
                state.set_value(doc, window, cx);
                state.set_selected_range(caret..caret, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        let card = cx.update(|cx| console.read(cx).hover_card.clone());
        cx.update(|cx| assert!(!card.read(cx).is_open()));
        cx.update_window(window, |_, window, cx| {
            for key in HOVER_KEY.split(' ') {
                window.press(key, cx);
            }
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(
                card.read(cx).is_open(),
                "the documentation card opens at the caret"
            );
            assert!(
                editor.read(cx).hover_popover().is_none(),
                "the kit's own popover stays closed, or the answer would show twice"
            );
        });
        // The pointer resting where there is nothing to document, as it does in the gap between
        // the token and the card on its way to the card, must not close the card.
        let provider = {
            let card = card.clone();
            cx.update(|cx| crate::completion::LspHover {
                client: console.read(cx).client.clone(),
                card,
            })
        };
        cx.update_window(window, |_, window, cx| {
            use gpui_kit::component::input::HoverProvider as _;
            let rope = gpui_kit::component::Rope::from(doc);
            provider.hover(&rope, doc.len(), window, cx).detach();
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(
                card.read(cx).is_open(),
                "an answer of no documentation leaves the open card alone"
            );
        });
        // The card sits against the request's outline, not at the far edge of the editor: the
        // outline's left edge is where the toolbar docks, and the longest line here is 16 characters.
        cx.update_window(window, |_, window, _| {
            let shown = window.find("hover-card").bounds();
            let toolbar = window.find("request-toolbar").bounds();
            let gap = shown.left() - toolbar.left();
            assert!(
                gap > gpui_kit::px(0.) && gap < gpui_kit::px(260.),
                "the card is beside the request: {shown:?}, toolbar {toolbar:?}"
            );
        })
        .unwrap();
    }

    /// The documentation chord opens the card at the caret already on the whole page. The page is
    /// kept on this machine beforehand, so no request leaves the test.
    #[gpui_kit::test]
    fn the_documentation_chord_shows_the_whole_page_from_the_kept_copy(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        cx.update(bind_keys);
        let dir = std::env::temp_dir().join(format!("esdeck-docs-chord-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let page = "/guide/en/elasticsearch/reference/current/query-dsl.html";
        crate::docs_page::write_cached(
            &dir.join("docs"),
            page,
            "---\ntitle: Query DSL\n---\n\n# Query DSL\nWhole page text.\n",
        );
        let documented = || {
            let mut index = sample_index();
            index.endpoints[0].body[0].doc = Some("The search definition".into());
            index.endpoints[0].body[0].doc_url = Some(
                "https://www.elastic.co/guide/en/elasticsearch/reference/{branch}/query-dsl.html"
                    .into(),
            );
            index
        };
        let client = LspClient::start(documented(), None, es_dsl_core::NoFields).unwrap();
        let connections = dir.join("connections.json");
        let (window, console) = cx
            .update(|cx| {
                let index = documented();
                gpui_kit::open_window(Default::default(), cx, move |window, cx| {
                    let library = cx.new(|_| Library::blank());
                    cx.new(|cx| Console::new("", index, client, library, connections, window, cx))
                })
            })
            .wait(cx);
        attach_cluster(cx, &console);
        let editor = cx.update(|cx| console.read(cx).editor.clone());
        let card = cx.update(|cx| console.read(cx).hover_card.clone());
        let doc = "POST idx/_search\n{\n  \"query\": {}\n}";
        let caret = doc.find("query").unwrap() + 2;
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            editor.update(cx, |state, cx| {
                state.focus(window, cx);
                state.set_value(doc, window, cx);
                state.set_selected_range(caret..caret, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            for key in DOCS_KEY.split(' ') {
                window.press(key, cx);
            }
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(card.read(cx).is_open(), "the chord opens the card");
            assert!(card.read(cx).is_page(), "and it is on the whole page");
        });
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// What the status region says for each state of the last request, and which are urgent.
    #[test]
    fn the_status_region_says_what_the_last_request_did() {
        let done = |found: Option<&str>| Run::Done {
            status: 200,
            took: Duration::from_millis(45),
            bytes: 1536,
            found: found.map(String::from),
        };
        let blocked: SharedString = "Readonly is on. This request would change the cluster.".into();
        let cases: Vec<(Run, Option<&SharedString>, &str, bool)> = vec![
            (Run::Idle, None, "", false),
            (Run::Sending, None, "Running request", false),
            (done(None), None, "Response 200, 45 ms, 1.5 KB", false),
            (
                done(Some("50 of 10000+ hits")),
                None,
                "Response 200, 45 ms, 1.5 KB, 50 of 10000+ hits",
                false,
            ),
            (
                Run::Failed("Request failed. timed out".into()),
                None,
                "Request failed. timed out",
                true,
            ),
            // A send stopped before it ran is what the user just did, so it outranks an old run.
            (done(None), Some(&blocked), blocked.as_ref(), true),
            (Run::Idle, Some(&blocked), blocked.as_ref(), true),
        ];
        for (run, notice, text, urgent) in cases {
            let (said, is_urgent) = announcement(&run, notice);
            assert_eq!((said.as_ref(), is_urgent), (text, urgent), "{text:?}");
        }
    }

    /// The region is a Status node named by the sentence, polite for progress and results and
    /// assertive for failures; with nothing to say it carries no name, so nothing is announced.
    #[test]
    fn the_status_region_is_a_live_status_node() {
        use gpui_kit::Element as _;
        use gpui_kit::accesskit::{Live, Node};
        let node = |region: &LiveRegion| {
            let mut node = Node::new(Role::Status);
            region.write_a11y_info(&mut node);
            node
        };
        let sending = status_region(&Run::Sending, None);
        assert_eq!(sending.a11y_role(), Some(Role::Status));
        let sending = node(&sending);
        assert_eq!(sending.label(), Some("Running request"));
        assert_eq!(sending.live(), Some(Live::Polite));

        let failed = node(&status_region(&Run::Failed("Request failed.".into()), None));
        assert_eq!(failed.label(), Some("Request failed."));
        assert_eq!(failed.live(), Some(Live::Assertive));

        let idle = node(&status_region(&Run::Idle, None));
        assert_eq!(idle.label(), None);
    }

    /// A send that is stopped before it runs is kept for the region, and a new request or another
    /// tab takes it back; the toast alone would be silent for a screen reader.
    #[gpui_kit::test]
    fn a_send_that_cannot_run_is_announced_until_the_tab_changes(cx: &mut TestAppContext) {
        let (window, console) = three_tabs(cx, "Default");
        // The case is a console with no connection left to send to. The name stays so switching
        // tabs still loads the other console, which is what clears the notice.
        cx.update(|cx| console.update(cx, |this, _| this.http = None));
        cx.update_window(window, |_, window, cx| {
            console.update(cx, |this, cx| this.send(window, cx));
            window.render_frame(cx);
        })
        .unwrap();
        cx.update(|cx| {
            let console = console.read(cx);
            let (said, urgent) = announcement(&console.run, console.notice.as_ref());
            assert_eq!(said.as_ref(), "Not connected. Choose a connection first.");
            assert!(urgent);
        });
        cx.update(|cx| console.update(cx, |this, cx| this.select_tab(1, cx)));
        cx.run_until_parked();
        cx.update(|cx| assert!(console.read(cx).notice.is_none()));
    }

    /// The result folds to its header row and back, and takes the whole height for reading.
    #[gpui_kit::test]
    fn the_result_folds_to_its_header_and_maximizes(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        let (split_y, split_height, split_editor_height) = cx
            .update_window(window, |_, window, cx| {
                window.activate_window();
                console.update(cx, |this, cx| {
                    this.run = Run::Done {
                        status: 200,
                        took: Duration::from_millis(3),
                        bytes: 2,
                        found: None,
                    };
                    this.response
                        .update(cx, |state, cx| state.set_value("{}", window, cx));
                });
                window.render_frame(cx);
                let button = window
                    .try_find("collapse-result")
                    .expect("the split shows the collapse control");
                let card = window.try_find("result-card").unwrap();
                let editor = window.try_find("editor-card").unwrap();
                (
                    button.bounds().origin.y,
                    card.bounds().size.height.as_f32(),
                    editor.bounds().size.height.as_f32(),
                )
            })
            .unwrap();

        // Collapsed: the header row stays so the way back is one click away, and it sits at the
        // bottom, below the editor that now owns the rest of the height.
        cx.update_window(window, |_, window, cx| window.click("collapse-result", cx))
            .unwrap();
        cx.run_until_parked();
        cx.update(|cx| assert_eq!(console.read(cx).result_layout, ResultLayout::Collapsed));
        let (collapsed_y, collapsed_height, collapsed_editor_height) = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                assert!(window.try_find("save-response").is_some());
                let expand = window.try_find("collapse-result").unwrap();
                assert!(expand.label().unwrap().contains("Expand the result"));
                let card = window.try_find("result-card").unwrap();
                let editor = window.try_find("editor-card").unwrap();
                (
                    expand.bounds().origin.y,
                    card.bounds().size.height.as_f32(),
                    editor.bounds().size.height.as_f32(),
                )
            })
            .unwrap();
        assert!(
            collapsed_y > split_y,
            "the folded result moves below the split's response header ({collapsed_y} vs {split_y})"
        );
        assert!(
            collapsed_height < split_height,
            "the folded result keeps only its header row ({collapsed_height} vs {split_height})"
        );
        assert!(
            collapsed_height > 24.0,
            "the folded result still shows a usable header row ({collapsed_height})"
        );
        assert!(
            collapsed_editor_height > split_editor_height,
            "the editor takes the folded result's height ({collapsed_editor_height} vs {split_editor_height})"
        );

        // Clicking the same control expands the body again.
        cx.update_window(window, |_, window, cx| window.click("collapse-result", cx))
            .unwrap();
        cx.run_until_parked();
        cx.update(|cx| assert_eq!(console.read(cx).result_layout, ResultLayout::Split));

        // Maximized: the editor gives up its height; only the way back is offered.
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click("maximize-result", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| assert_eq!(console.read(cx).result_layout, ResultLayout::Maximized));
        let (maximized_y, maximized_height) = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                assert!(window.try_find("minimize-result").is_some());
                assert!(window.try_find("collapse-result").is_none());
                assert!(
                    window.try_find("editor-card").is_none(),
                    "the maximized result hides the editor"
                );
                let y = window
                    .try_find("minimize-result")
                    .unwrap()
                    .bounds()
                    .origin
                    .y;
                let height = window
                    .try_find("result-card")
                    .unwrap()
                    .bounds()
                    .size
                    .height
                    .as_f32();
                window.click("minimize-result", cx);
                (y, height)
            })
            .unwrap();
        assert!(
            maximized_y < split_y,
            "the maximized result starts above the split's response header ({maximized_y} vs {split_y})"
        );
        assert!(
            maximized_height > split_height,
            "the maximized result takes the editor's height ({maximized_height} vs {split_height})"
        );
        cx.run_until_parked();
        cx.update(|cx| assert_eq!(console.read(cx).result_layout, ResultLayout::Split));
    }

    /// The identity line names the host and who signs in, says how the link is protected, and
    /// never carries a secret or the URL's userinfo.
    #[test]
    fn the_identity_text_names_host_who_and_transport() {
        use es_client::{AuthKind, Identity};
        let id = |host: &str, https, insecure, auth, user: &str| Identity {
            host: host.into(),
            https,
            insecure,
            auth,
            user: user.into(),
        };
        let cases = [
            (
                id(
                    "es.example.com:9243",
                    true,
                    false,
                    AuthKind::Basic,
                    "elastic",
                ),
                "es.example.com:9243 · elastic (Basic)",
                "Connected to es.example.com:9243 over HTTPS as elastic (Basic)",
            ),
            (
                id("localhost:9200", false, false, AuthKind::None, ""),
                "localhost:9200 · No auth",
                "Connected to localhost:9200 over HTTP, not encrypted as No auth",
            ),
            (
                id("es.internal", true, true, AuthKind::ApiKey, ""),
                "es.internal · API key",
                "Connected to es.internal over HTTPS, certificate not verified as API key",
            ),
            (
                id("es.internal", true, false, AuthKind::Bearer, ""),
                "es.internal · Bearer token",
                "",
            ),
            (
                id("es.internal", true, false, AuthKind::Basic, ""),
                "es.internal · Basic",
                "",
            ),
            (Identity::default(), "", ""),
        ];
        for (identity, text, spoken) in cases {
            let (got_text, got_spoken) = identity_text(&identity);
            assert_eq!(got_text, text);
            // Only the cases that pin the sentence are compared; the rest share its template.
            if !spoken.is_empty() {
                assert_eq!(got_spoken, spoken);
            }
            assert!(text.is_empty() == got_spoken.is_empty());
        }
    }

    /// The connection is a fact about the session, so its switcher is the first thing in the
    /// status bar, below the content, not a step of the title bar's path. Its menu opens upward,
    /// away from the window's bottom edge.
    #[gpui_kit::test]
    fn the_connection_switcher_is_in_the_status_bar(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            console.update(cx, |this, _| {
                this.summary = Some(Summary {
                    name: "c1".into(),
                    version: "8.19.0".into(),
                    identity: Default::default(),
                });
                this.tabs = vec![saved::AUTO_CONSOLE.into(), browser_key("logs")];
                this.active = browser_key("logs");
            });
            window.render_frame(cx);
        })
        .unwrap();
        cx.update_window(window, |_, window, cx| {
            let switcher = window.find("connections").bounds();
            let crumb = window.find("crumb-target").bounds();
            let card = window.find("editor-card").bounds();
            assert!(
                switcher.origin.y > card.origin.y,
                "the switcher is below the editor, in the status bar"
            );
            assert!(
                crumb.origin.y < card.origin.y,
                "the title bar keeps the target crumb"
            );
            window.click("connections", cx);
            assert!(window.try_find_by_label("Add connection…").is_some());
            let add = window.find_by_label("Add connection…").bounds();
            assert!(
                add.origin.y < switcher.origin.y,
                "the menu opens above the status bar"
            );
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn the_status_bar_shows_the_connection_identity(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        cx.update(|cx| {
            console.update(cx, |this, cx| {
                this.summary = Some(Summary {
                    name: "dev".into(),
                    version: "Elasticsearch 8.19.0".into(),
                    identity: es_client::Identity {
                        host: "localhost:9200".into(),
                        https: true,
                        insecure: true,
                        auth: es_client::AuthKind::Basic,
                        user: "elastic".into(),
                    },
                });
                cx.notify();
            })
        });
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
            let node = window.try_find("connection-identity").unwrap();
            let said = node.label().unwrap();
            assert!(said.contains("localhost:9200") && said.contains("elastic (Basic)"));
            // An unverified certificate is part of what is spoken, not only a colored icon.
            assert!(said.contains("certificate not verified"));
        })
        .unwrap();
        // Without a connection summary there is no identity to show.
        cx.update(|cx| {
            console.update(cx, |this, cx| {
                this.summary = None;
                cx.notify();
            })
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("connection-identity").is_none());
        })
        .unwrap();
    }

    /// The toolbar button is the discoverable control; the status bar repeats the mode while it is
    /// on, next to the response the mode protects.
    #[gpui_kit::test]
    fn the_toolbar_turns_readonly_on_and_the_status_bar_says_so(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
            assert!(window.try_find("readonly-badge").is_none());
            let off = window.try_find("readonly").unwrap();
            assert!(off.label().unwrap().contains("Readonly is off"));
            window.click("readonly", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| assert!(console.read(cx).readonly));
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("readonly-badge").is_some());
            // The state is spoken as well as shown: the button carries the same wording.
            let on = window.try_find("readonly").unwrap();
            assert!(on.label().unwrap().contains("Readonly is on"));
        })
        .unwrap();
        // The native menu marks the mode with a check, which is its only icon; it is rebuilt on
        // every toggle because a platform menu keeps what it was built with.
        assert_eq!(menu_checked(cx, "Readonly"), Some(true));
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click("readonly", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| assert!(!console.read(cx).readonly));
        assert_eq!(menu_checked(cx, "Readonly"), Some(false));
    }

    /// Whether the Request menu item called `name` is checked, from the platform menu bar.
    fn menu_checked(cx: &mut TestAppContext, name: &str) -> Option<bool> {
        cx.update(|cx| {
            cx.get_menus()
                .unwrap_or_default()
                .into_iter()
                .find(|menu| menu.name == "Request")
                .and_then(|menu| {
                    menu.items.into_iter().find_map(|item| match item {
                        gpui_kit::OwnedMenuItem::Action {
                            name: item,
                            checked,
                            ..
                        } if item == name => Some(checked),
                        _ => None,
                    })
                })
        })
    }

    /// Choosing an appearance applies it immediately and remembers the choice.
    #[gpui_kit::test]
    fn choosing_an_appearance_applies_and_remembers_it(cx: &mut TestAppContext) {
        // Its own files: this test writes the choice, and every other console reads it back.
        let (window, console) = console_window_at(
            cx,
            std::env::temp_dir()
                .join(format!("esdeck-appearance-{}", std::process::id()))
                .join("connections.json"),
        );
        let path = cx.update(|cx| console.read(cx).appearance_file.clone());
        let choose = |cx: &mut TestAppContext, pref: Pref| {
            cx.update_window(window, |_, window, cx| {
                console.update(cx, |this, cx| this.set_theme(pref, Some(window), cx));
            })
            .unwrap();
            cx.run_until_parked();
            cx.update(|cx| assert_eq!(cx.theme().mode, mode(pref)));
            // The choice is written by a detached background task, so the file catches up with
            // the window a moment after it; wait for it instead of reading once.
            for _ in 0..500 {
                if Pref::load(&path) == pref {
                    break;
                }
                cx.run_until_parked();
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(Pref::load(&path), pref);
        };
        choose(cx, Pref::Dark);
        choose(cx, Pref::Light);
        // System follows the OS, which is light in the headless window.
        choose(cx, Pref::System);
        cx.update(|cx| assert_eq!(console.read(cx).theme, Pref::System));
    }

    /// A bundled color theme applies with its own mode, is remembered, and choosing a mode again
    /// puts the kit's default back instead of leaving the theme in the slot.
    #[gpui_kit::test]
    fn choosing_a_color_theme_applies_and_remembers_it(cx: &mut TestAppContext) {
        let (window, console) = console_window_at(
            cx,
            std::env::temp_dir()
                .join(format!("esdeck-color-theme-{}", std::process::id()))
                .join("connections.json"),
        );
        let path = cx.update(|cx| console.read(cx).color_theme_file.clone());
        cx.update_window(window, |_, window, cx| {
            console.update(cx, |this, cx| {
                this.set_color_theme("Tokyo Night".into(), Some(window), cx)
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(cx.theme().mode, ThemeMode::Dark);
            assert_eq!(cx.theme().theme_name().as_ref(), "Tokyo Night");
            assert_eq!(console.read(cx).appearance(), Pref::Dark);
        });
        for _ in 0..500 {
            if themes::load(&path).is_some() {
                break;
            }
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(themes::load(&path).as_deref(), Some("Tokyo Night"));
        cx.update_window(window, |_, window, cx| {
            console.update(cx, |this, cx| this.set_theme(Pref::Dark, Some(window), cx));
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(cx.theme().theme_name().as_ref(), "Default Dark");
            assert!(console.read(cx).color_theme().is_none());
        });
    }

    /// Previewing a theme shows it without remembering it, and restoring brings back the chosen one.
    #[gpui_kit::test]
    fn previewing_a_theme_changes_nothing_that_is_remembered(cx: &mut TestAppContext) {
        let (_window, console) = console_window_at(
            cx,
            std::env::temp_dir()
                .join(format!("esdeck-theme-preview-{}", std::process::id()))
                .join("connections.json"),
        );
        cx.update(|cx| {
            console.update(cx, |this, cx| this.preview_theme("Tokyo Night", cx));
            assert_eq!(cx.theme().theme_name().as_ref(), "Tokyo Night");
            assert!(console.read(cx).color_theme().is_none());
            console.update(cx, |this, cx| this.restore_theme(cx));
            assert_eq!(cx.theme().theme_name().as_ref(), "Default Light");
        });
    }

    /// The mode `pref` should produce in a headless window, which is light.
    fn mode(pref: Pref) -> ThemeMode {
        match pref {
            Pref::Light | Pref::System => ThemeMode::Light,
            Pref::Dark => ThemeMode::Dark,
        }
    }

    /// Hiding the tree while the focus is inside it must not leave the window without a focused
    /// node: key bindings are dispatched from the focused node, so the palette key would be dead.
    #[gpui_kit::test]
    fn the_palette_key_still_works_after_the_focused_tree_is_hidden(cx: &mut TestAppContext) {
        for in_list in [false, true] {
            let (window, console) = console_window(cx);
            cx.update(bind_keys);
            let (filter, list) = cx.update(|cx| {
                let this = console.read(cx);
                (this.tree_filter.clone(), this.targets.clone())
            });
            cx.update_window(window, |_, window, cx| {
                window.activate_window();
                if in_list {
                    list.update(cx, |state, cx| state.focus(window, cx));
                } else {
                    filter.update(cx, |state, cx| state.focus(window, cx));
                }
                window.render_frame(cx);
            })
            .unwrap();
            cx.update_window(window, |_, window, cx| {
                window.click("toggle-tree", cx);
                window.render_frame(cx);
            })
            .unwrap();
            cx.update(|cx| assert!(!console.read(cx).sidebar_open));
            cx.simulate_keystrokes(window, PALETTE_KEY);
            cx.run_until_parked();
            cx.update_window(window, |_, window, cx| {
                window.render_frame(cx);
                assert!(
                    window.try_find_by_label("Turn readonly on").is_some(),
                    "the palette opens although the tree that had the focus is gone \
                     (list focused: {in_list})"
                );
            })
            .unwrap();
        }
    }

    /// The palette opens from its key, lists the commands by their names, narrows as the query is
    /// typed, and runs the confirmed one through the console, closing itself first.
    #[gpui_kit::test]
    fn the_palette_filters_and_runs_a_command(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        cx.update(bind_keys);
        let editor = cx.update(|cx| console.read(cx).editor.clone());
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            // Dispatch starts at the focused node; without one the chord has nowhere to go.
            editor.update(cx, |state, cx| state.focus(window, cx));
            window.render_frame(cx);
        })
        .unwrap();
        cx.simulate_keystrokes(window, PALETTE_KEY);
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find_by_label("Turn readonly on").is_some(),
                "the palette lists the commands"
            );
        })
        .unwrap();
        cx.update(|cx| assert!(!console.read(cx).readonly));
        // Typed text goes to the palette's search field, and the first match is highlighted.
        cx.simulate_keystrokes(window, "r e a d o n l y enter");
        cx.run_until_parked();
        cx.update(|cx| assert!(console.read(cx).readonly, "the confirmed command ran"));
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find_by_label("Turn readonly off").is_none(),
                "the palette closed on confirm"
            );
        })
        .unwrap();
    }

    /// A disabled row is listed but picks nothing. `Toggle tree` needs a connection, so with none
    /// it stays inert: had it run, the tree would have closed.
    #[gpui_kit::test]
    fn the_palette_does_not_run_a_disabled_command(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        // The window starts connected; drop the connection, which also removes the editor, so
        // the palette is opened by the console's own method rather than through a focused node.
        cx.update(|cx| {
            console.update(cx, |this, _| {
                (this.summary, this.http, this.online) = (None, None, false);
            })
        });
        let open_before = cx.update(|cx| console.read(cx).sidebar_open);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
            console.update(cx, |this, cx| this.show_palette(window, cx));
        })
        .unwrap();
        cx.run_until_parked();
        cx.simulate_keystrokes(window, "t o g g l e space t r e e");
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find_by_label("Toggle tree").is_some(),
                "the row is listed even though it cannot run"
            );
        })
        .unwrap();
        cx.simulate_keystrokes(window, "enter");
        cx.run_until_parked();
        cx.update(|cx| assert_eq!(console.read(cx).sidebar_open, open_before));
    }

    /// The palette is window-level, but its console commands are not: on the Dashboard there is
    /// no request or tab strip for Send, Format or Toggle tree to act on, so they are not offered.
    #[gpui_kit::test]
    fn the_dashboard_palette_omits_console_commands(cx: &mut TestAppContext) {
        // Opening the Dashboard starts its sampling requests on the HTTP client's thread.
        cx.executor().allow_parking();
        let (window, console) = console_window(cx);
        cx.update(bind_keys);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            console.update(cx, |this, cx| this.show_page(Page::Monitoring, window, cx));
            window.render_frame(cx);
        })
        .unwrap();
        assert_eq!(
            cx.update(|cx| console.read(cx).page),
            Page::Monitoring,
            "the Dashboard is the page the palette opens over"
        );
        cx.simulate_keystrokes(window, PALETTE_KEY);
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find_by_label("History…").is_some(),
                "the palette itself still opens"
            );
            assert!(
                window.try_find_by_label("Toggle tree").is_none(),
                "console commands are left out on the Dashboard"
            );
            assert!(
                window.try_find_by_label("Run request").is_none(),
                "there is no request to send from the Dashboard"
            );
        })
        .unwrap();
    }

    /// The palette doubles as a tab switcher. A tab picked while the Dashboard is shown has to
    /// bring the console back, or the choice would change something the user cannot see.
    #[gpui_kit::test]
    fn choosing_a_tab_from_the_dashboard_returns_to_the_console(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let (window, console) = console_window(cx);
        cx.update(bind_keys);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
            console.update(cx, |this, cx| this.new_console(cx));
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| console.read(cx).active.clone()), "Console 1");
        cx.update_window(window, |_, window, cx| {
            console.update(cx, |this, cx| this.show_page(Page::Monitoring, window, cx));
            window.render_frame(cx);
        })
        .unwrap();
        cx.simulate_keystrokes(window, PALETTE_KEY);
        cx.run_until_parked();
        cx.simulate_keystrokes(window, "d e f a u l t enter");
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| window.render_frame(cx))
            .unwrap();
        cx.update(|cx| {
            let console = console.read(cx);
            assert_eq!(
                console.page,
                Page::Console,
                "the picked tab is shown, not changed behind the Dashboard"
            );
            assert_eq!(console.active, "Default");
        });
    }

    /// Settings opens from its command, reads the console's current choice, and writes the next
    /// one through the console, which is where every appearance change goes.
    #[gpui_kit::test]
    fn the_settings_dialog_changes_the_appearance(cx: &mut TestAppContext) {
        // A directory of its own: the appearance file sits beside the connections file, and the
        // shared one belongs to the test that asserts what was written.
        let dir = std::env::temp_dir().join(format!("esdeck-settings-{}", std::process::id()));
        // A reused process id must not bring an earlier run's choice back.
        let _ = std::fs::remove_dir_all(&dir);
        let (window, console) = console_window_at(cx, dir.join("connections.json"));
        let editor = cx.update(|cx| console.read(cx).editor.clone());
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            // Dispatch starts at the focused node; without one nothing bubbles.
            editor.update(cx, |state, cx| state.focus(window, cx));
            window.render_frame(cx);
            // The command the menu item and the shortcut both dispatch.
            window.dispatch_action(Box::new(OpenSettings), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find_by_label("Theme: Follow system").is_some(),
                "the field shows the console's choice"
            );
            window.within("item-0").click("btn", cx);
        })
        .unwrap();
        cx.run_until_parked();
        // System, Default Light, Default Dark: the third item is Default Dark.
        cx.simulate_keystrokes(window, "down down down enter");
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(console.read(cx).appearance(), Pref::Dark);
            assert_eq!(cx.theme().mode, ThemeMode::Dark);
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find_by_label("Theme: Default Dark").is_some(),
                "the dialog follows the change it made"
            );
        })
        .unwrap();
    }

    /// The shortcuts dialog groups related keys so the list reads as a reference instead of one
    /// long column, and it includes the tab commands people reach for from the keyboard.
    #[gpui_kit::test]
    fn the_shortcuts_dialog_is_grouped_and_covers_tab_navigation(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
            console.update(cx, |this, cx| this.show_help(window, cx));
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            for id in [
                "shortcuts-request",
                "shortcuts-tabs",
                "shortcuts-navigation",
                "shortcuts-editor",
            ] {
                assert!(
                    window.try_find(id).is_some(),
                    "the shortcuts dialog is missing the {id} group"
                );
            }
            let request = window.find("shortcuts-request").bounds();
            let tabs = window.find("shortcuts-tabs").bounds();
            let navigation = window.find("shortcuts-navigation").bounds();
            assert!(
                request.size.width.as_f32() > 300.0,
                "the cards keep room for their labels, got {}px",
                request.size.width.as_f32()
            );
            assert!(
                tabs.origin.y > request.origin.y,
                "the second card stacks under the first"
            );
            assert!(
                navigation.origin.x > request.origin.x + request.size.width,
                "navigation sits in the right column"
            );
            let texts = gpui_kit::base::test_support::texts(window);
            for keys in ["Ctrl+W", "Ctrl+Tab", "Ctrl+Shift+Tab", "Ctrl+Space"] {
                assert!(
                    texts.iter().any(|text| text.text() == keys),
                    "the shortcuts dialog is missing {keys}"
                );
            }
        })
        .unwrap();
    }

    /// The item names of `menu`, separators left out.
    fn menu_actions(menu: &Menu) -> Vec<String> {
        menu.items
            .iter()
            .filter_map(|item| match item {
                MenuItem::Action { name, .. } => Some(name.to_string()),
                _ => None,
            })
            .collect()
    }

    /// The window's menu bar is File, Request, View and Help, each command is in exactly one of
    /// them, and the appearance, which Settings owns, is in none.
    #[test]
    fn each_command_has_one_menu() {
        let menus = window_menus(MenuState::default());
        let titles: Vec<_> = menus.iter().map(|menu| menu.name.to_string()).collect();
        assert_eq!(titles, ["File", "Request", "View", "Help"]);

        let by_menu: Vec<Vec<String>> = menus.iter().map(menu_actions).collect();
        let expected: [&[&str]; 4] = [
            &["New console", "Close tab", "Reopen closed tab", "Settings…"],
            &[
                "Run",
                "Cancel",
                "Format body",
                "Suggest completions",
                "Show documentation",
                "Show full documentation",
                "Readonly",
                "Profile",
                "Explain",
            ],
            &[
                "Command palette…",
                "Toggle tree",
                "Fold all",
                "Unfold all",
                "Next tab",
                "Previous tab",
            ],
            &["Shortcuts", "About elasticsearch-deck"],
        ];
        for (got, want) in by_menu.iter().zip(expected) {
            assert_eq!(got, want);
        }

        let mut every: Vec<&String> = by_menu.iter().flatten().collect();
        let total = every.len();
        every.sort();
        every.dedup();
        assert_eq!(every.len(), total, "a command appears in two menus");
        assert!(
            every.iter().all(|name| !name.contains("ppearance")),
            "the appearance is chosen in Settings only"
        );
    }

    /// The names of the disabled commands in `menus`.
    fn disabled_commands(menus: &[Menu]) -> Vec<String> {
        menus
            .iter()
            .flat_map(|menu| menu.items.iter())
            .filter_map(|item| match item {
                MenuItem::Action { name, disabled, .. } if *disabled => Some(name.to_string()),
                _ => None,
            })
            .collect()
    }

    /// On the Dashboard the console's commands (tabs, request, tree, folding) are disabled; the
    /// ones that are not about the console stay enabled. On the console nothing is disabled.
    #[test]
    fn the_dashboard_disables_the_consoles_commands() {
        let console = MenuState::default();
        assert!(disabled_commands(&window_menus(console)).is_empty());

        let dashboard = MenuState {
            page: Page::Monitoring,
            ..console
        };
        let off = disabled_commands(&window_menus(dashboard));
        for name in [
            "New console",
            "Close tab",
            "Reopen closed tab",
            "Run",
            "Cancel",
            "Format body",
            "Suggest completions",
            "Show documentation",
            "Show full documentation",
            "Profile",
            "Toggle tree",
            "Fold all",
            "Unfold all",
            "Next tab",
            "Previous tab",
        ] {
            assert!(off.iter().any(|n| n == name), "{name} should be disabled");
        }
        for name in ["Settings…", "Readonly", "Command palette…", "Shortcuts"] {
            assert!(!off.iter().any(|n| n == name), "{name} should stay enabled");
        }
    }

    /// The native menu starts with the application menu, so the command menus keep their titles.
    /// Settings and About live in the application menu; a second copy in File or Help would
    /// duplicate them.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_macos_menu_bar_starts_with_the_application_menu() {
        let menus = platform_menus(MenuState::default());
        let names: Vec<_> = menus.iter().map(|menu| menu.name.to_string()).collect();
        assert_eq!(names, [APP_NAME, "File", "Request", "View", "Help"]);
        let app = menu_actions(&menus[0]);
        assert!(app.iter().any(|name| name == "About elasticsearch-deck"));
        assert!(app.iter().any(|name| name == "Settings…"));
        assert!(app.iter().any(|name| name == "Quit elasticsearch-deck"));
        for menu in &menus[1..] {
            let items = menu_actions(menu);
            assert!(
                !items.iter().any(|name| name == "Settings…"),
                "{}",
                menu.name
            );
            assert!(
                !items.iter().any(|name| name.starts_with("About")),
                "{}",
                menu.name
            );
        }
    }

    /// Where the platform shows no application menu, the platform menus are the window's own.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn off_macos_the_platform_menus_are_the_window_menus() {
        let platform: Vec<_> = platform_menus(MenuState::default())
            .iter()
            .map(menu_actions)
            .collect();
        let window: Vec<_> = window_menus(MenuState::default())
            .iter()
            .map(menu_actions)
            .collect();
        assert_eq!(platform, window);
    }

    /// A response saved under a name without an extension is still a JSON file; one the user
    /// named (`.json`, `.txt`, anything) is left as typed.
    #[test]
    fn a_saved_response_gains_a_json_extension_only_when_it_has_none() {
        for (typed, saved) in [
            ("/tmp/response", "/tmp/response.json"),
            ("/tmp/response.", "/tmp/response.json"),
            ("/tmp/response.json", "/tmp/response.json"),
            ("/tmp/body.txt", "/tmp/body.txt"),
        ] {
            assert_eq!(
                Console::json_extension(PathBuf::from(typed)),
                PathBuf::from(saved),
                "{typed}"
            );
        }
    }

    /// The result table sorts the rows the response brought, hides columns and opens a row's
    /// document, all without asking the cluster again: the request is the user's, not the table's.
    #[gpui_kit::test]
    fn the_result_table_sorts_hides_and_opens_rows_without_a_request(cx: &mut TestAppContext) {
        use gpui_kit::component::table::TableDelegate as _;
        const HITS: &str = r#"{"hits":{"total":{"value":2,"relation":"eq"},"hits":[
            {"_index":"logs","_id":"1","_source":{"n":10,"msg":"b"}},
            {"_index":"logs","_id":"2","_source":{"n":2,"msg":"a"}}]}}"#;
        let (window, console) = console_window(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            console.update(cx, |this, cx| {
                this.run = Run::Done {
                    status: 200,
                    took: Duration::from_millis(3),
                    bytes: HITS.len(),
                    found: None,
                };
                this.parsed = es_client::parse_hits(HITS);
                this.rebuild_hits(window, cx);
                this.view = View::Table;
            });
            window.render_frame(cx);
            assert!(
                window.try_find("result-columns").is_some(),
                "the Table view offers its columns"
            );
        })
        .unwrap();
        cx.update_window(window, |_, window, cx| {
            console.update(cx, |this, cx| {
                this.sort_hits_by("n", ColumnSort::Ascending, window, cx)
            });
        })
        .unwrap();
        cx.update(|cx| {
            let console = console.read(cx);
            let table = console.hits.as_ref().unwrap().read(cx);
            let d = table.delegate();
            let n = (0..d.columns_count(cx))
                .position(|ix| d.column(ix, cx).name == "n")
                .expect("the n column");
            assert_eq!(d.cell_text(0, n, cx), "2", "ascending sorts the numbers");
            assert_eq!(d.column(n, cx).sort, Some(ColumnSort::Ascending));
        });
        cx.update_window(window, |_, window, cx| {
            console.update(cx, |this, cx| this.toggle_column("_index", window, cx));
        })
        .unwrap();
        cx.update(|cx| {
            let console = console.read(cx);
            let table = console.hits.as_ref().unwrap().read(cx);
            let d = table.delegate();
            let names: Vec<_> = (0..d.columns_count(cx))
                .map(|ix| d.column(ix, cx).name.to_string())
                .collect();
            assert!(
                !names.contains(&"_index".to_string()),
                "the column is hidden"
            );
            assert!(console.hidden.contains("_index"));
        });
        cx.update_window(window, |_, window, cx| {
            console.update(cx, |this, cx| {
                this.show_all_columns(window, cx);
                this.sort_hits_by("n", ColumnSort::Descending, window, cx);
            });
        })
        .unwrap();
        cx.update(|cx| {
            let console = console.read(cx);
            assert!(console.hidden.is_empty());
            let table = console.hits.as_ref().unwrap().read(cx);
            let d = table.delegate();
            let n = (0..d.columns_count(cx))
                .position(|ix| d.column(ix, cx).name == "n")
                .expect("the n column back");
            assert_eq!(
                d.cell_text(0, n, cx),
                "10",
                "descending puts the largest first"
            );
        });
        // Picking a row opens its document beside the table.
        cx.update(|cx| {
            let table = console.read(cx).hits.clone().unwrap();
            table.update(cx, |t, cx| t.set_selected_row(0, cx));
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let console = console.read(cx);
            assert_eq!(console.detail, Some(0));
            // The side panel is a JSON editor, like the Data Browser's, not a flat text block.
            let text = console.detail_view.read(cx).value().to_string();
            assert!(
                text.contains("\"n\": 10"),
                "the detail editor holds the row's document: {text}"
            );
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("result-detail").is_some(),
                "the row's document is shown"
            );
            window.click("result-detail-close", cx);
        })
        .unwrap();
        cx.update(|cx| assert_eq!(console.read(cx).detail, None));
    }

    /// Closing the document panel fades it out: the panel keeps the document it was showing until
    /// the exit transition ends, then leaves the tree. Whether the panel is open stays a matter of
    /// state, not of the animation.
    #[gpui_kit::test]
    fn the_document_panel_fades_out_and_finally_leaves_the_tree(cx: &mut TestAppContext) {
        const HITS: &str = r#"{"hits":{"total":{"value":1,"relation":"eq"},"hits":[
            {"_index":"logs","_id":"1","_source":{"n":10}}]}}"#;
        let (window, console) = console_window(cx);
        cx.update(|cx| cx.set_reduce_motion(false));
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            console.update(cx, |this, cx| {
                this.run = Run::Done {
                    status: 200,
                    took: Duration::from_millis(3),
                    bytes: HITS.len(),
                    found: None,
                };
                this.parsed = es_client::parse_hits(HITS);
                this.rebuild_hits(window, cx);
                this.view = View::Table;
            });
        })
        .unwrap();
        cx.update(|cx| {
            let table = console.read(cx).hits.clone().unwrap();
            table.update(cx, |t, cx| t.set_selected_row(0, cx));
        });
        cx.run_until_parked();
        // The entrance starts on its first frame; let it finish so the exit starts from opaque.
        cx.update_window(window, |_, window, cx| window.render_frame(cx))
            .unwrap();
        cx.executor().advance_clock(Duration::from_millis(300));
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("result-detail").is_some(),
                "the row's document is shown"
            );
            window.click("result-detail-close", cx);
        })
        .unwrap();
        cx.update(|cx| {
            let console = console.read(cx);
            assert_eq!(console.detail, None, "closing clears the selection");
            assert!(
                console.closing_detail.is_some(),
                "the closing panel keeps its document while it fades"
            );
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("result-detail").is_some(),
                "the panel is still drawn while it fades"
            );
        })
        .unwrap();
        // The exit transition is shorter than this; past it the panel is gone.
        cx.executor().advance_clock(Duration::from_millis(300));
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("result-detail").is_none(),
                "the panel leaves the tree once the fade ends"
            );
        })
        .unwrap();
    }

    /// A result wider than the window must scroll inside the window. The page's flex item used
    /// to take its content's min-content width, which pushed the table past the window: its
    /// horizontal bar had no range and both bars were painted off-screen.
    #[gpui_kit::test]
    fn a_wide_result_scrolls_inside_the_window(cx: &mut TestAppContext) {
        use gpui_kit::component::scroll::ScrollbarHandle as _;
        use gpui_kit::{px, size};

        let mut source = String::new();
        for i in 0..12 {
            if i > 0 {
                source.push(',');
            }
            source.push_str(&format!("\"field_{i}\":\"{}\"", "x".repeat(45)));
        }
        let hits = format!(
            r#"{{"hits":{{"total":{{"value":1,"relation":"eq"}},"hits":[{{"_index":"logs","_id":"1","_source":{{{source}}}}}]}}}}"#
        );
        let (window, console) = console_window(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.resize(size(px(700.), px(500.)));
            console.update(cx, |this, cx| {
                this.run = Run::Done {
                    status: 200,
                    took: Duration::from_millis(1),
                    bytes: hits.len(),
                    found: None,
                };
                this.parsed = es_client::parse_hits(&hits);
                this.rebuild_hits(window, cx);
                this.view = View::Table;
            });
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let console = console.read(cx);
            let table = console
                .hits
                .as_ref()
                .expect("a table for the hits")
                .read(cx);
            let horizontal = &table.horizontal_scroll_handle;
            let viewport = horizontal.bounds().size.width;
            let content = horizontal.content_size().width;
            assert!(
                viewport > px(0.),
                "the table must be laid out before judging its viewport"
            );
            assert!(
                content > viewport,
                "the row is wider than its viewport: content {content:?}, viewport {viewport:?}"
            );
            assert!(
                viewport <= px(700.),
                "the table's scroll viewport must fit the window, got {viewport:?}"
            );
        });
    }

    /// The detail editor is one shared view, so a pane that comes back must write its open
    /// document into it again instead of leaving the previous console's document showing.
    #[gpui_kit::test]
    fn switching_consoles_restores_the_open_document(cx: &mut TestAppContext) {
        const HITS: &str = r#"{"hits":{"total":{"value":2,"relation":"eq"},"hits":[
            {"_index":"logs","_id":"1","_source":{"n":10,"msg":"b"}},
            {"_index":"logs","_id":"2","_source":{"n":2,"msg":"a"}}]}}"#;
        let (window, console) = console_window(cx);
        let first = cx.update(|cx| console.read(cx).active.clone());
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            console.update(cx, |this, cx| {
                this.run = Run::Done {
                    status: 200,
                    took: Duration::from_millis(3),
                    bytes: HITS.len(),
                    found: None,
                };
                this.parsed = es_client::parse_hits(HITS);
                this.rebuild_hits(window, cx);
                this.view = View::Table;
            });
        })
        .unwrap();
        cx.update(|cx| {
            let table = console.read(cx).hits.clone().unwrap();
            table.update(cx, |t, cx| t.set_selected_row(0, cx));
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let console = console.read(cx);
            assert_eq!(console.detail, Some(0));
            assert!(
                console
                    .detail_view
                    .read(cx)
                    .value()
                    .to_string()
                    .contains("\"n\": 10")
            );
        });

        cx.update_window(window, |_, _, cx| {
            console.update(cx, |this, cx| {
                this.open_console("other".into(), String::new(), cx)
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let console = console.read(cx);
            assert_eq!(console.detail, None);
            assert!(console.detail_view.read(cx).value().to_string().is_empty());
        });

        cx.update_window(window, |_, _, cx| {
            console.update(cx, |this, cx| this.open_console(first, String::new(), cx));
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let console = console.read(cx);
            assert_eq!(console.detail, Some(0));
            assert!(
                console
                    .detail_view
                    .read(cx)
                    .value()
                    .to_string()
                    .contains("\"n\": 10"),
                "the returning pane's document is back"
            );
        });
    }

    /// An example in the empty response pane fills the editor and moves the cursor to the end, so
    /// the sample can be sent straight away — even before a connection exists.
    #[gpui_kit::test]
    fn a_sample_request_fills_the_empty_editor(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
            window.click(("sample-request", 0usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        let editor = cx.update(|cx| console.read(cx).editor.clone());
        cx.update(|cx| {
            let state = editor.read(cx);
            assert_eq!(state.value(), SAMPLES[0].1);
            assert_eq!(state.cursor(), SAMPLES[0].1.len());
        });
    }

    /// The rail is a named navigation landmark whose buttons switch the page, keep focus on the
    /// button that was pressed, and leave the console's editor alive while it is hidden.
    #[gpui_kit::test]
    fn the_rail_switches_pages_without_tearing_the_console_down(cx: &mut TestAppContext) {
        // Switching to Monitoring starts a real request against the test connection, whose
        // completion arrives from the HTTP client's thread.
        cx.executor().allow_parking();
        let (window, console) = console_window(cx);
        let editor = cx.update(|cx| console.read(cx).editor.clone());
        cx.update_window(window, |_, window, cx| {
            editor.update(cx, |state, cx| state.set_value("GET /_search", window, cx));
        })
        .unwrap();
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
            assert_eq!(
                window.find("navigation-rail").role(),
                Some(Role::Navigation),
                "the rail is a navigation landmark"
            );
            let rail_width = window.find("navigation-rail").bounds().size.width.as_f32();
            assert!(
                (rail_width - 48.0).abs() < 1.0,
                "the rail is one icon column wide, got {rail_width}"
            );
            for label in ["Console", "Dashboard", "History", "Settings"] {
                assert!(
                    window.try_find_by_label(label).is_some(),
                    "the rail names {label}"
                );
            }
            assert_ne!(
                window.find("rail-console").focused(),
                Some(true),
                "the editor, not the rail, starts with focus"
            );

            window.click("rail-monitoring", cx);
            window.render_frame(cx);
            assert_eq!(console.read(cx).page, Page::Monitoring);
            assert!(
                window.try_find("monitoring-page").is_some(),
                "the page is shown"
            );
            assert!(
                window.try_find("editor-card").is_none(),
                "the console is hidden, not torn down"
            );
            assert!(
                window.try_find("toggle-tree").is_none(),
                "the console toolbar leaves with its page"
            );
            assert_eq!(window.find("rail-monitoring").focused(), Some(true));
            assert_eq!(window.find("crumb-page").label(), Some("Dashboard"));

            window.click("rail-console", cx);
            window.render_frame(cx);
            assert_eq!(console.read(cx).page, Page::Console);
            assert!(window.try_find("monitoring-page").is_none());
            assert!(window.try_find("editor-card").is_some());
            assert!(window.try_find("toggle-tree").is_some());
            assert_eq!(window.find("rail-console").focused(), Some(true));
        })
        .unwrap();
        assert_eq!(
            cx.update(|cx| editor.read(cx).value().to_string()),
            "GET /_search",
            "the editor keeps its text while another page is shown"
        );
    }

    /// Ctrl/Cmd+1..4 reach the same pages and dialogs as the rail.
    #[gpui_kit::test]
    fn the_rail_keys_switch_pages_and_open_the_dialogs(cx: &mut TestAppContext) {
        // The Monitoring shortcut starts its sampling requests, which complete on another thread.
        cx.executor().allow_parking();
        let (window, console) = console_window(cx);
        cx.update(bind_keys);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            let focus = console.read(cx).rail_focus.page(Page::Console).clone();
            window.focus(&focus, cx);
            window.render_frame(cx);
        })
        .unwrap();

        cx.simulate_keystrokes(window, MONITORING_PAGE_KEY);
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(console.read(cx).page, Page::Monitoring);
            assert_eq!(window.find("rail-monitoring").focused(), Some(true));
        })
        .unwrap();

        cx.simulate_keystrokes(window, CONSOLE_PAGE_KEY);
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(console.read(cx).page, Page::Console);
            assert_eq!(window.find("rail-console").focused(), Some(true));
        })
        .unwrap();

        cx.simulate_keystrokes(window, HISTORY_PAGE_KEY);
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find_by_label("Search requests").is_some(),
                "the history shortcut opens the dialog"
            );
        })
        .unwrap();

        cx.update_window(window, |_, window, cx| window.press("escape", cx))
            .unwrap();
        cx.run_until_parked();
        cx.simulate_keystrokes(window, SETTINGS_PAGE_KEY);
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find_by_label("Theme: Follow system").is_some(),
                "the settings shortcut opens the dialog"
            );
        })
        .unwrap();
    }

    /// History and Settings stay dialogs: the rail opens them and shows no persistent page state.
    #[gpui_kit::test]
    fn the_rail_opens_history_and_settings_as_dialogs(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!("esdeck-rail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (window, console) = console_window_at(cx, dir.join("connections.json"));
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
            window.click("rail-history", cx);
            window.render_frame(cx);
            assert!(window.try_find_by_label("Search requests").is_some());
            assert!(
                window.try_find_by_label("Clear history").is_none(),
                "nothing to clear in an empty history"
            );
            assert_eq!(
                console.read(cx).page,
                Page::Console,
                "opening history does not change the page"
            );
            window.press("escape", cx);
            window.render_frame(cx);
            window.click("rail-settings", cx);
            window.render_frame(cx);
            assert!(window.try_find_by_label("Theme: Follow system").is_some());
            assert_eq!(console.read(cx).page, Page::Console);
        })
        .unwrap();
    }

    /// Picking a request from History must show the console it lands in. The request is appended
    /// to an editor that another page hides, so without the switch the dialog closes and the click
    /// looks like it did nothing.
    #[gpui_kit::test]
    fn a_history_choice_from_the_dashboard_returns_to_the_console(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        let library = cx.update(|cx| console.read(cx).library.clone());
        let entry = Entry {
            connection: "c1".into(),
            method: "GET".into(),
            path: "_cat/health".into(),
            body: None,
            console: None,
            at: 1_700_000_000,
            count: 1,
        };
        cx.update(|cx| library.update(cx, |library, cx| library.record(entry.clone(), cx)));
        cx.run_until_parked();
        let key = format!("{}{}{}{:?}", entry.at, entry.method, entry.path, entry.body);
        let row = ("history-row", row_id(&key));
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            console.update(cx, |this, cx| {
                this.page = Page::Monitoring;
                cx.notify();
            });
            window.render_frame(cx);
            window.click("rail-history", cx);
            window.render_frame(cx);
            assert!(
                window.try_find_by_label("Clear history").is_some(),
                "History opens over the dashboard"
            );
            window.click(row, cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| window.render_frame(cx))
            .unwrap();
        cx.update(|cx| {
            assert_eq!(
                console.read(cx).page,
                Page::Console,
                "the request is in a hidden editor unless the console is shown"
            );
        });
        let editor = cx.update(|cx| console.read(cx).editor.clone());
        assert!(
            cx.update(|cx| editor.read(cx).value().to_string())
                .contains("GET _cat/health"),
            "the picked request reaches the editor"
        );
        cx.update_window(window, |_, window, _cx| {
            assert!(
                window.try_find_by_label("Clear history").is_none(),
                "the dialog closes"
            );
        })
        .unwrap();
    }

    /// A request goes back to the console it was sent from: that console's tab when it is open,
    /// and a new one under its name when it no longer exists. Neither takes the current console's
    /// text.
    #[gpui_kit::test]
    fn a_history_pick_returns_to_the_console_it_was_sent_from(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        let library = cx.update(|cx| console.read(cx).library.clone());
        let entry = Entry {
            connection: "c1".into(),
            method: "GET".into(),
            path: "_cat/health".into(),
            body: None,
            console: Some("Old".into()),
            at: 1_700_000_002,
            count: 1,
        };
        cx.update(|cx| library.update(cx, |library, cx| library.record(entry.clone(), cx)));
        cx.update(|cx| {
            console.update(cx, |this, cx| {
                this.open_console("Other".into(), "GET other\n".into(), cx)
            })
        });
        cx.run_until_parked();
        let key = format!("{}{}{}{:?}", entry.at, entry.method, entry.path, entry.body);
        let row = ("history-row", row_id(&key));
        let pick = |cx: &mut TestAppContext| {
            cx.update_window(window, |_, window, cx| {
                window.activate_window();
                window.render_frame(cx);
                window.click("rail-history", cx);
                window.render_frame(cx);
                window.click(row, cx);
            })
            .unwrap();
            cx.run_until_parked();
        };
        let state = |cx: &mut TestAppContext| {
            cx.update(|cx| {
                let console = console.read(cx);
                (
                    console.active.clone(),
                    console.tabs.iter().filter(|t| *t == "Old").count(),
                    console.editor.read(cx).value().to_string(),
                )
            })
        };

        // The console is gone: it is created again, and the request lands in it, not in Other.
        pick(cx);
        let (active, olds, text) = state(cx);
        assert_eq!((active.as_str(), olds), ("Old", 1));
        assert!(text.contains("GET _cat/health"), "{text:?}");
        assert!(!text.contains("GET other"), "{text:?}");

        // Its tab is open but another is in front: back to the tab, without a second one.
        cx.update(|cx| {
            console.update(cx, |this, cx| {
                this.open_console("Other".into(), "GET other\n".into(), cx)
            })
        });
        cx.run_until_parked();
        pick(cx);
        let (active, olds, text) = state(cx);
        assert_eq!((active.as_str(), olds), ("Old", 1));
        assert!(!text.contains("GET other"), "{text:?}");
        assert_eq!(
            text.matches("GET _cat/health").count(),
            1,
            "a request the console already holds is found, not added again: {text:?}"
        );
    }

    /// A request sent from a console you opened is recorded under that console, not the default.
    #[gpui_kit::test]
    fn a_request_is_recorded_under_the_console_that_sent_it(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        cx.update_window(window, |_, window, _| window.activate_window())
            .unwrap();
        cx.update(|cx| console.update(cx, |this, cx| this.new_console(cx)));
        cx.run_until_parked();
        let req = Request {
            method: "GET".into(),
            path: "a/_search".into(),
            body: None,
        };
        cx.update(|cx| {
            console.update(cx, |this, cx| {
                assert_eq!(this.active, "Console 1");
                this.remember(&req, cx);
            })
        });
        let library = cx.update(|cx| console.read(cx).library.clone());
        let recorded = cx.update(|cx| library.read(cx).history("c1"));
        assert_eq!(
            recorded.last().and_then(|e| e.console.as_deref()),
            Some("Console 1")
        );
    }

    /// A pick from History is appended by a queued task. If another dialog is opened before that
    /// task runs, only History may close; closing the topmost dialog would take the newer one.
    #[gpui_kit::test]
    fn a_queued_history_pick_closes_only_the_history_dialog(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        let library = cx.update(|cx| console.read(cx).library.clone());
        let entry = Entry {
            connection: "c1".into(),
            method: "GET".into(),
            path: "_cat/health".into(),
            body: None,
            console: None,
            at: 1_700_000_001,
            count: 1,
        };
        cx.update(|cx| library.update(cx, |library, cx| library.record(entry.clone(), cx)));
        cx.run_until_parked();
        let key = format!("{}{}{}{:?}", entry.at, entry.method, entry.path, entry.body);
        let row = ("history-row", row_id(&key));
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
            window.click("rail-history", cx);
            window.render_frame(cx);
            window.click(row, cx);
            // The append is queued, not run yet. This dialog is on top when it runs.
            window.open_dialog(cx, |dialog, _, _| {
                dialog
                    .title("Above history")
                    .child(Button::new("above-marker").label("Above marker"))
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find_by_label("Clear history").is_none(),
                "History closes by its own id"
            );
            assert!(
                window.try_find_by_label("Above marker").is_some(),
                "the dialog opened above History stays"
            );
        })
        .unwrap();
    }

    /// The Monitoring page samples while it is the current page and running. Backgrounding the
    /// window does not stop it; pausing or leaving the page cancels the timer and in-flight task.
    #[gpui_kit::test]
    fn monitoring_samples_while_the_page_is_open_and_running(cx: &mut TestAppContext) {
        // The HTTP client completes on its own thread, and this test deliberately waits for it.
        cx.executor().allow_parking();
        let server = MockServer::start();
        let health = server.mock(|when, then| {
            // The index health endpoint shares this path; the fast tick has no `level` parameter.
            when.method(GET)
                .path("/_cluster/health")
                .query_param_missing("level");
            then.status(200).body(
                r#"{"status":"green","number_of_nodes":1,"number_of_data_nodes":1,
                    "active_primary_shards":1,"active_shards":1,"unassigned_shards":0,
                    "number_of_pending_tasks":0,"active_shards_percent_as_number":100.0}"#,
            );
        });
        let nodes = server.mock(|when, then| {
            when.method(GET)
                .path("/_nodes/stats/os,jvm,fs,indices,thread_pool");
            then.status(200)
                .body(r#"{"nodes":{"n1":{"name":"node-1","roles":["data"]}}}"#);
        });
        let http = Arc::new(Client::new(es_client::Config::new(server.base_url())).unwrap());
        let (window, console) = console_window(cx);
        cx.update(|cx| console.update(cx, |this, _| this.http = Some(http)));

        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
            window.click("rail-monitoring", cx);
            window.render_frame(cx);
        })
        .unwrap();
        wait_for_sampling(cx, &console, || health.calls() >= 1 && nodes.calls() >= 1);
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                window.find("monitoring-health-status").label(),
                Some("Green"),
                "the first sample reaches the band"
            );
            assert_eq!(
                window.find("monitoring-updated").label(),
                Some("Updated just now")
            );
        })
        .unwrap();

        cx.update_window(window, |_, window, cx| {
            window.click("monitoring-pause", cx);
            window.render_frame(cx);
            assert!(
                window
                    .find("monitoring-updated")
                    .label()
                    .unwrap_or_default()
                    .starts_with("Paused"),
                "pausing leaves the last sample visible and stops the clock"
            );
        })
        .unwrap();
        let paused = (health.calls(), nodes.calls());
        cx.executor().advance_clock(Duration::from_secs(20));
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(100));
        cx.run_until_parked();
        assert_eq!(
            (health.calls(), nodes.calls()),
            paused,
            "a paused page sends nothing"
        );

        cx.update_window(window, |_, window, cx| {
            window.click("monitoring-pause", cx);
            window.render_frame(cx);
        })
        .unwrap();
        wait_for_sampling(cx, &console, || health.calls() > paused.0);
        let resumed = (health.calls(), nodes.calls());
        assert!(resumed.1 > paused.1, "resuming samples both endpoints");

        let mut visual = VisualTestContext::from_window(window, cx);
        visual.deactivate_window();
        visual.simulate_visibility_change(WindowVisibility::Hidden);
        cx.executor().advance_clock(Duration::from_secs(10));
        cx.run_until_parked();
        wait_for_sampling(cx, &console, || health.calls() > resumed.0);
        let minimized = (health.calls(), nodes.calls());
        assert!(
            minimized.1 > resumed.1,
            "a minimized dashboard keeps sampling into the local history"
        );

        cx.update_window(window, |_, window, cx| {
            window.click("rail-console", cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.executor().advance_clock(Duration::from_secs(20));
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(100));
        cx.run_until_parked();
        assert_eq!(
            (health.calls(), nodes.calls()),
            minimized,
            "a closed page sends nothing"
        );

        cx.update_window(window, |_, window, cx| {
            window.click("rail-monitoring", cx);
            window.render_frame(cx);
        })
        .unwrap();
        wait_for_sampling(cx, &console, || health.calls() > minimized.0);
        assert!(nodes.calls() > minimized.1);
    }

    /// A forbidden endpoint is not retried every tick, while the other endpoint keeps working.
    /// Retry is the explicit way back and requests it once more.
    #[gpui_kit::test]
    fn a_forbidden_monitoring_endpoint_waits_for_retry(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let server = MockServer::start();
        let health = server.mock(|when, then| {
            // The index health endpoint shares this path; the fast tick has no `level` parameter.
            when.method(GET)
                .path("/_cluster/health")
                .query_param_missing("level");
            then.status(403).body(r#"{"error":"no cluster monitor"}"#);
        });
        let nodes = server.mock(|when, then| {
            when.method(GET)
                .path("/_nodes/stats/os,jvm,fs,indices,thread_pool");
            then.status(200)
                .body(r#"{"nodes":{"n1":{"name":"node-1","roles":["data"]}}}"#);
        });
        let http = Arc::new(Client::new(es_client::Config::new(server.base_url())).unwrap());
        let (window, console) = console_window(cx);
        cx.update(|cx| console.update(cx, |this, _| this.http = Some(http)));

        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
            window.click("rail-monitoring", cx);
            window.render_frame(cx);
        })
        .unwrap();
        wait_for_sampling(cx, &console, || health.calls() >= 1 && nodes.calls() >= 1);
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let issue = window
                .find("monitoring-issues")
                .label()
                .unwrap_or_default()
                .to_string();
            assert!(issue.contains("cluster monitor privilege"), "{issue}");
            assert!(window.try_find("monitoring-retry").is_some());
        })
        .unwrap();

        cx.executor().advance_clock(Duration::from_secs(6));
        wait_for_sampling(cx, &console, || nodes.calls() >= 2);
        assert_eq!(
            health.calls(),
            1,
            "a forbidden endpoint is not polled on every tick"
        );

        cx.update_window(window, |_, window, cx| {
            window.click("monitoring-retry", cx);
            window.render_frame(cx);
        })
        .unwrap();
        wait_for_sampling(cx, &console, || health.calls() >= 2);
    }

    /// The index endpoints are polled on their own slower rhythm: the first tick fetches them
    /// with the fast endpoints, then they wait six fast ticks.
    #[gpui_kit::test]
    fn monitoring_polls_indices_on_the_slow_tick(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let server = MockServer::start();
        let health = server.mock(|when, then| {
            // The index health endpoint shares this path; the fast tick has no `level` parameter.
            when.method(GET)
                .path("/_cluster/health")
                .query_param_missing("level");
            then.status(200).body(
                r#"{"status":"green","number_of_nodes":1,"number_of_data_nodes":1,
                    "active_primary_shards":1,"active_shards":1,"unassigned_shards":0,
                    "number_of_pending_tasks":0,"active_shards_percent_as_number":100.0}"#,
            );
        });
        let nodes = server.mock(|when, then| {
            when.method(GET)
                .path("/_nodes/stats/os,jvm,fs,indices,thread_pool");
            then.status(200)
                .body(r#"{"nodes":{"n1":{"name":"node-1","roles":["data"]}}}"#);
        });
        let stats = server.mock(|when, then| {
            when.method(GET)
                .path("/_stats/docs,store,indexing,search,merge,refresh,flush,segments");
            then.status(200).body(
                r#"{"indices":{"logs":{"total":{"docs":{"count":10},
                    "store":{"size_in_bytes":2048}}}}}"#,
            );
        });
        let index_health = server.mock(|when, then| {
            when.method(GET)
                .path("/_cluster/health")
                .query_param("level", "indices")
                .query_param("filter_path", "indices");
            then.status(200).body(
                r#"{"indices":{"logs":{"status":"green","number_of_shards":1,"number_of_replicas":0}}}"#,
            );
        });
        let http = Arc::new(Client::new(es_client::Config::new(server.base_url())).unwrap());
        let (window, console) = console_window(cx);
        cx.update(|cx| console.update(cx, |this, _| this.http = Some(http)));

        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
            window.click("rail-monitoring", cx);
            window.render_frame(cx);
        })
        .unwrap();
        wait_for_sampling(cx, &console, || {
            health.calls() >= 1
                && nodes.calls() >= 1
                && stats.calls() >= 1
                && index_health.calls() >= 1
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                window.find("monitoring-indices-count").label(),
                Some("1 index")
            );
            assert!(
                window.try_find_by_label("Indices").is_some(),
                "the index table is on screen"
            );
        })
        .unwrap();

        let first = (stats.calls(), index_health.calls());
        let fast_before = nodes.calls();
        // The next slow tick is the sixth fast tick, so step the clock one fast interval at a time
        // and let each tick complete before moving on.
        for tick in 1..=6 {
            cx.executor().advance_clock(Duration::from_secs(5));
            wait_for_sampling(cx, &console, || nodes.calls() >= fast_before + tick);
            if tick < 6 {
                assert_eq!(
                    (stats.calls(), index_health.calls()),
                    first,
                    "the slow endpoints wait for their own tick"
                );
            }
        }
        wait_for_sampling(cx, &console, || {
            stats.calls() > first.0 && index_health.calls() > first.1
        });
    }

    #[gpui_kit::test]
    fn a_confirmed_request_is_rechecked_against_the_current_state(cx: &mut TestAppContext) {
        let (_window, console) = console_window(cx);
        let write = Request {
            method: "DELETE".into(),
            path: "/i".into(),
            body: None,
        };
        let read = Request {
            method: "GET".into(),
            path: "/_search".into(),
            body: None,
        };
        console.update(cx, |this, cx| {
            this.active = "a".into();
            let generation = this.generation;
            assert!(this.confirm_blocked(generation, "a", &read).is_none());
            assert!(
                this.confirm_blocked(generation.wrapping_sub(1), "a", &read)
                    .is_some()
            );
            assert!(this.confirm_blocked(generation, "b", &read).is_some());

            this.readonly = true;
            assert!(this.confirm_blocked(generation, "a", &write).is_some());
            assert!(this.confirm_blocked(generation, "a", &read).is_none());

            this.page = Page::Monitoring;
            assert!(this.confirm_blocked(generation, "a", &read).is_some());
            this.page = Page::Console;

            let before = this.generation;
            this.disconnect(cx);
            assert_eq!(
                this.generation,
                before.wrapping_add(1),
                "a dropped connection invalidates an open dialog"
            );
            assert!(this.confirm_blocked(generation, "a", &read).is_some());
        });
    }

    /// The console's metadata loop is only useful while the Console page is visible; it must not
    /// keep asking the cluster for the tree behind the Monitoring page.
    #[gpui_kit::test]
    fn a_hidden_console_page_stops_its_metadata_polling(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let server = MockServer::start();
        let cat = server.mock(|when, then| {
            when.method(GET).path("/_cat/indices");
            then.status(200).body("[]");
        });
        server.mock(|when, then| {
            when.method(GET).path("/_alias");
            then.status(200).body("{}");
        });
        let client = Arc::new(Client::new(es_client::Config::new(server.base_url())).unwrap());
        let done = Connected {
            client,
            version: [8, 19, 0],
            meta: es_client::ClusterMeta::default(),
            name: "polling".into(),
            identity: es_client::Identity::default(),
        };
        let (window, console) = console_window(cx);
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
        })
        .unwrap();
        cx.update(|cx| console.update(cx, |this, cx| this.connected(&done, cx)));
        cx.update(|cx| {
            assert!(
                console.read(cx).refresh.is_some(),
                "the metadata loop started"
            )
        });
        wait_for(cx, || cat.calls() >= 1);

        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.click("rail-monitoring", cx);
            window.render_frame(cx);
        })
        .unwrap();
        let seen = cat.calls();
        cx.executor().advance_clock(Duration::from_secs(10));
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(100));
        cx.run_until_parked();
        assert_eq!(
            cat.calls(),
            seen,
            "the hidden Console page does not poll the cluster tree"
        );
    }

    /// A closed console tab must not leave its response behind: `Pane` holds the whole body, and
    /// the tab count is unbounded over a long session.
    #[gpui_kit::test]
    fn closing_a_console_tab_drops_its_response_pane(cx: &mut TestAppContext) {
        let (_window, console) = three_tabs(cx, "Default");
        console.update(cx, |this, _| {
            this.panes.insert(
                "logs".into(),
                Pane {
                    run: Run::Idle,
                    hits: None,
                    parsed: None,
                    hidden: HashSet::new(),
                    sort: None,
                    detail: None,
                    profile: None,
                    scores: None,
                    aggs: None,
                    full_body: Some("x".repeat(1024)),
                    view: View::Json,
                    shown: String::new(),
                },
            );
        });
        console.update(cx, |this, cx| {
            let ix = this.tabs.iter().position(|t| t == "logs").unwrap();
            this.close_tab(ix, cx);
        });
        console.read_with(cx, |this, _| {
            assert!(
                !this.panes.contains_key("logs"),
                "the closed tab's response is gone"
            );
        });
    }

    /// A search response with a `profile`; the numbers are made up.
    const PROFILED: &str = r#"{"took": 4, "hits": {"total": {"value": 0, "relation": "eq"},
        "hits": []}, "profile": {"shards": [{"id": "[n][logs][0]", "searches": [{"query": [
        {"type": "TermQuery", "description": "a:b", "time_in_nanos": 900}],
        "rewrite_time": 10, "collector": []}], "aggregations": []}]}}"#;

    /// Types `text` into the editor with the caret at its start, as the tests above place it.
    fn place_request(
        cx: &mut TestAppContext,
        window: gpui_kit::AnyWindowHandle,
        console: &Entity<Console>,
        text: &'static str,
    ) {
        let editor = cx.update(|cx| console.read(cx).editor.clone());
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            editor.update(cx, |state, cx| {
                state.set_value(text, window, cx);
                state.set_selected_range(0..0, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        for _ in 0..2 {
            cx.update_window(window, |_, window, cx| window.render_frame(cx))
                .unwrap();
        }
    }

    /// The Profile switch changes what Run sends and nothing else: the flag is in the request on
    /// the wire, the editor keeps the user's text, a request that is not a search goes out as
    /// written, and with the switch off a search is not profiled. The timings open on their own
    /// only when the switch asked for them.
    #[gpui_kit::test]
    fn the_profile_switch_profiles_searches_without_touching_the_editor(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let server = MockServer::start();
        let profiled = server.mock(|when, then| {
            when.method(POST)
                .path("/logs/_search")
                .body_includes("\"profile\": true");
            then.status(200).body(PROFILED);
        });
        let plain = server.mock(|when, then| {
            when.method(POST)
                .path("/logs/_search")
                .body_excludes("profile");
            then.status(200).body(PROFILED);
        });
        let cat = server.mock(|when, then| {
            when.method(GET)
                .path("/_cat/indices")
                .body_excludes("profile");
            then.status(200).body("[]");
        });
        let (window, console) = console_window(cx);
        let http = Arc::new(Client::new(es_client::Config::new(server.base_url())).unwrap());
        cx.update(|cx| console.update(cx, |this, _| this.http = Some(http)));
        let search = "POST logs/_search\n{\n  \"query\": {\n    \"match_all\": {}\n  }\n}\n";
        place_request(cx, window, &console, search);
        let click = |cx: &mut TestAppContext, id: &'static str| {
            cx.update_window(window, |_, window, cx| {
                window.click(id, cx);
                window.render_frame(cx);
            })
            .unwrap();
        };
        let view_after = |cx: &mut TestAppContext, want: usize| {
            wait_for(cx, || {
                profiled.calls() + plain.calls() + cat.calls() >= want
            });
            // The answer lands on the UI thread after the mock counted the request.
            for _ in 0..500 {
                cx.run_until_parked();
                if cx.update(|cx| matches!(console.read(cx).run, Run::Done { .. })) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            cx.update(|cx| {
                let this = console.read(cx);
                (this.view, this.profile.is_some())
            })
        };

        // Off: the request goes out as written, and the timings in a response are still offered.
        click(cx, "send-row");
        // The request leaves on the client's runtime, so wait for it before counting.
        wait_for(cx, || plain.calls() >= 1);
        assert_eq!(
            plain.calls(),
            1,
            "a search is not profiled with the switch off"
        );
        let (view, has_profile) = view_after(cx, 1);
        assert!(
            has_profile,
            "a response with timings offers the Profile view"
        );
        assert_ne!(view, View::Profile, "but it does not take over unasked");

        // On: the flag is added to what is sent, and the timings open.
        click(cx, "profile");
        cx.update(|cx| assert!(console.read(cx).profiling));
        click(cx, "send-row");
        wait_for(cx, || profiled.calls() + plain.calls() >= 2);
        assert_eq!(profiled.calls(), 1, "the sent search carries profile: true");
        let (view, has_profile) = view_after(cx, 2);
        assert!(has_profile);
        assert_eq!(
            view,
            View::Profile,
            "the answer to a profiled run opens on the timings"
        );
        cx.update(|cx| {
            let this = console.read(cx);
            assert_eq!(
                this.editor.read(cx).value().to_string(),
                search,
                "the text is untouched"
            );
        });

        // The row is drawn and its name carries the numbers the heat bar stands for.
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window
                    .try_find_by_label("TermQuery a:b, self 900 ns, total 900 ns, 100%")
                    .is_some(),
                "the profile tree shows the node with its timings in its name"
            );
        })
        .unwrap();

        // On, but not a search: nothing to time, so it is sent as written.
        place_request(cx, window, &console, "GET _cat/indices\n");
        click(cx, "send-row");
        wait_for(cx, || cat.calls() == 1);
    }

    /// A body that is not a JSON object cannot take the flag; with the switch on, Run says so
    /// instead of sending something other than what the user wrote.
    #[gpui_kit::test]
    fn the_profile_switch_does_not_send_a_body_it_cannot_add_the_flag_to(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let server = MockServer::start();
        let any = server.mock(|when, then| {
            when.any_request();
            then.status(200).body("{}");
        });
        let (window, console) = console_window(cx);
        let http = Arc::new(Client::new(es_client::Config::new(server.base_url())).unwrap());
        cx.update(|cx| {
            console.update(cx, |this, _| {
                this.http = Some(http);
                this.profiling = true;
            })
        });
        place_request(cx, window, &console, "POST logs/_search\n{\"query\": ");
        cx.update_window(window, |_, window, cx| {
            window.click("send-row", cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(100));
        cx.run_until_parked();
        assert_eq!(any.calls(), 0, "nothing is sent");
        cx.update(|cx| assert!(matches!(console.read(cx).run, Run::Idle)));
    }

    /// The Explain switch adds `explain: true` to what Run sends for a search, leaves the editor
    /// alone, and the explanation arrives inside the hit the detail panel shows.
    #[gpui_kit::test]
    fn the_explain_switch_asks_for_score_explanations(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let server = MockServer::start();
        let scored = server.mock(|when, then| {
            when.method(POST)
                .path("/logs/_search")
                .body_includes("\"explain\": true");
            then.status(200).body(
                r#"{"hits": {"total": {"value": 1}, "hits": [{"_index": "logs", "_id": "1",
                    "_score": 1.0, "_source": {"a": 1},
                    "_explanation": {"value": 3.0, "description": "sum of:", "details": [
                        {"value": 2.25, "description": "weight(a:1) [PerFieldSimilarity], result of:",
                         "details": []},
                        {"value": 0.75, "description": "weight(b:2) [PerFieldSimilarity], result of:",
                         "details": []}]}}]}}"#,
            );
        });
        let plain = server.mock(|when, then| {
            when.method(POST)
                .path("/logs/_search")
                .body_excludes("explain");
            then.status(200).body("{}");
        });
        let (window, console) = console_window(cx);
        let http = Arc::new(Client::new(es_client::Config::new(server.base_url())).unwrap());
        cx.update(|cx| console.update(cx, |this, _| this.http = Some(http)));
        let text = "POST logs/_search\n{\n  \"query\": {\"match_all\": {}}\n}\n";
        place_request(cx, window, &console, text);
        let click = |cx: &mut TestAppContext, id: &'static str| {
            cx.update_window(window, |_, window, cx| {
                window.click(id, cx);
                window.render_frame(cx);
            })
            .unwrap();
        };
        click(cx, "send-row");
        wait_for(cx, || plain.calls() == 1);
        assert_eq!(scored.calls(), 0, "off: sent as written");

        click(cx, "explain");
        cx.update(|cx| assert!(console.read(cx).scoring));
        for _ in 0..500 {
            cx.run_until_parked();
            if cx.update(|cx| matches!(console.read(cx).run, Run::Done { .. })) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        click(cx, "send-row");
        wait_for(cx, || scored.calls() == 1);
        for _ in 0..500 {
            cx.run_until_parked();
            let has = cx.update(|cx| console.read(cx).parsed.is_some());
            if has {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        cx.update(|cx| {
            let this = console.read(cx);
            assert_eq!(this.editor.read(cx).value().to_string(), text);
            let hits = this.parsed.as_ref().expect("the hits are parsed");
            assert!(hits.docs[0].contains("_explanation"));
            assert_eq!(this.view, View::Scores, "the answer opens on the scores");
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("score-explanation").is_some());
            assert!(window.try_find(("score-hit", 0usize)).is_some());
            // The tree is open to the parts, each named and with its share of the sum.
            assert!(
                window
                    .try_find_by_label("weight(a:1), 2.25, 75% of its parent")
                    .is_some(),
                "the strongest clause is a row with its share"
            );
            assert!(
                window
                    .try_find_by_label("weight(b:2), 0.75, 25% of its parent")
                    .is_some()
            );
        })
        .unwrap();

        // Opening the row draws the explanation as its own list under the document.
        cx.update(|cx| console.update(cx, |this, _| this.view = View::Table));
        cx.update(|cx| {
            let table = console.read(cx).hits.clone().expect("the table is built");
            table.update(cx, |_, cx| cx.emit(TableEvent::SelectRow(0)));
        });
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("result-explanation").is_some(),
                "the explanation panel is drawn"
            );
        })
        .unwrap();
    }

    /// A search with aggregations and no hits opens on the Aggregations tab: metrics as figures,
    /// a bucket aggregation as a card with a chart and a row per bucket, and a bucket with
    /// sub-aggregations opens them below the list.
    #[gpui_kit::test]
    fn aggregations_open_as_charts(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let server = MockServer::start();
        let search = server.mock(|when, then| {
            when.method(POST).path("/logs/_search");
            then.status(200).body(
                r#"{"hits": {"total": {"value": 15}, "hits": []},
                    "aggregations": {
                      "avg_price": {"value": 12.5},
                      "by_tag": {"doc_count_error_upper_bound": 0, "sum_other_doc_count": 0,
                        "buckets": [
                          {"key": "a", "doc_count": 10,
                           "by_day": {"buckets": [
                             {"key_as_string": "2024-01-01", "key": 1704067200000,
                              "doc_count": 4}]}},
                          {"key": "b", "doc_count": 5}]}}}"#,
            );
        });
        let (window, console) = console_window(cx);
        let http = Arc::new(Client::new(es_client::Config::new(server.base_url())).unwrap());
        cx.update(|cx| console.update(cx, |this, _| this.http = Some(http)));
        place_request(
            cx,
            window,
            &console,
            "POST logs/_search\n{\n  \"size\": 0\n}\n",
        );
        cx.update_window(window, |_, window, cx| {
            window.click("send-row", cx);
            window.render_frame(cx);
        })
        .unwrap();
        wait_for(cx, || search.calls() == 1);
        for _ in 0..500 {
            cx.run_until_parked();
            if cx.update(|cx| console.read(cx).aggs.is_some()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        cx.update(|cx| {
            assert_eq!(
                console.read(cx).view,
                View::Aggs,
                "no hits: the charts come first"
            );
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("aggs-view").is_some());
            assert!(
                window.try_find("agg-figure-avg_price").is_some(),
                "a metric is a figure"
            );
            assert!(
                window.try_find("agg-card-by_tag").is_some(),
                "buckets are a card"
            );
            assert!(window.try_find("agg-chart-by_tag").is_some());
            assert!(
                window.try_find("agg-row-by_tag-1").is_some(),
                "a row per bucket"
            );
            assert!(
                window.try_find("agg-inside-by_tag").is_none(),
                "nothing is open yet"
            );
            window.click("agg-row-by_tag-0", cx);
            window.render_frame(cx);
            assert!(
                window.try_find("agg-card-by_tag/0/by_day").is_some(),
                "the bucket's own aggregation opens below the list"
            );
        })
        .unwrap();

        // Every shape draws, for a ranking and for a time series alike.
        let view = cx.update(|cx| console.read(cx).aggs.clone().expect("the charts"));
        for shape in ["Pie chart", "Line chart", "Bar chart"] {
            for path in ["by_tag", "by_tag/0/by_day"] {
                cx.update(|cx| view.update(cx, |v, cx| v.pick_shape(path, shape, cx)));
                cx.update_window(window, |_, window, cx| {
                    window.render_frame(cx);
                    assert!(
                        window.try_find(format!("agg-chart-{path}")).is_some(),
                        "{shape} of {path}"
                    );
                })
                .unwrap();
            }
        }
    }

    /// Run and Stop take turns in one slot; the buttons after it must not move when they swap.
    #[gpui_kit::test]
    fn the_toolbar_does_not_shift_when_run_becomes_stop(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        let http = Arc::new(Client::new(es_client::Config::new("http://127.0.0.1:1")).unwrap());
        cx.update(|cx| console.update(cx, |this, _| this.http = Some(http)));
        place_request(cx, window, &console, "GET _cluster/health\n");
        let spot = |cx: &mut TestAppContext| {
            cx.update_window(window, |_, window, cx| {
                window.render_frame(cx);
                let at = |id: &'static str| {
                    let b = window.try_find(id).expect(id).bounds();
                    (b.origin.x.as_f32(), b.size.width.as_f32())
                };
                (at("send-row"), at("format"), at("explain"))
            })
            .unwrap()
        };
        let idle = spot(cx);
        cx.update(|cx| console.update(cx, |this, _| this.run = Run::Sending));
        let sending = spot(cx);
        assert_eq!(
            idle.0.1, sending.0.1,
            "Run and Stop are as wide as each other"
        );
        assert_eq!(idle.1, sending.1, "Format stays where it was");
        assert_eq!(idle.2, sending.2, "so does Explain");
    }

    /// Profile and Explain are at the right end of the request row, apart from Run and Format,
    /// and each is there once.
    #[gpui_kit::test]
    fn the_mode_switches_are_at_the_right_end_of_the_toolbar(cx: &mut TestAppContext) {
        let (window, console) = console_window(cx);
        let http = Arc::new(Client::new(es_client::Config::new("http://127.0.0.1:1")).unwrap());
        cx.update(|cx| console.update(cx, |this, _| this.http = Some(http)));
        place_request(cx, window, &console, "GET _cluster/health\n");
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let x = |id: &'static str| window.try_find(id).expect(id).bounds();
            let (run, format) = (x("send-row"), x("format"));
            let (profile, explain) = (x("profile"), x("explain"));
            assert!(profile.origin.x > format.right() + px(100.), "{profile:?}");
            assert!(explain.origin.x > profile.origin.x);
            assert!(window.try_find("profile-active").is_none());
            assert!(window.try_find("explain-active").is_none());
            assert!(format.origin.x > run.origin.x);
        })
        .unwrap();
    }

    /// Runs the test app until `done` holds, allowing a real HTTP response to arrive from the
    /// client's runtime.
    fn wait_for(cx: &mut TestAppContext, mut done: impl FnMut() -> bool) {
        for _ in 0..500 {
            cx.run_until_parked();
            if done() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the monitoring request did not arrive");
    }

    /// Waits until `done` holds and the dashboard has finished the tick that made it true.
    ///
    /// The mock server counts a request when it arrives. The page applies the response, and arms
    /// the timer for its next tick, later than that. A test that acts on the count alone races
    /// both: asserting at once reads the page before the response is applied, and advancing the
    /// clock before the timer exists is lost, so the next tick never comes.
    fn wait_for_sampling(
        cx: &mut TestAppContext,
        console: &Entity<Console>,
        done: impl FnMut() -> bool,
    ) {
        wait_for(cx, done);
        for _ in 0..500 {
            cx.run_until_parked();
            let sampling = cx.update(|cx| console.read(cx).monitoring.read(cx).is_sampling());
            if !sampling {
                // One more pass lets the polling task reach its timer.
                cx.run_until_parked();
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the dashboard never finished its tick");
    }
}
