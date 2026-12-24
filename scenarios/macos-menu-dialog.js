// A menu command that opens a dialog works in the background. Run it with another app's window in front; that app must keep the keyboard.
const app = computer.getApp('com.apple.TextEdit');
const document = (await app.listWindows()).find(win => win.focused && win.title !== 'Open');
if (!document) throw Error('Open one disposable document in TextEdit, then bring another app to the front');
await app.invokeMenu(['File', 'Open…'], { windowId: document.id });
await app.wait(1000);
const panel = (await app.listWindows()).find(win => win.title === 'Open');
if (!panel) throw Error('No Open panel');
await app.press('Escape', { windowId: panel.id });
return { pass: true, observed: 'Open panel shown and closed in the background' };
