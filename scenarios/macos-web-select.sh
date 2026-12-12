#!/usr/bin/env bash
set -euo pipefail
[[ ${REPRO_DESKTOP:-} == 1 ]] || { echo 'Use a disposable Mac desktop' >&2; exit 2; }
cd "$(dirname "$0")/.."
electron=tests/fixtures/electron/node_modules/electron/dist/Electron.app/Contents/MacOS/Electron
[[ -x $electron ]] || { echo 'Run npm ci in tests/fixtures/electron' >&2; exit 2; }
work=$(mktemp -d)
trap 'if [[ -n ${fixture:-} ]]; then kill "$fixture" || true; fi; rm -rf "$work"' EXIT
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
    <label>Stock<select onchange="console.log('changed:stock',this.value)">
      <option value="1">Ink</option><option value="2">Navy</option><option value="3">Pearl</option>
      <option disabled>Unavailable</option><option>Oat</option><option>Oat</option>
    </select></label>
    <label>Border<select onchange="console.log('changed:border',this.value)"><option>White</option><option>Navy</option></select></label>`));
  console.log('ready');
});
JS
"$electron" "$work/paper.cjs" > "$work/events" &
fixture=$!
for attempt in {1..70}; do grep -qx ready "$work/events" && break; sleep .1; done
grep -qx ready "$work/events"
open -a TextEdit
for attempt in {1..40}; do grep -qx blur "$work/events" && break; sleep .1; done
grep -qx blur "$work/events"
node mcp/dist/host/computer-use-mcp-cli.js eval --json <<'JS' | jq -er '.text' | tee "$work/result"
const app = computer.getApp('com.github.Electron');
const buttons = async () => (await app.readNodes()).nodes.filter(node => node.role === 'AXPopUpButton');
for (const [index, value, expected] of [[0,'Navy'], [0,'Navy'], [0,'Missing',/not found/], [0,'Oat',/Multiple options/], [0,'Unavailable',/disabled/], [1,'navy'], [0,'Pearl']]) {
  const button = (await buttons())[index];
  const error = await app.select(button, value).then(() => '', failure => failure.message.split('\n')[0]);
  const after = await buttons();
  if ((expected ? !expected.test(error) : error || after[index].value.toLowerCase() !== value.toLowerCase()) ||
      after.length !== 2 || after.some(node => !node.flags.includes('collapsed'))) throw Error(JSON.stringify({value,error,after}));
}
return 'verified';
JS
grep -qx verified "$work/result"
diff -u <(printf 'blur\nchanged:stock 2\nchanged:border Navy\nchanged:stock 3\n') <(sed -n '/^blur$/,$p' "$work/events")
