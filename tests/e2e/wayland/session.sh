#!/usr/bin/env bash
set -euo pipefail
export XDG_SESSION_TYPE=wayland XDG_CURRENT_DESKTOP=GNOME WAYLAND_DISPLAY=wayland-0
export LIBGL_ALWAYS_SOFTWARE=1 GSETTINGS_BACKEND=keyfile GDK_BACKEND=wayland
export GTK_A11Y=atspi NO_AT_BRIDGE=0
dbus-update-activation-environment XDG_SESSION_TYPE XDG_CURRENT_DESKTOP WAYLAND_DISPLAY \
    LIBGL_ALWAYS_SOFTWARE GSETTINGS_BACKEND GDK_BACKEND GTK_A11Y NO_AT_BRIDGE
gsettings set org.gnome.shell welcome-dialog-last-shown-version 46.0
pipewire &
wireplumber &
gnome-shell --headless --wayland --virtual-monitor 1280x800 --no-x11 --sm-disable &
gdbus wait --session --timeout 25 org.gnome.Shell
gdbus call --session --dest org.a11y.Bus --object-path /org/a11y/bus \
    --method org.freedesktop.DBus.Properties.Set org.a11y.Status IsEnabled '<true>'
gdbus call --session --dest org.freedesktop.portal.Desktop --object-path /org/freedesktop/portal/desktop \
    --method org.freedesktop.DBus.Properties.Get org.freedesktop.portal.RemoteDesktop version
gdbus call --session --dest org.gnome.ScreenSaver --object-path /org/gnome/ScreenSaver \
    --method org.gnome.ScreenSaver.GetActive
dir=tests/e2e/wayland
# Dismiss the startup overview before any test app exists. Keep a keyboard
# on the headless seat so Mutter can give clients keyboard focus.
/usr/bin/python3 - >"$HOME/seat.log" <<'PY' &
import dbus, time
bus = dbus.SessionBus()
name = "org.gnome.Mutter.RemoteDesktop"
remote = dbus.Interface(bus.get_object(name, "/org/gnome/Mutter/RemoteDesktop"), name)
seat = dbus.Interface(bus.get_object(name, remote.CreateSession()), name + ".Session")
seat.Start()
seat.NotifyKeyboardKeysym(0xff1b, True)
seat.NotifyKeyboardKeysym(0xff1b, False)
time.sleep(.5)
print("READY", flush=True)
time.sleep(120)
PY
timeout 10 grep -m1 READY < <(tail -n+1 -F "$HOME/seat.log")
/usr/bin/python3 "$dir/fixture.py" >"$HOME/gtk.log" &
trap 'cat "$HOME/gtk.log"; kill $(jobs -pr) 2>/dev/null || true' EXIT
timeout 10 grep -m1 READY < <(tail -n+1 -F "$HOME/gtk.log")
/usr/bin/python3 "$dir/consent.py" &
consent=$!
node mcp/dist/host/computer-use-mcp-cli.js eval --json -f "$dir/repl.js" | tee "$HOME/repl.json"
wait "$consent"
grep -qx 'GTK clicked' "$HOME/gtk.log"
grep -qx 'GTK received F8' "$HOME/gtk.log"
jq -e '.ok and .images == 1 and (.text | fromjson | .atspi == true and .key == true)' "$HOME/repl.json"
