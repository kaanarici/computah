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
import { handle } from '../domain/agent-mcp.ts';
import { HelperSupervisor } from '../features/computer-use/supervisor.ts';
import { createComputerMcpServer } from './computer-use-mcp.ts';

const windows = process.platform === 'win32';
const bin = process.env.COMPUTAH_BIN!;
const fixtures = resolve(import.meta.dirname, '../../../tests/fixtures');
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

function client(input: Readable, output: Writable, sibling = false) {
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
        assert.ok(!sibling || msg.event !== 'window_changed', 'event leaked to sibling');
        continue;
      }
      assert.equal(msg.request_id, request_id);
      assert.ok(msg.ok, JSON.stringify(msg.error));
      return msg.result;
    }
  };
}

async function disconnect(t: TestContext, pid: number) {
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
  const call = client(owner ?? driver.stdout, owner ?? driver.stdin);
  const lease = await call('start', { pid, session_id: 'watch-test' });
  assert.equal(lease.app.pid, pid);
  const params = { lease_id: lease.lease_id };
  const wins = await call('windows', params);
  const win = wins.find((w: { title: string }) => w.title === 'Watch Document');
  assert.ok(win, JSON.stringify(wins));
  assert.equal(await call('watch', { ...params, window_id: win.window_id }), true);
  assert.deepEqual(stats(driver.pid!).workers, expected);
  if (owner && sibling) {
    const health = client(sibling, sibling, true);
    assert.equal((await health('health', {})).active_leases, 1);
    owner.destroy();
    for (let i = 0; i < 80 && stats(driver.pid!).workers.length; i++) await delay(25);
    assert.deepEqual(stats(driver.pid!).workers, []);
    assert.equal((await health('health', {})).active_leases, 0);
    sibling.destroy();
    driver.kill();
  } else {
    // Windows has a dedicated stdio driver per client. Drop stdin with the watch still armed.
    const exited = once(driver, 'exit', { signal: AbortSignal.timeout(5000) });
    driver.stdin.end();
    assert.deepEqual(await exited, [0, null]);
  }
}

test('native window events reach a waiting agent', { timeout: 120_000 }, async t => {
  assert.ok(bin && existsSync(bin));
  assert.ok(windows || process.platform === 'linux');
  for (let n = 1; n <= 6; n++) {
    await t.test('desktop ' + n, { timeout: 20_000 }, async t => {
      const child = spawn(windows ? exe : '/usr/bin/python3',
        windows ? ['watch'] : [join(fixtures, 'linux/fixture.py'), 'watch'], { stdio: ['pipe', 'pipe', 'inherit'] });
      t.after(() => { child.stdin.end(); child.kill(); });
      const lines = createInterface({ input: child.stdout });
      const marks = new Map<string, number>();
      lines.on('line', line => {
        const [name, ms] = line.split(' ');
        marks.set(name, Number(ms));
        lines.emit('mark-' + name);
      });
      const send = async (cmd: string, ack = cmd) => {
        const done = once(lines, 'mark-' + ack, { signal: AbortSignal.timeout(3000) });
        child.stdin.write(cmd + '\n');
        await done;
      };
      await once(lines, 'mark-READY', { signal: AbortSignal.timeout(5000) });
      await send('check', 'active');
      if (n === 1) await disconnect(t, child.pid!);
      const times = new Map<string, number>();
      const helper = new HelperSupervisor({
        command: bin, args: ['--no-shared-daemon'],
        onHelperEvent: e => {
          if (e.event === 'window_changed' && e.change && !times.has(e.change)) times.set(e.change, Date.now());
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
      for (const name of ['frame', 'title', 'bounds', 'focus', 'modal', 'closed']) {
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
        } return [];`).then(text => ({ text, at: Date.now() }));
        await delay(50);
        await send(name);
        const result = await waiting;
        assert.ok(JSON.parse(result.text).includes(name), name + ' missing: ' + result.text);
        const start = marks.get(name)!;
        const push = times.get(name)! - start, agent = result.at - start;
        t.diagnostic(name + ' push ' + push + ' ms agent ' + agent + ' ms');
        assert.ok(push >= 0 && agent >= push && agent < 150, name + ' ' + agent + ' ms');
        if (name === 'focus') assert.ok(marks.has('lost'), 'fixture did not change focus');
      }
      assert.deepEqual(stats(helper.pid!).workers, []);
    });
  }
});
