//! Local interface settings (theme, font size), kept next to the profile as `ui.txt`
//! (`%LOCALAPPDATA%\maxly-gpui` on Windows, `~/.local/share/maxly-gpui` on Linux) in
//! `key=value` lines. Nothing here leaves the machine or holds account data.

use std::path::PathBuf;

/// Light, dark, or following the system.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeChoice {
    /// Follow the system appearance.
    #[default]
    System,
    /// Always light.
    Light,
    /// Always dark.
    Dark,
}

impl ThemeChoice {
    fn key(self) -> &'static str {
        match self {
            ThemeChoice::System => "system",
            ThemeChoice::Light => "light",
            ThemeChoice::Dark => "dark",
        }
    }

    fn parse(s: &str) -> Option<ThemeChoice> {
        match s {
            "system" => Some(ThemeChoice::System),
            "light" => Some(ThemeChoice::Light),
            "dark" => Some(ThemeChoice::Dark),
            _ => None,
        }
    }
}

/// Smallest base font size the appearance page offers, in px.
pub const FONT_SIZE_MIN: u8 = 12;
/// Largest base font size the appearance page offers, in px.
pub const FONT_SIZE_MAX: u8 = 24;
/// Default base font size, in px.
pub const FONT_SIZE_DEFAULT: u8 = 16;

/// Font families the appearance page offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FontChoice {
    /// The system UI font (`.SystemUIFont`).
    #[default]
    System,
    /// Golos Text, bundled with the app.
    Golos,
    /// PT Sans, bundled with the app.
    PtSans,
    /// PT Serif, bundled with the app.
    PtSerif,
}

impl FontChoice {
    /// Every choice, in the order the appearance page shows them.
    pub const ALL: [FontChoice; 4] = [
        FontChoice::System,
        FontChoice::Golos,
        FontChoice::PtSans,
        FontChoice::PtSerif,
    ];

    /// The value stored in `ui.txt`.
    pub fn key(self) -> &'static str {
        match self {
            FontChoice::System => "system",
            FontChoice::Golos => "golos",
            FontChoice::PtSans => "pt_sans",
            FontChoice::PtSerif => "pt_serif",
        }
    }

    /// Parse the stored value; `None` for unknown names.
    pub fn parse(s: &str) -> Option<FontChoice> {
        match s {
            "system" => Some(FontChoice::System),
            "golos" => Some(FontChoice::Golos),
            "pt_sans" => Some(FontChoice::PtSans),
            "pt_serif" => Some(FontChoice::PtSerif),
            _ => None,
        }
    }

    /// A small stable number for element ids.
    pub fn index(self) -> u64 {
        match self {
            FontChoice::System => 0,
            FontChoice::Golos => 1,
            FontChoice::PtSans => 2,
            FontChoice::PtSerif => 3,
        }
    }

    /// The name shown on its card.
    pub fn title(self) -> &'static str {
        match self {
            FontChoice::System => "Системный",
            FontChoice::Golos => "Golos Text",
            FontChoice::PtSans => "PT Sans",
            FontChoice::PtSerif => "PT Serif",
        }
    }
}

/// Default disk quota for images, MiB.
pub const DEFAULT_IMAGE_CACHE_MB: u16 = 512;
/// Default disk quota for video, MiB.
pub const DEFAULT_VIDEO_CACHE_MB: u16 = 1024;
/// Default disk quota for voice messages, MiB.
pub const DEFAULT_AUDIO_CACHE_MB: u16 = 64;
/// Fixed quota for animated emoji (Lottie) files, 32 MiB.
pub const EMOJI_CACHE_LIMIT: u64 = 32 * 1024 * 1024;

/// Allowed ranges for the MiB quota fields in `ui.txt`.
pub const IMAGE_CACHE_MB_RANGE: std::ops::RangeInclusive<u16> = 32..=20480;
pub const VIDEO_CACHE_MB_RANGE: std::ops::RangeInclusive<u16> = 64..=20480;
pub const AUDIO_CACHE_MB_RANGE: std::ops::RangeInclusive<u16> = 16..=1024;

fn parse_mb(value: &str, range: std::ops::RangeInclusive<u16>) -> Option<u16> {
    let n: u16 = value.trim().parse().ok()?;
    (n == 0 || range.contains(&n)).then_some(n)
}

fn quota_bytes(mb: u16) -> u64 {
    if mb == 0 {
        u64::MAX
    } else {
        u64::from(mb) * 1024 * 1024
    }
}

