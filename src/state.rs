//! App state fed by engine events, independent of Slint.
//! The UI adapter turns this into models; tests drive it directly.

use std::collections::{BTreeMap, HashMap};

use kdeconnect_core::{
    device::{DeviceId, DeviceState, PairState},
    event::{ConnectionEvent, RemoteCommand},
    filetransfer::TransferInfo,
    plugins::{
        mpris::{Mpris, MprisLoopStatus},
        notification::Notification,
        sms::SmsMessage,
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
    /// SMS/MMS per device, then per thread, oldest first.
    pub messages: BTreeMap<String, BTreeMap<i64, Vec<SmsMessage>>>,
    /// Contact names per device, keyed by `phone_key`.
    pub contacts: BTreeMap<String, HashMap<String, String>>,
    /// (device, thread) -> date of the newest message opened in Lasso. Reads
    /// done here do not reach the phone, so its `read` flag stays 0.
    pub seen: HashMap<(String, i64), i64>,
    /// (device, thread) -> history page state, set when Lasso asks the phone for it.
    pub history: HashMap<(String, i64), History>,
}

/// Messages per history request (`numberToRequest`).
pub const SMS_PAGE: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum History {
    /// Asked the phone; skeleton rows show until the reply.
    Loading,
    /// `more`: the last page was full, so older messages may exist.
    Loaded { more: bool },
}

/// What changed, so the adapter refreshes only what it must.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Changed {
    pub devices: bool,
    pub media: bool,
    pub transfers: bool,
    pub notifications: bool,
    pub messages: bool,
}

impl Changed {
    pub fn all() -> Self {
        Self {
            devices: true,
            media: true,
            transfers: true,
            notifications: true,
            messages: true,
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
                let media = self.media.entry(id.0.clone()).or_default();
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
                    media.art_path = kdeconnect_core::plugins::mpris::cached_album_art(
                        &id.0,
                        &media.player,
                        &url,
                    )
                    .unwrap_or_default();
                    media.art_url = url;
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
                let threads = self.messages.entry(id.0.clone()).or_default();
                let mut touched: Vec<(i64, usize)> = Vec::new();
                for message in sms.messages {
                    let thread = threads.entry(message.thread_id).or_default();
                    match touched.iter_mut().find(|(t, _)| *t == message.thread_id) {
                        Some((_, n)) => *n += 1,
                        None => touched.push((message.thread_id, 1)),
                    }
                    // SMS and MMS ids come from separate tables, so the date is part of the key.
                    match thread
                        .iter_mut()
                        .find(|m| m.id == message.id && m.date == message.date)
                    {
                        Some(old) => *old = message,
                        None => thread.push(message),
                    }
                }
                for (thread, count) in touched {
                    if let Some(list) = threads.get_mut(&thread) {
                        list.sort_by_key(|m| m.date);
                    }
                    // ponytail: a new incoming SMS during a request also ends Loading; the next page click retries.
                    if let Some(h) = self.history.get_mut(&(id.0.clone(), thread))
                        && *h == History::Loading
                    {
                        *h = History::Loaded {
                            more: count >= SMS_PAGE,
                        };
                    }
                }
                changed.messages = true;
            }
            ConnectionEvent::ContactsReceived((id, contacts)) => {
                let book = self.contacts.entry(id.0).or_default();
                for (number, name) in contacts {
                    let key = phone_key(&number);
                    if !key.is_empty() {
                        book.insert(key, name);
                    }
                }
                changed.messages = true;
            }
            _ => {}
        }
        changed
    }

    /// Contact name for a phone number, matched on its last digits.
    pub fn contact_name(&self, device: &str, number: &str) -> Option<&str> {
        let key = phone_key(number);
        if key.is_empty() {
            return None;
        }
        self.contacts.get(device)?.get(&key).map(String::as_str)
    }

    /// Received messages the phone marks unread and Lasso has not shown.
    pub fn unread(&self, device: &str, thread: i64) -> usize {
        let seen = self
            .seen
            .get(&(device.to_owned(), thread))
            .copied()
            .unwrap_or(i64::MIN);
        self.messages
            .get(device)
            .and_then(|threads| threads.get(&thread))
            .map_or(0, |list| {
                list.iter()
                    .filter(|m| m.message_type == SMS_INBOX && m.read == 0 && m.date > seen)
                    .count()
            })
    }

    pub fn unread_total(&self, device: &str) -> usize {
        self.messages.get(device).map_or(0, |threads| {
            threads.keys().map(|t| self.unread(device, *t)).sum()
        })
    }

    /// Ask for a thread's newest page once; `None` when it is loading or loaded.
    pub fn open_history(&mut self, device: &str, thread: i64) -> Option<serde_json::Value> {
        let key = (device.to_owned(), thread);
        if self.history.contains_key(&key) {
            return None;
        }
        self.history.insert(key, History::Loading);
        Some(serde_json::json!({ "threadID": thread, "numberToRequest": SMS_PAGE }))
    }

    /// Ask for the page before the oldest message held; `None` unless more may exist.
    pub fn older_history(&mut self, device: &str, thread: i64) -> Option<serde_json::Value> {
        let key = (device.to_owned(), thread);
        if self.history.get(&key) != Some(&History::Loaded { more: true }) {
            return None;
        }
        let oldest = self.messages.get(device)?.get(&thread)?.first()?.date;
        self.history.insert(key, History::Loading);
        // Android returns messages dated at or before the start, newest first.
        Some(serde_json::json!({
            "threadID": thread,
            "rangeStartTimestamp": oldest - 1,
            "numberToRequest": SMS_PAGE,
        }))
    }

    /// Mark a thread read up to its newest message. True when that changed anything.
    pub fn mark_read(&mut self, device: &str, thread: i64) -> bool {
        let unread = self.unread(device, thread);
        let newest = self
            .messages
            .get(device)
            .and_then(|threads| threads.get(&thread))
            .and_then(|list| list.last())
            .map(|m| m.date);
        if let Some(newest) = newest {
            self.seen.insert((device.to_owned(), thread), newest);
        }
        unread > 0
    }

    pub fn device_id(&self, id: &str) -> Option<DeviceId> {
        self.devices
            .contains_key(id)
            .then(|| DeviceId(id.to_owned()))
    }
}

