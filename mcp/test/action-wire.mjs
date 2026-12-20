// Run with npm test. The Rust example emits the pre-serialization actions alongside the observe response.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { Effect } from 'effect';
import { parseHelperTree } from '../src/features/computer-use/helper-wire.ts';
import { ObservationHistory } from '../src/features/computer-use/history.ts';
import { planCall } from '../src/features/computer-use/plan.ts';
import { createCodeModeSandbox } from '../src/runtime/codemode-standalone.ts';

const [expected, view] = JSON.parse(readFileSync(0, 'utf8'));
const app = { id: 'com.example.notes', name: 'Notes', signer: 'test', running: true };
const tree = parseHelperTree(view);
assert.equal(tree.nodes.length, 8);
const checkWire = elements =>
  assert.deepEqual(elements.map(e => [e.verbs, e.secondary_actions ?? []]), expected, 'Rust wire actions');
checkWire(view.elements);
// Erasing real actions on the wire must fail even if every downstream reader agrees.
assert.throws(() => checkWire(view.elements.with(4, { ...view.elements[4], verbs: [] })), /Rust wire actions/);
assert.deepEqual(tree.nodes.map(n => [n.verbs, n.secondaryActions ?? []]), expected, 'TypeScript actions');
assert.deepEqual(parseHelperTree({ elements: [{ element_id: 1, role: 'AXButton' }] }).nodes[0].verbs, []);

const reads = new ObservationHistory(s => s);
const read = reads.record(app, tree);
// Both panels remain visible, including the one without bounds.
assert.match(read.text, /\[@1:e5\] panel/);
assert.match(read.text, /\[@1:e6\] panel/);
const ctx = { reads, resolveApp: () => Effect.succeed(app) };
const hover = ref => planCall(ctx, { action: 'hover', ref });
assert.equal((await Effect.runPromise(hover('@1:e5'))).steps[0].node.id, '5');
const refused = await Effect.runPromise(Effect.flip(hover('@1:e3')));
assert.match(refused.params.message, /cannot hover/, 'bounds cannot grant actions to a protected field');

const sandbox = await createCodeModeSandbox({
  tools: [],
  globals: [{ name: '__computerStructured', execute: async () => read }],
});
try {
  const result = await sandbox.execute(`
    const app = computer.getApp("Notes");
    const { nodes } = await app.readNodes();
    return {
      actions: nodes.map(n => [n.verbs, n.secondaryActions ?? []]),
      clicks: (await app.find({ verb: 'click' })).map(n => n.ref).sort(),
      menus: (await app.find({ verb: 'secondary_action' })).map(n => n.ref),
    };
  `);
  assert.ok(result.ok, JSON.stringify(result.error));
  assert.deepEqual(result.value, {
    actions: expected,
    clicks: ['@1:e1', '@1:e2', '@1:e5', '@1:e7'],
    menus: ['@1:e7'],
  });
} finally {
  await sandbox.close();
}
