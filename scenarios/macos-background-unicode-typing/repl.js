const app = computer.getApp(APP);
const name = async () => (await app.readNodes({ disableDiffing: true })).nodes.find(node => node.label === 'Name');
const target = await name();
if (!target) return { setupError: 'Name field missing' };
const expected = 'Order ' + '東'.repeat(19) + '📦東京!';
let error;
try {
  await app.type(target, expected, { mode: 'keys' });
} catch (failure) {
  error = failure.message.split('\n')[0];
}
const actual = (await name())?.value;
return { pass: !error && actual === expected, observed: { actual, error } };
