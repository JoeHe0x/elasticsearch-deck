//! The command palette: one searchable list over the commands, the open tabs, the indices and
//! aliases, and the saved connections.
//!
//! The list is plain data ([`groups`]) so what is offered, in which order and when it is disabled
//! can be tested without a window. [`command_groups`] turns it into the kit's `Command` entries, and
//! [`pick_at`] maps the coordinates the kit reports on confirm back to what was picked.
//!
//! Rows are routed by coordinates, not by `Action`: the palette lives in a dialog, which is drawn
//! by the window's `Root` and not inside the console, so an action dispatched from it would never
//! reach the console's handlers.

use gpui_kit::assets::IconName;
use gpui_kit::component::command::{CommandGroup, CommandItem};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Icon, IndexPath, Sizable as _};
use gpui_kit::{ParentElement as _, Styled as _, div};
use rust_i18n::t;

use crate::console;
use crate::navigation::Page;

/// What a command row does. One variant per console command the palette offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cmd {
    Send,
    Cancel,
    Format,
    NewConsole,
    CloseTab,
    ReopenTab,
    History,
    ToggleTree,
    ToggleReadonly,
    Settings,
    Shortcuts,
}

impl Cmd {
    /// The command acts on the console: its tabs, tree or request editor. Choosing one from
    /// another page has to bring the console back first.
    pub fn needs_console(self) -> bool {
        match self {
            Self::Send
            | Self::Cancel
            | Self::Format
            | Self::NewConsole
            | Self::CloseTab
            | Self::ReopenTab
            | Self::ToggleTree => true,
            Self::History | Self::ToggleReadonly | Self::Settings | Self::Shortcuts => false,
        }
    }
}

/// What a confirmed row stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pick {
    Command(Cmd),
    /// The tab at this position in the tab strip.
    Tab(usize),
    /// An index or alias, opened in a Data Browser.
    Target(String),
    /// A saved connection, by name.
    Connection(String),
}

impl Pick {
    /// Whether showing the result needs the console page.
    pub fn needs_console(&self) -> bool {
        match self {
            Self::Command(cmd) => cmd.needs_console(),
            Self::Tab(_) | Self::Target(_) => true,
            Self::Connection(_) => false,
        }
    }
}

/// One row of the palette.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub label: String,
    pub icon: IconName,
    /// The key chord the command already has, shown as key caps; only command rows carry one.
    pub keys: Option<&'static str>,
    /// Extra search terms besides the label.
    pub keywords: Vec<&'static str>,
    pub pick: Pick,
    pub disabled: bool,
    /// The row names what is in use now: the shown tab, the open connection.
    pub current: bool,
}

