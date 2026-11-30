//! App state fed by engine events, independent of Slint.
//! The UI adapter turns this into models; tests drive it directly.

use std::collections::BTreeMap;

use kdeconnect_core::{
    device::{DeviceId, DeviceState, PairState},
    event::{ConnectionEvent, RemoteCommand},
    filetransfer::TransferInfo,
    plugins::{
        mpris::{Mpris, MprisLoopStatus},
        notification::Notification,
    },
    trust::TrustedDevice,
};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DeviceView {
    pub id: String,
    pub name: String,
    pub device_type: String,
    pub paired: bool,
    pub connected: bool,
    /// Percent, `None` until the phone reports it.
    pub battery: Option<u8>,
    pub charging: bool,
    pub network: String,
    pub commands: Vec<RemoteCommand>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Media {
    pub player: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub playing: bool,
    pub can_seek: bool,
    pub position_ms: i64,
    /// `now_ms()` when the phone reported `position_ms`.
    pub position_at_ms: i64,
    pub length_ms: i64,
    pub volume: i32,
    /// `None` when the player does not report shuffle.
    pub shuffle: Option<bool>,
    /// `None` when the player does not report repeat.
    pub loop_status: Option<MprisLoopStatus>,
    /// The phone's name for the track art (`albumArtUrl`); empty when it has none.
    pub art_url: String,
    /// Local copy of that art; empty until the download finishes.
    pub art_path: String,
}

#[derive(Debug, Default)]
pub struct AppState {
    /// Paired devices first, then nearby ones; ordered by name within a group.
    pub devices: BTreeMap<String, DeviceView>,
    pub pair_requests: BTreeMap<String, String>,
    pub media: BTreeMap<String, Media>,
    pub transfers: Vec<TransferInfo>,
    /// Phone notifications per device, newest first.
    pub notifications: BTreeMap<String, Vec<Notification>>,
}

/// What changed, so the adapter refreshes only what it must.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Changed {
    pub devices: bool,
    pub media: bool,
    pub transfers: bool,
    pub notifications: bool,
}

impl Changed {
    pub fn all() -> Self {
        Self {
            devices: true,
            media: true,
            transfers: true,
            notifications: true,
        }
    }
}

impl AppState {
    /// Seed with paired devices from `trusted_devices`, shown offline until they connect.
    pub fn with_trusted(trusted: Vec<TrustedDevice>) -> Self {
        let mut state = Self::default();
        for t in trusted {
            state.devices.insert(
                t.id.clone(),
                DeviceView {
                    id: t.id,
                    name: t.name,
                    device_type: t.device_type,
                    paired: true,
                    ..Default::default()
                },
            );
        }
        state
    }

    pub fn paired(&self) -> impl Iterator<Item = &DeviceView> {
        let mut list: Vec<_> = self.devices.values().filter(|d| d.paired).collect();
        list.sort_by(|a, b| {
            b.connected
                .cmp(&a.connected)
                .then_with(|| a.name.cmp(&b.name))
        });
        list.into_iter()
    }

    pub fn nearby(&self) -> impl Iterator<Item = &DeviceView> {
        let mut list: Vec<_> = self
            .devices
            .values()
            .filter(|d| !d.paired && d.connected)
            .collect();
        list.sort_by(|a, b| a.name.cmp(&b.name));
        list.into_iter()
    }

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
                let media = self.media.entry(id.0).or_default();
                media.player = player.player;
                media.title = player.title.unwrap_or_default();
                media.artist = player.artist.unwrap_or_default();
                media.album = player.album.unwrap_or_default();
                media.playing = player.is_playing.unwrap_or(false);
                media.can_seek = player.can_seek.unwrap_or(false);
                media.position_ms = player.pos.map_or(0, i64::from);
                media.position_at_ms = now_ms();
                media.length_ms = player.length.map_or(0, i64::from);
                media.volume = player.volume.unwrap_or(media.volume);
                media.shuffle = player.shuffle.or(media.shuffle);
                media.loop_status = player.loop_status.or(media.loop_status);
                if let Some(url) = player.album_art_url
                    && url != media.art_url
                {
                    // New track: the old picture is wrong, the engine fetches the new one.
                    media.art_url = url;
                    media.art_path.clear();
                }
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
                if let Some(media) = self.media.get_mut(&id.0)
                    && media.player == player
                    && !media.art_url.is_empty()
                    // A slow download for a track already skipped must not win.
                    && album_art_url.ends_with(&format!(
                        "_{}.art",
                        kdeconnect_core::plugins::mpris::album_art_key(&media.art_url)
                    ))
                {
                    media.art_path = album_art_url;
                    changed.media = true;
                }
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
            _ => {}
        }
        changed
    }

    pub fn device_id(&self, id: &str) -> Option<DeviceId> {
        self.devices
            .contains_key(id)
            .then(|| DeviceId(id.to_owned()))
    }
}

impl Media {
    /// Position at `now`: the phone reports it only on changes, so add the
    /// time played since then.
    pub fn position_at(&self, now: i64) -> i64 {
        let played = if self.playing {
            (now - self.position_at_ms).max(0)
        } else {
            0
        };
        let position = self.position_ms + played;
        if self.length_ms > 0 {
            position.min(self.length_ms)
        } else {
            position
        }
    }
}

