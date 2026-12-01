//! Connects the Slint window to the KDE Connect engine.
//!
//! The engine runs on a tokio runtime in a background thread. Its events are
//! applied to `AppState` on the UI thread, which then refreshes the models.
//! UI callbacks become `AppEvent`s sent to the engine.

use std::{
    cell::RefCell,
    sync::{Arc, mpsc as std_mpsc},
};

use kdeconnect_core::{
    KdeConnectCore, PacketType, ProtocolPacket,
    device::DeviceId,
    event::{AppEvent, ConnectionEvent},
    plugins::mpris::{MprisAction, MprisLoopStatus, MprisRequest},
    trust,
};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use tokio::sync::mpsc::UnboundedSender;

use crate::{
    state::{self, AppState},
    ui::{self, CommandPreview, DeviceAction, MainWindow, Nearby, Transfer, Tray},
};

type Engine = Arc<UnboundedSender<AppEvent>>;

/// Start the engine and bind the window and tray to it.
/// Returns once the engine is up, or the error that stopped it.
pub fn start(window: &MainWindow, tray: Option<&Tray>) -> anyhow::Result<()> {
    let (ready_tx, ready_rx) = std_mpsc::channel::<anyhow::Result<Engine>>();
    let ui_weak = window.as_weak();
    let tray_weak = tray.map(Tray::as_weak);
    let state = AppState::with_trusted(trust::list().unwrap_or_else(|e| {
        tracing::warn!("cannot read trusted devices: {e:#}");
        Vec::new()
    }));

    std::thread::Builder::new()
        .name("kdeconnect".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = ready_tx.send(Err(e.into()));
                    return;
                }
            };
            runtime.block_on(async move {
                let (mut core, mut events) = match KdeConnectCore::new().await {
                    Ok(started) => started,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let engine = core.take_events();
                let _ = engine.send(AppEvent::Broadcasting);
                let _ = ready_tx.send(Ok(engine));
                tokio::spawn(async move { core.run_event_loop().await });
                while let Some(event) = events.recv().await {
                    if let ConnectionEvent::ClipboardReceived(content) = event {
                        match tokio::task::spawn_blocking(move || {
                            if content.is_empty() {
                                return Ok(());
                            }
                            arboard::Clipboard::new().and_then(|mut c| c.set_text(content))
                        })
                        .await
                        {
                            Ok(Ok(())) => {}
                            Ok(Err(e)) => tracing::warn!("cannot write phone clipboard: {e}"),
                            Err(e) => tracing::warn!("clipboard worker failed: {e}"),
                        }
                        continue;
                    }
                    let ui = ui_weak.clone();
                    let tray = tray_weak.clone();
                    // One UI update per event, on the UI thread. Posted closures run
                    // only once the event loop starts, after `start` installed STATE.
                    let posted = slint::invoke_from_event_loop(move || {
                        with_shared(|shared| {
                            let changed = shared.state.apply(event);
                            if let Some(ui) = ui.upgrade() {
                                refresh(&ui, &shared.state, &changed);
                            }
                            if let Some(tray) = tray.as_ref().and_then(slint::Weak::upgrade) {
                                refresh_tray(&tray, &shared.state);
                            }
                        });
                    });
                    if posted.is_err() {
                        break; // UI is gone.
                    }
                }
            });
        })?;

    let engine = ready_rx
        .recv()
        .map_err(|_| anyhow::anyhow!("engine thread stopped"))??;
    STATE.with(|s| *s.borrow_mut() = Some(Shared { state }));

    window.set_live(true);
    with_shared(|shared| {
        refresh(window, &shared.state, &state::Changed::all());
        if let Some(tray) = tray {
            refresh_tray(tray, &shared.state);
        }
    });
    bind_window(window, engine.clone());
    if let Some(tray) = tray {
        bind_tray(tray, window, engine);
    }
    Ok(())
}

struct Shared {
    state: AppState,
}

thread_local! {
    /// App state, owned by the UI thread.
    static STATE: RefCell<Option<Shared>> = const { RefCell::new(None) };
    /// Art file (path, size, mtime) shown in the player, so other media updates skip the decode.
    static ART_PATH: RefCell<String> = const { RefCell::new(String::new()) };
}

