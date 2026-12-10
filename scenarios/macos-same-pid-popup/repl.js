// A borderless same-PID popup panel floats over the main window. Reading the app must surface the
// popup and a background click on its button must land in the popup, not the window under it.
const a = computer.getApp(APP);
const wins = await a.listWindows();
const text = await a.read();
const matches = await a.find({ label: 'Pick Popup Item' });
let click = 'not found';
if (matches.length) {
  try {
    await a.click(matches[0]);
    click = 'ok';
  } catch (e) {
    click = `threw: ${String(e.message ?? e).split('\n')[0]}`;
  }
}
const main = wins.find((w) => w.title === 'Fixture Main');
const mainText = main ? await a.read({ windowId: main.id }) : '';
const picked = mainText.includes('Picked: popup');
return {
  pass: picked,
  observed: { windows: wins.map((w) => w.title || '(untitled)'), popupInFirstRead: text.includes('Pick Popup Item'), click, picked },
};
