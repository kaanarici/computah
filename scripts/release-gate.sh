#!/usr/bin/env bash
# Qualifies a release candidate privately, the way a stranger meets it. Publishes nothing and rents nothing.
#   scripts/release-gate.sh <sha>
# 1. Builds the six native archives (release.yml names, one binary at the archive root) and `npm pack`s computah-driver
#    from the exact tree of <sha> on this Mac. Records sha256s.
# 2. In a fresh container per Linux architecture follows the README Quickstart from those exact files: archive into
#    ~/.computah/runtime, `npx computah-driver doctor`, the README's first action, `install cursor --apply`, and one
#    action through the server that config launches. npx resolves the package through a local one-package registry
#    (scripts/release-gate/registry.mjs) serving the tarball.
# 3. Writes receipt.json beside the bytes in $GATE_OUT/<sha12> (default target/release-gate). A desktop nobody tried is
#    `"pass": null`, and the gate passes only when Linux, Windows and Mac all did, so it exits 3 until the other two run:
#    on a spare Mac      bash try-unix.sh computah-darwin-arm64.tar.gz <package.tgz>
#    on a spare Windows  powershell -File try-windows.ps1 computah-win32-x64.zip <package.tgz>
#    each in a directory holding README.md, the bytes and scripts/release-gate/*. Save the output as
#    $GATE_OUT/<sha12>/logs/try-mac.log or try-windows.log and rerun with GATE_REUSE=1 to fold it into the receipt.
# Mac signing: with MAC_SIGN_IDENTITY="Developer ID Application: …" both Mac binaries are signed with that keychain
# certificate and notarized through the notarytool keychain profile MAC_NOTARY_PROFILE (default computah), which the
# account holder stores once with `xcrun notarytool store-credentials computah`. Without it they stay unsigned.
# Publishing those same bytes is scripts/release-promote.sh <receipt.json>. Needs Docker, cargo-zigbuild and cargo-xwin.
set -euo pipefail
root=$(git rev-parse --show-toplevel)
here=$root/scripts/release-gate
sha=$(git -C "$root" rev-parse "${1:?usage: release-gate.sh <sha>}^{commit}")
tree=$(git -C "$root" rev-parse "$sha^{tree}")
out=${GATE_OUT:-$root/target/release-gate}/${sha:0:12}
reuse=${GATE_REUSE:-0}
[ "$reuse" = 1 ] && [ -s "$out/dist/SHA256SUMS.txt" ] || { reuse=0; rm -rf "$out"; }
mkdir -p "$out/dist" "$out/logs"
started=$(date +%s)
log() { echo "release-gate: $*" >&2; }
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT

git -C "$root" archive --format=tar --prefix=src/ "$sha" | tar -xf - -C "$work"
git -C "$root" show "$sha:README.md" >"$out/README.md"
version=$(git -C "$root" show "$sha:mcp/package.json" | jq -r .version)
log "${sha:0:12} (tree ${tree:0:12}) computah-driver@$version -> $out"

# A version npm already has can't be published again, and `install` pins `computah-driver@<version>` in client
# configs, so a stranger would get the bytes already on npm, not these.
# The README must send a stranger to the archives published with this package: every release URL names v<version>,
# and the crate carries the same version.
crate=$(git -C "$root" show "$sha:crates/computah/Cargo.toml" | sed -n 's/^version = "\(.*\)"/\1/p' | head -n 1)
stale=$(grep -o 'releases/download/[^/]*/' "$out/README.md" | sort -u | grep -vx "releases/download/v$version/" || true)
[ "$crate" = "$version" ] && [ -z "$stale" ] && grep -q "releases/download/v$version/" "$out/README.md" ||
  { log "version mismatch: package $version, crate $crate, README ${stale:-has no release URL}"; exit 2; }
# Fail closed: a registry that can't be asked is not proof the version is free.
published=$(npm view computah-driver versions --json 2>"$out/logs/npm-view.err") ||
  { grep -q E404 "$out/logs/npm-view.err" && published='[]'; } ||
  { log "can't ask npm which versions exist:"; cat "$out/logs/npm-view.err" >&2; exit 2; }
unpublished=true
if jq -e --arg v "$version" '[.] | flatten | index($v)' <<<"$published" >/dev/null; then
  log "FAIL computah-driver@$version is already on npm; bump mcp/package.json (testing the bytes anyway)"
  unpublished=false
fi

tgz=computah-driver-$version.tgz

