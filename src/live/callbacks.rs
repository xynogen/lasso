use kdeconnect_core::{
    PacketType, ProtocolPacket,
    device::DeviceId,
    event::AppEvent,
    plugins::{
        mpris::{MprisAction, MprisLoopStatus, MprisRequest},
        run_command::RunCommandRequest,
    },
};
use std::sync::Arc;

use slint::{ComponentHandle, SharedString};

use crate::{
    platform::{Desktop, Repeat},
    state,
    ui::{DeviceAction, MainWindow, Tray},
};

use super::{Engine, packet, refresh, selected_id, send, with_shared};
use super::{messages::bind_messages, notifications::bind_notifications};

fn device_action(
    engine: &Engine,
    desktop: &Arc<dyn Desktop>,
    ui: &MainWindow,
    device: Option<DeviceId>,
    action: DeviceAction,
) {
    let Some(device) = device else { return };
    match action {
        DeviceAction::Find => send(
            engine,
            packet(
                device,
                ProtocolPacket::empty(PacketType::FindMyPhoneRequest),
            ),
        ),
        DeviceAction::SendFiles => {
            let engine = engine.clone();
            let desktop = desktop.clone();
            let ui = ui.as_weak();
            std::thread::spawn(move || match desktop.pick_files() {
                Ok(files) if files.is_empty() => {}
                Ok(files) => send(&engine, AppEvent::SendFiles((device, files))),
                Err(err) => {
                    let _ = ui.upgrade_in_event_loop(move |ui| ui.set_preview_feedback(err.into()));
                }
            });
        }
        // Opens the storage roots; the phone starts its server on this first request.
        DeviceAction::BrowseStorage => open_phone_folder(engine, ui, &device, Vec::new()),
        DeviceAction::Unpair => send(engine, AppEvent::Unpair(device)),
    }
}

/// Show the folder at the end of `trail` as loading and ask the engine for its entries.
fn open_phone_folder(
    engine: &Engine,
    ui: &MainWindow,
    device: &DeviceId,
    trail: Vec<state::Place>,
) {
    let path = trail.last().map(|p| p.path.clone()).unwrap_or_default();
    with_shared(|s| {
        let changed = s.state.open_folder(&device.0, trail);
        refresh(ui, &s.state, &changed);
    });
    send(
        engine,
        AppEvent::ListPhoneFolder {
            device: device.clone(),
            path,
        },
    );
}

/// The Files page's storage browser: open a folder, jump back along the path, download.
fn bind_phone_storage(ui: &MainWindow, engine: &Engine) {
    let weak = ui.as_weak();
    let engine_open = engine.clone();
    ui.on_open_phone_folder(move |path| {
        let Some(ui) = weak.upgrade() else { return };
        let Some(device) = selected_id(&ui) else {
            return;
        };
        let mut trail = Vec::new();
        with_shared(|s| {
            if let Some(open) = &s.state.storage {
                let name = open
                    .entries
                    .iter()
                    .find(|e| e.path == path.as_str())
                    .map_or_else(|| path.to_string(), |e| e.name.clone());
                trail = open.trail.clone();
                trail.push(state::Place {
                    name,
                    path: path.to_string(),
                });
            }
        });
        open_phone_folder(&engine_open, &ui, &device, trail);
    });
    let weak = ui.as_weak();
    let engine_back = engine.clone();
    // `depth` 0 is the storage roots, n the n-th folder on the path.
    ui.on_phone_folder_back_to(move |depth| {
        let Some(ui) = weak.upgrade() else { return };
        let Some(device) = selected_id(&ui) else {
            return;
        };
        let mut trail = Vec::new();
        with_shared(|s| {
            if let Some(open) = &s.state.storage {
                trail = open.trail.clone();
            }
        });
        trail.truncate(usize::try_from(depth).unwrap_or(0));
        open_phone_folder(&engine_back, &ui, &device, trail);
    });
    let weak = ui.as_weak();
    let engine_download = engine.clone();
    ui.on_download_phone_file(move |path| {
        let Some(ui) = weak.upgrade() else { return };
        let Some(device) = selected_id(&ui) else {
            return;
        };
        send(
            &engine_download,
            AppEvent::DownloadPhoneFile {
                device,
                path: path.to_string(),
            },
        );
    });
}

