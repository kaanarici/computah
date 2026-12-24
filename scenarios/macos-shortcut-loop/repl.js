const app = computer.getApp(APP);
const { windowId } = await app.readNodes();
const start = Date.now();
for (let i = 0; i < 8; i++) await app.press("Meta+k", { windowId });
const ms = Date.now() - start;
const title = (await app.listWindows()).find(w => w.id === windowId)?.title;
return { pass: title === "Count 8" && ms < 3680, observed: { title, ms, msPerKey: ms / 8 } };
