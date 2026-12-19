#!/usr/bin/env bash
# Experiment on Ubuntu 24.04's native Wayland backends.
set -euo pipefail
[[ -z ${DISPLAY:-} && -z ${WAYLAND_DISPLAY:-} && ! -e "$XDG_RUNTIME_DIR/wayland-0" ]]
: "${COMPUTAH_BIN:?run in the isolated CI session}"
export XDG_SESSION_TYPE=wayland LIBGL_ALWAYS_SOFTWARE=1 GSETTINGS_BACKEND=keyfile
export GDK_BACKEND=wayland GTK_A11Y=atspi NO_AT_BRIDGE=0
trap 'cat "$HOME/gtk.log" 2>/dev/null || true; kill $(jobs -pr) 2>/dev/null || true' EXIT
pipewire &
wireplumber &
case "$XDG_CURRENT_DESKTOP" in
    sway)
        backend=wlr
        printf 'xwayland disable\noutput * mode 1280x800\n' >"$HOME/sway.conf"
        WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDERER=pixman sway -c "$HOME/sway.conf" &
        ;;
    KDE)
        backend=kde
        kwin_wayland --virtual --width 1280 --height 800 --socket wayland-0 &
        ;;
    *) exit 2 ;;
esac
compositor=$!
for _ in {1..200}; do
    kill -0 "$compositor"
    for socket in "$XDG_RUNTIME_DIR"/wayland-*; do
        if [[ -S $socket ]]; then
            export WAYLAND_DISPLAY=${socket##*/}
            break 2
        fi
    done
    sleep .1
done
: "${WAYLAND_DISPLAY:?no compositor socket}"
mkdir -p "$HOME/.config/xdg-desktop-portal"
printf '[preferred]\ndefault=%s\n' "$backend" >"$HOME/.config/xdg-desktop-portal/portals.conf"
dbus-update-activation-environment XDG_SESSION_TYPE XDG_CURRENT_DESKTOP WAYLAND_DISPLAY \
    LIBGL_ALWAYS_SOFTWARE GSETTINGS_BACKEND GDK_BACKEND GTK_A11Y NO_AT_BRIDGE
gdbus call --session --dest org.a11y.Bus --object-path /org/a11y/bus \
    --method org.freedesktop.DBus.Properties.Set org.a11y.Status IsEnabled '<true>'
portal() {
    gdbus call --session --dest org.freedesktop.portal.Desktop --object-path /org/freedesktop/portal/desktop \
        --method org.freedesktop.DBus.Properties.Get "org.freedesktop.portal.$1" "$2"
}
echo "ScreenCast source mask"
portal ScreenCast AvailableSourceTypes
gdbus wait --session --timeout 5 "org.freedesktop.impl.portal.desktop.$backend"
echo "RemoteDesktop version"
if [[ $backend == kde ]]; then
    portal RemoteDesktop version
else
    if error=$(portal RemoteDesktop version 2>&1); then exit 1; fi
    grep 'No such interface .*org.freedesktop.portal.RemoteDesktop' <<<"$error"
fi
busctl --address="$DBUS_SESSION_BUS_ADDRESS" list --acquired | grep -E 'ScreenSaver|portal'
dir=tests/e2e/wayland
/usr/bin/python3 "$dir/fixture.py" >"$HOME/gtk.log" &
timeout 10 grep -m1 READY < <(tail -n+1 -F "$HOME/gtk.log")
node mcp/dist/host/computer-use-mcp-cli.js eval --json -f "$dir/repl.js" | tee "$HOME/repl.json"
jq -e '.ok and .images == 0' "$HOME/repl.json"
jq -r '.text' "$HOME/repl.json" >"$HOME/checks.json"
if [[ $backend == kde ]]; then
    jq -e '(.screenshot | contains("surface_identity_unproven")) and
           (.point | contains("calibrated screenshot"))' "$HOME/checks.json"
    grep -qx 'GTK received F8' "$HOME/gtk.log"
    jq -e '.key == true and .foreground != null' "$HOME/checks.json"
else
    jq -e '(.foregroundError | contains("RemoteDesktop")) and
           (.key | contains("screen_locked")) and (.screenshot | contains("screen_locked")) and
           (.point | test("screen_locked|calibrated screenshot"))' "$HOME/checks.json"
    if grep -qx 'GTK received F8' "$HOME/gtk.log"; then exit 1; fi
    # Keep this separate from the driver's result. A healthy GTK bridge alone
    # cannot establish that Computah could observe or operate the window.
    cp "$HOME/gtk.log" "$HOME/before-control.log"
    /usr/bin/python3 "$dir/atspi-control.py"
    timeout 5 grep -m1 -x 'GTK clicked' < <(tail -n+1 -F "$HOME/gtk.log")
    echo 'Independent AT-SPI control clicked Arm'
    grep -qx 'GTK clicked' "$HOME/before-control.log" || {
        echo '::error::Computah did not deliver the AT-SPI action'
        exit 1
    }
fi
grep -qx 'GTK clicked' "$HOME/gtk.log"
jq -e '.atspi == true' "$HOME/checks.json"
if [[ $backend == kde ]]; then
    (cd "$RUNNER_TEMP" && timeout 25 "$PORTAL_TEST" --exact live_eis_transport --ignored --nocapture)
    grep -qx 'GTK received F9' "$HOME/gtk.log"
fi
