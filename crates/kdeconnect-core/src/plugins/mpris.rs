use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::RwLock;
use tokio::sync::mpsc;
use tracing::debug;
use zbus::interface;

#[cfg(target_os = "linux")]
use crate::protocol::{DeviceFile, DevicePayload};
use crate::{
    device::Device,
    plugins::local_art::LocalArt,
    protocol::{PacketPayloadTransferInfo, PacketType, ProtocolPacket},
    transport::receive_payload,
};

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(untagged)]
pub enum Mpris {
    List {
        #[serde(rename = "playerList")]
        player_list: Vec<String>,
        #[serde(rename = "supportAlbumArtPayload", default)]
        supports_album_art_payload: bool,
    },
    TransferringArt {
        player: String,
        #[serde(rename = "albumArtUrl")]
        album_art_url: String,
        #[serde(rename = "transferringAlbumArt")]
        transferring_album_art: bool,
    },
    Info(MprisPlayer),
}

impl Default for Mpris {
    fn default() -> Self {
        Self::Info(MprisPlayer::default())
    }
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct MprisPlayer {
    pub player: String,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    #[serde(rename = "isPlaying")]
    pub is_playing: Option<bool>,
    #[serde(rename = "canPause")]
    pub can_pause: Option<bool>,
    #[serde(rename = "canPlay")]
    pub can_play: Option<bool>,
    #[serde(rename = "canGoNext")]
    pub can_go_next: Option<bool>,
    #[serde(rename = "canGoPrevious")]
    pub can_go_previous: Option<bool>,
    #[serde(rename = "canSeek")]
    pub can_seek: Option<bool>,
    #[serde(rename = "loopStatus")]
    pub loop_status: Option<MprisLoopStatus>,
    pub shuffle: Option<bool>,
    pub pos: Option<i32>,
    pub length: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume: Option<i32>,
    #[serde(rename = "albumArtUrl")]
    pub album_art_url: Option<String>,
    pub url: Option<String>,
}

// Local media players are read over D-Bus MPRIS, which exists only on Linux.
// Elsewhere this computer reports no players; the phone-player bridge still works.
#[cfg(target_os = "linux")]
impl MprisPlayer {
    pub fn new(player_name: Option<&str>, art: &LocalArt) -> anyhow::Result<Self> {
        match player_name {
            Some(name) => Self::from_player(&get_mpris_players(Some(name))?, art),
            None => Ok(Self::default()),
        }
    }

