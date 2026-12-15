//! Syntax colors and per-request bars for the console editor. The editor has no console grammar,
//! so the spans come from `es-dsl-core` and are laid over the text as decorations.

use std::cell::RefCell;
use std::ops::Range;

use es_dsl_core::{Token, json_tokens, tokens};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::input::{EditorState, TextDecoration, TextDecorationCollection};
use gpui_kit::{AnyElement, App, Entity, FontWeight, HighlightStyle, Hsla, IntoElement, rgb};

use crate::active_frame::{self, HintLabels, Lines, Starts};

pub struct Paint {
    colors: TextDecorationCollection,
    editor: Entity<EditorState>,
    /// The lines of the request the cursor is in, for [`crate::active_frame::overlay`].
    frame: Lines,
    /// The first line of every request, where its run control goes.
    starts: Starts,
    /// The inlay hint labels the outline has to leave room for.
    hints: HintLabels,
    /// A response body: plain JSON, with no request lines.
    json_only: bool,
    /// Keys the user chose, from the last schema-aware pass; they lag edits until the next one.
    custom: RefCell<Vec<(Range<usize>, Token)>>,
}

/// Kibana Console's roles (method accent, url accent-secondary, keys danger, values primary, numbers
/// accent). The light values are Borealis's `*100` text colors as published. The dark values start
/// from its `*60` colors but are pulled toward grey: at full saturation, six hues of the same
/// brightness on a near-black ground vibrate and none of them leads. Hues keep their roles; each
/// stays above 4.5:1 against the panel (see the test).
/// Fixed rather than taken from the theme's accents, which are tuned for UI chrome.
pub fn color(token: Token, dark: bool) -> Hsla {
    rgb(hex(token, dark)).into()
}

/// [`color`] as `0xRRGGBB`, so the palette can be checked without a window.
fn hex(token: Token, dark: bool) -> u32 {
    let (d, l) = match token {
        Token::Method | Token::Number => (DARK_PINK, 0xA11262),
        Token::Target => (DARK_GOLD, 0x825803),
        Token::Endpoint => (DARK_TEAL, 0x047471),
        Token::Query => (DARK_SLATE, 0x516381),
        Token::Key => (DARK_CORAL, 0xA71627),
        Token::Property => (DARK_VIOLET, 0x6F42C1),
        Token::Field => (DARK_GREEN, 0x09724D),
        Token::String | Token::Keyword => (DARK_BLUE, 0x1750BA),
    };
    if dark { d } else { l }
}

const DARK_PINK: u32 = 0xE48BB0;
const DARK_GOLD: u32 = 0xE3C98B;
const DARK_TEAL: u32 = 0x62C3BE;
const DARK_SLATE: u32 = 0x9DA9BE;
const DARK_CORAL: u32 = 0xE8847E;
const DARK_VIOLET: u32 = 0xB9A1EC;
const DARK_GREEN: u32 = 0x57BF9C;
const DARK_BLUE: u32 = 0x7DAAEE;

/// Postman's colors for the request verbs, used everywhere a method is shown: the editor's request
/// lines, the title bar's crumb and the history list. The light values are Postman's; Postman
/// publishes no dark palette, so the dark values keep each hue and lift its lightness to stay
/// readable on a near-black ground. `None` for text that is not an upper-case method.
pub fn method_color(method: &str, dark: bool) -> Option<Hsla> {
    method_hex(method, dark).map(|hex| rgb(hex).into())
}

/// [`method_color`] as `0xRRGGBB`, so the palette can be checked without a window.
fn method_hex(method: &str, dark: bool) -> Option<u32> {
    let (light, dark_value) = match method {
        "GET" => (0x0CBB52, 0x35D07F),
        "POST" => (0xB07800, 0xE0A93A),
        "PUT" => (0x0265D2, 0x4C9BF5),
        "PATCH" => (0x7C3FBF, 0xB183E8),
        "DELETE" => (0xD92D20, 0xF26D62),
        // Postman does not color HEAD and OPTIONS; teal and grey are the common approximations.
        "HEAD" => (0x0E7C86, 0x3FB6C0),
        "OPTIONS" | "TRACE" | "CONNECT" => (0x6B7280, 0x9CA3AF),
        _ => return None,
    };
    Some(if dark { dark_value } else { light })
}

