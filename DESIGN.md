# Lasso — Design (draft)

Cross-platform KDE Connect desktop client. Linux first, then Windows and macOS.
The UI takes its design from Tether (macOS, GPL-2.0). No code is copied; only the layout and the UX ideas.

## Principles

1. **Invisible until needed.** The tray icon is home. Idle cost is close to zero.
2. **Works with the stock KDE Connect app.** Protocol v8 only. No custom phone app.
3. **Local only.** Peer-to-peer TLS, devices pinned by certificate fingerprint. No cloud and no telemetry.
4. **One UI, every OS.** The same look on Linux, Windows and macOS. Native behaviour (tray, notifications, file dialogs), but our own visual style.

## Stack

| Layer | Choice |
|---|---|
| Language | Rust |
| UI | Slint (GPLv3): windows plus `SystemTrayIcon` |
| Protocol engine | `kdeconnect-core` from cosmic-utils/kdeconnect (GPL-3.0-only), vendored in `crates/kdeconnect-core` and patched. Changes: `crates/kdeconnect-core/VENDOR.md` |
| Config | KDE Connect's own files in `~/.config/kdeconnect` (identity, `trusted_devices`, per-device plugin and run-command settings). Pairings work in both apps. Lasso never replaces an existing key or certificate and adds no files of its own. Only one of the two apps can run at a time (port 1716). |
| Process model | One process: the engine and the UI run together. No D-Bus contract (it does not exist on Windows or macOS). |

## Architecture

```
engine (protocol, TLS, plugins)
   └─ platform adapters (clipboard, input, media, volume, notifications)
   └─ app state ──> Slint UI (main window, tray)
```

Each capability has a list of backends, tried in order. This is the same idea as Valent's adapter priorities.

| Capability | Linux | Windows | macOS |
|---|---|---|---|
| Clipboard | `arboard` (Wayland data-control or X11), then the RemoteDesktop portal (GNOME) | `arboard` | `arboard` |
| Remote input | portal + libei, then X11 | `enigo` | `enigo` (needs the Accessibility permission) |
| Media | MPRIS | SMTC | MediaRemote / Now Playing |
| Volume | PulseAudio / PipeWire | WASAPI | CoreAudio |
| Notifications | `notify-rust` (D-Bus) | Toast | UserNotifications |

## Surfaces

### Tray

- Icon: connected or disconnected state.
- Menu: device name with battery %, Find, Lock, Send File, Clipboard, now-playing line, Connect a Device…, Open Lasso, Settings, Quit.
- Unpaired devices are never listed by default. The app looks for them only while the Connect dialog is open (Scan tab), or contacts one IP (Manual tab).
- Tether's rich popover is a later step: a small borderless window. Wayland does not let an app place its own window, so the position is not reliable there.

### Main window

```
┌──────────────┬─────────────────────────────────────┐
│ My Devices   │  [toolbar: Find  Lock  Clip  Send]  │
│ ▸ Pixel 9    │                                     │
│   Messages 1 │   content pane                      │
│   Notifs   2 │                                     │
│   Files    1 │                                     │
│   Commands   │                                     │
│ ▸ Galaxy Tab │                                     │
│ Nearby       │                                     │
└──────────────┴─────────────────────────────────────┘
```

- Sidebar: paired devices with Home, Messages, Files and Commands, plus unread badges. A "Nearby" group shows unpaired devices. Phone notifications live on Home, not in a separate page.
- Selected device header in the sidebar: name, connection state, battery and network; it opens the device list when more than one is paired.

### Overview pane

- Device status is in the sidebar header; the detail pane header holds quick actions only.
- Now Playing: artwork, title, artist, prev / play-pause / next, volume slider.
- Recent Files: icon, name, direction ("From/To <device>"), size, time, a progress bar while a transfer runs, a check mark when it is done.
- Home shows phone notification groups below Now Playing (when the phone sends any), with Reply, app actions, Dismiss and Clear all. Files and Recent Files use filename-based image, document, archive, video, code or generic icons, with readable two-line rows.
- Icons come from the `lucide-slint` build dependency (`IconSet.*`); only brand marks such as WhatsApp stay as SVG files.

