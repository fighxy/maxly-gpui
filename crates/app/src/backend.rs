//! The bridge between the UI and `max-core`: a tokio runtime runs the login flow and the
//! supervisor, and reports [`UiEvent`]s; the UI sends [`UiCommand`]s back. `--demo` runs the
//! same screens on made-up data without any network access.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use max_core::media::{self, Attachment, Http, OutgoingAttachment};
use max_core::messages;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::error::SendError;
use tokio_util::sync::CancellationToken;

use crate::cache::{CacheScope, CacheStats, LocalCache, looks_like_lottie};
use crate::rich;
use max_core::{
    AuthStep, CodeRequest, CoreConfig, CoreError, CoreEvent, LoginResponse, QrLogin, QrPoll,
    Session, Supervisor, TlsConnector,
};
use max_identity::Environment;
use max_proto::schema::types::{Chat, ChatLink, ChatMember, Contact};
use max_store::{
    CacheKind, CacheLimits, DiskCache, OsSecrets, Profile, SecretStore, default_profiles_dir,
};
use max_transport::TransportError;
use tokio::runtime::Runtime;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

/// Distinguishes repeated downloads of the same video into different temporary files.
static VIDEO_REQUEST: AtomicU64 = AtomicU64::new(0);

/// How often a running video download reports its progress to the UI.
const VIDEO_PROGRESS_EVERY: Duration = Duration::from_millis(500);

/// Upper bound of a downloaded image (photos, stickers, avatars). Larger bodies are not cached.
const MAX_IMAGE_DOWNLOAD: usize = 64 * 1024 * 1024;
/// Upper bound of a Lottie emoji JSON file.
const MAX_LOTTIE_DOWNLOAD: usize = 4 * 1024 * 1024;

/// A two-second clip with a tone: the demo opens it in the video player without a network.
const DEMO_VIDEO: &[u8] = include_bytes!("../assets/demo-video.mp4");

/// Sends UI events to the window and, while a profile cache is open, records cacheable state
/// (the chat list, histories and reactions) before the UI sees it.
#[derive(Clone)]
struct UiSink {
    tx: UnboundedSender<UiEvent>,
    cache: Option<Arc<LocalCache>>,
}

impl UiSink {
    fn new(tx: UnboundedSender<UiEvent>, cache: Option<Arc<LocalCache>>) -> UiSink {
        UiSink { tx, cache }
    }

    fn send(&self, event: UiEvent) -> Result<(), Box<SendError<UiEvent>>> {
        if let Some(cache) = &self.cache {
            cache.observe(&event);
        }
        self.tx.send(event).map_err(Box::new)
    }
}

/// Identity of one video: the cache and the download registry are keyed by it.
#[derive(Debug, Clone, Copy)]
struct VideoKey {
    chat_id: i64,
    message_id: i64,
    video_id: i64,
}

#[derive(Default)]
struct VideoDownloads {
    state: Mutex<VideoDownloadsState>,
}

#[derive(Default)]
struct VideoDownloadsState {
    next_id: u64,
    active: Option<ActiveVideoDownload>,
}

struct ActiveVideoDownload {
    id: u64,
    key: VideoKey,
    cancel: CancellationToken,
}

impl VideoDownloads {
    /// Make `key` the one active download, cancelling any other one first. Returns the new
    /// download's id and its cancellation token.
    fn start(&self, key: VideoKey) -> (u64, CancellationToken) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(active) = state.active.take() {
            active.cancel.cancel();
        }
        state.next_id = state.next_id.wrapping_add(1);
        let id = state.next_id;
        let cancel = CancellationToken::new();
        state.active = Some(ActiveVideoDownload {
            id,
            key,
            cancel: cancel.clone(),
        });
        (id, cancel)
    }

    /// Whether `key` is the download already running.
    fn is_active(&self, key: VideoKey) -> bool {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .active
            .as_ref()
            .is_some_and(|active| {
                active.key.chat_id == key.chat_id
                    && active.key.message_id == key.message_id
                    && active.key.video_id == key.video_id
            })
    }

    /// Cancel the active download of one message, e.g. when its player closes.
    fn cancel_message(&self, chat_id: i64, message_id: i64) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let belongs = state.active.as_ref().is_some_and(|active| {
            active.key.chat_id == chat_id && active.key.message_id == message_id
        });
        if belongs && let Some(active) = state.active.take() {
            active.cancel.cancel();
        }
    }

    /// Cancel whatever is downloading, e.g. on logout.
    fn cancel_all(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(active) = state.active.take() {
            active.cancel.cancel();
        }
    }

    /// Remove `id` from the registry if it is still the active download. Returns whether it was:
    /// when a newer download replaced it, its late events must be dropped.
    fn finish(&self, id: u64) -> bool {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.active.as_ref().is_some_and(|active| active.id == id) {
            state.active = None;
            true
        } else {
            false
        }
    }
}

/// The account's own profile, as shown and edited in settings.
#[derive(Debug, Clone, Default)]
pub struct OwnProfile {
    /// Account id.
    pub id: i64,
    /// First name.
    pub first_name: String,
    /// Last name.
    pub last_name: String,
    /// Phone number as typed for display (with `+7`).
    pub phone: String,
    /// Profile photo address, if any.
    pub avatar: Option<String>,
    /// About-me text.
    pub description: String,
}

impl OwnProfile {
    /// First and last name joined; empty when both are blank.
    pub fn full_name(&self) -> String {
        [self.first_name.trim(), self.last_name.trim()]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Snapshot of our own presence as the server reports it (self-check, level 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelfPresenceSnapshot {
    /// Local time the snapshot was built, Unix ms.
    pub checked_at_ms: i64,
    /// `true` when taken from the initial `LOGIN` map without an extra request.
    pub from_login_sync: bool,
    /// Whether the server included our user id in the presence map.
    pub found: bool,
    /// Raw `T::Presence.on` string, when present.
    pub on: Option<String>,
    /// Raw `T::Presence.status` byte, when present.
    pub status: Option<i8>,
    /// Raw `T::Presence.seen` timestamp (unit normalized only when displaying).
    pub seen: Option<i64>,
    /// Error text when the query could not be completed.
    pub error: Option<String>,
}

impl SelfPresenceSnapshot {
    /// Build a failed check snapshot stamped with the current time.
    pub fn failed(error: String) -> Self {
        Self {
            checked_at_ms: now_ms(),
            from_login_sync: false,
            found: false,
            on: None,
            status: None,
            seen: None,
            error: Some(error),
        }
    }

    /// Build a snapshot for `user_id` from a server presence map.
    fn from_map(
        map: &std::collections::BTreeMap<i64, max_proto::schema::types::Presence>,
        user_id: i64,
        from_login_sync: bool,
    ) -> Self {
        let entry = map.get(&user_id);
        Self {
            checked_at_ms: now_ms(),
            from_login_sync,
            found: entry.is_some(),
            on: entry.and_then(|e| e.on.clone()),
            status: entry.and_then(|e| e.status),
            seen: entry.and_then(|e| e.seen),
            error: None,
        }
    }
}

/// What the UI shows next.
#[derive(Debug, Clone)]
pub enum UiEvent {
    /// A short status line ("connecting", "reconnecting").
    Status(String),
    /// Show this link as a QR code.
    Qr(String),
    /// Ask for a phone number; `error` explains a failed attempt.
    AskPhone {
        error: Option<String>,
    },
    /// Ask for the code sent to `phone`.
    AskCode {
        phone: String,
        length: i64,
        resend_after: i64,
        error: Option<String>,
    },
    /// The account has a 2FA password; `email` is the recovery address if known.
    NeedPassword {
        email: Option<String>,
        error: Option<String>,
    },
    /// Logged in: who we are and the chat list.
    LoggedIn {
        me: String,
        chats: Vec<ChatRow>,
    },
    /// The account's own profile, after login or after a change on another device.
    OwnProfile(OwnProfile),
    /// Answer to a self-presence check (`CONTACT_PRESENCE` for our own id or `LOGIN` map).
    SelfPresence(SelfPresenceSnapshot),
    /// The profile was saved on the server.
    ProfileSaved(OwnProfile),
    /// Saving the profile failed.
    ProfileSaveFailed(String),
    /// The history of a chat, oldest first; `has_more` when older messages exist.
    History {
        chat_id: i64,
        messages: Vec<MessageRow>,
        has_more: bool,
    },
    /// An older page of a chat, oldest first.
    Older {
        chat_id: i64,
        messages: Vec<MessageRow>,
        has_more: bool,
    },
    /// Loading an older page failed; the history stays as it is.
    OlderFailed {
        chat_id: i64,
        error: String,
    },
    /// Loading a chat's history failed.
    HistoryFailed {
        chat_id: i64,
        error: String,
    },
    /// A new message in a chat: received, or ours confirmed by the server (same `cid`).
    MessageAdded {
        chat_id: i64,
        message: MessageRow,
    },
    /// Sending the message with this `cid` failed.
    SendFailed {
        chat_id: i64,
        cid: i64,
        error: String,
    },
    /// Image bytes for a photo or sticker address.
    Image {
        url: String,
        bytes: bytes::Bytes,
    },
    /// An image could not be loaded.
    ImageFailed {
        url: String,
    },
    /// A video download moved forward.
    VideoProgress {
        chat_id: i64,
        message_id: i64,
        received: u64,
        total: Option<u64>,
    },
    /// The video is downloaded and ready for the in-app player.
    VideoReady {
        chat_id: i64,
        message_id: i64,
        path: std::path::PathBuf,
    },
    /// The video could not be resolved or downloaded.
    VideoFailed {
        chat_id: i64,
        message_id: i64,
        error: String,
    },
    /// A short note for the status line ("saved to ...").
    Notice(String),
    /// Dialog titles learned after the chat list was shown: (chat id, title).
    ChatTitles(Vec<ChatTitle>),
    /// Bot flags learned for dialog chats: `(chat id, is bot)`.
    ChatBots(Vec<(i64, bool)>),
    /// Group preview authors learned after the chat list was shown: `(chat id, name)`.
    ChatSenders(Vec<(i64, String)>),
    /// The account's active sessions.
    Sessions(Vec<SessionRow>),
    /// The sessions could not be loaded or closed.
    SessionsFailed(String),
    /// Logged out: the token is gone and the login screens follow.
    LoggedOut,
    /// A message already shown was edited.
    MessageEdited {
        chat_id: i64,
        message: MessageRow,
        attachments_omitted: bool,
    },
    EditFailed {
        message_id: i64,
        error: String,
    },
    /// Initial page of a post's comments.
    CommentsLoaded {
        chat_id: i64,
        post_id: i64,
        messages: Vec<MessageRow>,
        has_more: bool,
    },
    /// Loading comments failed.
    CommentsFailed {
        chat_id: i64,
        post_id: i64,
        error: String,
    },
    /// An older page of comments arrived.
    OlderComments {
        chat_id: i64,
        post_id: i64,
        messages: Vec<MessageRow>,
        has_more: bool,
    },
    /// A comment we sent was stored by the server.
    CommentSent {
        chat_id: i64,
        post_id: i64,
        cid: i64,
        message: MessageRow,
    },
    /// Sending a comment failed.
    CommentSendFailed {
        post_id: i64,
        text: String,
        error: String,
    },
    /// Fresh view counters for channel posts of `chat_id`.
    PostStats {
        chat_id: i64,
        views: Vec<(i64, i32)>,
    },
    /// Fresh comment counters for posts of `chat_id`.
    CommentsInfo {
        chat_id: i64,
        updates: Vec<(i64, i32)>,
    },
    /// A new comment arrived via `NOTIF_MESSAGE` with envelope `postId`.
    CommentPushed {
        chat_id: i64,
        post_id: i64,
        message: MessageRow,
    },
    /// A comment was edited (`NOTIF_MESSAGE` with `status: EDITED` and `postId`).
    CommentEditedPushed {
        chat_id: i64,
        post_id: i64,
        message: MessageRow,
    },
    /// Comments of a post were deleted.
    CommentsRemoved {
        chat_id: i64,
        post_id: i64,
        ids: Vec<i64>,
    },
    /// Account privacy settings (`UserSettings` snapshot).
    UserSettings(max_proto::schema::types::UserSettings),
    /// Cloud 2FA password status and its hint/email.
    TwoFactorStatus {
        enabled: bool,
        hint: Option<String>,
        email: Option<String>,
    },
    /// A 2FA enable request asked for the emailed confirmation code.
    TwoFactorEmailCode {
        code_length: i32,
    },
    /// A 2FA set/change/remove operation succeeded.
    TwoFactorDone {
        enabled: bool,
        hint: Option<String>,
        email: Option<String>,
    },
    /// A 2FA operation failed (dialog stays open with its inputs).
    TwoFactorFailed {
        error: String,
    },
    /// A privacy change was refused: revert to the server's known settings.
    PrivacySettingFailed {
        error: String,
        settings: max_proto::schema::types::UserSettings,
    },
    /// Messages were deleted.
    MessagesDeleted {
        chat_id: i64,
        ids: Vec<i64>,
    },
    /// Messages between two times (Unix ms, inclusive) were deleted.
    MessagesDeletedRange {
        chat_id: i64,
        from: i64,
        to: i64,
    },
    /// Someone is typing; `who` is their name, empty when unknown.
    Typing {
        chat_id: i64,
        who: String,
    },
    /// We read the chat on another device; `unread` is what is left.
    ReadElsewhere {
        chat_id: i64,
        unread: i32,
    },
    /// Another participant read the chat up to `mark` (Unix ms).
    PeerRead {
        chat_id: i64,
        mark: i64,
    },
    /// A chat changed or was added.
    ChatChanged(ChatRow),
    /// Pin index or mute of one chat changed. `None` leaves that field as it was.
    ChatPref {
        chat_id: i64,
        pin_index: Option<i64>,
        muted: Option<bool>,
    },
    /// The chat left this account's list.
    ChatRemoved(i64),
    /// The server's unread count after marking the chat unread.
    MarkedUnread {
        chat_id: i64,
        unread: i32,
    },
    /// The chat's pinned message, or `None` after unpinning.
    Pinned {
        chat_id: i64,
        message: Option<MessageRow>,
    },
    /// The chat's history was cleared for this account.
    HistoryCleared {
        chat_id: i64,
    },
    /// A voice message transcription arrived.
    Transcription {
        chat_id: i64,
        message_id: i64,
        text: Option<String>,
        status: i8,
    },
    /// What a `max.ru` link points at. `None` when the server has no card for it.
    LinkCard {
        url: String,
        card: Option<Attachment>,
    },
    /// Reaction counters for one message. `known_yours` means `info.your_reaction` is ours.
    Reactions {
        chat_id: i64,
        message_id: i64,
        info: messages::ReactionInfo,
        known_yours: bool,
    },
    /// Emoji a chat offers on its reaction plate. Empty is not sent.
    ReactionChoices {
        chat_id: i64,
        emojis: Vec<String>,
    },
    /// People who reacted, as (name, emoji).
    ReactionPeople {
        message_id: i64,
        people: Vec<(String, String)>,
    },
    /// A Lottie file for an animated emoji.
    Lottie {
        url: String,
        bytes: bytes::Bytes,
    },
    /// A Lottie file did not load.
    LottieFailed {
        url: String,
    },
    /// Animated emoji for the picker.
    AnimojiCatalog(Vec<max_core::assets::AnimojiFace>),
    /// The animated catalog did not load. The plain emoji stay available.
    AnimojiFailed(String),
    /// Current sizes and quotas of the local cache.
    CacheStats(CacheStats),
    /// Sticker sets for the picker.
    StickerCatalog(max_core::stickers::StickerCatalog),
    /// The sticker catalog did not load.
    StickerFailed(String),
    /// The people we know, for the contacts section.
    Contacts(Vec<ContactRow>),
    /// A contact was renamed on the server.
    ContactRenamed {
        contact_id: i64,
        name: String,
    },
    /// A contact was added by phone.
    ContactAdded {
        contact_id: i64,
        name: String,
        avatar: Option<String>,
    },
    /// The account's blocked users, after login.
    BlockedContacts(Vec<i64>),
    /// A contact was blocked or unblocked on the server.
    ContactBlocked {
        contact_id: i64,
        blocked: bool,
    },
    /// A user was found by phone.
    PhoneFound {
        contact_id: i64,
        name: String,
        avatar: Option<String>,
    },
    /// A group was created; the row is ready for the chat list.
    ChatCreated(ChatRow),
    /// Server-side message search results for `query`.
    SearchHits {
        query: String,
        hits: Vec<SearchHitRow>,
    },
    /// Public chat/person search results for `query`.
    PublicHits {
        query: String,
        hits: Vec<PublicHitRow>,
    },
    /// In-chat message search page (or its failure) for `query`; `request` is the
    /// generation the UI sent it with, `append` continues an earlier page.
    ChatSearch {
        chat_id: i64,
        query: String,
        request: u64,
        append: bool,
        hits: Vec<SearchHitRow>,
        marker: Option<i64>,
        total: Option<i32>,
        error: Option<String>,
    },
    /// A search hit was opened; the loaded history ends at that message.
    Jumped {
        chat_id: i64,
        messages: Vec<MessageRow>,
    },
    /// Server-confirmed unread count after our read mark moved.
    UnreadUpdated {
        chat_id: i64,
        unread: i32,
    },
    /// A page of a group/channel member list.
    Members {
        chat_id: i64,
        members: Vec<MemberRow>,
    },
    /// Invite links of a group or channel.
    InviteLinks {
        chat_id: i64,
        links: Vec<InviteLinkRow>,
    },
    /// One invite link was created.
    InviteLinkCreated {
        chat_id: i64,
        link: InviteLinkRow,
    },
    /// One invite link was deleted.
    InviteLinkDeleted {
        chat_id: i64,
        link_id: i64,
    },
    /// Server chat folders, after login.
    Folders(Vec<max_core::folders::Folder>),
    /// Something failed; shown with a way to start over.
    Error(String),
}

impl UiEvent {
    /// A stable name for diagnostics; it never includes message text or names.
    pub fn kind(&self) -> &'static str {
        match self {
            UiEvent::Status(_) => "status",
            UiEvent::Qr(_) => "qr",
            UiEvent::AskPhone { .. } => "ask_phone",
            UiEvent::AskCode { .. } => "ask_code",
            UiEvent::NeedPassword { .. } => "need_password",
            UiEvent::LoggedIn { .. } => "logged_in",
            UiEvent::OwnProfile(_) => "own_profile",
            UiEvent::SelfPresence(_) => "self_presence",
            UiEvent::ProfileSaved(_) => "profile_saved",
            UiEvent::ProfileSaveFailed(_) => "profile_save_failed",
            UiEvent::History { .. } => "history",
            UiEvent::Older { .. } => "older",
            UiEvent::OlderFailed { .. } => "older_failed",
            UiEvent::HistoryFailed { .. } => "history_failed",
            UiEvent::MessageAdded { .. } => "message_added",
            UiEvent::SendFailed { .. } => "send_failed",
            UiEvent::Image { .. } => "image",
            UiEvent::ImageFailed { .. } => "image_failed",
            UiEvent::VideoProgress { .. } => "video_progress",
            UiEvent::VideoReady { .. } => "video_ready",
            UiEvent::VideoFailed { .. } => "video_failed",
            UiEvent::Notice(_) => "notice",
            UiEvent::ChatTitles(_) => "chat_titles",
            UiEvent::ChatBots(_) => "chat_bots",
            UiEvent::ChatSenders(_) => "chat_senders",
            UiEvent::Sessions(_) => "sessions",
            UiEvent::SessionsFailed(_) => "sessions_failed",
            UiEvent::LoggedOut => "logged_out",
            UiEvent::MessageEdited { .. } => "message_edited",
            UiEvent::EditFailed { .. } => "edit_failed",
            UiEvent::CommentsLoaded { .. } => "comments_loaded",
            UiEvent::CommentsFailed { .. } => "comments_failed",
            UiEvent::OlderComments { .. } => "older_comments",
            UiEvent::CommentSent { .. } => "comment_sent",
            UiEvent::CommentSendFailed { .. } => "comment_send_failed",
            UiEvent::PostStats { .. } => "post_stats",
            UiEvent::CommentsInfo { .. } => "comments_info",
            UiEvent::CommentPushed { .. } => "comment_pushed",
            UiEvent::CommentEditedPushed { .. } => "comment_edited_pushed",
            UiEvent::CommentsRemoved { .. } => "comments_removed",
            UiEvent::UserSettings(_) => "user_settings",
            UiEvent::TwoFactorStatus { .. } => "two_factor_status",
            UiEvent::TwoFactorEmailCode { .. } => "two_factor_email_code",
            UiEvent::TwoFactorDone { .. } => "two_factor_done",
            UiEvent::TwoFactorFailed { .. } => "two_factor_failed",
            UiEvent::PrivacySettingFailed { .. } => "privacy_setting_failed",
            UiEvent::MessagesDeleted { .. } => "messages_deleted",
            UiEvent::MessagesDeletedRange { .. } => "messages_deleted_range",
            UiEvent::Typing { .. } => "typing",
            UiEvent::ReadElsewhere { .. } => "read_elsewhere",
            UiEvent::PeerRead { .. } => "peer_read",
            UiEvent::ChatChanged(_) => "chat_changed",
            UiEvent::ChatPref { .. } => "chat_pref",
            UiEvent::ChatRemoved(_) => "chat_removed",
            UiEvent::MarkedUnread { .. } => "marked_unread",
            UiEvent::Pinned { .. } => "pinned",
            UiEvent::HistoryCleared { .. } => "history_cleared",
            UiEvent::Transcription { .. } => "transcription",
            UiEvent::LinkCard { .. } => "link_card",
            UiEvent::Reactions { .. } => "reactions",
            UiEvent::ReactionChoices { .. } => "reaction_choices",
            UiEvent::ReactionPeople { .. } => "reaction_people",
            UiEvent::Lottie { .. } => "lottie",
            UiEvent::LottieFailed { .. } => "lottie_failed",
            UiEvent::AnimojiCatalog(_) => "animoji_catalog",
            UiEvent::AnimojiFailed(_) => "animoji_failed",
            UiEvent::CacheStats(_) => "cache_stats",
            UiEvent::StickerCatalog(_) => "sticker_catalog",
            UiEvent::StickerFailed(_) => "sticker_failed",
            UiEvent::Contacts(_) => "contacts",
            UiEvent::ContactRenamed { .. } => "contact_renamed",
            UiEvent::ContactAdded { .. } => "contact_added",
            UiEvent::BlockedContacts(_) => "blocked_contacts",
            UiEvent::ContactBlocked { .. } => "contact_blocked",
            UiEvent::PhoneFound { .. } => "phone_found",
            UiEvent::ChatCreated(_) => "chat_created",
            UiEvent::SearchHits { .. } => "search_hits",
            UiEvent::PublicHits { .. } => "public_hits",
            UiEvent::ChatSearch { .. } => "chat_search",
            UiEvent::UnreadUpdated { .. } => "unread_updated",
            UiEvent::Jumped { .. } => "jumped",
            UiEvent::Members { .. } => "members",
            UiEvent::InviteLinks { .. } => "invite_links",
            UiEvent::InviteLinkCreated { .. } => "invite_link_created",
            UiEvent::InviteLinkDeleted { .. } => "invite_link_deleted",
            UiEvent::Folders(_) => "folders",
            UiEvent::Error(_) => "error",
        }
    }
}

/// One file to upload as part of a staged message; `temp` files are deleted by the
/// backend once their bytes are read for upload.
#[derive(Debug, Clone)]
pub struct OutgoingFileSpec {
    pub path: PathBuf,
    pub temp: bool,
}

/// What the UI asks the backend to do.
#[derive(Debug, Clone)]
pub enum UiCommand {
    /// Switch to phone number login.
    UsePhone,
    /// Switch back to QR login.
    UseQr,
    /// The phone number the user typed.
    Phone(String),
    /// The code the user typed.
    Code(String),
    /// Send the code again.
    Resend,
    /// The 2FA password the user typed.
    Password(String),
    /// Load the history of a chat.
    OpenChat(i64),
    /// Send text to a chat; `cid` identifies the pending copy the UI already shows, `reply_to`
    /// the message it answers.
    SendText {
        chat_id: i64,
        text: String,
        cid: i64,
        reply_to: Option<i64>,
        /// `ANIMOJI` elements for animated emoji in `text`.
        elements: Vec<max_proto::schema::types::MessageElement>,
    },
    /// Replace the text of our message (`elements` and `attachments` are required by MSG_EDIT).
    EditText {
        chat_id: i64,
        message_id: i64,
        text: String,
        elements: Vec<max_proto::schema::types::MessageElement>,
        attachments: Vec<max_proto::schema::Any>,
    },
    /// Forward one message to another chat.
    Forward {
        from_chat_id: i64,
        message_id: i64,
        to_chat_id: i64,
    },
    /// Delete messages, for everyone or only for us.
    Delete {
        chat_id: i64,
        ids: Vec<i64>,
        for_me: bool,
    },
    /// Load an image for display.
    FetchImage(String),
    /// Save a file attachment to the Downloads folder.
    DownloadFile {
        chat_id: i64,
        message_id: i64,
        file_id: i64,
        name: String,
    },
    /// Save a photo into Downloads (from disk cache or over HTTP) with a matching extension.
    SavePhoto { url: String, stem: String },
    /// Save a video into Downloads: copy an already downloaded file or fetch and store it.
    SaveVideo {
        chat_id: i64,
        message_id: i64,
        video_id: i64,
        token: Option<String>,
        local_path: Option<std::path::PathBuf>,
    },
    /// Upload staged files from the composer (images as photos, rest as files) and
    /// send them in one message with an optional caption and reply link.
    SendAttachments {
        chat_id: i64,
        files: Vec<OutgoingFileSpec>,
        text: String,
        reply_to: Option<i64>,
        elements: Vec<max_proto::schema::types::MessageElement>,
        cid: i64,
    },
    /// Upload and send a voice message.
    SendVoice {
        chat_id: i64,
        path: std::path::PathBuf,
        cid: i64,
    },
    /// Resolve and play one voice message.
    PlayAudio {
        chat_id: i64,
        message_id: i64,
        audio_id: i64,
        token: Option<String>,
        url: Option<String>,
    },
    /// Resolve and download one video for the in-app player.
    LoadVideo {
        chat_id: i64,
        message_id: i64,
        video_id: i64,
        token: Option<String>,
    },
    /// The player was closed or moved on: stop downloading this message's video.
    CancelVideo { chat_id: i64, message_id: i64 },
    /// Clear one group of cached data (or everything, with `CacheScope::All`).
    ClearCache { scope: CacheScope },
    /// Apply new media disk quotas and the message-cache toggle.
    UpdateCacheSettings { limits: CacheLimits, history: bool },
    /// Report current cache sizes to the settings page.
    CacheStats,
    /// Drop a cached Lottie file whose contents failed to render.
    EvictLottie(String),
    /// Load messages older than `before` (Unix ms).
    LoadOlder { chat_id: i64, before: i64 },
    /// Tell the server the chat is read up to `message_id`.
    MarkRead { chat_id: i64, message_id: i64 },
    /// Switch ghost mode on/off: updates PING/LOGIN interactivity and filters passive read/typing signals.
    SetGhost { on: bool },
    /// Ask the server for our own presence entry (`CONTACT_PRESENCE` for `user_id`).
    CheckSelfPresence { user_id: i64 },
    /// Load the account's active sessions.
    LoadSessions,
    /// Rename a contact for this account.
    RenameContact { contact_id: i64, name: String },
    /// Add a contact by phone.
    CreateContact { phone: String, name: String },
    /// Block or unblock a user.
    SetContactBlocked { contact_id: i64, blocked: bool },
    /// Rename a group or channel.
    RenameChat { chat_id: i64, title: String },
    /// Create a group with a title and no members yet.
    CreateGroup { title: String },
    /// Search messages on the server in every chat.
    SearchServer { query: String },
    /// Search messages on the server inside one chat or channel; `marker` continues
    /// an earlier page, `request` is echoed back with the answer.
    SearchInChat {
        chat_id: i64,
        query: String,
        marker: Option<i64>,
        request: u64,
        append: bool,
    },
    /// Search public chats and people on the server.
    SearchPublic { query: String },
    /// Join a chat by its public or invite link.
    JoinChat { link: String },
    /// Add an existing user to contacts.
    AddContact { contact_id: i64 },
    /// Find a user by phone number.
    FindPhone { phone: String },
    /// Open history ending at the found message, at `time`.
    JumpToMessage { chat_id: i64, time: i64 },
    /// Add a user to a group or channel.
    AddMember { chat_id: i64, user_id: i64 },
    /// Make a member an admin or remove the role.
    SetAdmin {
        chat_id: i64,
        user_id: i64,
        admin: bool,
    },
    /// Remove a user from a group or channel.
    RemoveMember { chat_id: i64, user_id: i64 },
    /// Load a page of the chat's members.
    LoadMembers { chat_id: i64 },
    /// Load the invite links of a group or channel.
    LoadInviteLinks { chat_id: i64, channel: bool },
    /// Create a new invite link.
    CreateInviteLink { chat_id: i64, channel: bool },
    /// Delete one invite link.
    DeleteInviteLink {
        chat_id: i64,
        channel: bool,
        link_id: i64,
    },
    /// End every session but this one.
    CloseOtherSessions,
    /// End this session and forget the token.
    Logout,
    /// Save the account's own first/last name and about-me text.
    SaveProfile {
        first_name: String,
        last_name: String,
        description: String,
    },
    /// We are typing in a chat.
    Typing { chat_id: i64 },
    /// Ask what a `max.ru` link points at.
    LinkInfo(String),
    /// Put this emoji on a message, replacing ours if we had another.
    React {
        chat_id: i64,
        message_id: i64,
        emoji: String,
        /// Set when reacting to a comment on a channel post.
        post_id: Option<i64>,
    },
    /// Take our reaction off a message.
    CancelReaction {
        chat_id: i64,
        message_id: i64,
        post_id: Option<i64>,
    },
    /// Open the comments of a channel post and subscribe to their pushes.
    OpenComments { chat_id: i64, post_id: i64 },
    /// Unsubscribe from a post's comment pushes.
    CloseComments { chat_id: i64, post_id: i64 },
    /// Load an older page of comments before `before` (Unix ms cursor).
    LoadOlderComments {
        chat_id: i64,
        post_id: i64,
        before: i64,
    },
    /// Post a text comment.
    SendComment {
        chat_id: i64,
        post_id: i64,
        text: String,
        elements: Vec<max_proto::schema::types::MessageElement>,
        cid: i64,
    },
    /// Fetch fresh view counters for channel posts.
    LoadPostStats { chat_id: i64, message_ids: Vec<i64> },
    /// Fetch fresh comment counters for channel posts.
    LoadCommentsInfo { chat_id: i64, post_ids: Vec<i64> },
    /// Refresh security page state (2FA details via `DETAILS_2FA` and settings snapshot).
    LoadSecuritySettings,
    /// Fetch the account's blocked user ids.
    LoadBlocked,
    /// Write one partial privacy change (`CONFIG` with `settings.user`).
    SetPrivacy {
        patch: max_core::security::PrivacyPatch,
    },
    /// Start setting a new cloud password (optionally with hint and email verification).
    Set2fa {
        password: String,
        hint: Option<String>,
        email: Option<String>,
    },
    /// Confirm the emailed code of the pending 2FA setup and commit it.
    Confirm2faEmail { code: String },
    /// Change an existing cloud password.
    Change2fa {
        old_password: String,
        new_password: String,
    },
    /// Remove the cloud password after checking it.
    Remove2fa { password: String },
    /// Who reacted to a message.
    ReactionDetails { chat_id: i64, message_id: i64 },
    /// Load a Lottie emoji.
    FetchLottie(String),
    /// Load the account's animated emoji for the picker.
    LoadAnimoji,
    /// Load the sticker sets for the picker.
    LoadStickers,
    /// Send one sticker to a chat.
    SendSticker { chat_id: i64, sticker_id: i64 },
    /// Pin or unpin a chat in the account settings.
    SetPinned { chat_id: i64, pinned: bool },
    /// Pin one message or remove its pin.
    PinMessage {
        chat_id: i64,
        message: Option<MessageRow>,
    },
    /// Clear this account's history in a chat.
    ClearHistory { chat_id: i64 },
    /// Ask the server to transcribe a voice message.
    TranscribeAudio {
        chat_id: i64,
        message_id: i64,
        audio_id: i64,
    },
    /// Mute or unmute a chat.
    SetMuted { chat_id: i64, muted: bool },
    /// Show the chat as unread.
    MarkUnread {
        chat_id: i64,
        message_id: Option<i64>,
    },
    /// Leave a group or a channel.
    LeaveChat(i64),
    /// Delete a dialog for ourselves.
    DeleteChat(i64),
}

impl UiCommand {
    /// A stable name for diagnostics; it never includes the text, phone or file path.
    pub fn kind(&self) -> &'static str {
        match self {
            UiCommand::UsePhone => "use_phone",
            UiCommand::UseQr => "use_qr",
            UiCommand::Phone(_) => "phone",
            UiCommand::Code(_) => "code",
            UiCommand::Resend => "resend",
            UiCommand::Password(_) => "password",
            UiCommand::OpenChat(_) => "open_chat",
            UiCommand::SendText { .. } => "send_text",
            UiCommand::EditText { .. } => "edit_text",
            UiCommand::Forward { .. } => "forward",
            UiCommand::Delete { .. } => "delete",
            UiCommand::FetchImage(_) => "fetch_image",
            UiCommand::DownloadFile { .. } => "download_file",
            UiCommand::SavePhoto { .. } => "save_photo",
            UiCommand::SaveVideo { .. } => "save_video",
            UiCommand::SendAttachments { .. } => "send_attachments",
            UiCommand::SendVoice { .. } => "send_voice",
            UiCommand::PlayAudio { .. } => "play_audio",
            UiCommand::LoadVideo { .. } => "load_video",
            UiCommand::CancelVideo { .. } => "cancel_video",
            UiCommand::ClearCache { .. } => "clear_cache",
            UiCommand::UpdateCacheSettings { .. } => "update_cache_settings",
            UiCommand::CacheStats => "cache_stats",
            UiCommand::EvictLottie(_) => "evict_lottie",
            UiCommand::LoadOlder { .. } => "load_older",
            UiCommand::MarkRead { .. } => "mark_read",
            UiCommand::SetGhost { .. } => "set_ghost",
            UiCommand::CheckSelfPresence { .. } => "check_self_presence",
            UiCommand::LoadSessions => "load_sessions",
            UiCommand::RenameContact { .. } => "rename_contact",
            UiCommand::CreateContact { .. } => "create_contact",
            UiCommand::SetContactBlocked { .. } => "set_contact_blocked",
            UiCommand::RenameChat { .. } => "rename_chat",
            UiCommand::CreateGroup { .. } => "create_group",
            UiCommand::SearchServer { .. } => "search_server",
            UiCommand::SearchInChat { .. } => "search_in_chat",
            UiCommand::SearchPublic { .. } => "search_public",
            UiCommand::JoinChat { .. } => "join_chat",
            UiCommand::AddContact { .. } => "add_contact",
            UiCommand::FindPhone { .. } => "find_phone",
            UiCommand::JumpToMessage { .. } => "jump_to_message",
            UiCommand::AddMember { .. } => "add_member",
            UiCommand::SetAdmin { .. } => "set_admin",
            UiCommand::RemoveMember { .. } => "remove_member",
            UiCommand::LoadMembers { .. } => "load_members",
            UiCommand::LoadInviteLinks { .. } => "load_invite_links",
            UiCommand::CreateInviteLink { .. } => "create_invite_link",
            UiCommand::DeleteInviteLink { .. } => "delete_invite_link",
            UiCommand::CloseOtherSessions => "close_other_sessions",
            UiCommand::Logout => "logout",
            UiCommand::SaveProfile { .. } => "save_profile",
            UiCommand::Typing { .. } => "typing",
            UiCommand::LinkInfo(_) => "link_info",
            UiCommand::React { .. } => "react",
            UiCommand::CancelReaction { .. } => "cancel_reaction",
            UiCommand::OpenComments { .. } => "open_comments",
            UiCommand::CloseComments { .. } => "close_comments",
            UiCommand::LoadOlderComments { .. } => "load_older_comments",
            UiCommand::SendComment { .. } => "send_comment",
            UiCommand::LoadPostStats { .. } => "load_post_stats",
            UiCommand::LoadCommentsInfo { .. } => "load_comments_info",
            UiCommand::LoadSecuritySettings => "load_security_settings",
            UiCommand::LoadBlocked => "load_blocked",
            UiCommand::SetPrivacy { .. } => "set_privacy",
            UiCommand::Set2fa { .. } => "set_2fa",
            UiCommand::Confirm2faEmail { .. } => "confirm_2fa_email",
            UiCommand::Change2fa { .. } => "change_2fa",
            UiCommand::Remove2fa { .. } => "remove_2fa",
            UiCommand::ReactionDetails { .. } => "reaction_details",
            UiCommand::FetchLottie(_) => "fetch_lottie",
            UiCommand::LoadAnimoji => "load_animoji",
            UiCommand::LoadStickers => "load_stickers",
            UiCommand::SendSticker { .. } => "send_sticker",
            UiCommand::SetPinned { .. } => "set_pinned",
            UiCommand::PinMessage { .. } => "pin_message",
            UiCommand::ClearHistory { .. } => "clear_history",
            UiCommand::TranscribeAudio { .. } => "transcribe_audio",
            UiCommand::SetMuted { .. } => "set_muted",
            UiCommand::MarkUnread { .. } => "mark_unread",
            UiCommand::LeaveChat(_) => "leave_chat",
            UiCommand::DeleteChat(_) => "delete_chat",
        }
    }
}

/// One active session of the account, for the account panel.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionRow {
    /// Client name and version.
    pub client: String,
    /// Device or OS.
    pub info: String,
    /// Where the server places it.
    pub location: String,
    /// Last activity, Unix ms.
    pub time: i64,
    /// This client.
    pub current: bool,
}

