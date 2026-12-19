// Run directly on an unlocked local Mac after cargo build --release. Uses only disposable AppKit apps.
import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdirSync, mkdtempSync, writeFileSync, copyFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { join, resolve } from 'node:path';
import { createInterface } from 'node:readline';
import { setTimeout as delay } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { createComputerMcpServer } from '../../../../../mcp/src/host/computer-use-mcp.ts';
import { HelperSupervisor } from '../../../../../mcp/src/features/computer-use/supervisor.ts';

assert.equal(process.platform, 'darwin');
const root = fileURLToPath(new URL('../../../../../', import.meta.url));
const { Effect } = createRequire(join(root, 'mcp/package.json'))('effect');
const target = resolve(root, 'target');
const bin = join(target, process.argv.includes('--quick') ? 'release-quick' : 'release', 'computah');
const home = mkdtempSync(join(target, 'display-probe-'));
Object.assign(process.env, { HOME: home, CODEX_HOME: join(home, '.codex'), CLAUDE_CONFIG_DIR: join(home, '.claude') });
const run = (file, args = []) => execFileSync(file, args, { encoding: 'utf8', timeout: 30000 });
const physical = () => JSON.parse(run(bin, ['displays'])).result;
const baseline = physical();
const fixture = join(home, 'DisplayProbe');
run('swiftc', ['-O', join(import.meta.dirname, 'DisplayProbe.swift'), '-o', fixture]);
const apps = ['Alpha', 'Beta'].map(name => 'Display' + name + process.pid);
const ids = apps.map(name => 'dev.computah.' + name);
const children = [];
async function start(name) {
  const contents = join(home, name + '.app', 'Contents');
  mkdirSync(join(contents, 'MacOS'), { recursive: true });
  const path = join(contents, 'MacOS', name);
  copyFileSync(fixture, path);
  writeFileSync(join(contents, 'Info.plist'), `<plist version="1.0"><dict>
    <key>CFBundleIdentifier</key><string>dev.computah.${name}</string>
    <key>CFBundleName</key><string>${name}</string><key>CFBundleExecutable</key><string>${name}</string>
    <key>CFBundlePackageType</key><string>APPL</string></dict></plist>`);
  const child = spawn(path, name === 'Witness' ? ['--witness'] : [], { stdio: ['pipe', 'pipe', 'inherit'] });
  children.push(child);
  const lines = createInterface({ input: child.stdout })[Symbol.asyncIterator]();
  const line = async () => {
    const timeout = AbortSignal.timeout(5000);
    return Promise.race([lines.next().then(r => r.value), once(timeout, 'abort').then(() => { throw Error('No fixture event'); })]);
  };
  const ready = await line();
  assert.match(ready, /^READY \d+$/);
  return { child, line, id: Number(ready.split(' ')[1]) };
}
const supervisor = new HelperSupervisor({ command: bin, args: ['--no-shared-daemon'] });
const server = await createComputerMcpServer({ supervisor, allowedApps: ids });
const create = 'return await computer.createDisplay({width:960,height:640,hiDpi:false})';
const screens = 'return await computer.listDisplays()';
async function check({ url, token }) {
  const headers = id => ({ authorization: 'Bearer ' + token, ...(id ? { 'mcp-session-id': id } : {}) });
  async function session() {
    const init = await fetch(url, { method: 'POST', headers: headers(), body: JSON.stringify({ jsonrpc:'2.0', id:1, method:'initialize' }) });
    const id = init.headers.get('mcp-session-id');
    assert.ok(id);
    await init.text();
    return {
      async eval(code) {
        const res = await fetch(url, { method: 'POST', headers: headers(id), body: JSON.stringify({
          jsonrpc:'2.0', id:2, method:'tools/call', params:{ name:'repl', arguments:{code} }
        }) });
        const { result, error } = await res.json();
        if (error || result.isError) throw Error(error?.message ?? result.content[0].text);
        return JSON.parse(result.content[0].text);
      },
      stream: (path, signal) => fetch(new URL(path, url), { headers: headers(id), signal }),
      close: async () => assert.equal((await fetch(url, { method:'DELETE', headers:headers(id) })).status, 204),
    };
  }
  const [x, y] = await Promise.all(apps.map(start));
  const a = await session(), b = await session();
  const handle = (i, id) => `computer.getApp("${ids[i]}",{windowId:${id}})`;
  const ax = handle(0, x.id), by = handle(1, y.id);
  const windows = app => `return await ${app}.listWindows()`;
  const original = [await a.eval(windows(ax)), await b.eval(windows(by))];
  assert.equal(original[0][0]?.id, x.id);
  assert.equal(original[1][0]?.id, y.id);
  const [one, two] = await Promise.all([a.eval(create), b.eval(create)]);
  assert.deepEqual(physical().filter(d => ![one.id, two.id].includes(d.display_id)), baseline);
  assert.notEqual(one.id, two.id);
  assert.equal((await a.eval(screens)).length, baseline.length + 2);
  assert.ok(one.bounds.x + one.bounds.width <= two.bounds.x || two.bounds.x + two.bounds.width <= one.bounds.x ||
    one.bounds.y + one.bounds.height <= two.bounds.y || two.bounds.y + two.bounds.height <= one.bounds.y);
  await assert.rejects(a.eval(create), /existing agent display/);
  assert.equal(await b.eval(`return await computer.removeDisplay(${one.id})`), false);
  const move = (app, id) => `return await ${app}.moveToDisplay(${id})`;
  assert.deepEqual((await b.eval(windows(by)))[0].bounds,original[1][0].bounds);
  const [first, second] = await Promise.all([a.eval(move(ax, one.id)), b.eval(move(by, two.id))]);
  assert.equal(first.windowId, x.id);
  assert.equal(second.windowId, y.id);
  assert.equal(first.displayId, one.id);
  assert.equal(second.displayId, two.id);
  console.log('placed', first, second);
  await assert.rejects(b.eval(move(ax, two.id)), /Another session/);
  await assert.rejects(b.eval(`return await ${ax}.readNodes()`), /own agent display/);
  await assert.rejects(a.eval(`return await ${ax}.foreground()`), /background window/);
  assert.equal((await b.stream(first.previewPath)).status, 403);
  assert.equal((await fetch(new URL(first.previewPath, url), { headers:headers() })).status, 403);
  assert.equal((await b.eval(windows(ax))).length, 0);
  await assert.rejects(b.eval(`return await ${by}.setFrame({displayId:${one.id}})`), /own display/);
  const ac = new AbortController();
  const signal = AbortSignal.any([ac.signal, AbortSignal.timeout(12000)]);
  const preview = await a.stream(first.previewPath + '&fps=5', signal);
  assert.equal(preview.status, 200);
  const reader = preview.body.getReader();
  const jpeg = async () => {
    let bytes = Buffer.alloc(0);
    while (!bytes.includes(Buffer.from([255,217]))) {
      const next = await reader.read();
      assert.ok(!next.done);
      bytes = Buffer.concat([bytes, next.value]);
    }
    assert.ok(bytes.includes('Content-Type: image/jpeg'));
    assert.ok(bytes.includes(Buffer.from([255,216])));
    return bytes;
  };
  async function click(session, app, probe, count) {
    const {ref} = await session.eval(`return (await ${app}.readNodes({emit:false})).nodes.find(n=>n.label==="Increment")`);
    const t = performance.now();
    await session.eval(`await ${app}.click(${JSON.stringify(ref)});return true`);
    const elapsed = performance.now() - t;
    assert.equal(await probe.line(), 'CLICK ' + count);
    return elapsed;
  }
  const before = await jpeg();
  await Promise.all([click(a,ax,x,1), click(b,by,y,1)]);
  assert.ok(!before.equals(await jpeg()));
  ac.abort();
  await b.close();
  assert.equal((await a.eval(screens)).length, baseline.length + 1);
  const main = await session();
  assert.deepEqual(physical().filter(d => d.display_id !== one.id), baseline);
  assert.deepEqual((await main.eval(windows(by)))[0].bounds, original[1][0].bounds);
  console.log('verified cross-session refusals, changing JPEG frames, DELETE and peer survival');
  if (process.argv.includes('--measure')) {
    const witness = await start('Witness');
    let sent = 0;
    const keys = setInterval(() => {
      sent++;
      witness.child.stdin.write('KEY\n');
    }, 35);
    const samples = [];
    try {
      for (let n=2;n<=13;n++) {
        samples.push([await click(main,by,y,n), await click(a,ax,x,n)]);
      }
    } finally { clearInterval(keys); }
    await delay(180);
    witness.child.stdin.write('RESULT\n');
    const result = await witness.line();
    witness.child.stdin.end();
    console.log({result, samples});
    assert.ok(sent > 0);
    assert.equal(result, `RESULT ${sent} ${sent} true 0`);
    // CPU time for the HTTP MCP process plus its direct helper, excluding the fixture and WindowServer.
    const cpu = () => {
      const [min, sec] = run('ps', ['-p',String(supervisor.pid),'-o','time=']).trim().split(':').map(Number);
      const { user, system } = process.cpuUsage();
      return (min*60+sec)*1000 + (user+system)/1000;
    };
    const pairs = [];
    for (let i=0;i<6;i++) {
      const stream = new AbortController();
      const pair = [];
      for (const on of [false,true]) {
        const start = performance.now(), initial = cpu();
        if (on) {
          const response = await a.stream(first.previewPath + '&fps=2', stream.signal);
          assert.equal(response.status, 200);
          assert.ok((await response.body.getReader().read()).value.length > 100);
        }
        await delay(1400);
        pair.push(100*(cpu()-initial)/(performance.now()-start));
        if (on) stream.abort();
      }
      pairs.push(pair);
    }
    console.log('CPU pairs % of one core, idle vs preview', pairs);
    writeFileSync(join(home,'measurements.json'), JSON.stringify({result,mainVirtualMs:samples,idlePreviewCpu:pairs}));
    console.log('measurements', home);
  }
  assert.equal(await a.eval(`return await computer.removeDisplay(${one.id})`), true);
  assert.deepEqual((await a.eval(windows(ax)))[0].bounds, original[0][0].bounds);
  assert.equal((await a.stream(first.previewPath)).status, 403);
  console.log('original window frames restored');
  const client = spawn(process.execPath, ['--input-type=module','-e', `
    import {createComputah} from './mcp/src/index.ts';
    const cu = await createComputah({helperPath:${JSON.stringify(bin)},allowedApps:${JSON.stringify(ids)}});
    const r = await cu.eval('const d=await computer.createDisplay({width:960,height:640,hiDpi:false});return await ${ax}.moveToDisplay(d)');
    if (!r.ok) throw Error(r.text);
    console.log(r.text);
  `], {cwd:root, stdio:['pipe','pipe','inherit']});
  children.push(client);
  try {
    const ready = await once(client.stdout, 'data', {signal:AbortSignal.timeout(12000)});
    assert.equal(JSON.parse(ready[0]).windowId, x.id);
    assert.equal(physical().length, baseline.length + 1);
    assert.notDeepEqual((await a.eval(windows(ax)))[0].bounds, original[0][0].bounds);
  } finally {
    client.kill('SIGKILL');
  }
  for (let n=0; n<35 && physical().length !== baseline.length; n++) await delay(100);
  assert.deepEqual(physical(), baseline);
  assert.deepEqual((await a.eval(windows(ax)))[0].bounds, original[0][0].bounds);
  console.log('MCP SIGKILL restored screen and window');
}
try {
  await Effect.runPromise(Effect.scoped(Effect.gen(function*(){
    const addr = yield* server.serveHttp();
    yield* Effect.promise(() => check(addr));
  })));
} finally {
  await server.close();
  for (const proc of children) if (proc.exitCode === null && !proc.signalCode) proc.stdin.end();
  await delay(350);
  for (const proc of children) if (proc.exitCode === null && !proc.signalCode) proc.kill();
  assert.deepEqual(physical(), baseline);
  console.log('display topology restored');
}
