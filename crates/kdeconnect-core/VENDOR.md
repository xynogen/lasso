# kdeconnect-core (vendored)

Source: https://github.com/cosmic-utils/kdeconnect, `kdeconnect-core/`, commit
`b30a6b1438ba408cad59d4c7f7d51d91d39c92d6` (v0.11.2). License: GPL-3.0-only
(see `LICENSE`).

## Local changes

Storage now uses KDE Connect's own files in `~/.config/kdeconnect`, so pairings
work in both apps. Existing files are never replaced.

- `config.rs`: identity comes from `privateKey.pem`, `certificate.pem` and
  `config` (`[General] name`). The device ID is the certificate's common name.
  A new key and certificate are made only when both files are missing, in KDE
  Connect's format. Removed: `device_id`, `device_cert@*.pem`, `device_key@*.pem`.
- `trust.rs` (new): paired devices are read from and written to
  `trusted_devices` (QSettings INI). Replaces the per-device `<id>.ron` files.
- `qsettings.rs` (new): line-based INI reader/writer. Unchanged lines stay as written.
- `plugin_config.rs`: per-device plugin state is `<id>/config`, `[Plugins]
  kdeconnect_<name>Enabled`. Replaces `<id>_plugins.json`.
- `plugins/run_command.rs`: commands are read from
  `<id>/kdeconnect_runcommand/config`. A phone can no longer add commands to
  this computer; its own list is reported to the app instead.
- Removed `hidden_conversations.rs` and `sms_read_state.rs` (applet-only JSON
  files outside KDE Connect's format). Unpair now removes only the
  `trusted_devices` entry, like KDE Connect.

Security:

- `transport.rs`: after TLS, the peer certificate's common name must equal its
  device ID, and a paired device must present the certificate stored in
  `trusted_devices`. Otherwise the connection is closed.
- `lib.rs`: packets from unpaired devices no longer reach plugins (as in KDE
  Connect). Before, any device on the network could send RunCommand requests.
- Notification bodies are no longer logged.

Features:

- `plugins/notification.rs`: each notification (including `isCancel`) is
  sent to the app as `ConnectionEvent::Notification`. Desktop popups are
  shown only for new, non-silent notifications.
- `lib.rs`: on paired-device reconnect or new pairing, request the phone's
  already-active notifications (`notification.request` with `request: true`)
  when the notification plugin is enabled. Android sends them as silent updates,
  so they populate the list without desktop popups.
- `lib.rs`: also request the SMS conversation list on new pairing, and only
  request contacts on reconnect when that plugin is enabled. Battery and
  connectivity state are pushed by Android on connect; SFTP browsing remains
  user-initiated rather than mounting phone storage on every reconnect.
- `lib.rs`: when the phone replies with the SMS conversation list, request
  up to 50 recent messages for each of at most 50 distinct threads. Track
  requests per device and reset them on reconnect/disconnect, so history
  replies and subsequent updates cannot trigger a request loop.
- `plugins/sms.rs`: accept Android's boolean `read` field as well as older
  numeric flags. Without this, deserialization rejected the entire SMS batch
  before its messages could reach the UI or trigger history requests.
- `plugins/notification.rs`: reads `conversation` (sender + text per message) and
  `groupName`. The icon payload (Android sends the sender photo, else the app
  icon, once per hash) is saved to the cache as `<device>_<hash>.png`; the hash
  must be hex, at most 64 chars, and the payload at most 4 MB. A finished
  download is sent as `ConnectionEvent::NotificationIcon` and only attaches to
  a notification that still exists. The desktop popup waits for the download
  and shows the picture; on Windows it goes through `tauri-winrt-notification`
  (already in the tree via notify-rust) as a round app logo, since notify-rust
  only places images below the text. `windows_app_id()` holds the AppUserModelID
  registration shared with `toast()`.
- `lib.rs`: paired-device reconnect also requests the phone's MPRIS player list.
  Each player then reports its current track; its advertised album art is
  requested over the existing payload-transfer path.
  Queue the MPRIS list request before contacts and SMS on reconnect so the
  now-playing card does not wait behind message history.
- `plugins/mpris.rs`: no 5 s now-playing poll. The phone pushes changes; the
  app ticks the position locally. `album_art_key(url)` names the cached art
  file, so the app can match a finished download to the current track.
  On disconnect, forget requested art URLs so reconnect can fetch the same
  track's cover again.
  `cached_album_art` resolves an existing file for the same device, player,
  and URL so the UI can show it immediately while a fresh transfer is requested.
  `MprisLoopStatus` compares by value. The phone-player D-Bus bridge exposes
  `CanControl` and a writable MPRIS `Volume` (0–1 mapped to KDE Connect's
  `setVolume` 0–100). It does not claim the requested volume until a phone
  update arrives; Android's media session can leave the volume unchanged.
- `plugin_interface.rs`: the finished album-art download
  (`Mpris::TransferringArt { transferring_album_art: false }`) also goes to
  the app, not only to the D-Bus MPRIS bridge.
- `lib.rs`: uploads record the local source path in `TransferInfo.path`.
- `transport.rs`: no 60 s UDP broadcast loop. `send_identity(addr)` sends
  once. Broadcasts from unpaired devices are ignored unless discovery is on.
  New `AppEvent::Scan(bool)` (discovery on/off, announces on start) and
  `AppEvent::ConnectTo(addr)` (identity to one IP, like KDE Connect's
  "add device by IP").

Windows build:

- `Cargo.toml`: `mpris` and `libpulse-binding` are Linux-only dependencies;
  unused `ashpd` removed.
- `plugins/mpris.rs`: local-player MPRIS (reading and controlling this
  computer's players) is Linux-only; elsewhere the player list is empty. The
  phone-player data still reaches the app; the D-Bus bridge that shows phone
  players in desktop media controls is Linux-only.
- `lib.rs`: all desktop notifications go through `toast()`. On Windows it
  registers the AppUserModelID `Lasso` (`HKCU\Software\Classes\AppUserModelId`)
  so toasts are not shown as "Windows PowerShell".
- `plugins/systemvolume.rs` (PulseAudio) is Linux-only; on other systems
  `SystemVolumeRequest` packets are ignored.
- `plugins/ping.rs`: on non-Linux the ping notification has no reply action.
- `plugins/run_command.rs`: commands run with `cmd /C` on Windows.
- `plugins/share.rs`: on Windows only `http(s)` URLs are opened (with
  `explorer`); others are shown as a notification.
- `crypto.rs`: new `privateKey.pem`/`certificate.pem` are written with LF line
  endings on every OS.
- `config.rs`: on Windows `base_dir()` is `%LOCALAPPDATA%\kdeconnect`, the
  directory KDE Connect for Windows uses (was `%APPDATA%`).

Robustness: no `unwrap`/`expect` outside tests; a busy UDP port is an error
instead of `process::exit`; `StateUpdated` carries the device ID.