impl SessionRow {
    fn from_info(s: &max_core::account::SessionInfo) -> SessionRow {
        SessionRow {
            client: s.client.clone(),
            info: s.info.clone(),
            location: s.location.clone(),
            time: s.time,
            current: s.current.unwrap_or(false),
        }
    }
}

/// Sessions with this one first, then the most recently active.
fn session_rows(list: &[max_core::account::SessionInfo]) -> Vec<SessionRow> {
    let mut rows: Vec<SessionRow> = list.iter().map(SessionRow::from_info).collect();
    rows.sort_by_key(|r| (std::cmp::Reverse(r.current), std::cmp::Reverse(r.time)));
    rows
}

/// People of one `CHAT_MEMBERS` page, dropping entries without a contact.
fn member_rows(members: Vec<ChatMember>) -> Vec<MemberRow> {
    members
        .into_iter()
        .filter_map(|m| {
            let contact = m.contact.as_ref()?;
            Some(MemberRow {
                id: contact.id,
                name: contact_name(contact),
                avatar: contact_avatar(contact),
            })
        })
        .collect()
}

/// One invite link as the profile panel shows it.
fn invite_link_row(link: ChatLink) -> InviteLinkRow {
    InviteLinkRow {
        id: link.id,
        title: link.title.unwrap_or_default(),
        link: link.link,
        join_count: link.join_count.map(i64::from),
    }
}

/// Delivery state of a message in the history view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Delivery {
    /// On the server.
    #[default]
    Sent,
    /// Sent by us, no answer yet.
    Pending,
    /// The server refused it or the connection failed.
    Failed,
}

/// The message a reply answers, as shown above the reply's text.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Quote {
    /// Server id of the quoted message.
    pub id: i64,
    /// Its sender's name (empty for channel posts).
    pub sender: String,
    /// Its text on one line, or what is attached.
    pub text: String,
}

/// One message as the history view shows it.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct MessageRow {
    /// Server id (0 while pending).
    pub id: i64,
    /// Client id of our own messages.
    pub cid: Option<i64>,
    /// Written by us.
    pub out: bool,
    /// Sender's name.
    pub sender: String,
    /// Text, or a short description of the attachments.
    pub text: String,
    /// Unix ms.
    pub time: i64,
    /// Delivery state.
    pub delivery: Delivery,
    /// Photos, files and other attachments.
    pub attachments: Vec<Attachment>,
    /// Edited after sending.
    pub edited: bool,
    /// The message this one answers.
    pub reply: Option<Quote>,
    /// Forwarded: the original author or channel; text and attachments are the original's.
    pub forwarded: Option<String>,
    /// Formatting, mentions and links over `text`, as byte ranges.
    pub marks: Vec<rich::Mark>,
    /// Emoji reactions under the message, ours marked.
    pub reactions: Vec<ReactionCount>,
    /// Channel post view count (`stats.views` or `MSG_GET_STAT`), when known.
    #[serde(default)]
    pub views: Option<i32>,
    /// Channel post comment count (`commentsInfo.totalCount` or opcode 91), when known.
    #[serde(default)]
    pub comments_count: Option<i32>,
}

/// One emoji on a message: how many people, and whether it is ours.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReactionCount {
    /// The emoji.
    pub emoji: String,
    /// How many people put it.
    pub count: i32,
    /// It is the one we put.
    pub mine: bool,
}

/// Chips for a message's `reactionInfo`. `yours`, when set, wins over the info's own emoji
/// (a counters push does not say whether ours is still there).
pub fn reaction_counts(info: &messages::ReactionInfo, yours: Option<&str>) -> Vec<ReactionCount> {
    let mine = yours.or(info.your_reaction.as_deref()).unwrap_or("");
    info.counters
        .iter()
        .flatten()
        .filter(|c| c.count > 0 && !c.reaction.is_empty())
        .map(|c| ReactionCount {
            mine: c.reaction == mine,
            emoji: c.reaction.clone(),
            count: c.count,
        })
        .collect()
}

impl MessageRow {
    /// One line for the chat list: the text, or what is attached (no `[…]` labels).
    pub fn preview(&self) -> String {
        if !self.text.is_empty() {
            return one_line(&self.text);
        }
        attachments_preview_label(&self.attachments)
    }

    /// Attachment kind of the preview for the chat-list icon.
    pub fn preview_kind(&self) -> PreviewKind {
        self.attachments
            .first()
            .map(attachment_preview_kind)
            .unwrap_or_default()
    }

    /// Voice message length in ms for the chat-list preview (0 for other kinds).
    pub fn preview_dur(&self) -> i64 {
        self.attachments
            .first()
            .map(attachment_preview_dur)
            .unwrap_or(0)
    }

    /// Small preview image for the chat list: the first photo or video poster.
    /// Shown next to the caption too, not only for captionless media.
    pub fn preview_thumb(&self) -> Option<String> {
        preview_media_thumb(&self.attachments)
    }
}

fn attachment_preview_kind(a: &Attachment) -> PreviewKind {
    match a {
        Attachment::Photo { .. } => PreviewKind::Photo,
        Attachment::Video { .. } => PreviewKind::Video,
        Attachment::Audio { .. } => PreviewKind::Voice,
        Attachment::File { .. } => PreviewKind::File,
        Attachment::Sticker { .. } => PreviewKind::Sticker,
        Attachment::Share { .. } => PreviewKind::Link,
        Attachment::Other { .. } => PreviewKind::Other,
    }
}

fn attachment_preview_dur(a: &Attachment) -> i64 {
    match a {
        Attachment::Audio { duration, .. } => *duration,
        _ => 0,
    }
}

/// Clean text label for an attachment list in a chat preview (no square brackets).
fn attachments_preview_label(attachments: &[Attachment]) -> String {
    let media = attachments
        .iter()
        .filter(|a| matches!(a, Attachment::Photo { .. } | Attachment::Video { .. }))
        .count();
    if media > 1 {
        return "Альбом".to_string();
    }
    attachments
        .first()
        .map(|a| match a {
            Attachment::Photo { .. } => "Фото".to_string(),
            Attachment::Video { .. } => "Видео".to_string(),
            Attachment::Audio { .. } => "Голосовое сообщение".to_string(),
            Attachment::File { name, .. } => format!("Файл: {name}"),
            Attachment::Sticker { .. } => "Стикер".to_string(),
            Attachment::Share { title, host, .. } => {
                if !title.is_empty() {
                    title.clone()
                } else if !host.is_empty() {
                    host.clone()
                } else {
                    "Ссылка".to_string()
                }
            }
            Attachment::Other { kind } => attachment_label(kind).to_string(),
        })
        .unwrap_or_default()
}

/// A small thumbnail URL for the chat list: the MAX CDN takes `fn` to resize an image.
/// Demo addresses stay as they are so their parser keeps the dimensions.
fn preview_thumb_url(base: &str) -> String {
    if base.starts_with("demo://")
        || base.starts_with("demo-file://")
        || base.contains("&fn=")
        || base.contains("?fn=")
    {
        base.to_string()
    } else if base.contains('?') {
        format!("{base}&fn=sqr_48")
    } else {
        format!("{base}?fn=sqr_48")
    }
}

/// The first photo (or video poster) of a message as a low-resolution chat-list thumbnail.
fn preview_media_thumb(attachments: &[Attachment]) -> Option<String> {
    let base = attachments.iter().find_map(|a| match a {
        Attachment::Photo { url, .. } if !url.is_empty() => Some(url.as_str()),
        Attachment::Video {
            thumbnail: Some(url),
            ..
        } if !url.is_empty() => Some(url.as_str()),
        _ => None,
    })?;
    Some(preview_thumb_url(base))
}

/// Chat preview parts from raw `last_message`: clean text, optional thumbnail,
/// attachment kind and voice duration. Forwarded originals and captions keep thumbs.
fn raw_chat_preview(message: &messages::Message) -> (String, Option<String>, PreviewKind, i64) {
    let own_attachments = media::attachments(message);
    let forward = message
        .link
        .as_deref()
        .filter(|link| link.type_ == messages::LINK_FORWARD);
    let mut all_attachments = own_attachments.clone();
    if let Some(link) = forward {
        all_attachments.extend(media::attachments(&link.message));
    }
    let first = own_attachments.first().or_else(|| all_attachments.first());
    let kind = first.map(attachment_preview_kind).unwrap_or_default();
    let dur = first.map(attachment_preview_dur).unwrap_or(0);
    let own_text = message.text.as_deref().unwrap_or("").trim();
    let text = if !own_text.is_empty() {
        own_text.to_string()
    } else if let Some(link) = forward {
        link.message
            .text
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_string()
    } else {
        String::new()
    };
    let preview = if kind == PreviewKind::Text || !text.is_empty() {
        one_line(&text)
    } else {
        attachments_preview_label(&all_attachments)
    };
    (preview, preview_media_thumb(&all_attachments), kind, dur)
}

/// One person in the contacts section.
#[derive(Debug, Clone, PartialEq)]
pub struct ContactRow {
    /// User id.
    pub id: i64,
    /// Display name.
    pub name: String,
    /// Our dialog with them, if one is in the chat list.
    pub chat_id: Option<i64>,
    /// Profile photo address.
    pub avatar: Option<String>,
    /// Whether the account has blocked this user.
    pub blocked: bool,
}

/// A person in a group or channel member list.
#[derive(Debug, Clone, PartialEq)]
pub struct MemberRow {
    /// User id.
    pub id: i64,
    /// Display name.
    pub name: String,
    /// Profile photo address.
    pub avatar: Option<String>,
}

/// One invite link of a group or channel.
#[derive(Debug, Clone, PartialEq)]
pub struct InviteLinkRow {
    /// Link id, for deleting it.
    pub id: i64,
    /// Link title (empty when the server sent none).
    pub title: String,
    /// The `max.ru/...` address.
    pub link: String,
    /// How many people joined through it, when known.
    pub join_count: Option<i64>,
}

/// One server search hit: the chat it belongs to and the message row.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchHitRow {
    /// The chat the message belongs to.
    pub chat_id: i64,
    /// The chat's title, when the server sent the chat.
    pub chat_title: String,
    /// The message itself.
    pub message: MessageRow,
}

/// One public search hit: a chat to join or a person to add.
#[derive(Debug, Clone, PartialEq)]
pub struct PublicHitRow {
    /// Chat or person name.
    pub title: String,
    /// A short hint under the name.
    pub subtitle: String,
    /// Invite or public link of a chat.
    pub link: Option<String>,
    /// User id of a person.
    pub contact_id: Option<i64>,
    /// Profile photo of a person.
    pub avatar: Option<String>,
}

/// A dialog's title and photo, learned after the chat list was shown.
#[derive(Debug, Clone, PartialEq)]
pub struct ChatTitle {
    /// The dialog.
    pub chat_id: i64,
    /// The other person's name.
    pub title: String,
    /// Their profile photo address.
    pub avatar: Option<String>,
}

/// What kind of chat a row is (`Chat.type`: `DIALOG`, `CHAT`, `CHANNEL` in `core.dll`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ChatKind {
    /// A dialog with one person.
    #[default]
    Dialog,
    /// Saved messages: a dialog with ourselves.
    Saved,
    /// A group chat.
    Group,
    /// A channel.
    Channel,
}

/// "1 234 567": thousands split by a narrow no-break space, as Russian text writes them.
pub fn group_digits(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push('\u{202F}');
        }
        out.push(c);
    }
    if n < 0 { format!("-{out}") } else { out }
}

/// The Russian noun form for `n`: `one` (1, 21), `few` (2–4, 22–24) or `many` (the rest,
/// 11–14).
pub fn plural<'a>(n: i64, one: &'a str, few: &'a str, many: &'a str) -> &'a str {
    let n = n.unsigned_abs();
    match (n % 10, n % 100) {
        (_, 11..=14) => many,
        (1, _) => one,
        (2..=4, _) => few,
        _ => many,
    }
}

impl ChatRow {
    /// The line under the chat title: subscribers of a channel, members of a group.
    pub fn members_line(&self) -> Option<String> {
        let n = self.members?;
        Some(match self.kind {
            ChatKind::Channel => format!(
                "{} {}",
                group_digits(n),
                plural(n, "подписчик", "подписчика", "подписчиков")
            ),
            ChatKind::Group => format!(
                "{} {}",
                group_digits(n),
                plural(n, "участник", "участника", "участников")
            ),
            ChatKind::Dialog | ChatKind::Saved => return None,
        })
    }
}

/// What kind of attachment the chat-list preview represents (drives icon and label).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum PreviewKind {
    /// Plain text or empty preview (no icon).
    #[default]
    Text,
    /// Photo or album of photos.
    Photo,
    /// Video clip.
    Video,
    /// Voice message or audio clip.
    Voice,
    /// Document or file.
    File,
    /// Sticker.
    Sticker,
    /// Link card.
    Link,
    /// Another attachment kind (poll, contact, location…).
    Other,
}

/// One row of the chat list.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ChatRow {
    /// Chat id.
    pub id: i64,
    /// Title, or the other person's name for a dialog.
    pub title: String,
    /// Text of the last message (or attachment label without `[…]` wrappers).
    pub preview: String,
    /// Kind of the preview attachment, for the chat-list icon.
    #[serde(default)]
    pub preview_kind: PreviewKind,
    /// Voice message length in ms (0 when not a voice message).
    #[serde(default)]
    pub preview_dur: i64,
    /// Unread messages.
    pub unread: i32,
    /// Time of the last event, Unix ms.
    pub time: i64,
    /// The latest read mark of the other participants, Unix ms: our messages up to it are read.
    pub peer_mark: i64,
    /// Chat icon, or the other person's photo for a dialog.
    pub avatar: Option<String>,
    /// Dialog, saved messages, group or channel.
    pub kind: ChatKind,
    /// Members of a group, subscribers of a channel (`participantsCount`), when known.
    pub members: Option<i64>,
    /// A dialog with a bot account (the peer's user options carry `BOT`).
    pub is_bot: bool,
    /// The chat's description (empty if none).
    pub description: String,
    /// The chat's public link (empty if none).
    pub link: String,
    /// Low-resolution thumbnail for the chat list when the last message is a photo or
    /// video without a caption; shown instead of the `[Фото]` placeholder.
    pub preview_thumb: Option<String>,
    /// Author of the last message in a group chat: their name, or "Вы" for our own.
    /// Empty for dialogs, channels and unknown authors.
    pub preview_sender: String,
    /// `favIndex` from the account config. `0` is not pinned; a larger value sorts first.
    pub pin_index: i64,
    /// Notifications for this chat are off.
    pub muted: bool,
    /// Whether the composer is offered: channel subscribers cannot post.
    pub can_write: bool,
    /// Channel comments are enabled (`options` has no `COMMENTS_DISABLED`).
    #[serde(default)]
    pub comments_enabled: bool,
}

/// Put `row` where the list keeps pinned chats above the rest, each group newest-pin or
/// newest-message first.
pub fn place_row(chats: &mut Vec<ChatRow>, row: ChatRow) {
    let at = chats
        .iter()
        .position(|c| (c.pin_index, c.time) < (row.pin_index, row.time))
        .unwrap_or(chats.len());
    chats.insert(at, row);
}

/// Sort the whole list the way [`place_row`] inserts one chat.
pub fn order_chats(chats: &mut [ChatRow]) {
    chats.sort_by_key(|row| std::cmp::Reverse((row.pin_index, row.time)));
}

/// Handles to a running backend.
pub struct Backend {
    /// Keeps the tokio runtime alive for as long as the app runs.
    pub(crate) _runtime: Runtime,
    /// Events for the UI.
    pub events: UnboundedReceiver<UiEvent>,
    /// Commands from the UI.
    pub commands: UnboundedSender<UiCommand>,
}

impl Backend {
    /// Start the backend; `demo` uses made-up data and no network, `walk` steps through every
    /// demo screen on a timer. `initial_ui` (ghost mode, cache quotas) applies before the
    /// first connection or cache open.
    pub fn start(
        demo: bool,
        walk: bool,
        initial_ui: crate::settings::UiSettings,
    ) -> std::io::Result<Backend> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("maxly-gpui-core")
            .enable_all()
            .build()?;
        let (ui_tx, events) = unbounded_channel();
        let (commands, cmd_rx) = unbounded_channel();
        if demo {
            runtime.spawn(demo_flow(ui_tx, cmd_rx, walk, initial_ui));
        } else {
            let ghost = Arc::new(AtomicBool::new(initial_ui.ghost));
            runtime.spawn(async move {
                if let Err(e) = real_flow(ui_tx.clone(), cmd_rx, ghost, initial_ui).await {
                    tracing::error!(
                        target: "app",
                        error = %crate::logging::redact(&e),
                        "client flow failed"
                    );
                    let _ = ui_tx.send(UiEvent::Error(e));
                }
            });
        }
        Ok(Backend {
            _runtime: runtime,
            events,
            commands,
        })
    }
}

/// Whether ghost mode drops this command at the backend boundary. Only passive
/// read/typing signals are blocked: explicit user actions (sending a message,
/// reacting, marking a chat manually unread, logging out) still reach the server.
fn ghost_blocks_command(cmd: &UiCommand, ghost: bool) -> bool {
    ghost && matches!(cmd, UiCommand::MarkRead { .. } | UiCommand::Typing { .. })
}

struct Pending2faEmail {
    track_id: String,
    password: String,
    hint: Option<String>,
    email: String,
}

