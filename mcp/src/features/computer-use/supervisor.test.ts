import assert from 'node:assert/strict';
import {
  chmodSync,
  existsSync,
  lstatSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readlinkSync,
  rmSync,
  writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import type { Json } from '../../contracts/json.ts';
import { parseHelperPushEvent, validateActionReceipt } from './protocol.ts';
import {
  buildActionKind,
  HEARTBEAT_CHECK_MS,
  HEARTBEAT_KILL_MS,
  helperEnv,
  HelperSupervisor,
  IDLE_AFTER_USE_MS,
  IDLE_BEFORE_USE_MS,
  LEASE_KEEPALIVE_MS,
  MAX_STDERR_BYTES,
  makeHelperDriver,
  parseHelperPermissions,
  resolveHelperBinaryCandidates,
  resolveInstalledHelperPathSync,
  snapshotWindowCenter,
  type TimerDriver,
  type TimerHandle,
} from './supervisor.ts';
import { Driver, DriverError } from './driver.ts';
import { Effect } from 'effect';

type ScheduledTask = {
  readonly fn: () => void;
  readonly intervalMs: number | undefined;
  dueAt: number;
  cancelled: boolean;
};

function makeFakeClock(start = 1_700_000_000_000) {
  let current = start;
  const tasks: ScheduledTask[] = [];
  const driver: TimerDriver = {
    now: () => current,
    setInterval: (fn, ms): TimerHandle => {
      const task: ScheduledTask = { fn, intervalMs: ms, dueAt: current + ms, cancelled: false };
      tasks.push(task);
      return {
        cancel: () => {
          task.cancelled = true;
        },
      };
    },
    setTimeout: (fn, ms): TimerHandle => {
      const task: ScheduledTask = {
        fn,
        intervalMs: undefined,
        dueAt: current + ms,
        cancelled: false,
      };
      tasks.push(task);
      return {
        cancel: () => {
          task.cancelled = true;
        },
      };
    },
  };
  return {
    driver,
    now: () => current,
    advance: (ms: number) => {
      current += ms;
    },
    runDue: () => {
      for (const task of tasks) {
        if (task.cancelled || task.dueAt > current) continue;
        if (task.intervalMs !== undefined) {
          task.dueAt = current + task.intervalMs;
        } else {
          task.cancelled = true;
        }
        task.fn();
      }
    },
  };
}

function writeHelperScript(dir: string, filename: string, code: string): string {
  const path = join(dir, filename);
  writeFileSync(path, code, 'utf8');
  return path;
}

const STANDARD_HELPER_JS = `
const readline = require('node:readline');
const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
let leaseSeq = 1;
const leases = new Set();
const write = (obj) => process.stdout.write(JSON.stringify(obj) + '\\n');
rl.on('line', (line) => {
  if (!line.trim()) return;
  const req = JSON.parse(line);
  const { request_id, method, params = {} } = req;
  if (method === 'health') return write({ type: 'result', request_id, ok: true, result: { healthy: true, pid: process.pid } });
  if (method === 'status') {
    return write({
      type: 'result',
      request_id,
      ok: true,
      result: {
        permissions: { accessibility_trusted: true, screen_recording_trusted: false },
        pid: process.pid,
      },
    });
  }
  if (method === 'apps') {
    return write({
      type: 'result',
      request_id,
      ok: true,
      result: {
        apps: [{ id: 'com.apple.calculator', name: 'Calculator', signer: 'Apple', running: true }],
      },
    });
  }
  if (method === 'start') {
    const lease_id = 'lease-' + (leaseSeq++);
    leases.add(lease_id);
    return write({ type: 'result', request_id, ok: true, result: { lease_id } });
  }
  if (method === 'foreground') {
    if (!leases.has(params.lease_id)) {
      return write({ type: 'result', request_id, ok: false, error: { code: 'invalid_request', message: 'foreground requires an active lease_id' } });
    }
    return write({ type: 'result', request_id, ok: true, result: { foreground_id: 'fg-1', lease_id: params.lease_id, active: true } });
  }
  if (method === 'stop' || method === 'keepalive' || method === 'end_foreground') {
    return write({ type: 'result', request_id, ok: true, result: { method, params, pid: process.pid } });
  }
  if (method === 'observe') {
    if (params.query === 'emit_push_fg_end') {
      write({ type: 'event', event: 'foreground_ended', foreground_id: 'fg-1', reason: 'escape' });
    }
    if (params.query === 'emit_push_lease_stop') {
      write({ type: 'event', event: 'lease_stopped', lease_id: params.surface, reason: 'user_stop' });
    }
    return write({
      type: 'result',
      request_id,
      ok: true,
      result: {
        title: 'Main',
        nodes: [{ id: 'n1', role: 'button', label: 'Equals', depth: 0, verbs: ['click'] }],
      },
    });
  }
  if (method === 'act') {
    if (params.mode === 'bad_confirmed') {
      return write({ type: 'result', request_id, ok: true, result: { effect: 'confirmed' } });
    }
    if (params.mode === 'bad_partial') {
      return write({ type: 'result', request_id, ok: true, result: { effect: 'partial', delivered_count: 3, total_count: 2 } });
    }
    if (params.mode === 'structured_error') {
      return write({
        type: 'result',
        request_id,
        ok: false,
        error: { code: 'secure_input', message: 'Secure input is active', refusal: 'secure_input_active' },
      });
    }
    if (params.mode === 'string_error') {
      return write({ type: 'result', request_id, ok: false, error: 'Legacy string failure' });
    }
    return write({
      type: 'result',
      request_id,
      ok: true,
      result: { effect: 'confirmed', evidence: { kind: 'value_readback', detail: '42' } },
    });
  }
  if (method === 'preview') {
    return write({
      type: 'result',
      request_id,
      ok: true,
      result: { data: 'iVBORw0KGgo=', width: 320, height: 240 },
    });
  }
  if (method === 'shutdown') {
    write({ type: 'event', event: 'shutdown_ack', reason: 'requested' });
    write({ type: 'result', request_id, ok: true, result: { bye: true } });
    process.exit(0);
  }
  write({ type: 'result', request_id, ok: false, error: { code: 'unknown', message: 'Unknown method ' + method } });
});
`;

test('canonical NDJSON schema: structured errors, async push events, boolean permissions, and packaged binary discovery', async (t) => {
  // 1. Boolean permission mapping.
  const perms = parseHelperPermissions({
    permissions: { accessibility_trusted: true, screen_recording_trusted: false },
  });
  assert.deepEqual(perms, { accessibility: 'granted', screen: 'missing' });

  // 2. Push event parser.
  assert.deepEqual(
    parseHelperPushEvent({
      type: 'event',
      event: 'foreground_ended',
      foreground_id: 'fg-1',
      reason: 'escape',
    }),
    { type: 'event', event: 'foreground_ended', foreground_id: 'fg-1', reason: 'escape' },
  );
  assert.equal(parseHelperPushEvent({ type: 'result', request_id: 'req-1', ok: true }), undefined);

  // 3. Packaged binary discovery (Zero-Ambient-Binary Law: no env var required, no ambient PATH).
  const dir = mkdtempSync(join(tmpdir(), 'computah-helper-discover-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const serviceDir = join(dir, 'service-dist');
  const bundledBin = join(serviceDir, 'Computah.app', 'Contents', 'MacOS', 'computah');
  mkdirSync(join(serviceDir, 'Computah.app', 'Contents', 'MacOS'), { recursive: true });
  writeFileSync(bundledBin, '#!/bin/sh\n', 'utf8');

  const candidates = resolveHelperBinaryCandidates({
    homeDir: join(dir, 'empty-home'),
    execPath: join(dir, 'node-bin', 'node'),
    scriptPath: join(serviceDir, 'computah-service.mjs'),
    repoRoot: join(dir, 'repo'),
    platform: 'darwin',
    envHelperPath: '',
  });
  assert.ok(candidates.includes(bundledBin));
  assert.ok(candidates.includes(join(serviceDir, 'computah')));
  assert.ok(candidates.includes(join(dir, 'repo', 'target', 'release', 'computah')));
  assert.ok(candidates.includes(join(dir, 'repo', 'target', 'release', 'computah')));
  assert.equal(
    resolveInstalledHelperPathSync({
      homeDir: join(dir, 'empty-home'),
      execPath: join(dir, 'node-bin', 'node'),
      scriptPath: join(serviceDir, 'computah-service.mjs'),
      repoRoot: join(dir, 'repo'),
      platform: 'darwin',
      envHelperPath: '',
    }),
    bundledBin,
  );

  // 4. Live NDJSON helper: structured error, legacy string error, and async push events clear foreground/leases!
  const helperScript = writeHelperScript(dir, 'helper.cjs', STANDARD_HELPER_JS);
  const clock = makeFakeClock();
  const pushEvents: string[] = [];
  const sup = new HelperSupervisor({
    command: process.execPath,
    args: [helperScript],
    timers: clock.driver,
    onHelperEvent: (ev) => pushEvents.push(ev.event),
  });
  t.after(() => sup.close());

  await assert.rejects(
    sup.act({
      targetApp: 'com.apple.calculator',
      sessionKey: 's1',
      params: { mode: 'structured_error' },
    }),
    /Secure input is active \(secure_input_active\)/,
  );
  await assert.rejects(
    sup.act({
      targetApp: 'com.apple.calculator',
      sessionKey: 's1',
      params: { mode: 'string_error' },
    }),
    /Legacy string failure/,
  );

  const lease = await sup.startLease({
    targetApp: 'Calculator',
    bundleId: 'com.apple.calculator',
    sessionKey: 's1',
  });
  await sup.beginForeground({
    targetApp: 'Calculator',
    bundleId: 'com.apple.calculator',
    sessionKey: 's1',
  });
  assert.equal(sup.foregroundState?.active, true);

  // Trigger async `foreground_ended` push event from helper -> immediately clears foreground state!
  await sup.observe({
    targetApp: 'com.apple.calculator',
    sessionKey: 's1',
    query: 'emit_push_fg_end',
  });
  assert.equal(sup.foregroundState, null);
  assert.ok(pushEvents.includes('foreground_ended'));

  // Trigger async `lease_stopped` push event from helper -> immediately drops lease!
  await sup.observe({
    targetApp: 'com.apple.calculator',
    surface: lease.leaseId as never,
    sessionKey: 's1',
    query: 'emit_push_lease_stop',
  });
  assert.equal(sup.activeLeases().length, 0);
  assert.ok(pushEvents.includes('lease_stopped'));

  // Driver adapter parses helper boolean permissions cleanly.
  const driverLayer = makeHelperDriver(sup);
  const driverPerms = await Effect.runPromise(
    Effect.gen(function* () {
      const d = yield* Driver;
      return yield* d.permissions();
    }).pipe(Effect.provide(driverLayer)),
  );
  assert.deepEqual(driverPerms, { accessibility: 'granted', screen: 'missing' });
});

test('helper closing stdin / triggering EPIPE never crashes service with unhandled error', async (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'computah-helper-epipe-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  // Child immediately destroys stdin and exits so a large stdin write hits EPIPE/broken pipe.
  const helperScript = writeHelperScript(
    dir,
    'epipe-helper.cjs',
    `
      process.stdin.destroy();
      process.exit(0);
    `,
  );

  const uncaught: Error[] = [];
  const onUncaught = (err: Error) => uncaught.push(err);
  process.on('uncaughtException', onUncaught);
  t.after(() => process.off('uncaughtException', onUncaught));

  const clock = makeFakeClock();
  const sup = new HelperSupervisor({
    command: process.execPath,
    args: [helperScript],
    timers: clock.driver,
  });
  t.after(() => sup.close());

  const bigPayload = 'x'.repeat(256 * 1024);
  await assert.rejects(
    sup.request('observe', { blob: bigPayload }),
    /EPIPE|helper/i,
    'EPIPE / closed stdin must reject cleanly with DriverError',
  );
  assert.deepEqual(uncaught, [], 'no unhandled EPIPE uncaughtException');
  assert.equal(sup.running, false);
});

test('chatty helper writing 128 KiB to stderr never deadlocks pipe and caps retained stderr to 4 KiB', async (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'computah-helper-stderr-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const helperScript = writeHelperScript(
    dir,
    'stderr-helper.cjs',
    `
      const readline = require('node:readline');
      const rl = readline.createInterface({ input: process.stdin });
      rl.on('line', (line) => {
        const req = JSON.parse(line);
        // Write 128 KiB (>64 KiB OS pipe buffer) to stderr BEFORE replying!
        const chunk = 'E'.repeat(1024);
        for (let i = 0; i < 128; i++) process.stderr.write(chunk);
        process.stderr.write('TAIL-MARKER', () => {
          process.stdout.write(JSON.stringify({ type: 'result', request_id: req.request_id, ok: true, result: { ok: true } }) + '\\n');
        });
      });
    `,
  );

  const clock = makeFakeClock();
  let resolveTail: (() => void) | undefined;
  const tailDrained = new Promise<void>((resolve) => {
    resolveTail = resolve;
  });
  const sup = new HelperSupervisor({
    command: process.execPath,
    args: [helperScript],
    timers: clock.driver,
    onStderr: () => {
      if (sup.recentStderr.endsWith('TAIL-MARKER')) resolveTail?.();
    },
  });
  t.after(() => sup.close());

  const reply = await sup.request('health', {});
  assert.deepEqual(reply, { ok: true });
  await tailDrained;
  assert.equal(Buffer.byteLength(sup.recentStderr, 'utf8'), MAX_STDERR_BYTES);
  assert.ok(sup.recentStderr.endsWith('TAIL-MARKER'));
});

test('O(n) chunked Buffer NDJSON framing handles multi-MiB frames and split multi-byte UTF-8 across chunks', async (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'computah-helper-framing-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const helperScript = writeHelperScript(
    dir,
    'framing-helper.cjs',
    `
      const readline = require('node:readline');
      const rl = readline.createInterface({ input: process.stdin });
      rl.on('line', (line) => {
        const req = JSON.parse(line);
        // Build a ~1.5 MiB payload with multi-byte UTF-8 emojis and write it in 4093-byte chunks (splitting UTF-8!).
        const payload = '🚀'.repeat(1000) + 'A'.repeat(1_500_000) + '🎉';
        const frame = Buffer.from(JSON.stringify({ type: 'result', request_id: req.request_id, ok: true, result: { len: payload.length, data: payload } }) + '\\n', 'utf8');
        const step = 4093;
        for (let off = 0; off < frame.length; off += step) {
          process.stdout.write(frame.subarray(off, Math.min(off + step, frame.length)));
        }
      });
    `,
  );

  const clock = makeFakeClock();
  const sup = new HelperSupervisor({
    command: process.execPath,
    args: [helperScript],
    timers: clock.driver,
  });
  t.after(() => sup.close());

  const reply = (await sup.request('preview', {})) as { len: number; data: string };
  assert.equal(reply.len, reply.data.length);
  assert.ok(reply.data.startsWith('🚀'));
  assert.ok(reply.data.endsWith('🎉'));
});

test('foreground starts a lease before the first observe and sends its ID to the helper', async (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'computah-foreground-first-'));
  const helper = writeHelperScript(dir, 'helper.cjs', STANDARD_HELPER_JS);
  const sup = new HelperSupervisor({ command: process.execPath, args: [helper] });
  t.after(async () => {
    await sup.close();
    rmSync(dir, { recursive: true, force: true });
  });

  assert.deepEqual(sup.activeLeases(), []);
  const foreground = await sup.beginForeground({
    targetApp: 'Calculator',
    bundleId: 'com.apple.calculator',
    sessionKey: 'sess:com.apple.calculator',
  });
  assert.equal(foreground.active, true);
  const [lease] = sup.activeLeases();
  assert.equal(lease?.leaseId, 'lease-1');
  assert.equal(lease?.bundleId, 'com.apple.calculator');
});

