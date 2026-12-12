const app = computer.getApp(APP);
const [inspect] = await app.find('Inspect');
if (!inspect) return { setupError: 'Inspect missing' };
const receipt = await app.click(inspect);
await computer.wait(550);
let refusal = '';
try { await app.press('cmd+b'); } catch (error) { refusal = error.message; }
const windows = await app.listWindows();
const details = windows.find(win => win.title === 'Draft Details');
if (!details) return { setupError: 'inspector did not open' };
const draft = windows.find(win => win.title === 'Fixture Draft');
if (draft) {
  await app.read({ windowId: draft.id });
  await app.press('cmd+b');
}
const marked = (await app.listWindows()).some(win => win.title === 'Marked Draft');
return { pass: !!draft && refusal.includes(`id=${details.id}`) && marked, observed: { receipt, refusal, windows, marked } };
