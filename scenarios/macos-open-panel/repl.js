const app = computer.getApp(APP);
const windows = await app.listWindows();
const panel = windows.find(win => win.title === 'Fixture Open');
const parent = windows.find(win => win.title === 'Fixture Document');
if (!panel || !parent) return { setupError: 'Open panel or parent missing' };
const options = { windowId: panel.id };
await app.foreground();
try {
  const wrong = { windowId: parent.id };
  await app.read(wrong);
  try {
    await app.press('cmd+shift+g', wrong);
    return { pass: false, observed: 'accepted parent window while panel focused' };
  } catch (error) {
    if (!/belongs to window|covered_target/i.test(error.message)) throw error;
  }
  const [cell] = await app.find({ role: 'AXCell' }, options);
  if (!cell) return { setupError: 'Open panel sidebar missing' };
  await app.click(cell);
  await app.press('cmd+shift+g', options);
  await app.wait(500);
  const sheet = (await app.listWindows()).find(win => win.focused && win.id !== panel.id);
  if (!sheet) return { pass: false, observed: 'no Go to Folder sheet' };
  const entry = { windowId: sheet.id };
  await app.read(entry);
  await app.type('/Applications', { ...entry, mode: 'keys' });
  await app.wait(500);
  await app.press('return', entry);
  await app.wait(500);
  await app.read(options);
  await app.press('return', options);
  await app.wait(500);
  const titles = (await app.listWindows()).map(win => win.title);
  return { pass: titles.includes('Picked: /Applications'), observed: titles };
} finally {
  await app.endForeground();
}
