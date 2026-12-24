const app = computer.getApp(APP);
const read = async () => (await app.readNodes({ disableDiffing: true })).nodes;
const nodes = await read();
let result = 'reported success';
try {
  await app.drag(nodes.find(n => n.label === 'Open Drop'), nodes.find(n => n.label === 'Drag Me'));
} catch (e) {
  result = e.message.split('\n')[0];
}
await app.wait(300);
const value = (await read()).find(n => n.label === 'Drag Me')?.value;
return { pass: /Drop unconfirmed/.test(result) && value === 'Drag Me', observed: { result, value } };
