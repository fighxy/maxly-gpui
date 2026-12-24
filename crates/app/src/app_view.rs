//! The window content: login screens and the main view, driven by backend events.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::base::{MotionReveal, MotionStatus};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{
    Escape, Input, InputEvent, InputState, Paste, Textarea, TextareaState,
};
use gpui_kit::component::label::Label;
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState, SliderValue};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme, *};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

use max_core::media::Attachment;

use crate::album;
use crate::attachments::{self, StagedFile};
use crate::backend::{
    ChatKind, ChatRow, ContactRow, Delivery, InviteLinkRow, MemberRow, MessageRow,
    OutgoingFileSpec, OwnProfile, PreviewKind, PublicHitRow, Quote, ReactionCount, SearchHitRow,
    SelfPresenceSnapshot, SessionRow, UiCommand, UiEvent, element_marks, one_line, place_row,
    reaction_counts,
};
use crate::cache::{BucketStat, CacheScope, CacheStats, merge_history_page};
use crate::chat_list::{
    RowLayoutStamp, apply_pinned_order, chat_rows_stamp, unread_badge_label, upsert_chat,
    visible_indices,
};
use crate::desktop::{self, DesktopEvent};
use crate::format::{
    clock, clock_seconds, day_label, glide_step, hit_time, human_size, image_format,
    media_duration, normalize_phone, presence_seen_text, short_time, zoned,
};
use crate::history::{
    History, Stored, allows_empty_caption, editable, quote_of, row_key, tail_clearance_px,
};
use crate::instance::Instance;
use crate::read_marks::{self, ReadPoint};
use crate::search::{
    contains_folded, folded_query, highlighted_text, message_haystack, search_snippet,
};
use crate::settings::{FONT_SIZE_MAX, FONT_SIZE_MIN, FontChoice, ThemeChoice, UiSettings};
use crate::transcribe::{self, TranscribeUi};
use crate::video;
use crate::viewer::{Viewer, ViewerPhoto, clamp_pan, fit_scale, rotate_pixels};
use crate::{motion, palette, qr, rich};
use gpui_kit::assets::IconName as Lucide;
use max_core::folders::Folder;
use max_core::messages;

enum Screen {
    Status(String),
    Qr(String),
    Phone {
        error: Option<String>,
        sent: bool,
    },
    Code {
        phone: String,
        length: i64,
        resend_after: i64,
        error: Option<String>,
        sent: bool,
    },
    Password {
        email: Option<String>,
        error: Option<String>,
        sent: bool,
    },
    Main {
        me: String,
        chats: Vec<ChatRow>,
        selected: Option<i64>,
        status: Option<String>,
    },
    Error(String),
}

impl Screen {
    fn kind(&self) -> &'static str {
        match self {
            Screen::Status(_) => "status",
            Screen::Qr(_) => "qr",
            Screen::Phone { .. } => "phone",
            Screen::Code { .. } => "code",
            Screen::Password { .. } => "password",
            Screen::Main { .. } => "main",
            Screen::Error(_) => "error",
        }
    }
}

/// Extra message rows laid out above and below the viewport, so a fast scroll
/// does not paint empty space while the next rows are measured.
/// Kept to a few rows: a 120 Hz frame has about 8 ms.
const HISTORY_OVERDRAW: f32 = 240.;

/// Height of a day divider above the first message of a day, px. Fixed, so when an
/// older page removes the divider from the old first row the anchor can be shifted
/// by exactly this much and the reader's place does not move.
const DAY_HEADER_H: f32 = 34.;

/// Rows above and below a rendered bubble whose photos, link cards and animated
/// emoji are requested ahead of time. The list builds only the visible rows and
/// its overdraw; this margin starts loading media before a bubble scrolls in.
const MEDIA_PREFETCH_ROWS: usize = 4;

/// Start loading older messages when this close to the top, px. A bit more than
/// the overdraw, so the next page is usually ready before the reader hits the edge.
const HISTORY_PREFETCH_PX: f32 = 320.;

/// How long "typing" stays shown after the last typing event.
const TYPING_SHOWN: std::time::Duration = std::time::Duration::from_secs(6);
/// The least time between two typing notices we send for one chat.
const TYPING_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

/// The width of the info page's content column, in pixels.
const INFO_COLUMN_W: f32 = 640.;

/// The account panel: active sessions and logout.
#[derive(Default)]
struct AccountPanel {
    /// `None` while loading.
    sessions: Option<Vec<SessionRow>>,
    error: Option<String>,
    /// An action waiting for a second click.
    confirm: Option<AccountAction>,
    /// A request is on its way.
    busy: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AccountAction {
    CloseOthers,
    Logout,
}

/// A section of the navigation rail.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Chats,
    Calls,
    Contacts,
    Settings,
}

/// A page of the settings section.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsPage {
    /// Own name, about-me and logout.
    Profile,
    /// System notifications and the tray.
    Notifications,
    /// Account security notes.
    Security,
    /// Active sessions.
    Devices,
    /// Stories placeholder.
    Stories,
    /// Chat folders.
    Folders,
    /// Theme and font size.
    Appearance,
    /// Interface language.
    Language,
    /// Keyboard shortcuts.
    Shortcuts,
    /// Where files and the profile are kept.
    Data,
    /// MAX for business.
    Business,
    /// Help and links.
    Help,
    /// Version and what the client does not send.
    About,
}

impl SettingsPage {
    /// Menu groups, separated by thin lines as in the desktop reference.
    const GROUPS: [&'static [SettingsPage]; 4] = [
        &[
            SettingsPage::Notifications,
            SettingsPage::Security,
            SettingsPage::Devices,
        ],
        &[SettingsPage::Stories, SettingsPage::Folders],
        &[
            SettingsPage::Appearance,
            SettingsPage::Language,
            SettingsPage::Shortcuts,
            SettingsPage::Data,
        ],
        &[
            SettingsPage::Business,
            SettingsPage::Help,
            SettingsPage::About,
        ],
    ];

    fn title(self) -> &'static str {
        match self {
            SettingsPage::Profile => "Редактировать профиль",
            SettingsPage::Notifications => "Уведомления",
            SettingsPage::Security => "Безопасность",
            SettingsPage::Devices => "Устройства",
            SettingsPage::Stories => "Мои истории",
            SettingsPage::Folders => "Папки",
            SettingsPage::Appearance => "Оформление",
            SettingsPage::Language => "Язык приложения",
            SettingsPage::Shortcuts => "Сочетания клавиш",
            SettingsPage::Data => "Данные",
            SettingsPage::Business => "MAX для бизнеса",
            SettingsPage::Help => "Помощь",
            SettingsPage::About => "О приложении",
        }
    }

    fn icon(self) -> Icon {
        match self {
            SettingsPage::Profile => Icon::new(Lucide::User),
            SettingsPage::Notifications => Icon::new(IconName::Bell),
            SettingsPage::Security => Icon::new(Lucide::Shield),
            SettingsPage::Devices => Icon::new(Lucide::Laptop),
            SettingsPage::Stories => Icon::new(Lucide::Clock),
            SettingsPage::Folders => Icon::new(Lucide::Folder),
            SettingsPage::Appearance => Icon::new(IconName::Palette),
            SettingsPage::Language => Icon::new(Lucide::Languages),
            SettingsPage::Shortcuts => Icon::new(Lucide::Keyboard),
            SettingsPage::Data => Icon::new(IconName::HardDrive),
            SettingsPage::Business => Icon::new(Lucide::Briefcase),
            SettingsPage::Help => Icon::new(Lucide::CircleQuestionMark),
            SettingsPage::About => Icon::new(IconName::Info),
        }
    }
}

/// The page filling the column beside the chat list.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ChatPage {
    /// The conversation itself.
    Chat,
    /// The full-screen "Инфо" page of the open chat.
    Info,
}

/// A tab of the info page's shared media.
#[derive(Clone, Copy, PartialEq, Eq)]
enum InfoTab {
    /// Photos and videos.
    Media,
    /// Documents.
    Files,
    /// Voice messages.
    Voice,
    /// Links from the messages.
    Links,
}

/// Corner radius of photo and video thumbnails in bubbles, px.
const CELL_RADIUS: f32 = 10.;

/// Prefix of a notification's tag; the chat id follows, so a click opens that chat.
const NOTIFY_TAG: &str = "chat:";

/// Title and text of a new-message notification: the chat, then the message (with its sender
/// in groups). Without `preview` it says only that a message came.
fn notification_text(chat: &ChatRow, m: &MessageRow, preview: bool) -> (String, String) {
    let title = chat.title.clone();
    if !preview {
        return (title, "Новое сообщение".to_string());
    }
    let text = match m.preview() {
        t if t.is_empty() => "Сообщение".to_string(),
        t => t,
    };
    let body = match chat.kind {
        ChatKind::Group if !m.sender.is_empty() && m.sender != chat.title => {
            format!("{}: {text}", m.sender)
        }
        _ => text,
    };
    // Windows cuts long toasts anyway; keep them short and on whole characters.
    let body = if body.chars().count() > 200 {
        format!("{}…", body.chars().take(199).collect::<String>())
    } else {
        body
    };
    (title, body)
}

fn preview_kind_icon(kind: PreviewKind) -> Option<Lucide> {
    match kind {
        PreviewKind::Text | PreviewKind::Other => None,
        PreviewKind::Photo => Some(Lucide::Image),
        PreviewKind::Video => Some(Lucide::Video),
        PreviewKind::Voice => Some(Lucide::Mic),
        PreviewKind::File => Some(Lucide::Paperclip),
        PreviewKind::Sticker => Some(Lucide::Sticker),
        PreviewKind::Link => Some(Lucide::Link),
    }
}

/// Apply the theme, font family and font size to the app.
fn apply_ui(ui: &UiSettings, window: &mut Window, cx: &mut App) {
    match ui.theme {
        ThemeChoice::System => Theme::sync_system_appearance(Some(window), cx),
        ThemeChoice::Light => Theme::change(ThemeMode::Light, Some(window), cx),
        ThemeChoice::Dark => Theme::change(ThemeMode::Dark, Some(window), cx),
    }
    let family = crate::fonts::family(ui.font);
    let size = px(f32::from(ui.font_size));
    // Theme::update keeps the tokens and the Base layer in step with font_family and
    // font_size and refreshes every window; editing fields through global_mut would skip that.
    Theme::update(cx, |theme| {
        palette::apply_brand_tokens(theme);
        theme.font_family = family;
        theme.font_size = size;
    });
    window.refresh();
}

/// Whole pixels a slider value stands for, inside the allowed font size range.
fn slider_font_size(value: SliderValue) -> u8 {
    value
        .end()
        .round()
        .clamp(f32::from(FONT_SIZE_MIN), f32::from(FONT_SIZE_MAX)) as u8
}

/// What the composer does besides writing a new message.
#[derive(Clone)]
enum Compose {
    /// The next message answers `quote`.
    Reply { quote: Quote },
    /// The composer holds the text of our message `message_id`.
    Edit {
        message_id: i64,
        original: String,
        allow_empty: bool,
        attachments: Vec<max_proto::schema::Any>,
    },
}

/// A photo or sticker image for display.
enum ImageState {
    Loading,
    Ready(Arc<Image>),
    Failed,
}

/// A Lottie emoji while it loads and after its frames are known.
enum LottieState {
    /// Downloading the Lottie JSON.
    Loading,
    /// JSON received and waiting for a rasterization worker.
    Queued,
    /// A worker is drawing this clip right now.
    Rendering,
    Ready(LottieClip),
    Failed,
}

/// One animated emoji. Every frame is rasterized off the UI thread before it is shown.
struct LottieClip {
    frames: u32,
    duration_ms: u32,
    cache: Vec<Arc<RenderImage>>,
    bytes: usize,
    started: Instant,
    last_used: Cell<Instant>,
    shown_ix: Cell<u32>,
}

impl LottieClip {
    fn frame(&self, now: Instant) -> Option<Arc<RenderImage>> {
        let ix = self.frame_ix(now) as usize;
        self.cache.get(ix).or_else(|| self.cache.first()).cloned()
    }

    fn frame_ix(&self, now: Instant) -> u32 {
        let elapsed = u64::try_from(now.saturating_duration_since(self.started).as_millis())
            .unwrap_or(u64::MAX);
        max_lottie::frame_at(self.duration_ms, self.frames, elapsed)
    }

    fn frame_delay_ms(&self) -> u64 {
        if self.frames <= 1 {
            return 80;
        }
        // A 28px emoji reads smoothly at 30 fps; faster redraws mostly burn CPU
        // on rebuilding the window. Playback speed itself stays exact.
        (u64::from(self.duration_ms) / u64::from(self.frames)).clamp(33, 80)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ToastKind {
    Info,
    Progress,
    Error,
}

impl ToastKind {
    fn classify(text: &str) -> Self {
        let trimmed = text.trim();
        let lower = trimmed.to_lowercase();
        if lower.starts_with("не удалось")
            || lower.starts_with("ошибка")
            || lower.contains("не удалось ")
            || lower.contains("не сохранились")
        {
            Self::Error
        } else if trimmed.ends_with('…') {
            Self::Progress
        } else {
            Self::Info
        }
    }

    fn duration(self) -> Duration {
        match self {
            Self::Info => Duration::from_millis(4000),
            Self::Error => Duration::from_millis(7500),
            Self::Progress => Duration::from_millis(15000),
        }
    }
}

struct ToastNotice {
    text: String,
    kind: ToastKind,
}

/// Oldest recently unused clip that is not on screen right now.
fn oldest_lru_key<'a>(
    items: impl Iterator<Item = (&'a str, Instant)>,
    protected: &HashSet<String>,
) -> Option<String> {
    items
        .filter(|(url, _)| !protected.contains(*url))
        .min_by_key(|(_, used)| *used)
        .map(|(url, _)| url.to_string())
}

/// Raster size of an animated emoji. Shown at 28px; 48 keeps it sharp on a 2× screen.
const LOTTIE_PX: u32 = 48;
/// At most two ThorVG rasterizations run at once, whatever the catalog size.
const LOTTIE_RENDER_JOBS: usize = 2;
/// Pixel memory kept for animated emoji (about 5,300 frames of 48×48 BGRA).
const LOTTIE_CACHE_BYTES: usize = 48 * 1024 * 1024;

/// Delivery indicator on our own bubbles: nothing while sending, a grey single tick once the
/// server accepted it, and a blue double tick once the peer read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeliveryTick {
    None,
    Sent,
    Read,
}

fn delivery_tick(out: bool, delivery: Delivery, read: bool) -> DeliveryTick {
    match delivery {
        Delivery::Sent if out && read => DeliveryTick::Read,
        Delivery::Sent if out => DeliveryTick::Sent,
        _ => DeliveryTick::None,
    }
}

// Compact custom vector geometry with almost no empty viewBox margin, so a double tick
// takes ~15.5 px width instead of two wide font glyphs (~20+ px). Corners align on y=9.25.
const TICK_SINGLE_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 12.8 11.5" fill="none" stroke="black" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="M1.15 5.85 L4.55 9.25 L11.65 2.25"/></svg>"#;
const TICK_DOUBLE_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 18 11.5" fill="none" stroke="black" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="M7.6 7.05 L9.8 9.25 L16.8 2.25"/><path d="M1.2 5.85 L4.6 9.25 L11.6 2.25"/></svg>"#;

/// Render the vector tick icon tinted grey (sent) or blue (read).
fn file_icon_for(name: &str) -> Lucide {
    let lower = name.to_ascii_lowercase();
    let ext = lower.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    match ext {
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "svg" | "heic" | "tiff" | "tif" => {
            Lucide::Image
        }
        "mp4" | "mov" | "mkv" | "avi" | "webm" | "m4v" => Lucide::Film,
        "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" => Lucide::Archive,
        "pdf" | "doc" | "docx" | "txt" | "rtf" | "odt" | "md" | "xls" | "xlsx" | "ppt" | "pptx"
        | "csv" => Lucide::FileText,
        _ => Lucide::File,
    }
}

fn delivery_tick_icon(tick: DeliveryTick, dark: bool) -> AnyElement {
    match tick {
        DeliveryTick::None => div().into_any_element(),
        DeliveryTick::Sent => svg()
            .data(TICK_SINGLE_SVG)
            .w(px(12.))
            .h(px(10.8))
            .mt(px(-2.))
            .flex_shrink_0()
            .text_color(palette::tick_sent(dark))
            .into_any_element(),
        DeliveryTick::Read => svg()
            .data(TICK_DOUBLE_SVG)
            .w(px(15.5))
            .h(px(9.9))
            .mt(px(-2.))
            .flex_shrink_0()
            .text_color(palette::link(dark))
            .into_any_element(),
    }
}

/// Maximum width and height of a link-card cover image, px. The image also gets
/// this explicit `aspect_ratio`: GPUI otherwise substitutes the decoded image's
/// intrinsic ratio into the layout style, which can override the box height and
/// overlap the card's text (or misplace the sprite on warm-cache renders).
const SHARE_CARD_W: f32 = 340.;
/// At most this many `max.ru` links per message are asked about with `LINK_INFO`.
const MAX_LINK_INFO_PER_MESSAGE: usize = 4;
/// Cap on server `SHARE` cards stacked in one bubble.
const MAX_SHARE_CARDS: usize = 3;
const SHARE_IMG_H: f32 = 160.;

/// Width of the centered conversation column, px.
const CANVAS_W: f32 = 680.;

/// What the history knows about a video before the player opens.
struct VideoInfo {
    /// `VIDEO` attach id, for `VIDEO_PLAY`.
    video_id: i64,
    /// Playback token, when the attachment carried one.
    token: Option<String>,
    /// Length in ms from the attachment (0 if unknown).
    duration_ms: i64,
}

/// Download progress lines inside the video overlay. Kept as its own small view so progress
/// events repaint two lines instead of rebuilding the whole main screen.
struct VideoProgressView {
    progress: Option<(u64, Option<u64>)>,
}

impl VideoProgressView {
    fn set(&mut self, progress: Option<(u64, Option<u64>)>, cx: &mut Context<Self>) {
        if self.progress != progress {
            self.progress = progress;
            cx.notify();
        }
    }

    fn text(&self) -> String {
        match self.progress {
            Some((received, Some(total))) if total > 0 => {
                format!("Загрузка видео… {}%", received.saturating_mul(100) / total)
            }
            Some((received, None)) => {
                format!("Загрузка видео… {} МБ", received / (1024 * 1024))
            }
            _ => "Открытие видео…".to_string(),
        }
    }
}

impl Render for VideoProgressView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let light = gpui_kit::white();
        let dim = light.opacity(0.65);
        v_flex()
            .items_center()
            .gap_2()
            .child(div().text_sm().text_color(light).child(self.text()))
            .child(
                div()
                    .text_xs()
                    .text_color(dim)
                    .child("Первый кадр появится через несколько секунд"),
            )
    }
}

/// The in-app video player: the downloaded file, the decoder, and what the controls show.
struct VideoView {
    /// Bumped on every opening and seek; tasks of an older session compare against it.
    session: u64,
    /// The chat the video message belongs to.
    chat_id: i64,
    /// The message the video belongs to.
    message_id: i64,
    /// The server's video id and playback token, for saving the video.
    video_id: i64,
    token: Option<String>,
    /// Sender and time shown in the top bar.
    title: String,
    /// Length in ms (0 while unknown).
    duration_ms: i64,
    /// Playback position in ms.
    position_ms: i64,
    /// Whether the user wants it playing.
    playing: bool,
    muted: bool,
    volume: f32,
    /// A download or the first frame is on its way.
    loading: bool,
    /// The downloaded file.
    path: Option<PathBuf>,
    /// Why playback is not possible.
    error: Option<String>,
    /// The decoder, once the file is ready.
    player: Option<video::Player>,
    /// The last frame was shown.
    ended: bool,
}

/// One hit of the in-chat search shown in the results panel.
#[derive(Clone)]
struct ChatSearchHit {
    /// The message row.
    message: MessageRow,
    /// Came from the server (rather than only the loaded history).
    server: bool,
}

/// One message found by the sidebar search, before it is turned into a row.
struct FoundMessage {
    chat_id: i64,
    chat_title: String,
    chat_avatar: Option<String>,
    message: MessageRow,
}

/// Static parts of one navigation row on the Security page.
struct SecRowSpec {
    id: &'static str,
    icon: Option<Lucide>,
    label: &'static str,
    subtitle: Option<String>,
    value: Option<String>,
    warn_badge: bool,
}

/// Dialog open on the Security settings page.
enum SecurityDialog {
    TwoFactor,
    PrivacyChoice(PrivacyField),
    Blacklist,
    FamilyProtection,
}

/// Tab of the 2FA dialog when a cloud password is already enabled.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TwoFactorTab {
    Change,
    Remove,
}

/// One clickable privacy row on the Security page.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PrivacyField {
    SearchByPhone,
    IncomingCall,
    ChatsInvite,
    ContentLevel,
    OnlineStatus,
    PhoneNumber,
}

impl PrivacyField {
    fn label(self) -> &'static str {
        match self {
            Self::SearchByPhone => "Найти меня по номеру",
            Self::IncomingCall => "Позвонить",
            Self::ChatsInvite => "Пригласить в чат",
            Self::ContentLevel => "Показывать контент",
            Self::OnlineStatus => "Видеть статус «в сети»",
            Self::PhoneNumber => "Видеть мой номер",
        }
    }

    fn current_label(self, s: &max_proto::schema::types::UserSettings) -> String {
        use max_core::security::privacy_access_label;
        match self {
            Self::SearchByPhone => match s.search_by_phone.as_deref() {
                Some(v) => privacy_access_label(Some(v)),
                None if s.find_by_phone == Some(false) => "могут контакты".to_string(),
                _ => privacy_access_label(Some(max_core::security::ACCESS_ALL)),
            },
            Self::IncomingCall => privacy_access_label(s.incoming_call.as_deref()),
            Self::ChatsInvite => privacy_access_label(s.chats_invite.as_deref()),
            Self::PhoneNumber => privacy_access_label(s.phone_number_privacy.as_deref()),
            Self::ContentLevel => {
                if s.content_level_access.unwrap_or(false) {
                    "безопасный".to_string()
                } else {
                    "весь".to_string()
                }
            }
            Self::OnlineStatus => {
                if s.hidden.unwrap_or(false) {
                    "никто".to_string()
                } else {
                    "контакты".to_string()
                }
            }
        }
    }

    /// Options of the choice sheet: `(label, partial patch)` pairs.
    fn choices(self) -> Vec<(&'static str, max_core::security::PrivacyPatch)> {
        use max_core::security::{ACCESS_ALL, ACCESS_CONTACTS, ACCESS_NONE, PrivacyPatch};
        match self {
            Self::SearchByPhone => vec![
                (
                    "могут все",
                    PrivacyPatch {
                        search_by_phone: Some(ACCESS_ALL.into()),
                        ..Default::default()
                    },
                ),
                (
                    "могут контакты",
                    PrivacyPatch {
                        search_by_phone: Some(ACCESS_CONTACTS.into()),
                        ..Default::default()
                    },
                ),
                (
                    "никто",
                    PrivacyPatch {
                        search_by_phone: Some(ACCESS_NONE.into()),
                        ..Default::default()
                    },
                ),
            ],
            Self::IncomingCall => vec![
                (
                    "могут все",
                    PrivacyPatch {
                        incoming_call: Some(ACCESS_ALL.into()),
                        ..Default::default()
                    },
                ),
                (
                    "могут контакты",
                    PrivacyPatch {
                        incoming_call: Some(ACCESS_CONTACTS.into()),
                        ..Default::default()
                    },
                ),
                (
                    "никто",
                    PrivacyPatch {
                        incoming_call: Some(ACCESS_NONE.into()),
                        ..Default::default()
                    },
                ),
            ],
            Self::ChatsInvite => vec![
                (
                    "могут все",
                    PrivacyPatch {
                        chats_invite: Some(ACCESS_ALL.into()),
                        ..Default::default()
                    },
                ),
                (
                    "могут контакты",
                    PrivacyPatch {
                        chats_invite: Some(ACCESS_CONTACTS.into()),
                        ..Default::default()
                    },
                ),
                (
                    "никто",
                    PrivacyPatch {
                        chats_invite: Some(ACCESS_NONE.into()),
                        ..Default::default()
                    },
                ),
            ],
            Self::PhoneNumber => vec![
                (
                    "могут все",
                    PrivacyPatch {
                        phone_number_privacy: Some(ACCESS_ALL.into()),
                        ..Default::default()
                    },
                ),
                (
                    "могут контакты",
                    PrivacyPatch {
                        phone_number_privacy: Some(ACCESS_CONTACTS.into()),
                        ..Default::default()
                    },
                ),
                (
                    "никто",
                    PrivacyPatch {
                        phone_number_privacy: Some(ACCESS_NONE.into()),
                        ..Default::default()
                    },
                ),
            ],
            Self::ContentLevel => vec![
                (
                    "весь",
                    PrivacyPatch {
                        content_level_access: Some(false),
                        ..Default::default()
                    },
                ),
                (
                    "безопасный",
                    PrivacyPatch {
                        content_level_access: Some(true),
                        ..Default::default()
                    },
                ),
            ],
            Self::OnlineStatus => vec![
                (
                    "контакты",
                    PrivacyPatch {
                        hidden: Some(false),
                        ..Default::default()
                    },
                ),
                (
                    "никто",
                    PrivacyPatch {
                        hidden: Some(true),
                        ..Default::default()
                    },
                ),
            ],
        }
    }
}

/// One-shot initial position of a freshly opened transcript: the tail when there
/// are no unread messages, or the first unread bubble when `unread > 0`.
#[derive(Clone, Copy)]
struct InitialChatPosition {
    chat_id: i64,
    unread: i32,
}

/// State of the channel-post comments overlay while it is open.
struct CommentsView {
    chat_id: i64,
    post_id: i64,
    title: String,
    post_preview: String,
    loading: bool,
    error: Option<String>,
    rows: Vec<MessageRow>,
    has_more: bool,
    loading_more: bool,
}

/// Toggle `emoji` on a row's local reaction chips; returns `true` when it removed ours.
fn toggle_reaction_chips(row: &mut MessageRow, emoji: &str) -> bool {
    let removing = row.reactions.iter().any(|r| r.mine && r.emoji == emoji);
    if let Some(prev) = row.reactions.iter_mut().find(|r| r.mine) {
        prev.mine = false;
        prev.count -= 1;
    }
    row.reactions.retain(|r| r.count > 0);
    if !removing {
        if let Some(chip) = row.reactions.iter_mut().find(|r| r.emoji == emoji) {
            chip.count += 1;
            chip.mine = true;
        } else {
            row.reactions.push(ReactionCount {
                emoji: emoji.to_string(),
                count: 1,
                mine: true,
            });
        }
    }
    removing
}

/// Root view of the main window.
pub struct AppView {
    images: HashMap<String, ImageState>,
    /// A `max.ru` link we already asked about: nothing to show, or the card.
    link_cards: HashMap<String, Option<Attachment>>,
    /// Preview images the user asked to see.
    shown_sensitive: HashSet<String>,
    /// Lottie emoji, keyed by the file address.
    lotties: HashMap<String, LottieState>,
    /// Message id currently awaiting server confirmation of MSG_EDIT.
    edit_in_flight: Option<i64>,
    /// Clear composer on the next render after an edit was confirmed.
    pending_composer_clear: bool,
    /// Open channel-post comments overlay.
    comments: Option<CommentsView>,
    /// Bumped on each opening of the comments overlay (keys its enter fade).
    comments_gen: u64,
    /// Text input of a new comment in the comments overlay.
    comment_input: Entity<InputState>,
    /// Set `comment_input` text on the next render (window access happens there).
    pending_comment_input: Option<String>,
    /// Account privacy settings snapshot (`UserSettings` from login / CONFIG / pushes).
    user_settings: max_proto::schema::types::UserSettings,
    /// Cloud 2FA password status shown on the Security page.
    two_factor_enabled: bool,
    two_factor_hint: Option<String>,
    two_factor_email: Option<String>,
    /// Ids of blocked users (for the blacklist screen).
    blocked_ids: std::collections::HashSet<i64>,
    /// Modal dialog open over the Security settings page.
    security_dialog: Option<SecurityDialog>,
    security_focus: FocusHandle,
    /// Selected tab inside the 2FA dialog when password is on.
    two_factor_tab: TwoFactorTab,
    /// A security operation (2FA write or privacy write) is in flight.
    security_busy: bool,
    /// Error line inside a security dialog.
    security_error: Option<String>,
    /// Whether the 2FA dialog is waiting for the emailed verification code.
    two_factor_email_step: bool,
    /// Clear security dialog inputs on the next render.
    pending_security_input_clear: bool,
    sec_pass_old: Entity<InputState>,
    sec_pass_new: Entity<InputState>,
    sec_pass_repeat: Entity<InputState>,
    sec_pass_hint: Entity<InputState>,
    sec_email: Entity<InputState>,
    sec_email_code: Entity<InputState>,
    /// Last/current floating toast and its visibility (kept for fade-out animation).
    toast: Option<ToastNotice>,
    toast_open: bool,
    toast_gen: u64,
    /// A timer is redrawing visible Lottie clips.
    lottie_clock: bool,
    lottie_clock_gen: u64,
    /// Bumped when the session resets so stale worker results are dropped.
    lottie_session: u64,
    lottie_queue: VecDeque<(String, bytes::Bytes)>,
    lottie_rendering: usize,
    lottie_bytes: usize,
    /// Emoji a chat offers. Missing means the usual plate.
    reaction_choices: HashMap<i64, Vec<String>>,
    /// The message whose reaction plate is open (chat, message).
    reaction_picker: Option<(i64, i64)>,
    /// Who reacted to a message, while that list is open.
    reaction_people: Option<(i64, Vec<(String, String)>)>,
    /// The emoji picker is open above the composer.
    emoji_open: bool,
    /// Animated emoji already loaded. `None` until the first request finishes.
    animoji: Option<Vec<max_core::assets::AnimojiFace>>,
    /// A catalog request is in flight.
    animoji_loading: bool,
    /// Why the animated catalog is missing, when the request failed.
    animoji_note: Option<String>,
    /// Chat-list width in pixels, changed by dragging the splitter.
    sidebar_width: f32,
    /// Pointer x and sidebar width at the start of a splitter drag.
    sidebar_drag: Option<(f32, f32)>,
    /// Animated emoji inserted into the composer and not yet deleted.
    animoji_picks: Vec<max_core::assets::AnimojiFace>,
    /// The sticker picker is open above the composer.
    /// Inside the open picker panel, show the stickers tab instead of emoji.
    picker_stickers: bool,
    /// Sticker sets already loaded. `None` until the first request finishes.
    sticker_catalog: Option<max_core::stickers::StickerCatalog>,
    /// A sticker catalog request is in flight.
    sticker_loading: bool,
    /// Why the sticker catalog is missing, when the request failed.
    sticker_note: Option<String>,
    /// Selected sticker set, an index into `sticker_catalog.packs`.
    sticker_pack: usize,
    /// Files staged above the composer per chat (keyed by chat id so drafts never mix).
    staged: BTreeMap<i64, Vec<StagedFile>>,
    /// Small decoded thumbnails for staged photo chips, keyed by `StagedFile::id`.
    staged_thumbs: HashMap<u64, Arc<Image>>,
    /// Counter for unique `StagedFile::id`s.
    next_stage_id: u64,
    /// Whether an OS file drag is currently over the window.
    file_drag_active: bool,
    /// Paths of the current/last file drag (retained while the exit fade plays).
    file_drag_paths: Vec<PathBuf>,
    /// Bumped on each fresh external drag session to key entrance motion.
    file_drag_gen: u64,
    /// Last timestamp of an OS drag-move event, watched by the staleness timer.
    file_drag_seen: Option<std::time::Instant>,
    screen: Screen,
    /// Bumped whenever the screen changes to another kind; keys the screen's
    /// enter fade.
    screen_gen: u64,
    /// Bumped on every opening of the photo viewer; keys its enter fade and zoom.
    viewer_gen: u64,
    /// Bumped on every opening of the who-reacted card; keys its enter fade.
    reaction_people_gen: u64,
    /// Bumped whenever a reply or edit strip is set; keys its enter reveal.
    compose_gen: u64,
    /// Bumped whenever a chat's pinned bar appears or changes; keys its enter
    /// reveal.
    pinned_gen: u64,
    /// The pinned message of the open chat, with its chat id.
    pinned: Option<(i64, MessageRow)>,
    /// Voice transcriptions by (chat id, message id): text and server status.
    transcripts: HashMap<(i64, i64), (Option<String>, i8)>,
    /// Voice messages with a transcription request in flight.
    transcribing: HashSet<(i64, i64)>,
    /// Voice messages whose cached transcript is expanded below the player.
    transcript_open: HashSet<(i64, i64)>,
    /// Last sampled reveal progress per open transcript, for list height remeasurement.
    transcript_last_progress: RefCell<HashMap<(i64, i64), f32>>,
    /// Transcript bubbles whose row height must be remeasured on the next frame.
    transcript_dirty: RefCell<HashSet<(i64, i64)>>,
    histories: HashMap<i64, History>,
    phone: Entity<InputState>,
    code: Entity<InputState>,
    password: Entity<InputState>,
    composer: Entity<InputState>,
    /// Search over the loaded chats and messages.
    search: Entity<InputState>,
    search_open: bool,
    /// Server search results for the query they were found for.
    server_search: Option<(String, Vec<SearchHitRow>)>,
    /// A server search request is running.
    server_search_loading: bool,
    /// Public chat/person results for the query they were found for.
    public_search: Option<(String, Vec<PublicHitRow>)>,
    /// A public search request is running.
    public_search_loading: bool,
    /// Bumped on every sidebar search change; old debounces do nothing.
    search_gen: u64,
    /// Search inside the open chat or channel.
    chat_search: Entity<InputState>,
    /// The search bar replaces the chat header.
    chat_search_open: bool,
    /// The chat the in-chat search belongs to.
    chat_search_chat: Option<i64>,
    /// The query the current in-chat hits belong to.
    chat_search_query: String,
    /// In-chat search hits, newest first.
    chat_search_hits: Vec<ChatSearchHit>,
    /// The picked hit, an index into `chat_search_hits`.
    chat_search_index: Option<usize>,
    /// How many messages match in the chat, when the server said.
    chat_search_total: Option<i32>,
    /// Marker for the next server page.
    chat_search_marker: Option<i64>,
    /// A fresh server search page is on its way.
    chat_search_loading: bool,
    /// The next server page is on its way.
    chat_search_more: bool,
    /// Why the last server search failed.
    chat_search_error: Option<String>,
    /// Bumped on every query change; answers for older ones are dropped.
    chat_search_gen: u64,
    /// The message row tinted after a jump: (chat id, message id).
    highlight_message: Option<(i64, i64)>,
    /// Bumped whenever a highlight is set, so an older timer leaves a newer one.
    highlight_gen: u64,
    /// Virtual transcript of the open chat. Only the rows on screen are built.
    history_list: ListState,
    /// Chat the transcript belongs to. `None` until a chat is open.
    history_for: Option<i64>,
    /// The chat whose transcript was actually on screen in the last frame.
    shown_transcript: Option<i64>,
    /// The chat was marked unread while open; it is not marked read again
    /// until the reader opens it anew.
    read_paused_for: Option<i64>,
    /// Visibility changed; check read marks after the next frame is laid out.
    read_check_pending: bool,
    /// Initial scroll position not yet applied for a newly opened chat.
    initial_chat_position: Option<InitialChatPosition>,
    /// Pinned bars the reader closed locally: chat id -> pinned message id.
    dismissed_pins: HashMap<i64, i64>,
    /// Message a jump window must land on once `UiEvent::Jumped` delivers it.
    pending_jump_message: Option<(i64, i64)>,
    /// Last `logical_scroll_top` seen in `render`, to catch every kind of scrolling.
    last_read_scroll: Option<ListOffset>,
    /// Bounded frame retries when viewport rows were not measured yet.
    read_bounds_retry: u8,
    /// The newest visible bubble waiting out the read debounce: (chat, point).
    read_pending: Option<(i64, ReadPoint)>,
    /// Bumped when a debounce is replaced or cancelled, so an old timer does nothing.
    read_gen: u64,
    /// Pixels of wheel scrolling still waiting to be applied to the transcript.
    /// Positive moves toward newer messages (down), negative toward older ones (up).
    history_glide: f32,
    /// Same, for the chat list.
    chats_glide: f32,
    /// A frame callback is already scheduled to spend the glide.
    glide_on: bool,
    /// Virtual chat list. Rows differ in height (a pin line, an unread badge).
    chats_list: ListState,
    /// What the chat list was last measured for, so a new message does not
    /// rebuild every row's height.
    chats_stamp: Cell<u64>,
    /// Visible chat indices cached for virtualized rows between renders.
    visible_chats: RefCell<Vec<usize>>,
    /// Bottom inset of the last transcript row; remeasured when the compose strip toggles.
    tail_clearance: Cell<f32>,
    /// Scroll position of the contact list.
    contacts_scroll: UniformListScrollHandle,
    commands: UnboundedSender<UiCommand>,
    /// Shown instead of a chat while open.
    account: Option<AccountPanel>,
    /// Who is typing where, and since when.
    typing: HashMap<i64, (String, std::time::Instant)>,
    /// The last typing notice we sent: chat and time.
    typing_sent: Option<(i64, std::time::Instant)>,
    /// Reply or edit in the open chat's composer.
    compose: Option<Compose>,
    /// Unsent composer drafts keyed by chat id: switching chats never leaks text.
    composer_drafts: HashMap<i64, String>,
    /// Value to put into the composer on the next render (window access happens there).
    pending_composer_set: Option<String>,
    /// Suppress one typing notification triggered by programmatic draft restore.
    suppress_next_typing: bool,
    /// The message row whose right-click menu is open (its element key), kept tinted.
    menu_row: Option<u64>,
    /// The full-screen photo viewer, while open.
    viewer: Option<Viewer>,
    /// The viewer's photo, decoded and turned: (address, quarter turns, pixels).
    viewer_image: Option<(String, u8, Arc<RenderImage>)>,
    /// Keyboard focus of the viewer (Escape, arrows, zoom keys).
    viewer_focus: FocusHandle,
    /// The in-app video player, while open.
    video: Option<VideoView>,
    /// Download progress lines of the video overlay.
    video_progress: Entity<VideoProgressView>,
    /// Bumped on every opening and seek of the player.
    video_gen: u64,
    /// The newest decoded frame, waiting for the next render to upload it.
    video_pending: Option<video::Frame>,
    /// The frame on screen.
    video_frame: Option<Arc<RenderImage>>,
    /// Keyboard focus of the player (Space, Esc, arrows, M).
    video_focus: FocusHandle,
    /// The tray icon and window hiding.
    desktop: desktop::Desktop,
    /// This window, so a tray click can raise it on Linux as well as on Windows.
    window: AnyWindowHandle,
    /// The single-instance endpoint; later starts of the client show this window.
    instance: Option<Instance>,
    /// The window title without the unread count.
    title: SharedString,
    /// The window has the focus.
    window_active: bool,
    /// The unread count the title and tray show now.
    shown_unread: Option<i32>,
    /// The section picked on the navigation rail.
    section: Section,
    /// The open settings page.
    settings_page: SettingsPage,
    /// Our own profile; `None` until the backend sends it.
    own_profile: Option<OwnProfile>,
    self_presence: Option<SelfPresenceSnapshot>,
    self_presence_loading: bool,
    self_presence_requested_at: Option<std::time::Instant>,
    cache_stats: Option<CacheStats>,
    cache_clear_confirm: bool,
    /// Profile editor inputs.
    profile_first: Entity<InputState>,
    profile_last: Entity<InputState>,
    profile_bio: Entity<TextareaState>,
    /// Slider of the base font size on the appearance page.
    font_slider: Entity<SliderState>,
    /// A profile save is on its way.
    profile_saving: bool,
    /// Notice under the profile editor: saved, error or avatar hint.
    profile_note: Option<String>,
    /// The note is an error (red) rather than a confirmation.
    profile_note_error: bool,
    /// The logout button on the profile page awaits its second click.
    profile_logout_confirm: bool,
    /// Theme and font size.
    ui: UiSettings,
    /// People for the contacts section.
    contacts: Vec<ContactRow>,
    /// Members of the open group or channel, when the profile asks for them.
    members: Vec<MemberRow>,
    /// The chat `members` belong to.
    members_chat: Option<i64>,
    /// Invite links of the open group or channel.
    invite_links: Vec<InviteLinkRow>,
    /// The chat `invite_links` belong to.
    invite_links_chat: Option<i64>,
    /// Invite links are loading.
    invite_links_loading: bool,
    /// Server chat folders.
    folders: Vec<Folder>,
    /// Pinned chat ids from the all-chats folder's `favorites`, top first.
    pinned_ids: Vec<i64>,
    /// The selected folder id; `None` is all chats.
    folder: Option<String>,
    /// Chats hidden into the local archive.
    archived: Vec<ChatRow>,
    /// The contact whose card is shown.
    contact_selected: Option<i64>,
    /// Which page fills the view beside the chat list.
    page: ChatPage,
    /// The tab picked on the info page.
    info_tab: InfoTab,
    /// The "Ещё" menu on the info page is open.
    info_menu_open: bool,
    _subscriptions: Vec<Subscription>,
}

impl AppView {
    /// Build the view and start listening to backend events.
    pub fn new(
        mut events: UnboundedReceiver<UiEvent>,
        commands: UnboundedSender<UiCommand>,
        instance: Option<Instance>,
        title: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
        ui: UiSettings,
    ) -> AppView {
        let phone = cx.new(|cx| InputState::new(window, cx).placeholder("+7 900 000-00-00"));
        let code = cx.new(|cx| InputState::new(window, cx).placeholder("Код"));
        let password = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("Пароль")
        });
        attachments::cleanup_old_paste_dirs();
        let composer = cx.new(|cx| InputState::new(window, cx).placeholder("Сообщение"));
        let comment_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Написать комментарий…"));
        let sec_pass_old = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Текущий пароль")
                .masked(true)
        });
        let sec_pass_new = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Новый пароль")
                .masked(true)
        });
        let sec_pass_repeat = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Повторите новый пароль")
                .masked(true)
        });
        let sec_pass_hint =
            cx.new(|cx| InputState::new(window, cx).placeholder("Подсказка (необязательно)"));
        let sec_email = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Почта для восстановления (необязательно)")
        });
        let sec_email_code = cx.new(|cx| InputState::new(window, cx).placeholder("Код из письма"));
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Найти"));
        let chat_search = cx.new(|cx| InputState::new(window, cx).placeholder("Поиск в чате"));
        let profile_first = cx.new(|cx| InputState::new(window, cx).placeholder("Имя"));
        let profile_last = cx.new(|cx| InputState::new(window, cx).placeholder("Фамилия"));
        let profile_bio = cx.new(|cx| TextareaState::new(window, cx).placeholder("О себе"));
        let video_progress = cx.new(|_| VideoProgressView { progress: None });
        let font_slider = cx.new(|_| {
            SliderState::new()
                .min(f32::from(FONT_SIZE_MIN))
                .max(f32::from(FONT_SIZE_MAX))
                .step(1.)
                .default_value(f32::from(ui.font_size))
        });
        let history_list = ListState::new(0, ListAlignment::Top, px(HISTORY_OVERDRAW));
        history_list.set_follow_mode(FollowMode::Tail);
        // Loading the previous page has to wait until this scroll borrow ends.
        let older = cx.entity().downgrade();
        history_list.set_scroll_handler(move |_ev, _, cx| {
            // The handler runs while the list is borrowed and sees the pre-scroll range,
            // so look at the current position after this update returns.
            let older = older.clone();
            cx.defer(move |cx| {
                let _ = older.update(cx, |this, cx| {
                    this.maybe_load_older(cx);
                    this.invalidate_read_check();
                    cx.notify();
                });
            });
        });
        let subscriptions = vec![
            cx.subscribe_in(
                &comment_input,
                window,
                |this, _, ev: &InputEvent, window, cx| {
                    if matches!(ev, InputEvent::PressEnter { .. }) {
                        this.send_comment(window, cx);
                    }
                },
            ),
            cx.subscribe_in(
                &composer,
                window,
                |this, _, ev: &InputEvent, window, cx| match ev {
                    InputEvent::PressEnter { .. } => this.send_message(window, cx),
                    InputEvent::Change => this.composer_changed(cx),
                    _ => {}
                },
            ),
            cx.subscribe_in(
                &search,
                window,
                |this, _, ev: &InputEvent, _, cx| match ev {
                    InputEvent::Change => {
                        this.search_open = !this.search.read(cx).value().trim().is_empty();
                        this.search_changed(cx);
                    }
                    InputEvent::PressEnter { .. } => this.search_now(cx),
                    _ => {}
                },
            ),
            cx.subscribe_in(
                &chat_search,
                window,
                |this, _, ev: &InputEvent, _, cx| match ev {
                    InputEvent::Change => this.chat_search_changed(cx),
                    InputEvent::PressEnter { shift, .. } => {
                        let step = if *shift { -1 } else { 1 };
                        this.chat_search_step(step, cx);
                    }
                    _ => {}
                },
            ),
            cx.subscribe_in(&profile_first, window, |_, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Change) {
                    cx.notify();
                }
            }),
            cx.subscribe_in(&profile_last, window, |_, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Change) {
                    cx.notify();
                }
            }),
            cx.subscribe_in(&profile_bio, window, |_, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Change) {
                    cx.notify();
                }
            }),
            // The font size slider previews while dragging and saves when the drag ends.
            cx.subscribe_in(
                &font_slider,
                window,
                |this, _, event: &SliderEvent, window, cx| {
                    let (size, save) = match event {
                        SliderEvent::Change(value) => (slider_font_size(*value), false),
                        SliderEvent::Release(value) => (slider_font_size(*value), true),
                    };
                    this.change_font_size(size, save, window, cx);
                },
            ),
            // "Как в системе" follows the system switching between light and dark.
            cx.observe_window_appearance(window, |this, window, cx| {
                if this.ui.theme == ThemeChoice::System {
                    apply_ui(&this.ui, window, cx);
                }
            }),
            // Notifications are for messages the user is not looking at.
            cx.observe_window_activation(window, |this, window, cx| {
                let active = window.is_window_active();
                if this.window_active != active {
                    this.window_active = active;
                    if active {
                        desktop::note_shown();
                        this.invalidate_read_check();
                    } else {
                        this.cancel_pending_read();
                    }
                    cx.notify();
                }
            }),
        ];
        apply_ui(&ui, window, cx);
        cx.spawn(async move |this, cx| {
            while let Some(event) = events.recv().await {
                if this.update(cx, |view, cx| view.apply(event, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        // The tray and a second start of the client report through channels; look at them a few
        // times a second.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(150))
                    .await;
                if this.update(cx, |view, cx| view.poll_desktop(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        // Closing the window hides it to the tray while the tray is there and the user wants it.
        let view = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            let to_tray = view
                .update(cx, |this, _| {
                    this.ui.close_to_tray && this.desktop.has_tray()
                })
                .unwrap_or(false);
            if to_tray {
                desktop::conceal(window);
                return false;
            }
            cx.quit();
            true
        });
        // A click on a notification shows the window and opens its chat.
        let view = cx.entity().downgrade();
        cx.on_system_notification_response(move |response, cx| {
            let chat_id = response
                .tag
                .strip_prefix(NOTIFY_TAG)
                .and_then(|id| id.parse::<i64>().ok());
            let _ = view.update(cx, |this, cx| {
                this.show_main_window(cx);
                this.section = Section::Chats;
                if let Some(chat_id) = chat_id {
                    this.open_chat(chat_id, cx);
                }
                cx.notify();
            });
        });
        AppView {
            desktop: desktop::Desktop::new(),
            window: window.window_handle(),
            instance,
            title,
            window_active: true,
            shown_unread: None,
            screen: Screen::Status("Запуск…".into()),
            screen_gen: 0,
            viewer_gen: 0,
            reaction_people_gen: 0,
            compose_gen: 0,
            pinned_gen: 0,
            histories: HashMap::new(),
            pinned: None,
            transcripts: HashMap::new(),
            transcribing: HashSet::new(),
            transcript_open: HashSet::new(),
            transcript_last_progress: RefCell::new(HashMap::new()),
            transcript_dirty: RefCell::new(HashSet::new()),
            phone,
            code,
            password,
            composer,
            comment_input,
            sec_pass_old,
            sec_pass_new,
            sec_pass_repeat,
            sec_pass_hint,
            sec_email,
            sec_email_code,
            search,
            search_open: false,
            server_search: None,
            server_search_loading: false,
            public_search: None,
            public_search_loading: false,
            search_gen: 0,
            chat_search,
            chat_search_open: false,
            chat_search_chat: None,
            chat_search_query: String::new(),
            chat_search_hits: Vec::new(),
            chat_search_index: None,
            chat_search_total: None,
            chat_search_marker: None,
            chat_search_loading: false,
            chat_search_more: false,
            chat_search_error: None,
            chat_search_gen: 0,
            highlight_message: None,
            highlight_gen: 0,
            history_list,
            history_for: None,
            shown_transcript: None,
            read_paused_for: None,
            read_check_pending: false,
            initial_chat_position: None,
            dismissed_pins: HashMap::new(),
            pending_jump_message: None,
            last_read_scroll: None,
            read_bounds_retry: 0,
            read_pending: None,
            read_gen: 0,
            history_glide: 0.,
            chats_glide: 0.,
            glide_on: false,
            chats_list: ListState::new(0, ListAlignment::Top, px(400.)),
            chats_stamp: Cell::new(0),
            visible_chats: RefCell::new(Vec::new()),
            tail_clearance: Cell::new(tail_clearance_px(false)),
            contacts_scroll: UniformListScrollHandle::new(),
            images: HashMap::new(),
            link_cards: HashMap::new(),
            shown_sensitive: HashSet::new(),
            lotties: HashMap::new(),
            edit_in_flight: None,
            pending_composer_clear: false,
            comments: None,
            comments_gen: 0,
            pending_comment_input: None,
            user_settings: Default::default(),
            two_factor_enabled: false,
            two_factor_hint: None,
            two_factor_email: None,
            blocked_ids: std::collections::HashSet::new(),
            security_dialog: None,
            security_focus: cx.focus_handle(),
            two_factor_tab: TwoFactorTab::Change,
            security_busy: false,
            security_error: None,
            two_factor_email_step: false,
            pending_security_input_clear: false,
            toast: None,
            toast_open: false,
            toast_gen: 0,
            lottie_clock: false,
            lottie_clock_gen: 0,
            lottie_session: 0,
            lottie_queue: VecDeque::new(),
            lottie_rendering: 0,
            lottie_bytes: 0,
            reaction_choices: HashMap::new(),
            reaction_picker: None,
            reaction_people: None,
            emoji_open: false,
            animoji: None,
            animoji_loading: false,
            animoji_note: None,
            animoji_picks: Vec::new(),
            sidebar_width: 400.,
            sidebar_drag: None,
            picker_stickers: false,
            sticker_catalog: None,
            sticker_loading: false,
            sticker_note: None,
            sticker_pack: 0,
            staged: BTreeMap::new(),
            staged_thumbs: HashMap::new(),
            next_stage_id: 0,
            file_drag_active: false,
            file_drag_paths: Vec::new(),
            file_drag_gen: 0,
            file_drag_seen: None,
            commands,
            account: None,
            typing: HashMap::new(),
            typing_sent: None,
            compose: None,
            composer_drafts: HashMap::new(),
            pending_composer_set: None,
            suppress_next_typing: false,
            menu_row: None,
            viewer: None,
            viewer_image: None,
            viewer_focus: cx.focus_handle(),
            video: None,
            video_progress,
            video_gen: 0,
            video_pending: None,
            video_frame: None,
            video_focus: cx.focus_handle(),
            section: Section::Chats,
            settings_page: SettingsPage::Profile,
            own_profile: None,
            self_presence: None,
            self_presence_loading: false,
            self_presence_requested_at: None,
            cache_stats: None,
            cache_clear_confirm: false,
            profile_first,
            profile_last,
            profile_bio,
            font_slider,
            profile_saving: false,
            profile_note: None,
            profile_note_error: false,
            profile_logout_confirm: false,
            ui,
            contacts: Vec::new(),
            members: Vec::new(),
            members_chat: None,
            invite_links: Vec::new(),
            invite_links_chat: None,
            invite_links_loading: false,
            folders: Vec::new(),
            pinned_ids: Vec::new(),
            folder: None,
            archived: Vec::new(),
            contact_selected: None,
            page: ChatPage::Chat,
            info_tab: InfoTab::Media,
            info_menu_open: false,
            _subscriptions: subscriptions,
        }
    }

    fn apply(&mut self, event: UiEvent, cx: &mut Context<Self>) {
        // Progress ticks are frequent and belong to the video overlay only: update its small
        // view and return, so the rest of the screen is not rebuilt on every tick.
        let event = match event {
            UiEvent::VideoProgress {
                chat_id,
                message_id,
                received,
                total,
            } => {
                tracing::debug!(
                    target: "ui",
                    event = "video_progress",
                    screen = self.screen.kind(),
                    "ui event"
                );
                let current = self.video.as_ref().is_some_and(|video| {
                    video.chat_id == chat_id
                        && video.message_id == message_id
                        && video.player.is_none()
                });
                if current {
                    self.video_progress
                        .update(cx, |progress, cx| progress.set(Some((received, total)), cx));
                }
                return;
            }
            event => event,
        };
        tracing::debug!(
            target: "ui",
            event = event.kind(),
            screen = self.screen.kind(),
            "ui event"
        );
        match event {
            UiEvent::History {
                chat_id,
                messages,
                has_more,
            } => {
                let h = self.histories.entry(chat_id).or_default();
                let pending: Vec<MessageRow> = h
                    .messages
                    .iter()
                    .filter(|m| m.delivery != Delivery::Sent)
                    .cloned()
                    .collect();
                // Keep cached older pages beyond the fresh server window so opening a chat
                // does not collapse a long offline transcript back to one 40-row page.
                let (merged, merged_has_more) =
                    merge_history_page(std::mem::take(&mut h.messages), &messages, has_more);
                h.messages = merged;
                h.loading = false;
                h.error = None;
                h.has_more = merged_has_more;
                h.loading_older = false;
                h.older_error = None;
                // The full page replaces the rows; media is requested again for
                // the bubbles that come near the viewport.
                h.prepared.clear();
                h.post_meta_prepared.clear();
                for m in pending {
                    h.add(m);
                }
                h.messages.sort_by_key(|m| (m.time, m.id));
                // `--demo-walk` sends a history without a click: open that chat.
                let mut auto_opened = false;
                if let Screen::Main {
                    selected, chats, ..
                } = &mut self.screen
                    && selected.is_none()
                {
                    let unread = chats
                        .iter()
                        .find(|c| c.id == chat_id)
                        .map(|c| c.unread)
                        .unwrap_or(0);
                    *selected = Some(chat_id);
                    self.initial_chat_position = Some(InitialChatPosition { chat_id, unread });
                    auto_opened = true;
                }
                let same_chat_open = self.history_for == Some(chat_id);
                let was_following = self.history_list.is_following_tail();
                let prev_anchor = self.history_list.logical_scroll_top();
                self.stick_history(chat_id);
                if self.initial_chat_position.is_some() {
                    self.history_list.set_follow_mode(FollowMode::Normal);
                    self.try_apply_initial_position(chat_id);
                } else if same_chat_open && !auto_opened && !was_following {
                    // A background refresh of an open chat keeps the reader's place.
                    self.history_list.set_follow_mode(FollowMode::Normal);
                    self.history_list.scroll_to(prev_anchor);
                }
                self.invalidate_read_check();
            }
            UiEvent::Older {
                chat_id,
                messages,
                has_more,
            } => {
                let anchor = self.history_list.logical_scroll_top();
                let h = self.histories.entry(chat_id).or_default();
                let added = h.prepend(messages);
                h.loading_older = false;
                h.older_error = None;
                // A page with nothing new (duplicates at the time boundary, or an empty
                // tail) must not make the prefetch ask for it again in a loop.
                h.has_more = has_more && added > 0;
                if self.history_for == Some(chat_id) && added > 0 {
                    // The old first row may lose its day header now that older messages
                    // of the same day sit above it. Its divider had a fixed height, so
                    // the anchor can give exactly that much back and the row stays put.
                    let loses_header = added < h.messages.len()
                        && day_label(h.messages[added - 1].time)
                            == day_label(h.messages[added].time);
                    self.history_list.splice(0..0, added);
                    if loses_header {
                        if anchor.item_ix == 0 {
                            self.history_list.scroll_to(ListOffset {
                                item_ix: added,
                                offset_in_item: anchor.offset_in_item - px(DAY_HEADER_H),
                            });
                        }
                        self.history_list.remeasure_items(added..added + 1);
                    }
                    self.invalidate_read_check();
                }
                cx.notify();
            }
            UiEvent::OlderFailed { chat_id, error } => {
                let h = self.histories.entry(chat_id).or_default();
                h.loading_older = false;
                h.older_error = Some(error);
                cx.notify();
            }
            UiEvent::HistoryFailed { chat_id, error } => {
                tracing::warn!(
                    target: "ui",
                    chat = chat_id,
                    error = %crate::logging::redact(&error),
                    "history failed"
                );
                let h = self.histories.entry(chat_id).or_default();
                h.loading = false;
                h.error = Some(error);
            }
            UiEvent::MessageAdded { chat_id, message } => {
                if !message.out {
                    self.typing.remove(&chat_id);
                }
                self.notify_message(chat_id, &message, cx);
                self.message_added(chat_id, message);
            }
            UiEvent::Image { url, bytes } => {
                let state = match image_format(&bytes) {
                    Some(format) => {
                        ImageState::Ready(Arc::new(Image::from_bytes(format, bytes.to_vec())))
                    }
                    None => ImageState::Failed,
                };
                self.images.insert(url.clone(), state);
                self.remeasure_open_image(&url);
                self.invalidate_read_check();
            }
            UiEvent::ImageFailed { url } => {
                tracing::debug!(target: "net", "image failed");
                self.images.insert(url.clone(), ImageState::Failed);
                self.remeasure_open_image(&url);
                self.invalidate_read_check();
            }
            UiEvent::VideoReady {
                chat_id,
                message_id,
                path,
            } => {
                let ready = self
                    .video
                    .as_mut()
                    .filter(|video| video.chat_id == chat_id && video.message_id == message_id)
                    .map(|video| {
                        video.path = Some(path);
                        video.loading = true;
                        video.error = None;
                        (video.session, video.position_ms)
                    });
                if let Some((session, start)) = ready {
                    self.video_progress
                        .update(cx, |progress, cx| progress.set(None, cx));
                    self.start_video_session(session, start, cx);
                }
                // Otherwise the player was closed or moved on: the file belongs to the video
                // cache, which evicts it later, so it stays where it is.
            }
            UiEvent::VideoFailed {
                chat_id,
                message_id,
                error,
            } => {
                let mut failed = false;
                if let Some(video) = &mut self.video
                    && video.chat_id == chat_id
                    && video.message_id == message_id
                {
                    video.loading = false;
                    video.error = Some(error);
                    video.playing = false;
                    failed = true;
                }
                if failed {
                    self.video_progress
                        .update(cx, |progress, cx| progress.set(None, cx));
                }
            }
            UiEvent::LinkCard { url, card } => {
                if let Some(Attachment::Share {
                    image: Some(image),
                    sensitive: false,
                    ..
                }) = &card
                {
                    self.request_images(vec![image.clone()]);
                }
                let has_card = card.is_some();
                self.link_cards.insert(url.clone(), card);
                // A page without a card changes no bubble height; one with a card
                // only changes the messages whose text links to `url`.
                if has_card {
                    self.remeasure_open_link(&url);
                    self.invalidate_read_check();
                }
            }
            UiEvent::UserSettings(settings) => {
                self.user_settings = settings;
                cx.notify();
            }
            UiEvent::TwoFactorStatus {
                enabled,
                hint,
                email,
            } => {
                self.two_factor_enabled = enabled;
                self.two_factor_hint = hint;
                self.two_factor_email = email;
                cx.notify();
            }
            UiEvent::TwoFactorEmailCode { code_length } => {
                self.security_busy = false;
                self.two_factor_email_step = true;
                self.security_error = None;
                self.show_toast(format!("Код отправлен на почту ({code_length} знаков)"), cx);
                cx.notify();
            }
            UiEvent::TwoFactorDone {
                enabled,
                hint,
                email,
            } => {
                self.two_factor_enabled = enabled;
                self.two_factor_hint = hint;
                self.two_factor_email = email;
                self.security_dialog = None;
                self.security_busy = false;
                self.two_factor_email_step = false;
                self.security_error = None;
                self.pending_security_input_clear = true;
                self.show_toast(
                    if enabled {
                        "Пароль для входа сохранён".into()
                    } else {
                        "Пароль для входа отключён".into()
                    },
                    cx,
                );
                cx.notify();
            }
            UiEvent::TwoFactorFailed { error } => {
                self.security_busy = false;
                self.security_error = Some(error);
                cx.notify();
            }
            UiEvent::PrivacySettingFailed { error, settings } => {
                self.user_settings = settings;
                self.show_toast(error, cx);
                cx.notify();
            }
            UiEvent::CommentsLoaded {
                chat_id,
                post_id,
                messages,
                has_more,
            } => {
                if let Some(p) = self
                    .comments
                    .as_mut()
                    .filter(|p| p.chat_id == chat_id && p.post_id == post_id)
                {
                    p.rows = messages;
                    p.loading = false;
                    p.loading_more = false;
                    p.has_more = has_more;
                    p.error = None;
                    cx.notify();
                }
            }
            UiEvent::CommentsFailed {
                chat_id,
                post_id,
                error,
            } => {
                if let Some(p) = self
                    .comments
                    .as_mut()
                    .filter(|p| p.chat_id == chat_id && p.post_id == post_id)
                {
                    p.loading = false;
                    p.loading_more = false;
                    p.error = Some(error);
                    cx.notify();
                }
            }
            UiEvent::OlderComments {
                chat_id,
                post_id,
                messages,
                has_more,
            } => {
                if let Some(p) = self
                    .comments
                    .as_mut()
                    .filter(|p| p.chat_id == chat_id && p.post_id == post_id)
                {
                    let known: std::collections::HashSet<i64> =
                        p.rows.iter().map(|m| m.id).collect();
                    let mut fresh: Vec<MessageRow> = messages
                        .into_iter()
                        .filter(|m| m.id == 0 || !known.contains(&m.id))
                        .collect();
                    fresh.append(&mut p.rows);
                    p.rows = fresh;
                    p.has_more = has_more;
                    p.loading_more = false;
                    p.error = None;
                    cx.notify();
                }
            }
            UiEvent::CommentSent {
                chat_id,
                post_id,
                cid,
                message,
            } => {
                if let Some(p) = self
                    .comments
                    .as_mut()
                    .filter(|p| p.chat_id == chat_id && p.post_id == post_id)
                {
                    p.rows.retain(|r| !(r.id == 0 && r.cid == Some(cid)));
                    if !p.rows.iter().any(|r| r.id == message.id) {
                        p.rows.push(message);
                        p.rows.sort_by_key(|r| (r.time, r.id));
                    }
                    self.pending_comment_input = Some(String::new());
                    cx.notify();
                }
            }
            UiEvent::CommentSendFailed {
                post_id,
                text,
                error,
                ..
            } => {
                if self.comments.as_ref().is_some_and(|p| p.post_id == post_id) {
                    if self.comment_input.read(cx).value().trim().is_empty() {
                        self.pending_comment_input = Some(text);
                    }
                    self.show_toast(format!("Не удалось отправить комментарий: {error}"), cx);
                }
            }
            UiEvent::PostStats { chat_id, views } => {
                let mut changed = Vec::new();
                if let Some(h) = self.histories.get_mut(&chat_id) {
                    for (id, v) in views {
                        if let Some(m) = h.messages.iter_mut().find(|m| m.id == id)
                            && m.views != Some(v)
                        {
                            m.views = Some(v);
                            changed.push(id);
                        }
                    }
                }
                for id in changed {
                    self.remeasure_id(chat_id, id);
                }
                cx.notify();
            }
            UiEvent::CommentsInfo { chat_id, updates } => {
                let mut changed = Vec::new();
                if let Some(h) = self.histories.get_mut(&chat_id) {
                    for (id, count) in updates {
                        if let Some(m) = h.messages.iter_mut().find(|m| m.id == id)
                            && m.comments_count != Some(count)
                        {
                            m.comments_count = Some(count);
                            changed.push(id);
                        }
                    }
                }
                for id in changed {
                    self.remeasure_id(chat_id, id);
                }
                cx.notify();
            }
            UiEvent::CommentPushed {
                chat_id,
                post_id,
                message,
            } => {
                if let Some(p) = self
                    .comments
                    .as_mut()
                    .filter(|p| p.chat_id == chat_id && p.post_id == post_id)
                {
                    if !p.rows.iter().any(|r| r.id == message.id) {
                        p.rows.push(message);
                        p.rows.sort_by_key(|r| (r.time, r.id));
                    }
                    cx.notify();
                }
                let _ = self.commands.send(UiCommand::LoadCommentsInfo {
                    chat_id,
                    post_ids: vec![post_id],
                });
            }
            UiEvent::CommentEditedPushed {
                chat_id,
                post_id,
                message,
            } => {
                if let Some(p) = self
                    .comments
                    .as_mut()
                    .filter(|p| p.chat_id == chat_id && p.post_id == post_id)
                    && let Some(row) = p.rows.iter_mut().find(|r| r.id == message.id)
                {
                    *row = message;
                    cx.notify();
                }
            }
            UiEvent::CommentsRemoved {
                chat_id,
                post_id,
                ids,
            } => {
                if let Some(p) = self
                    .comments
                    .as_mut()
                    .filter(|p| p.chat_id == chat_id && p.post_id == post_id)
                {
                    p.rows.retain(|r| !ids.contains(&r.id));
                    cx.notify();
                }
                let _ = self.commands.send(UiCommand::LoadCommentsInfo {
                    chat_id,
                    post_ids: vec![post_id],
                });
            }
            UiEvent::Reactions {
                chat_id,
                message_id,
                info,
                known_yours,
            } => {
                self.apply_reactions(chat_id, message_id, &info, known_yours);
                self.invalidate_read_check();
            }
            UiEvent::ReactionChoices { chat_id, emojis } => {
                self.reaction_choices.insert(chat_id, emojis);
            }
            UiEvent::ReactionPeople { message_id, people } => {
                self.reaction_people_gen = self.reaction_people_gen.wrapping_add(1);
                self.reaction_people = Some((message_id, people));
            }
            UiEvent::Lottie { url, bytes } => {
                // Ignore late files after a logout or for clips already handled.
                if matches!(self.lotties.get(&url), Some(LottieState::Loading)) {
                    self.lottie_queue.push_back((url.clone(), bytes));
                    self.lotties.insert(url, LottieState::Queued);
                    self.pump_lottie_renders(cx);
                }
            }
            UiEvent::LottieFailed { url } => {
                tracing::debug!(target: "net", "lottie failed");
                if matches!(
                    self.lotties.get(&url),
                    Some(LottieState::Loading | LottieState::Queued | LottieState::Rendering)
                ) {
                    self.lottie_queue.retain(|(queued, _)| queued != &url);
                    self.lotties.insert(url, LottieState::Failed);
                }
            }
            UiEvent::AnimojiCatalog(faces) => {
                let urls = faces.iter().map(|face| face.lottie_url.clone());
                self.request_lotties(urls);
                self.animoji = Some(faces);
                self.animoji_loading = false;
                self.animoji_note = None;
            }
            UiEvent::AnimojiFailed(note) => {
                tracing::warn!(
                    target: "ui",
                    error = %crate::logging::redact(&note),
                    "animoji catalog failed"
                );
                // Keep any cached faces on screen; leave `animoji` as None when nothing loaded
                // yet so toggling the emoji panel retries instead of staying empty forever.
                self.animoji_loading = false;
                self.animoji_note = Some(note);
            }
            UiEvent::StickerCatalog(catalog) => {
                let urls: Vec<String> = catalog
                    .packs
                    .iter()
                    .flat_map(|pack| pack.stickers.iter().map(|face| face.url.clone()))
                    .chain(catalog.recent.iter().map(|face| face.url.clone()))
                    .collect();
                self.request_images(urls);
                if self.sticker_catalog.is_none() {
                    self.sticker_pack = 0;
                }
                self.sticker_catalog = Some(catalog);
                self.sticker_loading = false;
                self.sticker_note = None;
            }
            UiEvent::StickerFailed(note) => {
                tracing::warn!(
                    target: "ui",
                    error = %crate::logging::redact(&note),
                    "sticker catalog failed"
                );
                self.sticker_loading = false;
                self.sticker_note = Some(note);
            }
            UiEvent::Sessions(rows) => {
                if let Some(panel) = &mut self.account {
                    panel.sessions = Some(rows);
                    panel.error = None;
                    panel.busy = false;
                }
            }
            UiEvent::SessionsFailed(error) => {
                tracing::warn!(
                    target: "net",
                    error = %crate::logging::redact(&error),
                    "sessions failed"
                );
                if let Some(panel) = &mut self.account {
                    panel.error = Some(error);
                    panel.busy = false;
                }
            }
            UiEvent::LoggedOut => {
                self.viewer = None;
                self.comments = None;
                self.security_dialog = None;
                self.blocked_ids.clear();
                self.pending_comment_input = None;
                self.video = None;
                self.video_pending = None;
                self.account = None;
                self.section = Section::Chats;
                self.settings_page = SettingsPage::Profile;
                self.own_profile = None;
                self.self_presence = None;
                self.self_presence_loading = false;
                self.self_presence_requested_at = None;
                self.cache_stats = None;
                self.cache_clear_confirm = false;
                self.profile_saving = false;
                self.profile_note = None;
                self.profile_note_error = false;
                self.profile_logout_confirm = false;
                self.info_menu_open = false;
                self.search_open = false;
                self.contacts.clear();
                self.members.clear();
                self.members_chat = None;
                self.invite_links.clear();
                self.invite_links_chat = None;
                self.invite_links_loading = false;
                self.folders.clear();
                self.pinned_ids.clear();
                self.folder = None;
                self.archived.clear();
                self.contact_selected = None;
                self.page = ChatPage::Chat;
                self.compose = None;
                self.pinned = None;
                self.transcripts.clear();
                self.transcribing.clear();
                self.transcript_open.clear();
                self.transcript_last_progress.borrow_mut().clear();
                self.transcript_dirty.borrow_mut().clear();
                self.histories.clear();
                self.history_for = None;
                self.shown_transcript = None;
                self.read_paused_for = None;
                self.read_check_pending = false;
                self.dismissed_pins.clear();
                self.pending_jump_message = None;
                self.cancel_pending_read();
                self.history_list.reset(0);
                self.images.clear();
                self.link_cards.clear();
                self.shown_sensitive.clear();
                self.lotties.clear();
                self.edit_in_flight = None;
                self.pending_composer_clear = false;
                self.toast = None;
                self.toast_open = false;
                self.toast_gen = self.toast_gen.wrapping_add(1);
                self.lottie_clock = false;
                self.lottie_clock_gen = self.lottie_clock_gen.wrapping_add(1);
                self.lottie_session = self.lottie_session.wrapping_add(1);
                self.lottie_queue.clear();
                self.lottie_rendering = 0;
                self.lottie_bytes = 0;
                self.reaction_choices.clear();
                self.reaction_picker = None;
                self.reaction_people = None;
                self.emoji_open = false;
                self.picker_stickers = false;
                self.sticker_catalog = None;
                self.sticker_loading = false;
                self.sticker_note = None;
                self.search_gen = self.search_gen.wrapping_add(1);
                self.server_search = None;
                self.server_search_loading = false;
                self.public_search = None;
                self.public_search_loading = false;
                self.chat_search_open = false;
                self.chat_search_chat = None;
                self.reset_chat_search();
                self.highlight_message = None;
                self.animoji_picks.clear();
                self.screen = Screen::Status("Вы вышли из аккаунта".into());
            }
            UiEvent::MessageEdited {
                chat_id,
                message,
                attachments_omitted,
            } => {
                let message_id = message.id;
                if let Some(h) = self.histories.get_mut(&chat_id) {
                    h.edit(message, attachments_omitted);
                }
                if self.edit_in_flight == Some(message_id) {
                    self.edit_in_flight = None;
                    if matches!(
                        self.compose,
                        Some(Compose::Edit { message_id: id, .. }) if id == message_id
                    ) {
                        self.compose = None;
                        self.animoji_picks.clear();
                        self.pending_composer_clear = true;
                    }
                }
                self.remeasure_id(chat_id, message_id);
                self.invalidate_read_check();
                self.refresh_preview(chat_id);
            }
            UiEvent::EditFailed { message_id, error } => {
                if self.edit_in_flight == Some(message_id) {
                    self.edit_in_flight = None;
                }
                self.show_toast(format!("Не удалось изменить сообщение: {error}"), cx);
            }
            UiEvent::MessagesDeleted { chat_id, ids } => {
                self.drop_messages(chat_id, |m| m.id == 0 || !ids.contains(&m.id));
                let gone = |id: i64| ids.contains(&id);
                if let Some(Compose::Reply { quote }) = &self.compose
                    && gone(quote.id)
                {
                    self.compose = None;
                }
                self.refresh_preview(chat_id);
            }
            UiEvent::MessagesDeletedRange { chat_id, from, to } => {
                self.drop_messages(chat_id, |m| m.id == 0 || m.time < from || m.time > to);
                self.refresh_preview(chat_id);
            }
            UiEvent::Typing { chat_id, who } => {
                self.typing
                    .insert(chat_id, (who, std::time::Instant::now()));
                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(TYPING_SHOWN).await;
                    let _ = this.update(cx, |view, cx| {
                        let stale = view
                            .typing
                            .get(&chat_id)
                            .is_some_and(|(_, at)| at.elapsed() >= TYPING_SHOWN);
                        if stale {
                            view.typing.remove(&chat_id);
                            cx.notify();
                        }
                    });
                })
                .detach();
            }
            UiEvent::UnreadUpdated { chat_id, unread } => {
                if let Screen::Main { chats, .. } = &mut self.screen
                    && let Some(row) = chats.iter_mut().find(|c| c.id == chat_id)
                {
                    row.unread = unread.max(0);
                }
                cx.notify();
            }
            UiEvent::ReadElsewhere { chat_id, unread } => {
                if let Screen::Main { chats, .. } = &mut self.screen
                    && let Some(row) = chats.iter_mut().find(|c| c.id == chat_id)
                {
                    row.unread = unread;
                }
            }
            UiEvent::PeerRead { chat_id, mark } => {
                if let Screen::Main { chats, .. } = &mut self.screen
                    && let Some(row) = chats.iter_mut().find(|c| c.id == chat_id)
                {
                    row.peer_mark = row.peer_mark.max(mark);
                }
            }
            UiEvent::ChatChanged(mut new) => {
                // A chat rejoining the list keeps its place in the all-chats pins.
                if let Some(ix) = self.pinned_ids.iter().position(|id| *id == new.id) {
                    new.pin_index = self.pinned_ids.len() as i64 - ix as i64;
                }
                if let Screen::Main { chats, .. } = &mut self.screen {
                    upsert_chat(chats, new);
                }
            }
            UiEvent::ChatPref {
                chat_id,
                pin_index,
                muted,
            } => {
                if let Screen::Main { chats, .. } = &mut self.screen
                    && let Some(pos) = chats.iter().position(|c| c.id == chat_id)
                {
                    let mut row = chats.remove(pos);
                    if let Some(pin_index) = pin_index {
                        row.pin_index = pin_index;
                    }
                    if let Some(muted) = muted {
                        row.muted = muted;
                    }
                    place_row(chats, row);
                }
            }
            UiEvent::ChatRemoved(chat_id) => {
                if let Screen::Main {
                    chats, selected, ..
                } = &mut self.screen
                {
                    chats.retain(|c| c.id != chat_id);
                    if *selected == Some(chat_id) {
                        *selected = None;
                        self.page = ChatPage::Chat;
                    }
                    self.composer_drafts.remove(&chat_id);
                }
                self.histories.remove(&chat_id);
                if self
                    .read_pending
                    .as_ref()
                    .is_some_and(|(pending, _)| *pending == chat_id)
                {
                    self.cancel_pending_read();
                }
            }
            UiEvent::MarkedUnread { chat_id, unread } => {
                if let Screen::Main { chats, .. } = &mut self.screen
                    && let Some(row) = chats.iter_mut().find(|c| c.id == chat_id)
                {
                    row.unread = unread.max(1);
                }
                if let Some(history) = self.histories.get_mut(&chat_id) {
                    history.read_marked = None;
                }
                // Keeping this chat open must not undo the explicit "unread":
                // read marks stay paused until the chat is opened again.
                if self.shown_transcript == Some(chat_id) {
                    self.read_paused_for = Some(chat_id);
                    self.cancel_pending_read();
                }
            }
            UiEvent::Pinned { chat_id, message } => {
                if let Some(message) = message {
                    // A new pin (or another chat's pin) plays its reveal again.
                    if self
                        .pinned
                        .as_ref()
                        .is_none_or(|(id, shown)| *id != chat_id || shown.id != message.id)
                    {
                        self.pinned_gen = self.pinned_gen.wrapping_add(1);
                    }
                    self.pinned = Some((chat_id, message));
                } else if self.pinned.as_ref().is_some_and(|(id, _)| *id == chat_id) {
                    self.pinned = None;
                }
            }
            UiEvent::HistoryCleared { chat_id } => {
                if let Some(history) = self.histories.get_mut(&chat_id) {
                    history.messages.clear();
                    history.has_more = false;
                    history.loading = false;
                    history.error = None;
                    history.loading_older = false;
                    history.older_error = None;
                    history.read_marked = None;
                    history.prepared.clear();
                }
                if self.pinned.as_ref().is_some_and(|(id, _)| *id == chat_id) {
                    self.pinned = None;
                }
                if self
                    .read_pending
                    .as_ref()
                    .is_some_and(|(pending, _)| *pending == chat_id)
                {
                    self.cancel_pending_read();
                }
                if self.history_for == Some(chat_id) {
                    self.history_list.reset(0);
                }
                if matches!(self.screen, Screen::Main { .. }) {
                    self.show_toast("Переписка стёрта".into(), cx);
                }
            }
            UiEvent::Transcription {
                chat_id,
                message_id,
                text,
                status,
            } => {
                self.transcribing.remove(&(chat_id, message_id));
                if self
                    .toast
                    .as_ref()
                    .is_some_and(|t| t.text == "Расшифровывается…")
                {
                    self.dismiss_toast(cx);
                }
                let key = (chat_id, message_id);
                let entry = self.transcripts.entry(key).or_insert((None, status));
                if text.is_some() {
                    entry.0 = text;
                    entry.1 = status;
                    // Fresh result (or a successful retry) opens automatically.
                    self.transcript_open.insert(key);
                } else if entry.0.is_none() {
                    entry.1 = status;
                }
                // Update the virtualized row height right away (and on reduced motion,
                // where the reveal itself plays without frames).
                self.remeasure_id(chat_id, message_id);
                self.invalidate_read_check();
            }
            UiEvent::SelfPresence(snapshot) => {
                self.self_presence_loading = false;
                self.self_presence = Some(snapshot);
                cx.notify();
            }
            UiEvent::OwnProfile(profile) => {
                if let Some(url) = &profile.avatar {
                    self.request_images(vec![url.clone()]);
                }
                let name = profile.full_name();
                if !name.is_empty()
                    && let Screen::Main { me, .. } = &mut self.screen
                {
                    *me = name;
                }
                if self.own_profile.as_ref().map(|p| p.id) != Some(profile.id) {
                    self.self_presence = None;
                    self.self_presence_requested_at = None;
                }
                self.own_profile = Some(profile);
            }
            UiEvent::ProfileSaved(profile) => {
                if let Some(url) = &profile.avatar {
                    self.request_images(vec![url.clone()]);
                }
                let name = profile.full_name();
                if !name.is_empty()
                    && let Screen::Main { me, .. } = &mut self.screen
                {
                    *me = name;
                }
                self.own_profile = Some(profile);
                self.profile_saving = false;
                self.profile_note = Some("Профиль сохранён".into());
                self.profile_note_error = false;
                self.profile_logout_confirm = false;
            }
            UiEvent::ProfileSaveFailed(error) => {
                self.profile_saving = false;
                self.profile_note = Some(format!("Не удалось сохранить профиль: {error}"));
                self.profile_note_error = true;
            }
            UiEvent::Contacts(rows) => {
                self.contacts = rows;
            }
            UiEvent::ContactAdded {
                contact_id,
                name,
                avatar,
            } => {
                if let Some(contact) = self.contacts.iter_mut().find(|c| c.id == contact_id) {
                    contact.name = name;
                    contact.avatar = avatar;
                } else {
                    self.contacts.push(ContactRow {
                        id: contact_id,
                        name,
                        chat_id: None,
                        avatar,
                        blocked: false,
                    });
                    self.contacts.sort_by_key(|c| c.name.to_lowercase());
                }
            }
            UiEvent::ContactRenamed { contact_id, name } => {
                let chat_id = self
                    .contacts
                    .iter()
                    .find(|c| c.id == contact_id)
                    .and_then(|c| c.chat_id);
                if let Some(contact) = self.contacts.iter_mut().find(|c| c.id == contact_id) {
                    contact.name = name.clone();
                }
                if let Some(chat_id) = chat_id
                    && let Screen::Main { chats, .. } = &mut self.screen
                    && let Some(row) = chats.iter_mut().find(|c| c.id == chat_id)
                {
                    row.title = name;
                }
            }
            UiEvent::BlockedContacts(ids) => {
                for contact in &mut self.contacts {
                    contact.blocked = ids.contains(&contact.id);
                }
                self.blocked_ids = ids.into_iter().collect();
            }
            UiEvent::ContactBlocked {
                contact_id,
                blocked,
            } => {
                if let Some(contact) = self.contacts.iter_mut().find(|c| c.id == contact_id) {
                    contact.blocked = blocked;
                }
                if blocked {
                    self.blocked_ids.insert(contact_id);
                } else {
                    self.blocked_ids.remove(&contact_id);
                }
            }
            UiEvent::PhoneFound {
                contact_id,
                name,
                avatar,
            } => {
                let display = name.clone();
                if let Some(contact) = self.contacts.iter_mut().find(|c| c.id == contact_id) {
                    contact.name = name;
                    if avatar.is_some() {
                        contact.avatar = avatar;
                    }
                } else {
                    self.contacts.push(ContactRow {
                        id: contact_id,
                        name,
                        chat_id: None,
                        avatar,
                        blocked: false,
                    });
                    self.contacts.sort_by_key(|c| c.name.to_lowercase());
                }
                self.contact_selected = Some(contact_id);
                self.section = Section::Contacts;
                if matches!(self.screen, Screen::Main { .. }) {
                    self.show_toast(format!("Найден: {display}"), cx);
                }
            }
            UiEvent::ChatCreated(mut row) => {
                if let Some(ix) = self.pinned_ids.iter().position(|id| *id == row.id) {
                    row.pin_index = self.pinned_ids.len() as i64 - ix as i64;
                }
                if let Screen::Main { chats, .. } = &mut self.screen {
                    upsert_chat(chats, row.clone());
                }
                self.open_chat(row.id, cx);
            }
            UiEvent::SearchHits { query, hits } => {
                if self.search.read(cx).value().trim() == query.as_str() {
                    self.server_search = Some((query, hits));
                    self.server_search_loading = false;
                }
            }
            UiEvent::PublicHits { query, hits } => {
                if self.search.read(cx).value().trim() == query.as_str() {
                    self.public_search = Some((query, hits));
                    self.public_search_loading = false;
                }
            }
            UiEvent::ChatSearch {
                chat_id,
                query,
                request,
                append,
                hits,
                marker,
                total,
                error,
            } => {
                if self.chat_search_open
                    && self.chat_search_chat == Some(chat_id)
                    && self.chat_search_gen == request
                    && self.chat_search_query == query
                {
                    self.chat_search_apply(append, hits, marker, total, error);
                }
            }
            UiEvent::Jumped { chat_id, messages } => {
                let jump_target = match self.pending_jump_message {
                    Some((cid, mid)) if cid == chat_id => {
                        self.pending_jump_message = None;
                        Some(mid)
                    }
                    _ => None,
                };
                let prev_selected = match &self.screen {
                    Screen::Main { selected, .. } => *selected,
                    _ => None,
                };
                if prev_selected != Some(chat_id) {
                    self.queue_draft_switch(chat_id, cx);
                    self.compose = None;
                }
                if let Screen::Main { selected, .. } = &mut self.screen {
                    *selected = Some(chat_id);
                }
                self.section = Section::Chats;
                self.page = ChatPage::Chat;
                self.server_search = None;
                self.server_search_loading = false;
                self.initial_chat_position = None;
                let (count, target_ix, target_id) = {
                    let h = self.histories.entry(chat_id).or_default();
                    h.messages = messages;
                    h.loading = false;
                    h.error = None;
                    h.has_more = true;
                    h.prepared.clear();
                    let target_ix =
                        jump_target.and_then(|mid| h.messages.iter().position(|m| m.id == mid));
                    (
                        h.messages.len(),
                        target_ix,
                        target_ix.map(|ix| h.messages[ix].id),
                    )
                };
                if jump_target.is_some() {
                    self.retry_failed_images(chat_id);
                    self.history_list.reset(count);
                    self.history_for = Some(chat_id);
                    self.history_list.set_follow_mode(FollowMode::Normal);
                    if let (Some(ix), Some(mid)) = (target_ix, target_id) {
                        self.history_list.scroll_to(ListOffset {
                            item_ix: ix,
                            offset_in_item: px(0.),
                        });
                        self.flash_message(chat_id, mid, cx);
                    }
                    self.cancel_pending_read();
                    self.invalidate_read_check();
                } else {
                    self.stick_history(chat_id);
                }
            }
            UiEvent::Members { chat_id, members } => {
                self.members = members;
                self.members_chat = Some(chat_id);
            }
            UiEvent::InviteLinks { chat_id, links } => {
                if self.invite_links_chat == Some(chat_id) {
                    self.invite_links = links;
                    self.invite_links_loading = false;
                }
            }
            UiEvent::InviteLinkCreated { chat_id, link } => {
                if self.invite_links_chat == Some(chat_id)
                    && !self.invite_links.iter().any(|have| have.id == link.id)
                {
                    self.invite_links.push(link);
                    self.invite_links_loading = false;
                }
            }
            UiEvent::InviteLinkDeleted { chat_id, link_id } => {
                if self.invite_links_chat == Some(chat_id) {
                    self.invite_links.retain(|link| link.id != link_id);
                }
            }
            UiEvent::Folders(folders) => {
                self.folders = folders;
                if self
                    .folder
                    .as_deref()
                    .is_some_and(|id| !self.folders.iter().any(|f| f.id == id))
                {
                    self.folder = None;
                }
                self.apply_pinned_from_folders();
            }
            UiEvent::ChatTitles(titles) => {
                if let Screen::Main { chats, .. } = &mut self.screen {
                    for t in titles {
                        if let Some(row) = chats.iter_mut().find(|c| c.id == t.chat_id) {
                            row.title = t.title;
                            if t.avatar.is_some() {
                                row.avatar = t.avatar;
                            }
                        }
                    }
                }
            }
            UiEvent::ChatBots(flags) => {
                if let Screen::Main { chats, .. } = &mut self.screen {
                    for (chat_id, is_bot) in flags {
                        if let Some(row) = chats.iter_mut().find(|c| c.id == chat_id)
                            && row.kind == ChatKind::Dialog
                        {
                            row.is_bot = is_bot;
                        }
                    }
                }
            }
            UiEvent::ChatSenders(senders) => {
                if let Screen::Main { chats, .. } = &mut self.screen {
                    for (chat_id, name) in senders {
                        if let Some(row) = chats.iter_mut().find(|c| c.id == chat_id)
                            && row.kind == ChatKind::Group
                            && !name.is_empty()
                            && name != row.title
                        {
                            row.preview_sender = name;
                        }
                    }
                }
            }
            UiEvent::Notice(text) => {
                if matches!(self.screen, Screen::Main { .. }) {
                    self.show_toast(text, cx);
                }
                // A failed older page must not block the next try.
                for h in self.histories.values_mut() {
                    h.loading_older = false;
                }
                self.server_search_loading = false;
                self.public_search_loading = false;
            }
            UiEvent::SendFailed {
                chat_id,
                cid,
                error,
            } => {
                tracing::warn!(
                    target: "net",
                    chat = chat_id,
                    cid,
                    error = %crate::logging::redact(&error),
                    "send failed"
                );
                if let Some(h) = self.histories.get_mut(&chat_id)
                    && let Some(ix) = h.messages.iter().position(|m| m.cid == Some(cid))
                {
                    h.messages[ix].delivery = Delivery::Failed;
                    h.messages[ix].sender = error;
                    if self.history_for == Some(chat_id) {
                        self.history_list.remeasure_items(ix..ix + 1);
                        self.invalidate_read_check();
                    }
                }
            }
            UiEvent::LoggedIn { me, chats } => {
                self.apply_screen(UiEvent::LoggedIn { me, chats });
                // Folders may have arrived before LOGIN finished; put their pins on top.
                self.apply_pinned_from_folders();
            }
            UiEvent::CacheStats(stats) => {
                self.cache_stats = Some(stats);
            }
            other => self.apply_screen(other),
        }
        // New chats, contacts or photo addresses: fetch what is missing (known ones are skipped).
        self.request_avatars();
        cx.notify();
    }

    fn message_added(&mut self, chat_id: i64, message: MessageRow) {
        let Screen::Main {
            chats, selected, ..
        } = &mut self.screen
        else {
            return;
        };
        let open = *selected == Some(chat_id);
        if let Some(pos) = chats.iter().position(|c| c.id == chat_id) {
            let mut row = chats.remove(pos);
            row.preview = message.preview();
            row.preview_thumb = message.preview_thumb();
            row.preview_kind = message.preview_kind();
            row.preview_dur = message.preview_dur();
            row.preview_sender = if row.kind == ChatKind::Group {
                if message.out {
                    "Вы".to_string()
                } else if !message.sender.is_empty() && message.sender != row.title {
                    message.sender.clone()
                } else {
                    String::new()
                }
            } else {
                String::new()
            };
            row.time = row.time.max(message.time);
            if !open && !message.out && message.delivery == Delivery::Sent {
                row.unread += 1;
            }
            place_row(chats, row);
        }
        if let Some(h) = self.histories.get_mut(&chat_id) {
            let own = message.out;
            let stored = h.add(message);
            if open {
                self.note_history_change(chat_id, stored, own);
            }
        }
    }

    /// Replace the open transcript and pin it to the newest row.
    fn stick_history(&mut self, chat_id: i64) {
        let open = self.history_for == Some(chat_id)
            || matches!(
                (&self.section, &self.screen),
                (Section::Chats, Screen::Main { selected: Some(id), .. }) if *id == chat_id
            );
        if !open {
            return;
        }
        let count = self
            .histories
            .get(&chat_id)
            .map(|h| h.messages.len())
            .unwrap_or(0);
        let changed = self.history_for != Some(chat_id);
        self.history_list.reset(count);
        self.history_list.set_follow_mode(FollowMode::Tail);
        self.history_for = Some(chat_id);
        if changed {
            self.cancel_pending_read();
        }
        self.invalidate_read_check();
    }

    /// Keep the virtual transcript in step with one added or replaced message.
    /// Our own message, and a chat we are already reading at the bottom, stay at the tail.
    fn note_history_change(&mut self, chat_id: i64, stored: Stored, own: bool) {
        if self.history_for != Some(chat_id) {
            self.stick_history(chat_id);
            return;
        }
        let now = self
            .histories
            .get(&chat_id)
            .map(|h| h.messages.len())
            .unwrap_or(0);
        let list_count = self.history_list.item_count();
        let was_following = self.history_list.is_following_tail();
        match stored {
            Stored::Pushed if list_count + 1 == now => {
                self.history_list.splice(list_count..list_count, 1);
            }
            Stored::Updated(ix) if ix < list_count => {
                self.history_list.remeasure_items(ix..ix + 1);
            }
            // A duplicate delivery changes nothing; resetting here would throw
            // away every measured row and snap a scrolled-up reader to the top.
            Stored::Skipped => {}
            _ => {
                let anchor = self.history_list.logical_scroll_top();
                self.history_list.reset(now);
                if !was_following && anchor.item_ix < now {
                    self.history_list.scroll_to(anchor);
                }
            }
        }
        if own || was_following {
            self.history_list.set_follow_mode(FollowMode::Tail);
        }
        // A new row at the tail may now be visible and count as read; a row
        // added below a scrolled-up viewport is not visible and is not marked.
        self.invalidate_read_check();
    }

    /// Drop rows `keep` rejects, and the same indexes from the open transcript.
    fn drop_messages(&mut self, chat_id: i64, keep: impl Fn(&MessageRow) -> bool) {
        let Some(h) = self.histories.get_mut(&chat_id) else {
            return;
        };
        let removed: Vec<usize> = h
            .messages
            .iter()
            .enumerate()
            .filter_map(|(ix, m)| (!keep(m)).then_some(ix))
            .collect();
        if removed.is_empty() {
            return;
        }
        h.messages.retain(|m| keep(m));
        let live: HashSet<u64> = h.messages.iter().map(row_key).collect();
        h.prepared.retain(|key| live.contains(key));
        if self.history_for == Some(chat_id) {
            for ix in removed.into_iter().rev() {
                self.history_list.splice(ix..ix + 1, 0);
            }
            self.invalidate_read_check();
        }
    }

    fn remeasure_id(&self, chat_id: i64, message_id: i64) {
        if self.history_for != Some(chat_id) {
            return;
        }
        let Some(ix) = self
            .histories
            .get(&chat_id)
            .and_then(|h| h.messages.iter().position(|m| m.id == message_id))
        else {
            return;
        };
        self.history_list.remeasure_items(ix..ix + 1);
    }

    /// A loaded photo changes the height of the bubble that shows it.
    fn remeasure_open_image(&self, url: &str) {
        let Some(chat_id) = self.history_for else {
            return;
        };
        let Some(history) = self.histories.get(&chat_id) else {
            return;
        };
        for (ix, message) in history.messages.iter().enumerate() {
            let hit = image_urls(message).iter().any(|u| u == url)
                || message.attachments.iter().any(
                    |a| matches!(a, Attachment::Share { image: Some(image), .. } if image == url),
                );
            if hit {
                self.history_list.remeasure_items(ix..ix + 1);
            }
        }
    }

    /// A link card arrived: only the bubbles linking to `url` change height.
    fn remeasure_open_link(&self, url: &str) {
        let Some(chat_id) = self.history_for else {
            return;
        };
        let Some(history) = self.histories.get(&chat_id) else {
            return;
        };
        for (ix, message) in history.messages.iter().enumerate() {
            if link_info_urls(message).iter().any(|u| u == url) {
                self.history_list.remeasure_items(ix..ix + 1);
            }
        }
    }

    /// Ask for the media of the rows around a rendered bubble. The list builds
    /// only the rows on screen and its overdraw, so this runs progressively as
    /// the reader scrolls; every message is requested at most once per content
    /// version (`History::prepared`, cleared on an edit or a history reload).
    fn prefetch_media(&mut self, chat_id: i64, ix: usize) {
        let (keys, images, links, lotties, window_lotties) = {
            let Some(history) = self.histories.get(&chat_id) else {
                return;
            };
            let len = history.messages.len();
            if len == 0 {
                return;
            }
            let start = ix.saturating_sub(MEDIA_PREFETCH_ROWS);
            let end = (ix + MEDIA_PREFETCH_ROWS + 1).min(len);
            let Some(window) = history.messages.get(start..end) else {
                return;
            };
            // Lottie also checks outside `prepared`: a clip evicted from RAM by
            // the memory budget is fetched again (from disk cache) when scrolled back.
            let window_lotties: Vec<String> = window.iter().flat_map(lottie_urls).collect();
            if window
                .iter()
                .all(|m| history.prepared.contains(&row_key(m)))
            {
                (
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    window_lotties,
                )
            } else {
                let mut keys = Vec::new();
                let mut images = Vec::new();
                let mut links = Vec::new();
                let mut lotties = Vec::new();
                for message in window {
                    let key = row_key(message);
                    if history.prepared.contains(&key) {
                        continue;
                    }
                    keys.push(key);
                    images.extend(image_urls(message));
                    links.extend(link_info_urls(message));
                    lotties.extend(lottie_urls(message));
                }
                (keys, images, links, lotties, window_lotties)
            }
        };
        if let Some(history) = self.histories.get_mut(&chat_id) {
            history.prepared.extend(keys);
        }
        self.request_images(images);
        self.request_link_previews(links);
        self.request_lotties(lotties);
        self.request_lotties(window_lotties);
    }

    /// Re-ask images that failed earlier (e.g. while offline or on a flaky CDN), once per
    /// chat entry so a permanently broken URL is not hammered on every render.
    fn retry_failed_images(&mut self, chat_id: i64) {
        let failed: Vec<String> = self
            .images
            .iter()
            .filter(|(_, state)| matches!(state, ImageState::Failed))
            .map(|(url, _)| url.clone())
            .collect();
        if failed.is_empty() {
            return;
        }
        for url in failed {
            self.images.remove(&url);
        }
        if let Some(history) = self.histories.get_mut(&chat_id) {
            history.prepared.clear();
        }
        self.request_avatars();
    }

    fn request_images(&mut self, urls: Vec<String>) {
        for url in urls {
            if !self.images.contains_key(&url) {
                self.images.insert(url.clone(), ImageState::Loading);
                let _ = self.commands.send(UiCommand::FetchImage(url));
            }
        }
    }

    /// Ask about `max.ru` links we have not asked about yet. A failure stays empty and is not retried.
    fn request_link_previews(&mut self, urls: impl IntoIterator<Item = String>) {
        for url in urls {
            if self.link_cards.contains_key(&url) {
                continue;
            }
            self.link_cards.insert(url.clone(), None);
            let _ = self.commands.send(UiCommand::LinkInfo(url));
        }
    }

    fn request_lotties(&mut self, urls: impl IntoIterator<Item = String>) {
        for url in urls {
            if self.lotties.contains_key(&url) {
                continue;
            }
            self.lotties.insert(url.clone(), LottieState::Loading);
            let _ = self.commands.send(UiCommand::FetchLottie(url));
        }
    }

    /// Rasterize queued clips a couple at a time instead of all at once.
    fn pump_lottie_renders(&mut self, cx: &mut Context<Self>) {
        while self.lottie_rendering < LOTTIE_RENDER_JOBS {
            let Some((url, bytes)) = self.lottie_queue.pop_front() else {
                break;
            };
            if !matches!(self.lotties.get(&url), Some(LottieState::Queued)) {
                continue;
            }
            self.lotties.insert(url.clone(), LottieState::Rendering);
            self.lottie_rendering += 1;
            let session = self.lottie_session;
            let url_done = url.clone();
            cx.spawn(async move |this, cx| {
                let rendered = cx
                    .background_executor()
                    .spawn(async move { max_lottie::render_clip(&bytes, LOTTIE_PX) })
                    .await;
                let _ = this.update(cx, |view, cx| {
                    if view.lottie_session != session {
                        return;
                    }
                    view.lottie_rendering = view.lottie_rendering.saturating_sub(1);
                    view.store_lottie(url_done, rendered);
                    view.pump_lottie_renders(cx);
                    view.ensure_lottie_clock(cx);
                    cx.notify();
                });
            })
            .detach();
        }
    }

    /// Keep a fully rasterized emoji. A file ThorVG cannot draw stays the plain character.
    fn store_lottie(&mut self, url: String, rendered: Option<max_lottie::LottieRender>) {
        if !matches!(self.lotties.get(&url), Some(LottieState::Rendering)) {
            return;
        }
        let Some(rendered) = rendered.filter(|clip| !clip.frames.is_empty()) else {
            // Do not serve these bytes from the disk cache again on the next run.
            let _ = self.commands.send(UiCommand::EvictLottie(url.clone()));
            self.lotties.insert(url, LottieState::Failed);
            return;
        };
        let mut cache = Vec::with_capacity(rendered.frames.len());
        let mut bytes = 0usize;
        for rgba in rendered.frames {
            let len = rgba.len();
            let Some(buffer) = image::ImageBuffer::<image::Rgba<u8>, Vec<u8>>::from_raw(
                LOTTIE_PX, LOTTIE_PX, rgba,
            ) else {
                let _ = self.commands.send(UiCommand::EvictLottie(url.clone()));
                self.lotties.insert(url, LottieState::Failed);
                return;
            };
            bytes += len;
            cache.push(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])));
        }
        let frames = u32::try_from(cache.len()).unwrap_or(u32::MAX);
        let now = Instant::now();
        self.lottie_bytes = self.lottie_bytes.saturating_add(bytes);
        self.lotties.insert(
            url,
            LottieState::Ready(LottieClip {
                frames,
                duration_ms: rendered.duration_ms,
                cache,
                bytes,
                started: now,
                last_used: Cell::new(now),
                shown_ix: Cell::new(0),
            }),
        );
        self.evict_lottie_overflow();
    }

    /// Drop the least recently shown clips once rasterized pixels pass the RAM budget.
    /// Disk cache keeps the files, and `prefetch_media` asks for them on the next scroll.
    fn evict_lottie_overflow(&mut self) {
        if self.lottie_bytes <= LOTTIE_CACHE_BYTES {
            return;
        }
        let protected: HashSet<String> = self.visible_lottie_urls().into_iter().collect();
        while self.lottie_bytes > LOTTIE_CACHE_BYTES {
            let victim = oldest_lru_key(
                self.lotties.iter().filter_map(|(url, state)| match state {
                    LottieState::Ready(clip) => Some((url.as_str(), clip.last_used.get())),
                    _ => None,
                }),
                &protected,
            );
            let Some(victim) = victim else { break };
            if let Some(LottieState::Ready(clip)) = self.lotties.remove(&victim) {
                self.lottie_bytes = self.lottie_bytes.saturating_sub(clip.bytes);
            }
        }
    }

    fn ensure_lottie_clock(&mut self, cx: &mut Context<Self>) {
        if self.lottie_clock {
            return;
        }
        let Some(first_delay) = self.lottie_tick_interval() else {
            return;
        };
        self.lottie_clock = true;
        self.lottie_clock_gen = self.lottie_clock_gen.wrapping_add(1);
        let clock_gen = self.lottie_clock_gen;
        tracing::debug!(target: "lottie", "lottie clock started");
        cx.spawn(async move |this, cx| {
            let mut delay = first_delay;
            loop {
                cx.background_executor().timer(delay).await;
                let next = this.update(cx, |view, cx| {
                    if view.lottie_clock_gen != clock_gen {
                        return None;
                    }
                    // Frame position comes from elapsed time, not from tick count;
                    // redraw only when a visible clip actually advanced a frame.
                    let (next, changed) = view.poll_lottie_frames(Instant::now(), true);
                    if changed {
                        cx.notify();
                    }
                    next
                });
                match next {
                    Ok(Some(next_delay)) => delay = next_delay,
                    _ => break,
                }
            }
            let _ = this.update(cx, |view, _| {
                if view.lottie_clock_gen == clock_gen {
                    view.lottie_clock = false;
                    tracing::debug!(target: "lottie", "lottie clock stopped");
                }
            });
        })
        .detach();
    }

    /// Frame interval of the fastest visible clip, or `None` when nothing playing is on screen.
    fn lottie_tick_interval(&self) -> Option<Duration> {
        self.poll_lottie_frames(Instant::now(), false).0
    }

    fn poll_lottie_frames(&self, now: Instant, mark_drawn: bool) -> (Option<Duration>, bool) {
        let mut delay: Option<u64> = None;
        let mut changed = false;
        for url in self.visible_lottie_urls() {
            if let Some(LottieState::Ready(clip)) = self.lotties.get(&url)
                && clip.frames > 1
            {
                let ms = clip.frame_delay_ms();
                delay = Some(delay.map_or(ms, |d: u64| d.min(ms)));
                if mark_drawn {
                    let ix = clip.frame_ix(now);
                    if clip.shown_ix.get() != ix {
                        clip.shown_ix.set(ix);
                        changed = true;
                    }
                }
            }
        }
        (delay.map(Duration::from_millis), changed)
    }

    fn visible_lottie_urls(&self) -> Vec<String> {
        if !matches!(self.screen, Screen::Main { .. })
            || !self.window_active
            || self.viewer.is_some()
            || self.video.is_some()
            || self.section != Section::Chats
        {
            return Vec::new();
        }
        let mut urls = Vec::new();
        if self.emoji_open
            && !self.picker_stickers
            && let Some(faces) = self.animoji.as_ref()
        {
            urls.extend(
                faces
                    .iter()
                    .map(|face| face.lottie_url.clone())
                    .filter(|url| self.lottie_playing(url)),
            );
        }
        if let Some(chat_id) = self.history_for
            && let Some(history) = self.histories.get(&chat_id)
        {
            let count = history.messages.len();
            if count > 0 {
                let top = self.history_list.logical_scroll_top().item_ix;
                let start = if top >= count {
                    count.saturating_sub(16)
                } else {
                    top.saturating_sub(2)
                };
                let end = (start + 24).min(count);
                for message in &history.messages[start..end] {
                    urls.extend(
                        lottie_urls(message)
                            .into_iter()
                            .filter(|url| self.lottie_playing(url)),
                    );
                }
            }
        }
        urls
    }

    fn lottie_playing(&self, url: &str) -> bool {
        matches!(
            self.lotties.get(url),
            Some(LottieState::Ready(clip)) if clip.frames > 1
        )
    }

    /// Wheel over the transcript: stop the list from applying the notch itself
    /// and queue it for the glide instead. A jump measured from pixel offsets is
    /// not reliable here: the pixel offset of a fixed item anchor grows while rows
    /// above it are measured, so scrolling up would misread its own motion. The
    /// event delta is exact.
    fn wheel_history(&mut self, ev: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.wheel_glide(ev, true, window, cx);
        cx.stop_propagation();
    }

    /// Same for the chat list.
    fn wheel_chats(&mut self, ev: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.wheel_glide(ev, false, window, cx);
        cx.stop_propagation();
    }

    fn wheel_glide(
        &mut self,
        ev: &ScrollEvent,
        history: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let items = if history {
            self.history_list.item_count()
        } else {
            self.chats_list.item_count()
        };
        if items == 0 {
            return;
        }
        // The same line height the list itself uses, so a mouse notch moves the
        // familiar distance. Positive delta points toward older messages (up).
        let delta = f32::from(ev.delta.pixel_delta(px(20.)).y);
        if delta == 0. {
            return;
        }
        if history {
            self.history_glide -= delta;
        } else {
            self.chats_glide -= delta;
        }
        self.kick_glide(window, cx);
        cx.notify();
    }

    fn step_glide(&mut self, history: bool) -> bool {
        let remaining = if history {
            self.history_glide
        } else {
            self.chats_glide
        };
        let step = glide_step(remaining);
        if step == 0. {
            if history {
                self.history_glide = 0.;
            } else {
                self.chats_glide = 0.;
            }
            return false;
        }
        let list = if history {
            self.history_list.clone()
        } else {
            self.chats_list.clone()
        };
        list.scroll_by(px(step));
        let left = remaining - step;
        let left = if left.abs() < 0.5 { 0. } else { left };
        if history {
            self.history_glide = left;
        } else {
            self.chats_glide = left;
        }
        true
    }

    fn kick_glide(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.glide_on {
            return;
        }
        self.glide_on = true;
        cx.on_next_frame(window, |this, window, cx| this.pump_glide(window, cx));
    }

    /// Spend a slice of the queued wheel distance. One call is one displayed frame.
    fn pump_glide(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let moved_history = self.step_glide(true);
        let moved_chats = self.step_glide(false);
        if moved_history {
            // Glide moves the list with scroll_by, which does not fire the scroll handler.
            self.maybe_load_older(cx);
            self.invalidate_read_check();
        }
        let moved = moved_history || moved_chats;
        if self.history_glide != 0. || self.chats_glide != 0. {
            cx.on_next_frame(window, |this, window, cx| this.pump_glide(window, cx));
        } else {
            self.glide_on = false;
        }
        if moved {
            cx.notify();
        }
    }

    fn apply_reactions(
        &mut self,
        chat_id: i64,
        message_id: i64,
        info: &messages::ReactionInfo,
        known_yours: bool,
    ) {
        let update_row = |row: &mut MessageRow| {
            let kept = row
                .reactions
                .iter()
                .find(|r| r.mine)
                .map(|r| r.emoji.clone());
            let yours = if known_yours {
                info.your_reaction.as_deref()
            } else {
                kept.as_deref()
            };
            row.reactions = reaction_counts(info, yours);
        };
        let mut in_history = false;
        if let Some(row) = self
            .histories
            .get_mut(&chat_id)
            .and_then(|h| h.messages.iter_mut().find(|m| m.id == message_id))
        {
            update_row(row);
            in_history = true;
        }
        let mut in_comments = false;
        if let Some(row) = self
            .comments
            .as_mut()
            .filter(|p| p.chat_id == chat_id)
            .and_then(|p| p.rows.iter_mut().find(|r| r.id == message_id))
        {
            update_row(row);
            in_comments = true;
        }
        if in_history {
            self.remeasure_id(chat_id, message_id);
        }
        let _ = in_comments || in_history;
    }

    /// The plate we show for a chat: the server's list, or the usual emoji.
    fn reaction_palette(&self, chat_id: i64) -> Vec<String> {
        self.reaction_choices
            .get(&chat_id)
            .cloned()
            .unwrap_or_else(|| {
                ["👍", "❤️", "🔥", "😂", "😢", "😮", "🙏"]
                    .into_iter()
                    .map(str::to_string)
                    .collect()
            })
    }

    fn toggle_reaction(&mut self, chat_id: i64, message_id: i64, emoji: &str) {
        let comment_post = self
            .comments
            .as_ref()
            .filter(|p| p.chat_id == chat_id)
            .and_then(|p| {
                p.rows
                    .iter()
                    .position(|r| r.id == message_id)
                    .map(|pos| (p.post_id, pos))
            });
        if let Some((post_id, pos)) = comment_post {
            let removing = if let Some(p) = self.comments.as_mut() {
                toggle_reaction_chips(&mut p.rows[pos], emoji)
            } else {
                false
            };
            let command = if removing {
                UiCommand::CancelReaction {
                    chat_id,
                    message_id,
                    post_id: Some(post_id),
                }
            } else {
                UiCommand::React {
                    chat_id,
                    message_id,
                    emoji: emoji.to_string(),
                    post_id: Some(post_id),
                }
            };
            let _ = self.commands.send(command);
            self.reaction_picker = None;
            return;
        }
        let Some(row) = self
            .histories
            .get_mut(&chat_id)
            .and_then(|h| h.messages.iter_mut().find(|m| m.id == message_id))
        else {
            return;
        };
        let removing = toggle_reaction_chips(row, emoji);
        let command = if removing {
            UiCommand::CancelReaction {
                chat_id,
                message_id,
                post_id: None,
            }
        } else {
            UiCommand::React {
                chat_id,
                message_id,
                emoji: emoji.to_string(),
                post_id: None,
            }
        };
        let _ = self.commands.send(command);
        self.reaction_picker = None;
        self.remeasure_id(chat_id, message_id);
    }

    fn pick_file(&mut self, cx: &mut Context<Self>) {
        let Screen::Main {
            selected: Some(chat_id),
            ..
        } = self.screen
        else {
            return;
        };
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Прикрепить файлы".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = paths.await {
                let _ = this.update(cx, |view, cx| view.stage_paths(chat_id, paths, &[], cx));
            }
        })
        .detach();
    }

    /// Add files to a chat's composer tray. Validates count, size, existence and
    /// duplicates up front, removes rejected clipboard temp files and schedules
    /// background thumbnails for photos.
    fn stage_paths(
        &mut self,
        chat_id: i64,
        paths: Vec<PathBuf>,
        temp_paths: &[PathBuf],
        cx: &mut Context<Self>,
    ) {
        let cleanup_temps = |items: &[PathBuf]| {
            for p in items {
                let _ = std::fs::remove_file(p);
            }
        };
        if !self.chat_writable(chat_id) || matches!(self.compose, Some(Compose::Edit { .. })) {
            cleanup_temps(temp_paths);
            self.show_toast(
                if matches!(self.compose, Some(Compose::Edit { .. })) {
                    "Сначала завершите редактирование сообщения".into()
                } else {
                    "В этот чат нельзя прикреплять файлы".into()
                },
                cx,
            );
            return;
        }
        let temp_set: HashSet<&std::path::Path> = temp_paths.iter().map(PathBuf::as_path).collect();
        let mut known: HashSet<PathBuf> = self
            .staged
            .get(&chat_id)
            .into_iter()
            .flatten()
            .filter(|item| !item.temp)
            .map(|item| item.path.clone())
            .collect();
        let mut count = self.staged.get(&chat_id).map_or(0, Vec::len);
        let mut added: Vec<StagedFile> = Vec::new();
        let mut skipped_limit = 0usize;
        let mut skipped_big = 0usize;
        let mut skipped_invalid = 0usize;
        let mut skipped_dup = 0usize;

        for path in paths {
            let is_temp = temp_set.contains(path.as_path());
            if !is_temp && known.contains(&path) {
                skipped_dup += 1;
                continue;
            }
            let meta = std::fs::metadata(&path).ok();
            if meta.as_ref().is_none_or(|m| !m.is_file()) {
                skipped_invalid += 1;
                if is_temp {
                    let _ = std::fs::remove_file(&path);
                }
                continue;
            }
            let size = meta.map_or(0, |m| m.len());
            if size > attachments::MAX_UPLOAD_BYTES {
                skipped_big += 1;
                if is_temp {
                    let _ = std::fs::remove_file(&path);
                }
                continue;
            }
            if count >= attachments::MAX_STAGE_COUNT {
                skipped_limit += 1;
                if is_temp {
                    let _ = std::fs::remove_file(&path);
                }
                continue;
            }
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "file".into());
            let header = attachments::read_header(&path, 256);
            let photo = attachments::looks_like_photo(&name, &header);
            self.next_stage_id = self.next_stage_id.wrapping_add(1).max(1);
            let id = self.next_stage_id;
            if !is_temp {
                known.insert(path.clone());
            }
            added.push(StagedFile {
                id,
                path,
                name,
                size: i64::try_from(size).unwrap_or(i64::MAX),
                photo,
                temp: is_temp,
            });
            count += 1;
        }

        let new_photos = added.iter().filter(|f| f.photo).count();
        let new_files = added.len() - new_photos;
        let added_count = added.len();
        let thumb_jobs: Vec<(u64, PathBuf)> = added
            .iter()
            .filter(|f| f.photo)
            .map(|f| (f.id, f.path.clone()))
            .collect();
        if !added.is_empty() {
            self.staged.entry(chat_id).or_default().extend(added);
        }
        for (id, path) in thumb_jobs {
            self.load_stage_thumb(id, path, cx);
        }

        let mut parts: Vec<String> = Vec::new();
        if added_count > 0 {
            parts.push(format!(
                "Прикреплено: {}",
                attachments::describe_attachments(new_photos, new_files)
            ));
        } else if skipped_limit + skipped_big + skipped_invalid + skipped_dup > 0 {
            parts.push("Ничего не добавлено".into());
        }
        if skipped_limit > 0 {
            parts.push(format!(
                "не больше {} файлов за раз (пропущено {skipped_limit})",
                attachments::MAX_STAGE_COUNT
            ));
        }
        if skipped_big > 0 {
            parts.push(format!("файлов больше 2 ГБ не добавлено: {skipped_big}"));
        }
        if skipped_invalid > 0 {
            parts.push(format!(
                "пропущены папки или недоступные файлы: {skipped_invalid}"
            ));
        }
        if skipped_dup > 0 && added_count == 0 {
            parts.push("такие файлы уже прикреплены".into());
        }
        if !parts.is_empty() {
            self.show_toast(parts.join("; "), cx);
        }
        cx.notify();
    }

    /// Show a floating toast above the composer. It dismisses itself after a
    /// bounded delay (or by click on its close button) and never shifts the sidebar.
    fn show_toast(&mut self, text: String, cx: &mut Context<Self>) {
        if text.trim().is_empty() {
            return;
        }
        let kind = ToastKind::classify(&text);
        let duration = kind.duration();
        self.toast_gen = self.toast_gen.wrapping_add(1);
        let toast_gen_id = self.toast_gen;
        self.toast = Some(ToastNotice { text, kind });
        self.toast_open = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(duration).await;
            let _ = this.update(cx, |view, cx| {
                if view.toast_gen == toast_gen_id {
                    view.toast_open = false;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn dismiss_toast(&mut self, cx: &mut Context<Self>) {
        self.toast_gen = self.toast_gen.wrapping_add(1);
        self.toast_open = false;
        cx.notify();
    }

    fn load_stage_thumb(&mut self, id: u64, path: PathBuf, cx: &mut Context<Self>) {
        let task = cx
            .background_executor()
            .spawn(async move { attachments::make_thumb_png(&path, 128) });
        cx.spawn(async move |this, cx| {
            let Some(png) = task.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                this.staged_thumbs
                    .insert(id, Arc::new(Image::from_bytes(ImageFormat::Png, png)));
                cx.notify();
            });
        })
        .detach();
    }

    fn remove_staged(&mut self, chat_id: i64, id: u64, cx: &mut Context<Self>) {
        if let Some(items) = self.staged.get_mut(&chat_id)
            && let Some(pos) = items.iter().position(|item| item.id == id)
        {
            let item = items.remove(pos);
            if item.temp {
                let _ = std::fs::remove_file(&item.path);
            }
            self.staged_thumbs.remove(&id);
        }
        if self.staged.get(&chat_id).is_some_and(Vec::is_empty) {
            self.staged.remove(&chat_id);
        }
        cx.notify();
    }

    fn clear_staged(&mut self, chat_id: i64, cx: &mut Context<Self>) {
        if let Some(items) = self.staged.remove(&chat_id) {
            for item in items {
                if item.temp {
                    let _ = std::fs::remove_file(&item.path);
                }
                self.staged_thumbs.remove(&item.id);
            }
        }
        cx.notify();
    }

    /// Handle a `Paste` action before `InputState` inserts text. Returns `true`
    /// when clipboard media (images, file paths, or a pure `file://` URI list)
    /// was staged into the composer — then the caller stops propagation so raw
    /// paths never land in the text field.
    fn paste_into_composer(
        &mut self,
        item: Option<&ClipboardItem>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(chat_id) = (match self.screen {
            Screen::Main {
                selected: Some(id), ..
            } => Some(id),
            _ => None,
        }) else {
            return false;
        };
        let (images, mut paths) = item
            .map(attachments::clipboard_media_entries)
            .unwrap_or_default();
        if images.is_empty() && paths.is_empty() {
            // On X11, files copied in a file manager offer only `text/uri-list`,
            // which GPUI's clipboard reader skips; read it only when there is no
            // ordinary text on the clipboard so normal text paste never waits.
            let has_text = item.and_then(ClipboardItem::text).is_some();
            if !has_text {
                paths = attachments::read_x11_uri_list();
            }
            if paths.is_empty()
                && let Some(text) = item.and_then(ClipboardItem::text)
                && let Some(from_text) = attachments::text_file_uris(&text)
            {
                paths = from_text;
            }
            if paths.is_empty() {
                return false;
            }
        }
        if !self.chat_writable(chat_id) || matches!(self.compose, Some(Compose::Edit { .. })) {
            self.show_toast(
                if matches!(self.compose, Some(Compose::Edit { .. })) {
                    "Сначала завершите редактирование сообщения".into()
                } else {
                    "В этот чат нельзя прикреплять файлы".into()
                },
                cx,
            );
            return true;
        }
        let mut temp_paths = Vec::new();
        let mut failed_images = 0usize;
        for (format, bytes) in images {
            match attachments::clipboard_image_payload(format, &bytes)
                .ok_or(())
                .and_then(|(payload, ext)| {
                    attachments::write_clipboard_temp(&payload, ext)
                        .map(|path| (path, ext))
                        .map_err(|_| ())
                }) {
                Ok((path, _)) => {
                    temp_paths.push(path.clone());
                    paths.push(path);
                }
                Err(()) => failed_images += 1,
            }
        }
        self.stage_paths(chat_id, paths, &temp_paths, cx);
        if failed_images > 0 {
            self.show_toast(
                "Не удалось прочитать изображение из буфера обмена".into(),
                cx,
            );
        }
        self.focus_composer(window, cx);
        true
    }

    /// Animated card strip above the input bar with staged files and their remove buttons.
    fn staged_tray_view(
        &self,
        chat_id: i64,
        items: &[StagedFile],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let count = items.len();
        let header = h_flex()
            .w_full()
            .items_center()
            .justify_between()
            .px_1()
            .child(
                h_flex()
                    .items_center()
                    .gap_1p5()
                    .child(
                        Icon::new(Lucide::Paperclip)
                            .size(px(13.))
                            .text_color(palette::link(cx.theme().is_dark())),
                    )
                    .child(div().text_xs().font_semibold().child(format!(
                        "Вложения: {count} из {}",
                        attachments::MAX_STAGE_COUNT
                    ))),
            )
            .child(
                Button::new(("staged-clear", chat_id as u64))
                    .ghost()
                    .xsmall()
                    .label("Очистить")
                    .tooltip("Убрать все прикреплённые файлы")
                    .on_click(cx.listener(move |this, _, _, cx| this.clear_staged(chat_id, cx))),
            );

        let chips: Vec<AnyElement> = items
            .iter()
            .map(|item| {
                let enter = motion::enter((item.id, "staged-chip-in"), window, cx);
                let preview: AnyElement = if item.photo {
                    match self.staged_thumbs.get(&item.id) {
                        Some(thumb) => img(thumb.clone())
                            .size(px(46.))
                            .rounded(px(7.))
                            .object_fit(ObjectFit::Cover)
                            .into_any_element(),
                        None => div()
                            .size(px(46.))
                            .rounded(px(7.))
                            .bg(cx.theme().popover)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                Icon::new(Lucide::Image)
                                    .size(px(20.))
                                    .text_color(cx.theme().muted_foreground),
                            )
                            .into_any_element(),
                    }
                } else {
                    div()
                        .size(px(46.))
                        .rounded(px(7.))
                        .bg(cx.theme().popover)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            Icon::new(file_icon_for(&item.name))
                                .size(px(20.))
                                .text_color(cx.theme().muted_foreground),
                        )
                        .into_any_element()
                };
                let id = item.id;
                h_flex()
                    .id(("staged-chip", item.id))
                    .items_center()
                    .gap_2()
                    .p_1()
                    .pr_2()
                    .rounded(px(10.))
                    .bg(cx.theme().muted)
                    .border_1()
                    .border_color(cx.theme().border)
                    .opacity(enter)
                    .child(preview)
                    .child(
                        v_flex()
                            .max_w(px(165.))
                            .min_w_0()
                            .child(
                                div()
                                    .max_w(px(165.))
                                    .truncate()
                                    .text_xs()
                                    .font_medium()
                                    .child(item.name.clone()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(human_size(item.size)),
                            ),
                    )
                    .child(
                        Button::new(("staged-remove", id))
                            .ghost()
                            .xsmall()
                            .icon(Lucide::X)
                            .tooltip("Убрать вложение")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.remove_staged(chat_id, id, cx);
                            })),
                    )
                    .into_any_element()
            })
            .collect();

        v_flex()
            .w_full()
            .gap_2()
            .p_2()
            .rounded(px(14.))
            .bg(cx.theme().popover)
            .border_1()
            .border_color(cx.theme().border)
            .shadow_sm()
            .child(header)
            .child(div().flex().flex_wrap().gap_2().children(chips))
            .into_any_element()
    }

    /// Full-window drop target overlay while OS files are dragged over the client.
    fn file_drop_overlay(
        &self,
        chat_title: &str,
        progress: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let dark = cx.theme().is_dark();
        let accent = palette::link(dark);
        let paths = &self.file_drag_paths;
        let photos = paths
            .iter()
            .filter(|p| {
                p.file_name()
                    .map(|n| max_core::media::is_photo_name(&n.to_string_lossy()))
                    .unwrap_or(false)
            })
            .count();
        let files = paths.len().saturating_sub(photos);
        let (title, icon) = if photos > 0 && files == 0 {
            ("Отправить фото", Lucide::Images)
        } else {
            ("Отправить файлы", Lucide::Upload)
        };

        let mut mini: Vec<AnyElement> = paths
            .iter()
            .take(5)
            .enumerate()
            .map(|(i, path)| {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                h_flex()
                    .id(("drop-mini", i))
                    .items_center()
                    .gap_1p5()
                    .px_2p5()
                    .py_1()
                    .rounded(px(9.))
                    .bg(cx.theme().muted)
                    .child(
                        Icon::new(file_icon_for(&name))
                            .size(px(13.))
                            .text_color(accent),
                    )
                    .child(div().max_w(px(150.)).truncate().text_xs().child(name))
                    .into_any_element()
            })
            .collect();
        if paths.len() > 5 {
            mini.push(
                div()
                    .px_2p5()
                    .py_1()
                    .rounded(px(9.))
                    .bg(accent.opacity(0.14))
                    .text_xs()
                    .text_color(accent)
                    .child(format!("+{}", paths.len() - 5))
                    .into_any_element(),
            );
        }

        let card = v_flex()
            .w(px(480.))
            .max_w_full()
            .gap_3()
            .p_6()
            .items_center()
            .rounded(px(20.))
            .bg(cx.theme().popover)
            .border_1()
            .border_color(accent)
            .shadow_md()
            .child(
                div()
                    .size(px(68.))
                    .rounded_full()
                    .bg(accent.opacity(0.14))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(Icon::new(icon).size(px(32.)).text_color(accent)),
            )
            .child(
                div()
                    .text_lg()
                    .font_semibold()
                    .text_center()
                    .child(title),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .text_center()
                    .child(format!("в «{chat_title}»")),
            )
            .child(
                div()
                    .text_sm()
                    .font_medium()
                    .text_color(accent)
                    .text_center()
                    .child(attachments::describe_attachments(photos, files)),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_wrap()
                    .justify_center()
                    .gap_2()
                    .children(mini),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .text_center()
                    .child("Отпустите кнопку мыши: файлы прикрепятся к черновику, где их можно проверить и добавить подпись"),
            );

        div()
            .id("file-drop-overlay")
            .absolute()
            .inset_0()
            .bg(accent.opacity(if dark { 0.22 } else { 0.14 }))
            .flex()
            .items_center()
            .justify_center()
            .p_5()
            .opacity(progress)
            .child(card)
            .into_any_element()
    }

    fn toast_overlay(&self, progress: f32, cx: &mut Context<Self>) -> Option<AnyElement> {
        let note = self.toast.as_ref()?;
        let icon: AnyElement = match note.kind {
            ToastKind::Error => Icon::new(Lucide::CircleAlert)
                .size(px(16.))
                .text_color(cx.theme().danger)
                .into_any_element(),
            ToastKind::Progress => Spinner::new().xsmall().into_any_element(),
            ToastKind::Info => Icon::new(Lucide::Info)
                .size(px(16.))
                .text_color(cx.theme().muted_foreground)
                .into_any_element(),
        };
        let card = h_flex()
            .max_w(px(560.))
            .gap_2p5()
            .items_center()
            .px_3()
            .py(px(8.))
            .rounded(px(12.))
            .bg(cx.theme().popover)
            .border_1()
            .border_color(if note.kind == ToastKind::Error {
                cx.theme().danger.opacity(0.4)
            } else {
                cx.theme().border
            })
            .shadow_md()
            .occlude()
            .child(icon)
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().popover_foreground)
                    .child(note.text.clone()),
            )
            .child(
                Button::new("toast-dismiss")
                    .ghost()
                    .xsmall()
                    .icon(Lucide::X)
                    .tooltip("Скрыть уведомление")
                    .on_click(cx.listener(|this, _, _, cx| this.dismiss_toast(cx))),
            );
        Some(
            div()
                .absolute()
                .left_0()
                .right_0()
                .bottom(px(84.))
                .flex()
                .justify_center()
                .opacity(progress)
                .child(card)
                .into_any_element(),
        )
    }

    /// Compact connection banner above the transcript for `UiEvent::Status` while
    /// logged in. Cleared on `LoggedIn`; never touches the sidebar search row.
    fn connection_banner(&self, text: &str, cx: &mut Context<Self>) -> AnyElement {
        h_flex()
            .max_w(px(520.))
            .gap_2()
            .items_center()
            .px_3()
            .py(px(6.))
            .rounded_full()
            .bg(cx.theme().popover)
            .border_1()
            .border_color(cx.theme().warning.opacity(0.35))
            .shadow_md()
            .occlude()
            .child(
                div()
                    .size(px(7.))
                    .flex_shrink_0()
                    .rounded_full()
                    .bg(cx.theme().warning),
            )
            .child(
                div()
                    .text_xs()
                    .truncate()
                    .text_color(cx.theme().popover_foreground)
                    .child(text.to_string()),
            )
            .into_any_element()
    }

    fn note_file_drag(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        self.file_drag_seen = Some(std::time::Instant::now());
        let first = !self.file_drag_active;
        let changed = first || (!paths.is_empty() && self.file_drag_paths.as_slice() != paths);
        self.file_drag_active = true;
        if first {
            self.file_drag_gen = self.file_drag_gen.wrapping_add(1);
        }
        if changed {
            if !paths.is_empty() {
                self.file_drag_paths = paths.to_vec();
            }
            cx.notify();
        }
        if first {
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(200))
                        .await;
                    let mut stop = false;
                    let ok = this.update(cx, |this, cx| {
                        if !this.file_drag_active {
                            stop = true;
                            return;
                        }
                        let stale = this
                            .file_drag_seen
                            .map(|t| t.elapsed().as_millis() > 700)
                            .unwrap_or(true);
                        if stale {
                            this.file_drag_active = false;
                            stop = true;
                            cx.notify();
                        }
                    });
                    if ok.is_err() || stop {
                        break;
                    }
                }
            })
            .detach();
        }
    }

    fn pick_voice(&mut self, cx: &mut Context<Self>) {
        let Screen::Main {
            selected: Some(chat_id),
            ..
        } = self.screen
        else {
            return;
        };
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Голосовое сообщение".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = paths.await
                && let Some(path) = paths.into_iter().next()
            {
                let _ = this.update(cx, |view, cx| view.send_voice_file(chat_id, path, cx));
            }
        })
        .detach();
    }

    fn send_voice_file(&mut self, chat_id: i64, path: std::path::PathBuf, cx: &mut Context<Self>) {
        let cid = jiff::Timestamp::now().as_millisecond();
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("?")
            .to_ascii_lowercase();
        tracing::info!(target: "ui", chat = chat_id, bytes = size, ext = %ext, "send voice");
        let pending = MessageRow {
            id: 0,
            cid: Some(cid),
            out: true,
            sender: String::new(),
            time: cid,
            delivery: Delivery::Pending,
            attachments: vec![Attachment::Audio {
                audio_id: 0,
                token: None,
                duration: 0,
                url: None,
            }],
            ..MessageRow::default()
        };
        if self
            .commands
            .send(UiCommand::SendVoice { chat_id, path, cid })
            .is_ok()
        {
            self.message_added(chat_id, pending);
            cx.notify();
        }
    }

    fn apply_screen(&mut self, event: UiEvent) {
        let before = self.screen.kind();
        self.screen = match (
            event,
            std::mem::replace(&mut self.screen, Screen::Status(String::new())),
        ) {
            (
                UiEvent::Status(s),
                Screen::Main {
                    me,
                    chats,
                    selected,
                    ..
                },
            ) => Screen::Main {
                me,
                chats,
                selected,
                status: Some(s),
            },
            (UiEvent::Status(s), _) => Screen::Status(s),
            (UiEvent::Qr(link), _) => Screen::Qr(link),
            (UiEvent::AskPhone { error }, _) => Screen::Phone { error, sent: false },
            (
                UiEvent::AskCode {
                    phone,
                    length,
                    resend_after,
                    error,
                },
                _,
            ) => Screen::Code {
                phone,
                length,
                resend_after,
                error,
                sent: false,
            },
            (UiEvent::NeedPassword { email, error }, _) => Screen::Password {
                email,
                error,
                sent: false,
            },
            (UiEvent::LoggedIn { me, chats }, old) => {
                let selected = match old {
                    Screen::Main { selected, .. } => selected,
                    _ => None,
                };
                Screen::Main {
                    me,
                    chats,
                    selected,
                    status: None,
                }
            }
            (UiEvent::Error(e), _) => {
                tracing::error!(
                    target: "ui",
                    error = %crate::logging::redact(&e),
                    "fatal ui error"
                );
                Screen::Error(e)
            }
            (_, old) => old,
        };
        // A new kind of screen fades in; an update inside the same screen does not.
        if self.screen.kind() != before {
            self.screen_gen = self.screen_gen.wrapping_add(1);
        }
        tracing::debug!(target: "ui", screen = self.screen.kind(), "screen changed");
    }

    fn send(&mut self, command: UiCommand, cx: &mut Context<Self>) {
        if self.commands.send(command).is_ok() {
            match &mut self.screen {
                Screen::Phone { sent, .. }
                | Screen::Code { sent, .. }
                | Screen::Password { sent, .. } => *sent = true,
                _ => {}
            }
            cx.notify();
        }
    }

    /// Search over chats, channels and messages: local matches at once, server
    /// results for the query once they arrive.
    fn search_results(&self, cx: &mut Context<Self>) -> AnyElement {
        let raw = self.search.read(cx).value().trim().to_string();
        let query = folded_query(&raw);
        let muted = cx.theme().muted_foreground;
        let fg = cx.theme().foreground;
        let primary = cx.theme().primary;
        let hover = cx.theme().secondary_hover;
        let mark_bg = primary.opacity(0.22);
        if query.is_empty() {
            return v_flex()
                .p_4()
                .text_sm()
                .text_color(muted)
                .child("Введите имя чата, канала или текст сообщения.")
                .into_any_element();
        }
        let Screen::Main { chats, .. } = &self.screen else {
            return div().into_any_element();
        };
        let mut list = v_flex()
            .id("search-results")
            .p_2()
            .gap_1()
            .overflow_y_scroll();

        // Chats and channels whose title or last-message preview matches.
        let mut chat_rows: Vec<AnyElement> = Vec::new();
        for chat in chats {
            if chat_rows.len() >= 20 {
                break;
            }
            if !contains_folded(&chat.title, &query) && !contains_folded(&chat.preview, &query) {
                continue;
            }
            let id = chat.id;
            let title = chat.title.clone();
            let preview = if chat.preview.is_empty() {
                String::new()
            } else if chat.preview_sender.is_empty() {
                chat.preview.clone()
            } else {
                format!("{}: {}", chat.preview_sender, chat.preview)
            };
            let avatar = self.avatar(&chat.title, chat.avatar.as_ref(), 40., cx);
            chat_rows.push(
                h_flex()
                    .id(("search-chat", id as u64))
                    .w_full()
                    .gap_3()
                    .px_2()
                    .py_2()
                    .items_center()
                    .rounded(px(10.))
                    .cursor_pointer()
                    .hover(move |this| this.bg(hover))
                    .on_click(cx.listener(move |this, _, _, cx| this.open_search_chat(id, cx)))
                    .child(avatar)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(div().text_sm().font_semibold().truncate().child(title))
                            .when(!preview.is_empty(), |this| {
                                this.child(
                                    div().text_xs().text_color(muted).truncate().child(preview),
                                )
                            }),
                    )
                    .into_any_element(),
            );
        }
        let had_chats = !chat_rows.is_empty();
        if had_chats {
            list = list
                .child(Self::search_section("Чаты и каналы", muted))
                .children(chat_rows);
        }

        // Messages in the loaded history, merged with the server's answer for this query.
        let mut messages: Vec<FoundMessage> = Vec::new();
        for chat in chats {
            if messages.len() >= 30 {
                break;
            }
            let Some(history) = self.histories.get(&chat.id) else {
                continue;
            };
            for message in history.messages.iter().rev() {
                if messages.len() >= 30 {
                    break;
                }
                let hay = message_haystack(message);
                if !contains_folded(&hay, &query) && !contains_folded(&message.sender, &query) {
                    continue;
                }
                messages.push(FoundMessage {
                    chat_id: chat.id,
                    chat_title: chat.title.clone(),
                    chat_avatar: chat.avatar.clone(),
                    message: message.clone(),
                });
            }
        }
        if let Some((found_query, found)) = &self.server_search
            && found_query == &raw
        {
            let mut merged: Vec<FoundMessage> = Vec::new();
            let mut seen: HashSet<(i64, i64)> = HashSet::new();
            for hit in found {
                let key = (hit.chat_id, hit.message.id);
                if hit.message.id != 0 && !seen.insert(key) {
                    continue;
                }
                let chat = chats.iter().find(|c| c.id == hit.chat_id);
                let title = if !hit.chat_title.is_empty() {
                    hit.chat_title.clone()
                } else {
                    chat.map(|c| c.title.clone())
                        .unwrap_or_else(|| format!("Чат {}", hit.chat_id))
                };
                merged.push(FoundMessage {
                    chat_id: hit.chat_id,
                    chat_title: title,
                    chat_avatar: chat.and_then(|c| c.avatar.clone()),
                    message: hit.message.clone(),
                });
            }
            for local in messages {
                let key = (local.chat_id, local.message.id);
                if local.message.id != 0 && !seen.insert(key) {
                    continue;
                }
                merged.push(local);
            }
            messages = merged;
        }
        let mut message_rows: Vec<AnyElement> = Vec::new();
        for found in &messages {
            let chat_id = found.chat_id;
            let message_id = found.message.id;
            let time = found.message.time;
            let who = if found.message.out {
                "Вы".to_string()
            } else {
                found.message.sender.clone()
            };
            let hay = if found.message.text.trim().is_empty() {
                found.message.preview()
            } else {
                found.message.text.clone()
            };
            let snippet = search_snippet(&hay, &raw, 120);
            let highlighted = highlighted_text(&snippet, &raw, mark_bg, fg);
            let avatar = self.avatar(&found.chat_title, found.chat_avatar.as_ref(), 40., cx);
            let key = message_rows.len() as u64;
            message_rows.push(
                h_flex()
                    .id(("search-message", key))
                    .w_full()
                    .gap_3()
                    .px_2()
                    .py_2()
                    .items_start()
                    .rounded(px(10.))
                    .cursor_pointer()
                    .hover(move |this| this.bg(hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_search_message(chat_id, message_id, cx)
                    }))
                    .child(avatar)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                h_flex()
                                    .w_full()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_sm()
                                            .font_semibold()
                                            .truncate()
                                            .child(found.chat_title.clone()),
                                    )
                                    .when(!who.is_empty(), |this| {
                                        this.child(
                                            div()
                                                .flex_shrink_0()
                                                .text_xs()
                                                .text_color(primary)
                                                .child(who),
                                        )
                                    })
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_xs()
                                            .text_color(muted)
                                            .child(hit_time(time)),
                                    ),
                            )
                            .child(div().text_sm().text_color(fg).child(highlighted)),
                    )
                    .into_any_element(),
            );
        }
        if !message_rows.is_empty() {
            list = list
                .child(Self::search_section("Сообщения", muted))
                .children(message_rows);
        }
        if self.server_search_loading || self.public_search_loading {
            list = list.child(
                div()
                    .px_2()
                    .py_2()
                    .text_xs()
                    .text_color(muted)
                    .child("Ищем…"),
            );
        } else if messages.is_empty()
            && !had_chats
            && self
                .server_search
                .as_ref()
                .is_some_and(|(found_query, _)| found_query == &raw)
        {
            list = list.child(
                div()
                    .px_2()
                    .py_2()
                    .text_sm()
                    .text_color(muted)
                    .child("Сообщений не найдено."),
            );
        }

        // Public chats, channels and people from SEARCH_PUBLIC.
        if let Some((found_query, found)) = &self.public_search
            && found_query == &raw
            && !found.is_empty()
        {
            list = list.child(Self::search_section("Каналы и люди", muted));
            for (ix, hit) in found.iter().enumerate() {
                let link = hit.link.clone();
                let contact_id = hit.contact_id;
                let avatar = self.avatar(&hit.title, hit.avatar.as_ref(), 40., cx);
                let title = hit.title.clone();
                let subtitle = hit.subtitle.clone();
                list = list.child(
                    h_flex()
                        .id(("search-public-hit", ix as u64))
                        .w_full()
                        .gap_3()
                        .px_2()
                        .py_2()
                        .items_center()
                        .rounded(px(10.))
                        .cursor_pointer()
                        .hover(move |this| this.bg(hover))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_public_hit(link.clone(), contact_id, cx)
                        }))
                        .child(avatar)
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_0p5()
                                .child(div().text_sm().font_semibold().truncate().child(title))
                                .child(
                                    div().text_xs().text_color(muted).truncate().child(subtitle),
                                ),
                        ),
                );
            }
        }
        list.into_any_element()
    }

    /// A small muted heading between groups of search results.
    fn search_section(title: &str, muted: Hsla) -> AnyElement {
        div()
            .px_2()
            .pt_2()
            .pb_1()
            .text_xs()
            .font_medium()
            .text_color(muted)
            .child(title.to_string())
            .into_any_element()
    }

    /// The sidebar search text changed: local results update at once, server
    /// queries (messages across chats and public search) wait for a pause.
    fn search_changed(&mut self, cx: &mut Context<Self>) {
        let raw = self.search.read(cx).value().trim().to_string();
        self.search_gen = self.search_gen.wrapping_add(1);
        let generation = self.search_gen;
        self.server_search_loading = false;
        self.public_search_loading = false;
        if raw.is_empty() {
            cx.notify();
            return;
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(350))
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.search_gen != generation {
                    return;
                }
                let now = view.search.read(cx).value().trim().to_string();
                if now != raw {
                    return;
                }
                view.search_server(raw.clone(), cx);
                view.search_public(raw, cx);
            });
        })
        .detach();
        cx.notify();
    }

    /// Run both server searches for the current sidebar query right away (Enter).
    fn search_now(&mut self, cx: &mut Context<Self>) {
        self.search_gen = self.search_gen.wrapping_add(1);
        let raw = self.search.read(cx).value().trim().to_string();
        if raw.is_empty() {
            return;
        }
        self.search_open = true;
        self.search_server(raw.clone(), cx);
        self.search_public(raw, cx);
    }

    fn open_search_chat(&mut self, chat_id: i64, cx: &mut Context<Self>) {
        self.search_open = false;
        self.open_chat(chat_id, cx);
        cx.notify();
    }

    fn open_search_message(&mut self, chat_id: i64, message_id: i64, cx: &mut Context<Self>) {
        self.search_open = false;
        self.open_chat(chat_id, cx);
        self.flash_message(chat_id, message_id, cx);
        if let Some(history) = self.histories.get(&chat_id)
            && let Some(ix) = history.messages.iter().position(|m| m.id == message_id)
        {
            self.history_list.scroll_to_reveal_item(ix);
        }
        cx.notify();
    }

    /// Hide the pinned bar for this client only: no unpin request is sent, so
    /// closing a pin in someone else's channel never fails or notifies anyone.
    fn dismiss_pinned(&mut self, chat_id: i64, message_id: i64, cx: &mut Context<Self>) {
        tracing::debug!(target: "ui", chat = chat_id, message = message_id, "dismiss pinned bar locally");
        self.dismissed_pins.insert(chat_id, message_id);
        cx.notify();
    }

    /// Jump to the pinned message: scroll straight to it when already loaded,
    /// otherwise fetch a window around its time without extra toast noise.
    fn open_pinned_message(
        &mut self,
        chat_id: i64,
        time: i64,
        message_id: i64,
        cx: &mut Context<Self>,
    ) {
        self.search_open = false;
        let loaded = self
            .histories
            .get(&chat_id)
            .is_some_and(|h| h.messages.iter().any(|m| m.id == message_id));
        tracing::debug!(target: "ui", chat = chat_id, message = message_id, loaded, "open pinned message");
        let loaded_ix = self
            .histories
            .get(&chat_id)
            .and_then(|h| h.messages.iter().position(|m| m.id == message_id));
        if let Some(ix) = loaded_ix {
            self.open_chat(chat_id, cx);
            self.initial_chat_position = None;
            self.history_list.set_follow_mode(FollowMode::Normal);
            self.history_list.scroll_to(ListOffset {
                item_ix: ix,
                offset_in_item: px(0.),
            });
            self.cancel_pending_read();
            self.invalidate_read_check();
            self.flash_message(chat_id, message_id, cx);
        } else if time > 0 {
            self.pending_jump_message = Some((chat_id, message_id));
            self.flash_message(chat_id, message_id, cx);
            let _ = self
                .commands
                .send(UiCommand::JumpToMessage { chat_id, time });
        } else {
            self.open_search_message(chat_id, message_id, cx);
        }
        cx.notify();
    }

    /// Ask the server for messages matching `query` in every chat.
    fn search_server(&mut self, query: String, cx: &mut Context<Self>) {
        if self
            .commands
            .send(UiCommand::SearchServer { query })
            .is_ok()
        {
            self.server_search_loading = true;
            cx.notify();
        }
    }

    /// Ask the server for public chats and people matching `query`.
    fn search_public(&mut self, query: String, cx: &mut Context<Self>) {
        if self
            .commands
            .send(UiCommand::SearchPublic { query })
            .is_ok()
        {
            self.public_search_loading = true;
            cx.notify();
        }
    }

    /// Join a found chat or add a found person.
    fn open_public_hit(
        &mut self,
        link: Option<String>,
        contact_id: Option<i64>,
        cx: &mut Context<Self>,
    ) {
        if let Some(link) = link {
            self.search_open = false;
            if self.commands.send(UiCommand::JoinChat { link }).is_ok()
                && matches!(self.screen, Screen::Main { .. })
            {
                self.show_toast("Вступаем…".into(), cx);
            }
        } else if let Some(contact_id) = contact_id
            && self
                .commands
                .send(UiCommand::AddContact { contact_id })
                .is_ok()
            && matches!(self.screen, Screen::Main { .. })
        {
            self.show_toast("Добавляем контакт…".into(), cx);
        }
        cx.notify();
    }

    /// Tint a message row for a moment after jumping to it.
    fn flash_message(&mut self, chat_id: i64, message_id: i64, cx: &mut Context<Self>) {
        if message_id == 0 {
            return;
        }
        self.highlight_message = Some((chat_id, message_id));
        self.highlight_gen = self.highlight_gen.wrapping_add(1);
        let generation = self.highlight_gen;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(2600))
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.highlight_gen == generation {
                    view.highlight_message = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Drop in-chat search hits and make answers still on their way obsolete.
    fn reset_chat_search(&mut self) {
        self.chat_search_gen = self.chat_search_gen.wrapping_add(1);
        self.chat_search_query.clear();
        self.chat_search_hits.clear();
        self.chat_search_index = None;
        self.chat_search_total = None;
        self.chat_search_marker = None;
        self.chat_search_loading = false;
        self.chat_search_more = false;
        self.chat_search_error = None;
    }

    /// Open the search bar of the chat and put the caret in it.
    fn open_chat_search(
        &mut self,
        chat_id: i64,
        placeholder: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.chat_search_open && self.chat_search_chat == Some(chat_id) {
            let handle = self.chat_search.read(cx).focus_handle(cx);
            handle.focus(window, cx);
            return;
        }
        self.chat_search_open = true;
        self.chat_search_chat = Some(chat_id);
        self.reset_chat_search();
        self.chat_search.update(cx, |input, cx| {
            input.set_placeholder(placeholder, window, cx);
            input.set_value("", window, cx);
        });
        let handle = self.chat_search.read(cx).focus_handle(cx);
        handle.focus(window, cx);
        cx.notify();
    }

    /// Close the in-chat search bar and return focus to the composer.
    fn close_chat_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.chat_search_open {
            return;
        }
        self.chat_search_open = false;
        self.chat_search_chat = None;
        self.reset_chat_search();
        self.chat_search
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.focus_composer(window, cx);
        cx.notify();
    }

    /// The in-chat query changed: local matches appear at once, the server is
    /// asked once typing pauses.
    fn chat_search_changed(&mut self, cx: &mut Context<Self>) {
        let raw = self.chat_search.read(cx).value().trim().to_string();
        let chat_id = self.chat_search_chat;
        self.reset_chat_search();
        let generation = self.chat_search_gen;
        self.chat_search_query = raw.clone();
        if raw.is_empty() {
            cx.notify();
            return;
        }
        let Some(chat_id) = chat_id else {
            return;
        };
        self.chat_search_hits = self.chat_search_local(chat_id, &raw);
        self.chat_search_loading = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(300))
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.chat_search_gen != generation
                    || view.chat_search_chat != Some(chat_id)
                    || view.chat_search_query != raw
                {
                    return;
                }
                view.chat_search_request(chat_id, raw, None, false, generation, cx);
            });
        })
        .detach();
    }

    /// Ask the server for the current in-chat query right away (Enter before the
    /// debounce fired).
    fn chat_search_now(&mut self, cx: &mut Context<Self>) {
        let Some(chat_id) = self.chat_search_chat else {
            return;
        };
        if self.chat_search_query.is_empty() {
            return;
        }
        self.chat_search_gen = self.chat_search_gen.wrapping_add(1);
        let generation = self.chat_search_gen;
        self.chat_search_loading = true;
        self.chat_search_more = false;
        self.chat_search_marker = None;
        self.chat_search_error = None;
        let query = self.chat_search_query.clone();
        self.chat_search_request(chat_id, query, None, false, generation, cx);
    }

    /// Send one in-chat search request: a fresh page or the next one after `marker`.
    fn chat_search_request(
        &mut self,
        chat_id: i64,
        query: String,
        marker: Option<i64>,
        append: bool,
        request: u64,
        cx: &mut Context<Self>,
    ) {
        if self
            .commands
            .send(UiCommand::SearchInChat {
                chat_id,
                query,
                marker,
                request,
                append,
            })
            .is_ok()
        {
            if append {
                self.chat_search_more = true;
            } else {
                self.chat_search_loading = true;
            }
            cx.notify();
        } else {
            if append {
                self.chat_search_more = false;
            } else {
                self.chat_search_loading = false;
            }
            self.chat_search_error = Some("Поиск недоступен: соединение закрыто.".into());
            cx.notify();
        }
    }

    /// The next page of the in-chat server search.
    fn chat_search_next_page(&mut self, cx: &mut Context<Self>) {
        let (Some(chat_id), Some(marker)) = (self.chat_search_chat, self.chat_search_marker) else {
            return;
        };
        if self.chat_search_more || self.chat_search_loading || self.chat_search_query.is_empty() {
            return;
        }
        let generation = self.chat_search_gen;
        let query = self.chat_search_query.clone();
        self.chat_search_request(chat_id, query, Some(marker), true, generation, cx);
    }

    /// Messages in the loaded history of the chat that match the query, newest first.
    fn chat_search_local(&self, chat_id: i64, query: &str) -> Vec<ChatSearchHit> {
        let needle = folded_query(query);
        if needle.is_empty() {
            return Vec::new();
        }
        let Some(history) = self.histories.get(&chat_id) else {
            return Vec::new();
        };
        history
            .messages
            .iter()
            .rev()
            .filter(|m| {
                contains_folded(&message_haystack(m), &needle)
                    || contains_folded(&m.sender, &needle)
            })
            .take(40)
            .map(|m| ChatSearchHit {
                message: m.clone(),
                server: false,
            })
            .collect()
    }

    /// Step to the next (+1, older) or previous (-1, newer) hit and jump to it.
    fn chat_search_step(&mut self, step: isize, cx: &mut Context<Self>) {
        let count = self.chat_search_hits.len();
        if count == 0 {
            if self.chat_search_loading && !self.chat_search_query.is_empty() {
                // The debounce has not fired yet; ask right away instead of waiting.
                self.chat_search_now(cx);
            }
            return;
        }
        let next = match self.chat_search_index {
            Some(ix) => (ix as isize + step).rem_euclid(count as isize) as usize,
            None if step >= 0 => 0,
            None => count - 1,
        };
        self.chat_search_pick(next, cx);
    }

    /// Pick a hit: tint its row in the transcript and scroll or load to it.
    fn chat_search_pick(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(hit) = self.chat_search_hits.get(ix).cloned() else {
            return;
        };
        let Some(chat_id) = self.chat_search_chat else {
            return;
        };
        self.chat_search_index = Some(ix);
        let message_id = hit.message.id;
        self.flash_message(chat_id, message_id, cx);
        let loaded = self
            .histories
            .get(&chat_id)
            .and_then(|h| h.messages.iter().position(|m| m.id == message_id));
        if let Some(row) = loaded {
            self.history_list.scroll_to_reveal_item(row);
        } else if hit.message.time > 0
            && {
                self.pending_jump_message = Some((chat_id, message_id));
                self.commands
                    .send(UiCommand::JumpToMessage {
                        chat_id,
                        time: hit.message.time,
                    })
                    .is_ok()
            }
            && matches!(self.screen, Screen::Main { .. })
        {
            self.show_toast("Открывается…".into(), cx);
        }
        cx.notify();
    }

    /// Put a server answer into the in-chat search list: the first page replaces
    /// the list (keeping local-only hits), next pages append unseen messages.
    fn chat_search_apply(
        &mut self,
        append: bool,
        hits: Vec<SearchHitRow>,
        marker: Option<i64>,
        total: Option<i32>,
        error: Option<String>,
    ) {
        if append {
            self.chat_search_more = false;
            if let Some(error) = error {
                self.chat_search_error = Some(error);
                return;
            }
            self.chat_search_error = None;
            for hit in hits {
                let id = hit.message.id;
                if id != 0 && self.chat_search_hits.iter().any(|h| h.message.id == id) {
                    continue;
                }
                self.chat_search_hits.push(ChatSearchHit {
                    message: hit.message,
                    server: true,
                });
            }
            self.chat_search_marker = marker;
            let shown = i32::try_from(self.chat_search_hits.len()).unwrap_or(i32::MAX);
            if let Some(total) = total {
                self.chat_search_total = Some(total.max(shown));
            }
            return;
        }
        self.chat_search_loading = false;
        if let Some(error) = error {
            self.chat_search_error = Some(error);
            return;
        }
        self.chat_search_error = None;
        let selected_id = self
            .chat_search_index
            .and_then(|ix| self.chat_search_hits.get(ix))
            .map(|h| h.message.id)
            .filter(|id| *id != 0);
        let mut merged: Vec<ChatSearchHit> = Vec::new();
        let mut seen: HashSet<i64> = HashSet::new();
        for hit in hits {
            let id = hit.message.id;
            if id != 0 && !seen.insert(id) {
                continue;
            }
            merged.push(ChatSearchHit {
                message: hit.message,
                server: true,
            });
        }
        let local: Vec<ChatSearchHit> = self
            .chat_search_hits
            .iter()
            .filter(|h| !h.server)
            .cloned()
            .collect();
        for hit in local {
            let id = hit.message.id;
            if id != 0 && !seen.insert(id) {
                continue;
            }
            merged.push(hit);
        }
        let shown = i32::try_from(merged.len()).unwrap_or(i32::MAX);
        self.chat_search_total = total.map(|t| t.max(shown));
        self.chat_search_marker = marker;
        self.chat_search_index =
            selected_id.and_then(|id| merged.iter().position(|h| h.message.id == id));
        self.chat_search_hits = merged;
    }

    fn set_folder(&mut self, folder: Option<String>, cx: &mut Context<Self>) {
        self.folder = folder;
        self.chats_list.reset(0);
        cx.notify();
    }

    /// Put the chat list in the order the all-chats folder's `favorites` gives: first pinned
    /// chat at the top, the rest newest first. The folder list is authoritative over the
    /// older per-chat `favIndex`; when favorites are unknown the existing pins stay.
    fn apply_pinned_from_folders(&mut self) {
        let Some(pinned) = max_core::folders::pinned_ids(&self.folders) else {
            return;
        };
        self.pinned_ids = pinned.clone();
        let Screen::Main { chats, .. } = &mut self.screen else {
            return;
        };
        apply_pinned_order(chats, &pinned);
    }

    fn folder_tabs(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let all = self.folder.is_none();
        let mut row = h_flex()
            .id("folder-tabs")
            .w_full()
            .gap_1()
            .px_2()
            .py_1()
            .overflow_x_scroll()
            .child(
                Button::new("folder-all")
                    .small()
                    .when(all, |this| this.primary())
                    .when(!all, |this| this.ghost())
                    .label("Все")
                    .on_click(cx.listener(|this, _, _, cx| this.set_folder(None, cx))),
            );
        for folder in &self.folders {
            if max_core::folders::is_all_chats(folder) {
                continue;
            }
            let active = self.folder.as_deref() == Some(folder.id.as_str());
            let id = folder.id.clone();
            let title = folder.title.clone();
            row = row.child(
                Button::new(id.clone())
                    .small()
                    .when(active, |this| this.primary())
                    .when(!active, |this| this.ghost())
                    .label(title)
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.set_folder(Some(id.clone()), cx)),
                    ),
            );
        }
        row
    }

    /// Save the composer's current text as the draft of the selected chat.
    fn stash_composer_draft(&mut self, cx: &mut Context<Self>) {
        let chat_id = match &self.screen {
            Screen::Main {
                selected: Some(id), ..
            } => *id,
            _ => return,
        };
        let text = self.composer.read(cx).value().to_string();
        if text.is_empty() {
            self.composer_drafts.remove(&chat_id);
        } else {
            self.composer_drafts.insert(chat_id, text);
        }
    }

    /// Stash the outgoing chat's draft and queue the target chat's draft for restore.
    fn queue_draft_switch(&mut self, to_chat: i64, cx: &mut Context<Self>) {
        self.stash_composer_draft(cx);
        self.pending_composer_set = Some(
            self.composer_drafts
                .get(&to_chat)
                .cloned()
                .unwrap_or_default(),
        );
        self.animoji_picks.clear();
    }

    fn open_chat(&mut self, chat_id: i64, cx: &mut Context<Self>) {
        tracing::debug!(target: "ui", chat = chat_id, "open chat");
        let current = match &self.screen {
            Screen::Main { selected, .. } => *selected,
            _ => None,
        };
        let needs_position = current != Some(chat_id) || self.history_for != Some(chat_id);
        if needs_position {
            let unread = match &self.screen {
                Screen::Main { chats, .. } => chats
                    .iter()
                    .find(|c| c.id == chat_id)
                    .map(|c| c.unread)
                    .unwrap_or(0),
                _ => 0,
            };
            self.initial_chat_position = Some(InitialChatPosition { chat_id, unread });
        }
        if current != Some(chat_id) {
            self.queue_draft_switch(chat_id, cx);
            self.compose = None;
            self.emoji_open = false;
            self.picker_stickers = false;
            self.info_menu_open = false;
            if self.chat_search_open && self.chat_search_chat != Some(chat_id) {
                self.chat_search_open = false;
                self.chat_search_chat = None;
                self.reset_chat_search();
            }
            self.highlight_message = None;
        }
        if self.members_chat != Some(chat_id) {
            self.members.clear();
            self.members_chat = None;
            self.invite_links.clear();
            self.invite_links_chat = None;
            self.invite_links_loading = false;
        }
        let Screen::Main {
            chats, selected, ..
        } = &mut self.screen
        else {
            return;
        };
        if current != Some(chat_id) && self.read_paused_for == Some(chat_id) {
            self.read_paused_for = None;
        }
        *selected = Some(chat_id);
        self.section = Section::Chats;
        // Unread count stays until bubbles are actually shown and marked read;
        // server answers to MarkRead / mark pushes update it progressively.
        let kind = chats.iter().find(|c| c.id == chat_id).map(|c| c.kind);
        if self.page == ChatPage::Info
            && matches!(kind, Some(ChatKind::Group | ChatKind::Channel))
            && self.members_chat != Some(chat_id)
        {
            let _ = self.commands.send(UiCommand::LoadMembers { chat_id });
        }
        if self.page == ChatPage::Info
            && matches!(kind, Some(ChatKind::Group | ChatKind::Channel))
            && self.invite_links_chat != Some(chat_id)
        {
            self.load_invite_links(chat_id, kind == Some(ChatKind::Channel));
        }
        let h = self.histories.entry(chat_id).or_default();
        if h.messages.is_empty() && !h.loading {
            h.loading = true;
            h.error = None;
            let _ = self.commands.send(UiCommand::OpenChat(chat_id));
        }
        let count = self
            .histories
            .get(&chat_id)
            .map(|h| h.messages.len())
            .unwrap_or(0);
        if self.history_for != Some(chat_id) {
            self.retry_failed_images(chat_id);
            self.history_list.reset(count);
            self.history_for = Some(chat_id);
            self.cancel_pending_read();
        }
        // Stop tail-following right away while an initial first-unread position is pending.
        if self.initial_chat_position.is_some() {
            self.history_list.set_follow_mode(FollowMode::Normal);
        }
        self.try_apply_initial_position(chat_id);
        self.invalidate_read_check();
        cx.notify();
    }

    /// Whether we may post in `chat_id`: channel subscribers only read.
    fn chat_writable(&self, chat_id: i64) -> bool {
        let Screen::Main { chats, .. } = &self.screen else {
            return false;
        };
        chats
            .iter()
            .find(|c| c.id == chat_id)
            .is_some_and(|c| c.kind != ChatKind::Channel || c.can_write)
    }

    /// Show the newest loaded message as the chat's preview (after an edit or a delete).
    fn refresh_preview(&mut self, chat_id: i64) {
        let Some((preview, preview_thumb, pkind, pdur, sender, out)) = self
            .histories
            .get(&chat_id)
            .and_then(|h| h.messages.last())
            .map(|m| {
                (
                    m.preview(),
                    m.preview_thumb(),
                    m.preview_kind(),
                    m.preview_dur(),
                    m.sender.clone(),
                    m.out,
                )
            })
        else {
            return;
        };
        if let Screen::Main { chats, .. } = &mut self.screen
            && let Some(row) = chats.iter_mut().find(|c| c.id == chat_id)
        {
            row.preview = preview;
            row.preview_thumb = preview_thumb;
            row.preview_kind = pkind;
            row.preview_dur = pdur;
            if row.kind == ChatKind::Group {
                let title = row.title.clone();
                row.preview_sender = if out {
                    "Вы".to_string()
                } else if !sender.is_empty() && sender != title {
                    sender
                } else {
                    String::new()
                };
            } else {
                row.preview_sender.clear();
            }
        }
    }

    /// Tell the open chat we are typing, at most once per [`TYPING_EVERY`].
    fn composer_changed(&mut self, cx: &mut Context<Self>) {
        cx.notify();
        let Screen::Main {
            selected: Some(chat_id),
            ..
        } = self.screen
        else {
            return;
        };
        let text = self.composer.read(cx).value().to_string();
        if text.is_empty() {
            self.composer_drafts.remove(&chat_id);
        } else {
            self.composer_drafts.insert(chat_id, text.clone());
        }
        if self.suppress_next_typing {
            self.suppress_next_typing = false;
            return;
        }
        if !self.chat_writable(chat_id) {
            return;
        }
        self.animoji_picks = max_core::assets::claim_animoji(&text, &self.animoji_picks);
        if text.trim().is_empty() {
            return;
        }
        let now = std::time::Instant::now();
        let recent = self
            .typing_sent
            .is_some_and(|(id, at)| id == chat_id && now.duration_since(at) < TYPING_EVERY);
        if !self.ui.ghost && !recent && self.commands.send(UiCommand::Typing { chat_id }).is_ok() {
            self.typing_sent = Some((chat_id, now));
        }
    }

    /// "печатает…" for a chat, with the name in group chats.
    fn typing_label(&self, chat: &ChatRow) -> Option<String> {
        let (who, _) = self.typing.get(&chat.id)?;
        Some(if who.is_empty() || *who == chat.title {
            "печатает…".to_string()
        } else {
            format!("{who} печатает…")
        })
    }

    /// Open the account panel and ask for the sessions.
    fn open_account(&mut self, cx: &mut Context<Self>) {
        if self.commands.send(UiCommand::LoadSessions).is_ok() {
            self.account = Some(AccountPanel::default());
            cx.notify();
        }
    }

    /// Switch the rail section; the devices page loads the sessions when shown.
    fn switch_section(&mut self, section: Section, window: &mut Window, cx: &mut Context<Self>) {
        self.section = section;
        if section == Section::Settings {
            self.open_settings_page(self.settings_page, window, cx);
            return;
        }
        cx.notify();
    }

    fn open_settings_page(
        &mut self,
        page: SettingsPage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.settings_page = page;
        self.profile_note = None;
        self.profile_note_error = false;
        self.profile_logout_confirm = false;
        self.cache_clear_confirm = false;
        match page {
            SettingsPage::Profile => {
                self.sync_profile_inputs(window, cx);
                self.request_self_presence(cx);
            }
            SettingsPage::Devices => self.open_account(cx),
            SettingsPage::Data => {
                let _ = self.commands.send(UiCommand::CacheStats);
            }
            SettingsPage::Security => {
                let _ = self.commands.send(UiCommand::LoadSecuritySettings);
            }
            _ => {}
        }
        cx.notify();
    }

    /// Ask the backend for our own `CONTACT_PRESENCE` snapshot. Automatic calls
    /// on opening the profile page share a 3-second cooldown; `self_presence_loading`
    /// prevents overlapping requests.
    fn request_self_presence(&mut self, cx: &mut Context<Self>) {
        let Some(profile) = self.own_profile.as_ref() else {
            return;
        };
        let user_id = profile.id;
        if user_id == 0 || self.self_presence_loading {
            return;
        }
        if let Some(at) = self.self_presence_requested_at
            && at.elapsed() < std::time::Duration::from_secs(3)
        {
            return;
        }
        if self
            .commands
            .send(UiCommand::CheckSelfPresence { user_id })
            .is_ok()
        {
            self.self_presence_loading = true;
            self.self_presence_requested_at = Some(std::time::Instant::now());
            cx.notify();
        }
    }

    /// Copy the stored profile into the editor fields.
    fn sync_profile_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(profile) = self.own_profile.clone() else {
            return;
        };
        self.profile_first.update(cx, |state, cx| {
            state.set_value(profile.first_name, window, cx);
        });
        self.profile_last.update(cx, |state, cx| {
            state.set_value(profile.last_name, window, cx);
        });
        self.profile_bio.update(cx, |state, cx| {
            state.set_value(profile.description, window, cx);
        });
    }

    /// Validate and send the profile editor values.
    fn save_profile(&mut self, cx: &mut Context<Self>) {
        if self.profile_saving {
            return;
        }
        let first = self.profile_first.read(cx).value().trim().to_string();
        let last = self.profile_last.read(cx).value().trim().to_string();
        let bio = self.profile_bio.read(cx).value().trim().to_string();
        if first.is_empty() && last.is_empty() {
            self.profile_note = Some("Укажите имя или фамилию".into());
            self.profile_note_error = true;
            cx.notify();
            return;
        }
        if first.chars().count() > 59 || last.chars().count() > 59 || bio.chars().count() > 400 {
            self.profile_note = Some("Слишком длинное имя или описание".into());
            self.profile_note_error = true;
            cx.notify();
            return;
        }
        self.profile_note = None;
        self.profile_saving = true;
        if self
            .commands
            .send(UiCommand::SaveProfile {
                first_name: first,
                last_name: last,
                description: bio,
            })
            .is_err()
        {
            self.profile_saving = false;
            self.profile_note = Some("Клиент не запущен".into());
            self.profile_note_error = true;
        }
        cx.notify();
    }

    fn cancel_profile_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_profile_inputs(window, cx);
        self.profile_note = None;
        self.profile_note_error = false;
        self.profile_logout_confirm = false;
        cx.notify();
    }

    /// Change and save the interface settings.
    fn set_ui(&mut self, ui: UiSettings, window: &mut Window, cx: &mut Context<Self>) {
        self.apply_ui_settings(ui, true, window, cx);
    }

    /// Take a new base font size from the appearance slider. While dragging only the live
    /// preview changes; `save` is set when the drag or key step finishes.
    fn change_font_size(
        &mut self,
        size: u8,
        save: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ui = UiSettings {
            font_size: size,
            ..self.ui
        };
        self.apply_ui_settings(ui, save, window, cx);
    }

    /// Apply interface settings to the running window and, when asked, write them to disk.
    fn apply_ui_settings(
        &mut self,
        ui: UiSettings,
        save: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let changed = ui != self.ui;
        let ghost_changed = ui.ghost != self.ui.ghost;
        let cache_changed = ui.cache_limits() != self.ui.cache_limits()
            || ui.cache_messages != self.ui.cache_messages;
        if !changed && !save {
            return;
        }
        if changed {
            tracing::info!(
                target: "ui",
                theme = ?ui.theme,
                font = ?ui.font,
                font_size = ui.font_size,
                "settings changed"
            );
            self.ui = ui;
            if ghost_changed {
                if self.ui.ghost {
                    self.cancel_pending_read();
                    self.read_check_pending = false;
                }
                if self
                    .commands
                    .send(UiCommand::SetGhost { on: self.ui.ghost })
                    .is_err()
                    && matches!(self.screen, Screen::Main { .. })
                {
                    self.show_toast(
                        "Не удалось применить режим призрака: канал с ядром закрыт.".into(),
                        cx,
                    );
                }
            }
            if cache_changed
                && self
                    .commands
                    .send(UiCommand::UpdateCacheSettings {
                        limits: ui.cache_limits(),
                        history: ui.cache_messages,
                    })
                    .is_err()
            {
                tracing::debug!(target: "cache", "cannot reach backend to update cache settings");
            }
            apply_ui(&self.ui, window, cx);
            self.history_list.remeasure();
            self.chats_list.remeasure();
            self.invalidate_read_check();
        }
        if save
            && let Err(e) = self.ui.save()
            && matches!(self.screen, Screen::Main { .. })
        {
            tracing::warn!(target: "ui", error = %e, "cannot save ui settings");
            self.show_toast(format!("Настройки не сохранились: {e}"), cx);
        }
        if changed || save {
            cx.notify();
        }
    }

    /// First click asks for confirmation, the second one acts.
    fn account_action(&mut self, action: AccountAction, cx: &mut Context<Self>) {
        let Some(panel) = &mut self.account else {
            return;
        };
        if panel.confirm != Some(action) {
            panel.confirm = Some(action);
        } else {
            let command = match action {
                AccountAction::CloseOthers => UiCommand::CloseOtherSessions,
                AccountAction::Logout => UiCommand::Logout,
            };
            if self.commands.send(command).is_ok() {
                panel.confirm = None;
                panel.busy = true;
                panel.error = None;
            }
        }
        cx.notify();
    }

    /// The white top bar centered over settings pages.
    fn settings_header(title: &str, cx: &App) -> Div {
        h_flex()
            .w_full()
            .h(px(56.))
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .border_b_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().background)
            .child(div().font_semibold().child(title.to_string()))
    }

    /// One white rounded field of the profile editor with its character counter.
    fn profile_field(input: AnyElement, count: usize, max: usize, cx: &App) -> Div {
        h_flex()
            .w_full()
            .items_center()
            .gap_3()
            .px_4()
            .rounded(px(12.))
            .bg(cx.theme().background)
            .child(div().flex_1().min_w_0().child(input))
            .child(
                div()
                    .text_xs()
                    .text_color(if count > max {
                        cx.theme().danger
                    } else {
                        cx.theme().muted_foreground
                    })
                    .child(format!("{count}/{max}")),
            )
    }

    /// The profile editor page: avatar, name, surname, about-me, logout and bottom actions.
    /// Compact self-check card placed directly below the avatar/phone block and above
    /// the name fields: what the server returns for our own id, with no local log.
    fn self_presence_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let dark = cx.theme().is_dark();
        let bg = cx.theme().background;
        let muted = cx.theme().muted_foreground;
        let primary = palette::link(dark);
        let danger = cx.theme().danger;
        let chip_bg = cx.theme().foreground.opacity(0.07);

        let loading = self.self_presence_loading;
        let (headline, detail, is_error) = if loading && self.self_presence.is_none() {
            ("Запрашиваем у сервера…".to_string(), String::new(), false)
        } else if let Some(snap) = self.self_presence.as_ref() {
            if let Some(err) = &snap.error {
                (format!("Не удалось проверить: {err}"), String::new(), true)
            } else if !snap.found {
                (
                    "Сервер не вернул запись о вашем присутствии".to_string(),
                    "Запрос выполнен, но в карте ответа нет вашего ID.".to_string(),
                    false,
                )
            } else {
                let now = jiff::Timestamp::now();
                let tz = jiff::tz::TimeZone::system();
                let main = match snap.seen.and_then(|v| presence_seen_text(v, now, &tz)) {
                    Some(t) => format!("Отметка активности (seen): {t}"),
                    None => "Сервер вернул запись присутствия".to_string(),
                };
                (main, String::new(), false)
            }
        } else {
            (
                "Статус у сервера ещё не проверен".to_string(),
                "Нажмите «Проверить», чтобы запросить запись о вашем ID.".to_string(),
                false,
            )
        };

        let mut chips: Vec<String> = Vec::new();
        if let Some(snap) = self.self_presence.as_ref()
            && snap.error.is_none()
            && snap.found
        {
            if let Some(on) = &snap.on {
                chips.push(format!("on: {on}"));
            }
            if let Some(st) = snap.status {
                chips.push(format!("status: {st}"));
            }
        }

        let footer = self.self_presence.as_ref().and_then(|snap| {
            if snap.error.is_some() {
                return None;
            }
            let source = if snap.from_login_sync {
                "Из синхронизации при входе"
            } else {
                "Ответ сервера"
            };
            Some(format!(
                "{source} · {}. Подпись в клиенте собеседника может отличаться.",
                clock_seconds(snap.checked_at_ms)
            ))
        });

        v_flex()
            .w_full()
            .px_4()
            .py_3()
            .gap_2()
            .rounded(px(12.))
            .bg(bg)
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(Icon::new(Lucide::Shield).size(px(15.)).text_color(primary))
                            .child(div().text_sm().font_semibold().child("Моё присутствие")),
                    )
                    .child(
                        Button::new("self-presence-check")
                            .outline()
                            .small()
                            .label(if loading {
                                "Проверяем…"
                            } else {
                                "Проверить"
                            })
                            .disabled(loading || self.own_profile.is_none())
                            .on_click(cx.listener(|this, _, _, cx| {
                                // Explicit button click bypasses only the open-page cooldown.
                                this.self_presence_requested_at = None;
                                this.request_self_presence(cx);
                            })),
                    ),
            )
            .child(
                div()
                    .text_sm()
                    .font_medium()
                    .text_color(if is_error {
                        danger
                    } else {
                        cx.theme().foreground
                    })
                    .child(headline),
            )
            .when(!detail.is_empty(), |this| {
                this.child(div().text_xs().text_color(muted).child(detail))
            })
            .when(!chips.is_empty(), |this| {
                this.child(
                    h_flex()
                        .gap_1p5()
                        .flex_wrap()
                        .children(chips.into_iter().map(|text| {
                            div()
                                .px_2()
                                .py_0p5()
                                .rounded(px(6.))
                                .bg(chip_bg)
                                .text_xs()
                                .text_color(muted)
                                .child(text)
                        })),
                )
            })
            .when_some(footer, |this, text| {
                this.child(div().text_xs().text_color(muted).child(text))
            })
            .into_any_element()
    }

    fn render_profile_settings(&self, cx: &mut Context<Self>) -> Div {
        let muted = cx.theme().muted_foreground;
        let profile = self.own_profile.clone().unwrap_or_default();
        let name = {
            let full = profile.full_name();
            if full.is_empty() {
                "Профиль".to_string()
            } else {
                full
            }
        };
        let first = self.profile_first.read(cx).value().trim().to_string();
        let last = self.profile_last.read(cx).value().trim().to_string();
        let bio = self.profile_bio.read(cx).value().trim().to_string();
        let (first_count, last_count, bio_count) = (
            first.chars().count(),
            last.chars().count(),
            bio.chars().count(),
        );
        let over = first_count > 59 || last_count > 59 || bio_count > 400;
        let saving = self.profile_saving;
        let note = self.profile_note.clone();
        let note_error = self.profile_note_error;
        let logout_confirm = self.profile_logout_confirm;
        let phone = profile.phone.clone();
        let avatar = self.avatar(&name, profile.avatar.as_ref(), 96., cx);
        let content = v_flex()
            .w(px(640.))
            .max_w_full()
            .gap_3()
            .child(
                v_flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div().relative().child(avatar).child(
                            div()
                                .id("profile-avatar")
                                .absolute()
                                .right_0()
                                .bottom_0()
                                .size(px(28.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded_full()
                                .bg(cx.theme().primary)
                                .cursor_pointer()
                                .tooltip(|window, cx| {
                                    Tooltip::new("Сменить фото").build(window, cx)
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.profile_note =
                                        Some("Смена фото профиля пока недоступна".into());
                                    this.profile_note_error = false;
                                    cx.notify();
                                }))
                                .child(
                                    Icon::new(Lucide::Camera)
                                        .size_4()
                                        .text_color(cx.theme().primary_foreground),
                                ),
                        ),
                    )
                    .when(!phone.is_empty(), |this| {
                        this.child(div().text_sm().text_color(muted).child(phone))
                    }),
            )
            .child(self.self_presence_card(cx))
            .child(Self::profile_field(
                Input::new(&self.profile_first)
                    .appearance(false)
                    .bordered(false)
                    .h(px(46.))
                    .into_any_element(),
                first_count,
                59,
                cx,
            ))
            .child(Self::profile_field(
                Input::new(&self.profile_last)
                    .appearance(false)
                    .bordered(false)
                    .h(px(46.))
                    .into_any_element(),
                last_count,
                59,
                cx,
            ))
            .child(
                v_flex()
                    .w_full()
                    .gap_1()
                    .px_4()
                    .py_3()
                    .rounded(px(12.))
                    .bg(cx.theme().background)
                    .child(
                        Textarea::new(&self.profile_bio)
                            .appearance(false)
                            .bordered(false)
                            .h(px(150.))
                            .w_full(),
                    )
                    .child(
                        h_flex().w_full().justify_end().child(
                            div()
                                .text_xs()
                                .text_color(if bio_count > 400 {
                                    cx.theme().danger
                                } else {
                                    muted
                                })
                                .child(format!("{bio_count}/400")),
                        ),
                    ),
            )
            .when_some(note, |this, note| {
                this.child(
                    div()
                        .text_sm()
                        .text_color(if note_error {
                            cx.theme().danger
                        } else {
                            cx.theme().success
                        })
                        .child(note),
                )
            })
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .child(
                        div().flex_1().child(
                            Button::new("profile-logout")
                                .when(logout_confirm, |this| this.danger())
                                .when(!logout_confirm, |this| this.secondary())
                                .w_full()
                                .h(px(44.))
                                .rounded(px(12.))
                                .label(if logout_confirm {
                                    "Нажмите ещё раз, чтобы выйти"
                                } else {
                                    "Выйти из профиля"
                                })
                                .disabled(saving)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if this.profile_logout_confirm {
                                        if this.commands.send(UiCommand::Logout).is_ok() {
                                            this.profile_logout_confirm = false;
                                        }
                                    } else {
                                        this.profile_logout_confirm = true;
                                    }
                                    cx.notify();
                                })),
                        ),
                    )
                    .child(
                        Button::new("profile-more")
                            .secondary()
                            .w(px(44.))
                            .h(px(44.))
                            .rounded_full()
                            .icon(Lucide::Ellipsis)
                            .tooltip("Скопировать ID профиля")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let id = this.own_profile.as_ref().map(|p| p.id).unwrap_or(0);
                                cx.write_to_clipboard(ClipboardItem::new_string(id.to_string()));
                                this.profile_note = Some("ID профиля скопирован".into());
                                this.profile_note_error = false;
                                cx.notify();
                            })),
                    ),
            );
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(Self::settings_header("Редактировать профиль", cx))
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .bg(cx.theme().muted)
                    .child(
                        div()
                            .id("profile-settings")
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .overflow_y_scroll()
                            .child(
                                h_flex()
                                    .w_full()
                                    .justify_center()
                                    .px_4()
                                    .pt_6()
                                    .pb_5()
                                    .child(content),
                            ),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .flex_shrink_0()
                            .justify_center()
                            .px_4()
                            .pb_5()
                            .child(
                                h_flex()
                                    .w(px(640.))
                                    .max_w_full()
                                    .gap_3()
                                    .child(
                                        div().flex_1().child(
                                            Button::new("profile-save")
                                                .primary()
                                                .w_full()
                                                .h(px(44.))
                                                .rounded(px(12.))
                                                .label(if saving {
                                                    "Сохранение…"
                                                } else {
                                                    "Сохранить"
                                                })
                                                .disabled(saving || over)
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.save_profile(cx)
                                                })),
                                        ),
                                    )
                                    .child(
                                        div().flex_1().child(
                                            Button::new("profile-cancel")
                                                .secondary()
                                                .w_full()
                                                .h(px(44.))
                                                .rounded(px(12.))
                                                .label("Отмена")
                                                .disabled(saving)
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.cancel_profile_edit(window, cx)
                                                })),
                                        ),
                                    ),
                            ),
                    ),
            )
    }

    /// Active sessions, closing the other ones and logout.
    fn render_devices(&self, me: &str, panel: &AccountPanel, cx: &mut Context<Self>) -> Div {
        let muted = cx.theme().muted_foreground;
        let others = panel
            .sessions
            .as_ref()
            .is_some_and(|list| list.iter().any(|s| !s.current));
        let mut rows: Vec<AnyElement> = vec![Self::info_row("Вы вошли как", me.to_string(), cx)];
        match &panel.sessions {
            None => rows.push(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child("Загрузка…")
                    .into_any_element(),
            ),
            Some(list) => {
                for s in list {
                    let details = [s.info.as_str(), s.location.as_str()]
                        .into_iter()
                        .filter(|t| !t.is_empty())
                        .collect::<Vec<_>>()
                        .join(" · ");
                    let mut row = v_flex()
                        .py_2()
                        .gap_0p5()
                        .border_b_1()
                        .border_color(cx.theme().border)
                        .child(
                            h_flex()
                                .gap_2()
                                .child(div().font_semibold().child(s.client.clone()))
                                .when(s.current, |this| {
                                    this.child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().success)
                                            .child("этот сеанс"),
                                    )
                                }),
                        )
                        .child(div().text_sm().text_color(muted).child(details));
                    if !s.current && s.time > 0 {
                        row = row.child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child(format!("Активность: {}", short_time(s.time))),
                        );
                    }
                    rows.push(row.into_any_element());
                }
            }
        }
        let confirm_text = match panel.confirm {
            Some(AccountAction::CloseOthers) => {
                Some("Закроются все другие входы в аккаунт. На этом устройстве вход сохранится.")
            }
            Some(AccountAction::Logout) => Some(
                "Выйти из аккаунта на этом устройстве? Понадобится снова войти по QR-коду или по SMS.",
            ),
            None => None,
        };
        if let Some(error) = panel.error.clone() {
            rows.push(
                div()
                    .text_sm()
                    .text_color(cx.theme().danger)
                    .child(error)
                    .into_any_element(),
            );
        }
        if let Some(text) = confirm_text {
            rows.push(
                div()
                    .text_sm()
                    .text_color(cx.theme().warning)
                    .child(text)
                    .into_any_element(),
            );
        }
        let busy = panel.busy;
        rows.push(
            h_flex()
                .gap_2()
                .pt_2()
                .flex_wrap()
                .child(
                    Button::new("close-others")
                        .label(if panel.confirm == Some(AccountAction::CloseOthers) {
                            "Да, завершить"
                        } else {
                            "Завершить другие сеансы"
                        })
                        .warning()
                        .disabled(busy || !others)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.account_action(AccountAction::CloseOthers, cx)
                        })),
                )
                .child(
                    Button::new("logout")
                        .label(if panel.confirm == Some(AccountAction::Logout) {
                            "Да, выйти"
                        } else {
                            "Выйти"
                        })
                        .danger()
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.account_action(AccountAction::Logout, cx)
                        })),
                )
                .when(panel.confirm.is_some(), |this| {
                    this.child(
                        Button::new("account-cancel")
                            .ghost()
                            .label("Отмена")
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(panel) = &mut this.account {
                                    panel.confirm = None;
                                }
                                cx.notify();
                            })),
                    )
                })
                .into_any_element(),
        );
        Self::page(
            "devices",
            SettingsPage::Devices.title(),
            vec![Self::group("Сеансы", rows, cx)],
            cx,
        )
    }

    fn sec_card(rows: Vec<AnyElement>, cx: &App) -> AnyElement {
        let border = cx.theme().border;
        let mut card = v_flex()
            .w_full()
            .rounded(px(14.))
            .bg(cx.theme().background)
            .overflow_hidden();
        for (i, row) in rows.into_iter().enumerate() {
            if i > 0 {
                card = card.child(div().h(px(1.)).mx_4().bg(border.opacity(0.6)));
            }
            card = card.child(row);
        }
        card.into_any_element()
    }

    fn sec_nav_row(
        spec: SecRowSpec,
        cx: &mut Context<Self>,
        on_click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        let SecRowSpec {
            id,
            icon,
            label,
            subtitle,
            value,
            warn_badge,
        } = spec;
        let muted = cx.theme().muted_foreground;
        let fg = cx.theme().foreground;
        let hover = fg.opacity(0.05);
        div()
            .id(id)
            .w_full()
            .px(px(16.))
            .py(px(12.))
            .cursor_pointer()
            .hover(move |this| this.bg(hover))
            .on_click(cx.listener(move |this, _, window, cx| on_click(this, window, cx)))
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_3()
                    .when_some(icon, |this, icon| {
                        this.child(Icon::new(icon).size(px(20.)).text_color(muted))
                    })
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(div().text_sm().font_medium().text_color(fg).child(label))
                            .when_some(subtitle, |this, st| {
                                this.child(div().text_xs().text_color(muted).child(st))
                            }),
                    )
                    .when_some(value, |this, val| {
                        this.child(div().text_sm().text_color(muted).child(val))
                    })
                    .when(warn_badge, |this| {
                        this.child(
                            div()
                                .w(px(20.))
                                .h(px(20.))
                                .rounded_full()
                                .bg(cx.theme().danger)
                                .text_color(gpui_kit::white())
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(13.))
                                .font_semibold()
                                .child("!"),
                        )
                    })
                    .child(
                        Icon::new(Lucide::ChevronRight)
                            .size(px(18.))
                            .text_color(muted),
                    ),
            )
            .into_any_element()
    }

    fn clear_security_inputs(&self, window: &mut Window, cx: &mut Context<Self>) {
        for input in [
            &self.sec_pass_old,
            &self.sec_pass_new,
            &self.sec_pass_repeat,
            &self.sec_pass_hint,
            &self.sec_email,
            &self.sec_email_code,
        ] {
            input.update(cx, |input, cx| input.set_value("", window, cx));
        }
    }

    fn open_two_factor_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.security_focus.focus(window, cx);
        self.clear_security_inputs(window, cx);
        self.security_dialog = Some(SecurityDialog::TwoFactor);
        self.two_factor_tab = TwoFactorTab::Change;
        self.security_busy = false;
        self.security_error = None;
        self.two_factor_email_step = false;
        let _ = self.commands.send(UiCommand::LoadSecuritySettings);
        cx.notify();
    }

    fn close_security_dialog(&mut self, cx: &mut Context<Self>) {
        self.security_dialog = None;
        self.security_busy = false;
        self.security_error = None;
        self.two_factor_email_step = false;
        self.pending_security_input_clear = true;
        cx.notify();
    }

    fn submit_two_factor(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.security_busy {
            return;
        }
        self.security_error = None;
        if self.two_factor_email_step {
            let code = self.sec_email_code.read(cx).value().trim().to_string();
            if code.is_empty() {
                self.security_error = Some("Введите код из письма".into());
            } else {
                self.security_busy = true;
                let _ = self.commands.send(UiCommand::Confirm2faEmail { code });
            }
            cx.notify();
            return;
        }
        if !self.two_factor_enabled {
            let password = self.sec_pass_new.read(cx).value().trim().to_string();
            let repeat = self.sec_pass_repeat.read(cx).value().trim().to_string();
            let hint = self.sec_pass_hint.read(cx).value().trim().to_string();
            let email = self.sec_email.read(cx).value().trim().to_string();
            if password.is_empty() {
                self.security_error = Some("Введите новый пароль".into());
            } else if password != repeat {
                self.security_error = Some("Пароли не совпадают".into());
            } else if !email.is_empty() && !email.contains('@') {
                self.security_error = Some("Проверьте адрес почты".into());
            } else {
                self.security_busy = true;
                let _ = self.commands.send(UiCommand::Set2fa {
                    password,
                    hint: (!hint.is_empty()).then_some(hint),
                    email: (!email.is_empty()).then_some(email),
                });
            }
            cx.notify();
            return;
        }
        match self.two_factor_tab {
            TwoFactorTab::Change => {
                let old_password = self.sec_pass_old.read(cx).value().to_string();
                let new_password = self.sec_pass_new.read(cx).value().trim().to_string();
                let repeat = self.sec_pass_repeat.read(cx).value().trim().to_string();
                if old_password.is_empty() {
                    self.security_error = Some("Введите текущий пароль".into());
                } else if new_password.is_empty() {
                    self.security_error = Some("Введите новый пароль".into());
                } else if new_password != repeat {
                    self.security_error = Some("Новые пароли не совпадают".into());
                } else {
                    self.security_busy = true;
                    let _ = self.commands.send(UiCommand::Change2fa {
                        old_password,
                        new_password,
                    });
                }
            }
            TwoFactorTab::Remove => {
                let password = self.sec_pass_old.read(cx).value().to_string();
                if password.is_empty() {
                    self.security_error = Some("Введите текущий пароль для подтверждения".into());
                } else {
                    self.security_busy = true;
                    let _ = self.commands.send(UiCommand::Remove2fa { password });
                }
            }
        }
        cx.notify();
    }

    fn security_input(input: &Entity<InputState>) -> Div {
        div().w_full().child(Input::new(input))
    }

    fn security_error_view(&self, cx: &App) -> Option<AnyElement> {
        self.security_error.as_ref().map(|err| {
            div()
                .w_full()
                .text_sm()
                .text_color(cx.theme().danger)
                .child(err.clone())
                .into_any_element()
        })
    }

    fn security_two_factor_body(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let muted = cx.theme().muted_foreground;
        let busy = self.security_busy;
        let mut out: Vec<AnyElement> = Vec::new();

        if self.two_factor_email_step {
            out.push(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child("Письмо с кодом отправлено. Введите код ниже, чтобы завершить включение пароля.")
                    .into_any_element(),
            );
            out.push(Self::security_input(&self.sec_email_code).into_any_element());
            if let Some(err) = self.security_error_view(cx) {
                out.push(err);
            }
            out.push(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("sec-2fa-cancel-code")
                            .ghost()
                            .label("Назад")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.two_factor_email_step = false;
                                this.security_error = None;
                                this.clear_security_inputs(window, cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("sec-2fa-confirm-code")
                            .primary()
                            .label(if busy {
                                "Проверка…"
                            } else {
                                "Подтвердить и включить"
                            })
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_two_factor(window, cx)
                            })),
                    )
                    .into_any_element(),
            );
            return out;
        }

        if !self.two_factor_enabled {
            out.push(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child("Облачный пароль защищает вход на новых устройствах в дополнение к коду из SMS или QR.")
                    .into_any_element(),
            );
            out.push(Self::security_input(&self.sec_pass_new).into_any_element());
            out.push(Self::security_input(&self.sec_pass_repeat).into_any_element());
            out.push(Self::security_input(&self.sec_pass_hint).into_any_element());
            out.push(Self::security_input(&self.sec_email).into_any_element());
            out.push(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child("Если указать почту, сервер отправит на неё код подтверждения перед включением.")
                    .into_any_element(),
            );
            if let Some(err) = self.security_error_view(cx) {
                out.push(err);
            }
            out.push(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("sec-2fa-close")
                            .ghost()
                            .label("Отмена")
                            .on_click(cx.listener(|this, _, _, cx| this.close_security_dialog(cx))),
                    )
                    .child(
                        Button::new("sec-2fa-enable")
                            .primary()
                            .label(if busy {
                                "Сохранение…"
                            } else {
                                "Включить"
                            })
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_two_factor(window, cx)
                            })),
                    )
                    .into_any_element(),
            );
            return out;
        }

        let mut status = "Пароль включён.".to_string();
        if let Some(h) = &self.two_factor_hint {
            status.push_str(&format!("\nПодсказка: {h}"));
        }
        if let Some(e) = &self.two_factor_email {
            status.push_str(&format!("\nПочта для восстановления: {e}"));
        }
        out.push(
            div()
                .text_sm()
                .text_color(muted)
                .child(status)
                .into_any_element(),
        );
        let tab = self.two_factor_tab;
        out.push(
            h_flex()
                .gap_2()
                .child(
                    Button::new("sec-tab-change")
                        .outline()
                        .when(tab == TwoFactorTab::Change, |b| b.primary())
                        .small()
                        .label("Сменить пароль")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.two_factor_tab = TwoFactorTab::Change;
                            this.security_error = None;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("sec-tab-remove")
                        .outline()
                        .when(tab == TwoFactorTab::Remove, |b| b.danger())
                        .small()
                        .label("Отключить")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.two_factor_tab = TwoFactorTab::Remove;
                            this.security_error = None;
                            cx.notify();
                        })),
                )
                .into_any_element(),
        );

        match tab {
            TwoFactorTab::Change => {
                out.push(Self::security_input(&self.sec_pass_old).into_any_element());
                out.push(Self::security_input(&self.sec_pass_new).into_any_element());
                out.push(Self::security_input(&self.sec_pass_repeat).into_any_element());
                if let Some(err) = self.security_error_view(cx) {
                    out.push(err);
                }
                out.push(
                    h_flex()
                        .w_full()
                        .justify_end()
                        .child(
                            Button::new("sec-2fa-change")
                                .primary()
                                .label(if busy {
                                    "Сохранение…"
                                } else {
                                    "Сохранить пароль"
                                })
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.submit_two_factor(window, cx)
                                })),
                        )
                        .into_any_element(),
                );
            }
            TwoFactorTab::Remove => {
                out.push(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .child("Введите текущий пароль, чтобы отключить двухфакторную защиту аккаунта.")
                        .into_any_element(),
                );
                out.push(Self::security_input(&self.sec_pass_old).into_any_element());
                if let Some(err) = self.security_error_view(cx) {
                    out.push(err);
                }
                out.push(
                    h_flex()
                        .w_full()
                        .justify_end()
                        .child(
                            Button::new("sec-2fa-remove")
                                .danger()
                                .label(if busy {
                                    "Отключение…"
                                } else {
                                    "Отключить пароль"
                                })
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.submit_two_factor(window, cx)
                                })),
                        )
                        .into_any_element(),
                );
            }
        }
        out
    }

    fn render_security_overlay(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let dialog = self.security_dialog.as_ref()?;
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;

        let card: AnyElement = match dialog {
            SecurityDialog::PrivacyChoice(field) => {
                let field = *field;
                let current = field.current_label(&self.user_settings);
                let mut list = v_flex().w_full().gap_1();
                for (i, (label, patch)) in field.choices().into_iter().enumerate() {
                    let selected = current == label;
                    let patch_for_click = patch.clone();
                    list = list.child(
                        div()
                            .id(("sec-privacy-opt", i as u64))
                            .w_full()
                            .px_4()
                            .py_3()
                            .flex()
                            .items_center()
                            .justify_between()
                            .rounded(px(10.))
                            .cursor_pointer()
                            .hover(|this| this.bg(gpui_kit::black().opacity(0.05)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                patch_for_click.apply_to(&mut this.user_settings);
                                let patch_to_send = patch_for_click.clone();
                                let _ = this.commands.send(UiCommand::SetPrivacy {
                                    patch: patch_to_send,
                                });
                                this.close_security_dialog(cx);
                            }))
                            .child(div().text_sm().child(label.to_string()))
                            .child(if selected {
                                Icon::new(Lucide::Check)
                                    .size(px(18.))
                                    .text_color(cx.theme().primary)
                                    .into_any_element()
                            } else {
                                div().w(px(18.)).into_any_element()
                            }),
                    );
                }
                v_flex()
                    .id("security-privacy-dialog")
                    .w(px(400.))
                    .p_5()
                    .gap_3()
                    .rounded(px(16.))
                    .border_1()
                    .border_color(border)
                    .bg(cx.theme().popover)
                    .text_color(cx.theme().foreground)
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(div().text_lg().font_semibold().child(field.label()))
                    .child(list)
                    .into_any_element()
            }
            SecurityDialog::FamilyProtection => {
                let status = crate::format::family_protection_label(
                    self.user_settings.family_protection.as_deref(),
                );
                v_flex()
                    .id("security-family-dialog")
                    .w(px(440.))
                    .p_5()
                    .gap_3()
                    .rounded(px(16.))
                    .border_1()
                    .border_color(border)
                    .bg(cx.theme().popover)
                    .text_color(cx.theme().foreground)
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(div().text_lg().font_semibold().child("Семейная защита"))
                    .child(
                        div()
                            .text_sm()
                            .child(format!("Текущий статус на аккаунте: {status}.")),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(muted)
                            .child("Семейная защита подключает родительский контроль и управление доступом для близких. Включение, приглашение участников и расписание настраиваются через официальное мобильное приложение или бота семейной защиты — сервер не принимает их переключение с десктопного профиля. Статус здесь обновляется синхронно с сервером."),
                    )
                    .child(
                        h_flex().w_full().justify_end().child(
                            Button::new("security-family-ok")
                                .primary()
                                .label("Понятно")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.close_security_dialog(cx)
                                })),
                        ),
                    )
                    .into_any_element()
            }
            SecurityDialog::Blacklist => {
                let mut ids: Vec<i64> = self.blocked_ids.iter().copied().collect();
                ids.sort_unstable();
                let mut list = v_flex().w_full().gap_2();
                if ids.is_empty() {
                    list = list.child(
                        div()
                            .py_6()
                            .text_center()
                            .text_sm()
                            .text_color(muted)
                            .child("Чёрный список пуст"),
                    );
                } else {
                    for id in ids {
                        let name = self
                            .contacts
                            .iter()
                            .find(|c| c.id == id)
                            .map(|c| c.name.clone())
                            .filter(|n| !n.is_empty())
                            .unwrap_or_else(|| format!("Пользователь {id}"));
                        let first = name.chars().next().unwrap_or('?').to_string();
                        list = list.child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .justify_between()
                                .gap_3()
                                .child(
                                    h_flex()
                                        .min_w_0()
                                        .gap_3()
                                        .items_center()
                                        .child(
                                            div()
                                                .w(px(34.))
                                                .h(px(34.))
                                                .rounded_full()
                                                .bg(cx.theme().primary.opacity(0.15))
                                                .text_color(cx.theme().primary)
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .text_sm()
                                                .child(first),
                                        )
                                        .child(div().text_sm().truncate().child(name)),
                                )
                                .child(
                                    Button::new(("unblock-user", id as u64))
                                        .outline()
                                        .small()
                                        .label("Разблокировать")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.security_focus.focus(window, cx);
                                            let _ =
                                                this.commands.send(UiCommand::SetContactBlocked {
                                                    contact_id: id,
                                                    blocked: false,
                                                });
                                        })),
                                ),
                        );
                    }
                }
                v_flex()
                    .id("security-blacklist-dialog")
                    .w(px(480.))
                    .max_h(px(540.))
                    .p_5()
                    .gap_4()
                    .rounded(px(16.))
                    .border_1()
                    .border_color(border)
                    .bg(cx.theme().popover)
                    .text_color(cx.theme().foreground)
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .child(div().text_lg().font_semibold().child("Чёрный список"))
                            .child(
                                Button::new("blacklist-close")
                                    .ghost()
                                    .small()
                                    .label("Закрыть")
                                    .on_click(
                                        cx.listener(|this, _, _, cx| {
                                            this.close_security_dialog(cx)
                                        }),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .id("blacklist-scroll")
                            .w_full()
                            .max_h(px(420.))
                            .overflow_y_scroll()
                            .child(list),
                    )
                    .into_any_element()
            }
            SecurityDialog::TwoFactor => {
                let rows = self.security_two_factor_body(cx);
                v_flex()
                    .id("security-2fa-dialog")
                    .w(px(460.))
                    .p_5()
                    .gap_3()
                    .rounded(px(16.))
                    .border_1()
                    .border_color(border)
                    .bg(cx.theme().popover)
                    .text_color(cx.theme().foreground)
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .child(div().text_lg().font_semibold().child("Пароль для входа"))
                            .child(
                                Button::new("two-factor-close")
                                    .ghost()
                                    .small()
                                    .w(px(32.))
                                    .h(px(32.))
                                    .tooltip("Закрыть")
                                    .on_click(
                                        cx.listener(|this, _, _, cx| {
                                            this.close_security_dialog(cx)
                                        }),
                                    )
                                    .child(Icon::new(Lucide::X).size(px(18.))),
                            ),
                    )
                    .children(rows)
                    .into_any_element()
            }
        };

        Some(
            div()
                .id("security-dialog-backdrop")
                .track_focus(&self.security_focus)
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .items_center()
                .justify_center()
                .bg(gpui_kit::black().opacity(0.38))
                .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                    if ev.keystroke.key.as_str() == "escape" {
                        this.close_security_dialog(cx);
                        cx.stop_propagation();
                    }
                }))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.close_security_dialog(cx);
                }))
                .child(card)
                .into_any_element(),
        )
    }

    /// Cloud password (2FA) status row, privacy options, information visibility and blacklist.
    fn render_security(&self, cx: &mut Context<Self>) -> Div {
        let muted = cx.theme().muted_foreground;
        let us = &self.user_settings;
        let two_factor_sub = if self.two_factor_enabled {
            "Включён".to_string()
        } else {
            "Отключён".to_string()
        };
        let safe_mode = us.safe_mode.unwrap_or(false);
        let family_sub = crate::format::family_protection_label(us.family_protection.as_deref());

        let card_pass = Self::sec_card(
            vec![Self::sec_nav_row(
                SecRowSpec {
                    id: "sec-2fa",
                    icon: Some(Lucide::KeyRound),
                    label: "Пароль для входа",
                    subtitle: Some(two_factor_sub),
                    value: None,
                    warn_badge: !self.two_factor_enabled,
                },
                cx,
                |this, window, cx| this.open_two_factor_dialog(window, cx),
            )],
            cx,
        );
        let card_family = Self::sec_card(
            vec![Self::sec_nav_row(
                SecRowSpec {
                    id: "sec-family",
                    icon: Some(Lucide::ShieldCheck),
                    label: "Семейная защита",
                    subtitle: Some(family_sub),
                    value: None,
                    warn_badge: false,
                },
                cx,
                |this, window, cx| {
                    this.security_focus.focus(window, cx);
                    this.security_dialog = Some(SecurityDialog::FamilyProtection);
                    cx.notify();
                },
            )],
            cx,
        );

        // Grouped main privacy card: safe mode switch + 4 access settings with dividers.
        let safe_mode_row = h_flex()
            .w_full()
            .px(px(16.))
            .py(px(10.))
            .items_center()
            .gap_3()
            .child(Icon::new(Lucide::Lock).size(px(20.)).text_color(muted))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(div().text_sm().font_medium().child("Безопасный режим"))
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child("Доступно только в мобильном приложении"),
                    ),
            )
            .child(
                Switch::new("security-safe-mode")
                    .checked(safe_mode)
                    .disabled(true)
                    .on_click(|_, _, _| {}),
            )
            .into_any_element();
        let privacy_row = |field: PrivacyField, id: &'static str, cx: &mut Context<Self>| {
            let value = field.current_label(&self.user_settings);
            Self::sec_nav_row(
                SecRowSpec {
                    id,
                    icon: None,
                    label: field.label(),
                    subtitle: None,
                    value: Some(value),
                    warn_badge: false,
                },
                cx,
                move |this, window, cx| {
                    this.security_focus.focus(window, cx);
                    this.security_dialog = Some(SecurityDialog::PrivacyChoice(field));
                    cx.notify();
                },
            )
        };
        let card_privacy = Self::sec_card(
            vec![
                safe_mode_row,
                privacy_row(PrivacyField::SearchByPhone, "sec-p-phone-search", cx),
                privacy_row(PrivacyField::IncomingCall, "sec-p-call", cx),
                privacy_row(PrivacyField::ChatsInvite, "sec-p-invite", cx),
                privacy_row(PrivacyField::ContentLevel, "sec-p-content", cx),
            ],
            cx,
        );

        let info_card = v_flex()
            .gap_2()
            .child(
                div()
                    .px_1()
                    .text_xs()
                    .font_semibold()
                    .text_color(muted)
                    .child("Информация"),
            )
            .child(Self::sec_card(
                vec![
                    privacy_row(PrivacyField::OnlineStatus, "sec-p-online", cx),
                    privacy_row(PrivacyField::PhoneNumber, "sec-p-number", cx),
                ],
                cx,
            ));

        let card_blacklist = Self::sec_card(
            vec![Self::sec_nav_row(
                SecRowSpec {
                    id: "sec-blacklist",
                    icon: None,
                    label: "Чёрный список",
                    subtitle: Some(
                        "Список тех, кто не может вам писать, звонить и добавлять в чаты".into(),
                    ),
                    value: None,
                    warn_badge: false,
                },
                cx,
                |this, window, cx| {
                    this.security_focus.focus(window, cx);
                    this.security_dialog = Some(SecurityDialog::Blacklist);
                    let _ = this.commands.send(UiCommand::LoadBlocked);
                    cx.notify();
                },
            )],
            cx,
        );

        Self::page(
            "security",
            SettingsPage::Security.title(),
            vec![
                card_pass.into_any_element(),
                card_family,
                card_privacy,
                info_card.into_any_element(),
                card_blacklist,
                Self::group(
                    "На этом устройстве",
                    vec![
                        Self::setting_switch(
                            "ghost-mode",
                            "Режим призрака",
                            "Не передавать статус «онлайн», не ставить отметки о прочтении и не слать «печатает…»",
                            self.ui.ghost,
                            true,
                            |ui, on| ui.ghost = on,
                            cx,
                        ),
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child("Блокировка идёт на клиенте: фоновые сетевые сигналы не уходят даже при просмотре открытого чата. Настройки приватности выше синхронизируются с сервером MAX.").into_any_element(),
                        h_flex().child(
                            Button::new("security-devices")
                                .outline()
                                .small()
                                .label("Активные устройства")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_settings_page(SettingsPage::Devices, window, cx)
                                })),
                        )
                        .into_any_element(),
                    ],
                    cx,
                ),
            ],
            cx,
        )
    }

    /// Stories are not supported yet.
    fn render_stories(&self, cx: &mut Context<Self>) -> Div {
        let muted = cx.theme().muted_foreground;
        Self::page(
            "stories",
            SettingsPage::Stories.title(),
            vec![Self::group(
                "Истории",
                vec![
                    div()
                        .text_sm()
                        .text_color(muted)
                        .child("Публикация и просмотр историй пока не поддерживаются.")
                        .into_any_element(),
                ],
                cx,
            )],
            cx,
        )
    }

    /// The folders known to the client, read-only for now.
    fn render_folders(&self, cx: &mut Context<Self>) -> Div {
        let muted = cx.theme().muted_foreground;
        let mut rows: Vec<AnyElement> = Vec::new();
        for folder in &self.folders {
            rows.push(
                h_flex()
                    .w_full()
                    .gap_3()
                    .py_1()
                    .items_center()
                    .child(
                        Icon::new(Lucide::Folder)
                            .size_4()
                            .text_color(cx.theme().muted_foreground),
                    )
                    .child(div().flex_1().child(folder.title.clone()))
                    .into_any_element(),
            );
        }
        if rows.is_empty() {
            rows.push(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child("Папок пока нет.")
                    .into_any_element(),
            );
        }
        rows.push(
            div()
                .text_sm()
                .text_color(muted)
                .child("Папки показываются вкладками в списке чатов; редактирование папок пока недоступно.")
                .into_any_element(),
        );
        Self::page(
            "folders",
            SettingsPage::Folders.title(),
            vec![Self::group("Папки чатов", rows, cx)],
            cx,
        )
    }

    /// The interface is Russian only.
    fn render_language(&self, cx: &mut Context<Self>) -> Div {
        let muted = cx.theme().muted_foreground;
        Self::page(
            "language",
            SettingsPage::Language.title(),
            vec![Self::group(
                "Язык интерфейса",
                vec![
                    Self::info_row("Текущий язык", "Русский".into(), cx),
                    div()
                        .text_sm()
                        .text_color(muted)
                        .child("Выбор другого языка пока недоступен.")
                        .into_any_element(),
                ],
                cx,
            )],
            cx,
        )
    }

    /// Keyboard shortcuts that work in the client.
    fn render_shortcuts(&self, cx: &mut Context<Self>) -> Div {
        let shortcut = |keys: &str, action: &str, cx: &App| {
            h_flex()
                .w_full()
                .justify_between()
                .items_center()
                .gap_4()
                .child(div().text_sm().child(action.to_string()))
                .child(
                    div()
                        .px_2()
                        .py_1()
                        .rounded(px(6.))
                        .bg(cx.theme().muted)
                        .text_xs()
                        .child(keys.to_string()),
                )
                .into_any_element()
        };
        Self::page(
            "shortcuts",
            SettingsPage::Shortcuts.title(),
            vec![
                Self::group(
                    "Чат",
                    vec![
                        shortcut("Enter", "Отправить сообщение", cx),
                        shortcut("Esc", "Закрыть меню, просмотрщик или плеер", cx),
                    ],
                    cx,
                ),
                Self::group(
                    "Фото и видео",
                    vec![
                        shortcut(
                            "← / →",
                            "Листать фото или перематывать видео на 5 секунд",
                            cx,
                        ),
                        shortcut("Space", "Пауза и продолжение видео", cx),
                        shortcut("M", "Выключить или включить звук видео", cx),
                        shortcut("R", "Повернуть фото", cx),
                        shortcut("+ / − / 0", "Масштаб фото и сброс", cx),
                        shortcut("Ctrl+S", "Сохранить фото в Загрузки", cx),
                    ],
                    cx,
                ),
            ],
            cx,
        )
    }

    /// Business features are not in this client.
    fn render_business(&self, cx: &mut Context<Self>) -> Div {
        let muted = cx.theme().muted_foreground;
        Self::page(
            "business",
            SettingsPage::Business.title(),
            vec![Self::group(
                "MAX для бизнеса",
                vec![
                    div()
                        .text_sm()
                        .text_color(muted)
                        .child("Бизнес-аккаунты, боты и каталог организаций пока не поддерживаются в maxly-gpui.")
                        .into_any_element(),
                ],
                cx,
            )],
            cx,
        )
    }

    /// Links to the repository and local diagnostics.
    fn render_help(&self, cx: &mut Context<Self>) -> Div {
        let muted = cx.theme().muted_foreground;
        Self::page(
            "help",
            SettingsPage::Help.title(),
            vec![
                Self::group(
                    "Справка",
                    vec![
                        div()
                            .text_sm()
                            .text_color(muted)
                            .child("maxly-gpui — неофициальный клиент MAX. Исходный код и сообщения об ошибках — на GitHub.")
                            .into_any_element(),
                        h_flex()
                            .gap_2()
                            .flex_wrap()
                            .child(
                                Button::new("help-github")
                                    .outline()
                                    .small()
                                    .label("Открыть GitHub")
                                    .on_click(|_, _, cx| {
                                        cx.open_url("https://github.com/fighxy/maxly-gpui")
                                    }),
                            )
                            .child(
                                Button::new("help-data")
                                    .outline()
                                    .small()
                                    .label("Данные и журналы")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_settings_page(SettingsPage::Data, window, cx)
                                    })),
                            )
                            .into_any_element(),
                    ],
                    cx,
                ),
                Self::group(
                    "Версия",
                    vec![Self::info_row(
                        "Сборка",
                        env!("CARGO_PKG_VERSION").to_string(),
                        cx,
                    )],
                    cx,
                ),
            ],
            cx,
        )
    }

    /// The open chat whose transcript is really on screen now: right section and
    /// page, no photo or video overlay, and the window has focus. Read marks
    /// only move while this is `Some`.
    fn shown_chat(&self) -> Option<i64> {
        if !self.window_active || self.viewer.is_some() || self.video.is_some() {
            return None;
        }
        if self.section != Section::Chats || self.page != ChatPage::Chat {
            return None;
        }
        let Screen::Main {
            selected: Some(id), ..
        } = &self.screen
        else {
            return None;
        };
        (self.history_for == Some(*id) && self.read_paused_for != Some(*id)).then_some(*id)
    }

    /// Ask for a read-mark check after the next rendered frame, when the list
    /// has laid out its rows. Cheap to call repeatedly: one check is coalesced.
    fn invalidate_read_check(&mut self) {
        self.read_check_pending = true;
    }

    /// Drop the debounced mark waiting to be sent (chat switched, window lost
    /// focus, overlay opened): a message never seen for the full delay is not
    /// marked read.
    fn cancel_pending_read(&mut self) {
        self.read_pending = None;
        self.read_gen = self.read_gen.wrapping_add(1);
    }

    /// Apply the pending initial position of a freshly opened transcript once its
    /// rows exist. Returns `true` when the position was applied during this call.
    fn try_apply_initial_position(&mut self, chat_id: i64) -> bool {
        let Some(pending) = self.initial_chat_position else {
            return false;
        };
        if pending.chat_id != chat_id || self.history_for != Some(chat_id) {
            return false;
        }
        let count = self
            .histories
            .get(&chat_id)
            .map(|h| h.messages.len())
            .unwrap_or(0);
        if count == 0 {
            if pending.unread <= 0 {
                self.initial_chat_position = None;
                self.history_list.set_follow_mode(FollowMode::Tail);
            }
            return false;
        }
        self.initial_chat_position = None;
        self.cancel_pending_read();
        if pending.unread > 0 {
            let ix = self
                .histories
                .get(&chat_id)
                .map(|h| read_marks::first_unread_index(&h.messages, pending.unread))
                .unwrap_or(0);
            // Normal mode: the list must not pull itself to the bottom on layout.
            self.history_list.set_follow_mode(FollowMode::Normal);
            self.history_list.scroll_to(ListOffset {
                item_ix: ix,
                offset_in_item: px(0.),
            });
        } else {
            self.history_list.set_follow_mode(FollowMode::Tail);
        }
        self.read_bounds_retry = 0;
        self.invalidate_read_check();
        true
    }

    /// Newest incoming message visible enough to count as read, and whether some
    /// visible rows still lack measured bounds (worth a bounded frame retry).
    fn visible_read_candidate(&self, chat_id: i64) -> (Option<ReadPoint>, bool) {
        let Some(history) = self.histories.get(&chat_id) else {
            return (None, false);
        };
        let count = history.messages.len().min(self.history_list.item_count());
        if count == 0 {
            return (None, false);
        }
        // At the tail the newest incoming message counts; messages below it are none.
        if self.history_list.is_following_tail() {
            return (
                read_marks::newest_in_tail(&history.messages[..count]),
                false,
            );
        }
        let viewport = self.history_list.viewport_bounds();
        let (view_top, view_bottom) = (f32::from(viewport.top()), f32::from(viewport.bottom()));
        if view_bottom <= view_top {
            return (None, false);
        }
        let top = self.history_list.logical_scroll_top().item_ix.min(count);
        let mut rows = Vec::new();
        let mut missing_bounds = false;
        for ix in top..count {
            let Some(bounds) = self.history_list.bounds_for_item(ix) else {
                // Rows in the list overdraw window can still be unmeasured on the
                // first frame after a jump; retry a few frames rather than giving up.
                missing_bounds = true;
                break;
            };
            if bounds.top() >= viewport.bottom() {
                break;
            }
            let fraction = read_marks::effective_fraction(
                f32::from(bounds.top()),
                f32::from(bounds.size.height),
                view_top,
                view_bottom,
            );
            rows.push((ix, fraction));
        }
        (
            read_marks::newest_visible(&history.messages[..count], rows),
            missing_bounds,
        )
    }

    /// Runs after a frame is laid out: propose the newest visible bubble as the
    /// read mark. Already marked or pending-newer bubbles are skipped.
    fn check_read_mark(&mut self, cx: &mut Context<Self>) {
        if self.ui.ghost {
            return;
        }
        let Some(chat_id) = self.shown_chat() else {
            return;
        };
        // Never mark anything until the open chat reached its initial position.
        if self
            .initial_chat_position
            .as_ref()
            .is_some_and(|p| p.chat_id == chat_id)
        {
            return;
        }
        let (candidate, missing_bounds) = self.visible_read_candidate(chat_id);
        let Some(candidate) = candidate else {
            if missing_bounds && self.read_bounds_retry < 5 {
                self.read_bounds_retry += 1;
                self.invalidate_read_check();
            }
            return;
        };
        if missing_bounds && self.read_bounds_retry < 5 {
            self.read_bounds_retry += 1;
            self.invalidate_read_check();
        } else {
            self.read_bounds_retry = 0;
        }
        let Some(history) = self.histories.get(&chat_id) else {
            return;
        };
        if !read_marks::is_newer(candidate, history.read_marked) {
            return;
        }
        if let Some((pending_chat, pending)) = self.read_pending
            && pending_chat == chat_id
            && pending >= candidate
        {
            return;
        }
        self.read_gen = self.read_gen.wrapping_add(1);
        let generation = self.read_gen;
        self.read_pending = Some((chat_id, candidate));
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(read_marks::DEBOUNCE).await;
            let _ = this.update(cx, |view, cx| {
                view.flush_read_mark(chat_id, candidate, generation, cx);
            });
        })
        .detach();
    }

    /// The debounce elapsed: tell the server the candidate was read, unless a
    /// newer bubble replaced it, the chat was left, or it was marked already.
    fn flush_read_mark(
        &mut self,
        chat_id: i64,
        point: ReadPoint,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        if self.ui.ghost {
            return;
        }
        if generation != self.read_gen || self.read_pending != Some((chat_id, point)) {
            return;
        }
        self.read_pending = None;
        if self.shown_chat() != Some(chat_id)
            || self
                .initial_chat_position
                .as_ref()
                .is_some_and(|p| p.chat_id == chat_id)
        {
            return;
        }
        let Some(history) = self.histories.get_mut(&chat_id) else {
            return;
        };
        if !read_marks::is_newer(point, history.read_marked) {
            return;
        }
        if self
            .commands
            .send(UiCommand::MarkRead {
                chat_id,
                message_id: point.1,
            })
            .is_ok()
        {
            history.read_marked = Some(point);
        }
        cx.notify();
    }

    /// Automatic prefetch: only near the top, and never while a failed page waits for
    /// an explicit retry, so a dead connection or a server returning duplicates cannot
    /// turn scrolling into a stream of requests.
    fn maybe_load_older(&mut self, cx: &mut Context<Self>) {
        let Some(chat_id) = self.history_for else {
            return;
        };
        if list_scroll_px(&self.history_list) > HISTORY_PREFETCH_PX {
            return;
        }
        let Some(h) = self.histories.get(&chat_id) else {
            return;
        };
        if !h.has_more || h.loading_older || h.loading || h.older_error.is_some() {
            return;
        }
        self.load_older(chat_id, cx);
    }

    /// Ask for the page before the oldest message shown.
    fn load_older(&mut self, chat_id: i64, cx: &mut Context<Self>) {
        let Some(h) = self.histories.get_mut(&chat_id) else {
            return;
        };
        if !h.has_more || h.loading_older || h.loading {
            return;
        }
        let Some(before) = h.messages.iter().map(|m| m.time).filter(|t| *t > 0).min() else {
            return;
        };
        if self
            .commands
            .send(UiCommand::LoadOlder { chat_id, before })
            .is_ok()
        {
            h.loading_older = true;
            h.older_error = None;
            cx.notify();
        }
    }

    fn send_message(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Screen::Main {
            selected: Some(chat_id),
            ..
        } = self.screen
        else {
            return;
        };
        if !self.chat_writable(chat_id) {
            return;
        }
        let text = self.composer.read(cx).value().trim().to_string();
        if let Some(Compose::Edit {
            message_id,
            original,
            allow_empty,
            attachments,
        }) = self.compose.clone()
        {
            // Stay in edit mode until MSG_EDIT is confirmed: a failed edit keeps
            // the typed text in the composer for retry. Attachments are sent back
            // as the full replacement list so photos/files are never dropped.
            if self.edit_in_flight.is_some() || (text.is_empty() && !allow_empty) {
                return;
            }
            if original == text {
                self.cancel_compose(window, cx);
                return;
            }
            let elements = max_core::assets::animoji_elements(&text, &self.animoji_picks);
            if self
                .commands
                .send(UiCommand::EditText {
                    chat_id,
                    message_id,
                    text,
                    elements,
                    attachments,
                })
                .is_ok()
            {
                self.edit_in_flight = Some(message_id);
                cx.notify();
            } else {
                self.show_toast("Соединение недоступно: изменения не отправлены".into(), cx);
            }
            return;
        }
        let staged = self.staged.get(&chat_id).cloned().unwrap_or_default();
        if text.is_empty() && staged.is_empty() {
            return;
        }
        tracing::info!(
            target: "ui",
            chat = chat_id,
            chars = text.chars().count(),
            editing = false,
            "send message"
        );
        let elements = max_core::assets::animoji_elements(&text, &self.animoji_picks);
        let quote = match &self.compose {
            Some(Compose::Reply { quote }) => Some(quote.clone()),
            _ => None,
        };
        let cid = jiff::Timestamp::now().as_millisecond();
        if !staged.is_empty() {
            let attachments: Vec<Attachment> = staged
                .iter()
                .map(|f| {
                    if f.photo {
                        Attachment::Photo {
                            photo_id: None,
                            url: attachments::local_image_url(&f.path),
                            width: 0,
                            height: 0,
                        }
                    } else {
                        Attachment::File {
                            file_id: 0,
                            name: f.name.clone(),
                            size: f.size,
                        }
                    }
                })
                .collect();
            let files: Vec<OutgoingFileSpec> = staged
                .iter()
                .map(|f| OutgoingFileSpec {
                    path: f.path.clone(),
                    temp: f.temp,
                })
                .collect();
            let pending = MessageRow {
                cid: Some(cid),
                out: true,
                text: text.clone(),
                time: cid,
                delivery: Delivery::Pending,
                reply: quote.clone(),
                marks: rich::autolinks(&text, &element_marks(&text, &elements)),
                attachments,
                ..MessageRow::default()
            };
            let sent = self.commands.send(UiCommand::SendAttachments {
                chat_id,
                files,
                text,
                reply_to: quote.map(|q| q.id),
                elements,
                cid,
            });
            if sent.is_ok() {
                // Temp files themselves are removed by the backend once uploaded.
                self.staged.remove(&chat_id);
                for f in &staged {
                    self.staged_thumbs.remove(&f.id);
                }
                self.compose = None;
                self.animoji_picks.clear();
                self.message_added(chat_id, pending);
                self.composer
                    .update(cx, |input, cx| input.set_value("", window, cx));
                cx.notify();
            } else {
                self.show_toast("Соединение недоступно: вложения не отправлены".into(), cx);
            }
            return;
        }
        let pending = MessageRow {
            cid: Some(cid),
            out: true,
            text: text.clone(),
            time: cid,
            delivery: Delivery::Pending,
            reply: quote.clone(),
            marks: rich::autolinks(&text, &element_marks(&text, &elements)),
            ..MessageRow::default()
        };
        if self
            .commands
            .send(UiCommand::SendText {
                chat_id,
                text,
                cid,
                reply_to: quote.map(|q| q.id),
                elements,
            })
            .is_ok()
        {
            self.compose = None;
            self.animoji_picks.clear();
            self.message_added(chat_id, pending);
            self.composer
                .update(cx, |input, cx| input.set_value("", window, cx));
            cx.notify();
        }
    }

    /// Answer `m` with the next message.
    fn start_reply(
        &mut self,
        m: &MessageRow,
        chat_title: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(self.compose, Some(Compose::Edit { .. })) {
            self.composer
                .update(cx, |input, cx| input.set_value("", window, cx));
        }
        self.menu_row = None;
        self.compose_gen = self.compose_gen.wrapping_add(1);
        self.compose = Some(Compose::Reply {
            quote: quote_of(m, chat_title),
        });
        self.focus_composer(window, cx);
        cx.notify();
    }

    /// Put our message's text into the composer for editing.
    fn start_edit(&mut self, m: &MessageRow, window: &mut Window, cx: &mut Context<Self>) {
        let text = m.text.clone();
        self.composer
            .update(cx, |input, cx| input.set_value(text.clone(), window, cx));
        self.menu_row = None;
        self.compose_gen = self.compose_gen.wrapping_add(1);
        self.edit_in_flight = None;
        self.animoji_picks.clear();
        self.compose = Some(Compose::Edit {
            message_id: m.id,
            original: text,
            allow_empty: allows_empty_caption(m),
            attachments: max_core::media::edit_attachment_values(&m.attachments)
                .unwrap_or_default(),
        });
        self.focus_composer(window, cx);
        cx.notify();
    }

    /// Drop the reply or edit; an edit also takes its text out of the composer.
    fn cancel_compose(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.compose.take(), Some(Compose::Edit { .. })) {
            self.edit_in_flight = None;
            self.animoji_picks.clear();
            self.composer
                .update(cx, |input, cx| input.set_value("", window, cx));
        }
        cx.notify();
    }

    fn focus_composer(&self, window: &mut Window, cx: &mut Context<Self>) {
        let handle = self.composer.read(cx).focus_handle(cx);
        handle.focus(window, cx);
    }

    /// Delete a message after the choice under it.
    fn delete_message(&mut self, chat_id: i64, id: i64, for_me: bool, cx: &mut Context<Self>) {
        tracing::info!(target: "ui", chat = chat_id, message = id, for_me, "delete message");
        if self
            .commands
            .send(UiCommand::Delete {
                chat_id,
                ids: vec![id],
                for_me,
            })
            .is_ok()
        {
            cx.notify();
        }
    }

    fn submit_phone(&mut self, cx: &mut Context<Self>) {
        let raw = self.phone.read(cx).value().to_string();
        if let Some(phone) = normalize_phone(&raw) {
            self.send(UiCommand::Phone(phone), cx);
        } else if let Screen::Phone { error, .. } = &mut self.screen {
            *error =
                Some("Введите номер в международном формате, например +7 900 000-00-00.".into());
            cx.notify();
        }
    }

    fn submit_code(&mut self, cx: &mut Context<Self>) {
        let code: String = self
            .code
            .read(cx)
            .value()
            .chars()
            .filter(char::is_ascii_digit)
            .collect();
        if !code.is_empty() {
            self.send(UiCommand::Code(code), cx);
        }
    }

    fn submit_password(&mut self, cx: &mut Context<Self>) {
        let text = self.password.read(cx).value().to_string();
        if !text.is_empty() {
            self.send(UiCommand::Password(text), cx);
        }
    }

    fn centered(content: impl IntoElement, cx: &App) -> Div {
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_4()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(content)
    }

    fn form(title: &str, hint: String, cx: &App) -> Div {
        v_flex()
            .gap_3()
            .w(px(380.))
            .child(div().text_2xl().font_semibold().child(title.to_string()))
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(hint),
            )
    }

    fn error_line(error: &Option<String>, cx: &App) -> Option<Div> {
        error.as_ref().map(|e| {
            div()
                .text_sm()
                .text_color(cx.theme().danger)
                .child(e.clone())
        })
    }

    fn render_qr(&self, link: &str, cx: &mut Context<Self>) -> Div {
        let text = v_flex()
            .gap_3()
            .max_w(px(360.))
            .child(div().text_2xl().font_semibold().child("Вход в MAX"))
            .child(Label::new("1. Откройте MAX на телефоне."))
            .child(Label::new("2. Найдите вход на компьютере по QR-коду."))
            .child(Label::new("3. Наведите камеру на этот код."))
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child("Код обновляется сам, пока вы не войдёте."),
            )
            .child(
                Button::new("use-phone")
                    .label("Войти по номеру телефона")
                    .on_click(cx.listener(|this, _, _, cx| this.send(UiCommand::UsePhone, cx))),
            );
        Self::centered(
            h_flex().gap_12().items_center().child(text).child(
                div()
                    .rounded(cx.theme().radius)
                    .overflow_hidden()
                    .child(qr::view(link, 6.0)),
            ),
            cx,
        )
    }

    fn render_phone(&self, error: &Option<String>, sent: bool, cx: &mut Context<Self>) -> Div {
        let form = Self::form(
            "Вход по номеру",
            "На этот номер придёт код подтверждения.".into(),
            cx,
        )
        .child(Input::new(&self.phone))
        .children(Self::error_line(error, cx))
        .child(
            Button::new("phone-ok")
                .primary()
                .label(if sent {
                    "Отправляем…"
                } else {
                    "Получить код"
                })
                .disabled(sent)
                .on_click(cx.listener(|this, _, _, cx| this.submit_phone(cx))),
        )
        .child(
            Button::new("back-to-qr")
                .ghost()
                .label("Войти по QR-коду")
                .on_click(cx.listener(|this, _, _, cx| this.send(UiCommand::UseQr, cx))),
        );
        Self::centered(form, cx)
    }

    fn render_code(
        &self,
        phone: &str,
        length: i64,
        resend_after: i64,
        error: &Option<String>,
        sent: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut hint = format!(
            "Код из {length} цифр отправлен на {phone}. Он может прийти в приложение MAX на другом устройстве или по SMS."
        );
        if resend_after > 0 {
            hint.push_str(&format!(
                " Запросить код снова можно через {resend_after} с."
            ));
        }
        let form = Self::form("Код подтверждения", hint, cx)
            .child(Input::new(&self.code))
            .children(Self::error_line(error, cx))
            .child(
                Button::new("code-ok")
                    .primary()
                    .label(if sent {
                        "Проверяем…"
                    } else {
                        "Войти"
                    })
                    .disabled(sent)
                    .on_click(cx.listener(|this, _, _, cx| this.submit_code(cx))),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("resend")
                            .ghost()
                            .label("Отправить ещё раз")
                            .on_click(
                                cx.listener(|this, _, _, cx| this.send(UiCommand::Resend, cx)),
                            ),
                    )
                    .child(
                        Button::new("other-number")
                            .ghost()
                            .label("Другой номер")
                            .on_click(
                                cx.listener(|this, _, _, cx| this.send(UiCommand::UsePhone, cx)),
                            ),
                    ),
            );
        Self::centered(form, cx)
    }

    fn render_password(
        &self,
        email: &Option<String>,
        error: &Option<String>,
        sent: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let hint = email
            .as_ref()
            .map(|e| format!("Пароль от аккаунта. Почта для восстановления: {e}"))
            .unwrap_or_else(|| "У аккаунта включён облачный пароль.".into());
        let muted = cx.theme().muted_foreground;
        let form = v_flex()
            .w(px(360.))
            .items_center()
            .gap_3()
            .p_6()
            .rounded(cx.theme().radius)
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().popover)
            .child(
                div()
                    .text_2xl()
                    .font_semibold()
                    .text_center()
                    .child("Пароль"),
            )
            .child(div().text_sm().text_center().text_color(muted).child(hint))
            .child(Input::new(&self.password).w(px(280.)))
            .children(Self::error_line(error, cx))
            .child(
                Button::new("password-ok")
                    .primary()
                    .w(px(180.))
                    .label(if sent {
                        "Проверяем…"
                    } else {
                        "Войти"
                    })
                    .disabled(sent)
                    .on_click(cx.listener(|this, _, _, cx| this.submit_password(cx))),
            );
        Self::centered(form, cx)
    }

    fn chat_row(
        &self,
        row: &ChatRow,
        selected: bool,
        typing: Option<String>,
        avatar: AnyElement,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let id = row.id;
        let muted = cx.theme().muted_foreground;
        let is_typing = typing.is_some();
        let thumb_state = if is_typing {
            None
        } else {
            row.preview_thumb
                .as_ref()
                .and_then(|url| self.images.get(url))
        };
        let thumb = match thumb_state {
            Some(ImageState::Ready(image)) => Some(image.clone()),
            _ => None,
        };
        let thumb_failed = matches!(thumb_state, Some(ImageState::Failed));
        let show_thumb =
            thumb.is_some() || (!is_typing && row.preview_thumb.is_some() && !thumb_failed);
        let preview_icon = if is_typing {
            None
        } else {
            preview_kind_icon(row.preview_kind)
        };
        let sender = row.preview_sender.as_str();
        let preview_text = if let Some(t) = typing {
            t
        } else {
            let mut body = row.preview.clone();
            if row.preview_kind == PreviewKind::Voice && row.preview_dur > 0 {
                body = format!("{body} · {}", media_duration(row.preview_dur));
            }
            match (sender.is_empty(), body.is_empty()) {
                (true, _) => body,
                (false, true) => sender.to_string(),
                (false, false) => format!("{sender}: {body}"),
            }
        };
        let show_preview_line = !preview_text.is_empty() || preview_icon.is_some();
        let preview_color = if is_typing {
            palette::link(cx.theme().is_dark())
        } else {
            muted
        };
        let thumb_inner = match thumb.clone() {
            Some(image) => img(image)
                .size(px(40.))
                .rounded(px(8.))
                .object_fit(ObjectFit::Cover)
                .into_any_element(),
            None => h_flex()
                .size(px(40.))
                .rounded(px(8.))
                .items_center()
                .justify_center()
                .bg(cx.theme().muted)
                .child(
                    Icon::new(Lucide::Image)
                        .size(px(16.))
                        .text_color(muted.opacity(0.6)),
                )
                .into_any_element(),
        };
        h_flex()
            .id(("chat", u64::from_ne_bytes(id.to_ne_bytes())))
            .w_full()
            .gap_3()
            .px_4()
            .py_3()
            .items_start()
            .rounded(px(0.))
            .when(selected, |this| {
                this.bg(palette::selected_row(cx.theme().is_dark()))
            })
            .hover(|this| this.bg(cx.theme().secondary_hover))
            .on_click(cx.listener(move |this, _, _, cx| this.open_chat(id, cx)))
            .child(avatar)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .font_semibold()
                                    .truncate()
                                    .child(row.title.clone()),
                            )
                            .when(row.pin_index > 0 || row.muted, |this| {
                                this.child(
                                    h_flex()
                                        .flex_shrink_0()
                                        .gap_1()
                                        .items_center()
                                        .when(row.pin_index > 0, |this| {
                                            this.child(
                                                Icon::new(Lucide::Pin)
                                                    .size(px(14.))
                                                    .text_color(muted),
                                            )
                                        })
                                        .when(row.muted, |this| {
                                            this.child(
                                                Icon::new(Lucide::BellOff)
                                                    .size(px(14.))
                                                    .text_color(muted),
                                            )
                                        }),
                                )
                            })
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(short_time(row.time)),
                            ),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .gap_2()
                            .items_center()
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .items_center()
                                    .gap_1p5()
                                    .when_some(preview_icon, |this, icon| {
                                        this.child(
                                            Icon::new(icon)
                                                .size(px(15.))
                                                .flex_shrink_0()
                                                .text_color(preview_color),
                                        )
                                    })
                                    .when(show_preview_line, |this| {
                                        this.child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .text_sm()
                                                .text_color(preview_color)
                                                .truncate()
                                                .child(preview_text),
                                        )
                                    }),
                            )
                            .when(show_thumb, |this| {
                                this.child(
                                    div()
                                        .relative()
                                        .size(px(40.))
                                        .flex_shrink_0()
                                        .rounded(px(8.))
                                        .overflow_hidden()
                                        .child(thumb_inner)
                                        .when(row.preview_kind == PreviewKind::Video, |this| {
                                            this.child(
                                                h_flex()
                                                    .absolute()
                                                    .inset_0()
                                                    .items_center()
                                                    .justify_center()
                                                    .child(
                                                        div()
                                                            .size(px(20.))
                                                            .rounded_full()
                                                            .bg(gpui_kit::black().opacity(0.45))
                                                            .flex()
                                                            .items_center()
                                                            .justify_center()
                                                            .child(
                                                                Icon::new(Lucide::Play)
                                                                    .size(px(12.))
                                                                    .text_color(gpui_kit::white()),
                                                            ),
                                                    ),
                                            )
                                        }),
                                )
                            })
                            .when_some(unread_badge_label(row.unread), |this, label| {
                                let is_muted = row.muted;
                                let dark = cx.theme().is_dark();
                                this.child(
                                    div()
                                        .flex_shrink_0()
                                        .min_w(px(20.))
                                        .h(px(20.))
                                        .px(px(6.))
                                        .rounded_full()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .bg(if is_muted {
                                            muted.opacity(0.2)
                                        } else {
                                            palette::brand(dark)
                                        })
                                        .text_color(if is_muted {
                                            muted
                                        } else {
                                            cx.theme().primary_foreground
                                        })
                                        .text_xs()
                                        .font_semibold()
                                        .child(label),
                                )
                            }),
                    ),
            )
    }

    /// The right-click menu of a chat: pin, mute, mark unread, leave or delete.
    fn chat_menu(
        &self,
        row: &ChatRow,
        cx: &mut Context<Self>,
    ) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
        let view = cx.entity().downgrade();
        let chat_id = row.id;
        let pinned = row.pin_index > 0;
        let muted = row.muted;
        let unread = row.unread;
        let kind = row.kind;
        let peer = self
            .contacts
            .iter()
            .find(|c| c.chat_id == Some(chat_id))
            .map(|c| (c.id, c.blocked));
        let message_id = self.histories.get(&chat_id).and_then(|h| {
            h.messages
                .iter()
                .rev()
                .find(|m| m.id != 0 && m.delivery == Delivery::Sent)
                .map(|m| m.id)
        });
        move |menu, _, _| {
            let view_pin = view.clone();
            let view_mute = view.clone();
            let mut menu = menu
                .item(
                    PopupMenuItem::new(if pinned {
                        "Открепить"
                    } else {
                        "Закрепить"
                    })
                    .on_click(move |_, _, cx| {
                        let _ = view_pin.update(cx, |this, cx| {
                            this.send(
                                UiCommand::SetPinned {
                                    chat_id,
                                    pinned: !pinned,
                                },
                                cx,
                            );
                        });
                    }),
                )
                .item(
                    PopupMenuItem::new(if muted {
                        "Включить звук"
                    } else {
                        "Выключить звук"
                    })
                    .on_click(move |_, _, cx| {
                        let _ = view_mute.update(cx, |this, cx| {
                            this.send(
                                UiCommand::SetMuted {
                                    chat_id,
                                    muted: !muted,
                                },
                                cx,
                            );
                        });
                    }),
                );
            if unread == 0 {
                let view_unread = view.clone();
                menu = menu.item(PopupMenuItem::new("Пометить непрочитанным").on_click(
                    move |_, _, cx| {
                        let _ = view_unread.update(cx, |this, cx| {
                            this.send(
                                UiCommand::MarkUnread {
                                    chat_id,
                                    message_id,
                                },
                                cx,
                            );
                        });
                    },
                ));
            }
            let view_archive = view.clone();
            menu = menu.item(PopupMenuItem::new("В архив").on_click(move |_, _, cx| {
                let _ = view_archive.update(cx, |this, cx| this.archive_chat(chat_id, cx));
            }));
            let view_clear = view.clone();
            menu = menu.item(PopupMenuItem::new("Стереть переписку").on_click(
                move |_, window, cx| {
                    let _ = view_clear
                        .update(cx, |this, cx| this.ask_clear_history(chat_id, window, cx));
                },
            ));
            if let Some((contact_id, blocked)) = peer {
                let view_block = view.clone();
                menu = menu.separator().item(
                    PopupMenuItem::new(if blocked {
                        "Разблокировать"
                    } else {
                        "Заблокировать"
                    })
                    .danger()
                    .icon(Icon::new(IconName::Ban))
                    .on_click(move |_, _, cx| {
                        let _ = view_block.update(cx, |this, cx| {
                            this.set_contact_blocked(contact_id, !blocked, cx)
                        });
                    }),
                );
            }
            if !matches!(kind, ChatKind::Saved) {
                let view_remove = view.clone();
                let leave = matches!(kind, ChatKind::Group | ChatKind::Channel);
                menu = menu.separator().item(
                    PopupMenuItem::new(if leave {
                        "Выйти"
                    } else {
                        "Удалить чат"
                    })
                    .danger()
                    .icon(Icon::new(Lucide::Trash))
                    .on_click(move |_, window, cx| {
                        let _ = view_remove.update(cx, |this, cx| {
                            this.ask_remove(chat_id, leave, window, cx);
                        });
                    }),
                );
            }
            menu
        }
    }

    /// Confirm leaving a group or channel, or deleting a dialog for ourselves.
    fn ask_remove(
        &mut self,
        chat_id: i64,
        leave: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let view = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, cx| {
            let confirm = {
                let view = view.clone();
                move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                    let _ = view.update(cx, |this, cx| {
                        this.send(
                            if leave {
                                UiCommand::LeaveChat(chat_id)
                            } else {
                                UiCommand::DeleteChat(chat_id)
                            },
                            cx,
                        );
                    });
                    window.close_dialog(cx);
                }
            };
            dialog
                .w(px(440.))
                .title(if leave {
                    "Выйти из чата?"
                } else {
                    "Удалить чат?"
                })
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(if leave {
                            "Чат пропадёт из списка. У остальных участников он останется."
                        } else {
                            "Чат пропадёт только у вас."
                        }),
                )
                .footer(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .justify_end()
                        .child(
                            Button::new("chat-remove-cancel")
                                .ghost()
                                .label("Отмена")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("chat-remove-confirm")
                                .danger()
                                .label(if leave {
                                    "Выйти"
                                } else {
                                    "Удалить"
                                })
                                .on_click(confirm),
                        ),
                )
        });
    }

    /// Link cards under the text: server `SHARE` cards, or — when the server attached none —
    /// one `LINK_INFO` card for the first `max.ru` link that has a ready preview.
    fn share_cards(&self, m: &MessageRow) -> Vec<Attachment> {
        pick_link_cards(&m.attachments, &link_info_urls(m), &self.link_cards)
    }

    /// One link card. A left click opens the address the way a link in the text does.
    fn share_card(
        &self,
        message_key: u64,
        index: usize,
        card: &Attachment,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Attachment::Share {
            url,
            title,
            description,
            host,
            image,
            sensitive,
        } = card
        else {
            return div().into_any_element();
        };
        let shown_host = if host.is_empty() {
            rich::host_of(url)
        } else {
            host.clone()
        };
        let heading = if title.is_empty() {
            shown_host.clone()
        } else {
            title.clone()
        };
        let revealed = image
            .as_ref()
            .is_some_and(|u| self.shown_sensitive.contains(u));
        let show_image = image.as_ref().is_some_and(|_| !*sensitive || revealed);
        let link = rich::Link {
            range: 0..0,
            url: url.clone(),
            hidden: !rich::same_host(&shown_host, url),
        };
        let dark = cx.theme().is_dark();
        let id = message_key.wrapping_add(index as u64);
        let open = link.clone();
        v_flex()
            .w_full()
            .max_w(px(SHARE_CARD_W))
            .rounded(px(12.))
            .overflow_hidden()
            .bg(cx.theme().foreground.opacity(0.045))
            .border_1()
            .border_color(cx.theme().foreground.opacity(0.08))
            .when(show_image, |this| {
                let url = image.clone().unwrap_or_default();
                let link = link.clone();
                this.child(
                    div()
                        .id(("share-img", id))
                        .w_full()
                        .h(px(SHARE_IMG_H))
                        .overflow_hidden()
                        .bg(cx.theme().foreground.opacity(0.06))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_link(&link, window, cx);
                        }))
                        .child(self.share_image(&url, cx)),
                )
            })
            .when(*sensitive && !revealed && image.is_some(), |this| {
                let url = image.clone().unwrap_or_default();
                this.child(
                    h_flex()
                        .w_full()
                        .px_3()
                        .pt_2()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child("Изображение скрыто"),
                        )
                        .child(
                            Button::new(("share-show", id))
                                .xsmall()
                                .ghost()
                                .label("Показать")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.shown_sensitive.insert(url.clone());
                                    this.request_images(vec![url.clone()]);
                                    cx.notify();
                                })),
                        ),
                )
            })
            .child(
                v_flex()
                    .id(("share", id))
                    .w_full()
                    .px_3()
                    .py(px(10.))
                    .gap(px(3.))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_link(&open, window, cx);
                    }))
                    .child(div().text_sm().font_semibold().line_clamp(2).child(heading))
                    .when(!description.is_empty(), |this| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().foreground.opacity(0.78))
                                .line_clamp(2)
                                .child(description.clone()),
                        )
                    })
                    .when(!shown_host.is_empty(), |this| {
                        this.child(
                            div()
                                .text_xs()
                                .font_medium()
                                .text_color(palette::link(dark))
                                .truncate()
                                .child(shown_host),
                        )
                    }),
            )
            .into_any_element()
    }

    /// The picture on a link card, or a placeholder while it loads.
    fn share_image(&self, url: &str, cx: &mut Context<Self>) -> AnyElement {
        match self.images.get(url) {
            Some(ImageState::Ready(image)) => img(image.clone())
                .w_full()
                .h(px(SHARE_IMG_H))
                .aspect_ratio(SHARE_CARD_W / SHARE_IMG_H)
                .object_fit(ObjectFit::Cover)
                .into_any_element(),
            state => div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .text_color(cx.theme().foreground.opacity(0.65))
                .child(match state {
                    Some(ImageState::Failed) => "Изображение не загрузилось",
                    _ => "Загрузка…",
                })
                .into_any_element(),
        }
    }

    /// A synthetic voice waveform: deterministic bar heights from the audio id and length,
    /// so the bubble reads as a voice message and the same message always looks the same.
    fn audio_waveform(&self, seed: i64, duration_ms: i64, dark: bool) -> Div {
        let secs = (duration_ms.max(0) / 1000).clamp(1, 45) as f32;
        let width = (140. + secs * 6.5).min(250.);
        let count = ((width / 4.).round() as usize).max(12);
        let phase = (seed.rem_euclid(1000) as f32) * 0.09;
        let mut state = (seed as u64)
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let mut bars = h_flex().items_center().gap(px(2.)).h(px(22.));
        for i in 0..count {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let noise = ((state >> 33) as f32) / ((1u64 << 31) as f32);
            let envelope = 0.55 + 0.45 * ((i as f32 * 0.62 + phase).sin());
            let height = 4. + (noise * envelope * 18.).min(18.);
            bars = bars.child(
                div()
                    .w(px(2.))
                    .h(px(height))
                    .rounded_full()
                    .bg(palette::link(dark).opacity(if dark { 0.5 } else { 0.32 })),
            );
        }
        bars
    }

    /// Optional channel view count, time, "edited", delivery tick and status at the
    /// bottom-right corner of a bubble. Views are passed only for channel posts.
    fn bubble_meta(
        m: &MessageRow,
        views: Option<i32>,
        read: bool,
        status: &str,
        dark: bool,
        muted: Hsla,
        cx: &App,
    ) -> Div {
        let tick = delivery_tick(m.out, m.delivery, read);
        h_flex()
            .flex_shrink_0()
            .h(px(16.))
            .items_center()
            .gap_1()
            .when_some(views, |this, views| {
                this.child(
                    h_flex()
                        .items_center()
                        .gap(px(3.))
                        .child(Icon::new(Lucide::Eye).size(px(14.)).text_color(muted))
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child(crate::format::compact_views(views)),
                        ),
                )
            })
            .child(div().text_xs().text_color(muted).child(format!(
                "{}{}",
                if m.edited { "изменено · " } else { "" },
                clock(m.time)
            )))
            .when(tick != DeliveryTick::None, |this| {
                this.child(delivery_tick_icon(tick, dark))
            })
            .when(!status.is_empty(), |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(if m.delivery == Delivery::Failed {
                            cx.theme().danger
                        } else {
                            muted
                        })
                        .child(status.to_string()),
                )
            })
    }

    fn attachment_view(
        &self,
        chat_id: i64,
        m: &MessageRow,
        a: &Attachment,
        meta: Option<AnyElement>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let index = m
            .attachments
            .iter()
            .position(|item| std::ptr::eq(item, a))
            .unwrap_or(0);
        match a {
            Attachment::Photo { url, .. } | Attachment::Sticker { url } => {
                let sticker = matches!(a, Attachment::Sticker { .. });
                let (w, h) = match a {
                    Attachment::Photo { width, height, .. } if *width > 0 && *height > 0 => {
                        let w = (*width as f32).min(320.0);
                        (w, w * (*height as f32) / (*width as f32))
                    }
                    _ if sticker => (160.0, 160.0),
                    _ => (320.0, 210.0),
                };
                match self.images.get(url) {
                    Some(ImageState::Ready(image)) => img(image.clone())
                        .w(px(w))
                        .h(px(h))
                        .rounded(cx.theme().radius_lg)
                        .object_fit(ObjectFit::Contain)
                        .into_any_element(),
                    state => div()
                        .w(px(w))
                        .h(px(h))
                        .rounded(cx.theme().radius_lg)
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(cx.theme().muted)
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(match state {
                            Some(ImageState::Failed) => "Фото не загрузилось",
                            _ => "Загрузка фото…",
                        })
                        .into_any_element(),
                }
            }
            Attachment::Audio {
                audio_id,
                token,
                duration,
                url,
            } => {
                let message_id = m.id;
                let audio_id = *audio_id;
                let token = token.clone();
                let url = url.clone();
                let key = (chat_id, message_id);
                let transcript = self.transcripts.get(&key);
                let text = transcript.and_then(|(text, _)| text.clone());
                let has_text = text.is_some();
                let status = transcript.map(|(_, status)| *status);
                let in_flight = self.transcribing.contains(&key);
                let open = self.transcript_open.contains(&key);
                let ui_state = transcribe::state(in_flight, has_text, open, transcript.is_some());
                let label = transcribe::button_label(ui_state);
                let hint = transcribe::hint(ui_state, status);
                let dark = cx.theme().is_dark();
                let link = palette::link(dark);
                let button_bg = if ui_state == TranscribeUi::Open {
                    link.opacity(0.18)
                } else {
                    link.opacity(0.11)
                };
                let icon: AnyElement = match ui_state {
                    TranscribeUi::Loading => Spinner::new().xsmall().color(link).into_any_element(),
                    TranscribeUi::Open => Icon::new(Lucide::ChevronUp)
                        .size_3()
                        .text_color(link)
                        .into_any_element(),
                    TranscribeUi::Collapsed => Icon::new(Lucide::ChevronDown)
                        .size_3()
                        .text_color(link)
                        .into_any_element(),
                    TranscribeUi::Failed => Icon::new(Lucide::RotateCcw)
                        .size_3()
                        .text_color(link)
                        .into_any_element(),
                    TranscribeUi::Idle => Icon::new(Lucide::FileText)
                        .size_3()
                        .text_color(link)
                        .into_any_element(),
                };
                let transcribe_button = (message_id != 0).then(|| {
                    Button::new((
                        "audio-transcribe",
                        u64::from_ne_bytes(m.id.to_ne_bytes()).wrapping_add(index as u64),
                    ))
                    .small()
                    .ghost()
                    .h(px(26.))
                    .px_2()
                    .rounded(px(8.))
                    .bg(button_bg)
                    .disabled(in_flight)
                    .tooltip(label)
                    .child(
                        h_flex().gap_1p5().items_center().child(icon).child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .text_color(link)
                                .child(label),
                        ),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if has_text {
                            this.toggle_transcript(key, cx);
                        } else {
                            this.transcribe_audio(chat_id, message_id, audio_id, cx);
                        }
                    }))
                });
                let waveform = self.audio_waveform(audio_id, *duration, dark);
                let top = h_flex().items_center().gap_2().child(waveform);
                let bottom = h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .font_medium()
                            .text_color(link)
                            .child(media_duration(*duration)),
                    )
                    .when_some(meta, |this, meta| this.child(meta));
                let row = h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        Button::new((
                            "audio-play",
                            u64::from_ne_bytes(m.id.to_ne_bytes()).wrapping_add(index as u64),
                        ))
                        .primary()
                        .rounded_full()
                        .w(px(36.))
                        .h(px(36.))
                        .flex_shrink_0()
                        .tooltip("Слушать")
                        .child(div().text_size(px(14.)).child("▶"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.play_audio(
                                chat_id,
                                message_id,
                                audio_id,
                                token.clone(),
                                url.clone(),
                                cx,
                            )
                        })),
                    )
                    .child(v_flex().min_w_0().gap(px(2.)).child(top).child(bottom));

                // The transcript text lives in `self.transcripts` even while hidden, so
                // `MotionReveal` plays both expand and collapse smoothly and reverses mid-flight.
                let show_text = has_text && open;
                let reveal =
                    motion::presence((row_key(m), "transcript-reveal"), show_text, window, cx);
                {
                    let mut last = self.transcript_last_progress.borrow_mut();
                    let changed = last
                        .get(&key)
                        .is_none_or(|prev| (prev - reveal.progress).abs() > f32::EPSILON);
                    if changed {
                        last.insert(key, reveal.progress);
                        self.transcript_dirty.borrow_mut().insert(key);
                    } else if !matches!(
                        reveal.status,
                        MotionStatus::Delayed | MotionStatus::Running
                    ) {
                        last.remove(&key);
                    }
                }
                let key_id = row_key(m);
                let mut block = v_flex().w_full().gap_2().child(row);
                if transcribe_button.is_some() {
                    block = block.child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .gap_2()
                            .when_some(transcribe_button, |this, b| this.child(b))
                            .when_some(hint, |this, text| {
                                this.child(
                                    div()
                                        .text_xs()
                                        .text_color(if status == Some(3) {
                                            cx.theme().muted_foreground
                                        } else {
                                            cx.theme().danger
                                        })
                                        .child(text),
                                )
                            }),
                    );
                } else if let Some(hint) = hint {
                    block = block.child(div().text_xs().text_color(cx.theme().danger).child(hint));
                }
                block = block.when(reveal.should_render(), |this| {
                    let fg = palette::bubble(m.out, dark).fg;
                    let card = div()
                        .w_full()
                        .px_3()
                        .py_2()
                        .rounded(px(10.))
                        .bg(link.opacity(if dark { 0.10 } else { 0.07 }))
                        .child(
                            div()
                                .w_full()
                                .text_sm()
                                .text_color(fg.opacity(0.92))
                                .child(text.unwrap_or_default()),
                        )
                        .into_any_element();
                    this.child(motion::reveal(
                        ("transcript-reveal", key_id),
                        reveal.progress,
                        card,
                    ))
                });
                block.into_any_element()
            }
            Attachment::File {
                file_id,
                name,
                size,
            } => {
                let (message_id, file_id, name_c) = (m.id, *file_id, name.clone());
                let link = palette::link(cx.theme().is_dark());
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(
                        div()
                            .size(px(40.))
                            .rounded(px(10.))
                            .bg(link.opacity(0.12))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                Icon::new(file_icon_for(name))
                                    .size(px(22.))
                                    .text_color(link),
                            ),
                    )
                    .child(
                        v_flex()
                            .min_w_0()
                            .child(div().font_medium().truncate().child(name.clone()))
                            .child(div().text_xs().opacity(0.7).child(human_size(*size))),
                    )
                    .when(message_id != 0, |this| {
                        this.child(
                            Button::new((
                                "download",
                                u64::from_ne_bytes(m.id.to_ne_bytes()).wrapping_add(index as u64),
                            ))
                            .small()
                            .label("Скачать")
                            .on_click(cx.listener(
                                move |this, _, _, _| {
                                    let _ = this.commands.send(UiCommand::DownloadFile {
                                        chat_id,
                                        message_id,
                                        file_id,
                                        name: name_c.clone(),
                                    });
                                },
                            )),
                        )
                    })
                    .into_any_element()
            }
            _ => div().into_any_element(),
        }
    }

    /// Put the unread count into the window title and the tray when it changes.
    fn sync_unread(&mut self, window: &mut Window) {
        let total: i32 = match &self.screen {
            Screen::Main { chats, .. } => chats.iter().map(|c| c.unread.max(0)).sum(),
            _ => 0,
        };
        if self.shown_unread == Some(total) {
            return;
        }
        self.shown_unread = Some(total);
        let title = if total > 0 {
            format!("({total}) {}", self.title)
        } else {
            self.title.to_string()
        };
        window.set_window_title(&title);
        self.desktop.set_unread(total);
    }

    /// A message's text with its formatting, mentions and clickable links.
    /// Chips under a message, and the plate of emoji to add one.
    fn reaction_row(
        &self,
        chat_id: i64,
        m: &MessageRow,
        key: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let open = self.reaction_picker == Some((chat_id, m.id));
        let message_id = m.id;
        let fg = palette::bubble(m.out, cx.theme().is_dark()).fg;
        let accent = cx.theme().primary;
        let accent_fg = cx.theme().primary_foreground;
        // The plate belongs to this message and its palette never leaves the
        // view, so the reveal plays in both directions.
        let plate = motion::presence((key, "reaction-plate"), open, window, cx);
        v_flex()
            .w_full()
            .gap_1()
            .when(plate.should_render(), |this| {
                let palette = self.reaction_palette(chat_id);
                this.child(motion::reveal(
                    ("reaction-plate", key),
                    plate.progress,
                    h_flex()
                        .w_full()
                        .flex_wrap()
                        .gap_1()
                        .children(palette.into_iter().enumerate().map(|(i, emoji)| {
                            let chosen = emoji.clone();
                            Button::new(("plate", key.wrapping_add(i as u64)))
                                .small()
                                .ghost()
                                .h(px(34.))
                                .min_w(px(38.))
                                .px_2()
                                .rounded(px(10.))
                                .hover(|this| this.bg(cx.theme().secondary_hover))
                                .child(div().text_size(px(19.)).child(emoji))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_reaction(chat_id, message_id, &chosen);
                                    cx.notify();
                                }))
                        }))
                        .into_any_element(),
                ))
            })
            .when(!m.reactions.is_empty(), |this| {
                this.child(
                    h_flex()
                        .w_full()
                        .flex_wrap()
                        .gap_1()
                        .items_center()
                        .children(m.reactions.iter().enumerate().map(|(i, chip)| {
                            let emoji = chip.emoji.clone();
                            let mine = chip.mine;
                            Button::new(("chip", key.wrapping_add(20 + i as u64)))
                                .small()
                                .ghost()
                                .h(px(30.))
                                .px(px(10.))
                                .rounded_full()
                                .when(mine, |this| {
                                    this.selected(true).bg(accent).text_color(accent_fg)
                                })
                                .when(!mine, |this| this.bg(fg.opacity(0.10)).text_color(fg))
                                .child(div().text_size(px(16.)).child(chip.emoji.clone()))
                                .child(div().text_sm().font_medium().child(chip.count.to_string()))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_reaction(chat_id, message_id, &emoji);
                                    cx.notify();
                                }))
                        })),
                )
            })
            .into_any_element()
    }

    /// A centered card with the people who reacted, shown from the message menu.
    fn reaction_people_overlay(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let (_, people) = self.reaction_people.as_ref()?;
        let mut rows = v_flex().gap_1();
        for (name, emoji) in people {
            rows = rows.child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .gap_3()
                    .child(div().text_sm().truncate().child(name.clone()))
                    .child(div().text_sm().child(emoji.clone())),
            );
        }
        Some(
            div()
                .id("reaction-people-backdrop")
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                // The card arrives once and leaves the moment its data is gone,
                // so only the entrance plays.
                .opacity(motion::enter(
                    (self.reaction_people_gen, "reaction-people-fade"),
                    window,
                    cx,
                ))
                .bg(gpui_kit::black().opacity(0.35))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.reaction_people = None;
                    cx.notify();
                }))
                .child(
                    v_flex()
                        .id("reaction-people-card")
                        .w(px(360.))
                        .max_h(px(420.))
                        .overflow_y_scroll()
                        .p_5()
                        .gap_3()
                        .rounded(cx.theme().radius)
                        .border_1()
                        .border_color(cx.theme().border)
                        .bg(cx.theme().popover)
                        .text_color(cx.theme().foreground)
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .child(div().text_lg().font_semibold().child("Кто реагировал"))
                        .child(rows)
                        .child(
                            h_flex().w_full().justify_end().child(
                                Button::new("reaction-people-close")
                                    .ghost()
                                    .label("Закрыть")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.reaction_people = None;
                                        cx.notify();
                                    })),
                            ),
                        ),
                )
                .into_any_element(),
        )
    }

    fn rich_text(&self, m: &MessageRow, key: u64, cx: &mut Context<Self>) -> AnyElement {
        if m.marks
            .iter()
            .any(|mark| matches!(mark.kind, rich::MarkKind::Animoji { .. }))
        {
            return self.with_animoji(m, key, cx);
        }
        self.styled_text(&m.text, &m.marks, key, cx)
    }

    /// The message text with an animated emoji drawn in place of its characters.
    fn with_animoji(&self, m: &MessageRow, key: u64, cx: &mut Context<Self>) -> AnyElement {
        let mut row = h_flex().flex_wrap().items_end().gap_1();
        for (i, part) in rich::pieces(m.text.len(), &m.marks).into_iter().enumerate() {
            match part {
                rich::Piece::Text(range) if !m.text[range.clone()].is_empty() => {
                    let text = m.text[range.clone()].to_string();
                    let marks = rich::marks_in(&m.marks, range);
                    row = row.child(self.styled_text(
                        &text,
                        &marks,
                        key.wrapping_add(i as u64 + 1),
                        cx,
                    ));
                }
                rich::Piece::Animoji { range, url } => {
                    let fallback = m.text[range].to_string();
                    row = row.child(self.animoji_view(&url, &fallback));
                }
                rich::Piece::Text(_) => {}
            }
        }
        row.into_any_element()
    }

    fn animoji_view(&self, url: &str, fallback: &str) -> AnyElement {
        let now = Instant::now();
        let frame = self.lotties.get(url).and_then(|state| match state {
            LottieState::Ready(clip) => {
                clip.last_used.set(now);
                clip.frame(now)
            }
            _ => None,
        });
        match frame {
            Some(image) => img(image).w(px(28.)).h(px(28.)).into_any_element(),
            // The placeholder takes the same box as the frame, so a row keeps its
            // measured height once the Lottie frames arrive.
            None => div()
                .size(px(28.))
                .flex()
                .items_center()
                .justify_center()
                .text_sm()
                .child(fallback.to_string())
                .into_any_element(),
        }
    }

    fn styled_text(
        &self,
        text: &str,
        marks: &[rich::Mark],
        key: u64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if marks.is_empty() {
            return div().child(text.to_string()).into_any_element();
        }
        // Links and mentions are blue on both kinds of bubble, as in the reference;
        // monospaced runs sit on a faint tint of the text colour.
        let link_color = palette::link(cx.theme().is_dark());
        let mono_bg = cx.theme().foreground.opacity(0.08);
        let runs = rich::runs(text.len(), marks);
        let highlights: Vec<(std::ops::Range<usize>, HighlightStyle)> = runs
            .iter()
            .map(|(range, f)| {
                let underline = f.underline || f.link;
                (
                    range.clone(),
                    HighlightStyle {
                        font_weight: f.bold.then_some(FontWeight::BOLD),
                        font_style: (f.italic || f.quote).then_some(FontStyle::Italic),
                        underline: underline.then_some(UnderlineStyle {
                            thickness: px(1.),
                            ..UnderlineStyle::default()
                        }),
                        strikethrough: f.strike.then_some(StrikethroughStyle {
                            thickness: px(1.),
                            ..StrikethroughStyle::default()
                        }),
                        color: (f.link || f.mention).then_some(link_color),
                        background_color: f.mono.then_some(mono_bg),
                        fade_out: f.quote.then_some(0.2),
                    },
                )
            })
            .collect();
        let mono = cx.theme().mono_font_family.clone();
        let fonts: Vec<(std::ops::Range<usize>, SharedString)> = runs
            .iter()
            .filter(|(_, f)| f.mono)
            .map(|(range, _)| (range.clone(), mono.clone()))
            .collect();
        let styled = StyledText::new(text.to_string())
            .with_highlights(highlights)
            .with_font_family_overrides(fonts);
        let links = rich::links(marks);
        if links.is_empty() {
            return styled.into_any_element();
        }
        let ranges = links.iter().map(|l| l.range.clone()).collect();
        let view = cx.entity().downgrade();
        // InteractiveText treats any mouse button as a click. A right click is the message
        // menu, so it must not open the link. Capture runs before the text records the press.
        let right_click = Rc::new(Cell::new(false));
        let pressed_right = right_click.clone();
        let hover_links = links.clone();
        let text = InteractiveText::new(("text", key), styled)
            .on_click(ranges, move |ix, window, cx| {
                if right_click.get() {
                    return;
                }
                if let Some(link) = links.get(ix) {
                    let _ = view.update(cx, |this, cx| this.open_link(link, window, cx));
                }
            })
            .tooltip(move |ix, window, cx| {
                let link = hover_links.iter().find(|l| l.range.contains(&ix))?;
                if rich::opens_directly(&link.url, link.hidden) {
                    return None;
                }
                Some(Tooltip::new(link.url.clone()).build(window, cx))
            });
        div()
            .id(("links", key))
            .capture_any_mouse_down(move |event, _, _| {
                pressed_right.set(event.button != MouseButton::Left);
            })
            .child(text)
            .into_any_element()
    }

    /// Open a link in the browser. A link whose text hides where it leads, one with a login in
    /// front of the host, or one the client does not hand to the system, is shown in a dialog
    /// first.
    fn open_link(&mut self, link: &rich::Link, window: &mut Window, cx: &mut Context<Self>) {
        let url = link.url.trim().to_string();
        let web = rich::opens_externally(&url);
        let userinfo = rich::has_userinfo(&url);
        if rich::opens_directly(&url, link.hidden) {
            cx.open_url(&url);
            return;
        }
        let notice = if !web {
            "Клиент открывает только веб-страницы и почту. Адрес можно скопировать:"
        } else if userinfo {
            "В адресе указан логин перед сайтом. Проверьте, куда она ведёт:"
        } else {
            "Текст ссылки не совпадает с адресом. Проверьте, куда она ведёт:"
        };
        window.open_dialog(cx, move |dialog, _, cx| {
            let (open, copy) = (url.clone(), url.clone());
            dialog
                .w(px(480.))
                .title(if web {
                    "Открыть ссылку?"
                } else {
                    "Эта ссылка не открывается"
                })
                .child(
                    v_flex()
                        .gap_2()
                        .child(
                            div()
                                .text_sm()
                                .text_color(cx.theme().muted_foreground)
                                .child(notice),
                        )
                        .child(
                            div()
                                .w_full()
                                .text_sm()
                                .font_family(cx.theme().mono_font_family.clone())
                                .child(url.clone()),
                        ),
                )
                .footer(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .justify_end()
                        .child(
                            Button::new("link-cancel")
                                .ghost()
                                .label("Отмена")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("link-copy")
                                .outline()
                                .label("Копировать")
                                .on_click(move |_, window, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                                    window.close_dialog(cx);
                                }),
                        )
                        .when(web, |this| {
                            this.child(
                                Button::new("link-open")
                                    .primary()
                                    .label("Открыть")
                                    .on_click(move |_, window, cx| {
                                        cx.open_url(&open);
                                        window.close_dialog(cx);
                                    }),
                            )
                        }),
                )
        });
    }

    /// Act on tray clicks and on later starts of the client.
    fn poll_desktop(&mut self, cx: &mut Context<Self>) {
        let mut events = self.desktop.poll();
        if let Some(instance) = &self.instance {
            while instance.wakeups.try_recv().is_ok() {
                events.push(DesktopEvent::Show);
            }
        }
        for event in events {
            match event {
                DesktopEvent::Show => self.show_main_window(cx),
                DesktopEvent::Quit => cx.quit(),
            }
        }
    }

    /// Raise the window after a tray click, a notification click, or a second start.
    fn show_main_window(&self, cx: &mut Context<Self>) {
        let _ = self
            .window
            .update(cx, |_, window, _| desktop::reveal(window));
    }

    /// A system notification for a new incoming message, unless the user is looking at that
    /// chat or turned notifications off. One notification per chat: a newer one replaces it.
    fn notify_message(&self, chat_id: i64, message: &MessageRow, cx: &mut Context<Self>) {
        if !self.ui.notifications || message.out || message.delivery != Delivery::Sent {
            return;
        }
        let Screen::Main {
            chats, selected, ..
        } = &self.screen
        else {
            return;
        };
        let looking = self.window_active
            && self.section == Section::Chats
            && *selected == Some(chat_id)
            && desktop::window_visible();
        if looking {
            return;
        }
        let Some(chat) = chats.iter().find(|c| c.id == chat_id) else {
            return;
        };
        if chat.muted {
            return;
        }
        let (title, body) = notification_text(chat, message, self.ui.preview);
        cx.show_system_notification(SystemNotification {
            tag: format!("{NOTIFY_TAG}{chat_id}").into(),
            title: title.into(),
            body: body.into(),
            actions: Vec::new(),
        });
    }

    /// Open the full-screen viewer on the photo at `url`, with every loaded photo of the chat to
    /// page through.
    fn open_viewer(
        &mut self,
        chat_id: i64,
        url: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let photos: Vec<ViewerPhoto> = self
            .histories
            .get(&chat_id)
            .map(|h| h.messages.as_slice())
            .unwrap_or_default()
            .iter()
            .flat_map(|m| {
                m.attachments.iter().filter_map(move |a| match a {
                    Attachment::Photo { url, photo_id, .. } => Some(ViewerPhoto {
                        url: url.clone(),
                        photo_id: *photo_id,
                        time: m.time,
                        sender: if m.out {
                            "Вы".to_string()
                        } else {
                            m.sender.clone()
                        },
                    }),
                    _ => None,
                })
            })
            .collect();
        let index = photos.iter().position(|p| p.url == url).unwrap_or(0);
        self.viewer_gen = self.viewer_gen.wrapping_add(1);
        // Explicit click retries a failed load; an unloaded image is queued now.
        if matches!(self.images.get(url), Some(ImageState::Failed) | None) {
            self.images.remove(url);
            self.request_images(vec![url.to_string()]);
        }
        self.viewer = Some(Viewer::new(photos, index));
        self.menu_row = None;
        self.viewer_focus.focus(window, cx);
        cx.notify();
    }

    fn close_viewer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.viewer = None;
        if let Some((_, _, image)) = self.viewer_image.take() {
            // Release the decoded pixels from the window's image atlas.
            let _ = window.drop_image(image);
        }
        cx.notify();
    }

    /// Open the in-app player on one video of `chat_id`.
    fn open_video(
        &mut self,
        chat_id: i64,
        message_id: i64,
        info: VideoInfo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let VideoInfo {
            video_id,
            token,
            duration_ms,
        } = info;
        if self.viewer.is_some() {
            self.viewer = None;
            if let Some((_, _, image)) = self.viewer_image.take() {
                let _ = window.drop_image(image);
            }
        }
        self.video_gen = self.video_gen.wrapping_add(1);
        let session = self.video_gen;
        if let Some(image) = self.video_frame.take() {
            let _ = window.drop_image(image);
        }
        self.video_pending = None;
        let (sender, time) = self
            .histories
            .get(&chat_id)
            .and_then(|history| history.messages.iter().find(|m| m.id == message_id))
            .map(|m| {
                (
                    if m.out {
                        "Вы".to_string()
                    } else {
                        m.sender.clone()
                    },
                    m.time,
                )
            })
            .unwrap_or_else(|| (String::new(), 0));
        let when = zoned(time, &jiff::tz::TimeZone::system())
            .map(|z| z.strftime("%d.%m.%Y, %H:%M").to_string())
            .unwrap_or_default();
        let title = [sender.as_str(), when.as_str(), "Видео"]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" · ");
        self.video = Some(VideoView {
            session,
            chat_id,
            message_id,
            video_id,
            token: token.clone(),
            title,
            duration_ms: duration_ms.max(0),
            position_ms: 0,
            playing: true,
            muted: false,
            volume: 1.,
            loading: true,
            path: None,
            error: None,
            player: None,
            ended: false,
        });
        self.video_progress
            .update(cx, |progress, cx| progress.set(None, cx));
        // Replacing the player drops the old decoder; its file stays in the video cache.
        self.menu_row = None;
        self.video_focus.focus(window, cx);
        if video_id == 0 {
            if let Some(video) = &mut self.video {
                video.loading = false;
                video.playing = false;
                video.error = Some("У этого видео нет идентификатора".into());
            }
        } else if self
            .commands
            .send(UiCommand::LoadVideo {
                chat_id,
                message_id,
                video_id,
                token,
            })
            .is_err()
            && let Some(video) = &mut self.video
        {
            video.loading = false;
            video.playing = false;
            video.error = Some("Клиент не запущен".into());
        }
        cx.notify();
    }

    fn close_video(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(video) = &self.video {
            let _ = self.commands.send(UiCommand::CancelVideo {
                chat_id: video.chat_id,
                message_id: video.message_id,
            });
        }
        self.video = None;
        self.video_pending = None;
        self.video_progress
            .update(cx, |progress, cx| progress.set(None, cx));
        if let Some(image) = self.video_frame.take() {
            let _ = window.drop_image(image);
        }
        // The player is dropped with `self.video`: FFmpeg has closed the file by now. The file
        // itself belongs to the video cache and is evicted there by age and size.
        cx.notify();
    }

    /// Start (or restart) decoding at `start_ms` for the player in `session`.
    fn start_video_session(&mut self, session: u64, start_ms: i64, cx: &mut Context<Self>) {
        let Some(video) = &mut self.video else { return };
        if video.session != session {
            return;
        }
        let Some(path) = video.path.clone() else {
            return;
        };
        video.player = None;
        self.video_pending = None;
        let duration = video.duration_ms;
        let want_playing = video.playing;
        let (muted, volume) = (video.muted, video.volume);
        match video::Player::start(&path, start_ms, duration) {
            Ok((player, mut frames)) => {
                player.set_muted(muted);
                player.set_volume(volume);
                player.set_paused(!want_playing);
                video.player = Some(player);
                video.loading = true;
                video.ended = false;
                video.error = None;
                video.position_ms = start_ms;
                cx.spawn(async move |this, cx| {
                    let mut seen = 0u64;
                    while let Some(frame) = frames.recv().await {
                        seen += 1;
                        let updated = this.update(cx, |view, cx| {
                            let Some(video) = &mut view.video else { return };
                            if video.session != session {
                                return;
                            }
                            if let Some(player) = &video.player {
                                let reported = player.duration_ms();
                                if reported > 0 {
                                    video.duration_ms = reported;
                                }
                            }
                            view.video_pending = Some(frame);
                            cx.notify();
                        });
                        if updated.is_err() {
                            return;
                        }
                    }
                    let _ = this.update(cx, |view, cx| {
                        let Some(video) = &mut view.video else { return };
                        if video.session != session {
                            return;
                        }
                        video.loading = false;
                        if seen == 0 {
                            video.error = Some(
                                video
                                    .player
                                    .as_ref()
                                    .and_then(video::Player::error)
                                    .unwrap_or_else(|| "Видео не открылось".into()),
                            );
                            video.playing = false;
                        } else {
                            video.ended = true;
                            video.playing = false;
                            if video.duration_ms > 0 {
                                video.position_ms = video.duration_ms;
                            }
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
            Err(error) => {
                video.loading = false;
                video.playing = false;
                video.error = Some(error);
            }
        }
    }

    /// Take the newest decoded frame into the window's image atlas.
    fn video_image(&mut self, window: &mut Window) -> Option<Arc<RenderImage>> {
        if let Some(frame) = self.video_pending.take() {
            let video::Frame {
                width,
                height,
                rgba,
                position_ms,
            } = frame;
            if let Some(buffer) =
                image::ImageBuffer::<image::Rgba<u8>, Vec<u8>>::from_raw(width, height, rgba)
            {
                let image = Arc::new(RenderImage::new(vec![image::Frame::new(buffer)]));
                if let Some(old) = self.video_frame.replace(image) {
                    let _ = window.drop_image(old);
                }
            }
            if let Some(video) = &mut self.video {
                video.position_ms = position_ms;
                video.loading = false;
            }
        }
        self.video_frame.clone()
    }

    fn toggle_video(&mut self, cx: &mut Context<Self>) {
        let restart = {
            let Some(video) = &mut self.video else { return };
            if video.error.is_some() {
                return;
            }
            if video.ended {
                self.video_gen = self.video_gen.wrapping_add(1);
                let session = self.video_gen;
                video.session = session;
                video.ended = false;
                video.playing = true;
                video.position_ms = 0;
                Some(session)
            } else {
                video.playing = !video.playing;
                if let Some(player) = &video.player {
                    player.set_paused(!video.playing);
                }
                None
            }
        };
        if let Some(session) = restart {
            self.start_video_session(session, 0, cx);
        }
        cx.notify();
    }

    /// Seek to `at_ms`, restarting the decoders from there.
    fn seek_video_ms(&mut self, at_ms: i64, cx: &mut Context<Self>) {
        let restart = {
            let Some(video) = &mut self.video else { return };
            if video.path.is_none() || video.duration_ms <= 0 {
                return;
            }
            let at = at_ms.clamp(0, video.duration_ms);
            if at >= video.duration_ms {
                video.player = None;
                video.position_ms = video.duration_ms;
                video.ended = true;
                video.playing = false;
                video.loading = false;
                None
            } else {
                self.video_gen = self.video_gen.wrapping_add(1);
                let session = self.video_gen;
                video.session = session;
                video.position_ms = at;
                video.ended = false;
                video.loading = true;
                Some((session, at))
            }
        };
        if let Some((session, at)) = restart {
            self.start_video_session(session, at, cx);
        }
        cx.notify();
    }

    fn seek_video_fraction(&mut self, fraction: f32, cx: &mut Context<Self>) {
        let Some(video) = &self.video else { return };
        if video.duration_ms <= 0 {
            return;
        }
        let at = (f64::from(fraction.clamp(0., 1.)) * video.duration_ms as f64).round() as i64;
        self.seek_video_ms(at, cx);
    }

    fn toggle_video_muted(&mut self, cx: &mut Context<Self>) {
        let Some(video) = &mut self.video else { return };
        video.muted = !video.muted;
        if let Some(player) = &video.player {
            player.set_muted(video.muted);
        }
        cx.notify();
    }

    fn video_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = ev.keystroke.key.as_str();
        match key {
            "escape" => self.close_video(window, cx),
            "space" => self.toggle_video(cx),
            "m" => self.toggle_video_muted(cx),
            "left" | "right" => {
                let Some(video) = &self.video else { return };
                if video.duration_ms <= 0 {
                    return;
                }
                let by = if key == "left" { -5_000 } else { 5_000 };
                let at = (video.position_ms + by).clamp(0, video.duration_ms);
                self.seek_video_ms(at, cx);
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    /// The viewer's photo decoded and turned, decoded again only when the photo or the turn
    /// changes.
    fn viewer_frame(&mut self, window: &mut Window, cx: &App) -> Option<Arc<RenderImage>> {
        let v = self.viewer.as_ref()?;
        let photo = v.current()?;
        if let Some((url, turns, image)) = &self.viewer_image
            && *url == photo.url
            && *turns == v.turns
        {
            return Some(image.clone());
        }
        let Some(ImageState::Ready(source)) = self.images.get(&photo.url) else {
            return None;
        };
        let decoded = source.to_image_data(cx.svg_renderer()).ok()?;
        let size = decoded.size(0);
        let (w, h) = (
            u32::try_from(size.width.0).ok()?,
            u32::try_from(size.height.0).ok()?,
        );
        let (pixels, w, h) = rotate_pixels(decoded.as_bytes(0)?, w, h, v.turns);
        let buffer = image::ImageBuffer::<image::Rgba<u8>, Vec<u8>>::from_raw(w, h, pixels)?;
        let frame = Arc::new(RenderImage::new(vec![image::Frame::new(buffer)]));
        let (url, turns) = (photo.url.clone(), v.turns);
        if let Some((_, _, old)) = self.viewer_image.replace((url, turns, frame.clone())) {
            let _ = window.drop_image(old);
        }
        Some(frame)
    }

    /// Save the shown photo, as loaded, into the Downloads folder.
    fn save_viewed_photo(&mut self, cx: &mut Context<Self>) {
        let Some(v) = &mut self.viewer else { return };
        let Some(photo) = v.photos.get(v.index) else {
            return;
        };
        let Some(ImageState::Ready(image)) = self.images.get(&photo.url) else {
            return;
        };
        let turns = v.turns % 4;
        let stem = match photo.photo_id {
            Some(id) => format!("photo_{id}"),
            None => format!("photo_{}", photo.time),
        };
        let saved = if turns != 0 {
            image::load_from_memory(image.bytes())
                .ok()
                .and_then(|decoded| {
                    let rotated = match turns {
                        1 => decoded.rotate90(),
                        2 => decoded.rotate180(),
                        _ => decoded.rotate270(),
                    };
                    let mut png = Vec::new();
                    rotated
                        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
                        .ok()
                        .map(|()| (png, "png"))
                })
        } else {
            None
        };
        let result = if let Some((png, ext)) = saved {
            let name = format!("{stem}.{ext}");
            crate::backend::save_download(&name, &png)
        } else {
            let ext = match image.format() {
                ImageFormat::Png => "png",
                ImageFormat::Jpeg => "jpg",
                ImageFormat::Webp => "webp",
                ImageFormat::Gif => "gif",
                ImageFormat::Svg => "svg",
                ImageFormat::Bmp => "bmp",
                ImageFormat::Tiff => "tiff",
                ImageFormat::Ico => "ico",
                ImageFormat::Pnm => "ppm",
            };
            let name = format!("{stem}.{ext}");
            crate::backend::save_download(&name, image.bytes())
        };
        v.notice = Some(match result {
            Ok(path) => format!("Сохранено: {}", path.display()),
            Err(e) => format!("Не удалось сохранить: {e}"),
        });
        cx.notify();
    }

    fn viewer_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = ev.keystroke.key.as_str();
        if key == "escape" {
            self.close_viewer(window, cx);
            return;
        }
        let Some(v) = &mut self.viewer else { return };
        match key {
            "left" => v.step(-1),
            "right" => v.step(1),
            "=" | "+" => v.zoom_by(1),
            "-" => v.zoom_by(-1),
            "r" => v.rotate(),
            "0" => {
                v.zoom = 1.;
                v.pan = (0., 0.);
            }
            "s" if ev.keystroke.modifiers.control => {
                self.save_viewed_photo(cx);
                return;
            }
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// A round dark button of the viewer with a white icon.
    fn viewer_button(
        id: &'static str,
        icon: impl Into<Icon>,
        hint: &'static str,
        on_click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        div()
            .id(id)
            .p_2()
            .rounded_full()
            .hover(|this| this.bg(gpui_kit::white().opacity(0.14)))
            .tooltip(move |window, cx| Tooltip::new(hint).build(window, cx))
            .on_click(cx.listener(move |this, _, window, cx| on_click(this, window, cx)))
            .child(icon.into().size_5().text_color(gpui_kit::white()))
    }

    /// The full-screen viewer over the whole window: the photo, a toolbar with zoom, turning
    /// and saving, and arrows to page through the chat's photos.
    fn render_viewer(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        // Paging to a photo we have not fetched yet starts its load once (None -> Loading).
        if let Some(next_url) = self
            .viewer
            .as_ref()
            .and_then(|v| v.current())
            .map(|p| p.url.clone())
            .filter(|u| !self.images.contains_key(u))
        {
            self.request_images(vec![next_url]);
        }
        let frame = self.viewer_frame(window, cx);
        let viewport = window.viewport_size();
        let (vw, vh) = (f32::from(viewport.width), f32::from(viewport.height));
        const BAR: f32 = 56.;
        const SIDE: f32 = 72.;
        let area = ((vw - 2. * SIDE).max(100.), (vh - BAR - 24.).max(100.));
        let v = self.viewer.as_mut()?;
        let image_size = frame.as_ref().map_or((0., 0.), |f| {
            let s = f.size(0);
            (s.width.0 as f32, s.height.0 as f32)
        });
        let fit = fit_scale(image_size, area);
        // The zoom the pointer asked for travels to its target on the theme's
        // control spring, so steps taken in quick succession merge into one
        // motion instead of restarting a curve.
        let zoom = motion::zoom((self.viewer_gen, "viewer-zoom"), v.zoom, window, cx);
        let shown = (image_size.0 * fit * zoom, image_size.1 * fit * zoom);
        v.pan = clamp_pan(v.pan, shown, area);
        let left = SIDE + (area.0 - shown.0) / 2. + v.pan.0;
        let top = BAR + (area.1 - shown.1) / 2. + v.pan.1;
        let rect = (left, top, shown.0, shown.1);
        let draggable = shown.0 > area.0 + 0.5 || shown.1 > area.1 + 0.5;
        let percent = (fit * zoom * 100.).round();
        let count = v.photos.len();
        let (index, notice) = (v.index, v.notice.clone());
        let title = v.current().map_or_else(String::new, |p| {
            let when = zoned(p.time, &jiff::tz::TimeZone::system())
                .map(|z| z.strftime("%d.%m.%Y, %H:%M").to_string())
                .unwrap_or_default();
            [p.sender.as_str(), when.as_str()]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" · ")
        });
        let light = gpui_kit::white();
        let dim = light.opacity(0.65);
        let inside = move |x: f32, y: f32| {
            x >= rect.0 && x <= rect.0 + rect.2 && y >= rect.1 && y <= rect.1 + rect.3
        };
        let loading = self
            .viewer
            .as_ref()
            .and_then(|v| v.current())
            .is_some_and(|p| matches!(self.images.get(&p.url), None | Some(ImageState::Loading)));
        let photo = match frame {
            Some(frame) => img(frame)
                .absolute()
                .left(px(left))
                .top(px(top))
                .w(px(shown.0))
                .h(px(shown.1))
                .into_any_element(),
            None => div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .text_color(dim)
                .child(if loading {
                    "Загрузка фото…"
                } else {
                    "Фото не загрузилось"
                })
                .into_any_element(),
        };
        let arrow = |id: &'static str, icon: Lucide, by: isize, cx: &mut Context<Self>| {
            div()
                .id(id)
                .absolute()
                .top(px(BAR))
                .bottom_0()
                .w(px(SIDE))
                .flex()
                .items_center()
                .justify_center()
                .hover(|this| this.bg(light.opacity(0.06)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(v) = &mut this.viewer {
                        v.step(by);
                    }
                    cx.notify();
                }))
                .child(Icon::new(icon).size_8().text_color(light))
        };
        let toolbar = h_flex()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .h(px(BAR))
            .px_4()
            .gap_4()
            .items_center()
            .justify_between()
            .bg(gpui_kit::black().opacity(0.35))
            .child(
                v_flex()
                    .min_w_0()
                    .child(div().text_sm().text_color(light).truncate().child(title))
                    .child(div().text_xs().text_color(dim).truncate().child(
                        notice.unwrap_or_else(|| {
                            if count > 1 {
                                format!("{} из {count}", index + 1)
                            } else {
                                String::new()
                            }
                        }),
                    )),
            )
            .child(
                h_flex()
                    .gap_1()
                    .flex_shrink_0()
                    .items_center()
                    .child(Self::viewer_button(
                        "viewer-zoom-out",
                        Lucide::ZoomOut,
                        "Уменьшить (−)",
                        |this, _, _| {
                            if let Some(v) = &mut this.viewer {
                                v.zoom_by(-1);
                            }
                        },
                        cx,
                    ))
                    .child(
                        div()
                            .id("viewer-percent")
                            .w(px(56.))
                            .text_center()
                            .text_sm()
                            .text_color(light)
                            .tooltip(|window, cx| Tooltip::new("Вписать (0)").build(window, cx))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(v) = &mut this.viewer {
                                    v.zoom = 1.;
                                    v.pan = (0., 0.);
                                }
                                cx.notify();
                            }))
                            .child(format!("{percent}%")),
                    )
                    .child(Self::viewer_button(
                        "viewer-zoom-in",
                        Lucide::ZoomIn,
                        "Увеличить (+)",
                        |this, _, _| {
                            if let Some(v) = &mut this.viewer {
                                v.zoom_by(1);
                            }
                        },
                        cx,
                    ))
                    .child(Self::viewer_button(
                        "viewer-rotate",
                        Lucide::RotateCw,
                        "Повернуть (R)",
                        |this, _, _| {
                            if let Some(v) = &mut this.viewer {
                                v.rotate();
                            }
                        },
                        cx,
                    ))
                    .child(Self::viewer_button(
                        "viewer-save",
                        Lucide::Download,
                        "Скачать (Ctrl+S)",
                        |this, _, cx| this.save_viewed_photo(cx),
                        cx,
                    ))
                    .child(Self::viewer_button(
                        "viewer-close",
                        Lucide::X,
                        "Закрыть (Esc)",
                        |this, window, cx| this.close_viewer(window, cx),
                        cx,
                    )),
            );
        Some(
            div()
                .id("viewer")
                .absolute()
                .inset_0()
                // The viewer arrives once, when its photos are ready; the whole
                // surface fades in over the theme's normal duration.
                .opacity(motion::enter((self.viewer_gen, "viewer-fade"), window, cx))
                .bg(gpui_kit::black().opacity(0.96))
                .track_focus(&self.viewer_focus)
                .on_key_down(cx.listener(Self::viewer_key))
                .on_scroll(cx.listener(|this, ev: &ScrollEvent, _, cx| {
                    let dy = f32::from(ev.delta.pixel_delta(px(20.)).y);
                    if let Some(v) = &mut this.viewer
                        && dy.abs() > 0.5
                    {
                        v.zoom_by(if dy > 0. { 1 } else { -1 });
                        cx.notify();
                    }
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                        let (x, y) = (f32::from(ev.position.x), f32::from(ev.position.y));
                        let in_area = y > BAR && x > SIDE && x < vw - SIDE;
                        if inside(x, y) {
                            if draggable && let Some(v) = &mut this.viewer {
                                v.drag = Some((x, y));
                            }
                        } else if in_area {
                            // A click on the dark backdrop closes the viewer.
                            this.close_viewer(window, cx);
                        }
                    }),
                )
                .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                    let Some(v) = &mut this.viewer else { return };
                    let Some((lx, ly)) = v.drag else { return };
                    if ev.pressed_button != Some(MouseButton::Left) {
                        v.drag = None;
                        return;
                    }
                    let (x, y) = (f32::from(ev.position.x), f32::from(ev.position.y));
                    v.pan = (v.pan.0 + x - lx, v.pan.1 + y - ly);
                    v.drag = Some((x, y));
                    cx.notify();
                }))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, _, _, _| {
                        if let Some(v) = &mut this.viewer {
                            v.drag = None;
                        }
                    }),
                )
                .child(photo)
                .when(index > 0, |this| {
                    this.child(arrow("viewer-prev", Lucide::ChevronLeft, -1, cx).left_0())
                })
                .when(index + 1 < count, |this| {
                    this.child(arrow("viewer-next", Lucide::ChevronRight, 1, cx).right_0())
                })
                .child(toolbar)
                .when(draggable, |this| this.cursor_grab()),
        )
    }

    /// The in-app video player over the whole window: the picture, a progress track, play,
    /// sound and close controls. Frames come from [`crate::video::Player`] already paced.
    fn render_video(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        let viewport = window.viewport_size();
        let (vw, vh) = (f32::from(viewport.width), f32::from(viewport.height));
        const TOP: f32 = 56.;
        const BOTTOM: f32 = 72.;
        const SIDE: f32 = 48.;
        let frame = self.video_image(window);
        let video = self.video.as_ref()?;
        let light = gpui_kit::white();
        let dim = light.opacity(0.65);
        let title = video.title.clone();
        let duration = video.duration_ms.max(0);
        let position = video.position_ms.clamp(0, duration);
        let playing = video.playing && !video.loading && video.error.is_none() && !video.ended;
        let muted = video.muted;
        let loading = video.loading;
        let error = video.error.clone();
        let path = video.path.clone();
        let (v_chat, v_msg, v_vid, v_tok) = (
            video.chat_id,
            video.message_id,
            video.video_id,
            video.token.clone(),
        );
        let v_path = path.clone();
        let fraction = if duration > 0 {
            position as f32 / duration as f32
        } else {
            0.
        };
        let area = ((vw - 2. * SIDE).max(100.), (vh - TOP - BOTTOM).max(100.));
        let image_size = frame.as_ref().map_or((0., 0.), |image| {
            let size = image.size(0);
            (size.width.0 as f32, size.height.0 as f32)
        });
        let fit = fit_scale(image_size, area);
        let (shown_w, shown_h) = (image_size.0 * fit, image_size.1 * fit);
        let left = SIDE + (area.0 - shown_w) / 2.;
        let top = TOP + (area.1 - shown_h) / 2.;
        let content = if let Some(error) = error {
            let mut text = v_flex()
                .max_w(px(560.))
                .items_center()
                .gap_3()
                .child(
                    div()
                        .text_lg()
                        .font_semibold()
                        .text_color(light)
                        .child("Видео не открылось"),
                )
                .child(div().text_sm().text_center().text_color(dim).child(error));
            if let Some(path) = path {
                text = text.child(
                    div()
                        .id("video-external")
                        .px_4()
                        .py_2()
                        .rounded_full()
                        .bg(light.opacity(0.14))
                        .text_sm()
                        .text_color(light)
                        .cursor_pointer()
                        .hover(|this| this.bg(light.opacity(0.22)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Err(e) = video::open_external(&path)
                                && let Some(video) = &mut this.video
                            {
                                video.error = Some(format!("Не удалось открыть: {e}"));
                            }
                            cx.notify();
                        }))
                        .child("Открыть в системном плеере"),
                );
            }
            div()
                .absolute()
                .top(px(TOP))
                .bottom(px(BOTTOM))
                .left_0()
                .right_0()
                .flex()
                .items_center()
                .justify_center()
                .child(text)
                .into_any_element()
        } else if let Some(frame) = frame {
            div()
                .id("video-picture")
                .absolute()
                .left(px(left))
                .top(px(top))
                .w(px(shown_w))
                .h(px(shown_h))
                .on_click(cx.listener(|this, _, _, cx| this.toggle_video(cx)))
                .child(img(frame).size_full())
                .into_any_element()
        } else {
            div().into_any_element()
        };
        let loading_overlay = if loading {
            Some(
                div()
                    .absolute()
                    .top(px(TOP))
                    .bottom(px(BOTTOM))
                    .left_0()
                    .right_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        v_flex()
                            .items_center()
                            .px_5()
                            .py_4()
                            .rounded(cx.theme().radius_tokens().lg)
                            .bg(gpui_kit::black().opacity(0.55))
                            .child(self.video_progress.clone()),
                    ),
            )
        } else {
            None
        };
        let track_width = (vw - 2. * SIDE).max(100.);
        let top_bar = h_flex()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .h(px(TOP))
            .px_4()
            .gap_4()
            .items_center()
            .justify_between()
            .bg(gpui_kit::black().opacity(0.35))
            .child(
                div()
                    .min_w_0()
                    .text_sm()
                    .text_color(light)
                    .truncate()
                    .child(title),
            )
            .child(
                h_flex()
                    .gap_1()
                    .items_center()
                    .child(Self::viewer_button(
                        "video-save",
                        Lucide::Download,
                        "Сохранить видео в «Загрузки»",
                        move |this, _, cx| {
                            if this
                                .commands
                                .send(UiCommand::SaveVideo {
                                    chat_id: v_chat,
                                    message_id: v_msg,
                                    video_id: v_vid,
                                    token: v_tok.clone(),
                                    local_path: v_path.clone(),
                                })
                                .is_ok()
                            {
                                if matches!(this.screen, Screen::Main { .. }) {
                                    this.show_toast("Сохраняем видео…".into(), cx);
                                }
                                cx.notify();
                            }
                        },
                        cx,
                    ))
                    .child(Self::viewer_button(
                        "video-close",
                        Lucide::X,
                        "Закрыть (Esc)",
                        |this, window, cx| this.close_video(window, cx),
                        cx,
                    )),
            );
        let track = div()
            .id("video-progress")
            .absolute()
            .left(px(SIDE))
            .bottom(px(56.))
            .w(px(track_width))
            .h(px(24.))
            .flex()
            .items_center()
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                    let x = f32::from(ev.position.x) - SIDE;
                    this.seek_video_fraction(x / track_width, cx);
                }),
            )
            .child(
                div()
                    .w_full()
                    .h(px(4.))
                    .rounded_full()
                    .bg(light.opacity(0.25))
                    .child(
                        div()
                            .h_full()
                            .w(px(track_width * fraction.clamp(0., 1.)))
                            .rounded_full()
                            .bg(light),
                    ),
            );
        let controls = h_flex()
            .absolute()
            .left(px(SIDE))
            .right(px(SIDE))
            .bottom(px(16.))
            .h(px(40.))
            .items_center()
            .gap_3()
            .child(Self::viewer_button(
                "video-toggle",
                if playing { Lucide::Pause } else { Lucide::Play },
                if playing {
                    "Пауза (Space)"
                } else {
                    "Играть (Space)"
                },
                |this, _, cx| this.toggle_video(cx),
                cx,
            ))
            .child(div().text_xs().text_color(light).child(format!(
                "{} / {}",
                media_duration(position),
                media_duration(duration)
            )))
            .child(div().flex_1())
            .child(Self::viewer_button(
                "video-sound",
                if muted {
                    Lucide::VolumeX
                } else {
                    Lucide::Volume2
                },
                "Звук (M)",
                |this, _, cx| this.toggle_video_muted(cx),
                cx,
            ));
        Some(
            div()
                .id("video")
                .absolute()
                .inset_0()
                .bg(gpui_kit::black().opacity(0.97))
                .track_focus(&self.video_focus)
                .on_key_down(cx.listener(Self::video_key))
                // Swallow pointer events that miss a control, so the chat under the player
                // never reacts while a video is open.
                .on_mouse_down(MouseButton::Left, cx.listener(|_, _, _, _| {}))
                .child(top_bar)
                .child(content)
                .children(loading_overlay)
                .child(track)
                .child(controls),
        )
    }

    /// Photos and videos of one message laid out as a grid ([`album::layout`]); returns its
    /// width with the element.
    fn album_view(
        &self,
        chat_id: i64,
        message_id: i64,
        message_key: u64,
        items: &[&Attachment],
        cx: &mut Context<Self>,
    ) -> (f32, AnyElement) {
        let sizes: Vec<(f32, f32)> = items
            .iter()
            .map(|a| match a {
                Attachment::Photo { width, height, .. }
                | Attachment::Video { width, height, .. } => (*width as f32, *height as f32),
                _ => (0., 0.),
            })
            .collect();
        let layout = album::layout(&sizes, &album::LIMITS);
        let muted_bg = cx.theme().muted;
        let muted_fg = cx.theme().muted_foreground;
        let cells: Vec<AnyElement> = items
            .iter()
            .zip(&layout.cells)
            .enumerate()
            .map(|(i, (a, c))| {
                // Clicking a photo cell opens the viewer even while the thumbnail is loading;
                // `open_viewer` makes sure the image bytes are being fetched.
                let photo_url = match a {
                    Attachment::Photo { url, .. } => Some(url.clone()),
                    _ => None,
                };
                let video = match a {
                    Attachment::Video {
                        video_id,
                        token,
                        duration,
                        ..
                    } => Some((*video_id, token.clone(), *duration)),
                    _ => None,
                };
                let (url, duration) = match a {
                    Attachment::Photo { url, .. } => (Some(url), None),
                    Attachment::Video {
                        thumbnail,
                        duration,
                        ..
                    } => (thumbnail.as_ref(), Some(*duration)),
                    _ => (None, None),
                };
                let content = match url.and_then(|u| self.images.get(u)) {
                    // GPUI crops a cover-fitted image to the element and rounds what is visible.
                    Some(ImageState::Ready(image)) => img(image.clone())
                        .size_full()
                        .rounded(px(CELL_RADIUS))
                        .object_fit(ObjectFit::Cover)
                        .into_any_element(),
                    state => div()
                        .size_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_xs()
                        .text_color(muted_fg)
                        .child(match (state, duration) {
                            (Some(ImageState::Failed), _) => "Не загрузилось",
                            (_, Some(_)) if url.is_none() => "Видео",
                            _ => "",
                        })
                        .into_any_element(),
                };
                div()
                    .id(("cell", message_key.wrapping_mul(31).wrapping_add(i as u64)))
                    .absolute()
                    .left(px(c.x))
                    .top(px(c.y))
                    .w(px(c.w))
                    .h(px(c.h))
                    .rounded(px(CELL_RADIUS))
                    .overflow_hidden()
                    .bg(muted_bg)
                    .when_some(photo_url, |this, url| {
                        this.on_click(cx.listener(move |this, _, window, cx| {
                            this.open_viewer(chat_id, &url, window, cx)
                        }))
                    })
                    .when_some(video, |this, (video_id, token, duration_ms)| {
                        this.on_click(cx.listener(move |this, _, window, cx| {
                            this.open_video(
                                chat_id,
                                message_id,
                                VideoInfo {
                                    video_id,
                                    token: token.clone(),
                                    duration_ms,
                                },
                                window,
                                cx,
                            )
                        }))
                    })
                    .child(content)
                    .when_some(duration, |this, ms| {
                        this.child(
                            div()
                                .absolute()
                                .inset_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    div()
                                        .size(px(44.))
                                        .rounded_full()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .bg(gpui_kit::black().opacity(0.5))
                                        .text_color(gpui_kit::white())
                                        .child("▶"),
                                ),
                        )
                        .when(ms > 0, |this| {
                            this.child(
                                div()
                                    .absolute()
                                    .top(px(6.))
                                    .left(px(6.))
                                    .px(px(6.))
                                    .rounded(cx.theme().radius_tokens().sm)
                                    .text_xs()
                                    .bg(gpui_kit::black().opacity(0.55))
                                    .text_color(gpui_kit::white())
                                    .child(media_duration(ms)),
                            )
                        })
                    })
                    .into_any_element()
            })
            .collect();
        (
            layout.width,
            div()
                .relative()
                .w(px(layout.width))
                .h(px(layout.height))
                .children(cells)
                .into_any_element(),
        )
    }

    /// Fill, text and the dimmer time colour of a message bubble.
    ///
    /// Own messages keep MAX's blue in both themes; see [`palette`].
    /// Batch-request channel view counters and comment counts for visible post rows once.
    fn prefetch_post_meta(&mut self, chat_id: i64, ix: usize) {
        let comments_enabled = match &self.screen {
            Screen::Main { chats, .. } => chats
                .iter()
                .find(|c| c.id == chat_id)
                .is_some_and(|c| c.kind == ChatKind::Channel && c.comments_enabled),
            _ => false,
        };
        let is_channel = match &self.screen {
            Screen::Main { chats, .. } => chats
                .iter()
                .find(|c| c.id == chat_id)
                .is_some_and(|c| c.kind == ChatKind::Channel),
            _ => false,
        };
        if !is_channel {
            return;
        }
        let (stats_ids, comments_ids) = {
            let Some(history) = self.histories.get_mut(&chat_id) else {
                return;
            };
            let len = history.messages.len();
            if len == 0 {
                return;
            }
            let start = ix.saturating_sub(MEDIA_PREFETCH_ROWS);
            let end = (ix + MEDIA_PREFETCH_ROWS + 1).min(len);
            let mut stats_ids = Vec::new();
            let mut comments_ids = Vec::new();
            for m in &history.messages[start..end] {
                if m.id == 0 || m.delivery != Delivery::Sent {
                    continue;
                }
                let key = row_key(m);
                if history.post_meta_prepared.contains(&key) {
                    continue;
                }
                history.post_meta_prepared.insert(key);
                stats_ids.push(m.id);
                if comments_enabled || m.comments_count.is_some() {
                    comments_ids.push(m.id);
                }
            }
            (stats_ids, comments_ids)
        };
        if !stats_ids.is_empty() {
            let _ = self.commands.send(UiCommand::LoadPostStats {
                chat_id,
                message_ids: stats_ids,
            });
        }
        if !comments_ids.is_empty() {
            let _ = self.commands.send(UiCommand::LoadCommentsInfo {
                chat_id,
                post_ids: comments_ids,
            });
        }
    }

    /// Open the comments overlay for a channel post and ask for its first page.
    fn open_comments(
        &mut self,
        chat_id: i64,
        post_id: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let title = match &self.screen {
            Screen::Main { chats, .. } => chats
                .iter()
                .find(|c| c.id == chat_id)
                .map(|c| c.title.clone())
                .unwrap_or_default(),
            _ => String::new(),
        };
        let post_preview = self
            .histories
            .get(&chat_id)
            .and_then(|h| h.messages.iter().find(|m| m.id == post_id))
            .map(|m| {
                if m.text.is_empty() {
                    m.preview()
                } else {
                    m.text.chars().take(140).collect()
                }
            })
            .unwrap_or_default();
        if !self
            .commands
            .send(UiCommand::OpenComments { chat_id, post_id })
            .is_ok()
        {
            self.show_toast("Не удалось открыть комментарии: нет соединения".into(), cx);
            return;
        }
        self.comments_gen = self.comments_gen.wrapping_add(1);
        self.pending_comment_input = Some(String::new());
        self.comment_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.comments = Some(CommentsView {
            chat_id,
            post_id,
            title,
            post_preview,
            loading: true,
            error: None,
            rows: Vec::new(),
            has_more: false,
            loading_more: false,
        });
        let handle = self.comment_input.read(cx).focus_handle(cx);
        handle.focus(window, cx);
        cx.notify();
    }

    fn close_comments(&mut self, cx: &mut Context<Self>) {
        if let Some(panel) = self.comments.take() {
            let _ = self.commands.send(UiCommand::CloseComments {
                chat_id: panel.chat_id,
                post_id: panel.post_id,
            });
            cx.notify();
        }
    }

    fn reload_comments(&mut self, cx: &mut Context<Self>) {
        if let Some(panel) = self.comments.as_mut() {
            panel.loading = true;
            panel.error = None;
            let _ = self.commands.send(UiCommand::OpenComments {
                chat_id: panel.chat_id,
                post_id: panel.post_id,
            });
            cx.notify();
        }
    }

    fn load_more_comments(&mut self, cx: &mut Context<Self>) {
        if let Some(panel) = self.comments.as_mut()
            && panel.has_more
            && !panel.loading_more
            && let Some(first) = panel.rows.first()
        {
            panel.loading_more = true;
            let _ = self.commands.send(UiCommand::LoadOlderComments {
                chat_id: panel.chat_id,
                post_id: panel.post_id,
                before: first.time,
            });
            cx.notify();
        }
    }

    fn send_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(panel) = &self.comments else {
            return;
        };
        let (chat_id, post_id) = (panel.chat_id, panel.post_id);
        let text = self.comment_input.read(cx).value().trim().to_string();
        if text.is_empty() {
            return;
        }
        let elements = max_core::assets::animoji_elements(&text, &[]);
        let cid = jiff::Timestamp::now().as_millisecond();
        if self
            .commands
            .send(UiCommand::SendComment {
                chat_id,
                post_id,
                text,
                elements,
                cid,
            })
            .is_ok()
        {
            self.comment_input
                .update(cx, |input, cx| input.set_value("", window, cx));
        } else {
            self.show_toast(
                "Не удалось отправить комментарий: нет соединения".into(),
                cx,
            );
        }
        cx.notify();
    }

    fn comment_item(
        &self,
        chat_id: i64,
        m: &MessageRow,
        dark: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let bpal = palette::bubble(false, dark);
        let key = row_key(m);
        let sender = if m.sender.is_empty() {
            "Подписчик".to_string()
        } else {
            m.sender.clone()
        };
        let mut photos: Vec<AnyElement> = Vec::new();
        for a in &m.attachments {
            if let Attachment::Photo { url, .. } = a
                && let Some(ImageState::Ready(image)) = self.images.get(url)
            {
                photos.push(
                    img(image.clone())
                        .w(px(280.))
                        .h(px(170.))
                        .rounded(px(8.))
                        .into_any_element(),
                );
            }
        }
        v_flex()
            .w_full()
            .px(px(10.))
            .py(px(8.))
            .gap(px(4.))
            .rounded(px(10.))
            .bg(bpal.bg)
            .text_color(bpal.fg)
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(bpal.accent)
                            .child(sender),
                    )
                    .child(div().text_xs().text_color(bpal.muted).child(format!(
                        "{}{}",
                        if m.edited { "изменено · " } else { "" },
                        clock(m.time)
                    ))),
            )
            .when(!m.text.is_empty(), |this| {
                this.child(self.rich_text(m, key, cx))
            })
            .children(photos)
            .when(!m.reactions.is_empty(), |this| {
                this.child(self.reaction_row(chat_id, m, key, window, cx))
            })
            .into_any_element()
    }

    /// Centered comments dialog of a channel post: context post, pages of comments,
    /// live reactions and a comment input at the bottom.
    fn render_comments_overlay(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let Some(panel) = &self.comments else {
            return None;
        };
        let chat_id = panel.chat_id;
        let comment_photo_urls: Vec<String> = panel
            .rows
            .iter()
            .flat_map(|m| m.attachments.iter())
            .filter_map(|a| match a {
                Attachment::Photo { url, .. } if !self.images.contains_key(url) => {
                    Some(url.clone())
                }
                _ => None,
            })
            .collect();
        if !comment_photo_urls.is_empty() {
            self.request_images(comment_photo_urls);
        }

        let panel = self.comments.as_ref()?;
        let title = panel.title.clone();
        let preview = panel.post_preview.clone();
        let loading = panel.loading;
        let error = panel.error.clone();
        let empty = panel.rows.is_empty();
        let has_more = panel.has_more;
        let loading_more = panel.loading_more;
        let dark = cx.theme().is_dark();
        let muted = cx.theme().muted_foreground;
        let border = cx.theme().border;
        let view = cx.entity().downgrade();

        let mut body = v_flex().w_full().gap_2();
        if loading {
            body = body.child(
                div()
                    .w_full()
                    .py(px(40.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_sm()
                    .text_color(muted)
                    .child("Загрузка комментариев…"),
            );
        } else if let Some(err) = error.filter(|_| empty) {
            body = body
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().danger)
                        .child(format!("Не удалось загрузить комментарии: {err}")),
                )
                .child(
                    h_flex().child(
                        Button::new("comments-retry")
                            .primary()
                            .label("Повторить")
                            .on_click(cx.listener(|this, _, _, cx| this.reload_comments(cx))),
                    ),
                );
        } else {
            if has_more {
                let label = if loading_more {
                    "Загрузка…"
                } else {
                    "Показать более ранние"
                };
                body = body.child(
                    h_flex().w_full().justify_center().child(
                        Button::new("comments-more")
                            .ghost()
                            .small()
                            .label(label)
                            .disabled(loading_more)
                            .on_click(cx.listener(|this, _, _, cx| this.load_more_comments(cx))),
                    ),
                );
            }
            if empty {
                body = body.child(
                    div()
                        .w_full()
                        .py(px(36.))
                        .text_center()
                        .text_sm()
                        .text_color(muted)
                        .child("Пока нет комментариев — станьте первым"),
                );
            } else {
                for m in &panel.rows {
                    body = body.child(self.comment_item(chat_id, m, dark, window, cx));
                }
            }
        }

        let esc_view = view.clone();
        Some(
            div()
                .id("comments-backdrop")
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .items_center()
                .justify_center()
                .bg(gpui_kit::black().opacity(0.38))
                .opacity(motion::enter(
                    (self.comments_gen, "comments-fade"),
                    window,
                    cx,
                ))
                .capture_action(move |_: &Escape, _window, cx| {
                    let closed = esc_view
                        .update(cx, |this, cx| {
                            this.close_comments(cx);
                            true
                        })
                        .unwrap_or(false);
                    if closed {
                        cx.stop_propagation();
                    }
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.close_comments(cx);
                }))
                .child(
                    v_flex()
                        .id("comments-card")
                        .w(px(620.))
                        .h(px(580.))
                        .max_w(px(900.))
                        .rounded(px(16.))
                        .border_1()
                        .border_color(border)
                        .bg(cx.theme().popover)
                        .text_color(cx.theme().foreground)
                        .overflow_hidden()
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .child(
                            h_flex()
                                .w_full()
                                .px_4()
                                .py_3()
                                .items_center()
                                .justify_between()
                                .border_b_1()
                                .border_color(border)
                                .child(
                                    v_flex()
                                        .gap(px(1.))
                                        .child(
                                            div().text_base().font_semibold().child("Комментарии"),
                                        )
                                        .when(!title.is_empty(), |this| {
                                            this.child(
                                                div().text_xs().text_color(muted).child(title),
                                            )
                                        }),
                                )
                                .child(
                                    Button::new("comments-close")
                                        .ghost()
                                        .small()
                                        .w(px(34.))
                                        .h(px(34.))
                                        .tooltip("Закрыть")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.close_comments(cx);
                                        }))
                                        .child(Icon::new(Lucide::X).size(px(18.))),
                                ),
                        )
                        .when(!preview.is_empty(), |this| {
                            this.child(
                                div().w_full().px_4().pt_3().child(
                                    div()
                                        .w_full()
                                        .px_3()
                                        .py_2()
                                        .rounded(px(8.))
                                        .bg(cx.theme().foreground.opacity(0.05))
                                        .text_xs()
                                        .text_color(muted)
                                        .child(format!("Пост: {preview}")),
                                ),
                            )
                        })
                        .child(
                            div()
                                .id("comments-scroll")
                                .flex_1()
                                .min_h_0()
                                .overflow_y_scroll()
                                .px_4()
                                .py_3()
                                .child(body),
                        )
                        .child(
                            div()
                                .w_full()
                                .px_4()
                                .py_3()
                                .border_t_1()
                                .border_color(border)
                                .child(
                                    h_flex()
                                        .w_full()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .rounded(px(12.))
                                                .border_1()
                                                .border_color(border)
                                                .px_3()
                                                .child(
                                                    Input::new(&self.comment_input)
                                                        .appearance(false)
                                                        .bordered(false)
                                                        .h(px(44.)),
                                                ),
                                        )
                                        .child(
                                            Button::new("comment-send")
                                                .primary()
                                                .rounded_full()
                                                .w(px(40.))
                                                .h(px(40.))
                                                .tooltip("Отправить комментарий")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.send_comment(window, cx);
                                                }))
                                                .child(
                                                    Icon::new(Lucide::ArrowUp)
                                                        .size(px(20.))
                                                        .text_color(gpui_kit::white()),
                                                ),
                                        ),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    fn bubble(
        &self,
        chat: &ChatRow,
        m: &MessageRow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let chat_id = chat.id;
        let chat_title = chat.title.as_str();
        let peer_mark = chat.peer_mark;
        // Photos and videos go into one grid; files and stickers follow it one by one.
        let media: Vec<&Attachment> = m
            .attachments
            .iter()
            .filter(|a| matches!(a, Attachment::Photo { .. } | Attachment::Video { .. }))
            .collect();
        let message_key = row_key(m);
        let album =
            (!media.is_empty()).then(|| self.album_view(chat_id, m.id, message_key, &media, cx));
        let album_width = album.as_ref().map(|(w, _)| *w);
        let cards = self.share_cards(m);
        let read = m.out && m.time <= peer_mark;
        let status = match m.delivery {
            Delivery::Pending => "отправка…",
            Delivery::Failed => "не отправлено",
            _ => "",
        };
        let dark = cx.theme().is_dark();
        let bpal = palette::bubble(m.out, dark);
        let show_sender = !m.out && !m.sender.is_empty() && m.sender != chat_title;
        let accent = bpal.accent;
        // A lone voice message carries its duration and time inside the voice row.
        let voice_only = cards.is_empty()
            && m.text.is_empty()
            && media.is_empty()
            && m.attachments.len() == 1
            && matches!(m.attachments.first(), Some(Attachment::Audio { .. }));
        // A short one-line text puts time and checks beside the text, not on a second row.
        // Official client shows view counters on channel posts only — never in groups or DMs.
        let views = if chat.kind == ChatKind::Channel {
            m.views
        } else {
            None
        };
        let comments_bar = chat.kind == ChatKind::Channel
            && chat.comments_enabled
            && m.id != 0
            && m.delivery == Delivery::Sent;
        let plain_short = cards.is_empty()
            && m.attachments.is_empty()
            && !m.text.is_empty()
            && !m.text.trim().contains('\n')
            && m.text.trim().chars().count() <= 32
            && views.is_none()
            && !comments_bar;
        let mut attachments: Vec<AnyElement> = album.map(|(_, e)| e).into_iter().collect();
        attachments.extend(
            m.attachments
                .iter()
                .filter(|a| {
                    !matches!(
                        a,
                        Attachment::Other { .. }
                            | Attachment::Photo { .. }
                            | Attachment::Video { .. }
                            | Attachment::Share { .. }
                    )
                })
                .map(|a| {
                    let meta = voice_only.then(|| {
                        Self::bubble_meta(m, views, read, status, dark, bpal.muted, cx)
                            .into_any_element()
                    });
                    self.attachment_view(chat_id, m, a, meta, window, cx)
                }),
        );
        // With an album the caption wraps at the album's width, as in other messengers.
        let max_w = album_width.map_or(540., |w| w + 24.);
        let on_server = m.id != 0 && m.delivery == Delivery::Sent;
        let show_bottom_meta = !plain_short && !voice_only;
        let content = v_flex()
            .w_full()
            .px(px(12.))
            .pt(px(8.))
            .pb(px(5.))
            .gap(px(3.))
            .when(show_sender, |this| {
                this.child(
                    div()
                        .text_xs()
                        .font_semibold()
                        .text_color(bpal.accent)
                        .child(m.sender.clone()),
                )
            })
            .when_some(m.forwarded.clone(), |this, from| {
                this.child(
                    div()
                        .text_xs()
                        .italic()
                        .text_color(bpal.muted)
                        .child(format!("Переслано от {from}")),
                )
            })
            .when_some(m.reply.clone(), |this, q| {
                this.child(
                    v_flex()
                        .pl_2()
                        .border_l_2()
                        .border_color(accent)
                        .max_w(px(496.))
                        .child(div().text_xs().font_semibold().text_color(accent).child(
                            if q.sender.is_empty() {
                                "Сообщение".to_string()
                            } else {
                                q.sender
                            },
                        ))
                        .child(
                            div()
                                .text_xs()
                                .text_color(bpal.muted)
                                .truncate()
                                .child(q.text),
                        ),
                )
            })
            .children(attachments)
            .when(plain_short, |this| {
                this.child(
                    h_flex()
                        .gap_2()
                        .items_end()
                        .child(self.rich_text(m, message_key, cx))
                        .child(Self::bubble_meta(
                            m, views, read, status, dark, bpal.muted, cx,
                        )),
                )
            })
            .when(!plain_short && !m.text.is_empty(), |this| {
                this.child(self.rich_text(m, message_key, cx))
            })
            .children(
                cards
                    .into_iter()
                    .enumerate()
                    .map(|(i, card)| self.share_card(message_key, i, &card, cx)),
            )
            .when(show_bottom_meta || on_server, |this| {
                let meta = show_bottom_meta
                    .then(|| Self::bubble_meta(m, views, read, status, dark, bpal.muted, cx));
                if on_server && !m.reactions.is_empty() {
                    // Reactions on the left, views + time on the right, aligned with the
                    // last chip row when chips wrap (reference channel post layout).
                    let row = h_flex()
                        .w_full()
                        .items_end()
                        .justify_between()
                        .gap_2()
                        .child(div().flex_1().min_w_0().child(self.reaction_row(
                            chat_id,
                            m,
                            message_key,
                            window,
                            cx,
                        )));
                    match meta {
                        Some(meta) => this.child(row.child(meta)),
                        None => this.child(row),
                    }
                } else {
                    let this = match meta {
                        Some(meta) => this.child(
                            h_flex()
                                .w_full()
                                .mt(px(-1.))
                                .justify_end()
                                .items_center()
                                .child(meta),
                        ),
                        None => this,
                    };
                    if on_server {
                        this.child(self.reaction_row(chat_id, m, message_key, window, cx))
                    } else {
                        this
                    }
                }
            });
        let footer_hover = bpal.fg.opacity(0.06);
        let footer_accent = bpal.accent;
        let footer_muted = bpal.muted;
        let footer_border = bpal.border;
        let bubble = v_flex()
            .max_w(px(max_w))
            .rounded(px(14.))
            .bg(bpal.bg)
            .text_color(bpal.fg)
            .border_1()
            .border_color(bpal.border)
            .overflow_hidden()
            .when(m.delivery == Delivery::Failed, |this| {
                this.border_1().border_color(cx.theme().danger)
            })
            .child(content)
            .when(comments_bar, |this| {
                let m_id = m.id;
                let label = crate::format::comments_label(m.comments_count);
                this.child(
                    div()
                        .id(("comments-bar", message_key))
                        .w_full()
                        .px(px(12.))
                        .py(px(8.))
                        .border_t_1()
                        .border_color(footer_border)
                        .cursor_pointer()
                        .hover(move |this| this.bg(footer_hover))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_comments(chat_id, m_id, window, cx);
                        }))
                        .child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .justify_between()
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .child(
                                            Icon::new(Lucide::MessageCircle)
                                                .size(px(18.))
                                                .text_color(footer_accent),
                                        )
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_medium()
                                                .text_color(footer_accent)
                                                .child(label),
                                        ),
                                )
                                .child(
                                    Icon::new(Lucide::ChevronRight)
                                        .size(px(18.))
                                        .text_color(footer_muted),
                                ),
                        ),
                )
            });
        let key = message_key;
        // The row under the mouse, and the row whose menu is open, are tinted across the width.
        let highlight = cx.theme().foreground.opacity(0.06);
        let found = self.highlight_message == Some((chat_id, m.id));
        let found_tint = cx.theme().primary.opacity(0.18);
        let menu_open = self.menu_row == Some(key);
        h_flex()
            .id(("msg", key))
            .w_full()
            .px_4()
            .py(px(2.))
            .when(m.out, |this| this.justify_end())
            .when(found, |this| this.bg(found_tint))
            .when(menu_open, |this| this.bg(highlight))
            .hover(move |this| this.bg(highlight))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, _, _, cx| {
                    this.menu_row = Some(key);
                    cx.notify();
                }),
            )
            .child(bubble)
            .context_menu(self.message_menu(chat, m, cx))
            .into_any_element()
    }

    /// The right-click menu of a message: reply, copy text, edit our own, delete. A message
    /// still on its way or refused offers only copying.
    fn message_menu(
        &self,
        chat: &ChatRow,
        m: &MessageRow,
        cx: &mut Context<Self>,
    ) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
        let chat_id = chat.id;
        let who = chat.kind != ChatKind::Channel;
        let writable = chat.kind != ChatKind::Channel || chat.can_write;
        let view = cx.entity().downgrade();
        let row = m.clone();
        let title = chat.title.clone();
        let on_server = m.id != 0 && m.delivery == Delivery::Sent;
        let can_edit = writable && editable(m);
        let pinned_id = self
            .pinned
            .as_ref()
            .filter(|(id, _)| *id == chat_id)
            .map(|(_, message)| message.id);
        let is_pinned = pinned_id == Some(m.id);
        let menu_photos: Vec<(String, Option<i64>)> = row
            .attachments
            .iter()
            .filter_map(|a| match a {
                Attachment::Photo { url, photo_id, .. } => Some((url.clone(), *photo_id)),
                _ => None,
            })
            .collect();
        let menu_videos: Vec<(i64, Option<String>)> = if row.id != 0 {
            row.attachments
                .iter()
                .filter_map(|a| match a {
                    Attachment::Video {
                        video_id, token, ..
                    } => Some((*video_id, token.clone())),
                    _ => None,
                })
                .collect()
        } else {
            Vec::new()
        };
        move |menu, _, _| {
            let mut menu = menu;
            if on_server && writable {
                let (view, row, title) = (view.clone(), row.clone(), title.clone());
                menu = menu.item(
                    PopupMenuItem::new("Ответить")
                        .icon(Icon::new(Lucide::Reply))
                        .on_click(move |_, window, cx| {
                            let _ = view
                                .update(cx, |this, cx| this.start_reply(&row, &title, window, cx));
                        }),
                );
            }
            if !row.text.is_empty() {
                let (view, text) = (view.clone(), row.text.clone());
                menu = menu.item(
                    PopupMenuItem::new("Копировать текст")
                        .icon(Icon::new(IconName::Copy))
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                            let _ = view.update(cx, |this, cx| {
                                this.menu_row = None;
                                if matches!(this.screen, Screen::Main { .. }) {
                                    this.show_toast("Текст скопирован".into(), cx);
                                }
                                cx.notify();
                            });
                        }),
                );
            }
            if !menu_photos.is_empty() {
                let single = menu_photos.len() == 1;
                let label = if single {
                    "Сохранить фото".to_string()
                } else {
                    format!("Сохранить фото ({})", menu_photos.len())
                };
                let view = view.clone();
                let photos = menu_photos.clone();
                let base_id = if row.id != 0 { row.id } else { row.time };
                menu = menu.item(
                    PopupMenuItem::new(label)
                        .icon(Icon::new(Lucide::Download))
                        .on_click(move |_, _, cx| {
                            let count = photos.len().min(10);
                            let _ = view.update(cx, |this, cx| {
                                for (i, (url, photo_id)) in photos.iter().take(count).enumerate() {
                                    let stem = match photo_id {
                                        Some(pid) => format!("photo_{pid}"),
                                        None if count > 1 => format!("photo_{base_id}_{}", i + 1),
                                        None => format!("photo_{base_id}"),
                                    };
                                    let _ = this.commands.send(UiCommand::SavePhoto {
                                        url: url.clone(),
                                        stem,
                                    });
                                }
                                this.menu_row = None;
                                this.show_toast("Сохраняем фото…".into(), cx);
                            });
                        }),
                );
            }
            if !menu_videos.is_empty() {
                let label = if menu_videos.len() == 1 {
                    "Сохранить видео".to_string()
                } else {
                    format!("Сохранить видео ({})", menu_videos.len())
                };
                let view = view.clone();
                let videos = menu_videos.clone();
                menu = menu.item(
                    PopupMenuItem::new(label)
                        .icon(Icon::new(Lucide::Download))
                        .on_click(move |_, _, cx| {
                            let _ = view.update(cx, |this, cx| {
                                for (video_id, token) in &videos {
                                    let _ = this.commands.send(UiCommand::SaveVideo {
                                        chat_id,
                                        message_id: row.id,
                                        video_id: *video_id,
                                        token: token.clone(),
                                        local_path: None,
                                    });
                                }
                                this.menu_row = None;
                                this.show_toast("Сохраняем видео…".into(), cx);
                            });
                        }),
                );
            }
            if on_server {
                let (view, id) = (view.clone(), row.id);
                menu = menu.item(PopupMenuItem::new("Добавить реакцию").on_click(
                    move |_, _, cx| {
                        let _ = view.update(cx, |this, cx| {
                            this.reaction_picker = Some((chat_id, id));
                            this.menu_row = None;
                            cx.notify();
                        });
                    },
                ));
            }
            if on_server && who && !row.reactions.is_empty() {
                let (view, id) = (view.clone(), row.id);
                menu = menu.item(
                    PopupMenuItem::new("Кто реагировал").on_click(move |_, _, cx| {
                        let _ = view.update(cx, |this, cx| {
                            this.menu_row = None;
                            let _ = this.commands.send(UiCommand::ReactionDetails {
                                chat_id,
                                message_id: id,
                            });
                            cx.notify();
                        });
                    }),
                );
            }
            if on_server {
                let (view, message) = (view.clone(), row.clone());
                menu = menu.item(
                    PopupMenuItem::new(if is_pinned {
                        "Открепить сообщение"
                    } else {
                        "Закрепить сообщение"
                    })
                    .on_click(move |_, _, cx| {
                        let message = (!is_pinned).then(|| message.clone());
                        let _ = view.update(cx, |this, cx| this.pin_message(chat_id, message, cx));
                    }),
                );
            }
            if on_server {
                let (view, id) = (view.clone(), row.id);
                menu = menu.item(
                    PopupMenuItem::new("Переслать")
                        .icon(Icon::new(Lucide::ChevronRight))
                        .on_click(move |_, window, cx| {
                            let _ = view
                                .update(cx, |this, cx| this.ask_forward(chat_id, id, window, cx));
                        }),
                );
            }
            if can_edit {
                let (view, row) = (view.clone(), row.clone());
                menu = menu.item(
                    PopupMenuItem::new("Изменить")
                        .icon(Icon::new(Lucide::Pencil))
                        .on_click(move |_, window, cx| {
                            let _ = view.update(cx, |this, cx| this.start_edit(&row, window, cx));
                        }),
                );
            }
            if on_server {
                let (view, id, out) = (view.clone(), row.id, row.out);
                menu = menu.separator().item(
                    PopupMenuItem::new("Удалить")
                        .icon(Icon::new(Lucide::Trash))
                        .on_click(move |_, window, cx| {
                            let _ = view.update(cx, |this, cx| {
                                this.ask_delete(chat_id, id, out, window, cx)
                            });
                        }),
                );
            }
            menu
        }
    }

    /// Ask how to delete a message: for everyone or only for us (ours), or only for us
    /// (someone else's).
    fn ask_delete(
        &mut self,
        chat_id: i64,
        id: i64,
        out: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.menu_row = None;
        let view = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, cx| {
            let delete = |for_me: bool| {
                let view = view.clone();
                move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                    let _ =
                        view.update(cx, |this, cx| this.delete_message(chat_id, id, for_me, cx));
                    window.close_dialog(cx);
                }
            };
            dialog
                .w(px(440.))
                .title("Удалить сообщение?")
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(if out {
                            "Удалить его у всех участников чата или только у вас?"
                        } else {
                            "Сообщение пропадёт только у вас; у остальных оно останется."
                        }),
                )
                .footer(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .justify_end()
                        .child(
                            Button::new("delete-cancel")
                                .ghost()
                                .label("Отмена")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(if out {
                            Button::new("delete-for-me")
                                .outline()
                                .label("У меня")
                                .on_click(delete(true))
                        } else {
                            Button::new("delete-for-me")
                                .danger()
                                .label("Удалить")
                                .on_click(delete(true))
                        })
                        .when(out, |this| {
                            this.child(
                                Button::new("delete-for-all")
                                    .danger()
                                    .label("У всех")
                                    .on_click(delete(false)),
                            )
                        }),
                )
        });
    }

    /// Confirm clearing this account's history in the chat.
    fn ask_clear_history(&mut self, chat_id: i64, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, cx| {
            let view = view.clone();
            let clear = move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                let _ = view.update(cx, |this, cx| this.clear_history(chat_id, cx));
                window.close_dialog(cx);
            };
            dialog
                .w(px(440.))
                .title("Стереть переписку?")
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child("Сообщения исчезнут только у вас; у остальных участников они останутся."),
                )
                .footer(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .justify_end()
                        .child(
                            Button::new("clear-history-cancel")
                                .ghost()
                                .label("Отмена")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("clear-history-ok")
                                .danger()
                                .label("Стереть")
                                .on_click(clear),
                        ),
                )
        });
    }

    fn clear_history(&mut self, chat_id: i64, cx: &mut Context<Self>) {
        if self
            .commands
            .send(UiCommand::ClearHistory { chat_id })
            .is_ok()
            && matches!(self.screen, Screen::Main { .. })
        {
            self.show_toast("Переписка стирается…".into(), cx);
            cx.notify();
        }
    }

    /// Choose a chat to forward `message_id` from `from_chat_id` into.
    fn ask_forward(
        &mut self,
        from_chat_id: i64,
        message_id: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.menu_row = None;
        let chats = match &self.screen {
            Screen::Main { chats, .. } => chats.clone(),
            _ => Vec::new(),
        };
        let view = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, cx| {
            let mut list = v_flex()
                .id("dialog-chat-list")
                .gap_1()
                .max_h(px(420.))
                .overflow_y_scroll();
            if chats.is_empty() {
                list = list.child(
                    div()
                        .p_3()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child("Нет чатов, куда можно переслать."),
                );
            }
            for chat in &chats {
                let (view, target) = (view.clone(), chat.id);
                let title = chat.title.clone();
                list = list.child(
                    Button::new(("forward-to", target as u64))
                        .ghost()
                        .w_full()
                        .label(title)
                        .on_click(move |_, window, cx| {
                            let _ = view.update(cx, |this, cx| {
                                this.forward_to(from_chat_id, message_id, target, cx)
                            });
                            window.close_dialog(cx);
                        }),
                );
            }
            dialog
                .w(px(440.))
                .title("Переслать сообщение")
                .child(list)
                .footer(
                    h_flex().w_full().justify_end().child(
                        Button::new("forward-cancel")
                            .ghost()
                            .label("Отмена")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ),
                )
        });
    }

    /// Send the forward command; the transcript updates when the server answers.
    fn forward_to(
        &mut self,
        from_chat_id: i64,
        message_id: i64,
        to_chat_id: i64,
        cx: &mut Context<Self>,
    ) {
        if self
            .commands
            .send(UiCommand::Forward {
                from_chat_id,
                message_id,
                to_chat_id,
            })
            .is_ok()
            && matches!(self.screen, Screen::Main { .. })
        {
            self.show_toast("Пересылается…".into(), cx);
            cx.notify();
        }
    }

    /// Hide a chat into the local archive. The archive is local, like in the mobile clients.
    fn archive_chat(&mut self, chat_id: i64, cx: &mut Context<Self>) {
        let mut archived = None;
        if let Screen::Main {
            chats, selected, ..
        } = &mut self.screen
            && let Some(pos) = chats.iter().position(|c| c.id == chat_id)
        {
            archived = Some(chats.remove(pos));
            if *selected == Some(chat_id) {
                *selected = None;
            }
        }
        if let Some(row) = archived {
            self.archived.push(row);
            if self.history_for == Some(chat_id) {
                self.history_for = None;
                self.history_list.reset(0);
            }
            cx.notify();
        }
    }

    fn unarchive_chat(&mut self, chat_id: i64, cx: &mut Context<Self>) {
        let Some(pos) = self.archived.iter().position(|c| c.id == chat_id) else {
            return;
        };
        let row = self.archived.remove(pos);
        if let Screen::Main { chats, .. } = &mut self.screen {
            place_row(chats, row);
        }
        cx.notify();
    }

    /// The local archive: restore a chat or close the list.
    fn ask_archive(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let chats = self.archived.clone();
        let view = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, cx| {
            let mut list = v_flex()
                .id("dialog-chat-list")
                .gap_1()
                .max_h(px(420.))
                .overflow_y_scroll();
            if chats.is_empty() {
                list = list.child(
                    div()
                        .p_3()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child("Архив пуст."),
                );
            }
            for chat in &chats {
                let (view, id) = (view.clone(), chat.id);
                let title = chat.title.clone();
                list = list.child(
                    Button::new(("unarchive", id as u64))
                        .ghost()
                        .w_full()
                        .label(format!("Вернуть: {title}"))
                        .on_click(move |_, window, cx| {
                            let _ = view.update(cx, |this, cx| this.unarchive_chat(id, cx));
                            window.close_dialog(cx);
                        }),
                );
            }
            dialog
                .w(px(440.))
                .title("Архив")
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child("Чаты в локальном архиве; на сервере они не удалены."),
                )
                .child(list)
                .footer(
                    h_flex().w_full().justify_end().child(
                        Button::new("archive-close")
                            .ghost()
                            .label("Закрыть")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ),
                )
        });
    }

    /// One transcript row. A day header rides on the first message of that day,
    /// so the virtual list stays one row per message.
    fn history_item(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(chat_id) = self.history_for else {
            return div().into_any_element();
        };
        // The list calls this only for rows on screen plus its overdraw; media
        // for the rows around them starts loading here, as the reader scrolls.
        self.prefetch_media(chat_id, ix);
        self.prefetch_post_meta(chat_id, ix);
        let Screen::Main { chats, .. } = &self.screen else {
            return div().into_any_element();
        };
        let Some(chat) = chats.iter().find(|c| c.id == chat_id) else {
            return div().into_any_element();
        };
        let Some(history) = self.histories.get(&chat_id) else {
            return div().into_any_element();
        };
        let Some(message) = history.messages.get(ix) else {
            return div().into_any_element();
        };
        let row = row_key(message);
        let day = day_label(message.time);
        let new_day = ix == 0
            || history
                .messages
                .get(ix - 1)
                .is_none_or(|prev| day_label(prev.time) != day);
        let bubble = self.bubble(chat, message, window, cx);
        let bottom_pad = if ix + 1 == history.messages.len() {
            tail_clearance_px(self.compose.is_some())
        } else {
            0.
        };
        // The row takes the wheel before the list sees it, so the list never jumps
        // by a whole notch: the glide alone moves the offset, one slice per frame.
        v_flex()
            .id(("hist-row", row))
            .w_full()
            .when(bottom_pad > 0., |this| this.pb(px(bottom_pad)))
            .on_scroll(
                cx.listener(|this, ev: &ScrollEvent, window, cx| {
                    this.wheel_history(ev, window, cx)
                }),
            )
            .when(new_day, |this| {
                this.child(
                    h_flex()
                        .w_full()
                        .h(px(DAY_HEADER_H))
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(day),
                        ),
                )
            })
            .child(bubble)
            .into_any_element()
    }

    /// The pinned-message bar under the chat header.
    fn pinned_bar(&self, chat_id: i64, message: &MessageRow, cx: &mut Context<Self>) -> AnyElement {
        let message_id = message.id;
        let time = message.time;
        let mut label = one_line(&message.text);
        if label.is_empty() {
            label = message.preview();
        }
        if label.chars().count() > 120 {
            label = label.chars().take(119).collect::<String>() + "…";
        }
        let sender = if message.sender.is_empty() {
            String::new()
        } else {
            format!("{}: ", message.sender)
        };
        h_flex()
            .id(("pinned-bar", chat_id as u64))
            .w_full()
            .px_4()
            .py_2()
            .gap_3()
            .items_center()
            .bg(cx.theme().secondary)
            .border_b_1()
            .border_color(cx.theme().border)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.open_pinned_message(chat_id, time, message_id, cx)
            }))
            .child(Icon::new(Lucide::Pin))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().primary)
                            .child("Закреплённое сообщение"),
                    )
                    .child(div().text_sm().truncate().child(format!("{sender}{label}"))),
            )
            .child(
                Button::new(("dismiss-pin", chat_id as u64))
                    .ghost()
                    .small()
                    .icon(Lucide::X)
                    .tooltip("Скрыть закреплённое")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.dismiss_pinned(chat_id, message_id, cx);
                    })),
            )
            .into_any_element()
    }

    fn render_chat(&self, chat: &ChatRow, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let history = self.histories.get(&chat.id);
        let count = history.map(|h| h.messages.len()).unwrap_or(0);
        let tail_clearance = tail_clearance_px(self.compose.is_some());
        if self.tail_clearance.get() != tail_clearance {
            self.tail_clearance.set(tail_clearance);
            if count > 0 {
                self.history_list.remeasure_items(count - 1..count);
            }
        }
        self.sync_transcript_reveals(chat.id);
        let chat_id = chat.id;
        let can_write = chat.kind != ChatKind::Channel || chat.can_write;
        // The pickers above the composer keep their content while closed, so
        // both directions of the reveal play, and a toggle mid-flight reverses.
        let picker = motion::presence(
            "emoji-panel",
            self.emoji_open && chat.kind != ChatKind::Channel,
            window,
            cx,
        );
        let staged_items = self.staged.get(&chat_id).cloned().unwrap_or_default();
        let editing = matches!(self.compose, Some(Compose::Edit { .. }));
        let staged_reveal = motion::presence(
            (chat_id as u64, "staged-tray"),
            !staged_items.is_empty() && !editing,
            window,
            cx,
        );
        let composer_view = cx.entity().downgrade();
        let composer_escape_view = composer_view.clone();
        // None: no older page; Some(loading) otherwise.
        let older_state = history
            .filter(|h| h.has_more && !h.messages.is_empty())
            .map(|h| h.loading_older);
        let older_error = history.and_then(|h| h.older_error.clone());
        // The button sits above the transcript only while the first row is in view.
        // Only the very top, so the pill neither blinks in the middle of the first
        // row nor moves the transcript while it is there.
        let scroll_top = self.history_list.logical_scroll_top();
        let at_top = scroll_top.item_ix == 0 && scroll_top.offset_in_item <= px(0.5);
        let notice = match history {
            Some(h) if h.loading => Some("Загрузка…".to_string()),
            Some(History { error: Some(e), .. }) => {
                Some(format!("Не удалось загрузить историю: {e}"))
            }
            Some(h) if h.messages.is_empty() => Some("Сообщений пока нет".to_string()),
            _ => None,
        };
        // The list builds only the rows in view (plus a margin), so a long chat
        // does not lay out every bubble on each scroll step.
        let transcript = list(
            self.history_list.clone(),
            cx.processor(|this, ix: usize, window, cx| this.history_item(ix, window, cx)),
        )
        .size_full();
        let dark = cx.theme().is_dark();
        let has_text = !self.composer.read(cx).value().trim().is_empty() || editing;
        let can_send = has_text || (!staged_items.is_empty() && !editing);
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(self.chat_header(chat, cx))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(
                        div()
                            .absolute()
                            .inset_0()
                            .bg(linear_gradient(
                                180.,
                                linear_color_stop(palette::chat_canvas_start(dark), 0.),
                                linear_color_stop(palette::chat_canvas_end(dark), 1.),
                            )),
                    )
                    .child(
                        v_flex()
                            .relative()
                            .size_full()
                            .min_h_0()
                            .when_some(
                                self.pinned
                                    .as_ref()
                                    .filter(|(id, m)| {
                                        *id == chat_id
                                            && self.dismissed_pins.get(id) != Some(&m.id)
                                    })
                                    .map(|(_, message)| message),
                                |this, message| {
                                    // The bar drops in from nothing when the pin arrives; taking
                                    // the pin away removes its content, so only the arrival plays.
                                    let progress = motion::enter(
                                        (self.pinned_gen, "pinned-reveal"),
                                        window,
                                        cx,
                                    );
                                    this.child(motion::reveal(
                                        ("pinned-reveal", self.pinned_gen),
                                        progress,
                                        self.pinned_bar(chat_id, message, cx).into_any_element(),
                                    ))
                                },
                            )
                            .when(older_state.is_some() && at_top, |this| {
                                let loading = older_state == Some(true);
                                let failed = older_error.is_some() && !loading;
                                let label = if loading {
                                    "Загрузка…"
                                } else if failed {
                                    "Повторить загрузку"
                                } else {
                                    "Показать более ранние"
                                };
                                // Floating, so showing it neither shrinks the transcript
                                // nor moves the rows the reader is looking at.
                                this.child(
                                    h_flex()
                                        .absolute()
                                        .top(px(6.))
                                        .left(px(0.))
                                        .right(px(0.))
                                        .justify_center()
                                        .child(
                                            v_flex()
                                                .items_center()
                                                .gap_1()
                                                .child(
                                                    Button::new("older")
                                                        .ghost()
                                                        .small()
                                                        .label(label)
                                                        .disabled(loading)
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.load_older(chat_id, cx)
                                                            },
                                                        )),
                                                )
                                                .when_some(
                                                    older_error.clone().filter(|_| failed),
                                                    |this, error| {
                                                        this.child(
                                                            div()
                                                                .max_w(px(420.))
                                                                .truncate()
                                                                .text_xs()
                                                                .text_color(cx.theme().danger)
                                                                .child(format!(
                                                                    "Не удалось загрузить: {error}"
                                                                )),
                                                        )
                                                    },
                                                ),
                                        ),
                                )
                            })
                            .child(
                                div()
                                    .id("history")
                                    .flex_1()
                                    .min_h_0()
                                    .w_full()
                                    .relative()
                                    .overflow_hidden()
                                    // A left click anywhere closes a right-click menu; drop its row's highlight.
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            if this.menu_row.take().is_some() {
                                                cx.notify();
                                            }
                                        }),
                                    )
                                    // Rows stop the wheel before the list sees it; this
                                    // catches the wheel over the margins beside the column.
                                    .on_scroll(cx.listener(|this, ev: &ScrollEvent, window, cx| {
                                        this.wheel_history(ev, window, cx);
                                    }))
                                    .child(
                                        div().size_full().flex().justify_center().child(
                                            div()
                                                .w(px(CANVAS_W))
                                                .max_w_full()
                                                .h_full()
                                                .relative()
                                                .when(count == 0, |this| {
                                                    this.child(
                                                        h_flex()
                                                            .size_full()
                                                            .justify_center()
                                                            .items_center()
                                                            .text_color(cx.theme().muted_foreground)
                                                            .child(
                                                                notice.clone().unwrap_or_default(),
                                                            ),
                                                    )
                                                })
                                                .when(count > 0, |this| this.child(transcript)),
                                        ),
                                    ),
                            )
                            .vertical_scrollbar(&self.history_list)
                            // Floating overlay: the feed and its canvas continue underneath it.
                            // A background color alone inserts no hitbox in GPUI, so without
                            // block_mouse_except_scroll clicks on padding, gaps between buttons
                            // and rounded margins pass through to bubbles behind the bar.
                            .child(
                                h_flex()
                                    .absolute()
                                    .bottom_0()
                                    .left_0()
                                    .right_0()
                                    .justify_center()
                                    .px_4()
                                    .pt_2()
                                    .pb_3()
                                    .block_mouse_except_scroll()
                                    .child(
                                        v_flex()
                                            .w(px(CANVAS_W))
                                            .max_w_full()
                                            .gap_2()
                                            .when(can_write, |this| {
                                                this.children(self.compose_reveal(window, cx))
                                                .when(picker.should_render(), |this| {
                                                    this.child(motion::reveal(
                                                        "emoji-panel",
                                                        picker.progress,
                                                        div()
                                                            .w_full()
                                                            .rounded(px(14.))
                                                            .overflow_hidden()
                                                            .border_1()
                                                            .border_color(cx.theme().border)
                                                            .bg(cx.theme().popover)
                                                            .shadow_md()
                                                            .child(self.picker_panel(cx).into_any_element())
                                                            .into_any_element(),
                                                    ))
                                                })
                                                .when(staged_reveal.should_render(), |this| {
                                                    this.child(motion::reveal(
                                                        ("staged-tray-reveal", chat_id as u64),
                                                        staged_reveal.progress,
                                                        self.staged_tray_view(
                                                            chat_id,
                                                            &staged_items,
                                                            window,
                                                            cx,
                                                        ),
                                                    ))
                                                })
                                                .child(
                                                    h_flex()
                                                        .w_full()
                                                        .gap_2()
                                                        .px_3()
                                                        .py(px(6.))
                                                        .items_center()
                                                        .rounded(px(18.))
                                                        .bg(cx.theme().popover)
                                                        .border_1()
                                                        .border_color(cx.theme().border)
                                                        .shadow_md()
                                                        .child(
                                                            Button::new("attach")
                                                                .ghost()
                                                                .w(px(40.))
                                                                .h(px(40.))
                                                                .rounded(px(12.))
                                                                .tooltip("Прикрепить файлы")
                                                                .disabled(matches!(self.compose, Some(Compose::Edit { .. })))
                                                                .on_click(cx.listener(|this, _, _, cx| this.pick_file(cx)))
                                                                .child(
                                                                    Icon::new(Lucide::Plus)
                                                                        .size(px(22.))
                                                                        .text_color(cx.theme().muted_foreground),
                                                                ),
                                                        )
                                                        .child(
                                                            div()
                                                                .flex_1()
                                                                .min_w_0()
                                                                .capture_action(move |_: &Escape, window, cx| {
                                                                    let handled = composer_escape_view
                                                                        .update(cx, |this, cx| {
                                                                            if matches!(this.compose, Some(Compose::Edit { .. } | Compose::Reply { .. })) && this.edit_in_flight.is_none() {
                                                                                this.cancel_compose(window, cx);
                                                                                true
                                                                            } else {
                                                                                false
                                                                            }
                                                                        })
                                                                        .unwrap_or(false);
                                                                    if handled {
                                                                        cx.stop_propagation();
                                                                    }
                                                                })
                                                                .capture_action(move |_: &Paste, window, cx| {
                                                                    let clipboard = cx.read_from_clipboard();
                                                                    let handled = composer_view
                                                                        .update(cx, |this, cx| {
                                                                            this.paste_into_composer(clipboard.as_ref(), window, cx)
                                                                        })
                                                                        .unwrap_or(false);
                                                                    if handled {
                                                                        cx.stop_propagation();
                                                                    }
                                                                })
                                                                .child(
                                                                    Input::new(&self.composer)
                                                                        .appearance(false)
                                                                        .bordered(false)
                                                                        .h(px(44.)),
                                                                ),
                                                        )
                                                        .when(chat.kind != ChatKind::Channel, |this| {
                                                            let open = self.emoji_open;
                                                            this.child(
                                                                Button::new("emoji")
                                                                    .ghost()
                                                                    .selected(open)
                                                                    .w(px(40.))
                                                                    .h(px(40.))
                                                                    .rounded(px(12.))
                                                                    .tooltip("Смайлики и стикеры")
                                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                                        this.emoji_open = !this.emoji_open;
                                                                        if this.emoji_open {
                                                                            this.load_picker_tab_data(cx);
                                                                        } else {
                                                                            cx.notify();
                                                                        }
                                                                    }))
                                                                    .child(
                                                                        Icon::new(Lucide::FaceSlightlySmiling)
                                                                            .size(px(21.))
                                                                            .text_color(if open {
                                                                                palette::link(cx.theme().is_dark())
                                                                            } else {
                                                                                cx.theme().muted_foreground
                                                                            }),
                                                                    ),
                                                            )
                                                        })
                                                        .when(chat.kind != ChatKind::Channel && !can_send, |this| {
                                                            this.child(
                                                                Button::new("voice")
                                                                    .ghost()
                                                                    .w(px(40.))
                                                                    .h(px(40.))
                                                                    .rounded(px(12.))
                                                                    .tooltip("Голосовое из файла")
                                                                    .disabled(matches!(self.compose, Some(Compose::Edit { .. })))
                                                                    .on_click(cx.listener(|this, _, _, cx| this.pick_voice(cx)))
                                                                    .child(
                                                                        Icon::new(Lucide::Mic)
                                                                            .size(px(20.))
                                                                            .text_color(cx.theme().muted_foreground),
                                                                    ),
                                                            )
                                                        })
                                                        .when(can_send, |this| {
                                                            let editing = matches!(self.compose, Some(Compose::Edit { .. }));
                                                            this.child(
                                                                Button::new("send")
                                                                    .primary()
                                                                    .rounded_full()
                                                                    .w(px(40.))
                                                                    .h(px(40.))
                                                                    .tooltip(if editing { "Сохранить" } else { "Отправить" })
                                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                                        this.send_message(window, cx)
                                                                    }))
                                                                    .child(
                                                                        Icon::new(if editing { Lucide::Check } else { Lucide::ArrowUp })
                                                                            .size(px(20.))
                                                                            .text_color(gpui_kit::white()),
                                                                    ),
                                                            )
                                                        }),
                                                )
                                            })
                                            .when(!can_write, |this| {
                                                this.child(
                                                    div()
                                                        .w_full()
                                                        .py_2()
                                                        .text_xs()
                                                        .text_center()
                                                        .text_color(cx.theme().muted_foreground)
                                                        .child(
                                                            "В этом канале писать могут только владелец и модераторы",
                                                        ),
                                                )
                                            }),
                                    ),
                            ),
                    )
                    .when(
                        self.chat_search_open && self.chat_search_chat == Some(chat_id),
                        |this| this.child(self.chat_search_panel(cx)),
                    ),
            )
    }

    /// The chat header while the in-chat search is open: a back button, the
    /// search pill, the match counter and previous/next/close buttons.
    fn chat_search_header(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let total = self.chat_search_hits.len();
        let counter = if self.chat_search_query.is_empty() {
            String::new()
        } else if let Some(ix) = self.chat_search_index {
            format!("{} из {total}", ix + 1)
        } else if total > 0 {
            format!("Найдено: {total}")
        } else if self.chat_search_loading {
            "Ищем…".to_string()
        } else {
            String::new()
        };
        let has_hits = total > 0;
        let muted = cx.theme().muted_foreground;
        h_flex()
            .id("chat-search-header")
            .gap_2()
            .px_4()
            .py_2()
            .items_center()
            .border_b_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().background)
            .child(
                Button::new("chat-search-back")
                    .ghost()
                    .small()
                    .icon(Lucide::ArrowLeft)
                    .tooltip("Закрыть поиск")
                    .on_click(
                        cx.listener(|this, _, window, cx| this.close_chat_search(window, cx)),
                    ),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .h(px(36.))
                    .px_3()
                    .gap_2()
                    .items_center()
                    .rounded(px(10.))
                    .bg(cx.theme().muted)
                    .child(Icon::new(Lucide::Search).size_4().text_color(muted))
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&self.chat_search)
                                .appearance(false)
                                .bordered(false)
                                .h(px(34.))
                                .w_full(),
                        ),
                    ),
            )
            .when(!counter.is_empty(), |this| {
                this.child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(muted)
                        .child(counter),
                )
            })
            .child(
                Button::new("chat-search-prev")
                    .ghost()
                    .small()
                    .icon(Lucide::ChevronUp)
                    .tooltip("Предыдущее совпадение")
                    .disabled(!has_hits)
                    .on_click(cx.listener(|this, _, _, cx| this.chat_search_step(-1, cx))),
            )
            .child(
                Button::new("chat-search-next")
                    .ghost()
                    .small()
                    .icon(Lucide::ChevronDown)
                    .tooltip("Следующее совпадение")
                    .disabled(!has_hits)
                    .on_click(cx.listener(|this, _, _, cx| this.chat_search_step(1, cx))),
            )
            .child(
                Button::new("chat-search-close")
                    .ghost()
                    .small()
                    .icon(Lucide::X)
                    .tooltip("Закрыть поиск")
                    .on_click(
                        cx.listener(|this, _, window, cx| this.close_chat_search(window, cx)),
                    ),
            )
    }

    /// The floating results card of the in-chat search under the header.
    fn chat_search_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let query = self.chat_search_query.clone();
        let muted = cx.theme().muted_foreground;
        let fg = cx.theme().foreground;
        let primary = cx.theme().primary;
        let hover = cx.theme().secondary_hover;
        let selected_bg = palette::selected_row(cx.theme().is_dark());
        let mark_bg = primary.opacity(0.24);
        let count_label = if query.is_empty() {
            String::new()
        } else {
            match self.chat_search_total {
                Some(total) => format!("Найдено: {total}"),
                None if self.chat_search_hits.is_empty() => String::new(),
                None => format!("Найдено: {}", self.chat_search_hits.len()),
            }
        };
        let mut body = v_flex()
            .id("chat-search-body")
            .w_full()
            .max_h(px(340.))
            .overflow_y_scroll();
        if query.is_empty() {
            body = body.child(
                div()
                    .px_4()
                    .py_4()
                    .text_sm()
                    .text_color(muted)
                    .child("Введите слово или фразу — поиск идёт по сообщениям этого чата."),
            );
        } else if self.chat_search_hits.is_empty() {
            let text = if self.chat_search_loading {
                "Ищем…".to_string()
            } else if let Some(error) = &self.chat_search_error {
                error.clone()
            } else {
                "Ничего не найдено.".to_string()
            };
            body = body.child(div().px_4().py_4().text_sm().text_color(muted).child(text));
        } else {
            for (ix, hit) in self.chat_search_hits.iter().enumerate() {
                let m = &hit.message;
                let time = m.time;
                let selected = self.chat_search_index == Some(ix);
                let who = if m.out {
                    "Вы".to_string()
                } else {
                    m.sender.clone()
                };
                let hay = if m.text.trim().is_empty() {
                    m.preview()
                } else {
                    m.text.clone()
                };
                let snippet = search_snippet(&hay, &query, 120);
                let highlighted = highlighted_text(&snippet, &query, mark_bg, fg);
                body = body.child(
                    h_flex()
                        .id(("chat-search-hit", ix as u64))
                        .w_full()
                        .gap_3()
                        .px_4()
                        .py_2()
                        .items_start()
                        .cursor_pointer()
                        .when(selected, |this| this.bg(selected_bg))
                        .hover(move |this| this.bg(hover))
                        .on_click(cx.listener(move |this, _, _, cx| this.chat_search_pick(ix, cx)))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_0p5()
                                .child(
                                    h_flex()
                                        .w_full()
                                        .gap_2()
                                        .items_center()
                                        .when(!who.is_empty(), |this| {
                                            this.child(
                                                div()
                                                    .flex_shrink_0()
                                                    .text_xs()
                                                    .font_semibold()
                                                    .text_color(primary)
                                                    .child(who),
                                            )
                                        })
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .text_xs()
                                                .text_color(muted)
                                                .child(hit_time(time)),
                                        ),
                                )
                                .child(div().text_sm().text_color(fg).child(highlighted)),
                        ),
                );
            }
        }
        let heading = if query.is_empty() {
            "Поиск по сообщениям".to_string()
        } else if count_label.is_empty() {
            format!("Поиск: «{query}»")
        } else {
            count_label
        };
        let mut card = v_flex()
            .id("chat-search-card")
            .w(px(CANVAS_W))
            .max_w_full()
            .rounded(px(14.))
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().popover)
            .shadow_md()
            .overflow_hidden()
            .occlude()
            .child(
                h_flex()
                    .w_full()
                    .px_4()
                    .py_2()
                    .gap_2()
                    .items_center()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(muted)
                            .child(heading),
                    )
                    .when(self.chat_search_loading || self.chat_search_more, |this| {
                        this.child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .text_color(muted)
                                .child("Ищем…"),
                        )
                    })
                    .when(self.chat_search_marker.is_some(), |this| {
                        this.child(
                            Button::new("chat-search-more")
                                .ghost()
                                .xsmall()
                                .label("Показать ещё")
                                .disabled(self.chat_search_loading || self.chat_search_more)
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.chat_search_next_page(cx)),
                                ),
                        )
                    }),
            );
        if let Some(error) = &self.chat_search_error
            && !self.chat_search_hits.is_empty()
        {
            card = card.child(
                div()
                    .px_4()
                    .py_2()
                    .text_xs()
                    .text_color(cx.theme().danger)
                    .child(error.clone()),
            );
        }
        card = card.child(body);
        h_flex()
            .absolute()
            .top(px(8.))
            .left_0()
            .right_0()
            .justify_center()
            .px_4()
            .child(card)
            .into_any_element()
    }

    /// The bar above the history: back, photo, title, and typing or subscribers under it.
    /// A click on the title opens or closes the profile panel.
    fn chat_header(&self, chat: &ChatRow, cx: &mut Context<Self>) -> Stateful<Div> {
        if self.chat_search_open && self.chat_search_chat == Some(chat.id) {
            return self.chat_search_header(cx);
        }
        let (subtitle, highlight) = match self.typing_label(chat) {
            Some(typing) => (Some(typing), true),
            None => (chat.members_line(), false),
        };
        let chat_id = chat.id;
        let load_members = matches!(chat.kind, ChatKind::Group | ChatKind::Channel);
        let channel = chat.kind == ChatKind::Channel;
        h_flex()
            .id("chat-header")
            .gap_2()
            .px_4()
            .py_2()
            .items_center()
            .border_b_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().background)
            .child(
                Button::new("chat-back")
                    .ghost()
                    .small()
                    .icon(Lucide::ArrowLeft)
                    .tooltip("К списку чатов")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.stash_composer_draft(cx);
                        if let Screen::Main { selected, .. } = &mut this.screen {
                            *selected = None;
                        }
                        this.history_for = None;
                        this.page = ChatPage::Chat;
                        this.emoji_open = false;
                        this.picker_stickers = false;
                        this.compose = None;
                        this.menu_row = None;
                        this.chat_search_open = false;
                        this.chat_search_chat = None;
                        this.reset_chat_search();
                        this.highlight_message = None;
                        cx.notify();
                    })),
            )
            .child(
                h_flex()
                    .id("chat-title")
                    .flex_1()
                    .min_w_0()
                    .gap_3()
                    .items_center()
                    .px_1()
                    .py_1()
                    .rounded(cx.theme().radius)
                    .hover(|this| this.bg(cx.theme().secondary_hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.info_menu_open = false;
                        this.page = if this.page == ChatPage::Info {
                            ChatPage::Chat
                        } else {
                            ChatPage::Info
                        };
                        if this.page == ChatPage::Info
                            && load_members
                            && this.members_chat != Some(chat_id)
                        {
                            let _ = this.commands.send(UiCommand::LoadMembers { chat_id });
                        }
                        if this.page == ChatPage::Info
                            && load_members
                            && this.invite_links_chat != Some(chat_id)
                        {
                            this.load_invite_links(chat_id, channel);
                        }
                        cx.notify();
                    }))
                    .child(self.avatar(&chat.title, chat.avatar.as_ref(), 36., cx))
                    .child(
                        v_flex()
                            .min_w_0()
                            .child(div().font_semibold().truncate().child(chat.title.clone()))
                            .when_some(subtitle, |this, line| {
                                this.child(
                                    div()
                                        .text_xs()
                                        .text_color(if highlight {
                                            palette::link(cx.theme().is_dark())
                                        } else {
                                            cx.theme().muted_foreground
                                        })
                                        .child(line),
                                )
                            }),
                    ),
            )
            .when(self.ui.ghost, |this| {
                let dark = cx.theme().is_dark();
                this.child(
                    h_flex()
                        .id("ghost-indicator")
                        .flex_shrink_0()
                        .gap_1()
                        .items_center()
                        .px_2()
                        .py_1()
                        .rounded_full()
                        .bg(palette::brand_soft(dark))
                        .child(
                            Icon::new(Lucide::Shield)
                                .size(px(14.))
                                .text_color(palette::link(dark)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .text_color(palette::link(dark))
                                .child("Призрак"),
                        ),
                )
            })
            .child(
                Button::new("chat-search")
                    .ghost()
                    .small()
                    .icon(Lucide::Search)
                    .tooltip(if chat.kind == ChatKind::Channel {
                        "Поиск в канале"
                    } else {
                        "Поиск в чате"
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let placeholder = if channel {
                            "Поиск в канале"
                        } else {
                            "Поиск в чате"
                        };
                        this.open_chat_search(chat_id, placeholder, window, cx);
                    })),
            )
    }

    /// The full-screen "Инфо" page of the open chat: a header, the profile card,
    /// and the tabs over the chat's shared media.
    fn render_info(&self, chat: &ChatRow, cx: &mut Context<Self>) -> Div {
        let chat_id = chat.id;
        let kind = chat.kind;
        let title = chat.title.clone();
        let peer = self
            .contacts
            .iter()
            .find(|c| c.chat_id == Some(chat_id))
            .map(|c| (c.id, c.name.clone()));
        let can_rename = kind != ChatKind::Saved && (kind != ChatKind::Dialog || peer.is_some());
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if this.info_menu_open {
                        this.info_menu_open = false;
                        cx.notify();
                    }
                }),
            )
            .child(
                h_flex()
                    .w_full()
                    .flex_shrink_0()
                    .gap_2()
                    .px_4()
                    .py_2()
                    .items_center()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().background)
                    .child(
                        Button::new("info-back")
                            .ghost()
                            .small()
                            .icon(Lucide::ArrowLeft)
                            .tooltip("К чату")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.page = ChatPage::Chat;
                                this.info_menu_open = false;
                                cx.notify();
                            })),
                    )
                    .child(div().flex_1().text_center().font_semibold().child("Инфо"))
                    .when(can_rename, |this| {
                        this.child(
                            Button::new("info-rename")
                                .ghost()
                                .small()
                                .icon(Lucide::Pencil)
                                .tooltip("Переименовать")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.info_menu_open = false;
                                    if kind == ChatKind::Dialog {
                                        if let Some((contact_id, name)) = peer.clone() {
                                            this.ask_rename_contact(contact_id, name, window, cx);
                                        }
                                    } else {
                                        this.ask_rename_chat(chat_id, title.clone(), window, cx);
                                    }
                                })),
                        )
                    })
                    .when(!can_rename, |this| this.child(div().w(px(28.)))),
            )
            .child(
                div()
                    .id("info-scroll")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scroll()
                    .bg(cx.theme().muted)
                    .child(
                        h_flex().w_full().justify_center().px_4().py_6().child(
                            v_flex()
                                .w(px(INFO_COLUMN_W))
                                .max_w_full()
                                .gap_3()
                                .child(self.render_profile(chat, cx))
                                .child(self.info_tabs(chat.id, cx)),
                        ),
                    ),
            )
    }

    /// The tabs over the chat's shared media, and the picked one's contents.
    fn info_tabs(&self, chat_id: i64, cx: &mut Context<Self>) -> Div {
        let messages = self
            .histories
            .get(&chat_id)
            .map(|h| h.messages.as_slice())
            .unwrap_or(&[]);
        let mut media: Vec<AnyElement> = Vec::new();
        let mut files: Vec<AnyElement> = Vec::new();
        let mut voice: Vec<AnyElement> = Vec::new();
        let mut links: Vec<AnyElement> = Vec::new();
        let mut link_ix = 0u64;
        for message in messages {
            for attachment in &message.attachments {
                match attachment {
                    Attachment::Photo { url, .. } => {
                        media.push(Self::info_thumb(self.images.get(url), false, None, cx));
                    }
                    Attachment::Video {
                        thumbnail,
                        duration,
                        ..
                    } => {
                        media.push(Self::info_thumb(
                            thumbnail.as_ref().and_then(|thumb| self.images.get(thumb)),
                            true,
                            Some(media_duration(*duration)),
                            cx,
                        ));
                    }
                    Attachment::File { name, size, .. } => {
                        files.push(Self::info_line(
                            Lucide::Paperclip,
                            format!("{name} · {}", human_size(*size)),
                            cx,
                        ));
                    }
                    Attachment::Audio { duration, .. } => {
                        voice.push(Self::info_line(Lucide::Mic, media_duration(*duration), cx));
                    }
                    Attachment::Share { url, title, .. } => {
                        let label = if title.is_empty() {
                            url.clone()
                        } else {
                            title.clone()
                        };
                        links.push(Self::info_line(Lucide::Reply, label, cx));
                    }
                    _ => {}
                }
            }
            for url in uncovered_max_links(message) {
                let copy = url.clone();
                links.push(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .py_1()
                        .items_center()
                        .child(div().flex_1().min_w_0().text_sm().truncate().child(url))
                        .child(
                            Button::new(("info-link-copy", link_ix))
                                .ghost()
                                .xsmall()
                                .label("Копировать")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                                    if matches!(this.screen, Screen::Main { .. }) {
                                        this.show_toast("Ссылка скопирована".into(), cx);
                                    }
                                    cx.notify();
                                })),
                        )
                        .into_any_element(),
                );
                link_ix += 1;
            }
        }
        let tabs = [
            (InfoTab::Media, "Медиа"),
            (InfoTab::Files, "Файлы"),
            (InfoTab::Voice, "Голосовые"),
            (InfoTab::Links, "Ссылки"),
        ];
        let body = match self.info_tab {
            InfoTab::Media => Self::info_grid(media, "Медиа пока нет", cx),
            InfoTab::Files => Self::info_list(files, "Файлов пока нет", cx),
            InfoTab::Voice => Self::info_list(voice, "Голосовых пока нет", cx),
            InfoTab::Links => Self::info_list(links, "Ссылок пока нет", cx),
        };
        v_flex()
            .w_full()
            .rounded(px(14.))
            .bg(cx.theme().background)
            .overflow_hidden()
            .child(
                h_flex()
                    .w_full()
                    .gap_4()
                    .px_4()
                    .pt_3()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .children(tabs.into_iter().enumerate().map(|(i, (tab, label))| {
                        let active = self.info_tab == tab;
                        v_flex()
                            .id(("info-tab", i as u64))
                            .pb_2()
                            .cursor_pointer()
                            .border_b_2()
                            .border_color(if active {
                                cx.theme().primary
                            } else {
                                cx.theme().background
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.info_tab = tab;
                                this.info_menu_open = false;
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .text_sm()
                                    .when(active, |this| this.font_semibold())
                                    .text_color(if active {
                                        cx.theme().primary
                                    } else {
                                        cx.theme().muted_foreground
                                    })
                                    .child(label),
                            )
                    })),
            )
            .child(body)
    }

    /// One tile of the info page's media grid.
    fn info_thumb(
        image: Option<&ImageState>,
        video: bool,
        length: Option<String>,
        cx: &App,
    ) -> AnyElement {
        let size = 92.;
        if let Some(ImageState::Ready(image)) = image {
            return div()
                .w(px(size))
                .h(px(size))
                .flex_shrink_0()
                .rounded(px(10.))
                .overflow_hidden()
                .child(
                    img(image.clone())
                        .size(px(size))
                        .object_fit(ObjectFit::Cover),
                )
                .into_any_element();
        }
        let icon = if video {
            Lucide::Play
        } else {
            Lucide::Paperclip
        };
        v_flex()
            .w(px(size))
            .h(px(size))
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .gap_1()
            .rounded(px(10.))
            .bg(cx.theme().muted)
            .child(
                Icon::new(icon)
                    .size_5()
                    .text_color(cx.theme().muted_foreground),
            )
            .when_some(length, |this, length| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(length),
                )
            })
            .into_any_element()
    }

    /// One row of the info page's lists.
    fn info_line(icon: Lucide, text: String, cx: &App) -> AnyElement {
        h_flex()
            .w_full()
            .gap_2()
            .py_1()
            .items_center()
            .child(
                Icon::new(icon)
                    .size_5()
                    .text_color(cx.theme().muted_foreground),
            )
            .child(div().min_w_0().text_sm().truncate().child(text))
            .into_any_element()
    }

    /// The media grid, or a note when it is empty.
    fn info_grid(items: Vec<AnyElement>, empty: &str, cx: &App) -> AnyElement {
        if items.is_empty() {
            return Self::info_empty(empty, cx);
        }
        h_flex()
            .w_full()
            .p_4()
            .flex_wrap()
            .gap_2()
            .children(items)
            .into_any_element()
    }

    /// A vertical list of rows, or a note when it is empty.
    fn info_list(items: Vec<AnyElement>, empty: &str, cx: &App) -> AnyElement {
        if items.is_empty() {
            return Self::info_empty(empty, cx);
        }
        v_flex()
            .w_full()
            .p_4()
            .gap_1()
            .children(items)
            .into_any_element()
    }

    /// The note shown by an empty tab of the info page.
    fn info_empty(text: &str, cx: &App) -> AnyElement {
        div()
            .w_full()
            .p_4()
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .child(text.to_string())
            .into_any_element()
    }

    /// The chat's card on the info page: photo, actions, members, description, link.
    fn render_profile(&self, chat: &ChatRow, cx: &mut Context<Self>) -> Div {
        let muted = cx.theme().muted_foreground;
        let chat_id = chat.id;
        let kind = match chat.kind {
            ChatKind::Dialog => "Личный чат",
            ChatKind::Saved => "Избранное: заметки для себя",
            ChatKind::Group => "Группа",
            ChatKind::Channel => "Канал",
        };
        let subtitle = chat.members_line().unwrap_or_else(|| kind.to_string());
        let link = chat.link.clone();
        let primary = cx.theme().primary;
        let card_bg = cx.theme().background;
        let hover_bg = cx.theme().secondary_hover;
        let tile = move |id: &'static str, icon: Lucide, label: &'static str| {
            v_flex()
                .id(id)
                .flex_1()
                .h(px(72.))
                .items_center()
                .justify_center()
                .gap_1()
                .rounded(px(14.))
                .bg(card_bg)
                .cursor_pointer()
                .hover(move |this| this.bg(hover_bg))
                .child(Icon::new(icon).size_5().text_color(primary))
                .child(
                    div()
                        .text_xs()
                        .font_medium()
                        .text_color(primary)
                        .child(label),
                )
        };
        let muted_chat = chat.muted;
        v_flex()
            .w_full()
            .gap_3()
            .child(
                v_flex()
                    .w_full()
                    .items_center()
                    .gap_1()
                    .pt_2()
                    .child(self.avatar(&chat.title, chat.avatar.as_ref(), 92., cx))
                    .child(
                        div()
                            .mt_2()
                            .text_xl()
                            .font_semibold()
                            .text_center()
                            .child(chat.title.clone()),
                    )
                    .child(div().text_sm().text_color(muted).child(subtitle)),
            )
            .child(
                h_flex()
                    .relative()
                    .w_full()
                    .gap_2()
                    .child(
                        tile("info-chat", Lucide::MessageCircle, "Чат").on_click(cx.listener(
                            |this, _, _, cx| {
                                this.page = ChatPage::Chat;
                                this.info_menu_open = false;
                                cx.notify();
                            },
                        )),
                    )
                    .child(
                        tile("info-call", Lucide::Phone, "Звонок").on_click(cx.listener(
                            |this, _, _, cx| this.notice("Звонки пока не поддерживаются", cx),
                        )),
                    )
                    .child(
                        tile("info-video", Lucide::Video, "Видео").on_click(cx.listener(
                            |this, _, _, cx| this.notice("Видеозвонки пока не поддерживаются", cx),
                        )),
                    )
                    .child(
                        tile(
                            "info-mute",
                            if muted_chat {
                                Lucide::BellOff
                            } else {
                                Lucide::Bell
                            },
                            "Звук",
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.info_menu_open = false;
                            this.send(
                                UiCommand::SetMuted {
                                    chat_id,
                                    muted: !muted_chat,
                                },
                                cx,
                            );
                        })),
                    )
                    .child(
                        tile("info-more", Lucide::Ellipsis, "Ещё")
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.info_menu_open = !this.info_menu_open;
                                cx.notify();
                            })),
                    )
                    .when(self.info_menu_open, |this| {
                        this.child(deferred(
                            div()
                                .absolute()
                                .top_full()
                                .right_0()
                                .mt_2()
                                .child(self.info_more_menu(chat, cx)),
                        ))
                    }),
            )
            .child(
                v_flex()
                    .w_full()
                    .rounded(px(14.))
                    .bg(cx.theme().background)
                    .p_4()
                    .gap_3()
                    .when(!chat.description.is_empty(), |this| {
                        let label = if chat.kind == ChatKind::Dialog {
                            "О себе"
                        } else {
                            "Описание"
                        };
                        this.child(Self::info_row(label, chat.description.clone(), cx))
                    })
                    .when(!link.is_empty(), |this| {
                        this.child(
                            v_flex()
                                .gap_1()
                                .child(div().text_xs().text_color(muted).child("Ссылка"))
                                .child(
                                    h_flex()
                                        .w_full()
                                        .gap_2()
                                        .items_center()
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .text_sm()
                                                .text_color(primary)
                                                .child(link.clone()),
                                        )
                                        .child(
                                            Button::new("profile-copy-link")
                                                .ghost()
                                                .small()
                                                .icon(Lucide::Copy)
                                                .tooltip("Скопировать ссылку")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    cx.write_to_clipboard(
                                                        ClipboardItem::new_string(link.clone()),
                                                    );
                                                    if matches!(this.screen, Screen::Main { .. }) {
                                                        this.show_toast(
                                                            "Ссылка скопирована".into(),
                                                            cx,
                                                        );
                                                    }
                                                    cx.notify();
                                                })),
                                        ),
                                ),
                        )
                    })
                    .child(Self::info_row("Тип", kind.to_string(), cx)),
            )
            .when(
                self.members_chat == Some(chat.id) && !self.members.is_empty(),
                |this| {
                    this.child(
                        v_flex()
                            .w_full()
                            .rounded(px(14.))
                            .bg(cx.theme().background)
                            .p_4()
                            .gap_2()
                            .child(
                                h_flex()
                                    .w_full()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted)
                                            .child(format!("Участники: {}", self.members.len())),
                                    )
                                    .child(
                                        Button::new("member-add")
                                            .ghost()
                                            .xsmall()
                                            .icon(Lucide::Plus)
                                            .label("Добавить")
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.ask_add_member(chat_id, window, cx)
                                            })),
                                    ),
                            )
                            .children(self.members.iter().take(50).map(|member| {
                                let member_id = member.id;
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(self.avatar(
                                        &member.name,
                                        member.avatar.as_ref(),
                                        28.,
                                        cx,
                                    ))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_sm()
                                            .truncate()
                                            .child(member.name.clone()),
                                    )
                                    .child(
                                        Button::new(("member-admin", member_id as u64))
                                            .ghost()
                                            .xsmall()
                                            .label("A+")
                                            .tooltip("Сделать админом")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.set_admin(chat_id, member_id, true, cx)
                                            })),
                                    )
                                    .child(
                                        Button::new(("member-unadmin", member_id as u64))
                                            .ghost()
                                            .xsmall()
                                            .label("A−")
                                            .tooltip("Снять админа")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.set_admin(chat_id, member_id, false, cx)
                                            })),
                                    )
                                    .child(
                                        Button::new(("member-remove", member_id as u64))
                                            .ghost()
                                            .xsmall()
                                            .icon(Lucide::X)
                                            .tooltip("Удалить из чата")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.remove_member(chat_id, member_id, cx)
                                            })),
                                    )
                                    .into_any_element()
                            })),
                    )
                },
            )
            .when(
                matches!(chat.kind, ChatKind::Group | ChatKind::Channel),
                |this| {
                    let channel = chat.kind == ChatKind::Channel;
                    this.child(
                        v_flex()
                            .w_full()
                            .rounded(px(14.))
                            .bg(cx.theme().background)
                            .p_4()
                            .gap_2()
                            .child(
                                h_flex()
                                    .w_full()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted)
                                            .child("Ссылки-приглашения"),
                                    )
                                    .child(
                                        Button::new("invite-create")
                                            .ghost()
                                            .xsmall()
                                            .label("Создать")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.create_invite_link(chat_id, channel, cx)
                                            })),
                                    ),
                            )
                            .when(self.invite_links_chat == Some(chat_id), |this| {
                                if self.invite_links_loading {
                                    this.child(div().text_sm().text_color(muted).child("Загрузка…"))
                                } else if self.invite_links.is_empty() {
                                    this.child(
                                        div().text_sm().text_color(muted).child("Ссылок пока нет."),
                                    )
                                } else {
                                    this.children(self.invite_links.iter().map(|link| {
                                        let id = link.id;
                                        let url = link.link.clone();
                                        let copy_url = url.clone();
                                        let label = if link.title.is_empty() {
                                            url
                                        } else {
                                            format!("{} — {url}", link.title)
                                        };
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .text_sm()
                                                    .truncate()
                                                    .child(label),
                                            )
                                            .child(
                                                Button::new(("invite-copy", id as u64))
                                                    .ghost()
                                                    .xsmall()
                                                    .label("Копировать")
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            cx.write_to_clipboard(
                                                                ClipboardItem::new_string(
                                                                    copy_url.clone(),
                                                                ),
                                                            );
                                                            if matches!(
                                                                this.screen,
                                                                Screen::Main { .. }
                                                            ) {
                                                                this.show_toast(
                                                                    "Ссылка скопирована".into(),
                                                                    cx,
                                                                );
                                                            }
                                                            cx.notify();
                                                        },
                                                    )),
                                            )
                                            .child(
                                                Button::new(("invite-delete", id as u64))
                                                    .ghost()
                                                    .xsmall()
                                                    .label("Удалить")
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.delete_invite_link(
                                                                chat_id, channel, id, cx,
                                                            )
                                                        },
                                                    )),
                                            )
                                            .into_any_element()
                                    }))
                                }
                            }),
                    )
                },
            )
    }

    /// The "Ещё" dropdown of the info page: pin, unread, archive, clear history,
    /// block and leave or delete — the same actions as the chat's right-click menu.
    fn info_more_menu(&self, chat: &ChatRow, cx: &mut Context<Self>) -> Stateful<Div> {
        let chat_id = chat.id;
        let pinned = chat.pin_index > 0;
        let unread = chat.unread;
        let kind = chat.kind;
        let peer = self
            .contacts
            .iter()
            .find(|c| c.chat_id == Some(chat_id))
            .map(|c| (c.id, c.blocked));
        let message_id = self.histories.get(&chat_id).and_then(|h| {
            h.messages
                .iter()
                .rev()
                .find(|m| m.id != 0 && m.delivery == Delivery::Sent)
                .map(|m| m.id)
        });
        let muted_icon = cx.theme().muted_foreground;
        let fg = cx.theme().foreground;
        let danger = cx.theme().danger;
        let hover_bg = cx.theme().secondary_hover;
        let item = move |id: &'static str, icon: Lucide, label: &str, destructive: bool| {
            h_flex()
                .id(id)
                .w_full()
                .gap_3()
                .px_3()
                .py_2()
                .rounded(px(8.))
                .cursor_pointer()
                .hover(move |this| this.bg(hover_bg))
                .child(Icon::new(icon).size_4().text_color(if destructive {
                    danger
                } else {
                    muted_icon
                }))
                .child(
                    div()
                        .text_sm()
                        .text_color(if destructive { danger } else { fg })
                        .child(label.to_string()),
                )
        };
        let mut menu = v_flex()
            .id("info-more-menu")
            .w(px(248.))
            .p(px(6.))
            .gap(px(2.))
            .rounded(px(12.))
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().popover)
            .shadow_md()
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                item(
                    "info-menu-pin",
                    if pinned { Lucide::PinOff } else { Lucide::Pin },
                    if pinned {
                        "Открепить"
                    } else {
                        "Закрепить"
                    },
                    false,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.info_menu_open = false;
                    this.send(
                        UiCommand::SetPinned {
                            chat_id,
                            pinned: !pinned,
                        },
                        cx,
                    );
                })),
            );
        if unread == 0 {
            menu = menu.child(
                item(
                    "info-menu-unread",
                    Lucide::Mail,
                    "Пометить непрочитанным",
                    false,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.info_menu_open = false;
                    this.send(
                        UiCommand::MarkUnread {
                            chat_id,
                            message_id,
                        },
                        cx,
                    );
                })),
            );
        }
        menu = menu
            .child(
                item("info-menu-archive", Lucide::Archive, "В архив", false).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.info_menu_open = false;
                        this.archive_chat(chat_id, cx);
                    },
                )),
            )
            .child(
                item(
                    "info-menu-clear",
                    Lucide::Eraser,
                    "Стереть переписку",
                    false,
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.info_menu_open = false;
                    this.ask_clear_history(chat_id, window, cx);
                })),
            );
        if let Some((contact_id, blocked)) = peer {
            menu = menu.child(
                item(
                    "info-menu-block",
                    Lucide::Ban,
                    if blocked {
                        "Разблокировать"
                    } else {
                        "Заблокировать"
                    },
                    true,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.info_menu_open = false;
                    this.set_contact_blocked(contact_id, !blocked, cx);
                })),
            );
        }
        if kind != ChatKind::Saved {
            let leave = matches!(kind, ChatKind::Group | ChatKind::Channel);
            menu = menu.child(
                item(
                    "info-menu-remove",
                    Lucide::Trash,
                    if leave {
                        "Выйти из чата"
                    } else {
                        "Удалить чат"
                    },
                    true,
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.info_menu_open = false;
                    this.ask_remove(chat_id, leave, window, cx);
                })),
            );
        }
        menu
    }

    /// Show a short line in the status bar of the chat list.
    fn notice(&mut self, text: &str, cx: &mut Context<Self>) {
        self.show_toast(text.to_string(), cx);
    }

    /// Plain emoji the picker offers. Animated ones come from the server.
    const EMOJI: &'static [&'static str] = &[
        "😀", "😁", "😂", "🤣", "😊", "😍", "😘", "😎", "🤔", "😴", "😢", "😭", "😡", "🤯", "👍",
        "👎", "👏", "🙏", "🔥", "❤️", "🎉", "✅", "❌", "⭐", "💯", "🤝", "👀", "💪", "🎂", "🚀",
    ];

    /// The plate above the composer: plain emoji, then the animated ones that play.
    /// Load animoji or sticker packs for the currently selected picker tab.
    fn load_picker_tab_data(&mut self, cx: &mut Context<Self>) {
        if self.picker_stickers {
            if self.sticker_catalog.is_none()
                && !self.sticker_loading
                && self.commands.send(UiCommand::LoadStickers).is_ok()
            {
                self.sticker_loading = true;
            }
        } else if self.animoji.is_none()
            && !self.animoji_loading
            && self.commands.send(UiCommand::LoadAnimoji).is_ok()
        {
            self.animoji_loading = true;
        }
        cx.notify();
    }

    /// One emoji/sticker panel with tabs inside it, so the composer bar needs
    /// only a single smile button and no separate square "document" sticker icon.
    fn picker_panel(&self, cx: &mut Context<Self>) -> Div {
        v_flex()
            .w_full()
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .px_3()
                    .pt_2()
                    .pb_1()
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .child(
                                Button::new("picker-tab-emoji")
                                    .ghost()
                                    .small()
                                    .selected(!self.picker_stickers)
                                    .icon(Lucide::FaceSlightlySmiling)
                                    .label("Смайлики")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.picker_stickers = false;
                                        this.load_picker_tab_data(cx);
                                    })),
                            )
                            .child(
                                Button::new("picker-tab-stickers")
                                    .ghost()
                                    .small()
                                    .selected(self.picker_stickers)
                                    .icon(Lucide::Sticker)
                                    .label("Стикеры")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.picker_stickers = true;
                                        this.load_picker_tab_data(cx);
                                    })),
                            ),
                    )
                    .child(
                        Button::new("picker-close")
                            .ghost()
                            .xsmall()
                            .icon(Lucide::X)
                            .tooltip("Закрыть панель")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.emoji_open = false;
                                cx.notify();
                            })),
                    ),
            )
            .child(if self.picker_stickers {
                self.sticker_panel(cx).into_any_element()
            } else {
                self.emoji_panel(cx).into_any_element()
            })
    }

    fn emoji_panel(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let faces = self.animoji.clone().unwrap_or_default();
        v_flex()
            .id("emoji-panel")
            .w_full()
            .max_h(px(220.))
            .overflow_y_scroll()
            .px_3()
            .pt_1()
            .pb_3()
            .gap_2()
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_1()
                    .children(Self::EMOJI.iter().enumerate().map(|(i, emoji)| {
                        let chosen = (*emoji).to_string();
                        Button::new(("moji", i as u64))
                            .xsmall()
                            .ghost()
                            .label(*emoji)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.insert_emoji(&chosen, None, window, cx);
                            }))
                    })),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child("Анимированные"),
            )
            .child(if self.animoji_loading && faces.is_empty() {
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child("Загрузка…")
                    .into_any_element()
            } else if faces.is_empty() {
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(
                        self.animoji_note
                            .clone()
                            .unwrap_or_else(|| "Анимированных смайликов нет".to_string()),
                    )
                    .into_any_element()
            } else {
                h_flex()
                    .flex_wrap()
                    .gap_1()
                    .children(faces.into_iter().enumerate().map(|(i, face)| {
                        let chosen = face.clone();
                        div()
                            .id(("face", i as u64))
                            .w(px(36.))
                            .h(px(36.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(cx.theme().radius_tokens().sm)
                            .hover(|this| this.bg(cx.theme().secondary_hover))
                            .child(self.animoji_view(&face.lottie_url, &face.emoji))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.insert_emoji(&chosen.emoji, Some(chosen.clone()), window, cx);
                            }))
                            .into_any_element()
                    }))
                    .into_any_element()
            })
    }

    /// The sticker sets above the composer: pack tabs, then a grid of images.
    fn sticker_panel(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let Some(chat_id) = self.history_for.or(match &self.screen {
            Screen::Main { selected, .. } => *selected,
            _ => None,
        }) else {
            return v_flex().id("sticker-panel");
        };
        let catalog = self.sticker_catalog.clone().unwrap_or_default();
        let mut packs: Vec<(String, Vec<max_core::stickers::StickerFace>)> = Vec::new();
        if !catalog.recent.is_empty() {
            packs.push(("Недавние".into(), catalog.recent));
        }
        for pack in &catalog.packs {
            packs.push((pack.name.clone(), pack.stickers.clone()));
        }
        let selected = if packs.is_empty() {
            0
        } else {
            self.sticker_pack.min(packs.len() - 1)
        };
        let muted = cx.theme().muted_foreground;
        let mut panel = v_flex()
            .id("sticker-panel")
            .w_full()
            .max_h(px(220.))
            .overflow_y_scroll()
            .px_3()
            .pt_1()
            .pb_3()
            .gap_2();
        if !packs.is_empty() {
            panel = panel.child(
                h_flex()
                    .id("sticker-packs")
                    .w_full()
                    .gap_1()
                    .overflow_x_scroll()
                    .children(packs.iter().enumerate().map(|(i, (name, _))| {
                        Button::new(("sticker-pack", i as u64))
                            .small()
                            .when(i == selected, |this| this.primary())
                            .when(i != selected, |this| this.ghost())
                            .label(name.clone())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.sticker_pack = i;
                                cx.notify();
                            }))
                    })),
            );
        }
        panel = if self.sticker_loading && packs.is_empty() {
            panel.child(div().text_sm().text_color(muted).child("Загрузка…"))
        } else if packs.is_empty() {
            let text = self
                .sticker_note
                .clone()
                .unwrap_or_else(|| "Стикеров нет.".to_string());
            panel.child(div().text_sm().text_color(muted).child(text))
        } else {
            let faces = packs[selected].1.clone();
            let mut grid = h_flex().flex_wrap().gap_1();
            for face in faces {
                let id = face.id;
                let url = face.url.clone();
                let content = match self.images.get(&url) {
                    Some(ImageState::Ready(image)) => img(image.clone())
                        .size(px(48.))
                        .object_fit(ObjectFit::Contain)
                        .into_any_element(),
                    _ => div().size(px(48.)).into_any_element(),
                };
                grid = grid.child(
                    div()
                        .id(("sticker", id as u64))
                        .size(px(56.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(cx.theme().radius_tokens().sm)
                        .hover(|this| this.bg(cx.theme().secondary_hover))
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.send_sticker(chat_id, id, cx)),
                        )
                        .child(content),
                );
            }
            panel.child(grid)
        };
        panel
    }

    /// Send one sticker; the message arrives from the server reply.
    fn send_sticker(&mut self, chat_id: i64, sticker_id: i64, cx: &mut Context<Self>) {
        if matches!(self.compose, Some(Compose::Edit { .. })) {
            self.show_toast(
                "Во время правки можно менять текст, а не прикреплять стикеры".into(),
                cx,
            );
            return;
        }
        if self
            .commands
            .send(UiCommand::SendSticker {
                chat_id,
                sticker_id,
            })
            .is_ok()
            && matches!(self.screen, Screen::Main { .. })
        {
            self.show_toast("Стикер отправляется…".into(), cx);
            cx.notify();
        }
    }

    /// Load and play one voice message; the backend resolves `AUDIO_PLAY` when no URL is given.
    fn play_audio(
        &mut self,
        chat_id: i64,
        message_id: i64,
        audio_id: i64,
        token: Option<String>,
        url: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self
            .commands
            .send(UiCommand::PlayAudio {
                chat_id,
                message_id,
                audio_id,
                token,
                url,
            })
            .is_ok()
            && matches!(self.screen, Screen::Main { .. })
        {
            self.show_toast("Загружается голосовое…".into(), cx);
            cx.notify();
        }
    }

    /// Flip a cached transcript between shown and hidden without touching the network,
    /// remeasuring the row height and read-mark check for the changed bubble.
    fn toggle_transcript(&mut self, key: (i64, i64), cx: &mut Context<Self>) {
        if self.transcript_open.remove(&key) {
            // now hidden
        } else {
            self.transcript_open.insert(key);
        }
        self.remeasure_id(key.0, key.1);
        self.invalidate_read_check();
        cx.notify();
    }

    /// Remeasure transcript bubbles whose reveal height changed on the previous frame.
    /// Must run outside list layout (`render_chat` before building `list`).
    fn sync_transcript_reveals(&self, chat_id: i64) {
        let mut dirty = self.transcript_dirty.borrow_mut();
        if dirty.is_empty() {
            return;
        }
        let keys: Vec<i64> = dirty
            .iter()
            .filter_map(|(cid, mid)| (*cid == chat_id).then_some(*mid))
            .collect();
        dirty.retain(|(cid, _)| *cid != chat_id);
        drop(dirty);
        let Some(history) = self.histories.get(&chat_id) else {
            return;
        };
        for message_id in keys {
            if message_id != 0
                && let Some(ix) = history.messages.iter().position(|m| m.id == message_id)
            {
                self.history_list.remeasure_items(ix..ix + 1);
            }
        }
    }

    /// Ask the server to transcribe one voice message (or toggle a known text locally).
    fn transcribe_audio(
        &mut self,
        chat_id: i64,
        message_id: i64,
        audio_id: i64,
        cx: &mut Context<Self>,
    ) {
        let key = (chat_id, message_id);
        if self
            .transcripts
            .get(&key)
            .is_some_and(|(text, _)| text.is_some())
        {
            self.toggle_transcript(key, cx);
            return;
        }
        if !self.transcribing.insert(key) {
            return;
        }
        if self
            .commands
            .send(UiCommand::TranscribeAudio {
                chat_id,
                message_id,
                audio_id,
            })
            .is_err()
        {
            self.transcribing.remove(&key);
            return;
        }
        // Progress is shown in the bubble itself; a global banner would outlive the reply.
        cx.notify();
    }

    /// Put `emoji` at the cursor. An animated one is remembered until the text loses it.
    fn insert_emoji(
        &mut self,
        emoji: &str,
        face: Option<max_core::assets::AnimojiFace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editing = matches!(self.compose, Some(Compose::Edit { .. }));
        if let Some(face) = face.filter(|_| !editing) {
            self.animoji_picks.push(face);
        }
        let emoji = emoji.to_string();
        self.composer
            .update(cx, |input, cx| input.insert(emoji, window, cx));
        self.focus_composer(window, cx);
    }

    /// The reply/edit strip above the composer, expanding out of nothing on
    /// arrival. Cancelling drops its content at once, so only the arrival plays.
    fn compose_reveal(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<MotionReveal> {
        let progress = motion::enter((self.compose_gen, "compose-reveal"), window, cx);
        self.compose_bar(cx)
            .map(|strip| motion::reveal("compose-reveal", progress, strip.into_any_element()))
    }

    /// The line above the composer while replying or editing, with a button to drop it.
    fn compose_bar(&self, cx: &mut Context<Self>) -> Option<Div> {
        let (title, body) = match self.compose.as_ref()? {
            Compose::Reply { quote } => (
                if quote.sender.is_empty() {
                    "Ответ".to_string()
                } else {
                    format!("Ответ: {}", quote.sender)
                },
                quote.text.clone(),
            ),
            Compose::Edit {
                message_id,
                original,
                ..
            } => {
                let saving = self.edit_in_flight == Some(*message_id);
                let title = if saving {
                    "Сохранение изменений…".to_string()
                } else {
                    "Изменение сообщения".to_string()
                };
                let body = if original.trim().is_empty() {
                    "Добавить подпись к вложению".to_string()
                } else {
                    one_line(original)
                };
                (title, body)
            }
        };
        Some(
            h_flex()
                .w_full()
                .gap_3()
                .px_3()
                .py_2()
                .items_center()
                .rounded(px(12.))
                .bg(cx.theme().popover)
                .shadow_sm()
                .child(
                    div()
                        .w(px(3.))
                        .h(px(32.))
                        .rounded(px(2.))
                        .bg(cx.theme().primary),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .text_color(cx.theme().primary)
                                .child(title),
                        )
                        .child(
                            div()
                                .text_sm()
                                .text_color(cx.theme().muted_foreground)
                                .truncate()
                                .child(body),
                        ),
                )
                .child(
                    Button::new("compose-cancel")
                        .ghost()
                        .small()
                        .icon(Lucide::X)
                        .tooltip("Отменить")
                        .on_click(
                            cx.listener(|this, _, window, cx| this.cancel_compose(window, cx)),
                        ),
                ),
        )
    }

    fn render_main(
        &self,
        me: &str,
        chats: &[ChatRow],
        selected: Option<i64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let unread: i32 = chats.iter().map(|c| c.unread.max(0)).sum();
        let (title, list): (&str, AnyElement) = match self.section {
            Section::Chats if self.search_open => ("Поиск", self.search_results(cx)),
            Section::Chats => ("Чаты", self.chat_list(cx)),
            Section::Contacts => ("Контакты", self.contact_list(cx).into_any_element()),
            Section::Calls => (
                "Звонки",
                div()
                    .p_4()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child("Здесь будет история звонков.")
                    .into_any_element(),
            ),
            Section::Settings => ("Настройки", self.settings_list(cx).into_any_element()),
        };
        let sidebar = v_flex()
            .w(px(self.sidebar_width))
            .h_full()
            .flex_shrink_0()
            .border_r_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().sidebar)
            .child(
                v_flex()
                    .px_4()
                    .pt_3()
                    .pb_2()
                    .gap_2()
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .gap_2()
                            .child(div().text_2xl().font_semibold().child(title))
                            .child(div().flex_1())
                            .when(self.section == Section::Chats, |this| {
                                this.child(
                                    Button::new("new-group")
                                        .primary()
                                        .w(px(36.))
                                        .h(px(36.))
                                        .rounded_full()
                                        .icon(Lucide::Plus)
                                        .tooltip("Создать группу")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.ask_new_group(window, cx)
                                        })),
                                )
                            })
                            .when(self.section == Section::Contacts, |this| {
                                this.child(
                                    Button::new("contact-add")
                                        .ghost()
                                        .small()
                                        .icon(Lucide::Plus)
                                        .tooltip("Добавить контакт")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.ask_add_contact(window, cx)
                                        })),
                                )
                                .child(
                                    Button::new("contact-find")
                                        .ghost()
                                        .small()
                                        .icon(Lucide::Search)
                                        .tooltip("Найти по номеру")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.ask_find_phone(window, cx)
                                        })),
                                )
                            })
                            .when(
                                self.section == Section::Chats && !self.archived.is_empty(),
                                |this| {
                                    this.child(
                                        Button::new("archive-open")
                                            .ghost()
                                            .small()
                                            .label(format!("Архив ({})", self.archived.len()))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.ask_archive(window, cx)
                                            })),
                                    )
                                },
                            ),
                    )
                    .when(self.section == Section::Chats, |this| {
                        this.child(
                            div()
                                .w_full()
                                .px_3()
                                .rounded(px(10.))
                                .bg(cx.theme().muted)
                                .child(
                                    Input::new(&self.search)
                                        .appearance(false)
                                        .bordered(false)
                                        .h(px(36.))
                                        .w_full(),
                                ),
                        )
                    }),
            )
            .when(
                self.section == Section::Chats
                    && !self.search_open
                    && self.folders.iter().any(|f| f.id != "all.chat.folder"),
                |this| this.child(self.folder_tabs(cx)),
            )
            .child(div().flex_1().min_h_0().overflow_hidden().child(list));
        let content = match self.section {
            Section::Chats => match selected.and_then(|id| chats.iter().find(|c| c.id == id)) {
                Some(chat) => match self.page {
                    ChatPage::Info => self.render_info(chat, cx),
                    ChatPage::Chat => div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .child(self.render_chat(chat, window, cx)),
                },
                None => Self::placeholder("Выберите чат", None, cx),
            },
            Section::Contacts => self.contact_card(cx),
            Section::Calls => Self::placeholder(
                "Звонки пока не поддерживаются",
                Some(
                    "Аудио- и видеозвонки, их история и ссылки на звонки появятся в следующих версиях.",
                ),
                cx,
            ),
            Section::Settings => match self.settings_page {
                SettingsPage::Profile => self.render_profile_settings(cx),
                SettingsPage::Notifications => self.render_notifications(cx),
                SettingsPage::Security => self.render_security(cx),
                SettingsPage::Devices => match &self.account {
                    Some(panel) => self.render_devices(me, panel, cx),
                    None => Self::page(
                        "devices",
                        SettingsPage::Devices.title(),
                        vec![
                            div()
                                .text_sm()
                                .text_color(cx.theme().muted_foreground)
                                .child("Загрузка…")
                                .into_any_element(),
                        ],
                        cx,
                    ),
                },
                SettingsPage::Stories => self.render_stories(cx),
                SettingsPage::Folders => self.render_folders(cx),
                SettingsPage::Appearance => self.render_appearance(cx),
                SettingsPage::Language => self.render_language(cx),
                SettingsPage::Shortcuts => self.render_shortcuts(cx),
                SettingsPage::Data => self.render_data(cx),
                SettingsPage::Business => self.render_business(cx),
                SettingsPage::Help => self.render_help(cx),
                SettingsPage::About => self.render_about(cx),
            },
        };
        h_flex()
            .id("shell")
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                let Some((start_x, start_width)) = this.sidebar_drag else {
                    return;
                };
                if ev.pressed_button != Some(MouseButton::Left) {
                    this.sidebar_drag = None;
                    return;
                }
                let x = f32::from(ev.position.x);
                this.sidebar_width = (start_width + x - start_x).clamp(260., 520.);
                cx.notify();
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if this.sidebar_drag.take().is_some() {
                        cx.notify();
                    }
                }),
            )
            .child(self.rail(unread, cx))
            .child(sidebar)
            .child(
                div()
                    .id("sidebar-splitter")
                    .w(px(8.))
                    .ml(px(-4.))
                    .h_full()
                    .flex_shrink_0()
                    .cursor(CursorStyle::ResizeLeftRight)
                    .hover(|this| this.bg(palette::brand(cx.theme().is_dark()).opacity(0.25)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                            this.sidebar_drag =
                                Some((f32::from(ev.position.x), this.sidebar_width));
                            cx.notify();
                        }),
                    ),
            )
            .child(content)
    }

    /// The window's own title bar: the app mark, the title, and the window buttons.
    ///
    /// GPUI's Windows windows have no native caption, so this bar is the only place
    /// to drag, minimize, maximize and close the window. The buttons are the single
    /// set of window controls: no system title bar is drawn above them.
    fn title_bar(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let drag = cfg!(target_os = "linux");
        h_flex()
            .id("app-titlebar")
            .w_full()
            .h(px(40.))
            .flex_shrink_0()
            .items_center()
            .bg(cx.theme().sidebar)
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .id("titlebar-drag")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .items_center()
                    .gap_2()
                    .pl_3()
                    // The drag area must not wrap the window buttons: the platform hit-test
                    // returns the first control area under the pointer, so a full-bar Drag
                    // would shadow Min/Max/Close.
                    .window_control_area(WindowControlArea::Drag)
                    .when(drag, |this| {
                        this.on_mouse_down(MouseButton::Left, |_, window, _| {
                            window.start_window_move();
                        })
                        .on_double_click(|_, window, _| window.zoom_window())
                    })
                    .child(
                        div()
                            .size(px(20.))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(6.))
                            .bg(cx.theme().primary)
                            .text_color(cx.theme().primary_foreground)
                            .text_xs()
                            .font_semibold()
                            .child("M"),
                    )
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .truncate()
                            .child(self.title.clone()),
                    ),
            )
            .child(self.window_button("titlebar-min", WindowControlArea::Min, false, cx))
            .child(self.window_button("titlebar-max", WindowControlArea::Max, false, cx))
            .child(self.window_button("titlebar-close", WindowControlArea::Close, true, cx))
    }

    /// One button of the title bar: minimize, maximize, or close.
    fn window_button(
        &self,
        id: &'static str,
        area: WindowControlArea,
        close: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let fg = cx.theme().foreground;
        let glyph: AnyElement = match area {
            WindowControlArea::Min => div().w(px(10.)).h(px(1.)).bg(fg).into_any_element(),
            WindowControlArea::Max => div()
                .w(px(10.))
                .h(px(10.))
                .border_1()
                .border_color(fg)
                .into_any_element(),
            WindowControlArea::Close => Icon::new(Lucide::X)
                .size_5()
                .text_color(fg)
                .into_any_element(),
            WindowControlArea::Drag => div().into_any_element(),
        };
        let hover_bg = if close {
            cx.theme().danger
        } else {
            cx.theme().secondary_hover
        };
        h_flex()
            .id(id)
            .w(px(46.))
            .h_full()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .window_control_area(area)
            .hover(move |this| this.bg(hover_bg))
            // Explicit actions on every platform: on Windows the native NC hit-test path is
            // bypassed once GPUI handles the mouse-up, and on Linux there is no NC path at all.
            .on_click(cx.listener(move |this, _, window, cx| {
                match area {
                    WindowControlArea::Min => window.minimize_window(),
                    WindowControlArea::Max => window.zoom_window(),
                    WindowControlArea::Close => this.close_window(window, cx),
                    WindowControlArea::Drag => {}
                }
                // The Windows backend would otherwise also run the native NC action.
                cx.stop_propagation();
            }))
            .child(glyph)
    }

    /// Close the window the same way as its native close button: hide to the tray when
    /// that setting is on, otherwise quit the client.
    fn close_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.ui.close_to_tray && self.desktop.has_tray() {
            desktop::conceal(window);
        } else {
            cx.quit();
        }
    }

    /// The navigation rail: chats, calls, contacts, and settings at the bottom.
    fn rail(&self, unread: i32, cx: &mut Context<Self>) -> Div {
        v_flex()
            .w(px(76.))
            .h_full()
            .flex_shrink_0()
            .py_3()
            .gap_1()
            .items_center()
            .border_r_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().sidebar)
            .child(self.rail_button(
                Section::Chats,
                Icon::new(Lucide::MessageCircle),
                "Чаты",
                unread,
                cx,
            ))
            .child(self.rail_button(Section::Calls, Icon::new(Lucide::Phone), "Звонки", 0, cx))
            .child(self.rail_button(
                Section::Contacts,
                Icon::new(Lucide::Contact),
                "Контакты",
                0,
                cx,
            ))
            .child(div().flex_1())
            .child(self.rail_button(
                Section::Settings,
                Icon::new(IconName::Settings),
                "Настройки",
                0,
                cx,
            ))
    }

    fn rail_button(
        &self,
        section: Section,
        icon: Icon,
        label: &'static str,
        badge: i32,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let active = self.section == section;
        let color = if active {
            palette::link(cx.theme().is_dark())
        } else {
            cx.theme().muted_foreground
        };
        v_flex()
            .id(label)
            .w(px(68.))
            .py_2()
            .gap_1()
            .items_center()
            .rounded(cx.theme().radius)
            .when(active, |this| this.bg(cx.theme().accent))
            .hover(|this| this.bg(cx.theme().secondary_hover))
            .text_color(color)
            .on_click(
                cx.listener(move |this, _, window, cx| this.switch_section(section, window, cx)),
            )
            .child(
                div()
                    .relative()
                    .child(icon.text_color(color).size_5())
                    .when_some(unread_badge_label(badge), |this, label| {
                        this.child(
                            div()
                                .absolute()
                                .top(px(-10.))
                                .left(px(13.))
                                .h(px(20.))
                                .min_w(px(20.))
                                .px(px(6.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .whitespace_nowrap()
                                .rounded_full()
                                .text_xs()
                                .font_semibold()
                                .bg(cx.theme().danger)
                                // The theme's danger foreground is red text for light
                                // backgrounds; on the red pill it vanishes.
                                .text_color(gpui_kit::white())
                                .child(label),
                        )
                    }),
            )
            .child(div().text_xs().child(label))
    }

    /// A centered message filling the content area.
    fn placeholder(title: &str, hint: Option<&str>, cx: &App) -> Div {
        v_flex()
            .flex_1()
            .h_full()
            .gap_2()
            .items_center()
            .justify_center()
            .child(
                div()
                    .text_color(cx.theme().muted_foreground)
                    .child(title.to_string()),
            )
            .when_some(hint, |this, h| {
                this.child(
                    div()
                        .max_w(px(420.))
                        .text_sm()
                        .text_center()
                        .text_color(cx.theme().muted_foreground)
                        .child(h.to_string()),
                )
            })
    }

    /// A content page with a title bar and a scrolling body.
    fn page(id: &'static str, title: &str, body: Vec<AnyElement>, cx: &App) -> Div {
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(Self::settings_header(title, cx))
            .child(
                div()
                    .id(id)
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scroll()
                    .bg(cx.theme().muted)
                    .child(
                        h_flex()
                            .w_full()
                            .justify_center()
                            .px_4()
                            .py_6()
                            .child(v_flex().w(px(640.)).max_w_full().gap_4().children(body)),
                    ),
            )
    }

    /// A titled group of settings: a white card on the grey page.
    fn group(title: &str, rows: Vec<AnyElement>, cx: &App) -> AnyElement {
        v_flex()
            .gap_2()
            .child(
                div()
                    .text_xs()
                    .font_semibold()
                    .text_color(cx.theme().muted_foreground)
                    .child(title.to_string()),
            )
            .child(
                v_flex()
                    .p_4()
                    .gap_3()
                    .rounded(px(14.))
                    .bg(cx.theme().background)
                    .children(rows),
            )
            .into_any_element()
    }

    /// One labelled line with a muted value under the label.
    fn info_row(label: &str, value: String, cx: &App) -> AnyElement {
        v_flex()
            .gap_0p5()
            .child(div().child(label.to_string()))
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(value),
            )
            .into_any_element()
    }

    fn settings_list(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let (name, phone, avatar) = match &self.own_profile {
            Some(profile) => {
                let full = profile.full_name();
                (
                    if full.is_empty() {
                        "Профиль".to_string()
                    } else {
                        full
                    },
                    profile.phone.clone(),
                    profile.avatar.clone(),
                )
            }
            None => ("Профиль".to_string(), String::new(), None),
        };
        let profile_active = self.settings_page == SettingsPage::Profile;
        let avatar = self.avatar(&name, avatar.as_ref(), 48., cx);
        let mut list = v_flex()
            .id("settings-list")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .child(
                h_flex()
                    .id("settings-profile")
                    .w_full()
                    .gap_3()
                    .px_4()
                    .py_3()
                    .items_center()
                    .when(profile_active, |this| {
                        this.bg(palette::selected_row(cx.theme().is_dark()))
                    })
                    .hover(|this| this.bg(cx.theme().secondary_hover))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_settings_page(SettingsPage::Profile, window, cx)
                    }))
                    .child(avatar)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().font_semibold().truncate().child(name))
                            .when(!phone.is_empty(), |this| {
                                this.child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .truncate()
                                        .child(phone),
                                )
                            }),
                    )
                    .child(
                        Icon::new(Lucide::ChevronRight)
                            .size_4()
                            .text_color(cx.theme().muted_foreground),
                    ),
            );
        for (group_index, group) in SettingsPage::GROUPS.iter().enumerate() {
            if group_index > 0 {
                list = list.child(div().mx_4().my_1().h(px(1.)).bg(cx.theme().border));
            }
            for &page in group.iter() {
                let active = self.settings_page == page;
                let color = if active {
                    cx.theme().primary
                } else {
                    cx.theme().foreground
                };
                list = list.child(
                    h_flex()
                        .id(page.title())
                        .w_full()
                        .gap_3()
                        .px_4()
                        .py_2p5()
                        .items_center()
                        .when(active, |this| this.bg(cx.theme().accent))
                        .hover(|this| this.bg(cx.theme().secondary_hover))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_settings_page(page, window, cx)
                        }))
                        .child(page.icon().size_5().text_color(if active {
                            cx.theme().primary
                        } else {
                            cx.theme().muted_foreground
                        }))
                        .child(
                            div()
                                .flex_1()
                                .text_sm()
                                .text_color(color)
                                .child(page.title()),
                        )
                        .child(
                            Icon::new(Lucide::ChevronRight)
                                .size_4()
                                .text_color(cx.theme().muted_foreground),
                        ),
                );
            }
        }
        list.child(div().h(px(8.)))
    }

    /// Chat rows built only for what is on screen. A pin line and an unread
    /// badge change a row's height, so each row is measured on its own.
    fn chat_list(&self, cx: &mut Context<Self>) -> AnyElement {
        if let Screen::Main { chats, .. } = &self.screen {
            let visible = visible_indices(chats, &self.folders, self.folder.as_deref());
            let stamp = chat_rows_stamp(visible.iter().filter_map(|ix| {
                let row = chats.get(*ix)?;
                let thumb_loaded = row
                    .preview_thumb
                    .as_ref()
                    .is_some_and(|url| matches!(self.images.get(url), Some(ImageState::Ready(_))));
                Some(RowLayoutStamp {
                    id: row.id,
                    pin_index: row.pin_index,
                    muted: row.muted,
                    unread: row.unread,
                    preview_chars: row.preview.chars().count(),
                    sender_chars: row.preview_sender.chars().count(),
                    has_thumb: row.preview_thumb.is_some(),
                    thumb_loaded,
                    preview_kind: row.preview_kind,
                    typing: self.typing_label(row).is_some(),
                })
            }));
            self.visible_chats.borrow_mut().clone_from(&visible);
            if self.chats_list.item_count() != visible.len() {
                self.chats_list.reset(visible.len());
            } else if self.chats_stamp.get() != stamp {
                self.chats_list.remeasure();
            }
            self.chats_stamp.set(stamp);
        }
        div()
            .id("chat-scroll")
            .size_full()
            .relative()
            .on_scroll(cx.listener(|this, ev: &ScrollEvent, window, cx| {
                this.wheel_chats(ev, window, cx);
            }))
            .child(
                list(
                    self.chats_list.clone(),
                    cx.processor(|this, ix: usize, _, cx| this.chat_list_row(ix, cx)),
                )
                .size_full(),
            )
            .vertical_scrollbar(&self.chats_list)
            .into_any_element()
    }

    fn chat_list_row(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let Screen::Main {
            chats, selected, ..
        } = &self.screen
        else {
            return div().into_any_element();
        };
        let row_ix = self.visible_chats.borrow().get(ix).copied();
        let Some(row) = row_ix.and_then(|i| chats.get(i)) else {
            return div().into_any_element();
        };
        let typing = self.typing_label(row);
        let avatar = self.avatar(&row.title, row.avatar.as_ref(), 48., cx);
        let menu = self.chat_menu(row, cx);
        self.chat_row(row, *selected == Some(row.id), typing, avatar, cx)
            .on_scroll(cx.listener(|this, ev: &ScrollEvent, window, cx| {
                this.wheel_chats(ev, window, cx);
            }))
            .context_menu(menu)
            .into_any_element()
    }

    fn contact_list(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.contacts.is_empty() {
            return div()
                .p_4()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child("Контактов пока нет")
                .into_any_element();
        }
        let count = self.contacts.len();
        uniform_list(
            "contact-list",
            count,
            cx.processor(|this, range: std::ops::Range<usize>, _, cx| this.contact_rows(range, cx)),
        )
        .track_scroll(&self.contacts_scroll)
        .size_full()
        .px_2()
        .py_1()
        .into_any_element()
    }

    fn contact_rows(
        &self,
        range: std::ops::Range<usize>,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        range
            .filter_map(|ix| {
                let c = self.contacts.get(ix)?;
                let id = c.id;
                let selected = self.contact_selected == Some(id);
                Some(
                    h_flex()
                        .id(("contact", u64::from_ne_bytes(id.to_ne_bytes())))
                        .gap_3()
                        .px_3()
                        .py_2()
                        .items_center()
                        .rounded(cx.theme().radius)
                        .when(selected, |this| {
                            this.bg(palette::selected_row(cx.theme().is_dark()))
                        })
                        .hover(|this| this.bg(cx.theme().secondary_hover))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.contact_selected = Some(id);
                            cx.notify();
                        }))
                        .child(self.avatar(&c.name, c.avatar.as_ref(), 36., cx))
                        .child(div().truncate().child(c.name.clone()))
                        .into_any_element(),
                )
            })
            .collect()
    }

    /// A round avatar: the photo at `url` once it is loaded, the first letter of `name` until
    /// then and when there is none.
    fn avatar(&self, name: &str, url: Option<&String>, size: f32, cx: &App) -> AnyElement {
        if let Some(ImageState::Ready(image)) = url.and_then(|u| self.images.get(u)) {
            return img(image.clone())
                .flex_shrink_0()
                .size(px(size))
                .rounded_full()
                .object_fit(ObjectFit::Cover)
                .into_any_element();
        }
        let initial: String = name
            .chars()
            .next()
            .map(|c| c.to_uppercase().collect())
            .unwrap_or_default();
        let (bg, fg) = palette::avatar_colors(name, cx.theme().is_dark());
        div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .size(px(size))
            .rounded_full()
            .bg(bg)
            .text_color(fg)
            .font_semibold()
            .when(size < 30., |this| this.text_xs())
            .when((30. ..44.).contains(&size), |this| this.text_base())
            .when((44. ..64.).contains(&size), |this| this.text_lg())
            .when((64. ..88.).contains(&size), |this| this.text_2xl())
            .when(size >= 88., |this| this.text_3xl())
            .child(initial)
            .into_any_element()
    }

    /// Ask for the photos of every chat and contact not asked for yet.
    fn request_avatars(&mut self) {
        let mut urls: Vec<String> = self
            .contacts
            .iter()
            .filter_map(|c| c.avatar.clone())
            .collect();
        if let Screen::Main { chats, .. } = &self.screen {
            urls.extend(chats.iter().filter_map(|c| c.avatar.clone()));
            urls.extend(chats.iter().filter_map(|c| c.preview_thumb.clone()));
        }
        self.request_images(urls);
    }

    fn contact_card(&self, cx: &mut Context<Self>) -> Div {
        let Some(c) = self
            .contact_selected
            .and_then(|id| self.contacts.iter().find(|c| c.id == id))
        else {
            return Self::placeholder("Выберите контакт", None, cx);
        };
        let chat_id = c.chat_id;
        let contact_id = c.id;
        let name = c.name.clone();
        let rename = name.clone();
        let blocked = c.blocked;
        v_flex()
            .flex_1()
            .h_full()
            .gap_3()
            .items_center()
            .justify_center()
            .child(self.avatar(&c.name, c.avatar.as_ref(), 96., cx))
            .child(div().text_xl().font_semibold().child(name))
            .child(
                h_flex()
                    .gap_2()
                    .child(match chat_id {
                        Some(chat_id) => Button::new("contact-write")
                            .primary()
                            .label("Написать")
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.open_chat(chat_id, cx)),
                            )
                            .into_any_element(),
                        None => div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child("Переписки с этим контактом в списке чатов нет")
                            .into_any_element(),
                    })
                    .child(
                        Button::new("contact-rename")
                            .outline()
                            .label("Переименовать")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.ask_rename_contact(contact_id, rename.clone(), window, cx)
                            })),
                    )
                    .child(
                        Button::new("contact-block")
                            .outline()
                            .label(if blocked {
                                "Разблокировать"
                            } else {
                                "Заблокировать"
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_contact_blocked(contact_id, !blocked, cx)
                            })),
                    ),
            )
    }

    /// Rename a contact on the server; the dialog is prefilled with the current name.
    fn ask_rename_contact(
        &mut self,
        contact_id: i64,
        current: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Имя"));
        input.update(cx, |input, cx| input.set_value(current, window, cx));
        let view = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, _| {
            let view = view.clone();
            let input = input.clone();
            let save_input = input.clone();
            let save = move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                let name = save_input.read(cx).value().trim().to_string();
                if name.is_empty() {
                    return;
                }
                let _ = view.update(cx, |this, cx| this.rename_contact(contact_id, name, cx));
                window.close_dialog(cx);
            };
            dialog
                .w(px(440.))
                .title("Переименовать контакт")
                .child(Input::new(&input))
                .footer(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .justify_end()
                        .child(
                            Button::new("contact-rename-cancel")
                                .ghost()
                                .label("Отмена")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("contact-rename-save")
                                .primary()
                                .label("Сохранить")
                                .on_click(save),
                        ),
                )
        });
    }

    fn rename_contact(&mut self, contact_id: i64, name: String, cx: &mut Context<Self>) {
        if self
            .commands
            .send(UiCommand::RenameContact { contact_id, name })
            .is_ok()
            && matches!(self.screen, Screen::Main { .. })
        {
            self.show_toast("Переименовывается…".into(), cx);
            cx.notify();
        }
    }

    /// Rename a group or channel; the dialog is prefilled with the current title.
    fn ask_rename_chat(
        &mut self,
        chat_id: i64,
        current: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Название"));
        input.update(cx, |input, cx| input.set_value(current, window, cx));
        let view = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, _| {
            let view = view.clone();
            let input = input.clone();
            let save_input = input.clone();
            let save = move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                let title = save_input.read(cx).value().trim().to_string();
                if title.is_empty() {
                    return;
                }
                let _ = view.update(cx, |this, cx| this.rename_chat(chat_id, title, cx));
                window.close_dialog(cx);
            };
            dialog
                .w(px(440.))
                .title("Переименовать чат")
                .child(Input::new(&input))
                .footer(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .justify_end()
                        .child(
                            Button::new("chat-rename-cancel")
                                .ghost()
                                .label("Отмена")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("chat-rename-save")
                                .primary()
                                .label("Сохранить")
                                .on_click(save),
                        ),
                )
        });
    }

    fn rename_chat(&mut self, chat_id: i64, title: String, cx: &mut Context<Self>) {
        if self
            .commands
            .send(UiCommand::RenameChat { chat_id, title })
            .is_ok()
            && matches!(self.screen, Screen::Main { .. })
        {
            self.show_toast("Переименовывается…".into(), cx);
            cx.notify();
        }
    }

    /// Create a group with a title; members are added from its profile afterwards.
    fn ask_new_group(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Название группы"));
        let view = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, _| {
            let view = view.clone();
            let input = input.clone();
            let save_input = input.clone();
            let save = move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                let title = save_input.read(cx).value().trim().to_string();
                if title.is_empty() {
                    return;
                }
                let _ = view.update(cx, |this, cx| this.create_group(title, cx));
                window.close_dialog(cx);
            };
            dialog
                .w(px(440.))
                .title("Новая группа")
                .child(Input::new(&input))
                .footer(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .justify_end()
                        .child(
                            Button::new("new-group-cancel")
                                .ghost()
                                .label("Отмена")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("new-group-save")
                                .primary()
                                .label("Создать")
                                .on_click(save),
                        ),
                )
        });
    }

    fn create_group(&mut self, title: String, cx: &mut Context<Self>) {
        if self.commands.send(UiCommand::CreateGroup { title }).is_ok()
            && matches!(self.screen, Screen::Main { .. })
        {
            self.show_toast("Создаётся…".into(), cx);
            cx.notify();
        }
    }

    /// Pick a known contact who is not in the chat and add them.
    fn ask_add_member(&mut self, chat_id: i64, window: &mut Window, cx: &mut Context<Self>) {
        let member_ids: Vec<i64> = self.members.iter().map(|m| m.id).collect();
        let choices: Vec<(i64, String)> = self
            .contacts
            .iter()
            .filter(|c| !member_ids.contains(&c.id))
            .map(|c| (c.id, c.name.clone()))
            .collect();
        let view = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, cx| {
            let mut list = v_flex()
                .id("dialog-member-list")
                .gap_1()
                .max_h(px(420.))
                .overflow_y_scroll();
            if choices.is_empty() {
                list = list.child(
                    div()
                        .p_3()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child("Нет контактов, которых можно добавить."),
                );
            }
            for (user_id, name) in &choices {
                let (view, user_id) = (view.clone(), *user_id);
                list = list.child(
                    Button::new(("member-add-to", user_id as u64))
                        .ghost()
                        .w_full()
                        .label(name.clone())
                        .on_click(move |_, window, cx| {
                            let _ =
                                view.update(cx, |this, cx| this.add_member(chat_id, user_id, cx));
                            window.close_dialog(cx);
                        }),
                );
            }
            dialog
                .w(px(440.))
                .title("Добавить участника")
                .child(list)
                .footer(
                    h_flex().w_full().justify_end().child(
                        Button::new("member-add-cancel")
                            .ghost()
                            .label("Отмена")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ),
                )
        });
    }

    fn add_member(&mut self, chat_id: i64, user_id: i64, cx: &mut Context<Self>) {
        if self
            .commands
            .send(UiCommand::AddMember { chat_id, user_id })
            .is_ok()
            && matches!(self.screen, Screen::Main { .. })
        {
            self.show_toast("Добавляется…".into(), cx);
            cx.notify();
        }
    }

    fn remove_member(&mut self, chat_id: i64, user_id: i64, cx: &mut Context<Self>) {
        if self
            .commands
            .send(UiCommand::RemoveMember { chat_id, user_id })
            .is_ok()
            && matches!(self.screen, Screen::Main { .. })
        {
            self.show_toast("Удаляется…".into(), cx);
            cx.notify();
        }
    }

    /// Give a member the full admin mask or take the admin role away.
    fn set_admin(&mut self, chat_id: i64, user_id: i64, admin: bool, cx: &mut Context<Self>) {
        if self
            .commands
            .send(UiCommand::SetAdmin {
                chat_id,
                user_id,
                admin,
            })
            .is_ok()
            && matches!(self.screen, Screen::Main { .. })
        {
            self.show_toast(
                if admin {
                    "Назначается админом…".into()
                } else {
                    "Права снимаются…".into()
                },
                cx,
            );
            cx.notify();
        }
    }

    /// Pin one message in the chat, or remove the current pin.
    fn pin_message(&mut self, chat_id: i64, message: Option<MessageRow>, cx: &mut Context<Self>) {
        let pinning = message.is_some();
        if self
            .commands
            .send(UiCommand::PinMessage { chat_id, message })
            .is_ok()
            && matches!(self.screen, Screen::Main { .. })
        {
            self.show_toast(
                if pinning {
                    "Закрепляется…".into()
                } else {
                    "Открепляется…".into()
                },
                cx,
            );
            cx.notify();
        }
    }

    /// Add a contact by phone; the name is optional.
    fn ask_add_contact(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let phone = cx.new(|cx| InputState::new(window, cx).placeholder("+7 900 000-00-00"));
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("Имя (необязательно)"));
        let view = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, _| {
            let view = view.clone();
            let phone = phone.clone();
            let name = name.clone();
            let phone_for_save = phone.clone();
            let name_for_save = name.clone();
            let save = move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                let raw = phone_for_save.read(cx).value().to_string();
                let Some(phone) = normalize_phone(&raw) else {
                    return;
                };
                let name = name_for_save.read(cx).value().trim().to_string();
                let _ = view.update(cx, |this, cx| this.create_contact(phone, name, cx));
                window.close_dialog(cx);
            };
            dialog
                .w(px(440.))
                .title("Добавить контакт")
                .child(
                    v_flex()
                        .gap_2()
                        .child(div().text_xs().child("Телефон"))
                        .child(Input::new(&phone))
                        .child(div().text_xs().child("Имя"))
                        .child(Input::new(&name)),
                )
                .footer(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .justify_end()
                        .child(
                            Button::new("contact-add-cancel")
                                .ghost()
                                .label("Отмена")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("contact-add-save")
                                .primary()
                                .label("Добавить")
                                .on_click(save),
                        ),
                )
        });
    }

    fn create_contact(&mut self, phone: String, name: String, cx: &mut Context<Self>) {
        if self
            .commands
            .send(UiCommand::CreateContact { phone, name })
            .is_ok()
            && matches!(self.screen, Screen::Main { .. })
        {
            self.show_toast("Добавляется…".into(), cx);
            cx.notify();
        }
    }

    /// Find a user by phone; the found person appears in Contacts.
    fn ask_find_phone(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let phone = cx.new(|cx| InputState::new(window, cx).placeholder("+7 900 000-00-00"));
        let view = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, _| {
            let view = view.clone();
            let phone = phone.clone();
            let find_input = phone.clone();
            let find = move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                let raw = find_input.read(cx).value().to_string();
                let Some(phone) = normalize_phone(&raw) else {
                    return;
                };
                let _ = view.update(cx, |this, cx| this.find_phone(phone, cx));
                window.close_dialog(cx);
            };
            dialog
                .w(px(440.))
                .title("Найти по номеру")
                .child(Input::new(&phone))
                .footer(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .justify_end()
                        .child(
                            Button::new("contact-find-cancel")
                                .ghost()
                                .label("Отмена")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("contact-find-save")
                                .primary()
                                .label("Найти")
                                .on_click(find),
                        ),
                )
        });
    }

    fn find_phone(&mut self, phone: String, cx: &mut Context<Self>) {
        if self.commands.send(UiCommand::FindPhone { phone }).is_ok()
            && matches!(self.screen, Screen::Main { .. })
        {
            self.show_toast("Ищем по номеру…".into(), cx);
            cx.notify();
        }
    }

    /// Load invite links for the profile panel.
    fn load_invite_links(&mut self, chat_id: i64, channel: bool) {
        self.invite_links_chat = Some(chat_id);
        self.invite_links.clear();
        self.invite_links_loading = true;
        if self
            .commands
            .send(UiCommand::LoadInviteLinks { chat_id, channel })
            .is_err()
        {
            self.invite_links_loading = false;
        }
    }

    fn create_invite_link(&mut self, chat_id: i64, channel: bool, cx: &mut Context<Self>) {
        if self
            .commands
            .send(UiCommand::CreateInviteLink { chat_id, channel })
            .is_ok()
            && matches!(self.screen, Screen::Main { .. })
        {
            self.show_toast("Создаётся ссылка…".into(), cx);
            cx.notify();
        }
    }

    fn delete_invite_link(
        &mut self,
        chat_id: i64,
        channel: bool,
        link_id: i64,
        cx: &mut Context<Self>,
    ) {
        if self
            .commands
            .send(UiCommand::DeleteInviteLink {
                chat_id,
                channel,
                link_id,
            })
            .is_ok()
            && matches!(self.screen, Screen::Main { .. })
        {
            self.show_toast("Ссылка удаляется…".into(), cx);
            cx.notify();
        }
    }

    /// Block or unblock a contact on the server.
    fn set_contact_blocked(&mut self, contact_id: i64, blocked: bool, cx: &mut Context<Self>) {
        if self
            .commands
            .send(UiCommand::SetContactBlocked {
                contact_id,
                blocked,
            })
            .is_ok()
            && matches!(self.screen, Screen::Main { .. })
        {
            self.show_toast(
                if blocked {
                    "Блокируется…".into()
                } else {
                    "Разблокируется…".into()
                },
                cx,
            );
            cx.notify();
        }
    }

    fn setting_switch(
        id: &'static str,
        label: &'static str,
        hint: &'static str,
        on: bool,
        enabled: bool,
        set: fn(&mut UiSettings, bool),
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        h_flex()
            .gap_4()
            .justify_between()
            .items_center()
            .child(
                v_flex()
                    .min_w_0()
                    .child(div().child(label))
                    .child(div().text_sm().text_color(muted).child(hint)),
            )
            .child(
                Switch::new(id)
                    .checked(on)
                    .disabled(!enabled)
                    .on_click(cx.listener(move |this, checked: &bool, window, cx| {
                        let mut ui = this.ui;
                        set(&mut ui, *checked);
                        this.set_ui(ui, window, cx);
                    })),
            )
            .into_any_element()
    }

    fn render_notifications(&self, cx: &mut Context<Self>) -> Div {
        let ui = self.ui;
        let tray = self.desktop.has_tray();
        Self::page(
            "notifications",
            SettingsPage::Notifications.title(),
            vec![
                Self::group(
                    "Новые сообщения",
                    vec![
                        Self::setting_switch(
                            "notify-on",
                            "Уведомления системы",
                            "О сообщениях в чатах, которые сейчас не открыты перед вами",
                            ui.notifications,
                            true,
                            |ui, on| ui.notifications = on,
                            cx,
                        ),
                        Self::setting_switch(
                            "notify-preview",
                            "Показывать текст",
                            "Выключите, чтобы в уведомлении было только название чата",
                            ui.preview,
                            ui.notifications,
                            |ui, on| ui.preview = on,
                            cx,
                        ),
                    ],
                    cx,
                ),
                Self::group(
                    "Окно",
                    vec![Self::setting_switch(
                        "close-to-tray",
                        "Закрывать в трей",
                        if tray {
                            if cfg!(target_os = "linux") {
                                "Крестик сворачивает окно и оставляет значок в трее; клиент продолжает получать сообщения"
                            } else {
                                "Крестик прячет окно в трей, клиент продолжает получать сообщения"
                            }
                        } else {
                            "Значок в трее не создался, поэтому крестик закрывает клиент"
                        },
                        ui.close_to_tray,
                        tray,
                        |ui, on| ui.close_to_tray = on,
                        cx,
                    )],
                    cx,
                ),
            ],
            cx,
        )
    }

    fn render_appearance(&self, cx: &mut Context<Self>) -> Div {
        let ui = self.ui;
        let themes = [
            (ThemeChoice::System, "Как в системе"),
            (ThemeChoice::Light, "Светлая"),
            (ThemeChoice::Dark, "Тёмная"),
        ];
        let theme_buttons = h_flex()
            .gap_2()
            .children(themes.into_iter().map(|(t, label)| {
                let b = Button::new(label).label(label).on_click(cx.listener(
                    move |this, _, window, cx| {
                        let ui = UiSettings {
                            theme: t,
                            ..this.ui
                        };
                        this.set_ui(ui, window, cx)
                    },
                ));
                if ui.theme == t {
                    b.primary()
                } else {
                    b.outline()
                }
            }));
        let muted = cx.theme().muted_foreground;
        let border = cx.theme().border;
        let primary = cx.theme().primary;
        let card_bg = cx.theme().secondary;
        let font_cards = h_flex()
            .gap_2()
            .flex_wrap()
            .children(FontChoice::ALL.into_iter().map(|choice| {
                let active = ui.font == choice;
                let family = crate::fonts::family(choice);
                let card_border = if active { primary } else { border };
                let card_bg = if active {
                    primary.opacity(0.10)
                } else {
                    card_bg
                };
                div()
                    .id(("font-choice", choice.index()))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .w(px(136.))
                    .px_3()
                    .py_2()
                    .rounded(px(10.))
                    .border_1()
                    .border_color(card_border)
                    .bg(card_bg)
                    .cursor_pointer()
                    .hover(move |this| this.border_color(primary.opacity(0.55)))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let ui = UiSettings {
                            font: choice,
                            ..this.ui
                        };
                        this.set_ui(ui, window, cx)
                    }))
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .font_family(family.clone())
                            .child(choice.title()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .font_family(family)
                            .child("Аа Бб Вв · 123"),
                    )
            }));
        let size_row = v_flex()
            .gap_1()
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .w(px(52.))
                            .text_sm()
                            .font_semibold()
                            .child(format!("{} px", ui.font_size)),
                    )
                    .child(
                        Slider::new(&self.font_slider)
                            .flex_1()
                            .accessibility_label("Размер шрифта"),
                    ),
            )
            .child(
                div()
                    .pl(px(64.))
                    .text_xs()
                    .text_color(muted)
                    .child(format!(
                        "От {FONT_SIZE_MIN} до {FONT_SIZE_MAX} px. Перетаскивайте ползунок — размер применяется сразу."
                    )),
            );
        let dark = cx.theme().is_dark();
        let incoming = palette::bubble(false, dark);
        let outgoing = palette::bubble(true, dark);
        let sample = v_flex()
            .w_full()
            .gap_3()
            .p_3()
            .rounded(px(12.))
            .bg(linear_gradient(
                180.,
                linear_color_stop(palette::chat_canvas_start(dark), 0.),
                linear_color_stop(palette::chat_canvas_end(dark), 1.),
            ))
            .child(
                h_flex()
                    .items_end()
                    .gap_2()
                    .child(
                        div()
                            .max_w(px(420.))
                            .px_3()
                            .py_2()
                            .rounded(px(14.))
                            .bg(incoming.bg)
                            .text_color(incoming.fg)
                            .border_1()
                            .border_color(incoming.border)
                            .child("Привет! Так выглядит текст сообщений."),
                    )
                    .child(div().text_xs().text_color(incoming.muted).child("12:00")),
            )
            .child(
                h_flex()
                    .w_full()
                    .items_end()
                    .justify_end()
                    .gap_2()
                    .child(div().text_xs().text_color(outgoing.muted).child("12:01"))
                    .child(
                        div()
                            .max_w(px(460.))
                            .px_3()
                            .py_2()
                            .rounded(px(14.))
                            .bg(outgoing.bg)
                            .text_color(outgoing.fg)
                            .border_1()
                            .border_color(outgoing.border)
                            .child("Проверка шрифта: Аа Бб Вв Гг Дд Её Жж 1234567890"),
                    ),
            );
        Self::page(
            "appearance",
            SettingsPage::Appearance.title(),
            vec![
                Self::group("Тема", vec![theme_buttons.into_any_element()], cx),
                Self::group(
                    "Шрифт",
                    vec![font_cards.into_any_element(), size_row.into_any_element()],
                    cx,
                ),
                Self::group("Предпросмотр", vec![sample.into_any_element()], cx),
            ],
            cx,
        )
    }

    fn cache_bucket_row(
        &self,
        title: &'static str,
        stat: BucketStat,
        scope: CacheScope,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let fraction = stat.fraction();
        let bar_fill = if stat.bytes > 0 {
            fraction.max(0.012)
        } else {
            0.0
        };
        let unlimited = stat.quota == u64::MAX;
        let usage = if unlimited {
            format!(
                "{} · без лимита · {}",
                human_size(stat.bytes as i64),
                files_label(stat.files)
            )
        } else {
            format!(
                "{} из {} · {}",
                human_size(stat.bytes as i64),
                human_size(stat.quota as i64),
                files_label(stat.files)
            )
        };
        v_flex()
            .gap_1p5()
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(div().text_sm().font_semibold().child(title))
                    .child(
                        h_flex()
                            .items_center()
                            .gap_3()
                            .child(div().text_xs().text_color(muted).child(usage))
                            .child(
                                Button::new(("cache-clear-kind", scope.index() as u64))
                                    .outline()
                                    .xsmall()
                                    .label("Очистить")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Ok(()) =
                                            this.commands.send(UiCommand::ClearCache { scope })
                                        {
                                            cx.notify();
                                        }
                                    })),
                            ),
                    ),
            )
            .when(!unlimited, |this| {
                this.child(
                    div()
                        .w_full()
                        .h(px(6.))
                        .rounded_full()
                        .bg(cx.theme().muted)
                        .overflow_hidden()
                        .child(
                            div()
                                .h_full()
                                .w(relative(bar_fill))
                                .rounded_full()
                                .bg(palette::brand(cx.theme().is_dark())),
                        ),
                )
            })
            .into_any_element()
    }

    fn quota_chips(
        id_tag: &'static str,
        label: &'static str,
        current: u16,
        options: &[(u16, &'static str)],
        set: fn(&mut UiSettings, u16),
        cx: &mut Context<Self>,
    ) -> AnyElement {
        h_flex()
            .gap_2()
            .items_center()
            .child(
                div()
                    .w(px(46.))
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(label),
            )
            .children(options.iter().map(|(value, text)| {
                let value = *value;
                let active = current == value;
                Button::new((id_tag, u64::from(value)))
                    .small()
                    .when(active, |this| this.primary())
                    .when(!active, |this| this.outline())
                    .label(*text)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let mut ui = this.ui;
                        set(&mut ui, value);
                        this.set_ui(ui, window, cx);
                    }))
            }))
            .into_any_element()
    }

    fn render_data(&self, cx: &mut Context<Self>) -> Div {
        let ui = self.ui;
        let downloads = dirs::download_dir().unwrap_or_else(std::env::temp_dir);
        let profiles = max_store::default_profiles_dir();
        let open = downloads.clone();
        let files = vec![
            Self::info_row("Папка загрузок", downloads.display().to_string(), cx),
            h_flex()
                .child(
                    Button::new("open-downloads")
                        .outline()
                        .small()
                        .label("Открыть папку")
                        .on_click(move |_, _, cx| cx.open_with_system(&open)),
                )
                .into_any_element(),
        ];

        let stats = self
            .cache_stats
            .unwrap_or_else(|| CacheStats::from_limits(ui.cache_limits()));
        let mut media_rows = vec![
            Self::info_row(
                "Всего занято кэшем",
                human_size(stats.total_bytes() as i64),
                cx,
            ),
            self.cache_bucket_row(
                "Фото, аватарки, стикеры и обложки ссылок",
                stats.images,
                CacheScope::Images,
                cx,
            ),
            Self::quota_chips(
                "quota-images",
                "Лимит",
                ui.cache_images_mb,
                &[
                    (512, "512 МБ"),
                    (1024, "1 ГБ"),
                    (3072, "3 ГБ"),
                    (5120, "5 ГБ"),
                    (0, "Без лимита"),
                ],
                |u, mb| u.cache_images_mb = mb,
                cx,
            ),
            self.cache_bucket_row("Видео", stats.videos, CacheScope::Videos, cx),
            Self::quota_chips(
                "quota-video",
                "Лимит",
                ui.cache_video_mb,
                &[
                    (512, "512 МБ"),
                    (1024, "1 ГБ"),
                    (3072, "3 ГБ"),
                    (5120, "5 ГБ"),
                    (0, "Без лимита"),
                ],
                |u, mb| u.cache_video_mb = mb,
                cx,
            ),
            self.cache_bucket_row("Голосовые сообщения", stats.audio, CacheScope::Audio, cx),
            Self::quota_chips(
                "quota-audio",
                "Лимит",
                ui.cache_audio_mb,
                &[
                    (32, "32 МБ"),
                    (64, "64 МБ"),
                    (128, "128 МБ"),
                    (256, "256 МБ"),
                    (0, "Без лимита"),
                ],
                |u, mb| u.cache_audio_mb = mb,
                cx,
            ),
            self.cache_bucket_row(
                "Анимированные смайлы (Lottie)",
                stats.emoji,
                CacheScope::Emoji,
                cx,
            ),
        ];
        media_rows.push(
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(concat!(
                    "Старые файлы удаляются автоматически при превышении лимита (при «Без лимита» — только вручную). ",
                    "Файлы медиакэша лежат на диске в открытом виде (не в SQLCipher). ",
                    "Очистка не удаляет ничего на сервере; уже открытые на экране картинки ",
                    "остаются в памяти до перезапуска.",
                ))
                .into_any_element(),
        );

        let history_db = vec![
            Self::info_row(
                "В зашифрованной базе",
                format!(
                    "Кэш переписки: {} чатов; данные кэша (с расшифровками и каталогами): {}",
                    stats.history_chats,
                    human_size(stats.db_bytes as i64)
                ),
                cx,
            ),
            Self::setting_switch(
                "cache-messages",
                "Кэшировать сообщения на этом устройстве",
                "Последние сообщения и список чатов сохраняются в базе SQLCipher для мгновенного открытия и чтения без сети.",
                ui.cache_messages,
                true,
                |u, on| u.cache_messages = on,
                cx,
            ),
            h_flex()
                .gap_2()
                .child(
                    Button::new("clear-history-cache")
                        .outline()
                        .small()
                        .label("Очистить кэш сообщений")
                        .on_click(cx.listener(|this, _, _, cx| {
                            let _ = this.commands.send(UiCommand::ClearCache {
                                scope: CacheScope::History,
                            });
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("refresh-cache-stats")
                        .ghost()
                        .small()
                        .label("Обновить размеры")
                        .on_click(cx.listener(|this, _, _, cx| {
                            let _ = this.commands.send(UiCommand::CacheStats);
                            cx.notify();
                        })),
                )
                .into_any_element(),
        ];

        let mut local = vec![Self::info_row(
            "Профиль",
            profiles
                .map(|p| p.join("default").display().to_string())
                .unwrap_or_else(|| "не найден".into()),
            cx,
        )];
        local.push(
            div()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(local_store_note())
                .into_any_element(),
        );
        let confirm = self.cache_clear_confirm;
        local.push(
            h_flex()
                .gap_2()
                .items_center()
                .child(
                    Button::new("clear-cache")
                        .when(confirm, |this| this.primary())
                        .when(!confirm, |this| this.outline())
                        .small()
                        .label(if confirm {
                            "Нажмите ещё раз: удалить все файлы кэша и снимки чатов"
                        } else {
                            "Очистить весь кэш"
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            if !this.cache_clear_confirm {
                                this.cache_clear_confirm = true;
                                cx.notify();
                                return;
                            }
                            this.cache_clear_confirm = false;
                            let _ = this.commands.send(UiCommand::ClearCache {
                                scope: CacheScope::All,
                            });
                            cx.notify();
                        })),
                )
                .when(confirm, |this| {
                    this.child(
                        Button::new("cancel-clear-cache")
                            .ghost()
                            .small()
                            .label("Отмена")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.cache_clear_confirm = false;
                                cx.notify();
                            })),
                    )
                })
                .into_any_element(),
        );
        if let Some(p) = UiSettings::path() {
            local.push(Self::info_row(
                "Настройки интерфейса",
                p.display().to_string(),
                cx,
            ));
        }
        if let Some(logs) = crate::logging::dir() {
            local.push(Self::info_row(
                "Журнал диагностики",
                logs.display().to_string(),
                cx,
            ));
            let open = logs;
            local.push(
                h_flex()
                    .child(
                        Button::new("open-logs")
                            .outline()
                            .small()
                            .label("Открыть журнал")
                            .on_click(move |_, _, cx| cx.open_with_system(&open)),
                    )
                    .into_any_element(),
            );
            local.push(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(
                        "Журнал хранит сеть, экраны, медленные кадры и ошибки. \
                         Текст сообщений, имена, номера и токены в него не пишутся.",
                    )
                    .into_any_element(),
            );
        }
        Self::page(
            "data",
            SettingsPage::Data.title(),
            vec![
                Self::group("Файлы", files, cx),
                Self::group("Кэш медиа (диск)", media_rows, cx),
                Self::group("Кэш сообщений и истории (база SQLCipher)", history_db, cx),
                Self::group("Данные на этом компьютере", local, cx),
            ],
            cx,
        )
    }

    fn render_about(&self, cx: &mut Context<Self>) -> Div {
        let muted = cx.theme().muted_foreground;
        let line = |text: &str| {
            div()
                .text_sm()
                .text_color(muted)
                .child(text.to_string())
                .into_any_element()
        };
        Self::page(
            "about",
            SettingsPage::About.title(),
            vec![
                Self::group(
                    "maxly-gpui",
                    vec![
                        Self::info_row("Версия", env!("CARGO_PKG_VERSION").to_string(), cx),
                        line("Клиент мессенджера MAX для Windows и Linux без телеметрии."),
                    ],
                    cx,
                ),
                Self::group(
                    "Что не отправляется",
                    vec![
                        line("Статистика и события использования"),
                        line("Отчёты о сбоях и трассировка"),
                        line("Журналы и отладочные отчёты"),
                        line("Проверка обновлений и A/B-эксперименты"),
                        line("Данные об оборудовании: идентификатор устройства случайный"),
                    ],
                    cx,
                ),
            ],
            cx,
        )
    }
}

/// Image addresses a message needs.
fn image_urls(m: &MessageRow) -> Vec<String> {
    m.attachments
        .iter()
        .filter_map(|a| match a {
            Attachment::Photo { url, .. } | Attachment::Sticker { url } => Some(url.clone()),
            Attachment::Video { thumbnail, .. } => thumbnail.clone(),
            // A sensitive preview stays unloaded until the user asks for it.
            Attachment::Share {
                image, sensitive, ..
            } if !sensitive => image.clone(),
            _ => None,
        })
        .collect()
}

/// Animated emoji file addresses marked in the message.
fn lottie_urls(m: &MessageRow) -> Vec<String> {
    m.marks
        .iter()
        .filter_map(|mark| match &mark.kind {
            rich::MarkKind::Animoji { url } => Some(url.clone()),
            _ => None,
        })
        .collect()
}

/// Unique `max.ru` links in text order that have no `SHARE` card of their own yet.
fn uncovered_max_links(m: &MessageRow) -> Vec<String> {
    let mut seen = HashSet::new();
    rich::links(&m.marks)
        .into_iter()
        .filter(|link| rich::is_max_link(&link.url))
        .filter(|link| {
            !m.attachments.iter().any(
                |a| matches!(a, Attachment::Share { url, .. } if !rich::is_hidden(url, &link.url)),
            )
        })
        .filter(|link| seen.insert(rich::url_key(&link.url)))
        .map(|link| link.url)
        .collect()
}

/// Links to ask `LINK_INFO` for. A message with server `SHARE` cards shows those and
/// fetches nothing extra; otherwise at most `MAX_LINK_INFO_PER_MESSAGE` links, so a
/// news post listing many addresses never triggers a request storm.
fn link_info_urls(m: &MessageRow) -> Vec<String> {
    if m.attachments
        .iter()
        .any(|a| matches!(a, Attachment::Share { .. }))
    {
        return Vec::new();
    }
    uncovered_max_links(m)
        .into_iter()
        .take(MAX_LINK_INFO_PER_MESSAGE)
        .collect()
}

/// Picks the link cards for a bubble. Same-address `SHARE` duplicates are merged and
/// extra `LINK_INFO` cards are never stacked: one card for the first link with a
/// ready preview. Remaining URLs stay clickable in the message text.
fn pick_link_cards(
    attachments: &[Attachment],
    info_urls: &[String],
    cache: &HashMap<String, Option<Attachment>>,
) -> Vec<Attachment> {
    let mut seen = HashSet::new();
    let mut cards = Vec::new();
    for a in attachments {
        let Attachment::Share { url, .. } = a else {
            continue;
        };
        if !url.is_empty() && !seen.insert(rich::url_key(url)) {
            continue;
        }
        cards.push(a.clone());
        if cards.len() >= MAX_SHARE_CARDS {
            return cards;
        }
    }
    if cards.is_empty() {
        for url in info_urls {
            if let Some(Some(card)) = cache.get(url) {
                cards.push(card.clone());
                break;
            }
        }
    }
    cards
}

/// Russian plural form of "N файлов" for cache file counts.
fn files_label(count: usize) -> String {
    let word = match count % 100 {
        11..=14 => "файлов",
        _ => match count % 10 {
            1 => "файл",
            2..=4 => "файла",
            _ => "файлов",
        },
    };
    format!("{count} {word}")
}

fn local_store_note() -> &'static str {
    if cfg!(windows) {
        "Кэш сообщений хранится в базе SQLCipher; её ключ и токен входа лежат в Диспетчере учётных данных Windows и без вашей учётной записи не читаются."
    } else if cfg!(target_os = "linux") {
        "Кэш сообщений хранится в базе SQLCipher; её ключ и токен входа лежат в связке ключей системы (Secret Service) и без вашей сессии не читаются."
    } else {
        "Кэш сообщений хранится в базе SQLCipher; её ключ и токен входа лежат в защищённом хранилище системы."
    }
}

/// Positive pixels down the list. The scrollbar helper reports the same distance negated.
fn list_scroll_px(list: &ListState) -> f32 {
    -f32::from(list.scroll_px_offset_for_scrollbar().y)
}

impl Render for AppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let _frame = crate::logging::FrameTimer::new(
            self.screen.kind(),
            self.history_list.item_count(),
            self.chats_list.item_count(),
        );
        // Read marks follow the transcript the user is actually shown. Entering
        // or leaving that view cancels a pending mark and schedules a fresh check
        // after the frame is laid out.
        let shown = self.shown_chat();
        if self.shown_transcript != shown {
            self.shown_transcript = shown;
            self.cancel_pending_read();
            if shown.is_some() {
                self.invalidate_read_check();
            }
        }
        let cur_scroll = self.history_list.logical_scroll_top();
        if self.last_read_scroll != Some(cur_scroll) {
            self.last_read_scroll = Some(cur_scroll);
            self.read_bounds_retry = 0;
            if shown.is_some() {
                // Any scroll movement (wheel glide, scrollbar drag, keys, trackpad)
                // schedules a post-layout visibility check.
                self.invalidate_read_check();
            }
        }
        if self.read_check_pending {
            self.read_check_pending = false;
            if shown.is_some() {
                cx.on_next_frame(window, |this, _window, cx| {
                    if let Some(pos) = this.initial_chat_position
                        && this.try_apply_initial_position(pos.chat_id)
                    {
                        // Position just changed: let the list lay out the new anchor
                        // before measuring bubble visibility on the next frame.
                        return;
                    }
                    this.check_read_mark(cx);
                });
            }
        }
        if self.video.is_none()
            && let Some(image) = self.video_frame.take()
        {
            let _ = window.drop_image(image);
        }
        self.sync_unread(window);
        if std::mem::take(&mut self.pending_composer_clear) {
            self.composer
                .update(cx, |input, cx| input.set_value("", window, cx));
        }
        if let Some(value) = self.pending_composer_set.take() {
            self.suppress_next_typing = true;
            self.composer
                .update(cx, |input, cx| input.set_value(value, window, cx));
        }
        if let Some(value) = self.pending_comment_input.take() {
            self.comment_input
                .update(cx, |input, cx| input.set_value(value, window, cx));
        }
        if std::mem::take(&mut self.pending_security_input_clear) {
            for input in [
                &self.sec_pass_old,
                &self.sec_pass_new,
                &self.sec_pass_repeat,
                &self.sec_pass_hint,
                &self.sec_email,
                &self.sec_email_code,
            ] {
                input.update(cx, |input, cx| input.set_value("", window, cx));
            }
        }
        self.ensure_lottie_clock(cx);
        let body: AnyElement = match &self.screen {
            Screen::Status(s) => Self::centered(
                v_flex()
                    .items_center()
                    .gap_2()
                    .child(div().text_2xl().font_semibold().child("maxly-gpui"))
                    .child(
                        div()
                            .text_color(cx.theme().muted_foreground)
                            .child(s.clone()),
                    ),
                cx,
            ),
            Screen::Qr(link) => {
                let link = link.clone();
                self.render_qr(&link, cx)
            }
            Screen::Phone { error, sent } => {
                let (error, sent) = (error.clone(), *sent);
                self.render_phone(&error, sent, cx)
            }
            Screen::Code {
                phone,
                length,
                resend_after,
                error,
                sent,
            } => {
                let (phone, length, resend_after, error, sent) =
                    (phone.clone(), *length, *resend_after, error.clone(), *sent);
                self.render_code(&phone, length, resend_after, &error, sent, cx)
            }
            Screen::Password { email, error, sent } => {
                let (email, error, sent) = (email.clone(), error.clone(), *sent);
                self.render_password(&email, &error, sent, cx)
            }
            Screen::Main {
                me,
                chats,
                selected,
                status,
            } => {
                let (me, chats, selected, status) =
                    (me.clone(), chats.clone(), *selected, status.clone());
                let viewer = self.render_viewer(window, cx);
                let people = self.reaction_people_overlay(window, cx);
                let comments_overlay = self.render_comments_overlay(window, cx);
                let security_overlay = self.render_security_overlay(window, cx);
                let video = self.render_video(window, cx);
                let drop_reveal =
                    motion::presence("file-drop-overlay", self.file_drag_active, window, cx);
                let toast_reveal = motion::presence("app-toast", self.toast_open, window, cx);
                let conn_banner = status.as_deref().map(|s| self.connection_banner(s, cx));
                let toast_overlay = if toast_reveal.should_render() {
                    self.toast_overlay(toast_reveal.progress, cx)
                } else {
                    None
                };
                let drop_chat_title = selected
                    .and_then(|id| chats.iter().find(|c| c.id == id))
                    .map(|c| c.title.clone())
                    .unwrap_or_else(|| "чат".into());
                let mut root = div()
                    .size_full()
                    .relative()
                    .on_drag_move::<ExternalPaths>(cx.listener(
                        |this, ev: &DragMoveEvent<ExternalPaths>, _, cx| {
                            if let Some(paths) = ev.dragged_item().downcast_ref::<ExternalPaths>() {
                                this.note_file_drag(paths.paths(), cx);
                            }
                        },
                    ))
                    .on_file_drop_exit(cx.listener(|this, _, _, cx| {
                        if this.file_drag_active {
                            this.file_drag_active = false;
                            cx.notify();
                        }
                    }))
                    .on_drop::<ExternalPaths>(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                        this.file_drag_active = false;
                        let dropped = paths.paths().to_vec();
                        if let Screen::Main {
                            selected: Some(chat_id),
                            ..
                        } = this.screen
                        {
                            this.stage_paths(chat_id, dropped, &[], cx);
                        } else {
                            cx.notify();
                        }
                    }))
                    .child(self.render_main(&me, &chats, selected, window, cx))
                    .children(viewer)
                    .children(people)
                    .children(comments_overlay)
                    .children(security_overlay)
                    .children(video)
                    .children(conn_banner.map(|pill| {
                        div()
                            .absolute()
                            .top(px(10.))
                            .left_0()
                            .right_0()
                            .flex()
                            .justify_center()
                            .child(pill)
                    }))
                    .children(toast_overlay);
                if drop_reveal.should_render() {
                    let progress = drop_reveal.progress;
                    root = root.child(self.file_drop_overlay(&drop_chat_title, progress, cx));
                }
                root
            }
            Screen::Error(e) => Self::centered(
                v_flex()
                    .items_center()
                    .gap_2()
                    .max_w(px(480.))
                    .child(div().text_xl().font_semibold().child("Не получилось"))
                    .child(
                        div()
                            .text_color(cx.theme().muted_foreground)
                            .child(e.clone()),
                    ),
                cx,
            ),
        }
        .into_any_element();
        // Each new screen fades in over the theme's normal duration; the rest of
        // the session re-renders without touching this value.
        let fade = motion::enter((self.screen_gen, "screen-fade"), window, cx);
        // The window has no native caption on Windows, so this bar is the only
        // place to drag, minimize, maximize and close it.
        v_flex()
            .size_full()
            .child(self.title_bar(cx))
            .child(div().flex_1().min_h_0().w_full().opacity(fade).child(body))
            .into_any_element()
    }
}

#[cfg(test)]
mod notification_tests {
    use super::{ChatKind, ChatRow, MessageRow, notification_text};

    fn chat(kind: ChatKind) -> ChatRow {
        ChatRow {
            id: 1,
            title: "Семья".into(),
            kind,
            ..ChatRow::default()
        }
    }

    fn msg(sender: &str, text: &str) -> MessageRow {
        MessageRow {
            id: 5,
            sender: sender.into(),
            text: text.into(),
            ..MessageRow::default()
        }
    }

    #[test]
    fn titles_senders_and_hidden_text() {
        let group = chat(ChatKind::Group);
        assert_eq!(
            notification_text(&group, &msg("Мама", "Купи\nхлеба"), true),
            ("Семья".to_string(), "Мама: Купи хлеба".to_string())
        );
        let dialog = chat(ChatKind::Dialog);
        assert_eq!(
            notification_text(&dialog, &msg("Семья", "Привет"), true).1,
            "Привет"
        );
        assert_eq!(
            notification_text(&group, &msg("Мама", "секрет"), false).1,
            "Новое сообщение"
        );
        let long = notification_text(&dialog, &msg("", &"я".repeat(500)), true).1;
        assert_eq!(long.chars().count(), 200);
        assert!(long.ends_with('…'));
    }
}

#[cfg(test)]
mod delivery_tick_tests {
    use super::{Delivery, DeliveryTick, delivery_tick};

    #[test]
    fn ticks_only_on_outgoing_server_confirmed_messages() {
        assert_eq!(
            delivery_tick(false, Delivery::Sent, false),
            DeliveryTick::None
        );
        assert_eq!(
            delivery_tick(false, Delivery::Sent, true),
            DeliveryTick::None
        );
        assert_eq!(
            delivery_tick(true, Delivery::Pending, false),
            DeliveryTick::None
        );
        assert_eq!(
            delivery_tick(true, Delivery::Failed, false),
            DeliveryTick::None
        );
        assert_eq!(
            delivery_tick(true, Delivery::Sent, false),
            DeliveryTick::Sent
        );
        assert_eq!(
            delivery_tick(true, Delivery::Sent, true),
            DeliveryTick::Read
        );
    }
}

#[cfg(test)]
mod lottie_cache_tests {
    use super::{LottieClip, oldest_lru_key};
    use std::cell::Cell;
    use std::collections::HashSet;
    use std::time::{Duration, Instant};

    #[test]
    fn lru_evicts_oldest_unprotected_clip() {
        let t0 = Instant::now();
        let items = [
            ("fresh", t0),
            ("protected-old", t0 - Duration::from_secs(30)),
            ("old", t0 - Duration::from_secs(10)),
        ];
        let protected = HashSet::from(["protected-old".to_string()]);
        let victim = oldest_lru_key(items.into_iter(), &protected);
        assert_eq!(victim.as_deref(), Some("old"));

        let all_protected: HashSet<String> = ["fresh", "old", "protected-old"]
            .into_iter()
            .map(str::to_string)
            .collect();
        assert!(oldest_lru_key(items.into_iter(), &all_protected).is_none());
    }

    #[test]
    fn clip_frame_position_follows_elapsed_time_and_caps_tick_rate() {
        let t0 = Instant::now();
        // 30 frames over 0.5s (a 60 fps file): half a loop is 15 frames.
        let fast = LottieClip {
            frames: 30,
            duration_ms: 500,
            cache: Vec::new(),
            bytes: 0,
            started: t0,
            last_used: Cell::new(t0),
            shown_ix: Cell::new(0),
        };
        assert_eq!(fast.frame_ix(t0), 0);
        assert_eq!(fast.frame_ix(t0 + Duration::from_millis(250)), 15);
        assert_eq!(fast.frame_ix(t0 + Duration::from_millis(500)), 0);
        assert_eq!(fast.frame_delay_ms(), 33, "ticks capped at 30 fps");
        assert_eq!(
            fast.frame(t0 + Duration::from_millis(100)),
            None,
            "no cache yet"
        );

        let normal = LottieClip {
            frames: 30,
            duration_ms: 1000,
            ..fast
        };
        assert_eq!(normal.frame_delay_ms(), 33);
        assert_eq!(normal.frame_ix(t0 + Duration::from_millis(250)), 7);
    }
}

#[cfg(test)]
mod link_preview_tests {
    use super::{
        Attachment, MAX_LINK_INFO_PER_MESSAGE, MessageRow, link_info_urls, pick_link_cards, rich,
        uncovered_max_links,
    };
    use std::collections::HashMap;

    fn share(url: &str, title: &str) -> Attachment {
        Attachment::Share {
            url: url.to_string(),
            title: title.to_string(),
            description: String::new(),
            host: String::new(),
            image: None,
            sensitive: false,
        }
    }

    fn row(text: &str) -> MessageRow {
        MessageRow {
            text: text.to_string(),
            marks: rich::autolinks(text, &[]),
            ..MessageRow::default()
        }
    }

    #[test]
    fn repeated_links_collapse_to_one_uncovered_entry() {
        let m = row("Смотри https://max.ru/a, потом https://max.ru/a/ и ещё раз max.ru");
        assert_eq!(m.marks.len(), 2, "two autolinks (www. missing in third)");
        let m2 = row("https://max.ru/a https://max.ru/a https://max.ru/b");
        assert_eq!(
            uncovered_max_links(&m2),
            vec![
                "https://max.ru/a".to_string(),
                "https://max.ru/b".to_string(),
            ]
        );
    }

    #[test]
    fn one_link_info_card_for_first_ready_link_and_none_for_uncovered_preview() {
        let m = row("https://max.ru/first https://max.ru/second https://max.ru/third");
        let urls = link_info_urls(&m);
        assert_eq!(urls.len(), 3);

        let mut cache = HashMap::new();
        cache.insert("https://max.ru/first".to_string(), None);
        cache.insert(
            "https://max.ru/second".to_string(),
            Some(share("https://max.ru/second", "Второй")),
        );
        cache.insert(
            "https://max.ru/third".to_string(),
            Some(share("https://max.ru/third", "Третий")),
        );

        let picked = pick_link_cards(&m.attachments, &urls, &cache);
        assert_eq!(picked.len(), 1, "only one preview card under the bubble");
        assert!(matches!(
            &picked[0],
            Attachment::Share { title, .. } if title == "Второй"
        ));
    }

    #[test]
    fn server_share_card_suppresses_extra_link_info_fetch_and_cards() {
        let mut m = row("https://max.ru/a https://max.ru/b");
        m.attachments.push(share("https://max.ru/a", "Канал A"));
        assert_eq!(
            uncovered_max_links(&m),
            vec!["https://max.ru/b".to_string()]
        );
        assert!(link_info_urls(&m).is_empty(), "no LINK_INFO fetch needed");

        let mut cache = HashMap::new();
        cache.insert(
            "https://max.ru/b".to_string(),
            Some(share("https://max.ru/b", "Канал B")),
        );
        let picked = pick_link_cards(&m.attachments, &link_info_urls(&m), &cache);
        assert_eq!(picked, m.attachments);
    }

    #[test]
    fn link_info_requests_per_message_and_server_cards_are_bounded() {
        let text = (0..10)
            .map(|i| format!("https://max.ru/c{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let m = row(&text);
        assert_eq!(link_info_urls(&m).len(), MAX_LINK_INFO_PER_MESSAGE);

        let mut m2 = MessageRow::default();
        for i in 0..(MAX_LINK_INFO_PER_MESSAGE + 3) {
            m2.attachments
                .push(share(&format!("https://max.ru/s{i}"), "Канал"));
            m2.attachments
                .push(share(&format!("https://max.ru/s{i}/"), "Дубль"));
        }
        let picked = pick_link_cards(&m2.attachments, &[], &HashMap::new());
        assert_eq!(picked.len(), 3, "capped and deduplicated server cards");
    }
}

#[cfg(test)]
mod toast_tests {
    use super::{Duration, ToastKind};

    #[test]
    fn toast_kind_separates_errors_progress_and_info() {
        assert_eq!(
            ToastKind::classify("Не удалось сохранить фото"),
            ToastKind::Error
        );
        assert_eq!(
            ToastKind::classify("Настройки не сохранились: сеть"),
            ToastKind::Error
        );
        assert_eq!(
            ToastKind::classify("Переименовывается…"),
            ToastKind::Progress
        );
        assert_eq!(ToastKind::classify("Пересылается…"), ToastKind::Progress);
        assert_eq!(ToastKind::classify("Текст скопирован"), ToastKind::Info);
        assert_eq!(
            ToastKind::classify("Сохранено: /tmp/a.png"),
            ToastKind::Info
        );

        assert!(ToastKind::Info.duration() < ToastKind::Error.duration());
        assert!(ToastKind::Progress.duration() < Duration::from_secs(30));
    }
}
