//! Pure rules of the chat list: ordering, folder filters and row layout stamps.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use max_core::folders::Folder;

use crate::backend::{ChatKind, ChatRow, PreviewKind, order_chats, place_row};

/// Put a changed chat into the list: update it in place, or add it by time.
pub(crate) fn upsert_chat(chats: &mut Vec<ChatRow>, new: ChatRow) {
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
        // A dialog's photo comes from the contact, which a NOTIF_CHAT may not carry.
        let avatar = new.avatar.clone().or_else(|| row.avatar.take());
        // A server chat update does not carry pin and mute; those stay until a settings answer.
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

/// Put pinned chats on top in the order of the all-chats folder's `favorites`;
/// every other chat keeps its place newest first.
pub(crate) fn apply_pinned_order(chats: &mut [ChatRow], pinned: &[i64]) {
    for row in chats.iter_mut() {
        row.pin_index = 0;
    }
    let total = pinned.len() as i64;
    for (ix, id) in pinned.iter().enumerate() {
        if let Some(row) = chats.iter_mut().find(|c| c.id == *id) {
            row.pin_index = total - ix as i64;
        }
    }
    order_chats(chats);
}

/// Chat indices shown for the selected folder. Explicit `include`/`favorites` ids are kept
/// alongside chats matching the folder's `filters` codes.
pub(crate) fn visible_indices(
    chats: &[ChatRow],
    folders: &[Folder],
    folder_id: Option<&str>,
) -> Vec<usize> {
    let Some(id) = folder_id else {
        return (0..chats.len()).collect();
    };
    let Some(folder) = folders.iter().find(|f| f.id == id) else {
        return (0..chats.len()).collect();
    };
    if max_core::folders::is_all_chats(folder) {
        return (0..chats.len()).collect();
    }
    let include = folder.include.as_deref().unwrap_or(&[]);
    let favorites = folder.favorites.as_deref().unwrap_or(&[]);
    let filters = folder.filters.as_deref().unwrap_or(&[]);
    if include.is_empty() && favorites.is_empty() && filters.is_empty() {
        return (0..chats.len()).collect();
    }
    chats
        .iter()
        .enumerate()
        .filter(|(_, chat)| {
            include.contains(&chat.id)
                || favorites.contains(&chat.id)
                || (!filters.is_empty() && chat_matches_filters(chat, filters))
        })
        .map(|(ix, _)| ix)
        .collect()
}

/// Folder filter codes from MAX: 0 unread, 1 read, 2 channel, 3 group, 4 dialog,
/// 7 muted, 8/9 contact/not contact (both dialogs, not bots), 10 bot, 11 not muted,
/// 12 marked unread. Owner/admin/organization codes carry no data here and are ignored.
pub(crate) fn chat_matches_filters(chat: &ChatRow, filters: &[i8]) -> bool {
    let has_type = filters.iter().any(|f| matches!(f, 2 | 3 | 4 | 8 | 9 | 10));
    if has_type {
        let type_ok = filters.iter().any(|f| match f {
            2 => chat.kind == ChatKind::Channel,
            3 => chat.kind == ChatKind::Group,
            4 | 8 | 9 => chat.kind == ChatKind::Dialog && !chat.is_bot,
            10 => chat.is_bot,
            _ => false,
        });
        if !type_ok {
            return false;
        }
    }
    for f in filters {
        match f {
            0 | 12 if chat.unread <= 0 => return false,
            1 if chat.unread > 0 => return false,
            7 if !chat.muted => return false,
            11 if chat.muted => return false,
            _ => {}
        }
    }
    true
}

/// Label of an unread counter pill (`None` when there is nothing unread).
pub(crate) fn unread_badge_label(unread: i32) -> Option<String> {
    if unread <= 0 {
        None
    } else if unread > 99 {
        Some("99+".to_string())
    } else {
        Some(unread.to_string())
    }
}

/// Everything that can change a chat row's content or measured height, used to
/// decide when the virtual list must re-measure its items.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct RowLayoutStamp {
    pub id: i64,
    pub pin_index: i64,
    pub muted: bool,
    pub unread: i32,
    pub preview_chars: usize,
    pub sender_chars: usize,
    pub has_thumb: bool,
    pub thumb_loaded: bool,
    pub preview_kind: PreviewKind,
    pub typing: bool,
}

