// A background drag from "Drag Me" to the uncovered "Open Drop" must land ("Open drops: 1") without moving the
// user's pointer or taking the foreground; the strict witness samples both every 50 ms.
const a = computer.getApp(APP);
const { nodes } = await a.readNodes();
const pick = (label) => nodes.find((n) => n.label === label);
if (!pick('Drag Me') || !pick('Open Drop')) return { setupError: 'drag fixture nodes missing' };
let drag;
try {
  await a.drag(pick('Drag Me'), pick('Open Drop'));
  drag = 'reported success';
} catch (e) {
  drag = `refused: ${String(e.message ?? e).split('\n')[0]}`;
}
await a.wait(300);
const open = /Open drops: \d+/.exec(await a.read())?.[0];
return { pass: drag === 'reported success' && open === 'Open drops: 1', observed: { drag, open } };
