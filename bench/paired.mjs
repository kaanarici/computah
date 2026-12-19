#!/usr/bin/env node
// Paired base-vs-candidate latency run on ONE machine with ONE harness (this checkout's bench/).
// Rounds alternate AB/BA so drift and warm-up hit both sides equally; each side run waits for idle.
//   node bench/paired.mjs --base <checkout> --cand <checkout> [--rounds 6] [--n 10] --out receipt.json
// Each checkout must already be built (target/release/computah + mcp/dist). Exits 1 on a regression
// or a witness failure. Rule: see RULE below and bench/README.md.
import { spawnSync } from 'node:child_process';
import { existsSync, mkdtempSync, readFileSync, writeFileSync } from 'node:fs';
import os from 'node:os';
import { join, resolve } from 'node:path';
import { HARNESS_ROOT, machineInfo, round2, seal, summarize, waitForIdle } from './lib.mjs';

const args = process.argv.slice(2);
const opt = (name, fallback) => (args.includes(name) ? args[args.indexOf(name) + 1] : fallback);
const dirs = { base: opt('--base'), cand: opt('--cand') };
const rounds = Number(opt('--rounds', 6));
const n = Number(opt('--n', 10));
const outPath = opt('--out');
const sentinelMs = Number(opt('--sentinel-ms', 0));
// End-to-end workflows (Calculator, TextEdit, safety refusals) are macOS-only; k repeats per side-run
// so slowdowns that only appear on later iterations in one process still show up.
const wfRepeat = process.platform === 'darwin' ? Number(opt('--workflows', 3)) : 0;
if (!dirs.base || !dirs.cand || !outPath) {
  process.stderr.write('usage: paired.mjs --base <dir> --cand <dir> [--rounds 6] [--n 10] --out <receipt.json>\n');
  process.exit(2);
}

const RULE = {
  maxRatio: Number(process.env.PERF_MAX_RATIO ?? 1.2),
  minDeltaMs: Number(process.env.PERF_MIN_DELTA_MS ?? 2),
  minSlowerRounds: Math.ceil((rounds * 5) / 6),
  text: 'regression = pooled candidate p50 > maxRatio x base p50, AND > minDeltaMs slower, AND candidate slower in >= minSlowerRounds of the interleaved rounds; any candidate witness failure also fails',
};

const shaOf = (dir) => {
  const f = join(dir, '.perf-sha');
  if (existsSync(f)) return readFileSync(f, 'utf8').trim();
  const r = spawnSync('git', ['-C', dir, 'rev-parse', 'HEAD'], { encoding: 'utf8' });
  return r.status === 0 ? r.stdout.trim() : null;
};

const tmp = mkdtempSync(join(os.tmpdir(), 'computah-paired-'));
const runs = { base: [], cand: [] };
const schedule = [];
for (let r = 0; r < rounds; r++) {
  const order = args.includes('--abab') || r % 2 === 0 ? ['base', 'cand'] : ['cand', 'base'];
  for (const side of order) {
    // The macOS shared daemon outlives its clients; kill it so a side never talks to the other side's
    // build. Only on perf machines: on a laptop this would kill the user's own computah sessions.
    if (process.platform === 'darwin' && process.env.PERF_MACHINE) spawnSync('pkill', ['-f', 'computah --serve-socket']);
    const idle = await waitForIdle();
    const out = join(tmp, `${side}-${r}.json`);
    const res = spawnSync(
      process.execPath,
      [join(HARNESS_ROOT, 'bench', 'primitives.mjs'), '--n', String(n), '--strict-cursor', '--out', out],
      { env: { ...process.env, COMPUTAH_ROOT: resolve(dirs[side]), COMPUTAH_SHA: shaOf(dirs[side]) ?? '', PERF_INJECT_MS: side === 'cand' ? String(sentinelMs) : '0' }, stdio: ['ignore', 'ignore', 'inherit'], timeout: 900_000 },
    );
    if (!existsSync(out)) {
      process.stderr.write(`paired: ${side} round ${r} produced no receipt (exit ${res.status})\n`);
      process.exit(2);
    }
    const env = { ...process.env, COMPUTAH_ROOT: resolve(dirs[side]), COMPUTAH_SHA: shaOf(dirs[side]) ?? '' };
    let workflows = null;
    if (wfRepeat > 0) {
      const wfOut = join(tmp, `${side}-${r}-wf.json`);
      spawnSync(
        process.execPath,
        [join(HARNESS_ROOT, 'bench', 'workflows.mjs'), '--repeat', String(wfRepeat), '--strict-cursor', '--out', wfOut],
        { env, stdio: ['ignore', 'ignore', 'inherit'], timeout: 900_000 },
      );
      if (!existsSync(wfOut)) {
        process.stderr.write(`paired: ${side} round ${r} workflows produced no report\n`);
        process.exit(2);
      }
      workflows = JSON.parse(readFileSync(wfOut, 'utf8')).workflows;
    }
    runs[side].push({ ...JSON.parse(readFileSync(out, 'utf8')), idle, workflows });
    schedule.push(`${r}:${side}`);
    process.stderr.write(`paired: round ${r + 1}/${rounds} ${side} done (load1 ${idle.load1}, idle ${idle.idle})\n`);
  }
}

