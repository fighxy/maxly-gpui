//! Transcript state for one chat and the pure rules that update its rows.

use std::collections::HashSet;

use max_core::media::Attachment;

use crate::backend::{Delivery, MessageRow, Quote};
use crate::read_marks::ReadPoint;

/// Bottom space below the last transcript row so it clears the floating composer
/// bar when scrolled to the newest message.
pub(crate) const TAIL_CLEARANCE_PX: f32 = 86.;
/// Extra clearance while a reply or edit strip floats above the composer.
const COMPOSE_STRIP_CLEARANCE_PX: f32 = 68.;

/// Bottom clearance of the transcript's last row under the floating composer.
pub(crate) fn tail_clearance_px(compose_strip_open: bool) -> f32 {
    TAIL_CLEARANCE_PX
        + if compose_strip_open {
            COMPOSE_STRIP_CLEARANCE_PX
        } else {
            0.
        }
}

/// Stable key of a message row: its server id, or the client id while pending.
pub(crate) fn row_key(m: &MessageRow) -> u64 {
    u64::from_ne_bytes(if m.id != 0 { m.id } else { m.cid.unwrap_or(0) }.to_ne_bytes())
}

/// What [`History::add`] did with a message. The open transcript uses it to
/// insert or remeasure one virtual row instead of rebuilding the list.
pub(crate) enum Stored {
    /// A new row at the end.
    Pushed,
    /// An existing row was replaced.
    Updated(usize),
    /// The message was already shown.
    Skipped,
}

/// The messages of one chat as far as they are loaded.
#[derive(Default)]
pub(crate) struct History {
    pub(crate) messages: Vec<MessageRow>,
    pub(crate) loading: bool,
    pub(crate) error: Option<String>,
    /// Older messages exist on the server.
    pub(crate) has_more: bool,
    /// An older page is on its way.
    pub(crate) loading_older: bool,
    /// The last older-page request failed; retried only by the button.
    pub(crate) older_error: Option<String>,
    /// The newest message we already told the server we read: `(time, id)`.
    pub(crate) read_marked: Option<ReadPoint>,
    /// Message keys whose media (photos, link cards, animated emoji) was
    /// already requested, so only rows coming near the viewport ask for more.
    pub(crate) prepared: HashSet<u64>,
    /// Post keys whose channel view/comment counters were already requested this session.
    pub(crate) post_meta_prepared: HashSet<u64>,
}

impl History {
    /// Put an older page in front, skipping messages already shown and duplicates
    /// inside the page itself. Returns how many rows were inserted.
    pub(crate) fn prepend(&mut self, older: Vec<MessageRow>) -> usize {
        let mut known: HashSet<i64> = self
            .messages
            .iter()
            .map(|m| m.id)
            .filter(|id| *id != 0)
            .collect();
        let mut fresh: Vec<MessageRow> = older
            .into_iter()
            .filter(|m| m.id == 0 || known.insert(m.id))
            .collect();
        let added = fresh.len();
        fresh.append(&mut self.messages);
        self.messages = fresh;
        added
    }

    /// Add a message, or replace our pending copy with the same `cid`; skip known ids. A
    /// confirmed reply keeps the pending copy's quote if the server's copy has none.
    /// `prepared` is cleared for both row keys: pending photo previews use `local-file://`
    /// addresses while the confirmed row carries server CDN URLs that must be fetched.
    pub(crate) fn add(&mut self, mut message: MessageRow) -> Stored {
        if let Some(cid) = message.cid
            && let Some(ix) = self
                .messages
                .iter()
                .position(|m| m.out && m.cid == Some(cid))
        {
            self.prepared.remove(&row_key(&self.messages[ix]));
            self.prepared.remove(&row_key(&message));
            if message.reply.is_none() {
                message.reply = self.messages[ix].reply.take();
            }
            self.messages[ix] = message;
            return Stored::Updated(ix);
        }
        if message.id != 0 && self.messages.iter().any(|m| m.id == message.id) {
            return Stored::Skipped;
        }
        self.messages.push(message);
        Stored::Pushed
    }

