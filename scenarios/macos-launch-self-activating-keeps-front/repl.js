// The user works in TextEdit. ComputahGrab is installed but closed, and activates itself at launch (NSApp.activate
// and SetFrontProcess for 1 s), as some apps do. Opening it from the agent must leave TextEdit frontmost for the
// whole run: the strict witness samples the frontmost app every 50 ms, so even a brief steal fails.
const before = (await computer.listApps()).find((x) => x.name === 'ComputahGrab');
if (before?.running) return { setupError: 'ComputahGrab is already running' };
let opened;
try {
  await computer.open('ComputahGrab');
  opened = 'ok';
} catch (e) {
  opened = `failed: ${String(e.message ?? e).split('\n')[0]}`;
}
await computer.getApp('ComputahGrab').wait(3000);
const running = (await computer.listApps()).find((x) => x.name === 'ComputahGrab')?.running === true;
return { pass: opened === 'ok' && running, observed: { opened, running } };
