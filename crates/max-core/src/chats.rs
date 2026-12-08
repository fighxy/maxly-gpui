//! Pin, mute, and leaving a chat.
//!
//! Pin and mute live in the account `CONFIG` (`opcode` 22) as `ChatSettings` per chat, the
//! map `core.dll` stores: `favIndex` and `dontDisturbUntil`. A pin index of 0 is not pinned;
//! any larger value is, and a bigger one sorts first. `dontDisturbUntil` of -1 is muted with
//! no end, 0 is not muted, and a time still ahead is muted until then. Those values are what
//! the settings map holds; they are not yet checked against the live server.
//!
//! Leaving a group or a channel is `CHAT_LEAVE`. Deleting a dialog for ourselves is
//! `CHAT_DELETE` with `forAll` false.

use std::collections::BTreeMap;

use max_proto::Opcode;
use max_proto::payload::to_msgpack;
use max_proto::schema::Any;
use max_proto::schema::packets::chat::{
    chat_clear, chat_delete, chat_info, chat_leave, chat_link_create, chat_link_delete,
    chat_links_list, chat_members, chat_members_update, chat_update, join as chat_join,
};
use max_proto::schema::packets::config;
use max_proto::schema::packets::messaging::send;
use max_proto::schema::types::{
    Chat, ChatId, ChatLink, ChatMember, ChatSettings, Configuration, OutgoingMessage,
};
use max_transport::Transport;
use rmpv::Value;
use serde::Deserialize;

use crate::Result;
use crate::messages::now_ms;

/// `favIndex` of a chat that is not pinned.
pub const UNPINNED: i64 = 0;
/// `dontDisturbUntil` of a chat muted with no end.
pub const MUTED_FOREVER: i64 = -1;
/// `dontDisturbUntil` of a chat whose notifications are on.
pub const NOT_MUTED: i64 = 0;

/// Pin order from account settings. `0` is not pinned.
pub fn pin_index(settings: &ChatSettings) -> i64 {
    settings.fav_index.unwrap_or(UNPINNED).max(UNPINNED)
}

/// Whether notifications for this chat are off right now.
pub fn is_muted(until: Option<i64>, now: i64) -> bool {
    match until {
        Some(t) if t < 0 => true,
        Some(t) if t > now => true,
        _ => false,
    }
}

/// Write one chat's settings. The answer may carry the stored row and a new config hash.
async fn write_settings(
    transport: &Transport,
    hash: &str,
    chat_id: i64,
    settings: ChatSettings,
) -> Result<config::Response> {
    let mut chats = BTreeMap::new();
    chats.insert(chat_id, settings);
    let params = config::Parameters {
        settings: Some(Configuration {
            hash: hash.to_string(),
            chats: Some(chats),
            ..Configuration::default()
        }),
        ..config::Parameters::default()
    };
    Ok(transport.call(Opcode::Config, &params).await?)
}

fn stored(response: &config::Response, chat_id: i64) -> Option<&ChatSettings> {
    response
        .chats
        .as_ref()
        .and_then(|chats| chats.get(&chat_id))
}

/// Pin or unpin `chat_id`. Returns the pin index now stored (0 when unpinned) and the config
/// hash from the answer, when the server sent one.
pub async fn set_pinned(
    transport: &Transport,
    hash: &str,
    chat_id: i64,
    pinned: bool,
) -> Result<(i64, Option<String>)> {
    let index = if pinned { now_ms() } else { UNPINNED };
    let response = write_settings(
        transport,
        hash,
        chat_id,
        ChatSettings {
            fav_index: Some(index),
            ..ChatSettings::default()
        },
    )
    .await?;
    let stored = stored(&response, chat_id).map(pin_index).unwrap_or(index);
    Ok((stored, response.hash))
}

/// Mute or unmute `chat_id`. Returns whether it is muted now, and a new config hash.
pub async fn set_muted(
    transport: &Transport,
    hash: &str,
    chat_id: i64,
    muted: bool,
) -> Result<(bool, Option<String>)> {
    let until = if muted { MUTED_FOREVER } else { NOT_MUTED };
    let response = write_settings(
        transport,
        hash,
        chat_id,
        ChatSettings {
            dont_disturb_until: Some(until),
            ..ChatSettings::default()
        },
    )
    .await?;
    let stored = stored(&response, chat_id)
        .map(|s| is_muted(s.dont_disturb_until, now_ms()))
        .unwrap_or(muted);
    Ok((stored, response.hash))
}

/// Leave a group or a channel (`CHAT_LEAVE`). The chat disappears from this account's list.
pub async fn leave(transport: &Transport, chat_id: i64) -> Result<()> {
    let params = chat_leave::Parameters { chat_id };
    let _: chat_leave::Response = transport.call(Opcode::ChatLeave, &params).await?;
    Ok(())
}

