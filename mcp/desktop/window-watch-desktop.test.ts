// Hosted X11 and WinForms desktops. Run with the release COMPUTAH_BIN and real native fixtures.
import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { once } from 'node:events';
import { existsSync, mkdtempSync, readdirSync, readFileSync } from 'node:fs';
import { connect } from 'node:net';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { createInterface } from 'node:readline';
import type { Readable, Writable } from 'node:stream';
import { test, type TestContext } from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { Effect } from 'effect';
import { handle } from '../src/domain/agent-mcp.ts';
import { HelperSupervisor } from '../src/features/computer-use/supervisor.ts';
import { createComputerMcpServer } from '../src/host/computer-use-mcp.ts';

const windows = process.platform === 'win32';
const bin = process.env.COMPUTAH_BIN!;
const fixtures = resolve(import.meta.dirname, '../../tests/fixtures');
const exe = join(fixtures, 'windows/build/ComputahFixture.exe');
const hz = windows ? 10_000_000 : Number(execFileSync('getconf', ['CLK_TCK']));
const expected = windows ? ['computah-frame-watch', 'computah-watch', 'computah-winevent'] :
  ['computah-watch', 'computah-x11-wa']; // Linux comm truncates at 15 bytes.

function stats(pid: number) {
  let ticks: number, names: string[];
  if (windows) {
    const [cpu, ...threads] = execFileSync(exe, ['stats', String(pid)], { encoding: 'utf8' }).split(/\r?\n/);
    ticks = Number(cpu);
    names = threads;
  } else {
    const dir = '/proc/' + pid;
    const fields = readFileSync(dir + '/stat', 'utf8').split(' ');
    ticks = Number(fields[13]) + Number(fields[14]);
    names = readdirSync(dir + '/task').flatMap(id => {
      try { return [readFileSync(join(dir, 'task', id, 'comm'), 'utf8').trim()]; }
      catch (e) { if ((e as NodeJS.ErrnoException).code === 'ENOENT') return []; throw e; }
    });
  }
  assert.ok(Number.isFinite(ticks));
  return { ticks, at: performance.now(), workers: names.filter(n => expected.includes(n)).sort() };
}

async function idle(pid: number, watched: boolean) {
  await delay(300);
  const before = stats(pid);
  assert.deepEqual(before.workers, watched ? expected : []);
  await delay(1500);
  const after = stats(pid);
  assert.deepEqual(after.workers, before.workers);
  return (after.ticks - before.ticks) * 100_000 / (hz * (after.at - before.at));
}

function client(input: Readable, output: Writable, onChange?: (kind: string) => void) {
  const lines = createInterface({ input })[Symbol.asyncIterator]();
  let seq = 0;
  return async (method: string, params: object) => {
    const request_id = String(++seq);
    output.write(JSON.stringify({ request_id, method, params }) + '\n');
    for (;;) {
      const line = await lines.next();
      assert.ok(!line.done, 'daemon exited during ' + method);
      const msg = JSON.parse(line.value);
      if (msg.type === 'event') {
        if (msg.event === 'window_changed') {
          assert.ok(onChange, 'event leaked to sibling');
          onChange(msg.change);
        }
        continue;
      }
      assert.equal(msg.request_id, request_id);
      assert.ok(msg.ok, JSON.stringify(msg.error));
      return msg.result;
    }
  };
}

async function subscribe(call: ReturnType<typeof client>, pid: number) {
  const lease = await call('start', { pid, session_id: 'watch-test' });
  assert.equal(lease.app.pid, pid);
  const params = { lease_id: lease.lease_id };
  const wins = await call('windows', params);
  const win = wins.find((w: { title: string }) => w.title === 'Watch Document');
  assert.ok(win, JSON.stringify(wins));
  assert.equal(await call('watch', { ...params, window_id: win.window_id }), true);
}

