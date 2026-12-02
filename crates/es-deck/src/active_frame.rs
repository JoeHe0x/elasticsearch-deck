//! The outline around the request the caret is in.
//!
//! The kit can frame a range, but it traces the union of the lines' text rectangles, so the right
//! edge steps with every line's length and hugs the text. The outline wanted here is one box as
//! wide as the longest line, stepping in only for the last line, with some room around the text.
//! That is not a shape the kit draws, so it is painted over the editor from positions the editor
//! reports itself (`bounds_for_range`, the call that places IME candidates). Asking the editor
//! keeps the box right under scrolling, folding and resizing without duplicating its layout.

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::input::EditorState;
use gpui_kit::{
    App, Bounds, Entity, EntityInputHandler as _, Hsla, IntoElement, PathBuilder, Pixels,
    Styled as _, Window, canvas, point, px, rgb,
};

/// The request's lines as UTF-16 ranges, which is what the editor's position queries take. Shared
/// between [`crate::paint::Paint`], which sets it, and the overlay, which reads it each frame.
pub type Lines = Rc<RefCell<Option<Vec<Range<usize>>>>>;

/// Room between the text and the outline, in logical pixels. The right side is wider because the
/// text ends ragged there; on the left the text starts at a fixed column.
const PAD_LEFT: f32 = 6.0;
const PAD_RIGHT: f32 = 10.0;

/// One line's box in window coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Row {
    pub left: f32,
    pub right: f32,
    pub top: f32,
    pub bottom: f32,
}

/// The UTF-16 range of every line of `block` within `text`. A trailing newline does not open a
/// further, empty line.
pub fn line_ranges(text: &str, block: Range<usize>) -> Vec<Range<usize>> {
    let Some(body) = text.get(block.clone()) else {
        return Vec::new();
    };
    let mut start = text[..block.start].encode_utf16().count();
    let body = body.strip_suffix('\n').unwrap_or(body);
    body.split('\n')
        .map(|line| {
            let len = line.encode_utf16().count();
            let range = start..start + len;
            // Plus the `\n` the split removed.
            start += len + 1;
            range
        })
        .collect()
}

/// The corners of the outline, in order, for `rows` that are contiguous on screen.
///
/// Every line but the last shares the right edge of the widest of them; the last line steps in
/// to its own width. When the last line is the widest the box is a plain rectangle, since a step
/// that goes outward would read as a mistake.
pub fn outline(rows: &[Row]) -> Option<Vec<(f32, f32)>> {
    let (last, body) = rows.split_last()?;
    let left = rows.iter().map(|r| r.left).fold(f32::INFINITY, f32::min) - PAD_LEFT;
    let top = rows.first()?.top;
    let bottom = last.bottom;
    let last_right = last.right + PAD_RIGHT;
    let body_right = body
        .iter()
        .map(|r| r.right + PAD_RIGHT)
        .fold(f32::NEG_INFINITY, f32::max);
    if body.is_empty() || last_right >= body_right {
        let right = last_right.max(body_right);
        return Some(vec![
            (left, top),
            (right, top),
            (right, bottom),
            (left, bottom),
        ]);
    }
    Some(vec![
        (left, top),
        (body_right, top),
        (body_right, last.top),
        (last_right, last.top),
        (last_right, bottom),
        (left, bottom),
    ])
}

/// Drops rows the editor answered with its fallback and keeps a contiguous run.
///
/// For a line it is not showing (scrolled out, or inside a fold) the editor answers with the
/// caret's position and a one-pixel width instead of failing. Such a row would draw the box
/// around the wrong line, so it is recognised by that width and, for the empty lines that
/// legitimately have it, by not continuing the previous row.
fn visible_run(candidates: &[(bool, Row)]) -> Vec<Row> {
    let mut rows: Vec<Row> = Vec::new();
    for &(empty, row) in candidates {
        let fallback = !empty && row.right - row.left <= 1.5;
        let continues = rows
            .last()
            .is_none_or(|prev| (row.top - prev.bottom).abs() < 0.5);
        if !fallback && continues {
            rows.push(row);
        }
    }
    rows
}

/// The overlay to place over the request editor, inside a container that is `relative`.
pub fn overlay(editor: Entity<EditorState>, lines: Lines) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |_, _, window, cx| paint(&editor, &lines, window, cx),
    )
    .absolute()
    .size_full()
}

