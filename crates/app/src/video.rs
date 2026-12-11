//! In-app video playback on FFmpeg.
//!
//! Two child processes decode one local MP4: one writes RGBA PAM frames at [`FPS`] and the other
//! writes stereo s16le samples. A wall clock paces the frames, so late ones are dropped rather
//! than played in a burst; pause stops both the clock and the audio queue. Frames go to the UI
//! through a bounded channel, which gives backpressure to the decoder when drawing falls behind.
//!
//! The FFmpeg executable is not compiled in: [`find_ffmpeg`] looks for the one shipped next to
//! the application first, so a release can carry an LGPL build as a separate program.

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use rodio::buffer::SamplesBuffer;
use tokio::sync::mpsc::{Receiver, Sender, channel};

/// Frames per second the decoder produces.
pub const FPS: i64 = 30;
/// Longest side of a decoded frame, px.
pub const MAX_SIDE: u32 = 960;
/// A frame this late is dropped so the picture catches up with the clock.
const LATE_MS: i64 = 120;
/// Audio chunks kept queued for the output device.
const AUDIO_QUEUE: usize = 8;
/// How long one `ffmpeg -version` probe may take.
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// Shown when no FFmpeg was found.
pub const NO_FFMPEG: &str = "Для видео нужен FFmpeg. Положите ffmpeg (ffmpeg.exe) рядом с \
     программой или установите FFmpeg в PATH.";

/// One decoded frame, RGBA, rows top to bottom.
#[derive(Debug)]
pub struct Frame {
    /// Pixel width.
    pub width: u32,
    /// Pixel height.
    pub height: u32,
    /// `width * height * 4` bytes.
    pub rgba: Vec<u8>,
    /// Position in the video, ms.
    pub position_ms: i64,
}

/// One playing video. Dropping it stops the decoders.
pub struct Player {
    duration_ms: Arc<AtomicI64>,
    control: Arc<Control>,
    video: Arc<Job>,
    audio: Arc<Job>,
}

/// A running FFmpeg child, kept so the player can end it from another thread.
struct Job {
    child: Mutex<Option<Child>>,
}

impl Job {
    fn new() -> Arc<Job> {
        Arc::new(Job {
            child: Mutex::new(None),
        })
    }

    fn put(&self, child: Child) {
        *self.child.lock().unwrap_or_else(PoisonError::into_inner) = Some(child);
    }

