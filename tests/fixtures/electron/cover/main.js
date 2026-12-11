// The user's window: a separate app that opens over the fixture's windows and keeps focus.
const { app, BrowserWindow } = require('electron');

app.whenReady().then(async () => {
  const w = new BrowserWindow({ width: 1200, height: 560, x: 0, y: 0, title: 'User Window', show: false });
  w.once('ready-to-show', () => (w.show(), w.focus(), console.log('COVERED')));
  await w.loadURL('data:text/html,<title>User Window</title><h1>The user is working here</h1>');
});
