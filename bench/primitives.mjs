#!/usr/bin/env node
// One side of a latency run: native + MCP primitives against a small target app, every sample
// witnessed for focus steals and pointer moves. Writes a sealed receipt with raw samples.
//   node bench/primitives.mjs [--n 25] [--strict-cursor] [--out file.json]
// COMPUTAH_ROOT=<checkout> measures that checkout's build with this harness.
import { execFileSync } from 'node:child_process';
import { mkdirSync, writeFileSync } from 'node:fs';
import os from 'node:os';
import { dirname } from 'node:path';
import {
  gitInfo,
  holdFront,
  load1,
  machineInfo,
  round2,
  seal,
  startMcpClient,
  startNativeClient,
  startWitness,
  summarize,
} from './lib.mjs';

const args = process.argv.slice(2);
const opt = (name, fallback) => (args.includes(name) ? args[args.indexOf(name) + 1] : fallback);
const outPath = opt('--out');
const iterations = Number(opt('--n', 10));
const strictCursor = args.includes('--strict-cursor');

// Per-OS target: an app to read/click, the node whose text proves a click landed, and which
// button to press given the current text (so repeated clicks keep changing the text).
const TARGETS = {
  darwin: {
    label: 'Calculator',
    find: (apps) => apps.find((a) => a.app_id === 'com.apple.calculator'),
    mcpApp: 'Calculator',
    open: true,
    // The display is the first static text with a value ("Edit field" label on macOS 27, unlabeled on 26).
    effect: `(n) => n.role === "AXStaticText" && n.value != null ? String(n.value) : undefined`,
    button: `(t) => t === "0" ? ["7"] : ["Clear", "All Clear", "C", "AC"]`,
  },
  linux: {
    label: 'GTK fixture (tests/e2e/linux-gtk-app.py)',
    find: (apps) => apps.find((a) => a.pid === Number(process.env.APP_PID)),
    open: false,
    effect: `(n) => /^Clicks: /.test(n.label ?? "") ? n.label : undefined`,
    button: `() => ["Increment Counter"]`,
  },
  win32: {
    label: 'WinForms fixture (tests/fixtures/windows, list mode)',
    find: (apps) => apps.find((a) => a.pid === Number(process.env.APP_PID)),
    open: false,
    effect: `(n) => /^Last: /.test(n.label ?? "") ? n.label : undefined`,
    button: `(t) => t === "Last: Item A" ? ["Item B"] : ["Item A"]`,
  },
};
const target = TARGETS[process.platform];
if (!target) {
  process.stderr.write(`primitives: no benchmark target defined for ${process.platform}\n`);
  process.exit(2);
}

const witness = startWitness();
const native = startNativeClient();
const checkedNative = async (method, params = {}) => {
  const res = await native.call(method, params);
  if (!res.msg?.ok) throw new Error(`native.${method} failed: ${JSON.stringify(res.msg)}`);
  if (process.platform === 'win32' && method === 'observe') {
    if (!res.msg.result?.elements?.length) throw new Error('Empty UIA read');
    if (params.include_screenshot && !res.msg.result.screenshot?.data_url) throw new Error('Empty capture');
  }
  return res;
};

