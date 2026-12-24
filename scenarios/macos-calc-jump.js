// One address box ref must work for every jump, also to the cell the cursor is on, and the next row must start there.
const app = computer.getApp('org.libreoffice.script');
const matches = (await app.listWindows()).filter(win => /^garden.fods\b/.test(win.title));
if (matches.length !== 1) throw Error('Open a disposable garden.fods');
const options = { windowId: matches[0].id };
const find = async test => (await app.readNodes(undefined, options)).nodes.find(test);
const address = node => node.role === 'AXTextArea' && /^[A-Z]+\d+(:[A-Z]+\d+)?$/.test(node.value ?? '');
const box = await find(address);
const observed = [];
for (const target of ['B5', 'B5', 'C2:E2', 'D9']) {
  await app.type(box.ref, target + '\n', options);
  observed.push((await find(address))?.value);
}
await app.type('one\ttwo\n', options);
for (const name of ['D9', 'E9']) observed.push((await find(node => node.role === 'AXTextField' && node.name === name))?.value);
if (observed.join() !== 'B5,B5,C2:E2,D9,one,two') throw Error(JSON.stringify(observed));
return { pass: true, observed };
