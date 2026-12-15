//! The outline around the request the caret is in.
//!
//! The kit can frame a range, but it traces the union of the lines' text rectangles, so the right
//! edge steps with every line's length and hugs the text. The outline wanted here is one box as
//! wide as the longest line, stepping in only for the last line, with some room around the text.
//! That is not a shape the kit draws, so it is painted over the editor from positions the editor
//! reports itself (`bounds_for_range`, the call that places IME candidates). Asking the editor
//! keeps the box right under scrolling, folding and resizing without duplicating its layout.
//!
//! The request's run control sits on the same outline: [`overlay`] places a `lead` element in the
//! editor's gutter icon column, on the request's first line, so the command is at the request it
//! acts on. The JSON path at the caret is docked below the box. Both are prepainted in the same pass
//! that measures the lines, so they follow the box within one frame while scrolling.

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::input::EditorState;
use gpui_kit::{
    AnyElement, App, AvailableSpace, Bounds, Entity, EntityInputHandler as _, Hsla, IntoElement,
    PathBuilder, Pixels, SharedString, Styled as _, Window, canvas, point, px, rgb, size,
};

/// The request's lines as UTF-16 ranges, which is what the editor's position queries take. Shared
/// between [`crate::paint::Paint`], which sets it, and the overlay, which reads it each frame.
pub type Lines = Rc<RefCell<Option<Vec<Range<usize>>>>>;

/// The first line of every request in the editor as a UTF-16 range, in document order. The run
/// control of each request is placed on its line; shared between [`crate::paint::Paint`], which
/// sets it, and the overlay, which reads it each frame.
pub type Starts = Rc<RefCell<Vec<Range<usize>>>>;

/// The UTF-16 range of the line of `text` that starts at byte `start`, without its newline.
pub fn first_line(text: &str, start: usize) -> Range<usize> {
    let end = text.get(start..).map_or(start, |rest| {
        start + rest.find('\n').map_or(rest.len(), |at| at + 1)
    });
    line_ranges(text, start..end)
        .into_iter()
        .next()
        .unwrap_or(0..0)
}

/// The labels of the editor's inlay hints, as (UTF-16 offset, label). The editor draws a hint past
/// the end of its line's text and does not count it in the line's measured bounds, so the outline
/// adds the labels' widths itself or the hint would stick out of the box.
pub type HintLabels = Rc<RefCell<Vec<(usize, SharedString)>>>;

/// How far the hints placed within `line` (a UTF-16 range) extend the line's drawn width.
fn hint_width(hints: &HintLabels, line: &Range<usize>, window: &mut Window) -> f32 {
    let hints = hints.borrow();
    let mut inside = hints
        .iter()
        .filter(|(at, _)| line.contains(at) || *at == line.end)
        .peekable();
    if inside.peek().is_none() {
        return 0.0;
    }
    // The editor shapes its hints in the window's text style at the editor's font size.
    let style = window.text_style();
    let font_size = style.font_size.to_pixels(window.rem_size());
    inside
        .map(|(_, label)| {
            let run = style.to_run(label.len());
            let shaped = window
                .text_system()
                .shape_line(label.clone(), font_size, &[run], None);
            f32::from(shaped.width)
        })
        .sum()
}

/// Room between the text and the outline, in logical pixels. The right side is wider because the
/// text ends ragged there; on the left the text starts at a fixed column.
const PAD_LEFT: f32 = 6.0;
const PAD_RIGHT: f32 = 10.0;

/// The editor's left padding in code-editor mode, in logical pixels: the gutter starts this far in
/// from the editor's left edge (the kit's `input_px` for the small size, capped at 6).
const GUTTER_PAD_LEFT: f32 = 6.0;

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

