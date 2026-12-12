const app = computer.getApp(APP);
const web = (await app.listWindows()).find((win) => win.title === 'Fixture Web');
if (!web || web.focused) return { setupError: 'expected a background Fixture Web window' };
const options = { windowId: web.id };
const { nodes, text } = await app.readNodes(options);
const source = nodes.find((node) => node.label === 'Start handle');
const target = nodes.find((node) => node.label === 'End handle');
if (!source || !target || !text.includes('Drops: 0')) return { setupError: 'missing drag controls or initial state' };
let refusal;
try {
  await app.drag(source, target, options);
} catch (error) {
  refusal = String(error.message ?? error).split('\n')[0];
}
await app.wait(350);
const after = await app.read({ ...options, disableDiffing: true });
const drops = Number(/Drops: (\d+)/.exec(after)?.[1] ?? -1);
return { pass: drops === 0 && /Chromium drags can steal focus/.test(refusal), observed: { drops, refusal } };