fn settings_hash_now(slot: &Mutex<String>) -> String {
    slot.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

fn remember_hash(slot: &Mutex<String>, hash: Option<String>) {
    if let Some(hash) = hash.filter(|h| !h.is_empty()) {
        *slot.lock().unwrap_or_else(PoisonError::into_inner) = hash;
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Server error for a new device logging into an account with an active session and no
/// 2FA password (seen live on `AUTH` CHECK_CODE).
const NO_2FA: &str = "error.profile.active.session.no2fa";

/// A readable message for a failed step: the server's own text when it sent one.
fn message(e: &CoreError) -> String {
    if let CoreError::Transport(TransportError::Server { payload, .. }) = e
        && let Some(map) = payload.as_map()
    {
        let error = map
            .iter()
            .find(|(k, _)| k.as_str() == Some("error"))
            .and_then(|(_, v)| v.as_str());
        if error == Some(NO_2FA) {
            return "Вход по коду закрыт: у аккаунта есть активный сеанс, а облачный пароль (2FA)                     не задан. Задайте пароль в приложении MAX на телефоне или войдите по QR-коду."
                .into();
        }
        for key in ["localizedMessage", "message", "error"] {
            if let Some(text) = map
                .iter()
                .find(|(k, _)| k.as_str() == Some(key))
                .and_then(|(_, v)| v.as_str())
            {
                return text.to_string();
            }
        }
    }
    e.to_string()
}

// ---- demo --------------------------------------------------------------------------------------

async fn demo_flow(
    ui: UnboundedSender<UiEvent>,
    mut commands: UnboundedReceiver<UiCommand>,
    walk: bool,
    initial_ui: crate::settings::UiSettings,
) {
    let _ = ui.send(UiEvent::Status("Подключение…".into()));
    tokio::time::sleep(Duration::from_millis(400)).await;
    let _ = ui.send(UiEvent::Qr(
        "https://max.ru/:auth/demo-only-not-a-real-login".into(),
    ));
    if walk {
        // Step through every screen on a timer, for screenshots without input.
        let steps = [
            UiEvent::AskPhone { error: None },
            UiEvent::AskCode {
                phone: "+79001234567".into(),
                length: 6,
                resend_after: 60,
                error: Some("Неверный код".into()),
            },
            UiEvent::NeedPassword {
                email: Some("i***@example.com".into()),
                error: None,
            },
        ];
        for step in steps {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            let _ = ui.send(step);
        }
        tokio::time::sleep(Duration::from_millis(1500)).await;
    }
    let mut phone = String::new();
    let mut demo_profile = OwnProfile {
        id: 1,
        first_name: "Демо".into(),
        last_name: "режим".into(),
        phone: "+7 900 000-00-00".into(),
        avatar: Some("demo://avatar/0".into()),
        description: "Демо-профиль maxly-gpui".into(),
    };
    while !walk && let Some(cmd) = commands.recv().await {
        match cmd {
            UiCommand::UsePhone => {
                let _ = ui.send(UiEvent::AskPhone { error: None });
            }
            UiCommand::UseQr => {
                let _ = ui.send(UiEvent::Qr(
                    "https://max.ru/:auth/demo-only-not-a-real-login".into(),
                ));
            }
            UiCommand::Phone(p) => {
                phone = p;
                let _ = ui.send(UiEvent::AskCode {
                    phone: phone.clone(),
                    length: 6,
                    resend_after: 60,
                    error: None,
                });
            }
            UiCommand::Resend => {
                let _ = ui.send(UiEvent::AskCode {
                    phone: phone.clone(),
                    length: 6,
                    resend_after: 60,
                    error: None,
                });
            }
            UiCommand::Code(code) if code == "000000" => {
                let _ = ui.send(UiEvent::AskCode {
                    phone: phone.clone(),
                    length: 6,
                    resend_after: 60,
                    error: Some("Неверный код (демо: подойдёт любой, кроме 000000)".into()),
                });
            }
            UiCommand::Code(_) | UiCommand::Password(_) => break,
            UiCommand::OpenChat(_) | UiCommand::SendText { .. } => {}
            UiCommand::LoadSecuritySettings
            | UiCommand::LoadBlocked
            | UiCommand::SetPrivacy { .. }
            | UiCommand::Set2fa { .. }
            | UiCommand::Confirm2faEmail { .. }
            | UiCommand::Change2fa { .. }
            | UiCommand::Remove2fa { .. }
            | UiCommand::OpenComments { .. }
            | UiCommand::CloseComments { .. }
            | UiCommand::LoadOlderComments { .. }
            | UiCommand::SendComment { .. }
            | UiCommand::LoadPostStats { .. }
            | UiCommand::LoadCommentsInfo { .. } => {}
            UiCommand::EditText { .. } | UiCommand::Delete { .. } => {}
            UiCommand::Forward { .. } => {}
            UiCommand::RenameContact { .. } => {}
            UiCommand::CreateContact { .. } => {}
            UiCommand::SetContactBlocked { .. } => {}
            UiCommand::RenameChat { .. } => {}
            UiCommand::CreateGroup { .. } => {}
            UiCommand::SearchServer { .. } => {}
            UiCommand::SearchInChat { .. } => {}
            UiCommand::SearchPublic { .. } => {}
            UiCommand::JoinChat { .. } => {}
            UiCommand::AddContact { .. } => {}
            UiCommand::FindPhone { .. } => {}
            UiCommand::JumpToMessage { .. } => {}
            UiCommand::AddMember { .. } => {}
            UiCommand::SetAdmin { .. } => {}
            UiCommand::RemoveMember { .. } => {}
            UiCommand::LoadMembers { .. } => {}
            UiCommand::LoadInviteLinks { .. } => {}
            UiCommand::CreateInviteLink { .. } => {}
            UiCommand::DeleteInviteLink { .. } => {}
            UiCommand::LoadOlder { .. } | UiCommand::MarkRead { .. } => {}
            UiCommand::LoadSessions | UiCommand::CloseOtherSessions | UiCommand::Logout => {}
            UiCommand::SaveProfile {
                first_name,
                last_name,
                description,
            } => {
                demo_profile.first_name = first_name;
                demo_profile.last_name = last_name;
                demo_profile.description = description;
                let _ = ui.send(UiEvent::ProfileSaved(demo_profile.clone()));
            }
            UiCommand::Typing { .. } => {}
            UiCommand::LoadVideo {
                chat_id,
                message_id,
                ..
            } => {
                let path = std::env::temp_dir().join(format!(
                    "maxly-video-demo-{}-{message_id}-{}.mp4",
                    std::process::id(),
                    VIDEO_REQUEST.fetch_add(1, Ordering::Relaxed)
                ));
                let _ = ui.send(match std::fs::write(&path, DEMO_VIDEO) {
                    Ok(()) => UiEvent::VideoReady {
                        chat_id,
                        message_id,
                        path,
                    },
                    Err(e) => UiEvent::VideoFailed {
                        chat_id,
                        message_id,
                        error: format!("Демо-видео не записалось: {e}"),
                    },
                });
            }
            UiCommand::FetchImage(_)
            | UiCommand::DownloadFile { .. }
            | UiCommand::SavePhoto { .. }
            | UiCommand::SaveVideo { .. }
            | UiCommand::SendAttachments { .. }
            | UiCommand::SendVoice { .. }
            | UiCommand::PlayAudio { .. }
            | UiCommand::CancelVideo { .. }
            | UiCommand::ClearCache { .. }
            | UiCommand::UpdateCacheSettings { .. }
            | UiCommand::CacheStats
            | UiCommand::EvictLottie(_)
            | UiCommand::LinkInfo(_)
            | UiCommand::React { .. }
            | UiCommand::CancelReaction { .. }
            | UiCommand::ReactionDetails { .. }
            | UiCommand::FetchLottie(_)
            | UiCommand::LoadAnimoji
            | UiCommand::LoadStickers
            | UiCommand::SendSticker { .. }
            | UiCommand::SetPinned { .. }
            | UiCommand::PinMessage { .. }
            | UiCommand::ClearHistory { .. }
            | UiCommand::TranscribeAudio { .. }
            | UiCommand::SetMuted { .. }
            | UiCommand::MarkUnread { .. }
            | UiCommand::LeaveChat(_)
            | UiCommand::DeleteChat(_)
            | UiCommand::SetGhost { .. }
            | UiCommand::CheckSelfPresence { .. } => {}
        }
    }
    let demo_dir = std::env::temp_dir().join(format!("maxly-demo-cache-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&demo_dir);
    let demo_cache = DiskCache::open(demo_dir.clone(), initial_ui.cache_limits()).ok();
    let mut demo_limits = initial_ui.cache_limits();
    let mut demo_history_cleared = false;
    // Seed small placeholder blobs so the settings bars show non-zero usage in demo screenshots.
    for (kind, count, size) in [
        (CacheKind::Image, 24, 96 * 1024usize),
        (CacheKind::Emoji, 18, 24 * 1024usize),
        (CacheKind::Audio, 12, 48 * 1024usize),
        (CacheKind::Video, 2, 2 * 1024 * 1024usize),
    ] {
        let blob = vec![0u8; size];
        for i in 0..count {
            if let Some(demo_cache) = &demo_cache {
                let _ = demo_cache.put(kind, &format!("seed-{kind:?}-{i}"), &blob);
            }
        }
    }
    let _demo_cache_guard = DemoCacheGuard(demo_dir);

    let t = now_ms();
    let chats = [
        ("Анна Смирнова", "До завтра! 👋", 2, 5),
        ("Команда проекта", "Голосовое сообщение", 0, 40),
        ("Избранное", "Схема места встречи", 0, 300),
        (
            "Новости района",
            "Плановое отключение воды в четверг",
            12,
            900,
        ),
        ("Пётр", "Видео", 0, 3000),
    ];
    let mut chats: Vec<ChatRow> = chats
        .iter()
        .enumerate()
        .map(|(i, (title, preview, unread, minutes_ago))| ChatRow {
            id: i as i64 + 1,
            title: (*title).into(),
            preview: (*preview).into(),
            unread: *unread,
            time: t - minutes_ago * 60_000,
            peer_mark: t - 3 * 60_000,
            // Drawn locally: the first two chats show a photo, the rest initials.
            avatar: (i < 2).then(|| format!("demo://avatar/{i}")),
            kind: match i {
                1 => ChatKind::Group,
                2 => ChatKind::Saved,
                3 => ChatKind::Channel,
                _ => ChatKind::Dialog,
            },
            members: match i {
                1 => Some(5),
                3 => Some(12_345),
                _ => None,
            },
            is_bot: false,
            description: match i {
                1 => "Сборки, задачи и созвоны по проекту".into(),
                3 => "Новости, объявления и отключения в нашем районе".into(),
                _ => String::new(),
            },
            link: if i == 3 {
                "https://max.ru/demo_rayon".into()
            } else {
                String::new()
            },
            preview_kind: match i {
                1 => PreviewKind::Voice,
                2 => PreviewKind::Photo,
                4 => PreviewKind::Video,
                _ => PreviewKind::Text,
            },
            preview_dur: match i {
                1 => 12_000,
                4 => 15_000,
                _ => 0,
            },
            preview_thumb: match i {
                2 => Some("demo://photo/640x420".to_string()),
                4 => Some("demo://photo/640x360".to_string()),
                _ => None,
            },
            preview_sender: if i == 1 {
                "Иван".to_string()
            } else {
                String::new()
            },
            // The team chat is pinned; the channel is muted.
            pin_index: if i == 1 { t } else { 0 },
            muted: i == 3,
            // The demo account owns its channel, so the composer stays available.
            can_write: true,
            comments_enabled: i == 3,
        })
        .collect();
    order_chats(&mut chats);
    let _ = ui.send(UiEvent::OwnProfile(demo_profile.clone()));
    let _ = ui.send(UiEvent::LoggedIn {
        me: "Демо-режим".into(),
        chats,
    });
    let contacts = [
        ("Анна Смирнова", Some(1)),
        ("Иван Петров", None),
        ("Мария Ковалёва", None),
        ("Пётр", Some(5)),
    ];
    let _ = ui.send(UiEvent::Contacts(
        contacts
            .iter()
            .enumerate()
            .map(|(i, (name, chat_id))| ContactRow {
                id: 100 + i as i64,
                name: (*name).into(),
                chat_id: *chat_id,
                avatar: (i == 0).then(|| "demo://avatar/0".to_string()),
                blocked: false,
            })
            .collect(),
    ));
    let mut demo_user_settings = max_proto::schema::types::UserSettings {
        search_by_phone: Some(max_core::security::ACCESS_ALL.to_string()),
        incoming_call: Some(max_core::security::ACCESS_ALL.to_string()),
        chats_invite: Some(max_core::security::ACCESS_ALL.to_string()),
        phone_number_privacy: Some(max_core::security::ACCESS_CONTACTS.to_string()),
        hidden: Some(false),
        content_level_access: Some(false),
        safe_mode: Some(false),
        family_protection: Some("OFF".to_string()),
        ..Default::default()
    };
    let _ = ui.send(UiEvent::UserSettings(demo_user_settings.clone()));
    let mut demo_2fa = (false, None::<String>, None::<String>);
    let mut demo_pending_email: Option<(String, Option<String>, String)> = None;
    let mut demo_blocked: Vec<i64> = vec![101];
    let mut demo_pin_overrides: std::collections::HashMap<i64, Option<MessageRow>> =
        std::collections::HashMap::new();
    let _ = ui.send(UiEvent::BlockedContacts(demo_blocked.clone()));
    if walk {
        tokio::time::sleep(Duration::from_millis(800)).await;
        let _ = ui.send(UiEvent::History {
            chat_id: 1,
            messages: demo_history(1, t),
            has_more: true,
        });
        tokio::time::sleep(Duration::from_millis(800)).await;
        let cid = now_ms();
        let _ = ui.send(UiEvent::MessageAdded {
            chat_id: 1,
            message: demo_row(
                cid,
                true,
                "Отлично, тогда в 10 у входа",
                now_ms(),
                Delivery::Pending,
            ),
        });
    }
    // Serve the chat screen: history, sending, images and files.
    let mut demo_histories: std::collections::HashMap<i64, Vec<MessageRow>> =
        [(1, demo_history(1, t))].into_iter().collect();
    let mut demo_comments: std::collections::HashMap<(i64, i64), Vec<MessageRow>> =
        std::collections::HashMap::new();
    while let Some(cmd) = commands.recv().await {
        match cmd {
            UiCommand::CheckSelfPresence { .. } => {
                tokio::time::sleep(Duration::from_millis(250)).await;
                let snap = SelfPresenceSnapshot {
                    checked_at_ms: now_ms(),
                    from_login_sync: false,
                    found: true,
                    on: None,
                    status: Some(1),
                    seen: Some(now_ms() - 45_000),
                    error: None,
                };
                let _ = ui.send(UiEvent::SelfPresence(snap));
            }
            UiCommand::OpenChat(chat_id) => {
                tokio::time::sleep(Duration::from_millis(200)).await;
                let messages = demo_histories
                    .entry(chat_id)
                    .or_insert_with(|| demo_history(chat_id, t))
                    .clone();
                let default_pin = match chat_id {
                    4 => messages.iter().find(|m| m.id == 420).cloned(),
                    1 => Some(demo_pinned_archive_row(t)),
                    _ => None,
                };
                let pinned = demo_pin_overrides
                    .get(&chat_id)
                    .cloned()
                    .unwrap_or(default_pin);
                let _ = ui.send(UiEvent::History {
                    chat_id,
                    messages,
                    has_more: true,
                });
                let _ = ui.send(UiEvent::Pinned {
                    chat_id,
                    message: pinned,
                });
            }
            UiCommand::PinMessage { chat_id, message } => {
                demo_pin_overrides.insert(chat_id, message.clone());
                let _ = ui.send(UiEvent::Pinned { chat_id, message });
            }
            UiCommand::JumpToMessage { chat_id, time } => {
                let list = demo_histories
                    .entry(chat_id)
                    .or_insert_with(|| demo_history(chat_id, t));
                // Archive pinned post is part of server history, only absent from page 1.
                if chat_id == 1 && !list.iter().any(|m| m.id == 77_000) {
                    list.push(demo_pinned_archive_row(t));
                    list.sort_by_key(|m| (m.time, m.id));
                }
                let at = list.partition_point(|m| m.time < time);
                let start = at.saturating_sub(15);
                let end = (at + 10).min(list.len());
                let window: Vec<MessageRow> = list[start..end].to_vec();
                let _ = ui.send(UiEvent::Jumped {
                    chat_id,
                    messages: window,
                });
            }
            UiCommand::LoadSecuritySettings => {
                let _ = ui.send(UiEvent::UserSettings(demo_user_settings.clone()));
                let _ = ui.send(UiEvent::TwoFactorStatus {
                    enabled: demo_2fa.0,
                    hint: demo_2fa.1.clone(),
                    email: demo_2fa.2.clone(),
                });
            }
            UiCommand::LoadBlocked => {
                let _ = ui.send(UiEvent::BlockedContacts(demo_blocked.clone()));
            }
            UiCommand::SetPrivacy { patch } => {
                tokio::time::sleep(Duration::from_millis(120)).await;
                patch.apply_to(&mut demo_user_settings);
                let _ = ui.send(UiEvent::UserSettings(demo_user_settings.clone()));
            }
            UiCommand::SetContactBlocked {
                contact_id,
                blocked,
            } => {
                if blocked {
                    if !demo_blocked.contains(&contact_id) {
                        demo_blocked.push(contact_id);
                    }
                } else {
                    demo_blocked.retain(|id| *id != contact_id);
                }
                let _ = ui.send(UiEvent::ContactBlocked {
                    contact_id,
                    blocked,
                });
                let _ = ui.send(UiEvent::BlockedContacts(demo_blocked.clone()));
            }
            UiCommand::Set2fa {
                password,
                hint,
                email,
            } => {
                tokio::time::sleep(Duration::from_millis(250)).await;
                let clean_hint = hint.filter(|s| !s.trim().is_empty());
                let clean_email = email
                    .map(|e| e.trim().to_string())
                    .filter(|e| !e.is_empty());
                if password.is_empty() {
                    let _ = ui.send(UiEvent::TwoFactorFailed {
                        error: "Пароль не может быть пустым".into(),
                    });
                } else if let Some(mail) = clean_email {
                    demo_pending_email = Some((password, clean_hint, mail));
                    let _ = ui.send(UiEvent::TwoFactorEmailCode { code_length: 6 });
                } else {
                    demo_2fa = (true, clean_hint, None);
                    let _ = ui.send(UiEvent::TwoFactorDone {
                        enabled: true,
                        hint: demo_2fa.1.clone(),
                        email: None,
                    });
                }
            }
            UiCommand::Confirm2faEmail { code } => {
                tokio::time::sleep(Duration::from_millis(200)).await;
                if code.trim().len() >= 4 {
                    if let Some((_, hint, email)) = demo_pending_email.take() {
                        demo_2fa = (true, hint.clone(), Some(email.clone()));
                        let _ = ui.send(UiEvent::TwoFactorDone {
                            enabled: true,
                            hint,
                            email: Some(email),
                        });
                    } else {
                        let _ = ui.send(UiEvent::TwoFactorFailed {
                            error: "Сессия подтверждения истекла — начните заново".into(),
                        });
                    }
                } else {
                    let _ = ui.send(UiEvent::TwoFactorFailed {
                        error: "Неверный код из письма (в демо подойдут 4 знака и больше)".into(),
                    });
                }
            }
            UiCommand::Change2fa {
                old_password,
                new_password,
            } => {
                tokio::time::sleep(Duration::from_millis(250)).await;
                if old_password == "0000" {
                    let _ = ui.send(UiEvent::TwoFactorFailed {
                        error: "Неверный текущий пароль".into(),
                    });
                } else if new_password.is_empty() {
                    let _ = ui.send(UiEvent::TwoFactorFailed {
                        error: "Новый пароль пустой".into(),
                    });
                } else {
                    demo_2fa.0 = true;
                    let _ = ui.send(UiEvent::TwoFactorDone {
                        enabled: true,
                        hint: demo_2fa.1.clone(),
                        email: demo_2fa.2.clone(),
                    });
                }
            }
            UiCommand::Remove2fa { password } => {
                tokio::time::sleep(Duration::from_millis(250)).await;
                if password == "0000" || password.is_empty() {
                    let _ = ui.send(UiEvent::TwoFactorFailed {
                        error: "Неверный пароль".into(),
                    });
                } else {
                    demo_2fa = (false, None, None);
                    let _ = ui.send(UiEvent::TwoFactorDone {
                        enabled: false,
                        hint: None,
                        email: None,
                    });
                }
            }

            UiCommand::MarkRead {
                chat_id,
                message_id,
            } => {
                // Demo server: remaining unread incoming messages after this one.
                let remaining = demo_histories
                    .get(&chat_id)
                    .and_then(|msgs| {
                        msgs.iter()
                            .position(|m| m.id == message_id)
                            .map(|pos| (msgs, pos))
                    })
                    .map(|(msgs, pos)| msgs[pos + 1..].iter().filter(|m| !m.out).count() as i32)
                    .unwrap_or(0);
                let _ = ui.send(UiEvent::UnreadUpdated {
                    chat_id,
                    unread: remaining,
                });
            }
            UiCommand::OpenComments { chat_id, post_id } => {
                tokio::time::sleep(Duration::from_millis(200)).await;
                let list = demo_comments
                    .entry((chat_id, post_id))
                    .or_insert_with(|| demo_comments_seed(chat_id, post_id, now_ms()))
                    .clone();
                let _ = ui.send(UiEvent::CommentsLoaded {
                    chat_id,
                    post_id,
                    messages: list,
                    has_more: false,
                });
            }
            UiCommand::LoadOlderComments {
                chat_id, post_id, ..
            } => {
                let _ = ui.send(UiEvent::OlderComments {
                    chat_id,
                    post_id,
                    messages: Vec::new(),
                    has_more: false,
                });
            }
            UiCommand::SendComment {
                chat_id,
                post_id,
                text,
                cid,
                ..
            } => {
                tokio::time::sleep(Duration::from_millis(250)).await;
                let mut row = demo_row(
                    cid.wrapping_add(5_000_000_000),
                    true,
                    &text,
                    now_ms(),
                    Delivery::Sent,
                );
                row.cid = Some(cid);
                row.sender = "Вы".into();
                demo_comments
                    .entry((chat_id, post_id))
                    .or_default()
                    .push(row.clone());
                let count = if let Some(post) = demo_histories
                    .get_mut(&chat_id)
                    .and_then(|h| h.iter_mut().find(|m| m.id == post_id))
                {
                    let next = post.comments_count.unwrap_or(0).saturating_add(1);
                    post.comments_count = Some(next);
                    next
                } else {
                    1
                };
                let _ = ui.send(UiEvent::CommentSent {
                    chat_id,
                    post_id,
                    cid,
                    message: row,
                });
                let _ = ui.send(UiEvent::CommentsInfo {
                    chat_id,
                    updates: vec![(post_id, count)],
                });
            }
            UiCommand::LoadPostStats {
                chat_id,
                message_ids,
            } => {
                let views: Vec<(i64, i32)> = message_ids
                    .into_iter()
                    .map(|id| {
                        let v = demo_histories
                            .get(&chat_id)
                            .and_then(|h| h.iter().find(|m| m.id == id))
                            .and_then(|m| m.views)
                            .unwrap_or(12_200);
                        (id, v)
                    })
                    .collect();
                let _ = ui.send(UiEvent::PostStats { chat_id, views });
            }
            UiCommand::LoadCommentsInfo { chat_id, post_ids } => {
                let updates: Vec<(i64, i32)> = post_ids
                    .into_iter()
                    .map(|id| {
                        let c = demo_histories
                            .get(&chat_id)
                            .and_then(|h| h.iter().find(|m| m.id == id))
                            .and_then(|m| m.comments_count)
                            .unwrap_or(0);
                        (id, c)
                    })
                    .collect();
                if !updates.is_empty() {
                    let _ = ui.send(UiEvent::CommentsInfo { chat_id, updates });
                }
            }
            UiCommand::LoadOlder { chat_id, before } => {
                tokio::time::sleep(Duration::from_millis(300)).await;
                let (messages, has_more) = demo_older(chat_id, before, t);
                let _ = ui.send(UiEvent::Older {
                    chat_id,
                    messages,
                    has_more,
                });
            }
            UiCommand::SearchInChat {
                chat_id,
                query,
                request,
                append,
                ..
            } => {
                tokio::time::sleep(Duration::from_millis(120)).await;
                let needle = query.trim().to_lowercase();
                let hits: Vec<SearchHitRow> = if needle.is_empty() {
                    Vec::new()
                } else {
                    demo_history(chat_id, t)
                        .into_iter()
                        .rev()
                        .filter(|m| {
                            let hay = if m.text.trim().is_empty() {
                                m.preview()
                            } else {
                                m.text.clone()
                            };
                            hay.to_lowercase().contains(&needle)
                        })
                        .map(|message| SearchHitRow {
                            chat_id,
                            chat_title: String::new(),
                            message,
                        })
                        .collect()
                };
                let total = i32::try_from(hits.len()).ok();
                let _ = ui.send(UiEvent::ChatSearch {
                    chat_id,
                    query,
                    request,
                    append,
                    hits,
                    marker: None,
                    total,
                    error: None,
                });
            }
            UiCommand::Forward { .. } => {}
            UiCommand::RenameContact { .. } => {}
            UiCommand::CreateContact { .. } => {}
            UiCommand::RenameChat { .. } => {}
            UiCommand::CreateGroup { .. } => {}
            UiCommand::SearchServer { .. } => {}
            UiCommand::SearchPublic { .. } => {}
            UiCommand::JoinChat { .. } => {}
            UiCommand::AddContact { .. } => {}
            UiCommand::FindPhone { .. } => {}
            UiCommand::AddMember { .. } => {}
            UiCommand::SetAdmin { .. } => {}
            UiCommand::RemoveMember { .. } => {}
            UiCommand::LoadMembers { .. } => {}
            UiCommand::LoadInviteLinks { .. } => {}
            UiCommand::CreateInviteLink { .. } => {}
            UiCommand::DeleteInviteLink { .. } => {}
            UiCommand::EditText {
                chat_id,
                message_id,
                text,
                ..
            } => {
                tokio::time::sleep(Duration::from_millis(200)).await;
                let messages = demo_histories
                    .entry(chat_id)
                    .or_insert_with(|| demo_history(chat_id, t));
                if let Some(row) = messages.iter_mut().find(|m| m.id == message_id) {
                    row.text = text.clone();
                    row.marks = rich::autolinks(&text, &[]);
                    row.edited = true;
                    let row = row.clone();
                    let _ = ui.send(UiEvent::MessageEdited {
                        chat_id,
                        message: row,
                        attachments_omitted: false,
                    });
                } else {
                    let mut row = demo_row(message_id, true, &text, now_ms(), Delivery::Sent);
                    row.cid = None;
                    row.edited = true;
                    row.time = 0;
                    let _ = ui.send(UiEvent::MessageEdited {
                        chat_id,
                        message: row,
                        attachments_omitted: false,
                    });
                }
            }
            UiCommand::Delete { chat_id, ids, .. } => {
                tokio::time::sleep(Duration::from_millis(200)).await;
                let _ = ui.send(UiEvent::MessagesDeleted { chat_id, ids });
            }
            UiCommand::SendText {
                chat_id,
                text,
                cid,
                elements,
                ..
            } => {
                let ui = ui.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    let mut row = demo_row(cid, true, &text, now_ms(), Delivery::Sent);
                    row.id = cid;
                    row.cid = Some(cid);
                    if !elements.is_empty() {
                        row.marks = rich::autolinks(&text, &element_marks(&text, &elements));
                    }
                    let _ = ui.send(UiEvent::MessageAdded {
                        chat_id,
                        message: row,
                    });
                    tokio::time::sleep(Duration::from_millis(600)).await;
                    let _ = ui.send(UiEvent::PeerRead {
                        chat_id,
                        mark: now_ms(),
                    });
                    let _ = ui.send(UiEvent::Typing {
                        chat_id,
                        who: String::new(),
                    });
                    tokio::time::sleep(Duration::from_millis(2500)).await;
                    let reply = demo_row(cid + 1, false, "👍", now_ms(), Delivery::Sent);
                    let _ = ui.send(UiEvent::MessageAdded {
                        chat_id,
                        message: reply,
                    });
                });
            }
            UiCommand::FetchImage(url) => {
                let bytes = if url == "demo://photo" {
                    Some(demo_photo_svg())
                } else if let Some((w, h)) = url
                    .strip_prefix("demo://photo/")
                    .and_then(|s| s.split_once('x'))
                    .and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)))
                {
                    Some(demo_photo_sized(w, h))
                } else if let Some(n) = url.strip_prefix("demo://avatar/") {
                    Some(demo_avatar_svg(n))
                } else {
                    // A photo the user picked or pasted in the demo: read it locally, nothing leaves.
                    tokio::fs::read(
                        crate::attachments::local_image_path(&url)
                            .map(PathBuf::from)
                            .unwrap_or_else(|| {
                                PathBuf::from(url.trim_start_matches("demo-file://"))
                            }),
                    )
                    .await
                    .ok()
                    .map(bytes::Bytes::from)
                };
                let _ = ui.send(match bytes {
                    Some(bytes) => UiEvent::Image { url, bytes },
                    None => UiEvent::ImageFailed { url },
                });
            }
            UiCommand::LinkInfo(link) => {
                let slug = link.rsplit('/').next().unwrap_or("demo");
                let hash = slug
                    .bytes()
                    .fold(0usize, |acc, b| acc.wrapping_add(usize::from(b)));
                let title = match slug {
                    "demo_rayon" => "Новости района".to_string(),
                    "demo_scheme" => "Схема работ коммунальных служб".to_string(),
                    _ => format!("Канал {slug}"),
                };
                let _ = ui.send(UiEvent::LinkCard {
                    url: link.clone(),
                    card: Some(Attachment::Share {
                        url: link,
                        title,
                        description: "12 участников".into(),
                        host: "max.ru".into(),
                        image: Some(format!("demo://avatar/{}", hash % 5)),
                        sensitive: false,
                    }),
                });
            }
            UiCommand::React { .. } | UiCommand::CancelReaction { .. } => {}
            UiCommand::ReactionDetails { message_id, .. } => {
                let _ = ui.send(UiEvent::ReactionPeople {
                    message_id,
                    people: vec![
                        ("Анна Смирнова".into(), "👍".into()),
                        ("Вы".into(), "👍".into()),
                    ],
                });
            }
            UiCommand::FetchLottie(url) => {
                let bytes = demo_lottie_bytes(&url);
                let _ = ui.send(match bytes {
                    Some(bytes) => UiEvent::Lottie { url, bytes },
                    None => UiEvent::LottieFailed { url },
                });
            }
            UiCommand::LoadAnimoji => {
                let _ = ui.send(UiEvent::AnimojiCatalog(demo_animoji()));
            }
            UiCommand::LoadStickers => {
                let _ = ui.send(UiEvent::StickerFailed("В демо-режиме стикеров нет.".into()));
            }
            UiCommand::SendSticker { .. } => {}
            UiCommand::TranscribeAudio {
                chat_id,
                message_id,
                ..
            } => {
                let ui = ui.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(1200)).await;
                    let _ = ui.send(UiEvent::Transcription {
                        chat_id,
                        message_id,
                        text: Some(
                            "Привет! Проверка расшифровки: встречаемся завтра в десять у главного входа, ничего дополнительно брать с собой не нужно."
                                .into(),
                        ),
                        status: 1,
                    });
                });
            }
            UiCommand::SetPinned { chat_id, pinned } => {
                let _ = ui.send(UiEvent::ChatPref {
                    chat_id,
                    pin_index: Some(if pinned { now_ms() } else { 0 }),
                    muted: None,
                });
            }
            UiCommand::SetMuted { chat_id, muted } => {
                let _ = ui.send(UiEvent::ChatPref {
                    chat_id,
                    pin_index: None,
                    muted: Some(muted),
                });
            }
            UiCommand::MarkUnread { chat_id, .. } => {
                let _ = ui.send(UiEvent::MarkedUnread { chat_id, unread: 1 });
            }
            UiCommand::LeaveChat(chat_id) | UiCommand::DeleteChat(chat_id) => {
                let _ = ui.send(UiEvent::ChatRemoved(chat_id));
            }
            UiCommand::DownloadFile { name, .. } => {
                let body = format!("Демо-файл: {name}\n").into_bytes();
                let _ = ui.send(match save_download(&name, &body) {
                    Ok(path) => UiEvent::Notice(format!("Сохранено: {}", path.display())),
                    Err(e) => UiEvent::Notice(format!("Не удалось сохранить {name}: {e}")),
                });
            }
            UiCommand::SavePhoto { url, stem } => {
                let bytes = if let Some(path) = crate::attachments::local_image_path(&url) {
                    tokio::fs::read(path).await.ok()
                } else if let Some(rel) = url.strip_prefix("demo-file://") {
                    tokio::fs::read(rel).await.ok()
                } else if url.starts_with("demo://") {
                    Some(demo_photo_svg().to_vec())
                } else {
                    None
                };
                let _ = ui.send(match bytes {
                    Some(bytes) => {
                        let ext = crate::attachments::photo_ext_for_bytes(&bytes, &url);
                        let name = format!("{stem}.{ext}");
                        match save_download(&name, &bytes) {
                            Ok(path) => UiEvent::Notice(format!("Сохранено: {}", path.display())),
                            Err(e) => UiEvent::Notice(format!("Не удалось сохранить фото: {e}")),
                        }
                    }
                    None => UiEvent::Notice("Не удалось скачать фото".into()),
                });
            }
            UiCommand::SaveVideo {
                video_id,
                local_path,
                ..
            } => {
                let from_disk = match local_path {
                    Some(src) => tokio::fs::read(src).await.ok(),
                    None => None,
                };
                let bytes = from_disk.unwrap_or_else(|| DEMO_VIDEO.to_vec());
                let name = format!("video_{video_id}.mp4");
                let _ = ui.send(match save_download(&name, &bytes) {
                    Ok(path) => UiEvent::Notice(format!("Сохранено: {}", path.display())),
                    Err(e) => UiEvent::Notice(format!("Не удалось сохранить видео: {e}")),
                });
            }
            UiCommand::SendAttachments {
                chat_id,
                files,
                text,
                cid,
                ..
            } => {
                let mut attachments = Vec::new();
                for spec in &files {
                    let name = spec
                        .path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default();
                    let size = tokio::fs::metadata(&spec.path)
                        .await
                        .map(|m| m.len())
                        .unwrap_or(0);
                    let header = crate::attachments::read_header(&spec.path, 256);
                    attachments.push(if crate::attachments::looks_like_photo(&name, &header) {
                        // Like the real server: the confirmed message points at a CDN-style
                        // URL, not the sender's local preview file (which is later removed).
                        Attachment::Photo {
                            photo_id: Some(4242),
                            url: "demo://photo/640x420".into(),
                            width: 640,
                            height: 420,
                        }
                    } else {
                        Attachment::File {
                            file_id: cid,
                            name,
                            size: i64::try_from(size).unwrap_or(0),
                        }
                    });
                }
                tokio::time::sleep(Duration::from_millis(400)).await;
                // Server message id differs from client id, as on the live server.
                let mut row = demo_row(
                    cid.wrapping_add(1_000_000_000),
                    true,
                    &text,
                    now_ms(),
                    Delivery::Sent,
                );
                row.cid = Some(cid);
                row.attachments = attachments;
                let _ = ui.send(UiEvent::MessageAdded {
                    chat_id,
                    message: row,
                });
                let temp: Vec<PathBuf> = files
                    .iter()
                    .filter(|f| f.temp)
                    .map(|f| f.path.clone())
                    .collect();
                if !temp.is_empty() {
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_secs(3)).await;
                        for path in temp {
                            let _ = tokio::fs::remove_file(path).await;
                        }
                    });
                }
            }
            UiCommand::LoadSessions => {
                tokio::time::sleep(Duration::from_millis(200)).await;
                let _ = ui.send(UiEvent::Sessions(demo_sessions(now_ms(), false)));
            }
            UiCommand::CloseOtherSessions => {
                tokio::time::sleep(Duration::from_millis(300)).await;
                let _ = ui.send(UiEvent::Sessions(demo_sessions(now_ms(), true)));
                let _ = ui.send(UiEvent::Notice("Другие сеансы завершены".into()));
            }
            UiCommand::CacheStats => {
                let _ = ui.send(UiEvent::CacheStats(demo_stats(
                    demo_cache.as_ref(),
                    demo_limits,
                    demo_history_cleared,
                )));
            }
            UiCommand::UpdateCacheSettings { limits, history } => {
                demo_limits = limits;
                if let Some(c) = &demo_cache {
                    c.set_limits(limits);
                }
                if !history {
                    demo_history_cleared = true;
                }
                let _ = ui.send(UiEvent::CacheStats(demo_stats(
                    demo_cache.as_ref(),
                    demo_limits,
                    demo_history_cleared,
                )));
            }
            UiCommand::ClearCache { scope } => {
                let cleared_label = match scope {
                    CacheScope::Images => {
                        if let Some(c) = &demo_cache {
                            c.clear(CacheKind::Image);
                        }
                        "Кэш фото и стикеров очищен (демо)"
                    }
                    CacheScope::Emoji => {
                        if let Some(c) = &demo_cache {
                            c.clear(CacheKind::Emoji);
                        }
                        "Кэш анимированных смайлов очищен (демо)"
                    }
                    CacheScope::Videos => {
                        if let Some(c) = &demo_cache {
                            c.clear(CacheKind::Video);
                        }
                        "Кэш видео очищен (демо)"
                    }
                    CacheScope::Audio => {
                        if let Some(c) = &demo_cache {
                            c.clear(CacheKind::Audio);
                        }
                        "Кэш голосовых сообщений очищен (демо)"
                    }
                    CacheScope::History => {
                        demo_history_cleared = true;
                        "Кэш сообщений и списка чатов очищен (демо)"
                    }
                    CacheScope::All => {
                        if let Some(c) = &demo_cache {
                            c.clear_all();
                        }
                        demo_history_cleared = true;
                        "Весь кэш очищен (демо)"
                    }
                };
                let _ = ui.send(UiEvent::CacheStats(demo_stats(
                    demo_cache.as_ref(),
                    demo_limits,
                    demo_history_cleared,
                )));
                let _ = ui.send(UiEvent::Notice(cleared_label.into()));
            }
            UiCommand::Logout => {
                let _ = ui.send(UiEvent::LoggedOut);
                let _ = ui.send(UiEvent::Qr(
                    "https://max.ru/:auth/demo-only-not-a-real-login".into(),
                ));
            }
            _ => {}
        }
    }
}

struct DemoCacheGuard(PathBuf);

impl Drop for DemoCacheGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn demo_stats(cache: Option<&DiskCache>, limits: CacheLimits, history_cleared: bool) -> CacheStats {
    let bucket = |kind: CacheKind, quota: u64| crate::cache::BucketStat {
        bytes: cache.map_or(0, |c| c.total(kind)),
        files: cache.map_or(0, |c| c.count(kind)),
        quota,
    };
    CacheStats {
        images: bucket(CacheKind::Image, limits.image),
        emoji: bucket(CacheKind::Emoji, limits.emoji),
        videos: bucket(CacheKind::Video, limits.video),
        audio: bucket(CacheKind::Audio, limits.audio),
        history_chats: if history_cleared { 0 } else { 5 },
        db_bytes: if history_cleared { 0 } else { 2_400_000 },
    }
}

/// Made-up sessions: this one, and two others unless they were closed.
fn demo_sessions(now: i64, only_current: bool) -> Vec<SessionRow> {
    let row = |client: &str, info: &str, location: &str, ago: i64, current: bool| SessionRow {
        client: client.into(),
        info: info.into(),
        location: location.into(),
        time: now - ago,
        current,
    };
    let mut rows = vec![row("MAX Desktop 26.41", "Windows", "Россия", 0, true)];
    if !only_current {
        rows.push(row(
            "MAX Android 25.20",
            "Pixel 7",
            "Россия",
            3_600_000,
            false,
        ));
        rows.push(row(
            "MAX Web",
            "Firefox",
            "Казахстан",
            5 * 86_400_000,
            false,
        ));
    }
    rows
}

fn demo_animoji() -> Vec<max_core::assets::AnimojiFace> {
    [
        ("👋", "demo://lottie/pulse"),
        ("🔥", "demo://lottie/ember"),
        ("😂", "demo://lottie/leaf"),
        ("❤️", "demo://lottie/berry"),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, (emoji, lottie_url))| max_core::assets::AnimojiFace {
        id: i64::try_from(i).unwrap_or(0) + 1,
        set_id: Some(1),
        emoji: emoji.to_string(),
        lottie_url: lottie_url.to_string(),
    })
    .collect()
}

/// Distinct colored and differently paced pulse clips so the demo shows real
/// per-clip timing and channel order, not four copies of one blue dot.
fn demo_lottie_bytes(url: &str) -> Option<bytes::Bytes> {
    let (fill, fr) = match url {
        "demo://lottie/pulse" => return Some(bytes::Bytes::from(max_lottie::PULSE)),
        "demo://lottie/ember" => ("[0.95,0.3,0.15,1]", 24),
        "demo://lottie/leaf" => ("[0.2,0.8,0.35,1]", 30),
        "demo://lottie/berry" => ("[0.8,0.2,0.55,1]", 60),
        _ => return None,
    };
    let json = max_lottie::PULSE
        .replace("[0.12,0.45,0.95,1]", fill)
        .replace("\"fr\":30", &format!("\"fr\":{fr}"));
    Some(bytes::Bytes::from(json.into_bytes()))
}

fn demo_row(id: i64, out: bool, text: &str, time: i64, delivery: Delivery) -> MessageRow {
    MessageRow {
        id,
        cid: out.then_some(id),
        out,
        sender: if out {
            "Вы".into()
        } else {
            "Анна Смирнова".into()
        },
        text: text.into(),
        time,
        delivery,
        // Addresses in demo texts are links, as in real messages.
        marks: rich::autolinks(text, &[]),
        ..MessageRow::default()
    }
}

/// A made-up profile photo for the demo: a head and shoulders on a coloured square.
fn demo_avatar_svg(n: &str) -> bytes::Bytes {
    let (top, bottom) = if n == "0" {
        ("#f6a5c0", "#c2185b")
    } else {
        ("#9fd3ff", "#1565c0")
    };
    bytes::Bytes::from(format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="160" height="160" viewBox="0 0 160 160">
<defs><linearGradient id="g" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="{top}"/><stop offset="1" stop-color="{bottom}"/></linearGradient></defs>
<rect width="160" height="160" fill="url(#g)"/>
<circle cx="80" cy="64" r="30" fill="#ffffff" fill-opacity="0.9"/>
<path d="M24 160 C30 112 130 112 136 160 Z" fill="#ffffff" fill-opacity="0.9"/>
</svg>"##
    ))
}

