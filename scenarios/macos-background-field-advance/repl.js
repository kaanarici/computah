const app = computer.getApp(APP);
const fields = async () => (await app.readNodes()).nodes.filter(node => node.role === 'AXTextField');
const target = (await fields()).find(node => node.label === 'Heading');
if (!target) return { setupError: 'Heading missing' };
let code;
try {
  await app.type(target, 'ABCventure', { mode: 'keys' });
} catch (error) {
  code = error.code;
}
const observed = Object.fromEntries((await fields()).map(node => [node.label, node.value ?? '']));
return { pass: code === 'partial' && observed.Heading === 'ABC' && observed.Subtitle === '', observed: { code, ...observed } };
