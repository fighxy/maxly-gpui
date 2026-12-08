//! The product's motion policy over gpui-kit's motion primitives.
//!
//! Durations and curves come from the theme's semantic motion tokens, so one
//! theme can retune the whole application at once. The primitives themselves
//! already honor the system's reduced-motion preference, reverse smoothly from
//! the value currently sampled, and ask for frames only while something moves;
//! this module only decides *which* surface plays, so no call site invents its
//! own timing.
//!
//! Two rules keep the motion honest:
//!
//! - A surface whose content is not retained while it is closed — the photo
//!   viewer, the who-reacted card, the reply strip, the pinned bar — only
//!   animates its entrance, keyed by a generation its owner bumps on every
//!   opening. Dismissing stays instant: there is nothing left to draw under
//!   a fading exit.
//! - An inline region whose content lives in the view regardless — the
//!   emoji and sticker pickers, the reaction plate, the profile panel —
//!   plays both ways through [`presence`], and a toggle in mid-flight
//!   reverses from wherever the reveal stands.

use gpui_kit::base::{MotionReveal, Presence, PresenceSample, Transition, TransitionId, spring};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::{AnyElement, App, ElementId, Window};

/// Presence timing for everything this app animates: the theme's normal
/// duration and its enter curve.
fn transition(cx: &App) -> Transition {
    let tokens = cx.theme().motion_tokens();
    Transition::new(tokens.duration_normal).easing(tokens.easing_enter.clone())
}

/// One-time fade-in progress (0 → 1) of a surface shown under a fresh `id`.
///
/// Call with an id that changes whenever the surface appears, such as
/// `(generation, "viewer-fade")`; the same id a second time is already at 1.
pub fn enter(id: impl Into<TransitionId>, window: &mut Window, cx: &mut App) -> f32 {
    Presence::new(id, true)
        .transition(transition(cx))
        .sample(window, cx)
        .progress
}

/// The open/close presence of a surface whose content outlives the toggle.
/// Render while [`PresenceSample::should_render`] says so.
pub fn presence(
    id: impl Into<TransitionId>,
    present: bool,
    window: &mut Window,
    cx: &mut App,
) -> PresenceSample {
    Presence::new(id, present)
        .transition(transition(cx))
        .sample(window, cx)
}

/// The measured, clipped vertical reveal of an inline region, driven by the
/// progress of [`presence`]. The region's own scroll bounds are unaffected:
/// the reveal only clips what is shown of it.
pub fn reveal(id: impl Into<ElementId>, progress: f32, child: AnyElement) -> MotionReveal {
    MotionReveal::new(id, progress, child)
}

/// The viewer's zoom: the theme's control spring, which carries its velocity
/// across retargets, so wheel steps and keys stack into one continuous motion
/// instead of restarting a curve. Keyed per opening of the viewer.
pub fn zoom(id: impl Into<TransitionId>, target: f32, window: &mut Window, cx: &mut App) -> f32 {
    spring(
        id,
        target,
        cx.theme().motion_tokens().spring_control,
        window,
        cx,
    )
}
