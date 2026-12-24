import assert from 'node:assert/strict';
import { execFile, spawn } from 'node:child_process';
import { once } from 'node:events';
import { existsSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync, mkdirSync } from 'node:fs';
import { request } from 'node:http';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { createInterface } from 'node:readline';
import { PassThrough, Writable } from 'node:stream';
import { test, type TestContext } from 'node:test';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import { Effect, Layer } from 'effect';
import type { Json } from '../contracts/json.ts';
import { MAX_PREVIEW_STREAMS, PreviewHttpError, handle } from '../domain/agent-mcp.ts';
import { Driver, DriverError, NoDriver, type AppInfo, type AppWindow, type Step, type Tree } from '../features/computer-use/driver.ts';
import { pinnedActParams } from '../features/computer-use/helper-wire.ts';
import { HelperSupervisor, resolveHelperBinaryCandidates, resolveInstalledHelperPathSync } from '../features/computer-use/supervisor.ts';
import { listInstalledApps, listInstalledMacApps, findInstalledMacApp, listInstalledWindowsApps, findInstalledLinuxApp, findInstalledWindowsApp, listInstalledLinuxApps } from '../features/computer-use/installed.ts';
import { createComputah } from '../index.ts';
import { installOptionsWithLaunch, parseCliArgs, resolveInstallLaunch } from './computer-use-mcp-cli.ts';
import { COMPUTER_MCP_INSTRUCTIONS, createComputerMcpServer, isAppPermitted, matchesAllowedApp, type ComputerMcpServer } from './computer-use-mcp.ts';
import {
  applyInstallConfig,
  applyUninstallConfig,
  renderInstallInstructions,
  resolvePortableNodePath,
  type InstallOptions,
} from './install-client.ts';

const execFileAsync = promisify(execFile);
const CLI = fileURLToPath(new URL('./computer-use-mcp-cli.ts', import.meta.url));

const openApp = (id: string, name = id): AppInfo => ({ id, name, signer: 'Test', running: true });
const openWindow = (id: number, title: string): AppWindow => ({ id, title, focused: true, minimized: false });
const CONFIRMED = { effect: 'confirmed' as const, evidence: { kind: 'value_readback' as const, detail: 'fixture' } };

/** Grants permissions and accepts every action; each test overrides what it observes. */
const fakeDriver = (over: Partial<Driver['Service']>) => Layer.succeed(Driver, {
  kind: 'memory',
  permissions: () => Effect.succeed({ accessibility: 'granted', screen: 'granted' }),
  apps: () => Effect.succeed([]),
  windows: () => Effect.succeed([]),
  open: () => Effect.void,
  read: () => Effect.succeed({ title: '', nodes: [] }),
  act: () => Effect.succeed({ effect: 'unverifiable', summary: 'dispatched' }),
  screenshot: () => Effect.succeed({ data: 'AA==', mimeType: 'image/png', width: 1, height: 1 }),
  ...over,
});

async function startServer(t: TestContext, options: Parameters<typeof createComputerMcpServer>[0]) {
  const server = await createComputerMcpServer(options);
  t.after(() => server.close());
  return server;
}

async function startEval(t: TestContext, options: Parameters<typeof createComputah>[0]) {
  const cu = await createComputah(options);
  t.after(() => cu.close());
  return cu;
}

async function startRepl(server: ComputerMcpServer) {
  await Effect.runPromise(handle(server.target, 'n', 'initialize', {}, 1));
  return async (code: string) => {
    const reply = await Effect.runPromise(handle(server.target, 'n', 'tools/call', { name: 'repl', arguments: { code } }, 2)) as
      { content?: { text?: string }[]; isError?: boolean };
    return { text: reply.content?.[0]?.text ?? '', all: JSON.stringify(reply), isError: reply.isError ?? false };
  };
}

const structured = (args: Json) => `return await __computerStructured(${JSON.stringify(args)}).then(r => r.text);`;

/** Serves HTTP while `use` runs, then closes the listener. */
const withHttp = (server: ComputerMcpServer, options: Parameters<ComputerMcpServer['serveHttp']>[0], use: (at: { url: string; token: string }) => Promise<void>) =>
  Effect.runPromise(Effect.scoped(server.serveHttp(options).pipe(Effect.flatMap(at => Effect.promise(() => use(at))))));

