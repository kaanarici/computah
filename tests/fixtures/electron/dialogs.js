// Real renderer prompt and a native leave confirmation owned by the Electron app.
const { app, BrowserWindow, dialog, screen } = require('electron');
const { pathToFileURL } = require('node:url');
const path = require('node:path');

app.whenReady().then(async () => {
  const display = screen.getAllDisplays().find(d => String(d.id) === process.argv[2]);
  if (!display) return app.exit(2);
  const { x, y, width, height } = display.workArea;
  const win = new BrowserWindow({ x: x + 20, y: y + 20, width: Math.min(760, width - 40),
    height: Math.min(480, height - 40), show: false, webPreferences: { sandbox: true } });
  win.on('page-title-updated', e => e.preventDefault());
  win.setTitle('Computah dialog check ' + process.pid);
  const page = pathToFileURL(path.join(__dirname, 'dialogs.html'));
  win.webContents.on('will-prevent-unload', event => {
    const choice = dialog.showMessageBoxSync(win, {
      message: 'Leave this page?', buttons: ['Leave', 'Cancel'], defaultId: 1, cancelId: 1,
    });
    if (choice === 0) event.preventDefault();
    else console.log('STAY');
  });
  win.webContents.on('did-finish-load', () => {
    if (win.webContents.getURL() === page.href + '?done') console.log('LEFT');
  });
  await win.loadURL(page.href);
  if (screen.getDisplayMatching(win.getBounds()).id !== display.id) return app.exit(2);
  screen.on('display-removed', (_, removed) => { if (removed.id === display.id) app.exit(2); });
  win.showInactive();
  console.log('READY');
});