fn with_shared(f: impl FnOnce(&mut Shared)) {
    STATE.with(|s| {
        if let Some(shared) = s.borrow_mut().as_mut() {
            f(shared);
        }
    });
}

/// Index into the window's device list -> device ID.
fn selected_id(ui: &MainWindow) -> Option<DeviceId> {
    let devices = ui.get_devices();
    let row = usize::try_from(ui.get_selected_device()).ok()?;
    let id = devices.row_data(row)?.id;
    (!id.is_empty()).then(|| DeviceId(id.to_string()))
}

fn send(engine: &Engine, event: AppEvent) {
    if engine.send(event).is_err() {
        tracing::error!("KDE Connect engine stopped");
    }
}

fn packet(device: DeviceId, kind: PacketType, body: serde_json::Value) -> AppEvent {
    AppEvent::SendPacket(device, ProtocolPacket::new(kind, body))
}

fn device_action(engine: &Engine, ui: &MainWindow, device: Option<DeviceId>, action: DeviceAction) {
    let Some(device) = device else { return };
    match action {
        DeviceAction::Find => send(
            engine,
            packet(
                device,
                PacketType::FindMyPhoneRequest,
                serde_json::json!({}),
            ),
        ),
        DeviceAction::Clipboard => match clipboard_text() {
            Ok(text) => send(
                engine,
                packet(
                    device,
                    PacketType::Clipboard,
                    serde_json::json!({ "content": text }),
                ),
            ),
            Err(why) => ui.set_preview_feedback(why.into()),
        },
        DeviceAction::SendFiles => {
            let engine = engine.clone();
            let ui = ui.as_weak();
            std::thread::spawn(move || match pick_files() {
                Ok(files) if files.is_empty() => {}
                Ok(files) => send(&engine, AppEvent::SendFiles((device, files))),
                Err(err) => {
                    let _ = ui.upgrade_in_event_loop(move |ui| ui.set_preview_feedback(err.into()));
                }
            });
        }
        DeviceAction::Previous | DeviceAction::Next => {
            let player = with_player(&device);
            let action = if action == DeviceAction::Next {
                MprisAction::Next
            } else {
                MprisAction::Previous
            };
            if let Some(player) = player {
                send(engine, AppEvent::MprisAction((device, player, action)));
            }
        }
        DeviceAction::BrowseStorage => send(
            engine,
            packet(
                device,
                PacketType::SftpRequest,
                serde_json::json!({ "startBrowsing": true }),
            ),
        ),
        DeviceAction::Unpair => send(engine, AppEvent::Unpair(device)),
    }
}

fn with_player(device: &DeviceId) -> Option<String> {
    let mut player = None;
    with_shared(|s| {
        player = s
            .state
            .media
            .get(&device.0)
            .map(|m| m.player.clone())
            .filter(|p| !p.is_empty())
    });
    player
}