### Messages pane

- Left column: search, conversation list (avatar, name, time, preview, unread dot).
- Right column: header with avatar and name, date separators, bubbles (incoming gray, outgoing accent), composer ("Text Message", send button).
- New conversation with Ctrl/Cmd+N and a "To" field. A SIM picker for dual-SIM phones.

### Notifications (on Home)

- List of mirrored notifications: app, title, body, time. Every row has a round 40 px picture left of the text. With the phone's picture (sender photo, else app icon), it fills the circle and an 18 px app badge sits at its lower right (like Android); without one, the app mark fills the circle as the fallback. Chat notifications list each message on its own line, with the sender in groups.
- Desktop popups (Windows toasts) use the same phone picture as a round app logo; without one, Windows shows Lasso's icon.
- App marks (`AppMark`): WhatsApp and Instagram use brand SVGs in `ui/icons/`, tinted `Theme.fg2`; other apps use Lucide (`Info` for Android System, else `Bell`).
- File rows use the same type scale as notification rows: `Heading` title, 13 px secondary detail.
- Inline reply when the phone allows it. "Copy Code" for one-time codes. Dismiss syncs back to the phone.
- A group with more than one notification has matching secondary-style expand/count and "Clear all" controls (32 px height, 8 px radius, neutral fill and outline). Clear all dismisses every clearable one; ongoing ones (music, downloads) stay.

### Pairing

- Full-page state: large device icon, the fingerprint in 4 rows of 8 bytes, Accept / Reject.

## Visual language

Rough values. Tune them in the prototype.

| Token | Value |
|---|---|
| Accent | `#2F6BFF` (blue), outgoing bubbles and the selected row |
| Neutral bubble | `#E9E9EB` light / `#3A3A3C` dark |
| Card | Rounded 10–12 px, subtle fill, no heavy borders |
| Buttons | 8 px corner radius for text and icon buttons. Primary: blue fill with white text, for the main action. Secondary: neutral fill and border, for alternatives such as Dismiss. Quiet: no fill at rest, for Cancel and Close. Disabled: muted and non-interactive. Conventions are the same in both themes. |
| Spacing | 4 px grid. Cards use 16 px padding. |
| Type | Inter (bundled `ui/fonts/InterVariable.ttf`, OFL). Title 20 semibold, body 13–14, caption 11 secondary |
| Avatars | Gray circle with initials. A person glyph for phone numbers. A photo when the contact has one. |
| Battery | Icon by level. Red at ≤15 % when not charging. |
| Theme | Follow the OS light/dark setting. Respect reduced motion. |

## Accessibility

- Every control has a label (Slint uses AccessKit).
- Full keyboard navigation in the sidebar, lists and composer.
- Status is never shown by colour alone.

## Quality checks

UI panels accept typed models and emit typed callbacks. Only the app adapter (`src/live.rs`) talks to the engine. Engine events go into `AppState` (`src/state.rs`), then `live::refresh` fills the window models. Preview (`LASSO_PREVIEW=1`) and snapshots (`LASSO_SNAPSHOT`) use built-in data and never start the engine.

- Run `sh scripts/check.sh` on Linux. It checks formatting, Clippy across the workspace and all targets, Slint warnings, the workspace tests, and a binary smoke test in Xvfb.
- Use unit tests for parsing and state rules, headless integration tests for UI input → typed event, and Xvfb for a few binary-level flows. Real-phone pairing and transfer tests are separate.
- Use structs and enums at app boundaries; keep optional data explicit and validate external input before using it. Handwritten Rust denies `unsafe`, `.unwrap()`, `.expect()`, `todo!`, `dbg!`, and ignored must-use results. The generated Slint module has scoped exceptions.

## Open questions

- Rich tray popover on Wayland: a layer-shell window per compositor, or just a menu?
- Clipboard on GNOME: the portal shows a permission dialog. Is that acceptable, or do we need a Shell extension?
- Packaging: AppImage / `.deb` / `.rpm` on Linux, MSI on Windows, DMG on macOS.
- The `lasso` crate name is taken on crates.io. Pick another name before publishing.

