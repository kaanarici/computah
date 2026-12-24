const app = computer.getApp(APP);
const read = async () => (await app.readNodes({ disableDiffing: true })).nodes;
const nodes = await read();
let result = 'reported success';
try {
  await app.drag(nodes.find(n => n.label === 'Drag Me'), nodes.find(n => n.label === 'Open Drop'));
} catch (e) {
  result = e.message.split('\n')[0];
}
await app.wait(300);
const value = (await read()).find(n => n.label === 'Open Drop')?.value;
return { pass: /Drop unconfirmed/.test(result) && value === 'Open drops: 0 (preview: Drag Me)', observed: { result, value } };
