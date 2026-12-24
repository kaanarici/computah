// One document window of an app lies over another. Text set through accessibility needs no clear view of the field, so
// the covered document takes it and the one on top keeps its own text.
const wins = await computer.getApp('ComputahFixture').listWindows();
const doc = (name) => computer.getApp('ComputahFixture', { windowId: wins.find((w) => w.title === `Fixture ${name}`).id });
const [under, over] = [doc('Under'), doc('Over')];
const field = async (w) => (await w.find({ role: 'textarea' }))[0];
let error;
try {
  await under.type(await field(under), 'Changed below');
} catch (e) {
  error = String(e.message ?? e).split('\n')[0];
}
const got = { under: await under.text(await field(under)), over: await over.text(await field(over)), error };
return { pass: !error && got.under === 'Changed below' && got.over === 'Over text', observed: got };
