#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
here=scenarios/linux-native-dialogs
if [[ ${1:-} != --isolated ]]; then
  home=$(mktemp -d)
  trap 'rm -rf "$home"' EXIT
  export HOME=$home XDG_RUNTIME_DIR=$home XDG_CONFIG_HOME=$home/config XDG_CACHE_HOME=$home/cache XDG_DATA_HOME=$home/data
  export GTK_MODULES=gail:atk-bridge NO_AT_BRIDGE=0 GDK_BACKEND=x11 LC_ALL=C.UTF-8
  unset WAYLAND_DISPLAY COMPUTAH_XVFB_PRIVATE
  xvfb-run -a -n 135 -s '-screen 0 1440x900x24 +extension Composite' dbus-run-session -- bash "$here/run.sh" --isolated
  exit
fi

openbox >"$HOME/wm.log" 2>&1 &
wm=$!
trap 'kill "$wm" ${app:-} 2>/dev/null || true' EXIT
dbus-send --session --print-reply --dest=org.a11y.Bus /org/a11y/bus org.freedesktop.DBus.Properties.Set \
  string:org.a11y.Status string:IsEnabled variant:boolean:true >/dev/null
probe() {
  timeout 30 node mcp/dist/host/computer-use-mcp-cli.js eval --json <"$here/$1.js" | node -e '
    const result = JSON.parse(require("node:fs").readFileSync(0, "utf8"));
    console.log(result.text);
    if (!result.ok || !JSON.parse(result.text).pass) process.exitCode = 1;'
}
gsettings set org.xfce.mousepad.preferences.window toolbar-visible true
mousepad --disable-server >"$HOME/mousepad.log" 2>&1 &
app=$!
sleep 1
status=0
probe mousepad || status=1
kill "$app"
tests/fixtures/electron/node_modules/electron/dist/electron --no-sandbox --force-renderer-accessibility \
  "$here/prompt.cjs" >"$HOME/electron.log" 2>&1 &
app=$!
sleep 3
probe electron || status=1
exit "$status"
