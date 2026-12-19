// Opt-in macOS desktop test. Build the driver first and set COMPUTAH_BIN to its absolute path.
import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { existsSync, mkdtempSync } from 'node:fs';
import { connect } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createInterface } from 'node:readline';
import { test } from 'node:test';
import { once } from 'node:events';
import { setTimeout as delay } from 'node:timers/promises';
import { Effect } from 'effect';
import { handle } from '../src/domain/agent-mcp.ts';
import { HelperSupervisor } from '../src/features/computer-use/supervisor.ts';
import { createComputerMcpServer } from '../src/host/computer-use-mcp.ts';

const fixture = String.raw`
import AppKit
if let pid = CommandLine.arguments.dropFirst().first.flatMap(Int32.init) {
    var task = proc_taskinfo()
    precondition(proc_pidinfo(pid, PROC_PIDTASKINFO, 0, &task, Int32(MemoryLayout.size(ofValue: task))) > 0)
    // proc_taskinfo reports Mach ticks (24 MHz on Apple silicon), not nanoseconds.
    var scale = mach_timebase_info_data_t()
    precondition(mach_timebase_info(&scale) == KERN_SUCCESS)
    print((task.pti_total_user + task.pti_total_system) * UInt64(scale.numer) / UInt64(scale.denom))
    var ids = [UInt64](repeating: 0, count: 256)
    let n = proc_pidinfo(pid, PROC_PIDLISTTHREADS, 0, &ids, 2048)
    precondition(n > 0 && n < 2048)
    for id in ids.prefix(Int(n)/8) {
        var info = proc_threadinfo()
        if proc_pidinfo(pid, PROC_PIDTHREADINFO, id, &info, Int32(MemoryLayout.size(ofValue: info))) > 0 {
            let name = withUnsafeBytes(of: info.pth_name) { String(decoding: $0.prefix(while: { $0 != 0 }), as: UTF8.self) }
            if name.hasPrefix("computah-") { print(name) }
        }
    }
    exit(0)
}
let app = NSApplication.shared
app.setActivationPolicy(.accessory)
let window = NSWindow(contentRect: NSRect(x: 60, y: 70, width: 390, height: 210),
                      styleMask: [.titled, .closable, .resizable], backing: .buffered, defer: false)
window.isReleasedWhenClosed = false
window.title = "Watch Document"
let sheet = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 230, height: 100),
                     styleMask: [.titled], backing: .buffered, defer: false)
sheet.title = "Review"
func report(_ name: String) {
    print(name, Int(Date().timeIntervalSince1970 * 1000), NSWorkspace.shared.frontmostApplication?.processIdentifier ?? 0)
    fflush(stdout)
}
final class Actions: NSObject {
    @objc func review() { report("modal"); window.beginSheet(sheet) }
    @objc func commit() { report("commit") }
}
let actions = Actions()
let review = NSButton(title: "Review", target: actions, action: #selector(Actions.review))
let commit = NSButton(title: "Commit", target: actions, action: #selector(Actions.commit))
review.frame.origin = NSPoint(x: 30, y: 90)
commit.frame.origin = NSPoint(x: 200, y: 90)
let field = NSTextField(frame: NSRect(x: 30, y: 36, width: 250, height: 28))
window.contentView!.addSubview(field)
window.contentView!.addSubview(review)
window.contentView!.addSubview(commit)
NotificationCenter.default.addObserver(forName: NSApplication.didBecomeActiveNotification, object: app, queue: .main) { _ in
    report("activated")
}
window.orderBack(nil)
DispatchQueue.main.async {
    report("ready")
    DispatchQueue.global().async {
        while let cmd = readLine() {
            DispatchQueue.main.async {
                switch cmd {
                case "title": report(cmd); window.title += "X"
                case "bounds": report(cmd); window.setFrameOrigin(NSPoint(x: window.frame.minX + 5, y: 70))
                case "frame": report(cmd); window.backgroundColor = .systemBlue
                case "focus": report(cmd); window.makeFirstResponder(field)
                case "closed": report(cmd); window.close()
                case "dismiss": window.endSheet(sheet)
                default: report(cmd)
                }
            }
        }
        exit(0)
    }
}
app.run()
`;

