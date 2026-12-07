#!/bin/sh
# Local quality gate. Run from any directory; the GUI smoke test stays in Xvfb.
set -eu
cd "$(dirname "$0")/.."
for tool in xvfb-run xdotool xauth timeout; do
    command -v "$tool" >/dev/null || { printf 'Missing smoke-test tool: %s\n' "$tool" >&2; exit 1; }
done
export SLINT_COMPILER_DENY_WARNINGS=1
# Cargo never removes old test binaries (~700 MB each), so target grows without bound.
# ponytail: over 10 GB means a full rebuild; use cargo-sweep if that gets slow.
if [ "$(du -sk target 2>/dev/null | cut -f1)" -gt 10485760 ]; then
    echo 'target/ is over 10 GB: cargo clean'
    cargo clean
fi
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo build --locked --bin lasso

if [ "$(uname -s)" = Linux ]; then
    timeout 30s env -u WAYLAND_DISPLAY LASSO_TEST_XVFB=1 xvfb-run -a \
        cargo test --locked --lib native_child_passes_toast_clicks_to_slint -- --ignored
    timeout 30s env -u WAYLAND_DISPLAY LASSO_TEST_XVFB=1 xvfb-run -a \
        cargo test --locked --lib clipboard_text_and_image_are_read_separately -- --ignored
    timeout 30s env -u WAYLAND_DISPLAY LASSO_TEST_XVFB=1 xvfb-run -a \
        cargo test --locked --lib pasted_image_reaches_the_file_input_or_reports_why_not -- --ignored
fi

raw=$(mktemp)
trap 'rm -f "$raw"' EXIT
# The click is deliberately on the preview only; the handler logs an ID and never executes a command.
output=$(timeout 15s env -u WAYLAND_DISPLAY SLINT_BACKEND=winit-software LASSO_SNAPSHOT="$raw" \
    LASSO_DARK=1 LASSO_SELECT=0,3 LASSO_TABS=0 xvfb-run -a -s '-screen 0 1280x800x24' sh -c '
        (
            window=$(xdotool search --sync --onlyvisible --name "^Lasso$")
            width=$(xdotool getwindowgeometry --shell "$window" | awk -F= '\''$1 == "WIDTH" { print $2 }'\'')
            xdotool mousemove --window "$window" "$((width - 60))" 140 click 1
        ) &
        click=$!
        ./target/debug/lasso && wait "$click"
    ' 2>&1) || { printf '%s\n' "$output" >&2; exit 1; }
if [ ! -s "$raw" ] || ! printf '%s\n' "$output" | grep -qx 'preview: run-command lock-screen'; then
    printf 'UI smoke test failed: Run did not produce the expected event or screenshot\n%s\n' "$output" >&2
    exit 1
fi
printf 'UI smoke test passed: Commands → Run (Xvfb, preview)\n'

# Settings renders in both schemes on a small and a wide screen.
for dark in 0 1; do
    for screen in 800x600 1600x900; do
        timeout 15s env -u WAYLAND_DISPLAY SLINT_BACKEND=winit-software LASSO_SNAPSHOT="$raw" \
            LASSO_DARK=$dark LASSO_SELECT=0,5 xvfb-run -a -s "-screen 0 ${screen}x24" ./target/debug/lasso >/dev/null
        [ -s "$raw" ] || { printf 'Settings did not render (dark=%s, %s)\n' "$dark" "$screen" >&2; exit 1; }
        : >"$raw"
    done
done
printf 'UI smoke test passed: Settings (Xvfb, light and dark)\n'
