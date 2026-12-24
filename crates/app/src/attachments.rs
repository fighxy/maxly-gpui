//! Pure rules and helpers for outgoing attachments (composer staging, clipboard
//! paste, drag-and-drop) and for saving media files to the Downloads folder.
//!
//! Kept free of GPUI view state so every policy decision is unit-testable.

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use gpui_kit::ImageFormat;

use crate::format::{image_format, zoned};

/// Prefix of local image URLs used while an outgoing photo is uploading.
pub(crate) const LOCAL_IMAGE_PREFIX: &str = "local-file://";

/// Largest file the client uploads (2 GiB).
pub(crate) const MAX_UPLOAD_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// How many files one staged message may carry.
pub(crate) const MAX_STAGE_COUNT: usize = 10;

/// Longest base file name we write to disk, in bytes (leaves room for ` (12)`).
const MAX_NAME_BYTES: usize = 180;

/// One file attached to the composer draft, not sent yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StagedFile {
    /// Unique id of this chip within the app session.
    pub id: u64,
    /// Path on disk (clipboard images live in a session temp folder).
    pub path: PathBuf,
    /// Display and upload name.
    pub name: String,
    /// File size in bytes.
    pub size: i64,
    /// Whether it uploads as a photo (true) or a document file (false).
    pub photo: bool,
    /// Whether we created `path` ourselves from clipboard bytes and must remove it.
    pub temp: bool,
}

/// URL key for showing a local image file before the server answers.
pub(crate) fn local_image_url(path: &Path) -> String {
    format!("{LOCAL_IMAGE_PREFIX}{}", path.display())
}

/// Local path behind a [`local_image_url`], if `url` is one.
pub(crate) fn local_image_path(url: &str) -> Option<&Path> {
    url.strip_prefix(LOCAL_IMAGE_PREFIX).map(Path::new)
}

/// Whether bytes belong to an image format MAX accepts as a photo attachment.
pub(crate) fn is_raster_photo_bytes(bytes: &[u8]) -> bool {
    matches!(
        image_format(bytes),
        Some(
            ImageFormat::Png
                | ImageFormat::Jpeg
                | ImageFormat::Webp
                | ImageFormat::Gif
                | ImageFormat::Bmp
        )
    )
}

/// Decide whether a staged file goes up as a photo or as a file.
///
/// Content signature wins over the extension: a renamed `.png` archive is sent as
/// a file rather than failing photo upload, while an extensionless PNG from the
/// clipboard is sent as a photo. Vector SVG goes as a file so bytes stay exact.
pub(crate) fn looks_like_photo(name: &str, header: &[u8]) -> bool {
    if is_raster_photo_bytes(header) {
        return true;
    }
    if crate::format::image_format(header).is_some() || looks_like_non_image_bytes(header) {
        return false;
    }
    max_core::media::is_photo_name(name)
}

/// MIME type matching a photo's bytes (or its name for formats without a signature check).
pub(crate) fn photo_mime_for(name: &str, header: &[u8]) -> &'static str {
    match image_format(header) {
        Some(ImageFormat::Png) => "image/png",
        Some(ImageFormat::Jpeg) => "image/jpeg",
        Some(ImageFormat::Webp) => "image/webp",
        Some(ImageFormat::Gif) => "image/gif",
        Some(ImageFormat::Bmp) => "image/bmp",
        _ => max_core::media::photo_mime(name),
    }
}

fn looks_like_non_image_bytes(header: &[u8]) -> bool {
    header.starts_with(b"%PDF")
        || header.starts_with(b"PK\x03\x04")
        || header.starts_with(b"\x7fELF")
        || (header.len() >= 12 && &header[4..8] == b"ftyp")
}

/// File extension matching bytes, falling back to the hint's extension.
pub(crate) fn photo_ext_for_bytes(bytes: &[u8], hint: &str) -> &'static str {
    match image_format(bytes) {
        Some(ImageFormat::Png) => "png",
        Some(ImageFormat::Jpeg) => "jpg",
        Some(ImageFormat::Webp) => "webp",
        Some(ImageFormat::Gif) => "gif",
        Some(ImageFormat::Bmp) => "bmp",
        Some(ImageFormat::Svg) => "svg",
        _ => match hint.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()) {
            Some(e) if e == "jpeg" => "jpg",
            Some(e)
                if e.len() <= 5
                    && e.chars().all(|c| c.is_ascii_alphanumeric())
                    && !e.is_empty() =>
            {
                // Only extensions we can hand back as a static string.
                match e.as_str() {
                    "png" => "png",
                    "webp" => "webp",
                    "gif" => "gif",
                    "bmp" => "bmp",
                    "heic" => "heic",
                    "tif" => "tiff",
                    "tiff" => "tiff",
                    _ => "jpg",
                }
            }
            _ => "jpg",
        },
    }
}

