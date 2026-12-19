// Run only on an isolated hosted desktop. One REPL call per agent turn, with
// the same reactive policy on both revisions. Fixture output is an oracle only.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { appendFileSync, readFileSync } from 'node:fs';
import { createHash } from 'node:crypto';
import { join, resolve } from 'node:path';
import { createInterface } from 'node:readline';
import { Effect } from 'effect';

assert.equal(process.env.GITHUB_ACTIONS, 'true', 'requires a hosted test desktop');
const os = process.platform;
const root = resolve(import.meta.dirname, '../tests/fixtures');
const [program, ...args] = {
  darwin: [join(root, 'macos/build/ComputahFixture.app/Contents/MacOS/ComputahFixture')],
  linux: ['/usr/bin/python3', join(root, 'linux/fixture.py')],
  win32: [join(root, 'windows/build/ComputahFixture.exe')],
}[os];
const builds = {};
for (const side of ['before', 'after']) {
  const source = side === 'before' ? './.before/mcp/src/' : './src/';
  const { HelperSupervisor } = await import(source + 'features/computer-use/supervisor.ts');
  const { createComputerMcpServer } = await import(source + 'host/computer-use-mcp.ts');
  const { handle } = await import(source + 'domain/agent-mcp.ts');
  const bin = join(process.env.CARGO_TARGET_DIR, 'release',
    (side === 'before' ? 'computah-before' : 'computah') + (os === 'win32' ? '.exe' : ''));
  const sha = createHash('sha256').update(readFileSync(bin)).digest('hex');
  builds[side] = { HelperSupervisor, createComputerMcpServer, handle, bin, sha };
}
assert.notEqual(builds.before.sha, builds.after.sha, 'identical executables');

async function trial(row) {
  const { side, task, explicit } = row;
  const { HelperSupervisor, createComputerMcpServer, handle, bin } = builds[side];
  const fixture = spawn(program, [...args, 'settle', task], { stdio: ['ignore', 'pipe', 'inherit'] });
  const exit = once(fixture, 'exit');
  const lines = createInterface({ input: fixture.stdout });
  const marks = [];
  lines.on('line', name => marks.push({ name, at: performance.now() }));
  const supervisor = new HelperSupervisor({ command: bin, args: ['--no-shared-daemon'] });
  let server;
  try {
    const [ready] = await once(lines, 'line', { signal: AbortSignal.timeout(8000) });
    assert.equal(ready, 'READY');
    server = await createComputerMcpServer({ supervisor, allowedApps: ['ComputahFixture'] });
    let id = 0;
    const rpc = (method, params) => Effect.runPromise(handle(server.target, 'settle', method, params, ++id));
    await rpc('initialize', {});
    const run = async code => {
      const result = await rpc('tools/call', { name: 'repl', arguments: {
        code: 'const app = computer.getApp("ComputahFixture"); ' + code,
      } });
      const text = result.content.map(item => item.text).join('\n');
      row.calls.push({ code, text, bytes: Buffer.byteLength(text) });
      assert.ok(!result.isError, text);
      return text;
    };
    const start = performance.now();
    const action = await run(`
      const [btn] = await app.find({label:"Fetch"});
      ${explicit ? 'await app.watch({windowId:(await app.listWindows())[0].id});' : ''}
      return await app.click(btn, {readback:"${task === 'list' ? 'diff' : 'none'}"});
    `);
    const returned = performance.now();
    row.actionMs = returned - start;
    const click = marks.find(m => m.name === 'CLICK');
    const final = task === 'list' ? 'Record 6' : 'DIALOG';
    const seen = marks.find(m => m.name === final);
    row.witnessMs = click && seen ? seen.at - click.at : null;
    row.atReturn = marks.map(m => m.name);
    let observed = action;
    if (task === 'list' && !action.includes(final)) {
      observed = await run('return (await app.waitFor("Record 6", {timeoutMs:2000})).text');
    }
    if (task === 'dialog' && !/\bmodal\b/.test(action)) {
      observed = await run(os === 'darwin'
        ? 'await app.wait(550); return await app.read("sheet")'
        : 'await app.wait(550); return (await app.listWindows()).map(w=>w.title)');
    }
    row.ms = performance.now() - start;
    row.roundTrips = row.calls.length;
    row.waits = row.calls.filter(c => /app\.wait(For)?\(/.test(c.code)).length;
    row.bytes = row.calls.reduce((sum, c) => sum + c.bytes, 0);
    assert.equal(marks.filter(m => m.name === 'CLICK').length, 1, 'input missing or replayed');
    if (task === 'busy') {
      assert.match(action, /UI settle timed out after 1[5-9]\d\d ms .*title/);
      assert.ok(returned - click.at < 2500, 'cap exceeded');
      assert.ok(row.atReturn.filter(x => x === 'TICK').length >= 20, 'animation missing');
      assert.ok(returned - marks.at(-1).at < 150, 'animation stopped before receipt');
    } else {
      if (task === 'list') {
        for (let i = 1; i <= 6; i++) assert.ok(observed.includes('Record ' + i), observed);
      } else {
        assert.match(observed, /\bmodal\b|Review/);
      }
      assert.ok(marks.some(m => m.name === final), 'missing fixture witness');
      if (side === 'after') {
        assert.ok(seen && seen.at <= returned, 'receipt preceded final UI update');
        assert.ok(row.witnessMs >= (task === 'dialog' ? 390 : 620), 'fixture fired early');
        assert.match(action, task === 'dialog' ? /UI quiet \([^)]*modal/ : /UI quiet \([^)]*frame/);
        assert.equal(row.waits, 0, 'required a recovery turn');
      }
    }
    if (explicit) {
      assert.match(await run('return await app.changes()'), /modal/, 'action consumed the explicit watch');
      await run('return await app.unwatch()');
    }
    row.pass = true;
  } finally {
    await server?.close();
    fixture.kill('SIGKILL');
    await exit;
  }
}

async function record(task, side, index, explicit = false) {
  const row = { os, side, task, index, explicit, bin: builds[side].sha,
    head: process.env.GITHUB_SHA, base: process.env.BASE, calls: [], pass: false };
  const watchdog = setTimeout(() => {
    console.error('Workflow hung', { os, task, side, index });
    process.exit(1);
  }, 15000);
  try {
    await trial(row);
  } catch (err) {
    row.error = String(err.stack);
    console.error(row);
    process.exitCode = 1;
  } finally {
    clearTimeout(watchdog);
    appendFileSync('settle.jsonl', JSON.stringify(row) + '\n');
    const { ms, roundTrips, waits, bytes, witnessMs, pass } = row;
    console.log('SAMPLE', JSON.stringify({ os, task, side, index, ms, roundTrips, waits, bytes, witnessMs, pass }));
  }
}

await record('busy', 'after', 0);
await record('dialog', 'after', 0, true);
// Calibration pair (index 0) followed by six alternating pairs per workflow.
for (let i = 0; i <= 6; i++) {
  for (const task of ['dialog', 'list']) {
    for (const side of ['before', 'after']) await record(task, side, i);
  }
  if (i === 0 && process.exitCode) break;
}
