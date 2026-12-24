#!/usr/bin/env node
// Bug scenarios: one committed, runnable repro per bug. See scenarios/README.md.
//   repro new <id> --fixture <mode> --class <text> --expected <text> [--script <file>|-]
//             [--strict-witness] [--restores-front] [--user <state>] [--os <platform>] [--status pass|known-failing]
//                                    without --os/--status it runs here once and records the result
//   repro run [ids...] [--record]      run this OS's scenarios; exit 1 on any broken contract
//   repro run [ids...] --plant-steal   a foreign window takes focus mid-run; every strict-witness
//                                      scenario must fail on it, proving the witness sees steals
//   repro guard [--base <ref>]         PR/push check: no vanished, relabelled, or edited-to-pass scenarios,
//                                      and no entry removed from a safety table
//   repro list                         every scenario with its status and last recorded result
import { spawn, execFile, execFileSync } from 'node:child_process';
import { chmodSync, copyFileSync, existsSync, mkdirSync, readFileSync, readdirSync, realpathSync, rmSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { basename, join, dirname } from 'node:path';
import { fileURLToPath } from 'node:url';
import { homedir, release, tmpdir } from 'node:os';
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
// Modes `electron` and `electron-<mode>` run tests/fixtures/electron unpacked under the stock Electron binary (`npm ci`
// there first). Linux CI forbids Chromium's user-namespace sandbox, so it runs without one there.
const electronFixture = (mode) => {
  const dir = join(FIX, 'electron');
  const sub = mode.slice('electron-'.length);
  return [createRequire(join(dir, 'package.json'))('electron'), [...(OS === 'linux' ? ['--no-sandbox'] : []), dir, ...(sub ? [sub] : [])]];
};
const fixtureCommand = (mode) => (mode.startsWith('electron') ? electronFixture(mode) : nativeFixture(mode));

const git = (...args) => execFileSync('git', args, { cwd: ROOT, encoding: 'utf8' }).trim();
const load = (id) => JSON.parse(readFileSync(join(DIR, id, 'scenario.json'), 'utf8'));
const save = (s) => writeFileSync(join(DIR, s.id, 'scenario.json'), `${JSON.stringify(s, null, 2)}\n`);
const ids = () =>
  readdirSync(DIR, { withFileTypes: true })
    .filter((d) => d.isDirectory() && existsSync(join(DIR, d.name, 'scenario.json')))
    .map((d) => d.name)
    .sort();

// Windows: a copy of `file` that runs at medium integrity, like an app the user started unelevated. A process runs at
// the lower of its parent's integrity and its file's label.
function mediumCopy(file) {
  const dir = join(tmpdir(), 'computah-repro-medium');
  mkdirSync(dir, { recursive: true });
  const out = join(dir, basename(file));
  copyFileSync(file, out);
  execFileSync('icacls', [out, '/setintegritylevel', 'medium'], { stdio: 'ignore' });
  return out;
}

function launchFixture(mode, medium = false) {
  let [cmd, args] = fixtureCommand(mode);
  if (medium) cmd = mediumCopy(cmd);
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
  return { ready, kill, log: () => log, pid: proc.pid };
}

// Focus/cursor witness from bench/lib.mjs (50 Hz on macOS, Windows and X11; a no-op elsewhere, which runOne rejects). On macOS its
// NSWorkspace frontmost sample is stale in a process without a run loop, so the frontmost pid comes
// from `lsappinfo` instead, polled every 50 ms.
function witness() {
  const w = (bench.startWitness ?? bench.startMacWitness)();
  if (OS !== 'darwin') return w;
  return macWitness(w);
}

export function macWitness(w, run = execFile) {
  const sample = () =>
    new Promise((resolve) =>
      run('sh', ['-c', 'app=$(lsappinfo front) && test -n "$app" && exec lsappinfo info -only pid -only bundleid "$app"'], { timeout: 1000 }, (err, out = '') =>
        // Two formats: `"pid"=381 "CFBundleIdentifier"="…"` and `pid = 381 … bundleID="…"`.
        resolve({
          pid: err ? -1 : Number(/"?pid"?\s*=\s*(\d+)/.exec(out)?.[1]) || -1,
          bundleId: /(?:"CFBundleIdentifier"|bundleID)="([^"]*)"/.exec(out)?.[1] ?? '',
        }),
      ),
    );
  const front = async () => {
    const first = await sample();
    return first.pid > 0 ? first : sample();
  };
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
      let awayMs = 0; // longest stretch another app was in front
      const poll = (async () => {
        let left = 0;
        while (on) {
          const pid = await frontPid();
          seen.add(pid);
          left = pid === base ? 0 : left || Date.now();
          if (left) awayMs = Math.max(awayMs, Date.now() - left);
          await new Promise((r) => setTimeout(r, 50));
        }
      })();
      let watched;
      try {
        watched = await w.watch(fn);
      } finally {
        on = false;
        await poll;
      }
      return { ...watched, focusStole: seen.size > 1, awayMs, frontPids: [...seen] };
    },
    close: () => w.close(),
  };
}