#[derive(Deserialize)]
struct JoinResponse {
    chat: Option<Chat>,
}

/// Join a chat by its invite or public link (`CHAT_JOIN` 57).
pub async fn join(transport: &Transport, link: &str) -> Result<Option<Chat>> {
    let params = chat_join::Parameters {
        link: Some(link.to_string()),
        ..chat_join::Parameters::default()
    };
    let r: JoinResponse = transport.call(Opcode::ChatJoin, &params).await?;
    Ok(r.chat)
}

/// `ChatId` of a group (`type` 1) or channel (`type` 2), as the MAX web client sends it.
fn link_chat_id(chat_id: i64, channel: bool) -> ChatId {
    ChatId {
        type_: if channel { 2 } else { 1 },
        primary_id: chat_id,
        secondary_id: None,
    }
}

/// Invite links of a group or channel (`CHAT_LINKS_LIST` 221).
pub async fn invite_links(
    transport: &Transport,
    chat_id: i64,
    channel: bool,
) -> Result<Vec<ChatLink>> {
    let params = chat_links_list::Parameters {
        chat_id: link_chat_id(chat_id, channel),
    };
    let r: chat_links_list::Response = transport.call(Opcode::ChatLinksList, &params).await?;
    Ok(r.links)
}

/// Create a new invite link (`CHAT_LINK_CREATE` 222).
pub async fn create_invite_link(
    transport: &Transport,
    chat_id: i64,
    channel: bool,
    title: Option<&str>,
) -> Result<ChatLink> {
    let params = chat_link_create::Parameters {
        chat_id: link_chat_id(chat_id, channel),
        title: title.map(str::to_string),
    };
    let r: chat_link_create::Response = transport.call(Opcode::ChatLinkCreate, &params).await?;
    Ok(r.link)
}

/// Delete invite links (`CHAT_LINK_DELETE` 223), returning the ids the server removed.
pub async fn delete_invite_links(
    transport: &Transport,
    chat_id: i64,
    channel: bool,
    link_ids: &[i64],
) -> Result<Vec<i64>> {
    let params = chat_link_delete::Parameters {
        chat_id: link_chat_id(chat_id, channel),
        link_ids: link_ids.to_vec(),
    };
    let r: chat_link_delete::Response = transport.call(Opcode::ChatLinkDelete, &params).await?;
    Ok(r.link_ids)
}

/// Create a group (`MSG_SEND` with a `CONTROL` `new` attachment, as MAX and PyMax do).
///
/// Returns the new chat from the reply, if the server sent one. `user_ids` may be empty; members
/// can be added later with [`add_members`].
pub async fn create_group(
    transport: &Transport,
    title: &str,
    user_ids: &[i64],
    cid: i64,
) -> Result<Option<Chat>> {
    let attach = Value::Map(vec![
        ("_type".into(), "CONTROL".into()),
        ("event".into(), "new".into()),
        ("chatType".into(), "CHAT".into()),
        ("title".into(), title.trim().into()),
        (
            "userIds".into(),
            Value::Array(user_ids.iter().map(|id| Value::from(*id)).collect()),
        ),
    ]);
    let params = send::Parameters {
        notify: Some(true),
        message: OutgoingMessage {
            cid: Some(cid),
            attaches: Some(vec![Any(attach)]),
            ..OutgoingMessage::default()
        },
        ..send::Parameters::default()
    };
    let r: send::Response = transport.call(Opcode::MessagingSend, &params).await?;
    Ok(r.chat)
}

/// Rename a group or channel (`CHAT_UPDATE`). The protocol keeps the title in `theme`.
pub async fn rename(transport: &Transport, chat_id: i64, title: &str) -> Result<Option<Chat>> {
    let params = chat_update::Parameters {
        chat_id: Some(chat_id),
        theme: Some(title.trim().to_string()),
        ..chat_update::Parameters::default()
    };
    let r: chat_update::Response = transport.call(Opcode::ChatUpdate, &params).await?;
    Ok(r.chat)
}

/// One chat as `CHAT_INFO` returns it, including its `pinnedMessage`.
pub async fn info(transport: &Transport, chat_id: i64) -> Result<Option<Chat>> {
    let r: chat_info::Response = transport
        .call(
            Opcode::ChatInfo,
            &chat_info::Parameters {
                chat_ids: vec![chat_id],
            },
        )
        .await?;
    Ok(r.chats.into_iter().next())
}

/// Pin one message or remove the pin (`CHAT_UPDATE`, `pinMessageId`; 0 unpins).
pub async fn pin(transport: &Transport, chat_id: i64, message_id: Option<i64>) -> Result<()> {
    let params = chat_update::Parameters {
        chat_id: Some(chat_id),
        pin_message_id: Some(message_id.unwrap_or(0)),
        notify_pin: Some(message_id.is_some()),
        ..chat_update::Parameters::default()
    };
    let _: chat_update::Response = transport.call(Opcode::ChatUpdate, &params).await?;
    Ok(())
}

