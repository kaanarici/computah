const app = computer.getApp(APP);
const notes = async () => (await app.find({ label: 'Notes' }))[0];
await app.foreground();
try {
  const field = await notes();
  if (!field || (await app.text(field)) !== 'old draft') return { setupError: 'expected the original Notes value' };
  await app.selectText(field, 'draft');
  await app.type(field, 'copy', { mode: 'keys' });
  await app.wait(300);
  const after = await app.text(await notes());
  return { pass: after === 'old copy', observed: { after } };
} catch (error) {
  return { pass: false, observed: { error: String(error.message ?? error) } };
} finally {
  await app.endForeground();
}
