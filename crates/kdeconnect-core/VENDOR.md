# kdeconnect-core (Lasso's engine, forked)

This crate is now Lasso's own code. Upstream is the origin only; it is not
merged. The list below is history of how it differs from upstream.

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
- `transport.rs`: the TCP listener sets `SO_REUSEADDR` on Unix only. On
  Windows that option lets a socket bind a port another program already
  listens on, unless that program set `SO_EXCLUSIVEADDRUSE`. Start now fails
  with `AddrInUse` instead (`engine_start_fails_if_tcp_port_is_busy`).

Features:

- `plugins/notification.rs`: each notification (including `isCancel`) is
  sent to the app as `ConnectionEvent::Notification`. Desktop popups are
  shown only for new, non-silent notifications.
- `lib.rs` / `plugins/notification.rs`: mark Lasso-generated Linux desktop
  popups with a D-Bus hint so the desktop monitor does not import them as
  independent PC notifications.
- `lib.rs`: on paired-device reconnect or new pairing, request the phone's
  already-active notifications (`notification.request` with `request: true`)
  when the notification plugin is enabled. Android sends them as silent updates,
  so they populate the list without desktop popups.
- `lib.rs`: also request the SMS conversation list on new pairing, and only
  request contacts on reconnect when that plugin is enabled. Battery and
  connectivity state are pushed by Android on connect; SFTP browsing remains
  user-initiated rather than mounting phone storage on every reconnect.
- `plugins/sms.rs`: accept Android's boolean `read` field as well as older
  numeric flags. Without this, deserialization rejected the entire SMS batch
  before its messages could reach the UI.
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
  Album art downloads to `<name>.art.part` and is renamed when complete, so a
  reader never sees a half-written cover.
  For Linux players, read the initial volume from the player and publish
  volume-only changes on the existing discovery tick even if the player
  does not emit a signal. Skip phone mirrors and unavailable D-Bus entries.
  Clamp remote volume writes to 0–100; `lib.rs` sends MPRIS state only to
  paired devices with the plugin enabled.
- `plugin_interface.rs`: the finished album-art download
  (`Mpris::TransferringArt { transferring_album_art: false }`) also goes to
  the app, not only to the D-Bus MPRIS bridge.
- `config.rs` / `transport.rs`: advertise system volume on Linux and filter
  its capabilities when the per-device plugin is disabled.
- `lib.rs`: start system volume sync on pairing or reconnect, stop it on
  disconnect or unpair, and send updates only to paired devices with the
  plugin enabled.
- `plugins/systemvolume.rs`: publish the current PulseAudio sink state before
  accepting remote changes. Send per-sink updates for volume, mute and default
  output changes; send a full list on request or when the sink layout changes.
  Validate remote sink names and clamp volume writes to the advertised range.
- `lib.rs`: uploads record the local source path in `TransferInfo.path`.
- `transport.rs`: no 60 s UDP broadcast loop. `send_identity(addr)` sends
  once. Broadcasts from unpaired devices are ignored unless discovery is on.
  New `AppEvent::Scan(bool)` (discovery on/off, announces on start) and
  `AppEvent::ConnectTo(addr)` (identity to one IP, like KDE Connect's
  "add device by IP").
- `transport.rs`: probe idle TCP connections after 15 seconds and retry three
  times at five-second intervals. Report one disconnect on a read or write
  failure, after the connection has been registered, so the app goes offline
  without sending a KDE Connect ping.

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

Engine rework (see `.pi/plans/engine-rework.md`):

- `transport.rs`: packet lines are capped at 16 MiB (`read_packet_line`); a
  longer line closes the connection instead of growing memory without bound.
- `lib.rs`: one outgoing gate (`outgoing_gate`) for `SendPacket` and
  `SendPaylod`. Every payload needs a paired device with its owning plugin on;
  a payload no plugin owns is refused. Before, payloads were not gated at all.
- `trust.rs`: `TrustStore` replaces the free functions and `static LOCK`. The
  app opens it (`TrustStore::open`) and passes it to `KdeConnectCore::new`; the
  engine, transports and `DeviceManager` share its in-memory cache, so the
  handshake and discovery no longer read the file. Each change is still a
  read-modify-write of the file, so groups KDE Connect wrote stay. An unreadable
  certificate is logged and treated as not trusted (before: silently dropped).
