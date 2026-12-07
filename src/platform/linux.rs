//! Linux: the desktop portal for dialogs, MPRIS for players, and a D-Bus monitor for
//! notifications.

use std::collections::HashMap;

pub(crate) const LASSO_TOAST_HINT: &str = "x-lasso-toast";

use zbus::{
    blocking::{Connection, MessageIterator},
    message::Type,
    zvariant::OwnedValue,
};

use super::{Desktop, Notices, Notify, Percent, PlayerCommand, Players, Repeat, Track};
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
    /// Native file dialog through the desktop portal.
    fn pick_files(&self) -> Result<Vec<std::path::PathBuf>, String> {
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
                    .collect()),
                // Cancelled by the user.
                Err(ashpd::Error::Response(_)) => Ok(Vec::new()),
                Err(e) => Err(format!("The file dialog failed: {e}")),
            }
        })
    }

    /// Portal OpenURI.OpenDirectory.
    fn open_folder(&self, path: &std::path::Path) -> Result<(), String> {
        let file = std::fs::File::open(path)
            .map_err(|e| format!("Cannot open {}: {e}", path.display()))?;
        run_portal(async {
            ashpd::desktop::open_uri::OpenDirectoryRequest::default()
                .send(&file)
                .await
                .map(drop)
                .map_err(|e| format!("Cannot open the folder: {e}"))
        })
    }

    fn open_file(&self, path: &std::path::Path) -> Result<(), String> {
        let file = std::fs::File::open(path).map_err(|e| format!("Cannot open the file: {e}"))?;
        run_portal(async {
            ashpd::desktop::open_uri::OpenFileRequest::default()
                .send_file(&file)
                .await
                .and_then(|request| request.response())
                .map_err(|e| format!("Cannot open the file: {e}"))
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
    Track {
        id: player.bus_name().into(),
        player: player.identity().into(),
        title: meta
            .as_ref()
            .and_then(|m| m.title())
            .unwrap_or_default()
            .into(),
        artist: meta
            .as_ref()
            .and_then(|m| m.artists())
            .map(|a| a.join(", "))
            .unwrap_or_default(),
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
            .filter(|&us| us > 0)
            .map(|us| us / 1000),
        position_ms: player
            .get_position_in_microseconds()
            .map_or(0, |us| us / 1000),
        seekable: player.can_seek().unwrap_or(false),
        volume: player.get_volume().ok().map(Percent::from_level),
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

    fn control(&self, id: &str, command: PlayerCommand) -> Result<(), String> {
        let player = all_players()
            .into_iter()
            .find(|p| p.bus_name() == id)
            .ok_or_else(|| format!("{id} is no longer playing"))?;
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
            PlayerCommand::Volume(percent) => player.set_volume(percent.level()),
            // Absolute, so the position that moved while the user dragged does not matter. A
            // player that gives no track id (rare) gets a relative seek instead.
            PlayerCommand::Seek(ms) => {
                let target = ms.saturating_mul(1000);
                match player.get_metadata().ok().and_then(|m| m.track_id()) {
                    Some(track) => player.set_position_in_microseconds(track, target),
                    None => player.get_position_in_microseconds().and_then(|now| {
                        let offset = i128::from(target) - i128::from(now);
                        player.seek(offset.clamp(i64::MIN.into(), i64::MAX.into()) as i64)
                    }),
                }
            }
        };
        result.map_err(|e| format!("cannot control {}: {e}", player.identity()))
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

/// `replaces_id` 0 asks for a new notification, so the call's own D-Bus serial names it;
/// otherwise the app updates the notification it names.
fn notify_key(replaces_id: u32, serial: u32) -> u32 {
    if replaces_id == 0 {
        serial
    } else {
        replaces_id
    }
}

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
            key: notify_key(args.1, header.primary().serial_num().get()),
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

    #[test]
    fn an_update_keeps_the_key_of_the_notification_it_replaces() {
        assert_eq!(notify_key(0, 7), 7);
        assert_eq!(notify_key(3, 7), 3);
    }
}