/// A made-up landscape of any size for demo albums: sky, sun and hills scaled to `w`×`h`.
fn demo_photo_sized(w: u32, h: u32) -> bytes::Bytes {
    let (wf, hf) = (f64::from(w), f64::from(h));
    let sun = (wf.min(hf) * 0.08).max(8.);
    let hill = |y: f64| hf * y;
    bytes::Bytes::from(format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}" viewBox="0 0 {w} {h}">
<defs><linearGradient id="g" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="#7cb7ff"/><stop offset="1" stop-color="#d9ecff"/></linearGradient></defs>
<rect width="{w}" height="{h}" fill="url(#g)"/>
<circle cx="{sx}" cy="{sy}" r="{sun}" fill="#ffd54f"/>
<path d="M0 {a} L{b} {c} L{d} {e} L{f} {g} L{w} {i} L{w} {h} L0 {h} Z" fill="#4e8a5a"/>
<path d="M0 {j} L{k} {l} L{m} {n} L{w} {o} L{w} {h} L0 {h} Z" fill="#2f6b3d"/>
</svg>"##,
        sx = wf * 0.8,
        sy = hf * 0.2,
        a = hill(0.78),
        b = wf * 0.25,
        c = hill(0.5),
        d = wf * 0.45,
        e = hill(0.7),
        f = wf * 0.62,
        g = hill(0.42),
        i = hill(0.8),
        j = hill(0.86),
        k = wf * 0.3,
        l = hill(0.67),
        m = wf * 0.7,
        n = hill(0.83),
        o = hill(0.62),
    ))
}

/// A made-up photo for the demo: an SVG drawn in memory, no network.
fn demo_photo_svg() -> bytes::Bytes {
    bytes::Bytes::from_static(
        br##"<svg xmlns="http://www.w3.org/2000/svg" width="640" height="420" viewBox="0 0 640 420">
<defs><linearGradient id="g" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="#7cb7ff"/><stop offset="1" stop-color="#d9ecff"/></linearGradient></defs>
<rect width="640" height="420" fill="url(#g)"/>
<circle cx="520" cy="90" r="46" fill="#ffd54f"/>
<path d="M0 330 L150 210 L260 300 L380 170 L640 340 L640 420 L0 420 Z" fill="#4e8a5a"/>
<path d="M0 360 L200 280 L330 350 L470 260 L640 370 L640 420 L0 420 Z" fill="#2f6b3d"/>
</svg>"##,
    )
}

/// Older made-up messages: two more pages, then the start of the chat.
fn demo_older(chat_id: i64, before: i64, now: i64) -> (Vec<MessageRow>, bool) {
    let page = ((now - before) / (24 * 3_600_000)).clamp(0, 2);
    let base = before - 24 * 3_600_000;
    let lines = [
        (false, "Как съездили?"),
        (true, "Отлично, фото пришлю позже"),
        (false, "Жду!"),
        (true, "Кстати, на выходных свободна?"),
    ];
    let rows = lines
        .iter()
        .enumerate()
        .map(|(i, (out, text))| {
            let mut row = demo_row(
                chat_id * 1000 - page * 10 - i as i64,
                *out,
                text,
                base + i as i64 * 600_000,
                Delivery::Sent,
            );
            row.cid = None;
            row
        })
        .collect();
    (rows, page < 1)
}

/// A short made-up conversation ending a few minutes before `now`.
fn demo_history(chat_id: i64, now: i64) -> Vec<MessageRow> {
    let lines: &[(bool, &str, i64)] = &[
        (false, "Привет! Завтра всё в силе?", 95),
        (true, "Привет, да. Во сколько удобно?", 90),
        (false, "Давай с утра, часов в 10", 60),
        (true, "Договорились: https://max.ru/join/demo", 58),
        (
            false,
            "Вот место, где встретимся: https://example.com/place",
            20,
        ),
        (false, "Электрички в субботу: 9:12, 9:47, 10:20", 12),
        (false, "До завтра! 👋", 5),
    ];
    let mut rows: Vec<MessageRow> = lines
        .iter()
        .enumerate()
        .map(|(i, (out, text, minutes_ago))| {
            let mut row = demo_row(
                chat_id * 100 + i as i64,
                *out,
                text,
                now - minutes_ago * 60_000,
                Delivery::Sent,
            );
            row.cid = None;
            if i == 2 {
                row.reply = Some(Quote {
                    id: chat_id * 100 + 1,
                    sender: "Вы".into(),
                    text: "Привет, да. Во сколько удобно?".into(),
                });
            }
            if i == 1 {
                row.reactions = vec![
                    ReactionCount {
                        emoji: "👍".into(),
                        count: 2,
                        mine: true,
                    },
                    ReactionCount {
                        emoji: "❤️".into(),
                        count: 1,
                        mine: false,
                    },
                ];
            }
            if i == 6 {
                let start = row.text.find('👋').unwrap_or(row.text.len());
                let end = (start + '👋'.len_utf8()).min(row.text.len());
                if end > start {
                    row.marks.push(rich::Mark {
                        range: start..end,
                        kind: rich::MarkKind::Animoji {
                            url: "demo://lottie/pulse".into(),
                        },
                    });
                }
            }
            if i == 5 {
                row.forwarded = Some("Пригородные поезда".into());
                // "Электрички в субботу: 9:12, 9:47, 10:20": a hidden link and bold times.
                let el = |kind, from, length, url| rich::Element {
                    kind,
                    from,
                    length,
                    url,
                };
                row.marks = rich::from_elements(
                    &row.text,
                    [
                        el("LINK", 0, 10, Some("https://example.org/rasp")),
                        el("STRONG", 22, 17, None),
                        el("EMPHASIZED", 11, 9, None),
                    ],
                );
            }
            if i == 0 {
                // "Привет! Завтра всё в силе?": code and strikethrough.
                row.marks = rich::from_elements(
                    &row.text,
                    [
                        rich::Element {
                            kind: "MONOSPACED",
                            from: 8,
                            length: 6,
                            url: None,
                        },
                        rich::Element {
                            kind: "STRIKETHROUGH",
                            from: 15,
                            length: 10,
                            url: None,
                        },
                    ],
                );
            }
            let photo = |w: i32, h: i32| Attachment::Photo {
                photo_id: Some(i64::from(w) * 1000 + i64::from(h)),
                url: format!("demo://photo/{w}x{h}"),
                width: w,
                height: h,
            };
            if i == 4 {
                // The address in the text, as a card the server would attach (`SHARE`).
                row.attachments.push(Attachment::Share {
                    url: "https://example.com/place".into(),
                    title: "Место встречи".into(),
                    description: "Схема прохода от метро до входа".into(),
                    host: "example.com".into(),
                    image: Some("demo://photo/640x360".into()),
                    sensitive: false,
                });
                // An album: wide, tall and square photos and a video.
                row.attachments.extend([
                    photo(640, 420),
                    photo(420, 640),
                    photo(600, 600),
                    Attachment::Video {
                        video_id: 1,
                        token: None,
                        thumbnail: Some("demo://photo/1280x720".into()),
                        width: 1280,
                        height: 720,
                        duration: 42_000,
                    },
                ]);
            }
            if i == 1 {
                row.attachments = vec![photo(420, 640), photo(640, 420), photo(640, 420)];
            }
            if i == 3 {
                row.attachments = vec![Attachment::File {
                    file_id: 1,
                    name: "Маршрут.pdf".into(),
                    size: 245_760,
                }];
            }
            row
        })
        .chain([
            {
                let mut m = demo_row(
                    chat_id * 100 + 8,
                    true,
                    "Документацию обновил, можно смотреть",
                    now - 4 * 60_000,
                    Delivery::Sent,
                );
                m.cid = None;
                m
            },
            {
                let mut m = demo_row(
                    chat_id * 100 + 9,
                    true,
                    "Проверь, пожалуйста, перед созвоном",
                    now - 2 * 60_000,
                    Delivery::Sent,
                );
                m.cid = None;
                m
            },
        ])
        .chain(std::iter::once({
            let mut voice = demo_row(chat_id * 100 + 7, false, "", now - 90_000, Delivery::Sent);
            voice.cid = None;
            voice.attachments = vec![Attachment::Audio {
                audio_id: 7_001,
                token: None,
                duration: 12_000,
                url: None,
            }];
            voice
        }))
        .collect();
    if chat_id == 1 {
        // An outgoing photo with a caption so caption editing is one click away.
        let mut own_photo = demo_row(
            chat_id * 100 + 30,
            true,
            "Фото с места встречи — подпись",
            now - 20_000,
            Delivery::Sent,
        );
        own_photo.cid = None;
        own_photo.attachments = vec![Attachment::Photo {
            photo_id: Some(4242),
            url: "demo://photo/640x420".into(),
            width: 640,
            height: 420,
        }];
        rows.push(own_photo);
    }
    if chat_id == 4 {
        // News posts with several links: repeated `max.ru` addresses collapse into
        // one preview card, and a post that already has a `SHARE` card keeps just it.
        let mut multi = demo_row(
            chat_id * 100 + 20,
            false,
            "Подробности отключения: https://max.ru/demo_rayon, схема работ https://max.ru/demo_scheme, повтор https://max.ru/demo_rayon",
            now - 60_000,
            Delivery::Sent,
        );
        multi.cid = None;
        let mut with_share = demo_row(
            chat_id * 100 + 21,
            false,
            "Карта отключений на сайте: https://example.com/water и канал https://max.ru/demo_water",
            now - 30_000,
            Delivery::Sent,
        );
        with_share.cid = None;
        with_share.attachments.push(Attachment::Share {
            url: "https://example.com/water".into(),
            title: "Водоканал — отключения".into(),
            description: "Официальная карта отключений по районам".into(),
            host: "example.com".into(),
            image: Some("demo://photo/640x360".into()),
            sensitive: false,
        });
        multi.views = Some(22_600);
        multi.comments_count = Some(23);
        multi.sender.clear();
        with_share.views = Some(12_800);
        with_share.comments_count = Some(12);
        with_share.sender.clear();
        rows.push(multi);
        rows.push(with_share);

        // A photo post in the reference layout: media, caption, reaction pills,
        // views + time on one line and the comments footer below.
        let mut weather = demo_row(
            chat_id * 100 + 40,
            false,
            "Снегопады придут на смену морозам. Потепление сохранится в регионе на все выходные.",
            now - 15_000,
            Delivery::Sent,
        );
        weather.cid = None;
        weather.sender.clear();
        weather.attachments = vec![Attachment::Photo {
            photo_id: Some(4244),
            url: "demo://photo/640x420".into(),
            width: 640,
            height: 360,
        }];
        weather.reactions = [
            ("👍", 86),
            ("🎄", 36),
            ("😭", 17),
            ("🎅", 4),
            ("❤️", 3),
            ("🤣", 1),
        ]
        .into_iter()
        .map(|(emoji, count)| ReactionCount {
            emoji: emoji.to_string(),
            count,
            mine: false,
        })
        .collect();
        weather.views = Some(12_200);
        weather.comments_count = Some(5);
        rows.push(weather);
    }
    rows
}

/// Demo pinned post stored deeper in history than the first loaded page.
fn demo_pinned_archive_row(now: i64) -> MessageRow {
    let mut row = demo_row(
        77_000,
        false,
        "Важный архивный закреп: встреча по району перенесена на субботу, 12:00",
        now - 900_000,
        Delivery::Sent,
    );
    row.cid = None;
    row.sender.clear();
    row.views = Some(4_320);
    row
}

/// Demo comments under a channel post.
fn demo_comments_seed(chat_id: i64, post_id: i64, now: i64) -> Vec<MessageRow> {
    let samples: [(&str, &str); 5] = [
        (
            "Мария",
            "Ура, наконец-то отпустит! А то неделю не могли отогреться.",
        ),
        (
            "Игорь",
            "Вчера машину из сугроба полчаса откапывал, а сегодня уже слякоть.",
        ),
        (
            "Светлана",
            "Снежно — это лучше, чем этот страшный ледяной ветер.",
        ),
        (
            "Пётр",
            "В Новосибирске от метели пару дорог не чистили до обеда, интересно, как сейчас.",
        ),
        ("Анна", "Спасибо за новость! Будем ждать снег."),
    ];
    samples
        .into_iter()
        .enumerate()
        .map(|(i, (who, text))| {
            let mut row = demo_row(
                post_id * 1_000 + i as i64 + 1,
                false,
                text,
                now - (40 - i as i64 * 6) * 60_000,
                Delivery::Sent,
            );
            row.cid = None;
            row.sender = who.to_string();
            row.reactions = vec![ReactionCount {
                emoji: "👍".into(),
                count: (i % 3 + 1) as i32,
                mine: false,
            }];
            let _ = chat_id;
            row
        })
        .collect()
}

// ---- real ----------------------------------------------------------------------------------

/// Credential target for this client. While the data folder is still under the previous
/// name, keep that target. After the folder moves, copy the default profile's key and token.
fn open_secrets(profiles: &std::path::Path) -> Arc<dyn SecretStore> {
    let legacy = profiles
        .parent()
        .and_then(|dir| dir.file_name())
        .and_then(|name| name.to_str())
        == Some("maxrs");
    if legacy {
        return Arc::new(OsSecrets::new("maxrs"));
    }
    let current = OsSecrets::new("maxly-gpui");
    let previous = OsSecrets::new("maxrs");
    for name in ["default:db-key", "default:auth-token"] {
        if matches!(current.get(name), Ok(Some(_))) {
            continue;
        }
        if let Ok(Some(bytes)) = previous.get(name) {
            let _ = current.set(name, &bytes);
        }
    }
    Arc::new(current)
}

async fn real_flow(
    ui: UnboundedSender<UiEvent>,
    mut commands: UnboundedReceiver<UiCommand>,
    ghost: Arc<AtomicBool>,
    initial_ui: crate::settings::UiSettings,
) -> Result<(), String> {
    let root = default_profiles_dir().ok_or("no local data folder")?;
    let secrets = open_secrets(&root);
    let mut config = CoreConfig::default();
    config.transport.trace = crate::trace::transport_trace();
    // Each pass is one logged-in run; logout starts the next pass at the login screens.
    loop {
        config.transport.interactive = !ghost.load(Ordering::Relaxed);
        let profile =
            Profile::open(&root, "default", secrets.clone()).map_err(|e| e.to_string())?;
        if !run_logged_in(
            profile,
            &config,
            &ui,
            &mut commands,
            ghost.clone(),
            initial_ui,
        )
        .await?
        {
            return Ok(());
        }
    }
}

