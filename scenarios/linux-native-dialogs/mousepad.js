const app = computer.getApp('mousepad');
const open = async () => {
  const [button] = await app.find({ label: 'Open...' });
  if (!button) throw new Error('Open button not found');
  return app.click(button);
};
let refusal = '';
try {
  await open();
} catch (error) {
  refusal = error.message.split('\n')[0];
}
if (!refusal.includes('foreground()') || (await app.listWindows()).some((window) => window.title === 'Open File')) {
  return { pass: false, refusal };
}
await app.foreground();
try {
  const start = Date.now();
  await open();
  const clickMs = Date.now() - start;
  await app.wait(1000);
  const dialog = (await app.listWindows()).find((window) => window.title === 'Open File');
  if (!dialog) throw new Error('Open File dialog not found');
  const tree = await app.read({ windowId: dialog.id });
  const chooser = tree.includes('file chooser “Open File”');
  await app.press('Escape');
  await app.wait(300);
  const closed = !(await app.listWindows()).some((window) => window.id === dialog.id);
  return { pass: chooser && closed, clickMs, chooser, closed, refusal };
} finally {
  await app.endForeground();
}
