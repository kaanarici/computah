// Linux background trials (ir-01/03/04) did their task but failed user_undisturbed: a background click made the app
// open a dialog, and the window manager gave that dialog the keyboard focus, taking it from the user's window.
// The driver restores focus only if the steal shows within 25 ms of the action, so a dialog that opens later keeps
// the focus. A background click must leave the user's window with the focus, even when the app opens a dialog.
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
