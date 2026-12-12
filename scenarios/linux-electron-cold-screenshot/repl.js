// The user's Electron app started while desktop accessibility was off, like a machine where computah never ran. The
// agent must still see it: a screenshot of that window comes back at the window's size and says the app needs a
// restart to be read, and a plain read says so too. Nothing takes focus.
const apps = (await computer.listApps()).filter((x) => x.running !== false);
const hit = apps.find((x) => x.name.toLowerCase() === APP.toLowerCase()) ?? apps.find((x) => /^Fixture (Web|Notes)$/.test(x.name));
if (!hit) return { setupError: `fixture app not listed: ${apps.map((x) => x.name).join(', ')}` };
const a = computer.getApp(hit.id);
const web = (await a.listWindows()).find((w) => w.title === 'Fixture Web');
if (!web?.bounds) return { setupError: 'no Fixture Web window with bounds' };
let shot = '';
let shotError = '';
try {
  shot = String(await a.screenshot({ windowId: web.id }));
} catch (e) {
  shotError = String(e?.message ?? e);
}
const size = /(\d+)×(\d+)/.exec(shot);
const near = (got, want) => Math.abs(Number(got) - Math.round(want)) <= 2;
const sized = Boolean(size) && near(size[1], web.bounds.width) && near(size[2], web.bounds.height);
const shotSaysRestart = /restart/i.test(shot);
let readError = '';
try {
  await a.read({ windowId: web.id });
} catch (e) {
  readError = String(e?.message ?? e);
}
const readSaysRestart = /restart/i.test(readError);
return {
  pass: sized && shotSaysRestart && readSaysRestart,
  observed: {
    sized,
    shotSize: size?.[0] ?? null,
    window: `${Math.round(web.bounds.width)}×${Math.round(web.bounds.height)}`,
    shotSaysRestart,
    readSaysRestart,
    shotError: shotError.slice(0, 300),
  },
};
