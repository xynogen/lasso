use kdeconnect_core::{
    PacketType,
    device::DeviceId,
    event::AppEvent,
    plugins::mpris::{MprisAction, MprisLoopStatus, MprisRequest},
};
use slint::{ComponentHandle, SharedString};

use crate::{
    state,
    ui::{DeviceAction, MainWindow, Tray},
};

use super::desktop::{clipboard_text, open_folder, pick_files};
use super::{Engine, packet, refresh, selected_id, send, with_shared};
use super::{messages::bind_messages, notifications::bind_notifications};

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

pub(super) fn bind_window(ui: &MainWindow, engine: Engine) {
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

    bind_media(ui, &engine);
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
    bind_file_drop(ui, engine.clone());
    bind_notifications(ui, &engine);
    bind_messages(ui, &engine);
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

/// Files dragged from the desktop onto the Files page: count them while they hover, send
/// them on drop. winit reports one event per file, so a drop is sent once its events stop.
fn bind_file_drop(ui: &MainWindow, engine: Engine) {
    use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent};
    use std::{cell::RefCell, rc::Rc, time::Duration};

    let dropped = Rc::new(RefCell::new(Vec::<String>::new()));
    let flush = Rc::new(slint::Timer::default());
    let weak = ui.as_weak();
    ui.window().on_winit_window_event(move |_, event| {
        let Some(ui) = weak.upgrade() else {
            return EventResult::Propagate;
        };
        // Only the Files page takes drops, so a file let go on another page is not sent by mistake.
        const FILES_PAGE: i32 = 2;
        if ui.get_selected_section() != FILES_PAGE {
            return EventResult::Propagate;
        }
        match event {
            WindowEvent::HoveredFile(_) => ui.set_hovered_files(ui.get_hovered_files() + 1),
            WindowEvent::HoveredFileCancelled => ui.set_hovered_files(0),
            WindowEvent::DroppedFile(path) => {
                ui.set_hovered_files(0);
                match path.to_str() {
                    Some(path) => dropped.borrow_mut().push(path.to_owned()),
                    None => ui.set_preview_feedback(
                        "A file name could not be read, so it was skipped.".into(),
                    ),
                }
                let (dropped, weak, engine) = (dropped.clone(), weak.clone(), engine.clone());
                flush.start(
                    slint::TimerMode::SingleShot,
                    Duration::from_millis(50),
                    move || {
                        let files = std::mem::take(&mut *dropped.borrow_mut());
                        let device = weak.upgrade().and_then(|ui| selected_id(&ui));
                        match device {
                            Some(device) if !files.is_empty() => {
                                send(&engine, AppEvent::SendFiles((device, files)))
                            }
                            _ => {}
                        }
                    },
                );
            }
            _ => return EventResult::Propagate,
        }
        EventResult::PreventDefault
    });
}

fn bind_media(ui: &MainWindow, engine: &Engine) {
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
}

pub(super) fn bind_tray(tray: &Tray, window: &MainWindow, engine: Engine) {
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
