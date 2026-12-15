//! The documentation card for the token under the pointer or the caret.
//!
//! The kit draws its own hover popover, but it hangs it from the left edge of the hovered token
//! and exposes neither its position nor its style. On a request line that puts the card over the
//! lines below it. This card is drawn here instead, against the right edge of the outline around
//! the token's request, level with the token when there is room and under it when there is not.
//!
//! The kit still decides when to ask: [`crate::completion::LspHover`] is its hover provider, which
//! it calls for a pointer at rest and for the show-documentation chord. The provider hands the
//! answer to [`HoverCard`] and returns nothing to the kit, so the kit's own popover stays closed.
//! What the kit's popover closed on is closed here too: edits, focus loss, any key, and a pointer
//! that leaves the token and the card.

use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::EditorState;
use gpui_kit::component::link::Link;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::text::{TextView, TextViewStyle};
use gpui_kit::component::{ActiveTheme as _, Sizable as _, ThemeStyled as _};
use gpui_kit::{
    AnyElement, App, AppContext as _, AvailableSpace, Bounds, ClickEvent, Context, Entity,
    InteractiveElement as _, IntoElement, MouseDownEvent, MouseMoveEvent, ParentElement as _,
    Pixels, SharedString, Styled as _, Task, TestSupportExt as _, Window, canvas, deferred, div,
    px, rems,
};
use rust_i18n::t;

use crate::active_frame::{self, HintLabels, Row, to_row};
use crate::docs_page;

/// Where the card is on the way from the summary to the whole page.
#[derive(Clone, PartialEq)]
enum Page {
    /// The summary the engine gave; the page has not been asked for.
    Summary,
    Loading,
    /// The page, prepared for the card.
    Loaded(SharedString),
    /// Why the page could not be had; the summary stays.
    Failed(SharedString),
}

/// What the card shows and which token it belongs to.
#[derive(Clone)]
struct Open {
    /// The token's byte range in the editor's text.
    range: Range<usize>,
    /// The lines of the request the token is in, as UTF-16 ranges, for the outline the card sits
    /// against. Not the caret's request: the pointer can rest on any request.
    request: Vec<Range<usize>>,
    markdown: SharedString,
    /// The reference page the summary ends with, when the docs site can supply it.
    link: Option<String>,
    page: Page,
}

/// The card's state: closed, or open for one token. Owned by the console, written by the hover
/// provider, read by [`overlay`].
pub struct HoverCard {
    open: Option<Open>,
    /// Bumped by every close, so an answer that was asked for before it can be told from one
    /// asked for after it. An edit moves the offsets the answer refers to.
    revision: u64,
    /// Where fetched pages are kept.
    dir: PathBuf,
    /// Made when the first page is wanted: it owns a runtime thread.
    site: Option<Arc<es_client::Client>>,
    loading: Option<Task<()>>,
    /// The editor's inlay hint labels, which the card keeps clear of when it sits by a request.
    hints: HintLabels,
}

/// The address behind the `Open documentation` line an engine summary ends with.
fn link_of(markdown: &str) -> Option<String> {
    let at = markdown.rfind("[Open documentation](")? + "[Open documentation](".len();
    let url = markdown[at..].split(')').next()?;
    (!url.is_empty()).then(|| url.to_string())
}

/// The summary without the closing `Open documentation` line. The card shows that link in its
/// footer, at the bottom right, rather than as the last paragraph of the text.
fn without_link(markdown: &str) -> SharedString {
    let Some(at) = markdown.rfind("[Open documentation](") else {
        return markdown.into();
    };
    markdown[..at].trim_end().into()
}