    fn stop(&self) {
        let mut slot = self.child.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(mut child) = slot.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Pause, mute and stop travel from the UI to the decoder threads through this.
struct Control {
    paused: AtomicBool,
    /// The first frame reached the UI; audio waits for it.
    begun: AtomicBool,
    stopped: AtomicBool,
    /// `f32` bits, 0..=1.
    volume: AtomicU32,
    muted: AtomicBool,
    error: Mutex<Option<String>>,
    /// Last FFmpeg log line, for the error screen.
    log: Mutex<String>,
}

impl Control {
    fn new() -> Arc<Control> {
        Arc::new(Control {
            paused: AtomicBool::new(false),
            begun: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            volume: AtomicU32::new(1.0f32.to_bits()),
            muted: AtomicBool::new(false),
            error: Mutex::new(None),
            log: Mutex::new(String::new()),
        })
    }

    fn volume(&self) -> f32 {
        if self.muted.load(Ordering::SeqCst) {
            0.
        } else {
            f32::from_bits(self.volume.load(Ordering::SeqCst))
        }
    }

    fn fail(&self, text: impl Into<String>) {
        *self.error.lock().unwrap_or_else(PoisonError::into_inner) = Some(text.into());
    }
}

impl Player {
    /// Decode `path` from `start_ms`; `known_duration_ms` is used until FFmpeg reports its own.
    pub fn start(
        path: &Path,
        start_ms: i64,
        known_duration_ms: i64,
    ) -> Result<(Player, Receiver<Frame>), String> {
        let ffmpeg = find_ffmpeg().ok_or_else(|| NO_FFMPEG.to_string())?;
        let control = Control::new();
        let (tx, rx) = channel(4);
        let video = Job::new();
        let audio = Job::new();

        let mut video_child = video_command(&ffmpeg, path, start_ms)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::null())
            .spawn()
            .map_err(|e| format!("ffmpeg: {e}"))?;
        let Some(stdout) = video_child.stdout.take() else {
            let _ = video_child.kill();
            return Err("ffmpeg: no frame pipe".into());
        };
        let Some(stderr) = video_child.stderr.take() else {
            let _ = video_child.kill();
            return Err("ffmpeg: no log pipe".into());
        };
        video.put(video_child);

        let duration = Arc::new(AtomicI64::new(known_duration_ms.max(0)));
        spawn_log(control.clone(), duration.clone(), stderr);
        spawn_frames(control.clone(), start_ms, stdout, tx);

        if let Ok(mut audio_child) = audio_command(&ffmpeg, path, start_ms)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .stdin(Stdio::null())
            .spawn()
        {
            match audio_child.stdout.take() {
                Some(stdout) => {
                    audio.put(audio_child);
                    spawn_audio(control.clone(), stdout);
                }
                None => {
                    let _ = audio_child.kill();
                }
            }
        }

        Ok((
            Player {
                duration_ms: duration,
                control,
                video,
                audio,
            },
            rx,
        ))
    }

    /// Length reported by the attachment or FFmpeg, ms (`0` while unknown).
    pub fn duration_ms(&self) -> i64 {
        self.duration_ms.load(Ordering::SeqCst)
    }

    /// Stop or resume the picture and the sound.
    pub fn set_paused(&self, paused: bool) {
        self.control.paused.store(paused, Ordering::SeqCst);
    }

    /// Mute or unmute without losing the chosen volume.
    pub fn set_muted(&self, muted: bool) {
        self.control.muted.store(muted, Ordering::SeqCst);
    }

    /// 0..=1.
    pub fn set_volume(&self, volume: f32) {
        let bits = volume.clamp(0., 1.).to_bits();
        self.control.volume.store(bits, Ordering::SeqCst);
    }

    /// Why decoding did not start, when the frame thread reported it.
    pub fn error(&self) -> Option<String> {
        self.control
            .error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .or_else(|| {
                let log = self
                    .control
                    .log
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone();
                (!log.is_empty()).then_some(log)
            })
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.control.stopped.store(true, Ordering::SeqCst);
        self.video.stop();
        self.audio.stop();
    }
}

/// Find an FFmpeg executable: `MAXLY_FFMPEG`, next to the program, in its `bin`, in the app data
/// folder, then `PATH`. The answer is probed once per process.
pub fn find_ffmpeg() -> Option<PathBuf> {
    static FOUND: OnceLock<Option<PathBuf>> = OnceLock::new();
    FOUND.get_or_init(resolve_ffmpeg).clone()
}

fn resolve_ffmpeg() -> Option<PathBuf> {
    let name = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    let mut candidates = Vec::new();
    if let Some(path) = std::env::var_os("MAXLY_FFMPEG").map(PathBuf::from)
        && path.is_file()
    {
        candidates.push(path);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join(name));
        candidates.push(dir.join("bin").join(name));
    }
    if let Some(dir) = dirs::data_local_dir() {
        candidates.push(dir.join("maxly-gpui").join(name));
    }
    candidates.push(PathBuf::from(name));
    candidates.into_iter().find(|path| works(path))
}

/// A candidate runs and answers `-version` successfully.
fn works(path: &Path) -> bool {
    #[cfg(unix)]
    if path.is_file() {
        use std::os::unix::fs::PermissionsExt as _;
        if let Ok(meta) = std::fs::metadata(path)
            && meta.permissions().mode() & 0o111 == 0
        {
            let mut permissions = meta.permissions();
            permissions.set_mode(permissions.mode() | 0o755);
            let _ = std::fs::set_permissions(path, permissions);
        }
    }
    let Ok(mut child) = {
        let mut command = Command::new(path);
        command
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .stdin(Stdio::null());
        hidden_console(&mut command);
        command.spawn()
    } else {
        return false;
    };
    let deadline = Instant::now() + PROBE_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(25)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// Remove video files left in the temporary folder by an earlier run.
pub fn clean_temp() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with("maxly-video-")
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Keep a child console program from opening a console window on Windows.
fn hidden_console(command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = command;
    }
}

