// The user works in TextEdit, a normal app with a document window. foreground(), a click, then endForeground() on
// the fixture must give the front back to TextEdit; the runner compares the frontmost app before and after
// (restoresFront) and checks that foreground() really took it.
const a = computer.getApp(APP);
await a.foreground();
const [item] = await a.find({ label: 'Item A' });
await a.click(item);
await a.endForeground();
await a.wait(800);
const clicked = /Last: Item A/.test(await a.read());
return { pass: clicked, observed: { clicked } };
