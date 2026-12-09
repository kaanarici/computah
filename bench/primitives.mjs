#!/usr/bin/env node
import { mkdirSync, writeFileSync } from 'node:fs';
import { dirname } from 'node:path';
import { startMacWitness, startMcpClient, startNativeClient, summarize } from './lib.mjs';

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
    const before = await witness.snapshot();
    const ms = await fn();
    const after = await witness.snapshot();
    if (before && after) {
      if (before.pid !== after.pid) {
        focusSteals++;
        metricFocusSteals++;
      }
      if (Math.hypot(before.x - after.x, before.y - after.y) > 2) {
        cursorMoves++;
        metricCursorMoves++;
      }
    }
    samples.push(ms);
  }
  return { name, ...summarize(samples), focusSteals: metricFocusSteals, cursorMoves: metricCursorMoves };
}

try {
  const initRes = await mcp.init();
  const results = [];

  // Native direct primitives
  results.push(await measureBg('native.displays', async () => (await native.call('displays')).ms));
  results.push(await measureBg('native.apps', async () => (await native.call('apps')).ms));

  // Ensure Calculator is open via MCP for read/click/screenshot benchmarks
  const openCalc = await mcp.repl(`const c = computer.getApp("Calculator"); await c.open(); return (await c.readNodes()).nodes.length;`);
  if (openCalc.isError) throw new Error(`open Calculator failed: ${openCalc.text}`);

  const appsResp = await native.call('apps');
  const calc = (appsResp.msg.result ?? []).find((a) => a.app_id === 'com.apple.calculator');
  if (calc) {
    const leaseResp = await native.call('start', { session_id: 'bench-native', app_id: calc.app_id });
    const leaseId = leaseResp.msg.result?.lease_id;
    if (leaseId) {
      results.push(
        await measureBg('native.windows.calc', async () => (await native.call('windows', { lease_id: leaseId })).ms),
      );
      results.push(
        await measureBg(
          'native.observe.calc',
          async () => (await native.call('observe', { lease_id: leaseId, disable_diffing: true })).ms,
        ),
      );
      results.push(
        await measureBg(
          'native.screenshot.calc',
          async () =>
            (await native.call('observe', { lease_id: leaseId, include_screenshot: true, disable_diffing: true })).ms,
        ),
      );
      await native.call('stop', { lease_id: leaseId });
    }
  }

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
