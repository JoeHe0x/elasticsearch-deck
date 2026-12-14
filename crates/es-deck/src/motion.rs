//! Motion for the app's own surfaces, where no kit component supplies it.
//!
//! Only the document side panels and the Dashboard's page body use this so far. The policy is
//! opacity plus a short paint offset on purpose: both panels sit beside a table and the Dashboard
//! body holds tables and charts, so animating width or height would re-lay out that content on
//! every frame.

use gpui_kit::base::{Presence, PresenceSample, Transition, TransitionId};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::{App, Window};

/// Samples a side panel's opening or closing.
///
/// `id` must be stable for one panel and distinct from other panels. `Present` is true while the
/// panel has content; after it turns false the sample keeps `should_render` true until the exit
/// transition ends, so the caller can draw the content it was showing one last time.
pub(crate) fn side_panel(
    id: impl Into<TransitionId>,
    present: bool,
    window: &mut Window,
    cx: &mut App,
) -> PresenceSample {
    entrance(id, present, window, cx)
}

/// Samples one page body being replaced by another, such as the Dashboard's overview and one
/// detail page.
///
/// The caller fades the body in from a short offset while `Entering`. When the sample is
/// `Exiting` the body that was returned to is already on screen, so it fades in from the opposite
/// offset. Either way only paint moves: the header and the layout stay put.
pub(crate) fn page_body(
    id: impl Into<TransitionId>,
    present: bool,
    window: &mut Window,
    cx: &mut App,
) -> PresenceSample {
    entrance(id, present, window, cx)
}

/// The app's shared entrance timing: the theme's normal duration and its enter curve, which
/// reverses cleanly when a transition is interrupted.
fn entrance(
    id: impl Into<TransitionId>,
    present: bool,
    window: &mut Window,
    cx: &mut App,
) -> PresenceSample {
    let policy = {
        let motion = cx.theme().motion_tokens();
        Transition::new(motion.duration_normal).easing(motion.easing_enter.clone())
    };
    Presence::new(id, present)
        .transition(policy)
        .sample(window, cx)
}
