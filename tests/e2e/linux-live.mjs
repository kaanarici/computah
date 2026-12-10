import { execFileSync, spawn } from 'node:child_process';
import { createInterface } from 'node:readline';
import assert from 'node:assert/strict';

const BINARY = process.env.COMPUTAH_BIN || './target/release/computah';
const LOCK = process.env.COMPUTAH_E2E_LOCK || '/tmp/computah-ci-linux-fg.lock';

function probeX11State() {
  let mouse = null;
  try {
    const out = execFileSync('xdotool', ['getmouselocation', '--shell'], {
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'ignore'],
      timeout: 2000,
    });
    const xMatch = out.match(/^X=(-?\d+)/m);
    const yMatch = out.match(/^Y=(-?\d+)/m);
    if (xMatch && yMatch) {
      mouse = { x: Number(xMatch[1]), y: Number(yMatch[1]) };
    }
  } catch (err) {
    if (err && err.code === 'ENOENT') {
      return { available: false, mouse: null, activeWindow: null };
    }
  }
  let activeWindow = null;
  try {
    const win = execFileSync('xdotool', ['getactivewindow'], {
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'ignore'],
      timeout: 2000,
    }).trim();
    if (win) activeWindow = win;
  } catch {
    // Headless Xvfb may have no WM-reported active window; leave null.
  }
  return { available: true, mouse, activeWindow };
}

function assertNoX11Steal(label, before, after) {
  if (!before.available || !after.available) return;
  if (before.mouse && after.mouse) {
    assert.deepEqual(
      after.mouse,
      before.mouse,
      `[${label}] background action moved X11 pointer: ${JSON.stringify(before.mouse)} -> ${JSON.stringify(after.mouse)}`,
    );
  }
  if (before.activeWindow && after.activeWindow) {
    assert.equal(
      after.activeWindow,
      before.activeWindow,
      `[${label}] background action stole X11 active window: ${before.activeWindow} -> ${after.activeWindow}`,
    );
  }
}

function startHelper(tag) {
  const proc = spawn(BINARY, [], {
    stdio: ['pipe', 'pipe', 'pipe'],
    env: { ...process.env, COMPUTAH_FOREGROUND_LOCK: LOCK, COMPUTAH_FOREGROUND_WAIT_MS: '150' },
  });
  const rl = createInterface({ input: proc.stdout });
  const pending = new Map();
  rl.on('line', (line) => {
    const msg = JSON.parse(line);
    const resolve = pending.get(msg.request_id);
    if (resolve) {
      pending.delete(msg.request_id);
      resolve(msg);
    }
  });
  let seq = 0;
  return {
    proc,
    call(method, params = {}) {
      const request_id = `${tag}-${++seq}`;
      return new Promise((resolve, reject) => {
        const timer = setTimeout(() => reject(new Error(`timeout ${method}`)), 10_000);
        pending.set(request_id, (value) => {
          clearTimeout(timer);
          resolve(value);
        });
        proc.stdin.write(`${JSON.stringify({ request_id, method, params })}\n`);
      });
    },
  };
}