/// "192.168.1.20" or "192.168.1.20:1716" from the Connect dialog. Port 1716
/// (KDE Connect's) when none is given. Host names are not resolved.
pub fn parse_address(text: &str) -> Result<std::net::SocketAddr, String> {
    let text = text.trim();
    if let Ok(addr) = text.parse::<std::net::SocketAddr>() {
        return Ok(addr);
    }
    text.parse::<std::net::IpAddr>()
        .map(|ip| std::net::SocketAddr::new(ip, 1716))
        .map_err(|_| format!("\"{text}\" is not an IP address, for example 192.168.1.20"))
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// "Now", "5 min ago", "3 h ago", "2 d ago" from epoch milliseconds.
pub fn relative_time(at_ms: Option<i64>, now_ms: i64) -> String {
    let Some(at) = at_ms else {
        return String::new();
    };
    let minutes = (now_ms - at).max(0) / 60_000;
    match minutes {
        0 => "Now".into(),
        1..=59 => format!("{minutes} min ago"),
        60..=1439 => format!("{} h ago", minutes / 60),
        _ => format!("{} d ago", minutes / 1440),
    }
}

/// "1.2 MB", base 1000 like file managers.
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1000.0 && unit < UNITS.len() - 1 {
        size /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{size:.1} {}", UNITS[unit])
    }
}

/// Local path from a `file://` URI, or `None` for other schemes.
pub fn file_uri_to_path(uri: &str) -> Option<std::path::PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let bytes = rest.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = rest.get(i + 1..i + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt as _;
        Some(std::ffi::OsString::from_vec(out).into())
    }
    #[cfg(not(unix))]
    {
        String::from_utf8(out).ok().map(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kdeconnect_core::device::Device;

    fn device(id: &str, name: &str, state: PairState) -> (DeviceId, Device) {
        let device = Device {
            name: name.into(),
            device_id: DeviceId(id.into()),
            pair_state: state,
            ..Default::default()
        };
        (DeviceId(id.into()), device)
    }

    #[test]
    fn device_lifecycle_and_battery_are_per_device() {
        let mut state = AppState::with_trusted(vec![TrustedDevice {
            id: "p".into(),
            name: "Pixel".into(),
            device_type: "phone".into(),
        }]);
        assert_eq!(state.paired().count(), 1);
        assert!(!state.devices["p"].connected);

        state.apply(ConnectionEvent::Connected(device(
            "p",
            "Pixel 9",
            PairState::Paired,
        )));
        state.apply(ConnectionEvent::Connected(device(
            "n",
            "Nothing",
            PairState::NotPaired,
        )));
        state.apply(ConnectionEvent::StateUpdated((
            DeviceId("p".into()),
            DeviceState::Battery {
                level: 82,
                charging: false,
            },
        )));
        state.apply(ConnectionEvent::StateUpdated((
            DeviceId("ghost".into()),
            DeviceState::Battery {
                level: 5,
                charging: false,
            },
        )));
        assert_eq!(state.devices["p"].battery, Some(82));
        assert_eq!(state.devices["p"].name, "Pixel 9");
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
        state.apply(ConnectionEvent::Disconnected(DeviceId("p".into())));
        assert!(state.pair_requests.is_empty());
        assert!(
            !state.devices.contains_key("n"),
            "unpaired devices leave when they disconnect"
        );
        assert_eq!(
            state.devices["p"].battery, None,
            "paired devices stay, without stale battery"
        );
    }

    #[test]
    fn formats_sizes_and_file_uris() {
        let media = Media {
            playing: true,
            position_ms: 10_000,
            position_at_ms: 1_000,
            length_ms: 60_000,
            ..Default::default()
        };
        assert_eq!(media.position_at(4_500), 13_500);
        assert_eq!(media.position_at(500), 10_000, "clock skew does not rewind");
        assert_eq!(media.position_at(100_000), 60_000, "stops at the end");
        assert_eq!(
            Media {
                playing: false,
                ..media
            }
            .position_at(9_000),
            10_000,
            "paused stays"
        );
        assert_eq!(
            parse_address(" 192.168.1.20 ").map(|a| a.to_string()),
            Ok("192.168.1.20:1716".into())
        );
        assert_eq!(parse_address("10.0.0.5:1717").map(|a| a.port()), Ok(1717));
        assert_eq!(
            parse_address("[fe80::1]:1716").map(|a| a.is_ipv6()),
            Ok(true)
        );
        assert!(parse_address("phone.local").is_err());
        assert!(parse_address("").is_err());
        assert!(parse_address("1.2.3.4:99999").is_err());
        assert_eq!(relative_time(None, 0), "");
        assert_eq!(relative_time(Some(1_000), 30_000), "Now");
        assert_eq!(relative_time(Some(0), 15 * 60_000), "15 min ago");
        assert_eq!(relative_time(Some(0), 3 * 3_600_000), "3 h ago");
        assert_eq!(
            relative_time(Some(10), 0),
            "Now",
            "clock skew is not negative"
        );
        assert_eq!(human_size(820), "820 B");
        assert_eq!(human_size(2_100_000), "2.1 MB");
        assert_eq!(
            file_uri_to_path("file:///home/a/My%20File.pdf").as_deref(),
            Some(std::path::Path::new("/home/a/My File.pdf"))
        );
        assert_eq!(file_uri_to_path("https://x"), None);
    }
}