impl HoverCard {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            open: None,
            revision: 0,
            dir,
            site: None,
            loading: None,
            hints: HintLabels::default(),
        }
    }

    /// The inlay hint labels shared with the editor's provider and the request outline.
    pub fn hints(&self) -> HintLabels {
        self.hints.clone()
    }

    /// Whether the card is open for the token `offset` is in. The provider uses it to leave a
    /// token that is already documented alone instead of asking again on every pause.
    pub fn covers(&self, offset: usize) -> bool {
        self.open
            .as_ref()
            .is_some_and(|o| o.range.contains(&offset))
    }

    /// The revision to hand back to [`Self::show`] with the answer to a question asked now.
    /// Every question gets a new one: an answer asked for before a later question must not
    /// replace the card that later answer opens.
    pub fn begin(&mut self) -> u64 {
        self.revision += 1;
        self.revision
    }

    /// Opens the card for `range`, in the request made of `request` lines, unless it was closed
    /// since `asked_at`.
    pub fn show(
        &mut self,
        asked_at: u64,
        range: Range<usize>,
        request: Vec<Range<usize>>,
        markdown: SharedString,
        cx: &mut Context<Self>,
    ) {
        if asked_at != self.revision {
            return;
        }
        let link = link_of(&markdown);
        self.loading = None;
        self.open = Some(Open {
            range,
            request,
            markdown,
            link,
            page: Page::Summary,
        });
        cx.notify();
    }

    /// Replaces the summary with the whole documentation page, asking the docs site unless the
    /// page was kept. Nothing happens when the card has no page to offer or is already on it.
    pub fn expand(&mut self, cx: &mut Context<Self>) {
        let Some(open) = self.open.as_mut() else {
            return;
        };
        let Some((link, path)) = open
            .link
            .clone()
            .and_then(|l| Some((l.clone(), docs_page::page_path(&l)?)))
        else {
            return;
        };
        if matches!(open.page, Page::Loading | Page::Loaded(_)) {
            return;
        }
        let client = match &self.site {
            Some(client) => client.clone(),
            None => match docs_page::site_client() {
                Ok(client) => {
                    self.site = Some(client.clone());
                    client
                }
                Err(why) => {
                    open.page = Page::Failed(why.into());
                    cx.notify();
                    return;
                }
            },
        };
        open.page = Page::Loading;
        let asked_at = self.revision;
        let work = cx.background_spawn(docs_page::load(self.dir.clone(), client, path));
        self.loading = Some(cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |card, cx| card.finish(asked_at, &link, result, cx));
        }));
        cx.notify();
    }

    /// Takes the answer for the page asked for at `asked_at`, unless the card was closed since.
    fn finish(
        &mut self,
        asked_at: u64,
        link: &str,
        result: Result<String, String>,
        cx: &mut Context<Self>,
    ) {
        if asked_at != self.revision {
            return;
        }
        let Some(open) = self.open.as_mut() else {
            return;
        };
        open.page = match result {
            Ok(raw) => Page::Loaded(docs_page::prepare(&raw, link).into()),
            Err(why) => Page::Failed(why.into()),
        };
        cx.notify();
    }

    /// Closes the card. Quiet when it is already closed, since the pointer asks on every move.
    pub fn close(&mut self, cx: &mut Context<Self>) {
        self.revision += 1;
        self.loading = None;
        if self.open.take().is_some() {
            cx.notify();
        }
    }

    pub fn is_open(&self) -> bool {
        self.open.is_some()
    }

    /// Whether the card shows the whole page.
    #[cfg(test)]
    pub fn is_page(&self) -> bool {
        self.open
            .as_ref()
            .is_some_and(|o| matches!(o.page, Page::Loaded(_)))
    }
}

/// The text of a hover answer, as the kit's popover reads it: every form joins into one markdown
/// string.
pub fn markdown_of(hover: &lsp_types::Hover) -> String {
    use lsp_types::{HoverContents, MarkedString};
    let one = |m: &MarkedString| match m {
        MarkedString::String(s) => s.clone(),
        MarkedString::LanguageString(ls) => ls.value.clone(),
    };
    match &hover.contents {
        HoverContents::Scalar(m) => one(m),
        HoverContents::Array(items) => items.iter().map(one).collect::<Vec<_>>().join("\n\n"),
        HoverContents::Markup(markup) => markup.value.clone(),
    }
}

/// The lines of the request `offset` is in, as the outline counts them: the same resolution the
/// console uses for the caret, so the card sits against the box the request is drawn in.
pub fn request_lines(text: &str, offset: usize) -> Vec<Range<usize>> {
    let spans = es_dsl_core::block_spans(text);
    spans
        .iter()
        .rev()
        .find(|b| offset >= b.start)
        .or_else(|| spans.first())
        .map(|block| active_frame::line_ranges(text, block.clone()))
        .unwrap_or_default()
}

