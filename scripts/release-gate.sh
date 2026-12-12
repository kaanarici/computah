#!/usr/bin/env bash
# Qualifies a release candidate privately, the way a stranger meets it. Publishes nothing.
#   scripts/release-gate.sh <sha>
# 1. Builds the six native archives (release.yml names, one binary at the archive root) and `npm pack`s computah-driver
#    from the exact tree of <sha>: Linux and Windows on a fresh Boat VM, macOS on a fresh Revyl Mac. Records sha256s.
# 2. On three more fresh machines (Boat Ubuntu desktop, Boat Windows 11 from computah-win-ci, Revyl Mac) follows the
#    README Quickstart from those exact files: archive into ~/.computah/runtime, `npx computah-driver doctor`, the
#    README's first action, `install cursor --apply`, and one action through the server that config launches. npx
#    resolves the package through a local one-package registry (scripts/release-gate/registry.mjs) serving the tarball.
# 3. Writes receipt.json beside the bytes in $GATE_OUT/<sha12> (default target/release-gate): tree, digests, per-OS
#    steps, which architectures ran. Every machine is deleted or stopped on exit. Exits 0 only when all three pass.
# Publishing those same bytes is scripts/release-promote.sh <receipt.json>. Needs ~/.ascii/bin/boat and ~/.revyl/bin/revyl signed in.
set -euo pipefail
R=${REVYL_BIN:-$HOME/.revyl/bin/revyl}
B=${BOAT_BIN:-$HOME/.ascii/bin/boat}
root=$(git rev-parse --show-toplevel)
here=$root/scripts/release-gate
sha=$(git -C "$root" rev-parse "${1:?usage: release-gate.sh <sha>}^{commit}")
tree=$(git -C "$root" rev-parse "$sha^{tree}")
out=${GATE_OUT:-$root/target/release-gate}/${sha:0:12}
rm -rf "$out" && mkdir -p "$out/dist" "$out/logs" "$out/m"
started=$(date +%s)
log() { echo "release-gate: $*" >&2; }

boat_out() { jq -rj 'select(.type=="stdout" or .type=="stderr").data // (.stdout // "") + (.stderr // "")'; }
boat_new() { # boat_new <name> [boat new args...] -> id; recorded for cleanup and cost
  local id
  id=$("$B" new --no-update --ttl 10800 --no-env --label gate="${sha:0:12}" --name "gate-$1-${sha:0:7}" "${@:2}" --json |
    sed -n 's/.*"event":"ready".*"id":"\(bx_[a-z0-9]*\)".*/\1/p' | head -n 1)
  [ -n "$id" ] && echo "$id" >"$out/m/boat-$1" && echo "$id"
}
boat_done() { # boat_done <name>: record its cost, delete it
  local id
  id=$(cat "$out/m/boat-$1" 2>/dev/null) || return 0
  "$B" usage --no-update --json "$id" >"$out/m/cost-boat-$1.json" 2>/dev/null || true
  "$B" delete --no-update --yes "$id" >/dev/null 2>&1 || true
  rm -f "$out/m/boat-$1"
}
boat_run() { # boat_run <id> <script>: run it detached in a login shell, wait, print its log, return its exit
  local id=$1 st f
  f=$(mktemp) && printf '%s\n' "$2" >"$f"
  "$B" files put --no-update "$id" "$f" /home/user/run.sh >/dev/null && rm -f "$f"
  "$B" exec --no-update --detach "$id" -- bash -lc 'bash -l ~/run.sh >~/run.log 2>&1; echo $? >~/run.exit' >/dev/null
  local end=$(($(date +%s) + 4500))
  until [ "$(date +%s)" -gt "$end" ] || { st=$("$B" exec --no-update "$id" -- cat /home/user/run.exit 2>/dev/null | jq -r '.stdout // empty' | tr -dc 0-9) && [ -n "$st" ]; }; do sleep 20; done
  st=${st:-124}
  "$B" exec --no-update --timeout 60 "$id" -- cat /home/user/run.log | jq -r '.stdout // empty'
  return "$st"
}
mac_new() { # mac_new <name> -> session id
  local id
  id=$("$R" computer create --wait --wait-timeout 5m --timeout 2h --session-profile none --json 2>/dev/null |
    sed -n 's/.*"computer_session_id":"\([^"]*\)".*/\1/p' | head -n 1)
  [ -n "$id" ] && echo "$id" >"$out/m/mac-$1" && echo "$id"
}
mac_done() {
  local id
  id=$(cat "$out/m/mac-$1" 2>/dev/null) || return 0
  "$R" computer stop "$id" --json >"$out/m/cost-mac-$1.json" 2>/dev/null || true
  rm -f "$out/m/mac-$1"
}
mac_run() { # mac_run <id> <script>: as boat_run, detached from exec but under the session's process (it holds TCC)
  local id=$1 st f
  f=$(mktemp) && printf '%s\n' "$2" >"$f"
  "$R" computer upload "$id" "$f" run.sh >/dev/null && rm -f "$f"
  "$R" computer exec "$id" --no-stream --timeout 2m -- /bin/bash -lc \
    "perl -MPOSIX=setsid -e 'setsid; exec @ARGV' bash -c 'bash -l run.sh >run.log 2>&1; echo \$? >run.exit' </dev/null >/dev/null 2>&1 &" >/dev/null
  local end=$(($(date +%s) + 4500))
  until [ "$(date +%s)" -gt "$end" ] || { st=$("$R" computer exec "$id" --no-stream --timeout 1m -- /bin/cat run.exit 2>/dev/null | grep -v '=' | tr -dc 0-9) && [ -n "$st" ]; }; do sleep 20; done
  st=${st:-124}
  f=$(mktemp) && "$R" computer download "$id" run.log "$f" >/dev/null && cat "$f" && rm -f "$f"
  return "$st"
}
cleanup() {
  for f in "$out"/m/boat-*; do [ -e "$f" ] && boat_done "${f##*/boat-}"; done
  for f in "$out"/m/mac-*; do [ -e "$f" ] && mac_done "${f##*/mac-}"; done
  return 0
}
trap cleanup EXIT

