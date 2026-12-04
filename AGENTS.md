# Lasso repository guide

Lasso is a Rust and Slint desktop client for KDE Connect on Linux and Windows. This file maps the codebase and records project conventions. It is not a harness or tool configuration.

## Repository map

| Path | What belongs there |
| --- | --- |
| `src/main.rs` | App startup, tray, preview and snapshot entry points |
| `src/state.rs`, `src/state/` | App state and event handling |
| `src/live.rs`, `src/live/` | KDE Connect integration, UI bindings, and live services |
| `src/live/whatsapp.rs`, `src/live/web_chat/` | WhatsApp Web setup and the Linux WebKit worker |
| `src/platform/` | Linux and Windows desktop adapters |
| `ui/app.slint`, `ui/panels/`, `ui/components/` | Window, panels, and shared Slint controls |
| `crates/kdeconnect-core/` | Lasso's KDE Connect engine fork; see `VENDOR.md` before editing |
| `scripts/`, `tests/` | Local checks, screenshots, and regression tests |

## Build and verify

- Linux: run `sh scripts/check.sh` before reporting code changes done. It runs formatting, Clippy, tests, a build, and an off-screen click. Use `sh scripts/snap.sh` for light and dark screenshots.
- Windows release build: `cargo build --locked --release --bin lasso`. The executable is `target/release/lasso.exe`.
- Run UI tests and screenshots only in Xvfb (`xvfb-run`, `SLINT_BACKEND=winit-software`). Do not open windows on the user's desktop. If the off-screen check cannot run, report that gap.
- Use `LASSO_PREVIEW=1` to run without the KDE Connect engine. For a live run, stop KDE Connect first: both bind port 1716. Back up `~/.config/kdeconnect` before a live run and diff it afterward.
- Ask before making system changes (`apt`, `sudo`).

## Integration boundaries

- Keep engine access in `src/live`. UI panels take typed models and emit typed callbacks.
- KDE Connect shares `~/.config/kdeconnect` with Lasso. Preserve exact file formats and do not add files there. Never read or overwrite `privateKey.pem` or `certificate.pem`.
- Do not merge engine updates from upstream blindly. Only paired devices may send packets to plugins. Preserve the certificate checks in `transport.rs`; add a test for each security-relevant engine change.
- No online lookups for contacts, phone artwork, or other data outside these two approved integrations:
  - **Local cover art:** `fetch_art` in `src/live/local_media.rs` sends the artist and title of the track playing on this computer to the iTunes Search API.
  - **WhatsApp Web:** Lasso may embed `https://web.whatsapp.com/` on Linux and Windows. Linux currently stores its WebKit session under `$XDG_DATA_HOME/lasso/whatsapp/` (default `~/.local/share/lasso/whatsapp/`). Keep embedded navigation on that origin, block pop-up windows, and allow only notification permission. Open user-clicked external HTTP(S) links in the default browser. Only WhatsApp-origin attachments, including its blob URLs, may download inside Lasso; never download an external link.

## UI layout

1. Reserve slots for names, status, badges, timestamps, artwork, and actions. Data changes must not move adjacent controls. Fade or elide long labels without shortening their accessible names.
2. Stretch with available window space and sensible bounds, not with a neighbor's content or visibility.
3. Reflow only for explicit navigation, expand/collapse, or content that must grow or wrap, such as messages and lists. Keep surrounding controls anchored and note why reflow is needed.
4. For layout changes, add a regression check to `scripts/check.sh`: vary live values at a fixed window size to check anchors, then resize to check responsive behavior.

## Deferred features

- Do not extend Run Command until the owner decides whether to disable it by default per device or remove it.
- Phone controls for this computer are parked unless requested: virtual input, presenter, system volume, local media, ring, screensaver inhibit, and pause on call.