/// Where the card's top-left corner goes, in window coordinates.
///
/// Horizontally the card's left edge sits `inset` right of `frame`, the outline around the request
/// the token is in, so the card reads as a note on that request and not as a panel at the far edge
/// of the editor. Without a frame it is the token's own right edge. When the card does not fit
/// between there and the window's edge it is pushed back inside the window. Vertically it goes
/// level with the token when it ended up clear of the token, so nothing of the request is covered.
/// Otherwise it goes under the token, or above it when there is no room below, and in the end
/// wherever it fits.
pub fn place(
    trigger: Row,
    frame: Option<Row>,
    card: (f32, f32),
    window: Row,
    inset: f32,
) -> (f32, f32) {
    let (w, h) = card;
    let anchor = frame.map_or(trigger.right, |f| f.right.max(trigger.right));
    let x = (anchor + inset)
        .min(window.right - inset - w)
        .max(window.left + inset);
    let y = if x >= trigger.right + inset {
        trigger.top
    } else if trigger.bottom + h + inset <= window.bottom {
        trigger.bottom
    } else if trigger.top - h >= window.top + inset {
        trigger.top - h
    } else {
        trigger.bottom
    };
    let y = y.min(window.bottom - inset - h).max(window.top + inset);
    (x, y)
}

/// What the prepaint pass hands to the paint pass.
struct Prepared {
    card: AnyElement,
    bounds: Bounds<Pixels>,
    trigger: Bounds<Pixels>,
}

/// The overlay to place over the request editor, inside a container that is `relative`. It
/// paints nothing while the card is closed or the token is scrolled out of view.
pub fn overlay(editor: Entity<EditorState>, card: Entity<HoverCard>) -> impl IntoElement {
    let closing = card.clone();
    canvas(
        move |_, window, cx| prepare(&editor, &card, window, cx),
        move |_, prepared, window, cx| {
            if let Some(prepared) = prepared {
                paint(prepared, closing, window, cx);
            }
        },
    )
    .absolute()
    .size_full()
}

fn prepare(
    editor: &Entity<EditorState>,
    card: &Entity<HoverCard>,
    window: &mut Window,
    cx: &mut App,
) -> Option<Prepared> {
    let open = card.read(cx).open.clone()?;
    // The editor answers `None` for a token that is not on screen, which hides the card with it.
    let trigger = editor.read(cx).range_to_bounds(&open.range)?;
    let window_size = window.bounds().size;
    let rem = window.rem_size();
    // The kit's own popover insets by half a rem; so does this one, so the two look alike.
    let inset = rem * 0.5;
    // A whole page wants a wider, taller card than a summary does.
    let (wide, tall) = match open.page {
        Page::Loaded(_) => (48., 32.),
        _ => (32., 20.),
    };
    let width = (rem * wide).min((window_size.width - inset * 2.).max(px(0.)));
    let max_height = (rem * tall).min((window_size.height - inset * 2.).max(px(0.)));
    let footer = footer(&open, card, cx);
    // What the footer takes from the body, so the card as a whole stays within `max_height`.
    let body_height = if footer.is_some() {
        max_height - rem * 2.
    } else {
        max_height
    };
    let (text, mode) = match &open.page {
        Page::Loaded(page) => (page.clone(), 1),
        _ => (without_link(&open.markdown), 0),
    };
    let mut element = deferred(
        div()
            .id("hover-card")
            .test_support()
            .flex_none()
            // The card takes the pointer, so the editor under it does not read it as a hover on
            // the text behind.
            .occlude()
            .font_family(cx.theme().font_family.clone())
            .text_sm()
            .popover_style(cx)
            .shadow_md()
            .w(width)
            .max_h(max_height)
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .child(
                // The scrollbar wraps the body, so the card's rounded edge stays clear of it.
                div()
                    .max_h(body_height)
                    .child(div().p_2().child(markdown_view(text, mode)))
                    .overflow_y_scrollbar(),
            )
            .children(footer),
    )
    .with_priority(gpui_kit::base::POPUP_PRIORITY)
    .into_any_element();
    let size = element.layout_as_root(AvailableSpace::min_size(), window, cx);
    let hints = card.read(cx).hints();
    let frame = active_frame::request_frame(editor, &open.request, &hints, window, cx);
    let (x, y) = place(
        to_row(trigger),
        frame,
        (f32::from(size.width), f32::from(size.height)),
        to_row(Bounds {
            origin: Default::default(),
            size: window_size,
        }),
        f32::from(inset),
    );
    let origin = gpui_kit::point(px(x), px(y));
    window.with_absolute_element_offset(origin, |window| element.prepaint(window, cx));
    Some(Prepared {
        card: element,
        bounds: Bounds { origin, size },
        trigger,
    })
}

