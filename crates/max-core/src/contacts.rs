//! Contact details for ids the client has no name for (`CONTACT_INFO`, opcode 32).
//!
//! `LOGIN` with `contactsSync` 0 answered without a `contacts` list in a live run, so dialog
//! peers and group senders arrive as bare ids. The request sends only `contactIds` (as PyMax
//! does); the desktop layout also has `contactType` and `chatId`, whose values are not decoded.

use max_proto::Opcode;
use max_proto::schema::packets::contact::{
    contact_by_phone, contact_create, contact_info, contact_list, contact_update, presence,
};
use max_proto::schema::types::Presence;
use max_transport::Transport;
use serde::Serialize;

use crate::Result;

/// A contact (`Api::OneMe::Types::Contact`).
pub type Contact = max_proto::schema::types::Contact;

#[derive(Serialize)]
struct Params<'a> {
    #[serde(rename = "contactIds")]
    contact_ids: &'a [i64],
}

/// Ask for the presence of these user ids (`CONTACT_PRESENCE`, opcode 35).
/// The server decides which ids appear in the response map, including whether it
/// returns an entry for our own user id.
pub async fn presence(
    transport: &Transport,
    ids: &[i64],
) -> Result<std::collections::BTreeMap<i64, Presence>> {
    let r: presence::Response = transport
        .call(
            Opcode::Presence,
            &presence::Parameters {
                contact_ids: ids.to_vec(),
            },
        )
        .await?;
    Ok(r.presence)
}

/// Ask for the contacts with these ids.
pub async fn contact_info(transport: &Transport, ids: &[i64]) -> Result<Vec<Contact>> {
    let r: contact_info::Response = transport
        .call(Opcode::ContactInfo, &Params { contact_ids: ids })
        .await?;
    Ok(r.contacts)
}

/// Rename a contact for this account (`CONTACT_UPDATE`, action `UPDATE`).
///
/// The first word becomes `firstName`, the rest `lastName`; the server's contact is returned
/// when the answer carries one.
pub async fn rename(transport: &Transport, contact_id: i64, name: &str) -> Result<Option<Contact>> {
    let name = name.trim();
    let mut parts = name.splitn(2, char::is_whitespace);
    let first = parts.next().unwrap_or(name);
    let last = parts.next().map(str::trim).filter(|s| !s.is_empty());
    let params = contact_update::Parameters {
        contact_id,
        action: "UPDATE".to_string(),
        first_name: Some(first.to_string()),
        last_name: last.map(|s| s.to_string()),
    };
    let r: contact_update::Response = transport.call(Opcode::ContactUpdate, &params).await?;
    Ok(r.contact)
}

/// Add a contact by phone (`CONTACT_CREATE` / `CONTACT_ADD_BY_PHONE`, opcode 41).
///
/// The server returns the contact it created or found.
pub async fn create(transport: &Transport, phone: &str, name: &str) -> Result<Option<Contact>> {
    let name = name.trim();
    let mut parts = name.splitn(2, char::is_whitespace);
    let first = parts.next().filter(|s| !s.is_empty());
    let last = parts.next().map(str::trim).filter(|s| !s.is_empty());
    let params = contact_create::Parameters {
        phone: phone.trim().to_string(),
        first_name: first.map(|s| s.to_string()),
        last_name: last.map(|s| s.to_string()),
    };
    let r: contact_create::Response = transport.call(Opcode::ContactCreate, &params).await?;
    Ok(r.contact)
}

/// Find a user by phone (`CONTACT_BY_PHONE`, opcode 46). `None` when nobody has it.
pub async fn by_phone(transport: &Transport, phone: &str) -> Result<Option<Contact>> {
    let params = contact_by_phone::Parameters {
        phone: phone.trim().to_string(),
    };
    let r: contact_by_phone::Response = transport.call(Opcode::ContactByPhone, &params).await?;
    Ok(r.contact)
}

/// Add an existing user to contacts (`CONTACT_UPDATE`, action `ADD`).
pub async fn add(transport: &Transport, contact_id: i64) -> Result<Option<Contact>> {
    let params = contact_update::Parameters {
        contact_id,
        action: "ADD".to_string(),
        first_name: None,
        last_name: None,
    };
    let r: contact_update::Response = transport.call(Opcode::ContactUpdate, &params).await?;
    Ok(r.contact)
}

/// Block or unblock a user (`CONTACT_UPDATE`, actions `BLOCK` / `UNBLOCK`).
pub async fn set_blocked(
    transport: &Transport,
    contact_id: i64,
    blocked: bool,
) -> Result<Option<Contact>> {
    let params = contact_update::Parameters {
        contact_id,
        action: if blocked { "BLOCK" } else { "UNBLOCK" }.to_string(),
        first_name: None,
        last_name: None,
    };
    let r: contact_update::Response = transport.call(Opcode::ContactUpdate, &params).await?;
    Ok(r.contact)
}

/// Ids of the users blocked for this account (`CONTACT_LIST`, status `BLOCKED`).
pub async fn blocked(transport: &Transport) -> Result<Vec<i64>> {
    let params = contact_list::Parameters {
        status: "BLOCKED".to_string(),
        from: Some(0),
        count: Some(100),
    };
    let r: contact_list::Response = transport.call(Opcode::ContactList, &params).await?;
    Ok(r.contacts.into_iter().map(|c| c.id).collect())
}
