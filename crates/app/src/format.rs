//! Pure formatting, parsing and timing helpers shared by the window views.
//!
//! Kept free of GPUI views and entity state so they can be unit-tested directly.

use gpui_kit::ImageFormat;

/// Slowest single-frame step of a wheel glide, in pixels.
const WHEEL_FRAME_PX: f32 = 16.;
/// Fastest single-frame step of a wheel glide, in pixels.
const WHEEL_MAX_FRAME_PX: f32 = 32.;

/// The image format of downloaded bytes, by their signature.
pub(crate) fn image_format(bytes: &[u8]) -> Option<ImageFormat> {
    let head = &bytes[..bytes.len().min(256)];
    let text = String::from_utf8_lossy(head);
    if bytes.starts_with(b"\x89PNG") {
        Some(ImageFormat::Png)
    } else if bytes.starts_with(&[0xFF, 0xD8]) {
        Some(ImageFormat::Jpeg)
    } else if bytes.starts_with(b"GIF8") {
        Some(ImageFormat::Gif)
    } else if bytes.len() > 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some(ImageFormat::Webp)
    } else if bytes.starts_with(b"BM") {
        Some(ImageFormat::Bmp)
    } else if text.trim_start().starts_with("<svg") || text.trim_start().starts_with("<?xml") {
        Some(ImageFormat::Svg)
    } else {
        None
    }
}

/// "245 КБ" style size.
pub(crate) fn human_size(bytes: i64) -> String {
    let b = bytes.max(0) as f64;
    if b >= 1024.0 * 1024.0 * 1024.0 {
        format!("{:.1} ГБ", b / (1024.0 * 1024.0 * 1024.0))
    } else if b >= 1024.0 * 1024.0 {
        format!("{:.1} МБ", b / (1024.0 * 1024.0))
    } else if b >= 1024.0 {
        format!("{:.0} КБ", b / 1024.0)
    } else {
        format!("{} Б", bytes.max(0))
    }
}

