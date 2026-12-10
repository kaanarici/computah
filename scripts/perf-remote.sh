#!/usr/bin/env bash
# Runs ON the perf machine, from the root of the pack scripts/perf.sh ships:
#   base/ cand/  (git archive trees, each with .perf-sha)   harness/ (bench/, this script, GTK fixture)
# Builds both trees, then runs bench/paired.mjs. Prints the sealed receipt as one base64 line.
# Usage: bash harness/perf-remote.sh <machine-kind> <rounds> <n> [sentinel-ms]
set -euo pipefail
machine=$1 rounds=$2 n=$3 sentinel=${4:-0}
pack=$(pwd)
export PERF_MACHINE=$machine

if ! command -v cargo >/dev/null; then
  [ -x "$HOME/.cargo/bin/cargo" ] || curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal -q
  . "$HOME/.cargo/env"
fi

if [ "$(uname)" = Linux ]; then
  export DEBIAN_FRONTEND=noninteractive
  sudo -n apt-get update -qq
  sudo -n apt-get install -y -qq build-essential pkg-config curl xvfb dbus-x11 at-spi2-core libatk-adaptor \
    python3-gi gir1.2-gtk-3.0 openbox x11-utils >/dev/null
  if ! node -e 'process.exit(+process.versions.node.split(".")[0] >= 22 ? 0 : 1)' 2>/dev/null; then
    curl -fsSL https://deb.nodesource.com/setup_24.x | sudo -n -E bash - >/dev/null
    sudo -n apt-get install -y -qq nodejs >/dev/null
  fi
fi

# Revyl keeps one target dir across runs (incremental builds); elsewhere it lives in the pack.
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$pack/.target}
for side in base cand; do
  echo "perf-remote: building $side @ $(cat "$side/.perf-sha")" >&2
  (cd "$side" && cargo build --release --locked -q && mkdir -p target/release && cp "$CARGO_TARGET_DIR/release/computah" target/release/)
  (cd "$side/mcp" && npm ci --silent --no-audit --no-fund && npm run build --silent)
done

run_paired() {
  node "$pack/harness/bench/paired.mjs" --base "$pack/base" --cand "$pack/cand" --rounds "$rounds" --n "$n" --sentinel-ms "$sentinel" --out "$pack/receipt.json"
}

status=0
if [ "$(uname)" = Linux ]; then
  export pack
  export -f run_paired
  export rounds n sentinel
  dbus-run-session -- bash -c '
    set -euo pipefail
    export DISPLAY=:99 GTK_MODULES=gail:atk-bridge NO_AT_BRIDGE=0 GDK_BACKEND=x11
    unset WAYLAND_DISPLAY
    Xvfb :99 -screen 0 1440x900x24 -ac +extension Composite +extension RANDR >/tmp/xvfb.log 2>&1 &
    for _ in $(seq 1 50); do xdpyinfo >/dev/null 2>&1 && break; sleep 0.2; done
    openbox >/tmp/openbox.log 2>&1 &
    for l in /usr/libexec/at-spi-bus-launcher /usr/lib/at-spi2-core/at-spi-bus-launcher; do
      [ -x "$l" ] && { "$l" --launch-immediately >/tmp/atspi.log 2>&1 & break; }
    done
    sleep 0.5
    python3 "$pack/harness/linux-gtk-app.py" >/tmp/gtk.log 2>&1 &
    export APP_PID=$!
    sleep 1.5
    # A second window takes focus so the witness can tell a focus steal by the target apart.
    python3 -c "import gi; gi.require_version(\"Gtk\", \"3.0\"); from gi.repository import Gtk; w = Gtk.Window(title=\"perf focus decoy\"); w.connect(\"destroy\", Gtk.main_quit); w.show_all(); w.present(); Gtk.main()" >/dev/null 2>&1 &
    sleep 1.5
    run_paired
  ' || status=$?
else
  run_paired || status=$?
fi

[ -f "$pack/receipt.json" ] && echo "PERF_RECEIPT_B64:$(gzip -c "$pack/receipt.json" | base64 | tr -d '\n')"
exit "$status"
