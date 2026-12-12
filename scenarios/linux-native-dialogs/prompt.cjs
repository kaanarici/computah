const { app, BrowserWindow, dialog } = require('electron');

app.whenReady().then(async () => {
  const window = new BrowserWindow({ title: 'Notes' });
  const page = `<title>Notes</title><button onclick="this.textContent='Changed'">Increment</button>`;
  await window.loadURL(`data:text/html,${encodeURIComponent(page)}`);
  await dialog.showMessageBox({ type: 'question', title: 'Restart now?', message: 'Restart now?', buttons: ['Not now', 'Restart'] });
});
