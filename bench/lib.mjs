import { execFileSync, spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import os from 'node:os';
import { performance } from 'node:perf_hooks';
import { fileURLToPath } from 'node:url';
import { dirname, join, resolve } from 'node:path';

export const HARNESS_ROOT = dirname(dirname(fileURLToPath(import.meta.url)));
// COMPUTAH_ROOT points the harness at another checkout's build, so paired runs measure
// two builds with one identical harness.
export const REPO_ROOT = resolve(process.env.COMPUTAH_ROOT ?? HARNESS_ROOT);
export const MCP_CLI = join(REPO_ROOT, 'mcp', 'dist', 'host', 'computer-use-mcp-cli.js');
export const NATIVE_BIN = join(REPO_ROOT, 'target', 'release', process.platform === 'win32' ? 'computah.exe' : 'computah');

export function gitInfo(root = REPO_ROOT) {
  // Paired runs measure `git archive` trees (no .git); the runner passes the commit in.
  if (process.env.COMPUTAH_SHA) return { sha: process.env.COMPUTAH_SHA, dirty: false };
  const git = (...a) =>
    execFileSync('git', ['-C', root, ...a], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'], timeout: 5000 }).trim();
  try {
    return { sha: git('rev-parse', 'HEAD'), dirty: git('status', '--porcelain').length > 0 };
  } catch {
    return { sha: null, dirty: null };
  }
}

export function machineInfo() {
  return {
    // Who measured: set by scripts/perf-remote.sh (e.g. revyl-m5-pro, boat-linux-large). "local" is never publishable.
    kind: process.env.PERF_MACHINE ?? 'local',
    chip: os.cpus()[0]?.model ?? 'unknown',
    cpus: os.cpus().length,
    memGB: Math.round(os.totalmem() / 2 ** 30),
    platform: process.platform,
    arch: process.arch,
    osRelease: os.release(),
    osVersion: os.version(),
    node: process.version,
  };
}

/** The 1-minute load average. Windows has none (os.loadavg() is all zeros there), so on Windows it is the
 *  number of busy cores over a 5 s sample. */
export async function load1() {
  if (process.platform !== 'win32') return Number(os.loadavg()[0].toFixed(2));
  const times = () => os.cpus().reduce(([idle, all], c) => [idle + c.times.idle, all + Object.values(c.times).reduce((a, b) => a + b, 0)], [0, 0]);
  const [i0, a0] = times();
  await new Promise((r) => setTimeout(r, 5000));
  const [i1, a1] = times();
  return Number(((1 - (i1 - i0) / Math.max(1, a1 - a0)) * os.cpus().length).toFixed(2));
}

/** Waits until load1() drops under `max` (default: a quarter of the cores). */
export async function waitForIdle({ max = Math.max(1.5, os.cpus().length / 4), timeoutMs = 600_000 } = {}) {
  const t0 = Date.now();
  let load = await load1();
  while (load > max && Date.now() - t0 < timeoutMs) {
    await new Promise((r) => setTimeout(r, 5000));
    load = await load1();
  }
  return { idle: load <= max, load1: load, max, waitedMs: Date.now() - t0 };
}

function canonical(v) {
  if (Array.isArray(v)) return `[${v.map(canonical).join(',')}]`;
  if (v && typeof v === 'object')
    return `{${Object.keys(v).filter((k) => v[k] !== undefined).sort().map((k) => `${JSON.stringify(k)}:${canonical(v[k])}`).join(',')}}`;
  return JSON.stringify(v);
}

/** SHA-256 over the canonical receipt minus its own `sha256` field; catches hand edits. */
export function receiptHash(receipt) {
  const { sha256: _, ...rest } = receipt;
  return createHash('sha256').update(canonical(rest)).digest('hex');
}

export function seal(receipt) {
  return { ...receipt, sha256: receiptHash(receipt) };
}

export function percentile(values, p) {
  if (values.length === 0) return 0;
  const sorted = [...values].sort((a, b) => a - b);
  const idx = Math.min(sorted.length - 1, Math.max(0, Math.ceil((p / 100) * sorted.length) - 1));
  return Number(sorted[idx].toFixed(2));
}

export function summarize(samples) {
  if (samples.length === 0) return { n: 0, p50: 0, p90: 0, p95: 0, min: 0, max: 0 };
  const sorted = [...samples].sort((a, b) => a - b);
  return {
    n: samples.length,
    p50: percentile(sorted, 50),
    p90: percentile(sorted, 90),
    p95: percentile(sorted, 95),
    min: Number(sorted[0].toFixed(2)),
    max: Number(sorted[sorted.length - 1].toFixed(2)),
  };
}

export const round2 = (n) => Number(n.toFixed(2));

/** Windows: Python that opens a plain window, takes the foreground, prints STOLE (or NOSTEAL), then holds it for
 *  `holdSeconds`. The foreground lock lets a process take the foreground only right after it sent input, so it first
 *  sends the release of an unassigned key (0xE8), input no app acts on. `keep` takes the foreground back whenever it
 *  loses it (within ~10 ms), so a system window that briefly takes it can't leave it with another app. */
export const frontWindow = (title, holdSeconds, { keep = false } = {}) => [
  'import ctypes, time',
  'from ctypes import wintypes',
  'u = ctypes.WinDLL("user32")',
  'u.CreateWindowExW.restype = wintypes.HWND',
  'u.CreateWindowExW.argtypes = [wintypes.DWORD, wintypes.LPCWSTR, wintypes.LPCWSTR, wintypes.DWORD] + [ctypes.c_int] * 4 + [wintypes.HWND, wintypes.HMENU, wintypes.HINSTANCE, wintypes.LPVOID]',
  'u.GetForegroundWindow.restype = wintypes.HWND',
  `h = u.CreateWindowExW(0, "STATIC", ${JSON.stringify(title)}, 0x10CF0000, 200, 200, 400, 200, None, None, None, None)`,
  'msg = wintypes.MSG()',
  'def pump(s, keep=False):',
  '    end = time.time() + s',
  '    while time.time() < end:',
  '        while u.PeekMessageW(ctypes.byref(msg), None, 0, 0, 1): u.TranslateMessage(ctypes.byref(msg)); u.DispatchMessageW(ctypes.byref(msg))',
  '        if keep and u.GetForegroundWindow() != h: u.keybd_event(0xE8, 0, 2, 0); u.SetForegroundWindow(h)',
  '        time.sleep(0.01)',
  'for _ in range(40):',
  '    if u.GetForegroundWindow() == h: break',
  '    u.keybd_event(0xE8, 0, 2, 0); u.SetForegroundWindow(h); pump(0.05)',
  'print("STOLE" if u.GetForegroundWindow() == h else "NOSTEAL", flush=True)',
  `pump(${holdSeconds}, ${keep ? 'True' : 'False'})`,
  'u.DestroyWindow(h)',
].join('\n');

/** Windows: put a `frontWindow` in front and keep it there. Resolves with a function that closes it, once it holds
 *  the foreground; rejects if it never takes it. */
export const holdFront = (title, holdSeconds = 3600, opts) =>
  new Promise((resolve, reject) => {
    const p = spawn('python', ['-c', frontWindow(title, holdSeconds, opts)], { stdio: ['ignore', 'pipe', 'ignore'] });
    const stop = () => p.kill();
    p.stdout.once('data', (c) => (String(c).includes('STOLE') ? resolve(stop) : (stop(), reject(new Error(`${title} never took the foreground`)))));
    p.on('error', reject);
  });

/** Persistent low-overhead focus + pointer witness: macOS (AppKit/CoreGraphics), Windows (user32) or Linux X11
 *  (_NET_ACTIVE_WINDOW's _NET_WM_PID + XQueryPointer). Samples at 50 Hz during `watch(fn)` so
 *  transient focus flickers are caught, not just before/after. `kind` is null where no witness exists. */
const LINUX_SAMPLER = [
  'import sys, json, time, threading, ctypes, ctypes.util',
  'from ctypes import c_void_p, c_ulong, c_int, c_uint, byref, POINTER',
  'x = ctypes.CDLL(ctypes.util.find_library("X11") or "libX11.so.6")',
  'x.XOpenDisplay.restype = c_void_p; x.XOpenDisplay.argtypes = [ctypes.c_char_p]',
  'x.XDefaultRootWindow.restype = c_ulong; x.XDefaultRootWindow.argtypes = [c_void_p]',
  'x.XInternAtom.restype = c_ulong; x.XInternAtom.argtypes = [c_void_p, ctypes.c_char_p, c_int]',
  'x.XQueryPointer.argtypes = [c_void_p, c_ulong] + [POINTER(c_ulong)] * 2 + [POINTER(c_int)] * 4 + [POINTER(c_uint)]',
  'x.XGetWindowProperty.argtypes = [c_void_p, c_ulong, c_ulong, ctypes.c_long, ctypes.c_long, c_int, c_ulong, POINTER(c_ulong), POINTER(c_int), POINTER(c_ulong), POINTER(c_ulong), POINTER(POINTER(ctypes.c_ubyte))]',
  'x.XFree.argtypes = [c_void_p]',
  // Xlib's default error handler exits the process; a window closing between two calls (BadWindow) is normal.
  'ERR = ctypes.CFUNCTYPE(c_int, c_void_p, c_void_p)(lambda d, e: 0)',
  'x.XSetErrorHandler(ERR)',
  'dpy = x.XOpenDisplay(None)',
  'if not dpy: sys.exit("witness: cannot open X display")',
  'root = x.XDefaultRootWindow(dpy)',
  'A_ACTIVE = x.XInternAtom(dpy, b"_NET_ACTIVE_WINDOW", 0); A_PID = x.XInternAtom(dpy, b"_NET_WM_PID", 0)',
  'def prop(win, atom):',
  '    t, f, n, a, data = c_ulong(), c_int(), c_ulong(), c_ulong(), POINTER(ctypes.c_ubyte)()',
  '    if x.XGetWindowProperty(dpy, win, atom, 0, 1, 0, 0, byref(t), byref(f), byref(n), byref(a), byref(data)) != 0 or not data: return 0',
  '    v = ctypes.cast(data, POINTER(c_ulong))[0] if n.value else 0',
  '    x.XFree(data)',
  '    return v',
  // A window being destroyed can stay _NET_ACTIVE_WINDOW for a moment after its _NET_WM_PID is gone:
  // re-sample, and report its pid as unknown (None, never compared) if it stays missing.
  'def sample():',
  '    r, ch, rx, ry, wx, wy, m = c_ulong(), c_ulong(), c_int(), c_int(), c_int(), c_int(), c_uint()',
  '    x.XQueryPointer(dpy, root, byref(r), byref(ch), byref(rx), byref(ry), byref(wx), byref(wy), byref(m))',
  '    for _ in range(5):',
  '        win = prop(root, A_ACTIVE)',
  '        pid = prop(win, A_PID) if win else 0',
  '        if pid or not win: break',
  '        time.sleep(0.01)',
  '    return {"pid": int(pid) if pid or not win else None, "window": int(win), "x": float(rx.value), "y": float(ry.value)}',
];

// The front app is the owner of the frontmost on-screen layer-0 window (CGWindowList, live).
// NSWorkspace.frontmostApplication is NOT used: in a process without a run loop it is cached at the
// first call and never changes, which made earlier versions of this witness blind to focus steals.
const MAC_SAMPLER = [
  'import sys, json, time, threading, ctypes',
  'from ctypes import c_void_p, c_double, c_int, c_long, c_uint32, Structure, byref',
  'class CGPoint(Structure): _fields_ = [("x", c_double), ("y", c_double)]',
  'cg = ctypes.CDLL("/System/Library/Frameworks/CoreGraphics.framework/CoreGraphics")',
  'cg.CGEventCreate.argtypes = [c_void_p]; cg.CGEventCreate.restype = c_void_p',
  'cg.CGEventGetLocation.argtypes = [c_void_p]; cg.CGEventGetLocation.restype = CGPoint',
  'cg.CGWindowListCopyWindowInfo.restype = c_void_p; cg.CGWindowListCopyWindowInfo.argtypes = [c_uint32, c_uint32]',
  'cf = ctypes.CDLL("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation")',
  'cf.CFRelease.argtypes = [c_void_p]',
  'cf.CFArrayGetCount.restype = c_long; cf.CFArrayGetCount.argtypes = [c_void_p]',
  'cf.CFArrayGetValueAtIndex.restype = c_void_p; cf.CFArrayGetValueAtIndex.argtypes = [c_void_p, c_long]',
  'cf.CFDictionaryGetValue.restype = c_void_p; cf.CFDictionaryGetValue.argtypes = [c_void_p, c_void_p]',
  'cf.CFNumberGetValue.argtypes = [c_void_p, c_int, c_void_p]',
  'K_LAYER = c_void_p.in_dll(cg, "kCGWindowLayer"); K_PID = c_void_p.in_dll(cg, "kCGWindowOwnerPID")',
  'def num(d, k):',
  '    v = cf.CFDictionaryGetValue(d, k); out = c_int(0)',
  '    if v: cf.CFNumberGetValue(v, 3, byref(out))',
  '    return out.value',
  'def front_pid():',
  '    arr = cg.CGWindowListCopyWindowInfo(1 | 16, 0)',
  '    if not arr: return -1',
  '    try:',
  '        for i in range(cf.CFArrayGetCount(arr)):',
  '            d = cf.CFArrayGetValueAtIndex(arr, i)',
  '            if num(d, K_LAYER) == 0: return num(d, K_PID)',
  '    finally: cf.CFRelease(arr)',
  '    return -1',
  'def sample():',
  '    ev = cg.CGEventCreate(None)',
  '    pt = cg.CGEventGetLocation(ev) if ev else CGPoint(0, 0)',
  '    if ev: cf.CFRelease(ev)',
  '    return {"pid": front_pid(), "x": round(pt.x, 1), "y": round(pt.y, 1)}',
];

// The front app is the owner of GetForegroundWindow; a null foreground (mid-activation) is re-sampled, and
// reported as unknown (None, never compared) if it stays null.
const WIN_SAMPLER = [
  'import sys, json, time, threading, ctypes',
  'from ctypes import wintypes, byref',
  'u = ctypes.WinDLL("user32")',
  'u.GetForegroundWindow.restype = wintypes.HWND',
  'def sample():',
  '    pt = wintypes.POINT(); u.GetCursorPos(byref(pt))',
  '    for _ in range(5):',
  '        h = u.GetForegroundWindow()',
  '        if h: break',
  '        time.sleep(0.01)',
  '    pid = wintypes.DWORD(0)',
  '    if h: u.GetWindowThreadProcessId(h, byref(pid))',
  '    return {"pid": int(pid.value) or None, "window": int(h or 0), "x": float(pt.x), "y": float(pt.y)}',
  // A foreground flash shorter than the sample interval still fires EVENT_SYSTEM_FOREGROUND, so a WinEvent hook
  // records every reported change. Windows also fires that event when a background app re-activates its own
  // window (say, the owner after its modal closes) without taking the foreground, so a hook event counts only
  // when corroborated: the shell hook saw a real activation or a taskbar flash for that app
  // (HSHELL_WINDOWACTIVATED, HSHELL_RUDEAPPACTIVATED, HSHELL_FLASH), or the polled foreground was that app.
  'fg_events, real_pids, fg_lock, fg_ready = [], set(), threading.Lock(), threading.Event()',
  'def pid_of(hwnd):',
  '    pid = wintypes.DWORD(0)',
  '    if hwnd: u.GetWindowThreadProcessId(hwnd, byref(pid))',
  '    return int(pid.value)',
  'def hook_thread():',
  '    def on_fg(_h, _e, hwnd, *_):',
  '        pid = pid_of(hwnd)',
  '        if pid:',
  '            with fg_lock: fg_events.append({"pid": pid, "window": int(hwnd)})',
  '    cb = ctypes.WINFUNCTYPE(None, wintypes.HANDLE, wintypes.DWORD, wintypes.HWND, wintypes.LONG, wintypes.LONG, wintypes.DWORD, wintypes.DWORD)(on_fg)',
  '    u.SetWinEventHook.restype = wintypes.HANDLE',
  '    u.SetWinEventHook.argtypes = [wintypes.DWORD, wintypes.DWORD, wintypes.HMODULE, ctypes.c_void_p, wintypes.DWORD, wintypes.DWORD, wintypes.DWORD]',
  '    hook = u.SetWinEventHook(3, 3, None, ctypes.cast(cb, ctypes.c_void_p), 0, 0, 0)',
  '    shell_msg = u.RegisterWindowMessageW("SHELLHOOK")',
  '    u.DefWindowProcW.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]',
  '    u.DefWindowProcW.restype = ctypes.c_ssize_t',
  '    def on_msg(hwnd, msg, wp, lp):',
  '        if msg == shell_msg and wp in (4, 0x8004, 0x8006):',
  '            pid = pid_of(lp)',
  '            if pid:',
  '                with fg_lock: real_pids.add(pid)',
  '        return u.DefWindowProcW(hwnd, msg, wp, lp)',
  '    proc_t = ctypes.WINFUNCTYPE(ctypes.c_ssize_t, wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM)',
  '    proc = proc_t(on_msg)',
  '    class WNDCLASS(ctypes.Structure): _fields_ = [("style", wintypes.UINT), ("proc", proc_t), ("cls_extra", ctypes.c_int), ("wnd_extra", ctypes.c_int), ("inst", wintypes.HINSTANCE), ("icon", wintypes.HICON), ("cursor", wintypes.HANDLE), ("bg", wintypes.HANDLE), ("menu", wintypes.LPCWSTR), ("name", wintypes.LPCWSTR)]',
  '    u.RegisterClassW(byref(WNDCLASS(0, proc, 0, 0, None, None, None, None, None, "witness_shell")))',
  '    u.CreateWindowExW.restype = wintypes.HWND',
  '    u.CreateWindowExW.argtypes = [wintypes.DWORD, wintypes.LPCWSTR, wintypes.LPCWSTR, wintypes.DWORD] + [ctypes.c_int] * 4 + [wintypes.HWND, wintypes.HMENU, wintypes.HINSTANCE, wintypes.LPVOID]',
  '    shell = u.CreateWindowExW(0, "witness_shell", "witness", 0, 0, 0, 0, 0, None, None, None, None)',
  '    if not (hook and shell and u.RegisterShellHookWindow(shell)):',
  '        sys.stderr.write("witness: foreground hooks unavailable\\n")',
  '        fg_ready.set()',
  '        return',
  '    fg_ready.set()',
  '    msg = wintypes.MSG()',
  '    while u.GetMessageW(byref(msg), None, 0, 0) > 0: u.DispatchMessageW(byref(msg))',
  'threading.Thread(target=hook_thread, daemon=True).start()',
  'fg_ready.wait(2)',
  'def drain(polled=(), reset=False):',
  '    with fg_lock:',
  '        if reset: real_pids.clear(); fg_events.clear()',
  '        real = real_pids | set(polled)',
  '        out = [e for e in fg_events if e["pid"] in real]',
  '        fg_events[:] = [e for e in fg_events if e["pid"] not in real]',
  '    return out',
];

export function startWitness() {
  const sampler = { darwin: MAC_SAMPLER, linux: LINUX_SAMPLER, win32: WIN_SAMPLER }[process.platform];
  if (!sampler || (process.platform === 'linux' && !process.env.DISPLAY)) {
    return {
      kind: null,
      async snapshot() {
        return null;
      },
      async watch(fn) {
        const value = await fn();
        return { value, focusStole: false, cursorMoved: false, samples: 0 };
      },
      async selfTest() {
        return { passed: false, skipped: true, reason: `no witness on ${process.platform}` };
      },
      close() {},
    };
  }
  const py = [
    'def drain(polled=(), reset=False): return []',
    ...sampler,
    'def stole(b, s): return bool(b) and None not in (b["pid"], s["pid"]) and s["pid"] != b["pid"]',
    'stop_ev = threading.Event()',
    'worker = None',
    'state = {"base": None, "focusStole": False, "cursorMoved": False, "samples": 0, "foreignForeground": [], "polled": set()}',
    'def check_events(base):',
    '    for e in drain(state["polled"]):',
    '        if stole(base, e): state["focusStole"] = True; state["foreignForeground"].append(e)',
    'def loop():',
    '    base = state["base"]',
    '    while not stop_ev.is_set():',
    '        s = sample()',
    '        state["samples"] += 1',
    '        if s["pid"]: state["polled"].add(s["pid"])',
    '        if stole(base, s): state["focusStole"] = True',
    '        check_events(base)',
    '        if base and ((s["x"] - base["x"])**2 + (s["y"] - base["y"])**2) > 4.0: state["cursorMoved"] = True',
    '        stop_ev.wait(0.02)',
    'for raw in sys.stdin:',
    '    cmd = raw.strip()',
    '    if cmd == "start":',
    '        stop_ev.clear()',
    '        drain(reset=True)',
    '        base = sample()',
    '        state = {"base": base, "focusStole": False, "cursorMoved": False, "samples": 1, "foreignForeground": [], "polled": set()}',
    '        worker = threading.Thread(target=loop, daemon=True)',
    '        worker.start()',
    '        sys.stdout.write(json.dumps(base) + "\\n"); sys.stdout.flush()',
    '    elif cmd == "stop":',
    '        stop_ev.set()',
    '        if worker: worker.join(timeout=1.0)',
    '        time.sleep(0.1)', // shell-hook messages are posted; let the last ones land
    '        end = sample()',
    '        base = state["base"]',
    '        state["samples"] += 1',
    '        if stole(base, end): state["focusStole"] = True',
    '        check_events(base)',
    '        if base and ((end["x"] - base["x"])**2 + (end["y"] - base["y"])**2) > 4.0: state["cursorMoved"] = True',
    '        sys.stdout.write(json.dumps({"focusStole": state["focusStole"], "cursorMoved": state["cursorMoved"], "samples": state["samples"], "foreignForeground": state["foreignForeground"][:10]}) + "\\n"); sys.stdout.flush()',
    '    elif cmd == "inject_focus_steal":',
    '        if state["base"]: state["focusStole"] = True',
    '        sys.stdout.write(json.dumps({"ok": True}) + "\\n"); sys.stdout.flush()',
    '    elif cmd == "inject_cursor_move":',
    '        if state["base"]: state["cursorMoved"] = True',
    '        sys.stdout.write(json.dumps({"ok": True}) + "\\n"); sys.stdout.flush()',
    '    elif cmd == "self_test":',
    '        base = sample()',
    '        def check_sample(b, s):',
    '            fs = stole(b, s)',
    '            cm = bool(b and ((s["x"] - b["x"])**2 + (s["y"] - b["y"])**2) > 4.0)',
    '            return fs, cm',
    '        same_fs, same_cm = check_sample(base, dict(base))',
    '        steal_fs, steal_cm = check_sample(base, {**base, "pid": (base["pid"] or 0) + 1})',
    '        unknown_fs, _ = check_sample(base, {**base, "pid": None})',
    '        move_fs, move_cm = check_sample(base, {**base, "x": base["x"] + 25.0, "y": base["y"] + 25.0})',
    '        passed = ((base["pid"] or 0) > 0) and (not unknown_fs) and (not same_fs) and (not same_cm) and steal_fs and (not steal_cm) and (not move_fs) and move_cm',
    '        sys.stdout.write(json.dumps({"passed": passed, "base": base, "same": {"focusStole": same_fs, "cursorMoved": same_cm}, "forcedFocus": {"focusStole": steal_fs, "cursorMoved": steal_cm}, "forcedCursor": {"focusStole": move_fs, "cursorMoved": move_cm}}) + "\\n"); sys.stdout.flush()',
    '    else:',
    '        sys.stdout.write(json.dumps(sample()) + "\\n"); sys.stdout.flush()',
  ].join('\n');

  const proc = spawn(process.platform === 'win32' ? 'python' : 'python3', ['-c', py], { stdio: ['pipe', 'pipe', 'pipe'] });
  let buf = '';
  let stderr = '';
  const waiters = [];
  proc.stderr.on('data', (c) => (stderr += c));
  proc.on('exit', (code) => {
    for (const w of waiters.splice(0)) w.reject(new Error(`witness exited (${code}): ${stderr.trim()}`));
  });
  proc.stdout.on('data', (chunk) => {
    buf += chunk.toString('utf8');
    let nl;
    while ((nl = buf.indexOf('\n')) >= 0) {
      const line = buf.slice(0, nl).trim();
      buf = buf.slice(nl + 1);
      const next = waiters.shift();
      if (next) next.resolve(JSON.parse(line));
    }
  });
  const send = (cmd) =>
    new Promise((resolve, reject) => {
      if (proc.exitCode !== null) return reject(new Error(`witness exited (${proc.exitCode}): ${stderr.trim()}`));
      waiters.push({ resolve, reject });
      proc.stdin.write(`${cmd}\n`);
    });
  return {
    kind: `${process.platform}-50hz`,
    snapshot() {
      return send('snap');
    },
    async watch(fn) {
      await send('start');
      try {
        const value = await fn();
        const stats = await send('stop');
        return { value, ...stats };
      } catch (err) {
        await send('stop').catch(() => {});
        throw err;
      }
    },
    async selfTest() {
      const unit = await send('self_test');
      const watchedFocus = await this.watch(async () => {
        await send('inject_focus_steal');
      });
      const watchedCursor = await this.watch(async () => {
        await send('inject_cursor_move');
      });
      const passed =
        Boolean(unit.passed) &&
        watchedFocus.focusStole === true &&
        watchedCursor.cursorMoved === true;
      return {
        passed,
        unit,
        watchedFocus: { focusStole: watchedFocus.focusStole, cursorMoved: watchedFocus.cursorMoved, samples: watchedFocus.samples },
        watchedCursor: { focusStole: watchedCursor.focusStole, cursorMoved: watchedCursor.cursorMoved, samples: watchedCursor.samples },
      };
    },
    close() {
      proc.kill();
    },
  };
}

export async function selfTestWitness() {
  const witness = startWitness();
  try {
    return await witness.selfTest();
  } finally {
    witness.close();
  }
}

export function startNativeClient(binary = NATIVE_BIN, timeoutMs = 30_000) {
  const proc = spawn(binary, [], { stdio: ['pipe', 'pipe', 'pipe'] });
  let buf = '';
  let seq = 0;
  const pending = new Map();
  const rejectAll = (err) => {
    for (const entry of pending.values()) {
      clearTimeout(entry.timer);
      entry.reject(err);
    }
    pending.clear();
  };
  proc.on('error', (err) => rejectAll(err));
  proc.on('exit', (code, signal) => rejectAll(new Error(`native helper exited (code=${code}, signal=${signal})`)));
  proc.stdout.on('data', (chunk) => {
    buf += chunk.toString('utf8');
    let nl;
    while ((nl = buf.indexOf('\n')) >= 0) {
      const line = buf.slice(0, nl).trim();
      buf = buf.slice(nl + 1);
      if (!line) continue;
      const msg = JSON.parse(line);
      if (msg.request_id && pending.has(msg.request_id)) {
        const { resolve, t0, timer } = pending.get(msg.request_id);
        clearTimeout(timer);
        pending.delete(msg.request_id);
        resolve({ msg, ms: performance.now() - t0 });
      }
    }
  });
  return {
    call(method, params = {}) {
      return new Promise((resolve, reject) => {
        const id = String(++seq);
        const timer = setTimeout(() => {
          pending.delete(id);
          reject(new Error(`native RPC "${method}" timed out after ${timeoutMs} ms`));
        }, timeoutMs);
        pending.set(id, { resolve, reject, t0: performance.now(), timer });
        proc.stdin.write(JSON.stringify({ request_id: id, method, params }) + '\n');
      });
    },
    close() {
      proc.kill();
    },
  };
}

export function startMcpClient(extraArgs = [], timeoutMs = 30_000) {
  // Pin the driver binary so a stray computah on PATH or beside node can never be measured instead.
  const proc = spawn(process.execPath, [MCP_CLI, ...extraArgs], {
    stdio: ['pipe', 'pipe', 'pipe'],
    env: { ...process.env, COMPUTAH_BIN: NATIVE_BIN },
  });
  let buf = '';
  let seq = 0;
  const pending = new Map();
  const rejectAll = (err) => {
    for (const entry of pending.values()) {
      clearTimeout(entry.timer);
      entry.reject(err);
    }
    pending.clear();
  };
  proc.on('error', (err) => rejectAll(err));
  proc.on('exit', (code, signal) => rejectAll(new Error(`MCP server exited (code=${code}, signal=${signal})`)));
  proc.stdout.on('data', (chunk) => {
    buf += chunk.toString('utf8');
    let nl;
    while ((nl = buf.indexOf('\n')) >= 0) {
      const line = buf.slice(0, nl).trim();
      buf = buf.slice(nl + 1);
      if (!line) continue;
      const msg = JSON.parse(line);
      if (msg.id !== undefined && pending.has(msg.id)) {
        const { resolve, t0, timer } = pending.get(msg.id);
        clearTimeout(timer);
        pending.delete(msg.id);
        resolve({ msg, ms: performance.now() - t0 });
      }
    }
  });
  const rpc = (method, params = {}) =>
    new Promise((resolve, reject) => {
      const id = ++seq;
      const timer = setTimeout(() => {
        pending.delete(id);
        reject(new Error(`MCP RPC "${method}" timed out after ${timeoutMs} ms`));
      }, timeoutMs);
      pending.set(id, { resolve, reject, t0: performance.now(), timer });
      proc.stdin.write(JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n');
    });
  return {
    rpc,
    async init() {
      return rpc('initialize', {
        protocolVersion: '2025-06-18',
        capabilities: {},
        clientInfo: { name: 'computah-bench', version: '0.1.0' },
      });
    },
    async repl(code) {
      const res = await rpc('tools/call', { name: 'repl', arguments: { code } });
      const text = res.msg.result?.content?.[0]?.text ?? '';
      const isError = res.msg.result?.isError === true || Boolean(res.msg.error);
      return { text, isError, ms: res.ms, raw: res.msg };
    },
    close() {
      proc.kill();
    },
  };
}

const isDirectEntry = process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1];
if (isDirectEntry && process.argv.includes('--self-test')) {
  const res = await selfTestWitness();
  process.stdout.write(`${JSON.stringify(res, null, 2)}\n`);
  if (!res.passed) process.exitCode = 1;
}
