//! WhatsApp event invitations and encrypted attendance responses.
use super::*;
use crate::model::{Attendance, CalendarDraft};
use whatsapp_rust::{CreatedEvent, EventCreationParams, EventResponseType};

fn answer_type(answer: Attendance) -> EventResponseType {
    match answer {
        Attendance::Going => EventResponseType::Going,
        Attendance::Maybe => EventResponseType::Maybe,
        Attendance::Declined => EventResponseType::NotGoing,
    }
}

pub(super) fn attendance(response: Option<EventResponseType>) -> Option<Attendance> {
    match response? {
        EventResponseType::Going => Some(Attendance::Going),
        EventResponseType::Maybe => Some(Attendance::Maybe),
        EventResponseType::NotGoing => Some(Attendance::Declined),
        _ => None,
    }
}
pub(super) fn keep_responses(incoming: &mut Content, stored: &Message) {
    if let (Content::Calendar(new), Content::Calendar(old)) = (incoming, &stored.content) {
        for (who, response) in &old.responses {
            if new
                .responses
                .get(who)
                .is_none_or(|current| current.0 < response.0)
            {
                new.responses.insert(who.clone(), *response);
            }
        }
        if new.creator.is_empty() {
            new.creator.clone_from(&old.creator);
        }
    }
}

impl Worker {
    pub(super) fn restore_calendar_events(&self) {
        const KEY: &str = "calendar_events_v1";
        if self.archive.meta(KEY).ok().flatten().is_some() {
            return;
        }
        let result = (|| -> anyhow::Result<()> {
            for (chat, id, raw) in self.archive.unsupported_with_raw("event")? {
                let Ok(raw) = wa::Message::decode_from_slice(&raw) else {
                    continue;
                };
                let Some(Content::Calendar(mut e)) = classify(&raw) else {
                    continue;
                };
                let Some(old) = self.archive.message(&chat, &id)? else {
                    continue;
                };
                if !old.edited
                    && matches!(&old.content, Content::Unsupported {what} if what=="event")
                {
                    e.creator = old.sender;
                    self.archive
                        .set_content(&chat, &id, &Content::Calendar(e), false)?;
                }
            }
            self.archive.set_meta(KEY, "1")?;
            Ok(())
        })();
        if result.is_err() {
            log::warn!("could not restore archived events");
        }
    }

    pub(super) fn create_calendar_event(&self, chat: ChatId, draft: CalendarDraft) {
        let start = draft.start_time();
        let client = self.connected_client();
        let jid = Self::jid_of(&chat);
        let session = self.account_session;
        let commands = self.commands.clone();
        let allowed =
            self.destination_writable(&chat) && ChatKind::from_id(&chat) != ChatKind::Broadcast;
        let locale = self.locale;
        tokio::spawn(async move {
            let result = async {
                let start = start
                    .filter(|at| {
                        *at > crate::util::now() && allowed && !draft.name.trim().is_empty()
                    })
                    .ok_or_else(|| {
                        crate::i18n::gettext(
                            locale,
                            "Check the event name, start time and chat permissions.",
                        )
                        .into_owned()
                    })?;
                let (Some(client), Some(jid)) = (client, jid) else {
                    return Err(
                        crate::i18n::gettext(locale, "Not connected to WhatsApp").into_owned()
                    );
                };
                let location = (!draft.location.trim().is_empty()).then(|| {
                    let mut location = wa::message::LocationMessage::default();
                    location.name = Some(draft.location.trim().to_owned());
                    location
                });
                let params = EventCreationParams::builder()
                    .name(draft.name.trim().to_owned())
                    .start_time(start)
                    .maybe_description(
                        (!draft.description.trim().is_empty())
                            .then(|| draft.description.trim().to_owned()),
                    )
                    .maybe_location(location)
                    .build();
                client.events().create(jid, params).await.map_err(|_| {
                    crate::i18n::gettext(locale, "Could not create the event.").into_owned()
                })
            }
            .await;
            let _ = commands.send(Command::EventCreated {
                chat,
                session,
                result,
            });
        });
    }

