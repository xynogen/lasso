use slint::{ModelRc, SharedString, VecModel};

use crate::{
    state::{self, AppState},
    ui::{self, CommandPreview, MainWindow, Nearby, Transfer, Tray},
};

use super::selected_id;
use super::{
    media::refresh_media, messages::refresh_messages, notifications::refresh_notifications,
};

/// Fill the window's models from `state`. Public so tests can check the mapping.
pub fn refresh(ui: &MainWindow, state: &AppState, changed: &state::Changed) {
    if changed.devices {
        refresh_devices(ui, state);
    }

    let selected = selected_id(ui);
    let device = selected.as_ref().and_then(|id| state.devices.get(&id.0));
    if changed.devices || changed.media {
        refresh_media(ui, selected.as_ref().and_then(|id| state.media.get(&id.0)));
        super::bar::show(ui);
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
        refresh_messages(ui, state, device);
    }
    if changed.devices || changed.notifications {
        let list = selected
            .as_ref()
            .and_then(|id| state.notifications.get(&id.0))
            .map_or(&[][..], Vec::as_slice);
        refresh_notifications(ui, list);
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
