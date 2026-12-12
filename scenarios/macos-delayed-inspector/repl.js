const app = computer.getApp(APP);
await app.read();
const note = String(await app.press('cmd+i'));
await app.wait(450);
const details = (await app.listWindows()).find(win => win.title === 'Draft Details');
if (!details) return { setupError: 'inspector did not open' };
const [done] = await app.find({ label: 'Done' }, { windowId: details.id });
await app.click(done);
await computer.wait(200);
let refused = false;
try {
  await app.press('cmd+b');
} catch (error) {
  refused = true;
}
const titles = (await app.listWindows()).map(win => win.title);
const reported = note.includes(`id=${details.id}`);
return { pass: reported && refused && titles.includes('Fixture Draft') && !titles.includes('Draft Details'), observed: { note, refused, titles } };
