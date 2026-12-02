//! Linux: the desktop portal for dialogs, MPRIS for players, and a D-Bus monitor for
//! notifications.

use std::collections::HashMap;

use kdeconnect_core::plugins::notification::LASSO_TOAST_HINT;

use zbus::{
    blocking::{Connection, MessageIterator},
    message::Type,
    zvariant::OwnedValue,
};

use super::{Desktop, Notices, Notify, PlayerCommand, Players, Repeat, Track, non_empty_clipboard};
use crate::state;

pub struct Linux;

/// Run one portal request on its own runtime. Blocks; call off the UI thread.
fn run_portal<T>(task: impl std::future::Future<Output = Result<T, String>>) -> Result<T, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?
        .block_on(task)
}

impl Desktop for Linux {
    fn clipboard_text(&self) -> Result<String, String> {
        let text = match arboard::Clipboard::new().and_then(|mut c| c.get_text()) {
            Ok(text) => text,
            // Some sources offer text only in types arboard skips; wl-paste asks the
            // compositor for any text type.
            Err(e) => {
                tracing::warn!("cannot read the clipboard: {e}");
                std::process::Command::new("wl-paste")
                    .args(["--no-newline", "--type", "text"])
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
                    .and_then(|o| String::from_utf8(o.stdout).ok())
                    .unwrap_or_default()
            }
        };
        non_empty_clipboard(text)
    }

    /// Native file dialog through the desktop portal.
    fn pick_files(&self) -> Result<Vec<String>, String> {
        run_portal(async {
            let request = ashpd::desktop::file_chooser::SelectedFiles::open_file()
                .title("Send files")
                .accept_label("Send")
                .modal(true)
                .multiple(true)
                .send()
                .await
                .map_err(|e| format!("Cannot open the file dialog: {e}"))?;
            match request.response() {
                Ok(files) => Ok(files
                    .uris()
                    .iter()
                    .filter_map(|u| state::file_uri_to_path(u.as_str()))
                    .filter_map(|p| p.into_os_string().into_string().ok())
                    .collect()),
                // Cancelled by the user.
                Err(ashpd::Error::Response(_)) => Ok(Vec::new()),
                Err(e) => Err(format!("The file dialog failed: {e}")),
            }
        })
    }

    /// Portal OpenURI.OpenDirectory.
    fn open_folder(&self, path: &str) -> Result<(), String> {
        let file = std::fs::File::open(path).map_err(|e| format!("Cannot open {path}: {e}"))?;
        run_portal(async {
            ashpd::desktop::open_uri::OpenDirectoryRequest::default()
                .send(&file)
                .await
                .map(drop)
                .map_err(|e| format!("Cannot open the folder: {e}"))
        })
    }
}

/// The engine registers the phone's players on D-Bus as `KDEConnect_…`; they belong to the
/// phone's own media source.
fn is_phone_player(bus: &str) -> bool {
    bus.contains("KDEConnect_")
}

fn all_players() -> Vec<mpris::Player> {
    mpris::PlayerFinder::new()
        .ok()
        .and_then(|finder| finder.find_all().ok())
        .unwrap_or_default()
}

fn track(player: &mpris::Player) -> Track {
    let meta = player.get_metadata().ok();
    let artist = meta
        .as_ref()
        .and_then(|m| m.artists())
        .map(|a| a.join(", "))
        .unwrap_or_default();
    Track {
        id: player.bus_name().into(),
        player: player.identity().into(),
        title: meta
            .as_ref()
            .and_then(|m| m.title())
            .unwrap_or_default()
            .into(),
        subtitle: if artist.is_empty() {
            player.identity().into()
        } else {
            artist.clone()
        },
        artist,
        // Only a local file. A web address would be a download, which is not allowed here.
        art_file: meta
            .as_ref()
            .and_then(|m| m.art_url())
            .and_then(state::file_uri_to_path)
            .filter(|p| p.is_file()),
        playing: matches!(
            player.get_playback_status(),
            Ok(mpris::PlaybackStatus::Playing)
        ),
        length_ms: meta
            .as_ref()
            .and_then(|m| m.length_in_microseconds())
            .map_or(0, |us| us / 1000),
        position_ms: player
            .get_position_in_microseconds()
            .map_or(0, |us| us / 1000),
        can_seek: player.can_seek().unwrap_or(false),
        volume: player
            .get_volume()
            .ok()
            .map(|v| (v.clamp(0.0, 1.0) * 100.0).round() as u8),
        shuffle: player.get_shuffle().ok(),
        repeat: player.get_loop_status().ok().map(|s| match s {
            mpris::LoopStatus::None => Repeat::Off,
            mpris::LoopStatus::Track => Repeat::Track,
            mpris::LoopStatus::Playlist => Repeat::All,
        }),
    }
}

