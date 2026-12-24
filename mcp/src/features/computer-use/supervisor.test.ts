import assert from 'node:assert/strict';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test, type TestContext } from 'node:test';
import type { Json } from '../../contracts/json.ts';
import { validateActionReceipt } from './protocol.ts';
import {
  HEARTBEAT_CHECK_MS,
  helperEnv,
  HelperSupervisor,
  IDLE_AFTER_USE_MS,
  LEASE_KEEPALIVE_MS,
  MAX_STDERR_BYTES,
  resolveInstalledHelperPathSync,
  type TimerDriver,
  type TimerHandle,
} from './supervisor.ts';
import { buildActionKind } from './helper-wire.ts';
import { makeHelperDriver } from './helper-driver.ts';
import { snapshotWindowCenter } from './history.ts';
import { Driver, DriverError } from './driver.ts';
import { Effect } from 'effect';

type ScheduledTask = { readonly fn: () => void; readonly every?: number; dueAt: number; cancelled: boolean };

function makeFakeClock() {
  let current = 1_700_000_000_000;
  const tasks: ScheduledTask[] = [];
  const schedule = (fn: () => void, ms: number, every?: number): TimerHandle => {
    const task: ScheduledTask = { fn, every, dueAt: current + ms, cancelled: false };
    tasks.push(task);
    return { cancel: () => { task.cancelled = true; } };
  };
  const driver: TimerDriver = {
    now: () => current,
    setInterval: (fn, ms) => schedule(fn, ms, ms),
    setTimeout: (fn, ms) => schedule(fn, ms),
  };
  return {
    driver,
    advance: (ms: number) => { current += ms; },
    runDue: () => {
      for (const task of tasks) {
        if (task.cancelled || task.dueAt > current) continue;
        if (task.every === undefined) task.cancelled = true;
        else task.dueAt = current + task.every;
        task.fn();
      }
    },
  };
}

