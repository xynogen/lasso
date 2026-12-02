//! What the app needs from the operating system. Three small traits (`Desktop`, `Players`,
//! `Notices`) are joined in one, `Os`. Each OS is one struct that implements it (`linux`,
//! `windows`), and `native()` picks it. `live` and the UI see only `Os`.

use std::sync::Arc;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

/// Clipboard, file dialog and file manager.
pub trait Desktop: Send + Sync {
    /// Clipboard text, or why there is none (shown to the user).
    fn clipboard_text(&self) -> Result<String, String>;
    /// Native file dialog. Blocks; call off the UI thread. Empty when the user cancels.
    fn pick_files(&self) -> Result<Vec<String>, String>;
    /// Show the folder that holds `path` in the file manager.
    fn open_folder(&self, path: &str) -> Result<(), String>;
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
    /// Artist, or the player's name when the track has none.
    pub subtitle: String,
    /// Image file the player gives for the track (`mpris:artUrl`), if it is a local file.
    pub art_file: Option<std::path::PathBuf>,
    pub playing: bool,
    /// Length and position in ms; length 0 when the player does not say.
    pub length_ms: u64,
    pub position_ms: u64,
    pub can_seek: bool,
    /// Player volume 0..=100, or `None` when the player has no volume.
    pub volume: Option<u8>,
    /// `None` when the player has no shuffle.
    pub shuffle: Option<bool>,
    /// `None` when the player has no repeat.
    pub repeat: Option<Repeat>,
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
    Seek(i64),
    /// To this percent, 0..=100.
    Volume(u8),
    Shuffle(bool),
    Repeat(Repeat),
}

/// Media players on this computer. Players that mirror the phone must not be listed.
pub trait Players: Send + Sync {
    fn list(&self) -> Vec<Track>;
    fn control(&self, id: &str, command: PlayerCommand);
}

/// One notification from an app on this computer.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Notify {
    pub app_name: String,
    /// Non-zero when the app updates an earlier notification.
    pub replaces_id: u32,
    /// Tells notifications of one app apart.
    pub serial: u32,
    pub summary: String,
    pub body: String,
}

/// Notifications from this computer's apps, read without taking them over.
pub trait Notices: Send + Sync {
    /// Start reading and return at once. `on_notify` runs on another thread for each
    /// notification; when it returns false, reading stops.
    fn watch(&self, on_notify: Box<dyn Fn(Notify) -> bool + Send>);
}

/// The clipboard hint, or the text when there is some.
pub fn non_empty_clipboard(text: String) -> Result<String, String> {
    if text.is_empty() {
        // On Wayland the copy is gone when the app you copied from closes.
        Err(
            "The clipboard is empty. Copy the text again; keep the app you copied from open."
                .into(),
        )
    } else {
        Ok(text)
    }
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
    return Arc::new(windows::Windows);
    #[cfg(not(any(target_os = "linux", windows)))]
    return Arc::new(Unsupported);
}

/// An OS with no support, and the base for tests: dialogs fail with a message, and no
/// players or notifications show. A real OS struct can use it for the parts it lacks.
///
/// ponytail: Windows has no `Players` or `Notices` yet; they need the system media session and
/// notification listener APIs. Replace its delegation to `Unsupported` with real ones.
pub struct Unsupported;

impl Desktop for Unsupported {
    fn clipboard_text(&self) -> Result<String, String> {
        Err("Not supported on this system.".into())
    }
    fn pick_files(&self) -> Result<Vec<String>, String> {
        Err("Not supported on this system.".into())
    }
    fn open_folder(&self, _: &str) -> Result<(), String> {
        Err("Not supported on this system.".into())
    }
}

impl Players for Unsupported {
    fn list(&self) -> Vec<Track> {
        Vec::new()
    }
    fn control(&self, _: &str, _: PlayerCommand) {}
}

impl Notices for Unsupported {
    fn watch(&self, _: Box<dyn Fn(Notify) -> bool + Send>) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_clipboard_gives_a_hint() {
        assert_eq!(non_empty_clipboard("hi".into()), Ok("hi".into()));
        assert!(non_empty_clipboard(String::new()).is_err_and(|hint| hint.contains("empty")));
    }

    #[test]
    fn an_unsupported_os_offers_nothing_and_fails_politely() {
        let os: Arc<dyn Os> = Arc::new(Unsupported);
        assert!(os.pick_files().is_err());
        assert!(os.clipboard_text().is_err());
        assert!(os.list().is_empty());
        os.control("x", PlayerCommand::Next);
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
}
