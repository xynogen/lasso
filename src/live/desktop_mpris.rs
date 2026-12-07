use super::Engine;
use crate::platform::Percent;
use kdeconnect_core::{
    PacketType, ProtocolPacket,
    device::DeviceId,
    event::{AppEvent, ConnectionEvent},
    plugins::mpris::{Mpris, MprisAction, MprisLoopStatus, MprisPlayer, MprisRequest},
};
use serde::Serialize;
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, RwLock as SyncRwLock},
};
use tokio::sync::{RwLock, mpsc};
use tracing::debug;
use zbus::interface;

pub(super) type ArtUrls = Arc<SyncRwLock<HashMap<String, String>>>;

/// `art` supplies the cover URL: the app's choice for this player, never the
/// player's raw `mpris:artUrl`, so the phone shows what the window shows.
fn player_info(player: &mpris::Player, art: &ArtUrls) -> anyhow::Result<MprisPlayer> {
    let metadata = player.get_metadata()?;

    let artist = metadata
        .artists()
        .map_or("Unknown Artist".to_string(), |a| a.join(", "));
    let title = metadata
        .title()
        .map_or("Unknown Title".to_string(), |t| t.to_string());
    let album = metadata
        .album_name()
        .map_or("Unknown Album".to_string(), |al| al.to_string());

    let length = metadata.length().map_or(0, |l| l.as_millis() as i32);
    let volume = player_volume(player);
    let can_pause = player.can_pause().unwrap_or(false);
    let can_play = player.can_play().unwrap_or(false);
    let can_go_next = player.can_go_next().unwrap_or(false);
    let can_go_previous = player.can_go_previous().unwrap_or(false);
    let can_seek = player.can_seek().unwrap_or(false);
    // Correctly check playback status rather than process liveness.
    let is_playing = player
        .get_playback_status()
        .map(|s| s == mpris::PlaybackStatus::Playing)
        .unwrap_or(false);
    let loop_status = match player.get_loop_status().unwrap_or(mpris::LoopStatus::None) {
        mpris::LoopStatus::None => MprisLoopStatus::None,
        mpris::LoopStatus::Track => MprisLoopStatus::Track,
        mpris::LoopStatus::Playlist => MprisLoopStatus::Playlist,
    };
    let shuffle = player.get_shuffle().unwrap_or(false);
    let pos = player.get_position().map_or(0, |p| p.as_millis() as i32);

    let player_ident = player.identity().to_string();
    let album_art_url = art
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&player_ident)
        .cloned()
        .unwrap_or_default();

    Ok(MprisPlayer {
        player: player_ident.clone(),
        title: Some(title),
        artist: Some(artist),
        album: Some(album),
        is_playing: Some(is_playing),
        can_pause: Some(can_pause),
        can_play: Some(can_play),
        can_go_next: Some(can_go_next),
        can_go_previous: Some(can_go_previous),
        can_seek: Some(can_seek),
        loop_status: Some(loop_status),
        shuffle: Some(shuffle),
        pos: Some(pos),
        length: Some(length),
        volume,
        album_art_url: Some(album_art_url),
        url: None,
    })
}
fn get_mpris_players(name: Option<&str>) -> anyhow::Result<mpris::Player> {
    if let Some(name) = name {
        local_players()
            .into_iter()
            .find(|p| p.identity().eq_ignore_ascii_case(name))
            .ok_or_else(|| anyhow::anyhow!("MPRIS player {name} is unavailable"))
    } else {
        Ok(mpris::PlayerFinder::new()?.find_active()?)
    }
}

/// The player's volume as KDE Connect's 0..=100.
fn player_volume(player: &mpris::Player) -> Option<i32> {
    player
        .get_volume()
        .ok()
        .filter(|v| v.is_finite())
        .map(|v| Percent::from_level(v).get().into())
}