# A bare binary can't carry a stapled ticket, so Gatekeeper asks Apple for it online the first time it runs.
sign_mac() {
  local t bin
  mkdir -p "$work/notary"
  for t in aarch64 x86_64; do
    bin=$CARGO_TARGET_DIR/$t-apple-darwin/release/computah
    codesign --force --options runtime --timestamp --identifier dev.computah.driver --sign "$MAC_SIGN_IDENTITY" "$bin"
    codesign --verify --strict "$bin"
    codesign -dvv "$bin" 2>&1 | grep -q '^Authority=Developer ID Application' || { echo "$bin has no Developer ID signature"; return 1; }
    cp "$bin" "$work/notary/computah-$t"
  done
  ditto -c -k "$work/notary" "$work/notary.zip"
  xcrun notarytool submit "$work/notary.zip" --keychain-profile "${MAC_NOTARY_PROFILE:-computah}" --wait --output-format json |
    tee "$out/logs/notary.json"
  jq -e '.status == "Accepted"' "$out/logs/notary.json" >/dev/null || { echo "Apple did not accept the binaries"; return 1; }
}

build() {
  cd "$work/src"
  export CARGO_TARGET_DIR=${GATE_TARGET_DIR:-$root/target/release-gate/build}
  local t
  # glibc 2.35 is Ubuntu 22.04's, the oldest the Linux releases promise.
  for t in x86_64 aarch64; do
    cargo zigbuild --release --locked -q --target "$t-unknown-linux-gnu.2.35" --bin computah
    cargo xwin build --release --locked -q --target "$t-pc-windows-msvc" --bin computah
    cargo build --release --locked -q --target "$t-apple-darwin" --bin computah
  done
  if [ -n "${MAC_SIGN_IDENTITY:-}" ]; then sign_mac; fi
  # Without macOS file attributes, which make GNU tar warn on Linux.
  pack() { tar --no-xattrs --no-mac-metadata -czf "$out/dist/$1" -C "$CARGO_TARGET_DIR/$2/release" computah; }
  pack computah-linux-x64.tar.gz x86_64-unknown-linux-gnu
  pack computah-linux-arm64.tar.gz aarch64-unknown-linux-gnu
  pack computah-darwin-x64.tar.gz x86_64-apple-darwin
  pack computah-darwin-arm64.tar.gz aarch64-apple-darwin
  zip -qj "$out/dist/computah-win32-x64.zip" "$CARGO_TARGET_DIR/x86_64-pc-windows-msvc/release/computah.exe"
  zip -qj "$out/dist/computah-win32-arm64.zip" "$CARGO_TARGET_DIR/aarch64-pc-windows-msvc/release/computah.exe"
  (cd mcp && npm ci --silent --no-audit --no-fund && npm run build --silent && npm pack --silent --pack-destination "$out/dist" >/dev/null)
  (cd "$out/dist" && shasum -a 256 computah-*.tar.gz computah-*.zip "$tgz" >SHA256SUMS.txt)
}
if [ "$reuse" = 0 ]; then
  log "building the six archives and the package on this Mac"
  # Not `(build) || …`: bash ignores `set -e` inside that, and a failed compile or signature would ship the last bytes.
  set +e; (set -e; build) >"$out/logs/build.log" 2>&1; built=$?; set -e
  [ "$built" = 0 ] || { log "build failed:"; tail -n 40 "$out/logs/build.log" >&2; exit 1; }
fi
(cd "$out/dist" && shasum -a 256 -c SHA256SUMS.txt >/dev/null) || { log "the bytes changed since they were built"; exit 1; }
cat "$out/dist/SHA256SUMS.txt" >&2

# Each Mac binary starts and answers. Its desktop checks need a Mac nobody is using.
mac_starts() {
  local home=$work/home
  mkdir -p "$home/$1" && tar -xzf "$out/dist/computah-darwin-$1.tar.gz" -C "$home/$1"
  { HOME=$home COMPUTAH_SHARED_DAEMON=0 arch "-$2" "$home/$1/computah" --self-test || true; } 2>/dev/null | grep -q '"protocol_version"'
}
mac_smoke=true
mac_starts arm64 arm64 && mac_starts x64 x86_64 || { mac_smoke=false; log "a Mac binary doesn't start"; }

try_linux() { # try_linux <docker arch> <release arch>
  local dir=$work/try-$2 image=computah-release-gate:$1
  mkdir -p "$dir"
  cp "$out/README.md" "$out/dist/computah-linux-$2.tar.gz" "$out/dist/$tgz" "$here"/{registry.mjs,mcp-check.mjs,try-unix.sh,desktop.sh} "$dir/"
  docker build -q --platform "linux/$1" -t "$image" - <"$here/Dockerfile" >/dev/null &&
    docker run --rm --init --platform "linux/$1" --memory 2g --shm-size 256m --cap-drop ALL --security-opt no-new-privileges \
      -v "$dir:/try:ro" "$image" dbus-run-session -- bash /try/desktop.sh "computah-linux-$2.tar.gz" "$tgz"
}
mac_team=$(codesign -dvv "$work/home/arm64/computah" 2>&1 | sed -n 's/^TeamIdentifier=//p' | grep -v 'not set' || true)
log "Mac signature: ${mac_team:-none}"

