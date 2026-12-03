//! The window's own menu bar, for the platforms where there is no system one (Windows and Linux).
//!
//! The kit has an `AppMenuBar`, but it builds each trigger as a stock ghost button and each
//! dropdown from `gpui::MenuItem`, which has no icon: neither the type size, the colour of an idle
//! menu, the hover and open tones nor the icons can be reached from outside. This bar keeps what
//! the kit's does (hover moves the open menu along, Left and Right move it by key, Escape closes
//! it and gives focus back to where it was, the dropdown is the kit's `PopupMenu`) and draws the
//! triggers like the tab strip, so the window's chrome is one set of tones.

use gpui_kit::assets::IconName;
use gpui_kit::base::actions::{Cancel, SelectLeft, SelectRight};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Action, AnyElement, ClickEvent, Context, DismissEvent, Entity, FocusHandle, Focusable as _,
    FontWeight, InteractiveElement as _, IntoElement, MouseButton, OwnedMenu, OwnedMenuItem,
    ParentElement as _, Render, Role, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, TestSupportExt as _, Window, anchored, deferred, div, px, rems,
};

use crate::surface::Surfaces;

/// The key context the kit binds Left, Right and Escape under; its bindings are installed by
/// `gpui_kit::init`, so the bar only has to be inside this context to receive the actions.
const CONTEXT: &str = "AppMenuBar";

/// Menu text: a step under the 14px of the rest of the chrome, and heavier. Regular weight in a
/// dimmed colour read as faint next to the crumbs; a smaller, firmer face keeps the commands
/// legible without competing with the location.
const MENU_TEXT: f32 = 13.0;
const MENU_WEIGHT: FontWeight = FontWeight::MEDIUM;

/// The icon in front of a menu command, or none.
pub type IconFor = fn(&dyn Action) -> Option<IconName>;

pub struct MenuBar {
    menus: Vec<OwnedMenu>,
    /// One per menu, so each trigger can be reached with Tab and opened from the keyboard.
    focus: Vec<FocusHandle>,
    icon: IconFor,
    open: Option<usize>,
    popup: Option<Entity<PopupMenu>>,
    /// Where focus was before a menu opened: the commands run against it, and it gets focus back
    /// when the menu closes. Without this the commands would run against the menu itself.
    action_context: Option<FocusHandle>,
    _dismiss: Option<Subscription>,
}

impl MenuBar {
    pub fn new(menus: Vec<OwnedMenu>, icon: IconFor, cx: &mut Context<Self>) -> Self {
        let focus = menus.iter().map(|_| cx.focus_handle()).collect();
        Self {
            menus,
            focus,
            icon,
            open: None,
            popup: None,
            action_context: None,
            _dismiss: None,
        }
    }

    /// The focus handle of trigger `ix`, for the window menu bar's tests.
    #[cfg(all(test, not(target_os = "macos")))]
    pub(crate) fn focus_handle_at(&self, ix: usize) -> FocusHandle {
        self.focus[ix].clone()
    }

    /// Which menu is open, for the window menu bar's tests.
    #[cfg(all(test, not(target_os = "macos")))]
    pub(crate) fn open_index(&self) -> Option<usize> {
        self.open
    }

    /// Replaces the menus, for a check mark that changed. An open menu closes: it was built from
    /// the old items.
    pub fn set_menus(&mut self, menus: Vec<OwnedMenu>, cx: &mut Context<Self>) {
        self.focus.resize_with(menus.len(), || cx.focus_handle());
        self.menus = menus;
        self.open = None;
        self.popup = None;
        self._dismiss = None;
        self.action_context = None;
        cx.notify();
    }

    /// Opens menu `ix`, closing the one that was open. The focus to return to is noted only when
    /// nothing was open: moving between menus would otherwise note the previous dropdown.
    fn open_menu(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.open == Some(ix) || ix >= self.menus.len() {
            return;
        }
        if self.open.is_none() {
            self.action_context = window.focused(cx);
        }
        let popup = self.build_popup(ix, window, cx);
        popup.read(cx).focus_handle(cx).focus(window, cx);
        self._dismiss = Some(cx.subscribe_in(&popup, window, Self::on_dismiss));
        self.popup = Some(popup);
        self.open = Some(ix);
        cx.notify();
    }

