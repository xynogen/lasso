//! The media bar and the Home player card. They show the track of the first source that has
//! one and send their buttons to that source. Sources are injected (`MediaBar::new`), so the
//! phone and this computer are two implementations of one trait, and tests use fakes.
//!
//! A source says what its player can do: no volume, shuffle or repeat means the UI hides
//! that control. A player that is buggy over the protocol is switched off the same way.

use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    sync::Arc,
};

use kdeconnect_core::device::DeviceId;
use slint::{Color, ComponentHandle, Image};

use crate::{
    platform::{Percent, PlayerCommand, Repeat},
    state::{self, AppState},
    ui::{MainWindow, Tray},
};

use super::{
    Engine,
    art::{CoverImage, Covers},
    callbacks::player_control,
    selected_id, with_shared,
};

pub(super) const MIN_MEDIA_MS: u64 = 5_000;

#[derive(Default)]
pub(super) struct Now {
    pub title: String,
    pub subtitle: String,
    pub playing: bool,
    pub on_phone: bool,
    pub art: Image,
    pub tint: Color,
    /// Track length and position in ms; 0 length when unknown.
    pub length_ms: f32,
    pub position_ms: f32,
    pub can_seek: bool,
    /// Volume 0..=100; `None` when the player has none to set.
    pub volume: Option<f32>,
    /// `None` when the player has no shuffle.
    pub shuffle: Option<bool>,
    /// `None` when the player has no repeat.
    pub repeat: Option<Repeat>,
}

/// What a source may read to describe its track.
pub(super) struct Context<'a> {
    pub state: &'a AppState,
    /// The device selected in the window.
    pub device: Option<DeviceId>,
}

pub(super) trait MediaSource {
    /// The current track, or `None` when this source has nothing to show.
    fn now(&self, cx: &Context) -> Option<Now>;
    fn control(&self, command: PlayerCommand);
}

pub(super) struct MediaBar {
    /// In priority order: the first source with a track wins.
    sources: Vec<Box<dyn MediaSource>>,
    /// The source whose track is on screen. Buttons go to it.
    shown: Cell<Option<usize>>,
    /// The tray menu shows the same track.
    tray: Option<slint::Weak<Tray>>,
}

impl MediaBar {
    pub(super) fn new(sources: Vec<Box<dyn MediaSource>>) -> Self {
        Self {
            sources,
            shown: Cell::new(None),
            tray: None,
        }
    }

    /// Also write the shown track into this tray's menu.
    pub(super) fn with_tray(mut self, tray: &Tray) -> Self {
        self.tray = Some(tray.as_weak());
        self
    }

    /// The track to show, and remember which source it came from.
    fn pick(&self, cx: &Context) -> Option<Now> {
        let found = self
            .sources
            .iter()
            .enumerate()
            .find_map(|(i, source)| source.now(cx).map(|now| (i, now)));
        self.shown.set(found.as_ref().map(|(i, _)| *i));
        found.map(|(_, now)| now)
    }

    fn show(&self, ui: &MainWindow, cx: &Context) {
        let now = self.pick(cx);
        if let Some(tray) = self.tray.as_ref().and_then(slint::Weak::upgrade) {
            tray.set_media_line(now.as_ref().map_or_else(Default::default, |n| {
                tray_line(&n.title, &n.subtitle).into()
            }));
        }
        ui.set_bar_has_media(now.is_some());
        let Some(now) = now else { return };
        ui.set_bar_fallback(pastel(&now.title));
        ui.set_bar_title(now.title.into());
        ui.set_bar_subtitle(now.subtitle.into());
        ui.set_bar_playing(now.playing);
        ui.set_bar_on_phone(now.on_phone);
        ui.set_bar_art(now.art);
        ui.set_bar_tint(now.tint);
        ui.set_bar_length_ms(now.length_ms);
        ui.set_bar_can_seek(now.can_seek);
        ui.set_bar_has_volume(now.volume.is_some());
        ui.set_bar_can_shuffle(now.shuffle.is_some());
        ui.set_bar_shuffle(now.shuffle.unwrap_or(false));
        ui.set_bar_loop_status(now.repeat.map_or("", repeat_name).into());
        // While a slider is dragged, its thumb is the user's, not the player's.
        if let Some(volume) = now.volume
            && !ui.get_volume_dragging()
        {
            ui.set_bar_volume(volume);
        }
        if !ui.get_seeking() {
            ui.set_bar_position_ms(now.position_ms);
        }
    }