log "trying the bytes on fresh Linux desktops"
for a in arm64:arm64 amd64:x64; do
  try_linux "${a%:*}" "${a#*:}" >"$out/logs/try-linux-${a#*:}.log" 2>&1 && st=0 || st=$?
  echo "$st" >"$out/logs/try-linux-${a#*:}.exit"
done

steps_of() { tr -d '\r' <"$1" | grep -E '^(PASS|FAIL) ' | jq -Rn '[inputs|split(" ")|{(.[1]):(.[0]=="PASS")}]|add // {}'; }
result() { # result <log> <archive>: did every step of the Quickstart pass on these bytes? null when nobody ran it
  local f
  [ -s "$1" ] || { echo null; return; }
  for f in "$2" "$tgz"; do
    tr -d '\r' <"$1" | grep -qiF "BYTES $(awk -v f="$f" '$2 == f {print $1}' "$out/dist/SHA256SUMS.txt") $f" || { log "$1 is not about this $f"; echo false; return; }
  done
  steps_of "$1" | jq '. as $s | all("install", "doctor", "first-action", "client-config"; $s[.] == true) and all($s[]; .)'
}
os_json=
for d in linux-arm64 linux-x64 windows mac; do
  f=$out/logs/try-$d.log
  case $d in mac) archive=computah-darwin-arm64.tar.gz ;; windows) archive=computah-win32-x64.zip ;; *) archive=computah-$d.tar.gz ;; esac
  pass=$(result "$f" "$archive")
  [ ! -s "$out/logs/try-$d.exit" ] || [ "$(cat "$out/logs/try-$d.exit")" = 0 ] || pass=false
  [ "$d" != mac ] || [ "$mac_smoke" = true ] || pass=false
  log "$d: $(case $pass in true) echo pass ;; null) echo 'NOT RUN' ;; *) echo FAIL ;; esac)"
  [ ! -s "$f" ] || grep -E '^(PASS|FAIL) ' "$f" | sed 's/^/  /' >&2 || true
  os_json+=$(jq -n --arg os "$d" --argjson pass "$pass" --argjson steps "$([ -s "$f" ] && steps_of "$f" || echo '{}')" '{($os):{pass:$pass,steps:$steps}}')
done
jq -n --arg sha "$sha" --arg tree "$tree" --arg version "$version" --argjson unpublished "$unpublished" \
  --arg at "$(date -u +%Y-%m-%dT%H:%M:%SZ)" --argjson mins $((($(date +%s) - started + 59) / 60)) --argjson smoke "$mac_smoke" --arg team "$mac_team" \
  --argjson tried "$(echo "$os_json" | jq -s 'add')" \
  --argjson digests "$(jq -Rn '[inputs|split("  ")|{(.[1]):.[0]}]|add' <"$out/dist/SHA256SUMS.txt")" '
  {linux: {pass: ($tried["linux-arm64"].pass and $tried["linux-x64"].pass), steps: {arm64: $tried["linux-arm64"].steps, x64: $tried["linux-x64"].steps}},
   windows: $tried.windows, mac: $tried.mac} as $os | {
    gate: "release-gate", sha: $sha, tree: $tree, package: "computah-driver@\($version)",
    pass: ($unpublished and ([$os[].pass] | all(. == true))), at: $at,
    version_unpublished: $unpublished, minutes: $mins, published: false, sha256: $digests, os: $os,
    not_run: [$os | to_entries[] | select(.value.pass == null) | .key],
    mac_binaries_start: $smoke, mac_signed_by_team: (if $team == "" then null else $team end),
    not_covered: ["win32-arm64 on a real machine", "macOS permission prompts",
      "a real agent client sending prompts (the written config is launched and spoken to over MCP instead)"]
  }' >"$out/receipt.json"
log "receipt: $out/receipt.json"
case $(jq -r 'if .pass then "pass" elif ([.os[].pass] | any(. == false)) or (.version_unpublished | not) then "fail" else "partial" end' "$out/receipt.json") in
  pass) exit 0 ;;
  partial) log "INCOMPLETE: $(jq -r '.not_run | join(", ")' "$out/receipt.json") not run. This can't be published"; exit 3 ;;
  *) exit 1 ;;
esac
