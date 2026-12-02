//! Syntax colors and per-request bars for the console editor. The editor has no console grammar,
//! so the spans come from `es-dsl-core` and are laid over the text as decorations.

use std::cell::RefCell;
use std::ops::Range;

use es_dsl_core::{Token, json_tokens, tokens};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::input::{
    EditorState, RangeDecoration, RangeDecorationCollection, RangeDecorationStyle, TextDecoration,
    TextDecorationCollection,
};
use gpui_kit::{App, Entity, FontWeight, HighlightStyle, Hsla, rgb};

pub struct Paint {
    colors: TextDecorationCollection,
    /// A tint behind the request the cursor is in.
    active: RangeDecorationCollection,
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

/// The editor's style for `token`. Shared with surfaces that show a request line outside the
/// editor — the title bar's crumb — so both read the same instead of one flat string.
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
            active: state.create_range_decorations_collection(Vec::new(), cx),
        })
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
                TextDecoration::new(range, style(token, dark))
            })
            .collect();
        self.colors.set(colors, cx);
    }

    /// Tints `block`, or clears the tint. Callers skip unchanged ranges: setting notifies the editor.
    /// A frame would follow each line's own width and step along the request's ragged right edge,
    /// so the request is filled instead; the purple is light enough to sit behind the text colors.
    pub fn set_active(&self, block: Option<Range<usize>>, cx: &mut App) {
        let alpha = if cx.theme().is_dark() { 0.18 } else { 0.10 };
        let color = Hsla::from(rgb(0x8B5CF6)).opacity(alpha);
        let tint = block.map(|r| {
            RangeDecoration::new(r)
                .with_style(RangeDecorationStyle::Fill)
                .with_color(color)
        });
        self.active.set(tint.into_iter().collect(), cx);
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
    /// the light one as published, must not make any role unreadable.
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
}
