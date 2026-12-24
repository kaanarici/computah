// Each letter reaches the field 300 ms late, and the third moves the app to the next field. The fourth must wait for
// the third, not take the echo of an earlier letter for it, or it lands in the field after.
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
await app.wait(1500); // let any stray letter still on its way land
const observed = Object.fromEntries((await fields()).map(node => [node.label, node.value ?? '']));
return { pass: code === 'partial' && observed.Heading === 'ABC' && observed.Subtitle === '', observed: { code, ...observed } };
