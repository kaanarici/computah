// A range selected earlier must not catch what is done to another cell: Delete and Tab go where the last click or type went.
const app = computer.getApp('org.libreoffice.script');
const matches = (await app.listWindows()).filter(win => /^garden.fods\b/.test(win.title));
if (matches.length !== 1) throw Error('Open a disposable garden.fods');
const options = { windowId: matches[0].id };
const cell = async address => (await app.readNodes(undefined, options)).nodes.find(node => node.role === 'AXTextField' && node.name === address);
const row = async number => {
  const { nodes } = await app.readNodes(undefined, options);
  return ['B', 'C', 'D', 'E'].map(column => nodes.find(node => node.role === 'AXTextField' && node.name === column + number)?.value ?? '');
};
const before = [await row(12), await row(13)];
if (before.flat().some(value => !value)) throw Error('B12:E13 must hold values');
await app.click((await cell('C12')).ref, options);
await app.press('Shift+Right', options);
await app.click((await cell('B13')).ref, options);
await app.press('Delete', options);
const afterDelete = [await row(12), await row(13)];
await app.type((await cell('B13')).ref, 'one', options);
await app.press('Tab', options);
await app.type('two', options);
await app.press('Tab', options);
await app.type('three\n', options);
const observed = { afterDelete, typed: await row(13) };
const pass = JSON.stringify(observed) === JSON.stringify({
  afterDelete: [before[0], ['', ...before[1].slice(1)]], typed: ['one', 'two', 'three', before[1][3]],
});
if (!pass) throw Error(JSON.stringify(observed));
return { pass, observed };
