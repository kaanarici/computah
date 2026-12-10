import { spawn } from 'node:child_process';
import { performance } from 'node:perf_hooks';
import { fileURLToPath } from 'node:url';
import { dirname, join } from 'node:path';

export const REPO_ROOT = dirname(dirname(fileURLToPath(import.meta.url)));
export const MCP_CLI = join(REPO_ROOT, 'mcp', 'dist', 'host', 'computer-use-mcp-cli.js');
export const NATIVE_BIN = join(REPO_ROOT, 'target', 'release', process.platform === 'win32' ? 'computah.exe' : 'computah');

export function percentile(values, p) {
  if (values.length === 0) return 0;
  const sorted = [...values].sort((a, b) => a - b);
  const idx = Math.min(sorted.length - 1, Math.max(0, Math.ceil((p / 100) * sorted.length) - 1));
  return Number(sorted[idx].toFixed(2));
}

export function summarize(samples) {
  if (samples.length === 0) return { n: 0, p50: 0, p95: 0, min: 0, max: 0 };
  const sorted = [...samples].sort((a, b) => a - b);
  return {
    n: samples.length,
    p50: percentile(sorted, 50),
    p95: percentile(sorted, 95),
    min: Number(sorted[0].toFixed(2)),
    max: Number(sorted[sorted.length - 1].toFixed(2)),
  };
}

/** Persistent low-overhead macOS witness checking frontmost app PID/name + pointer coordinates.
 *  Supports both point `snapshot()` and continuous 50 Hz `watch(fn)` to catch transient focus flickers. */
