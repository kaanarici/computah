#!/usr/bin/env node
// Bug scenarios: one committed, runnable repro per bug. See scenarios/README.md.
//   repro new <id> --fixture <mode> --class <text> --expected <text> [--script <file>|-]
//             [--strict-witness] [--restores-front] [--user <state>] [--os <platform>] [--status pass|known-failing]
//                                    without --os/--status it runs here once and records the result
//   repro run [ids...] [--record]      run this OS's scenarios; exit 1 on any broken contract
//   repro guard [--base <ref>]         PR check: no vanished, relabelled, or edited-to-pass scenarios
//   repro list                         every scenario with its status and last recorded result
import { spawn, execFile, execFileSync } from 'node:child_process';
import { existsSync, mkdirSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { join, dirname } from 'node:path';
import { fileURLToPath } from 'node:url';
import { release } from 'node:os';
import * as bench from '../bench/lib.mjs';

const DIR = dirname(fileURLToPath(import.meta.url));
const ROOT = dirname(DIR);
const CLI = join(ROOT, 'mcp', 'dist', 'host', 'computer-use-mcp-cli.js');
const FIX = join(ROOT, 'tests', 'fixtures');
const OS = process.platform;
const APP = 'ComputahFixture';
const TIMEOUT_MS = 120_000;

const fixtureCommand = {
  darwin: (mode) => [join(FIX, 'macos', 'build', `${APP}.app`, 'Contents', 'MacOS', APP), [mode]],
  linux: (mode) => ['python3', [join(FIX, 'linux', 'fixture.py'), mode]],
  win32: (mode) => [join(FIX, 'windows', 'build', `${APP}.exe`), [mode]],
}[OS];

const git = (...args) => execFileSync('git', args, { cwd: ROOT, encoding: 'utf8' }).trim();
const load = (id) => JSON.parse(readFileSync(join(DIR, id, 'scenario.json'), 'utf8'));
const save = (s) => writeFileSync(join(DIR, s.id, 'scenario.json'), `${JSON.stringify(s, null, 2)}\n`);
const ids = () =>
  readdirSync(DIR, { withFileTypes: true })
    .filter((d) => d.isDirectory() && existsSync(join(DIR, d.name, 'scenario.json')))
    .map((d) => d.name)
    .sort();

function launchFixture(mode) {
  const [cmd, args] = fixtureCommand(mode);
  const proc = spawn(cmd, args, { stdio: ['ignore', 'pipe', 'pipe'], detached: OS !== 'win32' });
  let log = '';
  const ready = new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error(`fixture ${mode} not READY in 20 s: ${log}`)), 20_000);
    proc.stdout.on('data', (c) => {
      log += c;
      if (log.includes('READY')) clearTimeout(timer), resolve();
    });
    proc.stderr.on('data', (c) => (log += c));
    proc.on('error', (e) => (clearTimeout(timer), reject(e)));
    proc.on('exit', (code) => (clearTimeout(timer), reject(new Error(`fixture ${mode} exited ${code}: ${log}`))));
  });
  const kill = () => {
    try {
      if (OS === 'win32') execFileSync('taskkill', ['/PID', String(proc.pid), '/T', '/F'], { stdio: 'ignore' });
      else process.kill(-proc.pid, 'SIGKILL');
    } catch {}
    proc.stdout.destroy();
    proc.stderr.destroy();
  };
  return { ready, kill, log: () => log };
}

// Focus/cursor witness from bench/lib.mjs (50 Hz on macOS and X11; a no-op elsewhere). On macOS its
// NSWorkspace frontmost sample is stale in a process without a run loop, so the frontmost pid comes
// from `lsappinfo` instead, polled every 50 ms.
function witness() {
  const w = (bench.startWitness ?? bench.startMacWitness)();
  if (OS !== 'darwin') return w;
  const front = () =>
    new Promise((resolve) =>
      execFile('sh', ['-c', 'lsappinfo info -only pid -only bundleid "$(lsappinfo front)"'], (e, out = '') =>
        // Two formats: `"pid"=381 "CFBundleIdentifier"="…"` and `pid = 381 … bundleID="…"`.
        resolve({
          pid: Number(/"?pid"?\s*=\s*(\d+)/.exec(out)?.[1] ?? -1),
          bundleId: /(?:"CFBundleIdentifier"|bundleID)="([^"]*)"/.exec(out)?.[1] ?? '',
        }),
      ),
    );
  const frontPid = async () => (await front()).pid;
  return {
    async snapshot() {
      const { x, y } = (await w.snapshot()) ?? {};
      return { ...(await front()), x, y };
    },
    async watch(fn) {
      const base = await frontPid();
      const seen = new Set([base]);
      let on = true;
      const poll = (async () => {
        while (on) {
          seen.add(await frontPid());
          await new Promise((r) => setTimeout(r, 50));
        }
      })();
      try {
        const { focusStole: _stale, ...rest } = await w.watch(fn);
        return { ...rest, focusStole: seen.size > 1, frontPids: [...seen] };
      } finally {
        on = false;
        await poll;
      }
    },
    close: () => w.close(),
  };
}

