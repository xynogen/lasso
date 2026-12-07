use kdeconnect_core::{
    device::{DeviceId, DeviceState, PairState},
    event::ConnectionEvent,
    filetransfer::TransferState,
    plugins::{mpris::Mpris, notification::Notification},
};

use super::{AppState, Changed, TransferEntry};

fn whatsapp_duplicate(phone: &Notification, web: &Notification) -> bool {
    let nonempty_match = |left: Option<&str>, right: Option<&str>| {
        left.is_some_and(|value| !value.trim().is_empty() && Some(value) == right)
    };
    let timestamp = |n: &Notification| n.time.as_deref().and_then(|time| time.parse::<i64>().ok());
    phone.app_name.as_deref() == Some("WhatsApp")
        && nonempty_match(phone.title.as_deref(), web.title.as_deref())
        && nonempty_match(phone.text.as_deref(), web.text.as_deref())
        && timestamp(phone)
            .zip(timestamp(web))
            .is_some_and(|(a, b)| a.abs_diff(b) <= 30_000)
}

impl AppState {
    /// Add a notification from this computer; one with the same id replaces its older row.
    pub fn add_pc_notification(&mut self, notification: Notification) -> Changed {
        self.pc_notifications.retain(|n| n.id != notification.id);
        self.pc_notifications.insert(0, notification);
        self.pc_notifications.truncate(50);
        Changed {
            notifications: true,
            ..Changed::default()
        }
    }

    /// Phone notifications of the selected device, then this computer's, for the panel.
    pub fn panel_notifications(&self, device: Option<&str>) -> Vec<Notification> {
        let phone = device
            .and_then(|id| self.notifications.get(id))
            .map_or(&[][..], Vec::as_slice);
        phone
            .iter()
            .chain(self.pc_notifications.iter().filter(|web| {
                !super::is_whatsapp_web_notice(web.id.as_deref())
                    || !phone.iter().any(|n| whatsapp_duplicate(n, web))
            }))
            .cloned()
            .collect()
    }

    /// Open the phone folder at the end of `trail` (the roots when empty). Shows loading
    /// until the engine answers with the entries.
    pub fn open_folder(&mut self, device: &str, trail: Vec<super::Place>) -> (Changed, u64) {
        self.folder_request_id += 1;
        let request_id = self.folder_request_id;
        self.storage = Some(super::Storage {
            device: DeviceId(device.to_owned()),
            trail,
            listing: super::Listing::Loading(request_id),
        });
        (
            Changed {
                storage: true,
                ..Changed::default()
            },
            request_id,
        )
    }

    /// Add or update one transfer row and its download notice.
    pub fn apply_transfer(&mut self, info: TransferEntry) -> Changed {
        let mut changed = Changed::default();
        let existing = self
            .transfers
            .iter()
            .position(|t| t.transfer_id == info.transfer_id);
        if info.source.is_download()
            && existing.is_none_or(|i| self.transfers[i].state == TransferState::Transferring)
        {
            let result = match &info.state {
                TransferState::Completed => Some(("Download complete", info.filename.clone())),
                TransferState::Failed(error) => {
                    Some(("Download failed", format!("{}: {error}", info.filename)))
                }
                TransferState::Cancelled | TransferState::Transferring => None,
            };
            if let Some((title, text)) = result {
                changed.notifications = self
                    .add_pc_notification(Notification {
                        id: Some(format!("{}{}", super::DOWNLOAD_NOTICE, info.transfer_id)),
                        app_name: Some("Files".into()),
                        title: Some(title.into()),
                        text: Some(text),
                        time: Some(super::now_ms().to_string()),
                        actions: Some(vec!["Open Files".into()]),
                        is_clearable: Some(true),
                        ..Default::default()
                    })
                    .notifications;
            }
        }
        match existing {
            Some(i)
                if self.transfers[i].state == TransferState::Transferring
                    && info.state != TransferState::Transferring =>
            {
                self.transfers.remove(i);
                self.transfers.insert(0, info);
            }
            Some(i) => self.transfers[i] = info,
            None => self.transfers.insert(0, info),
        }
        let mut finished = 0;
        self.transfers.retain(|t| {
            if t.state == TransferState::Transferring {
                return true;
            }
            finished += 1;
            finished <= 20
        });
        changed.transfers = true;
        changed
    }

