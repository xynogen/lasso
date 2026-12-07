use crate::state::{TransferEntry, TransferSource};
use kdeconnect_core::filetransfer::{TransferKind, TransferState};
use slint::{ModelRc, SharedString, VecModel};

use crate::{
    state::{self, AppState},
    ui::{
        self, CommandPreview, FileKind, MainWindow, Nearby, PhoneFile, PhoneFolder, Transfer, Tray,
    },
};

use super::selected_id;
use super::{messages::refresh_messages, notifications::refresh_notifications};

/// Fill the window's models from `state`. Public so tests can check the mapping.
pub fn refresh(ui: &MainWindow, state: &AppState, changed: &state::Changed) {
    if changed.devices {
        refresh_devices(ui, state);
    }

    let selected = selected_id(ui);
    let selected_device = selected
        .as_ref()
        .and_then(|id| state.devices.get(id).map(|d| (id, d)));
    let device = selected_device.map(|(_, d)| d);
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
    if changed.devices || changed.storage || changed.transfers {
        ui.set_phone_folder(phone_folder(state, selected_device));
    }
    if changed.devices || changed.messages {
        refresh_messages(ui, state, selected_device);
    }
    if changed.devices || changed.notifications {
        let list = state.panel_notifications(selected.as_ref().map(|id| id.0.as_str()));
        refresh_notifications(ui, &list);
        let whatsapp = list
            .iter()
            .filter(|n| n.app_name.as_deref() == Some("WhatsApp"))
            .count();
        ui.set_whatsapp_badge(i32::try_from(whatsapp).unwrap_or(i32::MAX));
        let downloads = list
            .iter()
            .filter(|n| {
                n.id.as_deref()
                    .is_some_and(|id| id.starts_with(state::DOWNLOAD_NOTICE))
            })
            .count();
        ui.set_files_badge(i32::try_from(downloads).unwrap_or(i32::MAX));
    }
    if changed.devices || changed.transfers {
        let transfers: Vec<Transfer> = state
            .transfers
            .iter()
            .filter(|t| {
                t.source
                    .device()
                    .is_none_or(|device| selected.as_ref() == Some(device))
            })
            .map(transfer_row)
            .collect();
        ui.set_device_transfers(ModelRc::new(VecModel::from(transfers)));
    }
}

/// The open phone folder for the selected device, or a closed one.
/// Hidden entries (names starting with `.`) are left out, as phone file managers do.
fn phone_folder(
    state: &AppState,
    device: Option<(&kdeconnect_core::device::DeviceId, &state::DeviceView)>,
) -> PhoneFolder {
    let Some((open, (id, device))) = state
        .storage
        .as_ref()
        .zip(device)
        .filter(|(open, (id, _))| &open.device == *id)
    else {
        return PhoneFolder::default();
    };
    let crumbs: Vec<SharedString> = std::iter::once(device.name.as_str())
        .chain(open.trail.iter().map(|p| p.name.as_str()))
        .map(Into::into)
        .collect();
    let at_roots = open.trail.is_empty();
    let now = state::now_ms();
    let (loading, error) = match &open.listing {
        state::Listing::Loading(_) => (true, ""),
        state::Listing::Ready(_) => (false, ""),
        state::Listing::Failed(error) => (false, error.as_str()),
    };
    let files: Vec<PhoneFile> = open
        .listing
        .entries()
        .iter()
        .filter(|e| !e.name.starts_with('.'))
        .map(|e| {
            let when = state::relative_time(
                e.modified
                    .and_then(|s| i64::try_from(s.saturating_mul(1000)).ok()),
                now,
            );
            let transfer = state.transfers.iter().find(|t| {
                !e.is_dir
                    && matches!(&t.source, TransferSource::Phone(TransferKind::DownloadFromPhone { device, source_path: Some(path) }) if device == id && path == &e.path)
            });
            let (progress, saved, detail) = match transfer {
                Some(t) if t.state == TransferState::Transferring => {
                    let row = transfer_row(t);
                    (row.progress, String::new(), row.detail.to_string())
                }
                Some(t) if super::callbacks::saved_download(t) => {
                    (1.0, t.transfer_id.clone(), "Saved to Downloads".to_owned())
                }
                _ => (
                    -1.0,
                    String::new(),
                    match (e.is_dir, when.is_empty()) {
                        (true, _) => when,
                        (false, true) => state::human_size(e.size),
                        (false, false) => format!("{} \u{b7} {when}", state::human_size(e.size)),
                    },
                ),
            };
            PhoneFile {
                name: e.name.as_str().into(),
                path: e.path.as_str().into(),
                kind: file_kind(&e.name, e.is_dir, at_roots),
                detail: detail.into(),
                progress,
                saved: saved.into(),
            }
        })
        .collect();
    PhoneFolder {
        open: true,
        crumbs: ModelRc::new(VecModel::from(crumbs)),
        loading,
        error: error.into(),
        files: ModelRc::new(VecModel::from(files)),
    }
}

