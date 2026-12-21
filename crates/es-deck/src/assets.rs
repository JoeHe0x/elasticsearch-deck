//! Icon assets: the kit's default component icons plus the few extra Lucide icons the app uses.

use std::borrow::Cow;

use gpui_kit::assets::{Assets, icon_assets};
use gpui_kit::{AssetSource, SharedString};

icon_assets!(
    ExtraIcons,
    [
        Bell,
        Bookmark,
        Boxes,
        Braces,
        ChartColumn,
        ChartLine,
        CircleQuestionMark,
        CircleSmall,
        ClipboardPaste,
        Clock,
        Columns3,
        Copy,
        Database,
        Download,
        FoldVertical,
        Github,
        Hash,
        FileText,
        Keyboard,
        Lightbulb,
        Link2,
        ListTree,
        Lock,
        LockOpen,
        MapPin,
        PanelLeft,
        Pencil,
        Plug,
        Plus,
        RefreshCw,
        Save,
        ScanText,
        Scissors,
        Server,
        SquareTerminal,
        Table2,
        Tag,
        TextAlignStart,
        ToggleLeft,
        Trash,
        Type,
        UnfoldVertical,
        Unplug,
        Waypoints,
        X
    ]
);

/// Prefix of the icons drawn with the tree's stroke weight: `tree-icons/folder.svg` is
/// `icons/folder.svg` with a lighter stroke.
const TREE_ICONS: &str = "tree-icons/";

/// The stroke of a tree icon on Lucide's 24-unit grid. The kit's 2 is 2.67 device pixels on a
/// 16px icon at 200% scale, which lands the edges between pixels and reads as blur; 1.5 is 2.00
/// device pixels there and 1.00 at 100%, so both scales draw whole-pixel lines.
const TREE_STROKE: &str = "1.5";

/// The path the tree draws `icon` from.
pub fn tree_icon_path(icon: gpui_kit::assets::IconName) -> SharedString {
    let path = icon.path();
    let name = path.strip_prefix("icons/").unwrap_or(&path);
    format!("{TREE_ICONS}{name}").into()
}

/// Rewrites the root stroke width of a Lucide icon. Icons that do not state one are returned as
/// they are.
fn with_stroke(svg: &[u8], width: &str) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(svg) else {
        return svg.to_vec();
    };
    text.replacen(
        r#"stroke-width="2""#,
        &format!(r#"stroke-width="{width}""#),
        1,
    )
    .into_bytes()
}

/// The path the title bar draws the application logo from.
pub const LOGO_PATH: &str = "app-logo.png";

/// The same artwork the window and installer icons are built from (`Cargo.toml` `icons`).
const LOGO: &[u8] = include_bytes!("../assets/icon.png");

/// Extras first, then the kit's defaults, as the kit's `extra_assets` example composes them.
pub struct AppAssets;