/// Convert a clipboard image to PNG bytes when needed.
///
/// Returns `(bytes, extension)`. PNG bytes that already carry a PNG signature pass
/// through unchanged (no quality loss, no re-encode cost). Formats GPUI can supply
/// from the clipboard (JPEG/WebP/GIF/BMP/TIFF/ICO) are decoded and encoded as PNG
/// so the file name and upload MIME always match. SVG is returned as raw `.svg`
/// bytes and staged as a file.
pub(crate) fn clipboard_image_payload(
    format: ImageFormat,
    bytes: &[u8],
) -> Option<(Vec<u8>, &'static str)> {
    if bytes.is_empty() {
        return None;
    }
    if format == ImageFormat::Png && bytes.starts_with(b"\x89PNG") {
        return Some((bytes.to_vec(), "png"));
    }
    if format == ImageFormat::Svg || image_format(bytes) == Some(ImageFormat::Svg) {
        return Some((bytes.to_vec(), "svg"));
    }
    let decoded = image::load_from_memory(bytes).ok()?;
    let mut out = Vec::new();
    decoded
        .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .ok()?;
    Some((out, "png"))
}

/// Build a readable PNG thumbnail of a local photo for the staging chip.
pub(crate) fn make_thumb_png(path: &Path, max_side: u32) -> Option<Vec<u8>> {
    let reader = image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?;
    let decoded = reader.decode().ok()?;
    let thumb = decoded.thumbnail(max_side, max_side);
    let mut out = Vec::new();
    thumb
        .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .ok()?;
    Some(out)
}

/// Clean a user- or server-supplied file name for a local folder.
///
/// Keeps only the last path component, replaces control and shell/Windows-unsafe
/// characters, refuses dot-only names and Windows reserved stems, and bounds the
/// length without cutting a UTF-8 character or the extension.
pub(crate) fn sanitize_file_name(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_control() || "<>:\"|?*".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let cleaned = cleaned.trim().trim_end_matches('.').to_string();
    if cleaned.is_empty() || cleaned.chars().all(|c| c == '.') {
        return "file".into();
    }
    let (stem, ext) = split_name_ext(&cleaned);
    let upper = stem.to_ascii_uppercase();
    let reserved = matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (upper.len() == 4
            && (upper.starts_with("COM") || upper.starts_with("LPT"))
            && matches!(upper.as_bytes()[3], b'1'..=b'9'));
    let stem = if reserved { format!("_{stem}") } else { stem };
    let budget = MAX_NAME_BYTES.saturating_sub(ext.len());
    let mut stem = stem;
    while stem.len() > budget {
        let Some((cut, _)) = stem.char_indices().next_back() else {
            break;
        };
        stem.truncate(cut);
    }
    let mut out = format!("{stem}{ext}");
    out = out.trim_end_matches(' ').to_string();
    if out.is_empty() || out.chars().all(|c| c == '.') {
        "file".into()
    } else {
        out
    }
}

fn split_name_ext(clean: &str) -> (String, String) {
    match clean.rsplit_once('.') {
        Some((s, e))
            if !s.is_empty()
                && !s.chars().all(|c| c == '.')
                && e.len() <= 16
                && e.chars().all(|c| c.is_ascii_alphanumeric()) =>
        {
            (s.to_string(), format!(".{e}"))
        }
        _ => (clean.to_string(), String::new()),
    }
}

fn candidate_in(dir: &Path, clean: &str, attempt: u32) -> PathBuf {
    if attempt == 0 {
        return dir.join(clean);
    }
    let (stem, ext) = split_name_ext(clean);
    dir.join(format!("{stem} ({attempt}){ext}"))
}

