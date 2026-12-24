#!/usr/bin/env bash
set -euo pipefail
[[ -z ${DISPLAY:-} && -z ${WAYLAND_DISPLAY:-} && ! -e "$XDG_RUNTIME_DIR/wayland-0" ]]
export XDG_SESSION_TYPE=wayland XDG_CURRENT_DESKTOP=Hyprland LIBGL_ALWAYS_SOFTWARE=1
export GDK_BACKEND=wayland GTK_A11Y=atspi NO_AT_BRIDGE=0
trap 'cat "$HOME/gtk.log" 2>/dev/null || true; kill $(jobs -pr) 2>/dev/null || true' EXIT
cat >"$HOME/hyprland.lua" <<'LUA'
hl.monitor({output="",mode="preferred",position="auto",scale=1})
hl.config({ debug = {disable_logs=false,enable_stdout_logs=true}, animations = {enabled=false}, misc = {disable_hyprland_logo=true,disable_splash_rendering=true} })
LUA
Hyprland -c "$HOME/hyprland.lua" >"$HOME/compositor.log" 2>&1 &
pid=$!
for _ in {1..600}; do
    kill -0 "$pid"
    if hyprctl -j instances | jq -e --argjson pid "$pid" '.[]|select(.pid==$pid)' >"$HOME/instance"; then break; fi
    sleep .1
done
HYPRLAND_INSTANCE_SIGNATURE=$(jq -er .instance "$HOME/instance")
WAYLAND_DISPLAY=$(jq -er .wl_socket "$HOME/instance")
export HYPRLAND_INSTANCE_SIGNATURE WAYLAND_DISPLAY
hyprctl -j locked | jq -e '.locked == false'
dbus-update-activation-environment WAYLAND_DISPLAY XDG_CURRENT_DESKTOP GTK_A11Y GDK_BACKEND
gdbus call --session --dest org.a11y.Bus --object-path /org/a11y/bus --method org.freedesktop.DBus.Properties.Set org.a11y.Status IsEnabled '<true>'
dir=tests/e2e/wayland
/usr/bin/python3 "$dir/fixture.py" >"$HOME/gtk.log" &
timeout 60 grep -m1 READY < <(tail -n+1 -F "$HOME/gtk.log")
for _ in {1..100}; do
    if hyprctl -j clients | jq -e 'any(.[]; .title == "ComputahFixture" and .mapped)'; then break; fi
    sleep .2
done
/usr/bin/python3 "$dir/hyprland.py"
grep -qx 'GTK clicked' "$HOME/gtk.log"
grep -qx 'GTK received F8' "$HOME/gtk.log"
# Only lock the disposable compositor started above, never an inherited desktop.
kill -0 "$pid"
hyprctl -j instances | jq -e --argjson pid "$pid" --arg sig "$HYPRLAND_INSTANCE_SIGNATURE" \
    'any(.[]; .pid==$pid and .instance==$sig)'
swaylock -c 000000 &
for _ in {1..100}; do
    if hyprctl -j locked | jq -e '.locked'; then break; fi
    sleep .2
done
hyprctl -j locked | jq -e '.locked'
"$COMPUTAH_BIN" --self-test | jq -e '.permissions.screen_locked'
