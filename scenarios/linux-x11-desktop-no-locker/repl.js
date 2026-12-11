// A real X11 desktop with no screen locker running is not locked: reading and typing in the background work.
const a = computer.getApp(APP);
const [target] = await a.find({ label: 'Target' });
if (!target) return { setupError: 'Target entry not in the AT-SPI2 tree' };
await a.type(target, 'typed');
const value = (await a.find({ label: 'Target' }))[0]?.value ?? '';
return { pass: value === 'typed', observed: { value } };
