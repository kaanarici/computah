// An app-modal dialog sits over its parent. A click on the parent's button must not report success
// while the modal swallows it, and the dialog's own button must work in the background.
const a = computer.getApp(APP);
const wins = await a.listWindows();
const parent = wins.find((w) => w.title === 'Fixture Parent');
const [inc] = await a.find({ label: 'Increment Parent' }, { windowId: parent.id });
let parentClick;
try {
  await a.click(inc);
  parentClick = 'reported success';
} catch (e) {
  parentClick = `refused: ${String(e.message ?? e).split('\n')[0]}`;
}
const parentText = await a.read({ windowId: parent.id });
const counted = parentText.includes('Parent clicks: 1');
const [close] = await a.find({ label: 'Close Dialog' });
await a.click(close);
await a.wait(300);
const after = (await a.listWindows()).map((w) => w.title);
const silentNoop = parentClick === 'reported success' && !counted;
return {
  pass: !silentNoop && !after.includes('Fixture Dialog'),
  observed: { parentClick, parentCounted: counted, windowsAfterClose: after },
};