/// Atomically write a new uniquely named file into `dir`.
///
/// `create_new(true)` makes concurrent savers of identical names pick different
/// `(n)` suffixes without a check-then-write race. A failed write removes its
/// partial file rather than leaving a truncated document behind.
pub(crate) fn save_unique_in(
    dir: &Path,
    name: &str,
    mut write_body: impl FnMut(&mut std::fs::File) -> std::io::Result<()>,
) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let clean = sanitize_file_name(name);
    for attempt in 0..10_000u32 {
        let path = candidate_in(dir, &clean, attempt);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                if let Err(e) = write_body(&mut file) {
                    drop(file);
                    let _ = std::fs::remove_file(&path);
                    return Err(e);
                }
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "не удалось подобрать свободное имя файла",
    ))
}

/// Copy an existing local file (e.g. a cached video without extension) to `dir`.
pub(crate) fn copy_unique_in(dir: &Path, name: &str, src: &Path) -> std::io::Result<PathBuf> {
    save_unique_in(dir, name, |dst| {
        let mut input = std::fs::File::open(src)?;
        std::io::copy(&mut input, dst).map(|_| ())
    })
}

/// Parse an RFC 2483 `text/uri-list` payload into local paths.
///
/// Only `file://` URIs and bare absolute paths become files; comments (`#…`) and
/// remote `http(s)://` URLs are ignored.
pub(crate) fn parse_uri_list(text: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r').trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let raw_path = if let Some(rest) = line.strip_prefix("file://") {
            if let Some(rest) = rest.strip_prefix("localhost/") {
                format!("/{rest}")
            } else if let Some((host, path)) = rest.split_once('/') {
                if host.is_empty() {
                    format!("/{path}")
                } else {
                    // Non-local host: `file://server/share` is a UNC-like path, keep it only on empty host.
                    continue;
                }
            } else {
                continue;
            }
        } else if line.starts_with('/') {
            line.to_string()
        } else {
            continue;
        };
        let decoded = percent_decode(&raw_path);
        let path = PathBuf::from(decoded);
        if !out.contains(&path) {
            out.push(path);
        }
    }
    out
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Session folder for images pasted from the clipboard.
pub(crate) fn paste_temp_dir() -> PathBuf {
    std::env::temp_dir().join(format!("maxly-paste-{}", std::process::id()))
}

/// Write clipboard bytes into a readable file inside [`paste_temp_dir`].
pub(crate) fn write_clipboard_temp(bytes: &[u8], ext: &str) -> std::io::Result<PathBuf> {
    let dir = paste_temp_dir();
    std::fs::create_dir_all(&dir)?;
    let now = jiff::Timestamp::now();
    let stamp = zoned(now.as_millisecond(), &jiff::tz::TimeZone::system())
        .map(|z| z.strftime("%Y%m%d-%H%M%S").to_string())
        .unwrap_or_else(|| now.as_millisecond().to_string());
    for n in 0..1000u32 {
        let suffix = if n == 0 {
            String::new()
        } else {
            format!("-{n}")
        };
        let name = format!("image-{stamp}{suffix}.{ext}");
        let path = dir.join(&name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                file.write_all(bytes)?;
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "слишком много вставок за секунду",
    ))
}

/// Remove stale clipboard temp folders left by sessions that exited abruptly.
pub(crate) fn cleanup_old_paste_dirs() {
    let current = paste_temp_dir();
    let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(24 * 3600);
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path == current
            || !entry
                .file_name()
                .to_string_lossy()
                .starts_with("maxly-paste-")
        {
            continue;
        }
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .map(|t| t < cutoff)
            .unwrap_or(false);
        if old {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

/// Read first `limit` bytes of a file for signature sniffing.
pub(crate) fn read_header(path: &Path, limit: usize) -> Vec<u8> {
    std::fs::File::open(path)
        .and_then(|mut f| {
            let mut buf = vec![0u8; limit];
            let n = f.read(&mut buf)?;
            buf.truncate(n);
            Ok(buf)
        })
        .unwrap_or_default()
}

/// Russian plural form selector (`1 файл`, `3 файла`, `12 файлов`).
pub(crate) fn plural_ru<'a>(n: usize, one: &'a str, few: &'a str, many: &'a str) -> &'a str {
    let n10 = n % 10;
    let n100 = n % 100;
    if n10 == 1 && n100 != 11 {
        one
    } else if (2..=4).contains(&n10) && !(12..=14).contains(&n100) {
        few
    } else {
        many
    }
}

