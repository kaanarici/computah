// Run on an isolated Mac with the built fixture and helper as arguments.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { resolve } from 'node:path';
import { setTimeout as wait } from 'node:timers/promises';
import { createComputah } from '../../mcp/src/index.ts';

const [, , fixture, helper] = process.argv;
const app = spawn(resolve(fixture), ['refresh'], { stdio: ['ignore', 'pipe', 'inherit'] });
let events = '';
app.stdout.on('data', data => { events += data; });
let session;
try {
  await once(app.stdout, 'data', { signal: AbortSignal.timeout(5000) });
  assert.match(events, /READY/);
  session = await createComputah({ helperPath: resolve(helper), helperArgs: ['--no-shared-daemon'] });
  const run = async code => session.eval('const a = computer.getApp("dev.computah.ComputahFixture"); ' + code);
  const setup = await run(`
    for (const n of (await a.readNodes()).nodes) if (n.role === "AXButton") store(n.label, n.ref);
    return await a.click(load("Refresh"));
  `);
  assert.ok(setup.ok, setup.text);
  await wait(200);
  const same = await run('return await a.click(load("North"))');
  assert.ok(same.ok, same.text);
  for (const name of ['South', 'West', 'Copy']) {
    const refused = await run(`return await a.click(load("${name}"))`);
    assert.equal(refused.ok, false, refused.text);
    assert.match(refused.text, new RegExp(`@\\d+:e\\d+.*${name}`));
  }
  const opened = await run('return await a.click((await a.find({label:"Review",role:"AXButton"}))[0])');
  assert.ok(opened.ok, opened.text);
  assert.match(opened.text, /dialog or sheet.*window \d+[\s\S]*Dismiss/);
  await wait(450);
  const key = await run('return await a.press("Escape")');
  assert.ok(key.ok, key.text);
  await wait(200);
  assert.equal(events.trim(), 'READY\nEVENT refreshed\nEVENT clicked North\nEVENT opened\nEVENT sheet key');
  console.log(events.trim());
} finally {
  try { await session?.close(); } finally { app.kill(); }
}
