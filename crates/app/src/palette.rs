//! The product's color tokens: the few MAX-brand colors that stay the same in
//! both appearances, named once here instead of scattered over the call sites.
//!
//! The design guides allow raw palette values only inside a theme/token layer.
//! The theme's `primary` is a button color that follows the active gpui-kit
//! theme; the messenger's own bubbles and links keep MAX's fixed blue in light
//! and dark alike, so they live in this module and the rest of the interface
//! reads them by name.

use gpui_kit::{Hsla, rgb};

/// The bubble of a message and its text colours, following the light/card style
/// of the desktop reference: near-white incoming, pale mint outgoing.
pub fn bubble(out: bool, dark: bool) -> (Hsla, Hsla, Hsla) {
    match (out, dark) {
        (false, false) => (
            rgb(0xf7f8f8).into(),
            rgb(0x1b1d1f).into(),
            rgb(0x8b9096).into(),
        ),
        (true, false) => (
            rgb(0xe3f3ed).into(),
            rgb(0x17201d).into(),
            rgb(0x74867f).into(),
        ),
        (false, true) => (
            rgb(0x23282d).into(),
            rgb(0xe8eaed).into(),
            rgb(0x9aa1a8).into(),
        ),
        (true, true) => (
            rgb(0x1e3531).into(),
            rgb(0xe9f4ef).into(),
            rgb(0x9ab6ab).into(),
        ),
    }
}

/// The full-width tint of the chat row that is open.
pub fn selected_row(dark: bool) -> Hsla {
    if dark {
        rgb(0x22313a).into()
    } else {
        rgb(0xe7f3fb).into()
    }
}

/// The wallpaper behind the message column.
pub fn chat_canvas(dark: bool) -> Hsla {
    if dark {
        rgb(0x10252e).into()
    } else {
        rgb(0xcfeefb).into()
    }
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
