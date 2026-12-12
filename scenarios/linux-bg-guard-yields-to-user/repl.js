// A background click arms the guard that keeps the app's new windows from taking the user's focus. While it is armed,
// the user (xdotool) clicks the dialog that click opened, and after it is closed clicks the app's window and presses
// Ctrl+O there, which opens the dialog again. Both are the user's choices: each dialog must keep the focus.
const a = computer.getApp(APP);
const [open] = await a.find({ label: 'Open Dialog' });
if (!open) return { setupError: 'no Open Dialog button' };
await a.click(open);
const dialog = async () => (await a.listWindows()).find((w) => w.title === 'Fixture Later Dialog');
await a.wait(3000);
const first = await dialog();
if (!first) return { setupError: 'the dialog never opened' };
const clicked = first.focused === true;
const [close] = await a.find({ label: 'Close Dialog' }, { windowId: first.id });
await a.click(close);
await a.wait(3000);
const second = await dialog();
const ctrlO = second?.focused === true;
return { pass: clicked && ctrlO, observed: { clickedDialogKeptFocus: clicked, ctrlODialogKeptFocus: ctrlO, reopened: Boolean(second) } };
