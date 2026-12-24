//! Channel post comments and view statistics.
//!
//! Layouts from `core.dll` ([`max_proto::schema`]) and PyMax `MessageService`:
//! - comments are messages of the channel `chat_id` tagged by `post_id` (`CHAT_HISTORY`
//!   with `postId` and `from: -1` for the newest page, PyMax `fetch_comments`);
//! - a new comment goes through `MSG_SEND` with top-level `postId` (`send_comment`);
//! - `CHAT_SUBSCRIBE` (75) with `postId` subscribes the session to a post's comment pushes;
//! - `MSG_GET_COMMENTS_INFO` (91, desktop `Comments::GetCommentsUpdates`) returns fresh
//!   `totalCount` values for posts, and `MSG_GET_STAT` (74) returns `views` for posts.

use max_proto::Opcode;
use max_proto::schema::packets::chat::{chat_history, chat_subscribe, msg_get_stat};
use max_proto::schema::packets::comments::get_comments_updates;
use max_proto::schema::packets::messaging::send;
use max_proto::schema::types::{MessageElement, OutgoingMessage};
use max_transport::Transport;

use crate::Result;
use crate::messages::{LINK_REPLY, Message, SendResponse};

/// How many comments one comments page asks for (PyMax `fetch_comments` default).
pub const COMMENTS_PAGE: i32 = 30;

/// A page of comments on post `post_id` in channel `chat_id`, oldest first.
/// `from` is the time cursor in ms: `-1` asks for the newest page (PyMax convention),
/// or pass the oldest loaded comment's `time` to page further back.
pub async fn comments_history(
    transport: &Transport,
    chat_id: i64,
    post_id: i64,
    from: i64,
    backward: i32,
) -> Result<Vec<Message>> {
    let params = chat_history::Parameters {
        chat_id,
        post_id: Some(post_id),
        from,
        backward,
        backward_time: 0,
        forward: 0,
        forward_time: 0,
        item_type: None,
    };
    let r: chat_history::Response = transport.call(Opcode::ChatHistory, &params).await?;
    let mut messages = r.messages;
    messages.sort_by_key(|m| (m.time, m.id));
    Ok(messages)
}

/// Post a text comment on a channel post (`MSG_SEND` with `postId`).
pub async fn send_comment(
    transport: &Transport,
    chat_id: i64,
    post_id: i64,
    text: &str,
    cid: i64,
    reply_to: Option<i64>,
    elements: &[MessageElement],
) -> Result<SendResponse> {
    let params = send::Parameters {
        chat_id: Some(chat_id),
        post_id: Some(post_id),
        notify: Some(true),
        message: OutgoingMessage {
            cid: Some(cid),
            text: Some(text.to_string()),
            link: reply_to.map(|message_id| {
                max_proto::schema::types::outgoing_message::OutgoingMessageLink {
                    type_: LINK_REPLY.to_string(),
                    message_id,
                    ..Default::default()
                }
            }),
            elements: (!elements.is_empty()).then(|| elements.to_vec()),
            ..OutgoingMessage::default()
        },
        ..send::Parameters::default()
    };
    Ok(transport.call(Opcode::MessagingSend, &params).await?)
}

/// Subscribe (`true`) or unsubscribe (`false`) the session to comment pushes of a post
/// (`CHAT_SUBSCRIBE`, PyMax `subscribe_comments`).
pub async fn subscribe_comments(
    transport: &Transport,
    chat_id: i64,
    post_id: i64,
    subscribe: bool,
) -> Result<()> {
    let params = chat_subscribe::Parameters {
        chat_id,
        post_id: Some(post_id),
        subscribe,
    };
    let _: rmpv::Value = transport.call(Opcode::ChatSubscribe, &params).await?;
    Ok(())
}

/// Fresh comment counters `(post_id, total_count)` for posts of `chat_id` (opcode 91).
pub async fn comments_info(
    transport: &Transport,
    chat_id: i64,
    post_ids: &[i64],
) -> Result<Vec<(i64, i32)>> {
    if post_ids.is_empty() {
        return Ok(Vec::new());
    }
    let params = get_comments_updates::Parameters {
        chat_id,
        post_ids: post_ids.to_vec(),
    };
    let r: get_comments_updates::Response =
        transport.call(Opcode::GetCommentsUpdates, &params).await?;
    Ok(r.comments_info_updates
        .into_iter()
        .map(|u| (u.post_id, u.comments_info.total_count))
        .collect())
}

/// Fresh view counters `(message_id, views)` for posts of a channel (opcode 74).
pub async fn message_stats(
    transport: &Transport,
    chat_id: i64,
    message_ids: &[i64],
) -> Result<Vec<(i64, i32)>> {
    if message_ids.is_empty() {
        return Ok(Vec::new());
    }
    let params = msg_get_stat::Parameters {
        chat_id,
        message_ids: message_ids.to_vec(),
    };
    let r: msg_get_stat::Response = transport.call(Opcode::MsgGetStat, &params).await?;
    Ok(r.stats
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(id, s)| s.views.map(|v| (id, v)))
        .collect())
}
