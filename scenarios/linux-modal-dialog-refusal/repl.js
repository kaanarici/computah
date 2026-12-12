// An app-modal GTK dialog sits over its parent. A background click on the parent's button must be refused, the
// refusal must name the dialog ("Fixture Dialog") so the agent knows what to deal with, and the parent's counter
// must stay at 0.
const a = computer.getApp(APP);
const parent = (await a.listWindows()).find((w) => w.title === 'Fixture Parent');
if (!parent) return { setupError: 'no Fixture Parent window' };
const [inc] = await a.find({ label: 'Increment Parent' }, { windowId: parent.id });
if (!inc) return { setupError: 'no Increment Parent button' };
let click;
try {
  await a.click(inc);
  click = 'reported success';
} catch (e) {
  click = `refused: ${String(e.message ?? e).split('\n')[0]}`;
}
await a.wait(300);
const counter = /Parent clicks: (\d+)/.exec(await a.read({ windowId: parent.id }))?.[1];
return {
  pass: click.startsWith('refused') && click.includes('Fixture Dialog') && counter === '0',
  observed: { click, counter },
};
