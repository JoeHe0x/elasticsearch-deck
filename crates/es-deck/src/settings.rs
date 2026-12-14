//! Settings, built from the kit's `Settings`: a page of groups and items on the left, a search
//! that filters them, and the values read from the console rather than a copy. A field writes
//! through the console, so a change here is the same change the menu bar makes.

use gpui_kit::assets::IconName;
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::setting::{
    SettingField, SettingGroup, SettingItem, SettingPage, Settings,
};
use gpui_kit::{App, ParentElement as _, SharedString, Styled as _, WeakEntity, Window, div, rems};
use rust_i18n::t;

use crate::appearance::Pref;
use crate::console::Console;
use crate::language::Language;
use crate::themes;

/// The dropdown value that means no bundled theme.
const DEFAULT_COLOR_THEME: &str = "default";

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

fn appearance_page(console: WeakEntity<Console>, cx: &App) -> SettingPage {
    let read = console.clone();
    let write = console.clone();
    let color_read = console.clone();
    let color_write = console;
    // The default entry first, then the bundled themes. Its key cannot clash: the bundled themes'
    // names are never "default".
    let mut color_options = vec![(
        SharedString::from(DEFAULT_COLOR_THEME),
        SharedString::from(t!("app.settings.color_theme_default").to_string()),
    )];
    color_options.extend(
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
                        SettingField::dropdown(
                            [Pref::System, Pref::Light, Pref::Dark]
                                .into_iter()
                                .map(|pref| {
                                    (
                                        SharedString::from(pref.key()),
                                        SharedString::from(theme_label(pref)),
                                    )
                                })
                                .collect(),
                            move |cx: &App| {
                                let key = read
                                    .read_with(cx, |console, _| console.appearance().key())
                                    .unwrap_or_else(|_| Pref::default().key());
                                SharedString::from(key)
                            },
                            move |value: SharedString, cx: &mut App| {
                                let Some(pref) = Pref::from_key(&value) else {
                                    return;
                                };
                                let _ = write
                                    .update(cx, |console, cx| console.set_theme(pref, None, cx));
                            },
                        )
                        .default_value(Pref::System.key()),
                    )
                    .description(t!("app.settings.theme_description").to_string()),
                )
                .item(
                    SettingItem::new(
                        t!("app.settings.color_theme").to_string(),
                        SettingField::dropdown(
                            color_options,
                            move |cx: &App| {
                                color_read
                                    .read_with(cx, |console, _| console.color_theme().cloned())
                                    .ok()
                                    .flatten()
                                    .unwrap_or_else(|| SharedString::from(DEFAULT_COLOR_THEME))
                            },
                            move |value: SharedString, cx: &mut App| {
                                let _ = color_write.update(cx, |console, cx| {
                                    if value == DEFAULT_COLOR_THEME {
                                        let pref = console.appearance();
                                        console.set_theme(pref, None, cx);
                                    } else {
                                        console.set_color_theme(value, None, cx);
                                    }
                                });
                            },
                        )
                        .default_value(DEFAULT_COLOR_THEME),
                    )
                    .description(t!("app.settings.color_theme_description").to_string()),
                ),
        )
}

/// The theme choice as the current language names it. The stored key stays [`Pref::key`].
fn theme_label(pref: Pref) -> String {
    let label = match pref {
        Pref::System => t!("app.settings.theme_system"),
        Pref::Light => t!("app.settings.theme_light"),
        Pref::Dark => t!("app.settings.theme_dark"),
    };
    label.to_string()
}
