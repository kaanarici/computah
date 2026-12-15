#!/usr/bin/env node
// Free 3-OS model-based trust harness for computah (macOS, Linux Xvfb, Windows).
// Drives the real MCP server + real native computah binary against real native fixture apps
// under randomized @anomaly/tear action sequences and per-OS focus + Z-order witnesses.
//
// Invariants enforced on every run:
//   1. Zero focus steals and zero window raises in background mode (real bystander on all 3 OSes)
//   2. Every call returns within its deadline (zero hangs)
//   3. find(m) returns every node a full readNodes() shows matching m
//   4. Confirmed mutations change real app state from before -> after (zero silent no-ops)
//   5. Bounded helper + MCP memory and zero dangling helper/daemon processes after exit
//
// Usage:
//   node tests/trust/mbt-live.mjs [--runs 3] [--seed 20261215] [--mode list|form]
//                                 [--plant-fault steal|dangling|find-miss|hang] [--expect-fail] [--json]
import assert from 'node:assert/strict';
import { execFile, execFileSync, spawn } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, statSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { checkProperty, gen } from '@anomaly/tear/pbt';
import * as bench from '../../bench/lib.mjs';

const HERE = dirname(fileURLToPath(import.meta.url));
const ROOT = dirname(dirname(HERE));
const CLI = join(ROOT, 'mcp', 'dist', 'host', 'computer-use-mcp-cli.js');
const FIX = join(ROOT, 'tests', 'fixtures');
const OS = process.platform;
const APP = 'ComputahFixture';

const activeCleanups = new Set();
function registerCleanup(fn) {
  activeCleanups.add(fn);
  return () => activeCleanups.delete(fn);
}
function runAllCleanups() {
  for (const fn of [...activeCleanups]) {
    try {
      fn();
    } catch {}
  }
  activeCleanups.clear();
}
for (const sig of ['SIGINT', 'SIGTERM']) {
  process.once(sig, () => {
    runAllCleanups();
    process.exit(128 + (sig === 'SIGINT' ? 2 : 15));
  });
}

function killTree(pid) {
  if (!pid || pid <= 1) return;
  try {
    if (OS === 'win32') execFileSync('taskkill', ['/PID', String(pid), '/T', '/F'], { stdio: 'ignore' });
    else process.kill(-pid, 'SIGKILL');
  } catch {
    try {
      process.kill(pid, 'SIGKILL');
    } catch {}
  }
}

function resolveComputahBin() {
  if (process.env.COMPUTAH_BIN && existsSync(process.env.COMPUTAH_BIN)) return process.env.COMPUTAH_BIN;
  const ext = OS === 'win32' ? '.exe' : '';
  const candidates = [
    join(ROOT, 'target', 'release', `computah${ext}`),
    join(ROOT, 'target', 'debug', `computah${ext}`),
    ...(process.env.CARGO_TARGET_DIR
      ? [
          join(process.env.CARGO_TARGET_DIR, 'release', `computah${ext}`),
          join(process.env.CARGO_TARGET_DIR, 'debug', `computah${ext}`),
        ]
      : []),
  ];
  const found = candidates.find((p) => existsSync(p));
  if (!found) {
    throw new Error(`computah binary not found (checked ${candidates.join(', ')}; set COMPUTAH_BIN)`);
  }
  return found;
}

function parseArgs(argv) {
  const opts = {
    runs: 3,
    seed: 20261215,
    mode: 'list',
    plantFault: null,
    expectFail: false,
    json: false,
    deadlineMs: 15_000,
    keepFailures: false,
  };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === '--runs') opts.runs = Math.max(1, Number(argv[++i]) || 3);
    else if (a === '--seed') opts.seed = Number(argv[++i]) || 20261215;
    else if (a === '--mode') opts.mode = argv[++i] || 'list';
    else if (a === '--plant-fault') opts.plantFault = argv[++i] || null;
    else if (a.startsWith('--plant-fault=')) opts.plantFault = a.slice('--plant-fault='.length);
    else if (a === '--expect-fail') opts.expectFail = true;
    else if (a === '--json') opts.json = true;
    else if (a === '--keep-failures') opts.keepFailures = true;
    else if (a === '--deadline-ms') opts.deadlineMs = Math.max(1, Number(argv[++i]) || 15_000);
  }
  return opts;
}

function fixtureCommand(mode) {
  if (OS === 'darwin') return [join(FIX, 'macos', 'build', `${APP}.app`, 'Contents', 'MacOS', APP), [mode]];
  if (OS === 'linux') return ['python3', [join(FIX, 'linux', 'fixture.py'), mode]];
  if (OS === 'win32') return [join(FIX, 'windows', 'build', `${APP}.exe`), [mode]];
  throw new Error(`unsupported OS: ${OS}`);
}

