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
  result.foreground = String(await app.foreground());
  try {
    result.press = String(await app.press('F8'));
    await app.wait(300);
    result.key = (await app.find({ label: 'Received F8' })).length === 1;
  } catch (e) { result.key = String(e); }
  try {
    result.screenshot = String(await app.screenshot());
  } catch (e) { result.screenshot = String(e); }
  await app.endForeground();
} catch (e) { result.foregroundError = String(e); }
return result;
