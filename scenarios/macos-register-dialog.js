const app = computer.getApp('org.gnucash.Gnucash');
const windows = await app.listWindows();
const dialog = windows.find(win => win.focused && !win.title);
if (!dialog || !windows.some(win => win.title.includes('Sample.gnucash - Test Bank - GnuCash'))) {
  throw Error('In a disposable English 1× Sample.gnucash Test Bank register, toggle R then click another row.');
}
const tree = await app.readNodes();
const words = tree.ocr ?? [];
const observed = words.map(box => box.text).join(' ');
const cancel = words.find(box => box.text === 'Cancel');
if (tree.windowId !== dialog.id || !observed.startsWith('Save the changed transaction?') || !cancel ||
    !observed.includes('The current transaction has been changed. Would you like to record the changes before moving to a new transaction, discard the changes, or return to the changed transaction?') ||
    !observed.endsWith('Discard Changes Cancel Record Changes')) {
  throw Error(`Wrong dialog observation: ${observed}`);
}
await app.click(cancel, { windowId: dialog.id });
await computer.wait(300);
const restored = await app.readNodes();
const pass = restored.title.includes('Test Bank - GnuCash') && !(await app.listWindows()).some(win => win.id === dialog.id);
return { pass, observed };