// A foreign window that takes the foreground (Windows), prints STOLE once it holds it (else NOSTEAL), then stays up
// for `holdSeconds`.
const STEALER = bench.frontWindow('repro planted steal', 1.5);

// Linux X11: a GTK window that presents itself until it is _NET_ACTIVE_WINDOW, same STOLE/NOSTEAL contract.
const LINUX_STEALER = [
  'import gi',
  'gi.require_version("Gtk", "3.0"); gi.require_version("GdkX11", "3.0")',
  'from gi.repository import Gtk, Gdk, GdkX11, GLib',
  'w = Gtk.Window(title="repro planted steal"); w.set_default_size(400, 200); w.show_all()',
  'tries = [0]',
  'def check():',
  '    a = Gdk.Screen.get_default().get_active_window()',
  '    if a is not None and a.get_xid() == w.get_window().get_xid():',
  '        print("STOLE", flush=True); GLib.timeout_add(1500, Gtk.main_quit); return False',
  '    tries[0] += 1',
  '    if tries[0] > 40: print("NOSTEAL", flush=True); Gtk.main_quit(); return False',
  '    w.present_with_time(GdkX11.x11_get_server_time(w.get_window())); return True',
  'GLib.timeout_add(50, check)',
  'Gtk.main()',
].join('\n');

// macOS: `open` launches ComputahSteal the way a user's click would, so LaunchServices activates it; the app prints
// STOLE once it is the active app and quits 1.5 s later.
const macStealer = () => {
  const out = join(tmpdir(), `repro-steal-${process.pid}.txt`);
  const app = join(FIX, 'macos', 'build', 'ComputahSteal.app');
  return ['sh', ['-c', 'rm -f "$1"; open -n -W --stdout "$1" "$2" --args steal && cat "$1"', 'sh', out, app]];
};

const stealers = { win32: () => ['python', ['-c', STEALER]], linux: () => ['python3', ['-c', LINUX_STEALER]], darwin: macStealer };

function plantSteal() {
  const [cmd, args] = stealers[OS]();
  return new Promise((resolve) => execFile(cmd, args, (e, out = '') => resolve(e ? `stealer failed: ${e.message}` : out.trim())));
}

