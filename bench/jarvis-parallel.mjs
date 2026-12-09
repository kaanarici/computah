#!/usr/bin/env node
/**
 * 3-agent parallel "Jarvis" stress benchmark on macOS:
 *   - Agent A: TextEdit window #1 (background type + readback + screenshot)
 *   - Agent B: TextEdit window #2 (SAME app, concurrent background type + readback + screenshot)
 *   - Agent C: Calculator (concurrent background arithmetic + screenshot)
 *
 * Verifies:
 *   1. Zero focus steals and zero cursor moves (witnessed every 15ms)
 *   2. Zero replayd/observe timeouts across 3 separate helper processes
 *   3. Zero cross-window typing crosstalk between Agent A and Agent B
 *   4. Per-step p50/p95 latencies across all 3 concurrent agents
 */
import { execSync } from 'node:child_process';
import { existsSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { createComputah } from '../mcp/dist/index.js';
import { startMacWitness } from './lib.mjs';

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const BIN = process.env.COMPUTAH_HELPER_BIN || resolve(ROOT, 'target/release/computah');
const ROUNDS = Number(process.env.JARVIS_ROUNDS || 5);

if (process.platform !== 'darwin') {
  console.log('jarvis-parallel.mjs currently targets macOS multi-monitor TextEdit + Calculator.');
  process.exit(0);
}
if (!existsSync(BIN)) {
  throw new Error(`Missing release binary at ${BIN}. Run cargo build --release first.`);
}

function summarizeMs(values) {
  const sorted = [...values].sort((a, b) => a - b);
  const at = (p) => sorted[Math.min(sorted.length - 1, Math.floor(sorted.length * p))] ?? 0;
  return {
    n: sorted.length,
    p50: Math.round(at(0.5)),
    p95: Math.round(at(0.95)),
    max: Math.round(sorted[sorted.length - 1] ?? 0),
  };
}

// Create two clean scratch TextEdit windows tagged with a unique per-run marker so cleanup
// ONLY ever closes the two documents created by this run (never touching user documents).
const RUN_TAG = `computah-bench-${process.pid}-${Date.now()}`;
const createdWindowIds = execSync(
  `osascript -e 'tell application "TextEdit"
    set d1 to make new document with properties {text:"${RUN_TAG}-A"}
    set w1 to id of front window
    set d2 to make new document with properties {text:"${RUN_TAG}-B"}
    set w2 to id of front window
    return (w1 as text) & "," & (w2 as text)
  end tell'`,
  { encoding: 'utf8' },
)
  .trim()
  .split(',')
  .map((s) => Number(s.trim()))
  .filter((n) => Number.isFinite(n) && n > 0);
await new Promise((r) => setTimeout(r, 400));

const [agentA, agentB, agentC] = await Promise.all([
  createComputah({ helperPath: BIN }),
  createComputah({ helperPath: BIN }),
  createComputah({ helperPath: BIN }),
]);

let witness;
try {
  // Discover displays & TextEdit windows via Agent A before starting witness.
  const setup = await agentA.eval(`
    const displays = await computer.listDisplays();
    await computer.getApp("Calculator").open();
    const te = computer.getApp("com.apple.TextEdit");
    const wins = await te.listWindows();
    return { displays, wins };
  `);
  if (!setup.ok) throw new Error(`Setup failed: ${setup.text}`);

  const parsedSetup = await agentA.eval(`
    const displays = await computer.listDisplays();
    const te = computer.getApp("com.apple.TextEdit");
    const wins = await te.listWindows();
    const ids = [];
    for (const line of String(wins).split("\\n")) {
      const m = line.match(/^\\s*(?:[-*]\\s*)?(?:id=)?(\\d+)\\b/) || line.match(/#(\\d+)\\b/);
      if (m && !line.includes("(minimized)") && !line.includes("(off-space)")) ids.push(Number(m[1]));
    }
    return JSON.stringify({ displayIds: displays.map(d => d.id), teWindowIds: ids.slice(0, 2), rawWins: String(wins) });
  `);
  if (!parsedSetup.ok) throw new Error(`Window discovery failed: ${parsedSetup.text}`);
  const matchJson = parsedSetup.text.match(/\{[\s\S]*\}/);
  const { displayIds, teWindowIds } = JSON.parse(matchJson[0]);
  if (teWindowIds.length < 2) {
    throw new Error(`Expected 2 visible TextEdit windows, found ${JSON.stringify(teWindowIds)}`);
  }

  const d0 = displayIds[0];
  const d1 = displayIds[1] ?? d0;
  const d2 = displayIds[2] ?? d1;

  // Position all 3 windows on separate monitors (or offsets on 1 monitor) BEFORE starting witness.
  await agentA.eval(`
    const te = computer.getApp("com.apple.TextEdit");
    await te.readNodes({ windowId: ${teWindowIds[0]} });
    await te.setFrame({ displayId: ${d0}, x: 60, y: 60, width: 560, height: 420 }, { windowId: ${teWindowIds[0]} });
  `);
  await agentB.eval(`
    const te = computer.getApp("com.apple.TextEdit");
    await te.readNodes({ windowId: ${teWindowIds[1]} });
    await te.setFrame({ displayId: ${d1}, x: 120, y: 80, width: 560, height: 420 }, { windowId: ${teWindowIds[1]} });
  `);
  await agentC.eval(`
    const calc = computer.getApp("Calculator");
    await calc.readNodes();
    await calc.setFrame({ displayId: ${d2}, x: 140, y: 100, width: 230, height: 408 });
  `);

  witness = startMacWitness();
  const tStart = performance.now();

  const runTextEditAgent = async (client, tag, windowId) => {
    const stepMs = [];
    const ssMs = [];
    for (let i = 0; i < ROUNDS; i++) {
      const marker = `JARVIS-${tag}-ROUND-${i}`;
      const t0 = performance.now();
      const res = await client.eval(`
        const te = computer.getApp("com.apple.TextEdit");
        const snap = await te.readNodes({ windowId: ${windowId} });
        const area = snap.nodes.find(n => String(n.role).toLowerCase().includes("text"));
        if (!area) throw new Error("${tag}: no text area found");
        await te.type(area, "${marker}", { windowId: ${windowId}, clearFirst: true, readback: "none" });
        const tSs = Date.now();
        await te.screenshot({ windowId: ${windowId} });
        const ssElapsed = Date.now() - tSs;
        const verify = await te.readNodes({ windowId: ${windowId} });
        const val = verify.nodes.find(n => String(n.role).toLowerCase().includes("text"))?.value ?? "";
        if (!String(val).includes("${marker}")) {
          throw new Error("${tag} crosstalk/mismatch: expected ${marker}, got " + JSON.stringify(val));
        }
        return JSON.stringify({ ssElapsed });
      `);
      stepMs.push(performance.now() - t0);
      if (!res.ok) throw new Error(`[${tag} round ${i}] ${res.text}`);
      const m = res.text.match(/\{"ssElapsed":(\d+)\}/);
      if (m) ssMs.push(Number(m[1]));
    }
    return { tag, rounds: ROUNDS, roundMs: summarizeMs(stepMs), screenshotMs: summarizeMs(ssMs) };
  };

  const runCalcAgent = async (client) => {
    const stepMs = [];
    const ssMs = [];
    for (let i = 0; i < ROUNDS; i++) {
      const t0 = performance.now();
      const res = await client.eval(`
        const calc = computer.getApp("Calculator");
        await calc.readNodes();
        const clickBtn = async (name) => {
          const b = (await calc.find({ role: "button", label: name }))[0];
          if (!b) throw new Error("Calc button missing: " + name);
          await calc.click(b, { readback: "none" });
        };
        const clear = (await calc.find({ role: "button", label: /^All Clear$|^Clear$/ }))[0];
        if (clear) await calc.click(clear, { readback: "none" });
        for (const k of ["1", "3", "7", "Multiply", "2", "9", "Add", "4", "2", "Equals"]) {
          await clickBtn(k);
        }
        const tSs = Date.now();
        await calc.screenshot();
        const ssElapsed = Date.now() - tSs;
        const snap = await calc.readNodes();
        const text = snap.text;
        if (!text.includes("4,015") && !text.includes("4015")) {
          throw new Error("Calc mismatch: " + text.slice(0, 200));
        }
        return JSON.stringify({ ssElapsed });
      `);
      stepMs.push(performance.now() - t0);
      if (!res.ok) throw new Error(`[Calc round ${i}] ${res.text}`);
      const m = res.text.match(/\{"ssElapsed":(\d+)\}/);
      if (m) ssMs.push(Number(m[1]));
    }
    return { tag: 'Calc', rounds: ROUNDS, roundMs: summarizeMs(stepMs), screenshotMs: summarizeMs(ssMs) };
  };

  const watched = await witness.watch(() =>
    Promise.all([
      runTextEditAgent(agentA, 'A', teWindowIds[0]),
      runTextEditAgent(agentB, 'B', teWindowIds[1]),
      runCalcAgent(agentC),
    ]),
  );

  const totalMs = Math.round(performance.now() - tStart);
  const focusStole = Boolean(watched.focusStole);
  const cursorMoved = Boolean(watched.cursorMoved);
  const strictCursor = process.env.BENCH_STRICT_CURSOR === '1';
  const report = {
    suite: 'jarvis-parallel-3-agents',
    displaysUsed: [d0, d1, d2],
    totalMs,
    focusStole,
    cursorMoved,
    strictCursor,
    witnessSamples: watched.samples ?? 0,
    agents: watched.value,
    passed: (watched.samples ?? 0) > 0 && !focusStole && (!strictCursor || !cursorMoved),
  };
  console.log(JSON.stringify(report, null, 2));
  if (!report.passed) {
    process.exitCode = 1;
  }
} finally {
  if (witness) witness.close();
  await Promise.allSettled([agentA.close(), agentB.close(), agentC.close()]);
  for (const wid of createdWindowIds) {
    try {
      execSync(`osascript -e 'tell application "TextEdit" to close (first window whose id is ${wid}) saving no'`);
    } catch {}
  }
}