/// Add members to a group or channel (`CHAT_MEMBERS_UPDATE`, `operation` `add`).
pub async fn add_members(
    transport: &Transport,
    chat_id: i64,
    user_ids: &[i64],
) -> Result<Option<Chat>> {
    let params = chat_members_update::Parameters {
        chat_id,
        operation: "add".to_string(),
        user_ids: Some(user_ids.to_vec()),
        show_history: Some(true),
        ..chat_members_update::Parameters::default()
    };
    let r: chat_members_update::Response =
        transport.call(Opcode::ChatMembersUpdate, &params).await?;
    Ok(r.chat)
}

/// Remove members from a group or channel (`CHAT_MEMBERS_UPDATE`, `operation` `remove`).
/// `clean_msg_period` 0 keeps their messages.
pub async fn remove_members(
    transport: &Transport,
    chat_id: i64,
    user_ids: &[i64],
) -> Result<Option<Chat>> {
    let params = chat_members_update::Parameters {
        chat_id,
        operation: "remove".to_string(),
        user_ids: Some(user_ids.to_vec()),
        clean_msg_period: Some(0),
        ..chat_members_update::Parameters::default()
    };
    let r: chat_members_update::Response =
        transport.call(Opcode::ChatMembersUpdate, &params).await?;
    Ok(r.chat)
}

/// Admin bits granted by [`set_admin`]: edit/delete, members, admins, info, pin, read all,
/// calls, links, posts and message management (Komet `ChatPermission`).
pub const FULL_ADMIN_PERMISSIONS: i32 = 2047;

/// Make a member an admin or take the role away (`CHAT_MEMBERS_UPDATE`, type `ADMIN`).
pub async fn set_admin(
    transport: &Transport,
    chat_id: i64,
    user_id: i64,
    admin: bool,
) -> Result<Option<Chat>> {
    let params = chat_members_update::Parameters {
        chat_id,
        operation: if admin { "add" } else { "remove" }.to_string(),
        user_ids: Some(vec![user_id]),
        type_: Some("ADMIN".to_string()),
        permissions: admin.then_some(FULL_ADMIN_PERMISSIONS),
        ..chat_members_update::Parameters::default()
    };
    let r: chat_members_update::Response =
        transport.call(Opcode::ChatMembersUpdate, &params).await?;
    Ok(r.chat)
}

/// One page of a chat's members (`CHAT_MEMBERS`), up to `count`.
pub async fn members(transport: &Transport, chat_id: i64, count: i32) -> Result<Vec<ChatMember>> {
    let params = chat_members::Parameters {
        chat_id,
        type_: Some("MEMBER".to_string()),
        marker: Some(0),
        count: Some(count),
        ..chat_members::Parameters::default()
    };
    let r: chat_members::Response = transport.call(Opcode::ChatMembers, &params).await?;
    Ok(r.members.unwrap_or_default())
}

/// Delete a dialog for ourselves (`CHAT_DELETE`, `forAll` false).
pub async fn delete_for_me(transport: &Transport, chat_id: i64) -> Result<()> {
    let params = chat_delete::Parameters {
        chat_id,
        last_event_time: Some(now_ms()),
        for_all: Some(false),
    };
    let _: rmpv::Value = transport.call(Opcode::ChatDelete, &params).await?;
    Ok(())
}

/// Clear the history for this account (`CHAT_CLEAR`, `forAll` false).
pub async fn clear_history(transport: &Transport, chat_id: i64) -> Result<()> {
    let params = chat_clear::Parameters {
        chat_id,
        last_event_time: now_ms(),
        for_all: Some(false),
    };
    let _ = transport
        .request(Opcode::ChatClear.as_u16(), to_msgpack(&params)?)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_index_treats_missing_and_negative_as_unpinned() {
        assert_eq!(pin_index(&ChatSettings::default()), 0);
        assert_eq!(
            pin_index(&ChatSettings {
                fav_index: Some(0),
                ..ChatSettings::default()
            }),
            0
        );
        assert_eq!(
            pin_index(&ChatSettings {
                fav_index: Some(-3),
                ..ChatSettings::default()
            }),
            0
        );
        assert_eq!(
            pin_index(&ChatSettings {
                fav_index: Some(9),
                ..ChatSettings::default()
            }),
            9
        );
    }

    #[test]
    fn mute_is_forever_or_still_ahead() {
        assert!(!is_muted(None, 1_000));
        assert!(!is_muted(Some(0), 1_000));
        assert!(!is_muted(Some(500), 1_000));
        assert!(is_muted(Some(-1), 1_000));
        assert!(is_muted(Some(2_000), 1_000));
    }
}