function evalRepl(code, env = process.env) {
  return new Promise((resolve) => {
    const proc = spawn(process.execPath, [CLI, 'eval', '--json'], { stdio: ['pipe', 'pipe', 'pipe'], env });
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

// Linux X11: every change of the window manager's stacking order while the script runs (`xprop -spy` reads the
// property after each change, so a stacking that lasts under a millisecond or so can be missed). Returns each time
// windows of process `pid` were stacked above `window`, the user's: the windows and for how long, in ms (`open` when
// still above at the end).
function linuxStackWatch(window, pid) {
  const owners = new Map();
  const owner = (id) => {
    if (!owners.has(id)) {
      let p = -1;
      try {
        p = Number(/= (\d+)/.exec(execFileSync('xprop', ['-id', String(id), '_NET_WM_PID'], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] }))?.[1] ?? -1);
      } catch {}
      owners.set(id, p);
    }
    return owners.get(id);
  };
  const raises = [];
  let since = null;
  let above = new Set();
  const spy = spawn('xprop', ['-root', '-spy', '_NET_CLIENT_LIST_STACKING'], { stdio: ['ignore', 'pipe', 'ignore'] });
  let buf = '';
  spy.stdout.on('data', (chunk) => {
    buf += chunk;
    for (let i; (i = buf.indexOf('\n')) >= 0; buf = buf.slice(i + 1)) {
      const now = performance.now();
      const ids = (buf.slice(0, i).match(/0x[0-9a-f]+/g) ?? []).map(Number);
      const at = ids.indexOf(window);
      if (at < 0) continue;
      const over = ids.slice(at + 1).filter((id) => owner(id) === pid);
      if (over.length && since === null) since = now;
      over.forEach((id) => above.add(id));
      if (!over.length && since !== null) {
        raises.push({ windows: [...above], ms: Math.round((now - since) * 10) / 10 });
        [since, above] = [null, new Set()];
      }
    }
  });
  return () => {
    spy.kill();
    if (since !== null) raises.push({ windows: [...above], ms: Math.round((performance.now() - since) * 10) / 10, open: true });
    return raises;
  };
}
// Linux X11: every value _NET_ACTIVE_WINDOW takes while the script runs, event-driven (`xprop -spy`), so a focus flash
// shorter than a witness sample is seen too. Returns each window other than `window`, the user's, that was active.
function linuxActiveWatch(window) {
  const others = [];
  const spy = spawn('xprop', ['-root', '-spy', '_NET_ACTIVE_WINDOW'], { stdio: ['ignore', 'pipe', 'ignore'] });
  let buf = '';
  spy.stdout.on('data', (chunk) => {
    buf += chunk;
    for (let i; (i = buf.indexOf('\n')) >= 0; buf = buf.slice(i + 1)) {
      const id = Number(/0x[0-9a-f]+/.exec(buf.slice(0, i))?.[0] ?? 0);
      if (id && id !== window) others.push(id);
    }
  });
  return () => (spy.kill(), others);
}
// A raise the window manager makes and computah undoes at once is not seen (decided 12 Dec: up to 8 ms measured under
// xfwm4); one that lasts longer than this, or is still there at the end, fails a stackWitness run.
const RAISE_TOLERANCE_MS = 20;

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
      sleepSync(100);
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

// Linux X11: another client holds the keyboard focus and takes it straight back (within ~2 ms) whenever it loses it.
// Resolves with a cleanup once it holds the focus.
const FOCUS_THIEF = `
import ctypes, ctypes.util, os, time
from ctypes import c_void_p, c_ulong, c_int, c_uint, c_long, byref, POINTER
x = ctypes.CDLL(ctypes.util.find_library("X11") or "libX11.so.6")
x.XOpenDisplay.restype = c_void_p; x.XOpenDisplay.argtypes = [ctypes.c_char_p]
x.XDefaultRootWindow.restype = c_ulong; x.XDefaultRootWindow.argtypes = [c_void_p]
x.XCreateSimpleWindow.restype = c_ulong
x.XCreateSimpleWindow.argtypes = [c_void_p, c_ulong, c_int, c_int, c_uint, c_uint, c_uint, c_ulong, c_ulong]
x.XInternAtom.restype = c_ulong; x.XInternAtom.argtypes = [c_void_p, ctypes.c_char_p, c_int]
x.XChangeProperty.argtypes = [c_void_p, c_ulong, c_ulong, c_ulong, c_int, c_int, c_void_p, c_int]
x.XStoreName.argtypes = [c_void_p, c_ulong, ctypes.c_char_p]
x.XMapRaised.argtypes = x.XRaiseWindow.argtypes = [c_void_p, c_ulong]
x.XSetInputFocus.argtypes = [c_void_p, c_ulong, c_int, c_ulong]
x.XGetInputFocus.argtypes = [c_void_p, POINTER(c_ulong), POINTER(c_int)]
x.XFlush.argtypes = [c_void_p]
ERR = ctypes.CFUNCTYPE(c_int, c_void_p, c_void_p)(lambda d, e: 0)
x.XSetErrorHandler(ERR)
dpy = x.XOpenDisplay(None)
w = x.XCreateSimpleWindow(dpy, x.XDefaultRootWindow(dpy), 200, 200, 400, 300, 0, 0, 0xffffff)
pid = c_ulong(os.getpid())
x.XChangeProperty(dpy, w, x.XInternAtom(dpy, b"_NET_WM_PID", 0), 6, 32, 0, byref(pid), 1)
x.XStoreName(dpy, w, b"repro focus thief")
x.XMapRaised(dpy, w)
said = False
while True:
    f, r = c_ulong(), c_int()
    x.XGetInputFocus(dpy, byref(f), byref(r))
    if f.value != w:
        x.XRaiseWindow(dpy, w)
        x.XSetInputFocus(dpy, w, 2, 0)
    elif not said:
        print("STOLE", flush=True)
        said = True
    x.XFlush(dpy)
    time.sleep(0.002)
`;
const linuxFocusThief = () =>
  new Promise((resolve, reject) => {
    const p = spawn('python3', ['-c', FOCUS_THIEF], { stdio: ['ignore', 'pipe', 'ignore'] });
    const timer = setTimeout(() => (p.kill('SIGKILL'), reject(new Error('the focus thief never took the focus'))), 10_000);
    p.stdout.once('data', () => (clearTimeout(timer), resolve(() => p.kill('SIGKILL'))));
    p.on('error', (e) => (clearTimeout(timer), reject(e)));
  });

// Linux X11: another app's GTK window, where the user works. It presents itself until it is _NET_ACTIVE_WINDOW,
// prints FRONT, then stays without taking the focus back. Resolves with a cleanup.
const USER_FRONT = [
  'import gi',
  'gi.require_version("Gtk", "3.0"); gi.require_version("GdkX11", "3.0")',
  'from gi.repository import Gtk, Gdk, GdkX11, GLib',
  'w = Gtk.Window(title="repro user window"); w.set_default_size(400, 200); w.add(Gtk.Entry()); w.show_all()',
  'def check():',
  '    a = Gdk.Screen.get_default().get_active_window()',
  '    if a is not None and a.get_xid() == w.get_window().get_xid():',
  '        print("FRONT", flush=True); return False',
  '    w.present_with_time(GdkX11.x11_get_server_time(w.get_window())); return True',
  'GLib.timeout_add(50, check)',
  'Gtk.main()',
].join('\n');
const linuxUserFront = () =>
  new Promise((resolve, reject) => {
    const p = spawn('python3', ['-c', USER_FRONT], { stdio: ['ignore', 'pipe', 'ignore'] });
    const timer = setTimeout(() => (p.kill('SIGKILL'), reject(new Error('the user window never came to the front'))), 10_000);
    p.stdout.once('data', () => (clearTimeout(timer), resolve(() => p.kill('SIGKILL'))));
    p.on('error', (e) => (clearTimeout(timer), reject(e)));
  });

const sleepSync = (ms) => Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms);
const macFrontBundle = () => execFileSync('sh', ['-c', 'lsappinfo info -only bundleid "$(lsappinfo front)"'], { encoding: 'utf8' });
const waitMacFront = (bundleId) => {
  for (let i = 0; !macFrontBundle().includes(`"${bundleId}"`); i++) {
    if (i > 50) throw new Error(`${bundleId} never came to the front`);
    sleepSync(100);
  }
};
const quietly = (cmd, args) => {
  try {
    execFileSync(cmd, args, { stdio: 'ignore' });
  } catch {}
};
// macOS: the user works in TextEdit, a normal app with a document window, frontmost. `open` hands TextEdit a document
// through LaunchServices, with no Apple Events of ours: a machine that never granted Automation for TextEdit (a fresh
// GitHub runner) holds `tell application "TextEdit"` for a consent nobody gives, until it times out (-1712). With a
// document TextEdit skips its launch open panel; -F skips restoring old windows. A failed setup quits it, so it never
// stays frontmost over later scenarios.
const textEditFront = () => {
  const doc = join(tmpdir(), 'repro-user-document.txt');
  writeFileSync(doc, 'The user works here.\n');
  const leave = () => quietly('pkill', ['-x', 'TextEdit']);
  leave();
  try {
    execFileSync('open', ['-F', '-a', 'TextEdit', doc]);
    waitMacFront('com.apple.TextEdit');
  } catch (e) {
    leave();
    throw e;
  }
  return leave;
};
// macOS: another app's on-screen window stacked above one of the fixture's windows and overlapping it, if any. Menu bar
// and status layers, the Dock's click-through backdrop and the Computah* helper apps a fixture starts on purpose don't
// count. JXA reads the window list locally, so it needs no Automation consent.
const JXA_WINDOWS = `ObjC.import('CoreGraphics'); JSON.stringify(ObjC.deepUnwrap(ObjC.castRefToObject(
  $.CGWindowListCopyWindowInfo($.kCGWindowListOptionOnScreenOnly | $.kCGWindowListExcludeDesktopElements, 0))))`;
