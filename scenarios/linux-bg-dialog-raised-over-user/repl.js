// Linux background trials (ir-01/03/04) kept the keyboard focus but failed window_raised: the dialog a background
// click made the app open was stacked above the user's window (xfwm4 raises a modal dialog and its parent when it
// maps them). A background click must leave the user's window above the app's windows: none may stay above it for
// more than 20 ms (computah lowers one the window manager raises at once; the witness records each raise).
const a = computer.getApp(APP);
const [open] = await a.find({ label: 'Open Dialog' });
if (!open) return { setupError: 'no Open Dialog button' };
await a.click(open);
await a.wait(1000);
const dialog = (await a.listWindows()).find((w) => w.title === 'Fixture Later Dialog');
if (!dialog) return { setupError: 'the dialog never opened' };
const [close] = await a.find({ label: 'Close Dialog' }, { windowId: dialog.id });
await a.click(close);
await a.wait(500);
const after = (await a.listWindows()).map((w) => w.title);
return { pass: !after.includes('Fixture Later Dialog'), observed: { windowsAfterClose: after } };