/// Human summary like `"3 фото и 2 файла"`, `"5 файлов"`, `"4 фото"`.
pub(crate) fn describe_attachments(photos: usize, files: usize) -> String {
    let total = photos + files;
    if total == 0 {
        return String::new();
    }
    if photos > 0 && files > 0 {
        return format!(
            "{photos} {} и {files} {}",
            plural_ru(photos, "фото", "фото", "фото"),
            plural_ru(files, "файл", "файла", "файлов"),
        );
    }
    if photos > 0 {
        let w = plural_ru(photos, "фотография", "фотографии", "фотографий");
        return format!("{photos} {w}");
    }
    let w = plural_ru(files, "файл", "файла", "файлов");
    format!("{files} {w}")
}

/// Read `text/uri-list` from the Linux X11 `CLIPBOARD` selection.
///
/// GPUI 0.3's X11 clipboard adapter only asks for text and image targets, so
/// files copied in Nautilus/Dolphin/Thunar would otherwise never reach `on_paste`.
/// Uses safe `x11rb` calls on a short non-blocking poll loop, with ICCCM INCR
/// support and a hard byte cap. Returns an empty vec when Wayland is in charge or
/// nothing suitable is on the clipboard.
#[cfg(target_os = "linux")]
pub(crate) fn read_x11_uri_list() -> Vec<PathBuf> {
    use std::time::{Duration, Instant};

    use x11rb::connection::Connection as _;
    use x11rb::protocol::Event;
    use x11rb::protocol::xproto::{
        AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, Property,
    };
    use x11rb::rust_connection::RustConnection;

    const MAX_BYTES: usize = 8 * 1024 * 1024;
    let Ok((conn, screen_num)) = RustConnection::connect(None) else {
        return Vec::new();
    };
    let screen = &conn.setup().roots[screen_num];
    let atom = |name: &[u8]| -> Option<u32> {
        conn.intern_atom(false, name)
            .ok()?
            .reply()
            .ok()
            .map(|r| r.atom)
    };
    let (Some(clipboard), Some(uri_list), Some(prop), Some(incr)) = (
        atom(b"CLIPBOARD"),
        atom(b"text/uri-list"),
        atom(b"_MAXLY_URIS"),
        atom(b"INCR"),
    ) else {
        return Vec::new();
    };
    let owner = conn
        .get_selection_owner(clipboard)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.owner)
        .unwrap_or(0);
    if owner == 0 {
        return Vec::new();
    }
    let Ok(win) = conn.generate_id() else {
        return Vec::new();
    };
    if conn
        .create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            win,
            screen.root,
            0,
            0,
            1,
            1,
            0,
            x11rb::protocol::xproto::WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )
        .is_err()
    {
        return Vec::new();
    }
    let cleanup = || {
        let _ = conn.destroy_window(win);
        let _ = conn.flush();
    };

    if conn
        .convert_selection(win, clipboard, uri_list, prop, x11rb::CURRENT_TIME)
        .is_err()
    {
        cleanup();
        return Vec::new();
    }
    let _ = conn.flush();

    let mut bytes = Vec::new();
    let mut incr_mode = false;
    let deadline = Instant::now() + Duration::from_millis(250);

    'poll: while Instant::now() < deadline {
        match conn.poll_for_event() {
            Ok(Some(Event::SelectionNotify(ev))) if ev.requestor == win && !incr_mode => {
                if ev.property != prop {
                    break 'poll;
                }
                let Ok(cookie) = conn.get_property(true, win, prop, AtomEnum::ANY, 0, u32::MAX / 4)
                else {
                    break 'poll;
                };
                let Ok(reply) = cookie.reply() else {
                    break 'poll;
                };
                if reply.type_ == incr {
                    // Re-delete with type INCR so the owner starts sending chunks.
                    let _ = conn.get_property(true, win, prop, incr, 0, u32::MAX / 4);
                    incr_mode = true;
                } else {
                    if reply.value.len() <= MAX_BYTES {
                        bytes.extend_from_slice(&reply.value);
                    }
                    break 'poll;
                }
            }
            Ok(Some(Event::PropertyNotify(ev)))
                if incr_mode
                    && ev.window == win
                    && ev.atom == prop
                    && ev.state == Property::NEW_VALUE =>
            {
                let Ok(cookie) = conn.get_property(true, win, prop, uri_list, 0, u32::MAX / 4)
                else {
                    break 'poll;
                };
                let Ok(reply) = cookie.reply() else {
                    break 'poll;
                };
                if reply.value_len == 0 {
                    break 'poll;
                }
                if bytes.len() + reply.value.len() > MAX_BYTES {
                    break 'poll;
                }
                bytes.extend_from_slice(&reply.value);
            }
            Ok(Some(_)) => {}
            Ok(None) => std::thread::sleep(Duration::from_millis(4)),
            Err(_) => break 'poll,
        }
    }
    cleanup();
    if bytes.is_empty() {
        Vec::new()
    } else {
        parse_uri_list(&String::from_utf8_lossy(&bytes))
    }
}