## Context for the next session

Research done so far (late November 2026). Read this before you start, so you don't redo it.

### State

- `~/Project/Side/lasso`: the UI prototype is done and connected to a real phone (pairing, battery, network, media, notifications, find, clipboard, send files, commands, tray). No commit yet.
- Reference clones, read-only, in `~/Project/Side/`:
  - `Tether/`: design source. `docs/images/hero.jpg` and `messages.jpg` are the target look. Views live in `Tether/Views/` (MainWindowView, OverviewPane, MessagesPane, MenuBarView, DesignSystem.swift).
  - `cosmic-kdeconnect/`: Rust engine to reuse. `kdeconnect-core` is desktop-agnostic (tokio, rustls, zbus, mpris, libpulse, notify-rust). `kdeconnect-service` holds D-Bus + varlink and the Wayland-only clipboard.
  - `valent/`: C/GTK reference for the adapter-priority pattern (`src/libvalent/{clipboard,input}`, `X-*AdapterPriority` in `src/plugins/*/*.plugin.desktop.in`).
- The Valent Flatpak was uninstalled. Its data is still in `~/.var/app/ca.andyholmes.Valent`.
- Host: Pop!_OS 24.04, COSMIC on Wayland, rustc 1.99. GTK4 is 4.14 and libadwaita 1.5, both too old for Valent.

### Decisions and why

- **Rust + Slint**: runs on Linux, Windows and macOS, has a built-in tray, and AccessKit is on by default.
  - libcosmic was rejected: the Windows build is broken (issue #1152) and it has no tray.
  - iced was rejected: no accessibility yet.
  - egui was rejected: its style does not suit a consumer app.
  - gpui was rejected: no official crate.
  - Tauri is the fallback, if we want HTML/CSS.
- **One process, no D-Bus contract**: D-Bus does not exist on Windows or macOS.
- **Adapters with fallbacks**: Mutter (GNOME) has no Wayland data-control. KWin has only `ext-data-control-v1`. COSMIC has the RemoteDesktop portal + libei (merged August 2026, present on this host).

### Gaps in cosmic-kdeconnect to fill

- `mousepad.rs` only parses packets. Input injection is missing, and so is presenter mode.
- Clipboard has no fallback for GNOME, X11, Windows or macOS.
- MPRIS, libpulse and D-Bus are Linux-only. They need a Windows and a macOS backend.

### Roadmap: every KDE Connect feature

Source: https://userbase.kde.org/KDEConnect (plugin list) and the Android app's plugins. Goal: all of them on Linux and Windows.

Phase 1, fix what exists:

- Test with a real phone and fix: send/receive files, media volume, clipboard, ring phone, ping, notification reply/dismiss/actions, incoming-call notification.
- Messages (SMS/MMS): wire `kdeconnect.sms.*` and contact names into the Messages pane.
- Config dir on Windows: `%LOCALAPPDATA%\kdeconnect`, like KDE Connect for Windows.
- Remove the Lock button: the Android app has no lock receiver.

Phase 2, larger pieces:

- Browse the phone's storage (SFTP) inside Lasso.
- Send this computer's notifications to the phone (Windows needs package identity).
- Share from the file manager and browser ("Send to phone").
- Add devices by IP from `customDevices` in `config`.
- Bluetooth transport.

Later (parked by the owner), phone controls this computer:

- Virtual input: touchpad and keyboard (`kdeconnect.mousepad.request`).
- Presentation control: slide keys and laser pointer (`kdeconnect.presenter`).
- System volume (`kdeconnect.systemvolume`).
- Control this computer's media players (`kdeconnect.mpris` as receiver).
- Ring this computer (`kdeconnect.findmyphone.request` as receiver).
- Inhibit the screensaver while a device is connected.
- Pause media during calls.
- Run Commands, see AGENTS.md "Later".

Not possible with the Android app: lock the phone, virtual display.