/// "0:42", "12:05" or "1:02:03" for a length in ms.
pub(crate) fn media_duration(ms: i64) -> String {
    let s = ms.max(0) / 1000;
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// `+79000000000` from what the user typed: digits with a leading `+`; a Russian `8...` or
/// `9...` gets `+7`. `None` when it cannot be an E.164 phone number or contains letters.
pub(crate) fn normalize_phone(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let body = trimmed.strip_prefix('+').unwrap_or(trimmed);
    if body.contains('+')
        || body
            .chars()
            .any(|c| !(c.is_ascii_digit() || matches!(c, ' ' | '(' | ')' | '-' | '.' | '\u{00a0}')))
    {
        return None;
    }
    let digits: String = body.chars().filter(char::is_ascii_digit).collect();
    let digits = match (
        trimmed.starts_with('+'),
        digits.len(),
        digits.chars().next(),
    ) {
        (false, 11, Some('8')) => format!("7{}", &digits[1..]),
        (false, 10, Some('9')) => format!("7{digits}"),
        _ => digits,
    };
    if (10..=15).contains(&digits.len()) && !digits.starts_with('0') {
        Some(format!("+{digits}"))
    } else {
        None
    }
}

pub(crate) fn zoned(ms: i64, tz: &jiff::tz::TimeZone) -> Option<jiff::ZonedDateTime> {
    jiff::Timestamp::from_millisecond(ms)
        .ok()
        .map(|t| t.to_zoned_datetime(tz.clone()))
}

/// "14:05" for today, "19.11" for other days, in the system time zone.
pub(crate) fn short_time(ms: i64) -> String {
    short_time_in(ms, jiff::Timestamp::now(), &jiff::tz::TimeZone::system())
}

pub(crate) fn short_time_in(ms: i64, now: jiff::Timestamp, tz: &jiff::tz::TimeZone) -> String {
    if ms <= 0 {
        return String::new();
    }
    let Some(at) = zoned(ms, tz) else {
        return String::new();
    };
    if at.date() == now.to_zoned_datetime(tz.clone()).date() {
        at.strftime("%H:%M").to_string()
    } else {
        at.strftime("%d.%m").to_string()
    }
}

/// "14:05" in the system time zone.
pub(crate) fn clock(ms: i64) -> String {
    zoned(ms, &jiff::tz::TimeZone::system())
        .map(|z| z.strftime("%H:%M").to_string())
        .unwrap_or_default()
}

/// "14.12 09:30" for messages of this year, with the year for older ones.
pub(crate) fn hit_time(ms: i64) -> String {
    let tz = jiff::tz::TimeZone::system();
    let Some(at) = zoned(ms, &tz) else {
        return String::new();
    };
    let now = jiff::Timestamp::now().to_zoned_datetime(tz);
    if at.year() == now.year() {
        at.strftime("%d.%m %H:%M").to_string()
    } else {
        at.strftime("%d.%m.%Y %H:%M").to_string()
    }
}

/// "Сегодня", "Вчера" or "19.11.2026" for the day of `ms`.
pub(crate) fn day_label(ms: i64) -> String {
    day_label_in(ms, jiff::Timestamp::now(), &jiff::tz::TimeZone::system())
}

pub(crate) fn day_label_in(ms: i64, now: jiff::Timestamp, tz: &jiff::tz::TimeZone) -> String {
    let Some(at) = zoned(ms, tz) else {
        return String::new();
    };
    let today = now.to_zoned_datetime(tz.clone()).date();
    if at.date() == today {
        "Сегодня".into()
    } else if today.yesterday().ok() == Some(at.date()) {
        "Вчера".into()
    } else {
        at.strftime("%d.%m.%Y").to_string()
    }
}

/// Convert a presence `seen` value (seconds or milliseconds; the exact unit on
/// this server field is not yet confirmed) to Unix milliseconds. Non-positive
/// values return `None`.
pub(crate) fn seen_ms(seen: i64) -> Option<i64> {
    if seen <= 0 {
        return None;
    }
    Some(if seen < 100_000_000_000 {
        seen.saturating_mul(1000)
    } else {
        seen
    })
}

/// Compact local date/time of a presence `seen` value (time only if today).
pub(crate) fn presence_seen_text(
    seen: i64,
    now: jiff::Timestamp,
    tz: &jiff::tz::TimeZone,
) -> Option<String> {
    let ms = seen_ms(seen)?;
    let at = zoned(ms, tz)?;
    let today = now.to_zoned_datetime(tz.clone());
    if at.date() == today.date() {
        Some(at.strftime("%H:%M").to_string())
    } else if at.year() == today.year() {
        Some(at.strftime("%d.%m %H:%M").to_string())
    } else {
        Some(at.strftime("%d.%m.%Y %H:%M").to_string())
    }
}

/// "14:05:09" for Unix ms in the system time zone.
pub(crate) fn clock_seconds(ms: i64) -> String {
    clock_seconds_in(ms, &jiff::tz::TimeZone::system())
}

pub(crate) fn clock_seconds_in(ms: i64, tz: &jiff::tz::TimeZone) -> String {
    zoned(ms, tz)
        .map(|z| z.strftime("%H:%M:%S").to_string())
        .unwrap_or_default()
}

/// How far to move on this frame. A fraction of what is left, capped at
/// [`WHEEL_MAX_FRAME_PX`] so a big notch starts smoothly, and never less than
/// [`WHEEL_FRAME_PX`] until the tail, so 120 Hz does not turn into a crawl.
pub(crate) fn glide_step(remaining: f32) -> f32 {
    let mag = remaining.abs();
    if mag < 0.5 {
        return 0.;
    }
    let step = (mag * 0.22)
        .clamp(WHEEL_FRAME_PX, WHEEL_MAX_FRAME_PX)
        .min(mag);
    remaining.signum() * step
}

/// Compact channel view counter in the Russian UI style: `999`, `12,2K`, `22,6K`, `1,5M`.
pub(crate) fn compact_views(views: i32) -> String {
    fn scaled(v: f64, suffix: &str) -> String {
        let s = format!("{v:.1}").replace('.', ",");
        let s = s
            .strip_suffix(",0")
            .map_or_else(|| s.clone(), str::to_string);
        format!("{s}{suffix}")
    }
    let n = f64::from(views.max(0));
    if n < 1_000. {
        format!("{}", views.max(0))
    } else if n < 1_000_000. {
        scaled(n / 1_000., "K")
    } else {
        scaled(n / 1_000_000., "M")
    }
}

/// Label of the comments footer on a channel post: a count with Russian plural, or an
/// invitation to comment when there are no comments yet.
pub(crate) fn comments_label(count: Option<i32>) -> String {
    match count {
        Some(n) if n > 0 => format!(
            "{n} {}",
            crate::backend::plural(i64::from(n), "комментарий", "комментария", "комментариев")
        ),
        _ => "Комментировать".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        clock_seconds_in, day_label_in, glide_step, human_size, image_format, media_duration,
        normalize_phone, presence_seen_text, seen_ms, short_time_in,
    };
    use gpui_kit::ImageFormat;

    #[test]
    fn a_wheel_notch_is_spread_over_frames() {
        assert_eq!(glide_step(-44.), -16.);
        assert_eq!(glide_step(-12.), -12.);
        assert_eq!(glide_step(-300.), -32.);
        assert_eq!(glide_step(44.), 16.);
        assert_eq!(glide_step(0.2), 0.);
    }

    #[test]
    fn local_time_today_and_date_otherwise() {
        let tz = jiff::tz::TimeZone::get("Asia/Krasnoyarsk").unwrap();
        let noon_utc = 1_795_089_600_000;
        let now = jiff::Timestamp::from_millisecond(noon_utc + 60_000).unwrap();
        assert_eq!(short_time_in(noon_utc, now, &tz), "19:00");
        assert_eq!(short_time_in(noon_utc - 86_400_000, now, &tz), "18.11");
        assert_eq!(short_time_in(noon_utc + 8 * 3_600_000, now, &tz), "20.11");
        assert_eq!(short_time_in(0, now, &tz), "");
    }

    #[test]
    fn day_labels() {
        let tz = jiff::tz::TimeZone::get("Asia/Krasnoyarsk").unwrap();
        let noon_utc = 1_795_089_600_000;
        let now = jiff::Timestamp::from_millisecond(noon_utc).unwrap();
        assert_eq!(day_label_in(noon_utc, now, &tz), "Сегодня");
        assert_eq!(day_label_in(noon_utc - 86_400_000, now, &tz), "Вчера");
        assert_eq!(
            day_label_in(noon_utc - 3 * 86_400_000, now, &tz),
            "16.11.2026"
        );
    }

    #[test]
    fn phone_numbers() {
        assert_eq!(
            normalize_phone("+7 900 123-45-67").as_deref(),
            Some("+79001234567")
        );
        assert_eq!(
            normalize_phone("8 (900) 123-45-67").as_deref(),
            Some("+79001234567")
        );
        assert_eq!(
            normalize_phone("9001234567").as_deref(),
            Some("+79001234567")
        );
        assert_eq!(
            normalize_phone("+375 29 123 45 67").as_deref(),
            Some("+375291234567")
        );
        assert_eq!(normalize_phone("123"), None);
        assert_eq!(normalize_phone("call +7 900 123-45-67 now"), None);
        assert_eq!(normalize_phone("+7+9001234567"), None);
        assert_eq!(normalize_phone("+0 123 456 7890"), None);
    }

    #[test]
    fn durations() {
        assert_eq!(media_duration(0), "0:00");
        assert_eq!(media_duration(-5), "0:00");
        assert_eq!(media_duration(42_000), "0:42");
        assert_eq!(media_duration(725_400), "12:05");
        assert_eq!(media_duration(3_723_000), "1:02:03");
    }

    #[test]
    fn presence_seen_accepts_seconds_and_milliseconds() {
        assert_eq!(seen_ms(0), None);
        assert_eq!(seen_ms(-10), None);
        assert_eq!(seen_ms(1_795_089_600), Some(1_795_089_600_000));
        assert_eq!(seen_ms(1_795_089_600_000), Some(1_795_089_600_000));
        let tz = jiff::tz::TimeZone::get("Asia/Krasnoyarsk").unwrap();
        let now = jiff::Timestamp::from_millisecond(1_795_089_660_000).unwrap();
        assert_eq!(
            presence_seen_text(1_795_089_600, now, &tz).as_deref(),
            Some("19:00")
        );
        assert_eq!(
            presence_seen_text(1_795_089_600_000, now, &tz).as_deref(),
            Some("19:00")
        );
        assert_eq!(
            clock_seconds_in(1_795_089_600_000, &tz).as_str(),
            "19:00:00"
        );
    }

    #[test]
    fn image_signatures() {
        assert!(matches!(
            image_format(b"\x89PNG\r\n\x1a\n...."),
            Some(ImageFormat::Png)
        ));
        assert!(matches!(
            image_format(&[0xFF, 0xD8, 0xFF, 0xE0]),
            Some(ImageFormat::Jpeg)
        ));
        assert!(matches!(
            image_format(b"RIFF\0\0\0\0WEBPVP8 "),
            Some(ImageFormat::Webp)
        ));
        assert!(matches!(
            image_format(b"<svg xmlns=..."),
            Some(ImageFormat::Svg)
        ));
        assert!(image_format(b"not an image").is_none());
    }

    #[test]
    fn sizes() {
        assert_eq!(human_size(512), "512 Б");
        assert_eq!(human_size(245_760), "240 КБ");
        assert_eq!(human_size(5 * 1024 * 1024), "5.0 МБ");
    }
}

/// Subtitle of «Семейная защита» from `UserSettings.FAMILY_PROTECTION`.
pub(crate) fn family_protection_label(value: Option<&str>) -> String {
    match value {
        None | Some("") | Some("OFF") | Some("DISABLED") | Some("NONE") => "Отключена".to_string(),
        Some("ON") | Some("ENABLED") => "Включена".to_string(),
        Some(other) => other.to_string(),
    }
}

#[cfg(test)]
mod post_stats_format_tests {
    #[test]
    fn compact_views_ru() {
        assert_eq!(super::compact_views(86), "86");
        assert_eq!(super::compact_views(999), "999");
        assert_eq!(super::compact_views(1000), "1K");
        assert_eq!(super::compact_views(12200), "12,2K");
        assert_eq!(super::compact_views(22600), "22,6K");
        assert_eq!(super::compact_views(12500), "12,5K");
        assert_eq!(super::compact_views(1_200_000), "1,2M");
        assert_eq!(super::compact_views(2_000_000), "2M");
        assert_eq!(super::compact_views(-5), "0");
    }

    #[test]
    fn comments_label_ru() {
        assert_eq!(super::comments_label(None), "Комментировать");
        assert_eq!(super::comments_label(Some(0)), "Комментировать");
        assert_eq!(super::comments_label(Some(1)), "1 комментарий");
        assert_eq!(super::comments_label(Some(5)), "5 комментариев");
        assert_eq!(super::comments_label(Some(21)), "21 комментарий");
        assert_eq!(super::comments_label(Some(23)), "23 комментария");
        assert_eq!(super::comments_label(Some(25)), "25 комментариев");
    }

    #[test]
    fn family_protection_labels() {
        assert_eq!(super::family_protection_label(None), "Отключена");
        assert_eq!(super::family_protection_label(Some("OFF")), "Отключена");
        assert_eq!(super::family_protection_label(Some("ENABLED")), "Включена");
        assert_eq!(super::family_protection_label(Some("ACTIVE")), "ACTIVE");
    }
}
