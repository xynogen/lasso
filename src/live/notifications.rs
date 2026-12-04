use kdeconnect_core::{
    event::{AppEvent, ConnectionEvent},
    plugins::notification::Notification,
};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::{
    state,
    ui::{self, MainWindow},
};

use super::{Engine, selected_id, send, update, with_shared};

fn phone_popup(notice: &Notification) -> Option<&str> {
    if notice.is_cancel == Some(true) || notice.silent == Some(true) {
        return None;
    }
    notice.title.as_deref()
}

pub(super) fn desktop_popup(event: &ConnectionEvent, engine: &Engine) {
    match event {
        ConnectionEvent::Notification((_, notice)) => {
            let Some(title) = phone_popup(notice) else {
                return;
            };
            let title = title.to_owned();
            let app = notice.app_name.clone().unwrap_or_default();
            let body = notice.text.clone().unwrap_or_default();
            let image = notice.icon_path.clone();
            tokio::task::spawn_blocking(move || {
                if let Err(error) = show_phone_popup(&app, &title, &body, image.as_deref()) {
                    tracing::warn!(%error, "could not show phone notification");
                }
            });
        }
        ConnectionEvent::PingReceived(device, ping) => {
            let engine = engine.clone();
            let device = device.clone();
            let message = ping.message.clone().unwrap_or_else(|| "Ping!".into());
            tokio::task::spawn_blocking(move || {
                let mut notice = toast();
                notice.summary("KDE Connect").body(&message);
                #[cfg(target_os = "linux")]
                notice
                    .action("clicked", "Click to reply")
                    .hint(notify_rust::Hint::Resident(true));
                match notice.show() {
                    #[cfg(target_os = "linux")]
                    Ok(handle) => handle.wait_for_action(|action| {
                        if action == "clicked" {
                            send(&engine, AppEvent::Ping((device, "Pong!".into())));
                        }
                    }),
                    #[cfg(not(target_os = "linux"))]
                    Ok(_) => {
                        let _ = (engine, device);
                    }
                    Err(error) => tracing::warn!(%error, "could not show phone ping"),
                }
            });
        }
        ConnectionEvent::TelephonyReceived(_, device, call) if call.is_cancel != Some(true) => {
            let caller = call
                .contact_name
                .as_deref()
                .or(call.phone_number.as_deref())
                .unwrap_or(device);
            let title = match call.event.as_deref() {
                Some("ringing") => format!("Incoming call from {caller}"),
                Some("talking") => format!("Call in progress with {caller}"),
                Some("missedCall") => format!("Missed call from {caller}"),
                _ => return,
            };
            let body = format!("Device: {device}");
            let thumbnail = call.phone_thumbnail.clone();
            tokio::task::spawn_blocking(move || {
                let mut notice = toast();
                notice
                    .appname("KDE Connect")
                    .summary(&title)
                    .body(&body)
                    .timeout(notify_rust::Timeout::Milliseconds(10_000))
                    .icon("call-start-symbolic");
                let thumbnail = thumbnail
                    .as_deref()
                    .and_then(kdeconnect_core::contacts::decode_photo)
                    .and_then(|bytes| {
                        use std::io::Write;
                        let mut file = tempfile::Builder::new().suffix(".jpg").tempfile().ok()?;
                        file.write_all(&bytes).ok()?;
                        Some(file)
                    });
                if let Some(file) = &thumbnail {
                    notice.image_path(&file.path().to_string_lossy());
                }
                if let Err(error) = notice.show() {
                    tracing::warn!(%error, "could not show phone call");
                }
            });
        }
        _ => {}
    }
}

fn toast() -> notify_rust::Notification {
    #[allow(unused_mut)]
    let mut notice = notify_rust::Notification::new();
    #[cfg(target_os = "linux")]
    notice.hint(notify_rust::Hint::CustomInt(
        crate::platform::LASSO_TOAST_HINT.into(),
        1,
    ));
    #[cfg(windows)]
    notice.app_id(windows_app_id());
    notice
}