const a = startHelper('A');
const b = startHelper('B');
try {
  const displays = await a.call('displays');
  assert.equal(displays.ok, true, JSON.stringify(displays));
  assert.ok(displays.result.length >= 1, 'expected >=1 X11 display');

  const targetPid = Number(process.env.APP_PID || 0);
  let apps;
  let gtk;
  for (let attempt = 0; attempt < 25; attempt++) {
    apps = await a.call('apps');
    assert.equal(apps.ok, true, JSON.stringify(apps));
    gtk = (targetPid ? apps.result.find((x) => x.pid === targetPid) : null) ?? apps.result[0];
    if (gtk) break;
    await new Promise((r) => setTimeout(r, 250));
  }
  assert.ok(gtk, `expected GTK app in apps() (targetPid=${targetPid}, got=${JSON.stringify(apps.result)})`);

  const la = await a.call('start', { session_id: 'ci-a', target_app: gtk.app_id });
  const lb = await b.call('start', { session_id: 'ci-b', target_app: gtk.app_id });
  assert.equal(la.ok, true, JSON.stringify(la));
  assert.equal(lb.ok, true, JSON.stringify(lb));

  const obs = await a.call('observe', { lease_id: la.result.lease_id, include_screenshot: true });
  assert.equal(obs.ok, true, JSON.stringify(obs));
  const btn = obs.result.elements.find((e) => String(e.label).includes('Increment Counter'));
  assert.ok(btn, 'expected Increment Counter button in AT-SPI2 tree');

  const x11BeforeClick = probeX11State();
  const click = await a.call('act', {
    lease_id: la.result.lease_id,
    snapshot_id: obs.result.snapshot_id,
    kind: {
      action: 'click',
      target: { kind: 'element', element_id: btn.element_id, element_token: btn.element_token },
      button: 'left',
      click_count: 1,
      modifiers: [],
    },
  });
  assert.equal(click.ok, true, JSON.stringify(click));
  assertNoX11Steal('click', x11BeforeClick, probeX11State());

  const obs2 = await a.call('observe', { lease_id: la.result.lease_id, disable_diffing: true });
  assert.ok(String(obs2.result.tree_markdown ?? '').includes('Clicks: 1'), 'expected Clicks: 1 after click');

  const notes = (obs2.result.elements ?? []).find(
    (e) => String(e.label).includes('Notes') || String(e.role).toLowerCase().includes('text'),
  );
  assert.ok(notes, `expected Notes text widget in AT-SPI2 tree, got ${JSON.stringify(obs2.result.elements)}`);
  const x11BeforeType = probeX11State();
  const typed = await a.call('act', {
    lease_id: la.result.lease_id,
    snapshot_id: obs2.result.snapshot_id,
    kind: {
      action: 'type_text',
      target: { kind: 'element', element_id: notes.element_id, element_token: notes.element_token },
      text: 'Line one\nLine two',
      clear_first: true,
      newline_mode: 'enter',
    },
  });
  assert.equal(typed.ok, true, JSON.stringify(typed));
  assertNoX11Steal('type_text', x11BeforeType, probeX11State());
  const obs3 = await a.call('observe', { lease_id: la.result.lease_id, disable_diffing: true });
  assert.equal(obs3.ok, true, JSON.stringify(obs3));
  const tree3 = String(obs3.result.tree_markdown ?? '');
  assert.ok(
    tree3.includes('Line one') && tree3.includes('Line two'),
    `expected multiline text readback in AT-SPI2 tree, got: ${tree3}`,
  );

  // Verify read_text preserves newlines cleanly over NDJSON.
  const notes3 = (obs3.result.elements ?? []).find(
    (e) => String(e.label).includes('Notes') || String(e.role).toLowerCase().includes('text'),
  );
  assert.ok(notes3, 'expected Notes element in obs3');
  const rt = await a.call('read_text', {
    lease_id: la.result.lease_id,
    snapshot_id: obs3.result.snapshot_id,
    target: { element_id: notes3.element_id, element_token: notes3.element_token },
  });
  assert.equal(rt.ok, true, JSON.stringify(rt));
  assert.ok(String(rt.result.text).includes('Line one') && String(rt.result.text).includes('Line two'), JSON.stringify(rt));

  // Verify background GTK3 GtkComboBoxText selection via AT-SPI2 Selection/Action without focus steal.
  const combo = (obs3.result.elements ?? []).find(
    (e) => String(e.role).toLowerCase().includes('combo') || String(e.label).includes('Region'),
  );
  assert.ok(combo, `expected Region combo box in AT-SPI2 tree, got ${JSON.stringify(obs3.result.elements)}`);
  const x11BeforeSelect = probeX11State();
  const sel = await a.call('act', {
    lease_id: la.result.lease_id,
    snapshot_id: obs3.result.snapshot_id,
    kind: {
      action: 'select_option',
      target: { element_id: combo.element_id, element_token: combo.element_token },
      value: 'Gamma',
    },
  });
  assert.equal(sel.ok, true, JSON.stringify(sel));
  assertNoX11Steal('select_option', x11BeforeSelect, probeX11State());
  const obs4 = await a.call('observe', { lease_id: la.result.lease_id, disable_diffing: true });
  assert.equal(obs4.ok, true, JSON.stringify(obs4));
  assert.ok(
    String(obs4.result.tree_markdown ?? '').includes('Region: Gamma'),
    `expected Region: Gamma after background combo select, got: ${obs4.result.tree_markdown}`,
  );

  const fga = await a.call('foreground', { lease_id: la.result.lease_id, reason: 'ci-a', duration_ms: 5000 });
  assert.equal(fga.ok, true, JSON.stringify(fga));

  const fgb1 = await b.call('foreground', { lease_id: lb.result.lease_id, reason: 'ci-b', duration_ms: 5000 });
  assert.equal(fgb1.ok, false);
  assert.equal(fgb1.error.code, 'foreground_busy');

  a.proc.kill('SIGKILL');
  await new Promise((r) => a.proc.once('exit', r));

  const fgb2 = await b.call('foreground', { lease_id: lb.result.lease_id, reason: 'ci-b-takeover', duration_ms: 2000 });
  assert.equal(fgb2.ok, true, JSON.stringify(fgb2));

  const endFg = await b.call('end_foreground', {
    lease_id: lb.result.lease_id,
    foreground_id: fgb2.result.foreground_id,
  });
  assert.equal(endFg.ok, true, JSON.stringify(endFg));
  await b.call('shutdown');
  console.log(`Linux live E2E PASS (displays=${displays.result.length}, clicks=1, flock SIGKILL takeover OK)`);
} finally {
  a.proc.kill('SIGKILL');
  b.proc.kill('SIGKILL');
}
