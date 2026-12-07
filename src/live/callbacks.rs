use kdeconnect_core::{
    PacketType, ProtocolPacket,
    device::DeviceId,
    event::{AppEvent, ConnectionEvent},
    filetransfer::TransferState,
    plugins::{
        mpris::{MprisAction, MprisLoopStatus, MprisRequest},
        run_command::RunCommandRequest,
    },
};
use std::sync::Arc;

use slint::{ComponentHandle, SharedString};

use crate::{
    platform::{Desktop, PlayerCommand, Repeat},
    state,
    ui::{DeviceAction, MainWindow, Tray},
};

use super::{Engine, packet, refresh, selected_id, send, update, with_shared};
use super::{messages::bind_messages, notifications::bind_notifications};

pub(super) fn run_local_command(cmd: kdeconnect_core::plugins::run_command::LocalCommand) {
    tokio::task::spawn_blocking(move || {
        tracing::info!("[runcommand] running {}", cmd.name);
        let result = if std::env::var_os("FLATPAK_ID").is_some() {
            std::process::Command::new("flatpak-spawn")
                .args(["--host", "sh", "-c", &cmd.command])
                .spawn()
        } else if cfg!(windows) {
            std::process::Command::new("cmd")
                .args(["/C", &cmd.command])
                .spawn()
        } else {
            std::process::Command::new("sh")
                .args(["-c", &cmd.command])
                .spawn()
        };
        if let Err(e) = result {
            tracing::warn!("[runcommand] failed to start {}: {e}", cmd.name);
        }
    });
}

fn device_action(
    engine: &Engine,
    desktop: &Arc<dyn Desktop>,
    ui: &MainWindow,
    device: Option<DeviceId>,
    action: DeviceAction,
) {
    let Some(device) = device else { return };
    match action {
        DeviceAction::Find => send(engine, AppEvent::FindMyPhone(device)),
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
    let Some(request_id) = update(Some(ui), |state| state.open_folder(&device.0, trail)) else {
        return;
    };
    if engine
        .send(AppEvent::ListPhoneFolder {
            device: device.clone(),
            path,
            request_id,
        })
        .is_err()
    {
        update(Some(ui), |state| {
            (
                state.apply(ConnectionEvent::PhoneFolder {
                    request_id,
                    entries: Err("The KDE Connect engine stopped.".into()),
                }),
                (),
            )
        });
    }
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
        let trail = with_shared(|s| {
            let open = s.state.storage.as_ref()?;
            let name = open
                .listing
                .entries()
                .iter()
                .find(|e| e.path == path.as_str())
                .map_or_else(|| path.to_string(), |e| e.name.clone());
            let mut trail = open.trail.clone();
            trail.push(state::Place {
                name,
                path: path.to_string(),
            });
            Some(trail)
        })
        .flatten()
        .unwrap_or_default();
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
        let mut trail = with_shared(|s| s.state.storage.as_ref().map(|open| open.trail.clone()))
            .flatten()
            .unwrap_or_default();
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

/// Send a command to the phone's current player, if it has one.
pub(super) fn player_control(engine: &Engine, device: DeviceId, command: PlayerCommand) {
    let player = with_shared(|s| {
        s.state
            .media
            .get(&device)
            .map(|m| &m.music.player)
            .filter(|p| !p.is_empty())
            .cloned()
    })
    .flatten();
    let Some(player) = player else { return };
    let mut request = MprisRequest {
        player: Some(player),
        ..Default::default()
    };
    match command {
        PlayerCommand::Previous => request.action = Some(MprisAction::Previous),
        PlayerCommand::PlayPause => request.action = Some(MprisAction::PlayPause),
        PlayerCommand::Next => request.action = Some(MprisAction::Next),
        PlayerCommand::Seek(ms) => {
            request.set_position = Some(i64::try_from(ms).unwrap_or(i64::MAX))
        }
        PlayerCommand::Volume(percent) => request.set_volume = Some(percent.get().into()),
        PlayerCommand::Shuffle(on) => request.set_shuffle = Some(on),
        PlayerCommand::Repeat(repeat) => request.set_loop_status = Some(repeat.into()),
    }
    send(engine, AppEvent::SendMprisRequest((device, request)));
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
        update(Some(&ui), |state| {
            // Only a finished row; a running one is cancelled first.
            state
                .transfers
                .retain(|t| t.transfer_id != id.as_str() || t.state == TransferState::Transferring);
            (
                state::Changed {
                    transfers: true,
                    ..Default::default()
                },
                (),
            )
        });
    });
    let weak = ui.as_weak();
    let opener = desktop.clone();
    ui.on_open_file(move |id| {
        let path = with_shared(|shared| {
            shared
                .state
                .transfers
                .iter()
                .find(|t| t.transfer_id == id.as_str() && saved_download(t))
                .and_then(|t| t.path.clone())
        })
        .flatten();
        let Some(path) = path else { return };
        let weak = weak.clone();
        let opener = opener.clone();
        std::thread::spawn(move || {
            let result = path
                .canonicalize()
                .map_err(|e| format!("Cannot open the file: {e}"))
                .and_then(|path| {
                    if !path.is_file() {
                        return Err("The saved file is no longer available.".into());
                    }
                    opener.open_file(&path)
                });
            if let Err(error) = result {
                let _ = weak.upgrade_in_event_loop(move |ui| ui.set_preview_feedback(error.into()));
            }
        });
    });
    let weak = ui.as_weak();
    ui.on_open_folder(move |id| {
        let Some(path) = with_shared(|s| {
            s.state
                .transfers
                .iter()
                .find(|t| t.transfer_id == id.as_str())
                .and_then(|t| t.path.clone())
        })
        .flatten() else {
            return;
        };
        let weak = weak.clone();
        let desktop = desktop.clone();
        std::thread::spawn(move || {
            if let Err(err) = desktop.open_folder(&path) {
                let _ = weak.upgrade_in_event_loop(move |ui| ui.set_preview_feedback(err.into()));
            }
        });
    });
}

