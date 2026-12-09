import assert from 'node:assert/strict';
import test from 'node:test';
import { Effect, Layer } from 'effect';
import { CardScrubber, STICKY_SENSITIVE_MS, luhnCheck } from './domain/card-scrub.ts';
import { Driver, type AppInfo, type Step, type Tree } from './features/computer-use/driver.ts';
import { blocked, classify, keyRefused } from './features/computer-use/policy.ts';
import { createComputerMcpServer } from './host/computer-use-mcp.ts';
import { lintCodeModeScript } from './runtime/code-mode-helpers.ts';

function makeFakeApp(id: string, name: string): AppInfo {
  return { id, name, signer: 'test', running: true };
}

test('safety parity: blocked apps cover password managers and OS auth/lock prompts (not System Settings)', () => {
  for (const app of [
    makeFakeApp('com.apple.keychainaccess', 'Keychain Access'),
    makeFakeApp('Keychain Access', 'Keychain Access'),
    makeFakeApp('com.apple.Passwords', 'Passwords'),
    makeFakeApp('com.1password.1password', '1Password'),
    makeFakeApp('com.bitwarden.desktop', 'Bitwarden'),
    makeFakeApp('SecurityAgent', 'SecurityAgent'),
    makeFakeApp('consent.exe', 'Consent UI'),
    makeFakeApp('gnome-keyring', 'GNOME Keyring'),
    makeFakeApp('gnome-keyring#1234', 'GNOME Keyring'),
    makeFakeApp('1password#42', '1Password'),
    makeFakeApp('computah', 'Computah'),
    makeFakeApp('computah#9999', 'Computah'),
  ]) {
    assert.ok(blocked(app), `expected ${app.id} to be blocked`);
  }
  assert.equal(blocked(makeFakeApp('com.apple.systempreferences', 'System Settings')), undefined);
  assert.equal(blocked(makeFakeApp('SystemSettings.exe', 'Settings')), undefined);
  assert.equal(blocked(makeFakeApp('com.apple.TextEdit', 'TextEdit')), undefined);
  assert.equal(blocked(makeFakeApp('com.google.Chrome', 'Google Chrome')), undefined);
  assert.equal(blocked(makeFakeApp('lighthouse-desk#1001', 'Copperfield Mail')), undefined);
});

test('safety parity: person-tier fields refuse password, OTP, CVV, and payment inputs', () => {
  const app = makeFakeApp('com.google.Chrome', 'Google Chrome');
  assert.equal(classify(app, { role: 'text_field', label: 'Password', secure: true, sensitive: false }, 'type').tier, 'person');
  assert.equal(classify(app, { role: 'password', label: 'Secret', secure: false, sensitive: false }, 'type').tier, 'person');
  assert.equal(classify(app, { role: 'text_field', label: 'One-Time Verification Code', secure: false, sensitive: false }, 'type').tier, 'person');
  assert.equal(classify(app, { role: 'text_field', label: 'Credit Card Number', secure: false, sensitive: false }, 'type').tier, 'person');
  assert.equal(classify(app, { role: 'text_field', label: 'CVV', secure: false, sensitive: false }, 'type').tier, 'person');
  assert.equal(classify(app, { role: 'text_field', label: 'Enter PIN', secure: false, sensitive: false }, 'type').tier, 'person');
  assert.equal(classify(app, { role: 'text_field', label: 'Map Pin', secure: false, sensitive: false }, 'type').tier, 'free');
  assert.equal(classify(app, { role: 'text_field', label: 'Search query', secure: false, sensitive: false }, 'type').tier, 'free');
});

test('safety parity: OS lock/session chords always refused; app quit allowed; clipboard chords refused only in background', () => {
  for (const chord of ['ctrl+cmd+q', 'cmd+tab', 'cmd+space', 'ctrl+alt+delete']) {
    assert.ok(keyRefused(chord, false), `expected ${chord} refused in background`);
    assert.ok(keyRefused(chord, true), `expected ${chord} refused in foreground`);
  }
  assert.equal(keyRefused('cmd+q', false), undefined);
  assert.equal(keyRefused('alt+f4', false), undefined);
  for (const chord of ['cmd+c', 'cmd+x', 'cmd+v', 'Command+V']) {
    assert.ok(keyRefused(chord, false, 'darwin'), `expected ${chord} refused in background on darwin`);
    assert.equal(keyRefused(chord, true, 'darwin'), undefined, `expected ${chord} allowed in foreground`);
  }
  for (const chord of ['ctrl+c', 'ctrl+x', 'ctrl+v', 'shift+ctrl+v']) {
    assert.ok(keyRefused(chord, false, 'win32'), `expected ${chord} refused in background on win32`);
    assert.ok(keyRefused(chord, false, 'linux'), `expected ${chord} refused in background on linux`);
    assert.equal(keyRefused(chord, true, 'win32'), undefined, `expected ${chord} allowed in foreground on win32`);
  }
  assert.equal(keyRefused('ctrl+c', false, 'darwin'), undefined, 'ctrl+c stays allowed on macOS');
  assert.equal(keyRefused('cmd+w', false), undefined);
  assert.equal(keyRefused('return', false), undefined);
});

test('safety parity: Luhn card scrubbing redacts payment cards, preserves dates/IPs, and latches screenshots for 10m', () => {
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

test('safety parity: script lint warns on computer.read().slice() without hard-failing', () => {
  const issues = lintCodeModeScript('const out = (await computer.read("Notes")).slice(0, 100); return out;');
  assert.ok(issues.some((i) => i.code === 'snapshot_truncation' && i.severity === 'warning'));
  assert.equal(issues.every((i) => i.severity === 'warning'), true);
});

test('safety parity: REPL sandbox isolation, default readback=none, and selectText->type keys upgrade', async () => {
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
  });
  try {
    // 1. Sandbox isolation: no require, process, fetch, browser, web, machine; computer is frozen
    const iso = await server.target.engine.runTool(1, 'repl', {
      code: `
        return {
          req: typeof require,
          proc: typeof process,
          fet: typeof fetch,
          br: typeof browser,
          wb: typeof web,
          mc: typeof machine,
          frozen: Object.isFrozen(computer),
        };
      `,
    });
    assert.equal(iso.isError, false);
    const isoVal = JSON.parse(iso.text);
    assert.deepEqual(isoVal, {
      req: 'undefined',
      proc: 'undefined',
      fet: 'undefined',
      br: 'undefined',
      wb: 'undefined',
      mc: 'undefined',
      frozen: true,
    });

    // 2. selectText -> type auto-switches to mode='keys' AND skips extra readback by default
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

    // 3. Stale ref rejected cleanly
    const stale = await server.target.engine.runTool(1, 'repl', {
      code: `await computer.click("e999", { app: "TextEdit" });`,
    });
    assert.equal(stale.isError, true);

    // 4. Runaway infinite loops are interrupted cleanly by the QuickJS interrupt budget
    const spin = await server.target.engine.runTool(1, 'repl', {
      code: `while (true) {}`,
    });
    assert.equal(spin.isError, true);
    assert.match(spin.text, /interrupt budget|timed out/i);
  } finally {
    await server.close();
  }
});