git -C "$root" archive --format=tar.gz --prefix=src/ "$sha" >"$out/src.tgz"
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

build_linux() {
  local id
  id=$(boat_new build-linux --type large)
  "$B" files put --no-update "$id" "$out/src.tgz" /home/user/src.tgz >/dev/null || return
  "$B" files put --no-update "$id" "$here/build-linux.sh" /home/user/build-linux.sh >/dev/null || return
  [ -n "$id" ] || return 1
  boat_run "$id" 'tar xzf src.tgz && bash build-linux.sh' || return
  for f in computah-linux-x64.tar.gz computah-linux-arm64.tar.gz computah-win32-x64.zip computah-win32-arm64.zip \
    "computah-driver-$version.tgz"; do
    "$B" files get --no-update "$id" "/home/user/out/$f" "$out/dist/$f" >/dev/null && [ -s "$out/dist/$f" ] || return 1
  done
}
build_mac() {
  local id
  id=$(mac_new build)
  "$R" computer upload "$id" "$out/src.tgz" src.tgz >/dev/null || return
  "$R" computer upload "$id" "$here/build-mac.sh" build-mac.sh >/dev/null || return
  [ -n "$id" ] || return 1
  mac_run "$id" 'tar xzf src.tgz && bash build-mac.sh' || return
  for f in computah-darwin-arm64.tar.gz computah-darwin-x64.tar.gz; do
    "$R" computer download "$id" "out/$f" "$out/dist/$f" >/dev/null && [ -s "$out/dist/$f" ] || return 1
  done
}
log "building on a fresh Boat VM and a fresh Revyl Mac"
(build_linux >"$out/logs/build-linux.log" 2>&1 && st=0 || st=$?; echo $st >"$out/logs/build-linux.exit"; boat_done build-linux) &
(build_mac >"$out/logs/build-mac.log" 2>&1 && st=0 || st=$?; echo $st >"$out/logs/build-mac.exit"; mac_done build) &
wait
for s in linux mac; do
  [ "$(cat "$out/logs/build-$s.exit")" = 0 ] || { log "build on $s failed:"; tail -n 40 "$out/logs/build-$s.log" >&2; exit 1; }
done
(cd "$out/dist" && shasum -a 256 computah-*.tar.gz computah-*.zip computah-driver-*.tgz >SHA256SUMS.txt)
cat "$out/dist/SHA256SUMS.txt" >&2
tgz=computah-driver-$version.tgz

