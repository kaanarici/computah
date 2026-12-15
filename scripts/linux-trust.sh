#!/usr/bin/env bash
# Runs the Linux trust harness inside a single private Xvfb + D-Bus + AT-SPI2 + openbox session
# (with desktop accessibility enabled). Pass `--suite` to run the full CI gate (list + form +
# planted faults) without restarting Xvfb, or pass arguments directly to `tests/trust/mbt-live.mjs`.
set -euo pipefail
cd "$(dirname "$0")/.."
exec dbus-run-session -- bash -c '
  set -euo pipefail
  export DISPLAY=:99 GTK_MODULES=gail:atk-bridge NO_AT_BRIDGE=0 GDK_BACKEND=x11
  unset WAYLAND_DISPLAY
  Xvfb :99 -screen 0 1440x900x24 -ac +extension Composite +extension RANDR >/tmp/xvfb-trust.log 2>&1 &
  pids=$!
  trap "kill \$pids 2>/dev/null || true" EXIT
  ready=0
  for _ in $(seq 1 30); do
    if xdpyinfo -display :99 >/dev/null 2>&1; then ready=1; break; fi
    sleep 0.2
  done
  if [ "$ready" -ne 1 ]; then
    echo "Xvfb :99 failed to become ready" >&2
    exit 1
  fi
  openbox >/tmp/openbox-trust.log 2>&1 &
  pids="$pids $!"
  for l in /usr/libexec/at-spi-bus-launcher /usr/lib/at-spi2-core/at-spi-bus-launcher; do
    if [ -x "$l" ]; then "$l" --launch-immediately >/tmp/atspi-trust.log 2>&1 & pids="$pids $!"; break; fi
  done
  sleep 0.5
  dbus-send --session --print-reply --dest=org.a11y.Bus /org/a11y/bus \
    org.freedesktop.DBus.Properties.Set string:org.a11y.Status string:IsEnabled variant:boolean:true >/dev/null 2>&1 || true
  if [ "${1:-}" = "--suite" ]; then
    node tests/trust/mbt-live.mjs --runs 3 --mode list
    node tests/trust/mbt-live.mjs --runs 2 --mode form
    node tests/trust/mbt-live.mjs --plant-fault=find-miss --expect-fail
    node tests/trust/mbt-live.mjs --plant-fault=dangling --expect-fail
    node tests/trust/mbt-live.mjs --plant-fault=hang --expect-fail
    node tests/trust/mbt-live.mjs --plant-fault=steal --expect-fail
  else
    node tests/trust/mbt-live.mjs "$@"
  fi
' bash "$@"