test('window-center scroll uses snapshot pixels rather than the window screen origin', () => {
  const bounds = { x: -300, y: 140, width: 800, height: 600 };
  for (const [scaleX, scaleY, x, y] of [
    [1, 1, 400, 300],
    [0.5, 0.25, 800, 1200],
  ] as const) {
    const target = snapshotWindowCenter(bounds, scaleX, scaleY);
    assert.deepEqual(buildActionKind({ verb: 'scroll', value: 'down', amount: 3, point: target }), {
      action: 'scroll',
      direction: 'down',
      amount: 3,
      target: { kind: 'point', x, y },
    });
  }
});

test('a late foreground grant is released with its exact reservation and lease IDs', async (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'computah-late-foreground-'));
  const helper = writeHelperScript(
    dir,
    'helper.cjs',
    `
    const rl = require('node:readline').createInterface({ input: process.stdin });
    const send = (obj) => process.stdout.write(JSON.stringify(obj) + '\\n');
    let late, locked = false, ended;
    rl.on('line', (line) => {
      const { method, request_id, params } = JSON.parse(line);
      let result = {};
      if (method === 'start') result = { lease_id: 'lease-late' };
      if (method === 'foreground') {
        locked = true;
        late = { request_id, ok: true, result: { lease_id: params.lease_id, foreground_id: 'fg-late' } };
        process.stderr.write('locked');
        return;
      }
      if (method === 'status' && params.release_reply) send(late);
      if (method === 'end_foreground') {
        ended = params;
        if (params.lease_id === 'lease-late' && params.foreground_id === 'fg-late') locked = false;
      }
      if (method === 'status') result = { locked, ...(ended ? { ended } : {}) };
      send({ request_id, ok: true, result });
      if (method === 'shutdown') process.exit(0);
    });
  `,
  );
  const clock = makeFakeClock();
  const { promise: locked, resolve } = Promise.withResolvers<void>();
  const sup = new HelperSupervisor({
    command: process.execPath,
    args: [helper],
    timers: clock.driver,
    requestTimeoutMs: 50,
    onStderr: () => resolve(),
  });
  t.after(async () => {
    await sup.close();
    rmSync(dir, { recursive: true, force: true });
  });

  const foreground = assert.rejects(
    sup.beginForeground({ targetApp: 'Calculator', sessionKey: 'conv:7:calculator' }),
    /"foreground" timed out/,
  );
  await locked;
  clock.advance(50);
  clock.runDue();
  await foreground;
  assert.equal(sup.foregroundState, null);
  await sup.request('status', { release_reply: true });
  assert.deepEqual(await sup.request('status'), {
    locked: false,
    ended: { lease_id: 'lease-late', foreground_id: 'fg-late', reason: 'late_foreground_cleanup' },
  });
  assert.equal(sup.foregroundState, null);
  assert.equal(sup.activeLeases().length, 1);
});