    /// Put an edited copy in place of a known message. What the copy leaves out (time, quote,
    /// forward, cid) is kept from the shown one. Attachments are replaced by the server's list,
    /// including an explicit empty list (a removed `SHARE` link preview disappears); only when
    /// the server omitted `attaches` (`attachments_omitted`) do old attachments stay.
    pub(crate) fn edit(&mut self, mut new: MessageRow, attachments_omitted: bool) {
        let Some(old) = self.messages.iter_mut().find(|m| m.id == new.id) else {
            return;
        };
        if new.time == 0 {
            new.time = old.time;
        }
        if new.reply.is_none() {
            new.reply = old.reply.take();
        }
        if new.forwarded.is_none() {
            new.forwarded = old.forwarded.take();
        }
        if attachments_omitted {
            new.attachments = std::mem::take(&mut old.attachments);
        }
        new.cid = new.cid.or(old.cid);
        // Edited text can bring a new link or animated emoji; ask for it again
        // when the row is rendered near the viewport.
        self.prepared.remove(&row_key(&new));
        *old = new;
    }
}

/// Whether a cleared text box is still valid on save: a message keeps at least one
/// photo, video or file attachment (so it does not become an empty bubble).
pub(crate) fn allows_empty_caption(m: &MessageRow) -> bool {
    m.attachments.iter().any(|a| {
        matches!(
            a,
            Attachment::Photo { .. } | Attachment::Video { .. } | Attachment::File { .. }
        )
    })
}

/// Our message whose text or caption can be edited. Server `SHARE` link previews and
/// media (`Photo`/`Video`/`File`) do not block editing the text; stickers, voice notes
/// and attachments without a server id are left out so an edit cannot drop them.
/// Captionless photos/files can also be edited to add their first caption.
pub(crate) fn editable(m: &MessageRow) -> bool {
    m.out
        && m.id != 0
        && m.delivery == Delivery::Sent
        && m.forwarded.is_none()
        && max_core::media::edit_attachment_values(&m.attachments).is_some()
        && (!m.text.is_empty() || allows_empty_caption(m))
}

/// A quote of `m` for a reply; `chat_title` names the sender of dialogs and channel posts.
pub(crate) fn quote_of(m: &MessageRow, chat_title: &str) -> Quote {
    let sender = if m.out {
        "Вы".to_string()
    } else if m.sender.is_empty() {
        chat_title.to_string()
    } else {
        m.sender.clone()
    };
    Quote {
        id: m.id,
        sender,
        text: m.preview(),
    }
}

#[cfg(test)]
mod tests {
    use max_core::media::Attachment;

    use super::{
        Delivery, History, MessageRow, Quote, editable, quote_of, row_key, tail_clearance_px,
    };

    fn row(id: i64, cid: Option<i64>, out: bool, delivery: Delivery) -> MessageRow {
        MessageRow {
            id,
            cid,
            out,
            sender: String::new(),
            text: format!("m{id}"),
            time: id * 10,
            delivery,
            ..MessageRow::default()
        }
    }

    fn ours(id: i64, text: &str) -> MessageRow {
        MessageRow {
            id,
            out: true,
            text: text.into(),
            time: 1_000,
            ..MessageRow::default()
        }
    }

    #[test]
    fn confirmed_message_replaces_the_pending_copy_and_duplicates_are_skipped() {
        let mut h = History::default();
        h.add(row(1, None, false, Delivery::Sent));
        h.add(row(0, Some(77), true, Delivery::Pending));
        h.add(row(5, Some(77), true, Delivery::Sent));
        h.add(row(1, None, false, Delivery::Sent));
        let ids: Vec<(i64, Delivery)> = h.messages.iter().map(|m| (m.id, m.delivery)).collect();
        assert_eq!(ids, [(1, Delivery::Sent), (5, Delivery::Sent)]);
    }

