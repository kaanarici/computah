// A checkbox that shows its press 400 ms late must be pressed once, and a paste that landed must not be reported as failed.
const app = computer.getApp('test.slowbox');
const nodes = async () => (await app.readNodes()).nodes;
const box = (await nodes()).find(node => node.role === 'AXCheckBox' && node.name === 'Slow box');
await app.click(box.ref);
await app.wait(1200);
const checked = /CheckBox "Slow box" \([^)]*\bchecked/.test(await app.read({ disableDiffing: true, emit: false }));
const field = async () => (await nodes()).filter(node => node.role === 'AXTextField')[1];
await app.paste((await field()).ref, 'pasted text');
const pasted = (await field()).value;
if (!checked || pasted !== 'pasted text') throw Error(JSON.stringify({ checked, pasted }));
return { pass: true, checked, pasted };