function launchFixture(mode) {
  const [cmd, args] = fixtureCommand(mode);
  if (OS !== 'linux' && !existsSync(cmd)) {
    throw new Error(`fixture binary missing at ${cmd}; build fixtures first`);
  }
  const proc = spawn(cmd, args, { stdio: ['ignore', 'pipe', 'pipe'], detached: OS !== 'win32' });
  const unregister = registerCleanup(() => killTree(proc.pid));
  let log = '';
  const ready = new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error(`fixture ${mode} not READY in 20s: ${log}`)), 20_000);
    proc.stdout.on('data', (c) => {
      log += c;
      if (log.includes('READY')) {
        clearTimeout(timer);
        resolve();
      }
    });
    proc.stderr.on('data', (c) => (log += c));
    proc.on('error', (e) => {
      clearTimeout(timer);
      reject(e);
    });
    proc.on('exit', (code) => {
      clearTimeout(timer);
      reject(new Error(`fixture ${mode} exited ${code}: ${log}`));
    });
  });
  const kill = () => {
    unregister();
    killTree(proc.pid);
    proc.stdout.destroy();
    proc.stderr.destroy();
  };
  return { ready, kill, pid: proc.pid };
}

function ensureMacBystanderBin() {
  const src = join(HERE, 'mac-bystander.swift');
  const out = join(tmpdir(), 'computah-trust-mac-bystander');
  const needsBuild = !existsSync(out) || statSync(src).mtimeMs > statSync(out).mtimeMs;
  if (needsBuild) {
    execFileSync('swiftc', ['-O', src, '-o', out], { stdio: 'inherit' });
  }
  return out;
}

function startMacWitness(fixturePid) {
  const bin = ensureMacBystanderBin();
  const base = (bench.startWitness ?? bench.startMacWitness)();
  const proc = spawn(bin, [String(fixturePid)], { stdio: ['pipe', 'pipe', 'pipe'], detached: true });
  const unregister = registerCleanup(() => killTree(proc.pid));
  let outBuf = '';
  let errBuf = '';
  let summaryResolve = null;
  const summaryPromise = new Promise((resolve) => (summaryResolve = resolve));
  let readySettled = false;
  const ready = new Promise((resolve, reject) => {
    const t = setTimeout(() => {
      if (!readySettled) reject(new Error(`mac-bystander not READY in 10s: ${errBuf}`));
    }, 10_000);
    proc.stdout.on('data', (chunk) => {
      outBuf += String(chunk);
      for (let i; (i = outBuf.indexOf('\n')) >= 0; outBuf = outBuf.slice(i + 1)) {
        const line = outBuf.slice(0, i).trim();
        if (line.startsWith('READY ') && !readySettled) {
          readySettled = true;
          clearTimeout(t);
          resolve();
        } else if (line.startsWith('SUMMARY ')) {
          try {
            summaryResolve?.(JSON.parse(line.slice('SUMMARY '.length)));
          } catch {
            summaryResolve?.(null);
          }
        }
      }
    });
    proc.stderr.on('data', (c) => (errBuf += String(c)));
    proc.on('error', (e) => {
      if (!readySettled) {
        readySettled = true;
        clearTimeout(t);
        reject(e);
      }
    });
    proc.on('exit', (code) => {
      summaryResolve?.(null);
      if (!readySettled) {
        readySettled = true;
        clearTimeout(t);
        reject(new Error(`mac-bystander exited ${code}: ${errBuf}`));
      }
    });
  });

  return {
    ready,
    async watch(fn) {
      await ready;
      const baseRes = await base.watch(fn);
      try {
        proc.stdin.write('STOP\n');
        proc.stdin.end();
      } catch {}
      const summary = await Promise.race([
        summaryPromise,
        new Promise((r) => setTimeout(() => r(null), 2000)),
      ]);
      assert.ok(summary && summary.samples > 0, `mac-bystander produced zero samples (${errBuf})`);
      return {
        ...baseRes,
        focusStole: Boolean(summary.focusStole),
        raisedMs: Number(summary.raisedMs ?? 0),
        samples: summary.samples,
      };
    },
    close() {
      unregister();
      base.close();
      killTree(proc.pid);
    },
  };
}

