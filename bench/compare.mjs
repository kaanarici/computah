#!/usr/bin/env node
import { readFileSync } from 'node:fs';

const [basePath, candPath] = process.argv.slice(2);
const threshold = Number(process.env.BENCH_MAX_RATIO ?? '1.2');

if (!basePath || !candPath) {
  process.stderr.write('Usage: node bench/compare.mjs <baseline.json> <candidate.json>\n');
  process.exit(2);
}

const base = JSON.parse(readFileSync(basePath, 'utf8'));
const cand = JSON.parse(readFileSync(candPath, 'utf8'));
let regressed = false;

if (base.suite === 'primitives' && cand.suite === 'primitives') {
  console.log(`Metric                        Baseline p50   Candidate p50   Ratio   Status`);
  console.log(`---------------------------------------------------------------------------`);
  for (const [name, b] of Object.entries(base.metrics ?? {})) {
    const c = cand.metrics?.[name];
    if (!c) {
      console.log(`${name.padEnd(28)}  ${String(b.p50).padStart(9)} ms       MISSING   -----   REGRESSION`);
      regressed = true;
      continue;
    }
    const ratio = b.p50 > 0 ? c.p50 / b.p50 : 1;
    const slow = ratio > threshold && c.p50 - b.p50 > 2.0;
    if (slow) regressed = true;
    console.log(
      `${name.padEnd(28)}  ${String(b.p50).padStart(9)} ms   ${String(c.p50).padStart(10)} ms   ${ratio.toFixed(2)}x   ${slow ? 'REGRESSION' : 'OK'}`,
    );
  }
  if (!cand.invariants?.passed) {
    console.log(`FAIL: invariants violated (focusSteals=${cand.invariants?.focusSteals}, cursorMoves=${cand.invariants?.cursorMoves})`);
    regressed = true;
  }
} else if (base.suite === 'workflows' && cand.suite === 'workflows') {
  console.log(`Workflow                      Baseline       Candidate       Status`);
  console.log(`-------------------------------------------------------------------`);
  for (const bw of base.workflows ?? []) {
    const cw = (cand.workflows ?? []).find((w) => w.name === bw.name);
    if (!cw) {
      console.log(`${bw.name.padEnd(28)}  ${bw.passed ? 'PASS' : 'FAIL'} ${String(bw.ms).padStart(6)}ms   MISSING         FAIL`);
      regressed = true;
      continue;
    }
    const failed = !cw.passed;
    const slow = cw.passed && bw.ms > 0 && cw.ms / bw.ms > threshold && cw.ms - bw.ms > 50;
    if (failed || slow) regressed = true;
    console.log(
      `${bw.name.padEnd(28)}  ${bw.passed ? 'PASS' : 'FAIL'} ${String(bw.ms).padStart(6)}ms   ${cw.passed ? 'PASS' : 'FAIL'} ${String(cw.ms).padStart(6)}ms   ${failed ? 'FAIL' : slow ? 'SLOW' : 'OK'}`,
    );
  }
  if (cand.allPassed === false) {
    console.log('FAIL: candidate workflow suite reported allPassed=false');
    regressed = true;
  }
} else {
  process.stderr.write(
    `Incompatible or unrecognized benchmark suites: baseline=${JSON.stringify(base?.suite)} candidate=${JSON.stringify(cand?.suite)}\n`,
  );
  process.exit(2);
}

process.exit(regressed ? 1 : 0);
