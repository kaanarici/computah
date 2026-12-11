// An unpacked Electron app's window sits behind another app's window (the user's). Its web content must
// still be readable, and a background click on a web button must land (focus: windows-electron-background-click-focus).
const apps = (await computer.listApps()).filter((x) => x.running !== false);
const hit = apps.find((x) => x.name.toLowerCase() === APP.toLowerCase()) ?? apps.find((x) => /^Fixture (Web|Notes)$/.test(x.name));
if (!hit) return { setupError: `fixture app not listed: ${apps.map((x) => x.name).join(', ')}` };
const a = computer.getApp(hit.id);
const web = (await a.listWindows()).find((w) => w.title === 'Fixture Web');
if (!web) return { setupError: 'no Fixture Web window' };
const before = await a.read({ windowId: web.id });
const [inc] = await a.find({ label: 'Increment' }, { windowId: web.id });
if (inc) {
  await a.click(inc);
  await a.wait(500);
}
const after = inc ? await a.read({ windowId: web.id }) : '';
return {
  pass: before.includes('Clicks: 0') && after.includes('Clicks: 1'),
  observed: { webContentRead: before.includes('Clicks: 0'), buttonFound: Boolean(inc), clickLanded: after.includes('Clicks: 1') },
};