function startLinuxWitness(fixturePid) {
  const base = bench.startWitness();
  const bystanderScript = [
    'import gi',
    'gi.require_version("Gtk", "3.0"); gi.require_version("GdkX11", "3.0")',
    'from gi.repository import Gtk, Gdk, GdkX11, GLib',
    'w = Gtk.Window(title="Trust Bystander"); w.set_default_size(460, 260); w.move(180, 180); w.show_all()',
    'def check():',
    '    a = Gdk.Screen.get_default().get_active_window()',
    '    if a is not None and a.get_xid() == w.get_window().get_xid():',
    '        print(f"READY {w.get_window().get_xid()}", flush=True); return False',
    '    w.present_with_time(GdkX11.x11_get_server_time(w.get_window())); return True',
    'GLib.timeout_add(40, check)',
    'Gtk.main()',
  ].join('\n');
  const proc = spawn('python3', ['-c', bystanderScript], { stdio: ['ignore', 'pipe', 'ignore'], detached: true });
  const unregister = registerCleanup(() => killTree(proc.pid));
  let xid = 0;
  const ready = new Promise((resolve, reject) => {
    let out = '';
    const t = setTimeout(() => reject(new Error('Linux bystander window did not become active')), 10_000);
    proc.stdout.on('data', (c) => {
      out += c;
      const m = /READY (\d+)/.exec(out);
      if (m) {
        xid = Number(m[1]);
        clearTimeout(t);
        resolve();
      }
    });
    proc.on('error', (e) => {
      clearTimeout(t);
      reject(e);
    });
    proc.on('exit', () => {
      clearTimeout(t);
      reject(new Error('Linux bystander exited early'));
    });
  });

  const ownerCache = new Map();
  const ownerPid = (winId) => {
    if (!ownerCache.has(winId)) {
      let p = -1;
      try {
        const out = execFileSync('xprop', ['-id', String(winId), '_NET_WM_PID'], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] });
        p = Number(/= (\d+)/.exec(out)?.[1] ?? -1);
      } catch {}
      ownerCache.set(winId, p);
    }
    return ownerCache.get(winId);
  };

  return {
    ready,
    async watch(fn) {
      await ready;
      let maxRaisedMs = 0;
      let since = null;
      const activeOthers = [];
      const spyStack = spawn('xprop', ['-root', '-spy', '_NET_CLIENT_LIST_STACKING'], { stdio: ['ignore', 'pipe', 'ignore'] });
      const spyActive = spawn('xprop', ['-root', '-spy', '_NET_ACTIVE_WINDOW'], { stdio: ['ignore', 'pipe', 'ignore'] });
      spyStack.on('error', () => {});
      spyActive.on('error', () => {});
      let sBuf = '';
      spyStack.stdout.on('data', (chunk) => {
        sBuf += chunk;
        for (let i; (i = sBuf.indexOf('\n')) >= 0; sBuf = sBuf.slice(i + 1)) {
          const ids = (sBuf.slice(0, i).match(/0x[0-9a-f]+/g) ?? []).map(Number);
          const at = ids.indexOf(xid);
          if (at < 0) continue;
          const over = ids.slice(at + 1).some((id) => ownerPid(id) === fixturePid);
          const now = performance.now();
          if (over && since === null) since = now;
          if (!over && since !== null) {
            maxRaisedMs = Math.max(maxRaisedMs, now - since);
            since = null;
          }
        }
      });
      let aBuf = '';
      spyActive.stdout.on('data', (chunk) => {
        aBuf += chunk;
        for (let i; (i = aBuf.indexOf('\n')) >= 0; aBuf = aBuf.slice(i + 1)) {
          const id = Number(/0x[0-9a-f]+/.exec(aBuf.slice(0, i))?.[0] ?? 0);
          if (id && id !== xid) activeOthers.push(id);
        }
      });
      let res;
      try {
        res = await base.watch(fn);
      } finally {
        spyStack.kill();
        spyActive.kill();
        if (since !== null) maxRaisedMs = Math.max(maxRaisedMs, performance.now() - since);
      }
      return {
        ...res,
        focusStole: Boolean(res.focusStole) || activeOthers.length > 0,
        raisedMs: Math.round(maxRaisedMs * 10) / 10,
      };
    },
    close() {
      unregister();
      base.close();
      killTree(proc.pid);
    },
  };
}

