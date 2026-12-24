#!/usr/bin/env bash
# Ubuntu 24.04 native Wayland backends.
# KDE chooser requires plasma-workspace, qml-module-org-kde-pipewire and python3-dbus.
# KWIN_TEST is the cargo test --lib --no-run executable (requires python3-pil).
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
export TEST_GTK_PID=$! TEST_KWIN_PID=$compositor
kde_consent() {
    timeout 30 /usr/bin/python3 "$dir/kde-consent.py" >"$HOME/seat-$1.log" &
    seat=$!
    timeout 8 grep -m1 'Seat ready' < <(tail -n+1 -F "$HOME/seat-$1.log")
}
timeout 10 grep -m1 READY < <(tail -n+1 -F "$HOME/gtk.log")
if [[ $backend == kde ]]; then kde_consent repl; fi
node mcp/dist/host/computer-use-mcp-cli.js eval --json -f "$dir/repl.js" | tee "$HOME/repl.json"
jq -e '.ok' "$HOME/repl.json"
jq -r '.text' "$HOME/repl.json" >"$HOME/checks.json"
if [[ $backend == kde ]]; then
    wait "$seat"
    jq -e '.images == 1' "$HOME/repl.json"
    jq -e '.clicked == true and .pointer == true and .typed == true and
        (.maximize | contains("state=maximized")) and (.restore | contains("state=restored"))' "$HOME/checks.json"
    grep -qx 'GTK typed k' "$HOME/gtk.log"
    grep -Fxq 'GTK motion 110.0,120.0 held=False' "$HOME/gtk.log"
    grep -Fxq 'GTK motion 180.0,140.0 held=True' "$HOME/gtk.log"
    grep -q '^GTK scroll ' "$HOME/gtk.log"
    grep -Fxq 'GTK pointer 1 at 100.0,25.0' "$HOME/gtk.log"
    [[ $(grep -c '^GTK pointer ' "$HOME/gtk.log") == 1 ]]
    grep -qx 'GTK received F8' "$HOME/gtk.log"
    jq -e '.key == true and .foreground != null' "$HOME/checks.json"
else
    jq -e '.images == 0' "$HOME/repl.json"
    jq -e '(.foregroundError | contains("RemoteDesktop")) and
           (.key | contains("screen_locked")) and (.screenshot | contains("screen_locked")) and
           (.point | test("screen_locked|come from a screenshot"))' "$HOME/checks.json"
    if grep -qx 'GTK received F8' "$HOME/gtk.log"; then exit 1; fi
    if grep -qx 'GTK clicked' "$HOME/gtk.log"; then exit 1; fi
    jq -e '.atspi | contains("screen_locked")' "$HOME/checks.json"
    /usr/bin/python3 "$dir/atspi-control.py"
    timeout 5 grep -m1 -x 'GTK clicked' < <(tail -n+1 -F "$HOME/gtk.log")
    echo 'Driver refused on unknown lock state. Independent GTK bridge control succeeded.'
    exit 0
fi
grep -qx 'GTK clicked' "$HOME/gtk.log"
jq -e '.atspi == true' "$HOME/checks.json"
kde_consent capture
timeout 30 "$KWIN_TEST" live_kwin_capture --ignored --nocapture | tee "$HOME/kwin.log"
grep -Fq 'Focused same-process decoy and stale original both refused' "$HOME/kwin.log"
wait "$seat"
