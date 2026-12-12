// Another app is in front. foreground() must give the fixture the foreground, so a focus-only action
// (hover) reaches it instead of being refused as covered.
const a = computer.getApp(APP);
const [item] = await a.find({ label: 'Item A' });
const fg = await a.foreground();
let hover;
try {
  await a.hover(item);
  hover = 'ok';
} catch (e) {
  hover = `refused: ${String(e.message ?? e).split('\n')[0]}`;
}
await a.endForeground();
return { pass: hover === 'ok', observed: { foreground: String(fg).split('\n')[0], hover } };