    pub fn apply(&mut self, event: ConnectionEvent) -> Changed {
        let mut changed = Changed::default();
        match event {
            ConnectionEvent::Connected((id, device))
            | ConnectionEvent::DevicePaired((id, device)) => {
                let view = self.devices.entry(id).or_default();
                view.name = device.name;
                view.device_type = device.device_type;
                view.paired = device.pair_state == PairState::Paired;
                view.connected = true;
                changed.devices = true;
            }
            ConnectionEvent::Disconnected(id) => {
                let paired = self.devices.get(&id).is_some_and(|d| d.paired);
                if paired {
                    if let Some(view) = self.devices.get_mut(&id) {
                        view.connected = false;
                        view.status = Default::default();
                    }
                } else {
                    self.devices.remove(&id);
                }
                self.pair_requests.remove(&id);
                if self.storage.as_ref().is_some_and(|s| s.device == id) {
                    self.storage = None;
                    changed.storage = true;
                }
                changed.media = self.media.remove(&id).is_some();
                // The phone resends its notifications on reconnect.
                changed.notifications = self.notifications.remove(&id).is_some();
                // A request in flight dies with the connection; ask again after reconnect.
                self.history.retain(|(device, _), _| *device != id);
                self.sms_requests.remove(&id);
                changed.devices = true;
            }
            ConnectionEvent::PairStateChanged((id, state)) => {
                if let Some(view) = self.devices.get_mut(&id) {
                    view.paired = state == PairState::Paired;
                }
                if state != PairState::Requested {
                    self.pair_requests.remove(&id);
                }
                if state == PairState::NotPaired {
                    self.sms_requests.remove(&id);
                    changed.notifications = self.notifications.remove(&id).is_some();
                }
                changed.devices = true;
            }
            ConnectionEvent::PairingRequested((id, name)) => {
                self.pair_requests.insert(id, name);
                changed.devices = true;
            }
            ConnectionEvent::StateUpdated((id, state)) => {
                if let Some(view) = self.devices.get_mut(&id) {
                    match state {
                        DeviceState::Battery(battery) => view.status.battery = Some(battery),
                        DeviceState::Connectivity((network, _strength)) => {
                            view.status.network = network
                        }
                    }
                    changed.devices = true;
                }
            }
            ConnectionEvent::RunCommandListReceived((id, commands)) => {
                if let Some(view) = self.devices.get_mut(&id) {
                    view.commands = commands;
                    changed.devices = true;
                }
            }
            ConnectionEvent::Mpris((id, Mpris::List { player_list, .. })) => {
                // The phone reports which players are still open, including paused ones.
                if self
                    .media
                    .get(&id)
                    .is_some_and(|media| !player_list.contains(&media.music.player))
                {
                    self.media.remove(&id);
                    changed.media = true;
                }
            }
            ConnectionEvent::Mpris((id, Mpris::Info(player))) => {
                self.update_player(id, player);
                changed.media = true;
            }
            // The engine's finished download; the phone's own (`true`) packet only announces it.
            ConnectionEvent::Mpris((
                id,
                Mpris::TransferringArt {
                    player,
                    album_art_url,
                    transferring_album_art: false,
                },
            )) => {
                changed.media = self.finish_art(id, player, album_art_url);
            }
            ConnectionEvent::FileTransferProgress(info) => {
                let update = self.apply_transfer(info.into());
                changed.notifications |= update.notifications;
                changed.transfers |= update.transfers;
            }
            ConnectionEvent::SharedTextReceived(_, ref content)
            | ConnectionEvent::SharedUrlReceived(_, ref content) => {
                use std::sync::atomic::{AtomicU64, Ordering};
                static NEXT_SHARE: AtomicU64 = AtomicU64::new(0);
                let serial = NEXT_SHARE.fetch_add(1, Ordering::Relaxed);
                let title = if matches!(event, ConnectionEvent::SharedUrlReceived(..)) {
                    "Link received from phone"
                } else {
                    "Text received from phone"
                };
                // A phone-supplied URL is data, not a request to launch a desktop app.
                changed.notifications = self
                    .add_pc_notification(Notification {
                        id: Some(format!("share-{serial}")),
                        app_name: Some("Files".into()),
                        title: Some(title.into()),
                        text: Some(content.clone()),
                        time: Some(super::now_ms().to_string()),
                        is_clearable: Some(true),
                        ..Default::default()
                    })
                    .notifications;
            }
            ConnectionEvent::Notification((id, notification)) => {
                if !self
                    .devices
                    .get(&id)
                    .is_some_and(|d| d.connected && d.paired)
                {
                    return changed;
                }
                let Some(key) = notification.id.clone() else {
                    return changed;
                };
                let list = self.notifications.entry(id).or_default();
                list.retain(|n| n.id.as_deref() != Some(key.as_str()));
                if notification.is_cancel != Some(true) {
                    list.insert(0, notification);
                    list.truncate(100);
                }
                changed.notifications = true;
            }
            ConnectionEvent::PhoneFolder {
                request_id,
                entries,
            } => {
                if let Some(open) = self.storage.as_mut()
                    && open.listing == super::Listing::Loading(request_id)
                {
                    open.listing = match entries {
                        Ok(entries) => super::Listing::Ready(entries),
                        Err(error) => super::Listing::Failed(error),
                    };
                    changed.storage = true;
                }
            }
            ConnectionEvent::NotificationIcon((id, key, path)) => {
                // Only rows still on the phone; a removed one must not come back.
                if let Some(n) = self
                    .notifications
                    .get_mut(&id)
                    .and_then(|l| l.iter_mut().find(|n| n.id.as_deref() == Some(key.as_str())))
                {
                    n.icon_path = Some(path);
                    changed.notifications = true;
                }
            }
            ConnectionEvent::SmsConversationsRequested(id, request) => {
                self.sms_requests.insert(id, request);
                changed.messages = true;
            }
            ConnectionEvent::SmsMessages((id, sms)) => {
                self.sms_requests.remove(&id);
                self.merge_messages(id, sms);
                changed.messages = true;
            }
            ConnectionEvent::ContactsReceived((id, contacts)) => {
                self.merge_contacts(id, contacts);
                changed.messages = true;
            }
            _ => {}
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::Listing;
    use kdeconnect_core::{
        device::{Device, DeviceId},
        plugins::notification::Notification,
        trust::TrustedDevice,
    };

    const PHONE: &str = "p";

    fn connected(id: &str, name: &str, state: PairState) -> ConnectionEvent {
        ConnectionEvent::Connected((
            DeviceId(id.into()),
            Device {
                name: name.into(),
                device_id: DeviceId(id.into()),
                pair_state: state,
                ..Default::default()
            },
        ))
    }

    fn battery(id: &str, level: u8) -> ConnectionEvent {
        ConnectionEvent::StateUpdated((
            DeviceId(id.into()),
            DeviceState::Battery(kdeconnect_core::device::BatteryStatus {
                level: kdeconnect_core::percent::Percent::clamped(level.into()),
                charging: true,
            }),
        ))
    }

    #[test]
    fn transfer_history_never_evicts_active_transfers() {
        use kdeconnect_core::filetransfer::TransferInfo;
        let transfer = |id: &str, state| {
            ConnectionEvent::FileTransferProgress(TransferInfo {
                transfer_id: id.into(),
                kind: kdeconnect_core::filetransfer::TransferKind::UploadToPhone(DeviceId(
                    PHONE.into(),
                )),
                filename: "file".into(),
                bytes_transferred: 0,
                total_bytes: 10,
                path: None,
                state,
            })
        };
        let mut state = AppState::default();
        state.apply(transfer("active", TransferState::Transferring));
        for i in 0..25 {
            state.apply(transfer(&i.to_string(), TransferState::Completed));
        }
        assert_eq!(state.transfers.len(), 21);
        assert_eq!(state.transfers.last().unwrap().transfer_id, "active");
        assert_eq!(
            state.transfers.last().unwrap().state,
            TransferState::Transferring
        );
        state.apply(transfer("active", TransferState::Completed));
        assert_eq!(state.transfers.len(), 20);
        assert_eq!(state.transfers[0].transfer_id, "active");
        assert!(
            state
                .transfers
                .iter()
                .all(|t| t.state == TransferState::Completed)
        );
    }

    #[test]
    fn phone_shares_are_separate_dismissible_notices() {
        let mut state = AppState::with_trusted(vec![]);
        let device = DeviceId(PHONE.into());
        let content = "https://example.org/";
        for event in [
            ConnectionEvent::SharedTextReceived(device.clone(), content.into()),
            ConnectionEvent::SharedUrlReceived(device, content.into()),
        ] {
            assert!(state.apply(event).notifications);
        }
        let [link, text] = state.pc_notifications.as_slice() else {
            panic!("expected one notice per share");
        };
        assert_eq!(link.title.as_deref(), Some("Link received from phone"));
        assert_eq!(text.title.as_deref(), Some("Text received from phone"));
        assert_eq!(link.text.as_deref(), Some(content));
        assert_ne!(link.id, text.id);
        assert_eq!(link.is_clearable, Some(true));
    }

    #[test]
    fn device_lifecycle_keeps_paired_devices_and_drops_nearby_ones() {
        let mut state = AppState::with_trusted(vec![TrustedDevice {
            id: PHONE.into(),
            name: "Pixel".into(),
            device_type: kdeconnect_core::DeviceType::Phone,
        }]);
        assert_eq!(state.paired().count(), 1);
        assert!(!state.devices[PHONE].connected);

        state.apply(connected(PHONE, "Pixel 9", PairState::Paired));
        state.apply(connected("n", "Nothing", PairState::NotPaired));
        state.apply(battery(PHONE, 82));
        state.apply(battery("ghost", 5));
        assert_eq!(state.devices[PHONE].status.battery.unwrap().level.get(), 82);
        assert_eq!(state.devices[PHONE].name, "Pixel 9");
        assert_eq!(
            state
                .nearby()
                .map(|(id, _)| id.0.as_str())
                .collect::<Vec<_>>(),
            ["n"]
        );
        assert!(!state.devices.contains_key("ghost"));

        state.apply(ConnectionEvent::PairingRequested((
            DeviceId("n".into()),
            "Nothing".into(),
        )));
        assert_eq!(state.pair_requests.len(), 1);
        state.apply(ConnectionEvent::Disconnected(DeviceId("n".into())));
        state.apply(ConnectionEvent::Disconnected(DeviceId(PHONE.into())));
        assert!(state.pair_requests.is_empty());
        assert!(!state.devices.contains_key("n"));
        assert_eq!(
            state.devices[PHONE].status,
            super::super::devices::PhoneStatus::default()
        );
    }

    #[test]
    fn notification_icons_attach_only_to_rows_still_on_the_phone() {
        let id = DeviceId(PHONE.into());
        let notification = |cancel| Notification {
            id: Some("wa:1".into()),
            is_cancel: Some(cancel),
            ..Default::default()
        };
        let icon = |path: &str| {
            ConnectionEvent::NotificationIcon((id.clone(), "wa:1".into(), path.into()))
        };
        let mut state = AppState::default();
        state.apply(connected(PHONE, "Phone", PairState::Paired));

        state.apply(ConnectionEvent::Notification((
            id.clone(),
            notification(false),
        )));
        state.apply(icon("a.png"));
        assert_eq!(
            state.notifications[PHONE][0].icon_path.as_deref(),
            Some("a.png")
        );
        state.apply(ConnectionEvent::Notification((
            id.clone(),
            notification(true),
        )));
        assert!(!state.apply(icon("b.png")).notifications);
        assert!(
            state.notifications[PHONE].is_empty(),
            "late icons do not revive rows"
        );
    }

    fn pc(id: &str) -> Notification {
        Notification {
            id: Some(id.into()),
            app_name: Some("Firefox".into()),
            ..Notification::default()
        }
    }

    #[test]
    fn the_panel_lists_phone_and_computer_notifications_together() {
        let mut state = AppState::default();
        state.notifications.insert(
            DeviceId(PHONE.into()),
            vec![Notification {
                id: Some("phone-1".into()),
                ..Notification::default()
            }],
        );
        assert!(state.add_pc_notification(pc("pc-1")).notifications);
        let ids = |device: Option<&str>| -> Vec<Option<String>> {
            state
                .panel_notifications(device)
                .into_iter()
                .map(|n| n.id)
                .collect()
        };
        assert_eq!(
            ids(Some(PHONE)),
            [Some("phone-1".into()), Some("pc-1".into())]
        );
        // No phone selected or connected: the computer's notifications still show.
        assert_eq!(ids(None), [Some("pc-1".into())]);
        assert_eq!(ids(Some("other")), [Some("pc-1".into())]);
    }

    #[test]
    fn whatsapp_prefers_android_only_for_a_recent_matching_notice() {
        let mut state = AppState::default();
        let phone = Notification {
            id: Some("phone".into()),
            app_name: Some("WhatsApp".into()),
            title: Some("Alex".into()),
            text: Some("On my way".into()),
            time: Some("100000".into()),
            request_reply_id: Some("android-reply".into()),
            ..Default::default()
        };
        let mut web = Notification {
            id: Some(format!("{}1", super::super::WHATSAPP_WEB_NOTICE)),
            time: Some("110000".into()),
            request_reply_id: None,
            ..phone.clone()
        };
        state
            .notifications
            .insert(DeviceId(PHONE.into()), vec![phone.clone()]);
        state.add_pc_notification(web.clone());
        assert_eq!(state.panel_notifications(Some(PHONE)), [phone]);
        assert_eq!(state.panel_notifications(None), [web.clone()]);
        web.text = Some("Different message".into());
        state.add_pc_notification(web.clone());
        assert_eq!(state.panel_notifications(Some(PHONE)).get(1), Some(&web));
        web.text = Some("On my way".into());
        web.time = Some("131000".into());
        state.add_pc_notification(web.clone());
        assert_eq!(state.panel_notifications(Some(PHONE)).get(1), Some(&web));
    }

    #[test]
    fn an_updated_computer_notification_replaces_its_row_and_the_list_is_capped() {
        let mut state = AppState::default();
        state.add_pc_notification(pc("pc-1"));
        state.add_pc_notification(pc("pc-1"));
        assert_eq!(state.pc_notifications.len(), 1);
        for i in 0..60 {
            state.add_pc_notification(pc(&format!("n{i}")));
        }
        assert_eq!(state.pc_notifications.len(), 50);
        assert_eq!(state.pc_notifications[0].id.as_deref(), Some("n59"));
    }

    fn folder(request_id: u64, entries: Result<Vec<&str>, &str>) -> ConnectionEvent {
        ConnectionEvent::PhoneFolder {
            request_id,
            entries: entries
                .map(|names| {
                    names
                        .into_iter()
                        .map(|name| kdeconnect_core::plugins::sftp::Entry {
                            name: name.into(),
                            path: format!("/sdcard/{name}"),
                            is_dir: true,
                            size: 0,
                            modified: None,
                        })
                        .collect()
                })
                .map_err(str::to_owned),
        }
    }

    #[test]
    fn the_storage_browser_shows_only_the_folder_on_screen() {
        let mut state = AppState::default();
        state.apply(connected(PHONE, "Pixel", PairState::Paired));
        let place = |path: &str| crate::state::Place {
            name: path.into(),
            path: path.into(),
        };
        let (_, old) = state.open_folder(PHONE, vec![place("/sdcard")]);
        let (_, current) = state.open_folder(PHONE, vec![place("/sdcard")]);
        // Neither success nor failure from the first request can change the second.
        assert!(!state.apply(folder(old, Ok(vec!["stale"]))).storage);
        assert!(!state.apply(folder(old, Err("stale"))).storage);
        assert_eq!(
            state.storage.as_ref().unwrap().listing,
            Listing::Loading(current)
        );

        state.apply(folder(current, Ok(vec!["DCIM"])));
        let Listing::Ready(entries) = &state.storage.as_ref().unwrap().listing else {
            panic!("the folder is listed");
        };
        assert_eq!(entries[0].name, "DCIM");

        let (_, current) = state.open_folder(PHONE, vec![place("/sdcard"), place("/sdcard/DCIM")]);
        state.apply(folder(current, Err("file access is off")));
        assert_eq!(
            state.storage.as_ref().unwrap().listing,
            Listing::Failed("file access is off".into())
        );

        // A disconnect closes the browser.
        let changed = state.apply(ConnectionEvent::Disconnected(DeviceId(PHONE.into())));
        assert!(changed.storage);
        assert!(state.storage.is_none());
    }
}
