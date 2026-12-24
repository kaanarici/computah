#!/usr/bin/env bash
# Runs ON a fresh Mac or Linux desktop, in a directory holding the candidate's README.md, native archive, npm tarball,
# registry.mjs and mcp-check.mjs. Follows the README Quickstart as a stranger would, from those exact files:
# extract the archive into ~/.computah/runtime, `npx computah-driver doctor`, the README's first action for this OS,
# `install cursor --apply`, then one action through the server the written config launches.
#   bash try-unix.sh <archive> <package.tgz>
set -uo pipefail
archive=$1 tgz=$2 here=$(pwd) fail=0
step() { echo "== $1"; }
for f in "$archive" "$tgz"; do # which bytes this log is about
  echo "BYTES $( (sha256sum "$f" 2>/dev/null || shasum -a 256 "$f") | cut -d' ' -f1) $f"
done
check() { if "${@:2}"; then echo "PASS $1"; else echo "FAIL $1"; fail=1; fi; }
node registry.mjs "$tgz" >registry.log 2>&1 &
reg=$!
trap 'kill $reg 2>/dev/null' EXIT
sleep 1
npm config set registry http://127.0.0.1:4873/ # what `npm publish` will make true for everyone; nothing is published

step "1. Install the native driver"
mkdir -p ~/.computah/runtime && tar -xz -C ~/.computah/runtime <"$archive"
check install test -x ~/.computah/runtime/computah

step "2. npx computah-driver doctor"
npx --yes computah-driver doctor 2>&1 | tee doctor.txt
check doctor grep -q '^Ready\.' doctor.txt

step "3. First action (README)"
case $(uname) in Darwin) app=TextEdit ;; *) app=gedit ;; esac
[ "$app" = gedit ] && ! command -v gedit >/dev/null && sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq gedit >/dev/null 2>&1
first=$(grep -m1 "^npx computah-driver eval .*getApp(\"$app\")" README.md)
echo "\$ $first"
bash -c "$first" 2>&1 | tee first.txt
check first-action grep -qx 'Second line' first.txt

step "4. Connect your agent: install cursor --apply"
npx --yes computah-driver install cursor --apply 2>&1
cat ~/.cursor/mcp.json
check client-config node mcp-check.mjs ~/.cursor/mcp.json \
  "const a = computer.getApp(\"$app\"); await a.open(); const [ed] = await a.find({ role: \"$([ "$app" = gedit ] && echo text || echo textarea)\" }); await a.type(ed, \"via MCP config\"); return await a.text(ed);" \
  'via MCP config'
claude=$(npx --yes computah-driver install claude 2>/dev/null | grep -m1 '^claude mcp add ')
echo "\$ $claude"
check claude-command bash -c '[ -n "$1" ] && bash -n -c "$1"' _ "$claude"
npm config delete registry
cd "$here"
exit $fail
