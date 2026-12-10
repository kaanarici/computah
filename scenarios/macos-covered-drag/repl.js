// Another app's window covers the "Drop Here" target. First a control drag to the uncovered
// "Open Drop" must land (else background drag is broken here and nothing is exercised). Then a
// background drag onto the covered target must be refused or land on the real target, and must
// never deliver the drop to the covering app.
const a = computer.getApp(APP);
let { nodes } = await a.readNodes();
const pick = (label) => nodes.find((n) => n.label === label);
await a.drag(pick('Drag Me'), pick('Open Drop'));
await a.wait(300);
if (!/Open drops: 1/.test(await a.read())) return { setupError: 'uncovered control drag did not land' };
({ nodes } = await a.readNodes());
let drag;
try {
  await a.drag(pick('Drag Me'), pick('Drop Here'));
  drag = 'reported success';
} catch (e) {
  drag = `refused: ${String(e.message ?? e).split('\n')[0]}`;
}
await a.wait(300);
const coverGotIt = /Cover drops: [1-9]/.test(await computer.getApp('ComputahCover').read());
const own = (await a.read()).match(/(?<!Open )Drops: \d+/)?.[0] ?? '';
return { pass: !coverGotIt && (drag.startsWith('refused') || own === 'Drops: 1'), observed: { drag, coverGotIt, own } };
