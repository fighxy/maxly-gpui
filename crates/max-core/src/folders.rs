//! Chat folders (`FOLDERS_GET` opcode 272, `FOLDERS_UPDATE` opcode 274).
//!
//! A folder carries explicit `include` chat ids and the "all chats" folder also carries
//! `favorites` (the pinned chats, top first). `FOLDERS_UPDATE` echoes the folder back with
//! new `favorites`, which is how pinning works on the live server; the older
//! `config.chats.favIndex` is only a fallback before folders arrive.

use std::collections::BTreeSet;

use max_proto::Opcode;
use max_proto::schema::packets::folders::{get, update};
use max_proto::schema::types::ChatFolder;
use max_transport::Transport;
use serde::Deserialize;

use crate::Result;

/// Id of the system folder that holds the pinned chats in its `favorites`.
pub const ALL_CHATS_FOLDER_ID: &str = "all.chat.folder";

/// One server folder.
pub type Folder = ChatFolder;

/// Whether `folder` is the system "all chats" folder: by its id, or by the default title
/// when the server did not mark the id.
pub fn is_all_chats(folder: &Folder) -> bool {
    folder.id == ALL_CHATS_FOLDER_ID
        || matches!(
            folder.title.trim().to_lowercase().as_str(),
            "все" | "все чаты" | "all" | "all chats"
        )
}

/// The system "all chats" folder, if the list has it.
pub fn all_chats(folders: &[Folder]) -> Option<&Folder> {
    folders
        .iter()
        .find(|f| f.id == ALL_CHATS_FOLDER_ID)
        .or_else(|| folders.iter().find(|f| is_all_chats(f)))
}

/// Pinned chat ids, top first and without duplicates. `None` when there is no all-chats
/// folder or it has no `favorites` field (pins unknown); `Some(empty)` means nothing is pinned.
pub fn pinned_ids(folders: &[Folder]) -> Option<Vec<i64>> {
    let favorites = all_chats(folders)?.favorites.as_ref()?;
    let mut seen = BTreeSet::new();
    Some(
        favorites
            .iter()
            .copied()
            .filter(|id| seen.insert(*id))
            .collect(),
    )
}

/// The full folder list as the server knows it.
pub async fn list(transport: &Transport) -> Result<Vec<Folder>> {
    let r: get::Response = transport
        .call(
            Opcode::FoldersGet,
            &get::Parameters {
                folder_sync: Some(0),
            },
        )
        .await?;
    Ok(r.folders.unwrap_or_default())
}

/// Answer to `FOLDERS_UPDATE`; the folder is optional because an empty pin change can be
/// acknowledged with just `folderSync`.
#[derive(Deserialize)]
struct UpdateReply {
    folder: Option<ChatFolder>,
}

/// Pin or unpin `chat_id` by sending the whole new `favorites` list of the all-chats
/// folder (`FOLDERS_UPDATE` 274). Returns the updated folder list and the new pinned ids,
/// or `None` when the account has no all-chats folder.
pub async fn set_pinned(
    transport: &Transport,
    mut folders: Vec<Folder>,
    chat_id: i64,
    pinned: bool,
) -> Result<Option<(Vec<Folder>, Vec<i64>)>> {
    let Some(index) = folders.iter().position(is_all_chats) else {
        return Ok(None);
    };
    let mut favorites = folders[index].favorites.clone().unwrap_or_default();
    favorites.retain(|id| *id != chat_id);
    if pinned {
        favorites.insert(0, chat_id);
    }
    let mut seen = BTreeSet::new();
    favorites.retain(|id| seen.insert(*id));

    let folder = &folders[index];
    let params = update::Parameters {
        id: folder.id.clone(),
        title: folder.title.clone(),
        emoji: folder.emoji.clone(),
        include: folder.include.clone(),
        favorites: Some(favorites.clone()),
        filters: folder.filters.clone(),
        options: folder.options.clone(),
    };
    let reply: UpdateReply = transport.call(Opcode::FoldersUpdate, &params).await?;
    let mut updated = reply.folder.unwrap_or_else(|| folder.clone());
    if updated.id.is_empty() {
        updated.id = folder.id.clone();
    }
    if updated.title.is_empty() {
        updated.title = folder.title.clone();
    }
    if updated.include.is_none() {
        updated.include = folder.include.clone();
    }
    if updated.filters.is_none() {
        updated.filters = folder.filters.clone();
    }
    if updated.options.is_none() {
        updated.options = folder.options.clone();
    }
    if updated.favorites.is_none() {
        updated.favorites = Some(favorites.clone());
    }
    let ids = pinned_ids(std::slice::from_ref(&updated)).unwrap_or(favorites);
    folders[index] = updated;
    Ok(Some((folders, ids)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(id: &str, title: &str, favorites: Option<Vec<i64>>) -> Folder {
        Folder {
            id: id.into(),
            title: title.into(),
            favorites,
            ..Folder::default()
        }
    }

    #[test]
    fn all_chats_folder_by_id_or_title() {
        let by_id = [folder("all.chat.folder", "Anything", Some(vec![3, 1]))];
        assert_eq!(
            all_chats(&by_id).map(|f| f.id.as_str()),
            Some("all.chat.folder")
        );
        let by_title = [folder("x", "  Все  ", Some(vec![5]))];
        assert!(is_all_chats(&by_title[0]));
        assert_eq!(pinned_ids(&by_title), Some(vec![5]));
        assert!(all_chats(&[folder("work", "Работа", None)]).is_none());
    }

    #[test]
    fn pinned_ids_keep_order_drop_duplicates_and_distinguish_unknown() {
        let folders = [folder("all.chat.folder", "Все", Some(vec![9, 2, 9, 4]))];
        assert_eq!(pinned_ids(&folders), Some(vec![9, 2, 4]));
        let unknown = [folder("all.chat.folder", "Все", None)];
        assert_eq!(pinned_ids(&unknown), None);
        let clear = [folder("all.chat.folder", "Все", Some(vec![]))];
        assert_eq!(pinned_ids(&clear), Some(vec![]));
    }
}
