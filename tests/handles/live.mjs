// Hosted runners only. Both checkouts drive the same native fixture through MCP tools/call.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { join } from 'node:path';
import { createInterface } from 'node:readline';
import { PassThrough } from 'node:stream';
import { setTimeout as sleep } from 'node:timers/promises';

assert.equal(process.env.GITHUB_ACTIONS, 'true', 'native handles experiment requires a hosted runner');
const before = await import('../../before/mcp/dist/index.js');
const after = await import('../../mcp/dist/index.js');
const os = process.platform;
const app = 'ComputahFixture';
const launch = {
  darwin: ['tests/fixtures/macos/build/ComputahFixture.app/Contents/MacOS/ComputahFixture'],
  win32: ['tests/fixtures/windows/build/ComputahFixture.exe'],
  linux: ['/usr/bin/python3', 'tests/fixtures/linux/fixture.py'],
}[os];
async function waitFor(test, label) {
  for (let i = 0; i < 300; ++i) {
    if (test()) return;
    await sleep(25);
  }
  throw Error('Timed out waiting for ' + label);
}
async function start() {
  const child = spawn(launch[0], [...launch.slice(1), 'handles'], { stdio: ['pipe', 'pipe', 'inherit'] });
  const log = [];
  createInterface({ input: child.stdout }).on('line', line => log.push(line));
  await waitFor(() => log.includes('READY'), 'fixture READY');
  await sleep(500);
  return {
    pid: child.pid,
    events: () => log.filter(line => line.startsWith('EVENT')),
    async change(command) {
      child.stdin.write(command + '\n');
      await waitFor(() => log.includes('DONE ' + command), command);
      await sleep(250);
    },
    async close() {
      const ended = once(child, 'exit');
      child.kill();
      await ended;
    },
  };
}

async function client(version) {
  const command = join(process.env.CARGO_TARGET_DIR, 'release', (version === before ? 'before' : 'computah') + (os === 'win32' ? '.exe' : ''));
  const supervisor = new version.HelperSupervisor({ command });
  const cu = await version.createComputah({ supervisor, allowHostApp: true });
  const input = new PassThrough(), output = new PassThrough();
  const serving = cu.server.serveStdio({ input, output });
  const metrics = { calls: 0, bytes: 0, observations: 0, actions: 0 };
  const observe = supervisor.observe.bind(supervisor), act = supervisor.act.bind(supervisor);
  let last, hook;
  supervisor.observe = async opts => {
    metrics.observations++;
    last = await observe(opts);
    return last;
  };
  supervisor.act = async opts => {
    metrics.actions++;
    if (hook) {
      const inject = hook;
      hook = undefined;
      assert.equal(opts.strictIdentity, true);
      await inject();
    }
    return act(opts);
  };
  return {
    metrics,
    last: () => last,
    beforeAct: fn => { hook = fn; },
    async repl(code, stale = false) {
      const id = ++metrics.calls;
      const reply = once(output, 'data');
      input.write(JSON.stringify({ jsonrpc: '2.0', id, method: 'tools/call', params: { name: 'repl', arguments: { code } } }) + '\n');
      const [raw] = await reply;
      metrics.bytes += raw.length;
      const response = JSON.parse(raw);
      assert.equal(response.id, id);
      assert.ok(response.result, raw.toString());
      const text = response.result.content[0].text;
      assert.equal(response.result.isError, stale, text);
      if (stale) assert.match(text, /stale, re-find/);
      return text;
    },
    // Read the instrumentation counter after measurement, outside the workflow.
    async acquisitions() { return Number((await cu.eval('return load("acquisitions")')).text); },
    async close() { input.end(); await serving; await cu.close(); },
  };
}

const acquire = `const app = computer.getApp("${app}");
store("acquisitions", (load("acquisitions") || 0) + 1);`;
const inspect = `${acquire}
const {nodes} = await app.readNodes();
const refs = {};
for (const name of ["Add", "Remove", "Checkout"]) {
  const hits = nodes.filter(n => n.label === name && n.verbs.includes("click"));
  if (hits.length !== 1) throw Error("Expected one " + name + ": " + JSON.stringify(nodes));
  refs[name] = hits[0];
}`;
const keep = inspect + '\nawait app.keep("cart", refs);';
const click = 'await computer.saved("cart").click("Add")';