async function disconnect(t: TestContext, pid: number, send: (cmd: string) => Promise<void>) {
  const path = join(mkdtempSync(join(tmpdir(), 'watch-')), 'driver.sock');
  const driver = spawn(bin, windows ? ['--no-shared-daemon'] : ['--serve-socket', path],
    { stdio: ['pipe', 'pipe', 'inherit'] });
  t.after(() => { driver.kill(); });
  if (!windows) {
    for (let i = 0; !existsSync(path) && i < 100; i++) await delay(25);
    assert.ok(existsSync(path));
  }
  const owner = windows ? undefined : connect(path);
  const sibling = windows ? undefined : connect(path);
  t.after(() => { owner?.destroy(); sibling?.destroy(); });
  const events = new Set<string>();
  const call = client(owner ?? driver.stdout, owner ?? driver.stdin, kind => events.add(kind));
  await subscribe(call, pid);
  assert.deepEqual(stats(driver.pid!).workers, expected);
  // Prove the connection receives pushes before dropping it with a live watch.
  await send('title');
  await delay(200);
  await call('health', {});
  assert.ok(events.has('title'), 'owner missed title before disconnect');
  if (owner && sibling) {
    const health = client(sibling, sibling);
    assert.equal((await health('health', {})).active_leases, 1);
    owner.destroy();
    // The daemon joins observers before releasing the lease. Wait for both.
    for (let i = 0; i < 80; i++) {
      if (!(await health('health', {})).active_leases && !stats(driver.pid!).workers.length) break;
      await delay(25);
    }
    assert.equal((await health('health', {})).active_leases, 0);
    assert.deepEqual(stats(driver.pid!).workers, []);
    sibling.destroy();
    driver.kill();
  } else {
    // Windows has a dedicated stdio driver per client. Drop stdin with the watch still armed.
    const exited = once(driver, 'exit', { signal: AbortSignal.timeout(5000) });
    driver.stdin.end();
    assert.deepEqual(await exited, [0, null]);
  }
  await send('restore');
}

