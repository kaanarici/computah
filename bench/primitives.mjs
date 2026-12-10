#!/usr/bin/env node
import { execFileSync } from 'node:child_process';
import { mkdirSync, writeFileSync } from 'node:fs';
import os from 'node:os';
import { dirname } from 'node:path';
import { REPO_ROOT, startMacWitness, startMcpClient, startNativeClient, summarize } from './lib.mjs';

function getGitSha() {
  try {
    return execFileSync('git', ['rev-parse', '--short', 'HEAD'], {
      cwd: REPO_ROOT,
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'ignore'],
      timeout: 2000,
    }).trim() || null;
  } catch {
    return null;
  }
}

const args = process.argv.slice(2);
const outIdx = args.indexOf('--out');
const outPath = outIdx >= 0 ? args[outIdx + 1] : undefined;
const iterations = Number(args.includes('--n') ? args[args.indexOf('--n') + 1] : 10);

const witness = startMacWitness();
const native = startNativeClient();
const mcp = startMcpClient(['--app', 'Calculator', '--app', 'TextEdit']);

let focusSteals = 0;
let cursorMoves = 0;

const strictCursor = args.includes('--strict-cursor');

async function measureBg(name, fn, n = iterations) {
  for (let i = 0; i < 2; i++) await fn();
  const samples = [];
  let metricFocusSteals = 0;
  let metricCursorMoves = 0;
  for (let i = 0; i < n; i++) {
    const { value: ms, focusStole, cursorMoved } = await witness.watch(fn);
    if (focusStole) {
      focusSteals++;
      metricFocusSteals++;
    }
    if (cursorMoved) {
      cursorMoves++;
      metricCursorMoves++;
    }
    samples.push(ms);
  }
  return { name, ...summarize(samples), focusSteals: metricFocusSteals, cursorMoves: metricCursorMoves };
}

try {
  const initRes = await mcp.init();
  const results = [];

  const checkedNative = async (method, params = {}) => {
    const res = await native.call(method, params);
    if (!res.msg?.ok) {
      throw new Error(`native.${method} failed: ${JSON.stringify(res.msg)}`);
    }
    return res.ms;
  };

  // Native direct primitives
  results.push(await measureBg('native.displays', () => checkedNative('displays')));
  results.push(await measureBg('native.apps', () => checkedNative('apps')));

  // Ensure Calculator is open via MCP for read/click/screenshot benchmarks
  const openCalc = await mcp.repl(`const c = computer.getApp("Calculator"); await c.open(); return (await c.readNodes()).nodes.length;`);
  if (openCalc.isError) throw new Error(`open Calculator failed: ${openCalc.text}`);

  const appsResp = await native.call('apps');
  if (!appsResp.msg?.ok) throw new Error(`native.apps failed: ${JSON.stringify(appsResp.msg)}`);
  const calc = (appsResp.msg.result ?? []).find((a) => a.app_id === 'com.apple.calculator');
  if (!calc) throw new Error('Calculator not found in native.apps after open()');
  const leaseResp = await native.call('start', { session_id: 'bench-native', app_id: calc.app_id });
  if (!leaseResp.msg?.ok) throw new Error(`native.start failed: ${JSON.stringify(leaseResp.msg)}`);
  const leaseId = leaseResp.msg.result?.lease_id;
  if (!leaseId) throw new Error('native.start returned no lease_id');
  results.push(await measureBg('native.windows.calc', () => checkedNative('windows', { lease_id: leaseId })));
  results.push(
    await measureBg('native.observe.calc', () => checkedNative('observe', { lease_id: leaseId, disable_diffing: true })),
  );
  results.push(
    await measureBg('native.screenshot.calc', () =>
      checkedNative('observe', { lease_id: leaseId, include_screenshot: true, disable_diffing: true }),
    ),
  );
  await native.call('stop', { lease_id: leaseId });

  // MCP end-to-end primitives (includes JSON-RPC + QuickJS VM + helper IPC)
  results.push(
    await measureBg('mcp.displays', async () => {
      const r = await mcp.repl('return (await computer.listDisplays()).length;');
      if (r.isError) throw new Error(r.text);
      return r.ms;
    }),
  );
  results.push(
    await measureBg('mcp.readNodes.calc', async () => {
      const r = await mcp.repl('return (await computer.getApp("Calculator").readNodes()).nodes.length;');
      if (r.isError) throw new Error(r.text);
      return r.ms;
    }),
  );
  results.push(
    await measureBg('mcp.screenshot.calc', async () => {
      const r = await mcp.repl('await computer.getApp("Calculator").screenshot(); return "ok";');
      if (r.isError) throw new Error(r.text);
      return r.ms;
    }),
  );
  results.push(
    await measureBg('mcp.click_bg.calc', async () => {
      const r = await mcp.repl(`
        const c = computer.getApp("Calculator");
        const { nodes } = await c.readNodes();
        const clear = nodes.find((n) => n.label === "All Clear" || n.label === "Clear" || n.label === "AC" || n.label === "C");
        const t0 = Date.now();
        await c.click(clear);
        return Date.now() - t0;
      `);
      if (r.isError) throw new Error(r.text);
      return r.ms;
    }),
  );

  await mcp.repl('await computer.stop("Calculator");');

  const report = {
    suite: 'primitives',
    platform: process.platform,
    arch: process.arch,
    machine: {
      chip: os.cpus()[0]?.model ?? 'unknown',
      osRelease: os.release(),
      osVersion: typeof os.version === 'function' ? os.version() : undefined,
      loadAvg: os.loadavg().map((n) => Number(n.toFixed(2))),
      gitSha: getGitSha(),
    },
    iterations,
    strictCursor,
    timestamp: new Date().toISOString(),
    mcpInitMs: Number(initRes.ms.toFixed(2)),
    invariants: {
      focusSteals,
      cursorMoves,
      passed: focusSteals === 0 && (!strictCursor || cursorMoves === 0),
    },
    metrics: Object.fromEntries(results.map((r) => [r.name, r])),
  };

  if (outPath) {
    mkdirSync(dirname(outPath), { recursive: true });
    writeFileSync(outPath, `${JSON.stringify(report, null, 2)}\n`, 'utf8');
  }
  process.stdout.write(`${JSON.stringify(report, null, 2)}\n`);
  if (!report.invariants.passed) process.exitCode = 1;
} finally {
  native.close();
  mcp.close();
  witness.close();
}