fn bind_window(ui: &MainWindow, engine: Engine) {
    let weak = ui.as_weak();
    let e = engine.clone();
    ui.on_action(move |action| {
        if let Some(ui) = weak.upgrade() {
            device_action(&e, &ui, selected_id(&ui), action);
        }
    });
    let e = engine.clone();
    ui.on_pair_device(move |id| send(&e, AppEvent::Pair(DeviceId(id.into()))));
    let e = engine.clone();
    ui.on_scan(move |on| send(&e, AppEvent::Scan(on)));
    let weak = ui.as_weak();
    let e = engine.clone();
    ui.on_connect_address(move |text| {
        let Some(ui) = weak.upgrade() else { return };
        match state::parse_address(&text) {
            Ok(addr) => {
                ui.set_connect_error(SharedString::default());
                send(&e, AppEvent::ConnectTo(addr));
            }
            Err(err) => ui.set_connect_error(err.into()),
        }
    });
    let e = engine.clone();
    ui.on_accept_pairing(move |id| send(&e, AppEvent::AcceptPairing(DeviceId(id.into()))));
    let e = engine.clone();
    ui.on_reject_pairing(move |id| send(&e, AppEvent::RejectPairing(DeviceId(id.into()))));

    let weak = ui.as_weak();
    let e = engine.clone();
    ui.on_play_pause(move || {
        let Some(device) = weak.upgrade().and_then(|ui| selected_id(&ui)) else {
            return;
        };
        if let Some(player) = with_player(&device) {
            send(
                &e,
                AppEvent::MprisAction((device, player, MprisAction::PlayPause)),
            );
        }
    });
    let weak = ui.as_weak();
    let e = engine.clone();
    ui.on_seek(move |ms| {
        let Some(device) = weak.upgrade().and_then(|ui| selected_id(&ui)) else {
            return;
        };
        if let Some(player) = with_player(&device) {
            let request = MprisRequest {
                player: Some(player),
                set_position: Some(i64::from(ms)),
                ..Default::default()
            };
            send(&e, AppEvent::SendMprisRequest((device, request)));
        }
    });
    let weak = ui.as_weak();
    let e = engine.clone();
    ui.on_set_shuffle(move |on| {
        let Some(device) = weak.upgrade().and_then(|ui| selected_id(&ui)) else {
            return;
        };
        if let Some(player) = with_player(&device) {
            let request = MprisRequest {
                player: Some(player),
                set_shuffle: Some(on),
                ..Default::default()
            };
            send(&e, AppEvent::SendMprisRequest((device, request)));
        }
    });
    let weak = ui.as_weak();
    let e = engine.clone();
    ui.on_set_loop(move |status| {
        let Some(device) = weak.upgrade().and_then(|ui| selected_id(&ui)) else {
            return;
        };
        let status = match status.as_str() {
            "Track" => MprisLoopStatus::Track,
            "Playlist" => MprisLoopStatus::Playlist,
            _ => MprisLoopStatus::None,
        };
        if let Some(player) = with_player(&device) {
            let request = MprisRequest {
                player: Some(player),
                set_loop_status: Some(status),
                ..Default::default()
            };
            send(&e, AppEvent::SendMprisRequest((device, request)));
        }
    });
    let weak = ui.as_weak();
    let e = engine.clone();
    ui.on_set_volume(move |volume| {
        let Some(device) = weak.upgrade().and_then(|ui| selected_id(&ui)) else {
            return;
        };
        if let Some(player) = with_player(&device) {
            let request = MprisRequest {
                player: Some(player),
                set_volume: Some(i64::from(volume.clamp(0, 100))),
                ..Default::default()
            };
            send(&e, AppEvent::SendMprisRequest((device, request)));
        }
    });
    let weak = ui.as_weak();
    let e = engine.clone();
    ui.on_run_command(move |key| {
        let Some(device) = weak.upgrade().and_then(|ui| selected_id(&ui)) else {
            return;
        };
        send(
            &e,
            packet(
                device,
                PacketType::RunCommandRequest,
                serde_json::json!({ "key": key.as_str() }),
            ),
        );
    });
    let weak = ui.as_weak();
    ui.on_selection_changed(move || {
        if let Some(ui) = weak.upgrade() {
            with_shared(|s| {
                let changed = state::Changed {
                    devices: false,
                    ..state::Changed::all()
                };
                refresh(&ui, &s.state, &changed)
            });
        }
    });
    let weak = ui.as_weak();
    let e = engine.clone();
    ui.on_dismiss_notice(move |id| {
        let Some(ui) = weak.upgrade() else { return };
        let Some(device) = selected_id(&ui) else {
            return;
        };
        send(
            &e,
            packet(
                device.clone(),
                PacketType::NotificationRequest,
                serde_json::json!({ "cancel": id.as_str() }),
            ),
        );
        // Remove it now; waiting for the phone's cancel echo makes a swiped row bounce back.
        with_shared(|s| {
            if let Some(list) = s.state.notifications.get_mut(&device.0) {
                list.retain(|n| n.id.as_deref() != Some(id.as_str()));
            }
            let changed = state::Changed {
                notifications: true,
                ..state::Changed::default()
            };
            refresh(&ui, &s.state, &changed);
        });
    });
    let weak = ui.as_weak();
    let e = engine.clone();
    ui.on_dismiss_group(move |app| {
        let Some(ui) = weak.upgrade() else { return };
        let Some(device) = selected_id(&ui) else {
            return;
        };
        let clears = |n: &kdeconnect_core::plugins::notification::Notification| {
            n.is_clearable == Some(true)
                && n.app_name.as_deref().unwrap_or_default() == app.as_str()
        };
        // From state, not the model: a collapsed group still clears every row.
        // Removed now, like a single dismiss, so the animated card does not flash back.
        let mut ids = Vec::new();
        with_shared(|s| {
            if let Some(list) = s.state.notifications.get_mut(&device.0) {
                ids = list
                    .iter()
                    .filter(|n| clears(n))
                    .filter_map(|n| n.id.clone())
                    .collect();
                list.retain(|n| !clears(n));
            }
            let changed = state::Changed {
                notifications: true,
                ..state::Changed::default()
            };
            refresh(&ui, &s.state, &changed);
        });
        for id in ids {
            send(
                &e,
                packet(
                    device.clone(),
                    PacketType::NotificationRequest,
                    serde_json::json!({ "cancel": id }),
                ),
            );
        }
    });
    let weak = ui.as_weak();
    let e = engine.clone();
    ui.on_reply_to_notice(move |reply_id, message| {
        let Some(device) = weak.upgrade().and_then(|ui| selected_id(&ui)) else {
            return;
        };
        let body =
            serde_json::json!({ "requestReplyId": reply_id.as_str(), "message": message.as_str() });
        send(&e, packet(device, PacketType::NotificationReply, body));
    });
    let weak = ui.as_weak();
    let e = engine.clone();
    ui.on_notice_action(move |id, action| {
        let Some(device) = weak.upgrade().and_then(|ui| selected_id(&ui)) else {
            return;
        };
        let body = serde_json::json!({ "key": id.as_str(), "action": action.as_str() });
        send(&e, packet(device, PacketType::NotificationAction, body));
    });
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
    let unsupported = move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_preview_feedback("Sending texts is not available yet.".into());
        }
    };
    let u = unsupported.clone();
    ui.on_send_message(move |_, _, _| u());
    ui.on_open_attachment(move |_| unsupported());
    let weak = ui.as_weak();
    ui.on_open_folder(move |path| {
        let weak = weak.clone();
        std::thread::spawn(move || {
            if let Err(err) = open_folder(&path) {
                let _ = weak.upgrade_in_event_loop(move |ui| ui.set_preview_feedback(err.into()));
            }
        });
    });
}

