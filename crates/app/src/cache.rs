//! Local cache: media blobs on disk and snapshots of chats, histories and picker catalogs in
//! the encrypted profile database.
//!
//! * Media lives in a [`DiskCache`] under `<profile>/cache`, in size-bounded LRU folders:
//!   `images` (photos, avatars, stickers, link previews), `videos`, `audio` (voice messages)
//!   and `emoji` (animated Lottie emoji files, kept apart so large photos never evict them).
//! * Chats, recent histories, sticker/animoji catalogs and ready transcriptions live in the
//!   profile database's `kv` table under `cache.*` keys. All database writes and clears run on
//!   one background cache thread: [`LocalCache::observe`] only enqueues an event, so UI and
//!   network loops never wait on SQLCipher or JSON serialization.
//! * Cached histories hold up to [`HISTORY_LIMIT`] newest server-confirmed messages per chat.
//!   Fresh tail pages merge into the cached tail (preserving older cached pages and dropping
//!   messages deleted on the server inside the page window). Search jumps never overwrite
//!   the cached tail, because a jump page comes from the middle of the chat.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use max_core::assets::AnimojiFace;
use max_core::stickers::StickerCatalog;
use max_store::{CacheKind, CacheLimits, Database, DiskCache, Profile};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};

use crate::backend::{
    ChatKind, ChatRow, Delivery, MessageRow, UiEvent, place_row, reaction_counts,
};

/// Prefix of every key the cache stores in the profile database.
const KEY_PREFIX: &str = "cache.";
const CHATS_KEY: &str = "cache.chats.v1";
const HISTORY_PREFIX: &str = "cache.history.v1.";
const TRANSCRIPT_PREFIX: &str = "cache.transcript.v1.";
const STICKERS_KEY: &str = "cache.stickers.v1";
const ANIMOJI_KEY: &str = "cache.animoji.v1";
/// Newest messages kept per chat in the database snapshot.
const HISTORY_LIMIT: usize = 300;

#[derive(Debug, Serialize, Deserialize)]
struct CachedChats {
    me: String,
    chats: Vec<ChatRow>,
}

/// One chat's cached history, oldest message first.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedHistory {
    /// When the snapshot was last written, Unix ms.
    pub updated_at: i64,
    /// Older messages existed on the server at that moment.
    pub has_more: bool,
    /// The newest cached messages, oldest first.
    pub messages: Vec<MessageRow>,
}

/// Media or message group of the local cache for size readouts and clearing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheScope {
    /// Photos, avatars, stickers and link preview images.
    Images,
    /// Animated Lottie emoji files.
    Emoji,
    /// Downloaded videos.
    Videos,
    /// Voice message audio files.
    Audio,
    /// Cached chat list, message histories and transcriptions (not media files).
    History,
    /// All media folders and all cached database snapshots.
    All,
}

impl CacheScope {
    /// Stable numeric tag for element ids.
    pub(crate) fn index(self) -> u8 {
        match self {
            CacheScope::Images => 0,
            CacheScope::Emoji => 1,
            CacheScope::Videos => 2,
            CacheScope::Audio => 3,
            CacheScope::History => 4,
            CacheScope::All => 5,
        }
    }
}

/// Occupancy and quota of one media folder.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BucketStat {
    /// Bytes currently stored.
    pub bytes: u64,
    /// Number of cached files.
    pub files: usize,
    /// Byte quota for this folder.
    pub quota: u64,
}

impl BucketStat {
    /// Share of the quota occupied, 0..=1.
    pub fn fraction(&self) -> f32 {
        if self.quota == 0 || self.quota == u64::MAX {
            0.0
        } else {
            (self.bytes as f32 / self.quota as f32).clamp(0.0, 1.0)
        }
    }
}

/// Snapshot of the local cache sizes, sent to the settings page.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheStats {
    /// Photos, avatars, stickers and link previews.
    pub images: BucketStat,
    /// Animated Lottie emoji files.
    pub emoji: BucketStat,
    /// Downloaded videos.
    pub videos: BucketStat,
    /// Voice messages.
    pub audio: BucketStat,
    /// Number of chats that have a cached history snapshot.
    pub history_chats: u64,
    /// Payload bytes of all `cache.*` values in the encrypted database.
    pub db_bytes: u64,
}

impl CacheStats {
    /// Empty stats carrying the given quotas (when no cache could be opened).
    pub fn from_limits(limits: CacheLimits) -> CacheStats {
        CacheStats {
            images: BucketStat {
                bytes: 0,
                files: 0,
                quota: limits.image,
            },
            emoji: BucketStat {
                bytes: 0,
                files: 0,
                quota: limits.emoji,
            },
            videos: BucketStat {
                bytes: 0,
                files: 0,
                quota: limits.video,
            },
            audio: BucketStat {
                bytes: 0,
                files: 0,
                quota: limits.audio,
            },
            history_chats: 0,
            db_bytes: 0,
        }
    }

    /// Total bytes accounted for (media folders plus cached database payloads).
    pub fn total_bytes(&self) -> u64 {
        self.images
            .bytes
            .saturating_add(self.emoji.bytes)
            .saturating_add(self.videos.bytes)
            .saturating_add(self.audio.bytes)
            .saturating_add(self.db_bytes)
    }
}

fn history_key(chat_id: i64) -> String {
    format!("{HISTORY_PREFIX}{chat_id}")
}

fn transcript_key(chat_id: i64, message_id: i64) -> String {
    format!("{TRANSCRIPT_PREFIX}{chat_id}.{message_id}")
}

