use serde::{Deserialize, Serialize};
#[cfg(target_os = "linux")]
use tracing::debug;

use crate::{device::Device, protocol::PacketPayloadTransferInfo, transport::receive_payload};
#[cfg(target_os = "linux")]
use crate::{
    plugins::local_art::LocalArt,
    protocol::{DeviceFile, DevicePayload, PacketType, ProtocolPacket},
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

impl MprisPlayer {
    /// A track update without a cover clears it. A partial update leaves it alone.
    pub fn updates_album_art(&self) -> bool {
        self.title.is_some() || self.album_art_url.is_some()
    }

    /// A packet without a title is a partial update, not a track change.
    pub fn changes_track(&self, title: &str, artist: &str, album: &str) -> bool {
        self.title.as_deref().is_some_and(|next| {
            next != title
                || self.artist.as_deref().is_some_and(|next| next != artist)
                || self.album.as_deref().is_some_and(|next| next != album)
        })
    }
}

#[derive(Serialize, Deserialize, Copy, Clone, Debug, PartialEq, Eq)]
pub enum MprisLoopStatus {
    None,
    Track,
    Playlist,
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

/// Names the cached file for a remote art URL (its suffix before `.art`), so
/// each track gets its own file and apps can tell which track a file is for.
pub fn album_art_key(album_art_url: &str) -> String {
    let hash = album_art_url
        .bytes()
        .fold(0u64, |h, b| h.wrapping_mul(31).wrapping_add(b as u64));
    format!("{hash:x}")
}

/// Whether a completed download belongs to the current remote cover URL.
pub fn matches_album_art(path: &str, url: &str) -> bool {
    path.ends_with(&format!("_{}.art", album_art_key(url)))
}

/// Existing phone art for this track, if a previous connection downloaded it.
pub fn cached_album_art(
    cache: &std::path::Path,
    device_id: &str,
    player: &str,
    url: &str,
) -> Option<String> {
    if url.is_empty() {
        return None;
    }
    let path = album_art_path(cache, device_id, player, url);
    path.is_file().then(|| path.to_string_lossy().into_owned())
}

fn album_art_path(
    cache: &std::path::Path,
    device_id: &str,
    player: &str,
    url: &str,
) -> std::path::PathBuf {
    let player: String = player
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '_' })
        .collect();
    cache
        .join("album_art")
        .join(format!("{device_id}_{player}_{}.art", album_art_key(url)))
}

/// Downloads phone-sent album art (a `Mpris::TransferringArt` payload) to a
/// local cache file and returns its path. Same TLS payload-transfer protocol
/// as `ShareRequest::handle_file_request`, just a different destination.
pub async fn download_album_art(
    device: &Device,
    player: &str,
    album_art_url: &str,
    info: &PacketPayloadTransferInfo,
    cache: &std::path::Path,
    client_config: std::sync::Arc<rustls::ClientConfig>,
) -> anyhow::Result<String> {
    let dest = album_art_path(cache, &device.device_id.0, player, album_art_url);
    let dir = cache.join("album_art");
    tokio::fs::create_dir_all(&dir).await?;

    let mut remote_addr = device.address;
    remote_addr.set_port(info.port);

    // Each download owns its staging file. Only a complete download is published.
    let part = stage_album_art(&dir)?;
    receive_payload(
        client_config,
        &device.device_id,
        &remote_addr,
        &part.to_path_buf(),
        None,
        None,
    )
    .await?;
    part.persist(&dest)?;

    Ok(dest.to_string_lossy().into_owned())
}

fn stage_album_art(dir: &std::path::Path) -> std::io::Result<tempfile::TempPath> {
    Ok(tempfile::Builder::new()
        .suffix(".art.part")
        .tempfile_in(dir)?
        .into_temp_path())
}

#[test]
fn cover_downloads_own_separate_staging_paths() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("cover.art");
    let interrupted = stage_album_art(dir.path()).unwrap();
    let ready = stage_album_art(dir.path()).unwrap();
    let interrupted_path = interrupted.to_path_buf();
    assert_ne!(interrupted_path, ready.to_path_buf());
    std::fs::write(&ready, b"cover").unwrap();
    drop(interrupted);
    assert!(!interrupted_path.exists());
    assert!(!dest.exists());
    ready.persist(&dest).unwrap();
    assert_eq!(std::fs::read(dest).unwrap(), b"cover");
}

#[cfg(target_os = "linux")]
pub(crate) async fn serve_offered_art(
    device: &Device,
    request: &MprisRequest,
    art: &LocalArt,
    core_tx: tokio::sync::mpsc::UnboundedSender<crate::event::CoreEvent>,
) {
    let (Some(player_name), Some(album_art_url)) = (&request.player, &request.album_art_url) else {
        return;
    };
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
}