impl AppAssets {
    fn load_icon(&self, path: &str) -> gpui_kit::Result<Option<Cow<'static, [u8]>>> {
        match ExtraIcons.load(path)? {
            Some(bytes) => Ok(Some(bytes)),
            None => Assets.load(path),
        }
    }
}

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<Cow<'static, [u8]>>> {
        if path == LOGO_PATH {
            return Ok(Some(Cow::Borrowed(LOGO)));
        }
        if let Some(name) = path.strip_prefix(TREE_ICONS) {
            let source = self.load_icon(&format!("icons/{name}"))?;
            return Ok(source.map(|svg| Cow::Owned(with_stroke(&svg, TREE_STROKE))));
        }
        self.load_icon(path)
    }

    fn list(&self, path: &str) -> gpui_kit::Result<Vec<SharedString>> {
        let mut paths = Assets.list(path)?;
        paths.extend(ExtraIcons.list(path)?);
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::targets::field_icon;
    use es_dsl_core::FieldKind;
    use gpui_kit::assets::IconName;

    /// An icon the app draws itself has to be either a kit default or listed in `ExtraIcons`;
    /// otherwise the asset source returns nothing and the control renders as a blank button.
    #[test]
    fn the_icons_the_console_draws_itself_are_bundled() {
        for name in [
            IconName::ChevronDown,
            IconName::ChevronUp,
            IconName::Maximize,
            IconName::Minimize,
            IconName::Columns3,
            IconName::Github,
            // The Connect button in the connections dialog; without it the primary action renders
            // as a label with a blank gap.
            IconName::Plug,
            // The navigation rail's four buttons and the Monitoring page's controls.
            IconName::Database,
            IconName::LayoutDashboard,
            IconName::SquareTerminal,
            IconName::ChartLine,
            IconName::Clock,
            IconName::Settings,
            IconName::Pause,
            IconName::Play,
            IconName::RefreshCw,
            IconName::TriangleAlert,
            // The alerts button in the Dashboard header.
            IconName::Bell,
        ] {
            let path = name.path();
            assert!(
                AppAssets.load(path.as_ref()).unwrap().is_some(),
                "{path} is not in the asset source"
            );
        }
    }

    /// The command palette and the editor's right-click menu name their icons in data, so a
    /// missing one would not fail to compile; it would draw as a blank gap. Every row of the
    /// palette, in every state, and every entry of both editor menus is checked.
    #[test]
    fn the_menu_and_palette_icons_are_bundled() {
        use crate::console::editor_menu_icons;
        use crate::palette::{Inputs, groups};
        let mut icons: Vec<IconName> = Vec::new();
        // The readonly row changes its icon with the mode, so both are built.
        for readonly in [false, true] {
            let inputs = Inputs {
                connected: true,
                can_reopen: true,
                readonly,
                tabs: vec!["Default".into(), "logs".into()],
                active_tab: "Default".into(),
                targets: vec![("logs".into(), false), ("logs-current".into(), true)],
                connections: vec!["dev".into()],
                connection: Some("dev".into()),
                ..Inputs::default()
            };
            icons.extend(
                groups(&inputs)
                    .iter()
                    .flat_map(|g| g.rows.iter().map(|r| r.icon)),
            );
        }
        icons.extend(editor_menu_icons());
        for icon in icons {
            let path = icon.path();
            assert!(
                AppAssets.load(path.as_ref()).unwrap().is_some(),
                "{path} is not in the asset source"
            );
        }
    }

    /// The title bar's logo resolves through the asset source; a missing one would draw nothing.
    #[test]
    fn the_logo_is_bundled_as_a_png() {
        let bytes = AppAssets.load(LOGO_PATH).unwrap().unwrap();
        assert!(bytes.starts_with(b"\x89PNG"));
    }

    /// The tree draws its icons from a lighter-stroke copy; the plain path keeps the kit's weight,
    /// so the toolbar and the rest of the window are unchanged.
    #[test]
    fn tree_icons_carry_the_tree_stroke_and_the_others_do_not() {
        let plain = AppAssets
            .load(IconName::Table2.path().as_ref())
            .unwrap()
            .unwrap();
        let tree = AppAssets
            .load(tree_icon_path(IconName::Table2).as_ref())
            .unwrap()
            .unwrap();
        let (plain, tree) = (
            std::str::from_utf8(&plain).unwrap(),
            std::str::from_utf8(&tree).unwrap(),
        );
        assert!(plain.contains(r#"stroke-width="2""#));
        assert!(tree.contains(&format!(r#"stroke-width="{TREE_STROKE}""#)));
        assert!(!tree.contains(r#"stroke-width="2""#));
        // Only the stroke changes: the shape is the kit's.
        assert_eq!(
            plain.replace(r#"stroke-width="2""#, ""),
            tree.replace(&format!(r#"stroke-width="{TREE_STROKE}""#), "")
        );
    }

    /// Every icon the tree draws resolves through the tree prefix; an icon that did not would
    /// leave a blank gap in the row.
    #[test]
    fn every_tree_icon_resolves_with_the_tree_prefix() {
        use crate::targets::Folder;
        let mut icons = vec![
            IconName::ChevronDown,
            IconName::ChevronRight,
            IconName::EyeOff,
        ];
        icons.extend(
            [
                Folder::Consoles,
                Folder::Indices,
                Folder::Aliases,
                Folder::DataStreams,
                Folder::Nodes,
                Folder::Templates,
                Folder::Tasks,
                Folder::Pipelines,
            ]
            .map(Folder::icon),
        );
        icons.extend(
            [
                FieldKind::Text,
                FieldKind::Keyword,
                FieldKind::Numeric,
                FieldKind::Date,
                FieldKind::Boolean,
                FieldKind::Ip,
                FieldKind::Geo,
                FieldKind::Object,
                FieldKind::Other,
            ]
            .map(field_icon),
        );
        for icon in icons {
            let path = tree_icon_path(icon);
            assert!(
                AppAssets.load(path.as_ref()).unwrap().is_some(),
                "{path} is not in the asset source"
            );
        }
    }

    /// Every field row draws its type's icon. A type whose icon is not bundled leaves a blank
    /// gap in front of the name, so all of them are checked, not just the common ones.
    #[test]
    fn every_field_type_icon_is_bundled() {
        use FieldKind::*;
        for kind in [
            Text, Keyword, Numeric, Date, Boolean, Ip, Version, Geo, Object, Nested, Other,
        ] {
            let path = field_icon(kind).path();
            assert!(
                AppAssets.load(path.as_ref()).unwrap().is_some(),
                "{path} for {kind:?} is not in the asset source"
            );
        }
    }
}
