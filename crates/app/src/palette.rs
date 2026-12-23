//! The product's color tokens and theme-level brand overrides.
//!
//! Raw palette values live only in this module; views read semantic tokens by
//! role. The gpui-kit default theme uses a near-black `primary` and neutral
//! `accent`, which clashed with MAX's blue links and mint bubbles. Applying the
//! brand tokens once after theme selection keeps buttons, badges, focus rings
//! and active navigation on one coherent accent.

use gpui_kit::component::Theme;
use gpui_kit::{Hsla, rgb, white};

/// Colors of one message bubble and its metadata accents.
#[derive(Clone, Copy, Debug)]
pub struct BubblePalette {
    /// Bubble fill.
    pub bg: Hsla,
    /// Primary text on the bubble.
    pub fg: Hsla,
    /// Time, read marks and secondary labels on the bubble.
    pub muted: Hsla,
    /// Links, sender name and reply accent on the bubble.
    pub accent: Hsla,
    /// Subtle outline separating the bubble from the canvas.
    pub border: Hsla,
}

/// The bubble of a message and its text colours: crisp white incoming and a
/// deeper mint outgoing on the light theme, elevated slate and emerald on dark.
pub fn bubble(out: bool, dark: bool) -> BubblePalette {
    match (out, dark) {
        (false, false) => BubblePalette {
            bg: rgb(0xffffff).into(),
            fg: rgb(0x17221e).into(),
            muted: rgb(0x68756f).into(),
            accent: link(false),
            border: rgb(0xe1e8e5).into(),
        },
        (true, false) => BubblePalette {
            bg: rgb(0xd9f2e5).into(),
            fg: rgb(0x10291e).into(),
            muted: rgb(0x4f7364).into(),
            accent: link(false),
            border: rgb(0xc3e6d3).into(),
        },
        (false, true) => BubblePalette {
            bg: rgb(0x202a2e).into(),
            fg: rgb(0xe6eeeb).into(),
            muted: rgb(0x9aa9a3).into(),
            accent: link(true),
            border: rgb(0x2b383d).into(),
        },
        (true, true) => BubblePalette {
            bg: rgb(0x1d4237).into(),
            fg: rgb(0xe8f5ef).into(),
            muted: rgb(0x9fc4b5).into(),
            accent: link(true),
            border: rgb(0x2b584a).into(),
        },
    }
}

/// Solid brand blue for primary buttons and active controls.
pub fn brand(dark: bool) -> Hsla {
    if dark {
        rgb(0x1d6fe5).into()
    } else {
        rgb(0x1668dc).into()
    }
}

/// Hover fill of solid brand controls.
pub fn brand_hover(dark: bool) -> Hsla {
    if dark {
        rgb(0x2b7de9).into()
    } else {
        rgb(0x135cc4).into()
    }
}

/// Pressed fill of solid brand controls.
pub fn brand_active(dark: bool) -> Hsla {
    if dark {
        rgb(0x256fd6).into()
    } else {
        rgb(0x0f50b3).into()
    }
}

/// Soft blue tint for active tabs and navigation items.
pub fn brand_soft(dark: bool) -> Hsla {
    if dark {
        rgb(0x1b2d42).into()
    } else {
        rgb(0xe7f1ff).into()
    }
}

/// Background of the selected chat row in the sidebar.
pub fn selected_row(dark: bool) -> Hsla {
    if dark {
        rgb(0x1d2f45).into()
    } else {
        rgb(0xe3efff).into()
    }
}

/// Top stop of the calm chat-canvas gradient (no busy doodle pattern).
pub fn chat_canvas_start(dark: bool) -> Hsla {
    if dark {
        rgb(0x152025).into()
    } else {
        rgb(0xeef3f1).into()
    }
}

/// Bottom stop of the calm chat-canvas gradient.
pub fn chat_canvas_end(dark: bool) -> Hsla {
    if dark {
        rgb(0x10191d).into()
    } else {
        rgb(0xe5edeb).into()
    }
}

/// Neutral grey of the single unread "sent/delivered" tick. Kept neutral rather than
/// mint-tinted bubble `muted`, so it reads plainly grey next to the grey timestamp.
pub fn tick_sent(dark: bool) -> Hsla {
    if dark {
        rgb(0x94a3b8).into()
    } else {
        rgb(0x6b7280).into()
    }
}

/// A link or blue text accent: readable on both light and dark bubbles (WCAG >= 4.5).
pub fn link(dark: bool) -> Hsla {
    if dark {
        rgb(0x6cb4ff).into()
    } else {
        rgb(0x155fc7).into()
    }
}

/// Deterministic pastel fill and readable foreground for a fallback avatar.
pub fn avatar_colors(seed: &str, dark: bool) -> (Hsla, Hsla) {
    const LIGHT: [(u32, u32); 8] = [
        (0xdcebff, 0x1b62c4),
        (0xeee6ff, 0x6a3fd1),
        (0xffe6ee, 0xc42b63),
        (0xffefdb, 0xa45a0b),
        (0xdff6f3, 0x0b746b),
        (0xe3f5df, 0x33701f),
        (0xe7ebff, 0x4356d6),
        (0xffe9e2, 0xb53d1f),
    ];
    const DARK: [(u32, u32); 8] = [
        (0x1f3d66, 0x9cc8ff),
        (0x352759, 0xcfb8ff),
        (0x4d2436, 0xffadc8),
        (0x4a321c, 0xffc98a),
        (0x183f3d, 0x8de0d5),
        (0x253d23, 0xa9e39a),
        (0x28315a, 0xb3beff),
        (0x4d2a22, 0xffb39b),
    ];
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in seed.trim().bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    let ix = (hash % 8) as usize;
    let (bg, fg) = if dark { DARK[ix] } else { LIGHT[ix] };
    (rgb(bg).into(), rgb(fg).into())
}

/// Override gpui-kit's black `primary` with the brand palette inside a
/// [`Theme::update`] closure. Direct `colors` edits are reconciled into the
/// semantic token table by `Theme::update`.
pub fn apply_brand_tokens(theme: &mut Theme) {
    let dark = theme.is_dark();
    let solid = brand(dark);
    theme.primary = solid;
    theme.primary_foreground = white();
    theme.primary_hover = brand_hover(dark);
    theme.primary_active = brand_active(dark);
    theme.button_primary = solid;
    theme.button_primary_foreground = white();
    theme.button_primary_hover = brand_hover(dark);
    theme.button_primary_active = brand_active(dark);
    theme.accent = brand_soft(dark);
    theme.accent_foreground = link(dark);
    theme.link = link(dark);
    theme.link_hover = link(dark);
    theme.link_active = link(dark);
    theme.ring = solid;
}

#[cfg(test)]
mod tests {
    use super::{avatar_colors, bubble};

    #[test]
    fn avatar_colors_are_deterministic() {
        assert_eq!(avatar_colors("Анна", false), avatar_colors("Анна", false));
        assert_ne!(
            avatar_colors("Анна", false).0,
            avatar_colors("Анна", true).0
        );
    }

    #[test]
    fn outgoing_and_incoming_bubbles_are_distinct() {
        assert_ne!(bubble(false, false).bg, bubble(true, false).bg);
        assert_ne!(bubble(false, true).bg, bubble(true, true).bg);
    }
}
