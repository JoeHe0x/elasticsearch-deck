//! The window's top-level pages and the rail that switches between them.

use gpui_kit::assets::IconName;
use gpui_kit::component::Selectable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::{
    App, Context, FocusHandle, InteractiveElement as _, IntoElement, ParentElement as _, Role,
    SharedString, StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, actions, div,
    rems,
};
use rust_i18n::t;

use crate::console::Console;
use crate::surface::Surfaces;

actions!(navigation, [ShowConsole, ShowMonitoring]);

/// A window-level page. Tabs stay inside [`Page::Console`]; the rail moves between pages.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Page {
    #[default]
    Console,
    Monitoring,
}

impl Page {
    /// The name shown in a tooltip, the page's crumb and its accessible name.
    pub fn title(self) -> SharedString {
        match self {
            Self::Console => t!("app.rail.console").into(),
            Self::Monitoring => t!("app.rail.dashboard").into(),
        }
    }

    pub fn icon(self) -> IconName {
        match self {
            Self::Console => IconName::Database,
            Self::Monitoring => IconName::LayoutDashboard,
        }
    }
}

/// The rail is 48 px wide at the default 16 px root size. Stating it in rems keeps the strip in
/// proportion when the user scales text.
const RAIL_WIDTH: f32 = 3.0;

/// The focus handles of the rail's buttons. The console owns them so a shortcut can put focus on
/// the page it switched to; the buttons use them through [`Button::track_focus`].
pub struct RailFocus {
    console: FocusHandle,
    monitoring: FocusHandle,
    history: FocusHandle,
    settings: FocusHandle,
}

impl RailFocus {
    pub fn new(cx: &mut App) -> Self {
        Self {
            console: cx.focus_handle(),
            monitoring: cx.focus_handle(),
            history: cx.focus_handle(),
            settings: cx.focus_handle(),
        }
    }

    /// The rail button for `page`; it is where focus goes after a page switch.
    pub fn page(&self, page: Page) -> &FocusHandle {
        match page {
            Page::Console => &self.console,
            Page::Monitoring => &self.monitoring,
        }
    }

    pub fn history(&self) -> &FocusHandle {
        &self.history
    }

    pub fn settings(&self) -> &FocusHandle {
        &self.settings
    }
}

/// The icon rail: Console and Monitoring on top, History and Settings at the bottom.
///
/// The kit's `Sidebar` looks like this strip when collapsed, but its menu items are tree rows:
/// they expose the tree-item role and have no focus handle, tab stop or keyboard activation.
/// A vertical stack of semantic `Button`s keeps Tab, Enter and Space working and gives every
/// icon the name a screen reader needs. The rail is a `Navigation` landmark around those buttons.
pub fn rail(
    page: Page,
    focus: &RailFocus,
    surfaces: Surfaces,
    cx: &mut Context<Console>,
) -> impl IntoElement {
    div()
        .id("navigation-rail")
        .role(Role::Navigation)
        .aria_label(t!("app.rail.pages"))
        .test_support()
        .flex_none()
        .h_full()
        .w(rems(RAIL_WIDTH))
        .flex()
        .flex_col()
        .items_center()
        .justify_between()
        .px_1()
        .py_2()
        .bg(surfaces.ground)
        .child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap_1()
                .child(page_button(
                    "rail-console",
                    Page::Console,
                    page,
                    focus.page(Page::Console),
                    cx,
                ))
                .child(page_button(
                    "rail-monitoring",
                    Page::Monitoring,
                    page,
                    focus.page(Page::Monitoring),
                    cx,
                )),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap_1()
                .child(
                    icon_button("rail-history", IconName::Clock, t!("app.rail.history"))
                        .track_focus(focus.history())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.show_history(window, cx);
                        })),
                )
                .child(
                    icon_button(
                        "rail-settings",
                        IconName::Settings,
                        t!("app.settings.title"),
                    )
                    .track_focus(focus.settings())
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.show_settings(window, cx);
                    })),
                ),
        )
}

fn page_button(
    id: &'static str,
    target: Page,
    current: Page,
    focus: &FocusHandle,
    cx: &mut Context<Console>,
) -> Button {
    let selected = target == current;
    icon_button(id, target.icon(), target.title())
        .selected(selected)
        // `selected` paints the surface; `toggled` is what tells assistive technology that this
        // button is the page currently shown. Button has no separate aria-selected hook.
        .toggled(selected)
        .track_focus(focus)
        .on_click(cx.listener(move |this, _, window, cx| {
            this.show_page(target, window, cx);
        }))
}

fn icon_button(id: &'static str, icon: IconName, label: impl Into<SharedString>) -> Button {
    let label = label.into();
    Button::new(id)
        .ghost()
        .icon(icon)
        .tooltip(label.clone())
        .accessibility_label(label)
}