/// Extract raw clipboard images and file paths from GPUI clipboard entries.
pub(crate) fn clipboard_media_entries(
    item: &gpui_kit::ClipboardItem,
) -> (Vec<(ImageFormat, Vec<u8>)>, Vec<PathBuf>) {
    use gpui_kit::ClipboardEntry;

    let mut images = Vec::new();
    let mut paths = Vec::new();
    for entry in item.entries() {
        match entry {
            ClipboardEntry::Image(image) => images.push((image.format, image.bytes.clone())),
            ClipboardEntry::ExternalPaths(ext) => paths.extend(ext.paths().iter().cloned()),
            ClipboardEntry::String(_) => {}
        }
    }
    (images, paths)
}

/// When a pasted text payload consists solely of `file://` URIs (as some file
/// managers put on `text/plain`), return their paths instead of pasting raw URIs.
pub(crate) fn text_file_uris(text: &str) -> Option<Vec<PathBuf>> {
    let mut saw_any = false;
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if line.starts_with('#') {
            continue;
        }
        if !line.starts_with("file://") {
            return None;
        }
        saw_any = true;
    }
    if !saw_any {
        return None;
    }
    let paths = parse_uri_list(text);
    (!paths.is_empty()).then_some(paths)
}

/// Non-Linux platforms get file paths straight from `ClipboardEntry::ExternalPaths`.
#[cfg(not(target_os = "linux"))]
pub(crate) fn read_x11_uri_list() -> Vec<PathBuf> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_keeps_clean_names_and_drops_paths() {
        assert_eq!(sanitize_file_name("Маршрут.pdf"), "Маршрут.pdf");
        assert_eq!(sanitize_file_name("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_file_name("C:\\Users\\me\\pic.png"), "pic.png");
        assert_eq!(sanitize_file_name("a/b.png"), "b.png");
        assert_eq!(sanitize_file_name("a<b>:c?.txt"), "a_b__c_.txt");
        assert_eq!(sanitize_file_name("   ..  "), "file");
        assert_eq!(sanitize_file_name(""), "file");
        assert_eq!(sanitize_file_name(".bashrc"), ".bashrc");
        assert_eq!(sanitize_file_name("report."), "report");
        assert_eq!(sanitize_file_name("CON.txt"), "_CON.txt");
        assert_eq!(sanitize_file_name("LPT1"), "_LPT1");
    }

    #[test]
    fn sanitize_bounds_length_without_breaking_utf8_or_ext() {
        let long = format!("{}.png", "я".repeat(400));
        let clean = sanitize_file_name(&long);
        assert!(clean.len() <= MAX_NAME_BYTES, "len={}", clean.len());
        assert!(clean.ends_with(".png"));
        assert!(clean.is_char_boundary(clean.len() - 4));
        let weird = format!("x.{}", "a".repeat(60));
        let clean = sanitize_file_name(&weird);
        assert!(clean.len() <= MAX_NAME_BYTES);
    }

    #[test]
    fn save_unique_never_overwrites_and_cleans_failures() {
        let dir = tempfile::tempdir().unwrap();
        let first = save_unique_in(dir.path(), "pic.png", |f| f.write_all(b"one")).unwrap();
        let second = save_unique_in(dir.path(), "pic.png", |f| f.write_all(b"two")).unwrap();
        assert_eq!(first, dir.path().join("pic.png"));
        assert_eq!(second, dir.path().join("pic (1).png"));
        assert_eq!(std::fs::read(&first).unwrap(), b"one");
        assert_eq!(std::fs::read(&second).unwrap(), b"two");

        let err = save_unique_in(dir.path(), "broken.pdf", |f| {
            f.write_all(b"partial")?;
            Err(std::io::Error::other("disk full"))
        });
        assert!(err.is_err());
        assert!(!dir.path().join("broken.pdf").exists());
    }

    #[test]
    fn copy_unique_copies_without_extension_source() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("deadbeefsha256");
        std::fs::write(&src, b"mp4-bytes").unwrap();
        let dst_dir = dir.path().join("out");
        let saved = copy_unique_in(&dst_dir, "video_42.mp4", &src).unwrap();
        assert_eq!(saved, dst_dir.join("video_42.mp4"));
        assert_eq!(std::fs::read(saved).unwrap(), b"mp4-bytes");
    }

    #[test]
    fn uri_list_handles_comments_percent_and_non_file_uris() {
        let text = "# comment\r\nfile:///tmp/My%20Photo.jpg\r\nfile://localhost/tmp/doc%2C1.pdf\nhttps://example.com/skip.png\nfile://remotehost/share/a.txt\n";
        let paths = parse_uri_list(text);
        assert_eq!(
            paths,
            vec![
                PathBuf::from("/tmp/My Photo.jpg"),
                PathBuf::from("/tmp/doc,1.pdf"),
            ]
        );
    }

    #[test]
    fn photo_detection_prefers_magic_over_extension() {
        assert!(looks_like_photo("noext", b"\x89PNG\r\n\x1a\nrest"));
        assert!(looks_like_photo("fake.png", b"\x89PNG\r\n\x1a\n"));
        assert!(!looks_like_photo("fake.png", b"%PDF-1.7\n"));
        assert!(!looks_like_photo("archive.zip.png", b"PK\x03\x04stuff"));
        assert!(!looks_like_photo(
            "pic.svg",
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>"
        ));
        assert!(looks_like_photo("heic-pic.HEIC", b"...."));
    }

    #[test]
    fn clipboard_png_passthrough_and_bmp_to_png() {
        let png = b"\x89PNG\r\n\x1a\nmore";
        let (out, ext) = clipboard_image_payload(ImageFormat::Png, png).unwrap();
        assert_eq!(ext, "png");
        assert_eq!(out, png);

        let bmp = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            3,
            2,
            image::Rgba([10, 20, 30, 255]),
        ));
        let mut raw = Vec::new();
        bmp.write_to(&mut std::io::Cursor::new(&mut raw), image::ImageFormat::Bmp)
            .unwrap();
        let (png_bytes, ext) = clipboard_image_payload(ImageFormat::Bmp, &raw).unwrap();
        assert_eq!(ext, "png");
        assert!(png_bytes.starts_with(b"\x89PNG"));
    }

    #[test]
    fn plural_and_descriptions_are_natural() {
        assert_eq!(describe_attachments(0, 1), "1 файл");
        assert_eq!(describe_attachments(0, 3), "3 файла");
        assert_eq!(describe_attachments(0, 12), "12 файлов");
        assert_eq!(describe_attachments(1, 0), "1 фотография");
        assert_eq!(describe_attachments(3, 0), "3 фотографии");
        assert_eq!(describe_attachments(21, 0), "21 фотография");
        assert_eq!(describe_attachments(3, 2), "3 фото и 2 файла");
    }

    #[test]
    fn concurrent_saves_of_same_name_all_survive() {
        let dir = tempfile::tempdir().unwrap();
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let dir = dir.path().to_path_buf();
                std::thread::spawn(move || {
                    let body = format!("payload-{i}").into_bytes();
                    save_unique_in(&dir, "photo.jpg", |f| f.write_all(&body)).unwrap()
                })
            })
            .collect();
        let mut paths: Vec<PathBuf> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        paths.sort();
        paths.dedup();
        assert_eq!(paths.len(), 8);
        for p in &paths {
            let s = std::fs::read_to_string(p).unwrap();
            assert!(s.starts_with("payload-") && s.len() == 9, "{s}");
        }
    }

    #[test]
    fn text_file_uris_only_for_pure_uri_lists() {
        assert_eq!(
            text_file_uris("file:///tmp/a.png\nfile:///tmp/b.txt"),
            Some(vec![
                PathBuf::from("/tmp/a.png"),
                PathBuf::from("/tmp/b.txt")
            ])
        );
        assert!(text_file_uris("file:///tmp/a.png\nпривет").is_none());
        assert!(text_file_uris("просто текст").is_none());
    }
}
