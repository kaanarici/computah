// The user sits on the desktop (Finder frontmost, no Finder windows). foreground() then
// endForeground() on the fixture must hand frontmost back to Finder; the runner checks the
// frontmost pid before and after (restoresFront) and that foreground() really took it.
const a = computer.getApp(APP);
await a.foreground();
await a.wait(300);
await a.endForeground();
await a.wait(500);
return { pass: true, observed: { cycled: 'foreground -> endForeground' } };
