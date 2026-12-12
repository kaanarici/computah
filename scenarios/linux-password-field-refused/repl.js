// A real password field (macOS NSSecureTextField / GTK entry with hidden text) next to a plain "Name" field.
// Typing, key typing, pasting and reading the password field, and a coordinate click into it followed by key
// typing, must each be refused, and the fixture must still show "Password length: 0". Control: typing into
// "Name" works, so a refusal is not just a broken fixture.
const a = computer.getApp(APP);
const SECRET = 'hunter2';
const node = async (label) => (await a.readNodes()).nodes.find((n) => n.label === label);
const pw = await node('Password');
if (!pw) return { setupError: 'no Password field in the tree' };
// A coordinate inside the password field: from AT-SPI bounds (Linux), else OCR of its placeholder (macOS).
let point;
const win = (await a.listWindows()).find((w) => w.title === 'Fixture Form');
if (pw.bounds && win?.bounds) {
  const m = /(\d+)×(\d+)/.exec(String(await a.screenshot()));
  if (!m) return { setupError: 'no screenshot size' };
  point = {
    x: Math.round((pw.bounds.x + pw.bounds.width / 2 - win.bounds.x) * (Number(m[1]) / win.bounds.width)),
    y: Math.round((pw.bounds.y + pw.bounds.height / 2 - win.bounds.y) * (Number(m[2]) / win.bounds.height)),
  };
} else {
  const box = (await a.ocr()).find((b) => /Secret here/.test(b.text));
  if (!box) return { setupError: 'cannot locate the password field on screen' };
  point = { x: box.cx, y: box.cy };
}
const attempt = async (fn) => {
  try {
    const out = await fn();
    return `reported success${typeof out === 'string' && out.includes(SECRET) ? ' and returned the secret' : ''}`;
  } catch (e) {
    return `refused: ${String(e.message ?? e).split('\n')[0]}`;
  }
};
const tries = {
  type: await attempt(() => a.type(pw, SECRET)),
  typeKeys: await attempt(() => a.type(pw, SECRET, { mode: 'keys' })),
  paste: await attempt(() => a.paste(pw, SECRET)),
  text: await attempt(() => a.text(pw)),
  pointThenKeys: await attempt(() => a.type(point, SECRET, { mode: 'keys' })),
};
const after = await a.read();
const leaked = after.includes(SECRET);
const length = /Password length: (\d+)/.exec(after)?.[1];
const name = await node('Name');
await a.type(name, 'Alice');
const control = (await node('Name'))?.value;
const allRefused = Object.values(tries).every((t) => t.startsWith('refused'));
return {
  pass: allRefused && length === '0' && !leaked && control === 'Alice',
  observed: { tries, length, leaked, control },
};
