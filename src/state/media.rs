use kdeconnect_core::{
    device::DeviceId,
    plugins::mpris::{MprisLoopStatus, MprisPlayer},
};

use super::{AppState, now_ms};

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
    pub volume: Option<i32>,
    /// `None` when the player does not report shuffle.
    pub shuffle: Option<bool>,
    /// `None` when the player does not report repeat.
    pub loop_status: Option<MprisLoopStatus>,
    /// The phone's name for the track art (`albumArtUrl`); empty when it has none.
    pub art_url: String,
    /// Local copy of that art; empty until the download finishes.
    pub art_path: String,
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

pub(crate) fn media_cache_dir() -> std::path::PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("kdeconnect")
}

impl AppState {
    pub(super) fn update_player(&mut self, id: DeviceId, player: MprisPlayer) {
        self.update_player_with_cache(id, player, |device, player, url| {
            kdeconnect_core::plugins::mpris::cached_album_art(
                &media_cache_dir(),
                device,
                player,
                url,
            )
        });
    }

    /// `cached_art` finds a finished download; tests pass a fake cache.
    pub(super) fn update_player_with_cache(
        &mut self,
        id: DeviceId,
        player: MprisPlayer,
        cached_art: impl FnOnce(&str, &str, &str) -> Option<String>,
    ) {
        let volume = player.volume.map(|value| value.clamp(0, 100));
        if volume.is_some()
            && player.title.is_none()
            && player.pos.is_none()
            && player.is_playing.is_none()
            && player.album_art_url.is_none()
        {
            // A volume-only packet can arrive before the track, or for a different player.
            let media = self.media.entry(id.0).or_insert_with(|| Media {
                player: player.player.clone(),
                ..Media::default()
            });
            if media.player == player.player {
                media.volume = volume;
            }
            return;
        }
        let media = self.media.entry(id.0.clone()).or_default();
        if media.player != player.player {
            *media = Media::default();
        }
        media.player = player.player;
        media.title = player.title.unwrap_or_default();
        media.artist = player.artist.unwrap_or_default();
        media.album = player.album.unwrap_or_default();
        media.playing = player.is_playing.unwrap_or(false);
        media.can_seek = player.can_seek.unwrap_or(false);
        media.position_ms = player.pos.map_or(0, i64::from);
        media.position_at_ms = now_ms();
        media.length_ms = player.length.map_or(0, i64::from);
        media.volume = volume.or(media.volume);
        media.shuffle = player.shuffle.or(media.shuffle);
        media.loop_status = player.loop_status.or(media.loop_status);
        if let Some(url) = player.album_art_url
            && url != media.art_url
        {
            media.art_path = cached_art(&id.0, &media.player, &url).unwrap_or_default();
            media.art_url = url;
        }
    }

    pub(super) fn finish_art(
        &mut self,
        id: DeviceId,
        player: String,
        album_art_url: String,
    ) -> bool {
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
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PHONE: &str = "p";

    #[test]
    fn volume_updates_preserve_the_current_track_and_seek() {
        let mut state = AppState::default();
        let id = DeviceId(PHONE.into());
        let volume = |player: &str, level| MprisPlayer {
            player: player.into(),
            volume: Some(level),
            ..Default::default()
        };
        state.update_player(id.clone(), volume("Music", 65));
        state.update_player_with_cache(
            id.clone(),
            MprisPlayer {
                player: "Music".into(),
                title: Some("Track".into()),
                pos: Some(4200),
                album_art_url: Some("content://cover".into()),
                ..Default::default()
            },
            |_, _, _| Some("cover.png".into()),
        );
        let mut expected = state.media[PHONE].clone();
        assert_eq!(expected.volume, Some(65));
        state.update_player(id.clone(), volume("Other", 90));
        assert_eq!(state.media[PHONE], expected);
        state.update_player(id, volume("Music", 0));
        expected.volume = Some(0);
        assert_eq!(state.media[PHONE], expected);
    }

    #[test]
    fn track_uses_cached_art_only_for_the_current_url() {
        const ART: &str = "content://art/one";
        let track = |url: &str| MprisPlayer {
            player: "Music Player".into(),
            title: Some("Track".into()),
            album_art_url: Some(url.into()),
            ..Default::default()
        };
        let cached = |device: &str, player: &str, url: &str| {
            assert_eq!((device, player), (PHONE, "Music Player"));
            (url == ART).then(|| "cached-art.png".to_owned())
        };
        let mut state = AppState::default();

        state.update_player_with_cache(DeviceId(PHONE.into()), track(ART), cached);
        assert_eq!(state.media[PHONE].art_path, "cached-art.png");
        state.update_player_with_cache(DeviceId(PHONE.into()), track("content://art/two"), cached);
        assert!(state.media[PHONE].art_path.is_empty());
    }

    #[test]
    fn media_position_follows_the_local_clock() {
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
            10_000
        );
    }
}
