const app = computer.getApp('org.libreoffice.script');
const matches = (await app.listWindows()).filter(win => /^AddressWitness\.fods\b/.test(win.title));
if (matches.length !== 1) throw Error('Open a disposable AddressWitness.fods with A1 current, North.M1200 = NorthM1200');
const options = { windowId: matches[0].id };
const read = () => app.readNodes(options);
const address = tree => tree.nodes.find(node => node.role === 'AXComboBox' && node.value === 'A1');
const initial = await read();
if (!initial.nodes.some(node => node.role === 'AXTable' && node.label === 'Sheet North') || !address(initial)) {
  throw Error('Expected North.A1');
}
await app.type(address(initial), 'M1200', options);
await app.press('Enter', options);
const current = await read();
const cell = current.nodes.find(node => node.role === 'AXTextField' && node.label === 'M1200');
if (cell?.value !== 'NorthM1200') throw Error('Address entry did not navigate to M1200');
const stale = await app.type(address(initial), 'D4', options).catch(error => error.message);
if (!/stale|changed since|no longer/i.test(stale)) throw Error(`Stale address was not refused: ${stale}`);
const fresh = (await read()).nodes.find(node => node.role === 'AXTextField' && node.label === 'M1200');
if (fresh?.value !== 'NorthM1200') throw Error('Stale address changed the selection');
await app.type(fresh, 'Orchid', options);
await app.press('cmd+s', options);
return 'Saved North.M1200; compare the saved file with the original';
