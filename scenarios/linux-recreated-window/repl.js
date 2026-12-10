// The app destroys its window and opens an identical one. An old handle may be refused, but a fresh
// read and click must find the app's current window and work.
const a = computer.getApp(APP);
const [oldCount] = await a.find({ label: 'Count: 0' });
const [again] = await a.find({ label: 'Recreate Window' });
if (!oldCount || !again) return { setupError: 'fixture buttons not in the AT-SPI2 tree' };
await a.click(again);
await a.wait(800);
let oldClick;
try {
  await a.click(oldCount);
  oldClick = 'reported success';
} catch (e) {
  oldClick = `refused: ${String(e.message ?? e).split('\n')[0]}`;
}
let freshClick;
let after = '';
try {
  const [count] = await a.find({ label: /Count: \d/ });
  await a.click(count);
  freshClick = 'reported success';
  after = (await a.find({ label: /Count: \d/ }))[0]?.label ?? '';
} catch (e) {
  freshClick = `refused: ${String(e.message ?? e).split('\n')[0]}`;
}
const expected = oldClick === 'reported success' ? 'Count: 2' : 'Count: 1';
return { pass: freshClick === 'reported success' && after === expected, observed: { oldClick, freshClick, after } };
