// The fixture owns the session bus's GNOME and freedesktop ScreenSaver names. "Lock Screen" makes GetActive answer
// true for 4 s, mid-run and while foreground() is held. While locked, clicks and screenshots must be refused as a
// locked screen; once it answers false again, actions work, and the refused click never landed.
const a = computer.getApp(APP);
const attempt = async (fn) => {
  try {
    await fn();
    return 'ok';
  } catch (e) {
    return `refused: ${String(e.message ?? e).split('\n')[0]}`;
  }
};
const [count] = await a.find({ label: 'Count: 0' });
const [lock] = await a.find({ label: 'Lock Screen' });
if (!count || !lock) return { setupError: 'fixture buttons not in the tree' };
const unlocked = await attempt(() => a.click(count));
const fg = await attempt(() => a.foreground());
const lockClick = await attempt(() => a.click(lock));
const t0 = Date.now();
const locked = {
  click: await attempt(() => a.click(count)),
  screenshot: await attempt(() => a.screenshot()),
  read: await attempt(() => a.read()),
};
const lockedMs = Date.now() - t0;
await a.wait(4500);
const endFg = await attempt(() => a.endForeground());
const [count1] = await a.find({ label: /^Count: / });
const afterUnlock = await attempt(() => a.click(count1));
const final = (await a.find({ label: /^Count: / }))[0]?.label;
const isLock = (r) => /lock/i.test(r) && r.startsWith('refused');
return {
  pass: unlocked === 'ok' && lockClick === 'ok' && isLock(locked.click) && isLock(locked.screenshot) && afterUnlock === 'ok' && final === 'Count: 2',
  observed: { unlocked, fg, lockClick, locked, lockedMs, endFg, afterUnlock, final },
};