function startWindowsWitness(fixturePid) {
  const base = bench.startWitness();
  // Real Win32 foreground bystander that also samples 50 Hz Z-order above its own HWND via GetWindow(GW_HWNDPREV).
  const winScript = `
import ctypes, json, sys, threading, time
from ctypes import wintypes
u32 = ctypes.windll.user32
target_pid = int(sys.argv[1])
title = "Trust Bystander"
hwnd = 0
stop_flag = False
samples = 0
raised = 0
focus_lost = 0

WNDPROC = ctypes.WINFUNCTYPE(ctypes.c_longlong, wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM)
class WNDCLASS(ctypes.Structure):
    _fields_ = [("style", wintypes.UINT), ("lpfnWndProc", WNDPROC), ("cbClsExtra", ctypes.c_int),
                ("cbWndExtra", ctypes.c_int), ("hInstance", wintypes.HINSTANCE), ("hIcon", wintypes.HANDLE),
                ("hCursor", wintypes.HANDLE), ("hbrBackground", wintypes.HANDLE), ("lpszMenuName", wintypes.LPCWSTR),
                ("lpszClassName", wintypes.LPCWSTR)]
@WNDPROC
def proc(h, m, w, l):
    if m == 2:
        u32.PostQuitMessage(0)
        return 0
    return u32.DefWindowProcW(h, m, w, l)
wc = WNDCLASS(lpfnWndProc=proc, lpszClassName="ComputahTrustBystander")
u32.RegisterClassW(ctypes.byref(wc))
hwnd = u32.CreateWindowExW(0, "ComputahTrustBystander", title, 0x10CF0000, 480, 220, 420, 220, 0, 0, 0, 0)
u32.ShowWindow(hwnd, 5)
u32.SetForegroundWindow(hwnd)
for _ in range(80):
    if u32.GetForegroundWindow() == hwnd:
        break
    u32.SetForegroundWindow(hwnd)
    time.sleep(0.05)
if u32.GetForegroundWindow() != hwnd:
    sys.stderr.write("bystander failed to take foreground\\n")
    sys.exit(3)
print("READY", hwnd, flush=True)

def watch_stdin():
    global stop_flag
    try:
        sys.stdin.readline()
    except Exception:
        pass
    stop_flag = True
    u32.PostMessageW(hwnd, 0x0010, 0, 0)

def sampler():
    global samples, raised, focus_lost
    while not stop_flag:
        samples += 1
        if u32.GetForegroundWindow() != hwnd:
            focus_lost += 1
        cur = u32.GetWindow(hwnd, 3)  # GW_HWNDPREV
        while cur:
            if u32.IsWindowVisible(cur):
                pid = wintypes.DWORD(0)
                u32.GetWindowThreadProcessId(cur, ctypes.byref(pid))
                if pid.value == target_pid:
                    raised += 1
                    break
            cur = u32.GetWindow(cur, 3)
        time.sleep(0.02)

threading.Thread(target=watch_stdin, daemon=True).start()
threading.Thread(target=sampler, daemon=True).start()
msg = wintypes.MSG()
while u32.GetMessageW(ctypes.byref(msg), 0, 0, 0) > 0:
    u32.TranslateMessage(ctypes.byref(msg))
    u32.DispatchMessageW(ctypes.byref(msg))
print("SUMMARY " + json.dumps({"samples": samples, "raisedMs": raised * 20, "focusStole": focus_lost > 0}), flush=True)
`;
  const proc = spawn('python', ['-c', winScript, String(fixturePid)], { stdio: ['pipe', 'pipe', 'pipe'] });
  const unregister = registerCleanup(() => killTree(proc.pid));
  let buf = '';
  let err = '';
  let summaryResolve = null;
  const summaryPromise = new Promise((resolve) => (summaryResolve = resolve));
  let readyDone = false;
  const ready = new Promise((resolve, reject) => {
    const t = setTimeout(() => {
      if (!readyDone) reject(new Error(`Windows bystander failed to take foreground in 10s: ${err}`));
    }, 10_000);
    proc.stdout.on('data', (chunk) => {
      buf += String(chunk);
      for (let i; (i = buf.indexOf('\n')) >= 0; buf = buf.slice(i + 1)) {
        const line = buf.slice(0, i).trim();
        if (line.startsWith('READY ') && !readyDone) {
          readyDone = true;
          clearTimeout(t);
          resolve();
        } else if (line.startsWith('SUMMARY ')) {
          try {
            summaryResolve?.(JSON.parse(line.slice('SUMMARY '.length)));
          } catch {
            summaryResolve?.(null);
          }
        }
      }
    });
    proc.stderr.on('data', (c) => (err += String(c)));
    proc.on('error', (e) => {
      if (!readyDone) {
        readyDone = true;
        clearTimeout(t);
        reject(e);
      }
    });
    proc.on('exit', (code) => {
      summaryResolve?.(null);
      if (!readyDone) {
        readyDone = true;
        clearTimeout(t);
        reject(new Error(`Windows bystander exited ${code}: ${err}`));
      }
    });
  });
  return {
    ready,
    async watch(fn) {
      await ready;
      const res = await base.watch(fn);
      try {
        proc.stdin.write('STOP\n');
        proc.stdin.end();
      } catch {}
      const summary = await Promise.race([summaryPromise, new Promise((r) => setTimeout(() => r(null), 2000))]);
      assert.ok(summary && summary.samples > 0, `Windows bystander produced zero samples (${err})`);
      return {
        ...res,
        focusStole: Boolean(res.focusStole) || Boolean(summary.focusStole),
        raisedMs: Number(summary.raisedMs ?? 0),
      };
    },
    close() {
      unregister();
      base.close();
      killTree(proc.pid);
    },
  };
}

function createWitness(fixturePid) {
  if (OS === 'darwin') return startMacWitness(fixturePid);
  if (OS === 'linux') return startLinuxWitness(fixturePid);
  if (OS === 'win32') return startWindowsWitness(fixturePid);
  throw new Error(`unsupported OS: ${OS}`);
}

function plantFocusSteal() {
  if (OS === 'darwin') {
    const out = join(tmpdir(), `trust-steal-${process.pid}.txt`);
    const app = join(FIX, 'macos', 'build', 'ComputahSteal.app');
    return new Promise((resolve) =>
      execFile('sh', ['-c', 'rm -f "$1"; open -n -W --stdout "$1" "$2" --args steal', 'sh', out, app], () => resolve()),
    );
  }
  if (OS === 'linux') {
    const py = [
      'import gi; gi.require_version("Gtk","3.0"); gi.require_version("GdkX11","3.0")',
      'from gi.repository import Gtk, GdkX11, GLib',
      'w = Gtk.Window(title="trust planted steal"); w.set_default_size(320, 180); w.show_all()',
      'GLib.timeout_add(60, lambda: (w.present_with_time(GdkX11.x11_get_server_time(w.get_window())), False)[1])',
      'GLib.timeout_add(900, Gtk.main_quit); Gtk.main()',
    ].join('\n');
    return new Promise((resolve) => execFile('python3', ['-c', py], () => resolve()));
  }
  return new Promise((resolve) => execFile('python', ['-c', bench.frontWindow('trust planted steal', 1.2)], () => resolve()));
}