#[cfg(target_os = "linux")]
fn local_players() -> Vec<mpris::Player> {
    let Ok(finder) = mpris::PlayerFinder::new() else {
        return Vec::new();
    };
    let Ok(players) = finder.iter_players() else {
        return Vec::new();
    };
    players
        .filter_map(Result::ok)
        .filter(|p| {
            !p.bus_name()
                .starts_with("org.mpris.MediaPlayer2.KDEConnect_")
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn get_all_mpris_player_names() -> Vec<String> {
    let mut names = Vec::new();
    for player in local_players() {
        let name = player.identity().to_owned();
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

pub(super) fn handle_request(
    request: &MprisRequest,
    device: &DeviceId,
    core_tx: &Engine,
    art: &ArtUrls,
) {
    if request.request_player_list == Some(true) {
        debug!("MPRIS Player list requested");
        let player_list = get_all_mpris_player_names();
        debug!("Sending player list: {:?}", player_list);
        let packet = ProtocolPacket::from_body(
            PacketType::Mpris,
            &Mpris::List {
                player_list,
                supports_album_art_payload: true,
            },
        );
        let _ = core_tx.send(AppEvent::SendPacket(device.clone(), packet));
        return;
    }
    if let Some(player_name) = &request.player {
        if let Ok(player) = get_mpris_players(Some(player_name)) {
            if let Some(seek_us) = request.seek {
                let _ = player.seek(seek_us);
            }

            if let Some(vol) = request.set_volume {
                let _ = player.set_volume(Percent::clamped(vol).level());
                // Reply with the actual level even if the player emits no signal.
                if let Some(volume) = player_volume(&player) {
                    let packet = ProtocolPacket::from_body(
                        PacketType::Mpris,
                        &PlayerVolume {
                            player: player_name,
                            volume,
                        },
                    );
                    let _ = core_tx.send(AppEvent::SendPacket(device.clone(), packet));
                }
            }

            if let Some(loop_status) = request.set_loop_status {
                let status = match loop_status {
                    MprisLoopStatus::None => mpris::LoopStatus::None,
                    MprisLoopStatus::Track => mpris::LoopStatus::Track,
                    MprisLoopStatus::Playlist => mpris::LoopStatus::Playlist,
                };
                let _ = player.set_loop_status(status);
            }

            if let Some(position_ms) = request.set_position
                && let Ok(metadata) = player.get_metadata()
                && let Some(track_id) = metadata.track_id()
            {
                let duration = std::time::Duration::from_millis(position_ms as u64);
                let _ = player.set_position(track_id, &duration);
            }

            if let Some(shuffle) = request.set_shuffle {
                let _ = player.set_shuffle(shuffle);
            }

            if let Some(command) = request.action {
                let _ = match command {
                    MprisAction::Play => player.play(),
                    MprisAction::Pause => player.pause(),
                    MprisAction::PlayPause => player.play_pause(),
                    MprisAction::Stop => player.stop(),
                    MprisAction::Next => player.next(),
                    MprisAction::Previous => player.previous(),
                };
            }
        }

        if request.album_art_url.is_none()
            && (request.request_now_playing == Some(true) || request.request_volume == Some(true))
            && let Ok(player_info) =
                get_mpris_players(Some(player_name)).and_then(|player| player_info(&player, art))
        {
            let construct_packet =
                ProtocolPacket::from_body(PacketType::Mpris, &Mpris::Info(player_info));

            let _ = core_tx.send(AppEvent::SendPacket(device.clone(), construct_packet));
        }
    }
}
/// Pauses local players while a call is active: send `true` when a call
/// starts, `false` when it ends. The receiver lives in the MPRIS thread.
/// Unbounded, so a send never blocks the event loop and never drops a signal.
pub type CallSignal = std::sync::mpsc::Sender<bool>;

/// Watch local media players and broadcast them; returns the call signal.
#[cfg(target_os = "linux")]
pub(super) fn monitor_mpris(core_tx: Engine, art: ArtUrls) -> CallSignal {
    let lifetime = core_tx.clone();
    let broadcast = move |packet: ProtocolPacket| {
        let _ = core_tx.send(AppEvent::BroadcastPacket(packet));
    };
    let (call_tx, call_rx) = std::sync::mpsc::channel::<bool>();

    tokio::task::spawn_blocking(move || {
        // Holds Player objects paused for an active call — keeping them alive
        // preserves the D-Bus connection so resume works on all players including
        // those that drop their MPRIS advertisement while paused (e.g. browsers).
        let mut paused_players: Vec<mpris::Player> = Vec::new();
        let mut known_players: Vec<String> = vec![];
        let mut watched_players: HashSet<String> = HashSet::new();
        let mut known_volumes = HashMap::new();

        while !lifetime.is_closed() {
            // Only the latest signal counts (a call may start and end within one tick).
            if let Some(call_active) = call_rx.try_iter().last() {
                if call_active {
                    paused_players.clear();
                    if let Ok(finder) = mpris::PlayerFinder::new()
                        && let Ok(players) = finder.find_all()
                    {
                        for player in players {
                            if matches!(
                                player.get_playback_status(),
                                Ok(mpris::PlaybackStatus::Playing)
                            ) {
                                let name = player.identity().to_string();
                                if player.pause().is_ok() {
                                    tracing::info!("[mpris] paused for call: {}", name);
                                    paused_players.push(player);
                                }
                            }
                        }
                    }
                } else {
                    for player in &paused_players {
                        let name = player.identity().to_string();
                        let _ = player.play().or_else(|_| player.play_pause());
                        tracing::info!("[mpris] resumed after call: {}", name);
                    }
                    paused_players.clear();
                }
            }
            let players = local_players();
            let mut current_names = Vec::new();
            let mut volumes = HashMap::new();
            for player in &players {
                let name = player.identity();
                if !volumes.contains_key(name) {
                    current_names.push(name.to_owned());
                    volumes.insert(name.to_owned(), player_volume(player));
                }
            }
            // Some players do not emit a volume-change signal. Read back the real value
            // on the existing player discovery tick, independently of track changes.
            let updates = volume_updates(&known_volumes, &volumes);
            known_volumes = volumes;

            if current_names != known_players {
                tracing::info!("MPRIS player list changed: {:?}", current_names);

                // Push the updated list to all connected devices.
                broadcast(ProtocolPacket::from_body(
                    PacketType::Mpris,
                    &Mpris::List {
                        player_list: current_names.clone(),
                        supports_album_art_payload: true,
                    },
                ));

                // Spawn a watcher only for players that are NEW this cycle.
                for name in &current_names {
                    if watched_players.contains(name) {
                        continue;
                    }
                    watched_players.insert(name.clone());

                    let name = name.clone();
                    let broadcast = broadcast.clone();
                    let lifetime = lifetime.clone();
                    let art = art.clone();
                    tokio::task::spawn_blocking(move || {
                        let Ok(player) = get_mpris_players(Some(&name)) else {
                            return;
                        };
                        let events = match player.events() {
                            Ok(e) => e,
                            Err(e) => {
                                tracing::error!("Failed to get events for {}: {}", name, e);
                                return;
                            }
                        };
                        for event in events {
                            if lifetime.is_closed() {
                                break;
                            }
                            match event {
                                Ok(mpris::Event::Playing)
                                | Ok(mpris::Event::Paused)
                                | Ok(mpris::Event::Stopped)
                                | Ok(mpris::Event::TrackChanged(_))
                                | Ok(mpris::Event::Seeked { .. }) => {
                                    if let Ok(mpris_player) = player_info(&player, &art) {
                                        broadcast(ProtocolPacket::from_body(
                                            PacketType::Mpris,
                                            &Mpris::Info(mpris_player),
                                        ));
                                    }
                                }
                                // Push at once: the 2 s poll alone made the phone's slider
                                // jump back while the user changed volume on this computer.
                                Ok(mpris::Event::VolumeChanged(level)) if level.is_finite() => {
                                    let volume = i32::from(Percent::from_level(level).get());
                                    broadcast(ProtocolPacket::from_body(
                                        PacketType::Mpris,
                                        &PlayerVolume {
                                            player: &name,
                                            volume,
                                        },
                                    ));
                                }
                                Err(e) => {
                                    tracing::warn!("MPRIS event error for {}: {}", name, e);
                                    break;
                                }
                                _ => {}
                            }
                        }
                        tracing::info!("MPRIS watcher exited for player: {}", name);
                        // The supervisor loop will detect the player is gone on
                        // its next poll and remove it from known_players, which
                        // will allow a fresh watcher if it restarts.
                    });
                }

                known_players = current_names;
                // Clean up watched set for players that have gone away.
                watched_players.retain(|p| known_players.contains(p));
            }

            for packet in updates {
                broadcast(packet);
            }
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
    });
    call_tx
}

/// A volume-only `kdeconnect.mpris` update for one player.
#[cfg(target_os = "linux")]
#[derive(Serialize)]
struct PlayerVolume<'a> {
    player: &'a str,
    volume: i32,
}

#[cfg(target_os = "linux")]
fn volume_updates(
    previous: &HashMap<String, Option<i32>>,
    current: &HashMap<String, Option<i32>>,
) -> Vec<ProtocolPacket> {
    current
        .iter()
        .filter_map(|(player, volume)| {
            // New players get their starting value through Android's requestVolume.
            let old = previous.get(player)?;
            let volume = volume.filter(|v| Some(*v) != *old)?;
            Some(ProtocolPacket::from_body(
                PacketType::Mpris,
                &PlayerVolume { player, volume },
            ))
        })
        .collect()
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn player_volume_updates_without_a_track_change() {
    let before = HashMap::from([("Firefox".into(), Some(55))]);
    assert!(volume_updates(&HashMap::new(), &before).is_empty());
    assert!(volume_updates(&before, &before).is_empty());
    let after = HashMap::from([("Firefox".into(), Some(0)), ("Other".into(), Some(80))]);
    let updates = volume_updates(&before, &after);
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].packet_type, PacketType::Mpris);
    assert_eq!(
        updates[0].body,
        serde_json::json!({ "player": "Firefox", "volume": 0 })
    );
}

// ============================================================================
// D-Bus MPRIS Proxy - Exposes phone media players to desktop media controls
// ============================================================================

struct PhoneMprisPlayer {
    device_id: DeviceId,
    player_state: Arc<RwLock<MprisPlayer>>,
    core_tx: Engine,
}

fn action_request(player: String, action: MprisAction) -> MprisRequest {
    MprisRequest {
        player: Some(player),
        action: Some(action),
        ..Default::default()
    }
}

#[interface(name = "org.mpris.MediaPlayer2.Player")]
impl PhoneMprisPlayer {
    async fn play(&self, #[zbus(signal_emitter)] emitter: zbus::object_server::SignalEmitter<'_>) {
        let mut state = self.player_state.write().await;
        let is_playing = state.is_playing.unwrap_or(false);
        let action = if is_playing {
            MprisAction::Pause
        } else {
            MprisAction::Play
        };

        state.is_playing = Some(!is_playing);
        let request = action_request(state.player.clone(), action);
        drop(state);

        let _ = self.playback_status_changed(&emitter).await;
        self.send_request(request).await;
    }

    async fn pause(&self, #[zbus(signal_emitter)] emitter: zbus::object_server::SignalEmitter<'_>) {
        let mut state = self.player_state.write().await;
        state.is_playing = Some(false);
        let request = action_request(state.player.clone(), MprisAction::Pause);
        drop(state);

        let _ = self.playback_status_changed(&emitter).await;
        self.send_request(request).await;
    }

    async fn play_pause(
        &self,
        #[zbus(signal_emitter)] emitter: zbus::object_server::SignalEmitter<'_>,
    ) {
        let mut state = self.player_state.write().await;
        let is_playing = state.is_playing.unwrap_or(false);
        state.is_playing = Some(!is_playing);
        let request = action_request(state.player.clone(), MprisAction::PlayPause);
        drop(state);

        let _ = self.playback_status_changed(&emitter).await;
        self.send_request(request).await;
    }

    async fn next(&self) {
        let state = self.player_state.read().await;
        let request = action_request(state.player.clone(), MprisAction::Next);
        drop(state);
        self.send_request(request).await;
    }

    async fn previous(&self) {
        let state = self.player_state.read().await;
        let request = action_request(state.player.clone(), MprisAction::Previous);
        drop(state);
        self.send_request(request).await;
    }

    async fn stop(&self) {
        let state = self.player_state.read().await;
        let request = action_request(state.player.clone(), MprisAction::Stop);
        drop(state);
        self.send_request(request).await;
    }

    #[zbus(property)]
    async fn playback_status(&self) -> String {
        let state = self.player_state.read().await;
        if state.is_playing.unwrap_or(false) {
            "Playing".to_string()
        } else {
            "Paused".to_string()
        }
    }

    #[zbus(property)]
    async fn metadata(&self) -> HashMap<String, zbus::zvariant::Value<'static>> {
        let state = self.player_state.read().await;
        let mut metadata = HashMap::new();

        if let Some(ref title) = state.title {
            metadata.insert(
                "xesam:title".to_string(),
                zbus::zvariant::Value::new(title.clone()),
            );
        }
        if let Some(ref artist) = state.artist {
            metadata.insert(
                "xesam:artist".to_string(),
                zbus::zvariant::Value::new(vec![artist.clone()]),
            );
        }
        if let Some(ref album) = state.album {
            metadata.insert(
                "xesam:album".to_string(),
                zbus::zvariant::Value::new(album.clone()),
            );
        }
        if let Some(length) = state.length {
            metadata.insert(
                "mpris:length".to_string(),
                zbus::zvariant::Value::new(length as i64 * 1000),
            );
        }
        if let Some(ref art_path) = state.album_art_url {
            let uri = if art_path.starts_with("file://") {
                art_path.clone()
            } else {
                format!("file://{}", art_path)
            };
            metadata.insert("mpris:artUrl".to_string(), zbus::zvariant::Value::new(uri));
        }

        metadata
    }

    #[zbus(property)]
    async fn can_play(&self) -> bool {
        let state = self.player_state.read().await;
        state.can_play.unwrap_or(true)
    }

    #[zbus(property)]
    async fn can_pause(&self) -> bool {
        let state = self.player_state.read().await;
        state.can_pause.unwrap_or(true)
    }

    #[zbus(property)]
    async fn can_go_next(&self) -> bool {
        let state = self.player_state.read().await;
        state.can_go_next.unwrap_or(true)
    }

    #[zbus(property)]
    async fn can_go_previous(&self) -> bool {
        let state = self.player_state.read().await;
        state.can_go_previous.unwrap_or(true)
    }

    #[zbus(property)]
    async fn volume(&self) -> f64 {
        let state = self.player_state.read().await;
        Percent::clamped(state.volume.unwrap_or(50).into()).level()
    }

    /// Required by MPRIS; playerctl refuses commands (volume too) without it.
    #[zbus(property)]
    async fn can_control(&self) -> bool {
        true
    }

    /// MPRIS volume is 0.0-1.0; KDE Connect's `setVolume` is 0-100.
    #[zbus(property)]
    async fn set_volume(&self, volume: f64) {
        let level = Percent::from_level(volume);
        let player = self.player_state.read().await.player.clone();
        self.send_request(MprisRequest {
            player: Some(player),
            set_volume: Some(level.get().into()),
            ..Default::default()
        })
        .await;
    }

    #[zbus(property)]
    async fn position(&self) -> i64 {
        let state = self.player_state.read().await;
        state.pos.unwrap_or(0) as i64 * 1000
    }
}

impl PhoneMprisPlayer {
    async fn send_request(&self, request: MprisRequest) {
        let packet = ProtocolPacket::from_body(PacketType::MprisRequest, &request);

        let _ = self
            .core_tx
            .send(AppEvent::SendPacket(self.device_id.clone(), packet));

        tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
        let player_name = self.player_state.read().await.player.clone();
        send_now_playing_request(&self.core_tx, &self.device_id, player_name);
    }
}

/// Asks the phone to send fresh now-playing info for one of its players.
fn send_now_playing_request(core_tx: &Engine, device_id: &DeviceId, player_name: String) {
    let request = MprisRequest {
        player: Some(player_name),
        request_now_playing: Some(true),
        ..Default::default()
    };
    let packet = ProtocolPacket::from_body(PacketType::MprisRequest, &request);
    let _ = core_tx.send(AppEvent::SendPacket(device_id.clone(), packet));
}

/// Asks the phone to transfer the album art it advertised at `album_art_url`
/// for the named player. The phone replies with a `Mpris::TransferringArt`
/// payload carrying the actual image bytes.
fn request_album_art(
    core_tx: &Engine,
    device_id: &DeviceId,
    player_name: &str,
    album_art_url: &str,
) {
    let request = MprisRequest {
        player: Some(player_name.to_string()),
        album_art_url: Some(album_art_url.to_string()),
        ..Default::default()
    };
    let packet = ProtocolPacket::from_body(PacketType::MprisRequest, &request);
    let _ = core_tx.send(AppEvent::SendPacket(device_id.clone(), packet));
}

struct PhoneMprisRoot {
    device_name: String,
}

#[interface(name = "org.mpris.MediaPlayer2")]
impl PhoneMprisRoot {
    async fn raise(&self) {}

    async fn quit(&self) {}

    #[zbus(property)]
    async fn identity(&self) -> String {
        format!("KDE Connect - {}", self.device_name)
    }

    #[zbus(property)]
    async fn can_raise(&self) -> bool {
        false
    }

    #[zbus(property)]
    async fn can_quit(&self) -> bool {
        false
    }

    #[zbus(property)]
    async fn has_track_list(&self) -> bool {
        false
    }
}

struct PhonePlayerConnection {
    connection: zbus::Connection,
    player_state: Arc<RwLock<MprisPlayer>>,
    device_id: DeviceId,
}

pub(super) fn expose_phone_mpris(
    mut conn_rx: mpsc::UnboundedReceiver<ConnectionEvent>,
    core_tx: Engine,
) {
    tokio::spawn(async move {
        // Keyed by "{device_id}_{player_name}". Stores the connection AND the
        // device_id directly so we never need to parse it back out of the key.
        let mut active_players: HashMap<String, PhonePlayerConnection> = HashMap::new();
        // Tracks the last remote albumArtUrl we already asked each player to
        // transfer, so a repeated now-playing update doesn't re-trigger a
        // download for art we already have.
        let mut requested_art: HashMap<String, String> = HashMap::new();
        // No polling: the phone pushes now-playing on every change, and apps tick
        // the position locally between updates.

        while let Some(event) = conn_rx.recv().await {
            {
                {
                    match event {
                        ConnectionEvent::Mpris((device_id, mpris_data)) => {
                            match mpris_data {
                                // Phone sent its player list — request now-playing for each.
                                Mpris::List { player_list, .. } => {
                                    tracing::info!(
                                        "Phone player list from {}: {:?}",
                                        device_id.0,
                                        player_list
                                    );
                                    for player_name in &player_list {
                                        let request = MprisRequest {
                                            player: Some(player_name.clone()),
                                            request_now_playing: Some(true),
                                            request_volume: Some(true),
                                            ..Default::default()
                                        };
                                        let packet = ProtocolPacket::from_body(
                                            PacketType::MprisRequest,
                                            &request,
                                        );
                                        let _ = core_tx
                                            .send(AppEvent::SendPacket(device_id.clone(), packet));
                                    }

                                    // The phone's list is authoritative — drop any player for
                                    // this device that's no longer on it (app closed). Dropping
                                    // the PhonePlayerConnection closes its dedicated D-Bus
                                    // connection, which releases the bus name so the card
                                    // disappears on the applet's next poll.
                                    let still_present: HashSet<String> = player_list
                                        .iter()
                                        .map(|name| format!("{}_{}", device_id.0, name))
                                        .collect();
                                    let prefix = format!("{}_", device_id.0);
                                    active_players.retain(|key, conn| {
                                        conn.device_id != device_id
                                            || !key.starts_with(&prefix)
                                            || still_present.contains(key)
                                    });
                                    requested_art.retain(|key, _| {
                                        !key.starts_with(&prefix) || still_present.contains(key)
                                    });
                                }
                                // Phone sent state for one of its players — register or update.
                                Mpris::Info(player_info) => {
                                    let player_key =
                                        format!("{}_{}", device_id.0, player_info.player);

                                    let remote_art = player_info
                                        .album_art_url
                                        .as_ref()
                                        .filter(|url| !url.is_empty());
                                    let art_changed = requested_art.get(&player_key) != remote_art
                                        && player_info.updates_album_art();
                                    if art_changed {
                                        if let Some(url) = remote_art {
                                            requested_art.insert(player_key.clone(), url.clone());
                                            request_album_art(
                                                &core_tx,
                                                &device_id,
                                                &player_info.player,
                                                url,
                                            );
                                        } else {
                                            requested_art.remove(&player_key);
                                        }
                                    }

                                    if let Some(player_conn) = active_players.get_mut(&player_key) {
                                        let (playback_changed, metadata_changed) = {
                                            let mut state = player_conn.player_state.write().await;
                                            let track_changed = player_info.changes_track(
                                                state.title.as_deref().unwrap_or_default(),
                                                state.artist.as_deref().unwrap_or_default(),
                                                state.album.as_deref().unwrap_or_default(),
                                            );
                                            let playback_changed =
                                                player_info.is_playing.is_some_and(|playing| {
                                                    Some(playing) != state.is_playing
                                                });
                                            if track_changed {
                                                state.artist = None;
                                                state.album = None;
                                                state.pos = None;
                                                state.length = None;
                                                state.url = None;
                                            }
                                            if art_changed {
                                                state.album_art_url = None;
                                            }
                                            let metadata_changed = track_changed
                                                || art_changed
                                                || player_info.artist.as_ref().is_some_and(|a| {
                                                    Some(a) != state.artist.as_ref()
                                                })
                                                || player_info.album.as_ref().is_some_and(|a| {
                                                    Some(a) != state.album.as_ref()
                                                })
                                                || player_info.url.as_ref().is_some_and(|url| {
                                                    Some(url) != state.url.as_ref()
                                                })
                                                || player_info.length.is_some_and(|length| {
                                                    Some(length) != state.length
                                                });
                                            if let Some(title) = player_info.title {
                                                state.title = Some(title);
                                            }
                                            if let Some(artist) = player_info.artist {
                                                state.artist = Some(artist);
                                            }
                                            if let Some(album) = player_info.album {
                                                state.album = Some(album);
                                            }
                                            if let Some(url) = player_info.url {
                                                state.url = Some(url);
                                            }
                                            state.length = player_info.length.or(state.length);
                                            state.pos = player_info.pos.or(state.pos);
                                            state.is_playing =
                                                player_info.is_playing.or(state.is_playing);
                                            state.can_pause =
                                                player_info.can_pause.or(state.can_pause);
                                            state.can_play =
                                                player_info.can_play.or(state.can_play);
                                            state.can_go_next =
                                                player_info.can_go_next.or(state.can_go_next);
                                            state.can_go_previous = player_info
                                                .can_go_previous
                                                .or(state.can_go_previous);
                                            state.can_seek =
                                                player_info.can_seek.or(state.can_seek);
                                            state.volume = player_info.volume.or(state.volume);
                                            state.shuffle = player_info.shuffle.or(state.shuffle);
                                            state.loop_status =
                                                player_info.loop_status.or(state.loop_status);
                                            (playback_changed, metadata_changed)
                                        };
                                        if metadata_changed || playback_changed {
                                            let obj_server = player_conn.connection.object_server();
                                            if let Ok(iface_ref) = obj_server
                                                .interface::<_, PhoneMprisPlayer>(
                                                    "/org/mpris/MediaPlayer2",
                                                )
                                                .await
                                            {
                                                let emitter = iface_ref.signal_emitter();
                                                let iface = iface_ref.get().await;
                                                if metadata_changed {
                                                    let _ = iface.metadata_changed(emitter).await;
                                                }
                                                if playback_changed {
                                                    let _ = iface
                                                        .playback_status_changed(emitter)
                                                        .await;
                                                }
                                            }
                                        }

                                        tracing::debug!(
                                            "Updated phone MPRIS player: {}",
                                            player_key
                                        );
                                    // The desktop media-control bridge needs a D-Bus session bus (Linux).
                                    } else if cfg!(target_os = "linux") {
                                        match register_phone_player(
                                            &device_id,
                                            &player_info,
                                            core_tx.clone(),
                                        )
                                        .await
                                        {
                                            Ok((conn, state)) => {
                                                tracing::info!(
                                                    "✓ Registered D-Bus MPRIS for phone player: {}",
                                                    player_key
                                                );
                                                active_players.insert(
                                                    player_key.clone(),
                                                    PhonePlayerConnection {
                                                        connection: conn,
                                                        player_state: state,
                                                        device_id: device_id.clone(),
                                                    },
                                                );
                                            }
                                            Err(e) => {
                                                tracing::error!(
                                                    "✗ Failed to register D-Bus MPRIS: {}",
                                                    e
                                                );
                                            }
                                        }
                                    }
                                }
                                // Our own download task finished — apply the resolved
                                // local art path and notify any D-Bus MPRIS clients.
                                Mpris::TransferringArt {
                                    player,
                                    album_art_url,
                                    transferring_album_art: false,
                                } => {
                                    let player_key = format!("{}_{}", device_id.0, player);
                                    if requested_art.get(&player_key).is_some_and(|url| {
                                        kdeconnect_core::plugins::mpris::matches_album_art(
                                            &album_art_url,
                                            url,
                                        )
                                    }) && let Some(player_conn) =
                                        active_players.get_mut(&player_key)
                                    {
                                        {
                                            let mut state = player_conn.player_state.write().await;
                                            state.album_art_url = Some(album_art_url.clone());
                                        }
                                        let obj_server = player_conn.connection.object_server();
                                        if let Ok(iface_ref) = obj_server
                                            .interface::<_, PhoneMprisPlayer>(
                                                "/org/mpris/MediaPlayer2",
                                            )
                                            .await
                                        {
                                            let emitter = iface_ref.signal_emitter();
                                            let iface = iface_ref.get().await;
                                            let _ = iface.metadata_changed(emitter).await;
                                        }
                                        tracing::debug!(
                                            "Album art ready for {}: {}",
                                            player_key,
                                            album_art_url
                                        );
                                    }
                                }
                                _ => {}
                            }
                        }
                        ConnectionEvent::Disconnected(device_id) => {
                            active_players.retain(|_, conn| conn.device_id != device_id);
                            // A new connection must fetch art again even for the same URL.
                            requested_art
                                .retain(|key, _| !key.starts_with(&format!("{}_", device_id.0)));
                            tracing::info!(
                                "Removed MPRIS players for disconnected device: {}",
                                device_id.0
                            );
                        }
                        _ => {}
                    }
                }
            }
        }
    });
}

async fn register_phone_player(
    device_id: &DeviceId,
    player_info: &MprisPlayer,
    core_tx: Engine,
) -> anyhow::Result<(zbus::Connection, Arc<RwLock<MprisPlayer>>)> {
    let sanitized_player = player_info
        .player
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '_' })
        .collect::<String>();
    let service_name = format!(
        "org.mpris.MediaPlayer2.KDEConnect_{}_{}",
        device_id.0.replace("-", "_"),
        sanitized_player
    );

    let phone_root = PhoneMprisRoot {
        device_name: player_info.player.clone(),
    };
    let mut player_info = player_info.clone();
    player_info.album_art_url = None;
    let player_state = Arc::new(RwLock::new(player_info));

    let phone_player = PhoneMprisPlayer {
        device_id: device_id.clone(),
        player_state: player_state.clone(),
        core_tx: core_tx.clone(),
    };

    let conn = zbus::connection::Builder::session()?
        .name(service_name)?
        .serve_at("/org/mpris/MediaPlayer2", phone_player)?
        .serve_at("/org/mpris/MediaPlayer2", phone_root)?
        .build()
        .await?;

    Ok((conn, player_state))
}

pub(super) async fn handle_event(
    event: &ConnectionEvent,
    engine: &Engine,
    covers: &ArtUrls,
    calls: &CallSignal,
) {
    match event {
        ConnectionEvent::MprisRequested(device, request) => {
            let (device, request, engine, covers) = (
                device.clone(),
                request.clone(),
                engine.clone(),
                covers.clone(),
            );
            if let Err(error) = tokio::task::spawn_blocking(move || {
                handle_request(&request, &device, &engine, &covers)
            })
            .await
            {
                tracing::warn!(%error, "could not handle MPRIS request");
            }
        }
        ConnectionEvent::LocalArtChanged(player, url) => {
            covers
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(player.clone(), url.clone());
            let (player, engine, covers) = (player.clone(), engine.clone(), covers.clone());
            tokio::task::spawn_blocking(move || {
                if let Ok(info) = get_mpris_players(Some(&player))
                    .and_then(|player| player_info(&player, &covers))
                {
                    let _ = engine.send(AppEvent::BroadcastPacket(ProtocolPacket::from_body(
                        PacketType::Mpris,
                        &Mpris::Info(info),
                    )));
                }
            });
        }
        ConnectionEvent::TelephonyReceived(_, _, call) => {
            if call.is_cancel == Some(true) {
                let _ = calls.send(false);
            } else if matches!(call.event.as_deref(), Some("ringing" | "talking")) {
                let _ = calls.send(true);
            }
        }
        _ => {}
    }
}