fn paint(editor: &Entity<EditorState>, lines: &Lines, window: &mut Window, cx: &mut App) {
    let Some(lines) = lines.borrow().clone() else {
        return;
    };
    let color: Hsla = if cx.theme().is_dark() {
        Hsla::from(rgb(0xFFFFFF)).opacity(0.22)
    } else {
        Hsla::from(rgb(0x000000)).opacity(0.22)
    };
    let candidates: Vec<(bool, Row)> = editor.update(cx, |state, cx| {
        let Some(at) = state.text_bounds() else {
            return Vec::new();
        };
        lines
            .iter()
            .filter_map(|range| {
                let b: Bounds<Pixels> = state.bounds_for_range(range.clone(), at, window, cx)?;
                let row = Row {
                    left: f32::from(b.left()),
                    right: f32::from(b.right()),
                    top: f32::from(b.top()),
                    bottom: f32::from(b.bottom()),
                };
                Some((range.is_empty(), row))
            })
            .collect()
    });
    let Some(corners) = outline(&visible_run(&candidates)) else {
        return;
    };
    // A one-pixel line is only crisp when it sits on a device pixel.
    let scale = window.scale_factor();
    let snap = |v: f32| px(((v * scale).round() + 0.5) / scale);
    let mut builder = PathBuilder::stroke(px(1.0));
    let mut points = corners.iter().map(|&(x, y)| point(snap(x), snap(y)));
    let Some(first) = points.next() else {
        return;
    };
    builder.move_to(first);
    for p in points {
        builder.line_to(p);
    }
    builder.close();
    if let Ok(path) = builder.build() {
        window.paint_path(path, color);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(left: f32, right: f32, top: f32) -> Row {
        Row {
            left,
            right,
            top,
            bottom: top + 20.0,
        }
    }

    /// The reference look: one box as wide as the longest line above the last, and a step only at
    /// the last line.
    #[test]
    fn the_box_shares_one_right_edge_and_steps_in_only_for_the_last_line() {
        let rows = [
            row(100.0, 150.0, 0.0),
            row(100.0, 300.0, 20.0),
            row(100.0, 220.0, 40.0),
            row(100.0, 180.0, 60.0),
        ];
        let corners = outline(&rows).unwrap();
        let right = 300.0 + PAD_RIGHT;
        assert_eq!(
            corners,
            vec![
                (100.0 - PAD_LEFT, 0.0),
                (right, 0.0),
                (right, 60.0),
                (180.0 + PAD_RIGHT, 60.0),
                (180.0 + PAD_RIGHT, 80.0),
                (100.0 - PAD_LEFT, 80.0),
            ]
        );
    }

    #[test]
    fn a_last_line_that_is_the_widest_makes_a_plain_rectangle() {
        let rows = [row(0.0, 50.0, 0.0), row(0.0, 90.0, 20.0)];
        let corners = outline(&rows).unwrap();
        assert_eq!(corners.len(), 4);
        assert_eq!(corners[1].0, 90.0 + PAD_RIGHT);
    }

    #[test]
    fn one_line_is_a_rectangle_and_no_lines_is_nothing() {
        assert_eq!(outline(&[row(0.0, 50.0, 0.0)]).unwrap().len(), 4);
        assert_eq!(outline(&[]), None);
    }

    #[test]
    fn the_editors_fallback_rows_are_dropped() {
        // The middle row is the one-pixel answer for a hidden line; the last continues the first.
        let fallback = row(40.0, 41.0, 200.0);
        let rows = visible_run(&[
            (false, row(0.0, 90.0, 0.0)),
            (false, fallback),
            (false, row(0.0, 70.0, 20.0)),
        ]);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].top, 20.0);
    }

    #[test]
    fn an_empty_line_only_counts_when_it_continues_the_run() {
        let rows = visible_run(&[
            (false, row(0.0, 90.0, 0.0)),
            (true, row(0.0, 1.0, 20.0)),
            (true, row(0.0, 1.0, 400.0)),
        ]);
        assert_eq!(rows.len(), 2);
    }

    #[test]
    fn line_ranges_are_utf16_and_follow_the_block() {
        let text = "x\nGET 你好/_search\n{\n}\n";
        let block = 2..text.len();
        // "x\n" is 2 units; "GET 你好/_search" is 14 (two BMP characters count one each).
        assert_eq!(line_ranges(text, block), vec![2..16, 17..18, 19..20]);
    }
}
