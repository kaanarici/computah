// Another X11 client holds the keyboard focus and takes it straight back whenever it loses it. foreground() must say
// the app could not take the foreground instead of reporting active control, and a focus-only action stays refused.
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
