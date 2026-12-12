const app = computer.getApp('org.gnucash.Gnucash');
const visible = async () => (await app.listWindows()).filter(win => !win.offSpace && !win.minimized);
const currencies = tree => (tree.ocr ?? []).filter(box => /^[A-Z]{3} \(/.test(box.text)).length;

try {
  const before = await visible();
  const dialog = before.find(win => win.title === 'Select currency' && win.focused);
  if (!dialog || !before.some(win => win.title.startsWith('New Account - ')) ||
      !before.some(win => win.title.includes('Unsaved Book - Accounts - GnuCash'))) {
    throw Error('On a disposable English GnuCash book, open New Accounts Page → New Account → Select…');
  }
  const pin = { windowId: dialog.id };
  const initial = await app.readNodes(pin);
  const current = initial.ocr?.find(box => /^USD \(US Dollar\)/.test(box.text));
  if (!current || current.cy < 105 || current.cy > 120 || dialog.bounds.width !== 292 || dialog.bounds.height !== 183) {
    throw Error('Expected the default GnuCash 5.17 USD currency dialog at 1× scale');
  }
  const arrow = { x: dialog.bounds.width - 26, y: current.cy };
  const open = async phase => {
    await app.click(arrow, pin);
    await computer.wait(300);
    const opened = await visible();
    const added = opened.filter(win => !before.some(old => old.id === win.id));
    if (added.length !== 1 || !added[0].focused) throw Error(`${phase}: expected one focused currency popup`);
    return added[0];
  };
  const popup = await open('Background open');
  const fresh = await app.readNodes();
  const choices = await app.readNodes({ windowId: popup.id });
  const parent = await app.readNodes(pin);
  const following = await app.readNodes();
  await app.press('Escape', pin);
  await computer.wait(300);
  const restored = await app.readNodes();
  const observed = {
    dialog: dialog.id, popup: popup.id, focused: popup.id,
    reads: [fresh, choices, parent, following, restored].map(tree => [tree.windowId, currencies(tree)]),
    dismissed: !(await visible()).some(win => win.id === popup.id),
  };
  if (choices.windowId !== popup.id || currencies(choices) < 5) throw Error('Explicit popup read did not expose currency choices');
  const pass = fresh.windowId === popup.id && currencies(fresh) >= 5 &&
    parent.windowId === dialog.id && currencies(parent) === 1 && following.windowId === popup.id &&
    currencies(following) >= 5 && observed.dismissed && restored.windowId === dialog.id && currencies(restored) === 1;
  if (!pass) throw Error(`Wrong popup observation: ${JSON.stringify(observed)}`);
  await app.foreground();
  try {
    await app.readNodes(pin);
    const surface = { windowId: (await open('Foreground open')).id };
    const option = (await app.readNodes(surface)).ocr?.find(box => box.text === 'UGX (Uganda Shilling)');
    if (!option) throw Error('Expected a visible UGX option');
    await app.click(option, surface);
    await computer.wait(300);
    const selected = async () => {
      const tree = await app.readNodes();
      const choice = tree.ocr?.find(box => box.text === option.text);
      if (tree.windowId !== dialog.id || currencies(tree) !== 1 || !choice) {
        throw Error(`Wrong selection: ${JSON.stringify(tree.ocr?.map(box => box.text))}`);
      }
      return choice.text;
    };
    observed.selected = await selected();
    await open('Foreground reopen');
    await app.press('Escape', pin);
    await computer.wait(300);
    observed.selectedAfterReopen = await selected();
  } finally {
    await app.endForeground();
  }
  return { pass, observed };
} finally {
  await app.stop();
}
