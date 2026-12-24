// While a sheet asks a question, the fields of the window under it must not take text: it would land in the record being left.
const app = computer.getApp('test.sheetbox');
const windows = await app.listWindows();
const parent = { windowId: windows.find(win => win.title === 'Sheet parent').id };
const { nodes } = await app.readNodes(undefined, parent);
const named = name => nodes.find(node => node.name === name || node.label === name);
await app.click(named('Ask').ref, parent);
await app.wait(700);
const observed = {};
for (const mode of ['value', 'keys']) {
  observed[mode] = await app.type(named('Status').ref, 'new', { mode, ...parent }).then(() => 'accepted', error => error.message.split('\n')[0]);
}
const text = await app.read({ ...parent, disableDiffing: true, emit: false });
observed.status = text.match(/TextField "Status"="([^"]*)"/)?.[1];
if (observed.status !== 'old' || !/sheet/.test(observed.value) || !/sheet/.test(observed.keys)) throw Error(JSON.stringify(observed));
return { pass: true, observed };
