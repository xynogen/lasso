use kdeconnect_core::{
    device::{DeviceState, PairState},
    event::ConnectionEvent,
    plugins::mpris::Mpris,
};

use super::{AppState, Changed};

impl AppState {
    pub fn apply(&mut self, event: ConnectionEvent) -> Changed {
        let mut changed = Changed::default();
        match event {
            ConnectionEvent::Connected((id, device))
            | ConnectionEvent::DevicePaired((id, device)) => {
                let view = self.devices.entry(id.0.clone()).or_default();
                view.id = id.0;
                view.name = device.name;
                view.device_type = device.device_type;
                view.paired = device.pair_state == PairState::Paired;
                view.connected = true;
                changed.devices = true;
            }
            ConnectionEvent::Disconnected(id) => {
                let paired = self.devices.get(&id.0).is_some_and(|d| d.paired);
                if paired {
                    if let Some(view) = self.devices.get_mut(&id.0) {
                        view.connected = false;
                        view.battery = None;
                        view.network.clear();
                    }
                } else {
                    self.devices.remove(&id.0);
                }
                self.pair_requests.remove(&id.0);
                changed.media = self.media.remove(&id.0).is_some();
                // The phone resends its notifications on reconnect.
                changed.notifications = self.notifications.remove(&id.0).is_some();
                // A request in flight dies with the connection; ask again after reconnect.
                self.history.retain(|(device, _), _| *device != id.0);
                changed.devices = true;
            }
            ConnectionEvent::PairStateChanged((id, state)) => {
                if let Some(view) = self.devices.get_mut(&id.0) {
                    view.paired = state == PairState::Paired;
                }
                if state != PairState::Requested {
                    self.pair_requests.remove(&id.0);
                }
                changed.devices = true;
            }
            ConnectionEvent::PairingRequested((id, name)) => {
                self.pair_requests.insert(id.0, name);
                changed.devices = true;
            }
            ConnectionEvent::StateUpdated((id, state)) => {
                if let Some(view) = self.devices.get_mut(&id.0) {
                    match state {
                        DeviceState::Battery { level, charging } => {
                            view.battery = Some(level.min(100));
                            view.charging = charging;
                        }
                        DeviceState::Connectivity((network, _strength)) => view.network = network,
                    }
                    changed.devices = true;
                }
            }
            ConnectionEvent::RunCommandListReceived((id, commands)) => {
                if let Some(view) = self.devices.get_mut(&id.0) {
                    view.commands = commands;
                    changed.devices = true;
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
                match self
                    .transfers
                    .iter_mut()
                    .find(|t| t.transfer_id == info.transfer_id)
                {
                    Some(existing) => *existing = info,
                    None => self.transfers.insert(0, info),
                }
                self.transfers.truncate(20);
                changed.transfers = true;
            }
            ConnectionEvent::Notification((id, notification)) => {
                let Some(key) = notification.id.clone() else {
                    return changed;
                };
                let list = self.notifications.entry(id.0).or_default();
                list.retain(|n| n.id.as_deref() != Some(key.as_str()));
                if notification.is_cancel != Some(true) {
                    list.insert(0, notification);
                    list.truncate(100);
                }
                changed.notifications = true;
            }
            ConnectionEvent::NotificationIcon((id, key, path)) => {
                // Only rows still on the phone; a removed one must not come back.
                if let Some(n) = self
                    .notifications
                    .get_mut(&id.0)
                    .and_then(|l| l.iter_mut().find(|n| n.id.as_deref() == Some(key.as_str())))
                {
                    n.icon_path = Some(path);
                    changed.notifications = true;
                }
            }
            ConnectionEvent::SmsMessages((id, sms)) => {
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
    use kdeconnect_core::{
        device::{Device, DeviceId},
        plugins::notification::{Notification, icon_cache_path},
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
            DeviceState::Battery {
                level,
                charging: false,
            },
        ))
    }

    #[test]
    fn device_lifecycle_keeps_paired_devices_and_drops_nearby_ones() {
        let mut state = AppState::with_trusted(vec![TrustedDevice {
            id: PHONE.into(),
            name: "Pixel".into(),
            device_type: "phone".into(),
        }]);
        assert_eq!(state.paired().count(), 1);
        assert!(!state.devices[PHONE].connected);

        state.apply(connected(PHONE, "Pixel 9", PairState::Paired));
        state.apply(connected("n", "Nothing", PairState::NotPaired));
        state.apply(battery(PHONE, 82));
        state.apply(battery("ghost", 5));
        assert_eq!(state.devices[PHONE].battery, Some(82));
        assert_eq!(state.devices[PHONE].name, "Pixel 9");
        assert_eq!(
            state.nearby().map(|d| d.id.as_str()).collect::<Vec<_>>(),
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
        assert_eq!(state.devices[PHONE].battery, None, "no stale battery");
    }

    #[test]
    fn notification_icons_attach_only_to_rows_still_on_the_phone() {
        let id = DeviceId(PHONE.into());
        assert!(icon_cache_path(&id, "0A1b2C").is_some());
        for bad in ["", "../x", "a/b", "zz", &"a".repeat(65)] {
            assert!(icon_cache_path(&id, bad).is_none(), "{bad}");
        }

        let notification = |cancel| Notification {
            id: Some("wa:1".into()),
            is_cancel: Some(cancel),
            ..Default::default()
        };
        let icon = |path: &str| {
            ConnectionEvent::NotificationIcon((id.clone(), "wa:1".into(), path.into()))
        };
        let mut state = AppState::default();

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
}
