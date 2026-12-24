#!/usr/bin/env bash
set -euo pipefail
[[ ${REPRO_DESKTOP:-} == 1 ]] || { echo 'Use a disposable Mac desktop' >&2; exit 2; }
cd "$(dirname "$0")/.."
electron=tests/fixtures/electron/node_modules/electron/dist/Electron.app/Contents/MacOS/Electron
[[ -x $electron ]] || { echo 'Run npm ci in tests/fixtures/electron' >&2; exit 2; }
work=$(mktemp -d)
trap 'if [[ -n ${observer:-} ]]; then kill "$observer" || true; fi; if [[ -n ${fixture:-} ]]; then kill "$fixture" || true; fi; rm -rf "$work"' EXIT
swiftc scenarios/macos-popup-observer.swift -o "$work/Editor"
cat > "$work/paper.cjs" <<'JS'
const { app, BrowserWindow } = require('electron');
app.commandLine.appendSwitch('force-renderer-accessibility');
app.whenReady().then(async () => {
  const win = new BrowserWindow({width:430, height:300});
  win.on('focus', () => console.log('focus'));
  win.on('blur', () => console.log('blur'));
  win.webContents.on('console-message', event => {
    if (event.message.startsWith('changed:')) console.log(event.message);
  });
  await win.loadURL('data:text/html,' + encodeURIComponent(`<title>Paper Studio</title>
    <label>Stock<select onchange="console.log('changed:stock',this.value); if(this.value==='3') setTimeout(()=>this.value='1',800)">
      <option value="1">Ink</option><option value="2">Navy</option><option value="3">Pearl</option>
      <option disabled>Unavailable</option><option>Oat</option><option>Oat</option>
    </select></label>
    <label>Border<select onchange="console.log('changed:border',this.value)"><option>White</option><option>Navy</option></select></label>
    <label>Trim<select onfocus="this.removeAttribute('onfocus'); this.replaceWith(this.cloneNode(true))"
      onchange="console.log('changed:trim',this.value)"><option>Clear</option><option>Navy</option></select></label>`));
  console.log('ready');
});
JS
"$electron" "$work/paper.cjs" > "$work/events" &
fixture=$!
for attempt in {1..70}; do grep -qx ready "$work/events" && break; sleep .1; done
grep -qx ready "$work/events"
"$work/Editor" "$fixture" "$work/stop" > "$work/observer" &
observer=$!
for attempt in {1..50}; do grep -qx ready "$work/observer" && break; sleep .1; done
grep -qx ready "$work/observer"
for attempt in {1..40}; do grep -qx blur "$work/events" && break; sleep .1; done
grep -qx blur "$work/events"
node mcp/dist/host/computer-use-mcp-cli.js eval --json <<'JS' | jq -er '.text' | tee "$work/background"
const app = computer.getApp('com.github.Electron');
const buttons = async () => (await app.readNodes()).nodes.filter(node => node.role === 'AXPopUpButton');
const errors = [];
await app.select((await buttons())[0], 'Ink');
await app.select((await buttons())[0], 'Navy');
await app.select((await buttons())[0], 'Ink');
await app.select((await buttons())[0], 'Navy');
const afterNavy = await buttons();
if (afterNavy.map(node => node.value).join() !== 'Navy,White,Clear' || afterNavy.some(node => !node.flags.includes('collapsed'))) {
  errors.push(['Navy', afterNavy]);
}
for (const value of ['Missing', 'Unavailable', null]) {
  const [button] = await buttons();
  const error = await (value ? app.select(button, value) : app.expand(button)).then(() => '', failure => failure.message);
  if (!error) errors.push([value, 'expected refusal']);
  const after = await buttons();
  if (after.map(node => node.value).join() !== 'Navy,White,Clear' || after.some(node => !node.flags.includes('collapsed'))) errors.push([value, after]);
}
return errors.length ? errors : 'verified';
JS
touch "$work/stop"
for attempt in {1..50}; do grep -q '^samples ' "$work/observer" && break; sleep .1; done
cat "$work/observer"
grep -qx verified "$work/observer"
grep -qx verified "$work/background"
diff -u <(printf 'changed:stock 2\nchanged:stock 1\nchanged:stock 2\n') <(grep '^changed:' "$work/events")
node mcp/dist/host/computer-use-mcp-cli.js eval --json <<'JS' | jq -er '.text' | tee "$work/result"
const app = computer.getApp('com.github.Electron');
const buttons = async () => (await app.readNodes()).nodes.filter(node => node.role === 'AXPopUpButton');
const choose = (button, value) => app.select(button, value).then(() => '', failure => failure.message.split('\n')[0]);
await app.foreground();
try {
  await app.expand((await buttons())[0]);
  const open = await choose((await buttons())[0], 'Navy');
  if (!/Close the existing menu/.test(open)) throw Error('open menu: ' + open);
  await app.collapse((await buttons())[0]);
  for (const [index, value, expected] of [[0,'Navy'], [0,'Navy'], [0,'Missing',/not found/], [0,'Oat',/Multiple options/],
    [0,'Unavailable',/disabled/], [1,'navy'], [0,'Pearl']]) {
    const error = await choose((await buttons())[index], value);
    const after = await buttons();
    if ((expected ? !expected.test(error) : error || after[index].value.toLowerCase() !== value.toLowerCase()) ||
        after.length !== 3 || after.some(node => !node.flags.includes('collapsed'))) throw Error(JSON.stringify({value,error,after}));
  }
  const stale = (await buttons())[0];
  await app.wait(1100);
  const error = await choose(stale, 'Navy');
  if (stale.value !== 'Pearl' || !/Selection changed|stale/i.test(error) || (await buttons())[0].value !== 'Ink') throw Error('stale selection: ' + error);
  const replaced = await choose((await buttons())[2], 'Navy');
  const after = await buttons();
  if (!replaced || after[2].value !== 'Clear' || !after[2].flags.includes('collapsed')) throw Error('replaced: ' + replaced);
  await app.select(after[0], 'Navy');
  return 'verified';
} finally { await app.endForeground(); }
JS
grep -qx verified "$work/result"
diff -u <(printf 'changed:stock 2\nchanged:stock 1\nchanged:stock 2\nchanged:border Navy\nchanged:stock 3\nchanged:stock 2\n') <(grep '^changed:' "$work/events")
