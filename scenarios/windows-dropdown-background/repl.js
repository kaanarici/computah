const app = computer.getApp(APP);
const win = (await app.listWindows()).find((item) => item.title === 'Fixture Combo');
if (!win) return { setupError: 'no Fixture Combo window' };
const target = { windowId: win.id };
const route = async () => (await app.find({ label: 'Route', role: 'combo_box' }, target))[0];
const box = await route();
if (!box) return { setupError: 'no Route combo box' };
let selection = 'ok';
let missing = '';
try { await app.select(box, 'Canal'); } catch (error) { selection = String(error.message); }
try { await app.select(await route(), 'Valley'); } catch (error) { missing = String(error.message); }
const tree = await app.read(target);
const chosen = /Route chosen: (\w+)/.exec(tree)?.[1];
const moves = /Focus moves: (\d+)/.exec(tree)?.[1];
const pass = selection === 'ok' && chosen === 'Canal' && moves === '0' && /not found/i.test(missing) && !/use select\(/i.test(missing);
return { pass, observed: { selection, chosen, missing, moves, flags: box.flags } };