function evalRepl(code) {
  return new Promise((resolve) => {
    const proc = spawn(process.execPath, [CLI, 'eval', '--json'], { stdio: ['pipe', 'pipe', 'pipe'] });
    let out = '';
    let err = '';
    const timer = setTimeout(() => proc.kill('SIGKILL'), TIMEOUT_MS);
    proc.stdout.on('data', (c) => (out += c));
    proc.stderr.on('data', (c) => (err += c));
    proc.on('exit', () => {
      clearTimeout(timer);
      try {
        resolve(JSON.parse(out));
      } catch {
        resolve({ ok: false, text: `eval produced no JSON (timeout ${TIMEOUT_MS} ms?): ${out}${err}`.slice(0, 4000) });
      }
    });
    proc.stdin.end(code);
  });
}

// Result: "pass" (script returned pass: true), "fail" (pass: false, or the driver threw), or
// "error" (the fixture or runner broke, which says nothing about the bug).
// Puts the desktop into the user state a scenario needs, after the fixture is up.
const userStates = {
  // The user sits on the macOS desktop: Finder frontmost with no Finder windows.
  'finder-no-windows': () =>
    execFileSync('osascript', ['-e', 'tell application "Finder" to close every window', '-e', 'tell application "Finder" to activate']),
};

// Result: "pass" (script returned pass: true), "fail" (pass: false, or the driver threw), or
// "error" (the fixture, setup or runner broke, which says nothing about the bug).
async function runOne(s) {
  const script = readFileSync(join(DIR, s.id, 'repl.js'), 'utf8');
  const fixture = launchFixture(s.fixture);
  const w = witness();
  const t0 = Date.now();
  try {
    await fixture.ready;
    if (s.user) {
      // These change the real desktop (e.g. close every Finder window), so they only run on CI unless asked.
      if (!process.env.CI && !process.env.REPRO_DESKTOP) throw new Error(`user state ${s.user} changes the desktop; set REPRO_DESKTOP=1 to run it here`);
      userStates[s.user]();
    }
    await new Promise((r) => setTimeout(r, 500));
    const front = await w.snapshot();
    const watched = await w.watch(() => evalRepl(`const APP = ${JSON.stringify(APP)};\n${script}`));
    const { value: res, ...wit } = watched;
    wit.frontBefore = front;
    wit.frontAfter = await w.snapshot();
    let result;
    let observed;
    if (!res.ok) {
      result = 'fail';
      observed = { threw: res.text };
    } else {
      let parsed;
      try {
        parsed = JSON.parse(res.text);
      } catch {
        parsed = null;
      }
      if (parsed?.setupError) return { result: 'error', observed: `setup: ${parsed.setupError}`, witness: wit };
      if (!parsed || typeof parsed.pass !== 'boolean') {
        return { result: 'error', observed: `repl.js must return { pass, observed }, got: ${res.text}`, witness: wit };
      }
      result = parsed.pass ? 'pass' : 'fail';
      observed = parsed.observed;
    }
    if (s.strictWitness && result === 'pass' && (wit.focusStole || wit.cursorMoved)) {
      result = 'fail';
      observed = { witness: 'background run stole focus or moved the pointer', script: observed };
    }
    if ((s.restoresFront || s.strictWitness) && wit.frontPids?.includes(-1))
      return { result: 'error', observed: 'frontmost-app probe failed (lsappinfo)', witness: wit };
    if (s.restoresFront && !wit.focusStole) return { result: 'error', observed: 'foreground() never took frontmost, so nothing was exercised', witness: wit };
    if (s.restoresFront && result === 'pass' && front && wit.frontAfter?.pid !== front.pid) {
      result = 'fail';
      observed = { witness: `frontmost app was pid ${front.pid}, ended as ${JSON.stringify(wit.frontAfter)}`, script: observed };
    }
    return { result, observed, witness: wit, ms: Date.now() - t0 };
  } catch (e) {
    return { result: 'error', observed: String(e?.message ?? e), witness: null, ms: Date.now() - t0 };
  } finally {
    w.close();
    fixture.kill();
    await new Promise((r) => setTimeout(r, 300));
  }
}

