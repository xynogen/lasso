use std::collections::HashMap;

use kdeconnect_core::{
    device::DeviceId,
    plugins::sms::{SmsConversationRequest, SmsMessages},
};

use super::AppState;

/// Messages per history request (`numberToRequest`).
pub const SMS_PAGE: u32 = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum History {
    /// Asked the phone; skeleton rows show until the reply.
    Loading,
    /// `more`: the last page was full, so older messages may exist.
    Loaded { more: bool },
}

/// Android `Telephony.Sms.MESSAGE_TYPE_INBOX`; 2 is sent.
pub const SMS_INBOX: i32 = 1;

/// Match key for a phone number: its last 9 digits, so "+62 812-3456-7890"
/// and "081234567890" meet. Short codes keep all their digits.
pub fn phone_key(number: &str) -> String {
    let digits: Vec<char> = number.chars().filter(char::is_ascii_digit).collect();
    digits[digits.len().saturating_sub(9)..].iter().collect()
}

impl AppState {
    /// Contact name for a phone number, matched on its last digits.
    pub fn contact_name(&self, device: &str, number: &str) -> Option<&str> {
        let key = phone_key(number);
        if key.is_empty() {
            return None;
        }
        self.contacts.get(device)?.get(&key).map(String::as_str)
    }

    /// Received messages the phone marks unread and Lasso has not shown.
    pub fn unread(&self, device: &str, thread: i64) -> usize {
        let seen = self
            .seen
            .get(&(device.to_owned(), thread))
            .copied()
            .unwrap_or(i64::MIN);
        self.messages
            .get(device)
            .and_then(|threads| threads.get(&thread))
            .map_or(0, |list| {
                list.iter()
                    .filter(|m| m.message_type == SMS_INBOX && m.read == 0 && m.date > seen)
                    .count()
            })
    }

    pub fn unread_total(&self, device: &str) -> usize {
        self.messages.get(device).map_or(0, |threads| {
            threads.keys().map(|t| self.unread(device, *t)).sum()
        })
    }

    /// Ask for a thread's newest page once; `None` when it is loading or loaded.
    pub fn open_history(&mut self, device: &str, thread: i64) -> Option<SmsConversationRequest> {
        let key = (device.to_owned(), thread);
        if self.history.contains_key(&key) {
            return None;
        }
        self.history.insert(key, History::Loading);
        Some(SmsConversationRequest {
            thread_id: thread,
            range_start_timestamp: None,
            number_to_request: SMS_PAGE,
        })
    }

    /// Ask for the page before the oldest message held; `None` unless more may exist.
    pub fn older_history(&mut self, device: &str, thread: i64) -> Option<SmsConversationRequest> {
        let key = (device.to_owned(), thread);
        if self.history.get(&key) != Some(&History::Loaded { more: true }) {
            return None;
        }
        let oldest = self.messages.get(device)?.get(&thread)?.first()?.date;
        self.history.insert(key, History::Loading);
        // Android returns messages dated at or before the start, newest first.
        Some(SmsConversationRequest {
            thread_id: thread,
            range_start_timestamp: Some(oldest - 1),
            number_to_request: SMS_PAGE,
        })
    }

    /// Mark a thread read up to its newest message. True when that changed anything.
    pub fn mark_read(&mut self, device: &str, thread: i64) -> bool {
        let unread = self.unread(device, thread);
        let newest = self
            .messages
            .get(device)
            .and_then(|threads| threads.get(&thread))
            .and_then(|list| list.last())
            .map(|m| m.date);
        if let Some(newest) = newest {
            self.seen.insert((device.to_owned(), thread), newest);
        }
        unread > 0
    }

    pub(super) fn merge_messages(&mut self, id: DeviceId, sms: SmsMessages) {
        let threads = self.messages.entry(id.0.clone()).or_default();
        let mut touched: Vec<(i64, usize)> = Vec::new();
        for message in sms.messages {
            let thread = threads.entry(message.thread_id).or_default();
            match touched.iter_mut().find(|(t, _)| *t == message.thread_id) {
                Some((_, n)) => *n += 1,
                None => touched.push((message.thread_id, 1)),
            }
            // SMS and MMS ids come from separate tables, so the date is part of the key.
            match thread
                .iter_mut()
                .find(|m| m.id == message.id && m.date == message.date)
            {
                Some(old) => *old = message,
                None => thread.push(message),
            }
        }
        for (thread, count) in touched {
            if let Some(list) = threads.get_mut(&thread) {
                list.sort_by_key(|m| m.date);
            }
            // ponytail: a new incoming SMS during a request also ends Loading; the next page click retries.
            if let Some(h) = self.history.get_mut(&(id.0.clone(), thread))
                && *h == History::Loading
            {
                *h = History::Loaded {
                    more: u32::try_from(count).is_ok_and(|n| n >= SMS_PAGE),
                };
            }
        }
    }

