const app = computer.getApp(APP);
const [document] = await app.listWindows();
const options = { windowId: document.id };
await app.read(options);
await app.press('cmd+b', options);
const title = async () => (await app.listWindows()).find(win => win.id === document.id)?.title;
if (await title() !== 'Mark') return { pass: false, observed: 'ordinary shortcut did not run' };
let refused = false;
try {
  await app.press('cmd+t', options);
} catch (error) {
  if (!/steal keyboard focus/.test(error.message)) throw error;
  refused = true;
}
await app.wait(400);
const after = await title();
return { pass: refused && after === 'Mark', observed: { refused, after } };
