#!/bin/sh
# Stages the helper (.app bundle on macOS for TCC/ScreenCaptureKit) and MCP server at the paths used by AgentEnv.
set -eu
umask 022

fail() { printf '%s\n' "Lumen AgentEnv install: $*" >&2; exit 1; }
valid_service() {
  [ -f "$1/service/src/host/computer-use-mcp-cli.ts" ] && [ -f "$1/service/package.json" ]
}

dest="${LUMEN_AGENTENV_PREFIX:-/opt/agentenv/lumen}"
tmp_payload=''
cleanup() {
  if [ -n "$tmp_payload" ] && [ -d "$tmp_payload" ]; then
    rm -rf "$tmp_payload"
  fi
}
trap cleanup 0

for node_tarball in ./node-darwin-arm64.tar.gz ./node-linux-x64.tar.gz ./node-linux-arm64.tar.gz; do
  if [ -f "$node_tarball" ]; then
    mkdir -p "$dest/node"
    tar -xzf "$node_tarball" -C "$dest/node" --strip-components 1
    rm -f "$node_tarball"
    break
  fi
done
if [ -x "$dest/node/bin/node" ]; then
  PATH="$dest/node/bin:$PATH"
  export PATH
fi
command -v node >/dev/null 2>&1 || fail "node is required on PATH."
os_name=$(uname -s)

src="${LUMEN_SOURCE_DIR:-${LUMEN_REPO_ROOT:-}}"
if [ -z "$src" ] && [ -f "./payload.tar.gz" ]; then
  mkdir -p "$dest"
  tmp_payload=$(mktemp -d "$dest/.payload.XXXXXX")
  tar -xzf "./payload.tar.gz" -C "$tmp_payload"
  src="$tmp_payload"
fi
if [ -z "$src" ]; then
  script_root=$(CDPATH='' cd -- "$(dirname "$0")/../../.." && pwd)
  if valid_service "$script_root"; then
    src=$script_root
  elif valid_service "$dest"; then
    src=$dest
  else
    src=$PWD
  fi
fi
valid_service "$src" || fail "missing service MCP entrypoint or package.json in $src. Set LUMEN_SOURCE_DIR to a Lumen checkout."
if [ -n "$tmp_payload" ] && [ ! -d "$src/service/node_modules" ]; then
  fail "payload is missing service/node_modules."
fi

app_bundle="$dest/Lumen Computer Use.app"
app_exec="$app_bundle/Contents/MacOS/lumen-computer"
helper_dest="$dest/bin/lumen-computer"
helper_src=''
for candidate in "${LUMEN_HELPER_BIN:-${LUMEN_COMPUTER_BIN:-}}" \
  "$src/bin/lumen-computer" \
  "$src/target/release-quick/lumen-computer" "$src/target/release/lumen-computer" \
  "$app_exec" "$helper_dest" "$src/target/debug/lumen-computer"; do
  if [ -n "$candidate" ] && [ -f "$candidate" ] && [ -x "$candidate" ]; then helper_src=$candidate; break; fi
done
[ -n "$helper_src" ] || fail "missing executable lumen-computer. Set LUMEN_HELPER_BIN or build the helper in $src."

mkdir -p "$dest/bin"
if [ "$os_name" = "Darwin" ]; then
  mkdir -p "$app_bundle/Contents/MacOS"
  if ! [ "$helper_src" -ef "$app_exec" ]; then
    cp -f "$helper_src" "$app_exec.tmp"
    chmod 755 "$app_exec.tmp"
    mv -f "$app_exec.tmp" "$app_exec"
  fi
  cat > "$app_bundle/Contents/Info.plist" <<'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key>
  <string>dev.lumen.computer-use</string>
  <key>CFBundleName</key>
  <string>Lumen Computer Use</string>
  <key>CFBundleExecutable</key>
  <string>lumen-computer</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>0.1.0</string>
  <key>LSUIElement</key>
  <true/>
</dict>
</plist>
EOF
  ln -sfn "../Lumen Computer Use.app/Contents/MacOS/lumen-computer" "$helper_dest"
else
  if ! [ "$helper_src" -ef "$helper_dest" ]; then
    cp -f "$helper_src" "$helper_dest.tmp"
    chmod 755 "$helper_dest.tmp"
    mv -f "$helper_dest.tmp" "$helper_dest"
  fi
fi

if ! [ "$src/service" -ef "$dest/service" ]; then
  rm -rf "$dest/service"
  if [ -n "$tmp_payload" ]; then
    mv "$src/service" "$dest/service"
  else
    cp -R "$src/service" "$dest/service"
  fi
fi
if [ -f "$src/scripts/apply-pi-patches.mjs" ] && ! [ "$src" -ef "$dest" ]; then
  mkdir -p "$dest/scripts"
  cp -f "$src/scripts/apply-pi-patches.mjs" "$dest/scripts/"
fi
if [ ! -d "$dest/service/node_modules" ]; then
  command -v npm >/dev/null 2>&1 || fail "npm is required to install service dependencies."
  [ -f "$dest/service/package-lock.json" ] || fail "missing service/package-lock.json."
  (cd -- "$dest/service" && npm ci --omit=dev --ignore-scripts --no-audit --no-fund) ||
    fail "npm ci failed to install service dependencies."
  if [ -f "$dest/scripts/apply-pi-patches.mjs" ] && [ -d "$dest/service/patches" ]; then
    node "$dest/scripts/apply-pi-patches.mjs" --node-modules "$dest/service/node_modules" ||
      fail "apply-pi-patches.mjs failed."
  fi
fi

valid_service "$dest" && [ -d "$dest/service/node_modules" ] && [ -x "$helper_dest" ] ||
  fail "staged helper or service files are missing."
if [ "$os_name" = "Darwin" ]; then
  for staged in "$app_bundle" "$dest/bin" "$dest/node"; do
    [ ! -d "$staged" ] || xattr -dr com.apple.quarantine "$staged" 2>/dev/null || true
  done
  codesign --force --sign - --identifier dev.lumen.computer-use "$app_bundle" >/dev/null 2>&1 ||
    fail "codesign failed on $app_bundle."
fi
if [ -n "$tmp_payload" ]; then
  rm -f "./payload.tar.gz"
fi