pub(super) fn saved_download(t: &crate::state::TransferEntry) -> bool {
    t.source.is_download() && t.state == TransferState::Completed && t.path.is_some()
}

/// Files dragged from the desktop onto the Files page are sent to the phone; files dropped on
/// the WhatsApp page go to the open chat. winit reports one event per file, so a drop is sent
/// once its events stop.
fn bind_file_drop(ui: &MainWindow, engine: Engine) {
    use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent};
    use std::{cell::RefCell, rc::Rc, time::Duration};

    const FILES_PAGE: i32 = 2;
    const WHATSAPP_PAGE: i32 = 4;
    let dropped = Rc::new(RefCell::new(Vec::<std::path::PathBuf>::new()));
    let flush = Rc::new(slint::Timer::default());
    let weak = ui.as_weak();
    ui.window().on_winit_window_event(move |_, event| {
        let Some(ui) = weak.upgrade() else {
            return EventResult::Propagate;
        };
        // Other pages take no drops, so a file let go there is not sent by mistake.
        let page = ui.get_selected_section();
        if page != FILES_PAGE && !(cfg!(target_os = "linux") && page == WHATSAPP_PAGE) {
            return EventResult::Propagate;
        }
        match event {
            WindowEvent::HoveredFile(_) if page == FILES_PAGE => {
                ui.set_hovered_files(ui.get_hovered_files() + 1)
            }
            WindowEvent::HoveredFileCancelled => ui.set_hovered_files(0),
            WindowEvent::DroppedFile(path) => {
                ui.set_hovered_files(0);
                dropped.borrow_mut().push(path.clone());
                let (dropped, weak, engine) = (dropped.clone(), weak.clone(), engine.clone());
                flush.start(
                    slint::TimerMode::SingleShot,
                    Duration::from_millis(50),
                    move || {
                        let files = std::mem::take(&mut *dropped.borrow_mut());
                        let Some(ui) = weak.upgrade() else { return };
                        if files.is_empty() {
                            return;
                        }
                        #[cfg(target_os = "linux")]
                        if page == WHATSAPP_PAGE {
                            if let Err(error) = super::web_chat::send_files(files) {
                                ui.set_web_download_ready(false);
                                ui.set_web_download_status(
                                    format!("Could not attach: {error}").into(),
                                );
                            }
                            return;
                        }
                        if let Some(device) = selected_id(&ui) {
                            send(&engine, AppEvent::SendFiles((device, files)))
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
        let device = with_shared(|s| {
            s.state
                .paired()
                .find(|(_, d)| d.connected)
                .map(|(id, _)| id.clone())
        })
        .flatten();
        device_action(&e, &desktop, &ui, device, action);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::{STATE, Shared};
    use serde_json::json;

    #[test]
    fn phone_commands_keep_their_wire_fields() {
        let (sender, mut received) = tokio::sync::mpsc::unbounded_channel();
        let engine = Arc::new(sender);
        let device = DeviceId("phone".into());
        player_control(&engine, device.clone(), PlayerCommand::PlayPause);
        assert!(received.try_recv().is_err());

        let mut state = state::AppState::default();
        state.media.insert(
            device.clone(),
            state::Media {
                music: crate::platform::MusicState {
                    player: "Music".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        STATE.with(|s| *s.borrow_mut() = Some(Shared { state }));

        for (command, field, value) in [
            (PlayerCommand::Previous, "action", json!("Previous")),
            (PlayerCommand::PlayPause, "action", json!("PlayPause")),
            (PlayerCommand::Next, "action", json!("Next")),
            (PlayerCommand::Seek(42), "SetPosition", json!(42)),
            (
                PlayerCommand::Volume(crate::platform::Percent::clamped(120)),
                "setVolume",
                json!(100),
            ),
            (PlayerCommand::Shuffle(false), "setShuffle", json!(false)),
            (
                PlayerCommand::Repeat(Repeat::All),
                "setLoopStatus",
                json!("Playlist"),
            ),
        ] {
            player_control(&engine, device.clone(), command);
            let AppEvent::SendMprisRequest((target, request)) = received.try_recv().unwrap() else {
                panic!("expected an MPRIS request");
            };
            assert_eq!(target, device);
            assert_eq!(
                serde_json::to_value(request).unwrap(),
                json!({"player": "Music", (field): value})
            );
        }
    }
}