/// Hand a downloaded video to the system player.
pub fn open_external(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        let mut command = Command::new("cmd");
        command.args(["/C", "start", ""]).arg(path);
        hidden_console(&mut command);
        command.spawn().map(|_| ())
    }
    #[cfg(target_os = "linux")]
    {
        Command::new("xdg-open").arg(path).spawn().map(|_| ())
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = path;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "opening a video is not supported on this system",
        ))
    }
}

fn video_command(ffmpeg: &Path, path: &Path, start_ms: i64) -> Command {
    let scale = format!(
        "fps={FPS},scale=w='min({MAX_SIDE},iw)':h='min({MAX_SIDE},ih)':force_original_aspect_ratio=decrease"
    );
    let mut command = Command::new(ffmpeg);
    command
        .args([
            "-nostdin",
            "-hide_banner",
            "-nostats",
            "-loglevel",
            "info",
            "-ss",
            &seconds(start_ms),
            "-i",
        ])
        .arg(path)
        .args([
            "-an",
            "-sn",
            "-vf",
            &scale,
            "-f",
            "image2pipe",
            "-c:v",
            "pam",
            "-pix_fmt",
            "rgba",
            "-",
        ]);
    hidden_console(&mut command);
    command
}

fn audio_command(ffmpeg: &Path, path: &Path, start_ms: i64) -> Command {
    let mut command = Command::new(ffmpeg);
    command
        .args([
            "-nostdin",
            "-hide_banner",
            "-nostats",
            "-loglevel",
            "error",
            "-ss",
            &seconds(start_ms),
            "-i",
        ])
        .arg(path)
        .args(["-vn", "-sn", "-f", "s16le", "-ac", "2", "-ar", "44100", "-"]);
    hidden_console(&mut command);
    command
}

fn seconds(ms: i64) -> String {
    format!("{:.3}", ms.max(0) as f64 / 1000.0)
}

fn spawn_log(control: Arc<Control>, duration: Arc<AtomicI64>, stderr: std::process::ChildStderr) {
    thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if let Some(ms) = parse_duration_ms(&line)
                && ms > 0
            {
                duration.store(ms, Ordering::SeqCst);
            }
            *control.log.lock().unwrap_or_else(PoisonError::into_inner) = line;
        }
    });
}

fn spawn_frames(
    control: Arc<Control>,
    start_ms: i64,
    stdout: std::process::ChildStdout,
    tx: Sender<Frame>,
) {
    thread::spawn(move || {
        let mut reader = PamReader::new(BufReader::new(stdout));
        let mut clock = Clock::default();
        let mut index: i64 = 0;
        let mut shown: i64 = 0;
        while !control.stopped.load(Ordering::SeqCst) {
            let Some(pam) = reader.next() else { break };
            let at = index * 1000 / FPS;
            index += 1;
            if shown > 0 {
                wait_for(&control, &mut clock, at);
                if control.stopped.load(Ordering::SeqCst) {
                    break;
                }
                if clock.now_ms() - at > LATE_MS {
                    continue;
                }
            } else {
                clock.start();
            }
            let frame = Frame {
                width: pam.width,
                height: pam.height,
                rgba: pam.rgba,
                position_ms: start_ms + at,
            };
            if tx.blocking_send(frame).is_err() {
                break;
            }
            if shown == 0 {
                control.begun.store(true, Ordering::SeqCst);
            }
            shown += 1;
        }
        if !control.stopped.load(Ordering::SeqCst) && shown == 0 {
            control.fail("FFmpeg не выдал ни одного кадра");
        }
    });
}

