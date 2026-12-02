use slint::{ModelRc, SharedString, VecModel};

use crate::{
    state::{self, AppState},
    ui::{self, CommandPreview, MainWindow, Nearby, PhoneFile, PhoneFolder, Transfer, Tray},
};

use super::selected_id;
use super::{messages::refresh_messages, notifications::refresh_notifications};

/// Fill the window's models from `state`. Public so tests can check the mapping.
pub fn refresh(ui: &MainWindow, state: &AppState, changed: &state::Changed) {
    if changed.devices {
        refresh_devices(ui, state);
    }

    let selected = selected_id(ui);
    let device = selected.as_ref().and_then(|id| state.devices.get(&id.0));
    if changed.devices || changed.media {
        super::bar::show(ui, state);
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
        ui.set_can_browse_storage(device.is_some_and(|d| d.connected));
    }
    if changed.devices || changed.storage {
        ui.set_phone_folder(phone_folder(state, device));
    }
    if changed.devices || changed.messages {
        refresh_messages(ui, state, device);
    }
    if changed.devices || changed.notifications {
        let list = state.panel_notifications(selected.as_ref().map(|id| id.0.as_str()));
        refresh_notifications(ui, &list);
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

/// The open phone folder for the selected device, or a closed one.
pub(super) fn phone_folder(state: &AppState, device: Option<&state::DeviceView>) -> PhoneFolder {
    let Some((open, device)) = state
        .storage
        .as_ref()
        .zip(device)
        .filter(|(open, device)| open.device == device.id)
    else {
        return PhoneFolder::default();
    };
    let title = match open.path.rsplit('/').find(|part| !part.is_empty()) {
        Some(name) if !open.parents.is_empty() => name,
        _ => device.name.as_str(),
    };
    let files: Vec<PhoneFile> = open
        .entries
        .iter()
        .map(|e| PhoneFile {
            name: e.name.as_str().into(),
            path: e.path.as_str().into(),
            folder: e.is_dir,
            detail: if e.is_dir {
                SharedString::default()
            } else {
                state::human_size(e.size).into()
            },
        })
        .collect();
    PhoneFolder {
        open: true,
        title: title.into(),
        can_go_up: !open.parents.is_empty(),
        loading: open.loading,
        error: open.error.as_str().into(),
        files: ModelRc::new(VecModel::from(files)),
    }
}

fn refresh_devices(ui: &MainWindow, state: &AppState) {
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
        "cancelled" => format!("{direction} \u{b7} Cancelled"),
        "completed" => format!("{direction} \u{b7} {}", state::human_size(t.total_bytes)),
        _ => format!(
            "{} of {}",
            state::human_size(t.bytes_transferred),
            state::human_size(t.total_bytes)
        ),
    };
    Transfer {
        id: t.transfer_id.as_str().into(),
        name: t.filename.as_str().into(),
        detail: detail.into(),
        progress: progress.clamp(0.0, 1.0),
        done,
        running: t.state == "transferring",
        path: t.path.as_str().into(),
    }
}

pub(super) fn refresh_tray(tray: &Tray, state: &AppState) {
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
}
