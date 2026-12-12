// An elevated app holds the foreground and the fixture runs unelevated, so the OS won't hand the foreground to it.
// foreground() must say so instead of reporting active control, and a focus-only action (hover) stays refused.
const a = computer.getApp(APP);
const [item] = await a.find({ label: 'Item A' });
const first = (e) => String(e?.message ?? e).split('\n')[0];
let foreground;
try {
  foreground = `active: ${first(await a.foreground())}`;
} catch (e) {
  foreground = `refused: ${first(e)}`;
}
let hover;
try {
  await a.hover(item);
  hover = 'ok';
} catch (e) {
  hover = `refused: ${first(e)}`;
}
await a.endForeground();
return { pass: foreground.startsWith('refused') && hover.startsWith('refused'), observed: { foreground, hover } };
