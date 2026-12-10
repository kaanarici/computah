import { spawn } from 'node:child_process';
import { createInterface } from 'node:readline';
import { join } from 'node:path';
import { tmpdir } from 'node:os';
import assert from 'node:assert/strict';

const BINARY = process.env.COMPUTAH_BIN || '.\\target\\release\\computah.exe';
const LOCK = process.env.COMPUTAH_E2E_LOCK || join(tmpdir(), 'computah-ci-win-fg.lock');

function startHelper(tag) {
  const proc = spawn(BINARY, [], {
    stdio: ['pipe', 'pipe', 'pipe'],
    windowsHide: true,
    env: { ...process.env, COMPUTAH_FOREGROUND_LOCK: LOCK, COMPUTAH_FOREGROUND_WAIT_MS: '200' },
  });
  const rl = createInterface({ input: proc.stdout });
  const pending = new Map();
  rl.on('line', (line) => {
    const msg = JSON.parse(line);
    const resolve = pending.get(msg.request_id);
    if (resolve) {
      pending.delete(msg.request_id);
      resolve(msg);
    }
  });
  let seq = 0;
  return {
    proc,
    call(method, params = {}) {
      const request_id = `${tag}-${++seq}`;
      return new Promise((resolve, reject) => {
        const timer = setTimeout(() => reject(new Error(`timeout ${method}`)), 12_000);
        pending.set(request_id, (value) => {
          clearTimeout(timer);
          resolve(value);
        });
        proc.stdin.write(`${JSON.stringify({ request_id, method, params })}\n`);
      });
    },
  };
}

const a = startHelper('A');
const b = startHelper('B');
try {
  const displays = await a.call('displays');
  assert.equal(displays.ok, true, JSON.stringify(displays));
  assert.ok(displays.result.length >= 1, 'expected >=1 Windows display');

  const apps = await a.call('apps');
  assert.equal(apps.ok, true, JSON.stringify(apps));
  const notepad = apps.result.find((x) => String(x.name).toLowerCase().includes('notepad'));
  assert.ok(notepad, 'expected Notepad in apps()');

  const la = await a.call('start', { session_id: 'win-a', target_app: notepad.app_id });
  const lb = await b.call('start', { session_id: 'win-b', target_app: notepad.app_id });
  assert.equal(la.ok, true, JSON.stringify(la));
  assert.equal(lb.ok, true, JSON.stringify(lb));

  let obs = await a.call('observe', { lease_id: la.result.lease_id, include_screenshot: true });
  if (!obs.ok) {
    // Cold Windows CI runners can stall on the first UIA COM tree init; allow one warmup retry.
    obs = await a.call('observe', { lease_id: la.result.lease_id, include_screenshot: true });
  }
  assert.equal(obs.ok, true, JSON.stringify(obs));
  assert.ok(obs.result.elements.length > 0, 'expected UIA elements in Notepad');

  const fga = await a.call('foreground', { lease_id: la.result.lease_id, reason: 'win-a', duration_ms: 5000 });
  assert.equal(fga.ok, true, JSON.stringify(fga));

  const fgb1 = await b.call('foreground', { lease_id: lb.result.lease_id, reason: 'win-b', duration_ms: 5000 });
  assert.equal(fgb1.ok, false);
  assert.equal(fgb1.error.code, 'foreground_busy');

  a.proc.kill();
  await new Promise((r) => a.proc.once('exit', r));

  const fgb2 = await b.call('foreground', { lease_id: lb.result.lease_id, reason: 'win-b-takeover', duration_ms: 2000 });
  assert.equal(fgb2.ok, true, JSON.stringify(fgb2));

  const endFg = await b.call('end_foreground', {
    lease_id: lb.result.lease_id,
    foreground_id: fgb2.result.foreground_id,
  });
  assert.equal(endFg.ok, true, JSON.stringify(endFg));
  await b.call('shutdown');
  console.log(`Windows live E2E PASS (displays=${displays.result.length}, LockFileEx crash takeover OK)`);
} finally {
  a.proc.kill();
  b.proc.kill();
}
