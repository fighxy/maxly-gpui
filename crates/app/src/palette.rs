//! The product's color tokens: the few MAX-brand colors that stay the same in
//! both appearances, named once here instead of scattered over the call sites.
//!
//! The design guides allow raw palette values only inside a theme/token layer.
//! The theme's `primary` is a button color that follows the active gpui-kit
//! theme; the messenger's own bubbles and links keep MAX's fixed blue in light
//! and dark alike, so they live in this module and the rest of the interface
//! reads them by name.

use gpui_kit::{Hsla, rgb};

/// The bubble of our own messages: MAX's blue, in both themes.
pub fn own_bubble() -> Hsla {
    rgb(0x2563eb).into()
}

/// Text and ticks on our own bubble: white, readable on the blue in both themes.
pub fn own_bubble_foreground() -> Hsla {
    rgb(0xffffff).into()
}

/// A link inside a message: lighter on the dark theme, where the light theme's
/// blue would sit too close to the text around it.
pub fn link(dark: bool) -> Hsla {
    if dark {
        rgb(0x6cb4ff).into()
    } else {
        rgb(0x1a6fd6).into()
    }
}
