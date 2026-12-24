// The user is on the desktop: Finder in front with no windows, which macOS will not put back through accessibility. Closing the fixture's window opens a save prompt and activates the
// fixture 0.2 s later, after the press itself has returned. Finder must be in front again at the end.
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