test('native window events reach a waiting agent', { timeout: 120_000 }, async t => {
  assert.ok(bin && existsSync(bin));
  assert.ok(windows || process.platform === 'linux');
  const kinds = ['frame', 'title', 'bounds', 'focus', 'modal', 'closed'];
  const samples = new Map(kinds.map(kind => [kind, [] as number[]]));
  for (let n = 1; n <= 6; n++) {
    await t.test('desktop ' + n, { timeout: 20_000 }, async t => {
      const child = spawn(windows ? exe : '/usr/bin/python3',
        windows ? ['watch'] : [join(fixtures, 'linux/fixture.py'), 'watch'], { stdio: ['pipe', 'pipe', 'inherit'] });
      t.after(() => { child.stdin.end(); child.kill(); });
      const lines = createInterface({ input: child.stdout });
      const marks = new Set<string>();
      lines.on('line', name => {
        marks.add(name);
        lines.emit('mark-' + name);
      });
      const send = async (cmd: string, ack = cmd) => {
        const done = once(lines, 'mark-' + ack, { signal: AbortSignal.timeout(3000) });
        child.stdin.write(cmd + '\n');
        await done;
      };
      await once(lines, 'mark-READY', { signal: AbortSignal.timeout(5000) });
      await send('check', 'active');
      if (n === 1) await disconnect(t, child.pid!, send);
      const times = new Map<string, number>();
      const helper = new HelperSupervisor({
        command: bin, args: ['--no-shared-daemon'],
        onHelperEvent: e => {
          if (e.event === 'window_changed' && e.change && !times.has(e.change)) times.set(e.change, performance.now());
        },
      });
      const server = await createComputerMcpServer({ supervisor: helper, allowedApps: ['ComputahFixture'] });
      t.after(() => server.close());
      let id = 0;
      await Effect.runPromise(handle(server.target, 'watch', 'initialize', {}, ++id));
      const run = async (code: string) => {
        const result = await Effect.runPromise(handle(server.target, 'watch', 'tools/call', {
          name: 'repl', arguments: { code: 'const app = computer.getApp("ComputahFixture"); ' + code },
        }, ++id)) as { content: { text: string }[]; isError?: boolean };
        const text = result.content.map(item => item.text).join('\n');
        assert.ok(!result.isError, text);
        return text;
      };
      await run('store("id",(await app.listWindows()).find(w=>w.title==="Watch Document").id)');
      const watch = async () => assert.match(await run('return await app.watch({windowId:load("id")})'), /Watching window/);
      await watch();
      assert.deepEqual(stats(helper.pid!).workers, expected);
      assert.match(await run('return await app.unwatch()'), /Stopped watching/);
      const before = await idle(helper.pid!, false);
      await watch();
      const after = await idle(helper.pid!, true);
      t.diagnostic('driver idle % of one core unwatched ' + before.toFixed(3) + ' watched ' + after.toFixed(3));
      assert.equal(await run('return await app.changes({timeoutMs:350})'), '[]');
      await send('other');
      assert.equal(await run('return await app.changes({timeoutMs:250})'), '[]', 'sibling window leaked changes');
      for (const name of kinds) {
        if (name === 'closed') await send('dismiss');
        await delay(250);
        await run('return await app.changes()');
        if (name === 'focus') {
          await send('check', 'active');
          assert.ok(!marks.has('lost'), 'bystander lost focus before deliberate activation');
        }
        times.clear();
        const waiting = run(`for (let i=0;i<8;i++) {
          const changes = await app.changes({windowId:load("id"), timeoutMs:500});
          if (changes.includes("${name}") || changes.includes("unavailable")) return changes;
        } return [];`).then(text => ({ text, at: performance.now() }));
        await delay(50);
        // X11 can notify the driver before GTK dispatches either activation callback.
        // Require both independent witnesses, keeping them out of the timed agent path.
        const witnesses = name === 'focus' ? ['lost', 'focused'].map(mark =>
          once(lines, 'mark-' + mark, { signal: AbortSignal.timeout(1500) })) : [];
        // One monotonic clock for both ends. Include the pipe hop to the UI thread
        // rather than subtracting the fixture's wall clock from the Node clock.
        const start = performance.now();
        const [result] = await Promise.all([waiting, send(name), ...witnesses]);
        assert.ok(JSON.parse(result.text).includes(name), name + ' missing: ' + result.text);
        const push = times.get(name)! - start, agent = result.at - start;
        t.diagnostic(name + ' push ' + push.toFixed(3) + ' ms agent ' + agent.toFixed(3) + ' ms');
        assert.ok(push >= 0 && agent >= push && agent < 150, name + ' ' + agent + ' ms');
        if (name === 'focus') assert.ok(marks.has('lost'), 'fixture did not change focus');
        samples.get(name)!.push(agent);
      }
      assert.deepEqual(stats(helper.pid!).workers, []);
    });
  }
  for (const [kind, values] of samples) {
    assert.equal(values.length, 6, kind + ' incomplete');
    values.sort((a, b) => a - b);
    const median = (values[2] + values[3]) / 2;
    t.diagnostic(kind + ' agent median ' + median.toFixed(3) + ' ms, range ' + values[0].toFixed(3) + '–' + values[5].toFixed(3));
    assert.ok(median <= 100, kind + ' median exceeded 100 ms');
  }
});

// Hide just before the next frame sample. A transient failure during teardown must
// not mask destruction, but a permanently hidden window must still end the watch.
if (windows) test('distinguish a closing HWND from a hidden one', { timeout: 20_000 }, async t => {
  for (const action of ['closing', 'closing', 'closing', 'hide']) {
    await t.test(action, async t => {
      const child = spawn(exe, ['watch'], { stdio: ['pipe', 'pipe', 'inherit'] });
      t.after(() => { child.kill(); });
      const lines = createInterface({ input: child.stdout });
      lines.on('line', line => { if (line === 'READY') lines.emit('ready'); });
      await once(lines, 'ready', { signal: AbortSignal.timeout(5000) });
      const driver = spawn(bin, ['--no-shared-daemon'], { stdio: ['pipe', 'pipe', 'inherit'] });
      t.after(() => { driver.kill(); });
      const events: string[] = [];
      const call = client(driver.stdout, driver.stdin, kind => events.push(kind));
      await subscribe(call, child.pid!);
      await delay(45);
      child.stdin.write(action + '\n');
      await delay(300);
      await call('health', {});
      assert.deepEqual(events.filter(k => ['closed', 'unavailable'].includes(k)),
        [action === 'closing' ? 'closed' : 'unavailable']);
      assert.deepEqual(stats(driver.pid!).workers, []);
    });
  }
});
