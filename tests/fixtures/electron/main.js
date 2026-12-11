// Electron fixture for scenarios/: two windows of one app ("ComputahFixture"), then a separate app's
// window covering both. Prints READY once covered. Runs unpacked (`electron <this dir>`), without
// --force-renderer-accessibility, so the driver must wake Chromium's accessibility tree and find the
// product name itself.
const { app, BrowserWindow } = require('electron');
const { spawn } = require('node:child_process');
const path = require('node:path');

const page = (title, body) =>
  `data:text/html;charset=utf-8,${encodeURIComponent(`<!doctype html><title>${title}</title><body>${body}</body>`)}`;
const counter = `<p id="n">Clicks: 0</p><button onclick="document.getElementById('n').textContent = 'Clicks: ' + ++window.c">Increment</button><script>window.c = 0</script>`;

const parent = process.ppid;
app.whenReady().then(async () => {
  const open = (title, body, x) => {
    const w = new BrowserWindow({ width: 480, height: 320, x, y: 80, title });
    w.on('page-title-updated', (e) => e.preventDefault());
    return w.loadURL(page(title, body));
  };
  await open('Fixture Web', counter, 80);
  await open('Fixture Notes', '<h1>Notes</h1><p>Second window of the same app</p>', 600);
  const sandbox = process.argv.includes('--no-sandbox') ? ['--no-sandbox'] : [];
  const cover = spawn(process.execPath, [...sandbox, path.join(__dirname, 'cover')], { stdio: ['ignore', 'pipe', 'inherit'] });
  cover.stdout.on('data', (d) => String(d).includes('COVERED') && setTimeout(() => console.log('READY'), 1500));
  app.on('quit', () => cover.kill());
  setInterval(() => process.ppid !== parent && app.quit(), 250);
});
app.on('window-all-closed', () => app.quit());