- Typed packet bodies. `plugin_interface.rs`: every incoming body is decoded
  once into `Incoming` (one variant per handled type); a malformed body is
  logged with its type instead of silently dropped. Contacts bodies are
  structs (`ContactsUids`, `ContactsVcards`), not hand-walked JSON.
  Outgoing: `ProtocolPacket::new` is private; packets come from typed bodies
  (`from_body`, `from_body_with_payload`, `empty`). New body types:
  `NotificationRequest`, `NotificationReply`, `NotificationAction`, `SmsSend`,
  `SmsConversationRequest`, `SftpRequest`. A test pins each to its old wire JSON.
  `SftpInfo` has a hand-written `Debug` that hides the password.
  Removed dead code: `PluginRegistry::send`, `Ping::send_packet`,
  `MprisRequest::send_packet`, `Mpris::send_art`, `ShareRequest::send_file`,
  `build_send_packet`, `SmsOutgoingAttachment`, `guess_mime_type`, `has_unread`.
  App ping and MPRIS requests go straight to `CoreEvent::SendPacket`.
- `PluginId` enum (`plugin_config.rs`) replaces plugin-name strings. It owns the
  KDE Connect key (`kdeconnect_<name>Enabled`), the default (mousepad and
  presenter off), and the packet mapping (`PluginId::of`). `PluginRegistry`,
  the outgoing gate, `AppEvent::SetPluginEnabled` and the config file use it.
  The handshake capability filter is derived from `PluginId::of` instead of a
  second hand-kept table; a test pins its result. SFTP packets now map to
  `PluginId::Sftp`, so a disabled SFTP plugin also gates incoming `kdeconnect.sftp`
  (before, only its capability was hidden).
- `lib.rs`: the event loop owns the live connections (`links: HashMap<DeviceId,
  Link>`, `Link { conn_id, writer }`). This replaces `writer_map` and
  `conn_id_map`, two `Arc<Mutex>` maps that were never shared outside the loop;
  `core_events` and `kde_events` held the `writer_map` lock across every
  `.await` in their `match`. `pending_pair` was removed: it was only ever
  cleared, never read. The stale-`Disconnected` rule is `is_stale`, with a test.
- `PluginRegistry` is a plain map owned by the event loop (no `Arc<RwLock>`);
  `is_plugin_enabled` is synchronous. Fix: the registry is now loaded from the
  device's config on every connect. Before, it was filled only when the user
  toggled a plugin, so after a restart every plugin counted as on: packets of a
  disabled plugin reached it and the outgoing gate let its data out.
- `DeviceManager` is a plain map owned by the event loop (was
  `Arc<RwLock<HashMap>>` shared with pairing and the MPRIS bridge).
  `PairingManager` is gone: `pairing::handle_pair_request(&mut DeviceManager, id)`
  is a function with tests. The MPRIS bridge sends `CoreEvent::Broadcast`
  instead of reading the device list; the event loop sends it to each open
  connection through the same outgoing gate as `SendPacket` (no change in who
  receives MPRIS packets).
  `lib.rs`, `device.rs`, `pairing.rs` and `plugin_interface.rs` hold no locks.
- Outgoing gate enforced by type. A connection's writer accepts only
  `Sendable`, which only `KdeConnectCore::clear` can build, so an ungated write
  does not compile. The gate fails closed: only `kdeconnect.pair` and
  `kdeconnect.identity` go to an unpaired device; plugin data needs a paired
  device with the plugin on; types no plugin owns are never sent. This matches
  the Android app, which drops every non-pair packet from an unpaired device.
  Fix: `AppEvent::SendPacket` wrote the app's packets (SMS, clipboard, find my
  phone, notification replies, Run Command, SFTP) straight to the connection
  with no paired check, so they could reach a device that was never paired.
  The on-connect requests (MPRIS, contacts, SMS, notifications) share one
  `request_phone_state`. Checked against Android's `PairingHandler.kt`; the pair
  `timestamp` of protocol 8 was already sent.
- Plugin globals moved into engine-owned state. `PA_CONNECTIONS` is gone: the
  `PluginRegistry` owns one `PaConnection` per device (`start_volume`,
  `device_gone`); dropping it ends the PulseAudio worker. `TELEPHONY_CALL_TX` is
  gone: `monitor_mpris` returns the `CallSignal` and telephony gets it from the
  registry. The call signal is now unbounded and the MPRIS thread acts on the
  latest value, so a "call ended" can no longer be dropped by a full queue
  (before, a bounded queue of 1 and `send` could block the event loop).
- Clipboard sync without a button: `AppEvent::ShareClipboard(text)` sends text
  copied on this computer to every linked device, through the gate (paired,
  clipboard plugin on). The app polls the clipboard and drops echoes of the
  phone's own copies.
- Dead links are noticed in about 8 s (`transport.rs`, `LINK_TIMEOUT`): probes
  every 2 s once idle, 3 unanswered probes end the link, and
  `TCP_USER_TIMEOUT` of 8 s next to the keepalive. Keepalive only probes idle sockets; with media
  updates in flight Linux retried unacknowledged data for ~15 min
  (`tcp_retries2`), so a phone that left the network still showed as connected.
