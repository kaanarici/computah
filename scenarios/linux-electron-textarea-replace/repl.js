// type(field, value) without { mode: "keys" } sets the field's whole value. On an Electron textarea that already holds
// "old draft", it must leave exactly the new value, not the old text with the new appended. And a set the field
// cannot hold (more than its maxlength of 20) must not report success: the read-back is the oracle, never the
// return value. Shared Xvfb refuses background typing into Chromium, so this runs in foreground mode.
const a = computer.getApp(APP);
const notes = async () => (await a.find({ label: 'Notes' }))[0];
if (!(await notes())) return { setupError: 'no Notes textarea in the tree' };
const before = await a.text(await notes());
if (before !== 'old draft') return { setupError: `Notes starts as ${JSON.stringify(before)}` };
await a.foreground();
const set = async (value) => {
  let r;
  try {
    await a.type(await notes(), value);
    r = 'reported success';
  } catch (e) {
    r = `refused: ${String(e.message ?? e).split('\n')[0]}`;
  }
  await a.wait(300);
  return { value, r, text: await a.text(await notes()) };
};
const replace = await set('new text');
const tooLong = await set('this value is longer than twenty');
await a.endForeground();
return {
  pass:
    replace.r === 'reported success' &&
    replace.text === 'new text' &&
    (tooLong.r !== 'reported success' || tooLong.text === tooLong.value),
  observed: { replace, tooLong },
};
