#!/usr/bin/env bash
# Drives real Linux apps on a disposable X11 desktop and judges the driver by what the apps themselves saw.
#   tests/e2e/linux-x11/run.sh <linux computah binary> text.py [webkit|chromium|electron...]
#   tests/e2e/linux-x11/run.sh <linux computah binary> drag.py [drag count]
#   tests/e2e/linux-x11/run.sh <linux computah binary> calc.py      (through the MCP server; needs mcp/node_modules)
#   tests/e2e/linux-x11/run.sh <linux computah binary> dialog.py    (the same, from mcp/dist: npm run build)
#   tests/e2e/linux-x11/run.sh <linux computah binary> reopen.py    (the same)
#   tests/e2e/linux-x11/run.sh <linux computah binary> menu.py      (the same; WM=xfwm4 focuses every new window)
# WM=openbox|xfwm4|gnome-shell|mutter and SERVER=xvfb|xorg choose the desktop for drag.py. COMPUTAH_XVFB_PRIVATE=1 marks it as the agent's own.
# Needs only a running Docker engine. The container has no network, no host sockets and a read-only checkout.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
binary=$(cd "$(dirname "${1:?usage: run.sh <linux binary> <test> [args...]}")" && pwd)/$(basename "$1")
shift
case ${1:-} in
  calc.py|menu.py) kind=calc file=Dockerfile.calc ;;
  drag.py) kind=drag file=Dockerfile.drag ;;
  *) kind=x11 file=Dockerfile ;;
esac
image=${COMPUTAH_TEST_IMAGE:-computah-linux-$kind:local}
docker image inspect "$image" >/dev/null 2>&1 || {
  ctx=$(mktemp -d)
  trap 'rm -rf -- "$ctx"' EXIT
  cp "$here/$file" "$ctx/Dockerfile"
  cp "$here"/../../fixtures/electron/package*.json "$ctx/"
  docker build -q -t "$image" "$ctx" >/dev/null
}
docker run --rm --init --network none --memory 1800m --cpus 3 --shm-size 256m --cap-drop ALL --security-opt no-new-privileges \
  -e COMPUTAH_XVFB_PRIVATE="${COMPUTAH_XVFB_PRIVATE:-0}" -e WM="${WM:-openbox}" -e SERVER="${SERVER:-xvfb}" -e SHOW \
  -e SAL_USE_VCLPLUGIN=gtk3 -v "$here/../../..:/repo:ro" -v "$here:/test:ro" -v "$binary:/computah:ro" "$image" dbus-run-session -- bash /test/desktop.sh "$@"
