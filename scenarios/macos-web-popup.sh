#!/usr/bin/env bash
set -euo pipefail
[[ ${REPRO_DESKTOP:-} == 1 ]] || { echo 'Use a disposable Mac desktop' >&2; exit 2; }
cd "$(dirname "$0")/.."
electron=tests/fixtures/electron/node_modules/electron/dist/Electron.app/Contents/MacOS/Electron
work=$(mktemp -d)
trap 'if [[ -n ${observer:-} ]]; then kill "$observer" || true; fi; if [[ -n ${fixture:-} ]]; then kill "$fixture" || true; fi' EXIT
swiftc scenarios/macos-popup-observer.swift -o "$work/Editor"
cat > "$work/options.cjs" <<'JS'
const { app, BrowserWindow } = require('electron');
app.commandLine.appendSwitch('force-renderer-accessibility');
app.whenReady().then(async () => {
  const win = new BrowserWindow({width:430, height:300});
  win.webContents.on('console-message', event => { if (event.message.startsWith('changed:')) console.log(event.message); });
  await win.loadURL('data:text/html,' + encodeURIComponent(`<title>Formatting</title>
    <label>Size<select onchange="console.log('changed:'+this.value)"><option>Small</option><option>Large</option></select></label>
    <label>Spacing<select onmousedown="this.removeAttribute('onmousedown'); this.replaceWith(this.cloneNode(true)); console.log('changed:replaced')"
      onchange="console.log('changed:spacing')"><option>Single</option><option>Double</option></select></label>`));
  console.log('ready');
});
JS
"$electron" "$work/options.cjs" > "$work/events" &
fixture=$!
for attempt in {1..70}; do grep -qx ready "$work/events" && break; sleep .1; done
grep -qx ready "$work/events"
"$work/Editor" "$fixture" "$work/stop" > "$work/observer" &
observer=$!
for attempt in {1..50}; do grep -qx ready "$work/observer" && break; sleep .1; done
grep -qx ready "$work/observer"
node mcp/dist/host/computer-use-mcp-cli.js eval --json <<'JS' | jq -er '.text' | tee "$work/result"
const app = computer.getApp('com.github.Electron');
const size = async () => (await app.find({role:'AXPopUpButton'}))[0];
const initial = await size();
if (initial?.value !== 'Small') throw Error('missing size');
const note = await app.click(initial).then(() => '', e => e.message);
const ref = note.match(/app\.select\("(@\d+:e\d+)"/)?.[1];
if (!ref || !note.includes('Small')) throw Error(note);
await app.select(ref, 'Large');
return (await size()).value;
JS
touch "$work/stop"
for attempt in {1..50}; do grep -q '^samples ' "$work/observer" && break; sleep .1; done
cat "$work/observer" "$work/events"
grep -qx verified "$work/observer"
grep -qx Large "$work/result"
diff -u <(printf 'changed:Large\n') <(grep '^changed:' "$work/events")

node mcp/dist/host/computer-use-mcp-cli.js eval --json <<'JS' | jq -er '.text' | tee "$work/replaced"
const app = computer.getApp('com.github.Electron');
const spacing = async () => (await app.find({role:'AXPopUpButton', label:'Spacing'}))[0];
await app.foreground();
try {
  const button = await spacing();
  if (button?.value !== 'Single') throw Error('missing spacing');
  const result = await app.select(button, 'Double').then(text => ({text}), error => ({error: error.message}));
  const after = await spacing();
  if (!result.error || after?.value !== 'Single' || !after.flags.includes('collapsed')) throw Error(JSON.stringify({result,after}));
  return 'stopped';
} finally { await app.endForeground(); }
JS
grep -qx stopped "$work/replaced"
diff -u <(printf 'changed:Large\nchanged:replaced\n') <(grep '^changed:' "$work/events")