/// Android `Telephony.Sms.MESSAGE_TYPE_INBOX`; 2 is sent.
pub const SMS_INBOX: i32 = 1;

/// Match key for a phone number: its last 9 digits, so "+62 812-3456-7890"
/// and "081234567890" meet. Short codes keep all their digits.
pub fn phone_key(number: &str) -> String {
    let digits: Vec<char> = number.chars().filter(char::is_ascii_digit).collect();
    digits[digits.len().saturating_sub(9)..].iter().collect()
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

    fn sms(id: i64, thread: i64, date: i64, inbox: bool, read: i32) -> SmsMessage {
        SmsMessage {
            id,
            addresses: Vec::new(),
            attachments: Vec::new(),
            body: format!("m{id}"),
            date,
            message_type: if inbox { SMS_INBOX } else { 2 },
            read,
            thread_id: thread,
            sub_id: None,
            event: None,
        }
    }

    #[test]
    fn sms_threads_merge_sort_and_count_unread() {
        let mut state = AppState::default();
        let batch = |messages| {
            ConnectionEvent::SmsMessages((
                DeviceId("p".into()),
                kdeconnect_core::plugins::sms::SmsMessages {
                    messages,
                    version: Some(2),
                },
            ))
        };
        let changed = state.apply(batch(vec![
            sms(2, 7, 200, true, 0),
            sms(1, 7, 100, false, 1),
        ]));
        assert!(changed.messages);
        // A resend of message 2 replaces it; a new one appends in date order.
        state.apply(batch(vec![
            sms(2, 7, 200, true, 1),
            sms(3, 7, 300, true, 0),
        ]));
        let thread = &state.messages["p"][&7];
        assert_eq!(thread.iter().map(|m| m.id).collect::<Vec<_>>(), [1, 2, 3]);
        assert_eq!(
            state.unread("p", 7),
            1,
            "sent and read messages do not count"
        );
        assert_eq!(state.unread_total("p"), 1);
        assert!(state.mark_read("p", 7));
        assert_eq!(state.unread("p", 7), 0);
        assert!(!state.mark_read("p", 7), "nothing left to mark");
    }

    #[test]
    fn history_loads_on_demand_in_pages() {
        let mut state = AppState::default();
        let reply = |messages| {
            ConnectionEvent::SmsMessages((
                DeviceId("p".into()),
                kdeconnect_core::plugins::sms::SmsMessages {
                    messages,
                    version: Some(2),
                },
            ))
        };
        // The conversation list gives one message; nothing is requested yet.
        state.apply(reply(vec![sms(900, 7, 9_000, true, 1)]));
        assert_eq!(state.older_history("p", 7), None);
        let first = state.open_history("p", 7).expect("first open asks");
        assert_eq!(
            first,
            serde_json::json!({ "threadID": 7, "numberToRequest": 50 })
        );
        assert_eq!(state.open_history("p", 7), None, "asked once");
        assert_eq!(state.history[&("p".into(), 7)], History::Loading);
        state.apply(reply(
            (0..50).map(|i| sms(i, 7, 1_000 + i, true, 1)).collect(),
        ));
        assert_eq!(
            state.history[&("p".into(), 7)],
            History::Loaded { more: true }
        );
        let older = state.older_history("p", 7).expect("full page: more");
        assert_eq!(older["rangeStartTimestamp"], 999);
        state.apply(reply((50..60).map(|i| sms(i, 7, i, true, 1)).collect()));
        assert_eq!(
            state.history[&("p".into(), 7)],
            History::Loaded { more: false }
        );
        assert_eq!(state.older_history("p", 7), None, "short page: no more");
        assert_eq!(state.messages["p"][&7].len(), 61);
    }

    #[test]
    fn cached_art_appears_with_track_and_stale_art_does_not_win() {
        let device = "cache-test-device";
        let player = "Music Player";
        let url = "file:///phone/album-one.jpg";
        let path = std::env::var_os("XDG_CACHE_HOME")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                std::env::var_os("HOME")
                    .map(std::path::PathBuf::from)
                    .unwrap()
                    .join(".cache")
            })
            .join("kdeconnect/album_art")
            .join(format!(
                "{}_Music_Player_{}.art",
                device,
                kdeconnect_core::plugins::mpris::album_art_key(url)
            ));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"cached art").unwrap();
        let mut state = AppState::default();
        let info = |url: &str| {
            ConnectionEvent::Mpris((
                DeviceId(device.into()),
                Mpris::Info(kdeconnect_core::plugins::mpris::MprisPlayer {
                    player: player.into(),
                    title: Some("Track".into()),
                    album_art_url: Some(url.into()),
                    ..Default::default()
                }),
            ))
        };
        state.apply(info(url));
        assert_eq!(state.media[device].art_path, path.to_string_lossy());
        state.apply(info("file:///phone/album-two.jpg"));
        assert!(state.media[device].art_path.is_empty());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn contacts_match_on_last_digits() {
        assert_eq!(phone_key("+62 812-3456-7890"), phone_key("081234567890"));
        assert_eq!(phone_key("3636"), "3636");
        assert_eq!(phone_key("Telkomsel"), "");
        let mut state = AppState::default();
        state.apply(ConnectionEvent::ContactsReceived((
            DeviceId("p".into()),
            HashMap::from([("0812-3456-7890".into(), "Ana".into())]),
        )));
        assert_eq!(state.contact_name("p", "+6281234567890"), Some("Ana"));
        assert_eq!(state.contact_name("p", "Telkomsel"), None);
        assert_eq!(state.contact_name("q", "+6281234567890"), None);
    }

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
    fn notification_icons_attach_only_to_live_rows_and_hashes_are_checked() {
        use kdeconnect_core::plugins::notification::{Notification, icon_cache_path};
        let id = DeviceId("p".into());
        assert!(icon_cache_path(&id, "0A1b2C").is_some());
        for bad in ["", "../x", "a/b", "zz", &"a".repeat(65)] {
            assert!(icon_cache_path(&id, bad).is_none(), "{bad}");
        }

        let mut state = AppState::default();
        let n = |cancel| Notification {
            id: Some("wa:1".into()),
            is_cancel: Some(cancel),
            ..Default::default()
        };
        let icon = |path: &str| {
            ConnectionEvent::NotificationIcon((id.clone(), "wa:1".into(), path.into()))
        };
        state.apply(ConnectionEvent::Notification((id.clone(), n(false))));
        state.apply(icon("a.png"));
        assert_eq!(
            state.notifications["p"][0].icon_path.as_deref(),
            Some("a.png")
        );
        state.apply(ConnectionEvent::Notification((id.clone(), n(true))));
        assert!(!state.apply(icon("b.png")).notifications);
        assert!(
            state.notifications["p"].is_empty(),
            "a late icon must not revive a removed row"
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