function pool(side) {
  const list = runs[side];
  const names = Object.keys(list[0].metrics);
  const metrics = {};
  for (const name of names) {
    const samples = list.flatMap((r) => r.metrics[name]?.samples ?? []);
    metrics[name] = { name, ...summarize(samples), roundP50s: list.map((r) => r.metrics[name]?.p50 ?? null), samples };
  }
  const init = list.map((r) => r.mcpInitMs);
  metrics['mcp.initialize'] = { name: 'mcp.initialize', ...summarize(init), roundP50s: init, samples: init };
  if (list.every((r) => Number.isFinite(r.mcpColdMs))) {
    const cold = list.map((r) => r.mcpColdMs);
    metrics['mcp.cold'] = { name: 'mcp.cold', ...summarize(cold), roundP50s: cold, samples: cold };
  }
  const wfRuns = list.map((r) => (r.workflows ?? []).map((w) => ({ ...w, name: w.name.replace(/#\d+$/, '') })));
  for (const name of [...new Set(wfRuns.flat().map((w) => w.name))]) {
    const perRound = wfRuns.map((ws) => ws.filter((w) => w.name === name).map((w) => w.ms));
    const samples = perRound.flat();
    metrics[`workflow.${name}`] = { name: `workflow.${name}`, ...summarize(samples), roundP50s: perRound.map((v) => summarize(v).p50), samples };
  }
  const wfFailures = wfRuns.flat().filter((w) => !w.passed).map((w) => `${w.name}: ${w.detail}`);
  const sum = (k) => list.reduce((s, r) => s + (r.witness[k] ?? 0), 0);
  return {
    git: { sha: list[0].git.sha, dirty: list[0].git.dirty },
    target: list[0].target,
    witness: {
      kind: list[0].witness.kind,
      verdict: list.every((r) => r.witness.verdict === 'pass') ? 'pass' : 'fail',
      rounds: list.map((r) => r.witness),
      focusSteals: sum('focusSteals'),
      cursorMoves: sum('cursorMoves'),
    },
    workflowsPassed: wfFailures.length === 0,
    workflowFailures: wfFailures,
    idle: list.every((r) => r.idle.idle),
    load: list.map((r) => ({ waitedFor: r.idle, before: r.load.before, after: r.load.after })),
    metrics,
  };
}

const sides = { base: pool('base'), cand: pool('cand') };
const comparison = Object.keys(sides.base.metrics).map((name) => {
  const b = sides.base.metrics[name];
  const c = sides.cand.metrics[name];
  if (!c) return { name, regression: true, reason: 'missing in candidate' };
  const ratio = b.p50 > 0 ? c.p50 / b.p50 : 1;
  const slowerRounds = c.roundP50s.filter((v, i) => v > b.roundP50s[i]).length;
  const regression = ratio > RULE.maxRatio && c.p50 - b.p50 > RULE.minDeltaMs && slowerRounds >= RULE.minSlowerRounds;
  return { name, baseP50: b.p50, candP50: c.p50, ratio: round2(ratio), slowerRounds, regression };
});
const regressions = comparison.filter((c) => c.regression).map((c) => c.name);
const passed = sides.base.witness.verdict === 'pass' && regressions.length === 0 && sides.cand.witness.verdict === 'pass' && sides.cand.workflowsPassed;

const receipt = seal({
  schema: 'computah.perf/v1',
  suite: 'paired',
  machine: machineInfo(),
  timestamp: new Date().toISOString(),
  rounds,
  nPerRound: n,
  sentinelMs,
  schedule,
  rule: RULE,
  sides,
  comparison,
  verdict: { passed, regressions, candidateWitness: sides.cand.witness.verdict, candidateWorkflowsPassed: sides.cand.workflowsPassed },
});
writeFileSync(outPath, `${JSON.stringify(receipt, null, 2)}\n`);

console.log(`Metric               base p50   cand p50   ratio  slower  status`);
for (const c of comparison) {
  console.log(
    `${c.name.padEnd(20)} ${String(c.baseP50).padStart(8)}  ${String(c.candP50).padStart(9)}  ${String(c.ratio).padStart(5)}x  ${c.slowerRounds}/${rounds}    ${c.regression ? 'REGRESSION' : 'ok'}`,
  );
}
for (const f of sides.cand.workflowFailures) console.log(`candidate workflow FAIL ${f}`);
console.log(`witness: base ${sides.base.witness.verdict}, candidate ${sides.cand.witness.verdict}; verdict ${passed ? 'PASS' : 'FAIL'}`);
process.exit(passed ? 0 : 1);