/// The box that contains every corner of an outline.
fn bounding_row(corners: &[(f32, f32)]) -> Row {
    let fold = |pick: fn(&(f32, f32)) -> f32, init: f32, f: fn(f32, f32) -> f32| {
        corners.iter().map(pick).fold(init, f)
    };
    Row {
        left: fold(|c| c.0, f32::INFINITY, f32::min),
        right: fold(|c| c.0, f32::NEG_INFINITY, f32::max),
        top: fold(|c| c.1, f32::INFINITY, f32::min),
        bottom: fold(|c| c.1, f32::NEG_INFINITY, f32::max),
    }
}

/// Where the top-left corner of a `lead` element of `tool` (width, height) goes, in window
/// coordinates: centered on the gutter's icon column, which the kit lays out as `0.8` line heights
/// with the icon `0.6` line heights wide against the column's right side, and vertically centered
/// on `first`, the request's first line. `view` is the area the overlay covers, whose left edge is
/// the editor's.
pub fn lead_slot(first: Row, tool: (f32, f32), view: Row) -> (f32, f32) {
    let (w, h) = tool;
    let line = first.bottom - first.top;
    let center = view.left + GUTTER_PAD_LEFT + line * 0.5;
    (center - w / 2.0, first.top + (line - h) / 2.0)
}

/// Where the top-left corner of a footer of `tool` (width, height) goes, in window coordinates:
/// hanging from the outline's bottom edge, left edges aligned. The mirror of [`dock`]: the footer never leaves
/// `view`, so the room reserved below the last line is the highest it can go.
pub fn dock_below(frame: Row, tool: (f32, f32), view: Row) -> (f32, f32) {
    let (w, h) = tool;
    let x = frame.left.min(view.right - w).max(view.left);
    // No gap: the footer hangs from the outline and shares its bottom edge.
    let y = frame.bottom.min(view.bottom - h);
    (x, y)
}

/// What the prepaint pass hands to the paint pass: the outline, if the caret is in a request, with
/// the leads and the footer already placed.
struct Prepared {
    corners: Option<Vec<(f32, f32)>>,
    leads: Vec<AnyElement>,
    footer: Option<AnyElement>,
}

/// The overlay to place over the request editor, inside a container that is `relative`.
/// `leads` holds one element per request, in the order of [`Starts`]; each is shown in the gutter
/// on its request's first line while that line is on screen, whether or not the caret is in the
/// request, and not at all otherwise. `footer` is shown below the outline of the request the caret
/// is in, and only then. The overlay covers the whole container, so the container decides how far
/// above the first line and below the last line they may go.
pub fn overlay(
    editor: Entity<EditorState>,
    (lines, starts): (Lines, Starts),
    hints: HintLabels,
    leads: Vec<AnyElement>,
    footer: Option<AnyElement>,
) -> impl IntoElement {
    canvas(
        move |bounds, window, cx| {
            prepare(
                bounds,
                &editor,
                (&lines, &starts, &hints),
                leads,
                footer,
                window,
                cx,
            )
        },
        |_, prepared, window, cx| paint(prepared, window, cx),
    )
    .absolute()
    .size_full()
}

pub fn to_row(b: Bounds<Pixels>) -> Row {
    Row {
        left: f32::from(b.left()),
        right: f32::from(b.right()),
        top: f32::from(b.top()),
        bottom: f32::from(b.bottom()),
    }
}

/// The request's visible lines in window coordinates.
fn measure_rows(
    editor: &Entity<EditorState>,
    lines: &[Range<usize>],
    hints: &HintLabels,
    window: &mut Window,
    cx: &mut App,
) -> Vec<Row> {
    let candidates: Vec<(bool, Row)> = editor.update(cx, |state, cx| {
        let Some(at) = state.text_bounds() else {
            return Vec::new();
        };
        lines
            .iter()
            .filter_map(|range| {
                let b = state.bounds_for_range(range.clone(), at, window, cx)?;
                let mut row = to_row(b);
                // A fallback row is recognised by its width, so only a real one is widened.
                if row.right - row.left > 1.5 {
                    row.right += hint_width(hints, range, window);
                }
                Some((range.is_empty(), row))
            })
            .collect()
    });
    visible_run(&candidates)
}