/// Whether `method` is one the request display colors, so a crumb only badges real verbs.
pub fn is_method(method: &str) -> bool {
    method_color(method, false).is_some()
}

/// The editor's style for `token`: its palette color, plus the weight each class leads with.
/// Method spans are recolored by [`method_color`] in [`Paint::refresh`]; the color here is only
/// their fallback.
pub fn style(token: Token, dark: bool) -> HighlightStyle {
    HighlightStyle {
        color: Some(color(token, dark)),
        font_weight: match token {
            Token::Method => Some(FontWeight::BOLD),
            Token::Endpoint | Token::Property => Some(FontWeight::MEDIUM),
            _ => None,
        },
        ..Default::default()
    }
}

impl Paint {
    pub fn new(editor: &Entity<EditorState>, json_only: bool, cx: &mut App) -> Self {
        editor.update(cx, |state, cx| Self {
            json_only,
            custom: RefCell::default(),
            colors: state.create_decorations_collection(Vec::new(), cx),
            editor: editor.clone(),
            frame: Lines::default(),
            starts: Starts::default(),
            hints: HintLabels::default(),
        })
    }

    /// Shares the labels of the editor's inlay hints, which the outline measures.
    pub fn with_hints(mut self, hints: HintLabels) -> Self {
        self.hints = hints;
        self
    }

    /// The outline over the editor, with one of `leads` in the gutter on the first line of each
    /// request (in the order of [`Self::set_requests`]) and `footer`, when there is one, below the
    /// outline; place it in a `relative` container with the editor and the room they need above
    /// the first line and below the last.
    pub fn frame_overlay(
        &self,
        leads: Vec<AnyElement>,
        footer: Option<AnyElement>,
    ) -> impl IntoElement + use<> {
        active_frame::overlay(
            self.editor.clone(),
            (self.frame.clone(), self.starts.clone()),
            self.hints.clone(),
            leads,
            footer,
        )
    }

    /// Records where the requests of `text` start (byte offsets of their request lines), so the
    /// overlay can place a control on each. Callers skip unchanged starts: this notifies the
    /// editor so the controls are placed again.
    pub fn set_requests(&self, starts: &[usize], text: &str, cx: &mut App) {
        *self.starts.borrow_mut() = starts
            .iter()
            .map(|&start| active_frame::first_line(text, start))
            .collect();
        self.editor.update(cx, |_, cx| cx.notify());
    }

    /// Records the schema's classes of keys and repaints.
    pub fn set_custom(&self, text: &str, custom: Vec<(Range<usize>, Token)>, cx: &mut App) {
        *self.custom.borrow_mut() = custom;
        self.refresh(text, cx);
    }

    /// Recomputes every span; call after each edit (the ranges would follow edits, but not re-classify).
    pub fn refresh(&self, text: &str, cx: &mut App) {
        let theme = cx.theme();
        let dark = theme.is_dark();
        let custom = self.custom.borrow();
        let spans = if self.json_only {
            json_tokens(text)
        } else {
            tokens(text)
        };
        let colors = spans
            .into_iter()
            .map(|(range, token)| {
                let token = match custom.binary_search_by_key(&range.start, |(r, _)| r.start) {
                    Ok(i) if token == Token::Key && custom[i].0.end == range.end => custom[i].1,
                    _ => token,
                };
                let mut text_style = style(token, dark);
                // The method is the one span whose color depends on the word, not only its class:
                // the crumb and the history list color each verb from the same Postman palette, so
                // the request line reads as the same request. The engine accepts lower case.
                if token == Token::Method
                    && let Some(color) = text
                        .get(range.clone())
                        .and_then(|method| method_color(&method.to_ascii_uppercase(), dark))
                {
                    text_style.color = Some(color);
                }
                TextDecoration::new(range, text_style)
            })
            .collect();
        self.colors.set(colors, cx);
    }

