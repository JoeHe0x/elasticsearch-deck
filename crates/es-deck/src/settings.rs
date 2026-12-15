//! Settings, built from the kit's `Settings`: a page of groups and items on the left, a search
//! that filters them, and the values read from the console rather than a copy. A field writes
//! through the console, so a change here is the same change the menu bar makes.

use gpui_kit::assets::IconName;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::button::Button;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::setting::{
    SettingField, SettingGroup, SettingItem, SettingPage, Settings,
};
use gpui_kit::{
    Anchor, App, InteractiveElement as _, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, WeakEntity, Window, div, rems,
};
use rust_i18n::t;

use crate::appearance::Pref;
use crate::console::Console;
use crate::language::Language;
use crate::themes;

/// Opens Settings as a dialog. The console owns the values; the console is behind a weak handle
/// because the dialog can outlive it while it closes.
pub fn show(console: WeakEntity<Console>, window: &mut Window, cx: &mut App) {
    window.open_dialog(cx, move |dialog, window, cx| {
        dialog
            .title(t!("app.settings.title").to_string())
            .w(rems(52.).to_pixels(window.rem_size()))
            .child(
                div().h(rems(30.)).child(
                    Settings::new("settings")
                        .page(appearance_page(console.clone(), cx))
                        .page(language_page(console.clone())),
                ),
            )
    });
}

/// The interface language. The labels in this dialog are built when it opens, so a change takes
/// effect across the window at once while the dialog itself keeps the language it opened in until
/// it is reopened.
fn language_page(console: WeakEntity<Console>) -> SettingPage {
    let read = console.clone();
    let write = console;
    SettingPage::new(t!("app.settings.general").to_string())
        .icon(IconName::Globe)
        .group(
            SettingGroup::new().item(
                SettingItem::new(
                    t!("app.settings.language").to_string(),
                    SettingField::dropdown(
                        [Language::English, Language::Chinese]
                            .into_iter()
                            .map(|language| {
                                (
                                    SharedString::from(language.key()),
                                    SharedString::from(language.label()),
                                )
                            })
                            .collect(),
                        move |cx: &App| {
                            let key = read
                                .read_with(cx, |console, _| console.language().key())
                                .unwrap_or_else(|_| Language::default().key());
                            SharedString::from(key)
                        },
                        move |value: SharedString, cx: &mut App| {
                            let Some(language) = Language::from_key(&value) else {
                                return;
                            };
                            let _ =
                                write.update(cx, |console, cx| console.set_language(language, cx));
                        },
                    )
                    .default_value(Language::default().key()),
                )
                .description(t!("app.settings.language_description").to_string()),
            ),
        )
}

/// One Theme field, as in Zed and VS Code's single theme picker: "Follow system", the kit's
/// default light and dark, then the bundled themes. A theme carries its own light or dark mode, so
/// there is no separate mode field to contradict it.
fn appearance_page(console: WeakEntity<Console>, cx: &App) -> SettingPage {
    let read = console.clone();
    let write = console;
    // The three mode keys cannot clash with a bundled theme: their names are capitalised.
    let mut options: Vec<(SharedString, SharedString)> = [Pref::System, Pref::Light, Pref::Dark]
        .into_iter()
        .map(|pref| {
            (
                SharedString::from(pref.key()),
                SharedString::from(theme_label(pref)),
            )
        })
        .collect();
    options.extend(
        themes::choices(cx)
            .into_iter()
            .map(|(name, _)| (name.clone(), name)),
    );
    SettingPage::new(t!("app.settings.appearance").to_string())
        .icon(IconName::Palette)
        .description(t!("app.settings.appearance_description").to_string())
        .group(
            SettingGroup::new()
                .title(t!("app.settings.theme").to_string())
                .item(
                    SettingItem::new(
                        t!("app.settings.theme").to_string(),
                        theme_field(options, read, write),
                    )
                    .description(t!("app.settings.theme_description").to_string()),
                ),
        )
}

/// The Theme dropdown. The kit's own dropdown has no hover hook, so this builds the same button
/// and menu with a row per theme that previews the theme under the pointer. Nothing is remembered
/// until a row is clicked; closing the menu puts the chosen theme back.
fn theme_field(
    options: Vec<(SharedString, SharedString)>,
    read: WeakEntity<Console>,
    write: WeakEntity<Console>,
) -> SettingField<SharedString> {
    SettingField::render(move |render_options, _window, cx| {
        let current = read
            .read_with(cx, |console, _| {
                console
                    .color_theme()
                    .cloned()
                    .unwrap_or_else(|| SharedString::from(console.appearance().key()))
            })
            .unwrap_or_else(|_| SharedString::from(Pref::default().key()));
        let label = options
            .iter()
            .find(|(value, _)| *value == current)
            .map_or_else(|| current.clone(), |(_, label)| label.clone());
        let title = t!("app.settings.theme").to_string();
        let items = options.clone();
        let (select, preview, restore) = (write.clone(), read.clone(), read.clone());
        Button::new("btn")
            .accessibility_label(format!("{title}: {label}"))
            .label(label)
            .dropdown_caret(true)
            .outline()
            .with_size(render_options.size())
            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                items.iter().fold(menu, |menu, (value, label)| {
                    let (key, text) = (value.clone(), label.clone());
                    let (hover_key, hover) = (value.clone(), preview.clone());
                    let (pick_key, pick) = (value.clone(), select.clone());
                    menu.item(
                        PopupMenuItem::element(move |_, _| {
                            let (key, hover) = (hover_key.clone(), hover.clone());
                            div()
                                .id(SharedString::from(format!("theme-{text}")))
                                .w_full()
                                .child(text.clone())
                                .on_hover(move |hovered, _, cx| {
                                    if *hovered {
                                        let _ = hover.update(cx, |console, cx| {
                                            console.preview_theme(&key, cx)
                                        });
                                    }
                                })
                        })
                        .accessibility_label(label.clone())
                        .checked(key == current)
                        .on_click(move |_, _, cx| {
                            let _ =
                                pick.update(cx, |console, cx| match Pref::from_key(&pick_key) {
                                    Some(pref) => console.set_theme(pref, None, cx),
                                    None => console.set_color_theme(pick_key.clone(), None, cx),
                                });
                        }),
                    )
                })
            })
            .on_open_change(move |open, _, cx| {
                if !*open {
                    let _ = restore.update(cx, |console, cx| console.restore_theme(cx));
                }
            })
    })
}

/// The mode entries as the current language names them. The stored key stays [`Pref::key`].
fn theme_label(pref: Pref) -> String {
    let label = match pref {
        Pref::System => t!("app.settings.theme_system"),
        Pref::Light => t!("app.settings.theme_light"),
        Pref::Dark => t!("app.settings.theme_dark"),
    };
    label.to_string()
}
