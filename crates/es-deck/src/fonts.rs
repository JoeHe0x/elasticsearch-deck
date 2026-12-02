//! Bundled typefaces. The kit's defaults (`.SystemUIFont` and Consolas on Windows) are hinted
//! system faces that look thin and uneven next to a modern UI face; Geist (SIL OFL 1.1, see
//! `assets/fonts/OFL.txt`) gives the same crisp, even texture on every platform.
//!
//! Only static instances are embedded. A variable font would be smaller, but whether the
//! DirectWrite and Core Text backends select weights from its axes is not something to rely on.

use std::borrow::Cow;

use gpui_kit::{App, SharedString};

/// The UI face. CJK text is not in it and falls back to the platform's CJK font.
pub const SANS: &str = "Geist";
/// The face for code, identifiers and aligned numbers.
pub const MONO: &str = "Geist Mono";

/// Every weight the app asks for: `FontWeight::NORMAL`, `MEDIUM`, `SEMIBOLD` and `BOLD`.
const FILES: [&[u8]; 8] = [
    include_bytes!("../assets/fonts/Geist-Regular.ttf"),
    include_bytes!("../assets/fonts/Geist-Medium.ttf"),
    include_bytes!("../assets/fonts/Geist-SemiBold.ttf"),
    include_bytes!("../assets/fonts/Geist-Bold.ttf"),
    include_bytes!("../assets/fonts/GeistMono-Regular.ttf"),
    include_bytes!("../assets/fonts/GeistMono-Medium.ttf"),
    include_bytes!("../assets/fonts/GeistMono-SemiBold.ttf"),
    include_bytes!("../assets/fonts/GeistMono-Bold.ttf"),
];

/// Registers the faces with the text system. A refusal is reported and otherwise ignored: the
/// theme then keeps its defaults, see [`families`].
pub fn install(cx: &App) {
    let fonts = FILES.iter().map(|bytes| Cow::Borrowed(*bytes)).collect();
    if let Err(error) = cx.text_system().add_fonts(fonts) {
        eprintln!("cannot register the bundled fonts: {error}");
    }
}

/// The families the theme should name. `None` when the text system does not list them, because
/// naming a family that is not there would send every lookup to an arbitrary fallback.
pub fn families(cx: &App) -> Option<(SharedString, SharedString)> {
    let names = cx.text_system().all_font_names();
    let has = |family: &str| names.iter().any(|name| name == family);
    (has(SANS) && has(MONO)).then(|| (SANS.into(), MONO.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A truncated or mis-copied file would only show up as a missing weight at runtime, so the
    /// sfnt header of every embedded file is checked.
    #[test]
    fn every_embedded_file_is_a_truetype_font() {
        for (index, bytes) in FILES.iter().enumerate() {
            assert!(bytes.len() > 100_000, "file {index} is truncated");
            assert_eq!(&bytes[..4], &[0, 1, 0, 0], "file {index} is not TrueType");
        }
    }
}
