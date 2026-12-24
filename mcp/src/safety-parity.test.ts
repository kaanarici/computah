import assert from 'node:assert/strict';
import { chmodSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test, { type TestContext } from 'node:test';
import { Effect, Layer } from 'effect';
import { CardScrubber, STICKY_SENSITIVE_MS, luhnCheck } from './domain/card-scrub.ts';
import { Driver, type Step } from './features/computer-use/driver.ts';
import { MAX_REPL_RESULT_CHARS, createComputerMcpServer } from './host/computer-use-mcp.ts';
import {
  KNOWN_HOST_APPS_LINUX, KNOWN_HOST_APPS_MACOS, KNOWN_HOST_APPS_WINDOWS,
  detectHostAppDenyList, extractOuterMacAppBundle, resolveHostAppsFromChain, walkProcessTable, type ProcessEntry,
} from './host/host-app-deny.ts';

/** Grants permissions and confirms every action; each test overrides what it observes. */
async function startServer(t: TestContext, driver: Partial<Driver['Service']>, options: Parameters<typeof createComputerMcpServer>[0]) {
  const server = await createComputerMcpServer({ ...options, driver: Layer.succeed(Driver, {
    kind: 'memory',
    permissions: () => Effect.succeed({ accessibility: 'granted', screen: 'granted' }),
    apps: () => Effect.succeed([]),
    windows: () => Effect.succeed([]),
    open: () => Effect.void,
    read: () => Effect.succeed({ title: 'W', windowId: 1, snapshotId: 's1', bounds: { x: 0, y: 0, width: 400, height: 300 }, nodes: [], traversalComplete: true }),
    act: () => Effect.succeed({ effect: 'confirmed', evidence: { kind: 'value_readback', detail: 'ok' }, summary: 'ok' }),
    screenshot: () => Effect.succeed({ data: 'AA==', mimeType: 'image/png', width: 1, height: 1 }),
    ...driver,
  }) });
  t.after(() => server.close());
  return { server, repl: (code: string) => server.target.engine.runTool(1, 'repl', { code }) };
}

const runningApp = (id: string, name = id) => ({ id, name, signer: 'apple', running: true });

test('safety: Luhn card scrubbing redacts payment cards, preserves dates/IPs, and latches screenshots for 10m', () => {
  let now = 1_000_000;
  const scrubber = new CardScrubber(() => now);
  assert.equal(luhnCheck('4111 1111 1111 1111'), true);
  assert.equal(luhnCheck('4111 1111 1111 1112'), false);

  const safe = scrubber.scrubText('Updated 2026-12-08 on 192.168.100.200 ref 12345');
  assert.equal(safe.redacted, false);
  assert.equal(scrubber.isScreenshotPaused(), false);

  const exposed = scrubber.scrubText('Card 4111-1111-1111-1111 exp 2029-05');
  assert.equal(exposed.redacted, true);
  assert.ok(!exposed.text.includes('4111'));
  assert.ok(exposed.text.includes('2029-05'));
  assert.equal(scrubber.isScreenshotPaused(), true);

  now += STICKY_SENSITIVE_MS + 1;
  assert.equal(scrubber.isScreenshotPaused(), false);
});

test('host auto-deny: walks parent process chains on macOS, Linux, and Windows and falls back cleanly', () => {
  // 1. macOS: nested Helper.app collapses to outer .app bundle and reads CFBundleIdentifier
  assert.equal(extractOuterMacAppBundle('/Applications/Claude.app/Contents/Frameworks/Claude Helper.app/Contents/MacOS/Claude Helper'), '/Applications/Claude.app');
  const macTable = new Map<number, ProcessEntry>([
    [500, { pid: 500, ppid: 400, name: 'zsh', exe: '/bin/zsh' }],
    [400, { pid: 400, ppid: 300, name: 'Claude Helper', exe: '/Applications/Claude.app/Contents/Frameworks/Claude Helper.app/Contents/MacOS/Claude Helper' }],
    [300, { pid: 300, ppid: 1, name: 'Claude', exe: '/Applications/Claude.app/Contents/MacOS/Claude' }],
  ]);
  const macRes = resolveHostAppsFromChain(walkProcessTable(macTable, 500), 'darwin', (b) => (b === '/Applications/Claude.app' ? 'com.anthropic.claudefordesktop' : undefined));
  assert.equal(macRes.source, 'parent-chain');
  assert.ok(macRes.apps.includes('com.anthropic.claudefordesktop') && macRes.apps.includes('Claude'));

  const macTermRes = resolveHostAppsFromChain([{ pid: 100, ppid: 1, name: 'iTerm2', exe: '/Applications/iTerm.app/Contents/MacOS/iTerm2' }], 'darwin', () => 'com.googlecode.iterm2');
  assert.equal(macTermRes.source, 'parent-chain');
  assert.deepEqual(macTermRes.apps, ['com.googlecode.iterm2', 'iTerm']);

  const macFallback = resolveHostAppsFromChain([{ pid: 99, ppid: 1, name: 'bash', exe: '/bin/bash' }], 'darwin');
  assert.equal(macFallback.source, 'fallback');
  assert.deepEqual(macFallback.apps, KNOWN_HOST_APPS_MACOS);

  // 2. Linux: skips shells/node, picks terminal or desktop app ID; falls back when detached
  const linuxRes = resolveHostAppsFromChain([
    { pid: 20, ppid: 10, name: 'bash', exe: '/usr/bin/bash' },
    { pid: 10, ppid: 1, name: 'gnome-terminal-server', exe: '/usr/libexec/gnome-terminal-server', desktopId: 'org.gnome.Terminal' },
  ], 'linux');
  assert.equal(linuxRes.source, 'parent-chain');
  assert.ok(linuxRes.apps.includes('org.gnome.Terminal') && linuxRes.apps.includes('gnome-terminal-server'));

  const linuxFallback = resolveHostAppsFromChain([{ pid: 20, ppid: 1, name: 'bash', exe: '/bin/bash' }], 'linux');
  assert.equal(linuxFallback.source, 'fallback');
  assert.deepEqual(linuxFallback.apps, KNOWN_HOST_APPS_LINUX);

  // 3. Windows: skips powershell/cmd/conhost/explorer, denies launching terminal or host app
  const winRes = resolveHostAppsFromChain([
    { pid: 300, ppid: 200, name: 'pwsh.exe', exe: 'C:\\Program Files\\PowerShell\\7\\pwsh.exe' },
    { pid: 200, ppid: 100, name: 'WindowsTerminal.exe', exe: 'C:\\Program Files\\WindowsApps\\WindowsTerminal.exe' },
    { pid: 100, ppid: 1, name: 'explorer.exe', exe: 'C:\\Windows\\explorer.exe' },
  ], 'win32');
  assert.equal(winRes.source, 'parent-chain');
  assert.ok(winRes.apps.includes('WindowsTerminal') && winRes.apps.includes('WindowsTerminal.exe'));

  const winFallback = resolveHostAppsFromChain([{ pid: 100, ppid: 1, name: 'explorer.exe', exe: 'C:\\Windows\\explorer.exe' }], 'win32');
  assert.equal(winFallback.source, 'fallback');
  assert.deepEqual(winFallback.apps, KNOWN_HOST_APPS_WINDOWS);
});

test('safety: Windows host-app chain comes from the native helper, and no helper means the full fallback', { skip: process.platform === 'win32' }, async () => {
  const dir = mkdtempSync(join(tmpdir(), 'computah-ancestors-'));
  try {
    const helper = join(dir, 'computah');
    const chain = [
      { pid: 30, ppid: 20, name: 'node.exe', exe: 'C:\\Program Files\\nodejs\\node.exe' },
      { pid: 20, ppid: 10, name: 'Code.exe', exe: 'C:\\Users\\me\\AppData\\Local\\Programs\\Microsoft VS Code\\Code.exe' },
    ];
    writeFileSync(helper, `#!/bin/sh\n[ "$1 $2" = "--process-ancestors 30" ] && printf '%s' '${JSON.stringify(chain)}'\n`);
    chmodSync(helper, 0o755);
    const found = await detectHostAppDenyList({ platform: 'win32', parentPid: 30, helperPath: helper });
    assert.equal(found.source, 'parent-chain');
    assert.deepEqual(found.apps, ['Code', 'Code.exe']);
    const none = await detectHostAppDenyList({ platform: 'win32', parentPid: 30 });
    assert.equal(none.source, 'fallback');
    assert.deepEqual(none.apps, KNOWN_HOST_APPS_WINDOWS);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('safety: REPL sandbox isolation, output cap, OOM recovery, structured discovery, and selectText->type keys upgrade', async (t) => {
  const steps: Step[] = [];
  let reads = 0;
  const { repl } = await startServer(t, {
    apps: () => Effect.succeed([runningApp('com.apple.TextEdit', 'TextEdit')]),
    windows: () => Effect.succeed([{ id: 101, title: 'Untitled', focused: true, minimized: false }]),
    read: () => Effect.sync(() => ({
      title: 'Untitled', windowId: 101, snapshotId: `snap-${++reads}`, traversalComplete: true,
      nodes: [{ id: 'e1', role: 'text_area', label: 'Editor', value: 'Alpha beta gamma', depth: 0,
        verbs: ['click', 'type', 'select_text'] as const, flags: ['settable', 'focused'] }],
    })),
    act: (_app, step) => Effect.sync(() => {
      steps.push(step);
      return { effect: 'confirmed', evidence: { kind: 'value_readback', detail: 'ok' } };
    }),
  }, { allowedApps: ['TextEdit'], allowHostApp: true });

  const iso = await repl(`
    const apps = await computer.listApps();
    const wins = await computer.getApp("TextEdit").listWindows();
    return {
      globals: [typeof require, typeof process, typeof fetch, typeof browser, typeof web, typeof machine],
      frozen: Object.isFrozen(computer),
      apps: Array.isArray(apps) && apps[0]?.id,
      wins: Array.isArray(wins) && wins[0]?.id,
    };
  `);
  assert.equal(iso.isError, false, iso.text);
  assert.deepEqual(JSON.parse(iso.text), {
    globals: Array(6).fill('undefined'), frozen: true, apps: 'com.apple.TextEdit', wins: 101,
  });

  const huge = await repl(`return "z".repeat(${MAX_REPL_RESULT_CHARS + 50_000});`);
  assert.equal(huge.isError, false);
  assert.ok(huge.text.length < MAX_REPL_RESULT_CHARS + 200);
  assert.match(huge.text, /\[truncated 50000 chars/);

  const typed = await repl(`
    const te = computer.getApp("TextEdit");
    const { nodes: [ed] } = await te.readNodes();
    await te.selectText(ed, "beta");
    await te.type(ed, "OMEGA");
  `);
  assert.equal(typed.isError, false, typed.text);
  assert.equal(reads, 1, 'mutating steps inside repl should default to readback=none (no redundant read)');
  assert.deepEqual(steps.map((s) => [s.verb, s.mode]), [['select_text', undefined], ['type', 'keys']],
    'type() immediately after selectText() must auto-switch to keys mode');

  // Runaway loops hit the QuickJS interrupt budget; running out of memory recycles the sandbox for the next call.
  const spin = await repl('while (true) {}');
  assert.equal(spin.isError, true);
  assert.match(spin.text, /interrupt budget|timed out/i);
  assert.equal((await repl('new ArrayBuffer(300 * 1024 * 1024);')).isError, true);
  const afterOom = await repl('return 1 + 1;');
  assert.equal(afterOom.isError, false);
  assert.equal(afterOom.text, '2');
});

test('safety: background host auto-deny is enforced before first app-scoped action', async (t) => {
  const hostId = (await detectHostAppDenyList()).apps[0]!;
  assert.ok(hostId);
  const { server, repl } = await startServer(t, {
    apps: () => Effect.succeed([runningApp(hostId), runningApp('com.apple.TextEdit', 'TextEdit')]),
  }, { allowHostApp: false });
  const waited = await repl(`return await computer.getApp(${JSON.stringify(hostId)}).waitFor('W', { timeoutMs: 50 });`);
  assert.equal(waited.isError, true, `waiting on a denied host app as the first action must fail: ${waited.text}`);
  const listed = await repl('return (await computer.listApps()).map((a) => a.id);');
  assert.equal(listed.isError, false, listed.text);
  const ids = JSON.parse(listed.text) as string[];
  assert.ok(ids.includes('com.apple.TextEdit') && !ids.includes(hostId));
  assert.notEqual(server.hostDenySource, 'deferred');
  const blocked = await repl(`return await computer.getApp(${JSON.stringify(hostId)}).read();`);
  assert.equal(blocked.isError, true, 'reading denied host app must fail');
});
