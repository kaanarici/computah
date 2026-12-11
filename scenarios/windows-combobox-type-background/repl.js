// An editable combo box sits in a window behind the user's. A background type() into it must either
// change its text without ever activating its window or focusing it, or be refused; the fixture's
// "Focus moves" counter is the oracle, and the app must see the new text when success is reported.
const a = computer.getApp(APP);
const wins = await a.listWindows();
const win = wins.find((w) => w.title === 'Fixture Combo');
if (!win) return { setupError: `no Fixture Combo window: ${JSON.stringify(wins.map((w) => w.title))}` };
const [combo] = await a.find({ label: 'Team', role: 'combo_box' }, { windowId: win.id });
if (!combo) return { setupError: 'Team combo box not in the UIA tree' };
let typed;
try {
  await a.type(combo, 'Research');
  typed = 'reported success';
} catch (e) {
  typed = `refused: ${String(e.message ?? e).split('\n')[0]}`;
}
await a.wait(300);
const text = await a.read({ windowId: win.id });
const moves = Number(/Focus moves: (\d+)/.exec(text)?.[1] ?? -1);
const seen = /Team text: ([^”"\n]*)/.exec(text)?.[1] ?? '';
const ok = typed === 'reported success' ? seen === 'Research' : /select\(|foreground\(/.test(typed);
return { pass: moves === 0 && ok, observed: { typed, moves, seen } };