    pub(super) fn merge_contacts(&mut self, id: DeviceId, contacts: HashMap<String, String>) {
        let book = self.contacts.entry(id.0).or_default();
        for (number, name) in contacts {
            let key = phone_key(&number);
            if !key.is_empty() {
                book.insert(key, name);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kdeconnect_core::{event::ConnectionEvent, plugins::sms::SmsMessage};

    const PHONE: &str = "p";
    const THREAD: i64 = 7;

    fn sms(id: i64, date: i64, inbox: bool, read: i32) -> SmsMessage {
        SmsMessage {
            id,
            addresses: Vec::new(),
            attachments: Vec::new(),
            body: format!("m{id}"),
            date,
            message_type: if inbox { SMS_INBOX } else { 2 },
            read,
            thread_id: THREAD,
            sub_id: None,
            event: None,
        }
    }

    fn sms_batch(messages: Vec<SmsMessage>) -> ConnectionEvent {
        ConnectionEvent::SmsMessages((
            DeviceId(PHONE.into()),
            SmsMessages {
                messages,
                version: Some(2),
            },
        ))
    }

    fn history(state: &AppState) -> History {
        state.history[&(PHONE.into(), THREAD)]
    }

    #[test]
    fn sms_resends_replace_messages_and_unread_counts_update() {
        let mut state = AppState::default();
        let changed = state.apply(sms_batch(vec![sms(2, 200, true, 0), sms(1, 100, false, 1)]));
        assert!(changed.messages);

        state.apply(sms_batch(vec![sms(2, 200, true, 1), sms(3, 300, true, 0)]));
        let ids: Vec<_> = state.messages[PHONE][&THREAD]
            .iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, [1, 2, 3]);
        assert_eq!(
            state.unread(PHONE, THREAD),
            1,
            "sent and read messages do not count"
        );
        assert_eq!(state.unread_total(PHONE), 1);

        assert!(state.mark_read(PHONE, THREAD));
        assert_eq!(state.unread(PHONE, THREAD), 0);
        assert!(!state.mark_read(PHONE, THREAD), "nothing left to mark");
    }

    #[test]
    fn sms_history_loads_once_then_pages_older_messages() {
        let mut state = AppState::default();
        state.apply(sms_batch(vec![sms(900, 9_000, true, 1)]));
        assert_eq!(state.older_history(PHONE, THREAD), None);

        let first = state.open_history(PHONE, THREAD).expect("first open asks");
        assert_eq!(
            serde_json::to_value(&first).unwrap(),
            serde_json::json!({ "threadID": THREAD, "numberToRequest": SMS_PAGE }),
            "Android's wire names"
        );
        assert_eq!(state.open_history(PHONE, THREAD), None, "asks once");
        assert_eq!(history(&state), History::Loading);

        let full_page = (0..i64::from(SMS_PAGE))
            .map(|i| sms(i, 1_000 + i, true, 1))
            .collect();
        state.apply(sms_batch(full_page));
        assert_eq!(history(&state), History::Loaded { more: true });

        let older = state
            .older_history(PHONE, THREAD)
            .expect("full page has more");
        assert_eq!(older.range_start_timestamp, Some(999));
        state.apply(sms_batch((50..60).map(|i| sms(i, i, true, 1)).collect()));
        assert_eq!(history(&state), History::Loaded { more: false });
        assert_eq!(
            state.older_history(PHONE, THREAD),
            None,
            "short page has no more"
        );
        assert_eq!(state.messages[PHONE][&THREAD].len(), 61);
    }

    #[test]
    fn contacts_match_on_their_last_digits() {
        assert_eq!(phone_key("+62 812-3456-7890"), phone_key("081234567890"));
        assert_eq!(phone_key("3636"), "3636");
        assert_eq!(phone_key("Telkomsel"), "");

        let mut state = AppState::default();
        state.apply(ConnectionEvent::ContactsReceived((
            DeviceId(PHONE.into()),
            HashMap::from([("0812-3456-7890".into(), "Ana".into())]),
        )));
        assert_eq!(state.contact_name(PHONE, "+6281234567890"), Some("Ana"));
        assert_eq!(state.contact_name(PHONE, "Telkomsel"), None);
        assert_eq!(state.contact_name("other", "+6281234567890"), None);
    }
}