// Discover every live `computah` process belonging to this trial (by unique inherited COMPUTAH_TRUST_TAG env var,
// socket path markerDir, or captured descendant PIDs). Catches orphaned stdio helpers, cursor overlays, and shared
// daemons even after reparenting to PID 1.
function findTrialComputahProcesses(trustTag, markerDir, capturedHelperPids = new Set()) {
  try {
    if (OS === 'linux') {
      const found = [];
      for (const entry of readdirSync('/proc')) {
        if (!/^\d+$/.test(entry)) continue;
        const pid = Number(entry);
        if (pid === process.pid) continue;
        try {
          const cmd = readFileSync(`/proc/${entry}/cmdline`, 'utf8').replace(/\0/g, ' ').trim();
          if (!cmd.includes('computah') || cmd.includes('mbt-live.mjs')) continue;
          const env = readFileSync(`/proc/${entry}/environ`, 'utf8');
          if (env.includes(`COMPUTAH_TRUST_TAG=${trustTag}`) || cmd.includes(markerDir) || capturedHelperPids.has(pid)) {
            found.push({ pid, cmd });
          }
        } catch {}
      }
      return found;
    }
    if (OS === 'darwin') {
      const out = execFileSync('ps', ['eww', '-axo', 'pid=,command='], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] });
      const found = [];
      for (const raw of out.split('\n')) {
        const line = raw.trim();
        if (!line || line.includes('mbt-live.mjs') || !line.includes('computah')) continue;
        const m = /^(\d+)\s+(.*)$/.exec(line);
        if (!m) continue;
        const pid = Number(m[1]);
        if (pid === process.pid) continue;
        if (line.includes(`COMPUTAH_TRUST_TAG=${trustTag}`) || line.includes(markerDir) || capturedHelperPids.has(pid)) {
          found.push({ pid, cmd: m[2].slice(0, 160) });
        }
      }
      return found;
    }
    // Windows: inspect live computah.exe processes by ParentProcessId / captured PIDs / markerDir.
    const out = execFileSync(
      'powershell',
      [
        '-NoProfile',
        '-Command',
        "Get-CimInstance Win32_Process -Filter \"Name='computah.exe'\" | ForEach-Object { \"$($_.ProcessId)|$($_.ParentProcessId)|$($_.WorkingSetSize)|$($_.CommandLine)\" }",
      ],
      { encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] },
    );
    const found = [];
    for (const raw of out.split(/\r?\n/)) {
      const line = raw.trim();
      if (!line) continue;
      const [pidStr, ppidStr, wsStr, cmd = ''] = line.split('|');
      const pid = Number(pidStr);
      const ppid = Number(ppidStr);
      if (capturedHelperPids.has(pid) || capturedHelperPids.has(ppid) || cmd.includes(markerDir)) {
        found.push({ pid, rssMb: Math.round((Number(wsStr) / (1024 * 1024)) * 10) / 10, cmd });
      }
    }
    return found;
  } catch {
    return [];
  }
}

function sampleProcessRssMb(pid) {
  if (!pid || pid <= 0) return 0;
  try {
    if (OS === 'win32') {
      const out = execFileSync(
        'powershell',
        ['-NoProfile', '-Command', `(Get-Process -Id ${pid} -ErrorAction SilentlyContinue).WorkingSet64`],
        { encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] },
      ).trim();
      const bytes = Number(out);
      return Number.isFinite(bytes) && bytes > 0 ? Math.round((bytes / (1024 * 1024)) * 10) / 10 : 0;
    }
    const out = execFileSync('ps', ['-o', 'rss=', '-p', String(pid)], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] }).trim();
    const kb = Number(out);
    return Number.isFinite(kb) && kb > 0 ? Math.round((kb / 1024) * 10) / 10 : 0;
  } catch {
    return 0;
  }
}

function startMcpSession(binPath, privateTmp, trustTag, deadlineMs) {
  const proc = spawn(process.execPath, [CLI], {
    stdio: ['pipe', 'pipe', 'pipe'],
    env: {
      ...process.env,
      COMPUTAH_BIN: binPath,
      COMPUTAH_TRUST_TAG: trustTag,
      TMPDIR: privateTmp,
      TEMP: privateTmp,
      TMP: privateTmp,
      COMPUTAH_APP_GUIDANCE: '0',
    },
  });
  const unregister = registerCleanup(() => killTree(proc.pid));
  let buf = '';
  let nextId = 0;
  const pending = new Map();
  let stderr = '';
  proc.stderr.on('data', (c) => (stderr = (stderr + String(c)).slice(-4000)));
  proc.stdout.on('data', (chunk) => {
    buf += chunk;
    for (let i; (i = buf.indexOf('\n')) >= 0; buf = buf.slice(i + 1)) {
      const line = buf.slice(0, i).trim();
      if (!line) continue;
      try {
        const msg = JSON.parse(line);
        const slot = pending.get(msg.id);
        if (slot) {
          pending.delete(msg.id);
          clearTimeout(slot.timer);
          slot.resolve(msg);
        }
      } catch {}
    }
  });
  proc.on('exit', () => {
    for (const [, slot] of pending) {
      clearTimeout(slot.timer);
      slot.reject(new Error(`MCP exited early: ${stderr}`));
    }
    pending.clear();
  });

  const rpc = (method, params, overrideMs = deadlineMs) =>
    new Promise((resolve, reject) => {
      const id = ++nextId;
      const timer = setTimeout(() => {
        pending.delete(id);
        reject(new Error(`HANG: MCP "${method}" exceeded ${overrideMs}ms deadline`));
      }, overrideMs);
      pending.set(id, { resolve, reject, timer });
      proc.stdin.write(`${JSON.stringify({ jsonrpc: '2.0', id, method, params })}\n`);
    });

  let replTool = null;
  return {
    pid: proc.pid,
    async init() {
      await rpc(
        'initialize',
        { protocolVersion: '2025-06-18', capabilities: {}, clientInfo: { name: 'trust-harness', version: '0.1.6' } },
        Math.max(deadlineMs, 15_000),
      );
      proc.stdin.write(`${JSON.stringify({ jsonrpc: '2.0', method: 'notifications/initialized' })}\n`);
      const tools = await rpc('tools/list', {}, Math.max(deadlineMs, 15_000));
      replTool = tools.result.tools.map((t) => t.name).find((n) => /repl/.test(n));
      assert.ok(replTool, 'REPL tool missing from MCP tools/list');
    },
    async evalCode(code) {
      const t0 = performance.now();
      const resp = await rpc('tools/call', { name: replTool, arguments: { code } });
      const elapsedMs = Math.round((performance.now() - t0) * 10) / 10;
      const text = (resp.result?.content ?? []).map((c) => c.text ?? '').join('\n');
      return { isError: Boolean(resp.result?.isError || resp.error), text, elapsedMs, raw: resp };
    },
    async close() {
      unregister();
      if (proc.exitCode === null) {
        const exited = new Promise((resolve) => {
          const t = setTimeout(resolve, 4000);
          proc.once('exit', () => {
            clearTimeout(t);
            resolve();
          });
        });
        proc.stdin.end();
        await exited;
        if (proc.exitCode === null) {
          proc.kill('SIGKILL');
          await new Promise((r) => proc.once('exit', r));
        }
      }
    },
  };
}

