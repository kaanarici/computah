// Shared Xvfb, background mode. A screenshot-coordinate click on a control that has an AT-SPI action
// must use that action instead of refusing; a click on a spot with no accessible action may be refused
// but must never report success without effect.
const a = computer.getApp(APP);
const shot = await a.screenshot();
const m = /(\d+)×(\d+)/.exec(String(shot));
if (!m) return { setupError: `no screenshot size in: ${String(shot).slice(0, 120)}` };
const [w, h] = [Number(m[1]), Number(m[2])];
const attempt = async (pt) => {
  try {
    await a.click(pt);
    return 'reported success';
  } catch (e) {
    return `refused: ${String(e.message ?? e).split('\n')[0]}`;
  }
};
const onButton = await attempt({ x: Math.round(w / 2), y: Math.round(h * 0.25) });
const onCanvas = await attempt({ x: Math.round(w / 2), y: Math.round(h * 0.75) });
const text = await a.read();
const big = /Big clicks: 1/.test(text);
const canvasHit = /Canvas clicks: 1/.test(text);
const canvasOk = onCanvas.startsWith('refused') || canvasHit;
return { pass: onButton === 'reported success' && big && canvasOk, observed: { onButton, big, onCanvas, canvasHit } };
