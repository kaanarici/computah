const app = computer.getApp(APP);
const panel = (await app.listWindows()).find(win => win.title === 'Fixture Open');
if (!panel) return { setupError: 'Open panel missing' };
const focus = async windowId => {
  const { nodes } = await app.readNodes({ windowId, disableDiffing: true });
  return nodes.filter(node => node.flags?.includes('focused')).map(node => node.role);
};
await app.foreground();
try {
  const before = await focus(panel.id);
  await app.press('cmd+shift+g', { windowId: panel.id });
  await computer.wait(500);
  const sheet = (await app.listWindows()).find(win => win.focused && win.id !== panel.id);
  if (!sheet) return { pass: false, observed: 'path sheet missing' };
  const after = await focus(sheet.id);
  return { pass: before.length <= 1 && after.length === 1 && /TextField|ComboBox/.test(after[0]), observed: { before, after } };
} finally {
  await app.endForeground();
}
