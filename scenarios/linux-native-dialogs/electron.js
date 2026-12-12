const app = computer.getApp('electron');
const windows = await app.listWindows();
const parent = windows.find((window) => window.title === 'Notes');
const dialog = windows.find((window) => window.title === 'Restart now?');
if (!parent || !dialog) throw new Error('Expected both the editor and the native restart prompt');
const options = { windowId: parent.id };
const [button] = await app.find({ label: 'Increment' }, options);
if (!button) throw new Error('Parent button not found');
let refusal = '';
try {
  await app.click(button);
} catch (error) {
  refusal = error.message.split('\n')[0];
}
await app.wait(300);
const after = await app.read(options);
const unchanged = after.includes('push button “Increment”') && !after.includes('Changed');
return { pass: refusal.includes(dialog.title) && refusal.includes(String(dialog.id)) && unchanged, refusal, unchanged };