/// The icon for a phone entry, from its extension.
fn file_kind(name: &str, is_dir: bool, at_roots: bool) -> FileKind {
    if is_dir {
        return if at_roots {
            FileKind::Drive
        } else {
            FileKind::Folder
        };
    }
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("jpg" | "jpeg" | "png" | "gif" | "webp" | "heic" | "heif" | "bmp" | "dng") => {
            FileKind::Image
        }
        Some("mp4" | "mkv" | "webm" | "mov" | "3gp" | "avi") => FileKind::Video,
        Some("mp3" | "m4a" | "aac" | "flac" | "ogg" | "opus" | "wav" | "amr") => FileKind::Audio,
        Some("pdf") => FileKind::Pdf,
        Some("txt" | "doc" | "docx" | "ppt" | "pptx" | "odt" | "md") => FileKind::Document,
        Some("xls" | "xlsx" | "ods" | "csv") => FileKind::Spreadsheet,
        Some("json" | "xml" | "html" | "css" | "js" | "ts" | "py" | "rs") => FileKind::Code,
        Some("zip" | "rar" | "7z" | "tar" | "gz" | "apk") => FileKind::Archive,
        _ => FileKind::Other,
    }
}

fn refresh_devices(ui: &MainWindow, state: &AppState) {
    let previous = selected_id(ui);
    let devices: Vec<ui::Device> = state
        .paired()
        .map(|(id, d)| ui::Device {
            id: id.0.as_str().into(),
            name: d.name.as_str().into(),
            tablet: d.device_type == kdeconnect_core::DeviceType::Tablet,
            connected: d.connected,
            battery: d
                .status
                .battery
                .map_or(-1, |battery| i32::from(battery.level.get())),
            charging: d.status.battery.is_some_and(|battery| battery.charging),
            network: d.status.network.as_str().into(),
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
        .map(|(id, d)| Nearby {
            id: id.0.as_str().into(),
            name: d.name.as_str().into(),
        })
        .collect();
    ui.set_nearby(ModelRc::new(VecModel::from(nearby)));
    let requests: Vec<Nearby> = state
        .pair_requests
        .iter()
        .map(|(id, name)| Nearby {
            id: id.0.as_str().into(),
            name: name.as_str().into(),
        })
        .collect();
    ui.set_pair_requests(ModelRc::new(VecModel::from(requests)));
}

fn transfer_row(t: &TransferEntry) -> Transfer {
    let progress = if t.total_bytes > 0 {
        t.bytes_transferred as f32 / t.total_bytes as f32
    } else {
        0.0
    };
    let (direction, verb) = if t.source.is_download() {
        ("Received", "received")
    } else {
        ("Sent", "sent")
    };
    let detail = match &t.state {
        TransferState::Failed(error) => format!("Failed: {error}"),
        TransferState::Cancelled => "Cancelled".into(),
        TransferState::Completed => format!("{direction} · {}", state::human_size(t.total_bytes)),
        TransferState::Transferring if t.total_bytes == 0 => {
            format!("{} {verb}", state::human_size(t.bytes_transferred))
        }
        TransferState::Transferring => format!(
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
        progress_known: t.total_bytes > 0,
        done: t.state == TransferState::Completed,
        running: t.state == TransferState::Transferring,
        can_show_in_folder: t.path.is_some(),
        can_open: super::callbacks::saved_download(t),
    }
}

pub(super) fn refresh_tray(tray: &Tray, state: &AppState) {
    let device = state.paired().find_map(|(_, d)| d.connected.then_some(d));
    let line: SharedString = match device {
        Some(d) => match d.status.battery {
            Some(b) if b.charging => format!("{} · {}%, charging", d.name, b.level.get()).into(),
            Some(b) => format!("{} · {}%", d.name, b.level.get()).into(),
            None => d.name.as_str().into(),
        },
        None => "No device connected".into(),
    };
    tray.set_device_line(line);
    tray.set_has_device(device.is_some());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_finished_downloads_with_a_saved_path_can_be_opened() {
        let mut transfer = TransferEntry {
            transfer_id: "download".into(),
            source: TransferSource::LocalDownload,
            filename: "report.pdf".into(),
            bytes_transferred: 1,
            total_bytes: 1,
            path: Some("/downloads/report.pdf".into()),
            state: TransferState::Completed,
        };
        assert!(transfer_row(&transfer).can_open);
        transfer.state = TransferState::Transferring;
        assert!(!transfer_row(&transfer).can_open);
        transfer.state = TransferState::Completed;
        transfer.source = TransferSource::Phone(TransferKind::UploadToPhone(
            kdeconnect_core::device::DeviceId("phone".into()),
        ));
        assert!(!transfer_row(&transfer).can_open);
        transfer.source = TransferSource::LocalDownload;
        transfer.path = None;
        assert!(!transfer_row(&transfer).can_open);
    }

    #[test]
    fn file_icons_follow_the_extension_unless_the_entry_is_a_folder() {
        for (name, expected) in [
            ("Trip.PDF", FileKind::Pdf),
            ("Notes.docx", FileKind::Document),
            ("Budget.xlsx", FileKind::Spreadsheet),
            ("data.json", FileKind::Code),
            ("README", FileKind::Other),
        ] {
            assert_eq!(file_kind(name, false, false), expected);
        }
        assert_eq!(file_kind("Trip.PDF", true, false), FileKind::Folder);
        assert_eq!(file_kind("Trip.PDF", true, true), FileKind::Drive);
    }
}