/// Where each request's first line is on screen, in window coordinates, in the order of `starts`.
/// `None` for a line the editor is not showing: scrolled out, inside a fold, or only partly inside
/// the text area, where a control placed on it would be drawn over the area's edge.
fn measure_firsts(
    editor: &Entity<EditorState>,
    starts: &[Range<usize>],
    window: &mut Window,
    cx: &mut App,
) -> Vec<Option<Row>> {
    editor.update(cx, |state, cx| {
        let Some(at) = state.text_bounds() else {
            return vec![None; starts.len()];
        };
        let area = to_row(at);
        starts
            .iter()
            .map(|range| {
                let row = to_row(state.bounds_for_range(range.clone(), at, window, cx)?);
                // The editor answers a line it is not showing with a one-pixel row at the caret.
                let shown = row.right - row.left > 1.5
                    && row.top >= area.top - 0.5
                    && row.bottom <= area.bottom + 0.5;
                shown.then_some(row)
            })
            .collect()
    })
}

/// The corners of the outline around the request's visible lines, in window coordinates.
fn measure(
    editor: &Entity<EditorState>,
    lines: &[Range<usize>],
    hints: &HintLabels,
    window: &mut Window,
    cx: &mut App,
) -> Option<Vec<(f32, f32)>> {
    outline(&measure_rows(editor, lines, hints, window, cx))
}

/// The box around a request's `lines`, in window coordinates, as the outline draws it. `None`
/// while the request is scrolled out of view. Other overlays use it to sit against the request.
pub fn request_frame(
    editor: &Entity<EditorState>,
    lines: &[Range<usize>],
    hints: &HintLabels,
    window: &mut Window,
    cx: &mut App,
) -> Option<Row> {
    measure(editor, lines, hints, window, cx).map(|corners| bounding_row(&corners))
}

/// Measures the lines and places the leads and the footer. This runs in prepaint, after the
/// editor's own prepaint has stored this frame's layout, and before paint, because their buttons
/// register their hit areas while being prepainted.
fn prepare(
    view: Bounds<Pixels>,
    editor: &Entity<EditorState>,
    (lines, starts, hints): (&Lines, &Starts, &HintLabels),
    leads: Vec<AnyElement>,
    mut footer: Option<AnyElement>,
    window: &mut Window,
    cx: &mut App,
) -> Prepared {
    let firsts = measure_firsts(editor, &starts.borrow(), window, cx);
    let mut placed = Vec::new();
    // A lead without a line on screen is dropped, not painted: its hit area would sit at the
    // wrong line. A lead without a start (the lists are out of step for a frame) is dropped too.
    for (mut lead, first) in leads.into_iter().zip(firsts) {
        let Some(first) = first else { continue };
        let measured = lead.layout_as_root(
            size(AvailableSpace::MinContent, AvailableSpace::MinContent),
            window,
            cx,
        );
        let (x, y) = lead_slot(
            first,
            (f32::from(measured.width), f32::from(measured.height)),
            to_row(view),
        );
        lead.prepaint_at(point(px(x), px(y)), window, cx);
        placed.push(lead);
    }
    let corners = lines.borrow().clone().and_then(|lines| {
        let rows = measure_rows(editor, &lines, hints, window, cx);
        outline(&rows)
    });
    match (footer.as_mut(), corners.as_deref()) {
        (Some(footer), Some(corners)) => {
            let measured = footer.layout_as_root(
                size(AvailableSpace::MinContent, AvailableSpace::MinContent),
                window,
                cx,
            );
            let (x, y) = dock_below(
                bounding_row(corners),
                (f32::from(measured.width), f32::from(measured.height)),
                to_row(view),
            );
            footer.prepaint_at(point(px(x), px(y)), window, cx);
        }
        // Without an outline there is nothing to hang from.
        _ => footer = None,
    }
    Prepared {
        corners,
        leads: placed,
        footer,
    }
}