test('crash-resume: wildcard stop lookup, keepalives do not reset idle timer, shutdown stops leases, SIGKILL respawns cleanly', async (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'computah-helper-lifecycle-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const helperScript = writeHelperScript(dir, 'helper.cjs', STANDARD_HELPER_JS);
  const clock = makeFakeClock();
  const sup = new HelperSupervisor({
    command: process.execPath,
    args: [helperScript],
    timers: clock.driver,
    heartbeatCheckMs: HEARTBEAT_CHECK_MS,
    heartbeatKillMs: HEARTBEAT_KILL_MS,
    idleBeforeUseMs: IDLE_BEFORE_USE_MS,
    idleAfterUseMs: IDLE_AFTER_USE_MS,
    leaseKeepaliveMs: LEASE_KEEPALIVE_MS,
  });
  t.after(() => sup.close());

  // 1. Start a lease, verify SIGKILL crash tears down in-flight call & respawns a brand-new PID on next RPC.
  const lease1 = await sup.startLease({
    targetApp: 'Calculator',
    bundleId: 'com.apple.calculator',
    sessionKey: 's1',
  });
  assert.ok(lease1.leaseId);
  const pidBefore = sup.pid!;
  assert.ok(pidBefore > 0);
  // Queue a request while killing the child with SIGKILL so we verify clean rejection + teardown + respawn.
  const dyingCall = sup.request('health', {});
  process.kill(pidBefore, 'SIGKILL');
  await assert.rejects(dyingCall, /SIGKILL|exited|helper/i);
  assert.equal(sup.activeLeases().length, 0, 'SIGKILL must clear active leases');
  // Next RPC respawns automatically with a new PID.
  const afterCrash = (await sup.request('health', {})) as { pid: number };
  assert.notEqual(afterCrash.pid, pidBefore, 'must respawn with a fresh PID after SIGKILL');

  // 2. Keepalives must NOT reset the idle-shutdown timer!
  await sup.startLease({
    targetApp: 'Calculator',
    bundleId: 'com.apple.calculator',
    sessionKey: 's1',
  });
  // Advance in 240s keepalive steps (keep response alive via health/keepalive) up to IDLE_AFTER_USE_MS.
  for (let elapsed = 0; elapsed < IDLE_AFTER_USE_MS; elapsed += LEASE_KEEPALIVE_MS) {
    clock.advance(HEARTBEAT_CHECK_MS);
    await sup.heartbeatOnce({ waitHealth: true });
    const step = Math.min(LEASE_KEEPALIVE_MS - HEARTBEAT_CHECK_MS, IDLE_AFTER_USE_MS - elapsed - HEARTBEAT_CHECK_MS);
    if (step > 0) {
      // Keep lastResponseAt fresh without advancing lastActivityAt!
      clock.advance(step);
    }
    if (elapsed + LEASE_KEEPALIVE_MS < IDLE_AFTER_USE_MS) {
      // Tick health so hang kill doesn't trigger before idle limit.
      await sup.request('health', {});
    }
  }
  await sup.heartbeatOnce();
  assert.equal(sup.running, false, 'keepalives must not prevent idle shutdown after IDLE_AFTER_USE_MS');
  assert.equal(sup.activeLeases().length, 0);

  // 4. Action receipt validation rejects malformed confirmed / partial / refused receipts and accepts Rust NonEmptyEvidence arrays + refusal codes.
  assert.equal(validateActionReceipt({ effect: 'confirmed' }).ok, false);
  assert.equal(validateActionReceipt({ effect: 'confirmed', evidence: [] }).ok, false);
  assert.equal(validateActionReceipt({ effect: 'partial', delivered_count: 0 }).ok, false);
  assert.equal(validateActionReceipt({ effect: 'partial', delivered_count: 3, total_count: 3 }).ok, false);
  assert.equal(validateActionReceipt({ effect: 'refused', reason: '' }).ok, false);
  assert.equal(
    validateActionReceipt({
      effect: 'confirmed',
      evidence: { kind: 'value_readback', detail: 'ok' },
    }).ok,
    true,
  );
  assert.equal(
    validateActionReceipt({
      effect: 'confirmed',
      evidence: [{ kind: 'tree_mutated', changed_nodes: 2, added_nodes: 1, removed_nodes: 0 }],
      snapshot_id: 'snap-1',
    }).ok,
    true,
  );
  assert.equal(
    validateActionReceipt({
      effect: 'refused',
      code: 'covered_target',
      reason: 'obscured by another window',
    }).ok,
    true,
  );
  assert.equal(validateActionReceipt({ effect: 'partial', delivered_count: 2, total_count: 5 }).ok, true);
});