function buildInfo() {
  let sha = 'unknown';
  let dirty = false;
  try {
    sha = git('rev-parse', '--short=12', 'HEAD');
    dirty = git('status', '--porcelain', '--', 'crates', 'mcp/src').length > 0;
  } catch {}
  return { build: sha, dirty, os: `${OS} ${release()}`, at: new Date().toISOString() };
}

// The contract CI enforces for one run.
function verdict(s, r) {
  if (r.result === 'error') return `ERROR: ${typeof r.observed === 'string' ? r.observed : JSON.stringify(r.observed)}`;
  if (s.status === 'pass' && r.result !== 'pass') return 'REGRESSED: marked pass, now fails';
  if (s.status === 'known-failing' && r.result === 'pass')
    return `UNEXPECTED PASS: if this change fixes it, set "status": "pass" in scenarios/${s.id}/scenario.json and name ${s.id} in the PR`;
  return null;
}

async function cmdRun(argv) {
  const record = argv.includes('--record');
  const wanted = argv.filter((a) => !a.startsWith('--'));
  const all = ids().map(load);
  for (const id of wanted) if (!all.some((s) => s.id === id)) throw new Error(`no scenario ${id}`);
  const mine = all.filter((s) => s.os === OS && (wanted.length === 0 || wanted.includes(s.id)));
  if (mine.length === 0) {
    console.log(`no scenarios for ${OS}`);
    return 0;
  }
  let broken = 0;
  for (const s of mine) {
    const r = await runOne(s);
    const v = verdict(s, r);
    if (v) broken++;
    console.log(`${v ? 'FAIL' : 'ok  '} ${s.id} [${s.status}] -> ${r.result} (${r.ms ?? 0} ms)${v ? `\n     ${v}` : ''}`);
    if (v || process.env.REPRO_VERBOSE) console.log(`     observed: ${JSON.stringify(r.observed)}\n     witness: ${JSON.stringify(r.witness)}`);
    if (record && r.result !== 'error') {
      s.recorded = { result: r.result, observed: r.observed, witness: r.witness, ms: r.ms, ...buildInfo() };
      save(s);
    }
  }
  console.log(`${mine.length - broken}/${mine.length} scenarios hold their contract on ${OS}`);
  return broken ? 1 : 0;
}

async function cmdNew(argv) {
  const id = argv[0];
  const opt = (k) => {
    const i = argv.indexOf(`--${k}`);
    return i > 0 ? argv[i + 1] : undefined;
  };
  if (!id || !/^[a-z0-9-]+$/.test(id)) throw new Error('usage: repro new <id> --fixture <mode> --class <text> --expected <text> [--script <file>|-]');
  if (existsSync(join(DIR, id))) throw new Error(`scenario ${id} already exists; ids are permanent`);
  for (const k of ['fixture', 'class', 'expected']) if (!opt(k)) throw new Error(`--${k} is required`);
  const src = opt('script') ?? '-';
  const script = readFileSync(src === '-' ? 0 : src, 'utf8');
  mkdirSync(join(DIR, id));
  writeFileSync(join(DIR, id, 'repl.js'), script.endsWith('\n') ? script : `${script}\n`);
  const os = opt('os') ?? OS;
  const s = { id, class: opt('class'), os, fixture: opt('fixture'), status: 'known-failing', expected: opt('expected') };
  if (argv.includes('--strict-witness')) s.strictWitness = true;
  if (argv.includes('--restores-front')) s.restoresFront = true;
  if (opt('user')) s.user = opt('user');
  if (os !== OS || opt('status')) {
    // Written for another OS (or not run here): its CI job records the first result; --status says what you expect.
    s.status = opt('status') ?? 'known-failing';
    save(s);
    console.log(`wrote scenarios/${id} for ${os} as ${s.status}; run \`repro run ${id} --record\` there`);
    return 0;
  }
  save(s);
  const r = await runOne(s);
  if (r.result === 'error') {
    rmSync(join(DIR, id), { recursive: true });
    console.error(`fixture or runner error, nothing written: ${JSON.stringify(r.observed)}`);
    return 1;
  }
  s.status = r.result === 'pass' ? 'pass' : 'known-failing';
  s.recorded = { result: r.result, observed: r.observed, witness: r.witness, ms: r.ms, ...buildInfo() };
  save(s);
  console.log(`wrote scenarios/${id}: ${s.status} on ${s.recorded.build}${s.recorded.dirty ? '+dirty' : ''}`);
  console.log(`observed: ${JSON.stringify(r.observed)}`);
  if (r.result === 'pass') console.log('note: it passes today, so it lands as a regression test, not a bug repro');
  return 0;
}