    #[test]
    fn older_page_goes_in_front_without_duplicates() {
        let mut h = History {
            messages: vec![
                row(5, None, false, Delivery::Sent),
                row(6, None, false, Delivery::Sent),
            ],
            ..History::default()
        };
        let added = h.prepend(vec![
            row(3, None, false, Delivery::Sent),
            row(4, None, false, Delivery::Sent),
            row(5, None, false, Delivery::Sent),
        ]);
        assert_eq!(added, 2);
        let ids: Vec<i64> = h.messages.iter().map(|m| m.id).collect();
        assert_eq!(ids, [3, 4, 5, 6]);
    }

    #[test]
    fn older_page_deduplicates_repeated_ids_inside_the_page() {
        let mut h = History::default();
        let added = h.prepend(vec![
            row(3, None, false, Delivery::Sent),
            row(3, None, false, Delivery::Sent),
        ]);
        assert_eq!(added, 1);
        assert_eq!(h.messages.len(), 1);
    }

    #[test]
    fn an_edited_message_is_checked_for_media_again() {
        let mut h = History::default();
        h.add(row(5, None, false, Delivery::Sent));
        let key = row_key(&h.messages[0]);
        h.prepared.insert(key);
        h.edit(
            MessageRow {
                text: "новый текст".into(),
                ..row(5, None, false, Delivery::Sent)
            },
            true,
        );
        assert!(!h.prepared.contains(&key));
    }

    #[test]
    fn confirmed_reply_keeps_the_pending_quote() {
        let quote = Quote {
            id: 5,
            sender: "Анна".into(),
            text: "вопрос".into(),
        };
        let mut h = History::default();
        h.add(MessageRow {
            cid: Some(9),
            delivery: Delivery::Pending,
            reply: Some(quote.clone()),
            ..ours(0, "ответ")
        });
        h.add(MessageRow {
            cid: Some(9),
            ..ours(6, "ответ")
        });
        assert_eq!(h.messages.len(), 1);
        assert_eq!(
            (h.messages[0].id, h.messages[0].reply.clone()),
            (6, Some(quote))
        );
    }

    #[test]
    fn an_edit_changes_text_and_keeps_what_it_leaves_out() {
        let mut h = History::default();
        h.add(MessageRow {
            attachments: vec![Attachment::File {
                file_id: 1,
                name: "a.pdf".into(),
                size: 1,
            }],
            reply: Some(Quote::default()),
            ..ours(6, "старый")
        });
        h.edit(
            MessageRow {
                edited: true,
                time: 0,
                ..ours(6, "новый")
            },
            true,
        );
        let m = &h.messages[0];
        assert_eq!((m.text.as_str(), m.time, m.edited), ("новый", 1_000, true));
        assert_eq!(m.attachments.len(), 1);
        assert!(m.reply.is_some());
        h.edit(ours(99, "чужой id"), false);
        assert_eq!(h.messages[0].text, "новый");
    }

    #[test]
    fn only_our_sent_plain_messages_are_editable() {
        assert!(editable(&ours(1, "текст")));
        assert!(!editable(&ours(0, "отправка")));
        assert!(!editable(&MessageRow {
            out: false,
            ..ours(1, "текст")
        }));
        assert!(!editable(&MessageRow {
            forwarded: Some("Канал".into()),
            ..ours(1, "текст")
        }));
        assert!(!editable(&MessageRow {
            attachments: vec![Attachment::Other {
                kind: "VIDEO".into()
            }],
            ..ours(1, "[Видео] текст")
        }));
    }

    #[test]
    fn tail_clearance_covers_the_floating_composer() {
        assert!(
            tail_clearance_px(false) >= 80.,
            "clears the ~76px bar plus margins"
        );
        assert!(
            tail_clearance_px(true) - tail_clearance_px(false) >= 60.,
            "compose strip plus its gap clears the last bubble"
        );
    }

    #[test]
    fn quotes_name_the_sender() {
        assert_eq!(quote_of(&ours(1, "да"), "Анна").sender, "Вы");
        let post = MessageRow {
            out: false,
            ..ours(2, "новость")
        };
        assert_eq!(quote_of(&post, "Канал").sender, "Канал");
    }
}

#[cfg(test)]
mod edit_rules_tests {
    use super::{Delivery, History, MessageRow, allows_empty_caption, editable};
    use max_core::media::Attachment;