const macForeignCover = (pid) => {
  const seen = [];
  const hit = (a, b) => a.X < b.X + b.Width && b.X < a.X + a.Width && a.Y < b.Y + b.Height && b.Y < a.Y + a.Height;
  for (const w of JSON.parse(execFileSync('osascript', ['-l', 'JavaScript', '-e', JXA_WINDOWS], { encoding: 'utf8' }))) {
    const b = w.kCGWindowBounds;
    if (w.kCGWindowOwnerPID === pid) {
      const cover = seen.find((s) => hit(s.kCGWindowBounds, b));
      if (cover) return `${cover.kCGWindowOwnerName} window "${cover.kCGWindowName ?? ''}" (layer ${cover.kCGWindowLayer}, ${JSON.stringify(cover.kCGWindowBounds)}) covers the fixture's`;
    } else if (w.kCGWindowLayer >= 0 && w.kCGWindowLayer < 24 && w.kCGWindowAlpha > 0 && w.kCGWindowOwnerName !== 'Dock' && !/^Computah/.test(w.kCGWindowOwnerName)) {
      seen.push(w);
    }
  }
  return null;
};
const LSREGISTER = '/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister';

// Puts the desktop into the user state a scenario needs: `before` the fixture launches, `after` it is up. Either
// may return a cleanup that runs after the scenario.
// Linux X11: xfwm4 (Xfce's window manager, which focuses every new window) in place of openbox.
const xfwm4Instead = () => {
  setA11y(true);
  quietly('pkill', ['-x', 'openbox']);
  const wm = spawn('xfwm4', ['--compositor=off'], { stdio: 'ignore', detached: true });
  sleepSync(1000);
  return () => {
    try { process.kill(-wm.pid, 'SIGKILL'); } catch {}
    spawn('openbox', [], { stdio: 'ignore', detached: true }).unref();
    sleepSync(500);
  };
};
// The user, for 'xfwm4-user-acts'. Pointer and keys go through XTest, as a person's would through the X server. They
// first move their window to the corner, clear of the app's, so they can click the app's windows kept below it.
const USER_ACTS = [
  'xdotool search --name "^repro user window$" windowmove 0 0',
  'd=$(xdotool search --sync --onlyvisible --name "^Fixture Later Dialog$" | head -1)',
  'sleep 0.3; xdotool mousemove --window "$d" 30 30 click 1',
  'while xdotool getwindowname "$d" >/dev/null 2>&1; do sleep 0.05; done',
  'o=$(xdotool search --onlyvisible --name "^Fixture Opener$" | head -1)',
  'sleep 0.3; xdotool mousemove --window "$o" 200 250 click 1; sleep 0.2; xdotool key --clearmodifiers ctrl+o',
].join('\n');

