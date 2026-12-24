const app = computer.getApp(APP);
const read = () => app.readNodes('window', { emit: false, disableDiffing: true });
const button = (tree, label) => tree.nodes.find(n => n.label === label);
const start = await read();
const short = button(start, 'Item B').ref.split(':')[1];
await app.click(button(start, 'Shuffle'));
await app.wait(300);
if (!button(await read(), 'Item D').ref.endsWith(':' + short)) return { setupError: 'fixture did not swap' };
let code;
try { await app.click(short); } catch (e) { code = e.code; }
const last = async () => (await read()).text.match(/Last: [^”"]*/)?.[0];
const before = await last();
await app.click((await app.find({ label: 'Item B' }))[0]);
const after = await last();
return {
  pass: code === 'unknown-ref' && before === 'Last: none' && after === 'Last: Item B',
  observed: { code, before, after },
};
