//! Local cache: media blobs on disk and a snapshot of the chat list and recent histories in
//! the encrypted profile database.
//!
//! * Media (images, animated emoji, voice and video) lives in a [`DiskCache`] under
//!   `<profile>/cache`, split into size-bounded LRU folders per kind.
//! * Chats and histories are stored in the profile database's key-value table under `cache.*`
//!   keys, so the client shows the last known chat list and messages at once on start and
//!   keeps them readable offline; fresh server pages replace the snapshots as they arrive.
//! * [`LocalCache::observe`] keeps the snapshots in step with every UI event the backend sends.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use max_store::{CacheKind, CacheLimits, Database, DiskCache, Profile};
use serde::{Deserialize, Serialize};

use crate::backend::{
    ChatKind, ChatRow, Delivery, MessageRow, UiEvent, place_row, reaction_counts,
};

/// Prefix of every key the cache stores in the profile database.
const KEY_PREFIX: &str = "cache.";
const CHATS_KEY: &str = "cache.chats.v1";
const HISTORY_PREFIX: &str = "cache.history.v1.";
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

fn history_key(chat_id: i64) -> String {
    format!("{HISTORY_PREFIX}{chat_id}")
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
        let time = row.time.max(new.time);
        let peer_mark = row.peer_mark.max(new.peer_mark);
        let avatar = new.avatar.clone().or_else(|| row.avatar.take());
        let pin_index = row.pin_index;
        let muted = row.muted;
        *row = ChatRow {
            preview,
            preview_thumb,
            preview_sender,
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

/// The client's local cache. Every method takes `&self` and is safe to call from any thread.
pub struct LocalCache {
    media: DiskCache,
    db: Mutex<Database>,
}

impl LocalCache {
    /// Open the cache of `profile`: the media folder under the profile directory and a second
    /// connection to its database.
    pub fn open(profile: &Profile) -> Result<Arc<LocalCache>, String> {
        let media = DiskCache::open(profile.cache_dir(), CacheLimits::default())
            .map_err(|e| format!("media cache: {e}"))?;
        let db = profile
            .open_cache_database()
            .map_err(|e| format!("history cache: {e}"))?;
        Ok(Arc::new(LocalCache {
            media,
            db: Mutex::new(db),
        }))
    }

    fn db(&self) -> MutexGuard<'_, Database> {
        self.db.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // ---- media ---------------------------------------------------------------------------

    /// Cached bytes of an image address.
    pub fn image(&self, url: &str) -> Option<Bytes> {
        self.media
            .get(CacheKind::Image, &format!("image:{url}"))
            .map(Bytes::from)
    }

    /// Remember image bytes for an address.
    pub fn put_image(&self, url: &str, data: &[u8]) {
        if let Err(e) = self
            .media
            .put(CacheKind::Image, &format!("image:{url}"), data)
        {
            tracing::debug!(target: "cache", error = %e, "image cache write failed");
        }
    }

    /// Cached Lottie file of an animated emoji.
    pub fn lottie(&self, url: &str) -> Option<Bytes> {
        self.media
            .get(CacheKind::Image, &format!("lottie:{url}"))
            .map(Bytes::from)
    }

    /// Remember the Lottie file of an animated emoji.
    pub fn put_lottie(&self, url: &str, data: &[u8]) {
        if let Err(e) = self
            .media
            .put(CacheKind::Image, &format!("lottie:{url}"), data)
        {
            tracing::debug!(target: "cache", error = %e, "lottie cache write failed");
        }
    }

    fn audio_key(chat_id: i64, message_id: i64, audio_id: i64) -> String {
        format!("audio:{chat_id}:{message_id}:{audio_id}")
    }

    /// Cached voice message bytes.
    pub fn audio(&self, chat_id: i64, message_id: i64, audio_id: i64) -> Option<Bytes> {
        self.media
            .get(
                CacheKind::Audio,
                &Self::audio_key(chat_id, message_id, audio_id),
            )
            .map(Bytes::from)
    }

    /// Remember voice message bytes.
    pub fn put_audio(&self, chat_id: i64, message_id: i64, audio_id: i64, data: &[u8]) {
        if let Err(e) = self.media.put(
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
        self.media.file(
            CacheKind::Video,
            &Self::video_key(chat_id, message_id, video_id),
        )
    }

    /// A fresh temporary file for a video download; pass it to [`LocalCache::commit_video`].
    pub fn video_temp(&self) -> std::io::Result<PathBuf> {
        self.media.temp_path(CacheKind::Video)
    }

    /// Move a finished video download into the cache and return its final path.
    pub fn commit_video(
        &self,
        chat_id: i64,
        message_id: i64,
        video_id: i64,
        temp: &std::path::Path,
    ) -> std::io::Result<PathBuf> {
        self.media.commit_file(
            CacheKind::Video,
            &Self::video_key(chat_id, message_id, video_id),
            temp,
        )
    }

    // ---- chats and histories -------------------------------------------------------------

    /// Last known chat list: our display name and the rows, if a snapshot was stored.
    pub fn cached_chats(&self) -> Option<(String, Vec<ChatRow>)> {
        match self.db().get::<CachedChats>(CHATS_KEY) {
            Ok(Some(cached)) => Some((cached.me, cached.chats)),
            Ok(None) => None,
            Err(e) => {
                tracing::debug!(target: "cache", error = %e, "chats cache read failed");
                None
            }
        }
    }

    /// Cached history of a chat.
    pub fn cached_history(&self, chat_id: i64) -> Option<CachedHistory> {
        match self.db().get::<CachedHistory>(&history_key(chat_id)) {
            Ok(cached) => cached,
            Err(e) => {
                tracing::debug!(target: "cache", chat = chat_id, error = %e, "history cache read failed");
                None
            }
        }
    }

    /// Forget every cached chat, history and media file, e.g. on logout.
    pub fn clear_all(&self) {
        if let Err(e) = self.db().remove_prefix(KEY_PREFIX) {
            tracing::warn!(target: "cache", error = %e, "cannot clear chat cache");
        }
        self.media.clear_all();
        tracing::info!(target: "cache", "local cache cleared");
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

    /// Keep the snapshots up to date with one UI event.
    pub fn observe(&self, event: &UiEvent) {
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
                if let Err(e) = self.db().remove(&history_key(*chat_id)) {
                    tracing::debug!(target: "cache", chat = chat_id, error = %e, "history cache remove failed");
                }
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
            UiEvent::Jumped { chat_id, messages } => {
                let has_more = self
                    .cached_history(*chat_id)
                    .map(|history| history.has_more)
                    .unwrap_or(true);
                self.remember_history(*chat_id, messages, has_more);
            }
            UiEvent::MessageAdded { chat_id, message }
            | UiEvent::MessageEdited { chat_id, message } => {
                self.upsert_message(*chat_id, message);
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
                if let Err(e) = self.db().remove(&history_key(*chat_id)) {
                    tracing::debug!(target: "cache", chat = chat_id, error = %e, "history cache remove failed");
                }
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
            UiEvent::LoggedOut => self.clear_all(),
            _ => {}
        }
    }

    fn save_chats(&self, me: &str, chats: &[ChatRow]) {
        let cached = CachedChats {
            me: me.to_string(),
            chats: chats.to_vec(),
        };
        if let Err(e) = self.db().put(CHATS_KEY, &cached) {
            tracing::debug!(target: "cache", error = %e, "chats cache write failed");
        }
    }

    fn change_chats(&self, change: impl FnOnce(&mut Vec<ChatRow>)) {
        let Some((me, mut chats)) = self.cached_chats() else {
            return;
        };
        change(&mut chats);
        self.save_chats(&me, &chats);
    }

    fn save_history(&self, chat_id: i64, history: &CachedHistory) {
        if let Err(e) = self.db().put(&history_key(chat_id), history) {
            tracing::debug!(target: "cache", chat = chat_id, error = %e, "history cache write failed");
        }
    }

    fn remember_history(&self, chat_id: i64, messages: &[MessageRow], has_more: bool) {
        let mut rows: Vec<MessageRow> = messages.to_vec();
        normalize_history(&mut rows);
        self.save_history(
            chat_id,
            &CachedHistory {
                updated_at: now_ms(),
                has_more,
                messages: rows,
            },
        );
    }

    fn prepend_history(&self, chat_id: i64, older: &[MessageRow], has_more: bool) {
        let Some(mut cached) = self.cached_history(chat_id) else {
            self.remember_history(chat_id, older, has_more);
            return;
        };
        let fresh_ids: HashSet<i64> = older
            .iter()
            .filter(|m| cacheable(m))
            .map(|m| m.id)
            .collect();
        let mut rows: Vec<MessageRow> = older.to_vec();
        rows.extend(
            cached
                .messages
                .into_iter()
                .filter(|m| !fresh_ids.contains(&m.id)),
        );
        normalize_history(&mut rows);
        cached.messages = rows;
        cached.has_more = has_more;
        cached.updated_at = now_ms();
        self.save_history(chat_id, &cached);
    }

    fn upsert_message(&self, chat_id: i64, message: &MessageRow) {
        if !cacheable(message) {
            return;
        }
        let Some(mut cached) = self.cached_history(chat_id) else {
            return;
        };
        match cached.messages.iter_mut().find(|m| m.id == message.id) {
            Some(slot) => *slot = message.clone(),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_is_normalized_and_trimmed() {
        let mut rows: Vec<MessageRow> = (0..(HISTORY_LIMIT + 5))
            .map(|i| MessageRow {
                id: i as i64 + 1,
                time: i as i64,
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
}