/// The interface settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UiSettings {
    /// Colour scheme.
    pub theme: ThemeChoice,
    /// Font family for the interface and messages.
    pub font: FontChoice,
    /// Base font size in px, [`FONT_SIZE_MIN`]..=[`FONT_SIZE_MAX`].
    pub font_size: u8,
    /// System notifications for new messages.
    pub notifications: bool,
    /// Show the message text in notifications (off: only who wrote).
    pub preview: bool,
    /// Closing the window hides it to the tray instead of quitting.
    pub close_to_tray: bool,
    /// Ghost mode: suppress online/presence signals, automatic read marks and typing hints.
    pub ghost: bool,
    /// Disk quota for photos, avatars, stickers and link previews, in MiB (0 = unlimited).
    pub cache_images_mb: u16,
    /// Disk quota for videos, in MiB (0 = unlimited).
    pub cache_video_mb: u16,
    /// Disk quota for voice messages, in MiB (0 = unlimited).
    pub cache_audio_mb: u16,
    /// Keep recent messages and the chat list snapshot in the encrypted database.
    pub cache_messages: bool,
}

impl Default for UiSettings {
    fn default() -> UiSettings {
        UiSettings {
            theme: ThemeChoice::System,
            font: FontChoice::System,
            font_size: FONT_SIZE_DEFAULT,
            notifications: true,
            preview: true,
            close_to_tray: true,
            ghost: false,
            cache_images_mb: DEFAULT_IMAGE_CACHE_MB,
            cache_video_mb: DEFAULT_VIDEO_CACHE_MB,
            cache_audio_mb: DEFAULT_AUDIO_CACHE_MB,
            cache_messages: true,
        }
    }
}

/// `on` / `off` for the file.
fn flag(on: bool) -> &'static str {
    if on { "on" } else { "off" }
}