async function workflow(route, name, steps, iteration) {
  const fixture = await start();
  const c = await client(route === 'saved' ? after : before);
  try {
    let count = 0;
    const expected = [];
    for (const action of steps) {
      const target = JSON.stringify(action);
      let code;
      if (!expected.length) {
        const save = route === 'stored' ? 'store("cart", refs);' : route === 'saved' ? 'await app.keep("cart", refs);' : '';
        code = `${inspect}\n${save}\nawait app.click(refs[${target}])`;
      } else if (route === 'rediscover') {
        code = `${acquire}\nawait app.click(await app.find({label: ${target}, verb: "click"}))`;
      } else if (route === 'stored') {
        code = `await computer.click(load("cart")[${target}])`;
      } else {
        code = `await computer.saved("cart").click(${target})`;
      }
      const reply = await c.repl(code);
      assert.match(reply, new RegExp(action, 'i'));
      count += action === 'Add' ? 1 : action === 'Remove' ? -1 : 0;
      expected.push(`EVENT ${action} ${count}`);
      await waitFor(() => fixture.events().length >= expected.length, expected.at(-1));
      assert.deepEqual(fixture.events(), expected);
    }
    const acquisitions = await c.acquisitions();
    assert.equal(c.metrics.actions, steps.length);
    assert.equal(acquisitions, route === 'rediscover' ? steps.length : 1);
    console.log('WORKFLOW', JSON.stringify({ os, iteration, route, name, acquisitions, ...c.metrics, events: fixture.events() }));
  } finally { await c.close(); await fixture.close(); }
}

async function fault(which) {
  let f = await start();
  const c = await client(after);
  try {
    await c.repl(keep);
    const original = c.last();
    assert.equal(original.pid, f.pid);
    await c.repl(click);
    await waitFor(() => f.events().length === 1, 'positive control');
    assert.deepEqual(f.events(), ['EVENT Add 1']);
    if (which === 'restart') {
      await f.close();
      f = await start();
      assert.notEqual(f.pid, original.pid);
    } else if (which === 'during-dispatch') {
      c.beforeAct(() => f.change('replace'));
    } else await f.change(which);
    const prior = f.events();
    const refusal = await c.repl(click, true);
    assert.equal(c.metrics.actions, which === 'during-dispatch' ? 2 : 1);
    await sleep(350);
    assert.deepEqual(f.events(), prior);
    // Explicit rediscovery must reach the live replacement. Prove the fault actually landed.
    await c.repl(keep);
    const current = c.last();
    const add = tree => tree.elements.find(e => e.label === 'Add' && e.verbs.includes('click')).element_id;
    assert.equal(current.pid, f.pid);
    if (which === 'reopen') assert.notEqual(current.window_id, original.window_id);
    if (which.includes('replace') || which === 'during-dispatch') {
      assert.equal(current.window_id, original.window_id);
      assert.notEqual(add(original), add(current));
    }
    await c.repl(click);
    await waitFor(() => f.events().length > prior.length, 'fresh control');
    await sleep(150);
    assert.deepEqual(f.events(), [...prior, 'EVENT Add ' + (which === 'restart' ? 1 : 2)]);
    const identity = tree => [tree.pid, tree.window_id, add(tree)];
    console.log('FAULT', JSON.stringify({ os, which, before: identity(original), after: identity(current), refusal, events: f.events() }));
  } finally { await c.close(); await f.close(); }
}

const workflows = { order: ['Add', 'Add', 'Checkout'], revise: ['Add', 'Add', 'Remove', 'Add', 'Checkout'] };
let failures = 0;
for (const which of ['replace', 'reopen', 'restart', 'during-dispatch']) {
  try { await fault(which); } catch (error) { failures++; console.error(which, error); }
}
for (let i = 1; i <= 6; ++i) {
  for (const [name, steps] of Object.entries(workflows)) {
    for (const route of ['rediscover', 'saved', 'stored']) {
      await workflow(route, name, steps, i);
    }
  }
}
assert.equal(failures, 0);