/// Log in if needed, then serve the UI until it closes (`false`) or the user logs out (`true`).
async fn run_logged_in(
    mut profile: Profile,
    config: &CoreConfig,
    ui: &UnboundedSender<UiEvent>,
    commands: &mut UnboundedReceiver<UiCommand>,
    ghost: Arc<AtomicBool>,
    initial_ui: crate::settings::UiSettings,
) -> Result<bool, String> {
    let env = Environment::detect();
    let config = config.clone();
    let mut cache_limits = initial_ui.cache_limits();

    let cache = match LocalCache::open(&profile, cache_limits, initial_ui.cache_messages) {
        Ok(cache) => Some(cache),
        Err(e) => {
            tracing::warn!(target: "cache", error = %e, "local cache is off");
            None
        }
    };
    let had_token = profile.auth_token().map_err(|e| e.to_string())?.is_some();
    let ui = UiSink::new(ui.clone(), cache.clone());
    if !had_token {
        // A fresh login starts with an empty cache: wipe leftovers of a previous account
        // BEFORE login can emit and cache any new snapshots (and even if an earlier logout's
        // background wipe did not finish before exit).
        match &cache {
            Some(cache) => cache.clear_now(),
            None => LocalCache::clear_profile(&profile),
        }
        let _ = ui.send(UiEvent::Status("Подключение…".into()));
        let session = Session::connect(&config, &mut profile, &env)
            .await
            .map_err(|e| e.to_string())?;
        let token = login(&session, &ui, commands, &env.system_language).await?;
        profile.set_auth_token(&token).map_err(|e| e.to_string())?;
        session.transport().close();
    } else if let Some((me, chats)) = cache.as_ref().and_then(|cache| cache.cached_chats()) {
        // Show the last known chat list at once; the network answer replaces it when it arrives.
        tracing::debug!(target: "cache", chats = chats.len(), "chats restored from cache");
        let _ = ui.tx.send(UiEvent::LoggedIn { me, chats });
    }

    let videos = Arc::new(VideoDownloads::default());
    let audio_inflight: Arc<Mutex<BTreeSet<(i64, i64, i64)>>> =
        Arc::new(Mutex::new(BTreeSet::new()));
    let (handle, mut events) = Supervisor::spawn(
        config.clone(),
        Arc::new(TlsConnector::new(config)),
        profile,
        env,
    );
    let names = Arc::new(RwLock::new(Names::default()));
    let http =
        Http::new(&CoreConfig::default().version.http_user_agent()).map_err(|e| e.to_string())?;
    let waiters: Arc<std::sync::Mutex<FileWaiters>> = Arc::default();
    // Bound concurrent Lottie downloads: a catalog open queues up to a hundred
    // files and must not open a hundred sockets at once.
    let lottie_downloads = Arc::new(tokio::sync::Semaphore::new(4));
    let settings_hash = Arc::new(Mutex::new(String::new()));
    let user_settings_slot =
        Arc::new(Mutex::new(max_proto::schema::types::UserSettings::default()));
    let pending_2fa_email: Arc<Mutex<Option<Pending2faEmail>>> = Arc::new(Mutex::new(None));
    loop {
        tokio::select! {
            event = events.recv() => {
                let Some(event) = event else { break };
                tracing::debug!(target: "net", "core event");
                let msg = match event {
                    CoreEvent::Connected => UiEvent::Status("Вход…".into()),
                    CoreEvent::LoggedIn(login) => {
                        tracing::info!(target: "net", chats = login.chats.len(), "logged in");
                        *settings_hash
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner) = login.config.hash.clone();
                        let initial_user_settings = login.config.user.clone().unwrap_or_default();
                        *user_settings_slot
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner) = initial_user_settings.clone();
                        let _ = ui.send(UiEvent::UserSettings(initial_user_settings));
                        let enabled_2fa = login
                            .profile
                            .profile_options
                            .as_ref()
                            .is_some_and(|o| o.contains(&max_core::security::PROFILE_OPT_2FA));
                        let _ = ui.send(UiEvent::TwoFactorStatus {
                            enabled: enabled_2fa,
                            hint: None,
                            email: None,
                        });
                        *names.write().unwrap_or_else(PoisonError::into_inner) = Names::from_login(&login);
                        let _ = ui.send(UiEvent::OwnProfile(own_profile_from_contact(
                            &login.profile.contact,
                        )));
                        let me_id = login.profile.contact.id;
                        if let Some(map) = login.presence.as_ref().filter(|m| m.contains_key(&me_id)) {
                            let _ = ui.send(UiEvent::SelfPresence(
                                SelfPresenceSnapshot::from_map(map, me_id, true),
                            ));
                        }
                        let (me, chats) = rows_from_login(&login);
                        let peers = dialog_peers(&login);
                        let all_peers = all_dialog_peers(&login);
                        let preview_senders = group_preview_senders(&login);
                        let (folders_handle, folders_ui) = (handle.clone(), ui.clone());
                        let (blocked_handle, blocked_ui) = (handle.clone(), ui.clone());
                        let (handle, names, ui) = (handle.clone(), names.clone(), ui.clone());
                        tokio::spawn(async move {
                            if let Ok(t) = handle.transport() {
                                resolve_names(
                                    &t,
                                    &names,
                                    all_peers
                                        .iter()
                                        .map(|p| p.1)
                                        .chain(preview_senders.iter().map(|p| p.1)),
                                )
                                .await;
                                let (titles, contacts, bots, senders) = {
                                    let names = names.read().unwrap_or_else(PoisonError::into_inner);
                                    (
                                        names.titles(&peers),
                                        names.contact_rows(&peers),
                                        names.bot_flags(&all_peers),
                                        names.preview_senders(&preview_senders),
                                    )
                                };
                                if !titles.is_empty() {
                                    let _ = ui.send(UiEvent::ChatTitles(titles));
                                }
                                if !bots.is_empty() {
                                    let _ = ui.send(UiEvent::ChatBots(bots));
                                }
                                if !senders.is_empty() {
                                    let _ = ui.send(UiEvent::ChatSenders(senders));
                                }
                                let _ = ui.send(UiEvent::Contacts(contacts));
                            }
                        });
                        tokio::spawn(async move {
                            if let Ok(t) = folders_handle.transport()
                                && let Ok(folders) = max_core::folders::list(&t).await
                            {
                                let _ = folders_ui.send(UiEvent::Folders(folders));
                            }
                        });
                        tokio::spawn(async move {
                            if let Ok(t) = blocked_handle.transport()
                                && let Ok(ids) = max_core::contacts::blocked(&t).await
                            {
                                let _ = blocked_ui.send(UiEvent::BlockedContacts(ids));
                            }
                        });
                        UiEvent::LoggedIn { me, chats }
                    }
                    CoreEvent::AuthRequired => UiEvent::Error("Нужно войти заново.".into()),
                    CoreEvent::Push(push) if media::attach_ready(&push).is_some() => {
                        if let Some((file_id, error)) = media::attach_ready(&push)
                            && let Some(tx) = waiters.lock().unwrap_or_else(PoisonError::into_inner).remove(&file_id)
                        {
                            let _ = tx.send(error);
                        }
                        continue;
                    }
                    CoreEvent::Push(push) => {
                        if push.header.opcode() == Some(max_proto::Opcode::ConfigChange) {
                            let decoded: Result<max_proto::schema::packets::events::config_change_data::Payload, _> = push.decode();
                            if let Ok(payload) = decoded {
                                if !payload.config.hash.is_empty() {
                                    *settings_hash.lock().unwrap_or_else(PoisonError::into_inner) = payload.config.hash;
                                }
                                if let Some(u) = payload.config.user {
                                    *user_settings_slot.lock().unwrap_or_else(PoisonError::into_inner) = u.clone();
                                    let _ = ui.send(UiEvent::UserSettings(u));
                                }
                            }
                            continue;
                        }
                        let Some(event) = max_core::events::decode(&push) else { continue };
                        let names = names.read().unwrap_or_else(PoisonError::into_inner);
                        match names.ui_event(event) {
                            Some(msg) => msg,
                            None => continue,
                        }
                    }
                    CoreEvent::Disconnected(reason) => {
                        UiEvent::Status(format!("Нет связи, переподключение… ({reason})"))
                    }
                };
                let _ = ui.send(msg);
            }
            cmd = commands.recv() => {
                let Some(cmd) = cmd else { break };
                if let UiCommand::SetGhost { on } = cmd {
                    // Shared with Supervisor and the live PING loop: applies at once.
                    ghost.store(on, Ordering::Relaxed);
                    handle.set_interactive(!on);
                    tracing::info!(target: "net", ghost = on, "ghost mode changed");
                    continue;
                }
                if ghost_blocks_command(&cmd, ghost.load(Ordering::Relaxed)) {
                    // Passive read/typing signal suppressed while ghost mode is on.
                    continue;
                }
                tracing::debug!(target: "ui", command = cmd.kind(), "ui command");
                let (handle, ui, names) = (handle.clone(), ui.clone(), names.clone());
                let (http, waiters) = (http.clone(), waiters.clone());
                match cmd {
                    UiCommand::FetchImage(url) => {
                        // A local preview of an uploading photo: read from disk, never touch the net cache.
                        if let Some(path) = crate::attachments::local_image_path(&url) {
                            let path = path.to_path_buf();
                            tokio::spawn(async move {
                                let read = tokio::fs::read(&path).await.ok();
                                let _ = ui.send(match read {
                                    Some(bytes)
                                        if crate::attachments::is_raster_photo_bytes(&bytes) =>
                                    {
                                        UiEvent::Image {
                                            url,
                                            bytes: bytes::Bytes::from(bytes),
                                        }
                                    }
                                    _ => UiEvent::ImageFailed { url },
                                });
                            });
                            continue;
                        }
                        // A disk-cache hit is answered at once, before any network request —
                        // unless cached bytes are not a decodable image (corrupt entry): drop it.
                        if let Some(bytes) = cache.as_ref().and_then(|cache| cache.image(&url)) {
                            if crate::format::image_format(&bytes).is_some() {
                                crate::trace::note(&format!("image {url} cache, {} bytes", bytes.len()));
                                let _ = ui.send(UiEvent::Image { url, bytes });
                                continue;
                            }
                            tracing::debug!(target: "cache", "dropping undecodable cached image");
                            if let Some(cache) = &cache {
                                cache.remove_image(&url);
                            }
                        }
                        let cache = cache.clone();
                        tokio::spawn(async move {
                            let _ = ui.send(match http.download(&url, MAX_IMAGE_DOWNLOAD).await {
                                Ok(bytes) if crate::format::image_format(&bytes).is_some() => {
                                    if let Some(cache) = &cache {
                                        cache.put_image(&url, &bytes);
                                    }
                                    crate::trace::note(&format!("image {url} ok, {} bytes", bytes.len()));
                                    UiEvent::Image { url, bytes }
                                }
                                Ok(_) => {
                                    // Error pages or wrong content types are never written to cache.
                                    crate::trace::note(&format!("image {url} non-image body skipped"));
                                    UiEvent::ImageFailed { url }
                                }
                                Err(e) => {
                                    crate::trace::note(&format!("image {url} failed: {e}"));
                                    UiEvent::ImageFailed { url }
                                }
                            });
                        });
                    }
                    UiCommand::DownloadFile { chat_id, message_id, file_id, name } => {
                        tokio::spawn(async move {
                            let result = async {
                                let t = handle.transport()?;
                                let url = media::file_download_url(&t, chat_id, message_id, file_id).await?;
                                http.download(&url, media::MAX_DOWNLOAD).await
                            }
                            .await;
                            let _ = ui.send(match result {
                                Ok(bytes) => match save_download(&name, &bytes) {
                                    Ok(path) => UiEvent::Notice(format!("Сохранено: {}", path.display())),
                                    Err(e) => UiEvent::Notice(format!("Не удалось сохранить {name}: {e}")),
                                },
                                Err(e) => {
                                    crate::trace::note(&format!("file download failed: {e}"));
                                    UiEvent::Notice(format!("Не удалось скачать {name}: {}", message(&e)))
                                }
                            });
                        });
                    }
                    UiCommand::SavePhoto { url, stem } => {
                        let cache = cache.clone();
                        tokio::spawn(async move {
                            let result: Result<Vec<u8>, String> = async {
                                if let Some(path) = crate::attachments::local_image_path(&url) {
                                    return tokio::fs::read(path).await.map_err(|e| e.to_string());
                                }
                                if let Some(bytes) = cache.as_ref().and_then(|c| c.image(&url)) {
                                    return Ok(bytes.to_vec());
                                }
                                http.download(&url, media::MAX_DOWNLOAD)
                                    .await
                                    .map(|b| b.to_vec())
                                    .map_err(|e| message(&e))
                            }
                            .await;
                            let _ = ui.send(match result {
                                Ok(bytes) => {
                                    let ext = crate::attachments::photo_ext_for_bytes(&bytes, &url);
                                    let name = format!("{stem}.{ext}");
                                    match save_download(&name, &bytes) {
                                        Ok(path) => UiEvent::Notice(format!("Сохранено: {}", path.display())),
                                        Err(e) => UiEvent::Notice(format!("Не удалось сохранить фото: {e}")),
                                    }
                                }
                                Err(e) => {
                                    crate::trace::note(&format!("save photo failed: {e}"));
                                    UiEvent::Notice(format!("Не удалось скачать фото: {e}"))
                                }
                            });
                        });
                    }
                    UiCommand::SaveVideo {
                        chat_id,
                        message_id,
                        video_id,
                        token,
                        local_path,
                    } => {
                        let cache = cache.clone();
                        tokio::spawn(async move {
                            let stem = format!("video_{video_id}");
                            // 1. An already downloaded local file (player path) copies straight away.
                            if let Some(src) = local_path.filter(|p| p.is_file()) {
                                let src2 = src.clone();
                                let copied = tokio::task::spawn_blocking(move || {
                                    save_file_copy(&stem, &src2)
                                })
                                .await;
                                let _ = ui.send(match copied {
                                    Ok(Ok(path)) => UiEvent::Notice(format!("Сохранено: {}", path.display())),
                                    Ok(Err(e)) => UiEvent::Notice(format!("Не удалось сохранить видео: {e}")),
                                    Err(e) => UiEvent::Notice(format!("Не удалось сохранить видео: {e}")),
                                });
                                return;
                            }
                            // 2. Already in the video cache: copy without downloading again.
                            if let Some(src) = cache.as_ref().and_then(|c| c.video_path(chat_id, message_id, video_id)) {
                                let copied = tokio::task::spawn_blocking(move || {
                                    save_file_copy(&stem, &src)
                                })
                                .await;
                                let _ = ui.send(match copied {
                                    Ok(Ok(path)) => UiEvent::Notice(format!("Сохранено: {}", path.display())),
                                    Ok(Err(e)) => UiEvent::Notice(format!("Не удалось сохранить видео: {e}")),
                                    Err(e) => UiEvent::Notice(format!("Не удалось сохранить видео: {e}")),
                                });
                                return;
                            }
                            let _ = ui.send(UiEvent::Notice("Видео скачивается для сохранения…".into()));
                            let result: Result<PathBuf, String> = async {
                                let t = handle.transport().map_err(|e| message(&e))?;
                                let url = media::video_url(&t, chat_id, message_id, video_id, token.as_deref())
                                    .await
                                    .map_err(|e| message(&e))?
                                    .ok_or_else(|| "сервер не вернул MP4 для этого видео".to_string())?;
                                let (temp, in_cache) = match &cache {
                                    Some(c) => (c.video_temp().map_err(|e| e.to_string())?, true),
                                    None => (
                                        std::env::temp_dir().join(format!(
                                            "maxly-save-video-{}-{message_id}-{video_id}.mp4",
                                            std::process::id()
                                        )),
                                        false,
                                    ),
                                };
                                if let Err(e) = http
                                    .download_file(&url, media::MAX_VIDEO, &temp, |_, _| {})
                                    .await
                                {
                                    let _ = std::fs::remove_file(&temp);
                                    return Err(message(&e));
                                }
                                let committed = if in_cache {
                                    cache.as_ref().and_then(|c| {
                                        c.commit_video(chat_id, message_id, video_id, &temp).ok()
                                    })
                                } else {
                                    None
                                };
                                let src = committed.unwrap_or_else(|| temp.clone());
                                let src2 = src.clone();
                                let temp2 = temp.clone();
                                let saved = tokio::task::spawn_blocking(move || {
                                    save_file_copy(&stem, &src2)
                                })
                                .await
                                .map_err(|e| e.to_string())?;
                                if src == temp || !in_cache {
                                    let _ = std::fs::remove_file(&temp2);
                                }
                                saved.map_err(|e| e.to_string())
                            }
                            .await;
                            let _ = ui.send(match result {
                                Ok(path) => UiEvent::Notice(format!("Сохранено: {}", path.display())),
                                Err(e) => {
                                    crate::trace::note(&format!("save video failed: {e}"));
                                    UiEvent::Notice(format!("Не удалось сохранить видео: {e}"))
                                }
                            });
                        });
                    }
                    UiCommand::SendAttachments {
                        chat_id,
                        files,
                        text,
                        reply_to,
                        elements,
                        cid,
                    } => {
                        tokio::spawn(async move {
                            let batch = AttachmentSendBatch {
                                files,
                                text,
                                reply_to,
                                elements,
                                cid,
                            };
                            let result =
                                send_attachments(&handle, &http, &waiters, chat_id, batch).await;
                            let _ = ui.send(match result {
                                Ok(sent) => {
                                    let names = names.read().unwrap_or_else(PoisonError::into_inner);
                                    let mut row = names.row(&sent.message);
                                    row.cid = Some(cid);
                                    UiEvent::MessageAdded { chat_id, message: row }
                                }
                                Err(e) => {
                                    crate::trace::note(&format!("send file failed: {e}"));
                                    UiEvent::SendFailed { chat_id, cid, error: e }
                                }
                            });
                        });
                    }
                    UiCommand::SendVoice { chat_id, path, cid } => {
                        tokio::spawn(async move {
                            let result = send_voice_file(&handle, &http, chat_id, &path, cid).await;
                            let _ = ui.send(match result {
                                Ok(sent) => {
                                    let names = names.read().unwrap_or_else(PoisonError::into_inner);
                                    let mut row = names.row(&sent.message);
                                    row.cid = Some(cid);
                                    UiEvent::MessageAdded { chat_id, message: row }
                                }
                                Err(e) => {
                                    crate::trace::note(&format!("send voice failed: {e}"));
                                    UiEvent::SendFailed { chat_id, cid, error: e }
                                }
                            });
                        });
                    }
                    UiCommand::PlayAudio {
                        chat_id,
                        message_id,
                        audio_id,
                        token,
                        url,
                    } => {
                        {
                            let mut inflight = audio_inflight.lock().unwrap_or_else(PoisonError::into_inner);
                            if !inflight.insert((chat_id, message_id, audio_id)) {
                                // Already being fetched and cached by another task.
                                continue;
                            }
                        }
                        let cache = cache.clone();
                        let audio_inflight = audio_inflight.clone();
                        tokio::spawn(async move {
                            let result = async {
                                if let Some(bytes) = cache
                                    .as_ref()
                                    .and_then(|cache| cache.audio(chat_id, message_id, audio_id))
                                {
                                    return Ok(bytes);
                                }
                                let bytes = if let Some(url) = url {
                                    http.download(&url, 32 * 1024 * 1024).await?
                                } else {
                                    let t = handle.transport()?;
                                    let Some(url) = media::audio_url(
                                        &t,
                                        chat_id,
                                        message_id,
                                        audio_id,
                                        token.as_deref(),
                                    )
                                    .await?
                                    else {
                                        return Err(CoreError::Http(
                                            "AUDIO_PLAY answer without a URL".into(),
                                        ));
                                    };
                                    http.download(&url, 32 * 1024 * 1024).await?
                                };
                                if let Some(cache) = &cache {
                                    cache.put_audio(chat_id, message_id, audio_id, &bytes);
                                }
                                Ok::<_, CoreError>(bytes)
                            }
                            .await;
                            audio_inflight
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .remove(&(chat_id, message_id, audio_id));
                            let _ = ui.send(match result {
                                Ok(bytes) => {
                                    crate::audio::play(bytes.to_vec());
                                    UiEvent::Notice("Голосовое сообщение играет.".into())
                                }
                                Err(e) => UiEvent::Notice(format!(
                                    "Не удалось воспроизвести голосовое: {}",
                                    message(&e)
                                )),
                            });
                        });
                    }
                    UiCommand::TranscribeAudio {
                        chat_id,
                        message_id,
                        audio_id,
                    } => {
                        // Immutable voice message: a finished transcription never changes.
                        if let Some((text, status)) = cache
                            .as_ref()
                            .and_then(|cache| cache.transcript(chat_id, message_id))
                        {
                            let _ = ui.send(UiEvent::Transcription {
                                chat_id,
                                message_id,
                                text: Some(text),
                                status,
                            });
                            continue;
                        }
                        tokio::spawn(async move {
                            let result = async {
                                let t = handle.transport()?;
                                let mut last: (Option<String>, i8) = (None, 0);
                                for attempt in 0..5 {
                                    if attempt > 0 {
                                        tokio::time::sleep(Duration::from_secs(2)).await;
                                    }
                                    let (text, status) =
                                        media::transcribe(&t, chat_id, message_id, audio_id).await?;
                                    if text.is_some() || !matches!(status, 0 | 3) {
                                        return Ok::<_, CoreError>((text, status));
                                    }
                                    last = (text, status);
                                }
                                Ok(last)
                            }
                            .await;
                            match result {
                                Ok((text, status)) => {
                                    // After retries an unfinished 0/3 status is a failure, not
                                    // an endless "in progress" state in the bubble.
                                    let status = if text.is_none() && matches!(status, 0 | 3) {
                                        2
                                    } else {
                                        status
                                    };
                                    let _ = ui.send(UiEvent::Transcription {
                                        chat_id,
                                        message_id,
                                        text,
                                        status,
                                    });
                                }
                                Err(e) => {
                                    // Always deliver Transcription so the bubble leaves its
                                    // loading state and offers "Повторить", plus the reason.
                                    let _ = ui.send(UiEvent::Transcription {
                                        chat_id,
                                        message_id,
                                        text: None,
                                        status: 2,
                                    });
                                    let _ = ui.send(UiEvent::Notice(format!(
                                        "Не удалось расшифровать голосовое: {}",
                                        message(&e)
                                    )));
                                }
                            }
                        });
                    }
                    UiCommand::LoadVideo {
                        chat_id,
                        message_id,
                        video_id,
                        token,
                    } => {
                        let key = VideoKey {
                            chat_id,
                            message_id,
                            video_id,
                        };
                        // A cached video opens at once; switching to it cancels whatever was
                        // downloading before.
                        if let Some(path) = cache.as_ref().and_then(|cache| {
                            cache.video_path(chat_id, message_id, video_id)
                        }) {
                            videos.cancel_all();
                            tracing::debug!(target: "net", chat = chat_id, message = message_id, "video from cache");
                            let _ = ui.send(UiEvent::VideoReady { chat_id, message_id, path });
                            continue;
                        }
                        // The same video is already downloading: its task keeps reporting progress.
                        if videos.is_active(key) {
                            continue;
                        }
                        // Only one video downloads at a time: starting another cancels the old
                        // one so two downloads never compete for bandwidth or the cache.
                        let (id, cancel) = videos.start(key);
                        let (cache, videos, media_ui) = (cache.clone(), videos.clone(), ui.clone());
                        let progress_ui = ui.clone();
                        tokio::spawn(async move {
                            let result: Result<Option<std::path::PathBuf>, CoreError> = async {
                                let transport = handle.transport()?;
                                let Some(url) = media::video_url(
                                    &transport,
                                    chat_id,
                                    message_id,
                                    video_id,
                                    token.as_deref(),
                                )
                                .await?
                                else {
                                    return Err(CoreError::Http(
                                        "VIDEO_PLAY не вернул ни одного MP4".into(),
                                    ));
                                };
                                if cancel.is_cancelled() {
                                    return Ok::<_, CoreError>(None);
                                }
                                let prepared = match &cache {
                                    Some(cache) => cache
                                        .video_temp()
                                        .map(|temp| (temp, true))
                                        .map_err(|e| CoreError::Http(format!("cache: {e}"))),
                                    None => Ok((
                                        std::env::temp_dir().join(format!(
                                            "maxly-video-{video_id}-{message_id}-{}-{}.mp4",
                                            std::process::id(),
                                            VIDEO_REQUEST.fetch_add(1, Ordering::Relaxed)
                                        )),
                                        false,
                                    )),
                                };
                                let (temp, in_cache) = prepared?;
                                let mut last = Instant::now() - VIDEO_PROGRESS_EVERY;
                                let outcome = http
                                    .download_file_until(
                                        &url,
                                        media::MAX_VIDEO,
                                        &temp,
                                        |received, total| {
                                            let is_last =
                                                total.is_some_and(|total| received >= total);
                                            if !is_last && last.elapsed() < VIDEO_PROGRESS_EVERY {
                                                return;
                                            }
                                            last = Instant::now();
                                            let _ = progress_ui.send(UiEvent::VideoProgress {
                                                chat_id,
                                                message_id,
                                                received,
                                                total,
                                            });
                                        },
                                        &cancel,
                                    )
                                    .await;
                                let bytes = match outcome {
                                    Ok(Some(bytes)) => bytes,
                                    Ok(None) => return Ok(None),
                                    Err(e) => {
                                        let _ = std::fs::remove_file(&temp);
                                        return Err(e);
                                    }
                                };
                                if cancel.is_cancelled() {
                                    let _ = std::fs::remove_file(&temp);
                                    return Ok(None);
                                }
                                // Cache write failures (over quota, disk full, rename error) must not
                                // stop playback: play the downloaded temp file, which the cache's
                                // `tmp` cleanup removes on the next start.
                                let path = if in_cache {
                                    if bytes > cache.as_ref().map_or(0, |c| c.limits().video) {
                                        tracing::debug!(target: "cache", bytes, "video over cache quota; playing temp file");
                                        temp
                                    } else {
                                        match cache.as_ref().map(|cache| {
                                            cache.commit_video(chat_id, message_id, video_id, &temp)
                                        }) {
                                            Some(Ok(path)) => path,
                                            Some(Err(e)) => {
                                                tracing::warn!(target: "cache", error = %e, "video cache commit failed; playing temp file");
                                                temp
                                            }
                                            None => temp,
                                        }
                                    }
                                } else {
                                    temp
                                };
                                crate::trace::note(&format!(
                                    "video {chat_id}/{message_id} ok, {bytes} bytes"
                                ));
                                Ok(Some(path))
                            }
                            .await;
                            if !videos.finish(id) {
                                // A newer video replaced this download; its events are not for
                                // the open player. A finished file is already in the cache.
                                return;
                            }
                            let _ = media_ui.send(match result {
                                Ok(Some(path)) => UiEvent::VideoReady {
                                    chat_id,
                                    message_id,
                                    path,
                                },
                                Ok(None) => return,
                                Err(e) => UiEvent::VideoFailed {
                                    chat_id,
                                    message_id,
                                    error: message(&e),
                                },
                            });
                        });
                    }
                    UiCommand::CancelVideo {
                        chat_id,
                        message_id,
                    } => {
                        videos.cancel_message(chat_id, message_id);
                    }
                    UiCommand::ClearCache { scope } => {
                        if matches!(scope, CacheScope::Videos | CacheScope::All) {
                            videos.cancel_all();
                        }
                        let stats = match &cache {
                            Some(cache) => cache.clear(scope).await,
                            None => {
                                tracing::debug!(target: "cache", "no cache to clear");
                                CacheStats::from_limits(cache_limits)
                            }
                        };
                        let _ = ui.send(UiEvent::CacheStats(stats));
                        let label = match scope {
                            CacheScope::Images => "Кэш фото и стикеров очищен",
                            CacheScope::Emoji => "Кэш анимированных смайлов очищен",
                            CacheScope::Videos => "Кэш видео очищен",
                            CacheScope::Audio => "Кэш голосовых сообщений очищен",
                            CacheScope::History => "Кэш сообщений и списка чатов очищен",
                            CacheScope::All => "Весь кэш очищен",
                        };
                        let _ = ui.send(UiEvent::Notice(label.into()));
                    }
                    UiCommand::UpdateCacheSettings { limits, history } => {
                        cache_limits = limits;
                        let stats = match &cache {
                            Some(cache) => cache.configure(limits, history).await,
                            None => CacheStats::from_limits(limits),
                        };
                        let _ = ui.send(UiEvent::CacheStats(stats));
                    }
                    UiCommand::CacheStats => {
                        let stats = match &cache {
                            Some(cache) => cache.stats().await,
                            None => CacheStats::from_limits(cache_limits),
                        };
                        let _ = ui.send(UiEvent::CacheStats(stats));
                    }
                    UiCommand::EvictLottie(url) => {
                        if let Some(cache) = &cache {
                            cache.remove_lottie(&url);
                        }
                    }
                    UiCommand::OpenChat(chat_id) => {
                        let (handle_r, ui_r) = (handle.clone(), ui.clone());
                        tokio::spawn(async move {
                            let emojis = async {
                                let t = handle_r.transport()?;
                                messages::chat_reaction_emoji(&t, chat_id).await
                            }
                            .await;
                            if let Ok(emojis) = emojis
                                && !emojis.is_empty()
                            {
                                let _ = ui_r.send(UiEvent::ReactionChoices { chat_id, emojis });
                            }
                        });
                        let (handle_h, ui_h, names_h, cache_h) =
                            (handle.clone(), ui.clone(), names.clone(), cache.clone());
                        tokio::spawn(async move {
                            // Show the cached page at once; the server's answer replaces it.
                            if let Some(cached) = cache_h
                                .as_ref()
                                .and_then(|cache| cache.cached_history(chat_id))
                            {
                                // Already in the cache: deliver as is, without writing it back.
                                tracing::debug!(
                                    target: "cache",
                                    chat = chat_id,
                                    age_ms = now_ms() - cached.updated_at,
                                    messages = cached.messages.len(),
                                    "history from cache"
                                );
                                let _ = ui_h.tx.send(UiEvent::History {
                                    chat_id,
                                    messages: cached.messages,
                                    has_more: cached.has_more,
                                });
                            }
                            let result = async {
                                let t = handle_h.transport()?;
                                let list = messages::history(&t, chat_id, now_ms(), messages::HISTORY_PAGE).await?;
                                resolve_names(&t, &names_h, list.iter().flat_map(sender_ids)).await;
                                Ok::<_, CoreError>(list)
                            }
                            .await;
                            let _ = ui_h.send(match result {
                                Ok(list) => {
                                    let names = names_h.read().unwrap_or_else(PoisonError::into_inner);
                                    let has_more = list.len() >= usize::try_from(messages::HISTORY_PAGE).unwrap_or(40);
                                    UiEvent::History { chat_id, messages: list.iter().map(|m| names.row(m)).collect(), has_more }
                                }
                                Err(e) => UiEvent::HistoryFailed { chat_id, error: message(&e) },
                            });
                        });
                        let (handle, ui, names) =
                            (handle.clone(), ui.clone(), names.clone());
                        tokio::spawn(async move {
                            let info = async {
                                let t = handle.transport()?;
                                max_core::chats::info(&t, chat_id).await
                            }
                            .await;
                            if let Ok(Some(chat)) = info {
                                let message = if chat.hide_pinned_message.unwrap_or(false) {
                                    None
                                } else {
                                    chat.pinned_message.as_ref().map(|m| {
                                        names
                                            .read()
                                            .unwrap_or_else(PoisonError::into_inner)
                                            .row(m)
                                    })
                                };
                                let _ = ui.send(UiEvent::Pinned { chat_id, message });
                            }
                        });
                    }
                    UiCommand::LoadOlder { chat_id, before } => {
                        tokio::spawn(async move {
                            let result = async {
                                let t = handle.transport()?;
                                let list = messages::history(&t, chat_id, before, messages::HISTORY_PAGE).await?;
                                resolve_names(&t, &names, list.iter().flat_map(sender_ids)).await;
                                Ok::<_, CoreError>(list)
                            }
                            .await;
                            let _ = ui.send(match result {
                                Ok(list) => {
                                    let names = names.read().unwrap_or_else(PoisonError::into_inner);
                                    let has_more = list.len() >= usize::try_from(messages::HISTORY_PAGE).unwrap_or(40);
                                    UiEvent::Older { chat_id, messages: list.iter().map(|m| names.row(m)).collect(), has_more }
                                }
                                Err(e) => UiEvent::OlderFailed {
                                    chat_id,
                                    error: message(&e),
                                },
                            });
                        });
                    }
                    UiCommand::CheckSelfPresence { user_id } => {
                        tokio::spawn(async move {
                            let snap = match handle.transport() {
                                Ok(t) => match max_core::contacts::presence(&t, &[user_id]).await {
                                    Ok(map) => SelfPresenceSnapshot::from_map(&map, user_id, false),
                                    Err(e) => SelfPresenceSnapshot::failed(message(&e)),
                                },
                                Err(e) => SelfPresenceSnapshot::failed(message(&e)),
                            };
                            let _ = ui.send(UiEvent::SelfPresence(snap));
                        });
                    }
                    UiCommand::MarkRead { chat_id, message_id } => {
                        tokio::spawn(async move {
                            if let Ok(t) = handle.transport() {
                                // Read marks are cumulative: a later successful mark also covers
                                // any earlier one that failed on the wire.
                                match messages::mark_read(&t, chat_id, message_id).await {
                                    Ok(answer) => {
                                        if let Some(unread) = answer.unread {
                                            let _ = ui.send(UiEvent::UnreadUpdated { chat_id, unread });
                                        }
                                    }
                                    Err(e) => crate::trace::note(&format!("read mark failed: {e}")),
                                }
                            }
                        });
                    }
                    UiCommand::OpenComments { chat_id, post_id } => {
                        let (handle, ui, names) = (handle.clone(), ui.clone(), names.clone());
                        tokio::spawn(async move {
                            let result = async {
                                let t = handle.transport()?;
                                let _ = max_core::comments::subscribe_comments(&t, chat_id, post_id, true).await;
                                let list = max_core::comments::comments_history(
                                    &t,
                                    chat_id,
                                    post_id,
                                    -1,
                                    max_core::comments::COMMENTS_PAGE,
                                )
                                .await?;
                                resolve_names(&t, &names, list.iter().flat_map(sender_ids)).await;
                                let info = max_core::comments::comments_info(&t, chat_id, &[post_id])
                                    .await
                                    .unwrap_or_default();
                                Ok::<_, CoreError>((list, info))
                            }
                            .await;
                            match result {
                                Ok((list, info)) => {
                                    let has_more = list.len()
                                        >= usize::try_from(max_core::comments::COMMENTS_PAGE).unwrap_or(30);
                                    let messages = {
                                        let names = names.read().unwrap_or_else(PoisonError::into_inner);
                                        list.iter().map(|m| names.row(m)).collect()
                                    };
                                    let _ = ui.send(UiEvent::CommentsLoaded {
                                        chat_id,
                                        post_id,
                                        messages,
                                        has_more,
                                    });
                                    if !info.is_empty() {
                                        let _ = ui.send(UiEvent::CommentsInfo { chat_id, updates: info });
                                    }
                                }
                                Err(e) => {
                                    let _ = ui.send(UiEvent::CommentsFailed {
                                        chat_id,
                                        post_id,
                                        error: message(&e),
                                    });
                                }
                            }
                        });
                    }
                    UiCommand::CloseComments { chat_id, post_id } => {
                        let handle = handle.clone();
                        tokio::spawn(async move {
                            if let Ok(t) = handle.transport() {
                                let _ = max_core::comments::subscribe_comments(&t, chat_id, post_id, false).await;
                            }
                        });
                    }
                    UiCommand::LoadOlderComments { chat_id, post_id, before } => {
                        let (handle, ui, names) = (handle.clone(), ui.clone(), names.clone());
                        tokio::spawn(async move {
                            let result = async {
                                let t = handle.transport()?;
                                let list = max_core::comments::comments_history(
                                    &t,
                                    chat_id,
                                    post_id,
                                    before,
                                    max_core::comments::COMMENTS_PAGE,
                                )
                                .await?;
                                resolve_names(&t, &names, list.iter().flat_map(sender_ids)).await;
                                Ok::<_, CoreError>(list)
                            }
                            .await;
                            match result {
                                Ok(list) => {
                                    let has_more = list.len()
                                        >= usize::try_from(max_core::comments::COMMENTS_PAGE).unwrap_or(30);
                                    let names = names.read().unwrap_or_else(PoisonError::into_inner);
                                    let _ = ui.send(UiEvent::OlderComments {
                                        chat_id,
                                        post_id,
                                        messages: list.iter().map(|m| names.row(m)).collect(),
                                        has_more,
                                    });
                                }
                                Err(e) => {
                                    let _ = ui.send(UiEvent::CommentsFailed {
                                        chat_id,
                                        post_id,
                                        error: message(&e),
                                    });
                                }
                            }
                        });
                    }
                    UiCommand::SendComment { chat_id, post_id, text, elements, cid } => {
                        let (handle, ui, names) = (handle.clone(), ui.clone(), names.clone());
                        tokio::spawn(async move {
                            let result = async {
                                let t = handle.transport()?;
                                let sent = max_core::comments::send_comment(
                                    &t, chat_id, post_id, &text, cid, None, &elements,
                                )
                                .await?;
                                resolve_names(&t, &names, sender_ids(&sent.message)).await;
                                let info = max_core::comments::comments_info(&t, chat_id, &[post_id])
                                    .await
                                    .unwrap_or_default();
                                Ok::<_, CoreError>((sent, info))
                            }
                            .await;
                            match result {
                                Ok((sent, info)) => {
                                    let row = {
                                        let names = names.read().unwrap_or_else(PoisonError::into_inner);
                                        names.row(&sent.message)
                                    };
                                    let _ = ui.send(UiEvent::CommentSent {
                                        chat_id,
                                        post_id,
                                        cid,
                                        message: row,
                                    });
                                    if !info.is_empty() {
                                        let _ = ui.send(UiEvent::CommentsInfo { chat_id, updates: info });
                                    }
                                }
                                Err(e) => {
                                    let _ = ui.send(UiEvent::CommentSendFailed {
                                        post_id,
                                        text,
                                        error: message(&e),
                                    });
                                }
                            }
                        });
                    }
                    UiCommand::LoadPostStats { chat_id, message_ids } => {
                        let handle = handle.clone();
                        tokio::spawn(async move {
                            let Ok(t) = handle.transport() else { return };
                            match max_core::comments::message_stats(&t, chat_id, &message_ids).await {
                                Ok(views) if !views.is_empty() => {
                                    let _ = ui.send(UiEvent::PostStats { chat_id, views });
                                }
                                Ok(_) => {}
                                Err(e) => crate::trace::note(&format!("post stats failed: {e}")),
                            }
                        });
                    }
                    UiCommand::LoadCommentsInfo { chat_id, post_ids } => {
                        let handle = handle.clone();
                        tokio::spawn(async move {
                            let Ok(t) = handle.transport() else { return };
                            match max_core::comments::comments_info(&t, chat_id, &post_ids).await {
                                Ok(updates) if !updates.is_empty() => {
                                    let _ = ui.send(UiEvent::CommentsInfo { chat_id, updates });
                                }
                                Ok(_) => {}
                                Err(e) => crate::trace::note(&format!("comments info failed: {e}")),
                            }
                        });
                    }
                    UiCommand::LoadSecuritySettings => {
                        let current_user = user_settings_slot
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .clone();
                        let _ = ui.send(UiEvent::UserSettings(current_user));
                        let handle = handle.clone();
                        let ui = ui.clone();
                        tokio::spawn(async move {
                            if let Ok(t) = handle.transport()
                                && let Ok(details) = max_core::security::two_factor_details(&t).await
                            {
                                let _ = ui.send(UiEvent::TwoFactorStatus {
                                    enabled: details.enabled,
                                    hint: details.hint,
                                    email: details.email,
                                });
                            }
                        });
                    }
                    UiCommand::LoadBlocked => {
                        let handle = handle.clone();
                        let ui = ui.clone();
                        tokio::spawn(async move {
                            if let Ok(t) = handle.transport()
                                && let Ok(ids) = max_core::contacts::blocked(&t).await
                            {
                                let _ = ui.send(UiEvent::BlockedContacts(ids));
                            }
                        });
                    }
                    UiCommand::SetPrivacy { patch } => {
                        let (handle, ui) = (handle.clone(), ui.clone());
                        let (hash_slot, settings_slot) = (settings_hash.clone(), user_settings_slot.clone());
                        tokio::spawn(async move {
                            let hash = settings_hash_now(&hash_slot);
                            let result = async {
                                let t = handle.transport()?;
                                max_core::security::write_privacy(&t, &hash, &patch).await
                            }
                            .await;
                            match result {
                                Ok((stored_user, next_hash)) => {
                                    remember_hash(&hash_slot, next_hash);
                                    let mut guard = settings_slot.lock().unwrap_or_else(PoisonError::into_inner);
                                    match stored_user {
                                        Some(u) => *guard = u,
                                        None => patch.apply_to(&mut guard),
                                    }
                                    let _ = ui.send(UiEvent::UserSettings(guard.clone()));
                                }
                                Err(e) => {
                                    let current = settings_slot
                                        .lock()
                                        .unwrap_or_else(PoisonError::into_inner)
                                        .clone();
                                    let _ = ui.send(UiEvent::PrivacySettingFailed {
                                        error: format!("Не удалось сохранить настройку: {}", message(&e)),
                                        settings: current,
                                    });
                                }
                            }
                        });
                    }
                    UiCommand::Set2fa { password, hint, email } => {
                        let (handle, ui) = (handle.clone(), ui.clone());
                        let pending_slot = pending_2fa_email.clone();
                        *pending_slot.lock().unwrap_or_else(PoisonError::into_inner) = None;
                        tokio::spawn(async move {
                            let clean_hint = hint.filter(|s| !s.trim().is_empty());
                            let clean_email = email.map(|e| e.trim().to_string()).filter(|e| !e.is_empty());
                            let result: Result<Option<i32>, CoreError> = async {
                                let t = handle.transport()?;
                                let track_id = max_core::security::create_auth_track(&t).await?;
                                max_core::security::prepare_new_password(
                                    &t,
                                    &track_id,
                                    &password,
                                    clean_hint.as_deref(),
                                )
                                .await?;
                                if let Some(mail) = &clean_email {
                                    let code_length = max_core::security::request_email_code(
                                        &t, &track_id, mail,
                                    )
                                    .await?;
                                    *pending_slot.lock().unwrap_or_else(PoisonError::into_inner) =
                                        Some(Pending2faEmail {
                                            track_id,
                                            password: password.clone(),
                                            hint: clean_hint.clone(),
                                            email: mail.clone(),
                                        });
                                    Ok(Some(code_length))
                                } else {
                                    max_core::security::commit_set_password(
                                        &t,
                                        &track_id,
                                        &password,
                                        clean_hint.as_deref(),
                                        false,
                                    )
                                    .await?;
                                    Ok(None)
                                }
                            }
                            .await;
                            match result {
                                Ok(Some(code_length)) => {
                                    let _ = ui.send(UiEvent::TwoFactorEmailCode { code_length });
                                }
                                Ok(None) => {
                                    let _ = ui.send(UiEvent::TwoFactorDone {
                                        enabled: true,
                                        hint: clean_hint,
                                        email: None,
                                    });
                                }
                                Err(e) => {
                                    *pending_slot.lock().unwrap_or_else(PoisonError::into_inner) = None;
                                    let _ = ui.send(UiEvent::TwoFactorFailed { error: message(&e) });
                                }
                            }
                        });
                    }
                    UiCommand::Confirm2faEmail { code } => {
                        let (handle, ui) = (handle.clone(), ui.clone());
                        let op = pending_2fa_email
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .take();
                        tokio::spawn(async move {
                            let Some(op) = op else {
                                let _ = ui.send(UiEvent::TwoFactorFailed {
                                    error: "Сессия подтверждения истекла — начните заново".into(),
                                });
                                return;
                            };
                            let result = async {
                                let t = handle.transport()?;
                                max_core::security::check_email_code(&t, &op.track_id, &code).await?;
                                max_core::security::commit_set_password(
                                    &t,
                                    &op.track_id,
                                    &op.password,
                                    op.hint.as_deref(),
                                    true,
                                )
                                .await?;
                                Ok::<_, CoreError>(())
                            }
                            .await;
                            match result {
                                Ok(()) => {
                                    let _ = ui.send(UiEvent::TwoFactorDone {
                                        enabled: true,
                                        hint: op.hint,
                                        email: Some(op.email),
                                    });
                                }
                                Err(e) => {
                                    let _ = ui.send(UiEvent::TwoFactorFailed { error: message(&e) });
                                }
                            }
                        });
                    }
                    UiCommand::Change2fa { old_password, new_password } => {
                        let (handle, ui) = (handle.clone(), ui.clone());
                        tokio::spawn(async move {
                            let result = async {
                                let t = handle.transport()?;
                                max_core::security::change_password(&t, &old_password, &new_password).await?;
                                Ok::<_, CoreError>(max_core::security::two_factor_details(&t).await.ok())
                            }
                            .await;
                            match result {
                                Ok(details) => {
                                    let _ = ui.send(UiEvent::TwoFactorDone {
                                        enabled: true,
                                        hint: details.as_ref().and_then(|d| d.hint.clone()),
                                        email: details.as_ref().and_then(|d| d.email.clone()),
                                    });
                                }
                                Err(e) => {
                                    let _ = ui.send(UiEvent::TwoFactorFailed { error: message(&e) });
                                }
                            }
                        });
                    }
                    UiCommand::Remove2fa { password } => {
                        let (handle, ui) = (handle.clone(), ui.clone());
                        tokio::spawn(async move {
                            let result = async {
                                let t = handle.transport()?;
                                max_core::security::remove_2fa(&t, &password).await
                            }
                            .await;
                            match result {
                                Ok(()) => {
                                    let _ = ui.send(UiEvent::TwoFactorDone {
                                        enabled: false,
                                        hint: None,
                                        email: None,
                                    });
                                }
                                Err(e) => {
                                    let _ = ui.send(UiEvent::TwoFactorFailed { error: message(&e) });
                                }
                            }
                        });
                    }
                    UiCommand::React {
                        chat_id,
                        message_id,
                        emoji,
                        post_id,
                    } => {
                        tokio::spawn(async move {
                            let sent = async {
                                let t = handle.transport()?;
                                messages::react(&t, chat_id, message_id, &emoji, post_id).await
                            }
                            .await;
                            let _ = ui.send(match sent {
                                Ok(info) => UiEvent::Reactions {
                                    chat_id,
                                    message_id,
                                    info,
                                    known_yours: true,
                                },
                                Err(e) => {
                                    crate::trace::note(&format!("react failed: {e}"));
                                    UiEvent::Notice(format!(
                                        "Не удалось поставить реакцию: {}",
                                        message(&e)
                                    ))
                                }
                            });
                        });
                    }
                    UiCommand::CancelReaction {
                        chat_id,
                        message_id,
                        post_id,
                    } => {
                        tokio::spawn(async move {
                            let sent = async {
                                let t = handle.transport()?;
                                messages::cancel_reaction(&t, chat_id, message_id, post_id).await
                            }
                            .await;
                            let _ = ui.send(match sent {
                                Ok(info) => UiEvent::Reactions {
                                    chat_id,
                                    message_id,
                                    info,
                                    known_yours: true,
                                },
                                Err(e) => {
                                    crate::trace::note(&format!("cancel reaction failed: {e}"));
                                    UiEvent::Notice(format!(
                                        "Не удалось убрать реакцию: {}",
                                        message(&e)
                                    ))
                                }
                            });
                        });
                    }
                    UiCommand::ReactionDetails {
                        chat_id,
                        message_id,
                    } => {
                        tokio::spawn(async move {
                            let sent = async {
                                let t = handle.transport()?;
                                let (info, entries) =
                                    messages::detailed_reactions(&t, chat_id, message_id).await?;
                                let ids: Vec<i64> = entries.iter().filter_map(|e| e.user_id).collect();
                                resolve_names(&t, &names, ids).await;
                                Ok::<_, CoreError>((info, entries))
                            }
                            .await;
                            let _ = ui.send(match sent {
                                Ok((info, entries)) => {
                                    let names = names.read().unwrap_or_else(PoisonError::into_inner);
                                    let _ = ui.send(UiEvent::Reactions {
                                        chat_id,
                                        message_id,
                                        info,
                                        known_yours: true,
                                    });
                                    let people = entries
                                        .into_iter()
                                        .filter_map(|e| {
                                            let emoji = e.reaction.filter(|s| !s.is_empty())?;
                                            let who = e.user_id.map_or_else(
                                                || "Кто-то".to_string(),
                                                |id| names.name(Some(id)),
                                            );
                                            Some((who, emoji))
                                        })
                                        .collect();
                                    UiEvent::ReactionPeople {
                                        message_id,
                                        people,
                                    }
                                }
                                Err(e) => {
                                    crate::trace::note(&format!("reaction details failed: {e}"));
                                    UiEvent::Notice(format!(
                                        "Не удалось показать, кто поставил реакцию: {}",
                                        message(&e)
                                    ))
                                }
                            });
                        });
                    }
                    UiCommand::FetchLottie(url) => {
                        if let Some(bytes) = cache.as_ref().and_then(|cache| cache.lottie(&url)) {
                            if looks_like_lottie(&bytes) {
                                let _ = ui.send(UiEvent::Lottie { url, bytes });
                                continue;
                            }
                            if let Some(cache) = &cache {
                                cache.remove_lottie(&url);
                            }
                        }
                        let cache = cache.clone();
                        let lottie_downloads = lottie_downloads.clone();
                        tokio::spawn(async move {
                            let _permit = lottie_downloads.acquire_owned().await.ok();
                            let _ = ui.send(match http.download(&url, MAX_LOTTIE_DOWNLOAD).await {
                                Ok(bytes) if looks_like_lottie(&bytes) => {
                                    if let Some(cache) = &cache {
                                        cache.put_lottie(&url, &bytes);
                                    }
                                    UiEvent::Lottie { url, bytes }
                                }
                                Ok(_) => {
                                    UiEvent::LottieFailed { url }
                                }
                                Err(e) => {
                                    crate::trace::note(&format!("lottie {url} failed: {e}"));
                                    UiEvent::LottieFailed { url }
                                }
                            });
                        });
                    }
                    UiCommand::SetPinned { chat_id, pinned } => {
                        let (handle, ui) = (handle.clone(), ui.clone());
                        tokio::spawn(async move {
                            // Pins live in the `favorites` of the all-chats folder on the live
                            // server; fetch the folder fresh so the echoed fields stay intact.
                            let sent = async {
                                let t = handle.transport()?;
                                let folders = max_core::folders::list(&t).await?;
                                Ok::<_, max_core::CoreError>(
                                    max_core::folders::set_pinned(&t, folders, chat_id, pinned)
                                        .await?
                                        .map(|(folders, _)| folders),
                                )
                            }
                            .await;
                            let _ = ui.send(match sent {
                                Ok(Some(folders)) => UiEvent::Folders(folders),
                                Ok(None) => UiEvent::Notice(
                                    "Не удалось изменить закреп: папка всех чатов не найдена"
                                        .into(),
                                ),
                                Err(e) => {
                                    crate::trace::note(&format!("pin failed: {e}"));
                                    UiEvent::Notice(format!(
                                        "Не удалось {} чат: {}",
                                        if pinned { "закрепить" } else { "открепить" },
                                        message(&e)
                                    ))
                                }
                            });
                        });
                    }
                    UiCommand::PinMessage { chat_id, message: pinned } => {
                        tokio::spawn(async move {
                            let message_id = pinned.as_ref().map(|m| m.id);
                            let result = match handle.transport() {
                                Ok(t) => {
                                    max_core::chats::pin(&t, chat_id, message_id).await
                                }
                                Err(e) => Err(e),
                            };
                            let _ = ui.send(match result {
                                Ok(()) => UiEvent::Pinned {
                                    chat_id,
                                    message: pinned,
                                },
                                Err(e) => UiEvent::Notice(format!(
                                    "Не удалось изменить закрепление: {}",
                                    message(&e)
                                )),
                            });
                        });
                    }
                    UiCommand::ClearHistory { chat_id } => {
                        tokio::spawn(async move {
                            let result = match handle.transport() {
                                Ok(t) => max_core::chats::clear_history(&t, chat_id).await,
                                Err(e) => Err(e),
                            };
                            let _ = ui.send(match result {
                                Ok(()) => UiEvent::HistoryCleared { chat_id },
                                Err(e) => UiEvent::Notice(format!(
                                    "Не удалось стереть переписку: {}",
                                    message(&e)
                                )),
                            });
                        });
                    }
                    UiCommand::SetMuted { chat_id, muted } => {
                        let (handle, ui, slot) = (handle.clone(), ui.clone(), settings_hash.clone());
                        tokio::spawn(async move {
                            let hash = settings_hash_now(&slot);
                            let sent = async {
                                let t = handle.transport()?;
                                max_core::chats::set_muted(&t, &hash, chat_id, muted).await
                            }
                            .await;
                            let _ = ui.send(match sent {
                                Ok((muted, next)) => {
                                    remember_hash(&slot, next);
                                    UiEvent::ChatPref {
                                        chat_id,
                                        pin_index: None,
                                        muted: Some(muted),
                                    }
                                }
                                Err(e) => {
                                    crate::trace::note(&format!("mute failed: {e}"));
                                    UiEvent::Notice(format!(
                                        "Не удалось {} уведомления: {}",
                                        if muted { "выключить" } else { "включить" },
                                        message(&e)
                                    ))
                                }
                            });
                        });
                    }
                    UiCommand::MarkUnread { chat_id, message_id } => {
                        let (handle, ui) = (handle.clone(), ui.clone());
                        tokio::spawn(async move {
                            let sent = async {
                                let t = handle.transport()?;
                                messages::mark_unread(&t, chat_id, message_id).await
                            }
                            .await;
                            let _ = ui.send(match sent {
                                Ok(answer) => UiEvent::MarkedUnread {
                                    chat_id,
                                    unread: answer.unread.unwrap_or(1).max(1),
                                },
                                Err(e) => {
                                    crate::trace::note(&format!("mark unread failed: {e}"));
                                    UiEvent::Notice(format!(
                                        "Не удалось пометить чат непрочитанным: {}",
                                        message(&e)
                                    ))
                                }
                            });
                        });
                    }
                    UiCommand::LeaveChat(chat_id) => {
                        let (handle, ui) = (handle.clone(), ui.clone());
                        tokio::spawn(async move {
                            let sent = async {
                                let t = handle.transport()?;
                                max_core::chats::leave(&t, chat_id).await
                            }
                            .await;
                            let _ = ui.send(match sent {
                                Ok(()) => UiEvent::ChatRemoved(chat_id),
                                Err(e) => {
                                    crate::trace::note(&format!("leave failed: {e}"));
                                    UiEvent::Notice(format!(
                                        "Не удалось выйти из чата: {}",
                                        message(&e)
                                    ))
                                }
                            });
                        });
                    }
                    UiCommand::DeleteChat(chat_id) => {
                        let (handle, ui) = (handle.clone(), ui.clone());
                        tokio::spawn(async move {
                            let sent = async {
                                let t = handle.transport()?;
                                max_core::chats::delete_for_me(&t, chat_id).await
                            }
                            .await;
                            let _ = ui.send(match sent {
                                Ok(()) => UiEvent::ChatRemoved(chat_id),
                                Err(e) => {
                                    crate::trace::note(&format!("delete chat failed: {e}"));
                                    UiEvent::Notice(format!(
                                        "Не удалось удалить чат: {}",
                                        message(&e)
                                    ))
                                }
                            });
                        });
                    }
                    UiCommand::LoadAnimoji => {
                        // Stale-while-revalidate: show cached faces at once, then refresh from server.
                        if let Some(faces) = cache.as_ref().and_then(|c| c.animoji_catalog()) {
                            let _ = ui.tx.send(UiEvent::AnimojiCatalog(faces));
                        }
                        tokio::spawn(async move {
                            let loaded = match handle.transport() {
                                Ok(t) => max_core::assets::animoji_faces(&t).await,
                                Err(e) => Err(e),
                            };
                            let _ = ui.send(match loaded {
                                Ok(faces) => UiEvent::AnimojiCatalog(faces),
                                Err(e) => {
                                    crate::trace::note(&format!("animoji catalog failed: {e}"));
                                    UiEvent::AnimojiFailed(format!(
                                        "Не удалось загрузить анимированные смайлики: {}",
                                        message(&e)
                                    ))
                                }
                            });
                        });
                    }
                    UiCommand::LoadStickers => {
                        if let Some(catalog) = cache.as_ref().and_then(|c| c.stickers_catalog()) {
                            let _ = ui.tx.send(UiEvent::StickerCatalog(catalog));
                        }
                        tokio::spawn(async move {
                            let loaded = match handle.transport() {
                                Ok(t) => max_core::stickers::catalog(&t).await,
                                Err(e) => Err(e),
                            };
                            let _ = ui.send(match loaded {
                                Ok(catalog) => UiEvent::StickerCatalog(catalog),
                                Err(e) => {
                                    crate::trace::note(&format!("sticker catalog failed: {e}"));
                                    UiEvent::StickerFailed(format!(
                                        "Не удалось загрузить стикеры: {}",
                                        message(&e)
                                    ))
                                }
                            });
                        });
                    }
                    UiCommand::SendSticker {
                        chat_id,
                        sticker_id,
                    } => {
                        tokio::spawn(async move {
                            let result = match handle.transport() {
                                Ok(t) => {
                                    max_core::media::send_sticker(
                                        &t, chat_id, sticker_id, now_ms(),
                                    )
                                    .await
                                }
                                Err(e) => Err(e),
                            };
                            let _ = ui.send(match result {
                                Ok(sent) => {
                                    let names =
                                        names.read().unwrap_or_else(PoisonError::into_inner);
                                    UiEvent::MessageAdded {
                                        chat_id,
                                        message: names.row(&sent.message),
                                    }
                                }
                                Err(e) => UiEvent::Notice(format!(
                                    "Не удалось отправить стикер: {}",
                                    message(&e)
                                )),
                            });
                        });
                    }
                    UiCommand::LinkInfo(link) => {
                        tokio::spawn(async move {
                            let card = match handle.transport() {
                                Ok(t) => match messages::link_info(&t, &link).await {
                                    Ok(info) => link_card(&link, &info),
                                    Err(e) => {
                                        crate::trace::note(&format!("link info failed: {e}"));
                                        None
                                    }
                                },
                                Err(e) => {
                                    crate::trace::note(&format!("link info failed: {e}"));
                                    None
                                }
                            };
                            let _ = ui.send(UiEvent::LinkCard { url: link, card });
                        });
                    }
                    UiCommand::SendText {
                        chat_id,
                        text,
                        cid,
                        reply_to,
                        elements,
                    } => {
                        tokio::spawn(async move {
                            let result = match handle.transport() {
                                Ok(t) => {
                                    messages::send_composed(
                                        &t, chat_id, &text, cid, reply_to, &elements,
                                    )
                                    .await
                                }
                                Err(e) => Err(e),
                            };
                            let _ = ui.send(match result {
                                Ok(sent) => {
                                    let names = names.read().unwrap_or_else(PoisonError::into_inner);
                                    let mut row = names.row(&sent.message);
                                    row.cid = Some(cid);
                                    UiEvent::MessageAdded { chat_id, message: row }
                                }
                                Err(e) => UiEvent::SendFailed { chat_id, cid, error: message(&e) },
                            });
                        });
                    }
                    UiCommand::Forward {
                        from_chat_id,
                        message_id,
                        to_chat_id,
                    } => {
                        tokio::spawn(async move {
                            let cid = now_ms();
                            let result = match handle.transport() {
                                Ok(t) => {
                                    messages::forward_message(
                                        &t,
                                        from_chat_id,
                                        message_id,
                                        to_chat_id,
                                        cid,
                                    )
                                    .await
                                }
                                Err(e) => Err(e),
                            };
                            let _ = ui.send(match result {
                                Ok(sent) => {
                                    let names = names.read().unwrap_or_else(PoisonError::into_inner);
                                    UiEvent::MessageAdded {
                                        chat_id: to_chat_id,
                                        message: names.row(&sent.message),
                                    }
                                }
                                Err(e) => {
                                    crate::trace::note(&format!("forward failed: {e}"));
                                    UiEvent::Notice(format!(
                                        "Не удалось переслать сообщение: {}",
                                        message(&e)
                                    ))
                                }
                            });
                        });
                    }
                    UiCommand::EditText { chat_id, message_id, text, elements, attachments } => {
                        tokio::spawn(async move {
                            let result = match handle.transport() {
                                Ok(t) => messages::edit_message(&t, chat_id, message_id, &text, &elements, &attachments).await,
                                Err(e) => Err(e),
                            };
                            let _ = ui.send(match result {
                                Ok(stored) => {
                                    let attachments_omitted = stored.attaches.is_none();
                                    let names = names.read().unwrap_or_else(PoisonError::into_inner);
                                    let mut row = names.row(&stored);
                                    // The answer may leave out the status of a fresh edit.
                                    row.edited = true;
                                    UiEvent::MessageEdited { chat_id, message: row, attachments_omitted }
                                }
                                Err(e) => UiEvent::EditFailed { message_id, error: message(&e) },
                            });
                        });
                    }
                    UiCommand::Delete { chat_id, ids, for_me } => {
                        tokio::spawn(async move {
                            let result = match handle.transport() {
                                Ok(t) => messages::delete(&t, chat_id, &ids, for_me).await,
                                Err(e) => Err(e),
                            };
                            match result {
                                Ok(done) => {
                                    if done.len() < ids.len() {
                                        let _ = ui.send(UiEvent::Notice("Не все сообщения удалось удалить".into()));
                                    }
                                    let _ = ui.send(UiEvent::MessagesDeleted { chat_id, ids: done });
                                }
                                Err(e) => {
                                    let _ = ui.send(UiEvent::Notice(format!("Не удалось удалить: {}", message(&e))));
                                }
                            }
                        });
                    }
                    UiCommand::CreateContact { phone, name } => {
                        tokio::spawn(async move {
                            let result = match handle.transport() {
                                Ok(t) => max_core::contacts::create(&t, &phone, &name).await,
                                Err(e) => Err(e),
                            };
                            let _ = ui.send(match result {
                                Ok(Some(contact)) => {
                                    names
                                        .write()
                                        .unwrap_or_else(PoisonError::into_inner)
                                        .add(std::slice::from_ref(&contact));
                                    UiEvent::ContactAdded {
                                        contact_id: contact.id,
                                        name: contact_name(&contact),
                                        avatar: contact_avatar(&contact),
                                    }
                                }
                                Ok(None) => UiEvent::Notice(
                                    "Сервер не вернул контакт после добавления.".into(),
                                ),
                                Err(e) => UiEvent::Notice(format!(
                                    "Не удалось добавить контакт: {}",
                                    message(&e)
                                )),
                            });
                        });
                    }
                    UiCommand::RenameContact { contact_id, name } => {
                        tokio::spawn(async move {
                            let result = match handle.transport() {
                                Ok(t) => max_core::contacts::rename(&t, contact_id, &name).await,
                                Err(e) => Err(e),
                            };
                            let _ = ui.send(match result {
                                Ok(Some(contact)) => {
                                    let display = contact_name(&contact);
                                    names
                                        .write()
                                        .unwrap_or_else(PoisonError::into_inner)
                                        .rename(contact_id, display.clone());
                                    UiEvent::ContactRenamed {
                                        contact_id,
                                        name: display,
                                    }
                                }
                                Ok(None) => UiEvent::Notice("Сервер не вернул контакт после переименования.".into()),
                                Err(e) => UiEvent::Notice(format!(
                                    "Не удалось переименовать контакт: {}",
                                    message(&e)
                                )),
                            });
                        });
                    }
                    UiCommand::SetContactBlocked { contact_id, blocked } => {
                        tokio::spawn(async move {
                            let result = match handle.transport() {
                                Ok(t) => {
                                    max_core::contacts::set_blocked(&t, contact_id, blocked).await
                                }
                                Err(e) => Err(e),
                            };
                            let _ = ui.send(match result {
                                Ok(_) => UiEvent::ContactBlocked {
                                    contact_id,
                                    blocked,
                                },
                                Err(e) => UiEvent::Notice(format!(
                                    "Не удалось изменить блокировку: {}",
                                    message(&e)
                                )),
                            });
                        });
                    }
                    UiCommand::RenameChat { chat_id, title } => {
                        tokio::spawn(async move {
                            let result = match handle.transport() {
                                Ok(t) => max_core::chats::rename(&t, chat_id, &title).await,
                                Err(e) => Err(e),
                            };
                            let _ = ui.send(match result {
                                Ok(_) => UiEvent::ChatTitles(vec![ChatTitle {
                                    chat_id,
                                    title,
                                    avatar: None,
                                }]),
                                Err(e) => UiEvent::Notice(format!(
                                    "Не удалось переименовать чат: {}",
                                    message(&e)
                                )),
                            });
                        });
                    }
                    UiCommand::CreateGroup { title } => {
                        tokio::spawn(async move {
                            let result = match handle.transport() {
                                Ok(t) => {
                                    max_core::chats::create_group(
                                        &t,
                                        &title,
                                        &[],
                                        max_core::messages::now_ms(),
                                    )
                                    .await
                                }
                                Err(e) => Err(e),
                            };
                            let _ = ui.send(match result {
                                Ok(Some(chat)) => {
                                    let mut row = names
                                        .read()
                                        .unwrap_or_else(PoisonError::into_inner)
                                        .chat_row(&chat);
                                    if row.time == 0 {
                                        row.time = max_core::messages::now_ms();
                                    }
                                    UiEvent::ChatCreated(row)
                                }
                                Ok(None) => UiEvent::Notice(
                                    "Сервер не вернул созданный чат.".into(),
                                ),
                                Err(e) => UiEvent::Notice(format!(
                                    "Не удалось создать группу: {}",
                                    message(&e)
                                )),
                            });
                        });
                    }
                    UiCommand::SearchServer { query } => {
                        tokio::spawn(async move {
                            let result = match handle.transport() {
                                Ok(t) => max_core::search::messages(&t, &query, 20).await,
                                Err(e) => Err(e),
                            };
                            let _ = ui.send(match result {
                                Ok(hits) => {
                                    let names =
                                        names.read().unwrap_or_else(PoisonError::into_inner);
                                    let hits = hits
                                        .into_iter()
                                        .map(|hit| SearchHitRow {
                                            chat_id: hit.chat_id,
                                            chat_title: hit
                                                .chat
                                                .as_ref()
                                                .and_then(|c| c.title.clone())
                                                .unwrap_or_default(),
                                            message: names.row(&hit.message),
                                        })
                                        .collect();
                                    UiEvent::SearchHits { query, hits }
                                }
                                Err(e) => UiEvent::Notice(format!(
                                    "Поиск на сервере не удался: {}",
                                    message(&e)
                                )),
                            });
                        });
                    }
                    UiCommand::SearchInChat {
                        chat_id,
                        query,
                        marker,
                        request,
                        append,
                    } => {
                        tokio::spawn(async move {
                            let result = match handle.transport() {
                                Ok(t) => {
                                    max_core::search::chat_messages(
                                        &t, chat_id, &query, 20, marker,
                                    )
                                    .await
                                }
                                Err(e) => Err(e),
                            };
                            let event = match result {
                                Ok(page) => {
                                    let names =
                                        names.read().unwrap_or_else(PoisonError::into_inner);
                                    let hits = page
                                        .hits
                                        .into_iter()
                                        .map(|hit| SearchHitRow {
                                            chat_id,
                                            chat_title: String::new(),
                                            message: names.row(&hit.message),
                                        })
                                        .collect();
                                    UiEvent::ChatSearch {
                                        chat_id,
                                        query,
                                        request,
                                        append,
                                        hits,
                                        marker: page.marker,
                                        total: page.total,
                                        error: None,
                                    }
                                }
                                Err(e) => UiEvent::ChatSearch {
                                    chat_id,
                                    query,
                                    request,
                                    append,
                                    hits: Vec::new(),
                                    marker: None,
                                    total: None,
                                    error: Some(format!(
                                        "Не удалось выполнить поиск: {}",
                                        message(&e)
                                    )),
                                },
                            };
                            let _ = ui.send(event);
                        });
                    }
                    UiCommand::SearchPublic { query } => {
                        tokio::spawn(async move {
                            let result = match handle.transport() {
                                Ok(t) => max_core::search::public(&t, &query, 20).await,
                                Err(e) => Err(e),
                            };
                            let _ = ui.send(match result {
                                Ok(found) => {
                                    let hits = found
                                        .into_iter()
                                        .filter_map(|hit| {
                                            if let Some(chat) = hit.chat {
                                                let title = chat
                                                    .title
                                                    .clone()
                                                    .filter(|t| !t.is_empty())
                                                    .unwrap_or_else(|| "Публичный чат".into());
                                                let subtitle = match chat.type_.as_str() {
                                                    "CHANNEL" => "Публичный канал",
                                                    "CHAT" => "Публичная группа",
                                                    _ => "Публичный чат",
                                                };
                                                return Some(PublicHitRow {
                                                    title,
                                                    subtitle: subtitle.into(),
                                                    link: chat
                                                        .link
                                                        .clone()
                                                        .filter(|link| !link.is_empty()),
                                                    contact_id: None,
                                                    avatar: chat
                                                        .base_icon_url
                                                        .clone()
                                                        .filter(|url| !url.is_empty()),
                                                });
                                            }
                                            let contact = hit.contact?;
                                            Some(PublicHitRow {
                                                title: contact_name(&contact),
                                                subtitle: "Человек".into(),
                                                link: None,
                                                contact_id: Some(contact.id),
                                                avatar: contact_avatar(&contact),
                                            })
                                        })
                                        .collect();
                                    UiEvent::PublicHits { query, hits }
                                }
                                Err(e) => UiEvent::Notice(format!(
                                    "Публичный поиск не удался: {}",
                                    message(&e)
                                )),
                            });
                        });
                    }
                    UiCommand::JoinChat { link } => {
                        tokio::spawn(async move {
                            let result = match handle.transport() {
                                Ok(t) => max_core::chats::join(&t, &link).await,
                                Err(e) => Err(e),
                            };
                            let _ = ui.send(match result {
                                Ok(Some(chat)) => {
                                    let mut row = names
                                        .read()
                                        .unwrap_or_else(PoisonError::into_inner)
                                        .chat_row(&chat);
                                    if row.time == 0 {
                                        row.time = max_core::messages::now_ms();
                                    }
                                    UiEvent::ChatCreated(row)
                                }
                                Ok(None) => UiEvent::Notice(
                                    "Сервер не вернул чат после вступления.".into(),
                                ),
                                Err(e) => UiEvent::Notice(format!(
                                    "Не удалось вступить в чат: {}",
                                    message(&e)
                                )),
                            });
                        });
                    }
                    UiCommand::AddContact { contact_id } => {
                        tokio::spawn(async move {
                            let result = match handle.transport() {
                                Ok(t) => max_core::contacts::add(&t, contact_id).await,
                                Err(e) => Err(e),
                            };
                            let _ = ui.send(match result {
                                Ok(Some(contact)) => {
                                    names
                                        .write()
                                        .unwrap_or_else(PoisonError::into_inner)
                                        .add(std::slice::from_ref(&contact));
                                    UiEvent::ContactAdded {
                                        contact_id: contact.id,
                                        name: contact_name(&contact),
                                        avatar: contact_avatar(&contact),
                                    }
                                }
                                Ok(None) => UiEvent::Notice(
                                    "Сервер не вернул контакт после добавления.".into(),
                                ),
                                Err(e) => UiEvent::Notice(format!(
                                    "Не удалось добавить контакт: {}",
                                    message(&e)
                                )),
                            });
                        });
                    }
                    UiCommand::FindPhone { phone } => {
                        tokio::spawn(async move {
                            let result = match handle.transport() {
                                Ok(t) => max_core::contacts::by_phone(&t, &phone).await,
                                Err(e) => Err(e),
                            };
                            let _ = ui.send(match result {
                                Ok(Some(contact)) => {
                                    names
                                        .write()
                                        .unwrap_or_else(PoisonError::into_inner)
                                        .add(std::slice::from_ref(&contact));
                                    UiEvent::PhoneFound {
                                        contact_id: contact.id,
                                        name: contact_name(&contact),
                                        avatar: contact_avatar(&contact),
                                    }
                                }
                                Ok(None) => UiEvent::Notice(
                                    "По этому номеру никого не нашли.".into(),
                                ),
                                Err(e) => UiEvent::Notice(format!(
                                    "Не удалось найти по номеру: {}",
                                    message(&e)
                                )),
                            });
                        });
                    }
                    UiCommand::JumpToMessage { chat_id, time } => {
                        tokio::spawn(async move {
                            let result = match handle.transport() {
                                Ok(t) => {
                                    max_core::messages::history_around(
                                        &t,
                                        chat_id,
                                        time,
                                        30,
                                        20,
                                    )
                                    .await
                                }
                                Err(e) => Err(e),
                            };
                            let _ = ui.send(match result {
                                Ok(messages) => {
                                    let names =
                                        names.read().unwrap_or_else(PoisonError::into_inner);
                                    let messages = messages.iter().map(|m| names.row(m)).collect();
                                    UiEvent::Jumped { chat_id, messages }
                                }
                                Err(e) => UiEvent::Notice(format!(
                                    "Не удалось открыть сообщение: {}",
                                    message(&e)
                                )),
                            });
                        });
                    }
                    UiCommand::AddMember { chat_id, user_id } => {
                        tokio::spawn(async move {
                            let result = match handle.transport() {
                                Ok(t) => {
                                    match max_core::chats::add_members(&t, chat_id, &[user_id]).await
                                    {
                                        Ok(_) => {
                                            max_core::chats::members(&t, chat_id, 50).await
                                        }
                                        Err(e) => Err(e),
                                    }
                                }
                                Err(e) => Err(e),
                            };
                            let _ = ui.send(match result {
                                Ok(members) => UiEvent::Members {
                                    chat_id,
                                    members: member_rows(members),
                                },
                                Err(e) => UiEvent::Notice(format!(
                                    "Не удалось добавить участника: {}",
                                    message(&e)
                                )),
                            });
                        });
                    }
                    UiCommand::SetAdmin {
                        chat_id,
                        user_id,
                        admin,
                    } => {
                        tokio::spawn(async move {
                            let result = match handle.transport() {
                                Ok(t) => {
                                    match max_core::chats::set_admin(
                                        &t, chat_id, user_id, admin,
                                    )
                                    .await
                                    {
                                        Ok(_) => {
                                            max_core::chats::members(&t, chat_id, 50).await
                                        }
                                        Err(e) => Err(e),
                                    }
                                }
                                Err(e) => Err(e),
                            };
                            let _ = ui.send(match result {
                                Ok(members) => UiEvent::Members {
                                    chat_id,
                                    members: member_rows(members),
                                },
                                Err(e) => UiEvent::Notice(format!(
                                    "Не удалось изменить права: {}",
                                    message(&e)
                                )),
                            });
                        });
                    }
                    UiCommand::RemoveMember { chat_id, user_id } => {
                        tokio::spawn(async move {
                            let result = match handle.transport() {
                                Ok(t) => {
                                    match max_core::chats::remove_members(&t, chat_id, &[user_id])
                                        .await
                                    {
                                        Ok(_) => {
                                            max_core::chats::members(&t, chat_id, 50).await
                                        }
                                        Err(e) => Err(e),
                                    }
                                }
                                Err(e) => Err(e),
                            };
                            let _ = ui.send(match result {
                                Ok(members) => UiEvent::Members {
                                    chat_id,
                                    members: member_rows(members),
                                },
                                Err(e) => UiEvent::Notice(format!(
                                    "Не удалось удалить участника: {}",
                                    message(&e)
                                )),
                            });
                        });
                    }
                    UiCommand::LoadMembers { chat_id } => {
                        tokio::spawn(async move {
                            let result = match handle.transport() {
                                Ok(t) => max_core::chats::members(&t, chat_id, 50).await,
                                Err(e) => Err(e),
                            };
                            let _ = ui.send(match result {
                                Ok(members) => UiEvent::Members {
                                    chat_id,
                                    members: member_rows(members),
                                },
                                Err(e) => UiEvent::Notice(format!(
                                    "Не удалось загрузить участников: {}",
                                    message(&e)
                                )),
                            });
                        });
                    }
                    UiCommand::LoadInviteLinks { chat_id, channel } => {
                        tokio::spawn(async move {
                            let result = match handle.transport() {
                                Ok(t) => {
                                    max_core::chats::invite_links(&t, chat_id, channel).await
                                }
                                Err(e) => Err(e),
                            };
                            let _ = ui.send(match result {
                                Ok(links) => UiEvent::InviteLinks {
                                    chat_id,
                                    links: links.into_iter().map(invite_link_row).collect(),
                                },
                                Err(e) => UiEvent::Notice(format!(
                                    "Не удалось загрузить ссылки: {}",
                                    message(&e)
                                )),
                            });
                        });
                    }
                    UiCommand::CreateInviteLink { chat_id, channel } => {
                        tokio::spawn(async move {
                            let result = match handle.transport() {
                                Ok(t) => {
                                    max_core::chats::create_invite_link(
                                        &t, chat_id, channel, None,
                                    )
                                    .await
                                }
                                Err(e) => Err(e),
                            };
                            let _ = ui.send(match result {
                                Ok(link) => UiEvent::InviteLinkCreated {
                                    chat_id,
                                    link: invite_link_row(link),
                                },
                                Err(e) => UiEvent::Notice(format!(
                                    "Не удалось создать ссылку: {}",
                                    message(&e)
                                )),
                            });
                        });
                    }
                    UiCommand::DeleteInviteLink {
                        chat_id,
                        channel,
                        link_id,
                    } => {
                        tokio::spawn(async move {
                            let result = match handle.transport() {
                                Ok(t) => {
                                    max_core::chats::delete_invite_links(
                                        &t,
                                        chat_id,
                                        channel,
                                        &[link_id],
                                    )
                                    .await
                                }
                                Err(e) => Err(e),
                            };
                            let _ = ui.send(match result {
                                Ok(_) => UiEvent::InviteLinkDeleted { chat_id, link_id },
                                Err(e) => UiEvent::Notice(format!(
                                    "Не удалось удалить ссылку: {}",
                                    message(&e)
                                )),
                            });
                        });
                    }
                    UiCommand::SaveProfile {
                        first_name,
                        last_name,
                        description,
                    } => {
                        tokio::spawn(async move {
                            let result = async {
                                let t = handle.transport()?;
                                max_core::account::update_profile(
                                    &t,
                                    Some(first_name),
                                    Some(last_name),
                                    Some(description),
                                )
                                .await
                            }
                            .await;
                            let _ = ui.send(match result {
                                Ok(profile) => UiEvent::ProfileSaved(own_profile_from_contact(
                                    &profile.contact,
                                )),
                                Err(e) => UiEvent::ProfileSaveFailed(message(&e)),
                            });
                        });
                    }
                    UiCommand::LoadSessions => {
                        tokio::spawn(async move {
                            let result = match handle.transport() {
                                Ok(t) => max_core::account::sessions(&t).await,
                                Err(e) => Err(e),
                            };
                            let _ = ui.send(match result {
                                Ok(list) => UiEvent::Sessions(session_rows(&list)),
                                Err(e) => UiEvent::SessionsFailed(message(&e)),
                            });
                        });
                    }
                    UiCommand::CloseOtherSessions => {
                        tokio::spawn(async move {
                            let result = async {
                                handle.close_other_sessions().await?;
                                max_core::account::sessions(&handle.transport()?).await
                            }
                            .await;
                            match result {
                                Ok(list) => {
                                    let _ = ui.send(UiEvent::Sessions(session_rows(&list)));
                                    let _ = ui.send(UiEvent::Notice("Другие сеансы завершены".into()));
                                }
                                Err(e) => {
                                    let _ = ui.send(UiEvent::SessionsFailed(message(&e)));
                                }
                            }
                        });
                    }
                    UiCommand::Typing { chat_id } => {
                        tokio::spawn(async move {
                            if let Ok(t) = handle.transport()
                                && let Err(e) = max_core::events::send_typing(&t, chat_id, max_core::events::TYPING_TEXT).await
                            {
                                crate::trace::note(&format!("typing failed: {e}"));
                            }
                        });
                    }
                    UiCommand::Logout => {
                        if let Err(e) = handle.logout().await {
                            let _ = ui.send(UiEvent::SessionsFailed(format!("Не удалось выйти: {}", message(&e))));
                            continue;
                        }
                        videos.cancel_all();
                        let _ = ui.send(UiEvent::LoggedOut);
                        return Ok(true);
                    }
                    _ => {}
                }
            }
        }
    }
    handle.stop();
    Ok(false)
}

