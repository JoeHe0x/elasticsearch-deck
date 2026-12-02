//! A band across the rows the last document check flagged, and an icon for it in the gutter.
//!
//! The editor already underlines the offending text; the band and the icon make the row findable
//! while scrolling a long console, and say how bad it is by shape as well as by color.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ops::Range;
use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::input::{
    EditorState, LineDecoration, LineDecorationCollection, LineDecorationProvider,
};
use gpui_kit::{App, Entity};
use lsp_types::{Diagnostic, DiagnosticSeverity};

/// How strongly a row is flagged. `Error` sorts before `Warning`, so the smaller one is the worse.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Flag {
    Error,
    Warning,
}

/// The flagged rows, shared between the console, which replaces them when a check lands, and the
/// editor, which asks for the visible ones on every frame and so needs a cheap lookup.
///
/// The editor does not move rows when text is edited, so a flag stays on its row until the next
/// check replaces it or [`FlaggedLines::clear`] drops it.
#[derive(Clone, Default)]
pub struct FlaggedLines(Rc<RefCell<BTreeMap<usize, Flag>>>);

impl FlaggedLines {
    /// Replaces the flagged rows with those `found` points at.
    pub fn set(&self, found: &[Diagnostic]) {
        *self.0.borrow_mut() = rows(found);
    }

    /// Forgets every flag, for text that is not the text the last check saw.
    pub fn clear(&self) {
        self.0.borrow_mut().clear();
    }

    /// The flag on a zero-based row. The editor asks through the provider; this is for tests.
    #[cfg(test)]
    pub fn get(&self, row: usize) -> Option<Flag> {
        self.0.borrow().get(&row).copied()
    }

    /// Starts painting these rows in `editor`. The collection lives as long as the editor, so the
    /// handle only matters to a caller that wants to stop it.
    pub fn install(&self, editor: &Entity<EditorState>, cx: &mut App) -> LineDecorationCollection {
        let provider = Rc::new(self.clone());
        editor.update(cx, |state, cx| {
            state.create_line_decorations_collection(provider, cx)
        })
    }
}

impl LineDecorationProvider for FlaggedLines {
    fn line_decorations(&self, rows: Range<usize>, cx: &App) -> Vec<LineDecoration> {
        let theme = cx.theme();
        self.0
            .borrow()
            .range(rows)
            .map(|(row, flag)| {
                let (color, icon) = match flag {
                    Flag::Error => (theme.danger, IconName::CircleX),
                    Flag::Warning => (theme.warning, IconName::TriangleAlert),
                };
                // A faint band: the underline carries the exact place, this only has to catch the eye.
                LineDecoration::new(*row)
                    .with_background(color.opacity(0.08))
                    .with_gutter_icon(icon.path(), color)
            })
            .collect()
    }

    fn has_gutter_icons(&self) -> bool {
        true
    }
}

