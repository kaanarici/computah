// The user opened an Electron app on a machine where computah never ran, so desktop accessibility was off
// when it started and it never joined the accessibility bus. Reading it must either return its content or say
// plainly that the app needs a restart, never hand back an empty tree as if the window had no content.
const apps = (await computer.listApps()).filter((x) => x.running !== false);
const hit = apps.find((x) => x.name.toLowerCase() === APP.toLowerCase()) ?? apps.find((x) => /^Fixture (Web|Notes)$/.test(x.name));
if (!hit) return { setupError: `fixture app not listed: ${apps.map((x) => x.name).join(', ')}` };
const a = computer.getApp(hit.id);
const web = (await a.listWindows()).find((w) => w.title === 'Fixture Web');
if (!web) return { setupError: 'no Fixture Web window' };
let text = '';
let error = '';
try {
  text = String(await a.read({ windowId: web.id }));
} catch (e) {
  error = String(e?.message ?? e);
}
const contentRead = text.includes('Clicks: 0');
const saysRestart = /restart/i.test(error);
return { pass: contentRead || saysRestart, observed: { contentRead, saysRestart, error: error.slice(0, 300), readChars: text.length } };
