// WebKit gives a new accessibility value to the field that holds the caret, whichever field it was sent to. Filling
// three fields in turn must leave each with its own text, not the text of the next.
const app = computer.getApp('ComputahFixture');
await app.waitFor('Notes', { timeoutMs: 5000 });
const field = async (label) => (await app.find({ label })).find((n) => /textfield|textarea/i.test(n.role));
const want = { Name: 'Ada', Email: 'ada@example.org', Notes: 'one\ntwo' };
for (const [label, value] of Object.entries(want)) await app.type(await field(label), value);
const got = {};
for (const label of Object.keys(want)) got[label] = await app.text(await field(label));
return { pass: JSON.stringify(got) === JSON.stringify(want), observed: got };