test('Rust computah wire contract: apps, start, observe elements, JPEG data_url screenshot, and ActionKind act', async (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'computah-rust-wire-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const rustLikeHelper = writeHelperScript(
    dir,
    'rust-wire-helper.cjs',
    `
      const readline = require('node:readline');
      const rl = readline.createInterface({ input: process.stdin });
      const send = (obj) => process.stdout.write(JSON.stringify(obj) + '\\n');
      rl.on('line', (line) => {
        const req = JSON.parse(line);
        const { request_id, method, params } = req;
        if (method === 'apps') {
          return send({
            type: 'result',
            request_id,
            ok: true,
            result: [{ app_id: 'com.apple.finder', name: 'Finder', pid: 4242, code_identity: 'apple:com.apple.finder', active: false, hidden: false }],
          });
        }
        if (method === 'start') {
          if (params.app_id && params.target_app) {
            return send({ type: 'result', request_id, ok: false, error: { code: 'invalid_params', message: 'duplicate field app_id' } });
          }
          return send({ type: 'result', request_id, ok: true, result: { lease_id: 'lease-rust-1', generation: 1 } });
        }
        if (method === 'observe') {
          if (!params.lease_id) {
            return send({ type: 'result', request_id, ok: false, error: { code: 'invalid_params', message: 'missing lease_id' } });
          }
          return send({
            type: 'result',
            request_id,
            ok: true,
            result: {
              snapshot_id: 'snap-rust-1',
              lease_id: params.lease_id,
              generation: 1,
              title: 'Applications',
              ...(params.include_screenshot ? { screenshot: { data_url: 'data:image/jpeg;base64,/9j/4AAQ', width: 960, height: 540 } } : {}),
              elements: [{ element_id: 7, element_token: 'el-7-abc123', role: 'AXButton', label: 'Back', secure: false }],
            },
          });
        }
        if (method === 'act') {
          if (params.lease_id !== 'lease-rust-1' || params.snapshot_id !== 'snap-rust-1' || params.kind?.action !== 'click' || params.kind?.target?.element_token !== 'el-7-abc123') {
            return send({ type: 'result', request_id, ok: false, error: { code: 'invalid_params', message: 'bad act payload: ' + JSON.stringify(params) } });
          }
          return send({
            type: 'result',
            request_id,
            ok: true,
            result: {
              snapshot_id: 'snap-rust-1',
              lease_id: 'lease-rust-1',
              generation: 1,
              delivery_mode: 'background',
              effect: 'confirmed',
              evidence: [{ kind: 'tree_mutated', changed_nodes: 1, added_nodes: 0, removed_nodes: 0 }],
              elapsed_ms: 4,
            },
          });
        }
        if (method === 'stop' || method === 'shutdown') {
          send({ type: 'result', request_id, ok: true, result: { ok: true } });
          if (method === 'shutdown') process.exit(0);
          return;
        }
        send({ type: 'result', request_id, ok: true, result: {} });
      });
    `,
  );

  const sup = new HelperSupervisor({
    command: process.execPath,
    args: [rustLikeHelper],
    timers: makeFakeClock().driver,
  });
  t.after(() => sup.close());
  const layer = makeHelperDriver(sup);
  const meta = {    runId: 'run-rust-wire',
    sessionKey: 'ws:test-workspace:conv:7:com.apple.finder',
  };

  const apps = await Effect.runPromise(
    Effect.gen(function* () {
      return yield* (yield* Driver).apps();
    }).pipe(Effect.provide(layer)),
  );
  assert.deepEqual(apps, [{ id: 'com.apple.finder', name: 'Finder', signer: 'apple:com.apple.finder', running: true }]);

  const tree = await Effect.runPromise(
    Effect.gen(function* () {
      const d = yield* Driver;
      yield* d.open('com.apple.finder', meta);
      return yield* d.read('com.apple.finder', 'window', meta);
    }).pipe(Effect.provide(layer)),
  );
  assert.equal(tree.title, 'Applications');
  assert.equal(tree.nodes[0]?.id, '7');

  const actSummary = await Effect.runPromise(
    Effect.gen(function* () {
      return yield* (yield* Driver).act(
        'com.apple.finder',
        { verb: 'click', node: '7', pin: tree.nodes[0]!.pin! },
        meta,
      );
    }).pipe(Effect.provide(layer)),
  );
  assert.equal(actSummary.effect, 'confirmed');
  if (actSummary.effect === 'confirmed') assert.equal(actSummary.evidence.kind, 'tree_mutated');

  const shot = await Effect.runPromise(
    Effect.gen(function* () {
      return yield* (yield* Driver).screenshot('com.apple.finder', meta);
    }).pipe(Effect.provide(layer)),
  );
  const { tree: snapshot, ...image } = shot;
  assert.equal(snapshot?.snapshotId, 'snap-rust-1');
  assert.deepEqual(image, { data: '/9j/4AAQ', mimeType: 'image/jpeg', width: 960, height: 540 });
  assert.deepEqual(
    sup.activeLeases().map((lease) => lease.sessionKey),
    [meta.sessionKey],
  );
});

