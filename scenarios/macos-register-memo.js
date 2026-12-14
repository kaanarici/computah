const app = computer.getApp('org.gnucash.Gnucash');
const windows = await app.listWindows();
const register = windows.find(win => win.focused && win.title === 'Sample.gnucash - Test Bank - GnuCash');
if (windows.length !== 1 || register?.bounds.width !== 1150 || register.bounds.height !== 800) {
  throw Error('Open a disposable saved Sample.gnucash, Test Bank, Transaction Journal at 1150×800, English 1×.');
}
const pin = { windowId: register.id };
const marker = 'Focused check';
const read = async () => {
  await computer.wait(300);
  const tree = await app.readNodes(pin);
  const words = tree.ocr ?? [];
  const rows = words.filter(box => box.text === 'Test Bank' && box.cx > 750).sort((left, right) => left.cy - right.cy);
  if (tree.windowId !== pin.windowId || rows.length !== 3 ||
      !['Alpine Paint', 'Blue Water', 'Cedar Mill'].every(name => words.some(box => box.text === name))) {
    throw Error('Expected three two-split withdrawals: Alpine Paint, Blue Water, Cedar Mill, each with Test Bank last.');
  }
  return { rows, words, memo: words.find(box => box.text.includes(marker))?.cy };
};
const initial = await read();
if (initial.memo !== undefined) throw Error('Start with blank memos.');
await app.click({ x: 400, y: initial.rows[0].cy }, pin);
const before = (await read()).rows[2].cy;
await app.click({ x: 400, y: before }, pin);
const selected = await read();
const after = selected.rows[2].cy;
if (Math.abs(before - after - 22) > 3 || !selected.words.some(box => box.text === 'Enter a description of the split')) {
  throw Error('Expected the blank memo editor to move up one split row after selection.');
}
let draft;
try {
  await app.type(marker, { ...pin, mode: 'keys' });
  draft = await read();
} finally {
  await app.press('Escape', pin);
}
const restored = await read();
const pass = Math.abs(draft.memo - draft.rows[2].cy) <= 3 && restored.memo === undefined;
return { pass, observed: { before, after, memo: draft.memo, cancelled: restored.memo === undefined } };