type FileWaiters = std::collections::HashMap<i64, tokio::sync::oneshot::Sender<Option<String>>>;

/// Upload staged files one after another (so several files never sit in RAM at once),
/// clean up clipboard temp files and send them as one message with `text` and `reply_to`.
struct AttachmentSendBatch {
    files: Vec<OutgoingFileSpec>,
    text: String,
    reply_to: Option<i64>,
    elements: Vec<max_proto::schema::types::MessageElement>,
    cid: i64,
}

async fn send_attachments(
    handle: &max_core::SupervisorHandle,
    http: &Http,
    waiters: &std::sync::Mutex<FileWaiters>,
    chat_id: i64,
    batch: AttachmentSendBatch,
) -> Result<messages::SendResponse, String> {
    let AttachmentSendBatch {
        files,
        text,
        reply_to,
        elements,
        cid,
    } = batch;
    if files.is_empty() {
        return Err("нет вложений для отправки".into());
    }
    // Temp files from the clipboard stay on disk until the whole send finishes so
    // the pending bubble's `local-file://` preview never races with deletion.
    let cleanup_temp = |files: &[OutgoingFileSpec]| {
        let temp: Vec<PathBuf> = files
            .iter()
            .filter(|f| f.temp)
            .map(|f| f.path.clone())
            .collect();
        tokio::spawn(async move {
            for path in temp {
                let _ = tokio::fs::remove_file(path).await;
            }
        });
    };
    let mut attachments = Vec::with_capacity(files.len());
    for spec in &files {
        match upload_one_attachment(handle, http, waiters, &spec.path).await {
            Ok(attachment) => attachments.push(attachment),
            Err(e) => {
                cleanup_temp(&files);
                return Err(e);
            }
        }
    }
    let result = match handle.transport() {
        Ok(t) => {
            let caption = (!text.trim().is_empty()).then_some(text.as_str());
            media::send_attachments(&t, chat_id, &attachments, caption, reply_to, &elements, cid)
                .await
                .map_err(|e| message(&e))
        }
        Err(e) => Err(message(&e)),
    };
    cleanup_temp(&files);
    result
}

