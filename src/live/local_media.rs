//! The media source for players on this computer (MPRIS over D-Bus, Linux only).
//!
//! The engine also registers the phone's players on D-Bus (`KDEConnect_…`); those
//! belong to the phone's own source, so they are skipped here.

use std::sync::{Arc, Mutex};

use slint::ComponentHandle;

use super::{
    art::{CoverImage, Covers},
    bar::{MediaSource, Now},
};
use crate::ui::MainWindow;

#[derive(Debug, Clone, PartialEq, Default)]
struct Track {
    bus: String,
    title: String,
    artist: String,
    /// Artist, or the player's name when the track has none.
    subtitle: String,
    playing: bool,
}

/// The player to show: a playing one first, else the first with a track.
fn pick(tracks: &[Track]) -> Option<usize> {
    tracks
        .iter()
        .enumerate()
        .filter(|(_, t)| !t.title.is_empty() && !t.bus.contains("KDEConnect_"))
        .min_by_key(|(_, t)| !t.playing)
        .map(|(i, _)| i)
}

/// What to publish given the players read now and what is `shown`: `Some(new)` on a
/// change, `None` when nothing changed. Takes the players as a parameter so tests need no D-Bus.
#[cfg(any(target_os = "linux", test))]
fn changed(tracks: &[Track], shown: &mut Option<Track>) -> Option<Option<Track>> {
    let now = pick(tracks).and_then(|i| tracks.get(i)).cloned();
    (now != *shown).then(|| {
        shown.clone_from(&now);
        now
    })
}

#[derive(Clone, Copy)]
enum Act {
    Previous,
    PlayPause,
    Next,
}

pub(super) struct ComputerSource {
    /// The track now playing. Written by the poll thread.
    track: Arc<Mutex<Option<Track>>>,
    covers: Arc<Covers>,
    image: CoverImage,
}

impl ComputerSource {
    pub(super) fn new(ui: &MainWindow, covers: Arc<Covers>) -> Self {
        let track = Arc::<Mutex<Option<Track>>>::default();
        #[cfg(target_os = "linux")]
        linux::poll(ui.as_weak(), track.clone());
        #[cfg(not(target_os = "linux"))]
        let _ = ui; // No MPRIS here: this source stays empty and the bar hides.
        Self {
            track,
            covers,
            image: CoverImage::default(),
        }
    }
}

impl MediaSource for ComputerSource {
    fn now(&self) -> Option<Now> {
        let track = self.track.lock().ok()?.clone()?;
        let (art, tint) = self.image.of(&self.covers, &track.artist, &track.title);
        Some(Now {
            title: track.title,
            subtitle: track.subtitle,
            playing: track.playing,
            on_phone: false,
            art,
            tint,
        })
    }

    fn previous(&self) {
        control(Act::Previous);
    }

    fn play_pause(&self) {
        control(Act::PlayPause);
    }

    fn next(&self) {
        control(Act::Next);
    }
}

#[cfg(target_os = "linux")]
use linux::control;

/// No MPRIS here: nothing to control.
#[cfg(not(target_os = "linux"))]
fn control(_: Act) {}

#[cfg(target_os = "linux")]
mod linux {
    use std::{
        sync::{Arc, Mutex},
        time::Duration,
    };

    use slint::Weak;

    use super::{Act, MainWindow, Track, changed, pick};
    use crate::live::bar;

    fn track(player: &mpris::Player) -> Track {
        let meta = player.get_metadata().ok();
        let title = meta.as_ref().and_then(|m| m.title()).unwrap_or_default();
        let artist = meta
            .as_ref()
            .and_then(|m| m.artists())
            .map(|a| a.join(", "))
            .unwrap_or_default();
        Track {
            bus: player.bus_name().into(),
            title: title.into(),
            artist: artist.clone(),
            subtitle: if artist.is_empty() {
                player.identity().into()
            } else {
                artist
            },
            playing: matches!(
                player.get_playback_status(),
                Ok(mpris::PlaybackStatus::Playing)
            ),
        }
    }

    fn players() -> Vec<mpris::Player> {
        mpris::PlayerFinder::new()
            .ok()
            .and_then(|finder| finder.find_all().ok())
            .unwrap_or_default()
    }

    /// Runs off the UI thread: a player that is slow to answer must not freeze the window.
    pub(super) fn control(act: Act) {
        std::thread::spawn(move || {
            let players = players();
            let tracks: Vec<Track> = players.iter().map(track).collect();
            let Some(player) = pick(&tracks).and_then(|i| players.get(i)) else {
                return;
            };
            let result = match act {
                Act::Previous => player.previous(),
                Act::PlayPause => player.play_pause(),
                Act::Next => player.next(),
            };
            if let Err(e) = result {
                tracing::warn!("cannot control {}: {e}", player.identity());
            }
        });
    }

    pub(super) fn poll(ui: Weak<MainWindow>, shown: Arc<Mutex<Option<Track>>>) {
        std::thread::spawn(move || {
            let mut last = None;
            loop {
                let tracks: Vec<Track> = players().iter().map(track).collect();
                if let Some(now) = changed(&tracks, &mut last) {
                    if let Ok(mut shown) = shown.lock() {
                        *shown = now;
                    }
                    if ui.upgrade_in_event_loop(|ui| bar::show(&ui)).is_err() {
                        break; // UI is gone.
                    }
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(bus: &str, title: &str, playing: bool) -> Track {
        Track {
            bus: bus.into(),
            title: title.into(),
            playing,
            ..Default::default()
        }
    }

    #[test]
    fn picks_a_playing_local_player_and_skips_the_phone() {
        let tracks = [
            t(
                "org.mpris.MediaPlayer2.KDEConnect_p_Spotify",
                "Phone song",
                true,
            ),
            t("org.mpris.MediaPlayer2.mpv", "Paused", false),
            t("org.mpris.MediaPlayer2.vlc", "Playing", true),
            t("org.mpris.MediaPlayer2.firefox", "", true),
        ];
        assert_eq!(pick(&tracks), Some(2));
        assert_eq!(pick(&tracks[..2]), Some(1));
        assert_eq!(pick(&tracks[..1]), None);
        assert_eq!(pick(&[]), None);
    }

    #[test]
    fn publishes_only_when_the_shown_track_changes() {
        let mut shown = None;
        let first = [t("org.mpris.MediaPlayer2.mpv", "A", true)];
        assert_eq!(changed(&[], &mut shown), None);
        assert_eq!(changed(&first, &mut shown), Some(first.first().cloned()));
        assert_eq!(changed(&first, &mut shown), None);
        assert_eq!(changed(&[], &mut shown), Some(None));
    }
}
