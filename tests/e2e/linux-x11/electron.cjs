const { app, BrowserWindow } = require('electron');
app.whenReady().then(() => new BrowserWindow({ width: 700, height: 560 }).loadURL(process.env.PAGE));
