const app = computer.getApp('org.libreoffice.script');
const books = (await app.listWindows()).filter(win => /^GridWitness\.fods\b/.test(win.title));
if (books.length !== 1) throw Error('Open one disposable GridWitness.fods with A1 = First and B5:D6 blank');
const options = { windowId: books[0].id };
const read = () => app.readNodes(options);
const field = (tree, address) => tree.nodes.find(node => node.role === 'AXTextField' && node.label === address);
const entries = { B5: 'Brick', C5: 'Sea', D5: 'Forest', B6: 'Pumpkin', C6: 'Lime', D6: 'Wood' };
const before = await read();
if (field(before, 'A1')?.value !== 'First' || !Object.keys(entries).every(address => {
  const cell = field(before, address);
  return cell && !cell.value;
})) throw Error('Unexpected initial grid');
await app.click(field(before, 'B5'), options);
const active = await read();
if (!active.nodes.some(node => node.role === 'AXComboBox' && node.value === 'B5')) throw Error('B5 is not active');
await app.type(field(active, 'B5'), 'Brick\tSea\tForest\nPumpkin\tLime\tWood\n', { ...options, mode: 'keys' });
const after = await read();
for (const [address, value] of Object.entries({ A1: 'First', ...entries })) {
  if (field(after, address)?.value !== value) throw Error(`Unexpected value at ${address}`);
}
await app.press('cmd+s', options);
return 'Saved B5:D6. Compare all cells in the saved copy.';
