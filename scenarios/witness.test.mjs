import { test } from 'node:test';
import assert from 'node:assert/strict';
import { macWitness } from './repro.mjs';

function probe(...outputs) {
  return macWitness({ snapshot: async () => ({}), watch: async () => ({ focusStole: false }) },
    (cmd, args, options, done) => {
      assert.ok(outputs.length);
      const output = outputs.shift();
      setImmediate(() => done(output instanceof Error ? output : null, String(output)));
    });
}

test('invalid frontmost output gets one immediate retry', async () => {
  const front = await probe('', '"pid"=381 "CFBundleIdentifier"="example"').snapshot();
  assert.equal(front.pid, 381);
  assert.equal(front.bundleId, 'example');
});

test('a steal in the last outstanding sample survives a transient error', async () => {
  const result = await probe('pid = 381', new Error('unavailable'), 'pid = 382').watch();
  assert.deepEqual(result.frontPids, [381, 382]);
  assert.equal(result.focusStole, true);
});

test('persistent failure leaves the invalid witness marker', async () => {
  const result = await probe('pid = 381', 'pid = 0', '').watch();
  assert.deepEqual(result.frontPids, [381, -1]);
});
