// GTK3 parks an unfocused entry's caret at 0 after a programmatic set_text. Background key typing
// into that unfocused entry must append ("hello world"), not prepend (" worldhello").
const a = computer.getApp(APP);
const [target] = await a.find({ label: 'Target' });
if (!target) return { setupError: 'Target entry not in the AT-SPI2 tree' };
await a.type(target, ' world', { mode: 'keys' });
await a.wait(200);
const value = (await a.find({ label: 'Target' }))[0]?.value ?? '';
return { pass: value === 'hello world', observed: { value } };
