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
import { parseHelperPushEvent, parseHelperSelfTest, toWirePermission, validateActionReceipt } from './protocol.ts';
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
  stageHelperBundle,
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

test('Radar canonical NDJSON schema: structured errors, async push events, --self-test snake_case, boolean permissions, and packaged binary discovery', async (t) => {
  // 1. --self-test snake_case parser + boolean permission mapping.
  const selfTest = parseHelperSelfTest(
    JSON.stringify({
      ok: true,
      platform: 'macos',
      protocol_version: 1,
      capabilities: { background_ax: true, preview: true },
      permissions: {
        accessibility_trusted: true,
        screen_recording_trusted: false,
        input_monitoring_trusted: false,
        screen_locked: false,
        secure_input_active: false,
        responsible_self: true,
      },
      elapsed_ms: 14,
    }),
  );
  assert.ok(selfTest);
  assert.equal(selfTest.protocol_version, 1);
  assert.equal(selfTest.platform, 'macos');
  assert.equal(selfTest.permissions?.accessibility_trusted, true);
  assert.equal(selfTest.permissions?.screen_recording_trusted, false);
  assert.equal(selfTest.elapsed_ms, 14);
  assert.equal(parseHelperSelfTest('{"ok":false,"protocol_version":1}'), undefined);

  const perms = parseHelperPermissions({
    permissions: { accessibility_trusted: true, screen_recording_trusted: false },
  });
  assert.deepEqual(perms, { accessibility: 'granted', screen: 'missing' });
  assert.equal(toWirePermission(perms.accessibility), 'granted');
  assert.equal(toWirePermission(perms.screen), 'denied');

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
  const fgEvents: { active: boolean; targetApp?: string }[] = [];
  const pushEvents: string[] = [];
  const sup = new HelperSupervisor({
    command: process.execPath,
    args: [helperScript],
    timers: clock.driver,
    onForegroundChange: (st) => fgEvents.push({ active: st.active, targetApp: st.targetApp }),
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
    runId: 'run-1',
  });
  await sup.beginForeground({
    targetApp: 'Calculator',
    bundleId: 'com.apple.calculator',
    sessionKey: 's1',
    runId: 'run-1',
  });
  assert.equal(sup.foregroundState?.active, true);

  // Trigger async `foreground_ended` push event from helper -> immediately clears foreground state!
  await sup.observe({
    targetApp: 'com.apple.calculator',
    sessionKey: 's1',
    query: 'emit_push_fg_end',
  });
  assert.equal(sup.foregroundState, null);
  assert.equal(fgEvents.at(-1)?.active, false);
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

test('P1-2: helper closing stdin / triggering EPIPE never crashes service with unhandled error', async (t) => {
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

test('P1-5: chatty helper writing 128 KiB to stderr never deadlocks pipe and caps retained stderr to 4 KiB', async (t) => {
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

test('P2-11: O(n) chunked Buffer NDJSON framing handles multi-MiB frames and split multi-byte UTF-8 across chunks', async (t) => {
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

test(
  'P2-9: stageHelperBundle verifies codesign + Team ID BEFORE xattr, guards with exclusive lock, swaps symlink atomically, and surfaces rollback errors',
  { skip: process.platform === 'win32' },
  async (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'computah-stage-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const sourceBundle = join(dir, 'src.app');
  mkdirSync(join(sourceBundle, 'Contents', 'MacOS'), { recursive: true });
  writeFileSync(join(sourceBundle, 'Contents', 'MacOS', 'computah'), '#!/bin/sh\n');
  const targetPath = join(dir, 'runtime', 'Computah.app');

  // 1. Verify exact command order: ditto -> codesign --verify -> codesign -dv (Team ID) -> xattr -> --self-test.
  const calls: string[] = [];
  const makeRunner =
    (opts: { readonly failCodesign?: boolean; readonly teamId?: string } = {}) =>
    async (cmd: string, args: readonly string[]) => {
      calls.push(`${cmd} ${args[0] ?? ''}`);
      if (cmd === '/usr/bin/ditto') {
        const dest = args[1]!;
        mkdirSync(join(dest, 'Contents', 'MacOS'), { recursive: true });
        writeFileSync(join(dest, 'Contents', 'MacOS', 'computah'), '#!/bin/sh\n');
        chmodSync(join(dest, 'Contents', 'MacOS', 'computah'), 0o755);
        return { stdout: '', stderr: '' };
      }
      if (cmd === '/usr/bin/codesign' && args[0] === '--verify') {
        if (opts.failCodesign) throw new Error('code object is not signed at all');
        return { stdout: '', stderr: '' };
      }
      if (cmd === '/usr/bin/codesign' && args[0] === '-dv') {
        return { stdout: '', stderr: `TeamIdentifier=${opts.teamId ?? 'TEAM12345'}\n` };
      }
      if (cmd === '/usr/bin/xattr') return { stdout: '', stderr: '' };
      return {
        stdout: JSON.stringify({ ok: true, protocol_version: 1, platform: 'macos' }),
        stderr: '',
      };
    };

  // Failing codesign MUST abort BEFORE xattr is ever invoked!
  await assert.rejects(
    stageHelperBundle({
      sourcePath: sourceBundle,
      targetPath,
      nonce: 'fail1',
      runner: makeRunner({ failCodesign: true }),
    }),
    /not signed/,
  );
  assert.equal(
    calls.some((c) => c.startsWith('/usr/bin/xattr')),
    false,
    'xattr must NEVER run when codesign fails',
  );

  // Failing TeamIdentifier MUST abort BEFORE xattr is ever invoked!
  calls.length = 0;
  await assert.rejects(
    stageHelperBundle({
      sourcePath: sourceBundle,
      targetPath,
      nonce: 'fail2',
      expectedTeamId: 'TEAM12345',
      runner: makeRunner({ teamId: 'EVIL99999' }),
    }),
    /TeamIdentifier mismatch/,
  );
  assert.equal(
    calls.some((c) => c.startsWith('/usr/bin/xattr')),
    false,
    'xattr must NEVER run on wrong Team ID',
  );

  // Happy path: codesign strictly precedes xattr, and targetPath is an atomic symlink!
  calls.length = 0;
  const staged1 = await stageHelperBundle({
    sourcePath: sourceBundle,
    targetPath,
    nonce: 'v1',
    expectedTeamId: 'TEAM12345',
    designatedRequirement: 'anchor apple generic',
    runner: makeRunner({ teamId: 'TEAM12345' }),
  });
  const verifyIdx = calls.indexOf('/usr/bin/codesign --verify');
  const teamIdx = calls.indexOf('/usr/bin/codesign -dv');
  const xattrIdx = calls.indexOf('/usr/bin/xattr -dr');
  assert.ok(verifyIdx >= 0 && teamIdx > verifyIdx && xattrIdx > teamIdx, `unexpected order: ${calls.join(' -> ')}`);
  assert.equal(lstatSync(targetPath).isSymbolicLink(), true, 'targetPath must be a symlink');
  assert.equal(readlinkSync(targetPath), staged1.stagedPath);

  // Second stage performs single atomic symlink rename swap.
  let renameCount = 0;
  const staged2 = await stageHelperBundle({
    sourcePath: sourceBundle,
    targetPath,
    nonce: 'v2',
    runner: makeRunner(),
    swap: async (from, to) => {
      renameCount++;
      const { rename } = await import('node:fs/promises');
      await rename(from, to);
    },
  });
  assert.equal(renameCount, 1, 'symlink swap must use a single atomic rename');
  assert.equal(readlinkSync(targetPath), staged2.stagedPath);

  // Exclusive lock file rejects concurrent staging.
  const lockPath = join(dir, 'runtime', '.staging.lock');
  writeFileSync(lockPath, '99999\n');
  await assert.rejects(
    stageHelperBundle({
      sourcePath: sourceBundle,
      targetPath,
      nonce: 'locked',
      runner: makeRunner(),
    }),
    /already in progress/,
  );
  rmSync(lockPath, { force: true });

  // Rollback failure on legacy non-symlink directory is logged AND surfaced in thrown error!
  const legacyTarget = join(dir, 'legacy', 'Computah.app');
  mkdirSync(legacyTarget, { recursive: true });
  const logged: string[] = [];
  let swapCall = 0;
  await assert.rejects(
    stageHelperBundle({
      sourcePath: sourceBundle,
      targetPath: legacyTarget,
      nonce: 'rb',
      runner: makeRunner(),
      onErrorLog: (msg) => logged.push(msg),
      swap: async (from, to) => {
        swapCall++;
        if (swapCall === 1) {
          const { rename } = await import('node:fs/promises');
          await rename(from, to);
          return;
        }
        if (swapCall === 2) throw new Error('EXDEV swap failed');
        throw new Error('EACCES rollback failed');
      },
    }),
    /rollback also failed: EACCES rollback failed/,
  );
  assert.ok(logged.some((m) => m.includes('rollback failed')));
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
    sessionKey: 'conv:7:com.apple.calculator',
    conversation: 7,
    runId: 'turn-1',
  });
  assert.equal(foreground.active, true);
  const [lease] = sup.activeLeases();
  assert.equal(lease?.leaseId, 'lease-1');
  assert.equal(lease?.bundleId, 'com.apple.calculator');
  assert.equal(lease?.conversation, 7);
  assert.equal(lease?.runId, 'turn-1');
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

test('Rust-style user stops require fresh approval and fence every lease request', async (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'computah-permission-wire-'));
  const script = writeHelperScript(
    dir,
    'permissions.cjs',
    `
    const rl = require('node:readline').createInterface({ input: process.stdin });
    let seq = 0;
    const leases = new Map();
    const stopped = new Set();
    const traffic = [];
    rl.on('line', (line) => {
      const { request_id, method, params } = JSON.parse(line);
      const write = (value) => process.stdout.write(JSON.stringify(value) + '\\n');
      const ok = (result) => write({ type: 'result', request_id, ok: true, result });
      const fail = (message) => write({ type: 'result', request_id, ok: false, error: { code: 'lease_revoked', message } });
      if (method === 'status') return ok(traffic);
      traffic.push({ method, params });
      if (method === 'start') {
        if (params.reset_user_stop) stopped.delete(params.session_id);
        if (stopped.has(params.session_id)) return fail('user stopped automated control of Calculator');
        const lease_id = 'lease-' + ++seq;
        leases.set(lease_id, params);
        return ok({ lease_id, generation: seq });
      }
      if (method === 'update_permissions') {
        if (!params.permission_fingerprint) return fail('missing updated fingerprint');
        if (params.reset_user_stop) stopped.delete(params.session_id);
        const revoked_leases = [];
        for (const [id, lease] of leases) {
          if (lease.permission_fingerprint === params.permission_fingerprint) continue;
          leases.delete(id);
          revoked_leases.push(id);
        }
        return ok({ revoked_leases });
      }
      const lease = leases.get(params.lease_id);
      if (method === 'stop') {
        if (lease && params.user_initiated) stopped.add(lease.session_id);
        leases.delete(params.lease_id);
        return ok({ stopped: !!lease });
      }
      if (method === 'observe' || method === 'keepalive' || method === 'act') {
        if (!lease || !params.permission_fingerprint || params.permission_fingerprint !== lease.permission_fingerprint)
          return fail('missing or mismatched permission_fingerprint');
        if (params.query === 'escape_pressed' || params.query === 'sharing_stopped') {
          stopped.add(lease.session_id);
          leases.delete(params.lease_id);
          write({ type: 'event', event: 'lease_stopped', lease_id: params.lease_id, reason: params.query });
          return fail('user stopped automated control of Calculator');
        }
        return ok(method === 'act' ? { effect: 'unverifiable' } : {});
      }
      ok({});
      if (method === 'shutdown') process.exit(0);
    });
  `,
  );
  const clock = makeFakeClock();
  const sup = new HelperSupervisor({
    command: process.execPath,
    args: [script],
    timers: clock.driver,
    leaseKeepaliveMs: 1,
  });
  t.after(async () => {
    await sup.close();
    rmSync(dir, { recursive: true, force: true });
  });
  const targetApp = 'com.apple.calculator';
  const sessionKey = 'conv:1:com.apple.calculator';
  let options = { targetApp, sessionKey, runId: 'run1', permissionFingerprint: 'grant-v1' };
  const rawStart = () =>
    sup.request('start', { session_id: sessionKey, app_id: targetApp, permission_fingerprint: 'probe' });
  await sup.startLease(options);
  await sup.observe(options);
  await sup.act({ ...options, params: {} });
  clock.advance(2);
  await sup.heartbeatOnce({ waitHealth: true });

  for (const [i, reason] of ['escape_pressed', 'sharing_stopped', 'explicit'].entries()) {
    if (reason === 'explicit') await sup.markUserStopped('*', targetApp);
    else await assert.rejects(sup.observe({ ...options, query: reason }), /user stopped automated control/);
    assert.deepEqual(sup.activeLeases(), []);
    await assert.rejects(rawStart(), /user stopped automated control/);
    await assert.rejects(sup.startLease({ ...options, runId: 'another-run' }), /fresh app grant|User stopped/);
    options = { ...options, permissionFingerprint: 'grant-v' + (i + 2) };
    await sup.clearUserStop(undefined, targetApp, options);
    const lease = await sup.startLease(options);
    assert.equal(lease.permissionFingerprint, options.permissionFingerprint);
    await sup.observe(options);
  }
  // If the push was missed, the typed start refusal still makes fresh approval possible.
  const current = sup.activeLeases()[0]!;
  await sup.request('stop', { lease_id: current.leaseId, user_initiated: true });
  await assert.rejects(sup.startLease(options), { code: 'user_stopped' });
  assert.equal(sup.nativeStop(sessionKey).stopped, true);
  await sup.clearUserStop(undefined, targetApp, options);
  await sup.observe({ ...options, ensureLease: true });
  const traffic = (await sup.request('status', {})) as { method: string; params: Record<string, Json> }[];
  assert.equal(traffic.find(({ method }) => method === 'keepalive')?.params.permission_fingerprint, 'grant-v1');
  assert.equal(traffic.find(({ method }) => method === 'stop')?.params.user_initiated, true);
  assert.deepEqual(
    traffic.filter(({ method }) => method === 'update_permissions').map(({ params }) => params),
    ['grant-v2', 'grant-v3', 'grant-v4', 'grant-v4'].map((permission_fingerprint) => ({
      session_id: sessionKey,
      permission_fingerprint,
      reset_user_stop: true,
    })),
  );
  assert.deepEqual(
    traffic
      .filter(({ method, params }) => method === 'start' && params.reset_user_stop === true)
      .map(({ params }) => params.permission_fingerprint),
    ['grant-v2', 'grant-v3', 'grant-v4', 'grant-v4'],
  );
});

test('P2-10 & crash-resume: wildcard stop lookup, keepalives do not reset idle timer, shutdown stops leases, SIGKILL respawns cleanly', async (t) => {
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

  // 1. Wildcard markUserStopped('*', 'Calculator') matches any runId and case-insensitive app ID.
  await sup.markUserStopped('*', 'Calculator');
  assert.equal(sup.isUserStopped('run-42', 'calculator'), true);
  assert.equal(sup.isUserStopped('run-99', 'Calculator'), true);
  await assert.rejects(
    sup.startLease({ targetApp: 'Calculator', sessionKey: 's1', runId: 'run-42' }),
    /User stopped computer use/,
  );
  await sup.clearUserStop(undefined, 'Calculator');
  assert.equal(sup.isUserStopped('run-42', 'Calculator'), false);

  // 2. Start a lease, verify SIGKILL crash tears down in-flight call & respawns a brand-new PID on next RPC.
  const lease1 = await sup.startLease({
    targetApp: 'Calculator',
    bundleId: 'com.apple.calculator',
    sessionKey: 's1',
    runId: 'run-42',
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

  // 3. Keepalives must NOT reset the idle-shutdown timer!
  await sup.startLease({
    targetApp: 'Calculator',
    bundleId: 'com.apple.calculator',
    sessionKey: 's1',
    runId: 'run-42',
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
  const meta = {
    conversationId: 7,
    runId: 'run-rust-wire',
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

test('Track C wire parity: clearedBefore forces one disable_diffing resync then resumes diffing, ActionKind::Paste, and optional capture_backend', async (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'computah-trackc-wire-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const wireHelper = writeHelperScript(
    dir,
    'trackc-wire-helper.cjs',
    `
      const readline = require('node:readline');
      const rl = readline.createInterface({ input: process.stdin });
      const send = (obj) => process.stdout.write(JSON.stringify(obj) + '\\n');
      const observedDiffFlags = [];
      let pastedPayload = null;
      rl.on('line', (line) => {
        const req = JSON.parse(line);
        const { request_id, method, params = {} } = req;
        if (method === 'start') {
          return send({ type: 'result', request_id, ok: true, result: { lease_id: 'lease-c1', generation: 2 } });
        }
        if (method === 'observe') {
          observedDiffFlags.push(params.disable_diffing === true);
          return send({
            type: 'result',
            request_id,
            ok: true,
            result: {
              snapshot_id: 'snap-c-' + observedDiffFlags.length,
              lease_id: params.lease_id,
              generation: 2,
              title: 'Editor',
              capture_backend: 'skylight',
              ...(params.include_screenshot ? { screenshot: {
                data_url: 'data:image/jpeg;base64,/9j/4AAQ', width: 1280, height: 720, capture_backend: 'screen_capture_kit',
              } } : {}),
              elements: [{ element_id: 9, element_token: 'el-9-paste', role: 'AXTextArea', label: 'Body', secure: false }],
              observed_diff_flags: observedDiffFlags,
            },
          });
        }
        if (method === 'act') {
          if (params.kind?.action !== 'paste' || typeof params.kind?.text !== 'string') {
            return send({ type: 'result', request_id, ok: false, error: { code: 'invalid_params', message: 'expected paste kind: ' + JSON.stringify(params) } });
          }
          pastedPayload = params.kind;
          return send({
            type: 'result',
            request_id,
            ok: true,
            result: {
              effect: 'confirmed',
              evidence: [{ kind: 'value_readback', detail: pastedPayload.text }],
              snapshot_id: params.snapshot_id,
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

  // 1. Direct buildActionKind mapping for ActionKind::Paste and SelectOption.
  assert.deepEqual(
    buildActionKind(
      { verb: 'paste', node: '9', value: 'clean-room text' },
      { elementId: 9, elementToken: 'el-9-paste' },
    ),
    {
      action: 'paste',
      text: 'clean-room text',
      target: { element_id: 9, element_token: 'el-9-paste' },
    },
  );
  assert.deepEqual(
    buildActionKind(
      { verb: 'select', node: '12', value: 'High', nodeFlags: [], nodeSecondaryActions: ['AXShowMenu'] },
      { elementId: 12, elementToken: 'el-12-popup' },
    ),
    {
      action: 'select_option',
      target: { element_id: 12, element_token: 'el-12-popup' },
      value: 'High',
    },
  );
  assert.deepEqual(
    buildActionKind(
      { verb: 'select', node: '12', value: 'High', nodeFlags: ['settable'] },
      { elementId: 12, elementToken: 'el-12-combo' },
    ),
    {
      action: 'set_value',
      target: { element_id: 12, element_token: 'el-12-combo' },
      value: 'High',
    },
  );

  const clock = makeFakeClock(10_000);
  const sup = new HelperSupervisor({
    command: process.execPath,
    args: [wireHelper],
    timers: clock.driver,
  });
  t.after(() => sup.close());
  const layer = makeHelperDriver(sup);

  // 2. Observe #1 (t=10_000, no clearedBefore) -> disable_diffing omitted; capture_backend parsed on Tree.
  const t1 = await Effect.runPromise(
    Effect.gen(function* () {
      const d = yield* Driver;
      return yield* d.read('com.example.editor', 'window', { conversationId: 5, runId: 'r1' });
    }).pipe(Effect.provide(layer)),
  );
  assert.equal(t1.captureBackend, 'skylight');

  // 3. Observe #2 (t=11_000, no compaction yet) -> diffing stays enabled.
  clock.advance(1_000);
  const raw2 = (await sup.observe({
    targetApp: 'com.example.editor',
    sessionKey: 'conv:5:com.example.editor',
    conversationId: 5,
    ensureLease: true,
  })) as { observed_diff_flags: boolean[] };
  assert.deepEqual(raw2.observed_diff_flags, [false, false]);

  // 4. Compaction advances clearedBefore to 12_500 -> Observe #3 (t=13_000) MUST send disable_diffing: true!
  clock.advance(2_000);
  const raw3 = (await sup.observe({
    targetApp: 'com.example.editor',
    sessionKey: 'conv:5:com.example.editor',
    conversationId: 5,
    clearedBefore: 12_500,
    ensureLease: true,
  })) as { observed_diff_flags: boolean[] };
  assert.deepEqual(raw3.observed_diff_flags, [false, false, true]);

  // 5. Observe #4 (t=14_000, same clearedBefore=12_500) -> resumes diffing (disable_diffing omitted)!
  clock.advance(1_000);
  const raw4 = (await sup.observe({
    targetApp: 'com.example.editor',
    sessionKey: 'conv:5:com.example.editor',
    conversationId: 5,
    clearedBefore: 12_500,
    ensureLease: true,
  })) as { observed_diff_flags: boolean[] };
  assert.deepEqual(raw4.observed_diff_flags, [false, false, true, false]);

  // 6. ActionKind::Paste works both via supervisor.paste() and via Driver.act({ verb: 'paste' }).
  const pasteReceipt = await sup.paste({
    targetApp: 'com.example.editor',
    sessionKey: 'conv:5:com.example.editor',
    text: 'pasted via helper',
    nodeId: '9',
  });
  assert.equal(pasteReceipt.effect, 'confirmed');
  if (pasteReceipt.effect === 'confirmed') {
    assert.equal(pasteReceipt.evidence.detail, 'pasted via helper');
  }

  const driverPaste = await Effect.runPromise(
    Effect.gen(function* () {
      const d = yield* Driver;
      return yield* d.act(
        'com.example.editor',
        { verb: 'paste', node: '9', value: 'pasted via driver', pin: t1.nodes[0]!.pin! },
        { conversationId: 5, runId: 'r1' },
      );
    }).pipe(Effect.provide(layer)),
  );
  assert.equal(driverPaste.effect, 'confirmed');
  if (driverPaste.effect === 'confirmed') assert.match(driverPaste.evidence.detail, /pasted via driver/);

  // 7. Screenshot parses optional capture_backend cleanly.
  const shot = await Effect.runPromise(
    Effect.gen(function* () {
      return yield* (yield* Driver).screenshot('com.example.editor', {
        conversationId: 5,
        runId: 'r1',
      });
    }).pipe(Effect.provide(layer)),
  );
  assert.equal(shot.captureBackend, 'screen_capture_kit');
  assert.equal(shot.width, 1280);
  assert.equal(shot.height, 720);
});

test('Track C wire parity: only full observes reset the compaction baseline, a stale paste target throws, and typed codes survive', async (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'computah-trackc-parity-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const helper = writeHelperScript(
    dir,
    'trackc-parity-helper.cjs',
    `
      const readline = require('node:readline');
      const rl = readline.createInterface({ input: process.stdin });
      const send = (obj) => process.stdout.write(JSON.stringify(obj) + '\\n');
      const flags = [];
      rl.on('line', (line) => {
        const { request_id, method, params = {} } = JSON.parse(line);
        if (method === 'start') return send({ type: 'result', request_id, ok: true, result: { lease_id: 'lease-p', generation: 1 } });
        if (method === 'observe') {
          flags.push(params.disable_diffing === true);
          return send({ type: 'result', request_id, ok: true, result: {
            snapshot_id: 'snap-' + flags.length, title: 'Mail', flags, skip: params.skip_diff_baseline === true,
            elements: [{ element_id: 9, element_token: 'el-9', role: 'AXButton', label: 'Send', secure: false }],
          } });
        }
        if (method === 'act') {
          return send({ type: 'result', request_id, ok: true, result: { effect: 'refused', reason: 'The window moved.', code: 'window_moved' } });
        }
        if (method === 'apps') {
          return send({ type: 'result', request_id, ok: false, error: { code: 'permission_denied', message: 'No accessibility access.' } });
        }
        if (method === 'shutdown') { send({ type: 'result', request_id, ok: true, result: {} }); process.exit(0); }
        send({ type: 'result', request_id, ok: true, result: {} });
      });
    `,
  );
  const clock = makeFakeClock(10_000);
  const sup = new HelperSupervisor({
    command: process.execPath,
    args: [helper],
    timers: clock.driver,
  });
  t.after(() => sup.close());
  const base = {
    targetApp: 'com.apple.mail',
    sessionKey: 'conv:6:com.apple.mail',
    conversationId: 6,
    ensureLease: true,
  };
  const observe = async (extra: Omit<Parameters<typeof sup.observe>[0], keyof typeof base> = {}) =>
    ((await sup.observe({ ...base, ...extra })) as { flags: boolean[] }).flags;

  // 1. First full observe (t=10_000).
  assert.deepEqual(await observe(), [false]);
  // 2. Compaction at 12_500, then a query projection: resync asked, but a projection is not a full tree.
  clock.advance(3_000);
  assert.deepEqual(await observe({ clearedBefore: 12_500, query: 'Send' }), [false, true]);
  // Neither a window query nor a full menubar read resyncs the window baseline.
  clock.advance(1_000);
  assert.deepEqual(await observe({ clearedBefore: 12_500, surface: 'menubar' }), [false, true, true]);
  assert.deepEqual(await observe({ clearedBefore: 12_500 }), [false, true, true, true]);
  assert.deepEqual(await observe({ clearedBefore: 12_500 }), [false, true, true, true, false]);
  const probe = (await sup.observe({ ...base, recordBaseline: false })) as { skip: boolean };
  assert.equal(probe.skip, true, 'invisible samples must not advance the helper baseline');

  // A paste aimed at an element the last read does not have throws instead of pasting into whatever has focus.
  await assert.rejects(
    sup.paste({
      targetApp: 'com.apple.mail',
      sessionKey: 'conv:6:com.apple.mail',
      text: 'secret body',
      nodeId: '404',
    }),
    (error: unknown) => error instanceof DriverError && error.code === 'stale_element',
  );

  // A refused receipt and an RPC error keep their typed codes on the DriverError; unpinned acts fail closed.
  const layer = makeHelperDriver(sup);
  const unpinned = await Effect.runPromise(
    Effect.flip(
      Effect.gen(function* () {
        return yield* (yield* Driver).act('com.apple.mail', { verb: 'click', node: '9' }, { conversationId: 6 });
      }),
    ).pipe(Effect.provide(layer)),
  );
  assert.equal(unpinned.code, 'stale_snapshot');

  const refused = await Effect.runPromise(
    Effect.flip(
      Effect.gen(function* () {
        return yield* (yield* Driver).act(
          'com.apple.mail',
          {
            verb: 'click',
            node: '9',
            pin: { leaseId: 'lease-p', snapshotId: 'snap-4', generation: 1, elementId: 9, elementToken: 'el-9' },
          },
          { conversationId: 6 },
        );
      }),
    ).pipe(Effect.provide(layer)),
  );
  assert.equal(refused.code, 'window_moved');
  assert.equal(refused.message, 'The window moved.');
  await assert.rejects(
    sup.request('apps', {}),
    (error: unknown) => error instanceof DriverError && error.code === 'permission_denied',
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
        yield* d.open(app, { conversationId: 4, runId: 'run-4' });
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
      return yield* Effect.flip(d.open('com.example.never', { conversationId: 4 }));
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
  const flipOpen = (app: string, runId = 'run-r') =>
    Effect.runPromise(
      Effect.gen(function* () {
        const d = yield* Driver;
        return yield* Effect.flip(d.open(app, { conversationId: 9, runId }));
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

  // 3. User-stopped app must be refused immediately without invoking `/usr/bin/open`.
  sup.markUserStopped('run-stop', 'com.example.notes');
  const stopped = await flipOpen('com.example.notes', 'run-stop');
  assert.equal(stopped.code, 'lease_revoked');
  assert.deepEqual(launches, [], 'user Stop must prevent /usr/bin/open');
});

test('P0-1/P0-2/P0-3: canonical Rust ObserveResponse elements[] parsing and stale-ref snapshot pinning in makeHelperDriver', async (t) => {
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
      return yield* d.read('com.apple.Notes', 'window', { conversationId: 1 });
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
      return yield* d.read('com.apple.Notes', 'window', { conversationId: 1 });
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
        { conversationId: 1 },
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
          { conversationId: 1 },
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
        { conversationId: 1 },
      );
      yield* d.act('com.apple.Notes', { verb: 'expand', node: '1', pin: tree1.nodes[0]!.pin! }, { conversationId: 1 });
      yield* d.act(
        'com.apple.Notes',
        { verb: 'collapse', node: '1', pin: tree1.nodes[0]!.pin! },
        { conversationId: 1 },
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
        conversationId: 1,
        sessionKey: 'ws:a:conv:1:org.example.calc',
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
    workspace: 'ws:a',
    conversation: 1,
    sessionKey: 'ws:a:conv:1:org.example.calc',
  });
  await supervisor.beginForeground({
    targetApp: 'Calendar',
    bundleId: 'org.example.cal',
    workspace: 'ws:a',
    conversation: 1,
    sessionKey: 'ws:a:conv:1:org.example.cal',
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