    /// `art` supplies the cover URL: the app's choice for this player, never the
    /// player's raw `mpris:artUrl`, so the phone shows what the window shows.
    fn from_player(player: &mpris::Player, art: &LocalArt) -> anyhow::Result<Self> {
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
        let loop_status =
            MprisLoopStatus::from(player.get_loop_status().unwrap_or(mpris::LoopStatus::None));
        let shuffle = player.get_shuffle().unwrap_or(false);
        let pos = player.get_position().map_or(0, |p| p.as_millis() as i32);

        let player_ident = player.identity().to_string();
        let album_art_url = art.url(&player_ident);

        Ok(Self {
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
}

#[derive(Serialize, Deserialize, Copy, Clone, Debug, PartialEq, Eq)]
pub enum MprisLoopStatus {
    None,
    Track,
    Playlist,
}

#[cfg(target_os = "linux")]
impl From<mpris::LoopStatus> for MprisLoopStatus {
    fn from(loop_status: mpris::LoopStatus) -> Self {
        match loop_status {
            mpris::LoopStatus::None => MprisLoopStatus::None,
            mpris::LoopStatus::Track => MprisLoopStatus::Track,
            mpris::LoopStatus::Playlist => MprisLoopStatus::Playlist,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct MprisRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub player: Option<String>,
    #[serde(rename = "requestNowPlaying", skip_serializing_if = "Option::is_none")]
    pub request_now_playing: Option<bool>,
    #[serde(rename = "requestPlayerList", skip_serializing_if = "Option::is_none")]
    pub request_player_list: Option<bool>,
    #[serde(rename = "requestVolume", skip_serializing_if = "Option::is_none")]
    pub request_volume: Option<bool>,
    #[serde(rename = "Seek", skip_serializing_if = "Option::is_none")]
    pub seek: Option<i64>,
    #[serde(rename = "setLoopStatus", skip_serializing_if = "Option::is_none")]
    pub set_loop_status: Option<MprisLoopStatus>,
    #[serde(rename = "SetPosition", skip_serializing_if = "Option::is_none")]
    pub set_position: Option<i64>,
    #[serde(rename = "setShuffle", skip_serializing_if = "Option::is_none")]
    pub set_shuffle: Option<bool>,
    #[serde(rename = "setVolume", skip_serializing_if = "Option::is_none")]
    pub set_volume: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<MprisAction>,
    #[serde(rename = "albumArtUrl", skip_serializing_if = "Option::is_none")]
    pub album_art_url: Option<String>,
}

#[derive(Serialize, Deserialize, Copy, Clone, Debug)]
pub enum MprisAction {
    Play,
    Pause,
    PlayPause,
    Stop,
    Next,
    Previous,
}

#[cfg(target_os = "linux")]
pub fn get_mpris_players(name: Option<&str>) -> anyhow::Result<mpris::Player> {
    if let Some(name) = name {
        local_players()
            .into_iter()
            .find(|p| p.identity().eq_ignore_ascii_case(name))
            .ok_or_else(|| anyhow::anyhow!("MPRIS player {name} is unavailable"))
    } else {
        Ok(mpris::PlayerFinder::new()?.find_active()?)
    }
}

#[cfg(target_os = "linux")]
pub fn get_mpris_metadata(name: Option<&str>) -> anyhow::Result<mpris::Metadata> {
    Ok(get_mpris_players(name)?.get_metadata()?)
}

#[cfg(target_os = "linux")]
fn player_volume(player: &mpris::Player) -> Option<i32> {
    player
        .get_volume()
        .ok()
        .filter(|v| v.is_finite())
        .map(|v| (v.clamp(0.0, 1.0) * 100.0).round() as i32)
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
pub fn get_all_mpris_player_names() -> Vec<String> {
    let mut names = Vec::new();
    for player in local_players() {
        let name = player.identity().to_owned();
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

#[cfg(not(target_os = "linux"))]
pub fn get_all_mpris_player_names() -> Vec<String> {
    Vec::new()
}

/// Names the cached file for a remote art URL (its suffix before `.art`), so
/// each track gets its own file and apps can tell which track a file is for.
pub fn album_art_key(album_art_url: &str) -> String {
    let hash = album_art_url
        .bytes()
        .fold(0u64, |h, b| h.wrapping_mul(31).wrapping_add(b as u64));
    format!("{hash:x}")
}

/// Existing phone art for this track, if a previous connection downloaded it.
pub fn cached_album_art(device_id: &str, player: &str, url: &str) -> Option<String> {
    if url.is_empty() {
        return None;
    }
    let sanitized_player: String = player
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '_' })
        .collect();
    let path = dirs::cache_dir()?
        .join("kdeconnect/album_art")
        .join(format!(
            "{}_{}_{}.art",
            device_id,
            sanitized_player,
            album_art_key(url)
        ));
    path.is_file().then(|| path.to_string_lossy().into_owned())
}

/// Downloads phone-sent album art (a `Mpris::TransferringArt` payload) to a
/// local cache file and returns its path. Same TLS payload-transfer protocol
/// as `ShareRequest::handle_file_request`, just a different destination.
pub async fn download_album_art(
    device: &Device,
    player: &str,
    album_art_url: &str,
    info: &PacketPayloadTransferInfo,
    client_config: std::sync::Arc<rustls::ClientConfig>,
) -> anyhow::Result<String> {
    let cache_dir = dirs::cache_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("/tmp"))
        .join("kdeconnect/album_art");
    tokio::fs::create_dir_all(&cache_dir).await?;

    let hash = album_art_key(album_art_url);
    let sanitized_player: String = player
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '_' })
        .collect();
    let dest = cache_dir.join(format!(
        "{}_{}_{}.art",
        device.device_id.0, sanitized_player, hash
    ));

    let mut remote_addr = device.address;
    remote_addr.set_port(info.port);

    // Write beside the final name, then rename: readers (`cached_album_art`, the UI)
    // must never see a half-written cover, or the player shows none.
    let part = dest.with_extension("art.part");
    if let Err(err) = receive_payload(
        client_config,
        &device.device_id,
        &remote_addr,
        &part,
        None,
        None,
    )
    .await
    {
        let _ = tokio::fs::remove_file(&part).await;
        return Err(err);
    }
    tokio::fs::rename(&part, &dest).await?;

    Ok(dest.to_string_lossy().into_owned())
}

impl MprisRequest {
    pub async fn received_packet(
        &self,
        device: &Device,
        core_tx: mpsc::UnboundedSender<crate::event::CoreEvent>,
        _art: &LocalArt,
    ) {
        debug!("mpris request received: {:?}", self);

        if self.request_player_list == Some(true) {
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
            let _ = core_tx.send(crate::event::CoreEvent::SendPacket {
                device: device.device_id.clone(),
                packet,
            });
        } else {
            #[cfg(target_os = "linux")]
            self.handle_player_request(device, core_tx, _art).await;
        }
    }

    #[cfg(target_os = "linux")]
    async fn handle_player_request(
        &self,
        device: &Device,
        core_tx: mpsc::UnboundedSender<crate::event::CoreEvent>,
        art: &LocalArt,
    ) {
        if let Some(player_name) = &self.player {
            if let Ok(player) = get_mpris_players(Some(player_name)) {
                if let Some(seek_us) = self.seek {
                    let _ = player.seek(seek_us);
                }

                if let Some(vol) = self.set_volume {
                    let _ = player.set_volume(vol.clamp(0, 100) as f64 / 100.0);
                    // Reply with the actual level even if the player emits no signal.
                    if let Some(volume) = player_volume(&player) {
                        let _ = core_tx.send(crate::event::CoreEvent::SendPacket {
                            device: device.device_id.clone(),
                            packet: ProtocolPacket::from_body(
                                PacketType::Mpris,
                                &PlayerVolume {
                                    player: player_name,
                                    volume,
                                },
                            ),
                        });
                    }
                }

                if let Some(loop_status) = self.set_loop_status {
                    let status = match loop_status {
                        MprisLoopStatus::None => mpris::LoopStatus::None,
                        MprisLoopStatus::Track => mpris::LoopStatus::Track,
                        MprisLoopStatus::Playlist => mpris::LoopStatus::Playlist,
                    };
                    let _ = player.set_loop_status(status);
                }

                if let Some(position_ms) = self.set_position
                    && let Ok(metadata) = player.get_metadata()
                    && let Some(track_id) = metadata.track_id()
                {
                    let duration = std::time::Duration::from_millis(position_ms as u64);
                    let _ = player.set_position(track_id, &duration);
                }

                if let Some(shuffle) = self.set_shuffle {
                    let _ = player.set_shuffle(shuffle);
                }

                if let Some(command) = self.action {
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

            if let Some(album_art_url) = &self.album_art_url {
                // Only the cover this player offers now. A stale URL or a path
                // the phone made up is refused.
                let Some(path) = art.file_for(player_name, album_art_url) else {
                    debug!("[mpris] refused art {album_art_url} for {player_name}: not on offer");
                    return;
                };

                if let Ok(file) = DeviceFile::open(&path).await {
                    let payload = DevicePayload::from(file);

                    let construct_packet = ProtocolPacket::from_body_with_payload(
                        PacketType::Mpris,
                        &Mpris::TransferringArt {
                            player: player_name.clone(),
                            album_art_url: album_art_url.clone(),
                            transferring_album_art: true,
                        },
                        payload.size,
                    );

                    let _ = core_tx.send(crate::event::CoreEvent::SendPaylod {
                        device: device.device_id.clone(),
                        packet: construct_packet,
                        payload: Box::new(payload.buf),
                        payload_size: payload.size,
                    });
                }
                return;
            }

            if (self.request_now_playing == Some(true) || self.request_volume == Some(true))
                && let Ok(player_info) = MprisPlayer::new(Some(player_name), art)
            {
                let construct_packet =
                    ProtocolPacket::from_body(PacketType::Mpris, &Mpris::Info(player_info));

                let _ = core_tx.send(crate::event::CoreEvent::SendPacket {
                    device: device.device_id.clone(),
                    packet: construct_packet,
                });
            }
        }
    }
}

/// Pauses local players while a call is active: send `true` when a call
/// starts, `false` when it ends. The receiver lives in the MPRIS thread.
/// Unbounded, so a send never blocks the event loop and never drops a signal.
pub type CallSignal = std::sync::mpsc::Sender<bool>;

/// Watch local media players and broadcast them; returns the call signal.
#[cfg(target_os = "linux")]
pub fn monitor_mpris(
    core_tx: mpsc::UnboundedSender<crate::event::CoreEvent>,
    art: LocalArt,
) -> CallSignal {
    let lifetime = core_tx.clone();
    let broadcast = move |packet: ProtocolPacket| {
        let _ = core_tx.send(crate::event::CoreEvent::Broadcast(packet));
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
                                    if let Ok(mpris_player) =
                                        MprisPlayer::from_player(&player, &art)
                                    {
                                        broadcast(ProtocolPacket::from_body(
                                            PacketType::Mpris,
                                            &Mpris::Info(mpris_player),
                                        ));
                                    }
                                }
                                // Push at once: the 2 s poll alone made the phone's slider
                                // jump back while the user changed volume on this computer.
                                Ok(mpris::Event::VolumeChanged(level)) if level.is_finite() => {
                                    let volume = (level.clamp(0.0, 1.0) * 100.0).round() as i32;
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
    device_id: crate::device::DeviceId,
    player_state: Arc<RwLock<MprisPlayer>>,
    core_tx: mpsc::UnboundedSender<crate::event::CoreEvent>,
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
        state.volume.unwrap_or(50) as f64 / 100.0
    }

    /// Required by MPRIS; playerctl refuses commands (volume too) without it.
    #[zbus(property)]
    async fn can_control(&self) -> bool {
        true
    }

    /// MPRIS volume is 0.0-1.0; KDE Connect's `setVolume` is 0-100.
    #[zbus(property)]
    async fn set_volume(&self, volume: f64) {
        let level = (volume.clamp(0.0, 1.0) * 100.0).round() as i32;
        let player = self.player_state.read().await.player.clone();
        self.send_request(MprisRequest {
            player: Some(player),
            set_volume: Some(i64::from(level)),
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

        let _ = self.core_tx.send(crate::event::CoreEvent::SendPacket {
            device: self.device_id.clone(),
            packet,
        });

        tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
        let player_name = self.player_state.read().await.player.clone();
        send_now_playing_request(&self.core_tx, &self.device_id, player_name);
    }
}

/// Asks the phone to send fresh now-playing info for one of its players.
fn send_now_playing_request(
    core_tx: &mpsc::UnboundedSender<crate::event::CoreEvent>,
    device_id: &crate::device::DeviceId,
    player_name: String,
) {
    let request = MprisRequest {
        player: Some(player_name),
        request_now_playing: Some(true),
        ..Default::default()
    };
    let packet = ProtocolPacket::from_body(PacketType::MprisRequest, &request);
    let _ = core_tx.send(crate::event::CoreEvent::SendPacket {
        device: device_id.clone(),
        packet,
    });
}

/// Asks the phone to transfer the album art it advertised at `album_art_url`
/// for the named player. The phone replies with a `Mpris::TransferringArt`
/// payload carrying the actual image bytes.
fn request_album_art(
    core_tx: &mpsc::UnboundedSender<crate::event::CoreEvent>,
    device_id: &crate::device::DeviceId,
    player_name: &str,
    album_art_url: &str,
) {
    let request = MprisRequest {
        player: Some(player_name.to_string()),
        album_art_url: Some(album_art_url.to_string()),
        ..Default::default()
    };
    let packet = ProtocolPacket::from_body(PacketType::MprisRequest, &request);
    let _ = core_tx.send(crate::event::CoreEvent::SendPacket {
        device: device_id.clone(),
        packet,
    });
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
    device_id: crate::device::DeviceId,
}

pub fn expose_phone_mpris(
    mut conn_rx: mpsc::UnboundedReceiver<crate::event::ConnectionEvent>,
    core_tx: mpsc::UnboundedSender<crate::event::CoreEvent>,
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
                        crate::event::ConnectionEvent::Mpris((device_id, mpris_data)) => {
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
                                        let _ = core_tx.send(crate::event::CoreEvent::SendPacket {
                                            device: device_id.clone(),
                                            packet,
                                        });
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

                                    if let Some(ref remote_art) = player_info.album_art_url
                                        && requested_art.get(&player_key) != Some(remote_art)
                                    {
                                        requested_art
                                            .insert(player_key.clone(), remote_art.clone());
                                        request_album_art(
                                            &core_tx,
                                            &device_id,
                                            &player_info.player,
                                            remote_art,
                                        );
                                    }

                                    if let Some(player_conn) = active_players.get_mut(&player_key) {
                                        let old_is_playing =
                                            player_conn.player_state.read().await.is_playing;
                                        // The phone's Info only ever carries its own remote
                                        // URL, never our locally-downloaded path — keep
                                        // whatever art we already resolved until the
                                        // TransferringArt(false) arm below replaces it.
                                        let resolved_art = player_conn
                                            .player_state
                                            .read()
                                            .await
                                            .album_art_url
                                            .clone();

                                        {
                                            let mut state = player_conn.player_state.write().await;
                                            *state = player_info.clone();
                                            state.album_art_url = resolved_art;
                                        }

                                        if old_is_playing != player_info.is_playing {
                                            let obj_server = player_conn.connection.object_server();
                                            if let Ok(iface_ref) = obj_server
                                                .interface::<_, PhoneMprisPlayer>(
                                                    "/org/mpris/MediaPlayer2",
                                                )
                                                .await
                                            {
                                                let emitter = iface_ref.signal_emitter();
                                                let iface = iface_ref.get().await;
                                                let _ =
                                                    iface.playback_status_changed(emitter).await;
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
                                    if let Some(player_conn) = active_players.get_mut(&player_key) {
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
                        crate::event::ConnectionEvent::Disconnected(device_id) => {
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
    device_id: &crate::device::DeviceId,
    player_info: &MprisPlayer,
    core_tx: mpsc::UnboundedSender<crate::event::CoreEvent>,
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

    let player_state = Arc::new(RwLock::new(player_info.clone()));

    let phone_player = PhoneMprisPlayer {
        device_id: device_id.clone(),
        player_state: player_state.clone(),
        core_tx: core_tx.clone(),
    };

    let phone_root = PhoneMprisRoot {
        device_name: player_info.player.clone(),
    };

    let conn = zbus::connection::Builder::session()?
        .name(service_name)?
        .serve_at("/org/mpris/MediaPlayer2", phone_player)?
        .serve_at("/org/mpris/MediaPlayer2", phone_root)?
        .build()
        .await?;

    Ok((conn, player_state))
}
