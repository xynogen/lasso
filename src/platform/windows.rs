//! Windows: native file dialog, Explorer, and system media sessions.

use ::windows::{
    Media::{
        Control::{
            GlobalSystemMediaTransportControlsSession as Session,
            GlobalSystemMediaTransportControlsSessionManager as Sessions,
            GlobalSystemMediaTransportControlsSessionPlaybackStatus as PlaybackStatus,
        },
        MediaPlaybackAutoRepeatMode as RepeatMode,
    },
    Win32::{
        Foundation::CloseHandle,
        Media::Audio::{
            AudioSessionStateExpired, DEVICE_STATE_ACTIVE, IAudioSessionControl2,
            IAudioSessionManager2, IMMDeviceEnumerator, ISimpleAudioVolume, MMDeviceEnumerator,
            eRender,
        },
        System::{
            Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
            Threading::{
                OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
                QueryFullProcessImageNameW,
            },
            WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize},
        },
    },
    core::{Interface, PWSTR, Result as WinResult},
};

use super::{
    Desktop, MusicState, Notices, Notify, Percent, PlayerCommand, Players, Repeat, Track,
    Unsupported,
};

#[derive(Default)]
pub struct Windows {
    sessions: std::sync::Mutex<SessionIds>,
}

#[derive(Default)]
struct SessionIds {
    next: u64,
    active: Vec<(Session, String)>,
}

// These calls run on the background threads used by ComputerSource.
#[allow(unsafe_code)]
fn with_sessions<T>(run: impl FnOnce(Vec<Session>) -> WinResult<T>) -> WinResult<T> {
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            // SAFETY: balances a successful RoInitialize on this same thread.
            unsafe { RoUninitialize() };
        }
    }
    // SAFETY: this initializes WinRT on the calling thread; the guard stays on it.
    unsafe { RoInitialize(RO_INIT_MULTITHREADED)? };
    let _apartment = Apartment;
    let manager = Sessions::RequestAsync()?.join()?;
    let view = manager.GetSessions()?;
    run((0..view.Size()?)
        .filter_map(|index| view.GetAt(index).ok())
        .collect())
}

const TICKS_PER_MS: i64 = 10_000;

/// Track length and position in ms. Length is `None` when the session gives no timeline.
fn timeline_ms(start: i64, end: i64, position: i64) -> (Option<std::num::NonZeroU64>, u64) {
    let length = end.saturating_sub(start).max(0);
    let position = position.saturating_sub(start).clamp(0, length);
    (
        std::num::NonZeroU64::new((length / TICKS_PER_MS) as u64),
        (position / TICKS_PER_MS) as u64,
    )
}

fn browser_exe(id: &str) -> Option<&'static str> {
    let id = id.to_ascii_lowercase();
    match id.as_str() {
        "chrome" | "chrome.exe" | "google.chrome" => Some("chrome.exe"),
        "msedge" | "msedge.exe" | "microsoft.microsoftedge.stable" => Some("msedge.exe"),
        "firefox" | "firefox.exe" | "mozilla.firefox" => Some("firefox.exe"),
        "brave" | "brave.exe" | "bravesoftware.brave" => Some("brave.exe"),
        "opera" | "opera.exe" | "opera stable" | "opera gx stable" => Some("opera.exe"),
        "vivaldi" | "vivaldi.exe" | "vivaldi.vivaldi" => Some("vivaldi.exe"),
        // Firefox's desktop app ID can include its installation hash.
        id if id.strip_prefix("firefox-").is_some_and(|hash| {
            hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit())
        }) =>
        {
            Some("firefox.exe")
        }
        _ => None,
    }
}

#[allow(unsafe_code)]
fn process_exe(pid: u32) -> WinResult<String> {
    let mut path = vec![0u16; 32_768];
    let mut len = path.len() as u32;
    // SAFETY: the buffer is writable for `len` UTF-16 units; the handle is closed once.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?;
        let result = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(path.as_mut_ptr()),
            &mut len,
        );
        let closed = CloseHandle(process);
        result?;
        closed?;
    }
    let path = String::from_utf16_lossy(&path[..len as usize]);
    Ok(path
        .rsplit('\\')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase())
}

