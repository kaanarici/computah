const form = computer.getApp(APP);
const crop = await form.zoom({ x: -8, y: 140, width: 88, height: 60 });
const clipped = crop.includes('80×60 (crop [0, 140, 80×60]');
await form.click({ x: 210, y: 75 });
const hit = (await form.read()).includes('Big clicks: 1');
let refused = false;
try {
  await form.screenshot({ region: { x: 2000, y: 500, width: 80, height: 60 } });
} catch (error) {
  refused = /invalid_coordinate|does not intersect/.test(error.message);
}
return { pass: clipped && hit && refused, observed: { clipped, hit, refused } };
