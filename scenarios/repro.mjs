#!/usr/bin/env node
// Bug scenarios: one committed, runnable repro per bug. See scenarios/README.md.
//   repro new <id> --fixture <mode> --class <text> --expected <text> [--script <file>|-]
//             [--strict-witness] [--restores-front] [--user <state>] [--os <platform>] [--status pass|known-failing]
//                                    without --os/--status it runs here once and records the result
//   repro run [ids...] [--record]      run this OS's scenarios; exit 1 on any broken contract
//   repro run [ids...] --plant-steal   Windows: a foreign window takes focus mid-run; every strict-witness
//                                      scenario must fail on it, proving the witness sees steals
//   repro guard [--base <ref>]         PR check: no vanished, relabelled, or edited-to-pass scenarios
//   repro list                         every scenario with its status and last recorded result
import { spawn, execFile, execFileSync } from 'node:child_process';
import { chmodSync, copyFileSync, existsSync, mkdirSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { join, dirname } from 'node:path';
import { fileURLToPath } from 'node:url';
import { release, tmpdir } from 'node:os';
import * as bench from '../bench/lib.mjs';

const DIR = dirname(fileURLToPath(import.meta.url));
const ROOT = dirname(DIR);
const CLI = join(ROOT, 'mcp', 'dist', 'host', 'computer-use-mcp-cli.js');
const FIX = join(ROOT, 'tests', 'fixtures');
const OS = process.platform;
const APP = 'ComputahFixture';
const TIMEOUT_MS = 120_000;

const nativeFixture = {
  darwin: (mode) => [join(FIX, 'macos', 'build', `${APP}.app`, 'Contents', 'MacOS', APP), [mode]],
  linux: (mode) => ['python3', [join(FIX, 'linux', 'fixture.py'), mode]],
  win32: (mode) => [join(FIX, 'windows', 'build', `${APP}.exe`), [mode]],
}[OS];
// Mode `electron` runs tests/fixtures/electron unpacked under the stock Electron binary (`npm ci` there first).
// Linux CI forbids Chromium's user-namespace sandbox, so it runs without one there.
const electronFixture = () => {
  const dir = join(FIX, 'electron');
  return [createRequire(join(dir, 'package.json'))('electron'), [...(OS === 'linux' ? ['--no-sandbox'] : []), dir]];
};
const fixtureCommand = (mode) => (mode === 'electron' ? electronFixture() : nativeFixture(mode));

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

// Focus/cursor witness from bench/lib.mjs (50 Hz on macOS, Windows and X11; a no-op elsewhere, which runOne rejects). On macOS its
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

// A foreign window that takes the foreground mid-run (Windows). Prints STOLE once it holds focus.
const STEALER = [
  'import ctypes, time',
  'from ctypes import wintypes',
  'u = ctypes.WinDLL("user32")',
  'u.CreateWindowExW.restype = wintypes.HWND',
  'u.CreateWindowExW.argtypes = [wintypes.DWORD, wintypes.LPCWSTR, wintypes.LPCWSTR, wintypes.DWORD] + [ctypes.c_int] * 4 + [wintypes.HWND, wintypes.HMENU, wintypes.HINSTANCE, wintypes.LPVOID]',
  'u.GetForegroundWindow.restype = wintypes.HWND',
  'h = u.CreateWindowExW(0, "STATIC", "repro planted steal", 0x10CF0000, 200, 200, 400, 200, None, None, None, None)',
  'msg = wintypes.MSG()',
  'def pump(s):',
  '    end = time.time() + s',
  '    while time.time() < end:',
  '        while u.PeekMessageW(ctypes.byref(msg), None, 0, 0, 1): u.TranslateMessage(ctypes.byref(msg)); u.DispatchMessageW(ctypes.byref(msg))',
  '        time.sleep(0.01)',
  'for _ in range(40):',
  '    if u.GetForegroundWindow() == h: break',
  // Foreground lock: a process may take the foreground right after it sends input, so tap Alt first.
  '    u.keybd_event(0x12, 0, 0, 0); u.keybd_event(0x12, 0, 2, 0); u.SetForegroundWindow(h); pump(0.05)',
  'print("STOLE" if u.GetForegroundWindow() == h else "NOSTEAL", flush=True)',
  'pump(1.5)',
  'u.DestroyWindow(h)',
].join('\n');

function plantSteal() {
  if (OS !== 'win32') throw new Error(`--plant-steal is Windows-only, not ${OS}`);
  return new Promise((resolve) => execFile('python', ['-c', STEALER], (e, out = '') => resolve(e ? `stealer failed: ${e.message}` : out.trim())));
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
// Linux desktop accessibility setting (org.a11y.Status.IsEnabled, stored as toolkit-accessibility).
// Chromium/Electron read it only at startup, so it must be set before the fixture launches.
const setA11y = (on) =>
  execFileSync('dbus-send', ['--session', '--print-reply', '--dest=org.a11y.Bus', '/org/a11y/bus', 'org.freedesktop.DBus.Properties.Set', 'string:org.a11y.Status', 'string:IsEnabled', `variant:boolean:${on}`], { stdio: 'ignore' });

// A real X11 desktop with no screen locker (a desktop VM, a plain Xorg + window manager session). The driver
// tells Xvfb apart by the X server's binary name, so a renamed Xvfb stands in for Xorg. Returns a cleanup.
function x11Desktop() {
  const bin = join(tmpdir(), 'Xorg-computah-repro');
  copyFileSync(execFileSync('sh', ['-c', 'command -v Xvfb'], { encoding: 'utf8' }).trim(), bin);
  chmodSync(bin, 0o755);
  const display = ':98';
  const env = { ...process.env, DISPLAY: display };
  const x = spawn(bin, [display, '-screen', '0', '1440x900x24', '-ac', '+extension', 'Composite', '+extension', 'RANDR'], { stdio: 'ignore', detached: true });
  for (let i = 0; ; i++) {
    try {
      execFileSync('xdpyinfo', ['-display', display], { stdio: 'ignore' });
      break;
    } catch (e) {
      if (i > 50) throw new Error(`X server ${display} never came up`);
      Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 100);
    }
  }
  const wm = spawn('openbox', [], { env, stdio: 'ignore', detached: true });
  const prev = process.env.DISPLAY;
  process.env.DISPLAY = display;
  return () => {
    process.env.DISPLAY = prev;
    for (const p of [wm, x]) try { process.kill(-p.pid, 'SIGKILL'); } catch {}
  };
}

// Puts the desktop into the user state a scenario needs: `before` the fixture launches (it may return a
// cleanup that runs after the scenario), `after` it is up.
const userStates = {
  // The user sits on the macOS desktop: Finder frontmost with no Finder windows.
  'finder-no-windows': {
    after: () =>
      execFileSync('osascript', ['-e', 'tell application "Finder" to close every window', '-e', 'tell application "Finder" to activate']),
  },
  // A Linux machine where computah never ran: desktop accessibility is off when the user's app starts.
  'a11y-off': { before: () => setA11y(false) },
  // A Linux X11 desktop that is not Xvfb and runs no screen locker.
  'x11-no-locker': { before: () => (setA11y(true), x11Desktop()) },
};

// Result: "pass" (script returned pass: true), "fail" (pass: false, or the driver threw), or
// "error" (the fixture, setup or runner broke, which says nothing about the bug).
async function runOne(s, { plant = false } = {}) {
  const script = readFileSync(join(DIR, s.id, 'repl.js'), 'utf8');
  const state = s.user ? userStates[s.user] : {};
  // These change the real desktop (e.g. close every Finder window), so they only run on CI unless asked.
  if (s.user && !process.env.CI && !process.env.REPRO_DESKTOP) return { result: 'error', observed: `user state ${s.user} changes the desktop; set REPRO_DESKTOP=1 to run it here`, witness: null, ms: 0 };
  // Unless a scenario says otherwise, the user's apps started with desktop accessibility on, whatever ran before.
  let cleanup;
  try {
    if (OS === 'linux') cleanup = (state.before ?? (() => setA11y(true)))();
  } catch (e) {
    return { result: 'error', observed: `setup: desktop accessibility setting: ${e.message}`, witness: null, ms: 0 };
  }
  const fixture = launchFixture(s.fixture);
  const w = witness();
  const t0 = Date.now();
  try {
    await fixture.ready;
    state.after?.();
    await new Promise((r) => setTimeout(r, 500));
    const front = await w.snapshot();
    let planted;
    const watched = await w.watch(async () => {
      const steal = plant && new Promise((r) => setTimeout(r, 1000)).then(plantSteal);
      const res = await evalRepl(`const APP = ${JSON.stringify(APP)};\n${script}`);
      planted = await steal;
      return res;
    });
    const { value: res, ...wit } = watched;
    if (plant) wit.planted = planted;
    // A witness that never sampled during the run (none on this OS, or a dead sampler) proves nothing.
    if (!(wit.samples > 2)) return { result: 'error', observed: `focus/cursor witness took ${wit.samples ?? 0} samples`, witness: wit, ms: Date.now() - t0 };
    if (s.strictWitness && !(front?.pid > 0)) return { result: 'error', observed: 'witness cannot see the frontmost app', witness: wit, ms: Date.now() - t0 };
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
    if (typeof cleanup === 'function') cleanup();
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

// --plant-steal: the foreign window must have held focus, and the witness must have failed the run for it.
function plantVerdict(r) {
  if (r.witness?.planted !== 'STOLE') return `PLANT DID NOT TAKE FOCUS: ${r.witness?.planted ?? r.observed}`;
  if (r.result !== 'fail' || !r.witness.focusStole) return `WITNESS MISSED THE PLANTED STEAL: ${r.result}`;
  return null;
}

async function cmdRun(argv) {
  const record = argv.includes('--record');
  const plant = argv.includes('--plant-steal');
  if (plant && record) throw new Error('--plant-steal runs are never recorded');
  const wanted = argv.filter((a) => !a.startsWith('--'));
  const all = ids().map(load);
  for (const id of wanted) if (!all.some((s) => s.id === id)) throw new Error(`no scenario ${id}`);
  const mine = all.filter((s) => s.os === OS && (wanted.length === 0 || wanted.includes(s.id)) && (!plant || (s.strictWitness && s.status === 'pass')));
  if (mine.length === 0) {
    console.log(`no scenarios for ${OS}`);
    return 0;
  }
  let broken = 0;
  for (const s of mine) {
    const r = await runOne(s, { plant });
    const v = plant ? plantVerdict(r) : verdict(s, r);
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