function tempDir(t: TestContext) {
  const dir = mkdtempSync(join(tmpdir(), 'computah-test-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  return dir;
}

test('matchesAllowedApp enforces exact cross-OS app scoping and never matches WatcherApp by substring', () => {
  const rows: [boolean, string, string, string[] | undefined][] = [
    [true, 'com.example.sampleapp', 'SampleApp', undefined],
    [false, 'com.example.sampleapp', 'SampleApp', []],
    [true, 'com.example.sampleapp', 'SampleApp', ['SampleApp']],
    [true, 'SampleApp.exe', 'SampleApp', ['SampleApp']],
    [false, 'com.example.watcher', 'WatcherApp', ['SampleApp']],
    [false, 'com.example.watcher', 'BackgroundMonitor', ['SampleApp']],
    [true, 'sheetpad.bin', 'SheetPad', ['electron', 'sheetpad.bin']],
    [true, 'chrome.exe', 'Chromium Browser', ['electron', 'chrome']],
    [true, 'org.chromium.browser', 'Chromium Browser', ['CaseTracker', 'Chromium Browser']],
    [false, 'com.apple.finder', 'Finder', ['SampleApp']],
    // Hyphen/space variants and Linux `-browser` suffixes match without admitting generic-runtime spoofs.
    [true, 'soffice.bin', 'libreoffice-calc', ['LibreOffice Calc']],
    [true, 'chromium-browser', 'Chromium Web Browser', ['Chromium']],
    [false, 'python3#42', 'LibreOffice Calc', ['LibreOffice Calc']],
  ];
  for (const [want, id, name, allowed] of rows) assert.equal(matchesAllowedApp({ id, name }, allowed), want, `${id} in ${allowed}`);
  const permitted: [boolean, string, string, string[] | undefined, string[] | undefined][] = [
    // Multi-instance #<pid> and "Name — title" disambiguators never bypass --deny-app.
    [false, 'com.apple.calculator#1234', 'Calculator — Basic', undefined, ['Calculator']],
    [false, 'com.apple.calculator#5678', 'Calculator — Scientific', undefined, ['Calculator']],
    [false, 'electron.exe#4200', 'Secret Console', undefined, ['electron']],
    // Untrusted window titles on generic runtime hosts cannot spoof an --app allowlist.
    [false, 'org.python.python#999', 'Calculator', ['Calculator'], undefined],
    [false, 'electron.exe#44', 'SampleApp', ['SampleApp'], undefined],
    // Explicit generic runtime ID still matches its own allowlist entry.
    [true, 'electron.exe#44', 'Workspace', ['electron.exe'], undefined],
  ];
  for (const [want, id, name, allowed, denied] of permitted) assert.equal(isAppPermitted({ id, name }, allowed, denied), want, id);
});

test('parseCliArgs parses transports, apps, eval, install, remote helpers, and env unions; rejects unknown args', () => {
  const envKeys = ['COMPUTAH_ALLOWED_APPS', 'COMPUTAH_DENY_APPS', 'COMPUTAH_ALLOW_HOST_APP', 'COMPUTAH_BIN', 'COMPUTAH_SCRUB_CARDS'];
  const saved = Object.fromEntries(envKeys.map((k) => [k, process.env[k]]));
  for (const k of envKeys) delete process.env[k];
  try {
    assert.deepEqual(parseCliArgs(['--app', 'SampleApp', '--app', 'SheetPad', '--helper', '/opt/computah']), {
      transport: 'stdio',
      allowedApps: ['SampleApp', 'SheetPad'],
      helperPath: '/opt/computah',
      printManifest: false,
      doctor: false,
    });
    assert.deepEqual(parseCliArgs(['--http', '--print-manifest', '--doctor']), {
      transport: 'http',
      printManifest: true,
      doctor: true,
    });
    const rows: [string[], Record<string, unknown>][] = [
      [['eval', 'return 42;', '--json', '--deny-app', 'Mail', '--scrub-cards'], { evalCode: 'return 42;', json: true, deniedApps: ['Mail'], scrubCards: true }],
      [['uninstall', 'antigravity'], { uninstallClient: 'antigravity' }],
      [
        ['--http', '--port', '4318', '--token-file', '/tmp/tok', '--helper-ssh', 'user@box', '--remote-bin', '/opt/computah'],
        { transport: 'http', httpPort: 4318, tokenFile: '/tmp/tok', helperPath: 'ssh', helperArgs: ['-T', '-o', 'BatchMode=yes', '--', 'user@box', '/opt/computah'] },
      ],
      [['eval', '--json'], { evalStdin: true, evalCode: undefined, json: true }],
      [['eval', '--app', 'Calculator', '--deny-app', 'Mail', '--scrub-cards', '--json'], { evalStdin: true, allowedApps: ['Calculator'], deniedApps: ['Mail'], scrubCards: true, json: true }],
      [['eval', '--app', 'Calculator', 'return await computer.listApps();'], { evalCode: 'return await computer.listApps();', evalStdin: undefined, allowedApps: ['Calculator'] }],
      [['eval', 'return 1 + 1;', '--app', 'Calculator', '--json'], { evalCode: 'return 1 + 1;', evalStdin: undefined, allowedApps: ['Calculator'], json: true }],
      [['eval', '--json', '--', '-1 + 2'], { evalCode: '-1 + 2', json: true }],
      [['eval', '--json', '-f', 'script.js'], { evalFile: 'script.js', evalStdin: undefined, json: true }],
      [['--allow-host-app'], { allowHostApp: true }],
    ];
    for (const [args, want] of rows) {
      const got = parseCliArgs(args) as unknown as Record<string, unknown>;
      for (const [key, value] of Object.entries(want)) assert.deepEqual(got[key], value, `${args.join(' ')} → ${key}`);
    }
    for (const bad of [['--unknown-flag'], ['eval', '--unknown-flag'], ['eval', 'return 1;', 'extra'], ['eval', '-f', 'a.js', 'return 1;']]) {
      assert.throws(() => parseCliArgs(bad), /Unknown argument/, bad.join(' '));
    }
    assert.throws(() => parseCliArgs(['--transport', 'ws']), /Invalid --transport/);

    process.env.COMPUTAH_DENY_APPS = 'Safari,Mail';
    const union = parseCliArgs(['--deny-app', 'Notes', '--deny-app', 'Safari']);
    assert.deepEqual(union.deniedApps, ['Safari', 'Mail', 'Notes']);
    assert.equal(union.allowHostApp, undefined);
  } finally {
    for (const k of envKeys) {
      if (saved[k] === undefined) delete process.env[k];
      else process.env[k] = saved[k];
    }
  }
});

const MCP_INPUT_LIMIT = 16 * 1024 * 1024;
// These clients never send EOF, so any reply proves the server did not wait for it; the guard only turns a hang into a
// failure. Windows completes the client's 16 MiB of writes at once, so the guard spans the server's whole read, and
// a freshly restored CI VM can run 30x slower than a warm one.
const NO_EOF_HANG_MS = 15_000;

test('MCP HTTP rejects oversized declared and streamed bodies before EOF', async (t) => {
  const server = await startServer(t, { allowedApps: [] });
  await withHttp(server, undefined, async ({ url, token }) => {
    const post = (headers: Record<string, string | number>, send: (req: ReturnType<typeof request>) => void) =>
      new Promise<number | undefined>((resolve, reject) => {
        const req = request(url, { method: 'POST', headers: { authorization: `Bearer ${token}`, ...headers } }, (res) => {
          res.resume();
          res.on('end', () => { req.destroy(); resolve(res.statusCode); });
        });
        req.on('error', reject);
        req.setTimeout(NO_EOF_HANG_MS, () => req.destroy(new Error('No response before request EOF')));
        send(req);
      });
    assert.equal(await post({ 'content-length': MCP_INPUT_LIMIT + 1 }, (req) => req.flushHeaders()), 413);
    assert.equal(await post({ 'transfer-encoding': 'chunked' }, sendOverLimit), 413);
  });
});

function sendOverLimit(to: Writable) {
  const chunk = Buffer.alloc(1024 * 1024, 0x20);
  for (let i = 0; i < 16; i++) to.write(chunk);
  to.write('x');
}

/** Serves stdio to a client that never sends EOF; the transport has to stop on its own. */
async function serveWithoutEof(t: TestContext, output: Writable, send: (input: Writable) => void) {
  const server = await startServer(t, { allowedApps: [] });
  const input = new PassThrough();
  const abort = new AbortController();
  const deadline = setTimeout(() => abort.abort(), NO_EOF_HANG_MS);
  t.after(() => clearTimeout(deadline));
  const serving = server.serveStdio({ input, output, signal: abort.signal });
  send(input);
  await serving;
  assert.equal(abort.signal.aborted, false, 'transport should stop without an external abort');
}

for (const code of ['EPIPE', 'ERR_STREAM_DESTROYED']) {
  test(`MCP stdio stops on a ${code} write error without waiting for stdin EOF`, async (t) => {
    const output = new Writable({
      write(_chunk, _encoding, done) { done(Object.assign(new Error('test client closed stdout'), { code })); },
    });
    await serveWithoutEof(t, output, input => input.write('{"jsonrpc":"2.0","id":1,"method":"initialize"}\n'));
  });
}

test('MCP stdio refuses an over-limit unterminated line without waiting for stdin EOF', async (t) => {
  const output = new PassThrough();
  let response = '';
  output.on('data', (chunk: Buffer) => { response += chunk.toString('utf8'); });
  await serveWithoutEof(t, output, sendOverLimit);
  assert.match(response, /"id":null,"error":\{.*"message":"[^"]*(?:limit|too large)/i);
});

test('Linux doctor reports an unavailable accessibility bus as a setup failure', async (t) => {
  const helper = fileURLToPath(new URL('../../../target/release/computah', import.meta.url));
  if (process.platform !== 'linux' || !existsSync(helper)) return t.skip('requires the Linux driver');
  await assert.rejects(execFileAsync(process.execPath, [CLI, 'doctor', '--json', '--helper', helper], {
    env: { ...process.env, DBUS_SESSION_BUS_ADDRESS: 'unix:path=/dev/null' },
  }), (error: { code: number; stdout: string }) => {
    const report = JSON.parse(error.stdout);
    return error.code === 1 && report.ok === false && report.nextSteps.some((step: string) => step.includes('AT-SPI'));
  });
});

/** Sends one initialize to a CLI process that never gets EOF, and reports how it exits. */
async function cliExit(t: TestContext, nodeArgs: string[], stdout: 'read' | 'close') {
  const child = spawn(process.execPath, [...nodeArgs, CLI, '--stdio'], { stdio: ['pipe', 'pipe', 'pipe'] });
  t.after(() => { if (child.exitCode === null && child.signalCode === null) child.kill(); });
  const closed = once(child, 'close', { signal: AbortSignal.timeout(5_000) });
  let stderr = '';
  child.stderr.on('data', (chunk: Buffer) => { stderr += chunk.toString('utf8'); });
  if (stdout === 'read') child.stdout.resume();
  else child.stdout.destroy();
  child.stdin.write('{"jsonrpc":"2.0","id":1,"method":"initialize"}\n');
  return { exit: await closed, stderr };
}

test('standalone MCP exits quietly when the client closes stdout before a reply', async (t) => {
  const { exit, stderr } = await cliExit(t, [], 'close');
  assert.deepEqual(exit, [0, null], stderr);
  assert.doesNotMatch(stderr, /EPIPE|uncaught/i);
});

test('standalone MCP handles an unexpected rejection without logging its payload', async (t) => {
  const marker = 'test-private-rejection-payload';
  const preload = `data:text/javascript,${encodeURIComponent(`
    const write = process.stdout.write;
    process.stdout.write = function (...args) {
      process.stdout.write = write;
      void Promise.reject(new Error(${JSON.stringify(marker)}));
      return write.apply(this, args);
    };
  `)}`;
  const { exit, stderr } = await cliExit(t, ['--import', preload], 'read');
  assert.deepEqual(exit, [1, null], stderr);
  assert.match(stderr, /unexpected rejection, shutting down/);
  assert.equal(stderr.includes(marker), false);
});

test('MCP computer-use adapter: serveStdio exposes only repl, forwards screenshot images, and enforces allowed_apps', async (t) => {
  const touchedApps: string[] = [];
  const actions: string[] = [];
  const png = Buffer.from('fake-png-image-bytes').toString('base64');
  const tree: Tree = {
    title: 'SampleApp Workspace Form',
    nodes: [
      { id: '1', role: 'AXTextField', label: 'Full name', value: '', depth: 0, verbs: ['type', 'click'] },
      { id: '2', role: 'AXButton', label: 'Submit', depth: 0, verbs: ['click'] },
    ],
  };
  const server = await startServer(t, {
    driver: fakeDriver({
      apps: () => Effect.succeed([openApp('com.example.sampleapp', 'SampleApp'), openApp('com.example.watcher', 'WatcherApp'),
        openApp('com.1password.1password', '1Password'), openApp('com.apple.finder', 'Finder')]),
      open: app => Effect.sync(() => { touchedApps.push(`open:${app}`); }),
      read: app => Effect.sync(() => { touchedApps.push(`read:${app}`); return tree; }),
      act: (app, step) => Effect.sync(() => { actions.push(`${app}:${step.verb}:${step.node}`); return CONFIRMED; }),
      screenshot: () => Effect.succeed({ data: png, mimeType: 'image/png', width: 800, height: 600, tree }),
    }),
    allowedApps: ['SampleApp'],
    findInstalled: async () => ({ id: 'com.apple.Terminal', name: 'Terminal', signer: 'Apple', running: false }),
  });

  // Full stdio JSON-RPC framing through agent-mcp.ts serveStdio().
  const input = new PassThrough();
  const output = new PassThrough();
  const lines = createInterface({ input: output });
  t.after(() => lines.close());
  const replies = lines[Symbol.asyncIterator]();
  const serving = server.serveStdio({ input, output });
  let id = 0;
  const send = async (method: string, params: object = {}) => {
    input.write(`${JSON.stringify({ jsonrpc: '2.0', id: ++id, method, params })}\n`);
    const reply = await replies.next();
    assert.ok(!reply.done);
    const message = JSON.parse(reply.value);
    assert.equal(message.id, id);
    return message;
  };
  const repl = async (code: string) => (await send('tools/call', { name: 'repl', arguments: { code, title: 'Fill form' } })).result;

  const init = await send('initialize');
  assert.equal(init.result.instructions, COMPUTER_MCP_INSTRUCTIONS);
  assert.deepEqual(init.result.capabilities, { tools: {} });
  // A notification gets no reply: the next reply still answers the next request.
  input.write('{"jsonrpc":"2.0","method":"notifications/initialized"}\n');
  assert.deepEqual((await send('resources/list')).result.resources, []);
  assert.equal((await send('resources/read', { uri: 'computah://state/task' })).error.code, -32002);
  assert.deepEqual((await send('tools/list')).result.tools.map((tool: { name: string }) => tool.name), ['repl']);

  const listed = (await repl('return await computer.listApps();')).content[0].text;
  assert.match(listed, /SampleApp/);
  assert.doesNotMatch(listed, /WatcherApp|1Password|Finder/);
  for (const forbidden of ['WatcherApp', 'com.example.watcher', '1Password', 'Terminal']) {
    assert.equal((await repl(`return await computer.read(${JSON.stringify(forbidden)});`)).isError, true, `${forbidden} must be refused`);
  }
  assert.deepEqual(touchedApps, [], 'disallowed apps must never reach underlying driver');

  // Allowed app: full and bare ref clicks succeed unattended. (Password and lock-chord refusals are
  // native: security_and_wire.rs; the TS mapping: engine.test `native refusals carry their block and code`.)
  const readText = (await repl('return await computer.getApp("SampleApp").read();')).content[0].text;
  const submitRef = /\[(@[0-9a-f]+:e2)\]/.exec(readText)?.[1];
  assert.ok(submitRef && /\[@[0-9a-f]+:e1\]/.test(readText), `expected refs in read output:\n${readText}`);
  for (const click of [`computer.click("${submitRef}")`, 'computer.getApp("SampleApp").click("e2")']) {
    const clicked = await repl(`return await ${click};`);
    assert.equal(clicked.isError, false, clicked.content[0].text);
  }
  assert.deepEqual(actions, Array(2).fill('com.example.sampleapp:click:2'));

  const shot = (await repl('return await computer.getApp("SampleApp").screenshot();')).content;
  assert.equal(shot[0].type, 'text');
  assert.deepEqual(shot[1], { type: 'image', data: png, mimeType: 'image/png' });

  // Unknown tools (including removed standalone `computer` and `browser`) fail closed.
  for (const name of ['computer', 'browser']) {
    assert.equal((await send('tools/call', { name, arguments: { action: 'apps' } })).result.isError, true);
  }

  input.end();
  await serving;
});

test('--print-manifest matches the live server and tells agents the rules they need', async (t) => {
  const { stdout } = await execFileAsync(process.execPath, [CLI, '--print-manifest']);
  const printed = JSON.parse(stdout) as { instructions: string; tools: { name: string; description: string }[] };
  assert.deepEqual(printed.tools.map((tool) => tool.name), ['repl']);
  const { description } = printed.tools[0]!;
  assert.ok(description.length < 1300);
  for (const rule of [/mode\?:"keys"\|"value"/, /select\(ref, ?option\).*dropdown/, /read.*windowId.*first/i, /one match/, /persist between calls/i]) {
    assert.match(description, rule);
  }
  const told = `${printed.instructions}\n${description}`;
  for (const rule of [/await app\.find\(/, /document.*getApp\(.*windowId/, /after sav.*re-?read.*reselect.*persist.*writ/i, /app\.wait\(ms\).*full time/i]) {
    assert.match(told, rule);
  }
  const skill = readFileSync(new URL('../../../SKILL.md', import.meta.url), 'utf8');
  assert.match(skill, /full ref.*@\d+:e\d+/i);
  assert.doesNotMatch(skill, /computer_screenshot|computer_click/);
  assert.doesNotMatch(told + skill, /computer\.wait/);

  const server = await startServer(t, { driver: fakeDriver({}) });
  const live = async (method: string) => await Effect.runPromise(handle(server.target, 'n', method, {}, 1)) as { instructions: string; tools: unknown };
  assert.equal(printed.instructions, (await live('initialize')).instructions);
  assert.deepEqual(printed.tools, (await live('tools/list')).tools);
});

test('a dependent batch stops on uncertain delivery and reads the attempted window', async (t) => {
  const trace: string[] = [];
  const makeTree = (windowId: Tree['windowId'] = 17): Tree => ({
    title: windowId === 42 ? 'Requested document' : 'Other document', windowId,
    nodes: ['Prepare', 'Advance'].map((label, index) => ({ id: String(index + 1), role: 'AXButton', label, depth: 0, verbs: ['click'] })),
  });
  const repl = await startRepl(await startServer(t, {
    allowedApps: ['local.fixture'],
    driver: fakeDriver({
      apps: () => Effect.succeed([openApp('local.fixture', 'Fixture')]),
      windows: () => Effect.succeed([17, 42].map(id => ({ ...openWindow(id, makeTree(id).title), focused: id === 17 }))),
      read: (_app, _surface, meta) => { trace.push(`read:${meta?.windowId ?? 'default'}`); return Effect.succeed(makeTree(meta?.windowId)); },
      act: (_app, step) => {
        trace.push(`click:${step.node}`);
        return Effect.succeed({ effect: 'partial', delivered_count: 1, summary: 'the GUI did not confirm the effect' });
      },
    }),
  }));
  const state = await repl('return await computer.read("local.fixture", { windowId: 42 });');
  const refs = [...state.text.matchAll(/\[(@[0-9a-f]+:e[12])\]/g)].map((m) => m[1]!);
  assert.equal(refs.length, 2, state.text);
  trace.length = 0;
  const batch = await repl(`return await computer.batch("local.fixture", ${JSON.stringify(refs.map((ref) => ({ action: 'click', ref })))});`);
  assert.deepEqual(trace, ['click:1', 'read:42']);
  assert.match(batch.text, /partial/i);
  assert.match(batch.text, /Requested document/);
  assert.doesNotMatch(batch.text, /did 2 of 2/i);
});

test('an allowed app exposes its windows and can capture the explicitly selected one', async (t) => {
  const repl = await startRepl(await startServer(t, {
    allowedApps: ['Fixture', 'workbook', 'private'],
    deniedApps: ['private'],
    listInstalled: async () => ['fixture', 'workbook', 'private', 'other'].map((id) => ({ id, name: id, running: false, signer: '' })),
    findInstalled: async () => undefined,
    driver: fakeDriver({
      apps: () => Effect.succeed([openApp('fixture', 'Fixture'), openApp('excluded', 'Excluded')]),
      windows: (app) => Effect.sync(() => {
        assert.equal(app, 'fixture');
        return [{ ...openWindow(42, 'Requested document'), bounds: { x: -10.4, y: 0, width: 800, height: 600 } }];
      }),
      read: () => Effect.die('unexpected read'),
      act: () => Effect.die('unexpected act'),
      screenshot: (_app, meta) => Effect.sync(() => {
        assert.equal(meta?.windowId, 42);
        return { data: 'AA==', mimeType: 'image/png', width: 10, height: 10, tree: { title: 'Requested document', windowId: 42, nodes: [] } };
      }),
    }),
  }));
  const list = async (args: string) => (await repl(`return (await computer.listApps(${args})).map(app => app.id + ':' + app.running).join(',');`)).text;
  assert.equal(await list(''), 'fixture:true');
  assert.equal(await list('{ installed: true }'), 'fixture:true,workbook:false');
  assert.match((await repl('console.log(await computer.getApp("Fixture").listWindows())')).text, /Requested document/);
  const windows = await repl('return await computer.getApp("Fixture").listWindows();');
  assert.deepEqual(JSON.parse(windows.text), [{ ...openWindow(42, 'Requested document'), bounds: { x: -10, y: 0, width: 800, height: 600 } }]);
  const denied = await repl('return await computer.getApp("Excluded").listWindows();');
  assert.match(denied.all, /Excluded is off limits/);
  assert.doesNotMatch(denied.all, /No app matches|computah-error/);
  const deniedCode = await repl('try { await computer.getApp("Excluded").listWindows(); } catch (e) { return `${e.code}:${e.refusal}`; }');
  assert.equal(deniedCode.text, 'blocked:blocked_app');
  const typo = await repl('return await computer.getApp("Exclded").listWindows();');
  assert.match(typo.all, /No app matches/);
  assert.match(typo.all, /fixture/);
  assert.doesNotMatch(typo.all, /Excluded|excluded/);
  assert.match((await repl('return await computer.getApp("Fixture").screenshot({ windowId: 42 });')).all, /Requested document/);
});

test('repeated observations in one app preserve the latest ref in another app', async (t) => {
  const [amber, cobalt, sibling] = ['amber-editor.exe#34', 'org.example.cobalt', 'other.exe#35'] as const;
  const acted: string[] = [];
  const repl = await startRepl(await startServer(t, {
    allowedApps: [amber, cobalt, sibling],
    driver: fakeDriver({
      apps: () => Effect.succeed([openApp(amber, 'Amber'), openApp(cobalt, 'Cobalt'), openApp(sibling, 'Amber')]),
      read: () => Effect.succeed({ title: 'Document', nodes: [{ id: '1', role: 'AXButton', label: 'Mark', depth: 0, verbs: ['click'] }] }),
      act: (app) => Effect.sync(() => { acted.push(app); return CONFIRMED; }),
    }),
  }));
  const ref = /(@[a-f0-9]+:e1)/.exec((await repl(`return await computer.read('${amber}');`)).text)?.[1];
  assert(ref);
  for (let i = 0; i < 5; i++) await repl(`return await computer.read('${cobalt}');`);
  await repl(`return await computer.click('${ref}');`);
  assert.deepEqual(acted, [amber]);
  for (const receiver of ['Cobalt', 'Amber', sibling]) {
    const mixed = await repl(`return await computer.getApp('${receiver}').click('${ref}');`);
    assert.deepEqual(acted, [amber], 'a different or ambiguous app must not affect Amber');
    assert.equal(mixed.isError, true);
  }
  for (const receiver of [amber, 'amber editor']) await repl(`return await computer.getApp('${receiver}').click('${ref}');`);
  assert.deepEqual(acted, [amber, amber, amber]);
});

test('native wire observation coverage and uncertain delivery survive the MCP boundary', async (t) => {
  const app = 'org.example.office-fixture';
  const wideId = '14430090400399803774';
  const helper = new HelperSupervisor({
    command: process.execPath,
    requestTimeoutMs: 1500,
    args: [
      '-e',
      `
      const { createInterface } = require('node:readline');
      const node = (id, label, value = '') => ({element_id:id,element_token:'token-'+id,role:'AXButton',label,value,depth:1,verbs:['click']});
      let seq = 0, applied = 0;
      (async () => { for await (const line of createInterface({input:process.stdin})) {
        const {request_id,method,params:p} = JSON.parse(line);
        const reply = result => process.stdout.write(JSON.stringify({request_id,type:'result',ok:true,result})+'\\n');
        if (method === 'apps') reply([{name:'Office fixture',app_id:'${app}',pid:42,running:true,active:true}]);
        else if (method === 'status') reply({permissions:{accessibility_trusted:true,screen_recording_trusted:true}});
        else if (method === 'start') reply({lease_id:'fixture-lease',generation:1,window_id:41});
        else if (method === 'windows') reply([{window_id:'${wideId}',title:'AT-SPI document',selectable:true}]);
        else if (method === 'act') {
          if (!p.tool_call_id) process.exit(2);
          if (applied > 0) {
            applied++;
            reply({effect:'unverifiable', delivery_uncertain:true, reason:'Selection not verified'});
            continue;
          }
          await new Promise(r => setTimeout(r, 1750));
          applied++;
          reply({effect:'confirmed',evidence:[{kind:'value_readback',observed:'applied'}]});
        } else if (method === 'observe') {
          const id = p.window_id ?? 41, dense = id === 99, huge = id === 100;
          const elements = dense
            ? Array.from({length:1200}, (_,i) => node(i+1,'Fixture row '+(i+1)+' '+'X'.repeat(80),'Text '+'Y'.repeat(85)))
            : huge ? Array.from({length:1200}, (_,i) => node(i+1,'Fixture row '+(i+1)+' '+'日本語'.repeat(35)))
            : p.surface === 'sheet' ? [node(1,'Receipt is ready')] : [node(1,'Mark item'),node(2,'Mark count '+applied)];
          reply({window_id:id,title:id === '${wideId}' ? 'AT-SPI document' : dense ? 'Dense fixture' : 'Office fixture',
            lease_id:'fixture-lease',generation:1,snapshot_id:'snap-'+(++seq),shown_nodes:dense ? 1 : elements.length,
            output_mode:p.query ? 'query_projection' : 'full',
            ...(p.query ? {tree_markdown:'  [2] Mark count '+applied} : {}),
            truncated:dense,traversal_complete:!dense,elements});
        } else reply({ok:true});
      } })();
    `,
    ],
  });
  const repl = await startRepl(await startServer(t, { allowedApps: [app], supervisor: helper }));
  const run = (action: string, args: Record<string, Json> = {}) => repl(structured({ action, app, ...args }));
  assert.match((await run('windows')).text, new RegExp(wideId));
  assert.match((await run('read', { windowId: wideId })).text, /AT-SPI document/);
  assert.match((await run('wait', { surface: 'sheet', text: 'Receipt is ready', timeoutMs: 300 })).text, /^Found/);
  assert.equal(
    (await run('wait', { surface: 'sheet', text: 'Receipt is ready', state: 'absent', timeoutMs: 250 })).isError,
    true,
  );
  const unobserved = await run('wait', { windowId: 99, text: 'Unobserved', state: 'absent', timeoutMs: 250, readback: 'full' });
  assert.equal(unobserved.isError, true);
  assert.match(unobserved.text, /incomplete/i);
  const dense = await run('read', { windowId: 99 });
  assert.match(dense.text, /Fixture row 1 /);
  assert.doesNotMatch(dense.text, /Fixture row 2 /);
  assert.match(dense.text, /Tree incomplete/);
  const huge = await run('read', { windowId: 100 });
  assert(Buffer.byteLength(huge.text) <= 32_768);
  assert.match(huge.text, /Tree incomplete/);
  const projected = await run('read', { query: 'Mark count' });
  assert.match(projected.text, /:e2\] Mark count 0/);
  assert.doesNotMatch(projected.text, /Mark item/);

  const state = await run('wait', { windowId: 41, text: 'Mark item', readback: 'full', timeoutMs: 500 });
  assert.match(state.text, /Mark count 0/);
  const ref = /\[(@[a-f0-9]+:e1)\]/.exec(state.text)?.[1];
  assert(ref, state.text);
  const wrongWindow = await run('click', { ref, windowId: 99 });
  assert.equal(wrongWindow.isError, true);
  assert.match(wrongWindow.text, /does not belong to the specified window/);
  const wrongApp = await run('click', { ref, app: 'Other fixture' });
  assert.equal(wrongApp.isError, true);
  assert.match(wrongApp.text, /does not belong to the specified app/);
  const click = await run('batch', { windowId: '41', steps: [{ action: 'click', ref }, { action: 'click', ref }] });
  assert.equal(click.isError, true);
  assert.match(click.text, /unverifiable|may have taken effect/i);
  const refreshed = await run('read');
  assert.match(refreshed.text, /Mark count 1/);
  const next = /\[(@[a-f0-9]+:e1)\]/.exec(refreshed.text)?.[1];
  assert(next);
  const selection = await run('batch', { steps: Array(2).fill({ action: 'click', ref: next }) });
  assert.equal(selection.isError, true, selection.text);
  assert.match(selection.text, /Selection not verified/);
  assert.match((await run('read')).text, /Mark count 2/);
  assert(helper.activeLeases().length > 0);
  assert.match((await run('stop')).text, /release/i);
  assert.equal(helper.activeLeases().length, 0);
});

test('an action verifies a scoped outcome with its readback and never repeats input', async (t) => {
  const app = 'org.example.document-fixture';
  const saved = { kind: 'text', text: 'Saved', timeoutMs: 0 };
  const cases: [name: string, expect: Json, mode: string, result: RegExp, reads: number, error: boolean][] = [
    ['immediate match reuses the one readback', { kind: 'text', text: 'Saved' }, 'instant', /Expected state observed.*unverifiable/i, 1, false],
    ['delayed match polls but never repeats the click', { ...saved, timeoutMs: 500 }, 'delayed', /Expected state observed/i, 2, false],
    ['native confirmation does not satisfy a contrary expectation', saved, 'confirmed', /Expected state not observed.*native effect: confirmed/i, 1, true],
    ['refusal cannot turn preexisting state into action success', saved, 'refused', /fixture refused input/i, 1, true],
    ['absence is verified on a complete observation', { ...saved, text: 'Draft', state: 'absent' }, 'instant', /Expected state observed/i, 1, false],
    ['incomplete negative evidence is unknown', { ...saved, text: 'Draft', state: 'absent' }, 'incomplete', /Could not verify expected state/i, 1, true],
    ['secure values cannot prove a text match', saved, 'hidden', /Expected state not observed/i, 1, true],
    ['checked state uses an exact label and explicit flag', { kind: 'checked', label: 'Auto save', checked: true }, 'instant', /Expected state observed/i, 1, false],
    ['ambiguous labels are unknown', { kind: 'checked', label: 'Auto save', checked: true, timeoutMs: 0 }, 'ambiguous', /Could not verify expected state/i, 1, true],
    ['a different window is never used as proof', saved, 'wrong-window', /Could not verify expected state/i, 1, true],
    ['a changed lease is never used as proof', saved, 'wrong-lease', /Could not verify expected state/i, 1, true],
  ];
  for (const [name, expect, mode, wanted, extraReads, error] of cases) await t.test(name, async (sub) => {
    let actions = 0, reads = 0;
    const repl = await startRepl(await startServer(sub, {
      allowedApps: [app],
      driver: fakeDriver({
        apps: () => Effect.succeed([openApp(app, 'Document Fixture')]),
        screenshot: () => Effect.die('must not capture an image to verify'),
        act: () => Effect.gen(function* () {
          actions++;
          if (mode === 'refused') return yield* new DriverError({ message: 'Fixture refused input' });
          if (mode === 'confirmed') return CONFIRMED;
          return { effect: 'unverifiable' as const, summary: 'native dispatch' };
        }),
        read: (_app, surface, meta) => Effect.sync(() => {
          assert.equal(surface, 'window');
          assert.equal(meta?.windowId, 42);
          reads++;
          const updated = actions > 0 && (mode === 'delayed' ? reads >= 3 : ['instant', 'wrong-window', 'wrong-lease', 'refused'].includes(mode));
          const autoSave = { role: 'AXCheckBox', label: 'Auto save', depth: 0, verbs: [] };
          return {
            title: 'Document',
            windowId: actions && mode === 'wrong-window' ? 17 : 42,
            leaseId: actions && mode === 'wrong-lease' ? 'replacement' : 'test',
            snapshotId: String(reads),
            generation: 1,
            traversalComplete: mode !== 'incomplete',
            nodes: [
              { id: '1', role: 'AXButton', label: 'Save', depth: 0, verbs: ['click'] },
              { id: '2', role: 'AXStaticText', label: updated ? 'Saved' : mode === 'incomplete' ? 'Visible section' : 'Draft', depth: 0, verbs: [] },
              { ...autoSave, id: '3', flags: [updated ? 'checked' : 'unchecked'] },
              ...(mode === 'ambiguous' ? [{ ...autoSave, id: '4', flags: ['checked'] }] : []),
              ...(mode === 'hidden' ? [{ id: '5', role: 'AXTextField', label: 'Secret', depth: 0, secure: true, value: 'Saved', verbs: [] }] : []),
            ],
          };
        }),
      }),
    }));
    const ref = /\[(@[a-f0-9]+:e1)\]/.exec((await repl(structured({ action: 'read', app, windowId: 42 }))).text)?.[1];
    assert(ref);
    const result = await repl(structured({ action: 'click', ref, expect }));
    assert.match(result.text, wanted);
    assert.equal(result.isError, error);
    assert.equal(actions, 1);
    assert.equal(reads - 1, extraReads);
  });
});

test('REPL prelude overloads: scroll, drag, select and point- or ref-target type/press map to the right steps', async (t) => {
  const steps: Step[] = [];
  const tree: Tree = {
    title: 'Document',
    windowId: 12,
    leaseId: 'lease',
    snapshotId: 'snap',
    bounds: { x: -300, y: 140, width: 800, height: 600 },
    scaleX: 0.5,
    scaleY: 0.5,
    imageWidth: 1600,
    imageHeight: 1200,
    nodes: [
      { id: 'scrollpane', role: 'AXScrollArea', label: 'Document', depth: 0, verbs: ['scroll'] },
      { id: 'card1', role: 'AXGroup', label: 'Card 1', depth: 0, verbs: ['click', 'drag'] },
      { id: 'col2', role: 'AXGroup', label: 'Column 2', depth: 0, verbs: ['click', 'drag'] },
      { id: 'cellE2', role: 'AXTextField', label: 'E2', depth: 0, flags: ['settable'], verbs: ['click', 'type'] },
      { id: 'team', role: 'combo_box', label: 'Team', depth: 0, verbs: ['select', 'click'] },
      { id: 'item', role: 'menu_item', label: 'Research', depth: 1, verbs: ['click'] },
    ],
  };
  const repl = await startRepl(await startServer(t, {
    allowedApps: ['org.example.reader'],
    driver: fakeDriver({
      apps: () => Effect.succeed([openApp('org.example.reader', 'Reader')]),
      read: () => Effect.succeed(tree),
      act: (_app, step) => Effect.sync(() => { steps.push(step); return { effect: 'unverifiable', summary: 'dispatched' }; }),
      screenshot: (_app, meta) => Effect.succeed({ data: 'AA==', mimeType: 'image/png', width: 1600, height: 1200,
        tree: { ...tree, windowId: meta?.windowId ?? 12, snapshotId: `shot-${meta?.windowId}` } }),
    }),
  }));
  const run = async (code: string) => {
    steps.length = 0;
    const reply = await repl(code);
    assert.equal(reply.isError, false, reply.text);
  };

  await run(`
    const app = computer.getApp("Reader");
    const { nodes: [pane] } = await app.readNodes({ windowId: 12 });
    await app.scroll("down", 3);
    await app.scroll(pane.ref, "down", 3);
    await app.scroll({ ref: pane.ref }, "up", 5);
    await app.scroll({ x: 400, y: 400 }, "left", 2);
    await app.scroll({ x: 500, y: 500, direction: "right", amount: 7 });
    await app.scroll({ direction: "up", amount: 1 });
    await app.scroll({ x: 400, y: 300 }, { direction: "right", amount: 15 });
    await app.scroll({ x: 400, y: 300 }, { dy: -1500 });
    await app.scroll({ x: 400, y: 300 }, { dy: 600 });
    await app.scroll({ x: 400, y: 300, deltaX: 40 });
    await app.batch([{ action: "scroll", point: { x: 400, y: 300 }, dy: -200 }]);
    const refused = await app.scroll({ x: 400, y: 300 }, { dx: 100, dy: 100 }).then(() => "sent", (e) => e.message);
    if (!/one axis/.test(refused)) throw new Error(refused);
  `);
  assert.deepEqual(
    steps.map(({ value, amount, node, point }) => [value, amount, node ?? point]),
    [
      ['down', 3, { x: 800, y: 600 }],
      ['down', 3, 'scrollpane'],
      ['up', 5, 'scrollpane'],
      ['left', 2, { x: 400, y: 400 }],
      ['right', 7, { x: 500, y: 500 }],
      ['up', 1, { x: 800, y: 600 }],
      ['right', 15, { x: 400, y: 300 }],
      ['up', 15, { x: 400, y: 300 }],
      ['down', 6, { x: 400, y: 300 }],
      ['right', 1, { x: 400, y: 300 }],
      ['up', 2, { x: 400, y: 300 }],
    ],
  );

  await run(`
    const app = computer.getApp("Reader");
    await app.screenshot({ windowId: 12 });
    const { nodes: [, c1, c2] } = await app.readNodes({ windowId: 12 });
    await app.drag(c1.ref, c2.ref);
    await app.drag(c1.ref, { toPoint: { x: 300, y: 200 } });
    await app.drag({ x: 100, y: 120 }, { x: 400, y: 220 });
    await app.drag({ point: { x: 110, y: 130 } }, { x: 410, y: 230 });
    await app.drag({ from: { x: 120, y: 140 }, to: { x: 420, y: 240 } });
    await app.drag({ from: c1.ref, to: c2.ref });
    await computer.drag("Reader", { x: 130, y: 150 }, { x: 430, y: 250 });
  `);
  assert.deepEqual(
    steps.map(({ node, point, toNode, toPoint }) => [node ?? point, toNode ?? toPoint]),
    [
      ['card1', 'col2'],
      ['card1', { x: 300, y: 200 }],
      [{ x: 100, y: 120 }, { x: 400, y: 220 }],
      [{ x: 110, y: 130 }, { x: 410, y: 230 }],
      [{ x: 120, y: 140 }, { x: 420, y: 240 }],
      ['card1', 'col2'],
      [{ x: 130, y: 150 }, { x: 430, y: 250 }],
    ],
  );

  await run(`
    const app = computer.getApp("Reader");
    await app.screenshot({windowId: 12});
    await app.input([{op:"keyDown",key:"space"}, {op:"mouseMove",x:10,y:20}, {op:"mouseDown"},
      {op:"mouseMoveBy",dx:1,dy:5,ms:30}, {op:"mouseUp"}, {op:"keyUp",key:"space"}]);
    await app.dragPath([{x:10,y:20},{x:40,y:50,control:{x:30,y:80},ms:125}], {button:"middle",modifiers:["shift"]});
    await app.gesture({x:200,y:100}, {op:"rotate",degrees:30});
  `);
  assert.deepEqual(steps.map(s => s.verb), ['input','input','input']);
  const wire = pinnedActParams(steps[0]!);
  assert.equal(wire.lease_id, 'lease');
  assert.deepEqual(wire.kind, {action:'input', events:steps[0]?.events});
  assert.deepEqual(steps[0]?.events?.[3], {op:'mouseMoveBy',dx:1,dy:5,ms:30});
  assert.deepEqual(steps[1]?.events, [
    {op:'keyDown',key:'shift'}, {op:'mouseMove',x:10,y:20}, {op:'mouseDown',button:'middle'},
    {op:'mouseMove',x:40,y:50,control:{x:30,y:80},ms:125}, {op:'mouseUp',button:'middle'}, {op:'keyUp',key:'shift'}
  ]);
  assert.deepEqual(steps[2]?.events, [{op:'mouseMove',x:200,y:100},{op:'rotate',degrees:30}]);

  // A point-targeted type/press clicks the point first, then sends the keys.
  await run(`
    const app = computer.getApp("Reader");
    await app.screenshot({ windowId: 12 });
    await app.type({ x: 80, y: 118 }, "E2\\n", { mode: "keys" });
    await app.press({ x: 60, y: 167 }, "Shift+ArrowRight");
    await app.wait({ ms: 50 });
  `);
  assert.deepEqual(
    steps.map(({ verb, point, value, mode }) => [verb, point, value, mode]),
    [
      ['click', { x: 80, y: 118 }, undefined, undefined],
      ['type', undefined, 'E2\n', 'keys'],
      ['click', { x: 60, y: 167 }, undefined, undefined],
      ['press', undefined, 'Shift+ArrowRight', undefined],
    ],
  );
  await run(`
    const reader = computer.getApp('Reader');
    const wide = '14430090400399803774';
    await reader.screenshot({windowId: wide});
    await reader.screenshot({windowId: 12});
    await reader.type({x:80, y:118, windowId:wide}, 'maple');
  `);
  assert.deepEqual(steps.map(step => step.snapshotPin?.snapshotId), Array(2).fill('shot-14430090400399803774'));
  await run(`
    const reader = computer.getApp('Reader');
    await reader.screenshot({windowId: 15});
    await reader.screenshot({windowId: 12});
    await computer.click('Reader', {x:80, y:118, windowId:15});
  `);
  assert.deepEqual(steps.map(step => step.snapshotPin?.snapshotId), ['shot-15']);
  await run(`
    const reader = computer.getApp('Reader');
    await reader.screenshot({ windowId: 12 });
    const { nodes } = await reader.readNodes({ windowId: 12 });
    const e2 = nodes.find(n => n.label === 'E2');
    await reader.click({ x: 80, y: 118 }, { clickCount: 2 });
    await reader.type(e2.ref, 'Alpha\\tBeta\\n');
    await reader.type(e2.ref, 'Single');
  `);
  assert.deepEqual(
    steps.map(({ verb, clicks, node, value, mode }) => [verb, clicks, node, value, mode]),
    [
      ['click', 2, undefined, undefined, undefined],
      ['type', undefined, 'cellE2', 'Alpha\tBeta\n', 'keys'],
      ['type', undefined, 'cellE2', 'Single', undefined],
    ],
  );
  await run(`
    const reader = computer.getApp('Reader');
    await reader.read();
    const [cell] = await reader.find({ label: 'E2' });
    await reader.type({ ref: cell.ref }, 'E1\\n');
    await reader.press({ keys: ['Meta', 'z'] });
    await reader.type('', { mode: 'keys' });
    await reader.type('hello', { mode: 'keys' });
    await reader.type(cell, '');
    const [item] = await reader.find({ role: 'menu_item', label: 'Research' });
    await reader.select(item.ref);
    await reader.select(item.ref, 'Research');
    const teams = await reader.find({ query: 'Team', windowId: 12 });
    if (teams.length !== 1) throw new Error('unexpected find({query}) hits: ' + JSON.stringify(teams));
    await reader.select(teams[0].ref, '');
  `);
  assert.deepEqual(
    steps.map(({ verb, node, value, mode }) => [verb, node, value, mode]),
    [
      ['type', 'cellE2', 'E1\n', 'keys'],
      ['press', undefined, 'Meta+z', undefined],
      // Typing nothing as keystrokes is a no-op, while emptying a settable field still clears it.
      ['type', undefined, 'hello', 'keys'],
      ['type', 'cellE2', '', undefined],
      ['click', 'item', undefined, undefined],
      ['select', 'item', 'Research', undefined],
      ['select', 'team', '', undefined],
    ],
  );
  await run(`
    const reader = computer.getApp('Reader');
    await reader.read();
    try { await reader.type({name:'B2', role:'AXTextArea'}, 'M1200'); } catch {}
    try { await reader.batch([{action:'type',label:'Address',text:'M1200'}]); } catch {}
    const pending = reader.find({name:'Card 1'});
    try { await reader.type(pending, 'M1200'); } catch {}
    await pending;
  `);
  assert.deepEqual(steps, []);
  await run(`
    const reader = computer.getApp('Reader');
    const start = {x:20,y:30,windowId:15}, end = {x:50,y:40,windowId:12};
    try { await reader.click(start, {windowId:12}); } catch {}
    try { await reader.drag(start, end); } catch {}
  `);
  assert.deepEqual(steps, []);
});

test('REPL exposes structured readNodes/find, preserves store() writes when a later line throws, allows computer.read().slice(), and foreground() returns fresh state', async (t) => {
  const runRepl = await startRepl(await startServer(t, {
    allowedApps: ['org.example.calc'],
    driver: fakeDriver({
      apps: () => Effect.succeed([openApp('org.example.calc', 'SheetPad')]),
      windows: () => Effect.succeed([openWindow(12, 'Budget.csv')]),
      read: (_app, surface, meta) => Effect.succeed({
        title: 'Budget.csv',
        windowId: meta?.windowId ?? 12,
        nodes: surface === 'menubar' ? [{ id: '4', role: 'AXMenuItem', label: 'Inspect layout', depth: 0, verbs: ['click'] }] : [
          { id: '1', role: 'AXTextField', label: 'Search Field', value: meta?.windowId === 91 ? 'Other draft' : 'Q1', depth: 0,
            flags: ['settable'], verbs: ['click', 'type'], bounds: { x: 10, y: 10, width: 80, height: 24 } },
          { id: '2', role: 'AXButton', label: 'Save', depth: 0, verbs: ['click'] },
          { id: '3', role: 'AXMenuBar', label: '', depth: 0, verbs: [] },
        ],
      }),
    }),
  }));

  const structured = await runRepl(`
    const calc = computer.getApp("SheetPad");
    const data = await calc.readNodes(undefined, { windowId: 77 });
    const [box] = await calc.find({ role: "AXTextField", label: "Search Field" }, undefined, { windowId: 77 });
    const head = (await computer.read("SheetPad", undefined, { windowId: 77 })).slice(0, 8);
    const fg = await calc.foreground({ windowId: 12 });
    return [data.windowId, data.nodes[0].value, data.nodes[0].bounds?.width, /^@[0-9a-f]+:e1$/.test(box.ref), box.verbs,
      head, fg.includes("Budget.csv") && fg.includes("Search Field")];
  `);
  assert.equal(structured.isError, false, structured.text);
  assert.deepEqual(JSON.parse(structured.text), [77, 'Q1', 80, true, ['click', 'type'], 'SheetPad', true]);
  const scoped = await runRepl(`
    const app = computer.getApp('SheetPad');
    const target = { label: 'Search Field', windowId: 91 };
    return [(await app.find(target, 'window', {disableDiffing:true}))[0].value,
      await app.find(target, {windowId:77}).catch(error => error.message),
      await app.find({...target,surface:'menubar'}, 'window').catch(error => error.message)];
  `);
  assert.match(scoped.text, /Other draft.*Conflicting windowId.*Conflicting surface/s);
  const menus = await runRepl(`
    const app = computer.getApp('SheetPad');
    const command = {role:'AXMenuItem', text:'Inspect layout'};
    return [(await app.find(command))[0].label, (await app.find(command, 'window')).length,
      (await app.find({...command, windowId:12})).length, (await app.find(command.text)).length,
      (await app.find({role:'AXMenuItem', name:/inspect layout/i})).map(node => node.label),
      (await app.find({role:'AXMenuItem', name:/inspect/i}, 'window')).length];
  `);
  assert.equal(menus.isError, false, menus.text);
  assert.deepEqual(JSON.parse(menus.text), ['Inspect layout', 0, 0, 0, ['Inspect layout'], 0]);

  const threw = await runRepl(`
    store("checkpoint", { tab: "Summary", done: true });
    throw new Error("simulated step failure");
  `);
  assert.equal(threw.isError, true);
  assert.match(threw.text, /simulated step failure/);
  assert.deepEqual(JSON.parse((await runRepl('return load("checkpoint");')).text), { tab: 'Summary', done: true });
});

test('install and uninstall round-trip across all clients without disturbing other servers, comments, sub-tables or JSONC', (t) => {
  const home = tempDir(t);
  const cursorPath = join(home, '.cursor', 'mcp.json');
  const codexPath = join(home, '.codex', 'config.toml');
  const opencodePath = join(home, '.config', 'opencode', 'opencode.json');
  for (const path of [cursorPath, codexPath, opencodePath]) mkdirSync(join(path, '..'), { recursive: true });
  const other = { command: 'node', args: ['other.js'] };
  writeFileSync(cursorPath, JSON.stringify({ mcpServers: { other } }, null, 2));
  writeFileSync(codexPath, '[mcp_servers.other]\ncommand = "node"\nargs = ["other.js"]\n');
  for (const client of ['cursor', 'opencode', 'codex', 'antigravity', 'claude-desktop'] as const) {
    assert.match(applyInstallConfig(client, { homeDir: home, entryPath: '/tmp/computah-cli.js', allowedApps: ['Notes'] }), /Updated|Appended/);
    assert.match(applyUninstallConfig(client, { homeDir: home }), /Removed/);
  }
  assert.deepEqual(JSON.parse(readFileSync(cursorPath, 'utf8')).mcpServers, { other });
  const codexAfter = readFileSync(codexPath, 'utf8');
  assert.match(codexAfter, /\[mcp_servers\.other\]/);
  assert.doesNotMatch(codexAfter, /computah/);

  // Codex TOML with comments, quoted headers and sub-tables is backed up and rewritten; opencode JSONC keeps entries.
  writeFileSync(codexPath, `[mcp_servers.other]
command = "other"

[mcp_servers."computah-driver"] # existing comment
command = "old-node"
[mcp_servers."computah-driver".env]
FOO = "bar"
`);
  applyInstallConfig('codex', { homeDir: home, entryPath: '/opt/cli.js', nodePath: '/usr/bin/node' });
  const afterInstall = readFileSync(codexPath, 'utf8');
  assert.ok(existsSync(`${codexPath}.bak`), 'backup file should be created before overwrite');
  assert.equal((afterInstall.match(/\[mcp_servers\.(?:"computah-driver"|computah-driver)\]/g) ?? []).length, 1);
  assert.doesNotMatch(afterInstall, /old-node/);
  assert.match(afterInstall, /FOO = "bar"/);
  assert.match(afterInstall, /\[mcp_servers\.other\]/);
  applyUninstallConfig('codex', { homeDir: home });
  const afterUninstall = readFileSync(codexPath, 'utf8');
  assert.doesNotMatch(afterUninstall, /computah-driver/);
  assert.match(afterUninstall, /\[mcp_servers\.other\]/);

  writeFileSync(opencodePath, `{\n  // user comment\n  "mcp": {\n    "keep": { "type": "local", /* inline */ },\n  },\n}\n`);
  applyInstallConfig('opencode', { homeDir: home, entryPath: '/opt/cli.js', nodePath: '/usr/bin/node' });
  assert.deepEqual(Object.keys(JSON.parse(readFileSync(opencodePath, 'utf8')).mcp), ['keep', 'computah-driver']);
});

test('setFrame({ displayId }) resolves target display visibleBounds (including negative origins); createDisplay forwards hiDpi', async (t) => {
  const frames: unknown[] = [];
  const created: unknown[] = [];
  const display = (id: number, bounds: { x: number; y: number; width: number; height: number }, visibleBounds = bounds) =>
    ({ id, bounds, visibleBounds, scale: 1, isMain: id === 1 });
  const cu = await startEval(t, {
    driver: fakeDriver({
      displays: () => Effect.succeed([
        display(1, { x: 0, y: 0, width: 1800, height: 1169 }, { x: 0, y: 39, width: 1800, height: 1130 }),
        display(5, { x: 843, y: -1440, width: 2560, height: 1440 }),
      ]),
      createDisplay: (opts) => Effect.sync(() => { created.push(opts); return display(99, { x: 3403, y: 0, width: 1, height: 1 }); }),
      apps: () => Effect.succeed([openApp('com.demo.app', 'DemoApp')]),
      windows: () => Effect.succeed([openWindow(7, 'Doc')]),
      read: () => Effect.succeed({ title: 'Doc', windowId: 7, nodes: [] }),
      act: (_app, step) => Effect.sync(() => {
        if (step.verb === 'set_frame') frames.push(step.bounds);
        return CONFIRMED;
      }),
    }),
  });
  const res = await cu.eval(`
    const app = computer.getApp("DemoApp");
    await app.readNodes();
    await app.setFrame({ displayId: 5, x: 40, y: 60, width: 1000, height: 700 });
    await app.setFrame({ displayId: 5, width: 1000, height: 700 });
    await computer.createDisplay({ width: 1600, height: 900, hiDpi: false });
  `);
  assert.equal(res.ok, true, res.text);
  assert.deepEqual(created, [{ width: 1600, height: 900, hiDpi: false }]);
  assert.deepEqual(frames, [
    { x: 883, y: -1380, width: 1000, height: 700 },
    { x: 1623, y: -1070, width: 1000, height: 700 },
  ]);
});

test('HTTP GET /preview/stream requires Bearer auth, streams multipart JPEG, forwards ifChangedHash, and stops on disconnect', async (t) => {
  const seenHashes: (string | undefined)[] = [];
  const secondPoll = Promise.withResolvers<void>();
  const server = await startServer(t, { driver: fakeDriver({ apps: () => Effect.succeed([openApp('com.demo.app', 'DemoApp')]) }) });
  await withHttp(server, {
    previewFrame: async (req) => {
      seenHashes.push(req.ifChangedHash);
      if (seenHashes.length === 1) return { dataUrl: 'data:image/jpeg;base64,/9j/4AAQ', frameHash: 'h1', unchanged: false };
      secondPoll.resolve();
      return { frameHash: 'h1', unchanged: true };
    },
  }, async ({ url, token }) => {
    const streamUrl = url.replace(/\/mcp$/, '/preview/stream?app=DemoApp&fps=5');
    assert.equal((await fetch(streamUrl)).status, 401);

    const ac = new AbortController();
    const res = await fetch(streamUrl, { headers: { authorization: `Bearer ${token}` }, signal: ac.signal });
    assert.equal(res.status, 200);
    assert.ok((res.headers.get('content-type') ?? '').includes('multipart/x-mixed-replace'));
    const reader = res.body!.getReader();
    const text = Buffer.from((await reader.read()).value ?? []).toString('latin1');
    assert.ok(text.includes('--computah-frame'));
    assert.ok(text.includes('Content-Type: image/jpeg'));
    const late = setTimeout(() => secondPoll.reject(new Error('timed out waiting for 2nd preview poll')), 2000);
    await secondPoll.promise;
    clearTimeout(late);
    ac.abort();
    await reader.cancel().catch(() => undefined);
    const atClose = seenHashes.length;
    await new Promise((r) => setTimeout(r, 300));
    assert.ok(seenHashes.length - atClose <= 1, `expected polling to halt on disconnect (before=${atClose}, after=${seenHashes.length})`);
    assert.deepEqual(seenHashes.slice(0, 2), [undefined, 'h1']);
  });
});

test('Linux discovery hides native blocked identities in both desktop IDs and executables', async (t) => {
  const dir = tempDir(t);
  const policy = readFileSync(new URL('../../../crates/computah/src/policy.rs', import.meta.url), 'utf8');
  const write = (id: string, bin: string) => writeFileSync(join(dir, `${id}.desktop`),
    `[Desktop Entry]\nType=Application\nName=Route Planner\nExec=/usr/bin/${bin}\n`);
  write('keepassxc-notes', 'notes');
  for (const table of ['BLOCKED_EXACT', 'BLOCKED_PREFIXES']) {
    const body = policy.split(`const ${table}:`)[1]?.split('];')[0];
    assert.ok(body);
    const entries = [...body.matchAll(/\("([^"]+)",/g)];
    assert.ok(entries.length > 0);
    for (const [index, entry] of entries.entries()) {
      const value = entry[1]!.toUpperCase() + (table === 'BLOCKED_PREFIXES' ? 'sample' : '');
      write(value, 'ordinary');
      write(`alias-${table}-${index}`, value);
    }
  }
  return listInstalledLinuxApps([dir]).then((apps) => assert.deepEqual(apps.map(app => app.id), ['keepassxc-notes']));
});

test('installed lists use real bundles and executable files, retaining ambiguous names for explicit selection', async t => {
  const root = tempDir(t);
  for (const id of ['example.first', 'example.second', 'com.apple.passwords']) {
    const contents = join(root, id + '.app', 'Contents');
    mkdirSync(contents, { recursive: true });
    writeFileSync(join(contents, 'Info.plist'), `<plist><dict><key>CFBundleIdentifier</key><string>${id}</string><key>CFBundleName</key><string>Example</string></dict></plist>`);
  }
  assert.deepEqual((await listInstalledMacApps([root])).map(a => a.id).sort(), ['example.first', 'example.second']);
  assert.equal(await findInstalledMacApp('Example', [root]), undefined);
  assert.equal((await findInstalledMacApp('example.first', [root]))?.name, 'Example');
  writeFileSync(join(root, 'calc.exe'), '');
  mkdirSync(join(root, 'notepad.exe'));
  assert.deepEqual((await listInstalledWindowsApps([root])).map(a => a.id), ['calc.exe']);

  // Regression: Effect.tryPromise passes AbortSignal as arg 0; engine must never forward it into dirs.
  const repl = await startRepl(await startServer(t, { driver: fakeDriver({}), listInstalled: listInstalledApps }));
  const listed = await repl('return Array.isArray(await computer.listApps({ installed: true }));');
  assert.equal(listed.isError, false, listed.text);
  assert.equal(listed.text.trim(), 'true');
});

test('findInstalledLinuxApp (.desktop scan) and findInstalledWindowsApp (.exe/AUMID/name) resolve closed apps cleanly', async (t) => {
  const dir = tempDir(t);
  for (const [file, name, exec, extra] of [
    ['org.mozilla.firefox.desktop', 'Firefox Web Browser', '/usr/bin/firefox %u', 'StartupWMClass=firefox'],
    ['libreoffice-calc-target.desktop.src', 'LibreOffice Calc', 'libreoffice --calc %U', 'StartupWMClass=libreoffice-calc'],
    ['libreoffice-startcenter.desktop', 'LibreOffice', 'libreoffice %U', 'StartupWMClass=libreoffice-startcenter'],
    ['chromium-browser.desktop', 'Chromium Web Browser', '/usr/bin/chromium-browser %U', 'StartupWMClass=chromium-browser'],
    ['hidden-tool.desktop', 'Hidden Tool', '/usr/bin/hidden', 'NoDisplay=true'],
  ] as const) writeFileSync(join(dir, file), `[Desktop Entry]\nType=Application\nName=${name}\nExec=${exec}\n${extra}\n`);
  // Debian/Ubuntu packages install symlinked `.desktop` entries under `/usr/share/applications`.
  symlinkSync(join(dir, 'libreoffice-calc-target.desktop.src'), join(dir, 'libreoffice-calc.desktop'));

  const launchers = await listInstalledLinuxApps([dir]);
  assert.deepEqual(launchers.map((entry) => entry.id).sort(), [
    'chromium-browser', 'libreoffice-calc', 'libreoffice-startcenter', 'org.mozilla.firefox',
  ]);
  assert.ok(launchers.every((entry) => !entry.running && !('execBase' in entry)));
  const closed = (id: string, name: string) => ({ id, name, signer: 'unverified', running: false });
  const firefox = closed('org.mozilla.firefox', 'Firefox Web Browser'), calc = closed('libreoffice-calc', 'LibreOffice Calc');
  for (const [query, want] of [
    ['Firefox Web Browser', firefox], ['firefox', firefox],
    ['LibreOffice Calc', calc], ['libreoffice-calc', calc],
    ['LibreOffice', closed('libreoffice-startcenter', 'LibreOffice')],
    ['Chromium', closed('chromium-browser', 'Chromium Web Browser')],
    ['Hidden Tool', undefined],
  ] as const) assert.deepEqual(await findInstalledLinuxApp(query, [dir]), want, query);

  assert.deepEqual(await findInstalledWindowsApp('Notepad'), closed('notepad.exe', 'Notepad'));
  for (const id of ['mytool.exe', 'Microsoft.WindowsCalculator_8wekyb3d8bbwe!App']) assert.equal((await findInstalledWindowsApp(id))?.id, id);
});

test('install client preserves repeatable --deny-app, --scrub-cards, and avoids Homebrew Cellar node paths', (t) => {
  const home = tempDir(t);
  const brew = join(home, 'brew').replace(/\\/g, '/');
  const stableNode = `${brew}/bin/node`;
  mkdirSync(join(home, 'brew', 'bin'), { recursive: true });
  writeFileSync(stableNode, '');
  const opts = { homeDir: home, entryPath: '/tmp/computah-cli.js', deniedApps: ['System Settings', 'Mail'], scrubCards: true,
    nodePath: `${brew}/Cellar/node/26.13.0_2/bin/node` };

  const rendered = renderInstallInstructions('cursor', { ...opts, allowedApps: ['Calculator'] });
  assert.deepEqual(JSON.parse(rendered.slice(rendered.indexOf('{')))['computah-driver'], {
    command: stableNode,
    args: ['/tmp/computah-cli.js', '--app', 'Calculator', '--deny-app', 'System Settings', '--deny-app', 'Mail', '--scrub-cards'],
  });
  const claude = renderInstallInstructions('claude', opts);
  assert.match(claude, /--deny-app 'System Settings' --deny-app Mail --scrub-cards/);
  assert.ok(claude.includes(stableNode));
  applyInstallConfig('codex', opts);
  const codex = readFileSync(join(home, '.codex', 'config.toml'), 'utf8');
  assert.match(codex, /"--deny-app","System Settings","--deny-app","Mail","--scrub-cards"/);
  assert.ok(codex.includes(JSON.stringify(stableNode)));
});

test('resolvePortableNodePath normalizes Homebrew Cellar and version-manager paths without breaking other binaries', () => {
  const rows: [string, string[] | 'all', string][] = [
    ['/opt/homebrew/Cellar/node/26.13.0_2/bin/node', ['/opt/homebrew/bin/node'], '/opt/homebrew/bin/node'],
    ['/opt/homebrew/Cellar/node/26.13.0_2/bin/node', ['/opt/homebrew/opt/node/bin/node'], '/opt/homebrew/opt/node/bin/node'],
    ['/usr/local/Cellar/node/22.12.0/bin/node', ['/usr/local/bin/node'], '/usr/local/bin/node'],
    ['/opt/homebrew/Cellar/node@22/22.14.0/bin/node', ['/opt/homebrew/bin/node', '/opt/homebrew/opt/node@22/bin/node'], '/opt/homebrew/opt/node@22/bin/node'],
    ['/opt/homebrew/Cellar/node/26.13.0_2/bin/node', [], '/opt/homebrew/Cellar/node/26.13.0_2/bin/node'],
    ['/usr/bin/node', 'all', '/usr/bin/node'],
    // nvm / volta: never pin a version directory.
    ['/Users/alice/.nvm/versions/node/v24.18.0/bin/node', [], 'node'],
    ['/Users/alice/.nvm/versions/node/v24.18.0/bin/node', ['/Users/alice/.nvm/current/bin/node'], '/Users/alice/.nvm/current/bin/node'],
    ['/Users/alice/.volta/tools/image/node/24.1.0/bin/node', ['/Users/alice/.volta/bin/node'], '/Users/alice/.volta/bin/node'],
  ];
  for (const [input, existing, want] of rows) {
    assert.equal(resolvePortableNodePath(input, (p) => existing === 'all' || existing.includes(p)), want, input);
  }
});
test('resolveInstalledHelperPathSync never selects a Node CLI symlink named computah', (t) => {
  const dir = tempDir(t);
  const jsCli = join(dir, 'cli.js');
  writeFileSync(jsCli, '#!/usr/bin/env node\nconsole.log("not native");\n', 'utf8');
  const binDir = join(dir, 'bin');
  mkdirSync(binDir, { recursive: true });
  const shim = join(binDir, 'computah');
  symlinkSync(jsCli, shim);

  const realNative = join(dir, 'repo', 'target', 'release', 'computah');
  mkdirSync(join(dir, 'repo', 'target', 'release'), { recursive: true });
  writeFileSync(realNative, Buffer.from([0xcf, 0xfa, 0xed, 0xfe, 0x00, 0x00]), { mode: 0o755 });

  const resolved = resolveInstalledHelperPathSync({
    homeDir: join(dir, 'home'),
    execPath: join(dir, 'node'),
    scriptPath: shim,
    repoRoot: join(dir, 'repo'),
    platform: 'darwin',
  });
  assert.equal(resolved, realNative);
});

test('MCP HTTP enforces Origin validation, returns 403 for denied preview, and caps concurrent preview streams', async (t) => {
  const server = await startServer(t, { allowedApps: [], allowHostApp: true });
  const hold = Promise.withResolvers<void>();
  await withHttp(server, {
    previewFrame: async (req) => {
      if (req.app === 'DeniedApp') throw new PreviewHttpError(403, 'denied');
      if (!req.ifChangedHash) return { dataUrl: 'data:image/jpeg;base64,/9j/4AAQ', frameHash: 'h1' };
      await hold.promise;
      return { unchanged: true, frameHash: 'h1' };
    },
  }, async ({ url, token }) => {
    const authorization = `Bearer ${token}`;
    for (const [origin, status] of [['https://evil.example', 403], ['http://127.0.0.1:5173', 200]] as const) {
      const res = await fetch(url, {
        method: 'POST',
        headers: { authorization, origin, 'content-type': 'application/json' },
        body: JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'ping' }),
      });
      assert.equal(res.status, status, origin);
    }
    const ac = new AbortController();
    const preview = async (app: string) =>
      (await fetch(`${url.replace(/\/mcp$/, '')}/preview/stream?app=${app}`, { headers: { authorization }, signal: ac.signal })).status;
    assert.equal(await preview('DeniedApp'), 403, 'never 200 with 0 bytes');
    try {
      for (let i = 0; i < MAX_PREVIEW_STREAMS; i++) assert.equal(await preview('AllowedApp'), 200);
      assert.equal(await preview('AllowedApp'), 429);
    } finally {
      hold.resolve();
      ac.abort();
    }
  });
});

test('app.text preserves newlines, supports from/length paging, refuses password fields, and scrubs cards', async (t) => {
  const longDoc = Array.from({ length: 1600 }, (_, i) => `Paragraph ${i + 1}: value=${1000 + i}`).join('\n');
  const cardDoc = 'Line 1\nCard: 4532 0151 1283 0366\nLine 3';
  const pin = (elementId: number) => ({ leaseId: 'lease-1', snapshotId: 'snap-1', generation: 1, elementId, elementToken: `tok-${elementId}` });
  const field = { role: 'AXTextArea', depth: 1, verbs: ['type', 'click'] as const };
  const reads: number[] = [];
  const cu = await startEval(t, { scrubCards: true, driver: fakeDriver({
    apps: () => Effect.succeed([openApp('com.apple.TextEdit', 'TextEdit')]),
    windows: () => Effect.succeed([openWindow(42, 'Notes.txt')]),
    read: () => Effect.succeed({
      title: 'Notes.txt', windowId: 42, snapshotId: 'snap-1', leaseId: 'lease-1', generation: 1, traversalComplete: true,
      nodes: [
        { ...field, id: '1', label: 'Document', value: longDoc.slice(0, 200), pin: pin(1) },
        { ...field, id: '2', role: 'AXSecureTextField', label: 'Password', secure: true, pin: pin(2) },
        { ...field, id: '3', label: 'Receipt', value: cardDoc, pin: pin(3) },
      ],
    }),
    readText: (_app, { elementId }, { from = 0, length = 32_768 }) => {
      reads.push(elementId);
      const src = elementId === 1 ? longDoc : cardDoc;
      const text = src.slice(from, from + length);
      return Effect.succeed({ text, from, length: text.length, totalChars: src.length, truncated: from + length < src.length });
    },
  }) });
  const res = await cu.eval(`
    const app = computer.getApp("TextEdit");
    const failure = (call) => call.then(() => "", (error) => error.message);
    const byTitle = await app.find({ role: "AXTextArea", title: "Receipt" });
    const byName = await app.find({ name: "Document" });
    const { nodes: [doc, password, receipt] } = await app.readNodes();
    const overflow = await failure(app.text(doc));
    const first = await app.textPage(doc);
    const last = await computer.textPage(doc.ref, { from: first.from + first.length });
    return {
      labels: [byTitle, byName].map((found) => found.map((n) => n.label)),
      overflow, boundaries: [first.truncated, last.truncated, first.length, last.from],
      full: first.text + last.text,
      page: await app.text(doc.ref, { from: 0, length: 24 }),
      password: await failure(app.text(password)),
      receipt: await app.text(receipt),
      shot: await failure(app.screenshot()),
    };
  `);
  assert.equal(res.ok, true, res.text);
  const got = JSON.parse(res.text);
  assert.deepEqual(got.labels, [['Receipt'], ['Document']]);
  assert.match(got.overflow, /textPage/);
  assert.deepEqual(got.boundaries, [true, false, 32768, 32768]);
  assert.equal(got.full, longDoc);
  assert.equal(got.page, longDoc.slice(0, 24));
  assert.match(got.password, /password or sensitive/i);
  assert.ok(reads.length > 0 && !reads.includes(2), 'a password field never reaches the driver');
  assert.ok(!got.receipt.includes('4532'));
  assert.ok(got.receipt.includes('\n'));
  assert.match(got.shot, /paused|card|sensitive/i);
});
test('bare windows get a screenshot hint and zoom, and find() ranks editable controls ahead of static text', async (t) => {
  const seenClicks: Array<unknown> = [];
  let dialogWindowId = 157;
  const wideId = '14430090400399803774';
  const missing = (id: unknown) => Effect.fail(new DriverError({ code: 'window_moved', message: `window ${id} is no longer present` }));
  let requestedZoomRegion: unknown;
  const menuReads: unknown[] = [];
  const shots: string[] = [];
  const window: Tree['nodes'][number] = { id: '1', role: 'AXWindow', label: '', depth: 0, verbs: ['click'] };
  const canvas = (windowId: number | string): Tree => {
    const title = windowId === 100 ? 'Ledger' : windowId === wideId ? '' : 'Reconcile';
    return { title, windowId, bounds: { x: 0, y: 0, width: 1000, height: 700 }, traversalComplete: true, nodes: [
      { ...window, label: title },
      { id: '2', role: 'AXButton', label: '', depth: 1, verbs: ['click'] },
      { id: '3', role: 'AXStaticText', label: title, depth: 1, verbs: ['click'] },
      { id: '4', role: 'AXMenuBar', label: '', depth: 0, verbs: [] },
      { id: '5', role: 'AXMenuBarItem', label: 'File', depth: 1, verbs: ['click'] },
    ] };
  };
  const cu = await startEval(t, { driver: fakeDriver({
    apps: () => Effect.succeed([openApp('org.example.canvas', 'CanvasApp'), openApp('org.example.form', 'FormApp')]),
    windows: (appId) => Effect.succeed(appId === 'org.example.form' ? [openWindow(201, 'Form')]
      : [openWindow(100, 'Ledger'), { ...openWindow(dialogWindowId, 'Reconcile'), focused: false }]),
    read: (appId, surface, meta) => {
      if (appId === 'org.example.form') return Effect.succeed({
        title: 'Form',
        windowId: 201,
        bounds: { x: 0, y: 0, width: 800, height: 600 },
        traversalComplete: true,
        nodes: [
          { id: '1', role: 'AXStaticText', label: 'Room', value: 'Room', depth: 1, verbs: [] },
          { id: '2', role: 'AXTextField', label: 'Room', value: 'A1', depth: 1, flags: ['settable'], verbs: ['click', 'type'] },
          { id: '3', role: 'push button', label: 'Save As', depth: 1, verbs: ['click'] },
          { id: '4', role: 'push button', label: 'Save', depth: 1, flags: ['disabled'], verbs: ['click'] },
          { id: '5', role: 'push button', label: 'Save', depth: 1, verbs: ['click'] },
          { id: '6', role: 'AXTextField', label: 'City', depth: 1, flags: ['settable', 'focused'], verbs: ['type'] },
          { id: '7', role: 'check box', label: 'Later', depth: 1, flags: ['unchecked'], verbs: ['check'] },
        ],
      });
      const wid = Number(meta?.windowId ?? 100);
      if (wid !== 100 && wid !== dialogWindowId) return missing(wid);
      if (surface === 'menubar') menuReads.push(meta?.windowId);
      return Effect.succeed(canvas(wid));
    },
    screenshot: (appId, meta) => {
      shots.push(appId);
      const wid = meta?.windowId ?? 100;
      if (wid === 157 && dialogWindowId !== 157) return missing(wid);
      const image = { data: 'iVBORw0KGgo=', mimeType: 'image/jpeg' as const, tree: { ...canvas(wid), imageWidth: 1000, imageHeight: 700 } };
      if (!meta?.region) return Effect.succeed({ ...image, width: 1000, height: 700 });
      requestedZoomRegion = meta.region;
      return Effect.succeed({ ...image, width: 400, height: 200, region: meta.region });
    },
    act: (_appId, step, meta) => {
      seenClicks.push([step.point ?? step.node, meta?.windowId]);
      return Effect.succeed({ effect: 'unverifiable', summary: 'ok' });
    },
  }) });
  const run = async (code: string) => {
    const res = await cu.eval(code);
    assert.equal(res.ok, true, res.text);
    return res;
  };

  const bare = await run(`
    const c = computer.getApp("CanvasApp");
    for (const text of [await c.open(), await c.read()]) {
      if (!text.includes("app.screenshot()")) throw Error("expected bare hint: " + text);
    }
    if ((await c.find("Finish")).length) throw Error("unexpected match in a bare window");
    const shot = await c.screenshot();
    const target = { x: 985, y: 62, windowId: 100 };
    await c.click(target);
    const zoomOut = await c.zoom({ x: 400, y: 300, width: 400, height: 200 });
    if (!zoomOut.includes("crop [400, 300, 400×200]")) {
      throw new Error("missing crop heading: " + zoomOut);
    }
    await c.click({ x: 555, y: 393 });
    // computer.screenshot() with no app defaults to last-used app
    const fallbackShot = await computer.screenshot();
    if (!fallbackShot.includes("Screenshot of CanvasApp")) {
      throw new Error("expected fallback screenshot: " + fallbackShot);
    }
    // Remember window 157 ("Reconcile"), then simulate recreation as 160
    await c.read({ windowId: 157 });
    await c.click(target);
    store("target", target);
    return shot;
  `);
  assert.match(bare.text, /Screenshot of CanvasApp.*1000×700/);
  assert.equal(bare.images.length, 3);
  assert.deepEqual(menuReads, []);
  for (const action of ['click(load("target"), {windowId:157})', 'drag(load("target"), {x:30,y:20,windowId:157})', 'type(load("target"), "x", {windowId:157})']) {
    const conflict = await cu.eval(`const c = computer.getApp("CanvasApp"); await c.${action}`);
    assert.equal(conflict.ok, false, conflict.text);
    assert.match(conflict.text, /target belongs to window 100/);
  }
  assert.deepEqual(seenClicks, [
    [{ x: 985, y: 62 }, 100],
    [{ x: 555, y: 393 }, undefined],
    [{ x: 985, y: 62 }, 100],
  ]);
  assert.deepEqual(requestedZoomRegion, { x: 400, y: 300, width: 400, height: 200 });
  const untitled = await run(`
    const canvas = computer.getApp("CanvasApp");
    const shot = await canvas.screenshot({ windowId: "${wideId}" });
    await canvas.read({ windowId: 157 });
    await canvas.type({ x: 985, y: 62, windowId: "${wideId}" }, "sample");
    return shot;
  `);
  assert.match(untitled.text, /Screenshot of CanvasApp \(window \d+\), 1000×700/);
  assert.equal(untitled.images.length, 1);
  assert.deepEqual(seenClicks.slice(3), [[{ x: 985, y: 62 }, wideId], [undefined, wideId]]);

  dialogWindowId = 160;
  for (const method of ['read', 'screenshot']) {
    const stale = await cu.eval(`return await computer.getApp("CanvasApp").${method}({ windowId: 157 });`);
    assert.equal(stale.ok, false, stale.text);
    assert.match(stale.text, /Window 157 is no longer available.*listWindows/);
    // Lists what is open, but never picks a window or claims it is the same one.
    assert.match(stale.text, /Other visible windows in CanvasApp: .*id=160 “Reconcile”/);
    assert.doesNotMatch(stale.text, /recreated|Screenshot of/);
  }
  assert.match((await run('return await computer.getApp("CanvasApp").read({ windowId: 160 });')).text, /Reconcile/);

  shots.length = 0;
  const ranked = await run(`
    const form = computer.getApp("FormApp");
    if ((await form.open()).includes("app.screenshot()")) throw Error("a form is not a bare window");
    const pattern = /Save/g;
    const results = await form.find(pattern);
    const labels = async matcher => (await form.find(matcher)).map(node => node.label);
    return [(await form.find({ name: "Room" })).map(node => node.role),
      results.length, (await form.find({label: pattern})).length, pattern.lastIndex,
      (await form.find("save"))[0].ref.split(":").pop(), (await form.find({name:"Save"}))[0].ref.split(":").pop(),
      await labels({role:"AXTextField",focused:true}), await labels({checked:false}),
      await labels({checked:true}), await labels({enabled:false}), await labels({selected:true})];
  `);
  assert.deepEqual(JSON.parse(ranked.text), [['AXTextField', 'AXStaticText'], 3, 3, 0, 'e5', 'e5', ['City'], ['Later'], [], ['Save'], []]);
  assert.deepEqual(shots, []);
  for (const filter of ['focussed:true', 'role:"NoSuchRole",focussed:true', 'focussed:undefined', 'query:{role:"Absent",focussed:true}']) {
    const invalid = await cu.eval(`return await computer.getApp("FormApp").find({${filter}});`);
    assert.equal(invalid.ok, false, filter);
    assert.match(invalid.text, /Unknown find\(\) filter: focussed/);
  }
});

test('install --apply from the npx cache writes `npx -y computah-driver@<ver>` and keeps COMPUTAH_BIN (Revyl B1)', (t) => {
  const npxCli = '/Users/u/.npm/_npx/493395eba4349356/node_modules/computah-driver/dist/host/computer-use-mcp-cli.js';
  assert.deepEqual(resolveInstallLaunch(npxCli, './computah', '0.1.0', '/work'), {
    npxPackage: 'computah-driver@0.1.0',
    helperBin: resolve('/work', 'computah'),
  });
  assert.deepEqual(resolveInstallLaunch('/repo/mcp/dist/host/computer-use-mcp-cli.js', undefined, '0.1.0'), {});

  const home = tempDir(t);
  const launch = { npxPackage: 'computah-driver@0.1.0', helperBin: '/opt/computah' };
  const opts = { homeDir: home, entryPath: npxCli, nodePath: '/usr/bin/node', allowedApps: ['Notes'] };
  // POSIX launch shape on every CI host; the Windows `cmd /c` shape has its own test below.
  const apply = (client: Parameters<typeof applyInstallConfig>[0], path: string, o = opts, l: Parameters<typeof installOptionsWithLaunch>[1] = launch) => {
    applyInstallConfig(client, installOptionsWithLaunch(o, l, 'linux'));
    return readFileSync(join(home, path), 'utf8');
  };
  const env = { COMPUTAH_BIN: '/opt/computah' };
  const args = ['-y', 'computah-driver@0.1.0', '--app', 'Notes'];
  const cursor = '.cursor/mcp.json', codex = '.codex/config.toml';
  assert.deepEqual(JSON.parse(apply('cursor', cursor)).mcpServers['computah-driver'], { command: 'npx', args, env });
  const oc = JSON.parse(apply('opencode', '.config/opencode/opencode.json')).mcp['computah-driver'];
  assert.deepEqual([oc.command, oc.environment], [['npx', ...args], env]);

  mkdirSync(join(home, '.codex'), { recursive: true });
  writeFileSync(join(home, codex), '[mcp_servers.other]\ncommand = "node"\n');
  const toml = apply('codex', codex);
  assert.match(toml, /command = "npx"\nargs = \["-y","computah-driver@0\.1\.0","--app","Notes"\]/);
  assert.match(toml, /\[mcp_servers\.computah-driver\.env\]\nCOMPUTAH_BIN = "\/opt\/computah"/);
  assert.doesNotMatch(toml, /_npx/);
  assert.equal((apply('codex', codex).match(/COMPUTAH_BIN/g) ?? []).length, 1);

  const local = apply('cursor', cursor, { ...opts, entryPath: '/repo/cli.js' }, { helperBin: '/opt/computah' });
  assert.deepEqual(JSON.parse(local).mcpServers['computah-driver'], { command: '/usr/bin/node', args: ['/repo/cli.js', '--app', 'Notes'], env });
});

test('upgrading published installs retains scope and client settings across launchers', (t) => {
  for (const version of ['0.1.1', '0.1.2']) {
    const homeDir = tempDir(t);
    for (const [client, path] of [['cursor', '.cursor/mcp.json'], ['opencode', '.config/opencode/opencode.json'], ['codex', '.codex/config.toml']] as const) {
      const old = { homeDir, allowedApps: ['Notes'], deniedApps: ['Mail'], scrubCards: true, env: { CUSTOM: 'value' } };
      applyInstallConfig(client, installOptionsWithLaunch(old, { npxPackage: 'computah-driver@' + version, helperBin: '/old' }, 'win32'));
      const file = join(homeDir, path);
      const next = { homeDir, entryPath: '/new/cli.js', env: { COMPUTAH_BIN: '/new' } };
      applyInstallConfig(client, next);
      const upgraded = readFileSync(file, 'utf8');
      assert.doesNotMatch(upgraded, /computah-driver@|\/old/);
      for (const field of ['--app', 'Notes', '--deny-app', 'Mail', '--scrub-cards', 'CUSTOM', 'value', '/new']) assert.ok(upgraded.includes(field), field);
      applyInstallConfig(client, next);
      assert.equal(readFileSync(file, 'utf8'), upgraded);
      applyInstallConfig(client, { ...next, allowedApps: ['Calendar'] });
      assert.doesNotMatch(readFileSync(file, 'utf8'), /Notes/);
      assert.match(readFileSync(file, 'utf8'), /Calendar[\s\S]*Mail/);
    }
  }
});

test('a macOS GUI client can start the pinned launcher without a shell PATH', async t => {
  if (process.platform !== 'darwin') return t.skip('macOS launch environment');
  const dir = join(tempDir(t), 'with space');
  mkdirSync(dir);
  symlinkSync(process.execPath, join(dir, 'node'));
  writeFileSync(join(dir, 'npx'), '#!/usr/bin/env node\nconsole.log(process.argv.slice(2).join(" "))', { mode: 0o755 });
  const spec = installOptionsWithLaunch<InstallOptions>({ nodePath: join(dir, 'node') }, { npxPackage: 'computah-driver@0.1.2' }, 'darwin');
  const result = await execFileAsync(spec.command!, [...spec.commandPrefixArgs!], { env: { PATH: '/usr/bin:/bin' } });
  assert.equal(result.stdout.trim(), '-y computah-driver@0.1.2');
});

test('install output runs as printed in PowerShell, and Windows clients launch npx through cmd (stranger B5)', () => {
  const launch = { npxPackage: 'computah-driver@0.1.0', helperBin: 'C:\\Users\\Me\\.computah\\runtime\\computah.exe' };
  const npx = installOptionsWithLaunch<InstallOptions>({}, launch, 'win32');
  assert.equal(npx.command, 'cmd');
  assert.deepEqual(npx.commandPrefixArgs, ['/c', 'npx', '-y', 'computah-driver@0.1.0']);
  assert.equal(installOptionsWithLaunch<InstallOptions>({ nodePath: 'node' }, launch, 'darwin').command, 'npx');
  const commands = renderInstallInstructions('claude', npx, 'win32').split('\n').filter(line => line && !line.startsWith('#'));
  assert.deepEqual(commands, [
    `claude mcp add --scope user computah-driver -e COMPUTAH_BIN=${launch.helperBin} -- cmd /c npx -y ${launch.npxPackage}`,
    `$env:COMPUTAH_BIN = '${launch.helperBin}'; npx.cmd -y ${launch.npxPackage} doctor`,
  ]);
  const local = renderInstallInstructions(
    'claude',
    { nodePath: 'C:\\Program Files\\nodejs\\node.exe', entryPath: "C:\\it's here\\cli.js" },
    'win32',
  );
  assert.match(local, /-- 'C:\\Program Files\\nodejs\\node\.exe' 'C:\\it''s here\\cli\.js'$/m);
  assert.match(local, /^& 'C:\\Program Files\\nodejs\\node\.exe' 'C:\\it''s here\\cli\.js' doctor$/m);
  const posix = renderInstallInstructions('claude', { nodePath: '/usr/bin/node', entryPath: '/a b/cli.js', env: { COMPUTAH_BIN: '/x/computah' } }, 'linux');
  assert.match(posix, /^COMPUTAH_BIN=\/x\/computah \/usr\/bin\/node '\/a b\/cli\.js' doctor$/m);
});

test('the driver is found on PATH, and a missing driver says how to install it (stranger B1)', async (t) => {
  const candidates = resolveHelperBinaryCandidates({ platform: 'linux', homeDir: '/h', pathEnv: '/opt/tools:/usr/local/bin', repoRoot: '/r' });
  const onPath = join('/opt/tools', 'computah');
  assert.ok(candidates.includes(onPath));
  assert.ok(candidates.indexOf(onPath) > candidates.indexOf(join('/h', '.computah', 'runtime', 'computah')));
  const res = await (await startEval(t, { driver: NoDriver })).eval('return await computer.listDisplays();');
  assert.equal(res.ok, false);
  assert.match(res.text, /No native computah driver found.*~\/\.computah\/runtime.*COMPUTAH_BIN/);
});

test('MCP initialize names the agent cursor pill after the client via COMPUTAH_AGENT_NAME', async (t) => {
  const supervisor = new HelperSupervisor({ command: process.execPath, args: ['-e', `
    require('node:readline').createInterface({ input: process.stdin }).on('line', (line) => {
      const { request_id } = JSON.parse(line);
      const result = { name: process.env.COMPUTAH_AGENT_NAME ?? null };
      process.stdout.write(JSON.stringify({ type: 'result', request_id, ok: true, result }) + '\\n');
    });`] });
  const server = await startServer(t, { supervisor });
  await Effect.runPromise(handle(server.target, 'n', 'initialize', { clientInfo: { name: ' Claude Code ', version: '1' } }, 1));
  assert.deepEqual(await supervisor.request('health'), { name: 'Claude Code' });
});

function httpClient({ url, token }: { url: string; token: string }) {
  let reqId = 0;
  const post = async (method: string, params: object = {}, sessionId?: string) => {
    const res = await fetch(url, {
      method: 'POST',
      headers: {
        authorization: `Bearer ${token}`,
        'content-type': 'application/json',
        ...(sessionId ? { 'mcp-session-id': sessionId } : {}),
      },
      body: JSON.stringify({ jsonrpc: '2.0', id: ++reqId, method, params }),
    });
    return { status: res.status, sessionId: res.headers.get('mcp-session-id'), body: await res.json().catch(() => null) };
  };
  const repl = async (sessionId: string, code: string) => {
    const { status, body } = await post('tools/call', { name: 'repl', arguments: { code } }, sessionId);
    return { status, isError: body?.result?.isError, text: body?.result?.content?.[0]?.text ?? JSON.stringify(body) };
  };
  const del = async (sessionId: string) =>
    (await fetch(url, { method: 'DELETE', headers: { authorization: `Bearer ${token}`, 'mcp-session-id': sessionId } })).status;
  const open = async (name = 'Client') => {
    const { status, sessionId } = await post('initialize', { clientInfo: { name } });
    assert.equal(status, 200);
    assert.ok(sessionId);
    return sessionId;
  };
  return { post, repl, del, open };
}

test('HTTP workspaces isolate REPL store, reads, and teardown per client without touching stdio', async (t) => {
  const actions: string[] = [];
  const server = await startServer(t, {
    driver: fakeDriver({
      apps: () => Effect.succeed([openApp('com.example.sampleapp', 'SampleApp')]),
      read: () => Effect.succeed({ title: 'Workspace Form', windowId: 12, nodes: [
        { id: '1', role: 'AXTextField', label: 'Name', value: '', depth: 0, verbs: ['type', 'click'] },
        { id: '2', role: 'AXButton', label: 'Submit', depth: 0, verbs: ['click'] },
      ] }),
      act: (app, step) => Effect.sync(() => { actions.push(`${app}:${step.verb}:${step.node}`); return CONFIRMED; }),
    }),
    allowedApps: ['SampleApp'],
    allowHostApp: true,
  });
  const submit = (text: string) => {
    const ref = /\[(@[0-9a-f]+:e2)\]/.exec(text)?.[1];
    assert.ok(ref, text);
    return ref;
  };
  const direct = await startRepl(server);
  const directRef = submit((await direct('store("who","direct"); return await computer.getApp("SampleApp").read();')).text);

  let sessionC = '';
  await withHttp(server, undefined, async (at) => {
    const { post, repl, del, open } = httpClient(at);
    assert.equal((await post('ping')).status, 200);
    assert.equal((await post('tools/list')).status, 400);
    assert.equal((await post('tools/call', { name: 'repl', arguments: { code: 'return 1;' } })).status, 400);
    assert.equal((await post('tools/list', {}, 'unknown-session')).status, 404);

    const sessionA = await open(), sessionB = await open();
    assert.notEqual(sessionA, sessionB);
    assert.equal((await post('initialize', {}, sessionA)).status, 400);

    const aRead = await repl(sessionA, 'if (load("who") !== undefined) throw Error("leaked"); store("who","A"); return await computer.getApp("SampleApp").read();');
    assert.equal(aRead.isError, false, aRead.text);
    const refA = submit(aRead.text);
    const bIso = await repl(sessionB, `
      const before = load("who");
      const fails = (call) => call.then(() => false, () => true);
      const refused = [await fails(computer.click("${refA}")), await fails(computer.getApp("SampleApp").click("e2"))];
      store("who","B");
      return { before: before ?? null, refused, tree: await computer.getApp("SampleApp").read() };`);
    assert.equal(bIso.isError, false, bIso.text);
    const { before, refused, tree } = JSON.parse(bIso.text);
    assert.deepEqual([before, refused], [null, [true, true]]);
    assert.deepEqual(actions, []);

    assert.equal((await repl(sessionA, `await computer.click("${refA}"); return load("who");`)).text, 'A');
    assert.deepEqual(actions, ['com.example.sampleapp:click:2']);
    assert.equal(await del(sessionA), 204);
    assert.equal((await repl(sessionA, 'return load("who");')).status, 404);
    assert.equal((await repl(sessionB, `await computer.click("${submit(tree)}"); return load("who");`)).text, 'B');

    const slow = repl(sessionB, 'await computer.wait(120); store("late", 1); return "done";');
    await new Promise((r) => setTimeout(r, 25));
    assert.equal(await del(sessionB), 204);
    await slow.catch(() => undefined);
    assert.equal((await repl(sessionB, 'return load("late");')).status, 404);

    sessionC = await open();
    await repl(sessionC, 'store("who","C"); return "ok";');
  });
  await withHttp(server, undefined, async (at) => {
    const { repl, open } = httpClient(at);
    assert.equal((await repl(sessionC, 'return load("who");')).status, 404);
    assert.equal((await repl(await open(), 'return load("who") ?? "empty";')).text, 'empty');
  });
  assert.equal((await direct(`await computer.click("${directRef}"); return load("who");`)).text, 'direct');
});

test('helper-backed HTTP isolates concurrent workspaces, cleans up leases and foreground on close, and preserves preview', async (t) => {
  const app = 'org.example.helper-http';
  const helper = new HelperSupervisor({
    command: process.execPath,
    args: [
      '-e',
      `
      const { createInterface } = require('node:readline');
      let seq = 0, snap = 0;
      (async () => { for await (const line of createInterface({ input: process.stdin })) {
        const { request_id, method, params: p } = JSON.parse(line);
        const reply = (result) => process.stdout.write(JSON.stringify({ request_id, type: 'result', ok: true, result }) + '\\n');
        if (method === 'apps') reply([{ name: 'HelperApp', app_id: '${app}', pid: 99, running: true, active: true }]);
        else if (method === 'status') reply({ permissions: { accessibility_trusted: true, screen_recording_trusted: true } });
        else if (method === 'start') reply({ lease_id: 'lease-' + (++seq), generation: 1, window_id: 10 });
        else if (method === 'windows') reply([{ window_id: 10, title: 'Doc', selectable: true }]);
        else if (method === 'observe') reply({
          window_id: 10, title: 'Doc', lease_id: p.lease_id, generation: 1, snapshot_id: 's-' + (++snap),
          traversal_complete: true, elements: [{ element_id: 1, element_token: 'tok-1', role: 'AXButton', label: 'Save', depth: 1, verbs: ['click'] }],
        });
        else if (method === 'foreground') reply({ lease_id: p.lease_id, foreground_id: 'fg-' + seq });
        else if (method === 'preview') reply({ data_url: 'data:image/jpeg;base64,/9j/4AAQ', frame_hash: 'h1', unchanged: false });
        else reply({ ok: true });
      } })();
      `,
    ],
  });
  const server = await startServer(t, { allowedApps: [app], supervisor: helper, allowHostApp: true });
  const agentLeases = () => helper.activeLeases().filter((l) => !l.sessionKey.startsWith('preview:')).length;

  await withHttp(server, undefined, async ({ url, token }) => {
    const { post, repl, del, open } = httpClient({ url, token });
    const sessionA = await open('ClientA');
    const aRes = await repl(sessionA, `store("owner","A"); return await computer.getApp("${app}").foreground();`);
    assert.equal(aRes.isError, false, aRes.text);
    const refA = /\[(@[0-9a-f]+:e1)\]/.exec(aRes.text)?.[1];
    assert.ok(refA);
    assert.equal(helper.foregroundState?.active, true);
    assert.equal(helper.activeLeases().length, 1);

    const ac = new AbortController();
    const preview = await fetch(url.replace(/\/mcp$/, `/preview/stream?app=${encodeURIComponent(app)}`), {
      headers: { authorization: `Bearer ${token}` },
      signal: ac.signal,
    });
    assert.equal(preview.status, 200);
    const reader = preview.body!.getReader();
    await reader.read();
    ac.abort();
    await reader.cancel().catch(() => undefined);
    assert.equal(helper.activeLeases().some((l) => l.sessionKey.startsWith('preview:')), true);

    const other = await open('ClientB');
    assert.match((await repl(other, `await computer.getApp("${app}").foreground()`)).text, /another session/);
    assert.equal(await del(other), 204);
    assert.equal((await repl(sessionA, 'return load("owner");')).text, 'A');
    assert.equal(helper.foregroundState?.active, true);

    assert.equal(await del(sessionA), 204);
    assert.equal(helper.running, true);
    assert.equal(helper.foregroundState, null);
    assert.equal(agentLeases(), 0);
    assert.equal((await post('tools/list', {}, sessionA)).status, 404);

    const bRes = await repl(await open('ClientB'), `
      const stale = await computer.click("${refA}").then(() => false, () => true);
      await computer.getApp("${app}").read();
      return { owner: load("owner") ?? null, stale };`);
    assert.deepEqual(JSON.parse(bRes.text), { owner: null, stale: true });
    assert.equal(agentLeases(), 1);
  });

  assert.equal(helper.running, true);
  assert.equal(agentLeases(), 0);
  await server.close();
  assert.equal(helper.running, false);
  assert.equal(helper.activeLeases().length, 0);
});

test('window controls pin the selected window, enforce app policy and return a pending save prompt', async (t) => {
  const wire: unknown[] = [];
  const cu = await startEval(t, {
    allowedApps: ['Editor'],
    driver: fakeDriver({
      apps: () => Effect.succeed([openApp('Editor'), openApp('Other')]),
      windows: () => Effect.succeed([openWindow(7, 'Doc')]),
      read: (id, surface, meta) => Effect.sync(() => {
        assert.equal(id, 'Editor');
        return { title: surface === 'sheet' ? 'Save changes?' : 'Doc', windowId: meta?.windowId ?? 9,
          leaseId: 'lease', snapshotId: 'pin-' + String(meta?.windowId), nodes: [] };
      }),
      act: (id, step) => Effect.sync(() => {
        assert.equal(id, 'Editor');
        wire.push(pinnedActParams(step));
        if (step.verb === 'quit') return { effect: 'unverifiable' as const, summary: 'still running' };
        return { effect: 'confirmed' as const, evidence: { kind: 'window_state_changed' as const, detail: step.verb } };
      }),
    }),
  });
  for (const op of ['close', 'quit']) assert.equal((await cu.eval(`await computer.getApp("Other").${op}()`)).ok, false);
  assert.deepEqual(wire, []);
  const ops = ['minimize', 'restore', 'hide', 'show', 'raise', 'maximize', 'close', 'quit'];
  for (const op of ops) {
    const r = await cu.eval(`await computer.getApp("Editor", {windowId: 7}).${op}()`);
    assert.equal(r.ok, op !== 'quit', r.text);
    if (op === 'quit') assert.match(r.text, /Save changes\?/);
  }
  assert.deepEqual(wire, ops.map(op => ({
    lease_id: 'lease', snapshot_id: 'pin-7', kind: { action: 'window_op', operation: { op } },
  })));
});

test('invokeMenu pins a fresh native menu root and requires observable evidence', async (t) => {
  const wire: unknown[] = [];
  let count = 0;
  const cu = await startEval(t, {
    driver: fakeDriver({
      apps: () => Effect.succeed([openApp('Editor')]),
      windows: () => Effect.succeed(count === 2 ? [] : [openWindow(7, 'Doc')]),
      read: (_, surface, meta) => Effect.sync(() => {
        assert.equal(meta?.windowId, 7);
        const pin = { leaseId: 'l', snapshotId: surface + count, elementId: 9, elementToken: 'token' };
        return { ...pin, windowId: 7, title: 'Doc', nodes: [{ id: '9', depth: 0, verbs: [], pin,
          role: surface === 'menu' ? 'AXMenu' : surface === 'menubar' ? 'AXMenuBar' : 'AXTextArea',
          label: 'Document', value: count ? 'new' : 'old' }] };
      }),
      act: (_, step) => Effect.sync(() => {
        count++;
        wire.push(pinnedActParams(step));
        return { effect: 'unverifiable', summary: 'dispatched' };
      }),
    }),
  });
  const invoke = (args: string) => cu.eval(`await computer.getApp("Editor",{windowId:7}).invokeMenu(${args})`);
  for (const bad of ['[]', '[" "]', '["File"]', '["A","B"],{surface:"sheet"}', '"File"']) assert.equal((await invoke(bad)).ok, false);
  const changed = await invoke('["File","Export As…","PDF"]');
  assert.ok(changed.ok, changed.text);
  const unchanged = await invoke('["Inspect"],{surface:"menu"}');
  assert.equal(unchanged.ok, false);
  assert.match(unchanged.text, /unverified|could not verify/i);
  assert.deepEqual(wire, [['menubar0', ['File','Export As…','PDF']], ['menu1', ['Inspect']]].map(([snapshot_id, path]) => ({
    lease_id: 'l', snapshot_id, kind: { action: 'invoke_menu', target: { element_id: 9, element_token: 'token' }, path },
  })));
});