test('native background window pushes changes and interrupts a REPL batch on an AppKit sheet', {
  skip: process.platform !== 'darwin' || !process.env.COMPUTAH_BIN, timeout: 60_000,
}, async (t) => {
  const path = join(mkdtempSync(join(tmpdir(), 'computah-watch-')), 'WindowWatchFixture');
  execFileSync('swiftc', ['-o', path, '-'], { input: fixture });
  const child = spawn(path, [], { stdio: ['pipe', 'pipe', 'inherit'] });
  t.after(() => { child.stdin.end(); child.kill(); });
  const lines = createInterface({ input: child.stdout });
  const marks = new Map<string, number>();
  const front = new Set<string>();
  lines.on('line', line => {
    const [name, ms, pid] = line.split(' ');
    marks.set(name!, Number(ms));
    front.add(pid!);
  });
  await once(lines, 'line');
  await t.test('a disconnected socket releases the native observer while a sibling stays connected', async t => {
    const socket = join(mkdtempSync('/tmp/computah-socket-'), 'watch.sock');
    const daemon = spawn(process.env.COMPUTAH_BIN!, ['--serve-socket', socket], { stdio: 'inherit' });
    t.after(() => { daemon.kill(); });
    for (let attempt = 0; !existsSync(socket) && attempt < 100; attempt++) await delay(25);
    function client() {
      const stream = connect(socket);
      const reader = createInterface({ input: stream })[Symbol.asyncIterator]();
      t.after(() => { stream.destroy(); });
      let seq = 0;
      return {
        stream,
        async call(method: string, params: object) {
          const request_id = String(++seq);
          stream.write(JSON.stringify({ request_id, method, params }) + '\n');
          for (;;) {
            const line = await reader.next();
            assert.ok(!line.done);
            const msg = JSON.parse(line.value);
            if (msg.type === 'event') {
              assert.equal(stream, owner.stream, 'window event leaked to another client');
              continue;
            }
            assert.equal(msg.request_id, request_id);
            return msg;
          }
        },
      };
    }
    const owner = client(), sibling = client();
    const grant = await owner.call('start', { pid: child.pid, session_id: 'watch-test' });
    assert.equal(grant.ok, true, JSON.stringify(grant.error));
    const lease = grant.result;
    assert.equal(lease.app.pid, child.pid);
    const { result: [win] } = await owner.call('windows', { lease_id: lease.lease_id });
    const params = { lease_id: lease.lease_id, window_id: win.window_id };
    const stats = () => {
      const [ns, ...threads] = execFileSync(path, [String(daemon.pid)], { encoding: 'utf8' }).trim().split('\n');
      return { ns: Number(ns), workers: threads.filter(s => /computah-(watch|ax-obs)/.test(s)) };
    };
    const idle = async () => {
      await delay(300);
      const start = performance.now(), before = stats();
      await delay(1500);
      const after = stats();
      return ((after.ns - before.ns) / ((performance.now() - start) * 1e4)).toFixed(3);
    };
    assert.equal((await sibling.call('watch', params)).error.code, 'lease_not_owned');
    assert.equal((await owner.call('watch', { ...params, generation: lease.generation + 1 })).ok, false);
    for (let n = 0; n < 6; n++) {
      assert.deepEqual(stats().workers, []);
      const before = await idle();
      const started = await owner.call('watch', params);
      assert.equal(started.result, true, JSON.stringify(started.error));
      const active = stats().workers;
      assert.ok(active.includes('computah-watch') && active.some(s => s.startsWith('computah-ax-obs-')), active.join(','));
      t.diagnostic(`driver idle % of one core, unwatched ${before} watched ${await idle()}`);
      if (n !== 5) assert.equal((await owner.call('unwatch', params)).ok, true);
    }
    child.stdin.write('title\n');
    await once(lines, 'line');
    await delay(150);
    assert.equal((await sibling.call('health', {})).result.active_leases, 1);
    owner.stream.destroy();
    for (let i = 0; i < 40 && stats().workers.length; i++) await delay(25);
    assert.deepEqual(stats().workers, []);
    assert.equal((await sibling.call('health', {})).result.active_leases, 0);
  });
  assert.equal(marks.has('activated'), false, 'fixture became active during watch setup');
  const times = new Map<string, number>();
  const helper = new HelperSupervisor({
    command: process.env.COMPUTAH_BIN!, args: ['--no-shared-daemon'],
    onHelperEvent: event => {
      if (event.event === 'window_changed' && event.change) {
        if (!times.has(event.change)) times.set(event.change, Date.now());
      }
    },
  });
  const server = await createComputerMcpServer({ supervisor: helper, allowedApps: ['WindowWatchFixture'] });
  t.after(() => server.close());
  let id = 0;
  await Effect.runPromise(handle(server.target, 'watch', 'initialize', {}, ++id));
  const run = async (code: string) => {
    const result = await Effect.runPromise(handle(server.target, 'watch', 'tools/call', {
      name: 'repl', arguments: { code: 'const app = computer.getApp("WindowWatchFixture"); ' + code },
    }, ++id)) as { content: { text: string }[]; isError?: boolean };
    return result.content.map(item => item.text).join('\n');
  };
  child.stdin.write('beforeWatch\n');
  const [before] = await once(lines, 'line');
  const started = await run('const [win] = await app.listWindows(); store("id",win.id); return await app.watch({windowId:win.id})');
  assert.match(started, /watching/i);
  child.stdin.write('watched\n');
  const [after] = await once(lines, 'line');
  assert.equal(before.split(' ')[2], after.split(' ')[2], 'watch changed the foreground application');
  assert.equal(await run('return await app.changes({timeoutMs:350})'), '[]', 'idle frames are not changes');
  const measure = async (name: string) => {
    await delay(180);
    await run('return await app.changes()');
    marks.delete(name);
    times.delete(name);
    const marked = once(lines, 'line');
    child.stdin.write(name + '\n');
    await marked;
    const result = await run(`for (let i=0; i<10; i++) {
      const changes = await app.changes({windowId:load("id"),timeoutMs:500});
      if (changes.includes("${name}")) return changes;
    }`);
    assert.match(result, new RegExp(name));
    const elapsed = times.get(name)! - marks.get(name)!;
    assert.ok(elapsed >= 0 && elapsed < 150, `${name} ${elapsed} ms`);
    t.diagnostic(`${name} ${elapsed} ms`);
  };
  for (const name of ['frame', 'title', 'bounds', 'focus']) await measure(name);
  // AppKit can post a second focus event when the field editor takes over. Start
  // the modal scenario only after the focus event burst has actually settled.
  const settled = await run(`
    for (let i=0; i<10; i++) {
      const events = await app.changes({timeoutMs:200});
      if (!events.length || events.some(k => !["focus","frame"].includes(k))) return events;
    }
    return ["still changing"];
  `);
  assert.equal(settled, '[]');
  const response = await run(`
    const doc = computer.getApp("WindowWatchFixture", {windowId:load("id")});
    const {nodes} = await doc.readNodes();
    const click = label => ({action:"click",ref:nodes.find(n => n.label === label).ref});
    return await doc.batch([click("Review"),click("Commit")]);
  `);
  assert.match(response, /Stopped after 1 of 2 steps.*modal/i);
  const modalMs = times.get('modal')! - marks.get('modal')!;
  assert.ok(modalMs >= 0 && modalMs < 150, `modal ${modalMs} ms`);
  assert.match(await run('return await app.changes()'), /modal/);
  assert.equal(marks.has('commit'), false);
  child.stdin.write('dismiss\n');
  await delay(500);
  await measure('closed');
  // Other applications can take focus during the benchmark. Observe every activation of
  // our fixture, including transient raises between the foreground snapshots.
  assert.equal(marks.has('activated'), false);
  assert.ok(!front.has(String(helper.pid)));
  assert.ok(!front.has(String(child.pid)));
  t.diagnostic(`modal ${modalMs} ms; ${response.slice(0, 180)}`);
});
