import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createComputah } from '../mcp/dist/index.js';

assert.equal(process.env.REPRO_DESKTOP, '1', 'Use a disposable Mac desktop');
const dir = mkdtempSync(join(tmpdir(), 'nested-'));
const contents = join(dir, 'NestedModal.app/Contents');
const binary = join(contents, 'MacOS/NestedModal');
try {
  mkdirSync(join(contents, 'MacOS'), { recursive: true });
  writeFileSync(join(contents, 'Info.plist'), `<plist version="1.0"><dict>
    <key>CFBundleIdentifier</key><string>dev.computah.NestedModal</string>
    <key>CFBundleExecutable</key><string>NestedModal</string>
    <key>CFBundleName</key><string>NestedModal</string>
    <key>CFBundlePackageType</key><string>APPL</string></dict></plist>`);
  execFileSync('swiftc', [join(import.meta.dirname, 'macos-nested-modal.swift'), '-o', binary]);
  for (const order of ['under', 'normal']) {
    const fixture = spawn(binary, [order], { stdio: ['ignore', 'pipe', 'inherit'] });
    let session;
    try {
      const [ready] = await once(fixture.stdout, 'data', { signal: AbortSignal.timeout(5000) });
      assert.equal(ready.toString().trim(), 'READY');
      session = await createComputah({ helperPath: process.env.COMPUTAH_BIN });
      await check(session, order);
    } finally {
      fixture.kill('SIGKILL');
      await session?.close();
    }
  }
} finally {
  rmSync(dir, { recursive: true, force: true });
}

async function check(session, order) {
  const result = await session.eval(`
    const app = computer.getApp('dev.computah.NestedModal');
    const windows = await app.listWindows();
    const outer = { windowId: windows.find(win => win.title === 'Outer').id };
    const inner = { windowId: windows.find(win => win.title === 'Inner').id };
    const click = async (label, target) => {
      const [button] = await app.find({ label }, target);
      if (!button) throw Error('Missing ' + label);
      await app.click(button, target);
    };
    const count = async () => (await app.read(outer)).match(/Count: [0-9]+/)[0];
    const before = await count();
    const receipt = await click('Increment', outer).then(() => 'reported success', error => error.message.split('\\n')[0]);
    const blocked = await count();
    await click('Dismiss', inner);
    await app.wait(300);
    const dismissed = !(await app.listWindows()).some(win => win.id === inner.windowId);
    await click('Increment', outer);
    await app.wait(200);
    return { before, receipt, blocked, dismissed, after: await count(), inner: inner.windowId };
  `);
  console.log(order, result.text);
  assert.ok(result.ok, result.text);
  const outcome = JSON.parse(result.text);
  assert.equal(outcome.before, 'Count: 0');
  assert.ok(outcome.receipt.includes(`blocked by app-modal window ${outcome.inner} `));
  assert.equal(outcome.blocked, 'Count: 0');
  assert.equal(outcome.dismissed, true);
  assert.equal(outcome.after, 'Count: 1');
}
