use std::time::Duration;

use kdeconnect_core::{device::DeviceId, event::AppEvent};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::{
    state::{self, AppState, DeviceView},
    ui::{self, MainWindow},
};

use super::{Engine, selected_id, send, update};

const SMS_HISTORY_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) fn bind_messages(ui: &MainWindow, engine: &Engine) {
    use state::HistoryAction::{Older, Open, Retry};

    for action in [Open, Older, Retry] {
        let weak = ui.as_weak();
        let engine = engine.clone();
        let request = move |thread: SharedString| {
            let Some(ui) = weak.upgrade() else { return };
            let (Some(device), Ok(thread)) = (selected_id(&ui), thread.parse::<i64>()) else {
                return;
            };
            let Some(page) = update(Some(&ui), |state| {
                let page = state.request_history(&device.0, thread, action);
                (messages_changed(page.is_some()), page)
            })
            .flatten() else {
                return;
            };
            let fail = {
                let weak = weak.clone();
                let device = device.clone();
                move || {
                    if let Some(ui) = weak.upgrade() {
                        update(Some(&ui), |state| {
                            (
                                messages_changed(state.fail_history(&device.0, thread, page)),
                                (),
                            )
                        });
                    }
                }
            };
            let (queued, result) = tokio::sync::oneshot::channel();
            if engine
                .send(AppEvent::RequestSmsHistory {
                    device,
                    thread,
                    before: page.before,
                    count: state::SMS_PAGE,
                    queued,
                })
                .is_err()
            {
                fail();
                return;
            }
            slint::Timer::single_shot(SMS_HISTORY_TIMEOUT, fail.clone());
            if let Err(error) = slint::spawn_local({
                let fail = fail.clone();
                async move {
                    match result.await {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => {
                            tracing::debug!(%error, "SMS history request not queued");
                            fail();
                        }
                        Err(_) => fail(),
                    }
                }
            }) {
                tracing::warn!(%error, "could not observe SMS history request result");
                fail();
            }
        };
        match action {
            Open => ui.on_open_thread(request),
            Older => ui.on_load_older(request),
            Retry => ui.on_retry_history(request),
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
        // The phone echoes the sent SMS back as `SmsMessages`, so it shows in the thread
        // without a local copy.
        send(
            &e,
            AppEvent::SendSms {
                device,
                number: number.to_owned(),
                message: body.to_owned(),
            },
        );
    });
    let weak = ui.as_weak();
    ui.on_open_attachment(move |_| {
        if let Some(ui) = weak.upgrade() {
            ui.set_preview_feedback("Opening attachments is not available yet.".into());
        }
    });
}

fn messages_changed(messages: bool) -> state::Changed {
    state::Changed {
        messages,
        ..Default::default()
    }
}

pub(super) fn refresh_messages(
    ui: &MainWindow,
    state: &AppState,
    device: Option<(&DeviceId, &DeviceView)>,
) {
    let device_id = device.map_or("", |(id, _)| id.0.as_str());
    let list = device
        .map(|(id, _)| conversations(state, &id.0, chrono::Local::now()))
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
    let request = device
        .filter(|(_, d)| d.connected)
        .and_then(|(id, _)| state.sms_requests.get(id));
    let (loading, error) = conversation_status(request, std::time::Instant::now());
    ui.set_conversations_loading(loading);
    ui.set_conversations_error(error.into());
}

fn conversation_status(
    request: Option<&Result<std::time::Instant, String>>,
    now: std::time::Instant,
) -> (bool, &str) {
    match request {
        Some(Ok(deadline)) if now < *deadline => (true, ""),
        Some(Ok(_)) => (false, "The phone did not send a conversation list."),
        Some(Err(_)) => (false, "Could not request conversations from this phone."),
        None => (false, ""),
    }
}

#[test]
fn an_unanswered_conversation_request_stops_loading_without_claiming_the_list_is_empty() {
    let now = std::time::Instant::now();
    let request = Ok(now + Duration::from_secs(1));
    assert_eq!(conversation_status(Some(&request), now), (true, ""));
    let (loading, error) = conversation_status(Some(&request), now + Duration::from_secs(1));
    assert!(!loading && !error.is_empty());
    assert_eq!(conversation_status(None, now), (false, ""));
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
            let history = state.history.get(&(
                kdeconnect_core::device::DeviceId(device.to_owned()),
                *thread,
            ));
            Some(ui::Conversation {
                thread: thread.to_string().into(),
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
                history: match history {
                    None => ui::ConversationHistory::Idle,
                    Some(state::History::Loading(page)) if page.before.is_some() => {
                        ui::ConversationHistory::LoadingOlder
                    }
                    Some(state::History::Loading(_)) => ui::ConversationHistory::Loading,
                    Some(state::History::Failed(_)) => ui::ConversationHistory::Failed,
                    Some(state::History::Loaded { more: true }) => ui::ConversationHistory::More,
                    Some(state::History::Loaded { more: false }) => {
                        ui::ConversationHistory::Complete
                    }
                },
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
        use crate::{state, ui};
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
        let threads = state
            .messages
            .entry(kdeconnect_core::device::DeviceId("p".into()))
            .or_default();
        threads.insert(1, vec![sms(1, 1, at(1, 9), "0812 3456 7890", 1, "old")]);
        threads.insert(
            2,
            vec![
                sms(2, 2, at(29, 8), "+1 555", 1, "hi"),
                sms(3, 2, at(30, 10), "+1 555", 2, "yo"),
                sms(4, 2, at(30, 11), "+1 555", 1, ""),
            ],
        );
        state
            .contacts
            .entry(kdeconnect_core::device::DeviceId("p".into()))
            .or_default()
            .insert(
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
        assert_eq!(list[0].history, ui::ConversationHistory::Idle);
        let page = state
            .request_history("p", 2, state::HistoryAction::Open)
            .unwrap();
        let list = super::conversations(&state, "p", now);
        assert_eq!(list[0].history, ui::ConversationHistory::Loading);
        assert!(state.fail_history("p", 2, page));
        let list = super::conversations(&state, "p", now);
        assert_eq!(list[0].history, ui::ConversationHistory::Failed);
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