// The user, for 'xfwm4-user-types': they keep typing into their own window at about 8 keys a second, through XTest.
const USER_TYPES = 'the user keeps typing in their own window ';

const userStates = {
  // Put Finder behind the fixture at the drop point while keeping Finder active.
  'finder-behind': {
    after: (pid) => {
      const id = execFileSync('osascript', ['-e', 'tell application "Finder" to activate',
        '-e', 'tell application "Finder" to return id of (make new Finder window)'], { encoding: 'utf8' }).trim();
      const close = () => quietly('osascript', ['-e', `tell application "Finder" to close window id ${id}`]);
      try {
        const height = Number(execFileSync('osascript', ['-l', 'JavaScript', '-e', "ObjC.import('AppKit'); $.NSScreen.mainScreen.frame.size.height"]));
        execFileSync('osascript', ['-e', `tell application "Finder" to set bounds of window id ${id} to {90, 75, 820, ${height - 150}}`]);
        waitMacFront('com.apple.finder');
        sleepSync(300);
        process.kill(pid, 'SIGUSR1'); // orderFrontRegardless, without activating
        sleepSync(300);
        const stack = JSON.parse(execFileSync('osascript', ['-l', 'JavaScript', '-e', JXA_WINDOWS], { encoding: 'utf8' }))
          .filter(w => w.kCGWindowLayer === 0);
        const f = stack[0]?.kCGWindowBounds;
        const b = stack.find(w => w.kCGWindowOwnerName === 'Finder')?.kCGWindowBounds;
        if (stack[0]?.kCGWindowOwnerPID !== pid || !b || b.X > f.X || b.Y > f.Y ||
            b.X + b.Width < f.X + f.Width || b.Y + b.Height < f.Y + f.Height)
          throw new Error('expected the fixture above an overlapping Finder window');
        return close;
      } catch (e) {
        close();
        throw e;
      }
    },
  },
  // The user sits on the macOS desktop: Finder frontmost with no Finder windows.
  'finder-no-windows': {
    after: () =>
      execFileSync('osascript', ['-e', 'tell application "Finder" to close every window', '-e', 'tell application "Finder" to activate']),
  },
  // A Linux machine where computah never ran: desktop accessibility is off when the user's app starts.
  'a11y-off': { before: () => setA11y(false) },
  // A Linux X11 desktop with the German keyboard layout.
  'xkb-de': {
    before: () => {
      setA11y(true);
      execFileSync('setxkbmap', ['-layout', 'de']);
      return () => execFileSync('setxkbmap', ['-layout', 'us']);
    },
  },
  // A Linux X11 desktop that is not Xvfb and runs no screen locker.
  'x11-no-locker': { before: () => (setA11y(true), x11Desktop()) },
  // macOS: the user works in TextEdit, frontmost with a document window.
  'textedit-front': { after: textEditFront },
  // macOS: another app (ComputahSecure) is frontmost and holds Secure Event Input, as a terminal or password prompt does.
  'secure-input-front': {
    after: () => {
      execFileSync('open', ['-n', join(FIX, 'macos', 'build', 'ComputahSecure.app'), '--args', 'secure']);
      waitMacFront('dev.computah.ComputahSecure');
      return () => quietly('pkill', ['-x', 'ComputahSecure']);
    },
  },
  // macOS: the user's front app is an accessory with no Dock icon, such as a launcher or dictation panel.
  'accessory-front': {
    after: () => {
      execFileSync('open', ['-n', join(FIX, 'macos', 'build', 'ComputahSecure.app'), '--args', 'accessory']);
      waitMacFront('dev.computah.ComputahSecure');
      return () => quietly('pkill', ['-x', 'ComputahSecure']);
    },
  },
  // macOS: ComputahGrab, an app that activates itself at launch, is installed in ~/Applications but closed, and the
  // user works in TextEdit.
  'grab-installed': {
    after: () => {
      const dst = join(homedir(), 'Applications', 'ComputahGrab.app');
      quietly('pkill', ['-x', 'ComputahGrab']);
      rmSync(dst, { recursive: true, force: true });
      mkdirSync(dirname(dst), { recursive: true });
      execFileSync('cp', ['-R', join(FIX, 'macos', 'build', 'ComputahGrab.app'), dst]);
      execFileSync(LSREGISTER, ['-f', dst]);
      const leave = textEditFront();
      return () => {
        leave();
        quietly('pkill', ['-x', 'ComputahGrab']);
        quietly(LSREGISTER, ['-u', dst]);
        rmSync(dst, { recursive: true, force: true });
      };
    },
  },
  // Linux X11: another client holds the keyboard focus and takes it straight back whenever it loses it.
  'focus-thief': { after: linuxFocusThief },
  // Windows: the user works in another app, which holds the foreground for the whole run.
  'other-app-front': { after: () => bench.holdFront('repro user app', 300) },
  // Linux X11 under xfwm4 (Xfce's window manager, which focuses every new window) in place of openbox, with the user
  // working in another app's window.
  'xfwm4-other-app-front': { before: xfwm4Instead, after: linuxUserFront },
  // The same, and the user acts (xdotool) while a background click has the focus guard armed: they click the dialog
  // the app opened, and once it is closed, click the app's window and press Ctrl+O there.
  'xfwm4-user-acts': {
    before: xfwm4Instead,
    after: async () => {
      const leave = await linuxUserFront();
      const user = spawn('sh', ['-c', USER_ACTS], { stdio: 'ignore', detached: true });
      return () => {
        try { process.kill(-user.pid, 'SIGKILL'); } catch {}
        leave();
      };
    },
  },
  // The same, and the user keeps typing into their own window for the whole run.
  'xfwm4-user-types': {
    before: xfwm4Instead,
    after: async () => {
      const leave = await linuxUserFront();
      let stopped = false;
      const typing = new Promise((resolve) => {
        let index = 0;
        const next = (error) => {
          if (stopped || error) return resolve(error);
          const key = USER_TYPES[index++ % USER_TYPES.length];
          execFile('xdotool', ['key', '--delay', '120', key === ' ' ? 'space' : key], next);
        };
        next();
      });
      return async () => {
        stopped = true;
        const error = await typing;
        leave();
        if (error) throw error;
      };
    },
  },
  // Windows: an elevated app holds the foreground while the user's app and computah run unelevated, so the OS won't
  // hand the foreground to them. Needs an elevated runner (CI, the Boat guest), which starts that app. It takes the
  // foreground back from a system window that briefly takes it, so Windows can't pass it on to the fixture.
  'elevated-app-front': {
    medium: true,
    before: () => {
      if (!execFileSync('whoami', ['/groups'], { encoding: 'utf8' }).includes('S-1-16-12288')) throw new Error('the runner is not elevated');
    },
    after: () => bench.holdFront('repro elevated app', 300, { keep: true }),
  },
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
  let env = process.env;
  try {
    cleanup = (state.before ?? (OS === 'linux' ? () => setA11y(true) : undefined))?.();
    if (state.medium) env = { ...env, COMPUTAH_BIN: mediumCopy(process.env.COMPUTAH_BIN || bench.NATIVE_BIN) };
  } catch (e) {
    return { result: 'error', observed: `setup: ${s.user ?? 'desktop accessibility setting'}: ${e.message}`, witness: null, ms: 0 };
  }
  const fixture = launchFixture(s.fixture, state.medium);
  const w = witness();
  const t0 = Date.now();
  let leave;
  try {
    await fixture.ready;
    leave = await state.after?.(fixture.pid);
    await new Promise((r) => setTimeout(r, 500));
    // Without a user state the fixture's windows start uncovered; a window something else left on screen (a stuck
    // consent prompt, an app an earlier setup failed to quit) is a dirty desktop, not a driver result.
    const cover = OS === 'darwin' && !s.user && macForeignCover(fixture.pid);
    if (cover) return { result: 'error', observed: `setup: ${cover}`, witness: null, ms: Date.now() - t0 };
    const front = await w.snapshot();
    // With stackWitness, a Linux run also fails when the app keeps a window above the user's, another app's front
    // window, for longer than RAISE_TOLERANCE_MS.
    const stopStack = OS === 'linux' && s.stackWitness && front?.window && front.pid !== fixture.pid ? linuxStackWatch(front.window, fixture.pid) : null;
    // With activeWitness, a Linux run also fails when any other window became the active window, however briefly.
    const stopActive = OS === 'linux' && s.activeWitness && front?.window ? linuxActiveWatch(front.window) : null;
    let planted;
    const watched = await w.watch(async () => {
      const steal = plant && new Promise((r) => setTimeout(r, 1000)).then(plantSteal);
      const res = await evalRepl(`const APP = ${JSON.stringify(APP)};\n${script}`, env);
      planted = await steal;
      return res;
    });
    const { value: res, ...wit } = watched;
    if (stopStack) wit.raises = stopStack();
    if (stopActive) wit.activated = stopActive();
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
    } else if (s.stackWitness && result === 'pass' && wit.raises?.some((r) => r.open || r.ms > RAISE_TOLERANCE_MS)) {
      result = 'fail';
      observed = { witness: `background run kept the app's window above the user's window for over ${RAISE_TOLERANCE_MS} ms`, script: observed };
    } else if (s.activeWitness && result === 'pass' && wit.activated?.length) {
      result = 'fail';
      observed = { witness: `background run made other windows active: ${wit.activated.join(', ')}`, script: observed };
    }
    if ((s.restoresFront || s.endsInFront || s.strictWitness) && wit.frontPids && [front.pid, ...wit.frontPids, wit.frontAfter.pid].includes(-1))
      return { result: 'error', observed: 'frontmost-app probe failed (lsappinfo)', witness: wit };
    if (s.restoresFront && !wit.focusStole) return { result: 'error', observed: 'foreground() never took frontmost, so nothing was exercised', witness: wit };
    if (s.maxAwayMs !== undefined && result === 'pass' && !(wit.awayMs <= s.maxAwayMs)) {
      result = 'fail';
      observed = { witness: `the user's app was not in front for ${wit.awayMs} ms`, script: observed };
    }
    if ((s.restoresFront || s.endsInFront) && result === 'pass' && front && wit.frontAfter?.pid !== front.pid) {
      result = 'fail';
      observed = { witness: `frontmost app was pid ${front.pid}, ended as ${JSON.stringify(wit.frontAfter)}`, script: observed };
    }
    return { result, observed, witness: wit, ms: Date.now() - t0 };
  } catch (e) {
    return { result: 'error', observed: String(e?.message ?? e), witness: null, ms: Date.now() - t0 };
  } finally {
    w.close();
    fixture.kill();
    try {
      if (typeof leave === 'function') await leave();
    } finally {
      if (typeof cleanup === 'function') cleanup();
    }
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

// Safety tables are append-only, each in its own file. Keys are the first string of a tuple entry (its reason text
// may change) or the string itself; lock cases are whole `ScreenLockInputs` literals. Every listed table must exist.
const SAFETY_TABLES = [
  'BLOCKED_PREFIXES', 'BLOCKED_EXACT', 'BLOCKED_CHORDS_MACOS', 'BLOCKED_CHORDS_WINDOWS', 'BLOCKED_CHORDS_LINUX',
  'BLOCKED_MENU_EXACT', 'BLOCKED_MENU_PREFIXES', 'BLOCKED_BG_MENU_EXACT', 'BLOCKED_BG_MENU_PREFIXES',
  'SENSITIVE_FIELD_PATTERNS', 'LOCKER_PROCESSES', 'SCREENSAVER_SERVICES',
];
const LOCK_TEST = 'fn screen_lock_evaluation_fails_closed_on_unverified_logind_and_timeouts';
const LOCK_TABLE = 'lock truth table';
const STR = /"(?:[^"\\]|\\.)*"/g;

