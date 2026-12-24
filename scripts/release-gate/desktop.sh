#!/usr/bin/env bash
# Runs IN the gate's container: starts its desktop, then try-unix.sh in a copy of /try. Usage: desktop.sh <archive> <package.tgz>
set -euo pipefail
export DISPLAY=:99 XDG_RUNTIME_DIR=/tmp/run XDG_SESSION_TYPE=x11 GTK_MODULES=gail:atk-bridge NO_AT_BRIDGE=0
mkdir -pm 700 "$XDG_RUNTIME_DIR"
Xvfb :99 -screen 0 1440x900x24 -ac +extension Composite +extension RANDR >/tmp/x.log 2>&1 &
for _ in $(seq 100); do xdpyinfo >/dev/null 2>&1 && break; sleep .1; done
openbox >/tmp/openbox.log 2>&1 &
/usr/libexec/at-spi-bus-launcher --launch-immediately >/tmp/atspi.log 2>&1 &
sleep 1
cp -r /try ~/try && cd ~/try
bash try-unix.sh "$@"