export function startMacWitness() {
  if (process.platform !== 'darwin') {
    return {
      async snapshot() {
        return null;
      },
      async watch(fn) {
        const value = await fn();
        return { value, focusStole: false, cursorMoved: false, samples: 0 };
      },
      async selfTest() {
        return {
          passed: true,
          skipped: true,
          reason: `macOS witness unavailable on ${process.platform}`,
        };
      },
      close() {},
    };
  }
  const py = [
    'import sys, json, time, threading, ctypes',
    'from ctypes import c_void_p, c_double, Structure',
    'class CGPoint(Structure): _fields_ = [("x", c_double), ("y", c_double)]',
    'cg = ctypes.CDLL("/System/Library/Frameworks/CoreGraphics.framework/CoreGraphics")',
    'cg.CGEventCreate.argtypes = [c_void_p]; cg.CGEventCreate.restype = c_void_p',
    'cg.CGEventGetLocation.argtypes = [c_void_p]; cg.CGEventGetLocation.restype = CGPoint',
    'cf = ctypes.CDLL("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation")',
    'cf.CFRelease.argtypes = [c_void_p]',
    'objc = ctypes.CDLL("/usr/lib/libobjc.A.dylib")',
    'objc.objc_getClass.restype = c_void_p; objc.objc_getClass.argtypes = [ctypes.c_char_p]',
    'objc.sel_registerName.restype = c_void_p; objc.sel_registerName.argtypes = [ctypes.c_char_p]',
    'msg = ctypes.CFUNCTYPE(c_void_p, c_void_p, c_void_p)(("objc_msgSend", objc))',
    'msg_int = ctypes.CFUNCTYPE(ctypes.c_int, c_void_p, c_void_p)(("objc_msgSend", objc))',
    'msg_cstr = ctypes.CFUNCTYPE(ctypes.c_char_p, c_void_p, c_void_p)(("objc_msgSend", objc))',
    'ctypes.CDLL("/System/Library/Frameworks/AppKit.framework/AppKit")',
    'NSWorkspace = objc.objc_getClass(b"NSWorkspace")',
    'sel_shared = objc.sel_registerName(b"sharedWorkspace")',
    'sel_front = objc.sel_registerName(b"frontmostApplication")',
    'sel_pid = objc.sel_registerName(b"processIdentifier")',
    'sel_bid = objc.sel_registerName(b"bundleIdentifier")',
    'sel_utf8 = objc.sel_registerName(b"UTF8String")',
    'def sample():',
    '    ev = cg.CGEventCreate(None)',
    '    pt = cg.CGEventGetLocation(ev) if ev else CGPoint(0, 0)',
    '    if ev: cf.CFRelease(ev)',
    '    ws = msg(NSWorkspace, sel_shared)',
    '    app = msg(ws, sel_front) if ws else None',
    '    pid = msg_int(app, sel_pid) if app else -1',
    '    bid_ns = msg(app, sel_bid) if app else None',
    '    bid = msg_cstr(bid_ns, sel_utf8).decode("utf-8", "replace") if bid_ns else ""',
    '    return {"pid": pid, "bundleId": bid, "x": round(pt.x, 1), "y": round(pt.y, 1)}',
    'stop_ev = threading.Event()',
    'worker = None',
    'state = {"base": None, "focusStole": False, "cursorMoved": False, "samples": 0}',
    'def loop():',
    '    base = state["base"]',
    '    while not stop_ev.is_set():',
    '        s = sample()',
    '        state["samples"] += 1',
    '        if base and s["pid"] != base["pid"]: state["focusStole"] = True',
    '        if base and ((s["x"] - base["x"])**2 + (s["y"] - base["y"])**2) > 4.0: state["cursorMoved"] = True',
    '        stop_ev.wait(0.02)',
    'for raw in sys.stdin:',
    '    cmd = raw.strip()',
    '    if cmd == "start":',
    '        stop_ev.clear()',
    '        base = sample()',
    '        state = {"base": base, "focusStole": False, "cursorMoved": False, "samples": 1}',
    '        worker = threading.Thread(target=loop, daemon=True)',
    '        worker.start()',
    '        sys.stdout.write(json.dumps(base) + "\\n"); sys.stdout.flush()',
    '    elif cmd == "stop":',
    '        stop_ev.set()',
    '        if worker: worker.join(timeout=1.0)',
    '        end = sample()',
    '        base = state["base"]',
    '        state["samples"] += 1',
    '        if base and end["pid"] != base["pid"]: state["focusStole"] = True',
    '        if base and ((end["x"] - base["x"])**2 + (end["y"] - base["y"])**2) > 4.0: state["cursorMoved"] = True',
    '        sys.stdout.write(json.dumps({"focusStole": state["focusStole"], "cursorMoved": state["cursorMoved"], "samples": state["samples"]}) + "\\n"); sys.stdout.flush()',
    '    elif cmd == "inject_focus_steal":',
    '        if state["base"]: state["focusStole"] = True',
    '        sys.stdout.write(json.dumps({"ok": True}) + "\\n"); sys.stdout.flush()',
    '    elif cmd == "inject_cursor_move":',
    '        if state["base"]: state["cursorMoved"] = True',
    '        sys.stdout.write(json.dumps({"ok": True}) + "\\n"); sys.stdout.flush()',
    '    elif cmd == "self_test":',
    '        base = sample()',
    '        def check_sample(b, s):',
    '            fs = bool(b and s["pid"] != b["pid"])',
    '            cm = bool(b and ((s["x"] - b["x"])**2 + (s["y"] - b["y"])**2) > 4.0)',
    '            return fs, cm',
    '        same_fs, same_cm = check_sample(base, dict(base))',
    '        steal_fs, steal_cm = check_sample(base, {**base, "pid": base["pid"] + 1})',
    '        move_fs, move_cm = check_sample(base, {**base, "x": base["x"] + 25.0, "y": base["y"] + 25.0})',
    '        passed = (base["pid"] > 0) and (not same_fs) and (not same_cm) and steal_fs and (not steal_cm) and (not move_fs) and move_cm',
    '        sys.stdout.write(json.dumps({"passed": passed, "base": base, "same": {"focusStole": same_fs, "cursorMoved": same_cm}, "forcedFocus": {"focusStole": steal_fs, "cursorMoved": steal_cm}, "forcedCursor": {"focusStole": move_fs, "cursorMoved": move_cm}}) + "\\n"); sys.stdout.flush()',
    '    else:',
    '        sys.stdout.write(json.dumps(sample()) + "\\n"); sys.stdout.flush()',
  ].join('\n');

  const proc = spawn('python3', ['-c', py], { stdio: ['pipe', 'pipe', 'pipe'] });
  let buf = '';
  const waiters = [];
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
      waiters.push({ resolve, reject });
      proc.stdin.write(`${cmd}\n`);
    });
  return {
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

export async function selfTestMacWitness() {
  const witness = startMacWitness();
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
  const proc = spawn(process.execPath, [MCP_CLI, ...extraArgs], { stdio: ['pipe', 'pipe', 'pipe'] });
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
  const res = await selfTestMacWitness();
  process.stdout.write(`${JSON.stringify(res, null, 2)}\n`);
  if (!res.passed) process.exitCode = 1;
}