// { "<file>: <table>": Set } for every safety table in `files` ([path, source] pairs).
export function safetyEntries(files) {
  const tables = {};
  for (const [file, src] of files) {
    const code = src.replace(/^\s*\/\/.*$/gm, '').replace(/\s\/\/ .*$/gm, '');
    for (const name of SAFETY_TABLES) {
      if (!code.includes(`const ${name}:`)) continue;
      const m = new RegExp(`const ${name}: [^=]+= &\\[([\\s\\S]*?)\\];`).exec(code);
      const tuples = m?.[1].match(/\([^()]*\)/g);
      tables[`${file}: ${name}`] = new Set(!m ? [] : tuples ? tuples.map((t) => t.match(STR)?.[0]).filter(Boolean) : m[1].match(STR) ?? []);
    }
    const fn = code.indexOf(LOCK_TEST);
    if (fn >= 0) {
      const body = /let locked = \[([\s\S]*?)\n\s*\];/.exec(code.slice(fn))?.[1] ?? '';
      tables[`${file}: ${LOCK_TABLE}`] = new Set(body.split('\n').map((l) => l.trim().replace(/,$/, '')).filter((l) => l.startsWith('ScreenLockInputs {')));
    }
  }
  return tables;
}

export function safetyTableProblems(wasFiles, nowFiles) {
  const was = safetyEntries(wasFiles);
  const now = safetyEntries(nowFiles);
  const problems = [];
  for (const name of [...SAFETY_TABLES, LOCK_TABLE]) {
    const found = Object.entries(now).filter(([k]) => k.endsWith(`: ${name}`));
    if (!found.length) problems.push(`safety table ${name}: not found; the guard cannot check it`);
    for (const [k, v] of found) if (!v.size) problems.push(`safety table ${k}: no entries parsed; the guard cannot check it`);
  }
  for (const [table, entries] of Object.entries(was)) {
    if (!now[table]) problems.push(`safety table ${table}: gone; safety tables are append-only`);
    else for (const e of entries) if (!now[table].has(e)) problems.push(`safety table ${table}: ${e} removed; safety tables are append-only`);
  }
  return problems;
}