#[cfg(not(windows))]
fn show_phone_popup(app: &str, title: &str, body: &str, image: Option<&str>) -> anyhow::Result<()> {
    let mut notice = toast();
    notice.appname(app).summary(title).body(body);
    if let Some(path) = image {
        notice.image_path(path);
    }
    notice.show()?;
    Ok(())
}

#[cfg(windows)]
fn show_phone_popup(app: &str, title: &str, body: &str, image: Option<&str>) -> anyhow::Result<()> {
    use tauri_winrt_notification::{IconCrop, Toast};
    let mut notice = Toast::new(windows_app_id())
        .title(title)
        .text1(body)
        .text2(app);
    if let Some(path) = image {
        notice = notice.icon(std::path::Path::new(path), IconCrop::Circular, app);
    }
    notice.show().map_err(|error| anyhow::anyhow!("{error:?}"))
}

#[cfg(windows)]
fn windows_app_id() -> &'static str {
    use std::os::windows::process::CommandExt as _;
    const APP_ID: &str = "Lasso";
    static REGISTERED: std::sync::Once = std::sync::Once::new();
    REGISTERED.call_once(|| {
        let key = format!(r"HKCU\Software\Classes\AppUserModelId\{APP_ID}");
        let status = std::process::Command::new("reg")
            .args(["add", &key, "/v", "DisplayName", "/d", APP_ID, "/f"])
            .creation_flags(0x0800_0000)
            .output();
        if !status.is_ok_and(|output| output.status.success()) {
            tracing::warn!("cannot register the notification app ID");
        }
    });
    APP_ID
}

