const app = computer.getApp(APP);
const win = (await app.listWindows()).find(item => item.title === 'Fixture Preferences');
if (!win) return { setupError: 'no preferences window' };
const target = { windowId: win.id };
const observed = [];
for (const [label, action, expected, clicks, veto] of [
  ['Alerts', true, '10000', 1],
  ['Alerts', true, '10000', 1],
  ['Alerts', 'click', '00000', 2],
  ['Sync', true, '01000', 3],
  ['Sync', false, '00000', 4],
  ['Managed', true, '00000', 5, true],
  ['Preview', true, '00010', 6],
  ['Preview', 'click', '00000', 7],
  ['Policy', 'click', '00000', 8, true],
]) {
  const [box] = await app.find({ role: 'check_box', label }, target);
  if (!box) return { setupError: `missing ${label} checkbox` };
  let result = 'ok';
  try {
    if (action === 'click') await app.click(box);
    else await app.check(box, action);
  } catch (error) { result = String(error.message).split('\n')[0]; }
  const tree = await app.read(target);
  const status = /Settings: (\d+ clicks \d+ focus \d+)/.exec(tree)?.[1];
  const states = [...tree.matchAll(/check_box .*?\((?:.*?, )?(un)?checked\)/g)].map(match => match[1] ? 0 : 1).join('');
  const ok = veto ? result.includes('suspected_noop') : result === 'ok';
  observed.push({ label, action, result, status, states, ok: ok && status === `${expected} clicks ${clicks} focus 0` && states === expected });
}
return { pass: observed.every(step => step.ok), observed };
