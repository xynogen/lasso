# Lasso — Agent Guide

## Commands
- `sh scripts/check.sh` (`mise run check`) — the gate: fmt, workspace clippy `-D warnings`, workspace tests, build, Xvfb click test. Run before you report done.
- `scripts/snap.sh [device,section] [tab-presses]` — screenshot light and dark to `/tmp/lasso-{light,dark}.png` in Xvfb.
- `LASSO_PREVIEW=1 ./target/debug/lasso` — mock data, no engine. Without it the app starts the real engine on port 1716.

## Rules
- Code comments are hints, not truth. Read the full function and the code it calls before you change or rely on it.
- Run UI tests and screenshots only in Xvfb (`xvfb-run`, `SLINT_BACKEND=winit-software`). Never open windows on the user's desktop.
- `~/.config/kdeconnect` is shared with KDE Connect. Keep its exact file formats. Add no files there. Never overwrite `privateKey.pem` or `certificate.pem`, and never read them.
- Back up `~/.config/kdeconnect` before a live run, and diff it after.
- Only `src/live.rs` talks to the engine. UI panels take typed models and emit typed callbacks.
- List every change to `crates/kdeconnect-core` in `crates/kdeconnect-core/VENDOR.md`.
- Plugins must only receive packets from paired devices. Do not weaken the certificate checks in `transport.rs`.
- No internet APIs, with one exception the owner approved: `fetch_art` in `src/live/local_media.rs` asks the iTunes Search API for the cover of the track playing on this computer. It sends the artist and title to Apple. No other lookup (contacts, phone art) goes online.
- Ask before system changes (apt, sudo).

## Traps
- KDE Connect and Lasso cannot run at the same time: both bind port 1716.
- Generated Slint API: read the newest `target/debug/build/lasso-*/out/app.rs`. `Tray` is not a window: use `Tray::as_weak`, not `ComponentHandle`.
- Slint 1.19: an element inside `if` cannot be reached by id from outside. Inherited properties need `self.`. A width that depends on its layout causes a binding loop; measure with a hidden `Text`.
- `ModelRc::from([..])` works; for a `Vec` use `ModelRc::new(VecModel::from(v))`.
- New `state::Changed` fields: build with `Changed::all()` or `..Changed::all()`.

## Read before
- Engine change → `crates/kdeconnect-core/VENDOR.md`.

## Later
- Run Command (`plugins/run_command.rs`): a paired phone can run any command in this computer's list (`sh -c` / `cmd /C`). Decide later: off by default per device, or remove the feature. Do not extend it until then.
- Phone controls this computer (virtual input, presenter, system volume, this computer's media, ring this computer, screensaver inhibit, pause on call): parked by the owner. Do not start them unasked.