    fn close_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.open.is_some()
            && let Some(back) = self.action_context.as_ref()
        {
            back.focus(window, cx);
        }
        self.action_context = None;
        self.open = None;
        self.popup = None;
        self._dismiss = None;
        cx.notify();
    }

    fn toggle(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.open == Some(ix) {
            self.close_menu(window, cx);
        } else {
            self.open_menu(ix, window, cx);
        }
    }

    fn on_dismiss(
        &mut self,
        _: &Entity<PopupMenu>,
        _: &DismissEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_menu(window, cx);
    }

    /// Moves the open menu `step` places along, wrapping at the ends.
    fn step(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(open) = self.open else {
            return;
        };
        let n = self.menus.len() as isize;
        let next = (open as isize + step).rem_euclid(n.max(1)) as usize;
        self.open_menu(next, window, cx);
    }

    fn build_popup(
        &self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<PopupMenu> {
        let menu = self.menus[ix].clone();
        let (icon, context) = (self.icon, self.action_context.clone());
        PopupMenu::build(window, cx, move |popup, window, cx| {
            let popup = match context {
                Some(handle) => popup.action_context(handle),
                None => popup,
            };
            fill(
                popup.accessibility_label(menu.name.clone()),
                menu.items,
                icon,
                window,
                cx,
            )
        })
    }

    fn trigger(
        &self,
        ix: usize,
        surfaces: Surfaces,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let (foreground, radius) = (theme.foreground, theme.radius);
        let name: SharedString = self.menus[ix].name.clone();
        let open = self.open == Some(ix);
        let button = div()
            .id(("menu-trigger", ix))
            .test_support()
            .track_focus(&self.focus[ix])
            .tab_stop(true)
            .role(Role::MenuItem)
            .aria_label(name.clone())
            .aria_expanded(open)
            .h(rems(1.5))
            .px(rems(0.625))
            .flex()
            .items_center()
            .rounded(radius)
            .text_size(px(MENU_TEXT))
            .font_weight(MENU_WEIGHT)
            .cursor_pointer()
            .text_color(foreground)
            // The same two tones the tab strip uses: a hover tint, and the inset surface for the
            // one that is up.
            .when(open, |this| this.bg(surfaces.inset))
            .when(!open, |this| this.hover(|style| style.bg(surfaces.hover)))
            .focus_visible(|style| style.bg(surfaces.hover))
            // Pressing opens at once, as a menu bar does, and must not start a window drag: the
            // title bar below this moves the window on a press.
            .on_mouse_down(
                MouseButton::Left,
                window.listener_for(&cx.entity(), move |this, _, window, cx| {
                    window.prevent_default();
                    cx.stop_propagation();
                    this.toggle(ix, window, cx);
                }),
            )
            // The press already acted; only a key (Enter or Space on the focused trigger) arrives
            // here as a click that did not.
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                if !matches!(event, ClickEvent::Mouse(_)) {
                    this.toggle(ix, window, cx);
                }
            }))
            // Once a menu is open, pointing at another one moves it along.
            .on_hover(cx.listener(move |this, hovered: &bool, window, cx| {
                if *hovered && this.open.is_some() {
                    this.open_menu(ix, window, cx);
                }
            }))
            .child(name);
        div()
            .relative()
            .child(button)
            .when_some(self.popup.clone().filter(|_| open), |this, popup| {
                this.child(deferred(
                    anchored()
                        .anchor(gpui_kit::Anchor::TopLeft)
                        .snap_to_window_with_margin(px(8.))
                        .child(div().occlude().mt_1().child(popup)),
                ))
            })
            .into_any_element()
    }
}

/// Adds `items` to `popup`, each command with its icon.
fn fill(
    mut popup: PopupMenu,
    items: Vec<OwnedMenuItem>,
    icon: IconFor,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    for item in items {
        popup = match item {
            OwnedMenuItem::Separator => popup.separator(),
            OwnedMenuItem::Action {
                name,
                action,
                checked,
                disabled,
                ..
            } => {
                let item = PopupMenuItem::new(name)
                    .disabled(disabled)
                    // Every command of the bar has a check state, so an unchecked one is not
                    // known to be an option; the kit's own menu bar draws it the same way.
                    .checked(checked);
                let item = match icon(action.as_ref()) {
                    Some(icon) => item.icon(icon),
                    None => item,
                };
                popup.item(item.action(action))
            }
            OwnedMenuItem::Submenu(sub) => {
                let items = sub.items;
                popup.submenu(sub.name, window, cx, move |popup, window, cx| {
                    fill(popup, items.clone(), icon, window, cx)
                })
            }
            OwnedMenuItem::SystemMenu(_) => popup,
        };
    }
    popup
}

impl Render for MenuBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let surfaces = Surfaces::new(cx.theme());
        div()
            .id("app-menu-bar")
            .role(Role::MenuBar)
            .key_context(CONTEXT)
            .on_action(cx.listener(|this, _: &SelectLeft, window, cx| this.step(-1, window, cx)))
            .on_action(cx.listener(|this, _: &SelectRight, window, cx| this.step(1, window, cx)))
            .on_action(cx.listener(|this, _: &Cancel, window, cx| this.close_menu(window, cx)))
            .flex()
            .items_center()
            .gap_0p5()
            .children(
                (0..self.menus.len())
                    .map(|ix| self.trigger(ix, surfaces, window, cx))
                    .collect::<Vec<_>>(),
            )
    }
}

#[cfg(test)]
mod tests {
    use crate::appearance::{TEXT_DARK, TEXT_LIGHT};
    use crate::paint::{DARK_LIGHTEST_GROUND, LIGHT_DARKEST_GROUND, contrast};

    /// An idle menu is drawn in the primary text colour, not a dimmed one: the first version used
    /// the kit's muted foreground and was hard to read (about 4.2:1 in light mode), and a 75% mix
    /// still read as grey next to the crumbs. These are the labels people read to find a command,
    /// so they keep the full colour, which is far above AA in both modes.
    #[test]
    fn the_menu_text_is_the_primary_colour_and_comfortably_readable() {
        for (name, text, ground) in [
            ("light", TEXT_LIGHT, LIGHT_DARKEST_GROUND),
            ("dark", TEXT_DARK, DARK_LIGHTEST_GROUND),
        ] {
            let ratio = contrast(text, ground);
            assert!(ratio >= 7.0, "{name}: {ratio:.2}:1");
        }
    }
}