fn chat_transcript_prefix(chat_id: i64) -> String {
    format!("{TRANSCRIPT_PREFIX}{chat_id}.")
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Only messages the server has stored are worth keeping across restarts.
fn cacheable(message: &MessageRow) -> bool {
    message.id != 0 && message.delivery == Delivery::Sent
}

/// Order a history oldest first, drop duplicate ids and keep only the newest [`HISTORY_LIMIT`].
fn normalize_history(rows: &mut Vec<MessageRow>) {
    rows.retain(cacheable);
    rows.sort_by_key(|m| (m.time, m.id));
    let mut seen = HashSet::new();
    rows.retain(|m| seen.insert(m.id));
    if rows.len() > HISTORY_LIMIT {
        let excess = rows.len() - HISTORY_LIMIT;
        rows.drain(..excess);
    }
}

/// Merge a fresh tail page (`messages::history` ending at the newest messages) into a cached
/// tail. Messages older than the page's oldest time are kept; cached messages inside the page's
/// time window that are missing from `fresh` were deleted on the server and are dropped. A page
/// with `has_more == false` covers the entire history and replaces the cache outright.
pub(crate) fn merge_history_page(
    cached: Vec<MessageRow>,
    fresh: &[MessageRow],
    fresh_has_more: bool,
) -> (Vec<MessageRow>, bool) {
    if fresh.is_empty() {
        if fresh_has_more {
            let mut rows = cached;
            normalize_history(&mut rows);
            return (rows, true);
        }
        return (Vec::new(), false);
    }
    if !fresh_has_more {
        let mut rows = fresh.to_vec();
        normalize_history(&mut rows);
        return (rows, false);
    }
    let floor = fresh.iter().map(|m| m.time).min().unwrap_or(i64::MAX);
    let mut rows: Vec<MessageRow> = cached
        .into_iter()
        .filter(|m| cacheable(m) && m.time < floor)
        .collect();
    rows.extend(fresh.iter().cloned());
    normalize_history(&mut rows);
    (rows, true)
}

/// Basic sanity check for a Lottie emoji download: raw JSON object, non-trivial size.
pub(crate) fn looks_like_lottie(bytes: &[u8]) -> bool {
    bytes.len() >= 2
        && bytes
            .iter()
            .find(|b| !b.is_ascii_whitespace())
            .is_some_and(|b| *b == b'{')
}

/// Whether [`LocalCache::observe`] acts on this event (so irrelevant large events are not cloned).
fn observes_event(event: &UiEvent) -> bool {
    matches!(
        event,
        UiEvent::LoggedIn { .. }
            | UiEvent::ChatChanged(_)
            | UiEvent::ChatCreated(_)
            | UiEvent::ChatPref { .. }
            | UiEvent::ChatRemoved(_)
            | UiEvent::ChatTitles(_)
            | UiEvent::ChatBots(_)
            | UiEvent::ChatSenders(_)
            | UiEvent::History { .. }
            | UiEvent::Older { .. }
            | UiEvent::MessageAdded { .. }
            | UiEvent::MessageEdited { .. }
            | UiEvent::MessagesDeleted { .. }
            | UiEvent::MessagesDeletedRange { .. }
            | UiEvent::HistoryCleared { .. }
            | UiEvent::Reactions { .. }
            | UiEvent::Transcription { .. }
            | UiEvent::StickerCatalog(_)
            | UiEvent::AnimojiCatalog(_)
            | UiEvent::LoggedOut
    )
}

/// Whether an observed event writes message histories (gated by the message-cache setting).
fn is_history_event(event: &UiEvent) -> bool {
    matches!(
        event,
        UiEvent::History { .. }
            | UiEvent::Older { .. }
            | UiEvent::MessageAdded { .. }
            | UiEvent::MessageEdited { .. }
            | UiEvent::MessagesDeleted { .. }
            | UiEvent::MessagesDeletedRange { .. }
            | UiEvent::HistoryCleared { .. }
            | UiEvent::Reactions { .. }
            | UiEvent::Transcription { .. }
    )
}

/// Mirror of the UI's upsert: replace a chat row in place or insert it at its sorted position.
fn upsert_chat(chats: &mut Vec<ChatRow>, new: ChatRow) {
    if let Some(row) = chats.iter_mut().find(|c| c.id == new.id) {
        let preview = if new.preview.is_empty() {
            std::mem::take(&mut row.preview)
        } else {
            new.preview.clone()
        };
        let preview_thumb = if new.preview.is_empty() {
            row.preview_thumb.take()
        } else {
            new.preview_thumb.clone()
        };
        let preview_sender = if new.preview.is_empty() {
            std::mem::take(&mut row.preview_sender)
        } else {
            new.preview_sender.clone()
        };
        let preview_kind = if new.preview.is_empty() {
            row.preview_kind
        } else {
            new.preview_kind
        };
        let preview_dur = if new.preview.is_empty() {
            row.preview_dur
        } else {
            new.preview_dur
        };
        let time = row.time.max(new.time);
        let peer_mark = row.peer_mark.max(new.peer_mark);
        let avatar = new.avatar.clone().or_else(|| row.avatar.take());
        let pin_index = row.pin_index;
        let muted = row.muted;
        *row = ChatRow {
            preview,
            preview_thumb,
            preview_sender,
            preview_kind,
            preview_dur,
            time,
            peer_mark,
            avatar,
            pin_index,
            muted,
            ..new
        };
    } else {
        place_row(chats, new);
    }
}

enum CacheJob {
    Observe(Box<UiEvent>),
    Configure {
        limits: CacheLimits,
        history: bool,
        reply: oneshot::Sender<CacheStats>,
    },
    Clear {
        scope: CacheScope,
        reply: oneshot::Sender<CacheStats>,
    },
    Stats {
        reply: oneshot::Sender<CacheStats>,
    },
}

/// Shared inner state of [`LocalCache`]. Held by both the handle and the worker thread
/// without a reference cycle through the job channel.
struct CacheCore {
    media: Arc<DiskCache>,
    db: Mutex<Database>,
    history_enabled: AtomicBool,
}

impl CacheCore {
    fn db(&self) -> MutexGuard<'_, Database> {
        self.db.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn clear_now(&self, scope: CacheScope) {
        match scope {
            CacheScope::Images => self.media.clear(CacheKind::Image),
            CacheScope::Emoji => self.media.clear(CacheKind::Emoji),
            CacheScope::Videos => self.media.clear(CacheKind::Video),
            CacheScope::Audio => self.media.clear(CacheKind::Audio),
            CacheScope::History => self.clear_history_db(),
            CacheScope::All => self.clear_all_now(),
        }
    }

    fn clear_history_db(&self) {
        let db = self.db();
        for op in [
            db.remove_prefix(HISTORY_PREFIX).map(|_| ()),
            db.remove(CHATS_KEY),
            db.remove_prefix(TRANSCRIPT_PREFIX).map(|_| ()),
        ] {
            if let Err(e) = op {
                tracing::warn!(target: "cache", error = %e, "cannot clear history cache");
            }
        }
    }

    fn clear_all_now(&self) {
        if let Err(e) = self.db().remove_prefix(KEY_PREFIX) {
            tracing::warn!(target: "cache", error = %e, "cannot clear chat cache");
        }
        self.media.clear_all();
        tracing::info!(target: "cache", "local cache cleared");
    }

    fn stats_now(&self) -> CacheStats {
        let limits = self.media.limits();
        let bucket = |kind: CacheKind, quota: u64| BucketStat {
            bytes: self.media.total(kind),
            files: self.media.count(kind),
            quota,
        };
        let (history_chats, _) = self.db().count_and_size(HISTORY_PREFIX).unwrap_or((0, 0));
        let (_, db_bytes) = self.db().count_and_size(KEY_PREFIX).unwrap_or((0, 0));
        CacheStats {
            images: bucket(CacheKind::Image, limits.image),
            emoji: bucket(CacheKind::Emoji, limits.emoji),
            videos: bucket(CacheKind::Video, limits.video),
            audio: bucket(CacheKind::Audio, limits.audio),
            history_chats,
            db_bytes,
        }
    }

    fn observe_event(&self, event: &UiEvent) {
        if is_history_event(event) && !self.history_enabled.load(Ordering::Relaxed) {
            return;
        }
        match event {
            UiEvent::LoggedIn { me, chats } => self.save_chats(me, chats),
            UiEvent::ChatChanged(row) | UiEvent::ChatCreated(row) => {
                self.change_chats(|chats| upsert_chat(chats, row.clone()));
            }
            UiEvent::ChatPref {
                chat_id,
                pin_index,
                muted,
            } => self.change_chats(|chats| {
                if let Some(pos) = chats.iter().position(|c| c.id == *chat_id) {
                    let mut row = chats.remove(pos);
                    if let Some(pin_index) = pin_index {
                        row.pin_index = *pin_index;
                    }
                    if let Some(muted) = muted {
                        row.muted = *muted;
                    }
                    place_row(chats, row);
                }
            }),
            UiEvent::ChatRemoved(chat_id) => {
                let db = self.db();
                if let Err(e) = db.remove(&history_key(*chat_id)) {
                    tracing::debug!(target: "cache", chat = chat_id, error = %e, "history cache remove failed");
                }
                let _ = db.remove_prefix(&chat_transcript_prefix(*chat_id));
                drop(db);
                self.change_chats(|chats| chats.retain(|c| c.id != *chat_id));
            }
            UiEvent::ChatTitles(titles) => self.change_chats(|chats| {
                for title in titles {
                    if let Some(row) = chats.iter_mut().find(|c| c.id == title.chat_id) {
                        row.title = title.title.clone();
                        if title.avatar.is_some() {
                            row.avatar = title.avatar.clone();
                        }
                    }
                }
            }),
            UiEvent::ChatBots(flags) => self.change_chats(|chats| {
                for (chat_id, is_bot) in flags {
                    if let Some(row) = chats
                        .iter_mut()
                        .find(|c| c.id == *chat_id && c.kind == ChatKind::Dialog)
                    {
                        row.is_bot = *is_bot;
                    }
                }
            }),
            UiEvent::ChatSenders(senders) => self.change_chats(|chats| {
                for (chat_id, name) in senders {
                    if let Some(row) = chats.iter_mut().find(|c| {
                        c.id == *chat_id
                            && c.kind == ChatKind::Group
                            && !name.is_empty()
                            && *name != c.title
                    }) {
                        row.preview_sender = name.to_string();
                    }
                }
            }),
            UiEvent::History {
                chat_id,
                messages,
                has_more,
            } => self.remember_history(*chat_id, messages, *has_more),
            UiEvent::Older {
                chat_id,
                messages,
                has_more,
            } => self.prepend_history(*chat_id, messages, *has_more),
            // UiEvent::Jumped is intentionally not cached: a search jump returns a window from
            // the middle of the chat, not the newest tail.
            UiEvent::MessageAdded { chat_id, message } => {
                self.upsert_message(*chat_id, message, false);
            }
            UiEvent::MessageEdited {
                chat_id,
                message,
                attachments_omitted,
            } => {
                self.upsert_message(*chat_id, message, *attachments_omitted);
            }
            UiEvent::MessagesDeleted { chat_id, ids } => self.edit_history(*chat_id, |history| {
                history
                    .messages
                    .retain(|m| m.id == 0 || !ids.contains(&m.id));
            }),
            UiEvent::MessagesDeletedRange { chat_id, from, to } => {
                self.edit_history(*chat_id, |history| {
                    history
                        .messages
                        .retain(|m| m.id == 0 || m.time < *from || m.time > *to);
                });
            }
            UiEvent::HistoryCleared { chat_id } => {
                let db = self.db();
                if let Err(e) = db.remove(&history_key(*chat_id)) {
                    tracing::debug!(target: "cache", chat = chat_id, error = %e, "history cache remove failed");
                }
                let _ = db.remove_prefix(&chat_transcript_prefix(*chat_id));
            }
            UiEvent::Reactions {
                chat_id,
                message_id,
                info,
                known_yours,
            } => self.edit_history(*chat_id, |history| {
                if let Some(row) = history.messages.iter_mut().find(|m| m.id == *message_id) {
                    let kept = row
                        .reactions
                        .iter()
                        .find(|r| r.mine)
                        .map(|r| r.emoji.clone());
                    let yours = if *known_yours {
                        info.your_reaction.clone()
                    } else {
                        kept
                    };
                    row.reactions = reaction_counts(info, yours.as_deref());
                }
            }),
            UiEvent::Transcription {
                chat_id,
                message_id,
                text: Some(text),
                status,
            } if !text.trim().is_empty() => {
                let key = transcript_key(*chat_id, *message_id);
                if let Err(e) = self.db().put(&key, &(text.as_str(), *status)) {
                    tracing::debug!(target: "cache", error = %e, "transcript cache write failed");
                }
            }
            UiEvent::StickerCatalog(catalog) => {
                if let Err(e) = self.db().put(STICKERS_KEY, catalog) {
                    tracing::debug!(target: "cache", error = %e, "sticker catalog cache write failed");
                }
            }
            UiEvent::AnimojiCatalog(faces) => {
                if let Err(e) = self.db().put(ANIMOJI_KEY, faces) {
                    tracing::debug!(target: "cache", error = %e, "animoji catalog cache write failed");
                }
            }
            UiEvent::LoggedOut => self.clear_all_now(),
            _ => {}
        }
    }

    fn save_chats(&self, me: &str, chats: &[ChatRow]) {
        let cached = CachedChats {
            me: me.to_string(),
            chats: chats.to_vec(),
        };
        {
            let db = self.db();
            if let Err(e) = db.put(CHATS_KEY, &cached) {
                tracing::debug!(target: "cache", error = %e, "chats cache write failed");
                return;
            }
        }
        // Histories and transcripts of chats no longer in the account's chat list must not
        // accumulate forever. Skip pruning on an empty list so a transient empty answer
        // cannot wipe the cache.
        if chats.is_empty() {
            return;
        }
        let keep: HashSet<i64> = chats.iter().map(|c| c.id).collect();
        let db = self.db();
        if let Ok(keys) = db.keys_with_prefix(HISTORY_PREFIX) {
            for key in keys {
                let chat_id = key
                    .strip_prefix(HISTORY_PREFIX)
                    .and_then(|suffix| suffix.parse::<i64>().ok());
                if chat_id.is_some_and(|id| !keep.contains(&id)) {
                    let _ = db.remove(&key);
                }
            }
        }
        if let Ok(keys) = db.keys_with_prefix(TRANSCRIPT_PREFIX) {
            for key in keys {
                let chat_id = key
                    .strip_prefix(TRANSCRIPT_PREFIX)
                    .and_then(|suffix| suffix.split_once('.'))
                    .and_then(|(id, _)| id.parse::<i64>().ok());
                if chat_id.is_some_and(|id| !keep.contains(&id)) {
                    let _ = db.remove(&key);
                }
            }
        }
    }

    fn change_chats(&self, change: impl FnOnce(&mut Vec<ChatRow>)) {
        let Some((me, mut chats)) = self.cached_chats() else {
            return;
        };
        change(&mut chats);
        self.save_chats(&me, &chats);
    }

    fn cached_chats(&self) -> Option<(String, Vec<ChatRow>)> {
        match self.db().get::<CachedChats>(CHATS_KEY) {
            Ok(Some(cached)) => Some((cached.me, cached.chats)),
            Ok(None) => None,
            Err(e) => {
                tracing::debug!(target: "cache", error = %e, "chats cache read failed");
                None
            }
        }
    }

    fn cached_history(&self, chat_id: i64) -> Option<CachedHistory> {
        match self.db().get::<CachedHistory>(&history_key(chat_id)) {
            Ok(cached) => cached,
            Err(e) => {
                tracing::debug!(target: "cache", chat = chat_id, error = %e, "history cache read failed");
                None
            }
        }
    }

    fn save_history(&self, chat_id: i64, history: &CachedHistory) {
        if let Err(e) = self.db().put(&history_key(chat_id), history) {
            tracing::debug!(target: "cache", chat = chat_id, error = %e, "history cache write failed");
        }
    }

    fn remember_history(&self, chat_id: i64, messages: &[MessageRow], has_more: bool) {
        let cached = self
            .cached_history(chat_id)
            .map(|h| h.messages)
            .unwrap_or_default();
        let (rows, merged_has_more) = merge_history_page(cached, messages, has_more);
        self.save_history(
            chat_id,
            &CachedHistory {
                updated_at: now_ms(),
                has_more: merged_has_more,
                messages: rows,
            },
        );
    }

    fn prepend_history(&self, chat_id: i64, older: &[MessageRow], has_more: bool) {
        let Some(mut cached) = self.cached_history(chat_id) else {
            let mut rows = older.to_vec();
            normalize_history(&mut rows);
            self.save_history(
                chat_id,
                &CachedHistory {
                    updated_at: now_ms(),
                    has_more,
                    messages: rows,
                },
            );
            return;
        };
        let mut rows: Vec<MessageRow> = older.to_vec();
        rows.extend(cached.messages);
        normalize_history(&mut rows);
        cached.messages = rows;
        cached.has_more = has_more;
        cached.updated_at = now_ms();
        self.save_history(chat_id, &cached);
    }

    fn upsert_message(&self, chat_id: i64, message: &MessageRow, attachments_omitted: bool) {
        if !cacheable(message) {
            return;
        }
        let Some(mut cached) = self.cached_history(chat_id) else {
            return;
        };
        match cached.messages.iter_mut().find(|m| m.id == message.id) {
            Some(slot) => {
                let mut next = message.clone();
                if attachments_omitted {
                    next.attachments = slot.attachments.clone();
                }
                *slot = next;
            }
            None => cached.messages.push(message.clone()),
        }
        normalize_history(&mut cached.messages);
        cached.updated_at = now_ms();
        self.save_history(chat_id, &cached);
    }

    fn edit_history(&self, chat_id: i64, change: impl FnOnce(&mut CachedHistory)) {
        let Some(mut cached) = self.cached_history(chat_id) else {
            return;
        };
        change(&mut cached);
        normalize_history(&mut cached.messages);
        cached.updated_at = now_ms();
        self.save_history(chat_id, &cached);
    }
}

/// The client's local cache. Cheap to share behind an `Arc`; safe to call from any thread.
///
/// Media operations hit the disk LRU directly (its index is mutex-protected). Database writes,
/// clears and stats run on a dedicated worker thread so network and UI loops never block on
/// SQLCipher or JSON serialization.
pub struct LocalCache {
    core: Arc<CacheCore>,
    jobs: mpsc::UnboundedSender<CacheJob>,
}

impl LocalCache {
    /// Open the cache of `profile`: the media folder under the profile directory with `limits`
    /// and a connection to its encrypted database. Starts the background cache worker.
    pub fn open(
        profile: &Profile,
        limits: CacheLimits,
        history_enabled: bool,
    ) -> Result<Arc<LocalCache>, String> {
        let media = DiskCache::open(profile.cache_dir(), limits)
            .map_err(|e| format!("media cache: {e}"))?;
        let db = profile
            .open_cache_database()
            .map_err(|e| format!("history cache: {e}"))?;
        let core = Arc::new(CacheCore {
            media: Arc::new(media),
            db: Mutex::new(db),
            history_enabled: AtomicBool::new(history_enabled),
        });
        let (tx, mut rx) = mpsc::unbounded_channel::<CacheJob>();
        let worker_core = core.clone();
        std::thread::Builder::new()
            .name("maxly-cache".into())
            .spawn(move || {
                while let Some(first) = rx.blocking_recv() {
                    let mut batch = Vec::with_capacity(32);
                    batch.push(first);
                    while batch.len() < 128 {
                        match rx.try_recv() {
                            Ok(job) => batch.push(job),
                            Err(_) => break,
                        }
                    }
                    for job in batch {
                        match job {
                            CacheJob::Observe(event) => worker_core.observe_event(&event),
                            CacheJob::Configure {
                                limits,
                                history,
                                reply,
                            } => {
                                worker_core.media.set_limits(limits);
                                let was_on =
                                    worker_core.history_enabled.swap(history, Ordering::Relaxed);
                                if was_on && !history {
                                    worker_core.clear_history_db();
                                }
                                let _ = reply.send(worker_core.stats_now());
                            }
                            CacheJob::Clear { scope, reply } => {
                                worker_core.clear_now(scope);
                                let _ = reply.send(worker_core.stats_now());
                            }
                            CacheJob::Stats { reply } => {
                                let _ = reply.send(worker_core.stats_now());
                            }
                        }
                    }
                }
            })
            .map_err(|e| format!("cache worker thread: {e}"))?;
        Ok(Arc::new(LocalCache { core, jobs: tx }))
    }

    // ---- media (synchronous, bounded by small blobs or streaming) --------------------------

    /// Cached bytes of an image address.
    pub fn image(&self, url: &str) -> Option<Bytes> {
        self.core
            .media
            .get(CacheKind::Image, &format!("image:{url}"))
            .map(Bytes::from)
    }

    /// Remember image bytes for an address.
    pub fn put_image(&self, url: &str, data: &[u8]) {
        if let Err(e) = self
            .core
            .media
            .put(CacheKind::Image, &format!("image:{url}"), data)
        {
            tracing::debug!(target: "cache", error = %e, "image cache write failed");
        }
    }

    /// Forget one cached image.
    pub fn remove_image(&self, url: &str) {
        self.core
            .media
            .remove(CacheKind::Image, &format!("image:{url}"));
    }

    /// Cached Lottie file of an animated emoji (stored in its own `emoji` bucket).
    pub fn lottie(&self, url: &str) -> Option<Bytes> {
        self.core
            .media
            .get(CacheKind::Emoji, &format!("lottie:{url}"))
            .map(Bytes::from)
    }

    /// Remember the Lottie file of an animated emoji.
    pub fn put_lottie(&self, url: &str, data: &[u8]) {
        if let Err(e) = self
            .core
            .media
            .put(CacheKind::Emoji, &format!("lottie:{url}"), data)
        {
            tracing::debug!(target: "cache", error = %e, "lottie cache write failed");
        }
    }

    /// Forget one cached Lottie emoji.
    pub fn remove_lottie(&self, url: &str) {
        self.core
            .media
            .remove(CacheKind::Emoji, &format!("lottie:{url}"));
    }

    fn audio_key(chat_id: i64, message_id: i64, audio_id: i64) -> String {
        format!("audio:{chat_id}:{message_id}:{audio_id}")
    }

    /// Cached voice message bytes.
    pub fn audio(&self, chat_id: i64, message_id: i64, audio_id: i64) -> Option<Bytes> {
        self.core
            .media
            .get(
                CacheKind::Audio,
                &Self::audio_key(chat_id, message_id, audio_id),
            )
            .map(Bytes::from)
    }

    /// Remember voice message bytes.
    pub fn put_audio(&self, chat_id: i64, message_id: i64, audio_id: i64, data: &[u8]) {
        if let Err(e) = self.core.media.put(
            CacheKind::Audio,
            &Self::audio_key(chat_id, message_id, audio_id),
            data,
        ) {
            tracing::debug!(target: "cache", error = %e, "audio cache write failed");
        }
    }

    fn video_key(chat_id: i64, message_id: i64, video_id: i64) -> String {
        format!("video:{chat_id}:{message_id}:{video_id}")
    }

    /// Path of an already downloaded video, touching it as most recently used.
    pub fn video_path(&self, chat_id: i64, message_id: i64, video_id: i64) -> Option<PathBuf> {
        self.core.media.file(
            CacheKind::Video,
            &Self::video_key(chat_id, message_id, video_id),
        )
    }

    /// Current disk quotas of all media buckets.
    pub fn limits(&self) -> CacheLimits {
        self.core.media.limits()
    }

    /// A fresh temporary file for a video download; pass it to [`LocalCache::commit_video`].
    pub fn video_temp(&self) -> std::io::Result<PathBuf> {
        self.core.media.temp_path(CacheKind::Video)
    }

    /// Move a finished video download into the cache and return its final path. On error the
    /// `temp` file is left on disk so playback can still use it as a fallback.
    pub fn commit_video(
        &self,
        chat_id: i64,
        message_id: i64,
        video_id: i64,
        temp: &Path,
    ) -> std::io::Result<PathBuf> {
        self.core.media.commit_file(
            CacheKind::Video,
            &Self::video_key(chat_id, message_id, video_id),
            temp,
        )
    }

    // ---- snapshots and settings (reads are small point queries; writes are async) ----------

    /// Last known chat list: our display name and the rows, if a snapshot was stored.
    pub fn cached_chats(&self) -> Option<(String, Vec<ChatRow>)> {
        self.core.cached_chats()
    }

    /// Cached history of a chat.
    pub fn cached_history(&self, chat_id: i64) -> Option<CachedHistory> {
        self.core.cached_history(chat_id)
    }

    /// Cached ready transcription text and its status code.
    pub fn transcript(&self, chat_id: i64, message_id: i64) -> Option<(String, i8)> {
        if !self.core.history_enabled.load(Ordering::Relaxed) {
            return None;
        }
        self.core
            .db()
            .get::<(String, i8)>(&transcript_key(chat_id, message_id))
            .ok()
            .flatten()
    }

    /// Cached sticker picker catalog, if one was fetched before.
    pub fn stickers_catalog(&self) -> Option<StickerCatalog> {
        self.core.db().get(STICKERS_KEY).ok().flatten()
    }

    /// Cached animated emoji picker catalog, if one was fetched before.
    pub fn animoji_catalog(&self) -> Option<Vec<AnimojiFace>> {
        self.core.db().get(ANIMOJI_KEY).ok().flatten()
    }

    /// Enqueue a UI event for background snapshot maintenance (non-blocking).
    pub fn observe(&self, event: &UiEvent) {
        if !observes_event(event) {
            return;
        }
        if is_history_event(event) && !self.core.history_enabled.load(Ordering::Relaxed) {
            return;
        }
        let _ = self.jobs.send(CacheJob::Observe(Box::new(event.clone())));
    }

    /// Apply new quotas and message-cache toggle on the worker thread; returns fresh stats.
    pub async fn configure(&self, limits: CacheLimits, history: bool) -> CacheStats {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .jobs
            .send(CacheJob::Configure {
                limits,
                history,
                reply: reply_tx,
            })
            .is_ok()
            && let Ok(stats) = reply_rx.await
        {
            return stats;
        }
        self.core.media.set_limits(limits);
        self.core.history_enabled.store(history, Ordering::Relaxed);
        self.core.stats_now()
    }

    /// Read current cache sizes on the worker thread.
    pub async fn stats(&self) -> CacheStats {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self.jobs.send(CacheJob::Stats { reply: reply_tx }).is_ok()
            && let Ok(stats) = reply_rx.await
        {
            return stats;
        }
        self.core.stats_now()
    }

    /// Clear one scope of the cache on the worker thread and return fresh sizes.
    pub async fn clear(&self, scope: CacheScope) -> CacheStats {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .jobs
            .send(CacheJob::Clear {
                scope,
                reply: reply_tx,
            })
            .is_ok()
            && let Ok(stats) = reply_rx.await
        {
            return stats;
        }
        self.core.clear_now(scope);
        self.core.stats_now()
    }

    /// Synchronously drop every cached chat, history and media file (used before a fresh login).
    pub fn clear_now(&self) {
        self.core.clear_all_now();
    }

    /// Forget cached chats, histories and media files without an open cache (a fresh login
    /// on a profile that still has another account's files).
    pub fn clear_profile(profile: &Profile) {
        if let Ok(db) = profile.open_cache_database()
            && let Err(e) = db.remove_prefix(KEY_PREFIX)
        {
            tracing::warn!(target: "cache", error = %e, "cannot clear chat cache");
        }
        if let Err(e) = std::fs::remove_dir_all(profile.cache_dir())
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(target: "cache", error = %e, "cannot clear media cache");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use max_store::MemorySecrets;

    fn msg(id: i64, time: i64, text: &str) -> MessageRow {
        MessageRow {
            id,
            time,
            text: text.to_string(),
            delivery: Delivery::Sent,
            ..MessageRow::default()
        }
    }

    fn test_cache(history: bool) -> (tempfile::TempDir, Arc<LocalCache>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let secrets = Arc::new(MemorySecrets::new());
        let profile = Profile::open(dir.path(), "default", secrets).expect("profile");
        let cache = LocalCache::open(&profile, CacheLimits::default(), history).expect("cache");
        (dir, cache)
    }

    #[test]
    fn history_is_normalized_and_trimmed() {
        let mut rows: Vec<MessageRow> = (0..(HISTORY_LIMIT + 5))
            .map(|i| MessageRow {
                id: i as i64 + 1,
                time: i as i64,
                delivery: Delivery::Sent,
                ..MessageRow::default()
            })
            .collect();
        rows.push(MessageRow {
            id: 0,
            time: 1,
            delivery: Delivery::Pending,
            ..MessageRow::default()
        });
        rows.push(MessageRow {
            id: 10,
            time: 9,
            delivery: Delivery::Sent,
            ..MessageRow::default()
        });
        normalize_history(&mut rows);
        assert_eq!(rows.len(), HISTORY_LIMIT);
        assert_eq!(rows.first().map(|m| m.id), Some(6));
        assert_eq!(rows.last().map(|m| m.id), Some((HISTORY_LIMIT + 5) as i64));
        assert!(
            rows.windows(2)
                .all(|w| (w[0].time, w[0].id) < (w[1].time, w[1].id))
        );
    }

    #[test]
    fn merge_tail_keeps_older_cache_and_drops_deleted_inside_window() {
        let cached: Vec<MessageRow> = (1..=100).map(|id| msg(id, id * 10, "old")).collect();
        // Server window covers times 500..=1040 (ids 50..=104, with id 60 deleted on server).
        let fresh: Vec<MessageRow> = (50..=104)
            .filter(|id| *id != 60)
            .map(|id| msg(id, id * 10, "fresh"))
            .collect();
        let (merged, has_more) = merge_history_page(cached, &fresh, true);
        assert!(has_more);
        assert!(
            merged.iter().any(|m| m.id == 1),
            "older cached messages kept"
        );
        assert!(merged.iter().any(|m| m.id == 49));
        assert!(
            merged.iter().all(|m| m.id != 60),
            "deleted in-window row removed"
        );
        assert!(merged.iter().any(|m| m.id == 50 && m.text == "fresh"));
        assert_eq!(merged.first().map(|m| m.id), Some(1));

        // Full history page (has_more=false) replaces everything; empty one clears it.
        let (full, more) =
            merge_history_page(vec![msg(1, 10, "stale")], &[msg(9, 90, "only")], false);
        assert!(!more);
        assert_eq!(full.len(), 1);
        assert_eq!(full[0].id, 9);
        let (empty, more) = merge_history_page(vec![msg(1, 10, "stale")], &[], false);
        assert!(empty.is_empty() && !more);
    }

    #[test]
    fn chat_upsert_keeps_local_fields() {
        let mut chats = vec![ChatRow {
            id: 1,
            title: "Old".into(),
            preview: "hello".into(),
            pin_index: 3,
            muted: true,
            avatar: Some("a".into()),
            ..ChatRow::default()
        }];
        upsert_chat(
            &mut chats,
            ChatRow {
                id: 1,
                title: "New".into(),
                preview: String::new(),
                pin_index: 0,
                muted: false,
                avatar: None,
                ..ChatRow::default()
            },
        );
        assert_eq!(chats.len(), 1);
        assert_eq!(chats[0].title, "New");
        assert_eq!(chats[0].preview, "hello");
        assert_eq!(chats[0].pin_index, 3);
        assert!(chats[0].muted);
        assert_eq!(chats[0].avatar.as_deref(), Some("a"));
    }

    #[test]
    fn lottie_validation_rejects_html_and_empty_bodies() {
        assert!(looks_like_lottie(b" {\"v\":\"5.7.4\"}"));
        assert!(!looks_like_lottie(b"<html>error</html>"));
        assert!(!looks_like_lottie(b""));
        assert!(!looks_like_lottie(b"PK\x03\x04"));
    }

    #[test]
    fn jump_never_overwrites_tail_snapshot_and_stale_histories_are_pruned() {
        let (_dir, cache) = test_cache(true);
        let core = &cache.core;
        core.observe_event(&UiEvent::LoggedIn {
            me: "Me".into(),
            chats: vec![
                ChatRow {
                    id: 1,
                    ..ChatRow::default()
                },
                ChatRow {
                    id: 2,
                    ..ChatRow::default()
                },
            ],
        });
        core.observe_event(&UiEvent::History {
            chat_id: 1,
            messages: vec![msg(100, 1000, "newest")],
            has_more: true,
        });
        // Simulate an Older page and then a JumpToMessage to an old message.
        core.observe_event(&UiEvent::Older {
            chat_id: 1,
            messages: vec![msg(50, 500, "older")],
            has_more: true,
        });
        let before_jump = core
            .cached_history(1)
            .map(|h| h.messages.len())
            .unwrap_or(0);
        assert_eq!(before_jump, 2);

        // Jumped is ignored by observe_event and filtered out by enqueue filter too.
        assert!(!observes_event(&UiEvent::Jumped {
            chat_id: 1,
            messages: vec![msg(10, 10, "jumped")],
        }));
        assert_eq!(
            core.cached_history(1).map(|h| h.messages.len()),
            Some(2),
            "tail cache untouched"
        );

        // Saving a chat list without chat 2 prunes its history snapshot and transcriptions.
        core.observe_event(&UiEvent::Transcription {
            chat_id: 2,
            message_id: 7,
            text: Some("текст".into()),
            status: 2,
        });
        assert!(cache.transcript(2, 7).is_some());
        core.observe_event(&UiEvent::LoggedIn {
            me: "Me".into(),
            chats: vec![ChatRow {
                id: 1,
                ..ChatRow::default()
            }],
        });
        assert!(core.cached_history(2).is_none());
        assert!(cache.transcript(2, 7).is_none());
        // Transcript-only orphan (chat 3 has no history key) is also pruned.
        core.observe_event(&UiEvent::Transcription {
            chat_id: 3,
            message_id: 8,
            text: Some("только расшифровка".into()),
            status: 2,
        });
        core.observe_event(&UiEvent::Transcription {
            chat_id: 1,
            message_id: 9,
            text: Some("оставить".into()),
            status: 2,
        });
        core.save_chats(
            "Me",
            &[ChatRow {
                id: 1,
                ..ChatRow::default()
            }],
        );
        assert!(cache.transcript(3, 8).is_none());
        assert_eq!(
            cache.transcript(1, 9).map(|(t, _)| t),
            Some("оставить".to_string())
        );
    }

    #[test]
    fn disabling_history_cache_stops_writes_and_clears_snapshots() {
        let (_dir, cache) = test_cache(true);
        cache.core.observe_event(&UiEvent::History {
            chat_id: 1,
            messages: vec![msg(1, 100, "hello")],
            has_more: false,
        });
        assert!(cache.cached_history(1).is_some());
        cache.core.history_enabled.store(false, Ordering::Relaxed);
        cache.core.clear_history_db();
        cache.core.observe_event(&UiEvent::History {
            chat_id: 1,
            messages: vec![msg(2, 200, "ignored")],
            has_more: false,
        });
        assert!(cache.cached_history(1).is_none());
    }

    #[test]
    fn media_buckets_keep_emoji_apart_from_images() {
        let (_dir, cache) = test_cache(true);
        let png = b"\x89PNG\r\n\x1a\n";
        cache.put_image("https://cdn/pic.png", png);
        cache.put_lottie("https://cdn/emoji.json", b"{\"v\":1}");
        assert!(cache.image("https://cdn/pic.png").is_some());
        assert!(cache.lottie("https://cdn/emoji.json").is_some());
        let stats = cache.core.stats_now();
        assert_eq!(stats.images.bytes, png.len() as u64);
        assert_eq!(stats.emoji.bytes, 7);
        assert_eq!(stats.emoji.files, 1);

        // Clearing images leaves animated emoji intact.
        cache.core.clear_now(CacheScope::Images);
        assert!(cache.image("https://cdn/pic.png").is_none());
        assert!(cache.lottie("https://cdn/emoji.json").is_some());

        // Deleting a message removes cached transcript of deleted history cleanly.
        cache.core.observe_event(&UiEvent::History {
            chat_id: 5,
            messages: vec![msg(9, 90, "m")],
            has_more: false,
        });
        cache.core.clear_now(CacheScope::History);
        assert!(cache.cached_history(5).is_none());
        assert!(cache.lottie("https://cdn/emoji.json").is_some());
    }

    #[tokio::test]
    async fn worker_handles_configure_stats_and_scoped_clears() {
        let (_dir, cache) = test_cache(true);
        cache.core.observe_event(&UiEvent::History {
            chat_id: 1,
            messages: vec![msg(1, 100, "hello")],
            has_more: false,
        });
        cache.put_audio(1, 1, 10, b"voice-bytes");
        let stats = cache.stats().await;
        assert_eq!(stats.audio.files, 1);
        assert_eq!(stats.history_chats, 1);

        // Turn off message caching through configure: purges stored histories and keeps audio.
        let limits = cache.limits();
        let configured = cache.configure(limits, false).await;
        assert_eq!(configured.history_chats, 0);
        assert_eq!(configured.audio.files, 1);
        assert!(cache.cached_history(1).is_none());

        let after_audio = cache.clear(CacheScope::Audio).await;
        assert_eq!(after_audio.audio.files, 0);
        assert_eq!(after_audio.audio.bytes, 0);
    }

    #[tokio::test]
    async fn enqueued_observe_persists_via_worker_before_later_stats_reply() {
        let (_dir, cache) = test_cache(true);
        cache.observe(&UiEvent::StickerCatalog(
            max_core::stickers::StickerCatalog {
                recent: vec![max_core::stickers::StickerFace {
                    id: 11,
                    url: "https://cdn/s.png".into(),
                    width: 64,
                    height: 64,
                    set_id: None,
                }],
                ..max_core::stickers::StickerCatalog::default()
            },
        ));
        cache.observe(&UiEvent::Transcription {
            chat_id: 4,
            message_id: 44,
            text: Some("готово".into()),
            status: 2,
        });
        // Stats job is queued after the two Observe jobs on the same FIFO channel, so its
        // reply proves they have already been applied.
        let _ = cache.stats().await;
        let catalog = cache.stickers_catalog().expect("cached sticker catalog");
        assert_eq!(catalog.recent.first().map(|f| f.id), Some(11));
        assert_eq!(
            cache.transcript(4, 44).map(|(t, _)| t),
            Some("готово".to_string())
        );

        // LoggedOut wipes media and DB snapshots through the same worker path.
        cache.put_image("https://cdn/p.png", b"\x89PNG\r\n\x1a\n");
        cache.observe(&UiEvent::LoggedOut);
        let cleared = cache.stats().await;
        assert_eq!(cleared.images.bytes, 0);
        assert_eq!(cleared.db_bytes, 0);
        assert!(cache.stickers_catalog().is_none());
    }
}
