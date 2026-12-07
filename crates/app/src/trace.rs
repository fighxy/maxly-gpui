//! Local protocol trace (`maxly-gpui --trace`): one line per frame and per notable step, with
//! personal data removed (`max_proto::redact`). Written only to the local data folder; nothing
//! is sent anywhere.

use std::fs::{File, OpenOptions};
use std::io::{LineWriter, Write};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use max_proto::Opcode;
use max_proto::payload::decode_value;
use max_proto::redact::{redact_urls, redacted};
use max_transport::{Trace, TraceFrame};

struct TraceLog {
    file: Mutex<LineWriter<File>>,
    start: Instant,
}

static LOG: OnceLock<TraceLog> = OnceLock::new();

/// Where traces go: under the local data folder (`traces`).
fn traces_dir() -> Option<PathBuf> {
    max_store::local_data_dir().map(|d| d.join("traces"))
}

/// Start tracing into a new file; returns its path.
pub fn enable() -> std::io::Result<PathBuf> {
    let dir = traces_dir().ok_or_else(|| std::io::Error::other("no local data folder"))?;
    std::fs::create_dir_all(&dir)?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let path = dir.join(format!("trace-{stamp}.log"));
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&path)?;
    let _ = LOG.set(TraceLog {
        file: Mutex::new(LineWriter::new(file)),
        start: Instant::now(),
    });
    note("trace started");
    Ok(path)
}

fn write_line(line: &str) {
    if let Some(log) = LOG.get() {
        let secs = log.start.elapsed().as_secs_f64();
        let mut file = log.file.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = writeln!(file, "{secs:9.3}  {line}");
    }
}

/// Record a step that is not a frame (HTTP results, failures). URLs are cut to their host.
pub fn note(text: &str) {
    if LOG.get().is_some() {
        write_line(&format!("--  {}", redact_urls(text)));
    }
}

/// The transport hook, when tracing is on.
pub fn transport_trace() -> Option<Trace> {
    LOG.get()?;
    Some(Trace::new(|f| write_line(&frame_line(f))))
}

fn frame_line(f: &TraceFrame<'_>) -> String {
    let h = f.header;
    let arrow = if f.sent { "->" } else { "<-" };
    let name = Opcode::from_u16(h.opcode)
        .map(|o| format!("{o:?}"))
        .unwrap_or_else(|| "?".into());
    let body = match decode_value(f.payload) {
        Ok(v) => redacted(&v),
        Err(e) => format!("<undecodable {} bytes: {e}>", f.payload.len()),
    };
    format!(
        "{arrow}  {:?} seq={} {name}({}) {body}",
        h.cmd(),
        h.seq,
        h.opcode
    )
}