    /// Run a button on the source that is shown. Nothing is shown: nothing happens.
    fn control(&self, command: PlayerCommand) {
        if let Some(source) = self.shown.get().and_then(|i| self.sources.get(i)) {
            source.control(command);
        }
    }
}

/// "Title — Artist" for the tray menu.
fn tray_line(title: &str, subtitle: &str) -> String {
    if subtitle.is_empty() {
        title.to_owned()
    } else {
        format!("{title} \u{2014} {subtitle}")
    }
}

fn repeat_name(repeat: Repeat) -> &'static str {
    match repeat {
        Repeat::Off => "None",
        Repeat::Track => "Track",
        Repeat::All => "Playlist",
    }
}

fn repeat_from(name: &str) -> Repeat {
    match name {
        "Track" => Repeat::Track,
        "Playlist" => Repeat::All,
        _ => Repeat::Off,
    }
}

thread_local! {
    /// Owned by the UI thread. Empty in the preview, which keeps the window's sample data.
    static BAR: RefCell<Option<MediaBar>> = const { RefCell::new(None) };
}

fn with_bar(f: impl FnOnce(&MediaBar)) {
    BAR.with(|b| {
        if let Some(bar) = b.borrow().as_ref() {
            f(bar);
        }
    });
}

/// Make `bar` the window's media bar and wire its buttons.
pub(super) fn install(ui: &MainWindow, bar: MediaBar) {
    BAR.with(|b| *b.borrow_mut() = Some(bar));
    ui.set_bar_has_media(false);
    ui.on_bar_previous(|| with_bar(|b| b.control(PlayerCommand::Previous)));
    ui.on_bar_play_pause(|| with_bar(|b| b.control(PlayerCommand::PlayPause)));
    ui.on_bar_next(|| with_bar(|b| b.control(PlayerCommand::Next)));
    ui.on_bar_seek(|ms| {
        with_bar(|b| b.control(PlayerCommand::Seek(u64::try_from(ms).unwrap_or(0))))
    });
    ui.on_bar_set_volume(|v| {
        with_bar(|b| b.control(PlayerCommand::Volume(Percent::clamped(v.into()))))
    });
    ui.on_bar_set_shuffle(|on| with_bar(|b| b.control(PlayerCommand::Shuffle(on))));
    ui.on_bar_set_loop(|mode| with_bar(|b| b.control(PlayerCommand::Repeat(repeat_from(&mode)))));
    redraw(ui);
}

/// Redraw the bar from its sources and the app state. Call when any of them may have changed.
pub(super) fn redraw(ui: &MainWindow) {
    with_shared(|shared| show(ui, &shared.state));
}

/// Same, for a caller that already holds the state (`refresh`).
pub(super) fn show(ui: &MainWindow, state: &AppState) {
    let cx = Context {
        state,
        device: selected_id(ui),
    };
    with_bar(|bar| bar.show(ui, &cx));
}

/// Pastel colour for the stand-in tile of a track with no cover. The hue comes from the title,
/// so the same track always gets the same colour.
fn pastel(title: &str) -> Color {
    use std::hash::{Hash, Hasher};

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    title.hash(&mut hasher);
    Color::from_hsva((hasher.finish() % 360) as f32, 0.35, 0.95, 1.0)
}

/// The phone selected in the window. It reads the track from the app state, so the phone's
/// own cover comes first; without one, `covers` looks it up.
pub(super) struct PhoneSource {
    ui: slint::Weak<MainWindow>,
    engine: Engine,
    covers: Arc<Covers>,
    image: CoverImage,
}

impl PhoneSource {
    pub(super) fn new(ui: &MainWindow, engine: Engine, covers: Arc<Covers>) -> Self {
        Self {
            ui: ui.as_weak(),
            engine,
            covers,
            image: CoverImage::default(),
        }
    }
}

impl MediaSource for PhoneSource {
    fn now(&self, cx: &Context) -> Option<Now> {
        let id = &cx.device.as_ref()?.0;
        if !cx.state.devices.get(id)?.connected {
            return None;
        }
        let m = cx.state.media.get(id).filter(|m| {
            !m.title.is_empty() && (m.length_ms == 0 || m.length_ms >= MIN_MEDIA_MS as i64)
        })?;
        let own = (!m.art_path.is_empty()).then(|| PathBuf::from(&m.art_path));
        let (art, tint) = self.image.of(own, &self.covers, &m.artist, &m.title);
        let subtitle = [m.artist.as_str(), m.album.as_str()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" \u{2014} ");
        Some(Now {
            title: m.title.clone(),
            subtitle,
            playing: m.playing,
            on_phone: true,
            art,
            tint,
            length_ms: m.length_ms as f32,
            // The phone reports the position only on changes, so add the time played since.
            position_ms: m.position_at(state::now_ms()) as f32,
            can_seek: m.can_seek && m.length_ms > 0,
            volume: m.volume.map(|value| value as f32),
            // The stock Android app reports neither, so the buttons stay hidden for it.
            shuffle: m.shuffle,
            repeat: m.loop_status.map(Repeat::from),
        })
    }