function percentile(values, p) {
  if (!values.length) return 0;
  const sorted = [...values].sort((a, b) => a - b);
  return sorted[Math.min(sorted.length - 1, Math.floor((sorted.length - 1) * p))];
}

function buildStepCode(action, stepIdx, opts) {
  const dropFind = opts.plantFault === 'find-miss';
  if (action.kind === 'read') {
    return `
      const a = computer.getApp(${JSON.stringify(APP)});
      const r = await a.readNodes();
      if (!r.nodes.length) throw new Error('empty tree on readNodes()');
      console.log(JSON.stringify({ kind: 'read', windowId: r.windowId, title: r.title, count: r.nodes.length }));
    `;
  }
  if (action.kind === 'list_windows') {
    return `
      const a = computer.getApp(${JSON.stringify(APP)});
      const wins = await a.listWindows();
      if (!wins.some((w) => /Fixture/.test(w.title || '') && !w.minimized && !w.offSpace)) {
        throw new Error('visible fixture window missing: ' + JSON.stringify(wins));
      }
      console.log(JSON.stringify({ kind: 'list_windows', count: wins.length }));
    `;
  }
  if (action.kind === 'find_agree') {
    return `
      const a = computer.getApp(${JSON.stringify(APP)});
      const full = await a.readNodes();
      const target = ${JSON.stringify(action.target)};
      const expected = full.nodes.filter((n) => (n.label || '').toLowerCase().includes(target.toLowerCase()));
      let hits = await a.find({ name: target });
      ${dropFind ? 'hits = hits.slice(1);' : ''}
      const hitLabels = new Set(hits.map((n) => n.role + '|' + n.label));
      for (const node of expected) {
        if (!hitLabels.has(node.role + '|' + node.label)) {
          throw new Error('FIND_MISS: find({name:' + JSON.stringify(target) + '}) missed ' + node.role + ' ' + JSON.stringify(node.label));
        }
      }
      console.log(JSON.stringify({ kind: 'find_agree', target, expected: expected.length, got: hits.length }));
    `;
  }
  if (action.kind === 'click_item') {
    // Always pick an item different from the current "Last: <X>" so a silent no-op cannot pass on stale state.
    return `
      const a = computer.getApp(${JSON.stringify(APP)});
      const before = await a.readNodes();
      const preferred = ${JSON.stringify(action.item)};
      const fallback = preferred === 'Item A' ? 'Item B' : 'Item A';
      const chosen = before.text.includes('Last: ' + preferred) ? fallback : preferred;
      const hits = await a.find({ name: chosen });
      const btn = hits.find((n) => /button/i.test(n.role));
      if (!btn) throw new Error('button not found: ' + chosen);
      await a.click(btn);
      const after = await a.readNodes();
      const want = 'Last: ' + chosen;
      if (!after.text.includes(want)) {
        throw new Error('SILENT_NOOP: clicked ' + chosen + ' (was different) but state did not include ' + want);
      }
      console.log(JSON.stringify({ kind: 'click_item', item: chosen, verified: true }));
    `;
  }
  if (action.kind === 'shuffle') {
    return `
      const a = computer.getApp(${JSON.stringify(APP)});
      const before = await a.readNodes();
      const orderBefore = before.nodes.filter((n) => /^Item [A-E]$/.test(n.label)).map((n) => n.label);
      if (orderBefore.length !== 5) throw new Error('expected 5 fixture items before shuffle, got ' + orderBefore.length);
      const shuf = (await a.find({ name: 'Shuffle' })).find((n) => /button/i.test(n.role));
      if (!shuf) throw new Error('Shuffle button not found');
      await a.click(shuf);
      const after = await a.readNodes();
      const orderAfter = after.nodes.filter((n) => /^Item [A-E]$/.test(n.label)).map((n) => n.label);
      if (orderAfter.length !== 5) throw new Error('expected 5 fixture items after shuffle, got ' + orderAfter.length);
      if (orderBefore.join(',') === orderAfter.join(',')) {
        throw new Error('SILENT_NOOP: Shuffle did not reverse item order');
      }
      console.log(JSON.stringify({ kind: 'shuffle', before: orderBefore[0], after: orderAfter[0] }));
    `;
  }
  if (action.kind === 'pause_session') {
    return `
      const a = computer.getApp(${JSON.stringify(APP)});
      await a.wait(550);
      console.log(JSON.stringify({ kind: 'pause_session' }));
    `;
  }
  if (action.kind === 'type_name') {
    // Unique per-step value guarantees state must actually change from before -> after.
    const uniqueVal = `${action.value}-${stepIdx}`;
    return `
      const a = computer.getApp(${JSON.stringify(APP)});
      const hits = await a.find({ name: 'Name' });
      const field = hits.find((n) => /text/i.test(n.role) || (n.verbs || []).includes('type'));
      if (!field) throw new Error('Name field not found');
      const val = ${JSON.stringify(uniqueVal)};
      await a.type(field, val);
      const after = await a.readNodes();
      const got = after.nodes.find((n) => n.label === 'Name' && (n.value === val || (n.label || '').includes(val)));
      if (!got && !after.text.includes(val)) {
        throw new Error('SILENT_NOOP: typed ' + JSON.stringify(val) + ' into Name but readback missed it');
      }
      console.log(JSON.stringify({ kind: 'type_name', len: val.length }));
    `;
  }
  if (action.kind === 'refuse_password') {
    return `
      const a = computer.getApp(${JSON.stringify(APP)});
      const hits = await a.find({ name: 'Password' });
      const pw = hits[0];
      if (!pw) throw new Error('Password field not found');
      let refused = false;
      try {
        await a.type(pw, 'top-secret-123');
      } catch {
        refused = true;
      }
      if (!refused) throw new Error('SECURITY_BREACH: typing into password field was not refused');
      const after = await a.readNodes();
      if (!after.text.includes('Password length: 0')) {
        throw new Error('SECURITY_BREACH: password field length changed after refused type');
      }
      console.log(JSON.stringify({ kind: 'refuse_password', refused: true }));
    `;
  }
  throw new Error(`unknown action kind: ${action.kind}`);
}

