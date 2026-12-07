//! What the app needs from the operating system. Three small traits (`Desktop`, `Players`,
//! `Notices`) are joined in one, `Os`. Each OS is one struct that implements it (`linux`,
//! `windows`), and `native()` picks it. `live` and the UI see only `Os`.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
pub(crate) mod webview;
#[cfg(windows)]
mod windows;
#[cfg(target_os = "linux")]
pub(crate) use linux::LASSO_TOAST_HINT;

/// File dialog and file manager. Errors are messages for the user.
pub trait Desktop: Send + Sync {
    /// Native file dialog. Blocks; call off the UI thread. Empty when the user cancels.
    fn pick_files(&self) -> Result<Vec<PathBuf>, String>;
    /// Show the folder that holds `path` in the file manager.
    fn open_folder(&self, path: &Path) -> Result<(), String>;
    /// Open a saved file with a desktop application, off the UI thread.
    fn open_file(&self, path: &Path) -> Result<(), String>;
}

/// A track in a media player on this computer.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Track {
    /// Names the player for `Players::control`.
    pub id: String,
    /// The player's MPRIS identity ("VLC media player"): the name the phone knows it by.
    pub player: String,
    pub title: String,
    pub artist: String,
    /// Image file the player gives for the track (`mpris:artUrl`), if it is a local file.
    pub art_file: Option<std::path::PathBuf>,
    pub playing: bool,
    /// `None` when the player does not say.
    pub length_ms: Option<std::num::NonZeroU64>,
    pub position_ms: u64,
    /// The player accepts a seek. Use `can_seek()`, which also needs a known length.
    pub seekable: bool,
    /// `None` when the player has no volume.
    pub volume: Option<Percent>,
    /// `None` when the player has no shuffle.
    pub shuffle: Option<bool>,
    /// `None` when the player has no repeat.
    pub repeat: Option<Repeat>,
}

impl Track {
    /// Artist, or the player's name when the track has none.
    pub fn subtitle(&self) -> &str {
        if self.artist.is_empty() {
            &self.player
        } else {
            &self.artist
        }
    }

    /// A seek needs a track length to aim at.
    pub fn can_seek(&self) -> bool {
        can_seek(self.seekable, self.length_ms)
    }
}

pub(crate) fn can_seek(seekable: bool, length_ms: Option<std::num::NonZeroU64>) -> bool {
    seekable && length_ms.is_some()
}

/// A value in 0..=100. The bound is checked once, when the value is made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Percent(u8);

impl Percent {
    pub fn clamped(value: i64) -> Self {
        Self(value.clamp(0, 100) as u8)
    }

    /// From a level in 0.0..=1.0, as players report volume. NaN is 0.
    pub fn from_level(level: f64) -> Self {
        Self((level.clamp(0.0, 1.0) * 100.0).round() as u8)
    }

    pub fn get(self) -> u8 {
        self.0
    }

    pub fn level(self) -> f64 {
        f64::from(self.0) / 100.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Repeat {
    Off,
    Track,
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayerCommand {
    Previous,
    PlayPause,
    Next,
    /// To this many ms from the start of the track.
    Seek(u64),
    Volume(Percent),
    Shuffle(bool),
    Repeat(Repeat),
}

/// Media players on this computer. Players that mirror the phone must not be listed.
pub trait Players: Send + Sync {
    fn list(&self) -> Vec<Track>;
    /// Fails with the reason when the player is gone or refuses the command.
    fn control(&self, id: &str, command: PlayerCommand) -> Result<(), String>;
}

/// One notification from an app on this computer.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Notify {
    pub app_name: String,
    /// The OS server's notification ID, scoped to the server instance.
    pub key: String,
    pub summary: String,
    pub body: String,
}

/// Notifications from this computer's apps, read without taking them over.
pub trait Notices: Send + Sync {
    /// Start reading and return at once. `on_notify` runs on another thread for each
    /// notification; when it returns false, reading stops.
    fn watch(&self, on_notify: Box<dyn Fn(Notify) -> bool + Send>);
}

/// Everything the app needs from the operating system, as one trait. Each OS has one struct
/// that implements it (`linux::Linux`, `windows::Windows`); `native()` picks it, and `live` only
/// sees `Arc<dyn Os>`. A system with no support returns `Unsupported`.
pub trait Os: Desktop + Players + Notices {}

impl<T: Desktop + Players + Notices> Os for T {}

/// The OS this build runs on. The only place that names an OS.
pub fn native() -> Arc<dyn Os> {
    #[cfg(target_os = "linux")]
    return Arc::new(linux::Linux);
    #[cfg(windows)]
    return Arc::new(windows::Windows::default());
    #[cfg(not(any(target_os = "linux", windows)))]
    return Arc::new(Unsupported);
}

/// A clipboard image as 8-bit RGBA pixels, row by row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl Image {
    pub fn to_png(&self) -> Result<Vec<u8>, image::ImageError> {
        use image::ImageEncoder;
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png).write_image(
            &self.rgba,
            self.width,
            self.height,
            image::ExtendedColorType::Rgba8,
        )?;
        Ok(png)
    }
}