impl Players for Linux {
    fn list(&self) -> Vec<Track> {
        all_players()
            .iter()
            .map(track)
            .filter(|t| !is_phone_player(&t.id))
            .collect()
    }

    fn control(&self, id: &str, command: PlayerCommand) {
        let Some(player) = all_players().into_iter().find(|p| p.bus_name() == id) else {
            return;
        };
        let result = match command {
            PlayerCommand::Previous => player.previous(),
            PlayerCommand::PlayPause => player.play_pause(),
            PlayerCommand::Next => player.next(),
            PlayerCommand::Shuffle(on) => player.set_shuffle(on),
            PlayerCommand::Repeat(repeat) => player.set_loop_status(match repeat {
                Repeat::Off => mpris::LoopStatus::None,
                Repeat::Track => mpris::LoopStatus::Track,
                Repeat::All => mpris::LoopStatus::Playlist,
            }),
            PlayerCommand::Volume(percent) => {
                player.set_volume(f64::from(percent.min(100)) / 100.0)
            }
            // Absolute, so the position that moved while the user dragged does not matter. A
            // player that gives no track id (rare) gets a relative seek instead.
            PlayerCommand::Seek(ms) => {
                match player.get_metadata().ok().and_then(|m| m.track_id()) {
                    Some(track) => player
                        .set_position_in_microseconds(track, u64::try_from(ms).unwrap_or(0) * 1000),
                    None => player
                        .get_position_in_microseconds()
                        .and_then(|now| player.seek(ms * 1000 - i64::try_from(now).unwrap_or(0))),
                }
            }
        };
        if let Err(e) = result {
            tracing::warn!("cannot control {}: {e}", player.identity());
        }
    }
}

/// `Notify(app_name, replaces_id, app_icon, summary, body, actions, hints, timeout)`.
type NotifyArgs = (
    String,
    u32,
    String,
    String,
    String,
    Vec<String>,
    HashMap<String, OwnedValue>,
    i32,
);

/// Peek at `Notify` calls on the session bus (monitor mode). The desktop still shows them
/// as usual; this only reads copies.
fn monitor(on_notify: &(dyn Fn(Notify) -> bool + Send)) -> zbus::Result<()> {
    let connection = Connection::session()?;
    connection.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus.Monitoring"),
        "BecomeMonitor",
        &(
            vec!["type='method_call',interface='org.freedesktop.Notifications',member='Notify'"],
            0_u32,
        ),
    )?;
    for message in MessageIterator::from(&connection) {
        let message = message?;
        let header = message.header();
        if header.message_type() != Type::MethodCall
            || header.member().map(|m| m.as_str()) != Some("Notify")
        {
            continue;
        }
        let Ok(args) = message.body().deserialize::<NotifyArgs>() else {
            continue;
        };
        if args.6.contains_key(LASSO_TOAST_HINT) {
            continue;
        }
        let notify = Notify {
            app_name: args.0,
            replaces_id: args.1,
            serial: header.primary().serial_num().get(),
            summary: args.3,
            body: args.4,
        };
        if !on_notify(notify) {
            break;
        }
    }
    Ok(())
}

impl Notices for Linux {
    /// If the bus refuses monitoring, PC notifications just stay off.
    fn watch(&self, on_notify: Box<dyn Fn(Notify) -> bool + Send>) {
        std::thread::spawn(move || {
            if let Err(e) = monitor(&*on_notify) {
                tracing::warn!("cannot read this computer's notifications: {e}");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_phones_mirrored_players_are_not_local() {
        assert!(is_phone_player(
            "org.mpris.MediaPlayer2.KDEConnect_p_Spotify"
        ));
        assert!(!is_phone_player("org.mpris.MediaPlayer2.mpv"));
    }
}
