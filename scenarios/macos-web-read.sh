#!/usr/bin/env bash
# Run on a disposable Mac with a built MCP CLI, COMPUTAH_BIN and a fresh desktop.
set -euo pipefail
[[ ${REPRO_DESKTOP:-} == 1 ]] || { echo 'Use a disposable Mac desktop' >&2; exit 2; }
cd "$(dirname "$0")/.."
: "${COMPUTAH_BIN:?Set an absolute path to the helper}"
chrome=${CHROME_APP:-/Applications/Google Chrome for Testing.app}
electron=${ELECTRON_APP:-tests/fixtures/electron/node_modules/electron/dist/Electron.app}
work=$(mktemp -d)
export COMPUTAH_SHARED_DAEMON=0
cat > "$work/journal.html" <<'HTML'
<!doctype html><meta charset=utf-8><title>Field journal</title>
<style>body{font:18px system-ui} main{max-width:640px;padding-bottom:100px;margin:auto} li{margin:8px}</style>
<main><h1>Departure schedule</h1><ol></ol>
<p>Juniper ferry departs at sunset</p><label>Dock number <input id="dock"></label>
<button>Reserve berth</button></main>
<script>
document.querySelector("ol").innerHTML=Array.from({length:900},(_,i)=>'<li>Archived crossing '+i+' via northern channel</li>').join('');
window.onresize=window.onload=()=>{dock.focus();window.scrollTo(0,document.body.scrollHeight)}
</script>
HTML
cat > "$work/ferry.cjs" <<'JS'
const {app, BrowserWindow} = require('electron');
let win;
app.whenReady().then(() => {
  win = new BrowserWindow({width:920, height:650});
  win.loadFile(__dirname + '/journal.html');
});
JS
mkdir -p "$work/Harbor.app/Contents/MacOS"
cat > "$work/Harbor.app/Contents/Info.plist" <<'PLIST'
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>org.example.harbor</string>
<key>CFBundleName</key><string>Harbor</string>
<key>CFBundleExecutable</key><string>Harbor</string>
<key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>
PLIST
cat > "$work/harbor.swift" <<'SWIFT'
import AppKit
import WebKit
let app = NSApplication.shared
app.setActivationPolicy(.regular)
let window = NSWindow(contentRect: NSRect(x:40, y:70, width:930, height:620),
                      styleMask: [.titled, .closable, .resizable], backing: .buffered, defer: false)
let view = WKWebView(frame: window.contentView!.bounds)
window.contentView = view
window.title = "Harbor"
let file = Bundle.main.bundleURL.deletingLastPathComponent().appendingPathComponent("journal.html")
view.loadFileURL(file, allowingReadAccessTo: file)
window.makeKeyAndOrderFront(nil)
app.run()
SWIFT
nice -n 10 swiftc -j 4 "$work/harbor.swift" -o "$work/Harbor.app/Contents/MacOS/Harbor"

pids=()
trap 'for pid in "${pids[@]}"; do kill "$pid" 2>/dev/null || true; done' EXIT
"$work/Harbor.app/Contents/MacOS/Harbor" & pids+=("$!")
"$chrome/Contents/MacOS/Google Chrome for Testing" --no-first-run --no-default-browser-check \
  --user-data-dir="$work/profile" "file://$work/journal.html" >"$work/chrome.log" 2>&1 & pids+=("$!")
"$electron/Contents/MacOS/Electron" "$work/ferry.cjs" >"$work/electron.log" 2>&1 & pids+=("$!")
sleep 3
for pid in "${pids[@]}"; do kill -0 "$pid"; done
failed=0
for id in org.example.harbor com.google.chrome.for.testing com.github.Electron; do
  echo "$id"
  # One public read, without an earlier AX probe that could warm the web process.
  echo "return await computer.getApp('$id').read();" | node mcp/dist/host/computer-use-mcp-cli.js eval --json > "$work/$id.json" || failed=1
  node - "$work/$id.json" <<'JS' || failed=1
const {ok, text} = require(process.argv[2]);
const assert = require('node:assert/strict');
assert.ok(ok, text);
assert.match(text, /Archived crossing 899 .*Juniper ferry departs at sunset.*AXTextField .*Dock number.*AXButton .*Reserve berth/s);
assert.doesNotMatch(text, /Archived crossing 0 via/);
console.log(text.split('\n').filter(line => /Juniper|Dock number|Reserve berth/.test(line)).join('\n'));
JS
done
exit "$failed"
