//! maxly-gpui: a telemetry-free MAX desktop client (ADR-007: gpui + gpui-kit).
//!
//! `maxly-gpui --demo` shows the screens on made-up data without any network access;
//! `maxly-gpui --demo-walk` steps through every screen on a timer (for screenshots);
//! `maxly-gpui --trace` writes a local protocol trace without personal data (`trace.rs`).

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod album;
mod app_view;
mod attachments;
mod audio;
mod backend;
mod cache;
mod chat_list;
mod desktop;
mod fonts;
mod format;
mod history;
mod instance;
mod logging;
mod motion;
mod palette;
mod qr;
mod read_marks;
mod rich;
mod search;
mod settings;
mod trace;
mod transcribe;
mod video;
mod viewer;

use std::borrow::Cow;

use gpui_kit::assets::{Assets, icon_assets};
use gpui_kit::*;

use crate::app_view::AppView;
use crate::backend::Backend;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let log_level = args
        .iter()
        .find_map(|a| a.strip_prefix("--log-level="))
        .map(str::to_string);
    let _logs = logging::init(log_level.as_deref());
    if let Err(e) = &_logs {
        eprintln!("cannot start the diagnostics log: {e}");
    }
    let started = std::time::Instant::now();
    let walk = args.iter().any(|a| a == "--demo-walk");
    let demo = walk || args.iter().any(|a| a == "--demo");
    tracing::info!(
        target: "app",
        version = env!("CARGO_PKG_VERSION"),
        demo,
        walk,
        "starting"
    );
    if !demo && args.iter().any(|a| a == "--trace") {
        match trace::enable() {
            Ok(path) => {
                eprintln!("protocol trace: {}", path.display());
                tracing::info!(target: "trace", path = %path.display(), "protocol trace started");
            }
            Err(e) => {
                eprintln!("cannot start the protocol trace: {e}");
                tracing::warn!(target: "trace", error = %e, "cannot start the protocol trace");
            }
        }
    }
    // One client per user: a second start raises the running one and leaves before it connects.
    // The demo skips the check, so it can run next to a real client.
    let instance = if demo {
        instance::Claim::Alone
    } else {
        instance::claim()
    };
    let instance = match instance {
        instance::Claim::Running => {
            tracing::info!(target: "app", "another instance is running");
            return;
        }
        instance::Claim::First(i) => Some(i),
        instance::Claim::Alone => None,
    };
    if !demo {
        video::clean_temp();
    }
    let backend_started = std::time::Instant::now();
    // Load once so the backend's very first LOGIN/PING and the window agree on ghost mode.
    let ui_settings = settings::UiSettings::load();
    let backend = match Backend::start(demo, walk, ui_settings) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("cannot start the client runtime: {e}");
            tracing::error!(target: "app", error = %e, "cannot start the client runtime");
            drop(_logs);
            std::process::exit(1);
        }
    };
    tracing::info!(
        target: "perf",
        elapsed_ms = backend_started.elapsed().as_secs_f64() * 1000.0,
        "backend started"
    );
    let Backend {
        _runtime: runtime,
        events,
        commands,
    } = backend;

    gpui_kit::application()
        .with_assets(AppAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            // Golos Text, PT Sans and PT Serif travel inside the binary; register them
            // before the first window so a saved font choice is available from the start.
            fonts::install(cx);
            // Windows shows toasts under this AppUserModelID (GPUI registers it on the first
            // toast). Linux uses the name as the notification app name, and `app_id` below as
            // the Wayland app id and the X11 window class.
            cx.set_app_identity("maxly-gpui.desktop", "maxly-gpui");
            let title: SharedString = if demo {
                "maxly-gpui — демо"
            } else {
                "maxly-gpui"
            }
            .into();
            // GPUI otherwise holds an inactive window and Low Power Mode at about 30 fps,
            // and a hot machine at about 60. 120 Hz is one frame every 8.3 ms; a slower
            // display still waits for its own vsync, so this does not draw faster than the screen.
            let frame = std::time::Duration::from_micros(8_333);
            // The app draws the single title bar itself: GPUI's Windows windows have no
            // native caption, so without this bar there is nothing to drag, minimize,
            // maximize or resize the window with.
            let mut options = gpui_kit::component::TitleBar::window_options();
            options.window_bounds =
                Some(WindowBounds::centered(None, size(px(1200.), px(720.)), cx));
            options.inactive_frame_interval = Some(frame);
            options.low_power_frame_interval = Some(frame);
            options.thermal_frame_interval = Some(frame);
            options.app_id = Some("maxly-gpui".into());
            // Client-side decorations everywhere, so the drawn bar is the only one.
            options.window_decorations = Some(WindowDecorations::Client);
            if let Some(titlebar) = options.titlebar.as_mut() {
                titlebar.title = Some(title.clone());
            }
            let opened = gpui_kit::open_window(options, cx, move |window, cx| {
                cx.new(|cx| {
                    AppView::new(events, commands, instance, title, window, cx, ui_settings)
                })
            });
            // Since gpui-kit 0.13 `open_window` opens on a later turn of the loop and
            // returns a task; dropping it unfinished would cancel the window.
            opened.detach_and_log_err(cx);
            tracing::info!(
                target: "perf",
                elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
                "window open requested"
            );
        });
    tracing::info!(
        target: "app",
        elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
        "exit"
    );
    drop(runtime);
}

// Lucide icons beyond the component set: the navigation rail, the settings pages, the message
// menu, the composer and the photo viewer.
icon_assets!(
    ExtraIcons,
    [
        MessageCircle,
        Phone,
        Contact,
        Laptop,
        Reply,
        Pencil,
        Trash,
        ZoomIn,
        ZoomOut,
        Download,
        X,
        FaceGrinning,
        Paperclip,
        Pin,
        PinOff,
        Send,
        Sticker,
        BellOff,
        Video,
        Volume2,
        VolumeX,
        Archive,
        Eraser,
        Mail,
        Briefcase,
        Camera,
        CircleQuestionMark,
        Clock,
        Keyboard,
        Languages,
        Shield,
        Upload,
        Image,
        Images,
        Film,
        FaceSlightlySmiling,
        CircleAlert,
        Info,
        KeyRound,
        Lock,
        ShieldCheck,
        Check,
        Mic,
        Play,
        Link
    ]
);

/// The component icons plus [`ExtraIcons`].
struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if let Some(bytes) = ExtraIcons.load(path)? {
            return Ok(Some(bytes));
        }
        Assets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut paths = Assets.list(path)?;
        paths.extend(ExtraIcons.list(path)?);
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}
