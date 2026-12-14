const app = computer.getApp('org.libreoffice.script');
const windows = (await app.listWindows()).filter(win => /^LookupWitness\.fods\b/.test(win.title));
if (windows.length !== 1) throw Error('Open a disposable LookupWitness.fods with North.A1 = First and all other cells empty');
const windowId = windows[0].id;
const cell = address => app.cell(address, { windowId, sheet: 'North' });
const mustReject = async action => {
  try { await action(); } catch { return; }
  throw Error('Accepted an invalid target');
};
if ((await cell('A1')).value !== 'First') throw Error('Wrong fixture');
for (const bad of ['A0', 'A1:B2', 'A1\nB2', 'XFE1', 'A1048577']) await mustReject(() => cell(bad));
await mustReject(() => app.cell('D12', { windowId, sheet: 'South' }));
await mustReject(() => app.type({ name: 'A1', role: 'AXTextArea' }, 'M1200', { windowId }));
for (const [address, value] of [['M1200', 'Quartz'], ['B2', 'Cedar'], ['N1301', 'Garnet'], ['C3', 'Spruce']]) {
  const target = await cell(address);
  if (target.value || target.label !== address) throw Error(`Unexpected target at ${address}`);
  await app.type(target, value, { windowId });
  if ((await cell(address)).value !== value) throw Error(`Wrong value at ${address}`);
}
if ((await cell('A1')).value !== 'First') throw Error('Neighbor changed');
await app.press('cmd+s', { windowId });
return 'Saved North; compare the five populated cells in LookupWitness.fods';