    pub(super) fn calendar_created(&mut self, chat: ChatId, result: Result<CreatedEvent, String>) {
        let result = result.and_then(|sent| {
            let raw = &sent.send_result().message;
            let Some(Content::Calendar(mut event)) = classify(raw) else {
                return Err(
                    crate::i18n::gettext(self.locale, "Could not display the event.").into_owned(),
                );
            };
            event.creator = sent.creator().to_non_ad_string();
            self.store_message(
                Message {
                    id: sent.send_result().message_id.to_string(),
                    chat: chat.clone(),
                    sender: self.me(),
                    sender_name: None,
                    from_me: true,
                    timestamp: crate::util::now(),
                    history_order: None,
                    content: Content::Calendar(event),
                    status: Delivery::Sent,
                    delivered_at: None,
                    read_at: None,
                    quoted: None,
                    reactions: Vec::new(),
                    edited: false,
                    mentions: Vec::new(),
                    forwarded: false,
                    thumbnail: None,
                },
                Some(raw.encode_to_vec()),
                None,
            );
            Ok(())
        });
        self.emit(Event::CalendarSent {
            chat,
            id: String::new(),
            error: result.err(),
        });
    }

    fn calendar_key(&self, chat: &str, id: &str) -> Option<(Jid, Vec<u8>)> {
        let row = self.archive.message(chat, id).ok()??;
        let Content::Calendar(event) = row.content else {
            return None;
        };
        if event.canceled {
            return None;
        }
        let creator = Self::jid_of(if event.creator.is_empty() {
            &row.sender
        } else {
            &event.creator
        })?;
        let raw = wa::Message::decode_from_slice(&self.archive.raw(chat, id).ok()??).ok()?;
        let secret = [&raw, raw.base_message()].into_iter().find_map(|msg| {
            msg.message_context_info
                .as_option()?
                .message_secret
                .as_deref()
                .filter(|s| s.len() == 32)
        })?;
        Some((creator, secret.to_vec()))
    }

    pub(super) fn rsvp(&self, chat: ChatId, id: String, answer: Attendance) {
        let key = self.calendar_key(&chat, &id);
        let jid = Self::jid_of(&chat);
        let client = self.connected_client();
        let allowed = self.destination_writable(&chat);
        let commands = self.commands.clone();
        let session = self.account_session;
        let locale = self.locale;
        tokio::spawn(async move {
            let at = jiff::Timestamp::now().as_millisecond();
            let result = match (allowed, key, jid, client) {
                (true, Some((creator, secret)), Some(jid), Some(client)) => client
                    .events()
                    .respond_raw(jid, &id, &creator, &secret, answer_type(answer), None)
                    .await
                    .map(|_| ())
                    .map_err(|_| {
                        crate::i18n::gettext(locale, "Could not send your response.").into_owned()
                    }),
                _ => Err(
                    crate::i18n::gettext(locale, "This event is unavailable for responses.")
                        .into_owned(),
                ),
            };
            let _ = commands.send(Command::EventResponded {
                chat,
                id,
                answer,
                at,
                session,
                result,
            });
        });
    }

    pub(super) fn incoming_rsvp(
        &mut self,
        chat: &str,
        sender: &Jid,
        response: &wa::message::EncEventResponseMessage,
    ) {
        let Some(key) = response.event_creation_message_key.as_option() else {
            return;
        };
        let Some(id) = key.id.as_deref() else { return };
        let (Some(payload), Some(iv)) =
            (response.enc_payload.as_deref(), response.enc_iv.as_deref())
        else {
            return;
        };
        if !self.apply_rsvp(chat, id, sender, payload, iv)
            && matches!(self.archive.message(chat, id), Ok(None))
        {
            self.early.wait_rsvp(chat, id, sender, payload, iv);
        }
    }