let mcp;
let stopDecoy = () => {};
try {
  if (process.platform === 'win32' && process.env.PERF_MACHINE) stopDecoy = await holdFront('perf user app');
  const selfTest = await witness.selfTest();
  const loadNow = async () => (process.platform === 'win32' ? [await load1()] : os.loadavg().map(round2));
  const load = { before: await loadNow() };

  let app = target.find((await checkedNative('apps')).msg.result ?? []);
  const mcpApp = target.mcpApp ?? app?.name ?? app?.app_id;
  const cold = await witness.watch(async () => {
    const start = performance.now();
    mcp = startMcpClient(['--app', mcpApp]);
    const init = await mcp.init();
    const ms = performance.now() - start;
    if (!init.msg.result?.protocolVersion) throw new Error('MCP initialization failed');
    return { ms, init };
  });
  const initRes = cold.value.init;
  const repl = async (code) => {
    const r = await mcp.repl(code);
    if (r.isError) throw new Error(r.text);
    return r.ms;
  };
  const APP = JSON.stringify(mcpApp);
  if (target.open) await repl(`await computer.getApp(${APP}).open(); return "ok";`);
  app = target.find((await checkedNative('apps')).msg.result ?? []);
  if (!app) throw new Error(`target ${target.label} not found in native apps()`);
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  // Windows: a window that takes the foreground, kept open, is the other app. holdFront waits until it holds it.
  const toFront = async () => {
    if (process.platform === 'darwin') execFileSync('osascript', ['-e', 'tell application "Finder" to activate']);
    if (process.platform === 'win32') {
      stopDecoy();
      stopDecoy = await holdFront('perf focus decoy');
    }
    await sleep(1000);
  };
  // Launching can activate the target; hand focus to another app so a steal by the target is visible.
  if ((await witness.snapshot())?.pid === app.pid) await toFront();
  // Live probe (perf machines only; it moves focus): a real app switch inside watch() must register
  // as a focus steal, otherwise the witness is blind and the run cannot pass.
  let liveProbe = null;
  if (process.env.PERF_MACHINE) {
    const w = await witness.watch(async () => {
      if (process.platform === 'darwin') {
        // Bring the (already open) target itself to the front: exactly the event a steal looks like.
        execFileSync('osascript', ['-e', `tell application "${mcpApp}" to activate`]);
        await sleep(800);
      } else if (process.platform === 'win32') {
        const closeProbe = await holdFront('perf live probe');
        try { await sleep(500); } finally { closeProbe(); }
      } else {
        const gtk = 'import gi; gi.require_version("Gtk", "3.0"); from gi.repository import Gtk, GLib; w = Gtk.Window(title="perf live probe"); w.show_all(); w.present(); GLib.timeout_add(1200, Gtk.main_quit); Gtk.main()';
        execFileSync('python3', ['-c', gtk], { stdio: 'ignore' });
      }
    });
    liveProbe = w.focusStole === true;
    if (process.platform === 'darwin' || (await witness.snapshot())?.pid === app.pid) await toFront();
    else await sleep(1000);
  }
  const frontBefore = await witness.snapshot();
  if (process.platform === 'win32' && !frontBefore?.pid) throw new Error('No foreground witness');
  if (frontBefore?.pid === app.pid) throw new Error(`${target.label} is frontmost before measuring; focus steals would be invisible`);

  const metrics = {};
  // Sentinel: paired.mjs --sentinel-ms adds a known delay to the candidate to prove the gate fires.
  const injectMs = Number(process.env.PERF_INJECT_MS ?? 0);
  const measure = async (name, inner) => {
    const fn = injectMs > 0 ? async () => (await inner()) + (await sleep(injectMs), injectMs) : inner;
    for (let i = 0; i < 2; i++) await fn();
    const samples = [];
    let focusSteals = 0;
    let cursorMoves = 0;
    for (let i = 0; i < iterations; i++) {
      const w = await witness.watch(fn);
      focusSteals += w.focusStole ? 1 : 0;
      cursorMoves += w.cursorMoved ? 1 : 0;
      samples.push(round2(w.value));
    }
    metrics[name] = { name, ...summarize(samples), focusSteals, cursorMoves, samples };
  };

  await measure('native.displays', async () => (await checkedNative('displays')).ms);
  await measure('native.apps', async () => (await checkedNative('apps')).ms);
  const lease = (await checkedNative('start', { session_id: 'bench-native', app_id: app.app_id })).msg.result?.lease_id;
  if (!lease) throw new Error('native.start returned no lease_id');
  await measure('native.windows', async () => (await checkedNative('windows', { lease_id: lease })).ms);
  await measure('native.observe', async () => (await checkedNative('observe', { lease_id: lease, disable_diffing: true })).ms);
  await measure('native.screenshot', async () =>
    (await checkedNative('observe', { lease_id: lease, include_screenshot: true, disable_diffing: true })).ms,
  );
  await native.call('stop', { lease_id: lease });

  // MCP numbers are full JSON-RPC round trips, the latency an agent actually waits for.
  await measure('mcp.displays', () => repl('return (await computer.listDisplays()).length;'));
  await measure('mcp.readNodes', () => repl(`return (await computer.getApp(${APP}).readNodes()).nodes.length;`));
  await measure('mcp.screenshot', () => repl(`await computer.getApp(${APP}).screenshot(); return "ok";`));
  // Background click, end to end: read the tree, click, then re-read until the app shows the effect.
  // The clock stops only when the click is visible in a fresh read, never on the action receipt.
  await measure('mcp.click_verified', () =>
    repl(`
      const c = computer.getApp(${APP});
      const effect = ${target.effect};
      const button = ${target.button};
      const text = (nodes) => nodes.map(effect).find((v) => v !== undefined);
      let nodes = (await c.readNodes()).nodes;
      const before = text(nodes);
      if (before === undefined) throw new Error("effect node not found");
      const labels = button(before);
      const btn = nodes.find((n) => labels.includes(n.label));
      if (!btn) throw new Error("button not found: " + labels);
      await c.click(btn);
      for (let i = 0; i < 100; i++) {
        nodes = (await c.readNodes()).nodes;
        const after = text(nodes);
        if (${process.platform === 'win32'} ? after === 'Last: ' + labels[0] : after !== undefined && after !== before) return i;
      }
      throw new Error("click effect not observed");
    `),
  );

  const front = await witness.snapshot();
  if (target.open) await repl(`await computer.stop(${APP});`);
  load.after = await loadNow();

  const focusSteals = Object.values(metrics).reduce((s, m) => s + m.focusSteals, Number(cold.focusStole));
  const cursorMoves = Object.values(metrics).reduce((s, m) => s + m.cursorMoves, Number(cold.cursorMoved));
  const targetFrontmost = front ? front.pid === app.pid : null;
  const passed =
    selfTest.passed === true && liveProbe !== false && targetFrontmost === false && focusSteals === 0 && (!strictCursor || cursorMoves === 0);
  const report = seal({
    schema: 'computah.perf/v1',
    suite: 'primitives',
    machine: machineInfo(),
    git: gitInfo(),
    target: target.label,
    iterations,
    injectMs,
    timestamp: new Date().toISOString(),
    load,
    mcpColdMs: round2(cold.value.ms),
    mcpInitMs: round2(initRes.ms),
    witness: {
      kind: witness.kind,
      selfTest: selfTest.passed === true,
      liveProbe,
      frontmost: front,
      targetFrontmost,
      strictCursor,
      focusSteals,
      cursorMoves,
      verdict: passed ? 'pass' : 'fail',
    },
    metrics,
  });

  if (outPath) {
    mkdirSync(dirname(outPath), { recursive: true });
    writeFileSync(outPath, `${JSON.stringify(report, null, 2)}\n`, 'utf8');
  }
  const brief = Object.values(metrics).map((m) => `${m.name.padEnd(20)} p50 ${m.p50} ms  p95 ${m.p95} ms  n=${m.n}`);
  process.stderr.write(`${brief.join('\n')}\nwitness ${report.witness.verdict} (${witness.kind})\n`);
  if (!outPath) process.stdout.write(`${JSON.stringify(report, null, 2)}\n`);
  if (!passed) process.exitCode = 1;
} finally {
  stopDecoy();
  native.close();
  mcp?.close();
  witness.close();
}