impl UiSettings {
    /// Read from `text`; unknown keys and bad values keep the defaults.
    pub fn parse(text: &str) -> UiSettings {
        let mut s = UiSettings::default();
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            match key.trim() {
                "theme" => {
                    if let Some(t) = ThemeChoice::parse(value.trim()) {
                        s.theme = t;
                    }
                }
                "font" | "font_family" => {
                    if let Some(font) = FontChoice::parse(value.trim()) {
                        s.font = font;
                    }
                }
                "font_size" => {
                    if let Ok(n) = value.trim().parse::<u8>()
                        && (FONT_SIZE_MIN..=FONT_SIZE_MAX).contains(&n)
                    {
                        s.font_size = n;
                    }
                }
                key @ ("notifications" | "preview" | "close_to_tray" | "ghost") => {
                    let on = match value.trim() {
                        "on" => true,
                        "off" => false,
                        _ => continue,
                    };
                    match key {
                        "notifications" => s.notifications = on,
                        "preview" => s.preview = on,
                        "ghost" => s.ghost = on,
                        _ => s.close_to_tray = on,
                    }
                }
                "cache_images_mb" => {
                    if let Some(mb) = parse_mb(value, IMAGE_CACHE_MB_RANGE) {
                        s.cache_images_mb = mb;
                    }
                }
                "cache_video_mb" => {
                    if let Some(mb) = parse_mb(value, VIDEO_CACHE_MB_RANGE) {
                        s.cache_video_mb = mb;
                    }
                }
                "cache_audio_mb" => {
                    if let Some(mb) = parse_mb(value, AUDIO_CACHE_MB_RANGE) {
                        s.cache_audio_mb = mb;
                    }
                }
                "cache_messages" => match value.trim() {
                    "on" => s.cache_messages = true,
                    "off" => s.cache_messages = false,
                    _ => {}
                },
                _ => {}
            }
        }
        s
    }

    /// The file text.
    pub fn render(&self) -> String {
        format!(
            "theme={}\nfont={}\nfont_size={}\nnotifications={}\npreview={}\nclose_to_tray={}\nghost={}\ncache_images_mb={}\ncache_video_mb={}\ncache_audio_mb={}\ncache_messages={}\n",
            self.theme.key(),
            self.font.key(),
            self.font_size,
            flag(self.notifications),
            flag(self.preview),
            flag(self.close_to_tray),
            flag(self.ghost),
            self.cache_images_mb,
            self.cache_video_mb,
            self.cache_audio_mb,
            flag(self.cache_messages),
        )
    }

    /// Disk quotas of the media cache kinds. Animated emoji use a fixed small quota.
    pub fn cache_limits(&self) -> max_store::CacheLimits {
        max_store::CacheLimits {
            image: quota_bytes(self.cache_images_mb),
            video: quota_bytes(self.cache_video_mb),
            audio: quota_bytes(self.cache_audio_mb),
            emoji: EMOJI_CACHE_LIMIT,
        }
    }

    /// The settings file, next to the profiles folder.
    pub fn path() -> Option<PathBuf> {
        max_store::local_data_dir().map(|d| d.join("ui.txt"))
    }

    /// Load from disk; a missing or unreadable file gives the defaults.
    pub fn load() -> UiSettings {
        Self::path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|t| UiSettings::parse(&t))
            .unwrap_or_default()
    }

    /// Save to disk.
    pub fn save(&self) -> std::io::Result<()> {
        let path = Self::path().ok_or_else(|| std::io::Error::other("no local data folder"))?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, self.render())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AUDIO_CACHE_MB_RANGE, DEFAULT_AUDIO_CACHE_MB, DEFAULT_IMAGE_CACHE_MB,
        DEFAULT_VIDEO_CACHE_MB, EMOJI_CACHE_LIMIT, FONT_SIZE_DEFAULT, FONT_SIZE_MAX, FONT_SIZE_MIN,
        FontChoice, IMAGE_CACHE_MB_RANGE, ThemeChoice, UiSettings, VIDEO_CACHE_MB_RANGE,
    };

    #[test]
    fn round_trip_and_bad_values_keep_defaults() {
        let s = UiSettings {
            theme: ThemeChoice::Dark,
            font: FontChoice::PtSerif,
            font_size: 18,
            notifications: false,
            preview: false,
            close_to_tray: false,
            ghost: true,
            cache_images_mb: 256,
            cache_video_mb: 2048,
            cache_audio_mb: 32,
            cache_messages: false,
        };
        assert_eq!(UiSettings::parse(&s.render()), s);
        // Files from before the notification and ghost keys keep the old defaults.
        let old = UiSettings::parse("theme=dark\nfont_size=14\n");
        assert!(old.notifications && old.preview && old.close_to_tray);
        assert!(!old.ghost);
        assert_eq!(old.cache_images_mb, DEFAULT_IMAGE_CACHE_MB);
        assert!(old.cache_messages);
        assert!(!UiSettings::default().ghost);
        assert!(!UiSettings::parse("ghost=maybe").ghost);
        assert_eq!(old.font, FontChoice::System);
        assert_eq!(old.font_size, 14);
        assert!(
            UiSettings::parse("preview=maybe").preview,
            "bad values keep the default"
        );
        let bad = UiSettings::parse("theme=purple\nfont=comic\nfont_size=99\nother=1\nnoise");
        assert_eq!(bad, UiSettings::default());
        assert_eq!(UiSettings::parse("").theme, ThemeChoice::System);
        let bad_mb = UiSettings::parse(
            "cache_images_mb=4\ncache_video_mb=99999\ncache_audio_mb=7\ncache_messages=maybe\n",
        );
        assert_eq!(bad_mb.cache_images_mb, DEFAULT_IMAGE_CACHE_MB);
        assert_eq!(bad_mb.cache_video_mb, DEFAULT_VIDEO_CACHE_MB);
        assert_eq!(bad_mb.cache_audio_mb, DEFAULT_AUDIO_CACHE_MB);
        assert!(bad_mb.cache_messages);
    }

    #[test]
    fn cache_limits_convert_mb_to_bytes() {
        let five_gb = UiSettings::parse("cache_images_mb=5120\ncache_video_mb=5120\n");
        assert_eq!(five_gb.cache_images_mb, 5120);
        assert_eq!(five_gb.cache_limits().image, 5 * 1024 * 1024 * 1024);
        assert_eq!(five_gb.cache_limits().video, 5 * 1024 * 1024 * 1024);
        let s = UiSettings {
            cache_images_mb: 256,
            cache_video_mb: 512,
            cache_audio_mb: 32,
            ..UiSettings::default()
        };
        let limits = s.cache_limits();
        assert_eq!(limits.image, 256 * 1024 * 1024);
        assert_eq!(limits.video, 512 * 1024 * 1024);
        assert_eq!(limits.audio, 32 * 1024 * 1024);
        assert_eq!(limits.emoji, EMOJI_CACHE_LIMIT);
        assert!(IMAGE_CACHE_MB_RANGE.contains(&s.cache_images_mb));
        assert!(VIDEO_CACHE_MB_RANGE.contains(&s.cache_video_mb));
        assert!(AUDIO_CACHE_MB_RANGE.contains(&s.cache_audio_mb));
    }

    #[test]
    fn zero_quota_means_unlimited_and_survives_round_trip() {
        let s = UiSettings {
            cache_images_mb: 0,
            cache_video_mb: 0,
            cache_audio_mb: 0,
            ..UiSettings::default()
        };
        assert_eq!(UiSettings::parse(&s.render()), s);
        let limits = s.cache_limits();
        assert_eq!(limits.image, u64::MAX);
        assert_eq!(limits.video, u64::MAX);
        assert_eq!(limits.audio, u64::MAX);
    }

    #[test]
    fn every_font_and_boundary_size_survives_a_round_trip() {
        for font in FontChoice::ALL {
            for size in [FONT_SIZE_MIN, FONT_SIZE_DEFAULT, FONT_SIZE_MAX] {
                let s = UiSettings {
                    font,
                    font_size: size,
                    ..UiSettings::default()
                };
                assert_eq!(UiSettings::parse(&s.render()), s);
            }
        }
        // The legacy key name is still read.
        assert_eq!(
            UiSettings::parse("font_family=golos").font,
            FontChoice::Golos
        );
        // Sizes outside the range keep the default.
        let low = UiSettings::parse("font_size=11").font_size;
        let high = UiSettings::parse("font_size=25").font_size;
        assert_eq!((low, high), (FONT_SIZE_DEFAULT, FONT_SIZE_DEFAULT));
    }
}