pub(super) fn bind_notifications(ui: &MainWindow, engine: &Engine) {
    let weak = ui.as_weak();
    let e = engine.clone();
    ui.on_dismiss_notice(move |id| {
        let Some(ui) = weak.upgrade() else { return };
        let device = selected_id(&ui);
        let matches =
            |n: &Notification| n.is_clearable == Some(true) && n.id.as_deref() == Some(id.as_str());
        let phone_removed = update(Some(&ui), |state| {
            let pc = &mut state.pc_notifications;
            let count = pc.len();
            pc.retain(|n| !matches(n));
            let removed = if pc.len() == count
                && let Some(list) = device
                    .as_ref()
                    .and_then(|d| state.notifications.get_mut(&d.0))
            {
                let count = list.len();
                list.retain(|n| !matches(n));
                list.len() != count
            } else {
                false
            };
            let changed = state::Changed {
                notifications: true,
                ..Default::default()
            };
            (changed, removed)
        });
        if phone_removed == Some(true)
            && let Some(device) = device
        {
            send(&e, AppEvent::DismissNotification(device, id.to_string()));
        }
    });
    let weak = ui.as_weak();
    let e = engine.clone();
    ui.on_dismiss_group(move |app| {
        let Some(ui) = weak.upgrade() else { return };
        let device = selected_id(&ui);
        let clears = |n: &Notification| {
            n.is_clearable == Some(true)
                && n.app_name.as_deref().unwrap_or_default() == app.as_str()
        };
        // From state, not the model: a collapsed group still clears every row.
        // Removed now, like a single dismiss, so the animated card does not flash back.
        let ids = update(Some(&ui), |state| {
            state.pc_notifications.retain(|n| !clears(n));
            let ids = if let Some(list) = device
                .as_ref()
                .and_then(|d| state.notifications.get_mut(&d.0))
            {
                let ids: Vec<_> = list
                    .iter()
                    .filter(|n| clears(n))
                    .filter_map(|n| n.id.clone())
                    .collect();
                list.retain(|n| !clears(n));
                ids
            } else {
                Vec::new()
            };
            let changed = state::Changed {
                notifications: true,
                ..state::Changed::default()
            };
            (changed, ids)
        });
        let (Some(device), Some(ids)) = (device, ids) else {
            return;
        };
        for id in ids {
            send(&e, AppEvent::DismissNotification(device.clone(), id));
        }
    });
    let weak = ui.as_weak();
    let e = engine.clone();
    ui.on_reply_to_notice(move |reply_id, message| {
        let Some(device) = weak.upgrade().and_then(|ui| selected_id(&ui)) else {
            return;
        };
        send(
            &e,
            AppEvent::ReplyToNotification {
                device,
                reply_id: reply_id.to_string(),
                message: message.to_string(),
            },
        );
    });
    let weak = ui.as_weak();
    let e = engine.clone();
    ui.on_notice_action(move |id, action| {
        if let Some(transfer_id) = id.strip_prefix(state::DOWNLOAD_NOTICE) {
            let Some(ui) = weak.upgrade() else { return };
            let device = with_shared(|s| {
                if !s
                    .state
                    .pc_notifications
                    .iter()
                    .any(|n| n.id.as_deref() == Some(id.as_str()))
                {
                    return None;
                }
                s.state
                    .transfers
                    .iter()
                    .find(|t| t.transfer_id == transfer_id)
                    .map(|t| t.device_id.clone())
            })
            .flatten();
            let row = device
                .and_then(|device| {
                    if action.as_str() != "Open Files" {
                        return None;
                    }
                    if device.is_empty() {
                        return Some(usize::try_from(ui.get_selected_device()).unwrap_or(0));
                    }
                    ui.get_devices()
                        .iter()
                        .position(|d| d.id.as_str() == device)
                })
                .and_then(|row| i32::try_from(row).ok());
            if let Some(row) = row {
                ui.invoke_open_transfer_history(row);
                ui.invoke_dismiss_notice(id);
            } else {
                ui.set_preview_feedback("This transfer is no longer in the recent history.".into());
            }
            return;
        }
        if state::is_whatsapp_web_notice(Some(id.as_str())) {
            // Opening the chat handles the notice, so it leaves Home like on a phone.
            if let Some(ui) = weak.upgrade() {
                ui.invoke_open_whatsapp();
                ui.invoke_dismiss_notice(id);
            }
            return;
        }
        let Some(ui) = weak.upgrade() else { return };
        let Some(device) = selected_id(&ui) else {
            return;
        };
        if is_sms_notice(id.as_str()) {
            let current = with_shared(|s| {
                s.state.notifications.get(&device.0).is_some_and(|notices| {
                    notices.iter().any(|n| n.id.as_deref() == Some(id.as_str()))
                })
            }) == Some(true);
            if action == "Open Messages" && current {
                ui.set_selected_section(1);
            }
            return;
        }
        send(
            &e,
            AppEvent::ActivateNotification {
                device,
                id: id.to_string(),
                action: action.to_string(),
            },
        );
    });
}

pub(super) fn refresh_notifications(ui: &MainWindow, list: &[Notification]) {
    // Keep groups the user opened open across updates.
    let current = ui.get_notices();
    let open: Vec<SharedString> = (0..current.row_count())
        .filter_map(|i| current.row_data(i))
        .filter(|g| g.expanded)
        .map(|g| g.app)
        .collect();
    let groups = notice_groups(list, &open);
    // In place: a fresh model would rebuild every card and replay its animations.
    if let Err(groups) = sync_rows(&current, groups, |g| g.app.clone()) {
        ui.set_notices(ModelRc::new(VecModel::from(groups)));
    }
}

