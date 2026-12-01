use kdeconnect_core::PacketType;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::{
    state::{self, AppState, DeviceView},
    ui::{self, MainWindow},
};

use super::{Engine, packet, refresh, selected_id, send, with_shared};

pub(super) fn bind_messages(ui: &MainWindow, engine: &Engine) {
    // SMS history loads per thread: the newest page when a thread opens, older on request.
    for older in [false, true] {
        let weak = ui.as_weak();
        let e = engine.clone();
        let request = move |thread: i32| {
            let Some(ui) = weak.upgrade() else { return };
            let Some(device) = selected_id(&ui) else {
                return;
            };
            with_shared(|s| {
                let body = if older {
                    s.state.older_history(&device.0, i64::from(thread))
                } else {
                    s.state.open_history(&device.0, i64::from(thread))
                };
                if let Some(body) = body {
                    send(
                        &e,
                        packet(device.clone(), PacketType::SmsRequestConversation, body),
                    );
                    let changed = state::Changed {
                        messages: true,
                        ..state::Changed::default()
                    };
                    refresh(&ui, &s.state, &changed);
                }
            });
        };
        if older {
            ui.on_load_older(request);
        } else {
            ui.on_open_thread(request);
        }
    }
    let weak = ui.as_weak();
    let e = engine.clone();
    ui.on_send_message(move |number, body, _sim| {
        let Some(device) = weak.upgrade().and_then(|ui| selected_id(&ui)) else {
            return;
        };
        let (number, body) = (number.trim(), body.trim());
        if number.is_empty() || body.is_empty() {
            return;
        }
        // Same body as the engine's `build_send_packet`, without attachments. The phone echoes
        // the sent SMS back as `SmsMessages`, so it shows in the thread without a local copy.
        // ponytail: no `subID` until the phone reports its SIMs; Android uses its default SIM.
        let request = serde_json::json!({
            "sendSms": true,
            "addresses": [{ "address": number }],
            "messageBody": body,
            "version": 2,
        });
        send(&e, packet(device, PacketType::SmsRequest, request));
    });
    let weak = ui.as_weak();
    ui.on_open_attachment(move |_| {
        if let Some(ui) = weak.upgrade() {
            ui.set_preview_feedback("Opening attachments is not available yet.".into());
        }
    });
}

pub(super) fn refresh_messages(ui: &MainWindow, state: &AppState, device: Option<&DeviceView>) {
    let device_id = device.map_or("", |d| d.id.as_str());
    let list = device
        .map(|d| conversations(state, &d.id, chrono::Local::now()))
        .unwrap_or_default();
    // Keep the open thread when newer messages move it to another row.
    let previous_thread = if ui.get_conversations_device() == device_id {
        usize::try_from(ui.get_conversation_selection())
            .ok()
            .and_then(|row| ui.get_conversations().row_data(row))
            .map(|conversation| conversation.thread)
    } else {
        None
    };
    let selection = previous_thread
        .and_then(|thread| {
            list.iter()
                .position(|conversation| conversation.thread == thread)
        })
        .and_then(|row| i32::try_from(row).ok())
        .unwrap_or(0);
    ui.set_conversations_device(device_id.into());
    ui.set_conversations(ModelRc::new(VecModel::from(list)));
    ui.set_conversation_selection(selection);
    // ponytail: a phone with no SMS at all may never answer, so its list keeps loading; add a timeout if that shows up.
    ui.set_conversations_loading(
        device.is_some_and(|d| d.connected && !state.messages.contains_key(&d.id)),
    );
}

/// One row per SMS thread, newest thread first; messages oldest first with a
/// day separator wherever the local date changes.
pub fn conversations(
    state: &AppState,
    device: &str,
    now: chrono::DateTime<chrono::Local>,
) -> Vec<ui::Conversation> {
    let Some(threads) = state.messages.get(device) else {
        return Vec::new();
    };
    let today = now.date_naive();
    let mut list: Vec<_> = threads.iter().filter(|(_, m)| !m.is_empty()).collect();
    list.sort_by_key(|(_, m)| std::cmp::Reverse(m.last().map_or(0, |m| m.date)));
    list.into_iter()
        .filter_map(|(thread, messages)| {
            let last = messages.last()?;
            let number = messages
                .iter()
                .find_map(|m| m.addresses.first())
                .map(|a| a.address.clone())
                .unwrap_or_default();
            let contact = state.contact_name(device, &number);
            let mut previous_day = None;
            let rows: Vec<ui::ChatMessage> = messages
                .iter()
                .map(|m| {
                    let day = local(m.date).map(|t| t.date_naive());
                    let label = if day == previous_day {
                        String::new()
                    } else {
                        day.map(|d| day_label(d, today)).unwrap_or_default()
                    };
                    previous_day = day;
                    ui::ChatMessage {
                        body: message_text(m).into(),
                        day: label.into(),
                        sent: m.message_type != state::SMS_INBOX,
                        attachment: SharedString::default(),
                    }
                })
                .collect();
            let history = state.history.get(&(device.to_owned(), *thread));
            Some(ui::Conversation {
                thread: i32::try_from(*thread).unwrap_or(-1),
                name: contact.unwrap_or(&number).into(),
                initials: contact.map(initials).unwrap_or_default().into(),
                // Like the phone: a named sender (bank, operator) has letters in its address.
                avatar: if contact.is_some() {
                    "contact"
                } else if number.chars().any(char::is_alphabetic) {
                    "sender"
                } else {
                    "person"
                }
                .into(),
                loading: history == Some(&state::History::Loading),
                more: history == Some(&state::History::Loaded { more: true }),
                number: number.as_str().into(),
                time: local(last.date)
                    .map(|t| {
                        if t.date_naive() == today {
                            t.format("%H:%M").to_string()
                        } else {
                            day_label(t.date_naive(), today)
                        }
                    })
                    .unwrap_or_default()
                    .into(),
                preview: message_text(last).into(),
                unread: i32::try_from(state.unread(device, *thread)).unwrap_or(i32::MAX),
                messages: ModelRc::new(VecModel::from(rows)),
            })
        })
        .collect()
}