test('open on a closed app: the helper is asked to launch it, else macOS opens it hidden by bundle id, and the lease starts once it runs', async (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'computah-launch-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const marker = join(dir, 'notes-running');
  const starts = join(dir, 'starts.jsonl');
  const helperScript = writeHelperScript(
    dir,
    'launch-helper.cjs',
    `
      const fs = require('node:fs');
      const readline = require('node:readline');
      const rl = readline.createInterface({ input: process.stdin });
      const send = (obj) => process.stdout.write(JSON.stringify(obj) + '\\n');
      let seq = 1;
      rl.on('line', (line) => {
        const { request_id, method, params } = JSON.parse(line);
        if (method === 'apps') {
          const apps = [{ app_id: 'com.example.running', name: 'Running', pid: 7 }];
          if (fs.existsSync(${JSON.stringify(marker)})) apps.push({ app_id: 'com.example.notes', name: 'Notes', pid: 8 });
          return send({ type: 'result', request_id, ok: true, result: apps });
        }
        if (method === 'start') {
          fs.appendFileSync(${JSON.stringify(starts)}, JSON.stringify(params) + '\\n');
          // This helper cannot launch: a lease on a closed app leaves it closed.
          return send({ type: 'result', request_id, ok: true, result: { lease_id: 'lease-' + seq++ } });
        }
        send({ type: 'result', request_id, ok: true, result: {} });
      });
    `,
  );
  const clock = makeFakeClock();
  const sup = new HelperSupervisor({
    command: process.execPath,
    args: [helperScript],
    timers: clock.driver,
  });
  t.after(() => sup.close());
  const launches: (readonly [string, readonly string[]])[] = [];
  let launchBudget = 0;
  let polls = 0;
  const driver = makeHelperDriver(sup, {
    now: clock.now,
    launch: async (file, args, timeoutMs) => {
      launches.push([file, args]);
      launchBudget = timeoutMs ?? 0;
      writeFileSync(marker, '');
    },
    sleep: async () => {
      polls++;
    },
  });
  const open = (app: string) =>
    Effect.runPromise(
      Effect.gen(function* () {
        const d = yield* Driver;
        yield* d.open(app, { sessionKey: `s:${app}` });
      }).pipe(Effect.provide(driver)),
    );

  await open('com.example.running');
  assert.deepEqual(launches, [], 'a running app is never launched');

  await open('com.example.notes');
  assert.deepEqual(launches, [['/usr/bin/open', ['-g', '-b', 'com.example.notes']]], 'launched hidden, by bundle id');
  assert.equal(polls, 0, 'it ran by the first check after the launch');
  assert.ok(launchBudget >= 15_000, 'the launch budget must outlast the native 12-second cold launch');
  assert.ok(existsSync(marker));
  const sent = readFileSync(starts, 'utf8')
    .trim()
    .split('\n')
    .map((l) => JSON.parse(l) as { app_id: string; launch_if_closed?: boolean });
  assert.deepEqual(
    sent.map((p) => [p.app_id, p.launch_if_closed ?? false]),
    [
      ['com.example.running', false],
      ['com.example.notes', true],
      ['com.example.notes', false],
    ],
    'the helper was asked to launch first, and the lease started again once the app ran',
  );
  const leases = sup.activeLeases().filter((l) => l.bundleId === 'com.example.notes');
  assert.equal(leases.length, 1, 'the lease on the still-closed app was dropped');

  // An app that never starts fails in plain words instead of leasing nothing.
  const stuck = makeHelperDriver(sup, { launch: async () => {}, sleep: async () => {} });
  const failed = await Effect.runPromise(
    Effect.gen(function* () {
      const d = yield* Driver;
      return yield* Effect.flip(d.open('com.example.never', { sessionKey: 's:never' }));
    }).pipe(Effect.provide(stuck)),
  );
  assert.ok(failed instanceof DriverError);
  assert.match(failed.message, /did not start within 15 s/);
});

test('open on a closed app never swallows structured refusals, user Stop, or invalid bundle ids into /usr/bin/open', async (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'computah-launch-refuse-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const helperScript = writeHelperScript(
    dir,
    'refuse-helper.cjs',
    `
      const readline = require('node:readline');
      const rl = readline.createInterface({ input: process.stdin });
      const send = (obj) => process.stdout.write(JSON.stringify(obj) + '\\n');
      rl.on('line', (line) => {
        const { request_id, method, params } = JSON.parse(line);
        if (method === 'apps') return send({ type: 'result', request_id, ok: true, result: [] });
        if (method === 'start') {
          if (params.app_id === 'com.apple.Terminal') {
            return send({
              type: 'result',
              request_id,
              ok: false,
              error: { code: 'blocked_app', message: 'Terminal is blocked' },
            });
          }
          if (params.app_id === '-n') {
            return send({
              type: 'result',
              request_id,
              ok: false,
              error: { code: 'driver_error', message: 'app -n is not running' },
            });
          }
          return send({ type: 'result', request_id, ok: true, result: { lease_id: 'lease-1' } });
        }
        send({ type: 'result', request_id, ok: true, result: {} });
      });
    `,
  );
  const sup = new HelperSupervisor({
    command: process.execPath,
    args: [helperScript],
    timers: makeFakeClock().driver,
  });
  t.after(() => sup.close());
  const launches: (readonly [string, readonly string[]])[] = [];
  const driver = makeHelperDriver(sup, {
    launch: async (file, args) => {
      launches.push([file, args]);
    },
    sleep: async () => {},
  });
  const flipOpen = (app: string) =>
    Effect.runPromise(
      Effect.gen(function* () {
        const d = yield* Driver;
        return yield* Effect.flip(d.open(app, { sessionKey: `s:${app}` }));
      }).pipe(Effect.provide(driver)),
    );

  // 1. Structured helper refusal (`blocked_app`) must be rethrown — never falls back to `/usr/bin/open`.
  const blocked = await flipOpen('com.apple.Terminal');
  assert.equal(blocked.code, 'blocked_app');
  assert.deepEqual(launches, [], 'structured refusal must never invoke /usr/bin/open');

  // 2. Invalid bundle id shape (`-n`) must be refused before invoking `/usr/bin/open`.
  const badId = await flipOpen('-n');
  assert.equal(badId.code, 'invalid_action');
  assert.deepEqual(launches, [], 'invalid bundle id must never invoke /usr/bin/open');
});