fn paint(prepared: Prepared, card: Entity<HoverCard>, window: &mut Window, cx: &mut App) {
    let Prepared {
        card: mut element,
        bounds,
        trigger,
    } = prepared;
    element.paint(window, cx);
    let closing = card.clone();
    window.on_mouse_event(move |event: &MouseDownEvent, _, _, cx| {
        if !bounds.contains(&event.position) {
            closing.update(cx, |card, cx| card.close(cx));
        }
    });
    // Keeping the whole box between the token and the card open lets the pointer cross the gap
    // between them.
    let keep_open = trigger.union(&bounds);
    window.on_mouse_event(move |event: &MouseMoveEvent, _, _, cx| {
        if !keep_open.contains(&event.position) {
            card.update(cx, |card, cx| card.close(cx));
        }
    });
}

/// The line under a summary that leads to the whole page: the button, or how the fetch is going,
/// and the reference page in the bottom right. Nothing once the page is shown, or when the docs
/// site has no page for this token.
fn footer(open: &Open, card: &Entity<HoverCard>, cx: &App) -> Option<AnyElement> {
    open.link.as_deref().and_then(docs_page::page_path)?;
    let muted = cx.theme().muted_foreground;
    let expand = {
        let card = card.clone();
        move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
            card.update(cx, |card, cx| card.expand(cx));
        }
    };
    let (note, button): (Option<SharedString>, Option<SharedString>) = match &open.page {
        Page::Summary => (
            None,
            Some(t!("app.hover.read_full_documentation").to_string().into()),
        ),
        Page::Loading => (
            Some(t!("app.hover.loading_documentation").to_string().into()),
            None,
        ),
        Page::Failed(why) => (
            Some(why.clone()),
            Some(t!("app.hover.try_again").to_string().into()),
        ),
        Page::Loaded(_) => return None,
    };
    Some(
        div()
            .id("hover-card-footer")
            .test_support()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .px_2()
            .pb_2()
            .text_xs()
            .text_color(muted)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .children(button.map(|label| {
                        Button::new("hover-card-expand")
                            .ghost()
                            .xsmall()
                            .icon(IconName::BookOpen)
                            .label(label)
                            .on_click(expand)
                    }))
                    .children(note),
            )
            .children(open.link.as_deref().map(|link| {
                Link::new("hover-card-reference")
                    .href(link)
                    .child(t!("app.hover.open_documentation").to_string())
            }))
            .into_any_element(),
    )
}

