//! The media source for players on this computer. The OS side is `platform::Players`, so this
//! file has no OS code and is the same on every system.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use kdeconnect_core::event::AppEvent;
use slint::ComponentHandle;

use super::{
    Engine,
    art::{CoverImage, Covers},
    bar::{Context, MediaSource, Now},
};
use crate::{
    platform::{PlayerCommand, Players, Track},
    ui::MainWindow,
};

/// How often the players are read.
const POLL: Duration = Duration::from_secs(1);

/// The player to show: a playing one first, else the first with a track.
fn pick(tracks: &[Track]) -> Option<usize> {
    tracks
        .iter()
        .enumerate()
        .filter(|(_, t)| crate::state::shows_in_bar(&t.music.title, t.music.length_ms))
        .min_by_key(|(_, t)| !t.music.playing)
        .map(|(i, _)| i)
}

/// What to publish given the players read now and what is `shown`: `Some(new)` on a
/// change, `None` when nothing changed.
fn changed(tracks: &[Track], shown: &mut Option<Track>) -> Option<Option<Track>> {
    let mut now = pick(tracks).and_then(|i| tracks.get(i)).cloned();
    // Firefox reports position 0 for a second or two after a seek. A playing track does not jump
    // to 0 on its own, so keep the clock running until the player reports a real position.
    // ponytail: a real restart to 0 is shown one report late; the player's own clock is not
    // trusted either way, so a player that is stuck at 0 shows a running clock until it moves.
    if let (Some(now), Some(before)) = (now.as_mut(), shown.as_ref())
        && now.music.playing
        && now.music.position_ms == 0
        && before.music.position_ms > 0
        && now.id == before.id
        && now.music.title == before.music.title
    {
        let next = before.music.position_ms + POLL.as_millis() as u64;
        now.music.position_ms = now
            .music
            .length_ms
            .map_or(next, |length| next.min(length.get()));
    }
    (now != *shown).then(|| {
        shown.clone_from(&now);
        now
    })
}

pub(super) struct ComputerSource {
    /// The track now playing. Written by the poll thread.
    track: Arc<Mutex<Option<Track>>>,
    players: Arc<dyn Players>,
    covers: Arc<Covers>,
    image: CoverImage,
}

fn cover_offer(path: PathBuf) -> Option<kdeconnect_core::plugins::local_art::ArtOffer> {
    use std::hash::{Hash, Hasher};
    let bytes = std::fs::read(&path)
        .inspect_err(|e| tracing::debug!("cover {} unreadable: {e}", path.display()))
        .ok()?;
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hash);
    Some(kdeconnect_core::plugins::local_art::ArtOffer {
        path,
        url: format!("kdeconnect://lasso-art/{:016x}", hash.finish()),
    })
}

/// Sends the phone each player's cover: the same choice the window makes
/// (`Covers::pick`), per player, so a player the bar does not show still has
/// the right one. `publish` is called only for changes, including a lookup
/// that finished after the track started.
#[derive(Default)]
struct ArtPublisher {
    sent: HashMap<String, Option<PathBuf>>,
}

impl ArtPublisher {
    fn update(
        &mut self,
        tracks: &[Track],
        covers: &Covers,
        mut publish: impl FnMut(&str, Option<PathBuf>),
    ) {
        let mut seen = HashMap::new();
        for track in tracks.iter().filter(|t| !t.music.player.is_empty()) {
            // One cover per player name; the phone cannot tell two players with one name apart.
            seen.entry(track.music.player.clone()).or_insert_with(|| {
                covers.pick(
                    track.music.art_file.clone(),
                    &track.music.artist,
                    &track.music.title,
                )
            });
        }
        for (player, cover) in &seen {
            if self.sent.get(player) != Some(cover) {
                publish(player, cover.clone());
            }
        }
        for gone in self.sent.keys().filter(|p| !seen.contains_key(*p)) {
            publish(gone, None);
        }
        self.sent = seen;
    }
}

impl ComputerSource {
    pub(super) fn new(
        ui: &MainWindow,
        covers: Arc<Covers>,
        players: Arc<dyn Players>,
        engine: Engine,
    ) -> Self {
        let track = Arc::<Mutex<Option<Track>>>::default();
        let (weak, shown, source) = (ui.as_weak(), track.clone(), players.clone());
        let lookups = covers.clone();
        std::thread::spawn(move || {
            let mut last = None;
            let mut art = ArtPublisher::default();
            loop {
                let tracks = source.list();
                art.update(&tracks, &lookups, |player, cover| {
                    let _ = engine.send(AppEvent::LocalArt {
                        player: player.to_owned(),
                        cover: cover.and_then(cover_offer),
                    });
                });
                if let Some(now) = changed(&tracks, &mut last) {
                    if let Ok(mut shown) = shown.lock() {
                        *shown = now;
                    }
                    if weak
                        .upgrade_in_event_loop(|ui| super::bar::redraw(&ui))
                        .is_err()
                    {
                        break; // UI is gone.
                    }
                }
                std::thread::sleep(POLL);
            }
        });
        Self {
            track,
            players,
            covers,
            image: CoverImage::default(),
        }
    }
}

