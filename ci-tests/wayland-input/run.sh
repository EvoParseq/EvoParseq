#!/usr/bin/env bash
set -euo pipefail
# A fresh compositor, session bus, settings and runtime directory; never attach
# this fixture to a developer's desktop or reuse their GNOME profile.
unset DISPLAY
export XDG_RUNTIME_DIR
XDG_RUNTIME_DIR=$(mktemp -d)
chmod 700 "$XDG_RUNTIME_DIR"
export XDG_CONFIG_HOME="$XDG_RUNTIME_DIR/config"
export XDG_CACHE_HOME="$XDG_RUNTIME_DIR/cache"
export XDG_DATA_HOME="$XDG_RUNTIME_DIR/data"
export GSETTINGS_BACKEND=memory
export LIBGL_ALWAYS_SOFTWARE=true
export WAYLAND_DISPLAY=wayland-0
export PIPEWIRE_RUNTIME_DIR="$XDG_RUNTIME_DIR"
export PIPEWIRE_REMOTE=pipewire-0
log="$XDG_RUNTIME_DIR/mutter.log"
mutter --version
mutter --headless --wayland --no-x11 --virtual-monitor=800x600 --virtual-monitor=800x600 --virtual-monitor=800x600 >"$log" 2>&1 &
compositor=$!
pipewire >"$XDG_RUNTIME_DIR/pipewire.log" 2>&1 &
audio=$!
trap 'if [[ -n "${sway_pid:-}" ]]; then kill "$sway_pid" 2>/dev/null || true; cat "$XDG_RUNTIME_DIR/sway.log"; fi; kill "$compositor" "$audio" 2>/dev/null || true; cat "$log" "$XDG_RUNTIME_DIR/pipewire.log"; rm -rf "$XDG_RUNTIME_DIR"' EXIT
for attempt in {1..80}; do
    if test -S "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY" && test -S "$PIPEWIRE_RUNTIME_DIR/$PIPEWIRE_REMOTE"; then break; fi
    kill -0 "$compositor" "$audio"
    sleep 0.25
done
test -S "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY"
test -S "$PIPEWIRE_RUNTIME_DIR/$PIPEWIRE_REMOTE"
if [[ " $* " == *" isolated_linux_ "* ]]; then
    # Synthetic zero-filled planar I420 input. Only the test encoder
    # runs on the CPU. The application has no software AV1 decoder.
    head -c $((512 * 128 * 3 / 2 * 4)) /dev/zero >"$XDG_RUNTIME_DIR/source.yuv"
    for depth in 8 10; do
        aomenc --codec=av1 --ivf --width=512 --height=128 --fps=60/1 --limit=4 \
            --threads=1 --tile-columns=1 --lag-in-frames=0 --cpu-used=6 \
            --bit-depth="$depth" --input-bit-depth=8 -o "$XDG_RUNTIME_DIR/av1-$depth.ivf" \
            "$XDG_RUNTIME_DIR/source.yuv"
    done
    # Standalone Mutter lacks GNOME Shell's shortcut permission dialog.
    printf 'seat seat0 fallback true\n' >"$XDG_RUNTIME_DIR/sway.conf"
    WLR_BACKENDS=headless WLR_RENDERER=pixman WLR_HEADLESS_OUTPUTS=1 \
        sway -c "$XDG_RUNTIME_DIR/sway.conf" >"$XDG_RUNTIME_DIR/sway.log" 2>&1 &
    sway_pid=$!
    for attempt in {1..80}; do
        if test -S "$XDG_RUNTIME_DIR/wayland-1"; then break; fi
        kill -0 "$sway_pid"
        sleep 0.1
    done
    test -S "$XDG_RUNTIME_DIR/wayland-1"
    /usr/bin/python3 "$(dirname "$0")/seat.py" "$compositor" "$@"
else
    "$@"
fi