// PR guard. A scenario id is permanent: it cannot vanish, its oracle (repl.js, expected, fixture mode)
// cannot change, a pass cannot become known-failing, and known-failing -> pass needs the PR to name the id
// without touching tests/fixtures/ in the same PR.
function cmdGuard(argv) {
  const i = argv.indexOf('--base');
  const base = i >= 0 ? argv[i + 1] : process.env.GITHUB_BASE_REF ? `origin/${process.env.GITHUB_BASE_REF}` : 'origin/main';
  const mb = git('merge-base', base, 'HEAD');
  let prText = process.env.PR_TEXT ?? '';
  if (!prText && process.env.GITHUB_EVENT_PATH) {
    const ev = JSON.parse(readFileSync(process.env.GITHUB_EVENT_PATH, 'utf8'));
    prText = `${ev.pull_request?.title ?? ''}\n${ev.pull_request?.body ?? ''}`;
  }
  const changed = git('diff', '--name-status', `${mb}...HEAD`).split('\n').filter(Boolean);
  const touchesFixtures = changed.some((l) => l.split('\t').at(-1).startsWith('tests/fixtures/'));
  const show = (path) => {
    try {
      return execFileSync('git', ['show', `${mb}:${path}`], { cwd: ROOT, encoding: 'utf8' });
    } catch {
      return null;
    }
  };
  const before = git('ls-tree', '-d', '--name-only', `${mb}`, 'scenarios/')
    .split('\n')
    .filter(Boolean)
    .map((p) => p.split('/')[1])
    .filter((id) => show(`scenarios/${id}/scenario.json`) !== null);
  const problems = [];
  for (const id of before) {
    const old = JSON.parse(show(`scenarios/${id}/scenario.json`));
    if (!existsSync(join(DIR, id, 'scenario.json'))) {
      problems.push(`${id}: vanished; scenario ids are permanent`);
      continue;
    }
    const now = load(id);
    if (readFileSync(join(DIR, id, 'repl.js'), 'utf8') !== show(`scenarios/${id}/repl.js`))
      problems.push(`${id}: repl.js changed; the oracle is frozen, add a new scenario instead`);
    for (const k of ['id', 'os', 'fixture', 'expected', 'class', 'strictWitness', 'restoresFront', 'user'])
      if (JSON.stringify(old[k]) !== JSON.stringify(now[k])) problems.push(`${id}: "${k}" changed; the oracle is frozen`);
    if (old.status === 'pass' && now.status !== 'pass') problems.push(`${id}: pass -> ${now.status}; fix the regression instead`);
    const named = new RegExp(`(^|[^a-z0-9-])${id}([^a-z0-9-]|$)`).test(prText);
    if (old.status === 'known-failing' && now.status === 'pass') {
      if (!named) problems.push(`${id}: flipped to pass but the PR title/body does not name ${id}`);
      if (touchesFixtures) problems.push(`${id}: flipped to pass in a PR that edits tests/fixtures/; land fixture changes separately`);
    }
    if (named && old.status === 'known-failing' && now.status !== 'pass')
      problems.push(`${id}: the PR names it but it is still known-failing; set "status": "pass" once it is fixed`);
  }
  for (const p of problems) console.log(`FAIL ${p}`);
  console.log(`guard: ${before.length} scenarios at ${mb.slice(0, 12)}, ${problems.length} problems`);
  return problems.length ? 1 : 0;
}

function cmdList() {
  for (const s of ids().map(load)) {
    const r = s.recorded;
    console.log(`${s.id.padEnd(30)} ${s.os.padEnd(7)} ${s.status.padEnd(14)} ${r ? `${r.result} @ ${r.build}${r.dirty ? '+dirty' : ''}` : 'never run'}`);
  }
  return 0;
}

const [cmd, ...rest] = process.argv.slice(2);
const cmds = { new: cmdNew, run: cmdRun, guard: cmdGuard, list: cmdList };
if (!cmds[cmd]) {
  console.error('usage: repro <new|run|guard|list> ...  (see the header of scenarios/repro.mjs)');
  process.exit(2);
}
process.exitCode = await cmds[cmd](rest);
