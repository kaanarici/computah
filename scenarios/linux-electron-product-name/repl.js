// One unpacked Electron app (stock electron binary + its directory) with two windows. It must be listed
// once, under its package.json product name, with both windows grouped under it.
const apps = (await computer.listApps()).filter((x) => x.running !== false);
const named = apps.filter((x) => x.name === APP);
const windows = named.length === 1 ? (await computer.getApp(named[0].id).listWindows()).map((w) => w.title).sort() : [];
return {
  pass: named.length === 1 && windows.join('|') === 'Fixture Notes|Fixture Web',
  observed: { apps: apps.map((x) => `${x.name} (${x.id})`), windows },
};
