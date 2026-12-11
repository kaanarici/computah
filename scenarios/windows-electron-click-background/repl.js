// A background click on a web button in an Electron window behind the user's window must land without
// bringing that window to the front, not even for a few milliseconds (the strict witness hooks every
// foreground change). Refusing it with a foreground hint, the page untouched, is also correct.
const apps = (await computer.listApps()).filter((x) => x.running !== false);
const hit = apps.find((x) => x.name.toLowerCase() === APP.toLowerCase());
if (!hit) return { setupError: `fixture app not listed: ${apps.map((x) => x.name).join(', ')}` };
const a = computer.getApp(hit.id);
const web = (await a.listWindows()).find((w) => w.title === 'Fixture Web');
if (!web) return { setupError: 'no Fixture Web window' };
const [inc] = await a.find({ label: 'Increment' }, { windowId: web.id });
if (!inc) return { setupError: 'no Increment button in the web tree' };
let refused = null;
try {
  await a.click(inc);
} catch (e) {
  refused = String(e?.message ?? e);
}
await a.wait(500);
const after = await a.read({ windowId: web.id });
const landed = after.includes('Clicks: 1');
const hinted = refused !== null && /foreground/i.test(refused) && after.includes('Clicks: 0');
return { pass: landed || hinted, observed: { clickLanded: landed, refused } };
