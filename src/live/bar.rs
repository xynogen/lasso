//! The bottom media bar. It shows the track of the first source that has one and sends its
//! buttons to that source. Sources are injected (`MediaBar::new`), so the phone and this
//! computer are two implementations of one trait, and tests use fakes.

use std::{cell::RefCell, sync::Arc};

use slint::{Color, ComponentHandle, Image, Model};

use crate::ui::MainWindow;

use super::{
    Engine,
    art::{CoverImage, Covers},
    callbacks::player_action,
    selected_id, with_shared,
};
use kdeconnect_core::plugins::mpris::MprisAction;

#[derive(Default)]
pub(super) struct Now {
    pub title: String,
    pub subtitle: String,
    pub playing: bool,
    pub on_phone: bool,
    pub art: Image,
    pub tint: Color,
}

pub(super) trait MediaSource {
    /// The current track, or `None` when this source has nothing to show.
    fn now(&self) -> Option<Now>;
    fn previous(&self);
    fn play_pause(&self);
    fn next(&self);
}

pub(super) struct MediaBar {
    /// In priority order: the first source with a track wins.
    sources: Vec<Box<dyn MediaSource>>,
}

impl MediaBar {
    pub(super) fn new(sources: Vec<Box<dyn MediaSource>>) -> Self {
        Self { sources }
    }

    fn active(&self) -> Option<(&dyn MediaSource, Now)> {
        self.sources
            .iter()
            .find_map(|source| source.now().map(|now| (&**source, now)))
    }

    fn show(&self, ui: &MainWindow) {
        let now = self.active().map(|(_, now)| now);
        ui.set_bar_has_media(now.is_some());
        if let Some(now) = now {
            ui.set_bar_title(now.title.into());
            ui.set_bar_subtitle(now.subtitle.into());
            ui.set_bar_playing(now.playing);
            ui.set_bar_on_phone(now.on_phone);
            ui.set_bar_art(now.art);
            ui.set_bar_tint(now.tint);
        }
    }

    fn previous(&self) {
        if let Some((source, _)) = self.active() {
            source.previous();
        }
    }

    fn play_pause(&self) {
        if let Some((source, _)) = self.active() {
            source.play_pause();
        }
    }

    fn next(&self) {
        if let Some((source, _)) = self.active() {
            source.next();
        }
    }
}

thread_local! {
    /// Owned by the UI thread. Empty in the preview, which keeps the window's sample data.
    static BAR: RefCell<Option<MediaBar>> = const { RefCell::new(None) };
}

/// Make `bar` the window's media bar and wire its buttons.
pub(super) fn install(ui: &MainWindow, bar: MediaBar) {
    BAR.with(|b| *b.borrow_mut() = Some(bar));
    ui.set_bar_has_media(false);
    ui.on_bar_previous(|| BAR.with(|b| b.borrow().iter().for_each(MediaBar::previous)));
    ui.on_bar_play_pause(|| BAR.with(|b| b.borrow().iter().for_each(MediaBar::play_pause)));
    ui.on_bar_next(|| BAR.with(|b| b.borrow().iter().for_each(MediaBar::next)));
    show(ui);
}

/// Redraw the bar from its sources. Call when any of them may have changed.
pub(super) fn show(ui: &MainWindow) {
    BAR.with(|b| b.borrow().iter().for_each(|bar| bar.show(ui)));
}

/// The phone selected in the window. `refresh_media` already put its track in the window, so
/// this reads it from there. The phone's own cover comes first; without one, `covers` looks it up.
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

    fn act(&self, action: MprisAction) {
        if let Some(device) = self.ui.upgrade().and_then(|ui| selected_id(&ui)) {
            player_action(&self.engine, device, action);
        }
    }
}

impl MediaSource for PhoneSource {
    fn now(&self) -> Option<Now> {
        let ui = self.ui.upgrade()?;
        let row = usize::try_from(ui.get_selected_device()).ok()?;
        if !ui.get_has_media() || !ui.get_devices().row_data(row)?.connected {
            return None;
        }
        let (mut art, mut tint) = (ui.get_track_art(), ui.get_track_tint());
        if art.size().width == 0 {
            let device = selected_id(&ui)?;
            let mut artist = String::new();
            with_shared(|s| {
                if let Some(m) = s.state.media.get(&device.0) {
                    artist.clone_from(&m.artist);
                }
            });
            (art, tint) = self
                .image
                .of(&self.covers, &artist, ui.get_track_title().as_str());
        }
        Some(Now {
            title: ui.get_track_title().into(),
            subtitle: ui.get_track_subtitle().into(),
            playing: ui.get_playing(),
            on_phone: true,
            art,
            tint,
        })
    }

    fn previous(&self) {
        self.act(MprisAction::Previous);
    }

    fn play_pause(&self) {
        self.act(MprisAction::PlayPause);
    }

    fn next(&self) {
        self.act(MprisAction::Next);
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
        fn now(&self) -> Option<Now> {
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
    }

    fn title(bar: &MediaBar) -> Option<String> {
        bar.active().map(|(_, now)| now.title)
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
        bar.previous();
        bar.play_pause();
        bar.next();
        assert_eq!(
            *log.borrow(),
            ["pc previous", "pc play_pause", "pc next"].map(String::from)
        );
        MediaBar::new(vec![Fake::boxed("pc", None, &log)]).play_pause();
        assert_eq!(log.borrow().len(), 3);
    }
}