/// The answer's markdown in the kit's rich text, with the sizes of the kit's own popover.
fn markdown_view(markdown: SharedString, mode: usize) -> TextView {
    // The mode is in the id so the summary and the page do not share one laid-out text.
    TextView::markdown(("hover-card-text", mode), markdown)
        .style(
            TextViewStyle::default()
                .paragraph_gap(rems(0.5))
                .heading_font_size(|level, rem| match level {
                    1..=3 => rem,
                    4 => rem * 0.9,
                    _ => rem * 0.8,
                }),
        )
        // The documentation link ends the card. Only web addresses open: an empty or relative
        // destination is not a page, and the platform's opener rejects it.
        .on_link_click(|destination, event, _, cx| {
            let activate = match event {
                gpui_kit::ClickEvent::Mouse(click) => matches!(
                    click.up.button,
                    gpui_kit::MouseButton::Left | gpui_kit::MouseButton::Middle
                ),
                gpui_kit::ClickEvent::Keyboard(_) => true,
                gpui_kit::ClickEvent::Touch(click) => !click.long_press,
            };
            if activate
                && (destination.starts_with("https://") || destination.starts_with("http://"))
            {
                cx.open_url(destination);
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each question gets its own revision, so an answer for an earlier token cannot replace the
    /// card a later question opened.
    #[gpui_kit::test]
    fn only_the_latest_question_can_open_the_card(cx: &mut gpui_kit::TestAppContext) {
        let card = cx.new(|_| HoverCard::new(PathBuf::new()));
        let (first, second) = cx.update(|cx| {
            card.update(cx, |card, _| {
                let first = card.begin();
                let second = card.begin();
                (first, second)
            })
        });
        card.update(cx, |card, cx| {
            card.show(first, 0..1, Vec::new(), "first".into(), cx);
            assert!(!card.is_open(), "the older answer is dropped");
            card.show(second, 0..2, Vec::new(), "second".into(), cx);
            assert!(card.is_open());
            assert!(card.covers(1), "the latest answer owns the card");
        });

        let stale = card.update(cx, |card, _| card.begin());
        card.update(cx, |card, cx| card.close(cx));
        card.update(cx, |card, cx| {
            card.show(stale, 0..2, Vec::new(), "stale".into(), cx);
            assert!(!card.is_open(), "a closed card stays closed");
        });
    }

    fn token(left: f32, right: f32, top: f32) -> Row {
        Row {
            left,
            right,
            top,
            bottom: top + 20.0,
        }
    }

    fn window() -> Row {
        Row {
            left: 0.0,
            right: 1200.0,
            top: 0.0,
            bottom: 800.0,
        }
    }

    /// The outline around the token's request: its right edge is what the card sits against.
    fn frame() -> Row {
        Row {
            left: 80.0,
            right: 580.0,
            top: 50.0,
            bottom: 300.0,
        }
    }

    #[test]
    fn the_card_sits_against_the_right_edge_of_the_requests_outline() {
        let (x, y) = place(
            token(150.0, 400.0, 80.0),
            Some(frame()),
            (500.0, 200.0),
            window(),
            8.0,
        );
        assert_eq!(x, 580.0 + 8.0);
        assert_eq!(y, 80.0);
    }

    #[test]
    fn without_an_outline_the_card_sits_against_the_token() {
        let (x, y) = place(
            token(150.0, 400.0, 80.0),
            None,
            (500.0, 200.0),
            window(),
            8.0,
        );
        assert_eq!(x, 400.0 + 8.0);
        assert_eq!(y, 80.0);
    }

    #[test]
    fn a_card_that_does_not_fit_beside_the_outline_goes_below_the_token() {
        let wide = Row {
            right: 900.0,
            ..frame()
        };
        let (x, y) = place(
            token(150.0, 800.0, 80.0),
            Some(wide),
            (500.0, 200.0),
            window(),
            8.0,
        );
        // Pushed back inside the window, which puts it over the token's end: so it drops below.
        assert_eq!(x, 1200.0 - 8.0 - 500.0);
        assert_eq!(y, 100.0);
    }

    #[test]
    fn with_no_room_below_the_card_goes_above() {
        let wide = Row {
            right: 900.0,
            ..frame()
        };
        let (_, y) = place(
            token(150.0, 800.0, 700.0),
            Some(wide),
            (500.0, 200.0),
            window(),
            8.0,
        );
        assert_eq!(y, 500.0);
    }

    #[test]
    fn the_card_stays_inside_the_window_vertically() {
        let (_, y) = place(
            token(150.0, 400.0, 790.0),
            Some(frame()),
            (500.0, 200.0),
            window(),
            8.0,
        );
        assert_eq!(y, 800.0 - 8.0 - 200.0);
    }

    #[test]
    fn the_closing_link_leaves_the_summary_for_the_footer() {
        let summary = "**match**\n\nMatches.\n\n[Open documentation](https://docs/x)";
        assert_eq!(link_of(summary).as_deref(), Some("https://docs/x"));
        assert_eq!(without_link(summary), "**match**\n\nMatches.");
        assert_eq!(
            without_link("**match**\n\nMatches."),
            "**match**\n\nMatches."
        );
    }

    #[test]
    fn every_answer_form_is_one_markdown_string() {
        use lsp_types::{
            Hover, HoverContents, LanguageString, MarkedString, MarkupContent, MarkupKind,
        };
        let hover = |contents| Hover {
            contents,
            range: None,
        };
        assert_eq!(
            markdown_of(&hover(HoverContents::Markup(MarkupContent {
                kind: MarkupKind::Markdown,
                value: "**a**".into(),
            }))),
            "**a**"
        );
        assert_eq!(
            markdown_of(&hover(HoverContents::Scalar(MarkedString::String(
                "x".into()
            )))),
            "x"
        );
        assert_eq!(
            markdown_of(&hover(HoverContents::Array(vec![
                MarkedString::String("x".into()),
                MarkedString::LanguageString(LanguageString {
                    language: "json".into(),
                    value: "{}".into(),
                }),
            ]))),
            "x\n\n{}"
        );
    }
}