/// Update a `VecModel` in place so rows that stay keep their UI state and animations:
/// rows whose key left are removed, new keys inserted, the rest overwritten.
/// `Err` gives the rows back when the model is not a `VecModel` yet.
fn sync_rows<T: Clone + 'static, K: PartialEq>(
    model: &ModelRc<T>,
    rows: Vec<T>,
    key: impl Fn(&T) -> K,
) -> Result<(), Vec<T>> {
    let Some(vec) = model.as_any().downcast_ref::<VecModel<T>>() else {
        return Err(rows);
    };
    let keys: Vec<K> = rows.iter().map(&key).collect();
    for i in (0..vec.row_count()).rev() {
        if vec.row_data(i).is_some_and(|r| !keys.contains(&key(&r))) {
            vec.remove(i);
        }
    }
    for (i, row) in rows.into_iter().enumerate() {
        if vec.row_data(i).is_some_and(|r| key(&r) == keys[i]) {
            vec.set_row_data(i, row);
        } else {
            vec.insert(i, row);
        }
    }
    while vec.row_count() > keys.len() {
        vec.remove(vec.row_count() - 1);
    }
    Ok(())
}

/// Group by app like Android: groups in order of their newest notification.
fn notice_groups(
    list: &[kdeconnect_core::plugins::notification::Notification],
    open: &[SharedString],
) -> Vec<ui::NoticeGroup> {
    let mut groups: Vec<(String, Vec<ui::PhoneNotice>)> = Vec::new();
    for n in list {
        let app = n.app_name.clone().unwrap_or_default();
        match groups.iter_mut().find(|(a, _)| *a == app) {
            Some((_, rows)) => rows.push(notice_row(n)),
            None => groups.push((app, vec![notice_row(n)])),
        }
    }
    groups
        .into_iter()
        .map(|(app, rows)| {
            let app: SharedString = app.into();
            ui::NoticeGroup {
                clearable: rows.iter().any(|r| r.clearable),
                keeps: rows.iter().any(|r| !r.clearable),
                time: rows.first().map(|r| r.time.clone()).unwrap_or_default(),
                artwork: rows
                    .iter()
                    .find(|row| row.artwork.size().width > 0)
                    .map(|row| row.artwork.clone())
                    .unwrap_or_default(),
                expanded: open.contains(&app),
                app,
                notices: ModelRc::new(VecModel::from(rows)),
            }
        })
        .collect()
}

fn is_sms_notice(id: &str) -> bool {
    matches!(
        id.split('|').nth(1),
        Some(
            "com.google.android.apps.messaging"
                | "com.samsung.android.messaging"
                | "com.android.messaging"
                | "com.android.mms"
        )
    )
}

fn notice_row(n: &kdeconnect_core::plugins::notification::Notification) -> ui::PhoneNotice {
    let app = n.app_name.clone().unwrap_or_default();
    let title = match (n.title.as_deref(), n.conversation.as_deref()) {
        // WhatsApp can use the latest sender as the title, even for our own reply.
        (Some(title), Some(messages)) if is_own_sender(title) && !messages.is_empty() => n
            .group_name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .or_else(|| {
                messages.iter().rev().find_map(|m| {
                    let sender = m.sender.trim();
                    (!sender.is_empty() && !is_own_sender(sender)).then_some(sender)
                })
            })
            .unwrap_or(&app),
        (title, _) => title.unwrap_or(&app),
    };
    let web = state::is_whatsapp_web_notice(n.id.as_deref());
    ui::PhoneNotice {
        id: n.id.clone().unwrap_or_default().into(),
        title: title.into(),
        app: app.as_str().into(),
        body: notice_body(n).into(),
        lines: ModelRc::new(VecModel::from(notice_lines(n))),
        time: state::relative_time(
            n.time.as_deref().and_then(|t| t.parse().ok()),
            state::now_ms(),
        )
        .into(),
        reply_id: n.request_reply_id.clone().unwrap_or_default().into(),
        clearable: n.is_clearable.unwrap_or(false),
        can_open_whatsapp: app == "WhatsApp" && !web,
        // SMS notifications navigate locally instead of forwarding actions like Delete.
        action: if web {
            "Open".into()
        } else if n.id.as_deref().is_some_and(is_sms_notice) {
            "Open Messages".into()
        } else {
            n.actions
                .as_ref()
                .and_then(|a| a.first())
                .cloned()
                .unwrap_or_default()
                .into()
        },
        // A missing or broken file leaves it empty; the card then shows no picture.
        artwork: n
            .icon_path
            .as_deref()
            .and_then(|p| slint::Image::load_from_path(std::path::Path::new(p)).ok())
            .unwrap_or_default(),
    }
}

