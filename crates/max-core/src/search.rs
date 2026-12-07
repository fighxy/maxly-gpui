//! Server-side message search across the account's chats (`SEARCH_CHAT`, opcode 68).
//!
//! PyMax and Komet send `{query, count}` and read `result` as `{chatId, message}` rows. The
//! desktop schema also carries an optional `chat` and a `marker` for paging; the first page is
//! enough here, the rest is loaded by asking again with a marker.

use max_proto::Opcode;
use max_proto::schema::packets::search::chat;
use max_proto::schema::types::{Chat, Message};
use max_transport::Transport;
use serde::Serialize;

use crate::Result;

/// One message found in any of the account's chats.
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    /// The chat the message belongs to.
    pub chat_id: i64,
    /// The message itself.
    pub message: Message,
    /// The chat, when the server included it.
    pub chat: Option<Chat>,
}

#[derive(Serialize)]
struct Params<'a> {
    query: &'a str,
    count: i32,
}

/// Search messages in every chat the account takes part in.
pub async fn messages(transport: &Transport, query: &str, count: i32) -> Result<Vec<Hit>> {
    let term = query.trim();
    if term.is_empty() {
        return Ok(Vec::new());
    }
    let r: chat::Response = transport
        .call(Opcode::SearchChat, &Params { query: term, count })
        .await?;
    Ok(r.result
        .into_iter()
        .map(|row| Hit {
            chat_id: row.chat_id,
            message: row.message,
            chat: row.chat,
        })
        .collect())
}
