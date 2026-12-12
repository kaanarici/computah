const app = computer.getApp(APP);
const draft = async () => (await app.readNodes()).nodes.find(node => node.label === 'Draft');
const [edit] = await app.find({ label: 'Local Edit' });
const original = await draft();
if (!edit || original?.value !== 'Blue') return { setupError: 'missing editable draft' };
await app.click(edit);
let refused = false;
try {
  await app.type(original, 'Replacement');
} catch (error) {
  refused = /changed since|stale/i.test(error.message);
}
const fresh = await draft();
await app.type(fresh, 'Reviewed');
const after = (await draft()).value;
return { pass: refused && fresh.value === 'Gold' && after === 'Reviewed', observed: { refused, preserved: fresh.value, after } };