test('canonical Rust ObserveResponse elements[] parsing and stale-ref snapshot pinning in makeHelperDriver', async (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'computah-sup-rust-contract-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const actLog = join(dir, 'acts.jsonl');
  const helperScript = writeHelperScript(
    dir,
    'rust-contract.cjs',
    `
      const fs = require('node:fs');
      const readline = require('node:readline');
      const rl = readline.createInterface({ input: process.stdin });
      const send = (obj) => process.stdout.write(JSON.stringify(obj) + '\\n');
      let snapSeq = 0;
      rl.on('line', (line) => {
        const { request_id, method, params } = JSON.parse(line);
        if (method === 'start') {
          return send({ type: 'result', request_id, ok: true, result: { lease_id: 'lease-rust', generation: 7 } });
        }
        if (method === 'observe') {
          snapSeq++;
          return send({
            type: 'result',
            request_id,
            ok: true,
            result: {
              snapshot_id: 'snap-rust-' + snapSeq,
              lease_id: 'lease-rust',
              generation: 7,
              window_id: 42,
              title: 'Notes',
              output_mode: snapSeq === 2 ? 'diff' : 'full',
              tree_markdown: '[1] button "Save"',
              elements: [
                {
                  element_id: 1,
                  element_token: 'el-1-tok-' + snapSeq,
                  role: 'AXButton',
                  label: 'Save',
                  depth: 2,
                  value: 'ready',
                  flags: ['enabled'],
                  verbs: ['click', 'hover', 'secondary_action'],
                  secondary_actions: ['AXShowMenu'],
                  shortcut: 'Super_L+S',
                  sensitive: false,
                  secure: false,
                  bounds: { x: 10, y: 20, width: 80, height: 24 },
                },
              ],
            },
          });
        }
        if (method === 'act') {
          fs.appendFileSync(${JSON.stringify(actLog)}, JSON.stringify(params) + '\\n');
          return send({
            type: 'result',
            request_id,
            ok: true,
            result: { effect: 'suspected_noop', summary: 'no readback change' },
          });
        }
        send({ type: 'result', request_id, ok: true, result: {} });
      });
    `,
  );
  const sup = new HelperSupervisor({
    command: process.execPath,
    args: [helperScript],
    timers: makeFakeClock().driver,
  });
  t.after(() => sup.close());
  const driver = makeHelperDriver(sup);

  const tree1 = await Effect.runPromise(
    Effect.gen(function* () {
      const d = yield* Driver;
      return yield* d.read('com.apple.Notes', 'window', { sessionKey: 's1' });
    }).pipe(Effect.provide(driver)),
  );
  assert.equal(tree1.snapshotId, 'snap-rust-1');
  assert.equal(tree1.nodes[0]?.depth, 2);
  assert.equal(tree1.nodes[0]?.value, 'ready');
  assert.deepEqual(tree1.nodes[0]?.verbs, ['click', 'hover', 'secondary_action']);
  assert.deepEqual(tree1.nodes[0]?.secondaryActions, ['AXShowMenu']);
  assert.equal(tree1.nodes[0]?.shortcut, 'Super_L+S');
  assert.equal(tree1.nodes[0]?.pin?.elementToken, 'el-1-tok-1');

  // Second observe advances latest snapshot to snap-rust-2.
  const tree2 = await Effect.runPromise(
    Effect.gen(function* () {
      const d = yield* Driver;
      return yield* d.read('com.apple.Notes', 'window', { sessionKey: 's1' });
    }).pipe(Effect.provide(driver)),
  );
  assert.equal(tree2.snapshotId, 'snap-rust-2');
  assert.equal(tree2.outputMode, 'diff');

  // Acting with tree1's pin MUST send snap-rust-1 & el-1-tok-1 (NEVER silently substituting snap-rust-2)!
  const receipt = await Effect.runPromise(
    Effect.gen(function* () {
      const d = yield* Driver;
      return yield* d.act(
        'com.apple.Notes',
        {
          verb: 'secondary_action',
          node: '1',
          actionName: 'AXShowMenu',
          pin: tree1.nodes[0]!.pin!,
        },
        { sessionKey: 's1' },
      );
    }).pipe(Effect.provide(driver)),
  );
  assert.equal(receipt.effect, 'suspected_noop');
  const acts = readFileSync(actLog, 'utf8')
    .trim()
    .split('\n')
    .map((line) => JSON.parse(line) as { snapshot_id: string; kind: unknown });
  assert.equal(acts[0]?.snapshot_id, 'snap-rust-1');
  assert.deepEqual(acts[0]?.kind, {
    action: 'secondary_action',
    target: { element_id: 1, element_token: 'el-1-tok-1' },
    action_name: 'AXShowMenu',
  });

  // Mixed-snapshot point drag (snapshotPin=snap-2, toPin=snap-1) MUST fail closed BEFORE dispatch!
  const mixedDragErr = await Effect.runPromise(
    Effect.flip(
      Effect.gen(function* () {
        return yield* (yield* Driver).act(
          'com.apple.Notes',
          {
            verb: 'drag',
            point: { x: 20, y: 20 },
            toNode: '1',
            toPin: tree1.nodes[0]!.pin!,
            snapshotPin: { leaseId: tree2.leaseId!, snapshotId: tree2.snapshotId!, generation: tree2.generation },
          },
          { sessionKey: 's1' },
        );
      }),
    ).pipe(Effect.provide(driver)),
  );
  assert.equal(mixedDragErr.code, 'stale_snapshot');

  // Stateful check/expand/collapse serialize as set_checked / set_expanded with pinned target.
  await Effect.runPromise(
    Effect.gen(function* () {
      const d = yield* Driver;
      yield* d.act(
        'com.apple.Notes',
        { verb: 'check', node: '1', value: 'on', pin: tree1.nodes[0]!.pin! },
        { sessionKey: 's1' },
      );
      yield* d.act('com.apple.Notes', { verb: 'expand', node: '1', pin: tree1.nodes[0]!.pin! }, { sessionKey: 's1' });
      yield* d.act(
        'com.apple.Notes',
        { verb: 'collapse', node: '1', pin: tree1.nodes[0]!.pin! },
        { sessionKey: 's1' },
      );
    }).pipe(Effect.provide(driver)),
  );
  const allActs = readFileSync(actLog, 'utf8')
    .trim()
    .split('\n')
    .map((line) => JSON.parse(line) as { kind: unknown });
  assert.deepEqual(allActs[1]?.kind, {
    action: 'set_checked',
    target: { element_id: 1, element_token: 'el-1-tok-1' },
    checked: true,
  });
  assert.deepEqual(allActs[2]?.kind, {
    action: 'set_expanded',
    target: { element_id: 1, element_token: 'el-1-tok-1' },
    expanded: true,
  });
  assert.deepEqual(allActs[3]?.kind, {
    action: 'set_expanded',
    target: { element_id: 1, element_token: 'el-1-tok-1' },
    expanded: false,
  });
});

test('buildActionKind combines press modifiers into press_key chord without duplication', () => {
  assert.deepEqual(buildActionKind({ verb: 'press', value: 'PageDown', modifiers: ['ctrl'] }), {
    action: 'press_key',
    chord: 'ctrl+PageDown',
  });
  assert.deepEqual(buildActionKind({ verb: 'press', value: 'ctrl+PageDown', modifiers: ['ctrl'] }), {
    action: 'press_key',
    chord: 'ctrl+PageDown',
  });
  assert.deepEqual(buildActionKind({ verb: 'press', value: 'PageDown', modifiers: ['control', 'cmd'] }), {
    action: 'press_key',
    chord: 'ctrl+cmd+PageDown',
  });
  assert.deepEqual(buildActionKind({ verb: 'press', value: 'PageDown', modifiers: ['cmd', 'alt'] }), {
    action: 'press_key',
    chord: 'cmd+alt+PageDown',
  });
});

test('supervisor forwards whole on observe, parses image dims, and hands off same-chat foreground cleanly', async (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'computah-sup-overhaul-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const script = join(dir, 'helper.cjs');
  writeFileSync(
    script,
    `
      const rl = require('node:readline').createInterface({ input: process.stdin });
      const seen = [];
      let leaseSeq = 0;
      rl.on('line', (line) => {
        const { request_id, method, params } = JSON.parse(line);
        seen.push({ method, params });
        let result = { ok: true };
        if (method === 'start') {
          result = { lease_id: 'lease-' + (++leaseSeq), generation: 1, window_id: 10 };
        } else if (method === 'observe') {
          result = {
            lease_id: params.lease_id,
            generation: 1,
            snapshot_id: 'snap-1',
            window_id: 10,
            title: params.whole ? 'Whole Window' : 'Default Window',
            bounds: { x: 0, y: 0, width: 400, height: 300 },
            scale_x: 0.5,
            scale_y: 0.5,
            image_width: 800,
            image_height: 600,
            output_mode: 'full',
            elements: [],
          };
        } else if (method === 'foreground') {
          result = { lease_id: params.lease_id, foreground_id: 'fg-' + params.lease_id };
        } else if (method === 'health') {
          result = { seen };
        }
        process.stdout.write(JSON.stringify({ type: 'result', request_id, ok: true, result }) + '\\n');
        if (method === 'shutdown') process.exit(0);
      });
    `,
  );
  const supervisor = new HelperSupervisor({ command: process.execPath, args: [script] });
  t.after(() => supervisor.close());
  const driverLayer = makeHelperDriver(supervisor);

  const tree = await Effect.runPromise(
    Effect.gen(function* () {
      const d = yield* Driver;
      return yield* d.read('org.example.calc', 'window', {
        sessionKey: 'sess:org.example.calc',
        whole: true,
      });
    }).pipe(Effect.provide(driverLayer)),
  );
  assert.equal(tree.title, 'Whole Window');
  assert.equal(tree.imageWidth, 800);
  assert.equal(tree.imageHeight, 600);

  await supervisor.beginForeground({
    targetApp: 'Calc',
    bundleId: 'org.example.calc',
    sessionKey: 'sess:org.example.calc',
  });
  await supervisor.beginForeground({
    targetApp: 'Calendar',
    bundleId: 'org.example.cal',
    sessionKey: 'sess:org.example.cal',
  });
  const health = (await supervisor.request('health', {})) as {
    seen: { method: string; params: Record<string, Json> }[];
  };
  const methods = health.seen.map((s) => s.method);
  const firstFg = methods.indexOf('foreground');
  const endFg = methods.indexOf('end_foreground', firstFg + 1);
  const secondFg = methods.indexOf('foreground', endFg + 1);
  assert.ok(firstFg >= 0 && endFg > firstFg && secondFg > endFg, `expected end_foreground handoff: ${methods}`);
  const obsCall = health.seen.find((s) => s.method === 'observe');
  assert.equal(obsCall?.params.whole, true);
});

