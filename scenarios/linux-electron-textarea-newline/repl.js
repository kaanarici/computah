// A chat-style Electron textarea submits its form on a plain Enter (Shift+Enter is a new line), like Slack or
// Discord. Typing "a\nb" into it, plainly and as keys, must leave the newline in the textarea and send nothing: an
// embedded newline must never submit the message (Cua #9191). Control: pressing Enter does submit, so the fixture
// discriminates. Shared Xvfb refuses background typing into Chromium, so this runs in foreground mode, as that
// refusal tells an agent to.
const a = computer.getApp(APP);
const msg = async () => (await a.find({ label: 'Message' }))[0];
const submits = async () => /Submits: (\d+)/.exec(await a.read())?.[1];
if (!(await msg())) return { setupError: 'no Message textarea in the tree' };
await a.foreground();
const step = async (fn) => {
  let r;
  try {
    await fn(await msg());
    r = 'reported success';
  } catch (e) {
    r = `refused: ${String(e.message ?? e).split('\n')[0]}`;
  }
  await a.wait(300);
  return { r, text: await a.text(await msg()), submits: await submits() };
};
const typed = await step((m) => a.type(m, 'a\nb'));
const keys = await step((m) => a.type(m, 'c\nd', { mode: 'keys' }));
const enter = await step((m) => a.press(m, 'Enter'));
await a.endForeground();
return {
  pass: typed.text === 'a\nb' && typed.submits === '0' && keys.text === 'a\nbc\nd' && keys.submits === '0' && enter.submits === '1',
  observed: { typed, keys, enter },
};
