const app = computer.getApp(APP);
const windows = await app.listWindows();
const source = windows.find((win) => win.title === 'Fixture OLE');
const target = windows.find((win) => win.title.startsWith('Outside target:'));
if (!source || source.focused || !target) return { setupError: windows };
const options = { windowId: source.id };
await app.screenshot(options);
let refusal = '';
try {
  await app.drag({ x: 50, y: 100 }, { x: 310, y: 100 }, options);
} catch (error) {
  refusal = String(error.message ?? error).split('\n')[0];
}
await computer.wait(500);
const counts = (await app.listWindows()).find((win) => win.id === target.id)?.title;
const pass = /foreground\(\)/.test(refusal) && counts === 'Outside target: down 0 start 0 enter 0 drop 0';
return { pass, observed: { refusal, counts } };
