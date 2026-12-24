// The user is in an accessory app (no Dock icon). Closing the fixture's window opens a save prompt and activates the
// fixture 0.2 s later, after the press itself has returned. The user's app must be in front again at the end.
const app = computer.getApp('ComputahFixture');
let closed;
try {
  closed = String(await app.close());
} catch (e) {
  closed = String(e.message ?? e);
}
await app.wait(1000);
const prompt = await app.read('sheet').then((t) => t.includes('Save changes?'), () => false);
return { pass: prompt, observed: { closed: closed.split('\n')[0], prompt } };
