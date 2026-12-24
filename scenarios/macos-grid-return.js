const app = computer.getApp('org.libreoffice.script');
const books = (await app.listWindows()).filter(win => /^GridWitness\.fods\b/.test(win.title));
if (books.length !== 1) throw Error('Open one disposable GridWitness.fods with only A1 = First');
const options = { windowId: books[0].id };
const cells = async () => Object.fromEntries((await app.readNodes(options)).nodes
  .filter(n => n.role === 'AXTextField' && /^[A-Z]+\d+$/.test(n.label)).map(n => [n.label, n]));
const before = await cells();
const expected = { A1: 'First' };
if (before.A1?.value !== 'First' || Object.values(before).some(c => c.label !== 'A1' && c.value)) {
  throw Error('Unexpected initial grid');
}
for (const row of [2, 3, 4, 5, 6, 7]) {
  const start = 'B' + row;
  if (!before[start] || !before['D' + row]) throw Error('Grid not visible');
  await app.press('Meta+Shift+t', options);
  await app.press('Meta+a', options);
  if (row % 2) {
    await app.type(start, options);
    await app.press('Enter', options);
  } else {
    await app.type(start + '\n', options);
  }
  const values = ['Pine' + row, 'Sea', 'Elm'];
  const text = values.join('\t') + '\n';
  if (row <= 3) {
    const active = (await cells())[start];
    if (!active.flags.includes('focused')) throw Error('Expected focus at ' + start);
    await app.type(active, text, { ...options, mode: 'keys' });
  } else {
    await app.type(text, options);
  }
  values.forEach((v, i) => { expected['BCD'[i] + row] = v; });
}
const other = (await cells()).B9;
if (!other || other.flags.includes('focused') || !before.D9) throw Error('Expected a separate visible row');
await app.type(other, 'River\tLake\tForest\n', options);
Object.assign(expected, { B9: 'River', C9: 'Lake', D9: 'Forest' });
const after = await cells();
for (const address of Object.keys(before)) {
  if (!after[address] || (after[address].value ?? '') !== (expected[address] ?? '')) {
    throw Error(address + ' expected ' + (expected[address] ?? '') + ', got ' + after[address]?.value);
  }
}
await app.press('Meta+s', options);
return 'Saved seven rows by address and cell reference, with visible bystanders unchanged.';