function tempDir(t: TestContext) {
  const dir = mkdtempSync(join(tmpdir(), 'computah-helper-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  return dir;
}

/**
 * Starts a supervisor on a fake helper. `onRequest` is the helper's own code: it handles one parsed request and has
 * `request_id`, `method`, `params`, `send(frame)`, `ok(result)` and `fail(error)` in scope. `setup` runs once.
 */
function startHelper(t: TestContext, setup: string, onRequest: string, options: Partial<ConstructorParameters<typeof HelperSupervisor>[0]> = {}) {
  const clock = makeFakeClock();
  const sup = new HelperSupervisor({
    command: process.execPath,
    args: ['-e', `
      const fs = require('node:fs');
      const send = (frame, done) => process.stdout.write(JSON.stringify(frame) + '\\n', done);
      ${setup}
      require('node:readline').createInterface({ input: process.stdin }).on('line', (line) => {
        const { request_id, method, params = {} } = JSON.parse(line);
        const ok = (result) => send({ type: 'result', request_id, ok: true, result });
        const fail = (error) => send({ type: 'result', request_id, ok: false, error });
        ${onRequest}
      });`],
    timers: clock.driver,
    ...options,
  });
  t.after(() => sup.close());
  return { sup, clock };
}

const withDriver = <A, E>(sup: HelperSupervisor, use: (d: Driver['Service']) => Effect.Effect<A, E>) =>
  Effect.runPromise(Driver.pipe(Effect.flatMap(use), Effect.provide(makeHelperDriver(sup))));

const jsonLines = (path: string) => readFileSync(path, 'utf8').trim().split('\n').map((line) => JSON.parse(line));

const STANDARD_HELPER = [`
  let leaseSeq = 1;
  const leases = new Set();
`, `
  if (method === 'status') return ok({ permissions: { accessibility_trusted: true, screen_recording_trusted: false }, pid: process.pid });
  if (method === 'start') {
    const lease_id = 'lease-' + (leaseSeq++);
    leases.add(lease_id);
    return ok({ lease_id });
  }
  if (method === 'foreground') {
    if (!leases.has(params.lease_id)) return fail({ code: 'invalid_request', message: 'foreground requires an active lease_id' });
    return ok({ foreground_id: 'fg-1', lease_id: params.lease_id, active: true });
  }
  if (method === 'observe') {
    if (params.query === 'emit_push_fg_end') send({ type: 'event', event: 'foreground_ended', foreground_id: 'fg-1', reason: 'escape' });
    if (params.query === 'emit_push_lease_stop') send({ type: 'event', event: 'lease_stopped', lease_id: params.surface, reason: 'user_stop' });
    return ok({ title: 'Main', nodes: [{ id: 'n1', role: 'button', label: 'Equals', depth: 0, verbs: ['click'] }] });
  }
  if (method === 'act') return fail(params.mode === 'structured_error'
    ? { code: 'secure_input', message: 'Secure input is active', refusal: 'secure_input_active' } : 'Legacy string failure');
  if (method === 'shutdown') {
    send({ type: 'event', event: 'shutdown_ack', reason: 'requested' });
    send({ type: 'result', request_id, ok: true, result: { bye: true } }, () => process.exit(0));
    return;
  }
  ok({ healthy: true, pid: process.pid });
`] as const;

test('canonical NDJSON schema: structured errors, async push events, boolean permissions, and packaged binary discovery', async (t) => {
  // Packaged binary discovery (Zero-Ambient-Binary Law: no env var required, no ambient PATH).
  const dir = tempDir(t);
  const serviceDir = join(dir, 'service-dist');
  const bundledBin = join(serviceDir, 'Computah.app', 'Contents', 'MacOS', 'computah');
  mkdirSync(join(bundledBin, '..'), { recursive: true });
  writeFileSync(bundledBin, '#!/bin/sh\n', { mode: 0o755 });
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

  const pushEvents: string[] = [];
  const { sup } = startHelper(t, ...STANDARD_HELPER, { onHelperEvent: (ev) => pushEvents.push(ev.event) });
  const target = { targetApp: 'com.apple.calculator', sessionKey: 's1' };
  await assert.rejects(sup.act({ ...target, params: { mode: 'structured_error' } }), /Secure input is active \(secure_input_active\)/);
  await assert.rejects(sup.act({ ...target, params: { mode: 'string_error' } }), /Legacy string failure/);

  const app = { targetApp: 'Calculator', bundleId: 'com.apple.calculator', sessionKey: 's1' };
  const lease = await sup.startLease(app);
  await sup.beginForeground(app);
  assert.equal(sup.foregroundState?.active, true);
  // Pushed events clear state at once: `foreground_ended` the grant, `lease_stopped` the lease.
  await sup.observe({ ...target, query: 'emit_push_fg_end' });
  assert.equal(sup.foregroundState, null);
  assert.ok(pushEvents.includes('foreground_ended'));
  await sup.observe({ ...target, surface: lease.leaseId as never, query: 'emit_push_lease_stop' });
  assert.equal(sup.activeLeases().length, 0);
  assert.ok(pushEvents.includes('lease_stopped'));

  assert.deepEqual(await withDriver(sup, d => d.permissions()), { accessibility: 'granted', screen: 'missing' });
});

test('helper closing stdin / triggering EPIPE never crashes service with unhandled error', async (t) => {
  const uncaught: Error[] = [];
  const onUncaught = (err: Error) => uncaught.push(err);
  process.on('uncaughtException', onUncaught);
  t.after(() => process.off('uncaughtException', onUncaught));

  // The child destroys stdin and exits at once, so a large write hits a broken pipe.
  const { sup } = startHelper(t, 'process.stdin.destroy(); process.exit(0);', '');
  await assert.rejects(
    sup.request('observe', { blob: 'x'.repeat(256 * 1024) }),
    /EPIPE|helper/i,
    'EPIPE / closed stdin must reject cleanly with DriverError',
  );
  assert.deepEqual(uncaught, [], 'no unhandled EPIPE uncaughtException');
  assert.equal(sup.running, false);
});

test('chatty helper writing 128 KiB to stderr never deadlocks pipe and caps retained stderr to 4 KiB', async (t) => {
  const tailDrained = Promise.withResolvers<void>();
  const { sup } = startHelper(t, '', `
    // More than the 64 KiB OS pipe buffer, written before the reply.
    process.stderr.write('E'.repeat(128 * 1024));
    process.stderr.write('TAIL-MARKER', () => ok({ ok: true }));
  `, { onStderr: () => { if (sup.recentStderr.endsWith('TAIL-MARKER')) tailDrained.resolve(); } });
  assert.deepEqual(await sup.request('health', {}), { ok: true });
  await tailDrained.promise;
  assert.equal(Buffer.byteLength(sup.recentStderr, 'utf8'), MAX_STDERR_BYTES);
  assert.ok(sup.recentStderr.endsWith('TAIL-MARKER'));
});

test('O(n) chunked Buffer NDJSON framing handles multi-MiB frames and split multi-byte UTF-8 across chunks', async (t) => {
  const { sup } = startHelper(t, '', `
    // About 1.5 MiB with multi-byte characters, written in 4093-byte chunks that split them.
    const data = '🚀'.repeat(1000) + 'A'.repeat(1_500_000) + '🎉';
    const frame = Buffer.from(JSON.stringify({ type: 'result', request_id, ok: true, result: { len: data.length, data } }) + '\\n', 'utf8');
    for (let off = 0; off < frame.length; off += 4093) process.stdout.write(frame.subarray(off, off + 4093));
  `);
  const reply = (await sup.request('preview', {})) as { len: number; data: string };
  assert.equal(reply.len, reply.data.length);
  assert.equal(reply.data, '🚀'.repeat(1000) + 'A'.repeat(1_500_000) + '🎉');
});

test('window-center scroll uses snapshot pixels rather than the window screen origin', () => {
  const bounds = { x: -300, y: 140, width: 800, height: 600 };
  for (const [scaleX, scaleY, x, y] of [[1, 1, 400, 300], [0.5, 0.25, 800, 1200]] as const) {
    const target = snapshotWindowCenter(bounds, scaleX, scaleY);
    assert.deepEqual(buildActionKind({ verb: 'scroll', value: 'down', amount: 3, point: target }), {
      action: 'scroll',
      direction: 'down',
      amount: 3,
      target: { kind: 'point', x, y },
    });
  }
});

test('SIGKILL drops leases and respawns cleanly, and keepalives do not reset the idle-shutdown timer', async (t) => {
  const { sup, clock } = startHelper(t, ...STANDARD_HELPER);
  const app = { targetApp: 'Calculator', bundleId: 'com.apple.calculator', sessionKey: 's1' };

  // SIGKILL rejects the in-flight call, drops the leases, and the next RPC respawns a fresh PID.
  assert.ok((await sup.startLease(app)).leaseId);
  const pidBefore = sup.pid!;
  assert.ok(pidBefore > 0);
  const dyingCall = sup.request('health', {});
  process.kill(pidBefore, 'SIGKILL');
  await assert.rejects(dyingCall, /SIGKILL|exited|helper/i);
  assert.equal(sup.activeLeases().length, 0, 'SIGKILL must clear active leases');
  const afterCrash = (await sup.request('health', {})) as { pid: number };
  assert.notEqual(afterCrash.pid, pidBefore, 'must respawn with a fresh PID after SIGKILL');

  // Keepalives and health checks answer all along, but must not reset the idle-shutdown timer.
  await sup.startLease(app);
  for (let elapsed = 0; elapsed < IDLE_AFTER_USE_MS; elapsed += LEASE_KEEPALIVE_MS) {
    clock.advance(HEARTBEAT_CHECK_MS);
    await sup.heartbeatOnce({ waitHealth: true });
    clock.advance(Math.max(0, Math.min(LEASE_KEEPALIVE_MS, IDLE_AFTER_USE_MS - elapsed) - HEARTBEAT_CHECK_MS));
    if (elapsed + LEASE_KEEPALIVE_MS < IDLE_AFTER_USE_MS) await sup.request('health', {});
  }
  await sup.heartbeatOnce();
  assert.equal(sup.running, false, 'keepalives must not prevent idle shutdown after IDLE_AFTER_USE_MS');
  assert.equal(sup.activeLeases().length, 0);
});

test('action receipts reject malformed confirmed, partial and refused results and accept Rust evidence arrays and refusal codes', () => {
  const evidence = { kind: 'value_readback', detail: 'ok' };
  const rows: [boolean, Json][] = [
    [false, { effect: 'confirmed' }],
    [false, { effect: 'confirmed', evidence: [] }],
    [false, { effect: 'partial', delivered_count: 0 }],
    [false, { effect: 'partial', delivered_count: 3, total_count: 3 }],
    [false, { effect: 'refused', reason: '' }],
    [true, { effect: 'confirmed', evidence }],
    [true, { effect: 'confirmed', evidence: [{ kind: 'tree_mutated', changed_nodes: 2, added_nodes: 1, removed_nodes: 0 }], snapshot_id: 'snap-1' }],
    [true, { effect: 'refused', code: 'covered_target', reason: 'obscured by another window' }],
    [true, { effect: 'partial', delivered_count: 2, total_count: 5 }],
  ];
  for (const [ok, receipt] of rows) assert.equal(validateActionReceipt(receipt).ok, ok, JSON.stringify(receipt));
});

test('Rust computah wire contract: apps, start, observe elements, JPEG data_url screenshot, and ActionKind act', async (t) => {
  const { sup } = startHelper(t, '', `
    if (method === 'apps') return ok([{ app_id: 'com.apple.finder', name: 'Finder', pid: 4242, code_identity: 'apple:com.apple.finder', active: false, hidden: false }]);
    if (method === 'start') return params.app_id && params.target_app
      ? fail({ code: 'invalid_params', message: 'duplicate field app_id' }) : ok({ lease_id: 'lease-rust-1', generation: 1 });
    if (method === 'observe') return params.lease_id ? ok({
      snapshot_id: 'snap-rust-1', lease_id: params.lease_id, generation: 1, title: 'Applications',
      ...(params.include_screenshot ? { screenshot: { data_url: 'data:image/jpeg;base64,/9j/4AAQ', width: 960, height: 540 } } : {}),
      elements: [{ element_id: 7, element_token: 'el-7-abc123', role: 'AXButton', label: 'Back', secure: false }],
    }) : fail({ code: 'invalid_params', message: 'missing lease_id' });
    if (method === 'act') {
      if (params.lease_id !== 'lease-rust-1' || params.snapshot_id !== 'snap-rust-1' || params.kind?.action !== 'click' || params.kind?.target?.element_token !== 'el-7-abc123') {
        return fail({ code: 'invalid_params', message: 'bad act payload: ' + JSON.stringify(params) });
      }
      return ok({
        snapshot_id: 'snap-rust-1', lease_id: 'lease-rust-1', generation: 1, delivery_mode: 'background', effect: 'confirmed',
        evidence: [{ kind: 'tree_mutated', changed_nodes: 1, added_nodes: 0, removed_nodes: 0 }], elapsed_ms: 4,
      });
    }
    ok({ ok: true });
  `);
  const app = 'com.apple.finder';
  const meta = { runId: 'run-rust-wire', sessionKey: 'ws:test-workspace:conv:7:com.apple.finder' };
  assert.deepEqual(await withDriver(sup, d => d.apps()), [{ id: app, name: 'Finder', signer: 'apple:com.apple.finder', running: true }]);

  const tree = await withDriver(sup, d => d.open(app, meta).pipe(Effect.andThen(d.read(app, 'window', meta))));
  assert.equal(tree.title, 'Applications');
  assert.equal(tree.nodes[0]?.id, '7');
  const acted = await withDriver(sup, d => d.act(app, { verb: 'click', node: '7', pin: tree.nodes[0]!.pin! }, meta));
  assert.ok(acted.effect === 'confirmed' && acted.evidence.kind === 'tree_mutated', JSON.stringify(acted));

  const { tree: snapshot, ...image } = await withDriver(sup, d => d.screenshot(app, meta));
  assert.equal(snapshot?.snapshotId, 'snap-rust-1');
  assert.deepEqual(image, { data: '/9j/4AAQ', mimeType: 'image/jpeg', width: 960, height: 540 });
  assert.deepEqual(sup.activeLeases().map((lease) => lease.sessionKey), [meta.sessionKey]);
});

test('open on a closed app asks Rust to launch it, and passes refusals and failed launches through', async (t) => {
  const starts = join(tempDir(t), 'starts.jsonl');
  const { sup } = startHelper(t, `
    const running = new Set(['com.example.running']);
    let seq = 1;
  `, `
    if (method === 'apps') {
      fs.appendFileSync(${JSON.stringify(starts + '.lists')}, '1');
      return ok([...running].map((app_id, i) => ({ app_id, name: app_id, pid: 7 + i })));
    }
    if (method !== 'start') return ok({});
    fs.appendFileSync(${JSON.stringify(starts)}, JSON.stringify(params) + '\\n');
    if (params.app_id === 'com.apple.Terminal') return fail({ code: 'blocked_app', message: 'Terminal is blocked' });
    if (params.launch_if_closed && params.app_id === 'com.example.notes') running.add(params.app_id);
    if (params.launch_if_closed && params.app_id === 'org.gnome.gedit') {
      running.add('gedit');
      return ok({ lease_id: 'lease-' + seq++, app: { app_id: 'gedit', name: 'Gedit', pid: 9 } });
    }
    ok({ lease_id: 'lease-' + seq++ });
  `);
  const open = (app: string, running?: boolean) =>
    withDriver(sup, d => d.open(app, { sessionKey: `s:${app}`, ...(running !== undefined ? { running } : {}) }));
  const openFails = (app: string) => withDriver(sup, d => Effect.flip(d.open(app, { sessionKey: `s:${app}` })));

  await open('com.example.running');
  await open('com.example.notes');
  const before = readFileSync(starts + '.lists', 'utf8');
  await open('org.gnome.gedit', false);
  assert.equal(readFileSync(starts + '.lists', 'utf8'), before);
  assert.equal((await openFails('com.apple.Terminal')).code, 'blocked_app', 'structured refusals pass through');
  assert.match((await openFails('com.example.never')).message, /com\.example\.never is not running/);
  assert.deepEqual(
    jsonLines(starts).map((p) => [p.app_id, p.launch_if_closed ?? false]),
    [
      ['com.example.running', false],
      ['com.example.notes', true],
      ['org.gnome.gedit', true],
      ['com.apple.Terminal', true],
      ['com.example.never', true],
    ],
  );
  assert.deepEqual(
    sup.activeLeases().map((l) => l.bundleId).sort(),
    ['com.example.notes', 'com.example.running', 'org.gnome.gedit'],
    'the lease on the app that never started was dropped',
  );
  assert.equal(await sup.stopAllLeases('gedit'), 1);
});

test('canonical Rust ObserveResponse elements[] parsing and stale-ref snapshot pinning in makeHelperDriver', async (t) => {
  const actLog = join(tempDir(t), 'acts.jsonl');
  const { sup } = startHelper(t, 'let snapSeq = 0;', `
    if (method === 'start') return ok({ lease_id: 'lease-rust', generation: 7 });
    if (method === 'observe') {
      snapSeq++;
      return ok({
        snapshot_id: 'snap-rust-' + snapSeq, lease_id: 'lease-rust', generation: 7, window_id: 42, title: 'Notes',
        output_mode: snapSeq === 2 ? 'diff' : 'full',
        tree_markdown: '[1] button "Save"',
        elements: [{
          element_id: 1, element_token: 'el-1-tok-' + snapSeq, role: 'AXButton', label: 'Save', depth: 2, value: 'ready',
          flags: ['enabled'], verbs: ['click', 'hover', 'secondary_action'], secondary_actions: ['AXShowMenu'],
          shortcut: 'Super_L+S', sensitive: false, secure: false, bounds: { x: 10, y: 20, width: 80, height: 24 },
        }],
      });
    }
    if (method !== 'act') return ok({});
    fs.appendFileSync(${JSON.stringify(actLog)}, JSON.stringify(params) + '\\n');
    ok({ effect: 'suspected_noop', summary: 'no readback change' });
  `);
  const app = 'com.apple.Notes', meta = { sessionKey: 's1' };
  const read = () => withDriver(sup, d => d.read(app, 'window', meta));

  const tree1 = await read();
  assert.equal(tree1.snapshotId, 'snap-rust-1');
  const node = tree1.nodes[0]!;
  assert.deepEqual([node.depth, node.value, node.verbs, node.secondaryActions, node.shortcut, node.pin?.elementToken],
    [2, 'ready', ['click', 'hover', 'secondary_action'], ['AXShowMenu'], 'Super_L+S', 'el-1-tok-1']);
  const tree2 = await read();
  assert.equal(tree2.snapshotId, 'snap-rust-2');
  assert.equal(tree2.outputMode, 'diff');

  // A point drag from snapshot 2 to a pin of snapshot 1 fails closed before dispatch.
  const mixed = await withDriver(sup, d => Effect.flip(d.act(app, {
    verb: 'drag', point: { x: 20, y: 20 }, toNode: '1', toPin: node.pin!,
    snapshotPin: { leaseId: tree2.leaseId!, snapshotId: tree2.snapshotId!, generation: tree2.generation },
  }, meta)));
  assert.equal(mixed.code, 'stale_snapshot');

  // Acting with tree1's pin sends snapshot 1 and its token, never the newer snapshot.
  for (const step of [
    { verb: 'secondary_action', actionName: 'AXShowMenu' }, { verb: 'check', value: 'on' }, { verb: 'expand' }, { verb: 'collapse' },
  ] as const) {
    assert.equal((await withDriver(sup, d => d.act(app, { ...step, node: '1', pin: node.pin! }, meta))).effect, 'suspected_noop');
  }
  const target = { element_id: 1, element_token: 'el-1-tok-1' };
  assert.deepEqual(jsonLines(actLog).map((act) => [act.snapshot_id, act.kind]), [
    { action: 'secondary_action', target, action_name: 'AXShowMenu' },
    { action: 'set_checked', target, checked: true },
    { action: 'set_expanded', target, expanded: true },
    { action: 'set_expanded', target, expanded: false },
  ].map((kind) => ['snap-rust-1', kind]));
});

test('a settable flag does not turn option selection into a text edit', () => {
  const element = { elementId: 7, elementToken: 'route' };
  const target = { element_id: 7, element_token: 'route' };
  const field = { nodeFlags: ['settable'], value: 'Canal' };
  assert.deepEqual(buildActionKind({ verb: 'select', ...field }, element), { action: 'select_option', target, value: 'Canal' });
  assert.deepEqual(buildActionKind({ verb: 'type', ...field }, element), { action: 'set_value', target, value: 'Canal' });
});

test('buildActionKind combines press modifiers into press_key chord without duplication', () => {
  for (const [value, modifiers, chord] of [
    ['PageDown', ['ctrl'], 'ctrl+PageDown'],
    ['ctrl+PageDown', ['ctrl'], 'ctrl+PageDown'],
    ['PageDown', ['control', 'cmd'], 'ctrl+cmd+PageDown'],
    ['PageDown', ['cmd', 'alt'], 'cmd+alt+PageDown'],
  ] as const) assert.deepEqual(buildActionKind({ verb: 'press', value, modifiers }), { action: 'press_key', chord });
});

test('supervisor forwards whole on observe, parses image dims, and hands off same-chat foreground cleanly', async (t) => {
  const { sup: supervisor } = startHelper(t, `
    const seen = [];
    let leaseSeq = 0;
  `, `
    seen.push({ method, params });
    if (method === 'start') return ok({ lease_id: 'lease-' + (++leaseSeq), generation: 1, window_id: 10 });
    if (method === 'observe') return ok({
      lease_id: params.lease_id, generation: 1, snapshot_id: 'snap-1', window_id: 10,
      title: params.whole ? 'Whole Window' : 'Default Window', bounds: { x: 0, y: 0, width: 400, height: 300 },
      scale_x: 0.5, scale_y: 0.5, image_width: 800, image_height: 600, output_mode: 'full', elements: [],
    });
    if (method === 'foreground') return ok({ lease_id: params.lease_id, foreground_id: 'fg-' + params.lease_id });
    ok({ seen });
  `);
  const tree = await withDriver(supervisor, d => d.read('org.example.calc', 'window', { sessionKey: 'sess:org.example.calc', whole: true }));
  assert.equal(tree.title, 'Whole Window');
  assert.equal(tree.imageWidth, 800);
  assert.equal(tree.imageHeight, 600);

  await supervisor.beginForeground({
    targetApp: 'Calc',
    bundleId: 'org.example.calc',
    sessionKey: 'sess:org.example.calc',
    windowId: '9007199254740993',
  });
  await supervisor.beginForeground({ targetApp: 'Calendar', bundleId: 'org.example.cal', sessionKey: 'sess:org.example.cal' });
  const health = (await supervisor.request('health', {})) as {
    seen: { method: string; params: Record<string, Json> }[];
  };
  const methods = health.seen.map((s) => s.method);
  const firstFg = methods.indexOf('foreground');
  const endFg = methods.indexOf('end_foreground', firstFg + 1);
  const secondFg = methods.indexOf('foreground', endFg + 1);
  assert.ok(firstFg >= 0 && endFg > firstFg && secondFg > endFg, `expected end_foreground handoff: ${methods}`);
  assert.equal(health.seen[firstFg]?.params.window_id, '9007199254740993');
  assert.equal(health.seen[secondFg]?.params.window_id, undefined);
  assert.equal(health.seen.find((call) => call.method === 'observe')?.params.whole, true);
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

  const mac = helperEnv('darwin', { DISPLAY: ':99', OPENAI_API_KEY: 'sk-secret' });
  assert.equal(mac.DISPLAY, undefined);
  assert.equal(mac.OPENAI_API_KEY, undefined);
});

test('supervisor recovers stale lease after app relaunch on windows/observe/foreground and fails closed on act', async (t) => {
  const { sup: supervisor } = startHelper(t, `
    const seen = [];
    let leaseSeq = 0, liveLease = null;
  `, `
    seen.push({ method, params });
    if (method === 'start') {
      liveLease = 'lease-' + (++leaseSeq);
      return ok({ lease_id: liveLease, generation: leaseSeq, window_id: 100 + leaseSeq });
    }
    if (method === 'health') {
      if (params.simulate_relaunch) liveLease = 'expired';
      return ok({ seen });
    }
    if (method === 'act') return ok({ effect: 'refused', code: 'app_identity_changed', reason: 'application code identity changed since lease started', elapsed_ms: 1 });
    if (!['windows', 'observe', 'foreground'].includes(method)) return ok({ ok: true });
    if (params.lease_id !== liveLease) return fail({ code: 'app_identity_changed', message: 'target process exited or relaunched' });
    if (method === 'foreground') return ok({ lease_id: params.lease_id, foreground_id: 'fg-' + params.lease_id });
    const window = { window_id: 100 + leaseSeq, title: 'DemoApp #' + leaseSeq, bounds: { x: 120, y: 60, width: 1440, height: 900 } };
    ok(method === 'windows' ? [{ ...window, focused: true, selectable: true, minimized: false }] : {
      ...window, lease_id: params.lease_id, generation: leaseSeq, snapshot_id: 'snap-' + leaseSeq,
      scale_x: 1, scale_y: 1, output_mode: 'full', elements: [],
    });
  `);
  const relaunch = () => supervisor.request('health', { simulate_relaunch: true });
  const target = { targetApp: 'demoapp-89f788f667d230f0', sessionKey: 'conv:1:demoapp-89f788f667d230f0' };
  const observe = async () => {
    const seen = (await supervisor.observe({ ...target, ensureLease: true })) as { lease_id: string; title: string };
    return [seen.lease_id, seen.title];
  };
  assert.deepEqual(await observe(), ['lease-1', 'DemoApp #1']);

  // After each relaunch, windows(), observe() and beginForeground() drop the stale lease and start the next one.
  await relaunch();
  assert.deepEqual((await supervisor.windows(target)).map((w) => w.title), ['DemoApp #2']);
  await relaunch();
  assert.deepEqual(await observe(), ['lease-3', 'DemoApp #3']);
  await relaunch();
  assert.equal((await supervisor.beginForeground({ ...target, action: 'focus' })).active, true);

  // act() fails closed without retrying, and clears the stale lease so the next observe() attaches cleanly.
  await relaunch();
  const actReceipt = await supervisor.act({
    ...target,
    params: { snapshot_id: 'snap-3', kind: { action: 'click', target: { kind: 'point', x: 10, y: 10 } } },
  });
  assert.equal(actReceipt.effect, 'refused');
  assert.equal(actReceipt.code, 'app_identity_changed');
  assert.equal(supervisor.activeLeases().length, 0);
  assert.deepEqual(await observe(), ['lease-5', 'DemoApp #5']);

  const health = (await supervisor.request('health', {})) as {
    seen: { method: string; params: Record<string, Json> }[];
  };
  const actCalls = health.seen.filter((s) => s.method === 'act');
  assert.equal(actCalls.length, 1, 'act must never auto-retry on app_identity_changed');
  const retryObs3 = health.seen.find((s) => s.method === 'observe' && s.params.lease_id === 'lease-3');
  assert.equal(retryObs3?.params.disable_diffing, true);
});

function foregroundLogSupervisor(t: TestContext, requestTimeoutMs?: number) {
  const { sup, clock } = startHelper(t, `
    const log = [];
    let leaseSeq = 0, holdNext = false, failNext = false, endNext = false, held;
  `, `
    if (method !== 'status' && method !== 'health') log.push({ method, params });
    if (method === 'status') {
      if (params.hold_next) holdNext = true;
      if (params.end_next) endNext = true;
      if (params.fail_next) failNext = true;
      if (params.release && held) { send(held); held = undefined; }
      if (params.emit) send(params.emit);
      return ok({ log });
    }
    if (method === 'start') return ok({ lease_id: 'lease-' + (++leaseSeq) });
    if (method === 'stop' && failNext) return fail({ code: 'busy', message: 'busy' });
    if (method === 'foreground') {
      const result = { foreground_id: 'fg-' + params.lease_id, lease_id: params.lease_id, active: true };
      if (endNext) send({ type: 'event', event: 'foreground_ended', foreground_id: result.foreground_id, reason: 'escape' });
      if (holdNext) { holdNext = false; held = { request_id, ok: true, result }; return; }
      if (failNext) { failNext = false; return fail({ code: 'foreground_busy', message: 'busy' }); }
      return ok(result);
    }
    ok({});
  `, requestTimeoutMs !== undefined ? { requestTimeoutMs } : {});
  const status = async (params: { readonly [key: string]: Json } = {}) =>
    ((await sup.request('status', params)) as { log: { method: string; params: Record<string, Json> }[] }).log;
  const ends = async () => (await status()).filter((e) => e.method === 'end_foreground').map((e) => e.params);
  return { sup, clock, status, ends };
}

test('foreground: bounded default duration, no unscoped end, and begin/end never clobber each other', async (t) => {
  const { sup, status, ends } = foregroundLogSupervisor(t);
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
  await sup.stopLease('lease-1');
  assert.equal(sup.foregroundState, null, 'an acknowledged stop retires the grant even without a push');
});

test('a delayed foreground reply cannot revive a grant that already ended', async t => {
  const { sup, status } = foregroundLogSupervisor(t);
  const options = { targetApp: 'Alpha', sessionKey: 'client:alpha' };
  await status({ end_next: true });
  await assert.rejects(sup.beginForeground(options), /revoked|stopped/);
  assert.equal(sup.foregroundState, null);
});

test('only the workspace holding foreground may hand it off or end it', async t => {
  const { sup, ends } = foregroundLogSupervisor(t);
  await sup.beginForeground({ owner: 'one', targetApp: 'Alpha', sessionKey: 'one:alpha' });
  await sup.endForeground('two');
  await assert.rejects(sup.beginForeground({ owner: 'two', targetApp: 'Beta', sessionKey: 'two:beta' }), /another session/);
  assert.deepEqual(await ends(), []);
  await sup.beginForeground({ owner: 'one', targetApp: 'Beta', sessionKey: 'one:beta' });
  assert.equal((await ends()).length, 1);
  await sup.endForeground('one');
  assert.equal((await ends()).length, 2);
});

test('failed stop explicitly releases the exact foreground grant', async (t) => {
  const { sup, status, ends } = foregroundLogSupervisor(t);
  await sup.beginForeground({ targetApp: 'Alpha', sessionKey: 'c1:alpha' });
  await status({ fail_next: true });
  assert.equal(await sup.stopLease('lease-1'), false);
  assert.equal(sup.activeLeases().length, 1);
  await assert.rejects(sup.beginForeground({ targetApp: 'Alpha', sessionKey: 'c1:alpha' }), /not yet confirmed/);
  assert.equal(sup.foregroundState, null);
  assert.deepEqual(await ends(), [{ lease_id: 'lease-1', foreground_id: 'fg-lease-1' }]);
});

test('lease_stopped for another session on the same app keeps the live foreground (TEAR-05)', async (t) => {
  const { sup, status } = foregroundLogSupervisor(t);
  await sup.startLease({ targetApp: 'Alpha', bundleId: 'com.test.alpha', sessionKey: 'c1:alpha' });
  await sup.beginForeground({ targetApp: 'Alpha', bundleId: 'com.test.alpha', sessionKey: 'c2:alpha' });
  await status({ emit: { type: 'event', event: 'lease_stopped', lease_id: 'lease-1', reason: 'user_stop' } });
  assert.equal(sup.foregroundState?.active, true);
  await status({ emit: { type: 'event', event: 'lease_stopped', lease_id: 'lease-2', reason: 'user_stop' } });
  assert.equal(sup.foregroundState, null);
});

test('late foreground cleanup spares the held grant and survives a failed retry (TEAR-06, TEAR-07)', async (t) => {
  const { sup, clock, status, ends } = foregroundLogSupervisor(t, 50);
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
  // The sleeping child inherits stdout and outlives the helper.
  const { sup } = startHelper(t, `require('node:child_process').spawn('sleep', ['3'], { stdio: ['ignore', 'inherit', 'inherit'] });`, 'ok({});');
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