/// Order-independent-of-map-iteration hash over visible rows in display order.
pub(crate) fn chat_rows_stamp(rows: impl Iterator<Item = RowLayoutStamp>) -> u64 {
    let mut hasher = DefaultHasher::new();
    let mut count = 0u64;
    for row in rows {
        count += 1;
        row.hash(&mut hasher);
    }
    count.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::{
        ChatKind, ChatRow, PreviewKind, RowLayoutStamp, apply_pinned_order, chat_matches_filters,
        chat_rows_stamp, unread_badge_label, upsert_chat,
    };

    fn chat(id: i64, time: i64, preview: &str) -> ChatRow {
        ChatRow {
            id,
            title: format!("чат {id}"),
            preview: preview.into(),
            unread: 0,
            time,
            peer_mark: 0,
            ..ChatRow::default()
        }
    }

    #[test]
    fn changed_chat_keeps_its_preview_and_new_chat_goes_by_time() {
        let mut first = chat(1, 300, "привет");
        first.avatar = Some("https://i.oneme.ru/a".into());
        let mut chats = vec![first, chat(2, 100, "пока")];
        let mut renamed = chat(1, 200, "");
        renamed.title = "Новое имя".into();
        upsert_chat(&mut chats, renamed);
        assert_eq!(chats[0].title, "Новое имя");
        assert_eq!((chats[0].preview.as_str(), chats[0].time), ("привет", 300));
        assert_eq!(chats[0].avatar.as_deref(), Some("https://i.oneme.ru/a"));
        upsert_chat(&mut chats, chat(3, 150, ""));
        let ids: Vec<i64> = chats.iter().map(|c| c.id).collect();
        assert_eq!(ids, [1, 3, 2]);
    }

    #[test]
    fn filter_codes_match_kind_and_state() {
        let filter = |kind, unread, muted, codes: &[i8]| {
            chat_matches_filters(
                &ChatRow {
                    kind,
                    unread,
                    muted,
                    ..ChatRow::default()
                },
                codes,
            )
        };
        assert!(filter(ChatKind::Group, 0, false, &[3]));
        assert!(!filter(ChatKind::Dialog, 0, false, &[3]));
        assert!(filter(ChatKind::Dialog, 2, false, &[0]));
        assert!(!filter(ChatKind::Dialog, 0, false, &[0]));
        assert!(filter(ChatKind::Dialog, 0, true, &[4, 7]));
        assert!(!filter(ChatKind::Dialog, 0, true, &[4, 11]));
        assert!(filter(ChatKind::Channel, 0, false, &[1, 2]));
        assert!(filter(ChatKind::Group, 0, false, &[5, 6]));
    }

    #[test]
    fn bot_folder_shows_only_bots_and_dialog_folder_skips_them() {
        let mut bot = chat(1, 1, "");
        bot.is_bot = true;
        let person = chat(2, 2, "");
        assert!(chat_matches_filters(&bot, &[10]));
        assert!(!chat_matches_filters(&person, &[10]));
        assert!(chat_matches_filters(&person, &[4]));
        assert!(!chat_matches_filters(&bot, &[4]));
    }

    #[test]
    fn pinned_order_follows_the_server_favorites() {
        let row = |id: i64, time: i64, pin_index: i64| ChatRow {
            id,
            title: format!("Чат {id}"),
            time,
            pin_index,
            ..ChatRow::default()
        };
        let mut chats = vec![
            row(10, 500, 99),
            row(1, 100, 0),
            row(2, 400, 0),
            row(3, 50, 0),
        ];
        apply_pinned_order(&mut chats, &[3, 1]);
        let ids: Vec<i64> = chats.iter().map(|c| c.id).collect();
        assert_eq!(ids, [3, 1, 10, 2]);
        assert_eq!((chats[0].pin_index, chats[1].pin_index), (2, 1));
        assert_eq!((chats[2].pin_index, chats[3].pin_index), (0, 0));
        apply_pinned_order(&mut chats, &[]);
        let ids: Vec<i64> = chats.iter().map(|c| c.id).collect();
        assert_eq!(ids, [10, 2, 1, 3]);
    }

    #[test]
    fn unread_badges_are_bounded() {
        assert_eq!(unread_badge_label(0), None);
        assert_eq!(unread_badge_label(-3), None);
        assert_eq!(unread_badge_label(7).as_deref(), Some("7"));
        assert_eq!(unread_badge_label(100).as_deref(), Some("99+"));
    }

    #[test]
    fn layout_stamp_tracks_preview_typing_and_thumb_changes() {
        let base = RowLayoutStamp {
            id: 1,
            pin_index: 0,
            muted: false,
            unread: 2,
            preview_chars: 4,
            sender_chars: 0,
            has_thumb: false,
            thumb_loaded: false,
            preview_kind: PreviewKind::Text,
            typing: false,
        };
        let a = chat_rows_stamp([base].into_iter());
        assert_ne!(
            a,
            chat_rows_stamp(
                [RowLayoutStamp {
                    preview_chars: 120,
                    ..base
                }]
                .into_iter()
            )
        );
        assert_ne!(
            a,
            chat_rows_stamp(
                [RowLayoutStamp {
                    typing: true,
                    ..base
                }]
                .into_iter()
            )
        );
        assert_ne!(
            a,
            chat_rows_stamp(
                [RowLayoutStamp {
                    thumb_loaded: true,
                    ..base
                }]
                .into_iter()
            )
        );
        assert_eq!(a, chat_rows_stamp([base].into_iter()));
    }
}
