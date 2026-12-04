# Lasso — Agent Guide

## Commands
- Run `sh scripts/check.sh` before reporting code changes done. It checks formatting, Clippy, tests, the build, and an off-screen click.
- Use `scripts/snap.sh` for light and dark screenshots in Xvfb.
- Use `LASSO_PREVIEW=1` to run without the engine. For a live run, stop KDE Connect first: both bind port 1716.

## Rules
- Run UI tests and screenshots only in Xvfb (`xvfb-run`, `SLINT_BACKEND=winit-software`). Never open windows on the user's desktop.
- `~/.config/kdeconnect` is shared with KDE Connect. Keep its exact file formats. Add no files there. Never overwrite `privateKey.pem` or `certificate.pem`, and never read them.
- Back up `~/.config/kdeconnect` before a live run, and diff it after.
- Keep engine access in the `src/live` module. UI panels take typed models and emit typed callbacks.
- `crates/kdeconnect-core` is Lasso's own engine, forked from upstream. Read `crates/kdeconnect-core/VENDOR.md` for its origin and past changes before editing. Do not merge upstream blindly. Keep the security checks, and add a test for each security-relevant change.
- Plugins must only receive packets from paired devices. Do not weaken the certificate checks in `transport.rs`.
- No internet APIs, with two exceptions the owner approved:
  - `fetch_art` in `src/live/local_media.rs` asks the iTunes Search API for the cover of the track playing on this computer. It sends the artist and title to Apple.
  - On Linux, `src/live/whatsapp.rs` embeds WhatsApp Web from `https://web.whatsapp.com/`. It loads WhatsApp's login and chat traffic and stores its WebKit session in `$XDG_DATA_HOME/lasso/whatsapp/` (default: `~/.local/share/lasso/whatsapp/`). Keep embedded navigation on that origin, deny pop-up windows, and allow only notification permission. User-clicked external HTTP(S) links open in the default browser. Only attachments from the WhatsApp Web origin (including its blob URLs) may download inside Lasso; never download an external link.
- No other lookup (contacts, phone art) goes online.
- Ask before system changes (apt, sudo).

## Layout decision ladder
1. Reserve fixed slots for names, status, badges, timestamps, artwork, and actions. Data changes must not move neighboring controls. Fade or elide long labels; keep their full accessible names.
2. Stretch only against available window space, with sensible bounds. A neighbor's content or visibility is not a resize signal; reserve its slot when needed.
3. Reflow only for explicit navigation, expand/collapse, or content that must wrap or grow (such as messages and lists). Keep surrounding controls anchored and note why the exception is needed.
4. For UI layout changes, run a regression test through `scripts/check.sh`: vary live values at a fixed window size, check that anchors stay put, then resize and check the intended responsive behavior.

## Scope limits
- Do not extend Run Command until the owner decides whether to disable it by default per device or remove it.
- Phone controls this computer (virtual input, presenter, system volume, this computer's media, ring this computer, screensaver inhibit, pause on call): parked by the owner. Do not start them unasked.
