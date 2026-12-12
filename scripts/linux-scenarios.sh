#!/usr/bin/env bash
# Runs `node scenarios/repro.mjs <args>` the way Linux CI does: a private D-Bus session, Xvfb :99, openbox and
# the AT-SPI2 bus, all torn down afterwards. Usage: scripts/linux-scenarios.sh run [ids...] [--plant-steal]
set -euo pipefail
cd "$(dirname "$0")/.."
exec dbus-run-session -- bash -c '
  set -euo pipefail
  export DISPLAY=:99 GTK_MODULES=gail:atk-bridge NO_AT_BRIDGE=0 GDK_BACKEND=x11
  unset WAYLAND_DISPLAY
  Xvfb :99 -screen 0 1440x900x24 -ac +extension Composite +extension RANDR >/tmp/xvfb.log 2>&1 &
  pids=$!
  trap "kill \$pids 2>/dev/null || true" EXIT
  for _ in $(seq 1 30); do xdpyinfo -display :99 >/dev/null 2>&1 && break; sleep 0.2; done
  openbox >/tmp/openbox.log 2>&1 &
  pids="$pids $!"
  for l in /usr/libexec/at-spi-bus-launcher /usr/lib/at-spi2-core/at-spi-bus-launcher; do
    if [ -x "$l" ]; then "$l" --launch-immediately >/tmp/atspi.log 2>&1 & pids="$pids $!"; break; fi
  done
  sleep 0.5
  node scenarios/repro.mjs "$@"
' bash "$@"