    fn own_with(text: &str, attachments: Vec<Attachment>) -> MessageRow {
        MessageRow {
            id: 10,
            out: true,
            text: text.to_string(),
            time: 1000,
            delivery: Delivery::Sent,
            attachments,
            ..MessageRow::default()
        }
    }

    #[test]
    fn share_and_captionless_photo_are_editable_but_stickers_and_audio_are_not() {
        let share = Attachment::Share {
            url: "https://example.com".into(),
            title: "Статья".into(),
            description: String::new(),
            host: "example.com".into(),
            image: None,
            sensitive: false,
        };
        assert!(editable(&own_with("https://example.com", vec![share])));
        assert!(editable(&own_with(
            "",
            vec![Attachment::Photo {
                photo_id: Some(3),
                url: "u".into(),
                width: 100,
                height: 100,
            }]
        )));
        assert!(!editable(&own_with(
            "подпись",
            vec![Attachment::Sticker { url: "s".into() }]
        )));
        assert!(!editable(&own_with(
            "",
            vec![Attachment::Photo {
                photo_id: None,
                url: "u".into(),
                width: 10,
                height: 10,
            }]
        )));
        assert!(allows_empty_caption(&own_with(
            "",
            vec![Attachment::File {
                file_id: 5,
                name: "doc.pdf".into(),
                size: 10,
            }]
        )));
        assert!(!allows_empty_caption(&own_with("x", vec![])));
    }

    #[test]
    fn edit_replaces_explicit_empty_attachments_but_keeps_omitted_ones() {
        let photo = Attachment::Photo {
            photo_id: Some(3),
            url: "u".into(),
            width: 100,
            height: 100,
        };
        let mut h = History {
            messages: vec![own_with("подпись", vec![photo])],
            ..History::default()
        };
        let mut edited = own_with("без карточки", Vec::new());
        edited.attachments = Vec::new();
        // Server explicitly returned no attachments (e.g. SHARE card removed).
        h.edit(edited.clone(), false);
        assert!(h.messages[0].attachments.is_empty());
        // Server omitted `attaches` in its answer: keep current attachments.
        h.edit(edited, true);
        assert!(
            h.messages[0].attachments.is_empty(),
            "nothing to keep after explicit removal"
        );

        h.messages[0].attachments = vec![Attachment::File {
            file_id: 9,
            name: "f".into(),
            size: 1,
        }];
        h.edit(own_with("ещё правка", Vec::new()), true);
        assert_eq!(
            h.messages[0].attachments.len(),
            1,
            "omitted attaches keeps files"
        );
    }
}

#[cfg(test)]
mod confirmed_media_tests {
    use super::{Delivery, History, MessageRow, row_key};
    use max_core::media::Attachment;

    #[test]
    fn replacing_local_preview_with_server_row_drops_prepared_flag() {
        let mut h = History::default();
        let pending = MessageRow {
            cid: Some(777),
            out: true,
            text: String::new(),
            time: 100,
            delivery: Delivery::Pending,
            attachments: vec![Attachment::Photo {
                photo_id: None,
                url: "local-file:///tmp/shot.png".into(),
                width: 0,
                height: 0,
            }],
            ..MessageRow::default()
        };
        h.add(pending);
        let old_key = row_key(&h.messages[0]);
        h.prepared.insert(old_key);

        let confirmed = MessageRow {
            id: 555_000,
            cid: Some(777),
            out: true,
            text: String::new(),
            time: 101,
            delivery: Delivery::Sent,
            attachments: vec![Attachment::Photo {
                photo_id: Some(42),
                url: "https://cdn.example/photo.jpg".into(),
                width: 640,
                height: 360,
            }],
            ..MessageRow::default()
        };
        h.add(confirmed);
        assert_eq!(
            h.messages.len(),
            1,
            "confirmed row replaces the pending one"
        );
        let new_key = row_key(&h.messages[0]);
        assert_ne!(old_key, new_key);
        assert!(!h.prepared.contains(&old_key), "old preview key dropped");
        assert!(
            !h.prepared.contains(&new_key),
            "server photo URL will be requested"
        );
    }
}
