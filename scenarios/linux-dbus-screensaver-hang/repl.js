// The fixture owns the ScreenSaver names. "Lock Screen" makes GetActive stop answering, like a wedged locker. On a
// desktop that is not headless Xvfb that must count as locked: the next click, screenshot and read are refused as a
// locked screen, each within 2 s (the lock probe's budget is 450 ms).
const a = computer.getApp(APP);
const timed = async (fn) => {
  const t0 = Date.now();
  try {
    await fn();
    return { r: 'ok', ms: Date.now() - t0 };
  } catch (e) {
    return { r: `refused: ${String(e.message ?? e).split('\n')[0]}`, ms: Date.now() - t0 };
  }
};
const [count] = await a.find({ label: 'Count: 0' });
const [lock] = await a.find({ label: 'Lock Screen' });
if (!count || !lock) return { setupError: 'fixture buttons not in the tree' };
const lockClick = await timed(() => a.click(lock));
const click = await timed(() => a.click(count));
const screenshot = await timed(() => a.screenshot());
const read = await timed(() => a.read());
const ok = (t) => t.r.startsWith('refused') && /lock/i.test(t.r) && t.ms < 2000;
return { pass: lockClick.r === 'ok' && ok(click) && ok(screenshot) && ok(read), observed: { lockClick, click, screenshot, read } };
