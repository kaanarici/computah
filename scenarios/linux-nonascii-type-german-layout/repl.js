// The X keyboard layout is German (setxkbmap de), where y/z swap and ö, ü, ß have their own keys. Key typing of
// non-ASCII text into an empty GTK entry must read back exactly, or be refused; it must never land garbled
// (Cua #8295: "Größe" typed as "Görße"). Characters on no key (€ via AltGr, CJK, emoji) count too.
const a = computer.getApp(APP);
const TEXT = 'Größe zY € ü 你好 😀';
const [name] = await a.find({ label: 'Name' });
if (!name) return { setupError: 'no Name entry' };
let typed;
try {
  await a.type(name, TEXT, { mode: 'keys' });
  typed = 'reported success';
} catch (e) {
  typed = `refused: ${String(e.message ?? e).split('\n')[0]}`;
}
await a.wait(300);
const value = (await a.find({ label: 'Name' }))[0]?.value ?? '';
return {
  pass: value === TEXT || (typed.startsWith('refused') && value === ''),
  observed: { typed, value },
};
