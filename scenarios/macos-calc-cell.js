const app = computer.getApp('org.libreoffice.script');
const matches = (await app.listWindows()).filter(win => /^CalcCellWitness\.fods\b/.test(win.title));
if (matches.length !== 1) throw Error('Open one disposable CalcCellWitness.fods with North and South sheets, both B2 = Marigold');
const options = { windowId: matches[0].id };
const read = () => app.readNodes(options);
const cell = (tree, sheet, value) => {
  const target = tree.nodes.find(node => node.role === 'AXTextField' && node.label === 'B2');
  if (!tree.nodes.some(node => node.role === 'AXTable' && node.label === `Sheet ${sheet}`) || target?.value !== value) {
    throw Error(`Expected ${sheet}.B2 = ${value}`);
  }
  return target;
};
const switchTo = async (tree, sheet) => {
  const tab = tree.nodes.find(node => node.role === 'AXRadioButton' && node.label === sheet);
  if (!tab) throw Error(`Missing ${sheet} tab`);
  await app.click(tab, options);
};
for (const reread of [false, true]) {
  const north = await read();
  const old = cell(north, 'North', 'Marigold');
  await switchTo(north, 'South');
  if (reread) cell(await read(), 'South', 'Marigold');
  const receipt = await app.type(old, 'Misplaced', options).catch(error => error.message);
  if (!/stale|table changed/i.test(receipt)) throw Error(`Expected refusal, got ${receipt}`);
  const south = await read();
  cell(south, 'South', 'Marigold');
  await switchTo(south, 'North');
}
const fresh = cell(await read(), 'North', 'Marigold');
await app.type(fresh, 'Orchid', options);
const edited = await read();
cell(edited, 'North', 'Orchid');
await switchTo(edited, 'South');
cell(await read(), 'South', 'Marigold');
return 'Both old references refused; fresh edit affected North.B2 only';
