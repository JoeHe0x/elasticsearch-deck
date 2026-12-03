//! What an editor's right-click menu shows besides its words: an icon, and the key the command
//! already has.
//!
//! That menu is the kit's `NativeMenu`, which the operating system draws on Windows and macOS. The
//! system decides its font, row height and colours, so none of that can be styled from here; what
//! the kit does let an item carry is an icon and, on Windows, text after a tab, which the system
//! menu sets in its own right-aligned shortcut column. Everything this module does is within
//! those two.

use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::SharedString;
#[cfg(target_os = "windows")]
use gpui_kit::AssetSource as _;

use crate::appearance::{TEXT_DARK, TEXT_LIGHT};
#[cfg(target_os = "windows")]
use crate::assets::AppAssets;

/// How a binding string such as `ctrl-k ctrl-0` reads in a menu: `Ctrl+K Ctrl+0`.
pub fn key_label(keys: &str) -> String {
    keys.split_whitespace()
        .map(|stroke| {
            stroke
                .split('-')
                .map(part_label)
                .collect::<Vec<_>>()
                .join("+")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn part_label(part: &str) -> String {
    match part {
        "ctrl" => "Ctrl".into(),
        "cmd" => "Cmd".into(),
        "shift" => "Shift".into(),
        "alt" => "Alt".into(),
        _ if part.chars().count() == 1 => part.to_uppercase(),
        _ => {
            let mut chars = part.chars();
            chars
                .next()
                .map(|first| first.to_uppercase().chain(chars).collect())
                .unwrap_or_default()
        }
    }
}

/// The label of a menu item with its key. Windows draws what follows a tab in the shortcut column;
/// macOS shows a key equivalent from the item itself, which `NativeMenu` has no way to set, and
/// the drawn fallback would print the tab, so the key is added only where it is drawn properly.
pub fn labelled(label: &'static str, keys: Option<&str>) -> SharedString {
    match keys {
        Some(keys) if cfg!(target_os = "windows") => format!("{label}\t{}", key_label(keys)).into(),
        _ => label.into(),
    }
}

/// The icon of a menu item. On Windows the system rasterises the SVG into a bitmap itself, with
/// `currentColor` as black: invisible on a dark menu, and not dimmed for a disabled row. So the
/// colour is written into the SVG here, the one the menu's text has. Elsewhere the kit tints the
/// icon with the item's text.
pub fn icon(name: IconName, dark: bool, enabled: bool) -> Icon {
    #[cfg(target_os = "windows")]
    if let Ok(Some(svg)) = AppAssets.load(name.path().as_ref())
        && let Ok(text) = std::str::from_utf8(&svg)
    {
        let color = tone(dark, enabled);
        return Icon::default().data(
            text.replace("currentColor", &format!("#{color:06X}"))
                .as_bytes(),
        );
    }
    let _ = (dark, enabled);
    Icon::new(name)
}

/// The colour a Windows menu draws an icon in. A disabled row is a step below the text: the
/// system greys the words but leaves a bitmap as it is.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn tone(dark: bool, enabled: bool) -> u32 {
    match (dark, enabled) {
        (true, true) => TEXT_DARK,
        (false, true) => TEXT_LIGHT,
        (true, false) => 0x6B6B6B,
        (false, false) => 0xA3A3A3,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_binding_reads_as_capitalised_keys_joined_by_plus() {
        let cases = [
            ("ctrl-enter", "Ctrl+Enter"),
            ("cmd-shift-f", "Cmd+Shift+F"),
            ("ctrl-k ctrl-0", "Ctrl+K Ctrl+0"),
            ("ctrl-space", "Ctrl+Space"),
            ("ctrl-,", "Ctrl+,"),
        ];
        for (keys, label) in cases {
            assert_eq!(key_label(keys), label, "{keys}");
        }
    }

    /// The key follows a tab only on Windows; every other platform gets the bare label.
    #[test]
    fn the_key_is_added_only_where_the_menu_draws_it_properly() {
        assert_eq!(labelled("Copy", None), "Copy");
        let with = labelled("Copy", Some("ctrl-c"));
        if cfg!(target_os = "windows") {
            assert_eq!(with, "Copy\tCtrl+C");
        } else {
            assert_eq!(with, "Copy");
        }
    }

    /// A disabled row is dimmer than an enabled one in both modes.
    #[test]
    fn a_disabled_icon_is_dimmer() {
        let luma = |c: u32| ((c >> 16) & 0xFF) + ((c >> 8) & 0xFF) + (c & 0xFF);
        assert!(luma(tone(true, false)) < luma(tone(true, true)));
        assert!(luma(tone(false, false)) > luma(tone(false, true)));
    }
}
