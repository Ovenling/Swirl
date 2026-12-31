#!/usr/bin/env bash
# Synthetic data on a private, authenticated X server.
set -euo pipefail
umask 077
export PATH="$(realpath "${1:-target/debug}"):$PATH"
work=$(mktemp -d)
cleanup() {
    for p in "${app:-}" "${daemon:-}" "${server:-}"; do
        [[ -n $p ]] || continue
        kill "$p" 2>/dev/null || :
        wait "$p" 2>/dev/null || :
    done
    rm -rf -- "$work"
}
trap cleanup EXIT
unset DISPLAY WAYLAND_DISPLAY WAYLAND_SOCKET EGL_PLATFORM SWAYSOCK HYPRLAND_INSTANCE_SIGNATURE
export HOME="$work" XDG_RUNTIME_DIR="$work/run" XDG_STATE_HOME="$work/state"
export XDG_SESSION_TYPE=x11 XDG_CURRENT_DESKTOP= XDG_CONFIG_HOME="$work/config"
export XDG_DATA_HOME="$work/data" XDG_CACHE_HOME="$work/cache" XAUTHORITY="$work/auth"
export DBUS_SESSION_BUS_ADDRESS="unix:path=$work/no-session-bus" LIBGL_ALWAYS_SOFTWARE=1
mkdir -m700 "$XDG_RUNTIME_DIR" "$XDG_CONFIG_HOME"
touch "$XAUTHORITY"
export DISPLAY=:$((301 + RANDOM))
xauth -f "$XAUTHORITY" add "$DISPLAY" . "$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')"
Xvfb "$DISPLAY" -screen 0 1280x800x24 -nolisten tcp -auth "$XAUTHORITY" -noreset >"$work/server.log" 2>&1 &
server=$!
for _ in {1..100}; do
    xrandr -q >/dev/null 2>&1 && break
    sleep .05
done
kill -0 "$server" || { cat "$work/server.log"; exit 1; }
xrandr --setmonitor LEFT 640/170x800/200+0+0 screen
xrandr --setmonitor RIGHT 640/170x800/200+640+0 none
xrandr --listmonitors | grep -F 'Monitors: 2'
wait_for() {
    for _ in {1..100}; do
        if "$@"; then return 0; fi
        sleep .06
    done
    echo "Timed out waiting for $*" >&2
    return 1
}
dir="$XDG_CONFIG_HOME/ing.ovenl.swirl"
mkdir -p "$dir/menus"
cat >"$dir/config.toml" <<'TOML'
schemaVersion = 1
defaultMenu = "main"
menuOrder = ["main", "photos"]
TOML
cat >"$dir/menus/main.toml" <<'TOML'
id="main"
label="Test"
[behavior]
anchored=true
releaseToActivate=true
TOML
for item in east:0 south:90 west:180 north:270; do
    name=${item%:*}
    cat >>"$dir/menus/main.toml" <<TOML
[[items]]
id="$name"
label="$name"
angle=${item#*:}
[items.action]
type="exec"
argv=["$(command -v touch)", "$work/$name"]
TOML
done
printf '[[bindings]]\nshortcut="Ctrl+Alt+Space"\nhold=true\n' >"$dir/shortcuts.toml"
cat >"$dir/menus/photos.toml" <<'TOML'
id="photos"
label="Photos"
[fileSelection]
kinds=["image"]
[[items]]
id="open"
label="Open"
[items.action]
type="exec"
argv=["true"]
TOML
swirld --check
swirld 2>"$work/daemon.log" &
daemon=$!
phase() { swirl status 2>/dev/null | grep -F "phase=$1 "; }
wait_for phase idle
xdotool mousemove 300 320
# Neither an explicit drag nor a named file menu should present a waiting frame.
swirl drag
wait_for phase idle
swirl show photos
wait_for phase idle
test "$(grep -c 'state=offer_timeout' "$work/daemon.log")" -eq 2
if grep -q 'event=first_frame ' "$work/daemon.log"; then
    cat "$work/daemon.log" >&2
    exit 1
fi
# Supplied paths bypass the drag deadline and stay open for confirmation.
touch "$work/photo.png"
swirl files -- "$work/photo.png"
wait_for phase tracking
xdotool key Escape
wait_for phase idle
swirl show
wait_for phase tracking
xdotool key Escape
wait_for phase idle

xdotool mousemove 930 330
printf '%s\n' Apples Oranges Bananas Grapes | swirl --dmenu >"$work/choice" &
app=$!
wait_for phase tracking
xdotool key 2 Return
wait_for phase idle
wait "$app"
unset app
grep -Fx 'Oranges' "$work/choice"

swirl show
wait_for phase tracking
xdotool mousemove 1062 330 click 1
wait_for test -e "$work/east"
wait_for phase idle

xdotool mousemove 500 430 keydown ctrl keydown alt keydown space
wait_for phase tracking
sleep .3
xdotool mousemove 500 298
sleep .1
xdotool keyup space keyup alt keyup ctrl
wait_for test -e "$work/north"
wait_for phase idle
swirl quit
wait "$daemon"
unset daemon