try_linux() {
  local id
  id=$(boat_new try-linux)
  for f in "$out/README.md" "$out/dist/computah-linux-x64.tar.gz" "$out/dist/$tgz" "$here/registry.mjs" \
    "$here/mcp-check.mjs" "$here/try-unix.sh"; do
    "$B" files put --no-update "$id" "$f" "/home/user/try/${f##*/}" >/dev/null || return
  done
  # A stranger types in a terminal inside their desktop session: take that session's environment.
  boat_run "$id" 'cd ~/try && pid=$(pgrep -u "$USER" -n openbox) && while IFS= read -r -d "" kv; do export "$kv"; done </proc/$pid/environ && bash try-unix.sh computah-linux-x64.tar.gz '"$tgz"
}
try_windows() {
  local id
  id=$(boat_new try-windows --from computah-win-ci --type large)
  for f in "$out/README.md" "$out/dist/computah-win32-x64.zip" "$out/dist/$tgz" "$here/registry.mjs" \
    "$here/mcp-check.mjs" "$here/try-windows.ps1" "$here/try-windows.sh"; do
    "$B" files put --no-update "$id" "$f" "/home/user/try/${f##*/}" >/dev/null || return
  done
  boat_run "$id" "cd ~/try && bash try-windows.sh computah-win32-x64.zip $tgz"
}
try_mac() {
  local id
  id=$(mac_new try)
  for f in "$out/README.md" "$out/dist/computah-darwin-arm64.tar.gz" "$out/dist/$tgz" "$here/registry.mjs" \
    "$here/mcp-check.mjs" "$here/try-unix.sh"; do
    "$R" computer upload "$id" "$f" "try/${f##*/}" >/dev/null || return
  done
  # The Intel archive can't get its own Mac here; run its binary under Rosetta so it at least starts and answers.
  "$R" computer upload "$id" "$out/dist/computah-darwin-x64.tar.gz" try/computah-darwin-x64.tar.gz >/dev/null
  mac_run "$id" 'cd ~/try && bash try-unix.sh computah-darwin-arm64.tar.gz '"$tgz"' && mkdir x64 && tar -xzf computah-darwin-x64.tar.gz -C x64 &&
    { COMPUTAH_SHARED_DAEMON=0 arch -x86_64 x64/computah displays | grep -q "\"ok\":true" && echo "PASS darwin-x64-rosetta" || { echo "FAIL darwin-x64-rosetta"; false; }; }'
}
log "trying the bytes on fresh Linux, Windows and Mac machines"
for os in linux windows mac; do
  (try_$os >"$out/logs/try-$os.log" 2>&1 && st=0 || st=$?; echo $st >"$out/logs/try-$os.exit"; [ $os = mac ] && mac_done try || boat_done try-$os) &
done
wait
cleanup

ok=$unpublished
os_json=
for os in linux windows mac; do
  st=$(cat "$out/logs/try-$os.exit")
  [ "$st" = 0 ] || ok=false
  log "$os: $([ "$st" = 0 ] && echo pass || echo FAIL)"
  grep -E '^(PASS|FAIL) ' "$out/logs/try-$os.log" | sed 's/^/  /' >&2 || true
  steps=$(tr -d '\r' <"$out/logs/try-$os.log" | grep -E '^(PASS|FAIL) ' | jq -Rn '[inputs|split(" ")|{(.[1]):(.[0]=="PASS")}]|add // {}')
  os_json+=$(jq -n --arg os "$os" --argjson pass "$([ "$st" = 0 ] && echo true || echo false)" --argjson steps "$steps" \
    '{($os):{pass:$pass,steps:$steps}}')
done
cost=$(cat "$out"/m/cost-boat-*.json 2>/dev/null | jq -s '[.[].dollars // 0]|add // 0')
jq -n --arg sha "$sha" --arg tree "$tree" --arg version "$version" --argjson ok "$ok" --argjson unpublished "$unpublished" \
  --arg at "$(date -u +%Y-%m-%dT%H:%M:%SZ)" --argjson mins $((($(date +%s) - started + 59) / 60)) \
  --argjson boat_usd "$cost" --argjson os "$(echo "$os_json" | jq -s 'add')" \
  --argjson digests "$(jq -Rn '[inputs|split("  ")|{(.[1]):.[0]}]|add' <"$out/dist/SHA256SUMS.txt")" '{
    gate: "release-gate", sha: $sha, tree: $tree, package: "computah-driver@\($version)", pass: $ok, at: $at,
    version_unpublished: $unpublished,
    minutes: $mins, published: false, sha256: $digests, os: $os,
    architectures: {
      ran_install: ["linux-x64 (Boat Ubuntu 24.04, Xorg)", "win32-x64 (Boat Windows 11)", "darwin-arm64 (Revyl Mac)"],
      ran_smoke_only: ["darwin-x64 (Rosetta on the arm64 Mac: displays)", "linux-x64 self-test at build"],
      built_not_run: ["linux-arm64", "win32-arm64"]
    },
    not_covered: ["macOS permission prompts (the Revyl session already holds Accessibility and Screen Recording)",
      "a real agent client sending prompts (the written config is launched and spoken to over MCP instead)"],
    cost: {boat_usd: $boat_usd, revyl: "two Mac sessions, see m/cost-mac-*.json"}
  }' >"$out/receipt.json"
log "receipt: $out/receipt.json"
$ok