- Volume changes of players on this computer reach the phone at once
  (`mpris.rs`, `Event::VolumeChanged`) instead of on the 2 s poll, so the
  phone's slider no longer jumps back.
- Phone storage without sshfs (`plugins/sftp.rs`, new deps `russh`,
  `russh-sftp`). `Storage` speaks SFTP to the phone's server directly:
  `AppEvent::ListPhoneFolder` answers with `ConnectionEvent::PhoneFolder`,
  `AppEvent::DownloadPhoneFile` saves to Downloads with transfer progress and
  cancel. Lazy: the start request goes out on first use; one session per device
  is reused, closed after 60 s idle and on disconnect. Security: the SSH server
  key must equal the key of the paired certificate (Android reuses it), and the
  phone's `ip` field is ignored for the paired link's address. Decodes Android's
  `errorMessage` and `serverRunning` replies (the old `SftpInfo` rejected them
  as "missing field ip"). Removed: sshfs mounting, `Mounts`, the preflight
  global, and `AppEvent::Shutdown` (nothing outlives the process now).
- File transfers can be cancelled (`filetransfer.rs`): `Transfers` in the registry
  holds a cancel switch per running transfer; `AppEvent::CancelTransfer(id)` flips
  it. Waiting for the connection and copying both stop; the state becomes
  `cancelled` (not `failed`), and the partial download is deleted with its
  temporary file.
- PC cover to the phone (`plugins/local_art.rs`, `mpris.rs`). The app publishes
  its cover choice per player (`AppEvent::LocalArt`); the engine advertises it as
  `kdeconnect://lasso-art/<content hash>` instead of the player's raw
  `mpris:artUrl`, and serves an art request only for the URL it offers now.
  Before, any `file://` path the phone named was opened and sent. A new offer
  re-sends that player's Info so a phone already holding the old status updates.
- `telephony.rs`: fixed call-end handling. Android's `TelephonyPlugin.java` ends
  a call by re-sending the last event with `isCancel` set to the string
  `"true"`; `is_cancel: Option<bool>` rejected it, so the whole packet was
  dropped and local players paused for the call never resumed. `isCancel` now
  accepts a bool or a string. Tests pin the Android shapes for telephony,
  notification, battery and connectivity packets.
- `sftp.rs`: mounts are released. `unmount` and `unmount_all` existed but were
  never called, so a mount under `~/KDE Connect/` stayed after quit and unpair
  and went stale. Unpair now unmounts that device in the background; quitting
  sends `AppEvent::Shutdown`, which unmounts everything (bounded at 15 s) before
  the app exits (`live::Shutdown`, waited on for at most 20 s). `MOUNTS` and
  `OP_LOCKS` are one engine-owned `Mounts` handle in the registry. Removed the
  unused `open_mounted` and `mounted_devices`. A plain disconnect keeps the
  mount, as KDE Connect does. `PREFLIGHT_PASSED` stays global: it caches a fact
  about this machine (sshfs installed), not per-device state.
- `sftp.rs`: fixed a panic. The mount-name fallback sliced the device ID by
  bytes (`&id[..8]`); a non-ASCII ID from the network panicked the task.
- Removed unused `ron`, the `once_cell` dependency (std `LazyLock`), and leftover
  COSMIC text and comments.
- `AppEvent::SendFiles` takes `PathBuf`s, and `ShareRequest::share_file` makes one request
  per file. Before, `share_files` silently skipped a missing file or a name that is not
  UTF-8. Now every picked file ends as a transfer: sent, or failed with the reason
  (`a_shared_file_needs_a_utf8_name_and_is_never_dropped_silently`).
- Folder listings return the request ID on success and failure, so a late reply
  cannot change a newer request for the same folder. A refused download reports a
  failed transfer instead of changing the open folder.
- The initial SMS list request reports whether the engine queued it and when the
  wait ends. No reply is not treated as an empty conversation list.
- `DeviceId` supports ordered maps and string lookups without changing the wire format.
- Transfers keep native local paths and report a terminal status when an unfinished
  transfer is dropped. Album art cache reads and writes use the same path rule.
- Cover downloads stage in separate temporary files and publish only after the
  download finishes. Incoming battery percentages outside `0..=100` are rejected.
- `TransferKind` replaces separate direction, device, and source-path fields for
  phone transfers. Lasso keeps local downloads in its own transfer model.
- Battery packets and device updates share the bounded `Percent` type.
- `DeviceType` stays typed through the connection and trust store. Known type
  labels are unchanged, and an unrecognized type does not overwrite a saved label.

Robustness: no `unwrap`/`expect` outside tests; a busy UDP port is an error
instead of `process::exit`; `StateUpdated` carries the device ID.
