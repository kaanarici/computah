const app = computer.getApp(APP);
const read = async () => (await app.readNodes({ disableDiffing: true })).nodes;
const nodes = await read();
const source = nodes.find(n => n.label === 'Drag Me');
const target = nodes.find(n => n.label === 'Open Drop');
if (!source || target?.value !== 'Open drops: 0') return { setupError: 'missing drag source or empty target' };
let result = 'reported success';
try {
  await app.drag(source, target);
} catch (e) {
  result = e.message.split('\n')[0];
}
await app.wait(300);
const value = (await read()).find(n => n.label === 'Open Drop')?.value;
return { pass: result === 'reported success' && value === 'Open drops: 1 (Drag Me)', observed: { result, value } };