/// Chat apps send every message: one line each, like Android. In a group each line
/// names its sender; in a DM the title already does.
fn notice_body(n: &kdeconnect_core::plugins::notification::Notification) -> String {
    match n.conversation.as_deref() {
        Some(messages) if !messages.is_empty() => messages
            .iter()
            .map(|m| match &n.group_name {
                Some(_) => format!("{}: {}", m.sender, chat_text(&m.content)),
                None => chat_text(&m.content).to_owned(),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => n.text.clone().unwrap_or_default(),
    }
}

/// The phone sends a picture message as text only, so its content arrives blank.
fn is_picture(content: &str) -> bool {
    content.chars().all(|c| {
        c.is_whitespace()
            || c.is_control()
            || matches!(
                c,
                '\u{200B}'..='\u{200F}' | '\u{2060}' | '\u{FEFF}' | '\u{FFFC}'
            )
    })
}

/// Text for a chat message where no icon can be drawn (the plain notification body).
fn chat_text(content: &str) -> &str {
    if is_picture(content) {
        "Image"
    } else {
        content
    }
}

// ponytail: direction relies on sender labels until the phone supplies a self flag.
fn is_own_sender(sender: &str) -> bool {
    ["You", "Anda", "Me"]
        .iter()
        .any(|label| sender.trim().eq_ignore_ascii_case(label))
}

/// Chat messages as bubbles: the phone owner's replies on the right.
fn notice_lines(n: &kdeconnect_core::plugins::notification::Notification) -> Vec<ui::ChatLine> {
    let Some(messages) = n.conversation.as_deref() else {
        return Vec::new();
    };
    messages
        .iter()
        .map(|m| {
            let mine = is_own_sender(&m.sender);
            ui::ChatLine {
                sender: if n.group_name.is_some() && !mine {
                    m.sender.as_str().into()
                } else {
                    SharedString::new()
                },
                // A picture message shows an icon instead of text.
                image: is_picture(&m.content),
                text: m.content.trim().into(),
                mine,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_titled_non_silent_posts_get_desktop_popups() {
        let mut notice = super::Notification::default();
        assert_eq!(super::phone_popup(&notice), None);
        notice.title = Some("Message".into());
        assert_eq!(super::phone_popup(&notice), Some("Message"));
        notice.silent = Some(true);
        assert_eq!(super::phone_popup(&notice), None);
        notice.silent = Some(false);
        notice.is_cancel = Some(true);
        assert_eq!(super::phone_popup(&notice), None);
    }

    #[test]
    fn sync_rows_keeps_matching_rows() {
        use slint::{Model, ModelRc, VecModel};
        let model = ModelRc::new(VecModel::from(vec![(1, "a"), (2, "b"), (3, "c")]));
        super::sync_rows(&model, vec![(4, "d"), (1, "A"), (3, "C")], |r| r.0).unwrap();
        assert_eq!(
            model.iter().collect::<Vec<_>>(),
            [(4, "d"), (1, "A"), (3, "C")]
        );
        super::sync_rows(&model, vec![], |r| r.0).unwrap();
        assert_eq!(model.row_count(), 0);
        let plain: ModelRc<(i32, &str)> = ModelRc::default();
        assert!(super::sync_rows(&plain, vec![(1, "a")], |r| r.0).is_err());
    }

    #[test]
    fn sms_notices_offer_local_open_and_keep_reply() {
        let sms = super::Notification {
            id: Some("0|com.google.android.apps.messaging|1|null|10".into()),
            app_name: Some("Messages".into()),
            actions: Some(vec!["Delete".into()]),
            request_reply_id: Some("reply-token".into()),
            ..Default::default()
        };
        let row = super::notice_row(&sms);
        assert_eq!(row.action, "Open Messages");
        assert_eq!(row.reply_id, "reply-token");

        let other = super::Notification {
            id: Some("0|com.example.other|1|null|10".into()),
            ..sms
        };
        assert_eq!(super::notice_row(&other).action, "Delete");
    }

    #[test]
    fn whatsapp_web_notices_open_the_whatsapp_tab() {
        use kdeconnect_core::plugins::notification::Notification;
        let web = Notification {
            id: Some(format!("{}42-1", crate::state::WHATSAPP_WEB_NOTICE)),
            app_name: Some("WhatsApp".into()),
            title: Some("Alex".into()),
            text: Some("hi".into()),
            actions: Some(vec!["Mark as read".into()]),
            ..Default::default()
        };
        let row = super::notice_row(&web);
        assert_eq!((row.title.as_str(), row.body.as_str()), ("Alex", "hi"));
        assert_eq!(row.action, "Open");
        assert!(!row.can_open_whatsapp);
        let android = Notification {
            id: Some("0|com.whatsapp|1".into()),
            ..web
        };
        let row = super::notice_row(&android);
        assert_eq!(row.action, "Mark as read");
        assert!(row.can_open_whatsapp);
    }

    #[test]
    fn chat_replies_go_right() {
        use kdeconnect_core::plugins::notification::{ConversationMessage, Notification};
        let msg = |sender: &str, content: &str| ConversationMessage {
            sender: sender.into(),
            content: content.into(),
        };
        let sides = |n: &Notification| {
            super::notice_lines(n)
                .iter()
                .map(|l| (l.mine, l.sender.to_string()))
                .collect::<Vec<_>>()
        };
        let dm = Notification {
            title: Some("Sam".into()),
            conversation: Some(vec![msg("Sam", "hi"), msg("Me", "yo"), msg("Sam", "ok")]),
            ..Default::default()
        };
        assert_eq!(
            sides(&dm),
            [
                (false, String::new()),
                (true, String::new()),
                (false, String::new())
            ]
        );
        let own_title = Notification {
            title: Some("You".into()),
            conversation: Some(vec![
                msg("Sam", "hi"),
                msg("Sam", "sticker"),
                msg("You", "ok"),
            ]),
            ..Default::default()
        };
        assert_eq!(super::notice_row(&own_title).title.as_str(), "Sam");
        assert_eq!(
            sides(&own_title).iter().map(|l| l.0).collect::<Vec<_>>(),
            [false, false, true]
        );
        let group = Notification {
            title: Some("Team".into()),
            group_name: Some("Team".into()),
            conversation: Some(vec![msg("Ana", "hi"), msg("You", "yo")]),
            ..Default::default()
        };
        assert_eq!(
            sides(&group),
            [(false, "Ana".into()), (true, String::new())]
        );
        let group_reply = Notification {
            title: Some("Anda".into()),
            ..group
        };
        assert_eq!(super::notice_row(&group_reply).title.as_str(), "Team");
        let own_only = Notification {
            app_name: Some("WhatsApp".into()),
            title: Some("You".into()),
            conversation: Some(vec![msg("You", "hi")]),
            ..Default::default()
        };
        assert_eq!(super::notice_row(&own_only).title.as_str(), "WhatsApp");
        assert!(super::notice_lines(&Notification::default()).is_empty());
        let picture = Notification {
            conversation: Some(vec![
                msg("Sam", ""),
                msg("Sam", " \u{FFFC}"),
                msg("Sam", "hi"),
            ]),
            ..Default::default()
        };
        let shown: Vec<_> = super::notice_lines(&picture)
            .iter()
            .map(|l| (l.image, l.text.to_string()))
            .collect();
        assert_eq!(
            shown,
            [
                (true, String::new()),
                (true, "\u{FFFC}".into()),
                (false, "hi".into())
            ]
        );
        assert_eq!(super::notice_body(&picture), "Image\nImage\nhi");
    }
}