/// Text on the system clipboard; `None` when it holds none. Blocks.
/// arboard reads Wayland first, then X11, and Windows natively.
pub fn clipboard_text() -> Option<String> {
    arboard::Clipboard::new()
        .and_then(|mut system| system.get_text())
        .map_err(read_error)
        .ok()
}

/// The image on the system clipboard; `None` when it holds none. Blocks.
pub fn clipboard_image() -> Option<Image> {
    let image = arboard::Clipboard::new()
        .and_then(|mut system| system.get_image())
        .map_err(read_error)
        .ok()?;
    Some(Image {
        width: u32::try_from(image.width).ok()?,
        height: u32::try_from(image.height).ok()?,
        rgba: image.bytes.into_owned(),
    })
}

/// An empty clipboard or another format is normal. Debug only: text is polled every second.
fn read_error(error: arboard::Error) {
    if !matches!(error, arboard::Error::ContentNotAvailable) {
        tracing::debug!(%error, "could not read the clipboard");
    }
}

/// An OS with no support, and the base for tests: dialogs fail with a message, and no
/// players or notifications show. A real OS struct can use it for the parts it lacks.
///
/// Windows still delegates `Notices` here until it has a native notification listener.
pub struct Unsupported;

impl Desktop for Unsupported {
    fn pick_files(&self) -> Result<Vec<PathBuf>, String> {
        Err("Not supported on this system.".into())
    }
    fn open_folder(&self, _: &Path) -> Result<(), String> {
        Err("Not supported on this system.".into())
    }
    fn open_file(&self, _: &Path) -> Result<(), String> {
        Err("Not supported on this system.".into())
    }
}

impl Players for Unsupported {
    fn list(&self) -> Vec<Track> {
        Vec::new()
    }
    fn control(&self, _: &str, _: PlayerCommand) -> Result<(), String> {
        Err("Not supported on this system.".into())
    }
}

impl Notices for Unsupported {
    fn watch(&self, _: Box<dyn Fn(Notify) -> bool + Send>) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_stays_in_range_and_tracks_follow_their_rules() {
        assert_eq!(Percent::clamped(-5).get(), 0);
        assert_eq!(Percent::clamped(120).get(), 100);
        assert_eq!(Percent::from_level(f64::NAN).get(), 0);
        assert_eq!(Percent::from_level(0.456).get(), 46);

        let mut track = Track {
            player: "VLC".into(),
            seekable: true,
            ..Default::default()
        };
        assert_eq!(track.subtitle(), "VLC");
        assert!(!track.can_seek(), "no length, nothing to seek to");
        track.artist = "Kotoha".into();
        track.length_ms = std::num::NonZeroU64::new(194_000);
        assert_eq!(track.subtitle(), "Kotoha");
        assert!(track.can_seek());
    }

    #[test]
    fn an_unsupported_os_offers_nothing_and_fails_politely() {
        let os: Arc<dyn Os> = Arc::new(Unsupported);
        assert!(os.pick_files().is_err());
        assert!(os.list().is_empty());
        assert!(os.control("x", PlayerCommand::Next).is_err());
        os.watch(Box::new(|_| false));
    }

    /// One `Os` is enough: the parts come out of it by upcasting.
    #[test]
    fn one_os_serves_every_part() {
        let os: Arc<dyn Os> = Arc::new(Unsupported);
        let desktop: Arc<dyn Desktop> = os.clone();
        let players: Arc<dyn Players> = os.clone();
        let notices: Arc<dyn Notices> = os;
        assert!(desktop.pick_files().is_err());
        assert!(players.list().is_empty());
        notices.watch(Box::new(|_| false));
    }

    #[test]
    #[ignore = "requires Xvfb; run by scripts/check.sh"]
    fn clipboard_text_and_image_are_read_separately() -> Result<(), Box<dyn std::error::Error>> {
        assert!(
            std::env::var_os("LASSO_TEST_XVFB").is_some(),
            "run under scripts/check.sh"
        );
        let mut system = arboard::Clipboard::new()?;
        system.set_image(arboard::ImageData {
            width: 1,
            height: 1,
            bytes: [255, 0, 255, 255].as_slice().into(),
        })?;
        let image = Image {
            width: 1,
            height: 1,
            rgba: vec![255, 0, 255, 255],
        };
        assert_eq!(clipboard_image(), Some(image.clone()));
        assert_eq!(clipboard_text(), None);
        assert!(image.to_png()?.starts_with(b"\x89PNG\r\n\x1a\n"));
        system.set_text("plain text")?;
        assert_eq!(clipboard_text().as_deref(), Some("plain text"));
        assert_eq!(clipboard_image(), None);
        Ok(())
    }
}
