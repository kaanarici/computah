import assert from 'node:assert/strict';
import test from 'node:test';
import { Effect, Layer } from 'effect';
import { createComputah } from '../src/index.ts';
import { Driver } from '../src/features/computer-use/driver.ts';

function fixture(t) {
  const app = { id: 'test.fixture', name: 'Fixture', signer: 'fixture', running: true };
  const state = { pid: 31, windowId: '18446744073709551614', leaseId: 'lease', generation: 1, elementId: 7, elementToken: 'token' };
  let reads = 0;
  const actions = [];
  const driver = Layer.succeed(Driver, {
    kind: 'memory',
    apps: () => Effect.succeed([app]),
    read: () => Effect.sync(() => {
      const snapshotId = String(++reads);
      const pin = { ...state, snapshotId };
      const button = { id: String(state.elementId), role: 'button', depth: 1, label: 'Save', verbs: ['click'], pin };
      const sibling = { ...button, id: '99', pin: { ...pin, elementId: 99, elementToken: 'other' } };
      return { ...state, snapshotId, title: 'Form', nodes: reads % 2 ? [button, sibling] : [sibling, button] };
    }),
    act: (_, step) => Effect.sync(() => {
      actions.push(step);
      return { effect: 'confirmed', evidence: { kind: 'tree_mutated', detail: 'test' } };
    }),
  });
  return createComputah({ driver, allowHostApp: true }).then(cu => {
    t.after(() => cu.close());
    return { cu, state, actions };
  });
}

const keep = 'const app = computer.getApp("Fixture"); await app.keep("form", {save: (await app.find("Save"))[0]});';
const click = 'await computer.saved("form").click("save")';
async function ok(cu, code) {
  const result = await cu.eval(code);
  assert.ok(result.ok, result.text);
  return result.text;
}

test('saved handles survive VM disposal and history eviction, pin the right duplicate and expire on stop', async t => {
  const { cu, actions } = await fixture(t);
  await ok(cu, keep);
  await ok(cu, 'for(let i=0; i<66; i++) await computer.readNodes("Fixture")');
  await ok(cu, click);
  assert.equal(actions.length, 1);
  assert.equal(actions[0].pin.elementId, 7);
  assert.equal(actions[0].pin.snapshotId, '68');
  assert.equal(actions[0].strictIdentity, true);
  await ok(cu, 'await computer.stop("Fixture")');
  assert.match((await cu.eval(click)).text, /stale, re-find/);
  assert.equal(actions.length, 1);
});

for (const change of [{pid: 32}, {windowId: 42}, {elementId: 8}, {elementToken: 'new'}, {leaseId: 'new'}, {generation: 2}]) {
  test('fails closed on change to ' + Object.keys(change)[0], async t => {
    const { cu, state, actions } = await fixture(t);
    await ok(cu, keep);
    Object.assign(state, change);
    for (const code of [click, 'return await computer.saved("form").read("save")']) {
      const result = await cu.eval(code);
      assert.equal(result.ok, false);
      assert.match(result.text, /stale, re-find/);
    }
    assert.deepEqual(actions, []);
  });
}