fn paint(prepared: Prepared, window: &mut Window, cx: &mut App) {
    let Prepared {
        corners,
        leads,
        footer,
    } = prepared;
    if let Some(corners) = corners {
        let color: Hsla = if cx.theme().is_dark() {
            Hsla::from(rgb(0xFFFFFF)).opacity(0.22)
        } else {
            Hsla::from(rgb(0x000000)).opacity(0.22)
        };
        // A one-pixel line is only crisp when it sits on a device pixel.
        let scale = window.scale_factor();
        let snap = |v: f32| px(((v * scale).round() + 0.5) / scale);
        let mut builder = PathBuilder::stroke(px(1.0));
        let mut points = corners.iter().map(|&(x, y)| point(snap(x), snap(y)));
        if let Some(first) = points.next() {
            builder.move_to(first);
            for p in points {
                builder.line_to(p);
            }
            builder.close();
            if let Ok(path) = builder.build() {
                window.paint_path(path, color);
            }
        }
    }
    for mut lead in leads {
        lead.paint(window, cx);
    }
    if let Some(mut footer) = footer {
        footer.paint(window, cx);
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

    fn view() -> Row {
        Row {
            left: 0.0,
            right: 800.0,
            top: 100.0,
            bottom: 600.0,
        }
    }

    #[test]
    fn the_lead_is_centered_in_the_icon_column_on_the_first_line() {
        let first = Row {
            left: 94.0,
            right: 410.0,
            top: 300.0,
            bottom: 320.0,
        };
        // Column center: 0 + 6 + 0.5 * 20 = 16. A 16 x 16 control is centered on it and on the line.
        let (x, y) = lead_slot(first, (16.0, 16.0), view());
        assert_eq!(x, 16.0 - 8.0);
        assert_eq!(y, 302.0);
    }

    #[test]
    fn the_footer_sits_below_the_outline_with_the_left_edges_aligned() {
        let frame = Row {
            left: 94.0,
            right: 410.0,
            top: 300.0,
            bottom: 400.0,
        };
        let (x, y) = dock_below(frame, (120.0, 20.0), view());
        assert_eq!(x, 94.0);
        assert_eq!(y, 400.0);
    }

    #[test]
    fn the_footer_never_leaves_the_overlay() {
        // A frame so close to the bottom that the footer would stick out; and one so far right that
        // it would run off the other side.
        let near_bottom = Row {
            left: 94.0,
            right: 410.0,
            top: 500.0,
            bottom: 595.0,
        };
        assert_eq!(
            dock_below(near_bottom, (120.0, 20.0), view()).1,
            600.0 - 20.0
        );
        let far_right = Row {
            left: 790.0,
            ..near_bottom
        };
        assert_eq!(
            dock_below(far_right, (120.0, 20.0), view()).0,
            800.0 - 120.0
        );
    }

    #[test]
    fn the_bounding_row_spans_a_stepped_outline() {
        let corners = outline(&[row(100.0, 300.0, 0.0), row(100.0, 180.0, 20.0)]).unwrap();
        let b = bounding_row(&corners);
        assert_eq!(
            (b.left, b.right, b.top, b.bottom),
            (100.0 - PAD_LEFT, 300.0 + PAD_RIGHT, 0.0, 40.0)
        );
    }

    #[test]
    fn the_first_line_is_utf16_and_stops_at_the_newline() {
        let text = "x\nGET 你好/_search\n{\n}\nPOST b\n";
        let at = text.find("GET").unwrap();
        // "x\n" is 2 units; the URL line is 14 (two BMP characters count one each).
        assert_eq!(first_line(text, at), 2..16);
        let post = text.find("POST").unwrap();
        assert_eq!(first_line(text, post), 21..27);
        // A start past the end is not a line.
        assert_eq!(first_line(text, text.len() + 5), 0..0);
    }

    #[test]
    fn line_ranges_are_utf16_and_follow_the_block() {
        let text = "x\nGET 你好/_search\n{\n}\n";
        let block = 2..text.len();
        // "x\n" is 2 units; "GET 你好/_search" is 14 (two BMP characters count one each).
        assert_eq!(line_ranges(text, block), vec![2..16, 17..18, 19..20]);
    }
}
