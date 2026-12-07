use std::collections::HashMap;

use kdeconnect_core::{device::DeviceId, plugins::sms::SmsMessages};

use super::AppState;

/// Messages per history request (`numberToRequest`).
pub const SMS_PAGE: u32 = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum History {
    Loading(HistoryRequest),
    Failed(HistoryRequest),
    /// `more`: the last page was full, so older messages may exist.
    Loaded {
        more: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryRequest {
    pub before: Option<i64>,
    id: u64,
}

#[derive(Clone, Copy)]
pub enum HistoryAction {
    Open,
    Older,
    Retry,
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
            .get(&(DeviceId(device.to_owned()), thread))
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

    pub fn request_history(
        &mut self,
        device: &str,
        thread: i64,
        action: HistoryAction,
    ) -> Option<HistoryRequest> {
        let key = (DeviceId(device.to_owned()), thread);
        let messages = self.messages.get(device)?.get(&thread)?;
        let older = match (action, self.history.get(&key)) {
            (HistoryAction::Open, None) => false,
            (HistoryAction::Older, Some(History::Loaded { more: true })) => true,
            (HistoryAction::Retry, Some(History::Failed(request))) => request.before.is_some(),
            _ => return None,
        };
        // Android includes messages dated exactly at the cursor.
        let before = if older {
            Some(messages.first()?.date.checked_sub(1)?)
        } else {
            None
        };
        self.history_request_id += 1;
        let request = HistoryRequest {
            before,
            id: self.history_request_id,
        };
        self.history.insert(key, History::Loading(request));
        Some(request)
    }

    pub fn fail_history(&mut self, device: &str, thread: i64, request: HistoryRequest) -> bool {
        let Some(history) = self.history.get_mut(&(DeviceId(device.to_owned()), thread)) else {
            return false;
        };
        if *history != History::Loading(request) {
            return false;
        }
        *history = History::Failed(request);
        true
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
            self.seen
                .insert((DeviceId(device.to_owned()), thread), newest);
        }
        unread > 0
    }

    pub(super) fn merge_messages(&mut self, id: DeviceId, sms: SmsMessages) {
        let threads = self.messages.entry(id.clone()).or_default();
        let mut touched = HashMap::new();
        for message in sms.messages {
            let thread = threads.entry(message.thread_id).or_default();
            let dates = touched.entry(message.thread_id).or_insert_with(Vec::new);
            dates.push(message.date);
            // SMS and MMS ids come from separate tables, so the date is part of the key.
            match thread
                .iter_mut()
                .find(|m| m.id == message.id && m.date == message.date)
            {
                Some(old) => *old = message,
                None => thread.push(message),
            }
        }
        for (thread, dates) in touched {
            if let Some(list) = threads.get_mut(&thread) {
                list.sort_by_key(|m| m.date);
            }
            // The protocol has no request ID. For older pages, ignore messages past the cursor.
            if let Some(h) = self.history.get_mut(&(id.clone(), thread))
                && let History::Loading(request) | History::Failed(request) = *h
            {
                let count = dates
                    .iter()
                    .filter(|&&date| request.before.is_none_or(|before| date <= before))
                    .count();
                if count != 0 {
                    *h = History::Loaded {
                        more: count >= SMS_PAGE as usize,
                    };
                }
            }
        }
    }

    pub(super) fn merge_contacts(&mut self, id: DeviceId, contacts: HashMap<String, String>) {
        let book = self.contacts.entry(id).or_default();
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
        state.history[&(DeviceId(PHONE.into()), THREAD)]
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
        assert_eq!(
            state.request_history(PHONE, THREAD, HistoryAction::Older),
            None
        );

        let first = state
            .request_history(PHONE, THREAD, HistoryAction::Open)
            .unwrap();
        assert_eq!(first.before, None);
        assert_eq!(
            state.request_history(PHONE, THREAD, HistoryAction::Open),
            None
        );
        assert!(state.fail_history(PHONE, THREAD, first));
        assert_eq!(history(&state), History::Failed(first));
        assert_eq!(
            state.request_history(PHONE, THREAD, HistoryAction::Open),
            None
        );
        let retry = state
            .request_history(PHONE, THREAD, HistoryAction::Retry)
            .unwrap();
        assert_eq!(retry.before, None);
        assert!(!state.fail_history(PHONE, THREAD, first));
        assert_eq!(history(&state), History::Loading(retry));

        let full_page = (0..i64::from(SMS_PAGE))
            .map(|i| sms(i, 1_000 + i, true, 1))
            .collect();
        state.apply(sms_batch(full_page));
        assert_eq!(history(&state), History::Loaded { more: true });

        let older = state
            .request_history(PHONE, THREAD, HistoryAction::Older)
            .unwrap();
        assert_eq!(older.before, Some(999));
        assert!(state.fail_history(PHONE, THREAD, older));
        assert_eq!(history(&state), History::Failed(older));
        let retry = state
            .request_history(PHONE, THREAD, HistoryAction::Retry)
            .unwrap();
        assert_eq!(retry.before, older.before);
        state.apply(sms_batch(vec![sms(901, 10_000, true, 1)]));
        assert_eq!(history(&state), History::Loading(retry));
        state.apply(sms_batch((50..60).map(|i| sms(i, i, true, 1)).collect()));
        assert_eq!(history(&state), History::Loaded { more: false });
        assert_eq!(
            state.request_history(PHONE, THREAD, HistoryAction::Older),
            None,
            "short page has no more"
        );
        assert_eq!(state.messages[PHONE][&THREAD].len(), 62);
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