#[allow(unsafe_code)]
fn browser_volumes(exe: &str) -> WinResult<Vec<ISimpleAudioVolume>> {
    // SAFETY: with_sessions initialized COM on this thread. All interfaces stay on it.
    unsafe {
        let devices: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER)?;
        let outputs = devices.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
        let mut volumes = Vec::new();
        for index in 0..outputs.GetCount()? {
            let Ok(manager) = outputs
                .Item(index)
                .and_then(|d| d.Activate::<IAudioSessionManager2>(CLSCTX_INPROC_SERVER, None))
            else {
                continue;
            };
            let Ok(sessions) = manager.GetSessionEnumerator() else {
                continue;
            };
            for index in 0..sessions.GetCount().unwrap_or(0) {
                let Ok(session) = sessions.GetSession(index) else {
                    continue;
                };
                if !session
                    .GetState()
                    .is_ok_and(|state| state != AudioSessionStateExpired)
                {
                    continue;
                }
                let pid = session
                    .cast::<IAudioSessionControl2>()
                    .and_then(|s| s.GetProcessId());
                if pid.and_then(process_exe).is_ok_and(|name| name == exe)
                    && let Ok(volume) = session.cast::<ISimpleAudioVolume>()
                {
                    volumes.push(volume);
                }
            }
        }
        Ok(volumes)
    }
}

#[allow(unsafe_code)]
fn browser_volume(id: &str) -> Option<Percent> {
    let sessions = browser_volumes(browser_exe(id)?).ok()?;
    // SAFETY: the COM apartment is active and the interfaces were obtained on this thread.
    sessions
        .iter()
        .filter_map(|session| unsafe { session.GetMasterVolume().ok() })
        .filter(|level| level.is_finite())
        .reduce(f32::max)
        .map(|level| Percent::from_level(level.into()))
}

#[allow(unsafe_code)]
fn set_browser_volume(id: &str, percent: Percent) -> WinResult<bool> {
    let Some(exe) = browser_exe(id) else {
        return Ok(false);
    };
    let level = percent.level() as f32;
    let mut updated = false;
    for session in browser_volumes(exe)? {
        // SAFETY: same COM thread; a null event context is allowed.
        unsafe { session.SetMasterVolume(level, std::ptr::null())? };
        updated = true;
    }
    Ok(updated)
}

fn track(session: &Session, id: String) -> WinResult<Track> {
    let player = session.SourceAppUserModelId()?.to_string();
    let metadata = session.TryGetMediaPropertiesAsync()?.join()?;
    let playback = session.GetPlaybackInfo()?;
    let controls = playback.Controls()?;
    let (length_ms, position_ms) = session
        .GetTimelineProperties()
        .and_then(|t| {
            Ok(timeline_ms(
                t.StartTime()?.Duration,
                t.EndTime()?.Duration,
                t.Position()?.Duration,
            ))
        })
        .unwrap_or((None, 0));
    let volume = browser_volume(&player);
    Ok(Track {
        id,
        music: MusicState {
            player,
            title: metadata.Title()?.to_string(),
            artist: metadata.Artist()?.to_string(),
            playing: playback.PlaybackStatus()? == PlaybackStatus::Playing,
            length_ms,
            position_ms,
            seekable: controls.IsPlaybackPositionEnabled().unwrap_or(false),
            shuffle: controls
                .IsShuffleEnabled()
                .unwrap_or(false)
                .then(|| playback.IsShuffleActive().ok()?.Value().ok())
                .flatten(),
            repeat: controls
                .IsRepeatEnabled()
                .unwrap_or(false)
                .then(|| match playback.AutoRepeatMode().ok()?.Value().ok()? {
                    RepeatMode::None => Some(Repeat::Off),
                    RepeatMode::Track => Some(Repeat::Track),
                    RepeatMode::List => Some(Repeat::All),
                    _ => None,
                })
                .flatten(),
            volume,
            ..Default::default()
        },
    })
}

impl Players for Windows {
    fn list(&self) -> Vec<Track> {
        with_sessions(|sessions| {
            let mut registry = self
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let SessionIds { next, active } = &mut *registry;
            active.retain(|(session, _)| sessions.contains(session));
            let mut listed = Vec::new();
            for session in sessions {
                if listed.iter().any(|(known, _)| *known == session) {
                    continue;
                }
                // COM object identity distinguishes sessions from the same app.
                let id = match active.iter().find(|(known, _)| *known == session) {
                    Some((_, id)) => id.clone(),
                    None => {
                        *next += 1;
                        let id = next.to_string();
                        active.push((session.clone(), id.clone()));
                        id
                    }
                };
                listed.push((session, id));
            }
            drop(registry);
            Ok(listed
                .into_iter()
                .filter_map(|(session, id)| track(&session, id).ok())
                .collect())
        })
        .inspect_err(|e| tracing::debug!("cannot list Windows media sessions: {e}"))
        .unwrap_or_default()
    }

