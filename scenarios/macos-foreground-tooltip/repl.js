// Coming to the front is itself a change. A wait that ends at the first change is over before the tooltip shows.
const app = computer.getApp('ComputahFixture');
const [hint] = (await app.readNodes('window')).nodes.filter((n) => n.label === 'Hint');
const seen = async () => (await app.readNodes('window')).nodes.some((n) => n.role === 'AXHelpTag');
const observed = { before: await seen() };
await app.foreground();
try {
  await app.hover(hint);
  await app.wait(2500);
  observed.hover = await seen();
  await app.screenshot();
  const { bounds } = (await app.listWindows())[0];
  const at = { x: 180, y: bounds.height - 100 }; // the button's middle, from the fixture
  await app.input([{ op: 'mouseMove', x: 20, y: bounds.height - 20 }, { op: 'wait', ms: 1000 }]);
  observed.moved = await seen();
  await app.input([{ op: 'mouseMove', x: at.x, y: at.y - 4 }, { op: 'mouseMove', ...at, ms: 60 }, { op: 'wait', ms: 3000 }]);
  observed.input = await seen();
} finally {
  await app.endForeground();
}
return { pass: !observed.before && observed.hover && !observed.moved && observed.input, observed };
