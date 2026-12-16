import assert from 'node:assert/strict';
import { chmodSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { Effect, Layer } from 'effect';
import { CardScrubber, STICKY_SENSITIVE_MS, luhnCheck } from './domain/card-scrub.ts';
import { Driver, type AppInfo, type Step, type Tree } from './features/computer-use/driver.ts';
import { MAX_REPL_RESULT_CHARS, createComputerMcpServer } from './host/computer-use-mcp.ts';
import {
  KNOWN_HOST_APPS_LINUX, KNOWN_HOST_APPS_MACOS, KNOWN_HOST_APPS_WINDOWS,
  detectHostAppDenyList, extractOuterMacAppBundle, resolveHostAppsFromChain, walkProcessTable, type ProcessEntry,
} from './host/host-app-deny.ts';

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

test('safety: REPL sandbox isolation, output cap, OOM recovery, structured discovery, and selectText->type keys upgrade', async () => {
  const app: AppInfo = { id: 'com.apple.TextEdit', name: 'TextEdit', signer: 'apple', running: true };
  const recordedSteps: Step[] = [];
  let readCalls = 0;
  let currentValue = 'Alpha beta gamma';

  const makeRead = (): Tree => {
    readCalls += 1;
    return {
      title: 'Untitled',
      windowId: 101,
      snapshotId: `snap-${readCalls}`,
      bounds: { x: 0, y: 0, width: 600, height: 400 },
      nodes: [
        {
          id: 'e1',
          role: 'text_area',
          label: 'Editor',
          value: currentValue,
          depth: 0,
          bounds: { x: 10, y: 40, width: 580, height: 340 },
          verbs: ['click', 'type', 'select_text'],
          flags: ['settable', 'focused'],
        },
      ],
      truncated: false,
      traversalComplete: true,
    };
  };

  const fakeDriver: Driver['Service'] = {
    kind: 'memory',
    permissions: () =>
      Effect.succeed({
        accessibility: 'granted',
        screen: 'granted',
      }),
    apps: () => Effect.succeed([app]),
    windows: () =>
      Effect.succeed([
        {
          id: 101,
          title: 'Untitled',
          focused: true,
          minimized: false,
          bounds: { x: 0, y: 0, width: 600, height: 400 },
        },
      ]),
    open: () => Effect.void,
    read: () => Effect.sync(() => makeRead()),
    act: (_app, step) =>
      Effect.sync(() => {
        recordedSteps.push(step);
        if (step.verb === 'type') {
          currentValue = step.mode === 'keys' ? 'Alpha OMEGA gamma' : (step.value ?? '');
        }
        return {
          effect: 'confirmed' as const,
          evidence: { kind: 'value_readback' as const, detail: currentValue },
          summary: `${step.verb} ok`,
        };
      }),
    screenshot: () =>
      Effect.succeed({
        data: Buffer.from('fake-png').toString('base64'),
        mimeType: 'image/png',
        width: 600,
        height: 400,
      }),
  };

  const server = await createComputerMcpServer({
    driver: Layer.succeed(Driver, fakeDriver),
    allowedApps: ['TextEdit'],
    allowHostApp: true,
  });
  try {
    // 1. Sandbox isolation + structured listApps()/listWindows() arrays
    const iso = await server.target.engine.runTool(1, 'repl', {
      code: `
        const apps = await computer.listApps();
        const wins = await computer.getApp("TextEdit").listWindows();
        return {
          req: typeof require,
          proc: typeof process,
          fet: typeof fetch,
          br: typeof browser,
          wb: typeof web,
          mc: typeof machine,
          frozen: Object.isFrozen(computer),
          appsIsArray: Array.isArray(apps),
          firstAppId: apps[0]?.id,
          winsIsArray: Array.isArray(wins),
          firstWinId: wins[0]?.id,
        };
      `,
    });
    assert.equal(iso.isError, false, iso.text);
    const isoVal = JSON.parse(iso.text);
    assert.deepEqual(isoVal, {
      req: 'undefined',
      proc: 'undefined',
      fet: 'undefined',
      br: 'undefined',
      wb: 'undefined',
      mc: 'undefined',
      frozen: true,
      appsIsArray: true,
      firstAppId: 'com.apple.TextEdit',
      winsIsArray: true,
      firstWinId: 101,
    });

    // 1b. Snapshot restore isolation: globals and prelude closure state set in one call are invisible in the next
    const leakSet = await server.target.engine.runTool(1, 'repl', {
      code: 'globalThis.__leakedFromCall1 = { secret: "token-123" }; computer.getApp("TextEdit"); return globalThis.__leakedFromCall1.secret;',
    });
    assert.equal(leakSet.isError, false, leakSet.text);
    assert.equal(leakSet.text, 'token-123');
    const leakCheck = await server.target.engine.runTool(1, 'repl', {
      code: 'let unboundReadFailed = false; try { await computer.read(); } catch { unboundReadFailed = true; } return { type: typeof globalThis.__leakedFromCall1, present: "__leakedFromCall1" in globalThis, unboundReadFailed };',
    });
    assert.equal(leakCheck.isError, false, leakCheck.text);
    assert.deepEqual(JSON.parse(leakCheck.text), { type: 'undefined', present: false, unboundReadFailed: true });

    // 2. Output size cap prevents multi-megabyte tool results from flooding context
    const huge = await server.target.engine.runTool(1, 'repl', {
      code: `return "z".repeat(${MAX_REPL_RESULT_CHARS + 50_000});`,
    });
    assert.equal(huge.isError, false);
    assert.ok(huge.text.length < MAX_REPL_RESULT_CHARS + 200);
    assert.match(huge.text, /\[truncated 50000 chars/);

    // 3. selectText -> type auto-switches to mode='keys' AND skips extra readback by default
    const res = await server.target.engine.runTool(1, 'repl', {
      code: `
        const te = computer.getApp("TextEdit");
        const { nodes } = await te.readNodes();
        const ed = nodes[0];
        await te.selectText(ed, "beta");
        await te.type(ed, "OMEGA");
        return "done";
      `,
    });
    assert.equal(res.isError, false, res.text);
    assert.equal(readCalls, 1, 'mutating steps inside repl should default to readback=none (no redundant read)');
    const typeStep = recordedSteps.find((s) => s.verb === 'type');
    assert.ok(typeStep && typeStep.verb === 'type');
    assert.equal(typeStep.mode, 'keys', 'type() immediately after selectText() must auto-switch to keys mode');

    // 4. Runaway infinite loops are interrupted cleanly by the QuickJS interrupt budget
    const spin = await server.target.engine.runTool(1, 'repl', {
      code: `while (true) {}`,
    });
    assert.equal(spin.isError, true);
    assert.match(spin.text, /interrupt budget|timed out/i);

    // 5. OOM recycles the sandbox cleanly so subsequent calls continue to work
    const oom = await server.target.engine.runTool(1, 'repl', {
      code: `new ArrayBuffer(300 * 1024 * 1024);`,
    });
    assert.equal(oom.isError, true);
    const afterOom = await server.target.engine.runTool(1, 'repl', {
      code: `return 1 + 1;`,
    });
    assert.equal(afterOom.isError, false);
    assert.equal(afterOom.text, '2');
  } finally {
    await server.close();
  }
});

test('safety: background host auto-deny is enforced before first app-scoped action', async () => {
  const detected = await detectHostAppDenyList();
  assert.ok(detected.apps.length > 0);
  const hostId = detected.apps[0]!;
  const apps: AppInfo[] = [
    { id: hostId, name: hostId, signer: 'third_party', running: true },
    { id: 'com.apple.TextEdit', name: 'TextEdit', signer: 'apple', running: true },
  ];
  const fakeDriver: Driver['Service'] = {
    kind: 'memory',
    permissions: () => Effect.succeed({ accessibility: 'granted', screen: 'granted' }),
    apps: () => Effect.succeed(apps),
    windows: () => Effect.succeed([]),
    open: () => Effect.void,
    read: () => Effect.succeed({ title: 'W', windowId: 1, snapshotId: 's1', bounds: { x: 0, y: 0, width: 400, height: 300 }, nodes: [], truncated: false, traversalComplete: true }),
    act: () => Effect.succeed({ effect: 'confirmed' as const, evidence: { kind: 'value_readback' as const, detail: 'ok' }, summary: 'ok' }),
    screenshot: () => Effect.succeed({ data: '', mimeType: 'image/png', width: 1, height: 1 }),
  };
  const server = await createComputerMcpServer({ driver: Layer.succeed(Driver, fakeDriver), allowHostApp: false });
  try {
    const waited = await server.target.engine.runTool(1, 'repl', {
      code: `return await computer.getApp(${JSON.stringify(hostId)}).waitFor('W', { timeoutMs: 50 });`,
    });
    assert.equal(waited.isError, true, `waiting on a denied host app as the first action must fail: ${waited.text}`);
    const listed = await server.target.engine.runTool(1, 'repl', { code: 'return (await computer.listApps()).map((a) => a.id);' });
    assert.equal(listed.isError, false, listed.text);
    const ids = JSON.parse(listed.text) as string[];
    assert.ok(ids.includes('com.apple.TextEdit') && !ids.includes(hostId));
    assert.notEqual(server.hostDenySource, 'deferred');
    const blocked = await server.target.engine.runTool(1, 'repl', { code: `return await computer.getApp(${JSON.stringify(hostId)}).read();` });
    assert.equal(blocked.isError, true, 'reading denied host app must fail');
  } finally {
    await server.close();
  }
});
