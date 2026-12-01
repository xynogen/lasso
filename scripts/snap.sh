#!/bin/sh
# Dev: render the main window off-screen (Xvfb, no tray) in light and dark mode.
# Usage: scripts/snap.sh [device,section] [tab-presses]   e.g. scripts/snap.sh 2,0 for the offline device.
# Output: /tmp/lasso-light.png, /tmp/lasso-dark.png
set -e
cd "$(dirname "$0")/.."
cargo build -q
for mode in light dark; do
    dark=0; [ "$mode" = dark ] && dark=1
    size=$(env -u WAYLAND_DISPLAY SLINT_BACKEND=winit-software \
        LASSO_SNAPSHOT=/tmp/lasso.rgba LASSO_DARK=$dark LASSO_SELECT="${1:-0,0}" LASSO_TABS="${2:-0}" \
        xvfb-run -a -s "-screen 0 1280x800x24" ./target/debug/lasso | tail -1)
    convert -size "$size" -depth 8 rgba:/tmp/lasso.rgba "/tmp/lasso-$mode.png"
    echo "/tmp/lasso-$mode.png $size"
done
