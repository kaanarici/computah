const app = computer.getApp(APP);
const priority = async () => (await app.find({ role: 'AXPopUpButton' }))[0];
const before = await priority();
if (before?.value !== 'Low') return { setupError: 'missing priority' };
const note = await app.click(before).then(() => '', e => e.message);
const refreshed = await priority();
await app.select(refreshed, 'High');
const after = await priority();
return {
  pass: refreshed.value === 'Low' && after.value === 'High' && /app\.select\(["']@\d+:e\d+/.test(note) && note.includes('Low'),
  observed: { note, before: refreshed.value, after: after.value },
};
