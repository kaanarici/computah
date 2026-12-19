#!/usr/bin/env bash
# Runs the Linux trust harness inside a single private dynamically allocated Xvfb + D-Bus +
# AT-SPI2 + openbox session (with desktop accessibility enabled). Pass `--suite` to run the full
# CI gate (list + form + planted faults) without restarting Xvfb, or pass arguments directly to
# `tests/trust/mbt-live.mjs`.
set -euo pipefail
cd "$(dirname "$0")/.."
exec dbus-run-session -- bash -c '
  set -euo pipefail
  export GTK_MODULES=gail:atk-bridge NO_AT_BRIDGE=0 GDK_BACKEND=x11
  unset WAYLAND_DISPLAY
  disp_file=$(mktemp /tmp/xvfb-disp.XXXXXX)
  pids=""
  cleanup() {
    rm -f "$disp_file"
    if [ -n "$pids" ]; then kill $pids 2>/dev/null || true; fi
  }
  trap cleanup EXIT
  exec 3>"$disp_file"
  Xvfb -displayfd 3 -screen 0 1440x900x24 -ac +extension Composite +extension RANDR >/tmp/xvfb-trust.log 2>&1 &
  xvfb_pid=$!
  pids="$xvfb_pid"
  exec 3>&-
  disp=""
  for _ in $(seq 1 50); do
    if ! kill -0 "$xvfb_pid" 2>/dev/null; then
      echo "Xvfb exited early:" >&2
      cat /tmp/xvfb-trust.log >&2 || true
      exit 1
    fi
    disp=$(tr -d "[:space:]" <"$disp_file")
    if [ -n "$disp" ] && xdpyinfo -display ":$disp" >/dev/null 2>&1; then break; fi
    sleep 0.1
  done
  if [ -z "$disp" ] || ! kill -0 "$xvfb_pid" 2>/dev/null || ! xdpyinfo -display ":$disp" >/dev/null 2>&1; then
    echo "Private Xvfb failed to become ready" >&2
    cat /tmp/xvfb-trust.log >&2 || true
    exit 1
  fi
  export DISPLAY=":$disp"
  openbox >/tmp/openbox-trust.log 2>&1 &
  ob_pid=$!
  pids="$pids $ob_pid"
  for l in /usr/libexec/at-spi-bus-launcher /usr/lib/at-spi2-core/at-spi-bus-launcher; do
    if [ -x "$l" ]; then "$l" --launch-immediately >/tmp/atspi-trust.log 2>&1 & pids="$pids $!"; break; fi
  done
  sleep 0.5
  if ! kill -0 "$ob_pid" 2>/dev/null; then
    echo "openbox exited early:" >&2
    cat /tmp/openbox-trust.log >&2 || true
    exit 1
  fi
  dbus-send --session --print-reply --dest=org.a11y.Bus /org/a11y/bus \
    org.freedesktop.DBus.Properties.Set string:org.a11y.Status string:IsEnabled variant:boolean:true >/dev/null 2>&1 || true
  if [ "${1:-}" = "--settle" ]; then
    node mcp/bench-settle.mjs
  elif [ "${1:-}" = "--watch" ]; then
    node --test mcp/desktop/window-watch-desktop.test.ts
  elif [ "${1:-}" = "--suite" ]; then
    node tests/trust/mbt-live.mjs --runs 3 --mode list
    node tests/trust/mbt-live.mjs --runs 2 --mode form
    node tests/trust/mbt-live.mjs --plant-fault=find-miss --expect-fail
    node tests/trust/mbt-live.mjs --plant-fault=dangling --expect-fail
    node tests/trust/mbt-live.mjs --plant-fault=hang --expect-fail
    node tests/trust/mbt-live.mjs --plant-fault=steal --expect-fail
    node tests/trust/mbt-live.mjs --plant-fault=raise --expect-fail
  else
    node tests/trust/mbt-live.mjs "$@"
  fi
' bash "$@"