    fn control(&self, command: PlayerCommand) {
        if let Some(device) = self.ui.upgrade().and_then(|ui| selected_id(&ui)) {
            player_control(&self.engine, device, command);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use super::*;

    struct Fake {
        name: &'static str,
        track: Option<&'static str>,
        log: Rc<RefCell<Vec<(&'static str, PlayerCommand)>>>,
    }

    impl Fake {
        fn boxed(
            name: &'static str,
            track: Option<&'static str>,
            log: &Rc<RefCell<Vec<(&'static str, PlayerCommand)>>>,
        ) -> Box<dyn MediaSource> {
            Box::new(Self {
                name,
                track,
                log: log.clone(),
            })
        }
    }

    impl MediaSource for Fake {
        fn now(&self, _: &Context) -> Option<Now> {
            self.track.map(|title| Now {
                title: title.into(),
                ..Default::default()
            })
        }
        fn control(&self, command: PlayerCommand) {
            self.log.borrow_mut().push((self.name, command));
        }
    }

    fn title(bar: &MediaBar) -> Option<String> {
        let state = AppState::default();
        bar.pick(&Context {
            state: &state,
            device: None,
        })
        .map(|now| now.title)
    }

    #[test]
    fn a_title_gets_the_same_light_colour_every_time() {
        assert_eq!(pastel("Sparkle"), pastel("Sparkle"));
        assert_ne!(pastel("Sparkle"), pastel("Zenzenzense"));
        let c = pastel("Sparkle");
        assert!(
            c.red().min(c.green()).min(c.blue()) >= 140,
            "pastel is light"
        );
    }

    #[test]
    fn the_tray_line_joins_title_and_subtitle() {
        assert_eq!(tray_line("Song", ""), "Song");
        assert_eq!(tray_line("Song", "Artist"), "Song \u{2014} Artist");
    }

    #[test]
    fn repeat_names_round_trip() {
        for repeat in [Repeat::Off, Repeat::Track, Repeat::All] {
            assert_eq!(repeat_from(repeat_name(repeat)), repeat);
        }
    }

    #[test]
    fn the_first_source_with_a_track_wins() {
        let log = Rc::default();
        let both = MediaBar::new(vec![
            Fake::boxed("phone", Some("A"), &log),
            Fake::boxed("pc", Some("B"), &log),
        ]);
        assert_eq!(title(&both).as_deref(), Some("A"));
        let pc_only = MediaBar::new(vec![
            Fake::boxed("phone", None, &log),
            Fake::boxed("pc", Some("B"), &log),
        ]);
        assert_eq!(title(&pc_only).as_deref(), Some("B"));
        let neither = MediaBar::new(vec![Fake::boxed("phone", None, &log)]);
        assert_eq!(title(&neither), None);
    }

    #[test]
    fn buttons_reach_only_the_source_that_is_shown() {
        let log = Rc::default();
        let bar = MediaBar::new(vec![
            Fake::boxed("phone", None, &log),
            Fake::boxed("pc", Some("B"), &log),
        ]);
        // Nothing is shown before the first redraw, so nothing is sent.
        bar.control(PlayerCommand::PlayPause);
        assert!(log.borrow().is_empty());
        title(&bar);
        let commands = [
            PlayerCommand::Previous,
            PlayerCommand::PlayPause,
            PlayerCommand::Next,
            PlayerCommand::Seek(5000),
            PlayerCommand::Volume(Percent::clamped(40)),
            PlayerCommand::Shuffle(true),
            PlayerCommand::Repeat(Repeat::Track),
        ];
        for command in commands {
            bar.control(command);
        }
        assert_eq!(*log.borrow(), commands.map(|command| ("pc", command)));
    }

    #[test]
    fn buttons_stop_when_the_track_is_gone() {
        let log = Rc::default();
        let bar = MediaBar::new(vec![Fake::boxed("pc", None, &log)]);
        title(&bar);
        bar.control(PlayerCommand::PlayPause);
        assert!(log.borrow().is_empty());
    }
}
