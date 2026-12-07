use std::{num::NonZeroU64, path::PathBuf};

use kdeconnect_core::{
    device::DeviceId,
    plugins::mpris::{MprisLoopStatus, MprisPlayer},
};

use super::{AppState, now_ms};
use crate::platform::Percent;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Media {
    pub player: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub playing: bool,
    /// The phone accepts a seek. Use `can_seek()`, which also needs a known length.
    pub seekable: bool,
    pub position_ms: u64,
    /// `now_ms()` when the phone reported `position_ms`.
    pub position_at_ms: i64,
    /// `None` when the phone does not say.
    pub length_ms: Option<NonZeroU64>,
    pub volume: Option<Percent>,
    /// `None` when the player does not report shuffle.
    pub shuffle: Option<bool>,
    /// `None` when the player does not report repeat.
    pub loop_status: Option<MprisLoopStatus>,
    /// The phone's name for the track art (`albumArtUrl`).
    pub art_url: Option<String>,
    /// Local copy of that art, once the download finishes.
    pub art_path: Option<PathBuf>,
}

impl Media {
    /// Position at `now`: the phone reports it only on changes, so add the
    /// time played since then.
    pub fn position_at(&self, now: i64) -> u64 {
        let played = if self.playing {
            u64::try_from(now - self.position_at_ms).unwrap_or(0)
        } else {
            0
        };
        let position = self.position_ms.saturating_add(played);
        self.length_ms
            .map_or(position, |length| position.min(length.get()))
    }

    pub fn can_seek(&self) -> bool {
        crate::platform::can_seek(self.seekable, self.length_ms)
    }
}

/// Shorter tracks (notification sounds, voice clips) do not take over the media bar.
const MIN_MEDIA_MS: u64 = 5_000;

/// A track worth showing in the media bar: it has a title and is not a short clip.
/// An unknown length counts as long enough, as for a live stream.
pub fn shows_in_bar(title: &str, length_ms: Option<NonZeroU64>) -> bool {
    !title.is_empty() && length_ms.is_none_or(|ms| ms.get() >= MIN_MEDIA_MS)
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
        let media = self.media.entry(id.clone()).or_default();
        if media.player != player.player {
            // A partial update for a different player must not replace the current track.
            if !media.player.is_empty() && player.title.is_none() {
                return;
            }
            *media = Media::default();
        }
        let updates_art = player.updates_album_art();
        let new_track = player.changes_track(&media.title, &media.artist, &media.album);
        if new_track {
            media.artist.clear();
            media.album.clear();
            media.position_ms = 0;
            media.length_ms = None;
        }
        media.player = player.player;
        if let Some(title) = player.title {
            media.title = title;
        }
        if let Some(artist) = player.artist {
            media.artist = artist;
        }
        if let Some(album) = player.album {
            media.album = album;
        }
        let now = now_ms();
        if let Some(position) = player.pos {
            media.position_ms = u64::try_from(position).unwrap_or(0);
            media.position_at_ms = now;
        } else if new_track {
            media.position_at_ms = now;
        } else if player
            .is_playing
            .is_some_and(|playing| playing != media.playing)
        {
            media.position_ms = media.position_at(now);
            media.position_at_ms = now;
        }
        if let Some(playing) = player.is_playing {
            media.playing = playing;
        }
        if let Some(seekable) = player.can_seek {
            media.seekable = seekable;
        }
        if let Some(length) = player.length {
            media.length_ms = u64::try_from(length).ok().and_then(NonZeroU64::new);
        }
        media.volume = player
            .volume
            .map(|value| Percent::clamped(value.into()))
            .or(media.volume);
        media.shuffle = player.shuffle.or(media.shuffle);
        media.loop_status = player.loop_status.or(media.loop_status);
        let art_url = player.album_art_url.filter(|url| !url.is_empty());
        if updates_art && media.art_url != art_url {
            media.art_path = art_url
                .as_deref()
                .and_then(|url| cached_art(&id.0, &media.player, url))
                .map(PathBuf::from);
            media.art_url = art_url;
        }
    }

    pub(super) fn finish_art(
        &mut self,
        id: DeviceId,
        player: String,
        album_art_url: String,
    ) -> bool {
        if let Some(media) = self.media.get_mut(&id)
            && media.player == player
            && let Some(art_url) = &media.art_url
            // A slow download for a track already skipped must not win.
            && kdeconnect_core::plugins::mpris::matches_album_art(&album_art_url, art_url)
        {
            media.art_path = Some(album_art_url.into());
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
                length: Some(60_000),
                can_seek: Some(true),
                ..Default::default()
            },
            |_, _, _| Some("cover.png".into()),
        );
        let mut expected = state.media[PHONE].clone();
        assert_eq!(expected.volume, Some(Percent::clamped(65)));
        state.update_player(id.clone(), volume("Other", 90));
        assert_eq!(state.media[PHONE], expected);
        state.update_player(id.clone(), volume("Music", 0));
        expected.volume = Some(Percent::clamped(0));
        assert_eq!(state.media[PHONE], expected);
        state.update_player(
            id.clone(),
            MprisPlayer {
                player: "Other".into(),
                pos: Some(500),
                ..Default::default()
            },
        );
        assert_eq!(state.media[PHONE], expected);
        state.update_player(
            id.clone(),
            MprisPlayer {
                player: "Music".into(),
                pos: Some(5_000),
                is_playing: Some(true),
                ..Default::default()
            },
        );
        expected.position_ms = 5_000;
        expected.position_at_ms = state.media[PHONE].position_at_ms;
        expected.playing = true;
        assert_eq!(state.media[PHONE], expected);
        assert!(state.media[PHONE].can_seek());
        state.update_player(
            id,
            MprisPlayer {
                player: "Music".into(),
                title: Some("Next".into()),
                ..Default::default()
            },
        );
        assert_eq!(state.media[PHONE].position_ms, 0);
        assert_eq!(state.media[PHONE].length_ms, None);
        assert_eq!(state.media[PHONE].art_path, None);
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
        assert_eq!(state.media[PHONE].art_path, Some("cached-art.png".into()));
        let mut no_cover = track("");
        no_cover.album_art_url = None;
        no_cover.title = Some("Next track".into());
        state.update_player_with_cache(DeviceId(PHONE.into()), no_cover, cached);
        assert_eq!(state.media[PHONE].art_url, None);
        assert_eq!(state.media[PHONE].art_path, None);
        assert!(!state.finish_art(
            DeviceId(PHONE.into()),
            "Music Player".into(),
            format!(
                "cover_{}.art",
                kdeconnect_core::plugins::mpris::album_art_key(ART)
            )
        ));
        state.update_player_with_cache(DeviceId(PHONE.into()), track(ART), cached);
        state.update_player_with_cache(DeviceId(PHONE.into()), track("content://art/two"), cached);
        assert_eq!(state.media[PHONE].art_path, None);
    }

    #[test]
    fn media_position_follows_the_local_clock() {
        let media = Media {
            playing: true,
            position_ms: 10_000,
            position_at_ms: 1_000,
            length_ms: NonZeroU64::new(60_000),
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