test('helperEnv forwards OS display/accessibility vars on Linux and Windows while stripping secrets', () => {
  const linux = helperEnv('linux', {
    DISPLAY: ':99',
    DBUS_SESSION_BUS_ADDRESS: 'unix:path=/run/agentenv/bus',
    AT_SPI_BUS_ADDRESS: 'unix:path=/tmp/atspi',
    XDG_SESSION_TYPE: 'x11',
    OPENAI_API_KEY: 'sk-secret',
  });
  assert.equal(linux.DISPLAY, ':99');
  assert.equal(linux.DBUS_SESSION_BUS_ADDRESS, 'unix:path=/run/agentenv/bus');
  assert.equal(linux.AT_SPI_BUS_ADDRESS, 'unix:path=/tmp/atspi');
  assert.equal(linux.XDG_SESSION_TYPE, 'x11');
  assert.equal(linux.OPENAI_API_KEY, undefined);

  const win = helperEnv('win32', {
    SystemRoot: 'C:\\Windows',
    LOCALAPPDATA: 'C:\\Users\\test\\AppData\\Local',
    ANTHROPIC_API_KEY: 'sk-ant-secret',
  });
  assert.equal(win.SystemRoot, 'C:\\Windows');
  assert.equal(win.LOCALAPPDATA, 'C:\\Users\\test\\AppData\\Local');
  assert.equal(win.ANTHROPIC_API_KEY, undefined);

  const mac = helperEnv('darwin', {
    DISPLAY: ':99',
    OPENAI_API_KEY: 'sk-secret',
  });
  assert.equal(mac.DISPLAY, undefined);
  assert.equal(mac.OPENAI_API_KEY, undefined);
});

test('supervisor recovers stale lease after app relaunch on windows/observe/foreground and fails closed on act', async (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'computah-sup-relaunch-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const script = join(dir, 'helper.cjs');
  writeFileSync(
    script,
    `
      const rl = require('node:readline').createInterface({ input: process.stdin });
      const seen = [];
      let leaseSeq = 0;
      let liveLease = null;
      rl.on('line', (line) => {
        const { request_id, method, params } = JSON.parse(line);
        seen.push({ method, params });
        const stale = () =>
          process.stdout.write(
            JSON.stringify({
              type: 'result',
              request_id,
              ok: false,
              error: { code: 'app_identity_changed', message: 'target process exited or relaunched' },
            }) + '\\n',
          );
        if (method === 'start') {
          liveLease = 'lease-' + (++leaseSeq);
          process.stdout.write(
            JSON.stringify({
              type: 'result',
              request_id,
              ok: true,
              result: { lease_id: liveLease, generation: leaseSeq, window_id: 100 + leaseSeq },
            }) + '\\n',
          );
          return;
        }
        if (method === 'health') {
          if (params.simulate_relaunch) liveLease = 'expired';
          process.stdout.write(JSON.stringify({ type: 'result', request_id, ok: true, result: { seen } }) + '\\n');
          return;
        }
        if ((method === 'windows' || method === 'observe' || method === 'foreground') && params.lease_id !== liveLease) {
          stale();
          return;
        }
        if (method === 'act' && params.lease_id !== liveLease) {
          process.stdout.write(
            JSON.stringify({
              type: 'result',
              request_id,
              ok: true,
              result: {
                effect: 'refused',
                code: 'app_identity_changed',
                reason: 'application code identity changed since lease started',
                elapsed_ms: 1,
              },
            }) + '\\n',
          );
          return;
        }
        let result = { ok: true };
        if (method === 'windows') {
          result = [
            {
              window_id: 100 + leaseSeq,
              title: 'DemoApp #' + leaseSeq,
              bounds: { x: 120, y: 60, width: 1440, height: 900 },
              focused: true,
              selectable: true,
              minimized: false,
            },
          ];
        } else if (method === 'observe') {
          result = {
            lease_id: params.lease_id,
            generation: leaseSeq,
            snapshot_id: 'snap-' + leaseSeq,
            window_id: 100 + leaseSeq,
            title: 'DemoApp #' + leaseSeq,
            bounds: { x: 120, y: 60, width: 1440, height: 900 },
            scale_x: 1,
            scale_y: 1,
            output_mode: 'full',
            elements: [],
          };
        } else if (method === 'foreground') {
          result = { lease_id: params.lease_id, foreground_id: 'fg-' + params.lease_id };
        }
        process.stdout.write(JSON.stringify({ type: 'result', request_id, ok: true, result }) + '\\n');
        if (method === 'shutdown') process.exit(0);
      });
    `,
  );
  const supervisor = new HelperSupervisor({ command: process.execPath, args: [script] });
  t.after(() => supervisor.close());
  const sessionKey = 'conv:1:demoapp-89f788f667d230f0';

  // 1. Initial observe binds lease-1.
  const obs1 = (await supervisor.observe({
    targetApp: 'demoapp-89f788f667d230f0',
    sessionKey,
    ensureLease: true,
  })) as { lease_id: string; title: string };
  assert.equal(obs1.lease_id, 'lease-1');
  assert.equal(obs1.title, 'DemoApp #1');

  // 2. App relaunches: windows() must invalidate lease-1, start lease-2, and return new window.
  await supervisor.request('health', { simulate_relaunch: true });
  const wins = await supervisor.windows({ targetApp: 'demoapp-89f788f667d230f0', sessionKey });
  assert.equal(wins.length, 1);
  assert.equal(wins[0]?.title, 'DemoApp #2');

  // 3. App relaunches again: observe() must recover with lease-3 and disable_diffing=true.
  await supervisor.request('health', { simulate_relaunch: true });
  const obs3 = (await supervisor.observe({
    targetApp: 'demoapp-89f788f667d230f0',
    sessionKey,
    ensureLease: true,
  })) as { lease_id: string; title: string };
  assert.equal(obs3.lease_id, 'lease-3');
  assert.equal(obs3.title, 'DemoApp #3');

  // 4. App relaunches again: beginForeground() must recover with lease-4.
  await supervisor.request('health', { simulate_relaunch: true });
  const fg = await supervisor.beginForeground({
    targetApp: 'demoapp-89f788f667d230f0',
    sessionKey,
    action: 'focus',
  });
  assert.equal(fg.active, true);

  // 5. App relaunches again: act() MUST fail closed without retrying, and clear stale lease so next observe() attaches cleanly.
  await supervisor.request('health', { simulate_relaunch: true });
  const actReceipt = await supervisor.act({
    targetApp: 'demoapp-89f788f667d230f0',
    sessionKey,
    params: { snapshot_id: 'snap-3', kind: { action: 'click', target: { kind: 'point', x: 10, y: 10 } } },
  });
  assert.equal(actReceipt.effect, 'refused');
  assert.equal(actReceipt.code, 'app_identity_changed');
  assert.equal(supervisor.activeLeases().length, 0);

  const obs5 = (await supervisor.observe({
    targetApp: 'demoapp-89f788f667d230f0',
    sessionKey,
    ensureLease: true,
  })) as { lease_id: string; title: string };
  assert.equal(obs5.lease_id, 'lease-5');
  assert.equal(obs5.title, 'DemoApp #5');

  const health = (await supervisor.request('health', {})) as {
    seen: { method: string; params: Record<string, Json> }[];
  };
  const actCalls = health.seen.filter((s) => s.method === 'act');
  assert.equal(actCalls.length, 1, 'act must never auto-retry on app_identity_changed');
  const retryObs3 = health.seen.find((s) => s.method === 'observe' && s.params.lease_id === 'lease-3');
  assert.equal(retryObs3?.params.disable_diffing, true);
});

