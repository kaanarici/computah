#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
private=$(mktemp -d)
trap 'rm -rf -- "$private"' EXIT
export HOME="$private" CODEX_HOME="$private" CLAUDE_CONFIG_DIR="$private"
export XDG_CONFIG_HOME="$private/config" XDG_CACHE_HOME="$private/cache" XDG_DATA_HOME="$private/data" XDG_RUNTIME_DIR="$private"
export GTK_MODULES=gail:atk-bridge NO_AT_BRIDGE=0 GDK_BACKEND=x11
unset WAYLAND_DISPLAY AT_SPI_BUS_ADDRESS DBUS_SESSION_BUS_ADDRESS COMPUTAH_XVFB_PRIVATE
xvfb-run -a -s '-screen 0 1440x900x24 +extension Composite +extension RANDR' dbus-run-session -- bash -es <<'SESSION'
openbox >"$HOME/openbox.log" 2>&1 &
wm=$!
trap 'kill "$wm"' EXIT
xset -r
xdotool keydown w
xmodmap -pke >"$HOME/before"
node scenarios/repro.mjs run linux-electron-textarea-replace
xmodmap -pke | diff -u "$HOME/before" -
python3 - <<'PY'
import ctypes

lib = ctypes.CDLL('libX11.so.6')
lib.XOpenDisplay.restype = ctypes.c_void_p
display = ctypes.c_void_p(lib.XOpenDisplay(None))
if not display.value:
    raise SystemExit('Cannot query the isolated X server')
code = lib.XKeysymToKeycode(display, ord('w'))
keys = (ctypes.c_ubyte * 32)()
lib.XQueryKeymap(display, keys)
if not code or not keys[code // 8] & (1 << (code % 8)):
    raise SystemExit('Typing released the pre-existing W key')
PY
SESSION
