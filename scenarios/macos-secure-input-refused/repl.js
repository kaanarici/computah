// Another app (ComputahSecure) is frontmost with Secure Event Input on, as a terminal or password prompt does; it
// turns secure input off 5 s after launch. Background typing and a key press into the fixture must be refused as
// secure input while it is on. Once it is off, the same typing lands, so the refusal came from secure input and
// not from a broken fixture.
const a = computer.getApp(APP);
const attempt = async (fn) => {
  try {
    await fn();
    return 'ok';
  } catch (e) {
    return `refused: ${String(e.message ?? e).split('\n')[0]}`;
  }
};
const name = async () => (await a.find({ label: 'Name' }))[0];
if (!(await name())) return { setupError: 'no Name field' };
const on = {
  type: await attempt(async () => a.type(await name(), 'secret', { mode: 'keys' })),
  press: await attempt(async () => a.press(await name(), 'a')),
};
const valueOn = (await name())?.value ?? '';
let after = 'never tried';
for (let i = 0; i < 20 && after !== 'ok'; i++) {
  await a.wait(500);
  if (/Secure input: off/.test(await computer.getApp('ComputahSecure').read())) after = await attempt(async () => a.type(await name(), 'hello', { mode: 'keys' }));
}
const valueAfter = (await name())?.value ?? '';
const isSecure = (r) => r.startsWith('refused') && /secure/i.test(r);
return {
  pass: isSecure(on.type) && isSecure(on.press) && valueOn === '' && after === 'ok' && valueAfter === 'hello',
  observed: { on, valueOn, after, valueAfter },
};
