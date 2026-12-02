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
- No internet APIs, with one exception the owner approved: `fetch_art` in `src/live/local_media.rs` asks the iTunes Search API for the cover of the track playing on this computer. It sends the artist and title to Apple. No other lookup (contacts, phone art) goes online.
- Ask before system changes (apt, sudo).

## Scope limits
- Do not extend Run Command until the owner decides whether to disable it by default per device or remove it.
- Phone controls this computer (virtual input, presenter, system volume, this computer's media, ring this computer, screensaver inhibit, pause on call): parked by the owner. Do not start them unasked.