fn local(ms: i64) -> Option<chrono::DateTime<chrono::Local>> {
    chrono::DateTime::from_timestamp_millis(ms).map(|t| t.with_timezone(&chrono::Local))
}

/// "Today", "Yesterday", "Mon 12 Nov" this year, else "12 Nov 2025".
fn day_label(day: chrono::NaiveDate, today: chrono::NaiveDate) -> String {
    use chrono::Datelike;
    match (today - day).num_days() {
        0 => "Today".into(),
        1 => "Yesterday".into(),
        _ if day.year() == today.year() => day.format("%a %-d %b").to_string(),
        _ => day.format("%-d %b %Y").to_string(),
    }
}

fn message_text(m: &kdeconnect_core::plugins::sms::SmsMessage) -> String {
    if m.body.is_empty() && !m.attachments.is_empty() {
        "Attachment".into()
    } else {
        m.body.clone()
    }
}

fn initials(name: &str) -> String {
    name.split_whitespace()
        .filter_map(|w| w.chars().next())
        .take(2)
        .flat_map(char::to_uppercase)
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn sms_threads_become_conversations_newest_first_with_days() {
        use chrono::TimeZone;
        use kdeconnect_core::plugins::sms::{SmsAddress, SmsMessage};
        use slint::Model;
        let at = |d, h| {
            chrono::Local
                .with_ymd_and_hms(2026, 11, d, h, 5, 0)
                .unwrap()
                .timestamp_millis()
        };
        let sms = |id, thread, date, number: &str, kind, body: &str| SmsMessage {
            id,
            addresses: vec![SmsAddress {
                address: number.into(),
            }],
            attachments: vec![],
            body: body.into(),
            date,
            message_type: kind,
            read: 0,
            thread_id: thread,
            sub_id: None,
            event: None,
        };
        let mut state = crate::state::AppState::default();
        let threads = state.messages.entry("p".into()).or_default();
        threads.insert(1, vec![sms(1, 1, at(1, 9), "0812 3456 7890", 1, "old")]);
        threads.insert(
            2,
            vec![
                sms(2, 2, at(29, 8), "+1 555", 1, "hi"),
                sms(3, 2, at(30, 10), "+1 555", 2, "yo"),
                sms(4, 2, at(30, 11), "+1 555", 1, ""),
            ],
        );
        state.contacts.entry("p".into()).or_default().insert(
            crate::state::phone_key("+62 812 3456 7890"),
            "Ana Bell".into(),
        );
        let now = chrono::Local
            .with_ymd_and_hms(2026, 11, 30, 12, 0, 0)
            .unwrap();
        let list = super::conversations(&state, "p", now);
        assert_eq!(list.len(), 2);
        assert_eq!(
            list[0].name, "+1 555",
            "newest thread first, number without contact"
        );
        assert_eq!(list[0].time, "11:05");
        assert_eq!(list[0].unread, 2);
        assert_eq!(list[0].avatar, "person", "a number without a contact");
        assert_eq!(list[1].avatar, "contact");
        assert!(!list[0].loading && !list[0].more, "nothing requested yet");
        assert!(state.open_history("p", 2).is_some());
        let list = super::conversations(&state, "p", now);
        assert!(list[0].loading, "skeleton while the first page loads");
        let days: Vec<_> = list[0].messages.iter().map(|m| m.day.to_string()).collect();
        assert_eq!(days, ["Yesterday", "Today", ""]);
        assert!(list[0].messages.row_data(1).is_some_and(|m| m.sent));
        assert_eq!(
            (list[1].name.as_str(), list[1].initials.as_str()),
            ("Ana Bell", "AB")
        );
        assert_eq!(list[1].time, "Sun 1 Nov");
        assert!(super::conversations(&state, "other", now).is_empty());
    }
}