fn spawn_audio(control: Arc<Control>, stdout: std::process::ChildStdout) {
    thread::spawn(move || {
        let Ok(handle) = rodio::DeviceSinkBuilder::open_default_sink() else {
            return;
        };
        let player = rodio::Player::connect_new(handle.mixer());
        player.pause();
        let channels = std::num::NonZeroU16::new(2).unwrap_or(std::num::NonZeroU16::MIN);
        let rate = std::num::NonZeroU32::new(44_100).unwrap_or(std::num::NonZeroU32::MIN);
        let mut paused = true;
        let mut volume = f32::NAN;
        let mut reader = BufReader::new(stdout);
        let mut buffer = vec![0u8; 4096];
        loop {
            if control.stopped.load(Ordering::SeqCst) {
                break;
            }
            let now_paused =
                control.paused.load(Ordering::SeqCst) || !control.begun.load(Ordering::SeqCst);
            if now_paused != paused {
                if now_paused {
                    player.pause();
                } else {
                    player.play();
                }
                paused = now_paused;
            }
            let now_volume = control.volume();
            if (now_volume - volume).abs() > f32::EPSILON {
                player.set_volume(now_volume);
                volume = now_volume;
            }
            if player.len() >= AUDIO_QUEUE {
                thread::sleep(Duration::from_millis(10));
                continue;
            }
            let read = match reader.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => read,
            };
            let samples: Vec<f32> = buffer[..read & !1]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| f32::from(i16::from_le_bytes(*pair)) / 32_768.0)
                .collect();
            player.append(SamplesBuffer::new(channels, rate, samples));
        }
        drop(player);
    });
}

fn wait_for(control: &Control, clock: &mut Clock, target_ms: i64) {
    loop {
        if control.stopped.load(Ordering::SeqCst) {
            return;
        }
        if control.paused.load(Ordering::SeqCst) {
            clock.pause();
            thread::sleep(Duration::from_millis(10));
            continue;
        }
        clock.resume();
        let now = clock.now_ms();
        if now >= target_ms {
            return;
        }
        thread::sleep(Duration::from_millis((target_ms - now).min(8) as u64));
    }
}

/// Playback time with pauses taken out.
#[derive(Default)]
struct Clock {
    base: Duration,
    running: Option<Instant>,
}

impl Clock {
    fn start(&mut self) {
        if self.running.is_none() && self.base.is_zero() {
            self.running = Some(Instant::now());
        }
    }

    fn now_ms(&self) -> i64 {
        let running = self.running.map_or(Duration::ZERO, |start| start.elapsed());
        i64::try_from((self.base + running).as_millis()).unwrap_or(i64::MAX)
    }

    fn pause(&mut self) {
        if let Some(start) = self.running.take() {
            self.base += start.elapsed();
        }
    }

    fn resume(&mut self) {
        if self.running.is_none() {
            self.running = Some(Instant::now());
        }
    }
}

/// One PAM image from `image2pipe`.
struct PamFrame {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

/// Reads PAM frames: `P7`, a header up to `ENDHDR`, then `WIDTH * HEIGHT * 4` RGBA bytes.
struct PamReader<R> {
    reader: R,
}

impl<R: BufRead> PamReader<R> {
    fn new(reader: R) -> Self {
        PamReader { reader }
    }