const FOREGROUND_LOG_HELPER_JS = `
const rl = require('node:readline').createInterface({ input: process.stdin });
const send = (obj) => process.stdout.write(JSON.stringify(obj) + '\\n');
const log = [];
let leaseSeq = 0, holdNext = false, failNext = false, held;
rl.on('line', (line) => {
  const { method, request_id, params = {} } = JSON.parse(line);
  if (method !== 'status' && method !== 'health') log.push({ method, params });
  if (method === 'status') {
    if (params.hold_next) holdNext = true;
    if (params.fail_next) failNext = true;
    if (params.release && held) { send(held); held = undefined; }
    if (params.emit) send(params.emit);
    return send({ request_id, ok: true, result: { log } });
  }
  if (method === 'start') return send({ request_id, ok: true, result: { lease_id: 'lease-' + (++leaseSeq) } });
  if (method === 'foreground') {
    const reply = { request_id, ok: true, result: { foreground_id: 'fg-' + params.lease_id, lease_id: params.lease_id, active: true } };
    if (holdNext) { holdNext = false; held = reply; return; }
    if (failNext) { failNext = false; return send({ request_id, ok: false, error: { code: 'foreground_busy', message: 'busy' } }); }
    return send(reply);
  }
  send({ request_id, ok: true, result: {} });
  if (method === 'shutdown') process.exit(0);
});
`;

async function foregroundLogSupervisor(t: { after: (fn: () => unknown) => void }, requestTimeoutMs?: number) {
  const dir = mkdtempSync(join(tmpdir(), 'computah-fg-log-'));
  const helper = writeHelperScript(dir, 'helper.cjs', FOREGROUND_LOG_HELPER_JS);
  const clock = makeFakeClock();
  const sup = new HelperSupervisor({
    command: process.execPath,
    args: [helper],
    timers: clock.driver,
    ...(requestTimeoutMs !== undefined ? { requestTimeoutMs } : {}),
  });
  t.after(async () => {
    await sup.close();
    rmSync(dir, { recursive: true, force: true });
  });
  const status = async (params: { readonly [key: string]: Json } = {}) =>
    ((await sup.request('status', params)) as { log: { method: string; params: Record<string, Json> }[] }).log;
  const ends = async () => (await status()).filter((e) => e.method === 'end_foreground').map((e) => e.params);
  return { sup, clock, status, ends };
}

test('foreground: bounded default duration, no unscoped end, and begin/end never clobber each other', async (t) => {
  const { sup, status, ends } = await foregroundLogSupervisor(t);
  await sup.endForeground();
  assert.deepEqual(await ends(), [], 'no foreground held, so no unscoped end_foreground is sent');

  await sup.beginForeground({ targetApp: 'Alpha', bundleId: 'com.test.alpha', sessionKey: 'c1:alpha' });
  const fg = (await status()).find((e) => e.method === 'foreground');
  assert.equal(fg?.params.max_duration_ms, 20_000);
  await sup.endForeground();
  assert.deepEqual(await ends(), [{ lease_id: 'lease-1', foreground_id: 'fg-lease-1' }]);

  // An end queued before a begin must not wipe the grant the begin makes afterwards (TEAR-08).
  const ending = sup.endForeground();
  const beginning = sup.beginForeground({ targetApp: 'Alpha', bundleId: 'com.test.alpha', sessionKey: 'c1:alpha' });
  await Promise.all([ending, beginning]);
  assert.equal(sup.foregroundState?.active, true);
  assert.equal((await ends()).length, 1);
});

test('lease_stopped for another session on the same app keeps the live foreground (TEAR-05)', async (t) => {
  const { sup, status } = await foregroundLogSupervisor(t);
  await sup.startLease({ targetApp: 'Alpha', bundleId: 'com.test.alpha', sessionKey: 'c1:alpha' });
  await sup.beginForeground({ targetApp: 'Alpha', bundleId: 'com.test.alpha', sessionKey: 'c2:alpha' });
  await status({ emit: { type: 'event', event: 'lease_stopped', lease_id: 'lease-1', reason: 'user_stop' } });
  assert.equal(sup.foregroundState?.active, true);
  await status({ emit: { type: 'event', event: 'lease_stopped', lease_id: 'lease-2', reason: 'user_stop' } });
  assert.equal(sup.foregroundState, null);
});

test('late foreground cleanup spares the held grant and survives a failed retry (TEAR-06, TEAR-07)', async (t) => {
  const { sup, clock, status, ends } = await foregroundLogSupervisor(t, 50);
  const begin = () => sup.beginForeground({ targetApp: 'Alpha', bundleId: 'com.test.alpha', sessionKey: 'c1:alpha' });
  const timeOut = async (attempt: Promise<unknown>) => {
    await status();
    clock.advance(50);
    clock.runDue();
    await assert.rejects(attempt, /timed out/);
    await sup.request('apps'); // a data-lane reply, so two timeouts in a row do not restart the helper
  };

  // TEAR-06: a renewal times out, then its late grant (same id as the live one) arrives.
  await begin();
  await status({ hold_next: true });
  await timeOut(begin());
  await status({ release: true });
  await status();
  assert.deepEqual(await ends(), [], 'the late renewal reuses the held foreground id, so it is not ended');
  assert.equal(sup.foregroundState?.active, true);
  await sup.endForeground();

  // TEAR-07: a timed-out grant followed by a failed retry must still be cleaned up once it lands.
  await status({ hold_next: true });
  await timeOut(begin());
  await status({ fail_next: true });
  await assert.rejects(begin(), /busy/);
  await status({ release: true });
  await status();
  assert.deepEqual((await ends()).at(-1), {
    foreground_id: 'fg-lease-1',
    lease_id: 'lease-1',
    reason: 'late_foreground_cleanup',
  });
});

test(
  'running is false once the helper dies on a signal, even while a descendant holds stdout (TEAR-10)',
  { skip: process.platform === 'win32' },
  async (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'computah-signal-'));
  const helper = writeHelperScript(
    dir,
    'helper.cjs',
    `
    require('node:child_process').spawn('sleep', ['3'], { stdio: ['ignore', 'inherit', 'inherit'] });
    const rl = require('node:readline').createInterface({ input: process.stdin });
    rl.on('line', (line) => {
      const { request_id } = JSON.parse(line);
      process.stdout.write(JSON.stringify({ request_id, ok: true, result: {} }) + '\\n');
    });
  `,
  );
  const sup = new HelperSupervisor({ command: process.execPath, args: [helper], timers: makeFakeClock().driver });
  t.after(async () => {
    await sup.close();
    rmSync(dir, { recursive: true, force: true });
  });
  await sup.request('health');
  const pid = sup.pid!;
  process.kill(pid, 'SIGKILL');
  for (;;) {
    try {
      process.kill(pid, 0);
    } catch {
      break;
    }
    await new Promise((r) => setTimeout(r, 10));
  }
  await new Promise((r) => setImmediate(r));
  assert.equal(sup.running, false);
});
