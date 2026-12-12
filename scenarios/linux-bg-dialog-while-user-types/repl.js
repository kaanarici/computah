// Linux background trial ir-01 failed user_undisturbed (key_focus, activation) while the user typed in their own
// window: the focus guard took every key press as the user acting, so it stopped guarding the dialog a background
// click made the app open, and the window manager focused it. A background click must leave the user's window active
// with the keyboard focus while the user types there, even when the app opens a dialog.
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