fn bind_tray(tray: &Tray, window: &MainWindow, engine: Engine) {
    let weak = window.as_weak();
    let e = engine.clone();
    tray.on_action(move |action| {
        let Some(ui) = weak.upgrade() else { return };
        // The tray acts on the first connected paired device.
        let mut device = None;
        with_shared(|s| {
            device = s
                .state
                .paired()
                .find(|d| d.connected)
                .map(|d| DeviceId(d.id.clone()))
        });
        device_action(&e, &ui, device, action);
    });
}

/// Fill the window's models from `state`. Public so tests can check the mapping.
pub fn refresh(ui: &MainWindow, state: &AppState, changed: &state::Changed) {
    if changed.devices {
        let previous = selected_id(ui);
        let devices: Vec<ui::Device> = state
            .paired()
            .map(|d| ui::Device {
                id: d.id.as_str().into(),
                name: d.name.as_str().into(),
                tablet: d.device_type == "tablet",
                connected: d.connected,
                battery: d.battery.map_or(-1, i32::from),
                charging: d.charging,
                network: d.network.as_str().into(),
                last_seen: "Offline".into(),
            })
            .collect();
        let selected = previous
            .and_then(|p| devices.iter().position(|d| d.id.as_str() == p.0))
            .unwrap_or(0);
        ui.set_badges(ModelRc::new(VecModel::from(vec![
            ModelRc::new(
                VecModel::from(vec![0, 0, 0])
            );
            devices.len()
        ])));
        ui.set_devices(ModelRc::new(VecModel::from(devices)));
        ui.set_selected_device(i32::try_from(selected).unwrap_or(0));
        let nearby: Vec<Nearby> = state
            .nearby()
            .map(|d| Nearby {
                id: d.id.as_str().into(),
                name: d.name.as_str().into(),
            })
            .collect();
        ui.set_nearby(ModelRc::new(VecModel::from(nearby)));
        let requests: Vec<Nearby> = state
            .pair_requests
            .iter()
            .map(|(id, name)| Nearby {
                id: id.as_str().into(),
                name: name.as_str().into(),
            })
            .collect();
        ui.set_pair_requests(ModelRc::new(VecModel::from(requests)));
    }

    let selected = selected_id(ui);
    let device = selected.as_ref().and_then(|id| state.devices.get(&id.0));
    if changed.devices || changed.media {
        let media = selected
            .as_ref()
            .and_then(|id| state.media.get(&id.0))
            .filter(|m| !m.title.is_empty());
        ui.set_has_media(media.is_some());
        if let Some(m) = media {
            ui.set_track_title(m.title.as_str().into());
            let subtitle = [m.artist.as_str(), m.album.as_str()]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" \u{2014} ");
            ui.set_track_subtitle(subtitle.into());
            ui.set_playing(m.playing);
            ui.set_can_seek(m.can_seek && m.length_ms > 0);
            ui.set_length_ms(m.length_ms as f32);
            // Other updates (battery etc.) must not rewind the locally ticking clock.
            ui.set_position_ms(m.position_at(state::now_ms()) as f32);
            ui.set_volume(m.volume as f32);
            // The peer reports these only if its player supports them; hide the buttons when it does not.
            ui.set_can_shuffle(m.shuffle.is_some());
            ui.set_shuffle(m.shuffle.unwrap_or(false));
            ui.set_loop_status(
                m.loop_status
                    .map_or("", |s| match s {
                        MprisLoopStatus::None => "None",
                        MprisLoopStatus::Track => "Track",
                        MprisLoopStatus::Playlist => "Playlist",
                    })
                    .into(),
            );
            // Decoding full-size art blocks the UI; redo it only when the file changes.
            // Size and mtime are part of the key: the phone's download writes the same
            // path in chunks, and a half-written file must not stick.
            // A missing or broken file leaves the art empty, so the logo shows.
            let key = std::fs::metadata(&m.art_path)
                .map(|f| format!("{}|{}|{:?}", m.art_path, f.len(), f.modified().ok()))
                .unwrap_or_default();
            ART_PATH.with(|last| {
                if *last.borrow() != key {
                    let art = slint::Image::load_from_path(std::path::Path::new(&m.art_path))
                        .unwrap_or_default();
                    ui.set_track_tint(art_tint(&art));
                    ui.set_track_art(art);
                    last.replace(key);
                }
            });
        }
        let commands: Vec<CommandPreview> = device
            .map(|d| {
                d.commands
                    .iter()
                    .map(|c| CommandPreview {
                        id: c.key.as_str().into(),
                        name: c.name.as_str().into(),
                        detail: c.command.as_str().into(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        ui.set_commands(ModelRc::new(VecModel::from(commands)));
        // Sending is not wired yet.
        ui.set_sims(ModelRc::default());
        ui.set_can_browse_storage(false);
    }
    if changed.devices || changed.messages {
        let list = selected
            .as_ref()
            .map(|id| conversations(state, &id.0, chrono::Local::now()))
            .unwrap_or_default();
        ui.set_conversations(ModelRc::new(VecModel::from(list)));
        // ponytail: a phone with no SMS at all may never answer, so its list keeps loading; add a timeout if that shows up.
        ui.set_conversations_loading(
            device.is_some_and(|d| d.connected && !state.messages.contains_key(&d.id)),
        );
    }
    if changed.devices || changed.notifications {
        let list = selected
            .as_ref()
            .and_then(|id| state.notifications.get(&id.0))
            .map_or(&[][..], Vec::as_slice);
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
    if changed.devices || changed.transfers {
        let transfers: Vec<Transfer> = state
            .transfers
            .iter()
            .filter(|t| selected.as_ref().is_some_and(|id| id.0 == t.device_id))
            .map(transfer_row)
            .collect();
        ui.set_device_transfers(ModelRc::new(VecModel::from(transfers)));
    }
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

fn notice_row(n: &kdeconnect_core::plugins::notification::Notification) -> ui::PhoneNotice {
    let app = n.app_name.clone().unwrap_or_default();
    let title = n.title.clone().unwrap_or_else(|| app.clone());
    ui::PhoneNotice {
        id: n.id.clone().unwrap_or_default().into(),
        app: app.into(),
        title: title.into(),
        body: notice_body(n).into(),
        lines: ModelRc::new(VecModel::from(notice_lines(n))),
        time: state::relative_time(
            n.time.as_deref().and_then(|t| t.parse().ok()),
            state::now_ms(),
        )
        .into(),
        reply_id: n.request_reply_id.clone().unwrap_or_default().into(),
        clearable: n.is_clearable.unwrap_or(false),
        // The pane shows one action button: the first one the app offers.
        action: n
            .actions
            .as_ref()
            .and_then(|a| a.first())
            .cloned()
            .unwrap_or_default()
            .into(),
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

/// Chat messages as bubbles: the phone owner's replies on the right.
/// WhatsApp may use the latest sender (even "You") as the notification title.
// ponytail: direction relies on sender labels until the phone supplies a self flag.
fn notice_lines(n: &kdeconnect_core::plugins::notification::Notification) -> Vec<ui::ChatLine> {
    let Some(messages) = n.conversation.as_deref() else {
        return Vec::new();
    };
    messages
        .iter()
        .map(|m| {
            let mine = ["You", "Anda", "Me"]
                .iter()
                .any(|label| m.sender.trim().eq_ignore_ascii_case(label));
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

fn transfer_row(t: &kdeconnect_core::filetransfer::TransferInfo) -> Transfer {
    let progress = if t.total_bytes > 0 {
        t.bytes_transferred as f32 / t.total_bytes as f32
    } else {
        0.0
    };
    let done = t.state == "completed";
    let direction = if t.direction == "upload" {
        "Sent"
    } else {
        "Received"
    };
    let detail = match t.state.as_str() {
        "failed" => format!("{direction} \u{b7} Failed: {}", t.error),
        "completed" => format!("{direction} \u{b7} {}", state::human_size(t.total_bytes)),
        _ => format!(
            "{} of {}",
            state::human_size(t.bytes_transferred),
            state::human_size(t.total_bytes)
        ),
    };
    Transfer {
        name: t.filename.as_str().into(),
        detail: detail.into(),
        progress: progress.clamp(0.0, 1.0),
        done,
        path: t.path.as_str().into(),
    }
}

fn refresh_tray(tray: &Tray, state: &AppState) {
    let device = state.paired().find(|d| d.connected);
    let line: SharedString = match device {
        Some(d) => match d.battery {
            Some(b) if d.charging => format!("{} \u{b7} {b}%, charging", d.name).into(),
            Some(b) => format!("{} \u{b7} {b}%", d.name).into(),
            None => d.name.as_str().into(),
        },
        None => "No device connected".into(),
    };
    tray.set_device_line(line);
    tray.set_has_device(device.is_some());
    let media = device
        .and_then(|d| state.media.get(&d.id))
        .filter(|m| !m.title.is_empty());
    tray.set_media_line(media.map_or_else(SharedString::default, |m| {
        if m.artist.is_empty() {
            m.title.as_str().into()
        } else {
            format!("{} \u{2014} {}", m.title, m.artist).into()
        }
    }));
}

/// Clipboard text, or why there is none (shown to the user).
fn clipboard_text() -> Result<String, String> {
    let text = match arboard::Clipboard::new().and_then(|mut c| c.get_text()) {
        Ok(text) => text,
        // Some sources offer text only in types arboard skips; wl-paste asks the
        // compositor for any text type.
        #[cfg(target_os = "linux")]
        Err(e) => {
            tracing::warn!("cannot read the clipboard: {e}");
            std::process::Command::new("wl-paste")
                .args(["--no-newline", "--type", "text"])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .unwrap_or_default()
        }
        #[cfg(not(target_os = "linux"))]
        Err(e) => {
            tracing::warn!("cannot read the clipboard: {e}");
            String::new()
        }
    };
    if text.is_empty() {
        // On Wayland the copy is gone when the app you copied from closes.
        Err(
            "The clipboard is empty. Copy the text again; keep the app you copied from open."
                .into(),
        )
    } else {
        Ok(text)
    }
}

/// Run one portal request on its own runtime. Blocks; call off the UI thread.
#[cfg(target_os = "linux")]
fn run_portal<T>(task: impl std::future::Future<Output = Result<T, String>>) -> Result<T, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?
        .block_on(task)
}

/// Native file dialog through the desktop portal.
#[cfg(target_os = "linux")]
fn pick_files() -> Result<Vec<String>, String> {
    run_portal(async {
        let request = ashpd::desktop::file_chooser::SelectedFiles::open_file()
            .title("Send files")
            .accept_label("Send")
            .modal(true)
            .multiple(true)
            .send()
            .await
            .map_err(|e| format!("Cannot open the file dialog: {e}"))?;
        match request.response() {
            Ok(files) => Ok(files
                .uris()
                .iter()
                .filter_map(|u| state::file_uri_to_path(u.as_str()))
                .filter_map(|p| p.into_os_string().into_string().ok())
                .collect()),
            // Cancelled by the user.
            Err(ashpd::Error::Response(_)) => Ok(Vec::new()),
            Err(e) => Err(format!("The file dialog failed: {e}")),
        }
    })
}

/// Open the folder that holds `path` in the file manager (portal OpenURI.OpenDirectory).
#[cfg(target_os = "linux")]
fn open_folder(path: &str) -> Result<(), String> {
    let file = std::fs::File::open(path).map_err(|e| format!("Cannot open {path}: {e}"))?;
    run_portal(async {
        ashpd::desktop::open_uri::OpenDirectoryRequest::default()
            .send(&file)
            .await
            .map(drop)
            .map_err(|e| format!("Cannot open the folder: {e}"))
    })
}

/// Native Windows file dialog. Blocks; call off the UI thread.
#[cfg(windows)]
fn pick_files() -> Result<Vec<String>, String> {
    Ok(rfd::FileDialog::new()
        .set_title("Send files")
        .pick_files()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|p| p.into_os_string().into_string().ok())
        .collect())
}

/// Open Explorer with `path` selected.
#[cfg(windows)]
fn open_folder(path: &str) -> Result<(), String> {
    if !std::path::Path::new(path).exists() {
        return Err(format!("Cannot open {path}: file not found"));
    }
    std::process::Command::new("explorer")
        .arg(format!("/select,{path}"))
        .spawn()
        .map(drop)
        .map_err(|e| format!("Cannot open the folder: {e}"))
}

/// Average colour of the track art for the player tint. Black when there is no art
/// or most of it is near-white, since a white tint would wash out the card.
fn art_tint(art: &slint::Image) -> slint::Color {
    let black = slint::Color::from_rgb_u8(0, 0, 0);
    let Some(buf) = art.to_rgb8() else {
        return black;
    };
    // Full-size art can be megapixels; about 4096 samples is plenty for an average.
    let px: Vec<_> = buf
        .as_slice()
        .iter()
        .step_by((buf.as_slice().len() / 4096).max(1))
        .collect();
    let white = px.iter().filter(|p| p.r.min(p.g).min(p.b) >= 230).count();
    if px.is_empty() || white * 2 > px.len() {
        return black;
    }
    let sum = |f: fn(&&slint::Rgb8Pixel) -> u8| {
        (px.iter().map(|p| f(p) as usize).sum::<usize>() / px.len()) as u8
    };
    slint::Color::from_rgb_u8(sum(|p| p.r), sum(|p| p.g), sum(|p| p.b))
}

#[cfg(test)]
mod tests {
    use super::art_tint;
    use slint::{Color, Image, Rgb8Pixel, SharedPixelBuffer};

    fn img(pixels: &[(u8, u8, u8)]) -> Image {
        let mut buf = SharedPixelBuffer::<Rgb8Pixel>::new(pixels.len() as u32, 1);
        for (d, &(r, g, b)) in buf.make_mut_slice().iter_mut().zip(pixels) {
            *d = Rgb8Pixel { r, g, b };
        }
        Image::from_rgb8(buf)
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

    #[test]
    fn tint_averages_art_and_falls_back_to_black() {
        let black = Color::from_rgb_u8(0, 0, 0);
        assert_eq!(art_tint(&Image::default()), black);
        assert_eq!(
            art_tint(&img(&[(200, 0, 0), (100, 0, 50)])),
            Color::from_rgb_u8(150, 0, 25)
        );
        assert_eq!(
            art_tint(&img(&[(255, 255, 255), (250, 240, 235), (200, 0, 0)])),
            black
        );
    }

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