/// The rows `found` covers, each with its worst flag. Information and hints leave the row alone:
/// a band on every row that merely has a note would stop meaning "this is wrong".
fn rows(found: &[Diagnostic]) -> BTreeMap<usize, Flag> {
    let mut rows = BTreeMap::new();
    for diagnostic in found {
        let flag = match diagnostic.severity {
            Some(DiagnosticSeverity::ERROR) => Flag::Error,
            Some(DiagnosticSeverity::WARNING) => Flag::Warning,
            _ => continue,
        };
        let (start, end) = (diagnostic.range.start, diagnostic.range.end);
        // A range that ends at the very start of a later line does not touch that line.
        let last = if end.character == 0 && end.line > start.line {
            end.line - 1
        } else {
            end.line
        };
        for row in start.line..=last {
            rows.entry(row as usize)
                .and_modify(|seen: &mut Flag| *seen = (*seen).min(flag))
                .or_insert(flag);
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{AppContext as _, TestAppContext};
    use lsp_types::{Position, Range as LspRange};

    fn at(severity: Option<DiagnosticSeverity>, from: (u32, u32), to: (u32, u32)) -> Diagnostic {
        Diagnostic {
            range: LspRange::new(Position::new(from.0, from.1), Position::new(to.0, to.1)),
            severity,
            ..Diagnostic::default()
        }
    }

    /// Which rows are flagged, and how, for the diagnostics the server can publish.
    #[test]
    fn a_range_flags_the_rows_it_touches_with_the_worst_severity() {
        let error = Some(DiagnosticSeverity::ERROR);
        let warning = Some(DiagnosticSeverity::WARNING);
        // What was found, and the rows and flags it should come to.
        type Case = (&'static str, Vec<Diagnostic>, Vec<(usize, Flag)>);
        let cases: Vec<Case> = vec![
            ("nothing found", vec![], vec![]),
            (
                "one row",
                vec![at(warning, (2, 3), (2, 9))],
                vec![(2, Flag::Warning)],
            ),
            (
                "a range over several rows",
                vec![at(error, (1, 4), (3, 2))],
                vec![(1, Flag::Error), (2, Flag::Error), (3, Flag::Error)],
            ),
            (
                "ending at column 0 spares the next row",
                vec![at(error, (1, 4), (3, 0))],
                vec![(1, Flag::Error), (2, Flag::Error)],
            ),
            (
                "an empty range at column 0 is still its own row",
                vec![at(warning, (4, 0), (4, 0))],
                vec![(4, Flag::Warning)],
            ),
            (
                "the worse one wins whichever comes first",
                vec![at(warning, (0, 0), (0, 4)), at(error, (0, 2), (0, 3))],
                vec![(0, Flag::Error)],
            ),
            (
                "the worse one wins when it comes first",
                vec![at(error, (0, 2), (0, 3)), at(warning, (0, 0), (0, 4))],
                vec![(0, Flag::Error)],
            ),
            (
                "information, hints and no severity are not flagged",
                vec![
                    at(Some(DiagnosticSeverity::INFORMATION), (0, 0), (0, 1)),
                    at(Some(DiagnosticSeverity::HINT), (1, 0), (1, 1)),
                    at(None, (2, 0), (2, 1)),
                ],
                vec![],
            ),
        ];
        for (what, found, want) in cases {
            let got: Vec<_> = rows(&found).into_iter().collect();
            assert_eq!(got, want, "{what}");
        }
    }

    /// Only the rows the editor asks about are answered, each with a band and an icon in the
    /// theme's color for its severity, so a theme change recolors them.
    #[gpui_kit::test]
    fn the_provider_answers_only_the_visible_rows(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let lines = FlaggedLines::default();
        lines.set(&[
            at(Some(DiagnosticSeverity::ERROR), (1, 0), (1, 2)),
            at(Some(DiagnosticSeverity::WARNING), (5, 0), (5, 2)),
        ]);
        assert!(lines.has_gutter_icons());
        cx.update(|cx| {
            let (danger, warning) = (cx.theme().danger, cx.theme().warning);
            let visible = lines.line_decorations(0..3, cx);
            assert_eq!(visible.len(), 1);
            assert_eq!(visible[0].row(), 1);
            assert!(visible[0].background().is_some());
            assert_eq!(
                visible[0].gutter_icon().map(|(_, color)| color),
                Some(danger)
            );

            let later = lines.line_decorations(4..10, cx);
            assert_eq!(later.len(), 1);
            assert_eq!(later[0].row(), 5);
            assert_eq!(
                later[0].gutter_icon().map(|(_, color)| color),
                Some(warning)
            );
            assert!(lines.line_decorations(2..4, cx).is_empty());
        });
    }

    /// Replacing and clearing take effect for the next frame, since the provider reads the shared
    /// rows each time it is asked.
    #[test]
    fn setting_and_clearing_replace_the_rows() {
        let lines = FlaggedLines::default();
        lines.set(&[at(Some(DiagnosticSeverity::ERROR), (1, 0), (1, 2))]);
        assert_eq!(lines.get(1), Some(Flag::Error));
        lines.set(&[at(Some(DiagnosticSeverity::WARNING), (2, 0), (2, 2))]);
        assert_eq!((lines.get(1), lines.get(2)), (None, Some(Flag::Warning)));
        lines.clear();
        assert_eq!(lines.get(2), None);
    }

    /// Installing registers the provider with the editor, which is what makes it paint.
    #[gpui_kit::test]
    fn installing_registers_the_provider_with_the_editor(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let window = cx.add_empty_window();
        let editor = window.update(|window, cx| cx.new(|cx| EditorState::new(window, cx)));
        let lines = FlaggedLines::default();
        let collection = cx.update(|cx| lines.install(&editor, cx));
        cx.update(|cx| assert!(collection.has_provider(cx)));
    }
}
