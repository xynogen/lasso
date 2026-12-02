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

use kdeconnect_core::{device::DeviceId, plugins::mpris::MprisAction};
use slint::{Color, ComponentHandle, Image};

use crate::{
    platform::Repeat,
    state::{self, AppState},
    ui::{MainWindow, Tray},
};

use super::{
    Engine,
    art::{CoverImage, Covers},
    callbacks::{player_action, player_repeat, player_seek, player_shuffle, player_volume},
    selected_id, with_shared,
};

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
    fn previous(&self);
    fn play_pause(&self);
    fn next(&self);
    /// Jump to `ms` from the start of the track.
    fn seek(&self, ms: i64);
    /// Set the volume, 0..=100.
    fn set_volume(&self, percent: i64);
    fn set_shuffle(&self, on: bool);
    fn set_repeat(&self, repeat: Repeat);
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
    fn on_shown(&self, f: impl FnOnce(&dyn MediaSource)) {
        if let Some(source) = self.shown.get().and_then(|i| self.sources.get(i)) {
            f(&**source);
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
    ui.on_bar_previous(|| with_bar(|b| b.on_shown(|s| s.previous())));
    ui.on_bar_play_pause(|| with_bar(|b| b.on_shown(|s| s.play_pause())));
    ui.on_bar_next(|| with_bar(|b| b.on_shown(|s| s.next())));
    ui.on_bar_seek(|ms| with_bar(|b| b.on_shown(|s| s.seek(i64::from(ms)))));
    ui.on_bar_set_volume(|v| with_bar(|b| b.on_shown(|s| s.set_volume(i64::from(v)))));
    ui.on_bar_set_shuffle(|on| with_bar(|b| b.on_shown(|s| s.set_shuffle(on))));
    ui.on_bar_set_loop(|mode| with_bar(|b| b.on_shown(|s| s.set_repeat(repeat_from(&mode)))));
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

    /// Send `f` the selected device, if there is one.
    fn on_device(&self, f: impl FnOnce(&Engine, DeviceId)) {
        if let Some(device) = self.ui.upgrade().and_then(|ui| selected_id(&ui)) {
            f(&self.engine, device);
        }
    }
}

impl MediaSource for PhoneSource {
    fn now(&self, cx: &Context) -> Option<Now> {
        let id = &cx.device.as_ref()?.0;
        if !cx.state.devices.get(id)?.connected {
            return None;
        }
        let m = cx.state.media.get(id).filter(|m| !m.title.is_empty())?;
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
            volume: Some(m.volume as f32),
            // The stock Android app reports neither, so the buttons stay hidden for it.
            shuffle: m.shuffle,
            repeat: m.loop_status.map(Repeat::from),
        })
    }

    fn seek(&self, ms: i64) {
        self.on_device(|e, d| player_seek(e, d, ms));
    }

    fn set_volume(&self, percent: i64) {
        self.on_device(|e, d| player_volume(e, d, percent));
    }

    fn set_shuffle(&self, on: bool) {
        self.on_device(|e, d| player_shuffle(e, d, on));
    }

    fn set_repeat(&self, repeat: Repeat) {
        self.on_device(|e, d| player_repeat(e, d, repeat));
    }

    fn previous(&self) {
        self.on_device(|e, d| player_action(e, d, MprisAction::Previous));
    }

    fn play_pause(&self) {
        self.on_device(|e, d| player_action(e, d, MprisAction::PlayPause));
    }

    fn next(&self) {
        self.on_device(|e, d| player_action(e, d, MprisAction::Next));
    }
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use super::*;

    struct Fake {
        name: &'static str,
        track: Option<&'static str>,
        log: Rc<RefCell<Vec<String>>>,
    }

    impl Fake {
        fn boxed(
            name: &'static str,
            track: Option<&'static str>,
            log: &Rc<RefCell<Vec<String>>>,
        ) -> Box<dyn MediaSource> {
            Box::new(Self {
                name,
                track,
                log: log.clone(),
            })
        }

        fn record(&self, what: &str) {
            self.log.borrow_mut().push(format!("{} {what}", self.name));
        }
    }

    impl MediaSource for Fake {
        fn now(&self, _: &Context) -> Option<Now> {
            self.track.map(|title| Now {
                title: title.into(),
                ..Default::default()
            })
        }
        fn previous(&self) {
            self.record("previous");
        }
        fn play_pause(&self) {
            self.record("play_pause");
        }
        fn next(&self) {
            self.record("next");
        }
        fn seek(&self, ms: i64) {
            self.record(&format!("seek {ms}"));
        }
        fn set_volume(&self, percent: i64) {
            self.record(&format!("volume {percent}"));
        }
        fn set_shuffle(&self, on: bool) {
            self.record(&format!("shuffle {on}"));
        }
        fn set_repeat(&self, repeat: Repeat) {
            self.record(&format!("repeat {repeat:?}"));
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
        bar.on_shown(|s| s.play_pause());
        assert!(log.borrow().is_empty());
        title(&bar);
        bar.on_shown(|s| s.previous());
        bar.on_shown(|s| s.play_pause());
        bar.on_shown(|s| s.next());
        bar.on_shown(|s| s.seek(5000));
        bar.on_shown(|s| s.set_volume(40));
        bar.on_shown(|s| s.set_shuffle(true));
        bar.on_shown(|s| s.set_repeat(Repeat::Track));
        assert_eq!(
            *log.borrow(),
            [
                "pc previous",
                "pc play_pause",
                "pc next",
                "pc seek 5000",
                "pc volume 40",
                "pc shuffle true",
                "pc repeat Track"
            ]
            .map(String::from)
        );
    }

    #[test]
    fn buttons_stop_when_the_track_is_gone() {
        let log = Rc::default();
        let bar = MediaBar::new(vec![Fake::boxed("pc", None, &log)]);
        title(&bar);
        bar.on_shown(|s| s.play_pause());
        assert!(log.borrow().is_empty());
    }
}