impl MediaSource for ComputerSource {
    /// Runs off the UI thread: a player that is slow to answer must not freeze the window.
    fn control(&self, command: PlayerCommand) {
        let Some(id) = self
            .track
            .lock()
            .ok()
            .and_then(|t| t.as_ref().map(|t| t.id.clone()))
        else {
            return;
        };
        let players = self.players.clone();
        std::thread::spawn(move || {
            if let Err(error) = players.control(&id, command) {
                tracing::warn!("{error}");
            }
        });
    }

    fn now(&self, _: &Context) -> Option<Now> {
        let track = self.track.lock().ok()?.clone()?;
        let (art, tint) = self.image.of(
            track.music.art_file.clone(),
            &self.covers,
            &track.music.artist,
            &track.music.title,
        );
        Some(Now {
            subtitle: track.music.subtitle().to_owned(),
            can_seek: track.music.can_seek(),
            title: track.music.title,
            playing: track.music.playing,
            on_phone: false,
            art,
            tint,
            length_ms: track.music.length_ms.map_or(0, std::num::NonZeroU64::get) as f32,
            position_ms: track.music.position_ms as f32,
            volume: track.music.volume.map(|v| f32::from(v.get())),
            shuffle: track.music.shuffle,
            repeat: track.music.repeat,
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn cover_url_uses_the_contents_not_the_local_path() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("private.png");
        let b = dir.path().join("copy.png");
        std::fs::write(&a, b"first cover").unwrap();
        std::fs::copy(&a, &b).unwrap();
        let url = super::cover_offer(a.clone()).unwrap().url;
        assert_eq!(url, super::cover_offer(b).unwrap().url);
        assert!(url.starts_with("kdeconnect://lasso-art/"));
        assert!(!url.contains("private.png"));
        std::fs::write(&a, b"second cover").unwrap();
        assert_ne!(url, super::cover_offer(a).unwrap().url);
    }

    use std::sync::Mutex as StdMutex;

    use super::*;
    use crate::platform::MusicState;

    fn t(id: &str, title: &str, playing: bool) -> Track {
        Track {
            id: id.into(),
            music: MusicState {
                title: title.into(),
                playing,
                ..Default::default()
            },
        }
    }

    #[test]
    fn short_clips_do_not_steal_the_audio_bar() {
        let mut clip = t("whatsapp", "Voice clip", true);
        clip.music.length_ms = std::num::NonZeroU64::new(4_999);
        let mut song = t("player", "Song", false);
        song.music.length_ms = std::num::NonZeroU64::new(5_000);
        assert_eq!(pick(std::slice::from_ref(&clip)), None);
        assert_eq!(pick(&[clip, song]), Some(1));
        assert_eq!(pick(&[t("radio", "Live stream", true)]), Some(0));
    }

    /// A source with a cover for every track, after a short delay.
    struct SlowArt(PathBuf);

    impl super::super::art::ArtSource for SlowArt {
        fn find(&self, _: &str, _: &str) -> Option<PathBuf> {
            std::thread::sleep(Duration::from_millis(20));
            Some(self.0.clone())
        }
    }

    fn playing(player: &str, title: &str, own: Option<PathBuf>) -> Track {
        let mut track = t(player, title, true);
        track.music.player = player.into();
        track.music.art_file = own;
        track
    }

    /// The phone is sent exactly the file the window draws, also when the lookup
    /// finishes after the track started.
    #[test]
    fn the_phone_gets_the_cover_the_window_shows() {
        let dir = std::env::temp_dir().join(format!("lasso-test-{}-art", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let found = dir.join("itunes.png");
        let own = dir.join("own.png");
        let broken = dir.join("broken.png");
        std::fs::write(&own, super::super::art::tests::PNG_1X1).unwrap();
        std::fs::write(&found, super::super::art::tests::PNG_1X1).unwrap();
        std::fs::write(&broken, b"not an image").unwrap();

        let covers = Covers::new(Arc::new(SlowArt(found.clone())), Arc::new(|| {}));
        let mut art = ArtPublisher::default();
        let mut sent = Vec::new();
        let mut run = |tracks: &[Track], sent: &mut Vec<(String, Option<PathBuf>)>| {
            art.update(tracks, &covers, |p, c| sent.push((p.to_owned(), c)));
        };

        // The player's own image wins, with no lookup.
        run(&[playing("mpv", "A", Some(own.clone()))], &mut sent);
        assert_eq!(sent, [("mpv".to_owned(), Some(own.clone()))]);
        assert_eq!(
            covers.pick(Some(own.clone()), "", "A"),
            Some(own.clone()),
            "window"
        );

        // A broken file does not block the lookup; it is published once it lands.
        // mpv is gone from the list, so its cover is cleared.
        sent.clear();
        let tracks = [playing("vlc", "B", Some(broken.clone()))];
        run(&tracks, &mut sent);
        sent.sort();
        assert_eq!(
            sent,
            [("mpv".to_owned(), None), ("vlc".to_owned(), None)],
            "vlc lookup still running"
        );
        for _ in 0..200 {
            sent.clear();
            run(&tracks, &mut sent);
            if !sent.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(sent, [("vlc".to_owned(), Some(found.clone()))]);
        assert_eq!(covers.pick(Some(broken), "", "B"), Some(found), "window");

        // Unchanged: nothing sent. Gone: cleared.
        sent.clear();
        run(&tracks, &mut sent);
        assert!(sent.is_empty());
        run(&[], &mut sent);
        assert_eq!(sent, [("vlc".to_owned(), None)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn picks_a_playing_player_with_a_title() {
        let tracks = [
            t("mpv", "Paused", false),
            t("vlc", "Playing", true),
            t("firefox", "", true),
        ];
        assert_eq!(pick(&tracks), Some(1));
        assert_eq!(pick(&tracks[..1]), Some(0));
        assert_eq!(pick(&tracks[2..]), None);
        assert_eq!(pick(&[]), None);
    }

    /// A fake OS: fixed players, and a record of the commands sent to them.
    struct FakePlayers(StdMutex<Vec<(String, PlayerCommand)>>);

    impl Players for FakePlayers {
        fn list(&self) -> Vec<Track> {
            vec![t("mpv", "A", true)]
        }
        fn control(&self, id: &str, command: PlayerCommand) -> Result<(), String> {
            if let Ok(mut sent) = self.0.lock() {
                sent.push((id.into(), command));
            }
            Ok(())
        }
    }

    #[test]
    fn the_fake_os_lists_and_controls_players() {
        let os = FakePlayers(StdMutex::default());
        assert_eq!(pick(&os.list()), Some(0));
        assert_eq!(os.control("mpv", PlayerCommand::Seek(5000)), Ok(()));
        assert_eq!(
            os.0.lock().map(|s| s.clone()).unwrap_or_default(),
            [("mpv".to_string(), PlayerCommand::Seek(5000))]
        );
    }

    #[test]
    fn publishes_only_when_the_shown_track_changes() {
        let mut shown = None;
        let first = [t("mpv", "A", true)];
        assert_eq!(changed(&[], &mut shown), None);
        assert_eq!(changed(&first, &mut shown), Some(first.first().cloned()));
        assert_eq!(changed(&first, &mut shown), None);
        // A playing track moves on, so each poll publishes its new position.
        let mut moved = [t("mpv", "A", true)];
        moved[0].music.position_ms = 1000;
        assert_eq!(changed(&moved, &mut shown), Some(moved.first().cloned()));
        assert_eq!(changed(&[], &mut shown), Some(None));
    }

    #[test]
    fn a_position_that_falls_to_zero_after_a_seek_keeps_the_clock_running() {
        let at = |ms| {
            let mut track = t("ff", "A", true);
            track.music.position_ms = ms;
            track.music.length_ms = std::num::NonZeroU64::new(100_000);
            [track]
        };
        let mut shown = None;
        changed(&at(30_000), &mut shown);
        // The player glitches to 0: the clock goes on from 30 s.
        let held = changed(&at(0), &mut shown)
            .flatten()
            .map(|t| t.music.position_ms);
        assert_eq!(held, Some(31_000));
        let held = changed(&at(0), &mut shown)
            .flatten()
            .map(|t| t.music.position_ms);
        assert_eq!(held, Some(32_000));
        // It recovers: the reported position is used again.
        let back = changed(&at(40_000), &mut shown)
            .flatten()
            .map(|t| t.music.position_ms);
        assert_eq!(back, Some(40_000));
        // A paused track or another track at 0 is real.
        let mut other = shown.clone();
        let mut paused = at(0);
        paused[0].music.playing = false;
        let held = changed(&paused, &mut other)
            .flatten()
            .map(|t| t.music.position_ms);
        assert_eq!(held, Some(0));
        let mut next = at(0);
        next[0].music.title = "B".into();
        let held = changed(&next, &mut shown)
            .flatten()
            .map(|t| t.music.position_ms);
        assert_eq!(held, Some(0));
    }
}
