#!/usr/bin/env bash
# New X server and session bus per WM. Do not give a fallback WM credit.
set -euo pipefail
export DISPLAY=:97 GDK_BACKEND=x11 GTK_A11Y=atspi NO_AT_BRIDGE=0 QT_QPA_PLATFORM=xcb
export QT_LINUX_ACCESSIBILITY_ALWAYS_ON=1 KWIN_COMPOSE=N LIBGL_ALWAYS_SOFTWARE=1
case $1 in
  openbox) wm=(openbox) ;;
  xfwm4) wm=(xfwm4 --compositor=off) ;;
  kwin_x11) wm=(kwin_x11) ;;
  mutter) wm=(mutter --x11) ;;
esac
command -v "$1" || { echo "missing $1"; exit 1; }
Xvfb "$DISPLAY" -screen 0 1440x900x24 -nolisten tcp -ac -noreset &
x=$!
trap 'kill ${pid:-} "$x" 2>/dev/null || true; wait "$x" || true' EXIT
for _ in {1..50}; do xdpyinfo >/dev/null 2>&1 && break; sleep .1; done
xdpyinfo >/dev/null
dbus-send --session --print-reply --dest=org.a11y.Bus /org/a11y/bus \
  org.freedesktop.DBus.Properties.Set string:org.a11y.Status string:IsEnabled variant:boolean:true
"${wm[@]}" &
pid=$!
for _ in {1..100}; do
  kill -0 "$pid"
  if xprop -root _NET_SUPPORTING_WM_CHECK | grep -q '0x'; then break; fi
  sleep .1
done
owner=$(xprop -root _NET_SUPPORTING_WM_CHECK | grep -oE '0x[0-9a-f]+')
xprop -id "$owner" _NET_WM_NAME
status=0
for toolkit in gtk3 gtk4 qt; do
  echo "Testing $1 $toolkit"
  if timeout 30 node tests/linux-compat/button.mjs "$toolkit" && kill -0 "$pid" &&
      xprop -root _NET_SUPPORTING_WM_CHECK | grep -Fq "$owner"; then
    echo "RESULT $1 $toolkit PASS"
  else
    echo "RESULT $1 $toolkit FAIL"
    status=1
  fi
done
exit "$status"
