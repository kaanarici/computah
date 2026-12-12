// Chromium's AT-SPI2 text for a textarea whose value ends in a newline reads one newline longer than the value. A set or
// type that leaves the field right must report success and read back exactly: "line\n" stays "line\n", typing after it
// or typing a newline at the end is confirmed, and "a\n\n" keeps both newlines. The Message textarea submits on Enter,
// so nothing may submit. Shared Xvfb refuses background typing into Chromium, so this runs in foreground mode.
const a = computer.getApp(APP);
const msg = async () => (await a.find({ label: 'Message' }))[0];
const submits = async () => /Submits: (\d+)/.exec(await a.read())?.[1];
if (!(await msg())) return { setupError: 'no Message textarea in the tree' };
await a.foreground();
const step = async (value, opts) => {
  let r;
  try {
    await a.type(await msg(), value, opts);
    r = 'reported success';
  } catch (e) {
    r = `refused: ${String(e.message ?? e).split('\n')[0]}`;
  }
  await a.wait(300);
  return { value, r, text: await a.text(await msg()) };
};
const steps = [
  [await step('line\n'), 'line\n'],
  [await step('x', { mode: 'keys' }), 'line\nx'],
  [await step('one'), 'one'],
  [await step('\n', { mode: 'keys' }), 'one\n'],
  [await step('a\n\n'), 'a\n\n'],
];
const sent = await submits();
await a.endForeground();
return {
  pass: sent === '0' && steps.every(([s, want]) => s.r === 'reported success' && s.text === want),
  observed: { steps: steps.map(([s]) => s), submits: sent },
};
