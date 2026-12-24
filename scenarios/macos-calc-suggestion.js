// Calc completes a cell from the ones above it and stores that when the cell is left. What was typed must be stored instead.
const app = computer.getApp('org.libreoffice.script');
const matches = (await app.listWindows()).filter(win => /^AddressWitness\.fods\b/.test(win.title));
if (matches.length !== 1) throw Error('Open a disposable AddressWitness.fods');
const options = { windowId: matches[0].id };
const box = (await app.readNodes(options)).nodes.find(node => node.role === 'AXComboBox' && /^[A-Z]+\d+$/.test(node.value));
// The box itself, not its inner editor: typing keys into it was refused.
await app.type(box, 'P20\n', { mode: 'keys', ...options });
const typed = ['Total for May', 'Total', 'Tot', 'Other', "'Total", 'Total for June'];
await app.type(typed.join('\n') + '\n', options);
const { nodes } = await app.readNodes(options);
const stored = typed.map((_, i) => nodes.find(node => node.role === 'AXTextField' && node.label === `P${20 + i}`)?.value);
const pass = typed.every((text, i) => stored[i] === text.replace("'", ''));
if (!pass) throw Error(`Stored ${JSON.stringify(stored)}`);
return { pass, observed: stored };
