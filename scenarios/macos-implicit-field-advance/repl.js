const app = computer.getApp(APP);
const fields = async () => (await app.readNodes()).nodes.filter(n => n.role === 'AXTextField');
const first = (await fields()).find(n => n.label === 'Heading');
if (!first) return { setupError: 'Heading missing' };
await app.click(first);
let code;
try { await app.type('Oakridge'); } catch (e) { code = e.code; }
const observed = Object.fromEntries((await fields()).map(n => [n.label, n.value ?? '']));
return { pass: code === 'partial' && observed.Heading === 'Oak' && observed.Subtitle === '', observed: { code, ...observed } };
