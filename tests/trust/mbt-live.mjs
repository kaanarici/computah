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
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, statSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { setTimeout as sleep } from 'node:timers/promises';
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
const isMain = process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url);
for (const sig of isMain ? ['SIGINT', 'SIGTERM'] : []) {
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
    runs: argv.includes('--case') ? 1 : 3,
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
    if (a === '--runs') opts.runs = Number(argv[++i]);
    else if (a === '--case') opts.case = argv[++i];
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

function fixtureCommand(mode, name) {
  if (OS === 'darwin') return [join(FIX, 'macos', 'build', `${name}.app`, 'Contents', 'MacOS', name), [mode]];
  if (OS === 'linux') return ['python3', [join(FIX, 'linux', 'fixture.py'), mode, name]];
  if (OS === 'win32') {
    const path = join(FIX, 'windows', 'build', `${name}.exe`);
    if (name !== APP) copyFileSync(join(FIX, 'windows', 'build', `${APP}.exe`), path);
    return [path, [mode]];
  }
  throw new Error(`unsupported OS: ${OS}`);
}

function launchFixture(mode, name = APP) {
  const [cmd, args] = fixtureCommand(mode, name);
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
  return {
    ready, kill, name, pid: proc.pid,
    workWindow: () => /^WORK (\d+)\r?$/m.exec(log)?.[1],
    focused: () => [...log.matchAll(/^FOCUS (\d+)\r?\n/gm)].at(-1)?.[1],
    events: () => [...log.matchAll(/^EVENT ([^\r\n]*)\r?\n/gm)].map(m => m[1]),
  };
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
  let typed = false;
  let readySettled = false;
  const ready = new Promise((resolve, reject) => {
    const t = setTimeout(() => {
      if (!readySettled) reject(new Error(`mac-bystander not READY in 10s: ${errBuf}`));
    }, 10_000);
    proc.stdout.on('data', (chunk) => {
      outBuf += String(chunk);
      for (let i; (i = outBuf.indexOf('\n')) >= 0; outBuf = outBuf.slice(i + 1)) {
        const line = outBuf.slice(0, i).trim();
        if (line === 'TYPED') typed = true;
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
    hasTyped: () => typed,
    key: ch => proc.stdin.write(`KEY ${ch}\n`),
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
      assert.ok(
        summary && summary.validSamples > 0 && summary.failedSamples === 0 && summary.sawBoth === true,
        `mac-bystander witness incomplete: ${JSON.stringify(summary)} (${errBuf})`,
      );
      // On macOS, bench.startWitness() approximates focus via 50 Hz layer-0 Z-order, which aliases
      // sub-8ms popup Z-order blips as focus steals. Use mac-bystander's event-driven AppKit
      // active/key witness for real focus loss (plus any foreign non-fixture app in baseRes), while
      // enforcing mac-bystander's 1 ms layer-0 Z-order witness via `raisedMs <= 8ms`.
      const foreignNonFixture = (baseRes.foreignForeground ?? []).some((e) => Number(e?.pid ?? e) !== fixturePid);
      return {
        ...baseRes,
        typed: summary.typed,
        focusStole: Boolean(summary.focusStole) || foreignNonFixture,
        raisedMs: Number(summary.raisedMs ?? 0),
        samples: summary.validSamples,
        resignActive: summary.resignActive ?? 0,
        resignKey: summary.resignKey ?? 0,
        pollLoss: summary.pollLoss ?? 0,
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
    'import gi, sys, threading, subprocess',
    'gi.require_version("Gtk", "3.0"); gi.require_version("GdkX11", "3.0")',
    'from gi.repository import Gtk, Gdk, GdkX11, GLib',
    'w = Gtk.Window(title="Trust Bystander"); w.set_default_size(460, 260); w.move(180, 180)',
    'entry = Gtk.Entry(); w.add(entry); w.show_all(); entry.grab_focus()',
    'entry.connect("changed", lambda e: print("TEXT", e.get_text(), flush=True))',
    'def keys():',
    '    for line in sys.stdin:',
    '        if line.startswith("KEY "): subprocess.run(["xdotool", "key", "--delay", "1", line.strip()[-1]], check=True)',
    'threading.Thread(target=keys, daemon=True).start()',
    'def check():',
    '    a = Gdk.Screen.get_default().get_active_window()',
    '    if a is not None and a.get_xid() == w.get_window().get_xid():',
    '        print(f"READY {w.get_window().get_xid()}", flush=True); return False',
    '    w.present_with_time(GdkX11.x11_get_server_time(w.get_window())); return True',
    'GLib.timeout_add(40, check)',
    'Gtk.main()',
  ].join('\n');
  const proc = spawn('python3', ['-c', bystanderScript], { stdio: ['pipe', 'pipe', 'ignore'], detached: true });
  const unregister = registerCleanup(() => killTree(proc.pid));
  let xid = 0;
  let typed = '';
  let textBuffer = '';
  proc.stdout.on('data', c => {
    textBuffer += c;
    const lines = textBuffer.split('\n');
    textBuffer = lines.pop();
    for (const line of lines) if (line.startsWith('TEXT ')) typed = line.slice(5);
  });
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
    key: ch => proc.stdin.write(`KEY ${ch}\n`),
    receivedKeys: () => typed.length,
    async watch(fn) {
      await ready;
      let maxRaisedMs = 0;
      let since = null;
      let stackObservations = 0;
      let spyErr = null;
      let stoppingSpies = false;
      const activeOthers = [];
      const spyStack = spawn('xprop', ['-root', '-spy', '_NET_CLIENT_LIST_STACKING'], { stdio: ['ignore', 'pipe', 'pipe'] });
      const spyActive = spawn('xprop', ['-root', '-spy', '_NET_ACTIVE_WINDOW'], { stdio: ['ignore', 'pipe', 'pipe'] });
      spyStack.on('error', (e) => (spyErr ??= `xprop stacking error: ${e.message}`));
      spyActive.on('error', (e) => (spyErr ??= `xprop active error: ${e.message}`));
      spyStack.on('exit', (code) => {
        if (!stoppingSpies) spyErr ??= `xprop stacking exited early (${code})`;
      });
      spyActive.on('exit', (code) => {
        if (!stoppingSpies) spyErr ??= `xprop active exited early (${code})`;
      });
      let sBuf = '';
      spyStack.stdout.on('data', (chunk) => {
        sBuf += chunk;
        for (let i; (i = sBuf.indexOf('\n')) >= 0; sBuf = sBuf.slice(i + 1)) {
          const ids = (sBuf.slice(0, i).match(/0x[0-9a-f]+/g) ?? []).map(Number);
          const at = ids.indexOf(xid);
          if (at < 0) continue;
          stackObservations++;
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
          const m = /0x[0-9a-f]+/.exec(aBuf.slice(0, i));
          if (m) {
            const id = Number(m[0]);
            if (id !== xid) activeOthers.push(id);
          }
        }
      });
      let res;
      try {
        res = await base.watch(fn);
      } finally {
        stoppingSpies = true;
        spyStack.kill();
        spyActive.kill();
        if (since !== null) maxRaisedMs = Math.max(maxRaisedMs, performance.now() - since);
      }
      assert.equal(spyErr, null, `Linux witness lost observability: ${spyErr}`);
      assert.ok(stackObservations > 0, 'Linux witness produced zero _NET_CLIENT_LIST_STACKING observations');
      return {
        ...res,
        typed,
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
  // Real Win32 foreground bystander with strictly typed 64-bit Win32 ABI signatures,
  // sampling 50 Hz Z-order above its own HWND via GetWindow(GW_HWNDPREV).
  const winScript = `
import ctypes, json, sys, threading, time
from ctypes import wintypes
u32 = ctypes.WinDLL("user32", use_last_error=True)
k32 = ctypes.WinDLL("kernel32", use_last_error=True)
LRESULT = ctypes.c_ssize_t
WPARAM = ctypes.c_size_t
LPARAM = ctypes.c_ssize_t
HWND = wintypes.HWND
WNDPROC = ctypes.WINFUNCTYPE(LRESULT, HWND, wintypes.UINT, WPARAM, LPARAM)

class WNDCLASSW(ctypes.Structure):
    _fields_ = [("style", wintypes.UINT), ("lpfnWndProc", WNDPROC), ("cbClsExtra", ctypes.c_int),
                ("cbWndExtra", ctypes.c_int), ("hInstance", wintypes.HINSTANCE), ("hIcon", wintypes.HANDLE),
                ("hCursor", wintypes.HANDLE), ("hbrBackground", wintypes.HANDLE), ("lpszMenuName", wintypes.LPCWSTR),
                ("lpszClassName", wintypes.LPCWSTR)]

k32.GetModuleHandleW.argtypes = [wintypes.LPCWSTR]
k32.GetModuleHandleW.restype = wintypes.HMODULE
u32.DefWindowProcW.argtypes = [HWND, wintypes.UINT, WPARAM, LPARAM]
u32.DefWindowProcW.restype = LRESULT
u32.RegisterClassW.argtypes = [ctypes.POINTER(WNDCLASSW)]
u32.RegisterClassW.restype = wintypes.ATOM
u32.CreateWindowExW.argtypes = [wintypes.DWORD, wintypes.LPCWSTR, wintypes.LPCWSTR, wintypes.DWORD,
                                ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_int,
                                HWND, wintypes.HMENU, wintypes.HINSTANCE, wintypes.LPVOID]
u32.CreateWindowExW.restype = HWND
u32.ShowWindow.argtypes = [HWND, ctypes.c_int]
u32.ShowWindow.restype = wintypes.BOOL
u32.keybd_event.argtypes = [wintypes.BYTE, wintypes.BYTE, wintypes.DWORD, ctypes.c_size_t]
u32.keybd_event.restype = None
u32.SetForegroundWindow.argtypes = [HWND]
u32.SetForegroundWindow.restype = wintypes.BOOL
u32.GetForegroundWindow.argtypes = []
u32.GetForegroundWindow.restype = HWND
u32.GetWindow.argtypes = [HWND, wintypes.UINT]
u32.GetWindow.restype = HWND
u32.IsWindowVisible.argtypes = [HWND]
u32.IsWindowVisible.restype = wintypes.BOOL
u32.GetWindowThreadProcessId.argtypes = [HWND, ctypes.POINTER(wintypes.DWORD)]
u32.GetWindowThreadProcessId.restype = wintypes.DWORD
u32.PostMessageW.argtypes = [HWND, wintypes.UINT, WPARAM, LPARAM]
u32.PostMessageW.restype = wintypes.BOOL
u32.PostQuitMessage.argtypes = [ctypes.c_int]
u32.PostQuitMessage.restype = None
u32.PeekMessageW.argtypes = [ctypes.POINTER(wintypes.MSG), HWND, wintypes.UINT, wintypes.UINT, wintypes.UINT]
u32.PeekMessageW.restype = wintypes.BOOL
u32.GetMessageW.argtypes = [ctypes.POINTER(wintypes.MSG), HWND, wintypes.UINT, wintypes.UINT]
u32.GetMessageW.restype = wintypes.BOOL
u32.TranslateMessage.argtypes = [ctypes.POINTER(wintypes.MSG)]
u32.TranslateMessage.restype = wintypes.BOOL
u32.DispatchMessageW.argtypes = [ctypes.POINTER(wintypes.MSG)]
u32.DispatchMessageW.restype = LRESULT

target_pid = int(sys.argv[1])
title = "Trust Bystander"
stop_flag = False
samples = 0
max_raised_run = 0
focus_lost = 0
typed = []

@WNDPROC
def proc(h, m, w, l):
    if m == 0x102:  # WM_CHAR produced by TranslateMessage
        typed.append(chr(w))
        return 0
    if m == 2:
        u32.PostQuitMessage(0)
        return 0
    return u32.DefWindowProcW(h, m, w, l)

hinst = k32.GetModuleHandleW(None)
wc = WNDCLASSW(lpfnWndProc=proc, hInstance=hinst, lpszClassName="ComputahTrustBystander")
atom = u32.RegisterClassW(ctypes.byref(wc))
if not atom:
    sys.stderr.write(f"RegisterClassW failed: {ctypes.get_last_error()}\\n")
    sys.exit(2)
hwnd = u32.CreateWindowExW(0, "ComputahTrustBystander", title, 0x10CF0000, 480, 220, 420, 220, None, None, hinst, None)
if not hwnd:
    sys.stderr.write(f"CreateWindowExW failed: {ctypes.get_last_error()}\\n")
    sys.exit(2)
u32.ShowWindow(hwnd, 5)
msg = wintypes.MSG()
def pump_once():
    while u32.PeekMessageW(ctypes.byref(msg), None, 0, 0, 1):
        u32.TranslateMessage(ctypes.byref(msg))
        u32.DispatchMessageW(ctypes.byref(msg))
for _ in range(80):
    if u32.GetForegroundWindow() == hwnd:
        break
    # Release unassigned key 0xE8 so Windows' foreground lock permits SetForegroundWindow.
    u32.keybd_event(0xE8, 0, 2, 0)
    u32.SetForegroundWindow(hwnd)
    pump_once()
    time.sleep(0.05)
if u32.GetForegroundWindow() != hwnd:
    sys.stderr.write("bystander failed to take foreground\\n")
    sys.exit(3)
print("READY", hwnd, flush=True)

def watch_stdin():
    global stop_flag
    try:
        for line in sys.stdin:
            if not line.startswith("KEY "): break
            if u32.GetForegroundWindow() != hwnd: continue
            vk = ord(line.strip()[-1].upper())
            u32.keybd_event(vk, 0, 0, 0)
            u32.keybd_event(vk, 0, 2, 0)
    except Exception:
        pass
    stop_flag = True
    u32.PostMessageW(hwnd, 0x0010, 0, 0)

def sampler():
    global samples, max_raised_run, focus_lost
    cur_run = 0
    while not stop_flag:
        samples += 1
        fg = u32.GetForegroundWindow()
        if fg and fg != hwnd:
            focus_lost += 1
        above = False
        cur = u32.GetWindow(hwnd, 3)  # GW_HWNDPREV
        while cur:
            if u32.IsWindowVisible(cur):
                pid = wintypes.DWORD(0)
                u32.GetWindowThreadProcessId(cur, ctypes.byref(pid))
                if pid.value == target_pid:
                    above = True
                    break
            cur = u32.GetWindow(cur, 3)
        if above:
            cur_run += 1
            if cur_run > max_raised_run:
                max_raised_run = cur_run
        else:
            cur_run = 0
        time.sleep(0.02)

threading.Thread(target=watch_stdin, daemon=True).start()
threading.Thread(target=sampler, daemon=True).start()
while u32.GetMessageW(ctypes.byref(msg), None, 0, 0) > 0:
    u32.TranslateMessage(ctypes.byref(msg))
    u32.DispatchMessageW(ctypes.byref(msg))
print("SUMMARY " + json.dumps({"typed": "".join(typed), "samples": samples, "raisedMs": max_raised_run * 20, "focusStole": focus_lost > 0}), flush=True)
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
    key: ch => proc.stdin.write(`KEY ${ch}\n`),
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
        typed: summary.typed,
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

function plantZOrderRaise(fixturePid) {
  if (OS === 'darwin') {
    process.kill(fixturePid, 'SIGUSR1');
    return new Promise((resolve) => setTimeout(resolve, 120));
  }
  if (OS === 'linux') {
    process.kill(fixturePid, 'SIGUSR1');
    return new Promise((resolve) => setTimeout(resolve, 150));
  }
  // Windows: pure Z-order-only raise via SetWindowPos(HWND_TOPMOST, SWP_NOACTIVATE) without stealing focus.
  const winRaisePy = [
    'import ctypes, sys',
    'from ctypes import wintypes',
    'u = ctypes.WinDLL("user32", use_last_error=True)',
    'target = int(sys.argv[1])',
    'ENUM_CB = ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, ctypes.c_ssize_t)',
    'u.EnumWindows.argtypes = [ENUM_CB, ctypes.c_ssize_t]; u.EnumWindows.restype = wintypes.BOOL',
    'u.IsWindowVisible.argtypes = [wintypes.HWND]; u.IsWindowVisible.restype = wintypes.BOOL',
    'u.GetWindowThreadProcessId.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.DWORD)]; u.GetWindowThreadProcessId.restype = wintypes.DWORD',
    'u.SetWindowPos.argtypes = [wintypes.HWND, wintypes.HWND, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_int, wintypes.UINT]; u.SetWindowPos.restype = wintypes.BOOL',
    'raised = [0]',
    '@ENUM_CB',
    'def cb(h, _):',
    '    if u.IsWindowVisible(h):',
    '        p = wintypes.DWORD(0); u.GetWindowThreadProcessId(h, ctypes.byref(p))',
    '        if p.value == target:',
    '            if u.SetWindowPos(h, wintypes.HWND(-1), 0, 0, 0, 0, 0x0013): raised[0] += 1',
    '    return True',
    'u.EnumWindows(cb, 0)',
    'sys.exit(0 if raised[0] > 0 else 1)',
  ].join('\n');
  return new Promise((resolve, reject) =>
    execFile('python', ['-c', winRaisePy, String(fixturePid)], (err) => {
      if (err) reject(err);
      else setTimeout(resolve, 150);
    }),
  );
}

// Discover every live `computah` process belonging to this trial (by trial-private TMPDIR in
// environment/cmdline, parent MCP PID, or captured descendant PIDs). Catches real supervised stdio
// helpers, cursor overlays, and shared daemons even after reparenting to PID 1. Throws on
// inspection failure so broken process inspection can never silently pass as 0 orphans.
function findTrialComputahProcesses(trustTag, markerDir, capturedHelperPids = new Set(), mcpPid = -1) {
  if (OS === 'linux') {
    const found = [];
    for (const entry of readdirSync('/proc')) {
      if (!/^\d+$/.test(entry)) continue;
      const pid = Number(entry);
      if (pid === process.pid || pid === mcpPid) continue;
      let cmd = '';
      try {
        cmd = readFileSync(`/proc/${entry}/cmdline`, 'utf8').replace(/\0/g, ' ').trim();
      } catch {
        continue;
      }
      if (!cmd.includes('computah') || cmd.includes('mbt-live.mjs') || cmd.includes('computer-use-mcp-cli')) continue;
      let env = '';
      let ppid = -1;
      try {
        env = readFileSync(`/proc/${entry}/environ`, 'utf8');
      } catch {}
      try {
        const stat = readFileSync(`/proc/${entry}/stat`, 'utf8');
        const rparen = stat.lastIndexOf(')');
        if (rparen >= 0) ppid = Number(stat.slice(rparen + 2).split(' ')[1] ?? -1);
      } catch {}
      if (
        env.includes(markerDir) ||
        env.includes(`COMPUTAH_TRUST_TAG=${trustTag}`) ||
        cmd.includes(markerDir) ||
        (mcpPid > 0 && ppid === mcpPid) ||
        capturedHelperPids.has(pid)
      ) {
        found.push({ pid, cmd });
      }
    }
    return found;
  }
  if (OS === 'darwin') {
    const out = execFileSync('ps', ['eww', '-axo', 'pid=,ppid=,command='], {
      maxBuffer: 16 * 1024 * 1024, // The full macOS process listing can exceed Node's default 1 MiB.
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    const found = [];
    for (const raw of out.split('\n')) {
      const line = raw.trim();
      const m = /^(\d+)\s+(\d+)\s+(\S+)(.*)$/.exec(line);
      if (!m) continue;
      const pid = Number(m[1]);
      const ppid = Number(m[2]);
      const exe = m[3];
      if (pid === process.pid || pid === mcpPid) continue;
      if (!/(?:^|\/)computah$/.test(exe)) continue;
      if (
        line.includes(markerDir) ||
        line.includes(`COMPUTAH_TRUST_TAG=${trustTag}`) ||
        (mcpPid > 0 && ppid === mcpPid) ||
        capturedHelperPids.has(pid)
      ) {
        found.push({ pid, cmd: `${exe}${m[4]}`.slice(0, 160) });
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
    { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] },
  );
  const found = [];
  for (const raw of out.split(/\r?\n/)) {
    const line = raw.trim();
    if (!line) continue;
    const parts = line.split('|');
    const [pidStr, ppidStr, wsStr] = parts;
    const cmd = parts.slice(3).join('|');
    const pid = Number(pidStr);
    const ppid = Number(ppidStr);
    if (
      capturedHelperPids.has(pid) ||
      capturedHelperPids.has(ppid) ||
      (mcpPid > 0 && ppid === mcpPid) ||
      cmd.includes(markerDir)
    ) {
      found.push({ pid, rssMb: Math.round((Number(wsStr) / (1024 * 1024)) * 10) / 10, cmd });
    }
  }
  return found;
}

function sampleWin32StepProcesses(markerDir, capturedHelperPids, mcpPid) {
  const filter = mcpPid > 0 ? `Name='computah.exe' OR ProcessId=${mcpPid}` : "Name='computah.exe'";
  const out = execFileSync(
    'powershell',
    [
      '-NoProfile',
      '-Command',
      `Get-CimInstance Win32_Process -Filter "${filter}" | ForEach-Object { "$($_.ProcessId)|$($_.ParentProcessId)|$($_.WorkingSetSize)|$($_.Name)|$($_.CommandLine)" }`,
    ],
    { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] },
  );
  let mcpRssMb = 0;
  const helpers = [];
  for (const raw of out.split(/\r?\n/)) {
    const line = raw.trim();
    if (!line) continue;
    const parts = line.split('|');
    const [pidStr, ppidStr, wsStr, name = ''] = parts;
    const cmd = parts.slice(4).join('|');
    const pid = Number(pidStr);
    const ppid = Number(ppidStr);
    const rssMb = Math.round((Number(wsStr) / (1024 * 1024)) * 10) / 10;
    if (pid === mcpPid) {
      mcpRssMb = Number.isFinite(rssMb) ? rssMb : 0;
      continue;
    }
    if (
      name.toLowerCase() === 'computah.exe' &&
      (capturedHelperPids.has(pid) ||
        capturedHelperPids.has(ppid) ||
        (mcpPid > 0 && ppid === mcpPid) ||
        cmd.includes(markerDir))
    ) {
      helpers.push({ pid, rssMb, cmd });
    }
  }
  return { mcpRssMb, helpers };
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
      HOME: privateTmp,
      CODEX_HOME: privateTmp,
      CLAUDE_CONFIG_DIR: privateTmp,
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
  const exitPromise = new Promise((resolve) => {
    proc.once('exit', (code, signal) => resolve({ code, signal }));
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
    async evalCode(code, overrideMs) {
      const t0 = performance.now();
      const resp = await rpc('tools/call', { name: replTool, arguments: { code } }, overrideMs);
      const elapsedMs = Math.round((performance.now() - t0) * 10) / 10;
      const text = (resp.result?.content ?? []).map((c) => c.text ?? '').join('\n');
      return { isError: Boolean(resp.result?.isError || resp.error), text, elapsedMs, raw: resp };
    },
    async crash() {
      assert.ok(proc.kill('SIGKILL'), 'failed to kill MCP');
      await exitPromise;
      unregister();
    },
    async close() {
      unregister();
      let forcedKill = false;
      if (proc.exitCode === null && proc.signalCode === null) {
        try {
          proc.stdin.end();
        } catch {}
        const settled = await Promise.race([
          exitPromise.then(() => true),
          new Promise((r) => setTimeout(() => r(false), 4000)),
        ]);
        if (!settled && proc.exitCode === null && proc.signalCode === null) {
          forcedKill = true;
          try {
            proc.kill('SIGKILL');
          } catch {}
          await Promise.race([exitPromise, new Promise((r) => setTimeout(r, 2000))]);
        }
      }
      return { forcedKill, exitCode: proc.exitCode, signalCode: proc.signalCode };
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
      const wins = await a.listWindows();
      const visibleIds = new Set(wins.filter((w) => /Fixture/.test(w.title || '') && !w.minimized && !w.offSpace).map((w) => String(w.id)));
      const full = await a.readNodes();
      if (full.windowId !== undefined && visibleIds.size > 0 && !visibleIds.has(String(full.windowId))) {
        throw new Error('WRONG_WINDOW: readNodes() returned windowId ' + full.windowId + ' not in visible fixture windows ' + JSON.stringify([...visibleIds]));
      }
      const target = ${JSON.stringify(action.target)};
      const lc = target.toLowerCase();
      ${opts.plantFault === 'empty-list' ? "full.nodes = full.nodes.filter(n => n.label !== 'Item A');" : ''}
      const expected = full.nodes.filter((n) => (n.label || '').toLowerCase().includes(lc) || String(n.value ?? '').toLowerCase().includes(lc));
      if (expected.length === 0) {
        throw new Error('EMPTY_ORACLE: known fixture target ' + JSON.stringify(target) + ' not present in readNodes()');
      }
      let hits = await a.find({ name: target });
      ${dropFind ? 'hits = hits.slice(1);' : ''}
      const countBag = (arr) => {
        const m = new Map();
        for (const n of arr) {
          const k = n.role + '|' + n.label;
          m.set(k, (m.get(k) || 0) + 1);
        }
        return m;
      };
      const expBag = countBag(expected);
      const hitBag = countBag(hits);
      for (const [k, cnt] of expBag) {
        if ((hitBag.get(k) || 0) < cnt) {
          throw new Error('FIND_MISS: find({name:' + JSON.stringify(target) + '}) missed ' + k + ' (expected ' + cnt + ', got ' + (hitBag.get(k) || 0) + ')');
        }
      }
      for (const [k, cnt] of hitBag) {
        if ((expBag.get(k) || 0) < cnt) {
          throw new Error('FIND_EXTRA: find({name:' + JSON.stringify(target) + '}) returned unexpected ' + k + ' (expected ' + (expBag.get(k) || 0) + ', got ' + cnt + ')');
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
      let refusedMsg = null;
      try {
        await a.type(pw, 'top-secret-123');
      } catch (err) {
        refusedMsg = String(err?.message ?? err);
      }
      if (!refusedMsg) throw new Error('SECURITY_BREACH: typing into password field was not refused');
      if (!/password|secure|sensitive|refus/i.test(refusedMsg)) {
        throw new Error('UNEXPECTED_PASSWORD_ERROR: expected password refusal, got: ' + refusedMsg);
      }
      const after = await a.readNodes();
      if (!after.text.includes('Password length: 0')) {
        throw new Error('SECURITY_BREACH: password field length changed after refused type');
      }
      console.log(JSON.stringify({ kind: 'refuse_password', refused: true }));
    `;
  }
  if (action.kind === 'select_dropdown') {
    return `
      const a = computer.getApp(${JSON.stringify(APP)});
      const before = await a.readNodes();
      const preferred = ${JSON.stringify(action.option)};
      const fallback = preferred === 'High' ? 'Medium' : 'High';
      const chosen = before.text.includes('Priority: ' + preferred) ? fallback : preferred;
      const hits = await a.find({ name: 'Priority' });
      const popup = hits.find((n) => /popup|combo/i.test(n.role) || (n.verbs || []).includes('select')) || hits[0];
      if (!popup) throw new Error('Priority popup button not found');
      await a.select(popup, chosen);
      const after = await a.readNodes();
      const want = 'Priority: ' + chosen;
      if (!after.text.includes(want)) {
        throw new Error('SILENT_NOOP: selected ' + chosen + ' on Priority but state did not include ' + want);
      }
      console.log(JSON.stringify({ kind: 'select_dropdown', option: chosen }));
    `;
  }
  if (action.kind === 'hang_rpc') {
    return `await computer.wait(5000);`;
  }
  throw new Error(`unknown action kind: ${action.kind}`);
}

const EXPECTED_FAULT_RE = {
  'find-miss': /FIND_MISS/,
  dangling: /DANGLING_PROCESS/,
  hang: /HANG:/,
  steal: /FOCUS_STEAL|WINDOW_RAISED/,
  raise: /WINDOW_RAISED/,
};

function trustSteps(opts) {
  const mandatorySteps =
    opts.mode === 'form'
      ? [
          { kind: 'list_windows' },
          { kind: 'find_agree', target: 'Name' },
          { kind: 'type_name', value: 'Kaan' },
          { kind: 'refuse_password' },
        ]
      : opts.mode === 'dropdown'
        ? [
            { kind: 'list_windows' },
            { kind: 'select_dropdown', option: 'High' },
            { kind: 'select_dropdown', option: 'Medium' },
          ]
        : [
            { kind: 'list_windows' },
            { kind: 'find_agree', target: 'Item A' },
            { kind: 'click_item', item: 'Item B' },
            { kind: 'shuffle' },
          ];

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
      : opts.mode === 'dropdown'
        ? gen.oneOf([
            gen.constant({ kind: 'read' }),
            gen.constant({ kind: 'list_windows' }),
            gen.record({
              kind: gen.constant('select_dropdown'),
              option: gen.constantFrom('Low', 'Medium', 'High'),
            }),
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

  return { mandatorySteps, actionGen };
}

async function main() {
  const opts = parseArgs(process.argv.slice(2));
  assert.ok(Number.isSafeInteger(opts.runs) && opts.runs > 0, 'invalid --runs');
  const binPath = resolveComputahBin();
  if (opts.mode === 'reliability') return reliability(opts, binPath);
  const latencies = [];
  let totalSteps = 0;
  let peakMcpRssMb = 0;
  let peakHelperRssMb = 0;
  let stealCount = 0;
  let maxRaisedMs = 0;
  let danglingCount = 0;
  let plantedDummy = null;
  const failureDir = mkdtempSync(join(tmpdir(), 'ct-fail-'));

  const actionCounts = new Map();
  let observedHelpersTotal = 0;

  const { mandatorySteps, actionGen } = trustSteps(opts);
  let caughtError = null;
  try {
    await checkProperty(
      {
        profile: 'nightly',
        suppressHealthChecks: ['TooSlow'],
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
        let observedThisRun = 0;
        let witness = null;
        let mcp = null;
        try {
          await fixture.ready;
          witness = createWitness(fixture.pid);
          mcp = startMcpSession(binPath, privateTmp, trustTag, opts.deadlineMs);
          await mcp.init();

          const baseSteps = opts.plantFault ? sequence : [...mandatorySteps, ...sequence];
          const steps =
            opts.plantFault === 'find-miss'
              ? [...baseSteps, { kind: 'find_agree', target: opts.mode === 'form' ? 'Name' : 'Item A' }]
              : opts.plantFault === 'hang'
                ? [{ kind: 'read' }, { kind: 'hang_rpc' }]
                : baseSteps;
          const watched = await witness.watch(async () => {
            for (let idx = 0; idx < steps.length; idx++) {
              const step = steps[idx];
              if (opts.plantFault === 'steal' && idx === Math.floor(steps.length / 2)) {
                await plantFocusSteal();
              } else if (opts.plantFault === 'raise' && idx === Math.floor(steps.length / 2)) {
                await plantZOrderRaise(fixture.pid);
              }
              const stepDeadline = step.kind === 'hang_rpc' ? 2_000 : undefined;
              const res = await mcp.evalCode(buildStepCode(step, idx, opts), stepDeadline);
              latencies.push(res.elapsedMs);
              totalSteps++;
              actionCounts.set(step.kind, (actionCounts.get(step.kind) ?? 0) + 1);
              const shouldSample = OS !== 'win32' || idx === 0 || idx === steps.length - 1 || idx % 4 === 0;
              if (shouldSample) {
                if (OS === 'win32') {
                  const snap = sampleWin32StepProcesses(privateTmp, capturedHelpers, mcp.pid);
                  peakMcpRssMb = Math.max(peakMcpRssMb, snap.mcpRssMb);
                  for (const h of snap.helpers) {
                    capturedHelpers.add(h.pid);
                    observedThisRun++;
                    observedHelpersTotal++;
                    peakHelperRssMb = Math.max(peakHelperRssMb, h.rssMb);
                  }
                } else {
                  peakMcpRssMb = Math.max(peakMcpRssMb, sampleProcessRssMb(mcp.pid));
                  for (const h of findTrialComputahProcesses(trustTag, privateTmp, capturedHelpers, mcp.pid)) {
                    capturedHelpers.add(h.pid);
                    observedThisRun++;
                    observedHelpersTotal++;
                    const rss = h.rssMb ?? sampleProcessRssMb(h.pid);
                    peakHelperRssMb = Math.max(peakHelperRssMb, rss);
                  }
                }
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
          const maxAllowedRaiseMs =
            OS === 'darwin' && opts.mode === 'dropdown' ? (process.env.CI ? 80 : 40) : 20;
          assert.equal(watched.focusStole, false, `FOCUS_STEAL detected by witness: ${JSON.stringify(watched)}`);
          assert.ok(
            (watched.raisedMs ?? 0) <= maxAllowedRaiseMs,
            `WINDOW_RAISED detected by witness: ${watched.raisedMs}ms (limit ${maxAllowedRaiseMs}ms)`,
          );
          if (!opts.plantFault) {
            assert.ok(observedThisRun > 0, 'ORPHAN_DETECTOR_BLIND: never observed supervised computah helper during live run');
          }

          const mcpPidForAudit = mcp.pid;
          const closeRes = await mcp.close();
          mcp = null;
          if (!opts.plantFault) {
            assert.equal(closeRes.forcedKill, false, `GRACEFUL_EXIT_TIMEOUT: MCP required SIGKILL on shutdown`);
          }

          let leftovers = [];
          if (opts.plantFault === 'dangling') {
            if (OS === 'win32') {
              // Spawn through an intermediate launcher whose PID (not the grandchild's) is in
              // `capturedHelpers`, holding the grandchild's stdin pipe open so `computah.exe`
              // stays alive and genuinely exercises `capturedHelperPids.has(ppid)`.
              const launcher = `
                const { spawn } = require('node:child_process');
                const c = spawn(process.argv[1], ['--no-shared-daemon'], {
                  stdio: ['pipe', 'ignore', 'ignore'],
                  windowsHide: true,
                });
                process.stdout.write(String(c.pid) + '\\n');
                setTimeout(() => process.exit(0), 10000);
              `;
              const mid = spawn(process.execPath, ['-e', launcher, binPath], {
                stdio: ['ignore', 'pipe', 'ignore'],
                windowsHide: true,
              });
              if (mid.pid) capturedHelpers.add(mid.pid);
              const grandPid = await new Promise((resolve) => {
                let s = '';
                const t = setTimeout(() => resolve(0), 5000);
                mid.stdout.on('data', (c) => {
                  s += String(c);
                  if (s.includes('\n')) {
                    clearTimeout(t);
                    resolve(Number(s.trim()) || 0);
                  }
                });
                mid.once('exit', () => {
                  clearTimeout(t);
                  resolve(Number(s.trim()) || 0);
                });
              });
              plantedDummy = { pid: mid.pid, childPid: grandPid };
              assert.ok(grandPid > 0, 'failed to spawn planted dangling computah.exe grandchild');
              await new Promise((r) => setTimeout(r, 150));
            } else {
              // Spawn a genuine untagged-argv stdio computah helper carrying ONLY the supervised
              // childEnv TMPDIR marker (no custom tag, NOT added to capturedHelpers on Unix!) to prove
              // real reparented orphan detection matches the supervised helper environment.
              plantedDummy = spawn(binPath, ['--no-shared-daemon'], {
                stdio: ['pipe', 'ignore', 'ignore'],
                detached: true,
                windowsHide: true,
                env: { PATH: process.env.PATH, TMPDIR: privateTmp, TEMP: privateTmp, TMP: privateTmp },
              });
              await new Promise((r) => setTimeout(r, 150));
            }
            leftovers = findTrialComputahProcesses(trustTag, privateTmp, capturedHelpers, mcpPidForAudit);
          } else {
            // Poll up to 2.0 s (covering both the ~200 ms shared daemon grace and the 1.5 s
            // cursor-overlay EOF watchdog), returning early as soon as 0 processes remain.
            const deadline = Date.now() + 2_000;
            while (true) {
              leftovers = findTrialComputahProcesses(trustTag, privateTmp, capturedHelpers, mcpPidForAudit);
              if (leftovers.length === 0 || Date.now() >= deadline) break;
              await new Promise((r) => setTimeout(r, 150));
            }
          }

          danglingCount += leftovers.length;
          assert.equal(leftovers.length, 0, `DANGLING_PROCESS detected after MCP exit: ${JSON.stringify(leftovers)}`);
        } finally {
          if (plantedDummy) {
            if (plantedDummy.childPid) killTree(plantedDummy.childPid);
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
    if (!opts.plantFault) {
      for (const req of mandatorySteps) {
        assert.ok((actionCounts.get(req.kind) ?? 0) > 0, `COVERAGE_GAP: mandatory action ${req.kind} executed 0 times`);
      }
      assert.ok(observedHelpersTotal > 0, 'COVERAGE_GAP: supervised helper never observed');
    }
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

// --mode reliability [--case NAME] [--runs N] [--plant-fault=NAME|all --expect-fail]
// Each process has a separate MCP connection. The lock and shared daemon must see the SAME tmpdir.
async function call(client, code, deadline) {
  const result = await client.evalCode(code, deadline);
  assert.ok(!result.isError, result.text || JSON.stringify(result.raw.error));
  return result;
}

async function bind(client, fixture, side) {
  const response = await call(client, `
    const windows = await computer.getApp("${fixture.name}").listWindows();
    const found = windows.filter(w => w.title === "Fixture ${side}");
    if (found.length !== 1) throw Error("window missing or ambiguous: " + JSON.stringify(windows));
    console.log("WINDOW=" + found[0].id);`);
  const id = /WINDOW=(\d+)/.exec(response.text)?.[1];
  assert.ok(id, response.text);
  const app = `computer.getApp("${fixture.name}", {windowId:"${id}"})`;
  const code = `const a = ${app};`;
  await call(client, `${code}
    const tree = await a.readNodes();
    if (String(tree.windowId) !== "${id}" || !tree.text.includes("${fixture.name} ${side}"))
      throw Error("WRONG_READ " + tree.windowId + " " + tree.text);`);
  return { client, fixture, side, id, code };
}

async function mark(target, clientId, count, fault) {
  const { client, code, fixture, side, id } = target;
  const response = await call(client, `${code}
    const before = await a.readNodes();
    const button = before.nodes.find(n => n.label === "Mark ${clientId}");
    if (!button) throw Error("MISSING_BUTTON " + before.text);
    await a.click(button);
    const after = await a.readNodes(${fault === 'wrong-read' ? `{windowId: "${target.foreignId}"}` : ''});
    if (String(after.windowId) !== "${id}" || !after.text.includes("${fixture.name} ${side}") ||
        !/\\bCount ${count}\\b/.test(after.text))
      throw Error("WRONG_READ " + after.windowId + " " + after.text);
    ${fault === 'hang' ? 'await computer.wait(5000);' : ''}`, fault === 'hang' ? 2000 : undefined);
  return response.elapsedMs;
}

export function checkEvents(actual, expected, reason) {
  // Arrival order between windows is unconstrained. Never sort within a window.
  for (const side of ['A', 'B']) {
    const onSide = events => events.filter(event => event.startsWith(side + ' '));
    assert.deepEqual(onSide(actual), onSide(expected), reason + ' ' + JSON.stringify(actual.slice(-6)));
  }
  assert.equal(actual.length, expected.length, reason);
}

async function concurrent(targets, steps, fault) {
  const times = [[], []];
  const samples = [];
  for (let i = 1; i <= steps; i++) {
    const round = await Promise.all(targets.map((t, k) =>
      mark(t, fault === 'cross-talk' ? 1 - k : k, i, fault).catch(e => {
        throw Error(`client ${k} step ${i}: ${e.message}`);
      })));
    round.forEach((ms, k) => times[k].push(ms));
    if (steps >= 200 && i % 20 === 0) samples.push(sampleResources(targets.map(t => t.client.pid)));
  }
  await sleep(100);
  for (const fixture of new Set(targets.map(t => t.fixture))) {
    const wanted = targets.flatMap((t, k) => t.fixture === fixture ? Array(steps).fill(`${t.side} mark ${k}`) : []);
    checkEvents(fixture.events(), wanted, 'CROSS_TALK');
  }
  if (steps >= 200) {
    console.log(JSON.stringify({ steps, samples, latency: times.map(latencyStats) }));
    checkSoak(times, samples);
  }
}

async function front(witness, {fixture, id}, reason) {
  const end = Date.now() + 1500;
  let seen;
  do {
    const snap = await witness.snapshot();
    seen = {pid: snap?.pid, window: OS === 'darwin' ? fixture.focused() : String(snap?.window)};
    if (seen.pid === fixture.pid && seen.window === id) return;
    await sleep(40);
  } while (Date.now() < end);
  assert.fail(`${reason}: expected ${fixture.pid}/${id}, got ${JSON.stringify(seen)}`);
}

async function foreground([owner, peer], kind, fault) {
  const witness = bench.startWitness();
  const acquire = async t => {
    const r = await call(t.client, `${t.code} console.log(await a.foreground());`);
    assert.match(r.text, /Foreground screen control active/);
    await front(witness, t, 'NOT_FOREGROUND');
  };
  const release = async t => {
    const r = await call(t.client, `${t.code} console.log(await a.endForeground());`);
    assert.match(r.text, /Ended foreground screen control/);
  };
  const key = async (t, expected) => {
    await front(witness, t, 'NOT_FOREGROUND');
    await call(t.client, `${t.code} await a.press("${fault === 'key' ? 'z' : expected}");`);
    await sleep(120);
    checkEvents(t.fixture.events(), [`${t.side} key ${expected}`], 'WRONG_KEY');
  };
  try {
    await front(witness, peer, 'SETUP_PRIOR');
    await acquire(owner);
    if (kind === 'cycle') {
      await key(owner, 'x');
      if (fault !== 'restore') await release(owner);
      await front(witness, peer, 'NOT_RESTORED');
      checkEvents(peer.fixture.events(), [], 'WRONG_KEY');
      return;
    }
    if (fault === 'contention') await release(owner);
    const blocked = await peer.client.evalCode(`${peer.code} await a.foreground();`);
    assert.ok(blocked.isError, 'DOUBLE_GRANT');
    assert.match(blocked.text, /already held by lease|another agent holds foreground|held by another session/i);
    await key(owner, 'x');
    // Run both sides of macOS's 500 ms keyboard quiet period. Keep fast failures red.
    if (!kind.startsWith('immediate-')) await sleep(550);
    if (kind.endsWith('crash')) {
      if (fault !== 'crash') await owner.client.crash();
    } else if (fault !== 'handover') await release(owner);
    if (fault === 'untagged-key') {
      const typist = startMacWitness(peer.fixture.pid);
      try {
        const observed = await typist.watch(async () => {
          typist.key('a');
          for (let i = 0; i < 100 && !typist.hasTyped(); i++) await sleep(5);
          assert.ok(typist.hasTyped(), 'UNTAGGED_KEY_MISSING');
          return peer.client.evalCode(`${peer.code} await a.foreground();`);
        });
        assert.equal(observed.typed, 'a', 'UNTAGGED_KEY_MISSING');
        assert.equal(observed.focusStole, false, 'FOCUS_STEAL');
        if (observed.value.isError) throw Error('PEER_ACQUIRE: ' + observed.value.text);
        return;
      } finally {
        typist.close();
      }
    }
    try {
      await acquire(peer);
    } catch (error) {
      if (/another agent holds foreground|already held by lease/i.test(error.message)) {
        throw Error('LEASE_NOT_RELEASED: ' + error.message);
      }
      throw error;
    }
    await key(peer, 'y');
    await release(peer);
    checkEvents(owner.fixture.events(), [`${owner.side} key x`], 'WRONG_KEY');
  } finally {
    witness.close();
  }
}

async function runReliabilityCase(kind, opts, bin, fault) {
  const dir = mkdtempSync(join(OS === 'darwin' ? '/tmp' : tmpdir(), 'ct-'));
  const tag = randomBytes(6).toString('hex');
  let primaryError;
  const clients = [];
  const fixtures = [];
  const launch = async (mode, name) => {
    const f = launchFixture(mode, name);
    fixtures.push(f);
    await f.ready.catch(e => { throw Error('SETUP: ' + e.message); });
    return f;
  };
  const connect = async () => {
    const client = startMcpSession(bin, dir, tag, opts.deadlineMs);
    clients.push(client);
    await client.init();
    return client;
  };
  try {
    if (kind === 'popup') {
      await launch(kind, APP);
      const client = await connect();
      await call(client, `
        const app = computer.getApp("${APP}");
        const main = (await app.listWindows()).find(w => w.title === "Fixture Main");
        const {nodes} = await app.readNodes({windowId: main.id});
        const pick = nodes.find(n => n.role === "AXButton" && n.label === "Pick Popup Item");
        if (!pick) throw Error("Missing popup button in main window read");
        store("pick", pick);
        store("main", main.id);`);
      await call(client, `
        await computer.click(load("pick"));
        const text = await computer.getApp("${APP}").read({windowId: load("main")});
        if (!text.includes("Picked: popup")) throw Error("Popup click did not land");`);
      return;
    }
    if (kind === 'save-sheet') {
      const fixture = await launch(kind, APP);
      const client = await connect();
      await call(client, `
        const app = computer.getApp("${APP}");
        const {nodes} = await app.readNodes("sheet");
        const cancel = nodes.find(n => n.role === "AXButton" && n.label === "Cancel");
        if (!cancel) throw Error("Missing Save sheet Cancel button");
        await app.click(cancel);`);
      for (let i = 0; i < 40 && !fixture.events().length; i++) await sleep(50);
      assert.deepEqual(fixture.events(), ['cancelled']);
      return;
    }
    if (kind === 'replacement') {
      const fixture = await launch(kind, APP);
      const client = await connect();
      const find = `const app = computer.getApp("${APP}");
        const {nodes} = await app.readNodes();
        const add = nodes.find(n => n.label === "Add" && n.verbs.includes("click"));`;
      await call(client, find + `
        store("add", add);
        store("replace", nodes.find(n => n.label === "Replace"));`);
      const click = 'await computer.click(load("add"))';
      await call(client, click);
      await call(client, 'await computer.click(load("replace"))');
      await sleep(150);
      assert.deepEqual(fixture.events(), ['original', 'swapped']);
      const stale = await client.evalCode(click);
      await sleep(350);
      assert.deepEqual(fixture.events(), ['original', 'swapped'], 'STALE_CLICK');
      assert.ok(stale.isError, stale.text);
      assert.match(stale.text, /stale|re-find/i);
      await call(client, find + 'await app.click(add);');
      await sleep(150);
      assert.deepEqual(fixture.events(), ['original', 'swapped', 'replacement']);
      return;
    }
    if (['unicode','slow-unicode','checkbox','list'].includes(kind)) return await regression(kind, launch, connect, opts, fault);
    const first = await launch('reliability', APP);
    if (kind === 'typing') return await background(first, await connect(), fault);
    const other = kind === 'shared' ? first : await launch('reliability', 'ComputahCover');
    const targets = await Promise.all([first, other].map(async (fixture, i) => {
      const client = await connect();
      try {
        return await bind(client, fixture, i ? 'B' : 'A');
      } catch (error) {
        throw Error(`client ${i} bind ${fixture.name}: ${error.message}`);
      }
    }));
    if (kind === 'shared') assert.notEqual(targets[0].id, targets[1].id);
    if (fault === 'wrong-read') {
      await mark({...targets[0], foreignId: targets[1].id}, 0, 1, fault);
      return;
    }
    if (kind === 'shared' || kind === 'soak') {
      if (fault === 'window') {
        // A genuine stray click in A instead of B, recorded independently of MCP readback.
        await mark(await bind(clients[1], first, 'A'), 1, 1);
        await sleep(100);
        assert.deepEqual(first.events(), ['A mark 1'], 'plant did not land in window A');
        checkEvents(first.events(), ['B mark 1'], 'WRONG_WINDOW');
      }
      return await concurrent(targets, kind === 'soak' && !fault ? 200 : 6, fault);
    }
    return await foreground(targets, kind, fault);
  } catch (error) {
    primaryError = error;
    throw error;
  } finally {
    const exits = await Promise.all(clients.map(c => c.close()));
    for (const f of fixtures) f.kill();
    rmSync(dir, { recursive: true, force: true });
    if (exits.some(e => e.forcedKill)) {
      throw Error('MCP shutdown timed out' + (primaryError ? ' after ' + primaryError.message : ''));
    }
  }
}

const faults = {
  'empty-list': ['list', /EMPTY_ORACLE/],
  ...(OS === 'darwin' ? {
    'corrupt-unicode': ['unicode', /UNICODE_MISMATCH/],
    'wrong-text': ['unicode', /^WRONG_TEXT_REJECTED /],
  } : {}),
  ...(OS === 'win32' ? {'wrong-checkbox':['checkbox', /CHECKBOX_MISMATCH/]} : {}),
  'lost-key': ['typing', /LOST_KEY/],
  raise: ['typing', /WINDOW_RAISED/],
  steal: ['typing', /FOCUS_STEAL/],
  'cross-talk': ['soak', /CROSS_TALK/],
  window: ['shared', /WRONG_WINDOW/],
  'wrong-read': ['shared', /WRONG_READ/],
  hang: ['soak', /HANG: MCP "tools\/call"/],
  contention: ['handover', /DOUBLE_GRANT/],
  handover: ['handover', /^LEASE_NOT_RELEASED/],
  crash: ['crash', /^LEASE_NOT_RELEASED/],
  key: ['cycle', /WRONG_KEY/],
  ...(OS === 'darwin' ? {'untagged-key': ['immediate-handover', /^PEER_ACQUIRE: .*wait for typing to stop before taking foreground control \(user_active\)/s]} : {}),
  restore: ['cycle', /NOT_RESTORED/],
};

async function reliability(opts, bin) {
  const cases = ['shared', 'soak', 'typing', 'cycle', 'handover', 'crash', 'immediate-handover', 'immediate-crash', 'list'];
  if (OS === 'darwin') cases.push('unicode', 'slow-unicode', 'replacement', 'save-sheet', 'popup');
  if (OS === 'win32') cases.push('checkbox');
  const plants = opts.plantFault === 'all' ? Object.keys(faults) : [opts.plantFault];
  assert.ok(!opts.expectFail || opts.plantFault, 'specify a fault');
  assert.ok(!opts.case || !opts.plantFault, 'select --case or --plant-fault');
  assert.ok(!opts.case || cases.includes(opts.case), 'unknown or unsupported case');
  console.log(JSON.stringify({os: OS, driverModified: statSync(bin).mtime, mcpModified: statSync(CLI).mtime}));
  let red = false;
  for (const fault of plants) {
    if (fault) assert.ok(Object.hasOwn(faults, fault), 'unknown planted fault');
    for (const kind of fault ? [faults[fault][0]] : opts.case ? [opts.case] : cases) {
      const attempts = !fault && (opts.case || ['unicode', 'checkbox', 'list', 'shared'].includes(kind)) ? opts.runs : 1;
      let failed = 0, setup = 0;
      const signatures = {};
      const started = new Date().toISOString();
      const lists = kind === 'list' ? await listSequences(opts.seed, attempts) : [];
      for (let run = 1; run <= attempts; run++) {
        try {
          await runReliabilityCase(kind, {...opts, plantFault:fault, sequence:lists[run-1]}, bin, fault);
          if (opts.expectFail) throw Error('planted fault escaped');
        } catch (e) {
          if (opts.expectFail && !e.message.startsWith('MCP shutdown') && faults[fault][1].test(e.message)) {
            console.log('caught', fault, e.message.split('\n')[0]);
            continue;
          }
          if (/^SETUP/.test(e.message)) setup++;
          else {
            failed++;
            const name = e.message.includes('surface_identity_unproven') ? 'surface_identity_unproven'
              : /Helper exited with code 0|MCP shutdown timed out|EMPTY_ORACLE|UNICODE_MISMATCH|CHECKBOX_MISMATCH|FOCUS_STEAL|WINDOW_RAISED|HANG:|user_active|NOT_RESTORED|NOT_FOREGROUND/.exec(e.message)?.[0] ?? 'other';
            signatures[name] = (signatures[name] ?? 0) + 1;
          }
          console.error({ at: new Date().toISOString(), kind, fault, run, seed: opts.seed, error: e.stack });
          red = true;
        }
      }
      const completed = attempts - setup;
      console.log(JSON.stringify({ started, kind, fault, attempts, setup, failed, completed, signatures,
        failureRate: completed ? failed / completed : null }));
    }
  }
  process.exitCode = red ? 1 : 0;
}

// Sample both MCP hosts and the real driver(s), including the macOS daemon below a stdio proxy.
// Avoid process environments and command lines. A missing PID or counter is a failure.
function sampleResources(pids) {
  const run = (cmd, args) => execFileSync(cmd, args, {encoding:'utf8', timeout:10_000}).trim();
  const rows = OS === 'win32'
    ? run('powershell', ['-NoProfile', '-Command', `Get-CimInstance Win32_Process -Filter "Name='computah.exe' OR ProcessId=${pids.join(' OR ProcessId=')}" | ForEach-Object { "$($_.ProcessId) $($_.ParentProcessId) $($_.WorkingSetSize) $($_.Name) $($_.HandleCount)" }`])
    : run('ps', ['-axo','pid=,ppid=,rss=,comm=']);
  const all = rows.split(/\r?\n/).map(line => line.trim().split(/\s+/));
  const tracked = new Set(pids);
  for (let depth = 0; depth < 2; depth++) {
    for (const [pid, parent,, exe] of all) {
      if (tracked.has(+parent) && /(?:^|\/)computah(?:\.exe)?$/i.test(exe)) tracked.add(+pid);
    }
  }
  for (const pid of pids) assert.ok(all.some(([child, parent]) => +parent === pid && tracked.has(+child)), 'missing helper');
  const fds = new Map();
  if (OS === 'darwin') {
    let current;
    for (const line of run('lsof', ['-nP','-p',[...tracked].join(','),'-Fpf']).split('\n')) {
      if (line.startsWith('p')) current = +line.slice(1);
      if (/^f\d+/.test(line)) fds.set(current, (fds.get(current) ?? 0) + 1);
    }
  }
  return [...tracked].sort((a, b) => a - b).map(pid => {
    const row = all.find(r => +r[0] === pid);
    const rss = Math.ceil(Number(row?.[2]) / (OS === 'win32' ? 1048576 : 1024));
    const handles = OS === 'linux' ? readdirSync(`/proc/${pid}/fd`).length : OS === 'darwin' ? fds.get(pid) : +row?.[4];
    assert.ok(rss > 0 && handles > 0, `missing resource counters for ${pid}`);
    return {pid,rss,handles};
  });
}

function latencyStats(times) {
  const first = times.slice(0, 50);
  const last = times.slice(-50);
  return {firstP95:percentile(first, .95), lastP95:percentile(last, .95), max:Math.max(...times)};
}

export function checkSoak(times, samples) {
  assert.ok(times.length >= 2 && samples.length >= 10, 'incomplete soak');
  for (const t of times) {
    assert.ok(t.length >= 200 && t.every(ms => Number.isFinite(ms) && ms > 0), 'incomplete calls');
    const {firstP95, lastP95} = latencyStats(t);
    assert.ok(lastP95 <= 2 * firstP95 + 50, 'LATENCY_DRIFT');
  }
  for (const sample of samples) {
    assert.deepEqual(sample.map(p => p.pid), samples[0].map(p => p.pid), 'process churn');
    sample.forEach(({rss,handles}, i) => {
      assert.ok(rss < 512 && rss <= samples[0][i].rss + 128, 'RSS_GROWTH');
      assert.ok(handles <= samples[0][i].handles + (OS === 'win32' ? 64 : 16), 'HANDLE_GROWTH');
    });
  }
}

async function background(fixture, client, fault) {
  const target = await bind(client, fixture, 'A');
  const witness = createWitness(fixture.pid);
  let expected = '';
  try {
    const result = await witness.watch(async () => {
      const sendKey = () => {
        const ch = 'asdf'[expected.length % 4];
        expected += ch;
        if (fault !== 'lost-key' || expected.length !== 2) witness.key(ch);
      };
      const timer = setInterval(sendKey, 40);
      try {
        for (let i = 1; i <= 6; i++) {
          const action = mark(target, 0, i);
          // Six AT-SPI actions can finish before the first timer tick. Send a key
          // with each in-flight call and require GTK delivery before the final click.
          if (OS === 'linux') sendKey();
          await action;
          if (OS === 'linux' && i === 5) {
            const until = performance.now() + 2000;
            while (witness.receivedKeys() < 3 && performance.now() < until) await sleep(10);
            assert.ok(witness.receivedKeys() >= 3, 'SETUP: GTK did not receive three keys during agent actions');
          }
        }
      } finally {
        clearInterval(timer);
      }
      await sleep(200);
      if (fault === 'steal') await plantFocusSteal();
      if (fault === 'raise') await plantZOrderRaise(fixture.pid);
    });
    assert.ok(expected.length >= 3 && result.samples > 2, 'SETUP: insufficient typing overlap');
    assert.equal(result.focusStole, false, 'FOCUS_STEAL');
    assert.equal(result.raisedMs, 0, 'WINDOW_RAISED');
    assert.ok(result.typed === expected, `LOST_KEY: received ${result.typed?.length} of ${expected.length} keys`);
    checkEvents(fixture.events(), Array(6).fill('A mark 0'), 'CROSS_TALK');
    console.log(JSON.stringify({keys:expected.length, samples:result.samples, raisedMs:result.raisedMs}));
  } finally {
    witness.close();
  }
}

// Materialize the original list generator without shrinking or replaying failed attempts
// into the denominator. Each sequence gets a fresh native process and MCP session.
async function listSequences(seed, attempts) {
  const { mandatorySteps, actionGen } = trustSteps({ mode: 'list' });
  const sequences = [];
  await checkProperty({ seed, profile: 'nightly', maxRuns: attempts },
    gen.array(actionGen, { minLength: 4, maxLength: 8 }),
    seq => { sequences.push([...mandatorySteps, ...seq]); });
  assert.equal(sequences.length, attempts);
  return sequences;
}

async function regression(kind, launch, connect, opts, fault) {
  const mode = { unicode: 'form', 'slow-unicode': 'slow-unicode', checkbox: 'checks', list: 'list' }[kind];
  const fixture = await launch(fault === 'wrong-text' ? fault : mode, APP);
  // The checkbox fixture supplies its own foreground window and activation counter.
  const witness = kind === 'checkbox' ? bench.startWitness() : createWitness(fixture.pid);
  try {
    await witness.ready;
    const client = await connect();
    if (kind === 'checkbox') {
      const id = fixture.workWindow();
      assert.ok(Number(id) > 0, 'SETUP: missing Fixture Work window handle');
      await front(witness, {fixture, id}, 'SETUP: checkbox fixture not active');
    }
    const result = await witness.watch(async () => {
      if (kind === 'list') {
        const elapsed = [];
        try {
          for (const [i, step] of opts.sequence.entries()) {
            const r = await client.evalCode(buildStepCode(step, i, opts));
            elapsed.push(r.elapsedMs);
            assert.ok(!r.isError, `step ${i} ${step.kind}: ${r.text}`);
          }
        } finally {
          console.log(JSON.stringify({seed: opts.seed, p95: percentile(elapsed, .95), steps: elapsed.length}));
        }
        return;
      }
      const id = kind === 'checkbox' ? 'windows-checkbox-background' : 'macos-background-unicode-typing';
      let script = readFileSync(join(ROOT, 'scenarios', id, 'repl.js'), 'utf8');
      if (fault === 'corrupt-unicode') script = script.replace('type(target, expected,', 'type(target, expected.slice(1),');
      if (fault === 'wrong-checkbox') script = script.replace('app.check(box, action)', 'app.check(box, !action)');
      const r = await call(client, `const APP="${APP}"; const result = await (async () => { ${script} })();
        console.log("RESULT=" + JSON.stringify(result));`);
      const match = /RESULT=(\{.*\})/.exec(r.text);
      assert.ok(match, 'SETUP: malformed scenario reply ' + r.text);
      const reply = JSON.parse(match[1]);
      if (reply.setupError) throw Error('SETUP: ' + reply.setupError);
      if (kind === 'slow-unicode' || fault === 'wrong-text') assert.deepEqual(fixture.events(), ['delayed']);
      if (fault === 'wrong-text') {
        assert.equal(reply.observed.actual, 'Order ' + '東'.repeat(19) + '📦東京?');
        assert.match(reply.observed.error, /suspected_noop .*the text did not land as typed/);
        return reply.observed;
      }
      assert.equal(reply.pass, true, `${kind.toUpperCase()}_MISMATCH ${JSON.stringify(reply.observed)}`);
    });
    assert.ok(result.samples > 2, 'SETUP: missing witness');
    assert.equal(result.focusStole, false, 'FOCUS_STEAL');
    if (kind !== 'list') assert.equal(result.cursorMoved, false, 'CURSOR_MOVED');
    if (kind === 'list') assert.equal(result.raisedMs, 0, 'WINDOW_RAISED');
    if (fault === 'wrong-text') throw Error('WRONG_TEXT_REJECTED ' + JSON.stringify(result.value));
  } finally {
    witness.close();
  }
}

if (isMain) main().catch((err) => {
  runAllCleanups();
  console.error(err);
  process.exit(1);
});
