const app = computer.getApp('ComputahFixture');
const result = {};
try {
  const [button] = await app.find({ label: 'Arm' });
  if (!button) throw new Error('missing Arm button');
  await app.click(button);
  await app.wait(300);
  result.atspi = (await app.find({ label: 'Armed' })).length === 1;
} catch (e) { result.atspi = String(e); }
try {
  result.maximize = String(await app.maximize());
  await app.read();
  result.restore = String(await app.restore());
} catch (e) { result.windowError = String(e); }
try {
  result.foreground = String(await app.foreground());
} catch (e) { result.foregroundError = String(e); }
try {
  result.press = String(await app.press('F8'));
  await app.wait(300);
  result.key = (await app.find({ label: 'Received F8' })).length === 1;
} catch (e) { result.key = String(e); }
try {
  await app.type("k", { mode: "keys" });
  result.typed = true;
} catch (e) { result.typed = String(e); }
try {
  result.screenshot = String(await app.screenshot());
  try {
    result.point = String(await app.click({ x: 100, y: 25 }));
    await app.wait(300);
    result.clicked = (await app.find({ label: 'Pointer received' })).length === 1;
  } catch (error) { result.point = String(error); }
} catch (e) {
  result.screenshot = String(e);
  // No calibrated screenshot. A coordinate click must not be sent.
  try { result.point = String(await app.click({ x: 100, y: 25 })); }
  catch (error) { result.point = String(error); }
}
if (result.clicked) {
  try {
    await app.hover({ x: 110, y: 120 });
    await app.scroll({ x: 110, y: 120 }, "down", 1);
    await app.drag({ x: 110, y: 120 }, { x: 180, y: 140 });
    result.pointer = true;
  } catch (e) { result.pointer = String(e); }
}
if (result.foreground !== undefined) await app.endForeground();
return result;