    /// Marks `block` (a byte range of `text`) as the request the caret is in, or clears it. Callers
    /// skip unchanged blocks: this notifies the editor so the outline repaints.
    ///
    /// The outline is a hairline, not a fill: a fill, saturated or not, became the loudest thing in
    /// the editor and muddied the syntax colors over it. See [`crate::active_frame`] for why it is
    /// painted over the editor instead of using the kit's range frame.
    pub fn set_active(&self, block: Option<Range<usize>>, text: &str, cx: &mut App) {
        *self.frame.borrow_mut() = block.map(|b| active_frame::line_ranges(text, b));
        self.editor.update(cx, |_, cx| cx.notify());
    }
}

/// WCAG contrast ratio of two sRGB `0xRRGGBB` colors.
#[cfg(test)]
pub(crate) fn contrast(a: u32, b: u32) -> f32 {
    let luminance = |hex: u32| {
        let channel = |shift: u32| {
            let c = ((hex >> shift) & 0xFF) as f32 / 255.0;
            if c <= 0.03928 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(16) + 0.7152 * channel(8) + 0.0722 * channel(0)
    };
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// The extreme grounds text can sit on, where contrast is lowest: in dark mode the active line
/// over the panel with the request outline's lift; in light mode the window ground, which is a
/// shade darker than the white panel.
#[cfg(test)]
pub(crate) const DARK_LIGHTEST_GROUND: u32 = 0x262626;
#[cfg(test)]
pub(crate) const LIGHT_DARKEST_GROUND: u32 = 0xF2F2F2;

#[cfg(test)]
mod tests {
    use super::*;

    /// Every role stays readable (AA, 4.5:1) in both modes. Softening the dark palette, or taking
    /// the light one as published, must not make any role unreadable. Method spans are colored
    /// per verb instead; this covers their fallback.
    #[test]
    fn every_syntax_color_stays_readable_in_both_modes() {
        let tokens = [
            Token::Method,
            Token::Target,
            Token::Endpoint,
            Token::Query,
            Token::Key,
            Token::Property,
            Token::Field,
            Token::String,
            Token::Number,
            Token::Keyword,
        ];
        for token in tokens {
            for (dark, ground) in [(true, DARK_LIGHTEST_GROUND), (false, LIGHT_DARKEST_GROUND)] {
                let ratio = contrast(hex(token, dark), ground);
                assert!(
                    ratio >= 4.5,
                    "{token:?} is {ratio:.2}:1 in {} mode, below AA",
                    if dark { "dark" } else { "light" }
                );
            }
        }
    }

    /// The verbs use Postman's published light palette, so the editor, the crumb and the history
    /// list cannot drift apart. Postman's light GET, POST and DELETE are below AA on white — that
    /// is Postman's trade-off, kept as published. The invented dark values must still read.
    #[test]
    fn method_colors_are_postmans_and_read_in_dark_mode() {
        let published = [
            ("GET", 0x0CBB52),
            ("POST", 0xB07800),
            ("PUT", 0x0265D2),
            ("PATCH", 0x7C3FBF),
            ("DELETE", 0xD92D20),
        ];
        for (method, hex) in published {
            assert_eq!(
                method_hex(method, false),
                Some(hex),
                "{method} left Postman's palette"
            );
        }
        for method in ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD"] {
            let ratio = contrast(method_hex(method, true).unwrap(), DARK_LIGHTEST_GROUND);
            assert!(ratio >= 4.5, "{method} is {ratio:.2}:1 in dark mode");
        }
        assert_eq!(method_hex("post", false), None, "methods are upper case");
        assert_eq!(method_hex("BREW", false), None);
    }
}