    fn next(&mut self) -> Option<PamFrame> {
        let mut line = String::new();
        if !read_line(&mut self.reader, &mut line) || line.trim() != "P7" {
            return None;
        }
        let mut width = 0u32;
        let mut height = 0u32;
        let mut depth = 0u32;
        loop {
            if !read_line(&mut self.reader, &mut line) {
                return None;
            }
            let line = line.trim();
            if line == "ENDHDR" {
                break;
            }
            let (key, value) = line.split_once(' ')?;
            match key {
                "WIDTH" => width = value.trim().parse().ok()?,
                "HEIGHT" => height = value.trim().parse().ok()?,
                "DEPTH" => depth = value.trim().parse().ok()?,
                _ => {}
            }
        }
        if width == 0 || height == 0 || depth != 4 {
            return None;
        }
        let len = usize::try_from(width)
            .ok()?
            .checked_mul(usize::try_from(height).ok()?)?
            .checked_mul(4)?;
        let mut rgba = vec![0u8; len];
        self.reader.read_exact(&mut rgba).ok()?;
        Some(PamFrame {
            width,
            height,
            rgba,
        })
    }
}

fn read_line(reader: &mut impl BufRead, line: &mut String) -> bool {
    line.clear();
    matches!(reader.read_line(line), Ok(n) if n > 0)
}

/// `Duration: 00:01:02.50` from an FFmpeg log line.
fn parse_duration_ms(line: &str) -> Option<i64> {
    let rest = line.split_once("Duration:")?.1.trim_start();
    let time = rest.split(',').next()?.trim();
    let mut parts = time.split(':');
    let hours: i64 = parts.next()?.parse().ok()?;
    let minutes: i64 = parts.next()?.parse().ok()?;
    let seconds: f64 = parts.next()?.parse().ok()?;
    let ms = hours * 3_600_000 + minutes * 60_000 + (seconds * 1000.0) as i64;
    (ms > 0).then_some(ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn pam(width: u32, height: u32, pixels: &[u8]) -> Vec<u8> {
        let mut out = format!(
            "P7\nWIDTH {width}\nHEIGHT {height}\nDEPTH 4\nMAXVAL 255\nTUPLTYPE RGB_ALPHA\nENDHDR\n"
        )
        .into_bytes();
        out.extend_from_slice(pixels);
        out
    }

    #[test]
    fn reads_pam_frames() {
        let pixels = [1u8, 2, 3, 4, 5, 6, 7, 8];
        let data = pam(2, 1, &pixels);
        let mut reader = PamReader::new(Cursor::new(data));
        let frame = reader.next().expect("one frame");
        assert_eq!((frame.width, frame.height), (2, 1));
        assert_eq!(frame.rgba, pixels);
        assert!(reader.next().is_none());
    }

    #[test]
    fn rejects_a_broken_pam_header() {
        let mut reader = PamReader::new(Cursor::new(b"P7\nWIDTH 2\nDEPTH 3\nENDHDR\n".to_vec()));
        assert!(reader.next().is_none());
    }

    #[test]
    fn reads_the_ffmpeg_duration() {
        assert_eq!(
            parse_duration_ms("  Duration: 00:01:02.50, start: 0.000000, bitrate: 802 kb/s"),
            Some(62_500)
        );
        assert_eq!(parse_duration_ms("  Duration: N/A, bitrate: N/A"), None);
    }

    #[test]
    fn frame_commands_seek_and_scale() {
        let path = Path::new("clip.mp4");
        let video = video_command(Path::new("ffmpeg"), path, 2_500);
        let args: Vec<_> = video
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(
            args.windows(2)
                .any(|pair| pair[0] == "-ss" && pair[1] == "2.500")
        );
        assert!(args.iter().any(|arg| arg.contains("fps=30")));
        let audio = audio_command(Path::new("ffmpeg"), path, 2_500);
        let args: Vec<_> = audio
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(
            args.windows(2)
                .any(|pair| pair[0] == "-ac" && pair[1] == "2")
        );
        assert!(
            args.windows(2)
                .any(|pair| pair[0] == "-ar" && pair[1] == "44100")
        );
    }

    #[test]
    fn the_clock_stops_while_paused() {
        let mut clock = Clock::default();
        clock.start();
        thread::sleep(Duration::from_millis(30));
        clock.pause();
        let stopped = clock.now_ms();
        thread::sleep(Duration::from_millis(30));
        assert_eq!(clock.now_ms(), stopped);
        clock.resume();
        thread::sleep(Duration::from_millis(10));
        assert!(clock.now_ms() >= stopped);
    }
}