    pub(super) fn apply_rsvp(
        &self,
        chat: &str,
        id: &str,
        sender: &Jid,
        payload: &[u8],
        iv: &[u8],
    ) -> bool {
        let Some((creator, secret)) = self.calendar_key(chat, id) else {
            return false;
        };
        let Ok(decrypted) = whatsapp_rust::wacore::event::decrypt_event_response_with_secret(
            payload,
            iv,
            &secret,
            id,
            &creator.to_non_ad_string(),
            &sender.to_non_ad_string(),
        ) else {
            return false;
        };
        let Some(answer) = attendance(decrypted.response) else {
            return false;
        };
        self.record_rsvp(
            chat,
            id,
            &self.canonical_str(&sender.to_non_ad_string()),
            decrypted.timestamp_ms.unwrap_or_default(),
            answer,
        );
        true
    }

    pub(super) fn record_rsvp(
        &self,
        chat: &str,
        id: &str,
        sender: &str,
        at: i64,
        answer: Attendance,
    ) {
        let Ok(Some(mut row)) = self.archive.message(chat, id) else {
            return;
        };
        let Content::Calendar(event) = &mut row.content else {
            return;
        };
        if event
            .responses
            .get(sender)
            .is_some_and(|(previous, _)| *previous >= at)
        {
            return;
        }
        event.responses.insert(sender.to_owned(), (at, answer));
        if let Ok(true) = self.archive.set_content(chat, id, &row.content, row.edited) {
            self.emit_message(chat, id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::receipt_tests::worker;
    use super::*;
    use whatsapp_rust::wacore::event::encrypt_event_response_with_secret;

    #[test]
    fn archived_invitation_accepts_encrypted_votes_and_keeps_the_newest() {
        let (mut worker, _, _, _) = worker();
        let chat = "100@g.us";
        let id = "party";
        let creator = "123@lid";
        let guest = "456@lid";
        let secret = [7u8; 32];
        worker.archive.ensure_chat(chat, "Weekend").unwrap();
        let mut raw = wa::Message::default();
        let mut event = wa::message::EventMessage::default();
        event.name = Some("Lunch".into());
        raw.event_message = MessageField::some(event);
        let mut context = wa::MessageContextInfo::default();
        context.message_secret = Some(secret.to_vec());
        raw.message_context_info = MessageField::some(context);
        let mut row = crate::archive::tests::message(chat, id, 100, false);
        row.content = Content::Unsupported {
            what: "event".into(),
        };
        row.sender = creator.into();
        let mut response = wa::message::EventResponseMessage::default();
        response.response = Some(EventResponseType::Going);
        response.timestamp_ms = Some(100);
        let (enc, iv) =
            encrypt_event_response_with_secret(&response, &secret, id, creator, guest).unwrap();
        let mut cipher = wa::message::EncEventResponseMessage::default();
        let mut key = wa::MessageKey::default();
        key.id = Some(id.into());
        cipher.event_creation_message_key = MessageField::some(key);
        cipher.enc_iv = Some(iv.to_vec());
        cipher.enc_payload = Some(enc);
        worker.incoming_rsvp(chat, &Worker::jid_of(guest).unwrap(), &cipher);
        worker
            .archive
            .insert_message(&row, Some(&raw.encode_to_vec()))
            .unwrap();
        worker.restore_calendar_events();
        worker.settle_early_events(chat, id);
        worker.record_rsvp(chat, id, guest, 50, Attendance::Declined);
        let row = worker.archive.message(chat, id).unwrap().unwrap();
        let Content::Calendar(event) = row.content else {
            panic!("event backfill")
        };
        assert_eq!(event.responses[guest], (100, Attendance::Going));
    }
    #[test]
    fn the_publisher_role_is_scoped_to_a_channel_and_cleared_on_disconnect() {
        let (mut worker, _, _, _) = worker();
        let id = "42@newsletter";
        worker.archive.ensure_chat(id, "Updates").unwrap();
        assert!(!worker.destination_writable(id));
        worker.channel_publishers.insert(id.into());
        assert!(worker.destination_writable(id));
        assert!(!worker.destination_writable("43@newsletter"));
        worker.status = LinkStatus::Connected;
        worker.set_status(LinkStatus::LoggedOut);
        assert!(!worker.destination_writable(id));
    }
}
