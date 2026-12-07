//! Local diagnostics: one rolling text log for the network, the UI, performance and errors.
//!
//! Nothing is uploaded. Message text, names, phone numbers, tokens and URL paths stay out of
//! the log; the protocol trace (`--trace`) is a separate opt-in file with its own redaction.

use std::io;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

/// Default directives: normal application events, more detail from the protocol crates.
pub const DEFAULT_FILTER: &str =
    "info,maxly_gpui=debug,max_core=debug,max_transport=debug,ui=debug,net=debug,perf=debug";

/// Keep a week of daily files.
const MAX_FILES: usize = 7;

/// The log directory: under the same local data folder as profiles and settings.
pub fn dir() -> Option<PathBuf> {
    max_store::local_data_dir().map(|d| d.join("logs"))
}

/// Starts the global subscriber and the panic hook. Keep the returned guard alive until exit so
/// the non-blocking writer flushes.
pub fn init(level: Option<&str>) -> io::Result<Guard> {
    let dir = dir().ok_or_else(|| io::Error::other("no local data folder"))?;
    std::fs::create_dir_all(&dir)?;

    let env_filter = std::env::var("MAXLY_LOG").ok();
    let directive = level
        .filter(|s| !s.trim().is_empty())
        .or(env_filter.as_deref())
        .unwrap_or(DEFAULT_FILTER);
    let filter = EnvFilter::try_new(directive).unwrap_or_else(|_| EnvFilter::new(DEFAULT_FILTER));

    let file = RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix("maxly-gpui")
        .filename_suffix("log")
        .max_log_files(MAX_FILES)
        .build(&dir)
        .map_err(|e| io::Error::other(e.to_string()))?;
    let (writer, guard) = tracing_appender::non_blocking(file);

    let file_layer = fmt::layer()
        .with_writer(writer)
        .with_ansi(false)
        .with_target(true)
        .with_thread_ids(true)
        .with_thread_names(true)
        .with_file(true)
        .with_line_number(true);
    // A console only exists in debug builds, or when explicitly asked for on a dev machine.
    let console = (cfg!(debug_assertions) || std::env::var_os("MAXLY_LOG_STDERR").is_some())
        .then(|| fmt::layer().with_writer(io::stderr).with_ansi(true));

    tracing_subscriber::registry()
        .with(filter)
        .with(file_layer)
        .with(console)
        .try_init()
        .map_err(|e| io::Error::other(e.to_string()))?;

    install_panic_hook();
    tracing::info!(
        target: "app",
        version = env!("CARGO_PKG_VERSION"),
        dir = %dir.display(),
        "diagnostics log started"
    );
    Ok(Guard { _worker: guard })
}

/// Keeps the writer thread alive until the application exits.
pub struct Guard {
    _worker: WorkerGuard,
}

/// Replace URL paths and queries with `/...`, keeping only the host.
pub fn redact(text: &str) -> String {
    max_proto::redact::redact_urls(text)
}

fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = info
            .payload()
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| info.payload().downcast_ref::<String>().map(String::as_str))
            .unwrap_or("non-string panic payload");
        let location = info
            .location()
            .map(ToString::to_string)
            .unwrap_or_else(|| "<unknown>".into());
        let backtrace = std::backtrace::Backtrace::force_capture();
        tracing::error!(
            target: "panic",
            panic = payload,
            location = %location,
            backtrace = %backtrace,
            "panic"
        );
        previous(info);
    }));
}

/// Measures the element-building part of a frame and reports slow ones.
///
/// Paint and GPU time are outside this timer; a slow value still means the UI spent too long
/// laying out the current screen.
pub struct FrameTimer {
    started: Instant,
    screen: &'static str,
    messages: usize,
    chats: usize,
}

impl FrameTimer {
    /// Start a frame timer for `screen` with the current virtual-list sizes.
    pub fn new(screen: &'static str, messages: usize, chats: usize) -> FrameTimer {
        FrameTimer {
            started: Instant::now(),
            screen,
            messages,
            chats,
        }
    }
}

impl Drop for FrameTimer {
    fn drop(&mut self) {
        let elapsed = self.started.elapsed();
        let ms = elapsed.as_secs_f64() * 1000.0;
        if elapsed >= Duration::from_millis(50) {
            tracing::warn!(
                target: "perf",
                elapsed_ms = ms,
                screen = self.screen,
                messages = self.messages,
                chats = self.chats,
                "slow ui frame"
            );
        } else if elapsed >= Duration::from_millis(16) {
            tracing::debug!(
                target: "perf",
                elapsed_ms = ms,
                screen = self.screen,
                messages = self.messages,
                chats = self.chats,
                "ui frame"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::redact;

    #[test]
    fn redacts_signed_urls() {
        assert_eq!(
            redact("GET https://fu.oneme.ru/upload?sig=secret failed"),
            "GET https://fu.oneme.ru/... failed"
        );
        assert_eq!(redact("no url"), "no url");
    }
}