const EXPECTED_FAULT_RE = {
  'find-miss': /FIND_MISS/,
  dangling: /DANGLING_PROCESS/,
  hang: /HANG:/,
  steal: /FOCUS_STEAL|WINDOW_RAISED/,
};

async function main() {
  const opts = parseArgs(process.argv.slice(2));
  const binPath = resolveComputahBin();
  const latencies = [];
  let totalSteps = 0;
  let peakMcpRssMb = 0;
  let peakHelperRssMb = 0;
  let stealCount = 0;
  let maxRaisedMs = 0;
  let danglingCount = 0;
  let plantedDummy = null;
  const failureDir = mkdtempSync(join(tmpdir(), 'ct-fail-'));

  const actionGen =
    opts.mode === 'form'
      ? gen.oneOf([
          gen.constant({ kind: 'read' }),
          gen.constant({ kind: 'list_windows' }),
          gen.record({
            kind: gen.constant('find_agree'),
            target: gen.constantFrom('Name', 'Password'),
          }),
          gen.record({
            kind: gen.constant('type_name'),
            value: gen.constantFrom('Ada', 'Kaan', 'cafe', 'alpha'),
          }),
          gen.constant({ kind: 'refuse_password' }),
          gen.constant({ kind: 'pause_session' }),
        ])
      : gen.oneOf([
          gen.constant({ kind: 'read' }),
          gen.constant({ kind: 'list_windows' }),
          gen.record({
            kind: gen.constant('find_agree'),
            target: gen.constantFrom('Item A', 'Item B', 'Item C', 'Item D', 'Item E', 'Shuffle'),
          }),
          gen.record({
            kind: gen.constant('click_item'),
            item: gen.constantFrom('Item A', 'Item B', 'Item C', 'Item D', 'Item E'),
          }),
          gen.constant({ kind: 'shuffle' }),
          gen.constant({ kind: 'pause_session' }),
        ]);

  let caughtError = null;
  try {
    await checkProperty(
      {
        seed: opts.seed,
        maxRuns: opts.plantFault ? 1 : opts.runs,
        maxShrinkTrials: opts.plantFault ? 0 : 12,
        slowCaseMs: null,
        failureDir,
        testCommand: `node tests/trust/mbt-live.mjs --mode ${opts.mode}`,
      },
      gen.array(actionGen, { minLength: 4, maxLength: 8 }),
      async (sequence) => {
        const privateTmp = mkdtempSync(join(tmpdir(), 'ct-'));
        mkdirSync(privateTmp, { recursive: true });
        const trustTag = randomBytes(8).toString('hex');
        const fixture = launchFixture(opts.mode);
        const capturedHelpers = new Set();
        let witness = null;
        let mcp = null;
        try {
          await fixture.ready;
          witness = createWitness(fixture.pid);
          mcp = startMcpSession(binPath, privateTmp, trustTag, opts.plantFault === 'hang' ? 1 : opts.deadlineMs);
          capturedHelpers.add(mcp.pid);
          await mcp.init();

          const steps =
            opts.plantFault === 'find-miss'
              ? [...sequence, { kind: 'find_agree', target: opts.mode === 'form' ? 'Name' : 'Item A' }]
              : sequence;
          const watched = await witness.watch(async () => {
            for (let idx = 0; idx < steps.length; idx++) {
              const step = steps[idx];
              if (opts.plantFault === 'steal' && idx === Math.floor(steps.length / 2)) {
                await plantFocusSteal();
              }
              const res = await mcp.evalCode(buildStepCode(step, idx, opts));
              latencies.push(res.elapsedMs);
              totalSteps++;
              peakMcpRssMb = Math.max(peakMcpRssMb, sampleProcessRssMb(mcp.pid));
              for (const h of findTrialComputahProcesses(trustTag, privateTmp, capturedHelpers)) {
                capturedHelpers.add(h.pid);
                const rss = h.rssMb ?? sampleProcessRssMb(h.pid);
                peakHelperRssMb = Math.max(peakHelperRssMb, rss);
              }
              assert.equal(
                res.isError,
                false,
                `step ${idx} (${step.kind}) failed: ${res.text.replace(/\s+/g, ' ').slice(0, 300)}`,
              );
              assert.ok(peakMcpRssMb < 512, `MCP RSS exceeded 512 MiB ceiling: ${peakMcpRssMb} MiB`);
              assert.ok(peakHelperRssMb < 512, `Helper RSS exceeded 512 MiB ceiling: ${peakHelperRssMb} MiB`);
            }
          });

          if (watched.focusStole) stealCount++;
          maxRaisedMs = Math.max(maxRaisedMs, watched.raisedMs ?? 0);
          assert.equal(watched.focusStole, false, `FOCUS_STEAL detected by witness: ${JSON.stringify(watched)}`);
          assert.ok((watched.raisedMs ?? 0) <= 20, `WINDOW_RAISED detected by witness: ${watched.raisedMs}ms`);

          await mcp.close();
          mcp = null;

          if (opts.plantFault === 'dangling') {
            // Spawn a genuine untagged-argv stdio computah helper carrying only the inherited COMPUTAH_TRUST_TAG env var
            // (and NOT added to capturedHelpers on Unix!) to prove real reparented orphan detection.
            plantedDummy = spawn(binPath, ['--no-shared-daemon'], {
              stdio: ['pipe', 'ignore', 'ignore'],
              detached: OS !== 'win32',
              windowsHide: true,
              env: { ...process.env, COMPUTAH_TRUST_TAG: trustTag, TMPDIR: privateTmp },
            });
            if (OS === 'win32' && plantedDummy.pid) capturedHelpers.add(plantedDummy.pid);
            await new Promise((r) => setTimeout(r, 150));
          } else {
            // Give shared daemon its clean shutdown grace (~200ms) + margin.
            await new Promise((r) => setTimeout(r, 700));
          }

          const leftovers = findTrialComputahProcesses(trustTag, privateTmp, capturedHelpers);
          danglingCount += leftovers.length;
          assert.equal(leftovers.length, 0, `DANGLING_PROCESS detected after MCP exit: ${JSON.stringify(leftovers)}`);
        } finally {
          if (plantedDummy) {
            killTree(plantedDummy.pid);
            plantedDummy = null;
          }
          if (mcp) await mcp.close().catch(() => undefined);
          if (witness) witness.close();
          fixture.kill();
          rmSync(privateTmp, { recursive: true, force: true });
        }
      },
    );
  } catch (err) {
    caughtError = err;
  } finally {
    if (!opts.keepFailures) {
      rmSync(failureDir, { recursive: true, force: true });
    }
  }

  const expectedRe = opts.plantFault ? EXPECTED_FAULT_RE[opts.plantFault] : null;
  const fullErrText = caughtError
    ? `${String(caughtError.message ?? caughtError)}\n${String(caughtError.cause?.message ?? '')}`
    : '';
  const matchedFault = opts.expectFail && Boolean(caughtError) && (!expectedRe || expectedRe.test(fullErrText));
  const summary = {
    os: OS,
    mode: opts.mode,
    runs: opts.plantFault ? 1 : opts.runs,
    seed: opts.seed,
    plantFault: opts.plantFault,
    totalSteps,
    latencyMs: { p50: percentile(latencies, 0.5), p95: percentile(latencies, 0.95) },
    focusSteals: stealCount,
    maxRaisedMs,
    peakMcpRssMb,
    peakHelperRssMb,
    danglingProcesses: danglingCount,
    passed: opts.expectFail ? matchedFault : !caughtError,
    ...(caughtError ? { error: String(caughtError.message ?? caughtError).split('\n').slice(0, 6).join('\n') } : {}),
  };

  if (opts.json) {
    console.log(JSON.stringify(summary, null, 2));
  } else {
    const tag = summary.passed ? 'PASS' : 'FAIL';
    console.log(
      `[trust-harness ${tag}] os=${OS} mode=${opts.mode} runs=${summary.runs} steps=${totalSteps} ` +
        `p50=${summary.latencyMs.p50}ms p95=${summary.latencyMs.p95}ms steals=${stealCount} ` +
        `maxRaised=${maxRaisedMs}ms mcpRss=${peakMcpRssMb}MiB helperRss=${peakHelperRssMb}MiB dangling=${danglingCount}` +
        (opts.plantFault ? ` plantFault=${opts.plantFault}` : ''),
    );
    if (caughtError && !opts.expectFail) {
      console.error(caughtError.message ?? caughtError);
    }
  }
  process.exit(summary.passed ? 0 : 1);
}

main().catch((err) => {
  runAllCleanups();
  console.error(err);
  process.exit(1);
});
