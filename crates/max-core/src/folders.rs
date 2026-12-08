//! Chat folders (`FOLDERS_GET`, opcode 272).
//!
//! A folder carries explicit `include` chat ids and the "all chats" folder also carries
//! `favorites` (the pinned chats). Filter-only folders need the folder filter mapping, which is
//! not decoded yet; the UI keeps those unfiltered for now.

use max_proto::Opcode;
use max_proto::schema::packets::folders::get;
use max_proto::schema::types::ChatFolder;
use max_transport::Transport;

use crate::Result;

/// One server folder.
pub type Folder = ChatFolder;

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
