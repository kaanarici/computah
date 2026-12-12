// Electron fixture for scenarios/: two windows of one app ("ComputahFixture"), then a separate app's
// window covering both. Prints READY once covered. Runs unpacked (`electron <this dir> [form]`), without
// --force-renderer-accessibility, so the driver must wake Chromium's accessibility tree and find the
// product name itself.
const { app, BrowserWindow } = require('electron');
const { spawn } = require('node:child_process');
const path = require('node:path');

const page = (title, body) =>
  `data:text/html;charset=utf-8,${encodeURIComponent(`<!doctype html><title>${title}</title><body>${body}</body>`)}`;
const counter = `<p id="n">Clicks: 0</p><button onclick="document.getElementById('n').textContent = 'Clicks: ' + ++window.c">Increment</button><script>window.c = 0</script>`;

// `form` mode: one chat-style window whose textarea submits on a plain Enter (Shift+Enter is a new line), and a
// Notes textarea that starts with text and holds at most 20 characters.
const form = `<form id="f"><textarea id="m" aria-label="Message"></textarea><button>Send</button></form><p id="s">Submits: 0</p>
<textarea id="t" aria-label="Notes" maxlength="20">old draft</textarea>
<script>let n = 0; const f = document.getElementById('f');
f.onsubmit = (e) => { e.preventDefault(); document.getElementById('s').textContent = 'Submits: ' + ++n; };
document.getElementById('m').addEventListener('keydown', (e) => { if (e.key === 'Enter' && !e.shiftKey) { e.preventDefault(); f.requestSubmit(); } });</script>`;

const drag = `<button id="source">Start handle</button><button id="target" style="margin-left:180px">End handle</button>
<p id="status">Drops: 0</p><script>
let down = false, moved = false, drops = 0;
document.addEventListener('mousedown', event => {
  down = event.button === 0 && event.target.id === 'source';
  moved = false;
});
document.addEventListener('mousemove', event => {
  if (down && event.buttons === 1 && event.clientX > 110 && event.clientX < 230) moved = true;
});
document.addEventListener('mouseup', event => {
  if (down && moved && event.button === 0 && event.target.id === 'target') {
    document.getElementById('status').textContent = 'Drops: ' + ++drops;
  }
  down = false;
});</script>`;

const parent = process.ppid;
app.whenReady().then(async () => {
  const open = (title, body, x) => {
    const w = new BrowserWindow({ width: 480, height: 320, x, y: 80, title });
    w.on('page-title-updated', (e) => e.preventDefault());
    return w.loadURL(page(title, body));
  };
  setInterval(() => process.ppid !== parent && app.quit(), 250);
  if (process.argv.includes('form')) {
    await open('Fixture Form', form, 80);
    return setTimeout(() => console.log('READY'), 1500);
  }
  await open('Fixture Web', process.argv.includes('drag') ? drag : counter, 80);
  await open('Fixture Notes', '<h1>Notes</h1><p>Second window of the same app</p>', 600);
  const sandbox = process.argv.includes('--no-sandbox') ? ['--no-sandbox'] : [];
  const cover = spawn(process.execPath, [...sandbox, path.join(__dirname, 'cover')], { stdio: ['ignore', 'pipe', 'inherit'] });
  cover.stdout.on('data', (d) => String(d).includes('COVERED') && setTimeout(() => console.log('READY'), 1500));
  app.on('quit', () => cover.kill());
});
app.on('window-all-closed', () => app.quit());