impl Row {
    fn new(label: impl Into<String>, icon: IconName, pick: Pick) -> Self {
        Self {
            label: label.into(),
            icon,
            keys: None,
            keywords: Vec::new(),
            pick,
            disabled: false,
            current: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    pub title: String,
    pub rows: Vec<Row>,
}

/// What the palette is built from: a snapshot of the console, taken when it opens.
#[derive(Debug)]
pub struct Inputs {
    pub connected: bool,
    pub readonly: bool,
    /// The page the palette was opened over. Commands that only work in the console are left out
    /// on every other page instead of being offered and then acting on something hidden.
    pub page: Page,
    /// The request editor is the visible document: the console page, not a Data Browser tab.
    pub editor: bool,
    pub tabs: Vec<String>,
    /// A tab was closed since the connection was opened and can be brought back.
    pub can_reopen: bool,
    pub active_tab: String,
    /// Index and alias names, `true` for an alias.
    pub targets: Vec<(String, bool)>,
    pub connections: Vec<String>,
    /// The open connection, if any.
    pub connection: Option<String>,
}

impl Default for Inputs {
    fn default() -> Self {
        Self {
            connected: false,
            readonly: false,
            page: Page::Console,
            editor: true,
            tabs: Vec::new(),
            can_reopen: false,
            active_tab: String::new(),
            targets: Vec::new(),
            connections: Vec::new(),
            connection: None,
        }
    }
}

/// The groups in display order; a group with no rows is left out, so the coordinates the kit
/// reports are positions in this list and nothing else.
pub fn groups(inputs: &Inputs) -> Vec<Group> {
    let live = inputs.connected;
    let mut commands: Vec<(Row, Option<&'static str>, bool)> = Vec::new();
    // Request commands need the editor in front of the user. The console page can be showing a
    // Data Browser, where they have no document to act on; every other page hides the console
    // entirely.
    if inputs.editor {
        commands.extend([
            (
                Row::new(
                    t!("app.palette.send"),
                    IconName::Play,
                    Pick::Command(Cmd::Send),
                ),
                Some(console::SEND_KEY),
                !live,
            ),
            (
                Row::new(
                    t!("app.palette.cancel"),
                    IconName::X,
                    Pick::Command(Cmd::Cancel),
                ),
                None,
                !live,
            ),
            (
                Row::new(
                    t!("app.palette.format"),
                    IconName::TextAlignStart,
                    Pick::Command(Cmd::Format),
                ),
                Some(console::FORMAT_KEY),
                !live,
            ),
        ]);
    }
    // The tab strip and tree only exist on the console page.
    if inputs.page == Page::Console {
        commands.extend([
            (
                Row::new(
                    t!("app.menu.new_console"),
                    IconName::Plus,
                    Pick::Command(Cmd::NewConsole),
                ),
                Some(console::NEW_CONSOLE_KEY),
                !live,
            ),
            (
                Row::new(
                    t!("app.menu.close_tab"),
                    IconName::Close,
                    Pick::Command(Cmd::CloseTab),
                ),
                Some(console::CLOSE_TAB_KEY),
                // The last tab stays, so with one there is nothing to close.
                !live || inputs.tabs.len() < 2,
            ),
            (
                Row::new(
                    t!("app.menu.reopen_closed_tab"),
                    IconName::Undo2,
                    Pick::Command(Cmd::ReopenTab),
                ),
                Some(console::REOPEN_TAB_KEY),
                !live || !inputs.can_reopen,
            ),
        ]);
    }
    commands.push((
        Row::new(
            t!("app.palette.history"),
            IconName::Clock,
            Pick::Command(Cmd::History),
        ),
        None,
        !live,
    ));
    if inputs.page == Page::Console {
        commands.push((
            Row::new(
                t!("app.menu.toggle_tree"),
                IconName::PanelLeft,
                Pick::Command(Cmd::ToggleTree),
            ),
            None,
            !live,
        ));
    }
    commands.extend([
        (
            // Named for what it will do, like the toolbar button's tooltip.
            if inputs.readonly {
                Row::new(
                    t!("app.palette.readonly_off"),
                    IconName::LockOpen,
                    Pick::Command(Cmd::ToggleReadonly),
                )
            } else {
                Row::new(
                    t!("app.palette.readonly_on"),
                    IconName::Lock,
                    Pick::Command(Cmd::ToggleReadonly),
                )
            },
            None,
            false,
        ),
        (
            Row::new(
                t!("app.menu.settings"),
                IconName::Settings,
                Pick::Command(Cmd::Settings),
            ),
            Some(console::SETTINGS_KEY),
            false,
        ),
        (
            Row::new(
                t!("app.palette.shortcuts"),
                IconName::Keyboard,
                Pick::Command(Cmd::Shortcuts),
            ),
            None,
            false,
        ),
    ]);
    let commands: Vec<Row> = commands
        .into_iter()
        .map(|(mut row, keys, disabled)| {
            row.keys = keys;
            row.disabled = disabled;
            row
        })
        .collect();

    let tabs = inputs
        .tabs
        .iter()
        .enumerate()
        .map(|(ix, name)| {
            let mut row = Row::new(name.clone(), IconName::SquareTerminal, Pick::Tab(ix));
            row.current = *name == inputs.active_tab;
            row
        })
        .collect();

    let targets = inputs
        .targets
        .iter()
        .map(|(name, alias)| {
            let icon = if *alias {
                IconName::Link2
            } else {
                IconName::Table2
            };
            Row::new(name.clone(), icon, Pick::Target(name.clone()))
        })
        .collect();

    let connections = inputs
        .connections
        .iter()
        .map(|name| {
            let mut row = Row::new(
                name.clone(),
                IconName::Database,
                Pick::Connection(name.clone()),
            );
            row.current = inputs.connection.as_deref() == Some(name.as_str());
            row
        })
        .collect();

    [
        Group {
            title: t!("app.palette.commands").to_string(),
            rows: commands,
        },
        Group {
            title: t!("app.palette.tabs").to_string(),
            rows: tabs,
        },
        Group {
            title: t!("app.palette.indices_aliases").to_string(),
            rows: targets,
        },
        Group {
            title: t!("app.palette.connections").to_string(),
            rows: connections,
        },
    ]
    .into_iter()
    .filter(|g| !g.rows.is_empty())
    .collect()
}

/// What the kit's `on_confirm` coordinates stand for. The kit numbers explicit groups by their
/// position and the row by its position in the group, which is how [`command_groups`] lays them out.
pub fn pick_at(groups: &[Group], ix: IndexPath) -> Option<&Pick> {
    let row = groups.get(ix.section)?.rows.get(ix.row)?;
    (!row.disabled).then_some(&row.pick)
}

/// The kit's groups, in the order of `groups`.
///
/// Command rows draw their key caps through a custom child, which the kit re-measures on every
/// render; that is fine for ten rows. The rows of tabs, targets and connections stay plain so a
/// cluster with thousands of indices keeps the kit's cached row sizes (not measured against a
/// large cluster yet).
pub fn command_groups(groups: &[Group]) -> Vec<CommandGroup> {
    groups
        .iter()
        .map(|group| {
            CommandGroup::new()
                .label(group.title.clone())
                .items(group.rows.iter().map(item))
        })
        .collect()
}

fn item(row: &Row) -> CommandItem {
    let mut item = CommandItem::new()
        .label(row.label.clone())
        .icon(row.icon)
        .keywords(row.keywords.iter().copied())
        .checked(row.current)
        .disabled(row.disabled);
    if let Some(keys) = row.keys {
        let (icon, label) = (row.icon, row.label.clone());
        item = item.child(move |_, cx| {
            let muted = cx.theme().muted_foreground;
            div()
                .flex()
                .items_center()
                .gap_2()
                .w_full()
                .child(Icon::new(icon).small().text_color(muted))
                .child(div().flex_1().truncate().child(label.clone()))
                .child(div().flex().gap_1().children(console::key_caps(keys)))
        });
    }
    item
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connected() -> Inputs {
        Inputs {
            connected: true,
            tabs: vec!["Default".into(), "Console 1".into()],
            active_tab: "Console 1".into(),
            targets: vec![("logs".into(), false), ("logs-current".into(), true)],
            connections: vec!["dev".into(), "prod".into()],
            connection: Some("dev".into()),
            ..Inputs::default()
        }
    }

    fn find<'a>(groups: &'a [Group], pick: &Pick) -> &'a Row {
        try_find(groups, pick).unwrap()
    }

    fn try_find<'a>(groups: &'a [Group], pick: &Pick) -> Option<&'a Row> {
        groups
            .iter()
            .flat_map(|g| &g.rows)
            .find(|r| &r.pick == pick)
    }

    #[test]
    fn a_connected_console_offers_every_group_in_order() {
        let g = groups(&connected());
        let titles: Vec<_> = g.iter().map(|g| g.title.clone()).collect();
        assert_eq!(
            titles,
            ["Commands", "Tabs", "Indices and aliases", "Connections"]
        );
        assert!(find(&g, &Pick::Command(Cmd::Send)).keys.is_some());
        assert!(!find(&g, &Pick::Command(Cmd::Send)).disabled);
        // The shown tab and the open connection say so; nothing else does.
        assert!(find(&g, &Pick::Tab(1)).current && !find(&g, &Pick::Tab(0)).current);
        assert!(find(&g, &Pick::Connection("dev".into())).current);
        assert!(!find(&g, &Pick::Connection("prod".into())).current);
        // Aliases and indices are told apart by their icon.
        assert_ne!(
            find(&g, &Pick::Target("logs".into())).icon,
            find(&g, &Pick::Target("logs-current".into())).icon
        );
    }

    #[test]
    fn without_a_connection_only_what_needs_none_is_enabled() {
        let g = groups(&Inputs {
            connections: vec!["dev".into()],
            ..Inputs::default()
        });
        // No tabs and no targets: those groups are left out, not shown empty.
        let titles: Vec<_> = g.iter().map(|g| g.title.clone()).collect();
        assert_eq!(titles, ["Commands", "Connections"]);
        let enabled: Vec<_> = g[0]
            .rows
            .iter()
            .filter(|r| !r.disabled)
            .map(|r| r.pick.clone())
            .collect();
        assert_eq!(
            enabled,
            [
                Pick::Command(Cmd::ToggleReadonly),
                Pick::Command(Cmd::Settings),
                Pick::Command(Cmd::Shortcuts)
            ]
        );
    }

    #[test]
    fn the_last_tab_cannot_be_closed_from_the_palette() {
        let mut inputs = connected();
        inputs.tabs = vec!["Default".into()];
        let g = groups(&inputs);
        assert!(find(&g, &Pick::Command(Cmd::CloseTab)).disabled);
        assert!(!find(&groups(&connected()), &Pick::Command(Cmd::CloseTab)).disabled);
    }

    #[test]
    fn reopening_is_offered_only_once_a_tab_was_closed() {
        let reopen = |can_reopen| {
            let g = groups(&Inputs {
                can_reopen,
                ..connected()
            });
            find(&g, &Pick::Command(Cmd::ReopenTab)).disabled
        };
        assert!(reopen(false));
        assert!(!reopen(true));
        // Without a connection there is nothing to open it on, whatever was closed before.
        let g = groups(&Inputs {
            can_reopen: true,
            ..Inputs::default()
        });
        assert!(find(&g, &Pick::Command(Cmd::ReopenTab)).disabled);
    }

    #[test]
    fn the_dashboard_leaves_out_console_commands_but_keeps_global_ones() {
        let g = groups(&Inputs {
            page: Page::Monitoring,
            editor: false,
            ..connected()
        });
        for cmd in [
            Cmd::Send,
            Cmd::Cancel,
            Cmd::Format,
            Cmd::NewConsole,
            Cmd::CloseTab,
            Cmd::ReopenTab,
            Cmd::ToggleTree,
        ] {
            assert!(
                try_find(&g, &Pick::Command(cmd)).is_none(),
                "{cmd:?} acts on the hidden console"
            );
        }
        for cmd in [
            Cmd::History,
            Cmd::ToggleReadonly,
            Cmd::Settings,
            Cmd::Shortcuts,
        ] {
            assert!(
                try_find(&g, &Pick::Command(cmd)).is_some(),
                "{cmd:?} is window-level and stays reachable"
            );
        }
        // Tabs and targets stay: choosing one is how the palette switches back to the console.
        assert!(find(&g, &Pick::Tab(1)).current);
        assert!(find(&g, &Pick::Target("logs".into())).pick.needs_console());
        assert!(!Pick::Command(Cmd::Settings).needs_console());
    }

    #[test]
    fn a_data_browser_hides_the_request_commands_but_keeps_console_navigation() {
        let g = groups(&Inputs {
            editor: false,
            ..connected()
        });
        for cmd in [Cmd::Send, Cmd::Cancel, Cmd::Format] {
            assert!(
                try_find(&g, &Pick::Command(cmd)).is_none(),
                "{cmd:?} has no request document to act on"
            );
        }
        for cmd in [
            Cmd::NewConsole,
            Cmd::CloseTab,
            Cmd::ReopenTab,
            Cmd::History,
            Cmd::ToggleTree,
            Cmd::ToggleReadonly,
        ] {
            assert!(
                try_find(&g, &Pick::Command(cmd)).is_some(),
                "{cmd:?} still applies while a browser is shown"
            );
        }
    }

    #[test]
    fn the_readonly_row_is_named_for_what_it_will_do() {
        let label = |readonly| {
            let g = groups(&Inputs {
                readonly,
                ..connected()
            });
            find(&g, &Pick::Command(Cmd::ToggleReadonly)).label.clone()
        };
        assert_eq!(label(false), "Turn readonly on");
        assert_eq!(label(true), "Turn readonly off");
    }

    #[test]
    fn confirm_coordinates_map_back_to_the_row_and_skip_disabled_ones() {
        let g = groups(&connected());
        let at = |section, row| IndexPath::default().section(section).row(row);
        assert_eq!(pick_at(&g, at(0, 0)), Some(&Pick::Command(Cmd::Send)));
        assert_eq!(pick_at(&g, at(1, 1)), Some(&Pick::Tab(1)));
        assert_eq!(pick_at(&g, at(2, 0)), Some(&Pick::Target("logs".into())));
        assert_eq!(
            pick_at(&g, at(3, 1)),
            Some(&Pick::Connection("prod".into()))
        );
        assert_eq!(pick_at(&g, at(4, 0)), None);
        assert_eq!(pick_at(&g, at(0, 99)), None);
        let off = groups(&Inputs::default());
        assert_eq!(
            pick_at(&off, at(0, 0)),
            None,
            "a disabled row picks nothing"
        );
    }
}