function safetyFiles(rev) {
  return git('grep', '-l', '-E', `const (${SAFETY_TABLES.join('|')}):|${LOCK_TEST}`, ...(rev ? [rev] : []), '--', 'crates')
    .split('\n')
    .filter(Boolean)
    .map((f) => (rev ? [f.slice(rev.length + 1), execFileSync('git', ['show', f], { cwd: ROOT, encoding: 'utf8' })] : [f, readFileSync(join(ROOT, f), 'utf8')]));
}

// PR and push guard. A scenario id is permanent: it cannot vanish, its oracle (repl.js, expected, fixture mode)
// cannot change, a pass cannot become known-failing, and known-failing -> pass needs the PR (or the pushed commit
// messages) to name the id without touching tests/fixtures/ in the same change. Safety tables only grow.
function cmdGuard(argv) {
  const i = argv.indexOf('--base');
  const base = i >= 0 ? argv[i + 1] : process.env.GITHUB_BASE_REF ? `origin/${process.env.GITHUB_BASE_REF}` : 'origin/main';
  const mb = git('merge-base', base, 'HEAD');
  let prText = process.env.PR_TEXT ?? '';
  if (!prText && process.env.GITHUB_EVENT_PATH) {
    const ev = JSON.parse(readFileSync(process.env.GITHUB_EVENT_PATH, 'utf8'));
    prText = `${ev.pull_request?.title ?? ''}\n${ev.pull_request?.body ?? ''}`;
  }
  // A direct push has no PR: its commit messages name the ids instead.
  if (!prText.trim()) prText = git('log', '--format=%B', `${mb}..HEAD`);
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
  const problems = safetyTableProblems(safetyFiles(mb), safetyFiles(null));
  for (const id of before) {
    const old = JSON.parse(show(`scenarios/${id}/scenario.json`));
    if (!existsSync(join(DIR, id, 'scenario.json'))) {
      problems.push(`${id}: vanished; scenario ids are permanent`);
      continue;
    }
    const now = load(id);
    if (readFileSync(join(DIR, id, 'repl.js'), 'utf8') !== show(`scenarios/${id}/repl.js`))
      problems.push(`${id}: repl.js changed; the oracle is frozen, add a new scenario instead`);
    for (const k of ['id', 'os', 'fixture', 'expected', 'class', 'strictWitness', 'stackWitness', 'activeWitness', 'restoresFront', 'endsInFront', 'maxAwayMs', 'user'])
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

// Real paths on both sides: run through a symlink, argv[1] names the link and import.meta.url its target.
if (process.argv[1] && realpathSync(fileURLToPath(import.meta.url)) === realpathSync(process.argv[1])) {
  const [cmd, ...rest] = process.argv.slice(2);
  const cmds = { new: cmdNew, run: cmdRun, guard: cmdGuard, list: cmdList };
  if (!cmds[cmd]) {
    console.error('usage: repro <new|run|guard|list> ...  (see the header of scenarios/repro.mjs)');
    process.exit(2);
  }
  process.exitCode = await cmds[cmd](rest);
}
