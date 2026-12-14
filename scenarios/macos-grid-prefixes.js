const app = computer.getApp('org.libreoffice.script');
const books = (await app.listWindows()).filter(win => /^GridWitness\.fods\b/.test(win.title));
if (books.length !== 1) throw Error('Open one disposable GridWitness.fods with A1 = First and B2:D4 blank');
const options = { windowId: books[0].id };
const read = () => app.readNodes(options);
const cells = tree => tree.nodes.filter(node => node.role === 'AXTextField' && /^[A-Z]+\d+$/.test(node.label));
const rows = [['Atlantic', '12', 'Baker'], ['Atl', '23', 'Bak'], ['München', '34', 'Cedar']];
const before = Object.fromEntries(cells(await read()).map(node => [node.label, node]));
if (before.A1?.value !== 'First') throw Error('Missing bystander A1');
const expected = new Map();
rows.forEach((row, index) => row.forEach((value, column) => {
  const address = 'BCD'[column] + (index + 2);
  if (!before[address] || before[address].value) throw Error(`Expected blank ${address}`);
  expected.set(address, value);
}));
await app.click(before.B2, options);
const active = await read();
if (!active.nodes.some(node => node.role === 'AXComboBox' && node.value === 'B2')) throw Error('B2 is not active');
const start = cells(active).find(node => node.label === 'B2');
await app.type(start, rows.map(row => row.join('\t')).join('\r\n') + '\r\n', { ...options, mode: 'keys' });
const after = Object.fromEntries(cells(await read()).map(node => [node.label, node.value]));
const errors = [];
for (const [address, node] of Object.entries(before)) {
  const value = expected.get(address) ?? node.value;
  if (!(address in after) || after[address] !== value) errors.push(`${address}: expected ${value}, got ${after[address]}`);
}
if (errors.length) throw Error(errors.join('; '));
await app.press('cmd+s', options);
return 'Saved B2:D4, including literal prefixes before Tab and Return; visible bystanders unchanged.';
