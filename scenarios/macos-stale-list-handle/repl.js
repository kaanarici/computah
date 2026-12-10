// Take a handle to "Item B", reorder the list, then click the old handle. The click must either be
// refused as stale or still hit "Item B"; clicking whichever item now sits in that slot is the bug.
const a = computer.getApp(APP);
const [itemB] = await a.find({ label: 'Item B' });
const [shuffle] = await a.find({ label: 'Shuffle' });
await a.click(shuffle);
await a.wait(200);
let click;
try {
  await a.click(itemB);
  click = 'reported success';
} catch (e) {
  click = `refused: ${String(e.message ?? e).split('\n')[0]}`;
}
const last = (await a.read()).match(/Last: [^”"]*/)?.[0] ?? '';
const hitWrong = /Last: Item [ACDE]/.test(last);
return { pass: !hitWrong && (click.startsWith('refused') || last === 'Last: Item B'), observed: { click, last } };