/// Upload one file from disk: raster photos as photos, anything else as a file after
/// the server's NOTIF_ATTACH.
async fn upload_one_attachment(
    handle: &max_core::SupervisorHandle,
    http: &Http,
    waiters: &std::sync::Mutex<FileWaiters>,
    path: &std::path::Path,
) -> Result<OutgoingAttachment, String> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".into());
    let size = tokio::fs::metadata(path)
        .await
        .map_err(|e| format!("{name}: {e}"))?
        .len();
    if size > crate::attachments::MAX_UPLOAD_BYTES {
        return Err(format!("{name}: файл больше 2 ГБ"));
    }
    let data = bytes::Bytes::from(
        tokio::fs::read(path)
            .await
            .map_err(|e| format!("{name}: {e}"))?,
    );
    let t = handle.transport().map_err(|e| message(&e))?;
    if crate::attachments::looks_like_photo(&name, &data) {
        let mime = crate::attachments::photo_mime_for(&name, &data);
        let token = media::upload_photo(&t, http, data, &name, mime)
            .await
            .map_err(|e| format!("{name}: {}", message(&e)))?;
        Ok(OutgoingAttachment::Photo { token })
    } else {
        // Register before the upload so a fast NOTIF_ATTACH is not missed.
        let (tx, rx) = tokio::sync::oneshot::channel();
        let file_id = media::upload_file(&t, http, data, &name)
            .await
            .map_err(|e| format!("{name}: {}", message(&e)))?;
        waiters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(file_id, tx);
        match tokio::time::timeout(Duration::from_secs(120), rx).await {
            Ok(Ok(None)) => {}
            Ok(Ok(Some(error))) => return Err(format!("сервер не принял файл {name}: {error}")),
            Ok(Err(_)) | Err(_) => {
                waiters
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&file_id);
                return Err(format!("сервер не подтвердил файл {name}"));
            }
        }
        Ok(OutgoingAttachment::File { file_id })
    }
}

/// Read a voice file, upload it and send it as an `AUDIO` message.
async fn send_voice_file(
    handle: &max_core::SupervisorHandle,
    http: &Http,
    chat_id: i64,
    path: &std::path::Path,
    cid: i64,
) -> Result<messages::SendResponse, String> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "voice.m4a".into());
    let size = tokio::fs::metadata(path)
        .await
        .map_err(|e| e.to_string())?
        .len();
    if size > crate::attachments::MAX_UPLOAD_BYTES {
        return Err(format!("{name}: файл больше 2 ГБ"));
    }
    let duration = crate::audio::duration_ms(path);
    let data = bytes::Bytes::from(tokio::fs::read(path).await.map_err(|e| e.to_string())?);
    let t = handle.transport().map_err(|e| message(&e))?;
    let token = media::upload_voice(&t, http, data, &name)
        .await
        .map_err(|e| message(&e))?;
    media::send_voice(&t, chat_id, &token, duration, cid)
        .await
        .map_err(|e| message(&e))
}

/// Where saved media goes: the configured XDG/system Downloads folder, otherwise
/// `~/Downloads` (the XDG user-dirs default), and only then a fallback under the
/// local data dir — never a silent write into a volatile temp path.
fn download_dir() -> std::path::PathBuf {
    if let Some(dir) = dirs::download_dir() {
        return dir;
    }
    if let Some(home) = dirs::home_dir() {
        return home.join("Downloads");
    }
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("Maxly")
        .join("Downloads")
}

/// Save bytes into Downloads under a sanitized name that never overwrites another
/// file (atomic exclusive creation; partial files are removed on write errors).
pub fn save_download(name: &str, bytes: &[u8]) -> std::io::Result<std::path::PathBuf> {
    crate::attachments::save_unique_in(&download_dir(), name, |file| {
        std::io::Write::write_all(file, bytes)
    })
}

/// Copy an existing local file (such as a cached video with a hash name and no
/// extension) into Downloads under `stem` plus `.mp4`.
pub fn save_file_copy(stem: &str, src: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
    let name = format!("{stem}.mp4");
    crate::attachments::copy_unique_in(&download_dir(), &name, src)
}

/// Who is who, for message rows: our id and contact names from the last LOGIN.
#[derive(Debug, Default)]
pub struct Names {
    me: i64,
    contacts: BTreeMap<i64, String>,
    /// Profile photo addresses (`baseUrl`) of the people above that have one.
    avatars: BTreeMap<i64, String>,
    /// Users whose options carry `BOT`, so their dialogs count as bots.
    bots: BTreeSet<i64>,
}

impl Names {
    /// From the initial sync.
    pub fn from_login(login: &LoginResponse) -> Names {
        let mut contacts: BTreeMap<i64, String> = login
            .contacts
            .iter()
            .map(|c| (c.id, contact_name(c)))
            .collect();
        contacts.insert(
            login.profile.contact.id,
            contact_name(&login.profile.contact),
        );
        let avatars = login
            .contacts
            .iter()
            .chain(std::iter::once(&login.profile.contact))
            .filter_map(|c| contact_avatar(c).map(|url| (c.id, url)))
            .collect();
        let bots = login
            .contacts
            .iter()
            .chain(std::iter::once(&login.profile.contact))
            .filter(|c| contact_is_bot(c))
            .map(|c| c.id)
            .collect();
        Names {
            me: login.profile.contact.id,
            contacts,
            avatars,
            bots,
        }
    }

    /// Ids among `ids` with no known name, each once.
    pub fn missing(&self, ids: impl IntoIterator<Item = i64>) -> Vec<i64> {
        let mut out: Vec<i64> = ids
            .into_iter()
            .filter(|id| *id != 0 && !self.contacts.contains_key(id))
            .collect();
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Learn names from `CONTACT_INFO`.
    pub fn add(&mut self, contacts: &[Contact]) {
        for c in contacts {
            self.contacts.insert(c.id, contact_name(c));
            if let Some(url) = contact_avatar(c) {
                self.avatars.insert(c.id, url);
            }
            // A reply without `options` says nothing about the bot flag; keep what we knew.
            if c.options.is_some() {
                if contact_is_bot(c) {
                    self.bots.insert(c.id);
                } else {
                    self.bots.remove(&c.id);
                }
            }
        }
    }

    /// Bot flags for dialogs given as (chat id, peer id).
    pub fn bot_flags(&self, peers: &[(i64, i64)]) -> Vec<(i64, bool)> {
        peers
            .iter()
            .map(|(chat, peer)| (*chat, self.bots.contains(peer)))
            .collect()
    }

    /// Known names of group preview authors given as (chat id, user id).
    pub fn preview_senders(&self, senders: &[(i64, i64)]) -> Vec<(i64, String)> {
        senders
            .iter()
            .filter_map(|(chat, user)| self.contacts.get(user).map(|name| (*chat, name.clone())))
            .collect()
    }

    /// Replace the display name of a contact after a rename.
    pub fn rename(&mut self, contact_id: i64, name: String) {
        self.contacts.insert(contact_id, name);
    }

    /// Everyone we know a name for except ourselves, by name; `peers` (chat id, peer id) gives
    /// the dialog to open for a contact.
    pub fn contact_rows(&self, peers: &[(i64, i64)]) -> Vec<ContactRow> {
        let mut rows: Vec<ContactRow> = self
            .contacts
            .iter()
            .filter(|(id, _)| **id != self.me)
            .map(|(id, name)| ContactRow {
                id: *id,
                name: name.clone(),
                chat_id: peers.iter().find(|(_, p)| p == id).map(|(c, _)| *c),
                avatar: self.avatars.get(id).cloned(),
                blocked: false,
            })
            .collect();
        rows.sort_by_key(|r| r.name.to_lowercase());
        rows
    }

    /// Known titles and photos for dialogs given as (chat id, peer id).
    pub fn titles(&self, peers: &[(i64, i64)]) -> Vec<ChatTitle> {
        peers
            .iter()
            .filter_map(|(chat, peer)| {
                self.contacts.get(peer).map(|n| ChatTitle {
                    chat_id: *chat,
                    title: n.clone(),
                    avatar: self.avatars.get(peer).cloned(),
                })
            })
            .collect()
    }

    /// What a server event means for the UI; `None` for our own typing and marks we ignore.
    pub fn ui_event(&self, event: max_core::events::ServerEvent) -> Option<UiEvent> {
        use max_core::events::ServerEvent as E;
        Some(match event {
            E::Message(new) => match new.post_id {
                // A comment on a channel post is not a post of the channel itself.
                Some(post_id) => UiEvent::CommentPushed {
                    chat_id: new.chat_id,
                    post_id,
                    message: self.row(&new.message),
                },
                None => UiEvent::MessageAdded {
                    chat_id: new.chat_id,
                    message: self.row(&new.message),
                },
            },
            E::Edited {
                chat_id,
                post_id,
                message,
            } => match post_id {
                Some(post_id) => UiEvent::CommentEditedPushed {
                    chat_id,
                    post_id,
                    message: self.row(&message),
                },
                None => UiEvent::MessageEdited {
                    chat_id,
                    attachments_omitted: message.attaches.is_none(),
                    message: self.row(&message),
                },
            },
            E::Deleted {
                chat_id,
                post_id,
                message_ids,
            } => match post_id {
                Some(post_id) => UiEvent::CommentsRemoved {
                    chat_id,
                    post_id,
                    ids: message_ids,
                },
                None => UiEvent::MessagesDeleted {
                    chat_id,
                    ids: message_ids,
                },
            },
            E::DeletedRange {
                chat_id,
                post_id: None,
                from,
                to,
            } => UiEvent::MessagesDeletedRange { chat_id, from, to },
            // A range deletion of comments must never clear posts of the channel.
            E::DeletedRange {
                post_id: Some(_), ..
            } => return None,
            E::Typing {
                chat_id, user_id, ..
            } if user_id != self.me => UiEvent::Typing {
                chat_id,
                who: self.contacts.get(&user_id).cloned().unwrap_or_default(),
            },
            E::Typing { .. } => return None,
            E::Mark {
                chat_id,
                user_id,
                unread,
                ..
            } if user_id == self.me => UiEvent::ReadElsewhere {
                chat_id,
                unread: unread.unwrap_or(0),
            },
            E::Mark { chat_id, mark, .. } => UiEvent::PeerRead { chat_id, mark },
            E::Chat(chat) => UiEvent::ChatChanged(self.chat_row(&chat)),
            E::Reactions {
                chat_id,
                message_id,
                info,
                known_yours,
            } => UiEvent::Reactions {
                chat_id,
                message_id,
                info,
                known_yours,
            },
            E::Transcription {
                chat_id,
                message_id,
                text,
                status,
                ..
            } => UiEvent::Transcription {
                chat_id,
                message_id,
                text,
                status,
            },
        })
    }

    /// A chat list row, with names known so far.
    pub fn chat_row(&self, chat: &Chat) -> ChatRow {
        let peer = |id: i64| {
            (
                self.contacts.get(&id).cloned(),
                self.avatars.get(&id).cloned(),
                self.bots.contains(&id),
            )
        };
        chat_row_with(chat, self.me, peer)
    }

    /// A history row for a message. Channel posts have no sender: not ours, no name. A
    /// forwarded message shows the original's text and attachments; a reply quotes the message
    /// it answers.
    pub fn row(&self, m: &messages::Message) -> MessageRow {
        let link = m.link.as_deref();
        let forward = link.filter(|l| l.type_ == messages::LINK_FORWARD);
        let reply = link.filter(|l| l.type_ == messages::LINK_REPLY);
        let (text, mut marks, attachments) = match forward {
            Some(l) => {
                let (outer, outer_marks) = marked_text(m);
                let (inner, inner_marks) = marked_text(&l.message);
                let (text, marks) = match (outer.is_empty(), inner.is_empty()) {
                    (true, _) => (inner, inner_marks),
                    (false, true) => (outer, outer_marks),
                    (false, false) => {
                        let mut marks = outer_marks;
                        marks.extend(rich::shift(inner_marks, outer.len() + 2));
                        (format!("{outer}\n\n{inner}"), marks)
                    }
                };
                let mut attachments = media::attachments(m);
                attachments.extend(media::attachments(&l.message));
                (text, marks, attachments)
            }
            None => {
                let (text, marks) = marked_text(m);
                (text, marks, media::attachments(m))
            }
        };
        let found = rich::autolinks(&text, &marks);
        marks.extend(found);
        MessageRow {
            id: m.id,
            cid: m.cid,
            out: m.sender == Some(self.me),
            sender: self.name(m.sender),
            text,
            time: m.time,
            delivery: Delivery::Sent,
            attachments,
            edited: m.status.as_deref() == Some(max_core::events::EDITED),
            reply: reply.map(|l| Quote {
                id: l.message.id,
                sender: self.name(l.message.sender),
                text: one_line(&message_text(&l.message)),
            }),
            reactions: m
                .reaction_info
                .as_ref()
                .map(|info| reaction_counts(info, None))
                .unwrap_or_default(),
            forwarded: forward.map(|l| {
                l.chat_name
                    .clone()
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| self.name(l.message.sender))
            }),
            marks,
            views: m.stats.as_ref().and_then(|s| s.views),
            comments_count: m.comments_info.as_ref().map(|c| c.total_count),
        }
    }

    /// A sender's name: empty for none (channel posts), the id while it is unknown.
    fn name(&self, id: Option<i64>) -> String {
        id.map_or_else(String::new, |id| {
            self.contacts
                .get(&id)
                .cloned()
                .unwrap_or_else(|| format!("id {id}"))
        })
    }
}

/// Everyone a message row names: the sender and the author of a quoted or forwarded message.
pub fn sender_ids(m: &messages::Message) -> impl Iterator<Item = i64> + '_ {
    m.sender
        .into_iter()
        .chain(m.link.as_ref().and_then(|l| l.message.sender))
}

/// A card for a `max.ru` link, from [`messages::link_info`]. `None` when the answer names nothing.
fn link_card(link: &str, info: &messages::LinkInfo) -> Option<Attachment> {
    if let Some(chat) = &info.chat {
        let title = chat
            .title
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Чат".into());
        let description = chat
            .description
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| {
                chat.participants_count.map(|n| {
                    let word = if chat.type_ == "CHANNEL" {
                        plural(n, "подписчик", "подписчика", "подписчиков")
                    } else {
                        plural(n, "участник", "участника", "участников")
                    };
                    format!("{} {word}", group_digits(n))
                })
            })
            .unwrap_or_default();
        return Some(share_card(
            chat.link.clone().filter(|s| !s.is_empty()),
            link,
            title,
            description,
            chat.base_icon_url.clone(),
        ));
    }
    if let Some(user) = &info.user {
        return Some(share_card(
            user.contact.link.clone().filter(|s| !s.is_empty()),
            link,
            contact_name(&user.contact),
            user.summary
                .clone()
                .or(user.contact.description.clone())
                .unwrap_or_default(),
            user.contact.base_url.clone(),
        ));
    }
    let post = info.post.as_ref().or(info.message.as_ref());
    if let Some(message) = post {
        let text = one_line(message.text.as_deref().unwrap_or(""));
        if !text.is_empty() {
            return Some(share_card(
                None,
                link,
                if info.post.is_some() {
                    "Пост".into()
                } else {
                    "Сообщение".into()
                },
                brief(&text),
                None,
            ));
        }
    }
    if let Some(set) = &info.sticker_set
        && !set.name.is_empty()
    {
        return Some(share_card(
            Some(set.link.clone()).filter(|s| !s.is_empty()),
            link,
            set.name.clone(),
            "Набор стикеров".into(),
            Some(set.icon_url.clone()).filter(|s| !s.is_empty()),
        ));
    }
    if let Some(call) = &info.video_conference {
        let title = call
            .call_name
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Звонок".into());
        let description = call
            .participants_count
            .map(|n| {
                let n = i64::from(n);
                format!(
                    "{} {}",
                    group_digits(n),
                    plural(n, "участник", "участника", "участников")
                )
            })
            .unwrap_or_default();
        return Some(share_card(
            Some(call.join_link.clone()).filter(|s| !s.is_empty()),
            link,
            title,
            description,
            None,
        ));
    }
    None
}

fn share_card(
    own_link: Option<String>,
    asked: &str,
    title: String,
    description: String,
    image: Option<String>,
) -> Attachment {
    Attachment::Share {
        url: own_link.unwrap_or_else(|| asked.to_string()),
        title,
        description,
        host: "max.ru".into(),
        image: image.filter(|u| !u.is_empty()),
        sensitive: false,
    }
}

/// One line, cut so a card stays a card.
fn brief(text: &str) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(180).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

/// What an attachment kind is called in the chat list and history.
pub fn attachment_label(kind: &str) -> &'static str {
    match kind {
        "PHOTO" => "Фото",
        "VIDEO" => "Видео",
        "FILE" => "Файл",
        "STICKER" => "Стикер",
        "AUDIO" => "Голосовое сообщение",
        "CONTACT" => "Контакт",
        "LOCATION" => "Геопозиция",
        "POLL" => "Опрос",
        "SHARE" => "Ссылка",
        "CONTROL" => "Служебное сообщение",
        _ => "Вложение",
    }
}

/// [`bubble_text`] with the message's formatting elements as marks over it (moved past the
/// attachment labels put in front of the text).
pub fn marked_text(m: &messages::Message) -> (String, Vec<rich::Mark>) {
    let text = bubble_text(m);
    let raw = m.text.as_deref().unwrap_or("");
    if raw.is_empty() || !text.ends_with(raw) {
        return (text, Vec::new());
    }
    let marks = rich::shift(
        element_marks(raw, m.elements.as_deref().unwrap_or(&[])),
        text.len() - raw.len(),
    );
    (text, marks)
}

/// Marks for `elements` over `text` itself (no attachment label in front).
pub fn element_marks(
    text: &str,
    elements: &[max_proto::schema::types::MessageElement],
) -> Vec<rich::Mark> {
    rich::from_elements(
        text,
        elements.iter().map(|e| rich::Element {
            kind: e.type_.as_str(),
            from: e.from.map_or(0, i64::from),
            length: e.length.map_or(0, i64::from),
            url: e.attributes.as_ref().and_then(|a| {
                if e.type_ == "ANIMOJI" {
                    a.animoji_lottie_url.as_deref()
                } else {
                    a.url.as_deref()
                }
            }),
        }),
    )
}

/// The text shown inside a bubble: photos, files and stickers are drawn, so only the other
/// attachment kinds get a label.
pub fn bubble_text(m: &messages::Message) -> String {
    let text = m.text.clone().unwrap_or_default();
    let labels: Vec<&'static str> = media::attachments(m)
        .iter()
        .filter_map(|a| match a {
            Attachment::Other { kind } => Some(attachment_label(kind)),
            _ => None,
        })
        .collect();
    match (text.is_empty(), labels.is_empty()) {
        (_, true) => text,
        (false, false) => format!("[{}] {text}", labels.join(", ")),
        (true, false) => format!("[{}]", labels.join(", ")),
    }
}

/// The text of a message, or what its attachments are; a forwarded message without its own
/// text gives the original's.
pub fn message_text(m: &messages::Message) -> String {
    let text = m.text.clone().unwrap_or_default();
    if text.is_empty()
        && m.attaches.as_ref().is_none_or(Vec::is_empty)
        && let Some(l) = m.link.as_deref()
        && l.type_ == messages::LINK_FORWARD
    {
        return message_text(&l.message);
    }
    let attaches: Vec<&'static str> = m
        .attaches
        .iter()
        .flatten()
        .filter_map(|a| {
            let kind =
                a.0.as_map()
                    .and_then(|map| map.iter().find(|(k, _)| k.as_str() == Some("_type")))
                    .and_then(|(_, v)| v.as_str())
                    .unwrap_or("");
            // A link card is drawn on its own; the message text stays as it was written.
            if kind.is_empty() || (kind == "SHARE" && !text.is_empty()) {
                return None;
            }
            Some(attachment_label(kind))
        })
        .collect();
    match (text.is_empty(), attaches.is_empty()) {
        (false, true) => text,
        (false, false) => format!("[{}] {text}", attaches.join(", ")),
        (true, false) => format!("[{}]", attaches.join(", ")),
        (true, true) => String::new(),
    }
}

enum Mode {
    Qr,
    Phone,
    Code { phone: String, request: CodeRequest },
}

/// Run QR or phone login, as the user switches between them, until a login token comes back.
async fn login(
    session: &Session,
    ui: &UiSink,
    commands: &mut UnboundedReceiver<UiCommand>,
    language: &str,
) -> Result<zeroize::Zeroizing<String>, String> {
    let mut mode = Mode::Qr;
    loop {
        let step = match mode {
            Mode::Qr => match qr_round(session, ui, commands).await? {
                QrOutcome::Step(step) => step,
                QrOutcome::UsePhone => {
                    let _ = ui.send(UiEvent::AskPhone { error: None });
                    mode = Mode::Phone;
                    continue;
                }
            },
            Mode::Phone => match commands.recv().await.ok_or("the window was closed")? {
                UiCommand::UseQr => {
                    mode = Mode::Qr;
                    continue;
                }
                UiCommand::Phone(phone) => {
                    match session.request_code(&phone, Some(language), false).await {
                        Ok(request) => {
                            ask_code(ui, &phone, &request, None);
                            mode = Mode::Code { phone, request };
                            continue;
                        }
                        Err(e) => {
                            let _ = ui.send(UiEvent::AskPhone {
                                error: Some(message(&e)),
                            });
                            continue;
                        }
                    }
                }
                _ => continue,
            },
            Mode::Code { phone, request } => {
                match commands.recv().await.ok_or("the window was closed")? {
                    UiCommand::UseQr => {
                        mode = Mode::Qr;
                        continue;
                    }
                    UiCommand::UsePhone => {
                        let _ = ui.send(UiEvent::AskPhone { error: None });
                        mode = Mode::Phone;
                        continue;
                    }
                    UiCommand::Resend => {
                        let request = match session.request_code(&phone, Some(language), true).await
                        {
                            Ok(fresh) => {
                                ask_code(ui, &phone, &fresh, None);
                                fresh
                            }
                            Err(e) => {
                                ask_code(ui, &phone, &request, Some(message(&e)));
                                request
                            }
                        };
                        mode = Mode::Code { phone, request };
                        continue;
                    }
                    UiCommand::Code(code) => match session.confirm_code(&request, &code).await {
                        Ok(step) => step,
                        Err(e) => {
                            ask_code(ui, &phone, &request, Some(message(&e)));
                            mode = Mode::Code { phone, request };
                            continue;
                        }
                    },
                    _ => {
                        mode = Mode::Code { phone, request };
                        continue;
                    }
                }
            }
        };
        match finish(session, ui, commands, step).await? {
            Some(token) => return Ok(token),
            None => mode = Mode::Qr,
        }
    }
}

fn ask_code(ui: &UiSink, phone: &str, request: &CodeRequest, error: Option<String>) {
    let _ = ui.send(UiEvent::AskCode {
        phone: phone.to_string(),
        length: request.code_length,
        resend_after: request.alt_action_after,
        error,
    });
}

/// Handle the 2FA password if asked; `None` sends the user back to the start.
async fn finish(
    session: &Session,
    ui: &UiSink,
    commands: &mut UnboundedReceiver<UiCommand>,
    mut step: AuthStep,
) -> Result<Option<zeroize::Zeroizing<String>>, String> {
    loop {
        match step {
            AuthStep::LoggedIn { token, .. } => return Ok(Some(token)),
            AuthStep::RegistrationRequired => {
                return Err(
                    "У этого номера нет аккаунта MAX; регистрация пока не поддерживается.".into(),
                );
            }
            AuthStep::PasswordRequired(challenge) => {
                let _ = ui.send(UiEvent::NeedPassword {
                    email: challenge.email.clone(),
                    error: None,
                });
                loop {
                    match commands.recv().await.ok_or("the window was closed")? {
                        UiCommand::Password(password) => {
                            match session.check_password(&challenge, &password).await {
                                Ok(next) => {
                                    step = next;
                                    break;
                                }
                                Err(e) => {
                                    let _ = ui.send(UiEvent::NeedPassword {
                                        email: challenge.email.clone(),
                                        error: Some(message(&e)),
                                    });
                                }
                            }
                        }
                        UiCommand::UseQr => return Ok(None),
                        _ => {}
                    }
                }
            }
        }
    }
}

enum QrOutcome {
    Step(AuthStep),
    UsePhone,
}

/// Show QR codes until one is approved, refreshing expired ones; stop if the user picks the
/// phone instead.
async fn qr_round(
    session: &Session,
    ui: &UiSink,
    commands: &mut UnboundedReceiver<UiCommand>,
) -> Result<QrOutcome, String> {
    loop {
        let qr: QrLogin = session.start_qr().await.map_err(|e| message(&e))?;
        let _ = ui.send(UiEvent::Qr(qr.qr_link.clone()));
        let every =
            Duration::from_millis(u64::try_from(qr.polling_interval_ms.max(1000)).unwrap_or(5000));
        loop {
            tokio::select! {
                cmd = commands.recv() => match cmd {
                    Some(UiCommand::UsePhone) => return Ok(QrOutcome::UsePhone),
                    Some(_) => continue,
                    None => return Err("the window was closed".into()),
                },
                () = tokio::time::sleep(every) => {}
            }
            match session.poll_qr(&qr).await.map_err(|e| message(&e))? {
                QrPoll::Ready => {
                    return session
                        .finish_qr(&qr)
                        .await
                        .map(QrOutcome::Step)
                        .map_err(|e| message(&e));
                }
                QrPoll::Waiting {
                    expires_at: Some(t),
                } if t <= now_ms() => break,
                QrPoll::Waiting { .. } => {}
            }
        }
    }
}

// ---- chat list -------------------------------------------------------------------------------

