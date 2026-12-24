const app = computer.getApp(APP);
const fields = async () => (await app.readNodes()).nodes.filter(n => n.role === 'AXTextField');
const first = (await fields()).find(n => n.label === 'Heading');
if (!first) return { setupError: 'Heading missing' };
await app.click(first);
let code;
try { await app.type('Orchard'); } catch (e) { code = e.code; }
await app.wait(75);
const queued = (await app.listWindows()).some(w => w.title === "Queued input delivered");
const observed = Object.fromEntries((await fields()).map(n => [n.label, n.value ?? '']));
return { pass: queued && code === 'partial' && observed.Heading === 'Orc' && observed.Subtitle === '', observed: { queued, code, ...observed } };