/// Move the phone's current player to `ms`. Does nothing without one.
pub(super) fn player_seek(engine: &Engine, device: DeviceId, ms: i64) {
    if let Some(player) = with_player(&device) {
        let request = MprisRequest {
            player: Some(player),
            set_position: Some(ms),
            ..Default::default()
        };
        send(engine, AppEvent::SendMprisRequest((device, request)));
    }
}

/// Set the volume of the phone's current player, 0..=100. Does nothing without one.
pub(super) fn player_volume(engine: &Engine, device: DeviceId, percent: i64) {
    if let Some(player) = with_player(&device) {
        let request = MprisRequest {
            player: Some(player),
            set_volume: Some(percent.clamp(0, 100)),
            ..Default::default()
        };
        send(engine, AppEvent::SendMprisRequest((device, request)));
    }
}

/// Turn the phone player's shuffle on or off. Does nothing without a player.
pub(super) fn player_shuffle(engine: &Engine, device: DeviceId, on: bool) {
    if let Some(player) = with_player(&device) {
        let request = MprisRequest {
            player: Some(player),
            set_shuffle: Some(on),
            ..Default::default()
        };
        send(engine, AppEvent::SendMprisRequest((device, request)));
    }
}

impl From<Repeat> for MprisLoopStatus {
    fn from(repeat: Repeat) -> Self {
        match repeat {
            Repeat::Off => Self::None,
            Repeat::Track => Self::Track,
            Repeat::All => Self::Playlist,
        }
    }
}

impl From<MprisLoopStatus> for Repeat {
    fn from(status: MprisLoopStatus) -> Self {
        match status {
            MprisLoopStatus::None => Self::Off,
            MprisLoopStatus::Track => Self::Track,
            MprisLoopStatus::Playlist => Self::All,
        }
    }
}

/// Set the phone player's repeat. Does nothing without a player.
pub(super) fn player_repeat(engine: &Engine, device: DeviceId, repeat: Repeat) {
    if let Some(player) = with_player(&device) {
        let request = MprisRequest {
            player: Some(player),
            set_loop_status: Some(repeat.into()),
            ..Default::default()
        };
        send(engine, AppEvent::SendMprisRequest((device, request)));
    }
}

/// Send a transport button to the phone's current player. Does nothing without one.
pub(super) fn player_action(engine: &Engine, device: DeviceId, action: MprisAction) {
    if let Some(player) = with_player(&device) {
        send(engine, AppEvent::MprisAction((device, player, action)));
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

pub(super) fn bind_window(ui: &MainWindow, engine: Engine, desktop: Arc<dyn Desktop>) {
    let weak = ui.as_weak();
    let e = engine.clone();
    let d = desktop.clone();
    ui.on_action(move |action| {
        if let Some(ui) = weak.upgrade() {
            device_action(&e, &d, &ui, selected_id(&ui), action);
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
    ui.on_run_command(move |key| {
        let Some(device) = weak.upgrade().and_then(|ui| selected_id(&ui)) else {
            return;
        };
        send(
            &e,
            packet(
                device,
                ProtocolPacket::from_body(
                    PacketType::RunCommandRequest,
                    &RunCommandRequest {
                        key: Some(key.to_string()),
                        ..Default::default()
                    },
                ),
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
    bind_phone_storage(ui, &engine);
    ui.on_cancel_transfer({
        let engine = engine.clone();
        move |id| send(&engine, AppEvent::CancelTransfer(id.to_string()))
    });
    let weak = ui.as_weak();
    ui.on_clear_transfer(move |id| {
        let Some(ui) = weak.upgrade() else { return };
        with_shared(|s| {
            // Only a finished row; a running one is cancelled first.
            s.state
                .transfers
                .retain(|t| t.transfer_id != id.as_str() || t.state == "transferring");
            let changed = state::Changed {
                transfers: true,
                ..Default::default()
            };
            refresh(&ui, &s.state, &changed);
        });
    });
    let weak = ui.as_weak();
    ui.on_open_folder(move |path| {
        let weak = weak.clone();
        let desktop = desktop.clone();
        std::thread::spawn(move || {
            if let Err(err) = desktop.open_folder(&path) {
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

pub(super) fn bind_tray(
    tray: &Tray,
    window: &MainWindow,
    engine: Engine,
    desktop: Arc<dyn Desktop>,
) {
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
        device_action(&e, &desktop, &ui, device, action);
    });
}