fn contact_name(c: &Contact) -> String {
    c.names
        .as_ref()
        .and_then(|names| names.first())
        .map(|n| {
            [n.first_name.as_deref(), n.last_name.as_deref()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| format!("id {}", c.id))
}

/// Own profile fields for the settings editor.
fn own_profile_from_contact(c: &Contact) -> OwnProfile {
    let name = c.names.as_ref().and_then(|names| names.first());
    OwnProfile {
        id: c.id,
        first_name: name.and_then(|n| n.first_name.clone()).unwrap_or_default(),
        last_name: name.and_then(|n| n.last_name.clone()).unwrap_or_default(),
        phone: c.phone.map(formatted_phone).unwrap_or_default(),
        avatar: contact_avatar(c),
        description: c.description.clone().unwrap_or_default(),
    }
}

/// `+7 900 123-45-67` from the server's phone number; the raw digits when it is not Russian.
fn formatted_phone(phone: i64) -> String {
    let digits = phone.to_string();
    let ten = match digits.len() {
        11 if digits.starts_with('7') || digits.starts_with('8') => &digits[1..],
        10 => &digits[..],
        _ => return format!("+{digits}"),
    };
    format!(
        "+7 {} {}-{}-{}",
        &ten[0..3],
        &ten[3..6],
        &ten[6..8],
        &ten[8..10]
    )
}

/// Fetch names for ids we do not know yet; a failure leaves them as ids.
async fn resolve_names(
    t: &max_transport::Transport,
    names: &RwLock<Names>,
    ids: impl IntoIterator<Item = i64>,
) {
    let missing = names
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .missing(ids);
    if missing.is_empty() {
        return;
    }
    match max_core::contacts::contact_info(t, &missing).await {
        Ok(found) => names
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .add(&found),
        Err(e) => crate::trace::note(&format!("contact info failed: {e}")),
    }
}

/// Dialogs without a title, as (chat id, the other participant).
pub fn dialog_peers(login: &LoginResponse) -> Vec<(i64, i64)> {
    let me = login.profile.contact.id;
    login
        .chats
        .iter()
        .filter(|c| c.title.as_deref().is_none_or(str::is_empty))
        .filter_map(|c| {
            c.participants
                .keys()
                .find(|id| **id != me)
                .map(|p| (c.id, *p))
        })
        .collect()
}

/// Every dialog with another participant, titled or not, as (chat id, peer id).
/// Their contacts also carry the `BOT` option, which decides the "Боты" folder.
pub fn all_dialog_peers(login: &LoginResponse) -> Vec<(i64, i64)> {
    let me = login.profile.contact.id;
    login
        .chats
        .iter()
        .filter(|c| {
            c.type_ == "DIALOG"
                || (!matches!(c.type_.as_str(), "CHAT" | "CHANNEL")
                    && c.title.as_deref().is_none_or(str::is_empty))
        })
        .filter_map(|c| {
            c.participants
                .keys()
                .find(|id| **id != me)
                .map(|p| (c.id, *p))
        })
        .collect()
}

/// Authors of the last messages in group chats, as (chat id, user id), so their names
/// can be fetched and shown in the chat list preview right after login.
pub fn group_preview_senders(login: &LoginResponse) -> Vec<(i64, i64)> {
    let me = login.profile.contact.id;
    login
        .chats
        .iter()
        .filter(|c| c.type_ == "CHAT")
        .filter_map(|c| {
            let sender = c.last_message.as_ref()?.sender?;
            (sender != 0 && sender != me).then_some((c.id, sender))
        })
        .collect()
}

/// Whether the contact's raw server options contain `name` (e.g. `BOT`).
fn contact_option(c: &Contact, name: &str) -> bool {
    c.options
        .as_ref()
        .is_some_and(|options| options.iter().any(|v| v.as_str() == Some(name)))
}

/// Whether this user is a bot account.
fn contact_is_bot(c: &Contact) -> bool {
    contact_option(c, "BOT")
}

/// Text on one line, for chat list previews.
pub fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Chat list rows from the initial sync, newest first.
pub fn rows_from_login(login: &LoginResponse) -> (String, Vec<ChatRow>) {
    let me_id = login.profile.contact.id;
    let contacts: BTreeMap<i64, &Contact> = login.contacts.iter().map(|c| (c.id, c)).collect();
    let mut rows: Vec<ChatRow> = login
        .chats
        .iter()
        .map(|c| {
            chat_row_with(c, me_id, |id| {
                let contact = contacts.get(&id);
                (
                    contact.map(|c| contact_name(c)),
                    contact.and_then(|c| contact_avatar(c)),
                    contact.is_some_and(|c| contact_is_bot(c)),
                )
            })
        })
        .collect();
    if let Some(settings) = login.config.chats.as_ref() {
        let now = now_ms();
        for row in &mut rows {
            if let Some(chat) = settings.get(&row.id) {
                row.pin_index = max_core::chats::pin_index(chat);
                row.muted = max_core::chats::is_muted(chat.dont_disturb_until, now);
            }
        }
    }
    order_chats(&mut rows);
    (contact_name(&login.profile.contact), rows)
}

/// A chat list row; `peer` gives the name, photo and bot flag of a dialog's other participant.
fn chat_row_with(
    chat: &Chat,
    me_id: i64,
    peer: impl Fn(i64) -> (Option<String>, Option<String>, bool),
) -> ChatRow {
    let titled = chat.title.clone().filter(|t| !t.is_empty());
    let other = chat
        .participants
        .keys()
        .find(|id| **id != me_id)
        .copied()
        .unwrap_or(me_id);
    let (peer_name, peer_avatar, peer_is_bot) = if other != me_id {
        peer(other)
    } else {
        (None, None, false)
    };
    // Groups and channels have their own icon; a dialog shows the other person's photo.
    let (name, peer_avatar) = if titled.is_none() && other != me_id {
        (peer_name, peer_avatar)
    } else {
        (None, None)
    };
    let avatar = chat
        .base_icon_url
        .clone()
        .filter(|u| !u.is_empty())
        .or(peer_avatar);
    let title = titled.unwrap_or_else(|| {
        if other == me_id {
            "Избранное".to_string()
        } else {
            name.unwrap_or_else(|| format!("id {other}"))
        }
    });
    let kind = match chat.type_.as_str() {
        "CHANNEL" => ChatKind::Channel,
        "CHAT" => ChatKind::Group,
        _ if other == me_id => ChatKind::Saved,
        "DIALOG" => ChatKind::Dialog,
        // An unknown type: a title means a group, none a dialog.
        _ if chat.title.as_deref().is_some_and(|t| !t.is_empty()) => ChatKind::Group,
        _ => ChatKind::Dialog,
    };
    let (preview, preview_thumb, preview_kind, preview_dur, preview_sender) =
        match chat.last_message.as_ref() {
            Some(m) => {
                let sender = if kind == ChatKind::Group {
                    match m.sender {
                        Some(id) if id == me_id => "Вы".to_string(),
                        Some(id) => {
                            let name = peer(id).0.unwrap_or_default();
                            let title = chat.title.as_deref().unwrap_or("");
                            if !name.is_empty() && name != title {
                                name
                            } else {
                                String::new()
                            }
                        }
                        None => String::new(),
                    }
                } else {
                    String::new()
                };
                let (text, thumb, pkind, dur) = raw_chat_preview(m);
                (text, thumb, pkind, dur, sender)
            }
            None => (String::new(), None, PreviewKind::Text, 0, String::new()),
        };
    let members = match kind {
        // A channel's `participants` lists only some members: trust the count alone.
        ChatKind::Channel => chat.participants_count,
        ChatKind::Group => chat.participants_count.or_else(|| {
            let n = i64::try_from(chat.participants.len()).unwrap_or(0);
            (n > 0).then_some(n)
        }),
        ChatKind::Dialog | ChatKind::Saved => None,
    };
    let can_write = match kind {
        ChatKind::Channel => channel_can_write(chat, me_id),
        ChatKind::Dialog | ChatKind::Saved | ChatKind::Group => true,
    };
    let is_bot = kind == ChatKind::Dialog && peer_is_bot;
    let comments_enabled = kind == ChatKind::Channel
        && chat
            .options
            .as_ref()
            .is_none_or(|o| o.get("COMMENTS_DISABLED") != Some(&true));
    ChatRow {
        id: chat.id,
        title,
        preview,
        preview_kind,
        preview_dur,
        unread: chat.new_messages.unwrap_or(0),
        time: chat.last_event_time,
        peer_mark: peer_mark(chat, me_id),
        avatar,
        kind,
        members,
        is_bot,
        description: chat.description.clone().unwrap_or_default(),
        link: chat.link.clone().unwrap_or_default(),
        preview_thumb,
        preview_sender,
        pin_index: 0,
        muted: false,
        can_write,
        comments_enabled,
    }
}

/// In a channel only the owner and moderators (admins) may post; subscribers read.
fn channel_can_write(chat: &Chat, me_id: i64) -> bool {
    chat.owner == me_id
        || chat
            .admins
            .as_ref()
            .is_some_and(|admins| admins.contains(&me_id))
        || chat
            .admin_participants
            .as_ref()
            .is_some_and(|admins| admins.contains_key(&me_id))
}

/// A contact's profile photo address, if it has one.
fn contact_avatar(c: &Contact) -> Option<String> {
    c.base_url.clone().filter(|u| !u.is_empty())
}

/// The newest read mark among the other participants (`participants` maps id to read time).
fn peer_mark(chat: &Chat, me_id: i64) -> i64 {
    chat.participants
        .iter()
        .filter(|(id, _)| **id != me_id)
        .map(|(_, mark)| *mark)
        .max()
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {

    #[test]
    fn ghost_mode_blocks_only_passive_presence_signals() {
        assert!(ghost_blocks_command(
            &UiCommand::MarkRead {
                chat_id: 1,
                message_id: 2
            },
            true
        ));
        assert!(ghost_blocks_command(
            &UiCommand::Typing { chat_id: 1 },
            true
        ));
        assert!(!ghost_blocks_command(
            &UiCommand::MarkRead {
                chat_id: 1,
                message_id: 2
            },
            false
        ));
        assert!(!ghost_blocks_command(
            &UiCommand::Typing { chat_id: 1 },
            false
        ));

        for explicit in [
            UiCommand::MarkUnread {
                chat_id: 1,
                message_id: None,
            },
            UiCommand::OpenChat(1),
            UiCommand::Logout,
            UiCommand::React {
                chat_id: 1,
                message_id: 2,
                emoji: "👍".into(),
                post_id: None,
            },
            UiCommand::SetGhost { on: true },
        ] {
            assert!(
                !ghost_blocks_command(&explicit, true),
                "{}",
                explicit.kind()
            );
        }
    }
    use max_proto::schema::types::{ContactName, Message, Profile as ProfileT};

    use super::*;

    fn contact(id: i64, first: &str) -> Contact {
        Contact {
            id,
            names: Some(vec![ContactName {
                first_name: Some(first.into()),
                ..ContactName::default()
            }]),
            ..Contact::default()
        }
    }

    #[test]
    fn dialog_titles_come_from_contacts_and_rows_are_sorted() {
        let dialog = Chat {
            id: 10,
            participants: [(1, 0), (2, 0)].into_iter().collect(),
            last_event_time: 100,
            new_messages: Some(3),
            last_message: Some(Message {
                text: Some("привет".into()),
                ..Message::default()
            }),
            ..Chat::default()
        };
        let group = Chat {
            id: 11,
            title: Some("Группа".into()),
            last_event_time: 200,
            ..Chat::default()
        };
        let saved = Chat {
            id: 12,
            participants: [(1, 0)].into_iter().collect(),
            last_event_time: 50,
            ..Chat::default()
        };
        let login = LoginResponse {
            profile: ProfileT {
                contact: contact(1, "Я"),
                ..ProfileT::default()
            },
            contacts: vec![contact(2, "Анна")],
            chats: vec![dialog, group, saved],
            ..LoginResponse::default()
        };
        let (me, rows) = rows_from_login(&login);
        assert_eq!(me, "Я");
        let titles: Vec<&str> = rows.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(titles, ["Группа", "Анна", "Избранное"]);
        assert_eq!((rows[1].preview.as_str(), rows[1].unread), ("привет", 3));
    }

    #[test]
    fn a_pinned_chat_sorts_above_a_newer_one_and_mute_is_read() {
        use max_proto::schema::types::ChatSettings;

        let older = Chat {
            id: 1,
            title: Some("Закреплённый".into()),
            last_event_time: 10,
            ..Chat::default()
        };
        let newer = Chat {
            id: 2,
            title: Some("Свежий".into()),
            last_event_time: 90,
            ..Chat::default()
        };
        let login = LoginResponse {
            profile: ProfileT {
                contact: contact(1, "Я"),
                ..ProfileT::default()
            },
            chats: vec![newer, older],
            config: max_proto::schema::types::Configuration {
                chats: Some(
                    [
                        (
                            1,
                            ChatSettings {
                                fav_index: Some(5),
                                dont_disturb_until: Some(-1),
                                ..ChatSettings::default()
                            },
                        ),
                        (
                            2,
                            ChatSettings {
                                dont_disturb_until: Some(0),
                                ..ChatSettings::default()
                            },
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                ..max_proto::schema::types::Configuration::default()
            },
            ..LoginResponse::default()
        };
        let (_, rows) = rows_from_login(&login);
        assert_eq!(rows.iter().map(|r| r.id).collect::<Vec<_>>(), vec![1, 2]);
        assert!(rows[0].muted);
        assert!(!rows[1].muted);
        assert_eq!(rows[0].pin_index, 5);
    }

    #[test]
    fn a_new_message_does_not_jump_ahead_of_a_pin() {
        let pinned = ChatRow {
            id: 1,
            pin_index: 10,
            time: 50,
            ..ChatRow::default()
        };
        let mut chats = vec![pinned];
        place_row(
            &mut chats,
            ChatRow {
                id: 2,
                time: 200,
                ..ChatRow::default()
            },
        );
        assert_eq!(chats.iter().map(|c| c.id).collect::<Vec<_>>(), vec![1, 2]);
    }

    #[test]
    fn russian_plurals_and_digit_groups() {
        let forms = |n| plural(n, "участник", "участника", "участников");
        let got: Vec<&str> = [1, 2, 4, 5, 11, 12, 14, 21, 22, 25, 101, 111]
            .into_iter()
            .map(forms)
            .collect();
        assert_eq!(
            got,
            [
                "участник",
                "участника",
                "участника",
                "участников",
                "участников",
                "участников",
                "участников",
                "участник",
                "участника",
                "участников",
                "участник",
                "участников"
            ]
        );
        assert_eq!(group_digits(7), "7");
        assert_eq!(group_digits(12_345), "12\u{202F}345");
        assert_eq!(group_digits(1_234_567), "1\u{202F}234\u{202F}567");
    }

    #[test]
    fn chat_kinds_and_member_counts() {
        let names = Names::from_login(&login_with(vec![]));
        let row = |type_: &str, title: Option<&str>, count: Option<i64>, members: &[i64]| {
            names.chat_row(&Chat {
                id: 1,
                type_: type_.into(),
                title: title.map(Into::into),
                participants_count: count,
                participants: members.iter().map(|id| (*id, 0)).collect(),
                ..Chat::default()
            })
        };
        let channel = row("CHANNEL", Some("РБК"), Some(1_200_000), &[1]);
        assert_eq!(channel.kind, ChatKind::Channel);
        assert_eq!(
            channel.members_line().as_deref(),
            Some("1\u{202F}200\u{202F}000 подписчиков")
        );
        let no_count = row("CHANNEL", Some("Канал"), None, &[1, 2]);
        assert_eq!(
            no_count.members_line(),
            None,
            "a channel's member map is partial"
        );
        let group = row("CHAT", Some("Семья"), None, &[1, 2, 3]);
        assert_eq!(group.members_line().as_deref(), Some("3 участника"));
        let dialog = row("DIALOG", None, None, &[1, 2]);
        assert_eq!(
            (dialog.kind, dialog.members_line()),
            (ChatKind::Dialog, None)
        );
        assert_eq!(row("DIALOG", None, None, &[1]).kind, ChatKind::Saved);
    }

    #[test]
    fn bot_dialogs_are_flagged_from_peer_options() {
        let mut bot = contact(2, "Бот");
        bot.options = Some(vec![
            rmpv::Value::from("BOT"),
            rmpv::Value::from("OFFICIAL"),
        ]);
        let mut human = contact(3, "Человек");
        human.options = Some(vec![rmpv::Value::from("OFFICIAL")]);
        let login = LoginResponse {
            profile: ProfileT {
                contact: contact(1, "Я"),
                ..ProfileT::default()
            },
            chats: vec![
                Chat {
                    id: 11,
                    type_: "DIALOG".into(),
                    participants: [(1, 0), (2, 0)].into_iter().collect(),
                    ..Chat::default()
                },
                Chat {
                    id: 12,
                    type_: "DIALOG".into(),
                    participants: [(1, 0), (3, 0)].into_iter().collect(),
                    ..Chat::default()
                },
                Chat {
                    id: 13,
                    type_: "CHAT".into(),
                    title: Some("Группа с ботом".into()),
                    participants: [(1, 0), (2, 0), (3, 0)].into_iter().collect(),
                    ..Chat::default()
                },
            ],
            contacts: vec![bot, human],
            ..LoginResponse::default()
        };
        let (_, rows) = rows_from_login(&login);
        let row = |id: i64| rows.iter().find(|r| r.id == id).unwrap();
        assert!(row(11).is_bot);
        assert_eq!(row(11).kind, ChatKind::Dialog);
        assert!(!row(12).is_bot);
        assert!(
            !row(13).is_bot,
            "a group with a bot member is not a bot dialog"
        );
    }

    #[test]
    fn group_preview_names_the_last_sender() {
        let login = LoginResponse {
            profile: ProfileT {
                contact: contact(1, "Я"),
                ..ProfileT::default()
            },
            contacts: vec![contact(2, "Анна")],
            ..LoginResponse::default()
        };
        let names = Names::from_login(&login);
        let group = |sender: i64| {
            names.chat_row(&Chat {
                id: 30,
                type_: "CHAT".into(),
                title: Some("Семья".into()),
                participants: [(1, 0), (2, 0)].into_iter().collect(),
                last_message: Some(Message {
                    sender: Some(sender),
                    text: Some("Привет".into()),
                    ..Message::default()
                }),
                ..Chat::default()
            })
        };
        assert_eq!(group(2).preview_sender, "Анна");
        assert_eq!(group(1).preview_sender, "Вы");
        let channel = names.chat_row(&Chat {
            id: 31,
            type_: "CHANNEL".into(),
            title: Some("Новости".into()),
            last_message: Some(Message {
                sender: Some(2),
                text: Some("Пост".into()),
                ..Message::default()
            }),
            ..Chat::default()
        });
        assert_eq!(channel.preview_sender, "", "channels have no author line");

        let with_posts = LoginResponse {
            chats: vec![
                Chat {
                    id: 30,
                    type_: "CHAT".into(),
                    last_message: Some(Message {
                        sender: Some(2),
                        ..Message::default()
                    }),
                    ..Chat::default()
                },
                Chat {
                    id: 32,
                    type_: "CHAT".into(),
                    last_message: Some(Message {
                        sender: Some(1),
                        ..Message::default()
                    }),
                    ..Chat::default()
                },
            ],
            ..login
        };
        assert_eq!(group_preview_senders(&with_posts), vec![(30, 2)]);
    }

    #[test]
    fn channel_posting_is_for_the_owner_and_moderators_only() {
        use max_proto::schema::types::AdminParticipant;

        let names = Names::from_login(&login_with(vec![]));
        let channel =
            |owner: i64,
             admins: Option<Vec<i64>>,
             participants: Option<BTreeMap<i64, AdminParticipant>>| {
                names.chat_row(&Chat {
                    id: 1,
                    type_: "CHANNEL".into(),
                    title: Some("Канал".into()),
                    owner,
                    admins,
                    admin_participants: participants,
                    ..Chat::default()
                })
            };
        assert!(channel(1, None, None).can_write, "owner");
        assert!(
            channel(2, Some(vec![1]), None).can_write,
            "admin from the admins list"
        );
        let admin: BTreeMap<i64, AdminParticipant> =
            [(1, AdminParticipant::default())].into_iter().collect();
        assert!(
            channel(2, None, Some(admin)).can_write,
            "admin from adminParticipants"
        );
        let other: BTreeMap<i64, AdminParticipant> =
            [(3, AdminParticipant::default())].into_iter().collect();
        assert!(
            !channel(2, Some(vec![3]), Some(other)).can_write,
            "a subscriber cannot post in a channel"
        );
        let group = names.chat_row(&Chat {
            id: 2,
            type_: "CHAT".into(),
            title: Some("Группа".into()),
            owner: 2,
            ..Chat::default()
        });
        assert!(group.can_write, "a group member keeps the composer");
    }

    #[test]
    fn avatars_are_the_chat_icon_or_the_peer_photo() {
        let with_photo = |id, first, url: &str| Contact {
            base_url: Some(url.into()),
            ..contact(id, first)
        };
        let dialog = Chat {
            id: 10,
            participants: [(1, 0), (2, 0)].into_iter().collect(),
            ..Chat::default()
        };
        let channel = Chat {
            id: 11,
            title: Some("Канал".into()),
            base_icon_url: Some("https://i.oneme.ru/c".into()),
            participants: [(1, 0), (2, 0)].into_iter().collect(),
            ..Chat::default()
        };
        let saved = Chat {
            id: 12,
            participants: [(1, 0)].into_iter().collect(),
            ..Chat::default()
        };
        let login = LoginResponse {
            profile: ProfileT {
                contact: with_photo(1, "Я", "https://i.oneme.ru/me"),
                ..ProfileT::default()
            },
            contacts: vec![with_photo(2, "Анна", "https://i.oneme.ru/a")],
            chats: vec![dialog.clone(), channel, saved],
            ..LoginResponse::default()
        };
        let (_, rows) = rows_from_login(&login);
        let avatar = |id| {
            rows.iter()
                .find(|r| r.id == id)
                .and_then(|r| r.avatar.as_deref())
        };
        assert_eq!(avatar(10), Some("https://i.oneme.ru/a"));
        assert_eq!(
            avatar(11),
            Some("https://i.oneme.ru/c"),
            "not the member's photo"
        );
        assert_eq!(avatar(12), None, "Saved messages has no photo");

        // A peer learned later through CONTACT_INFO brings the photo with the title.
        let mut names = Names::from_login(&login_with(vec![]));
        assert_eq!(names.chat_row(&dialog).avatar, None);
        names.add(&[with_photo(2, "Анна", "https://i.oneme.ru/a")]);
        assert_eq!(
            names.titles(&[(10, 2)]),
            [ChatTitle {
                chat_id: 10,
                title: "Анна".into(),
                avatar: Some("https://i.oneme.ru/a".into())
            }]
        );
        assert_eq!(
            names.contact_rows(&[(10, 2)])[0].avatar.as_deref(),
            Some("https://i.oneme.ru/a")
        );
    }

    #[test]
    fn server_error_text_is_shown() {
        let payload = rmpv::Value::Map(vec![("localizedMessage".into(), "Неверный код".into())]);
        let e = CoreError::Transport(TransportError::Server {
            opcode: 18,
            payload,
        });
        assert_eq!(message(&e), "Неверный код");
    }

    fn login_with(chats: Vec<Chat>) -> LoginResponse {
        LoginResponse {
            profile: ProfileT {
                contact: contact(1, "Я"),
                ..ProfileT::default()
            },
            chats,
            ..LoginResponse::default()
        }
    }

    #[test]
    fn formatting_follows_labels_and_forwards() {
        use max_proto::schema::types::message_element::AttributesMap;
        use max_proto::schema::types::{MessageElement, MessageLink};

        let names = Names::from_login(&login_with(vec![]));
        let element = |kind: &str, from: i16, length: i16, url: Option<&str>| MessageElement {
            type_: kind.into(),
            from: Some(from),
            length: Some(length),
            attributes: url.map(|u| AttributesMap {
                url: Some(u.into()),
                ..AttributesMap::default()
            }),
            ..MessageElement::default()
        };
        // A poll gets "[Опрос] " in front of the text: marks move with it.
        let poll = max_proto::schema::Any(rmpv::Value::Map(vec![("_type".into(), "POLL".into())]));
        let m = Message {
            id: 1,
            text: Some("жирно и тут".into()),
            elements: Some(vec![
                element("STRONG", 0, 5, None),
                element("LINK", 8, 3, Some("https://example.com")),
            ]),
            attaches: Some(vec![poll]),
            ..Message::default()
        };
        let row = names.row(&m);
        assert!(row.text.starts_with("[Опрос] "));
        let shown: Vec<&str> = row
            .marks
            .iter()
            .map(|k| &row.text[k.range.clone()])
            .collect();
        assert_eq!(shown, ["жирно", "тут"]);
        // A forward with its own comment: the original's marks follow "comment\n\n".
        let fwd = Message {
            id: 2,
            sender: Some(1),
            text: Some("см.".into()),
            link: Some(Box::new(MessageLink {
                type_: "FORWARD".into(),
                message: Box::new(Message {
                    text: Some("важно https://max.ru".into()),
                    elements: Some(vec![element("STRONG", 0, 5, None)]),
                    ..Message::default()
                }),
                ..MessageLink::default()
            })),
            ..Message::default()
        };
        let row = names.row(&fwd);
        let shown: Vec<&str> = row
            .marks
            .iter()
            .map(|k| &row.text[k.range.clone()])
            .collect();
        assert_eq!(
            shown,
            ["важно", "https://max.ru"],
            "bold moved, address found"
        );
    }

    #[test]
    fn a_max_link_becomes_a_card() {
        use max_proto::schema::types::{Chat, ContactResult, Message as ProtoMessage};
        use messages::LinkInfo;
        let chat = link_card(
            "https://max.ru/join/abc",
            &LinkInfo {
                chat: Some(Chat {
                    title: Some("Соседи".into()),
                    participants_count: Some(1200),
                    base_icon_url: Some("https://i.example/icon".into()),
                    type_: "CHAT".into(),
                    ..Chat::default()
                }),
                ..LinkInfo::default()
            },
        );
        assert_eq!(
            chat,
            Some(Attachment::Share {
                url: "https://max.ru/join/abc".into(),
                title: "Соседи".into(),
                description: "1\u{202F}200 участников".to_string(),
                host: "max.ru".into(),
                image: Some("https://i.example/icon".into()),
                sensitive: false,
            })
        );
        let user = link_card(
            "https://max.ru/u/7",
            &LinkInfo {
                user: Some(ContactResult {
                    contact: contact(7, "Анна"),
                    summary: Some("в сети".into()),
                    ..ContactResult::default()
                }),
                ..LinkInfo::default()
            },
        );
        assert!(matches!(
            user,
            Some(Attachment::Share { title, description, .. })
                if title == "Анна" && description == "в сети"
        ));
        let post = link_card(
            "https://max.ru/post/1",
            &LinkInfo {
                post: Some(ProtoMessage {
                    text: Some("  длинный\nпост  ".into()),
                    ..ProtoMessage::default()
                }),
                ..LinkInfo::default()
            },
        );
        assert!(matches!(
            post,
            Some(Attachment::Share { title, description, .. })
                if title == "Пост" && description == "длинный пост"
        ));
        assert!(link_card("https://max.ru/x", &LinkInfo::default()).is_none());
    }

    #[test]
    fn reaction_chips_mark_ours() {
        use max_proto::schema::types::{MessageReactionCounter, MessageReactionInfo};
        let info = MessageReactionInfo {
            counters: Some(vec![
                MessageReactionCounter {
                    reaction: "👍".into(),
                    count: 2,
                },
                MessageReactionCounter {
                    reaction: "🔥".into(),
                    count: 0,
                },
            ]),
            your_reaction: Some("👍".into()),
            total_count: Some(2),
        };
        let chips = reaction_counts(&info, None);
        assert_eq!(chips.len(), 1);
        assert!(chips[0].mine);
        let kept = reaction_counts(
            &MessageReactionInfo {
                your_reaction: None,
                ..info
            },
            Some("👍"),
        );
        assert!(
            kept[0].mine,
            "a counters push keeps the emoji we already had"
        );
    }

    #[test]
    fn replies_quote_and_forwards_show_the_original() {
        use max_proto::schema::types::MessageLink;
        let mut names = Names::from_login(&login_with(vec![]));
        names.add(&[contact(7, "Анна")]);
        let inner = |sender: Option<i64>, text: &str| Message {
            id: 5,
            sender,
            text: Some(text.into()),
            ..Message::default()
        };
        let linked = |kind: &str, link_msg: Message, chat_name: Option<&str>| Message {
            id: 6,
            sender: Some(1),
            text: Some(if kind == "REPLY" {
                "ответ".into()
            } else {
                String::new()
            }),
            link: Some(Box::new(MessageLink {
                type_: kind.into(),
                chat_name: chat_name.map(Into::into),
                message: Box::new(link_msg),
                ..MessageLink::default()
            })),
            ..Message::default()
        };
        let reply = names.row(&linked(
            "REPLY",
            inner(Some(7), "вопрос\nв две строки"),
            None,
        ));
        assert_eq!(reply.text, "ответ");
        assert_eq!(
            reply.reply,
            Some(Quote {
                id: 5,
                sender: "Анна".into(),
                text: "вопрос в две строки".into()
            })
        );
        assert!(reply.forwarded.is_none());

        let fwd = linked("FORWARD", inner(Some(7), "новость"), None);
        let row = names.row(&fwd);
        assert_eq!(
            (row.text.as_str(), row.forwarded.as_deref()),
            ("новость", Some("Анна"))
        );
        assert_eq!(message_text(&fwd), "новость", "chat list preview");
        let from_channel = names.row(&linked("FORWARD", inner(None, "пост"), Some("Канал")));
        assert_eq!(from_channel.forwarded.as_deref(), Some("Канал"));
        let ids: Vec<i64> = sender_ids(&fwd).collect();
        assert_eq!(ids, [1, 7]);
    }

    #[test]
    fn contacts_are_sorted_and_find_their_dialog() {
        let mut names = Names::from_login(&login_with(vec![]));
        names.add(&[contact(7, "борис"), contact(8, "Анна")]);
        let rows = names.contact_rows(&[(40, 7)]);
        let got: Vec<(&str, Option<i64>)> =
            rows.iter().map(|r| (r.name.as_str(), r.chat_id)).collect();
        assert_eq!(got, [("Анна", None), ("борис", Some(40))], "us left out");
    }

    #[test]
    fn channel_posts_are_not_ours_and_have_no_sender() {
        let names = Names::from_login(&login_with(vec![]));
        let post = Message {
            text: Some("новость".into()),
            ..Message::default()
        };
        let row = names.row(&post);
        assert!(!row.out);
        assert_eq!(row.sender, "");
        let mine = Message {
            sender: Some(1),
            ..Message::default()
        };
        assert!(names.row(&mine).out);
    }

    #[test]
    fn unknown_dialog_peers_get_names_later() {
        let dialog = Chat {
            id: 10,
            participants: [(1, 0), (7, 0)].into_iter().collect(),
            ..Chat::default()
        };
        let channel = Chat {
            id: -5,
            title: Some("Канал".into()),
            participants: [(1, 0)].into_iter().collect(),
            ..Chat::default()
        };
        let login = login_with(vec![dialog, channel]);
        let peers = dialog_peers(&login);
        assert_eq!(peers, [(10, 7)]);
        let mut names = Names::from_login(&login);
        assert_eq!(names.missing([7, 1, 7, 0]), [7]);
        assert!(names.titles(&peers).is_empty());
        names.add(&[contact(7, "Борис")]);
        let titles: Vec<(i64, String)> = names
            .titles(&peers)
            .into_iter()
            .map(|t| (t.chat_id, t.title))
            .collect();
        assert_eq!(titles, [(10, "Борис".to_string())]);
        assert!(names.missing([7]).is_empty());
    }

    #[test]
    fn this_session_first_then_newest() {
        use max_core::account::SessionInfo;
        let s = |client: &str, time: i64, current: bool| SessionInfo {
            client: client.into(),
            time,
            current: Some(current),
            ..SessionInfo::default()
        };
        let rows = session_rows(&[s("old", 1, false), s("me", 5, true), s("new", 9, false)]);
        let order: Vec<&str> = rows.iter().map(|r| r.client.as_str()).collect();
        assert_eq!(order, ["me", "new", "old"]);
    }

    #[test]
    fn server_events_map_to_ui_events() {
        use max_core::events::ServerEvent as E;
        let names = Names::from_login(&login_with(vec![]));
        let typing = |user_id| E::Typing {
            chat_id: 3,
            user_id,
            kind: None,
        };
        assert!(names.ui_event(typing(1)).is_none(), "our own typing");
        assert!(matches!(
            names.ui_event(typing(7)),
            Some(UiEvent::Typing { chat_id: 3, who }) if who.is_empty()
        ));
        let mark = |user_id| E::Mark {
            chat_id: 3,
            user_id,
            mark: 50,
            unread: Some(2),
        };
        assert!(matches!(
            names.ui_event(mark(1)),
            Some(UiEvent::ReadElsewhere {
                chat_id: 3,
                unread: 2
            })
        ));
        assert!(matches!(
            names.ui_event(mark(7)),
            Some(UiEvent::PeerRead {
                chat_id: 3,
                mark: 50
            })
        ));
    }

    #[test]
    fn comment_pushes_never_touch_channel_posts() {
        use max_core::events::ServerEvent as E;
        use max_proto::schema::types::{CommentsInfo, Message, MessageStats};
        let names = Names::from_login(&login_with(vec![]));
        let msg = || Message {
            id: 11,
            time: 100,
            type_: "USER".to_string(),
            text: Some("комментарий".into()),
            stats: Some(MessageStats {
                views: Some(12200),
                ..Default::default()
            }),
            comments_info: Some(CommentsInfo { total_count: 5 }),
            ..Default::default()
        };
        let push = max_core::messages::NewMessage {
            chat_id: 4,
            post_id: Some(440),
            message: msg(),
            ..Default::default()
        };
        assert!(matches!(
            names.ui_event(E::Message(Box::new(push))),
            Some(UiEvent::CommentPushed {
                chat_id: 4,
                post_id: 440,
                ..
            })
        ));
        assert!(matches!(
            names.ui_event(E::Edited {
                chat_id: 4,
                post_id: Some(440),
                message: Box::new(msg()),
            }),
            Some(UiEvent::CommentEditedPushed { post_id: 440, .. })
        ));
        assert!(matches!(
            names.ui_event(E::Deleted {
                chat_id: 4,
                post_id: Some(440),
                message_ids: vec![11],
            }),
            Some(UiEvent::CommentsRemoved { post_id: 440, .. })
        ));
        assert!(
            names
                .ui_event(E::DeletedRange {
                    chat_id: 4,
                    post_id: Some(440),
                    from: 1,
                    to: 200,
                })
                .is_none()
        );

        // Without postId it is an ordinary channel post, and stats/comments land on the row.
        let post_push = max_core::messages::NewMessage {
            chat_id: 4,
            message: msg(),
            ..Default::default()
        };
        match names.ui_event(E::Message(Box::new(post_push))) {
            Some(UiEvent::MessageAdded { message, .. }) => {
                assert_eq!(message.views, Some(12200));
                assert_eq!(message.comments_count, Some(5));
            }
            other => panic!("expected MessageAdded, got {other:?}"),
        }

        // Channel options control whether comment footers are offered.
        let channel = |opts: Vec<(&str, bool)>| Chat {
            id: 4,
            type_: "CHANNEL".to_string(),
            options: Some(opts.into_iter().map(|(k, v)| (k.to_string(), v)).collect()),
            ..Default::default()
        };
        assert!(
            names
                .chat_row(&channel(vec![("COMMENTS_DISABLED", false)]))
                .comments_enabled
        );
        assert!(
            !names
                .chat_row(&channel(vec![("COMMENTS_DISABLED", true)]))
                .comments_enabled
        );
    }

    #[test]
    fn peer_mark_is_the_newest_other_mark() {
        let chat = Chat {
            id: 3,
            participants: [(1, 900), (7, 40), (8, 60)].into_iter().collect(),
            ..Chat::default()
        };
        let row = Names::from_login(&login_with(vec![])).chat_row(&chat);
        assert_eq!(row.peer_mark, 60, "our own mark does not count");
    }

    #[test]
    fn media_previews_name_albums_and_videos() {
        let video = Attachment::Video {
            video_id: 1,
            token: None,
            thumbnail: None,
            width: 0,
            height: 0,
            duration: 0,
        };
        let photo = Attachment::Photo {
            photo_id: None,
            url: String::new(),
            width: 0,
            height: 0,
        };
        let row = |attachments| MessageRow {
            attachments,
            ..MessageRow::default()
        };
        assert_eq!(row(vec![video.clone()]).preview(), "Видео");
        assert_eq!(row(vec![photo, video]).preview(), "Альбом");
    }

    #[test]
    fn preview_thumbs_replace_photo_labels() {
        let photo = |url: &str| Attachment::Photo {
            photo_id: None,
            url: url.into(),
            width: 0,
            height: 0,
        };
        let video = Attachment::Video {
            video_id: 9,
            token: None,
            thumbnail: Some("https://i.oneme.ru/t?expires=1".into()),
            width: 0,
            height: 0,
            duration: 0,
        };
        let row = |text: &str, attachments| MessageRow {
            text: text.into(),
            attachments,
            ..MessageRow::default()
        };
        assert_eq!(
            row("", vec![photo("https://i.oneme.ru/p?expires=1")])
                .preview_thumb()
                .as_deref(),
            Some("https://i.oneme.ru/p?expires=1&fn=sqr_48")
        );
        assert_eq!(
            row(
                "",
                vec![photo("https://i.oneme.ru/p"), photo("https://i.oneme.ru/q")]
            )
            .preview_thumb()
            .as_deref(),
            Some("https://i.oneme.ru/p?fn=sqr_48")
        );
        assert_eq!(
            row("", vec![video]).preview_thumb().as_deref(),
            Some("https://i.oneme.ru/t?expires=1&fn=sqr_48")
        );
        assert_eq!(
            row("подпись", vec![photo("https://i.oneme.ru/p")]).preview_thumb(),
            Some("https://i.oneme.ru/p?fn=sqr_48".to_string()),
            "a captioned photo also gets a thumbnail"
        );
        assert_eq!(
            row("", vec![photo("demo://photo/64x64")])
                .preview_thumb()
                .as_deref(),
            Some("demo://photo/64x64"),
            "demo URLs keep their dimensions"
        );
    }

    #[test]
    fn voice_and_raw_previews_are_clean_and_typed() {
        let voice_row = MessageRow {
            attachments: vec![Attachment::Audio {
                audio_id: 7,
                token: None,
                duration: 12_000,
                url: None,
            }],
            ..MessageRow::default()
        };
        assert_eq!(voice_row.preview(), "Голосовое сообщение");
        assert_eq!(voice_row.preview_kind(), PreviewKind::Voice);
        assert_eq!(voice_row.preview_dur(), 12_000);
        assert_eq!(voice_row.preview_thumb(), None);

        let attach = |entries: Vec<(&str, rmpv::Value)>| {
            max_proto::schema::Any(rmpv::Value::Map(
                entries
                    .into_iter()
                    .map(|(k, v)| (rmpv::Value::from(k), v))
                    .collect(),
            ))
        };
        let raw_voice = Message {
            id: 11,
            text: Some(String::new()),
            attaches: Some(vec![attach(vec![
                ("_type", "AUDIO".into()),
                ("audioId", 5.into()),
                ("duration", 7000.into()),
            ])]),
            ..Message::default()
        };
        let (text, thumb, kind, dur) = raw_chat_preview(&raw_voice);
        assert_eq!(text, "Голосовое сообщение");
        assert!(!text.contains('['));
        assert_eq!(thumb, None);
        assert_eq!(kind, PreviewKind::Voice);
        assert_eq!(dur, 7000);

        let raw_photo = Message {
            id: 12,
            text: Some("Посмотри снимок".into()),
            attaches: Some(vec![attach(vec![
                ("_type", "PHOTO".into()),
                ("baseUrl", "https://i.oneme.ru/p".into()),
            ])]),
            ..Message::default()
        };
        let (text, thumb, kind, _) = raw_chat_preview(&raw_photo);
        assert_eq!(text, "Посмотри снимок");
        assert_eq!(kind, PreviewKind::Photo);
        assert_eq!(thumb.as_deref(), Some("https://i.oneme.ru/p?fn=sqr_48"));
    }

    #[test]
    fn previews_are_one_line() {
        assert_eq!(
            one_line(
                "OZON.ru

Для  проверки	"
            ),
            "OZON.ru Для проверки"
        );
    }
}
