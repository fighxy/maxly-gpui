//! Fonts bundled with the app.
//!
//! Golos Text, PT Sans and PT Serif are distributed under the SIL Open Font License 1.1;
//! the licence texts are in `assets/fonts/OFL-*.txt`. The files are compiled into the
//! binary and registered with GPUI once at startup, before the first window opens.

use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui_kit::{App, SharedString};

use crate::settings::FontChoice;

/// The system UI font family name GPUI resolves per platform.
pub const SYSTEM_FAMILY: &str = ".SystemUIFont";
/// Family name of the bundled Golos Text faces.
pub const GOLOS_FAMILY: &str = "Golos Text";
/// Family name of the bundled PT Sans faces.
pub const PT_SANS_FAMILY: &str = "PT Sans";
/// Family name of the bundled PT Serif faces.
pub const PT_SERIF_FAMILY: &str = "PT Serif";

/// Whether `add_fonts` accepted the bundled faces.
static REGISTERED: AtomicBool = AtomicBool::new(false);

const GOLOS: [&[u8]; 4] = [
    include_bytes!("../assets/fonts/GolosText-Regular.ttf"),
    include_bytes!("../assets/fonts/GolosText-Medium.ttf"),
    include_bytes!("../assets/fonts/GolosText-SemiBold.ttf"),
    include_bytes!("../assets/fonts/GolosText-Bold.ttf"),
];

const PT_SANS: [&[u8]; 2] = [
    include_bytes!("../assets/fonts/PTSans-Regular.ttf"),
    include_bytes!("../assets/fonts/PTSans-Bold.ttf"),
];

const PT_SERIF: [&[u8]; 2] = [
    include_bytes!("../assets/fonts/PTSerif-Regular.ttf"),
    include_bytes!("../assets/fonts/PTSerif-Bold.ttf"),
];

/// Register the bundled fonts with the app's text system. Call once after `gpui_kit::init`
/// and before opening the window.
pub fn install(cx: &mut App) {
    let mut fonts: Vec<Cow<'static, [u8]>> = Vec::with_capacity(8);
    for face in GOLOS.into_iter().chain(PT_SANS).chain(PT_SERIF) {
        fonts.push(Cow::Borrowed(face));
    }
    match cx.text_system().add_fonts(fonts) {
        Ok(()) => {
            REGISTERED.store(true, Ordering::Release);
            tracing::info!(target: "app", "bundled fonts registered");
        }
        Err(e) => {
            tracing::warn!(target: "app", error = %e, "cannot register bundled fonts");
        }
    }
}

/// The font family for `choice`. Falls back to the system font if the bundled faces did not
/// load.
pub fn family(choice: FontChoice) -> SharedString {
    let ready = REGISTERED.load(Ordering::Acquire);
    let name = match choice {
        FontChoice::System => SYSTEM_FAMILY,
        FontChoice::Golos if ready => GOLOS_FAMILY,
        FontChoice::PtSans if ready => PT_SANS_FAMILY,
        FontChoice::PtSerif if ready => PT_SERIF_FAMILY,
        _ => SYSTEM_FAMILY,
    };
    SharedString::from(name)
}