    fn control(&self, id: &str, command: PlayerCommand) -> Result<(), String> {
        let session = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active
            .iter()
            .find_map(|(session, key)| (key == id).then(|| session.clone()))
            .ok_or_else(|| format!("Media session {id} is no longer available"))?;
        let result = with_sessions(|sessions| {
            if !sessions.contains(&session) {
                return Ok(false);
            }
            if let PlayerCommand::Volume(percent) = command {
                let app = session.SourceAppUserModelId()?.to_string();
                return set_browser_volume(&app, percent);
            }
            match command {
                PlayerCommand::Previous => session.TrySkipPreviousAsync(),
                PlayerCommand::PlayPause => session.TryTogglePlayPauseAsync(),
                PlayerCommand::Next => session.TrySkipNextAsync(),
                PlayerCommand::Seek(ms) => {
                    let timeline = session.GetTimelineProperties()?;
                    let min = timeline.MinSeekTime()?.Duration;
                    let max = timeline.MaxSeekTime()?.Duration;
                    if min > max {
                        return Ok(false);
                    }
                    let position = timeline.StartTime()?.Duration.saturating_add(
                        i64::try_from(ms)
                            .unwrap_or(i64::MAX)
                            .saturating_mul(TICKS_PER_MS),
                    );
                    session.TryChangePlaybackPositionAsync(position.clamp(min, max))
                }
                PlayerCommand::Shuffle(on) => session.TryChangeShuffleActiveAsync(on),
                PlayerCommand::Repeat(repeat) => {
                    session.TryChangeAutoRepeatModeAsync(match repeat {
                        Repeat::Off => RepeatMode::None,
                        Repeat::Track => RepeatMode::Track,
                        Repeat::All => RepeatMode::List,
                    })
                }
                PlayerCommand::Volume(_) => return Ok(false),
            }?
            .join()
        });
        match result {
            Ok(true) => Ok(()),
            Ok(false) => Err(format!("{id} did not accept the command")),
            Err(e) => Err(format!("cannot control {id}: {e}")),
        }
    }
}

impl Notices for Windows {
    fn watch(&self, on_notify: Box<dyn Fn(Notify) -> bool + Send>) {
        Unsupported.watch(on_notify);
    }
}

impl Desktop for Windows {
    /// Native Windows file dialog. Blocks; call off the UI thread.
    fn pick_files(&self) -> Result<Vec<std::path::PathBuf>, String> {
        Ok(rfd::FileDialog::new()
            .set_title("Send files")
            .pick_files()
            .unwrap_or_default())
    }

    /// Open Explorer with `path` selected.
    fn open_folder(&self, path: &std::path::Path) -> Result<(), String> {
        if !path.exists() {
            return Err(format!("Cannot open {}: file not found", path.display()));
        }
        // `/select,` and the path are one argument; an OsString keeps a non-UTF-8 name intact.
        let mut select = std::ffi::OsString::from("/select,");
        select.push(path);
        std::process::Command::new("explorer")
            .arg(select)
            .spawn()
            .map(drop)
            .map_err(|e| format!("Cannot open the folder: {e}"))
    }

    #[allow(unsafe_code)]
    fn open_file(&self, path: &std::path::Path) -> Result<(), String> {
        use std::os::windows::ffi::OsStrExt;
        use windows::{
            Win32::UI::Shell::{OAIF_EXEC, OPENASINFO, SHOpenWithDialog},
            core::PCWSTR,
        };
        let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let info = OPENASINFO {
            pcszFile: PCWSTR(path.as_ptr()),
            oaifInFlags: OAIF_EXEC,
            ..Default::default()
        };
        // Show Open With instead of invoking the shell's default verb on a downloaded file.
        use windows::Win32::System::Com::{
            COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize,
        };
        // SAFETY: this runs on a fresh background thread. The null-terminated path stays
        // alive through the dialog call, and successful COM initialization is balanced here.
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED)
                .ok()
                .map_err(|e| format!("Cannot open the file: {e}"))?;
            let result = SHOpenWithDialog(None, &info);
            CoUninitialize();
            result.map_err(|e| format!("Cannot open the file: {e}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_volume_never_guesses_unknown_media_ids() {
        assert_eq!(browser_exe("Chrome"), Some("chrome.exe"));
        assert_eq!(browser_exe("MSEdge"), Some("msedge.exe"));
        assert_eq!(browser_exe("Firefox-0123456789ABCDEF"), Some("firefox.exe"));
        assert_eq!(browser_exe("Firefox-other"), None);
        assert_eq!(browser_exe("Spotify.exe"), None);
        assert_eq!(browser_exe("not-chrome.exe"), None);
    }

    #[test]
    fn windows_timeline_uses_offsets_and_clamps_to_track() {
        let length = std::num::NonZeroU64::new(4);
        assert_eq!(timeline_ms(10_000, 50_000, 30_000), (length, 2));
        assert_eq!(timeline_ms(10_000, 50_000, 70_000), (length, 4));
        assert_eq!(timeline_ms(10_000, 50_000, 0), (length, 0));
        assert_eq!(timeline_ms(0, 9_999, 5_000), (None, 0));
        assert_eq!(timeline_ms(50_000, 10_000, 30_000), (None, 0));
    }
}
