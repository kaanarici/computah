import assert from 'node:assert/strict';
import { execFile, spawn } from 'node:child_process';
import { once } from 'node:events';
import { existsSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync, mkdirSync } from 'node:fs';
import { request } from 'node:http';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { PassThrough, Writable } from 'node:stream';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import { Effect, Layer } from 'effect';
import { MAX_PREVIEW_STREAMS, PreviewHttpError, handle } from '../domain/agent-mcp.ts';
import { Driver, DriverError, type AppInfo, type Shot, type Step, type Tree } from '../features/computer-use/driver.ts';
import { HelperSupervisor, resolveInstalledHelperPathSync } from '../features/computer-use/supervisor.ts';
import { findInstalledLinuxApp, findInstalledWindowsApp } from '../features/computer-use/installed.ts';
import { createComputah } from '../index.ts';
import {
  applyInstallWithLaunch,
  MISSING_DRIVER_HINT,
  parseCliArgs,
  resolveInstallLaunch,
} from './computer-use-mcp-cli.ts';
import {
  COMPUTER_MCP_INSTRUCTIONS,
  createComputerMcpServer,
  isAppPermitted,
  matchesAllowedApp,
} from './computer-use-mcp.ts';
import {
  applyInstallConfig,
  applyUninstallConfig,
  renderInstallInstructions,
  resolvePortableNodePath,
} from './install-client.ts';

const execFileAsync = promisify(execFile);

function makeFakeDriver(opts: {
  readonly apps: readonly AppInfo[];
  readonly tree: Tree;
  readonly shot: Shot;
  readonly onAct?: (app: string, verb: string, node: string) => void;
  readonly onRead?: (app: string) => void;
  readonly onOpen?: (app: string) => void;
}) {
  return Layer.succeed(Driver, {
    kind: 'memory',
    permissions: () => Effect.succeed({ accessibility: 'granted', screen: 'granted' }),
    apps: () => Effect.succeed(opts.apps),
    windows: () => Effect.succeed([]),
    open: (app) => Effect.sync(() => opts.onOpen?.(app)),
    read: (app) =>
      Effect.sync(() => {
        opts.onRead?.(app);
        return opts.tree;
      }),
    act: (app, step) =>
      Effect.gen(function* () {
        const targetNode = opts.tree.nodes.find((n) => n.id === step.node);
        if (targetNode?.secure) {
          return yield* Effect.fail(new DriverError({ code: 'password_field', message: 'Password field refused by native driver.' }));
        }
        if (step.verb === 'press' && step.value === 'ctrl+cmd+q') {
          return yield* Effect.fail(new DriverError({ code: 'blocked_key_chord', message: 'System lock chord refused by native driver.' }));
        }
        opts.onAct?.(app, step.verb, step.node ?? '');
        return { effect: 'confirmed' as const, evidence: { kind: 'value_readback' as const, detail: 'fixture' } };
      }),
    screenshot: () => Effect.succeed(opts.shot),
  });
}

test('matchesAllowedApp enforces exact cross-OS app scoping and never matches WatcherApp by substring', () => {
  assert.equal(matchesAllowedApp({ id: 'com.example.sampleapp', name: 'SampleApp' }, undefined), true);
  assert.equal(matchesAllowedApp({ id: 'com.example.sampleapp', name: 'SampleApp' }, []), false);
  assert.equal(matchesAllowedApp({ id: 'com.example.sampleapp', name: 'SampleApp' }, ['SampleApp']), true);
  assert.equal(matchesAllowedApp({ id: 'SampleApp.exe', name: 'SampleApp' }, ['SampleApp']), true);
  assert.equal(matchesAllowedApp({ id: 'com.example.watcher', name: 'WatcherApp' }, ['SampleApp']), false);
  assert.equal(matchesAllowedApp({ id: 'com.example.watcher', name: 'BackgroundMonitor' }, ['SampleApp']), false);
  assert.equal(matchesAllowedApp({ id: 'sheetpad.bin', name: 'SheetPad' }, ['electron', 'sheetpad.bin']), true);
  assert.equal(
    matchesAllowedApp({ id: 'chrome.exe', name: 'Chromium Browser' }, ['electron', 'chrome']),
    true,
  );
  assert.equal(
    matchesAllowedApp({ id: 'org.chromium.browser', name: 'Chromium Browser' }, [
      'CaseTracker',
      'Chromium Browser',
    ]),
    true,
  );
  assert.equal(matchesAllowedApp({ id: 'com.apple.finder', name: 'Finder' }, ['SampleApp']), false);
  // Multi-instance #<pid> and "Name — title" disambiguators never bypass --deny-app.
  assert.equal(
    isAppPermitted({ id: 'com.apple.calculator#1234', name: 'Calculator — Basic' }, undefined, ['Calculator']),
    false,
  );
  assert.equal(
    isAppPermitted({ id: 'com.apple.calculator#5678', name: 'Calculator — Scientific' }, undefined, ['Calculator']),
    false,
  );
  assert.equal(
    isAppPermitted({ id: 'electron.exe#4200', name: 'Secret Console' }, undefined, ['electron']),
    false,
  );
  // Untrusted window titles on generic runtime hosts cannot spoof an --app allowlist.
  assert.equal(
    isAppPermitted({ id: 'org.python.python#999', name: 'Calculator' }, ['Calculator'], undefined),
    false,
  );
  assert.equal(
    isAppPermitted({ id: 'electron.exe#44', name: 'SampleApp' }, ['SampleApp'], undefined),
    false,
  );
  // Explicit generic runtime ID still matches its own allowlist entry.
  assert.equal(
    isAppPermitted({ id: 'electron.exe#44', name: 'Workspace' }, ['electron.exe'], undefined),
    true,
  );
});

test('parseCliArgs parses repeatable --app, --transport, --helper, --print-manifest, --doctor, and COMPUTAH_ALLOWED_APPS', () => {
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
    assert.throws(() => parseCliArgs(['--unknown-flag']), /Unknown argument/);
    assert.throws(() => parseCliArgs(['--transport', 'ws']), /Invalid --transport/);
  } finally {
    for (const k of envKeys) {
      if (saved[k] === undefined) delete process.env[k];
      else process.env[k] = saved[k];
    }
  }
});

const MCP_INPUT_LIMIT = 16 * 1024 * 1024;

test('MCP HTTP rejects oversized declared and streamed bodies before EOF', async (t) => {
  const server = await createComputerMcpServer({ allowedApps: [] });
  t.after(() => server.close());
  await Effect.runPromise(
    Effect.scoped(
      Effect.gen(function* () {
        const { url, token } = yield* server.serveHttp();
        const post = (headers: Record<string, string | number>, send: (req: ReturnType<typeof request>) => void) =>
          new Promise<number | undefined>((resolve, reject) => {
            const req = request(
              url,
              { method: 'POST', headers: { authorization: `Bearer ${token}`, ...headers } },
              (res) => {
                res.resume();
                res.on('end', () => {
                  req.destroy();
                  resolve(res.statusCode);
                });
              },
            );
            req.on('error', reject);
            req.setTimeout(1_500, () => req.destroy(new Error('No response before request EOF')));
            send(req);
          });
        const declared = yield* Effect.promise(() =>
          post({ 'content-length': MCP_INPUT_LIMIT + 1 }, (req) => req.flushHeaders()),
        );
        assert.equal(declared, 413);
        const streamed = yield* Effect.promise(() =>
          post({ 'transfer-encoding': 'chunked' }, (req) => {
            const chunk = Buffer.alloc(1024 * 1024, 0x20);
            for (let i = 0; i < 16; i++) req.write(chunk);
            req.write('x');
          }),
        );
        assert.equal(streamed, 413);
      }),
    ),
  );
});

for (const code of ['EPIPE', 'ERR_STREAM_DESTROYED']) {
  test(`MCP stdio stops on a ${code} write error without waiting for stdin EOF`, async (t) => {
    const server = await createComputerMcpServer({ allowedApps: [] });
    t.after(() => server.close());
    const input = new PassThrough();
    const output = new Writable({
      write(_chunk, _encoding, done) {
        done(Object.assign(new Error('test client closed stdout'), { code }));
      },
    });
    const abort = new AbortController();
    const deadline = setTimeout(() => abort.abort(), 1_500);
    t.after(() => clearTimeout(deadline));
    const serving = server.serveStdio({ input, output, signal: abort.signal });
    input.write('{"jsonrpc":"2.0","id":1,"method":"initialize"}\n');
    await serving;
    assert.equal(abort.signal.aborted, false, 'transport should stop on output error, without an external abort');
  });
}

test('MCP stdio refuses an over-limit unterminated line without waiting for stdin EOF', async (t) => {
  const server = await createComputerMcpServer({ allowedApps: [] });
  t.after(() => server.close());
  const input = new PassThrough();
  const output = new PassThrough();
  let response = '';
  output.on('data', (chunk: Buffer) => {
    response += chunk.toString('utf8');
  });
  const abort = new AbortController();
  const deadline = setTimeout(() => abort.abort(), 1_500);
  t.after(() => clearTimeout(deadline));
  const serving = server.serveStdio({ input, output, signal: abort.signal });
  const chunk = Buffer.alloc(1024 * 1024, 0x20);
  for (let i = 0; i < 16; i++) input.write(chunk);
  input.write('x');
  await serving;
  assert.equal(abort.signal.aborted, false);
  assert.match(response, /"id":null,"error":\{.*"message":"[^"]*(?:limit|too large)/i);
});

test('standalone MCP exits quietly when the client closes stdout before a reply', async (t) => {
  const cli = fileURLToPath(new URL('./computer-use-mcp-cli.ts', import.meta.url));
  const child = spawn(process.execPath, [cli, '--stdio'], { stdio: ['pipe', 'pipe', 'pipe'] });
  t.after(() => {
    if (child.exitCode === null && child.signalCode === null) child.kill();
  });
  const closed = once(child, 'close', { signal: AbortSignal.timeout(5_000) });
  let stderr = '';
  child.stderr.on('data', (chunk: Buffer) => {
    stderr += chunk.toString('utf8');
  });
  child.stdout.destroy();
  child.stdin.write('{"jsonrpc":"2.0","id":1,"method":"initialize"}\n');
  assert.deepEqual(await closed, [0, null], stderr);
  assert.doesNotMatch(stderr, /EPIPE|uncaught/i);
});

test('standalone MCP handles an unexpected rejection without logging its payload', async (t) => {
  const cli = fileURLToPath(new URL('./computer-use-mcp-cli.ts', import.meta.url));
  const marker = 'test-private-rejection-payload';
  const preload = `data:text/javascript,${encodeURIComponent(`
    const write = process.stdout.write;
    process.stdout.write = function (...args) {
      process.stdout.write = write;
      void Promise.reject(new Error(${JSON.stringify(marker)}));
      return write.apply(this, args);
    };
  `)}`;
  const child = spawn(process.execPath, ['--import', preload, cli, '--stdio'], { stdio: ['pipe', 'pipe', 'pipe'] });
  t.after(() => {
    if (child.exitCode === null && child.signalCode === null) child.kill();
  });
  const closed = once(child, 'close', { signal: AbortSignal.timeout(5_000) });
  let stderr = '';
  child.stderr.on('data', (chunk: Buffer) => {
    stderr += chunk.toString('utf8');
  });
  child.stdout.resume();
  child.stdin.write('{"jsonrpc":"2.0","id":1,"method":"initialize"}\n');
  assert.deepEqual(await closed, [1, null], stderr);
  assert.match(stderr, /unexpected rejection, shutting down/);
  assert.equal(stderr.includes(marker), false);
});

test('MCP computer-use adapter: serveStdio exposes only repl, forwards screenshot images, enforces allowed_apps & safety floor, and isolates QuickJS repl', async (t) => {
  const touchedApps: string[] = [];
  const actions: string[] = [];
  const fakePngB64 = Buffer.from('fake-png-image-bytes').toString('base64');

  const apps: AppInfo[] = [
    { id: 'com.example.sampleapp', name: 'SampleApp', signer: 'Bench', running: true },
    { id: 'com.example.watcher', name: 'WatcherApp', signer: 'Bench', running: true },
    { id: 'com.1password.1password', name: '1Password', signer: 'AgileBits', running: true },
    { id: 'com.apple.finder', name: 'Finder', signer: 'Apple', running: true },
  ];
  const tree: Tree = {
    title: 'SampleApp Workspace Form',
    nodes: [
      { id: '1', role: 'AXTextField', label: 'Full name', value: '', depth: 0, verbs: ['type', 'click'] },
      { id: '2', role: 'AXButton', label: 'Submit', depth: 0, verbs: ['click'] },
      { id: '3', role: 'AXSecureTextField', label: 'Password', secure: true, depth: 0, verbs: ['type'] },
    ],
  };
  const shot: Shot = {
    data: fakePngB64,
    mimeType: 'image/png',
    width: 800,
    height: 600,
    tree,
  };

  const server = await createComputerMcpServer({
    driver: makeFakeDriver({
      apps,
      tree,
      shot,
      onOpen: (app) => touchedApps.push(`open:${app}`),
      onRead: (app) => touchedApps.push(`read:${app}`),
      onAct: (app, verb, node) => actions.push(`${app}:${verb}:${node}`),
    }),
    allowedApps: ['SampleApp'],
    findInstalled: async () => ({ id: 'com.apple.Terminal', name: 'Terminal', signer: 'Apple', running: false }),
  });
  t.after(() => server.close());

  // 1. Test full stdio JSON-RPC framing through agent-mcp.ts serveStdio()
  const input = new PassThrough();
  const output = new PassThrough();
  const readyLines: string[] = [];
  const waiters: ((line: string) => void)[] = [];
  let buf = '';
  output.on('data', (chunk: Buffer) => {
    buf += chunk.toString('utf8');
    let nl = buf.indexOf('\n');
    while (nl >= 0) {
      const line = buf.slice(0, nl);
      buf = buf.slice(nl + 1);
      const next = waiters.shift();
      if (next) next(line);
      else readyLines.push(line);
      nl = buf.indexOf('\n');
    }
  });
  const serving = server.serveStdio({ input, output });

  type RpcReply = {
    readonly result?: {
      readonly instructions?: string;
      readonly capabilities?: { readonly tools?: object };
      readonly resources?: readonly unknown[];
      readonly tools?: readonly { readonly name: string }[];
      readonly isError?: boolean;
      readonly content?: readonly {
        readonly type: string;
        readonly text?: string;
        readonly data?: string;
        readonly mimeType?: string;
      }[];
    };
    readonly error?: { readonly code: number; readonly message: string };
  };

  const nextLine = () =>
    readyLines.length > 0
      ? Promise.resolve(readyLines.shift()!)
      : new Promise<string>((resolve) => {
          waiters.push(resolve);
        });

  const send = async (
    msg: { readonly jsonrpc: '2.0'; readonly id?: string | number; readonly method: string; readonly params?: object },
    expectReply = true,
  ): Promise<RpcReply | undefined> => {
    input.write(`${JSON.stringify(msg)}\n`);
    if (!expectReply) return undefined;
    // SAFETY: `serveStdio` emits JSON-RPC 2.0 reply envelopes matching `RpcReply`.
    return JSON.parse(await nextLine()) as RpcReply;
  };

  const init = (await send({ jsonrpc: '2.0', id: 1, method: 'initialize', params: {} }))!;
  assert.equal(init.result?.instructions, COMPUTER_MCP_INSTRUCTIONS);
  assert.deepEqual(init.result?.capabilities, { tools: {} });

  // Notification must emit no response.
  await send({ jsonrpc: '2.0', method: 'notifications/initialized' }, false);

  const resList = (await send({ jsonrpc: '2.0', id: 2, method: 'resources/list', params: {} }))!;
  assert.deepEqual(resList.result?.resources, []);

  const resRead = (await send({
    jsonrpc: '2.0',
    id: 3,
    method: 'resources/read',
    params: { uri: 'computah://state/task' },
  }))!;
  assert.equal(resRead.error?.code, -32002);

  const listed = (await send({ jsonrpc: '2.0', id: 4, method: 'tools/list', params: {} }))!;
  assert.deepEqual(
    (listed.result?.tools ?? []).map((tool) => tool.name),
    ['repl'],
  );

  // 2. computer.listApps() returns ONLY SampleApp — WatcherApp, 1Password, Finder are hidden!
  const appsRes = (await send({
    jsonrpc: '2.0',
    id: 5,
    method: 'tools/call',
    params: { name: 'repl', arguments: { code: 'return await computer.listApps();' } },
  }))!;
  const appsText = appsRes.result?.content?.[0]?.text ?? '';
  assert.match(appsText, /SampleApp/);
  assert.doesNotMatch(appsText, /WatcherApp|1Password|Finder/);

  // 3. Attempting to read/open WatcherApp, Terminal, or 1Password fails closed without touching driver!
  for (const forbidden of ['WatcherApp', 'com.example.watcher', '1Password', 'Terminal']) {
    const denied = (await send({
      jsonrpc: '2.0',
      id: `deny-${forbidden}`,
      method: 'tools/call',
      params: { name: 'repl', arguments: { code: `return await computer.read(${JSON.stringify(forbidden)});` } },
    }))!;
    assert.equal(denied.result?.isError, true, `${forbidden} must be refused`);
  }
  assert.deepEqual(touchedApps, [], 'disallowed apps must never reach underlying driver');

  // 4. Allowed app SampleApp: read + bare/full ref click + finality Submit succeed unattended; password field stays person-only!
  const readRes = (await send({
    jsonrpc: '2.0',
    id: 6,
    method: 'tools/call',
    params: { name: 'repl', arguments: { code: 'return await computer.getApp("SampleApp").read();' } },
  }))!;
  const readText = readRes.result?.content?.[0]?.text ?? '';
  const nameRef = /\[(@[0-9a-f]+:e1)\]/.exec(readText)?.[1];
  const submitRef = /\[(@[0-9a-f]+:e2)\]/.exec(readText)?.[1];
  const passRef = /\[(@[0-9a-f]+:e3)\]/.exec(readText)?.[1];
  assert.ok(nameRef && submitRef && passRef, `expected refs in read output:\n${readText}`);

  const submitRes = (await send({
    jsonrpc: '2.0',
    id: 7,
    method: 'tools/call',
    params: { name: 'repl', arguments: { code: `return await computer.click(${JSON.stringify(submitRef)});` } },
  }))!;
  assert.equal(submitRes.result?.isError, false);
  assert.ok(actions.includes('com.example.sampleapp:click:2'));

  // Bare ref e2 on app handle resolves against SampleApp's latest read cleanly.
  const bareSubmitRes = (await send({
    jsonrpc: '2.0',
    id: '7b',
    method: 'tools/call',
    params: { name: 'repl', arguments: { code: 'return await computer.getApp("SampleApp").click("e2");' } },
  }))!;
  assert.equal(bareSubmitRes.result?.isError, false, bareSubmitRes.result?.content?.[0]?.text);

  // Password field STILL refused by safety floor!
  const passRes = (await send({
    jsonrpc: '2.0',
    id: 8,
    method: 'tools/call',
    params: { name: 'repl', arguments: { code: `return await computer.type(${JSON.stringify(passRef)}, "secret123");` } },
  }))!;
  assert.equal(passRes.result?.isError, true);

  // Destructive OS lock chord STILL refused by safety floor!
  const quitRes = (await send({
    jsonrpc: '2.0',
    id: 9,
    method: 'tools/call',
    params: { name: 'repl', arguments: { code: 'return await computer.getApp("SampleApp").press("ctrl+cmd+q");' } },
  }))!;
  assert.equal(quitRes.result?.isError, true);

  // 5. Screenshot via repl forwards native MCP image content block!
  const shotRes = (await send({
    jsonrpc: '2.0',
    id: 10,
    method: 'tools/call',
    params: { name: 'repl', arguments: { code: 'return await computer.getApp("SampleApp").screenshot();' } },
  }))!;
  const shotContent = shotRes.result?.content ?? [];
  assert.equal(shotContent[0]?.type, 'text');
  assert.deepEqual(shotContent[1], { type: 'image', data: fakePngB64, mimeType: 'image/png' });

  // 6. QuickJS `repl` tool: strictly computer-only namespace, persistent store(), and forwards screenshots as MCP images!
  const replIso = (await send({
    jsonrpc: '2.0',
    id: 11,
    method: 'tools/call',
    params: {
      name: 'repl',
      arguments: {
        title: 'Verify sandbox isolation and take screenshot',
        code: `
          const globals = {
            computer: typeof computer,
            browser: typeof browser,
            web: typeof web,
            machine: typeof machine,
            process: typeof process,
            require: typeof require,
            fs: typeof fs,
          };
          const appsText = await computer.listApps();
          await computer.getApp("SampleApp").screenshot();
          store("seenApps", appsText);
          return globals;
        `,
      },
    },
  }))!;
  assert.equal(replIso.result?.isError, false, replIso.result?.content?.[0]?.text);
  // SAFETY: test script returns a plain object of `typeof` strings.
  const parsedGlobals = JSON.parse(replIso.result?.content?.[0]?.text ?? '{}') as Record<string, string>;
  assert.deepEqual(parsedGlobals, {
    computer: 'object',
    browser: 'undefined',
    web: 'undefined',
    machine: 'undefined',
    process: 'undefined',
    require: 'undefined',
    fs: 'undefined',
  });
  assert.deepEqual(replIso.result?.content?.[1], { type: 'image', data: fakePngB64, mimeType: 'image/png' });

  // Verify store()/load() persists across repl calls, dwell app.wait(ms) returns a fresh read, and punctuation shortcuts work.
  const replStoreRes = (await send({
    jsonrpc: '2.0',
    id: 12,
    method: 'tools/call',
    params: {
      name: 'repl',
      arguments: {
        code: `
          const app = computer.getApp("SampleApp");
          const dwelt = await app.wait(60);
          await app.press("cmd+,");
          await app.press("ArrowDown");
          await app.press("shift+ArrowRight");
          await app.press("*");
          await app.press("PageDown", { modifiers: ["ctrl"] });
          await app.press({ key: "PageDown", modifiers: ["ctrl"] });
          await computer.wait(50);
          const tree = await app.read();
          const refMatch = tree.match(/\\[(@[0-9a-f]+:e\\d+)\\]/);
          await computer.click(refMatch[1]);
          return { seen: load("seenApps"), dwelt };
        `,
      },
    },
  }))!;
  assert.equal(replStoreRes.result?.isError, false, replStoreRes.result?.content?.[0]?.text);
  assert.match(replStoreRes.result?.content?.[0]?.text ?? '', /SampleApp/);
  assert.match(replStoreRes.result?.content?.[0]?.text ?? '', /Waited 60 ms\./);

  // Unknown tools (including removed standalone `computer` and `browser`) fail closed.
  for (const name of ['computer', 'browser']) {
    const unknownTool = (await send({
      jsonrpc: '2.0',
      id: `unknown-${name}`,
      method: 'tools/call',
      params: { name, arguments: { action: 'apps' } },
    }))!;
    assert.equal(unknownTool.result?.isError, true);
  }

  input.end();
  await serving;
});

test('computer-use-mcp-cli.ts --print-manifest emits exact deterministic manifest matching live initialize + tools/list', async () => {
  const cliPath = fileURLToPath(new URL('./computer-use-mcp-cli.ts', import.meta.url));
  const { stdout } = await execFileAsync(process.execPath, [cliPath, '--print-manifest']);
  const printed = JSON.parse(stdout) as {
    instructions: string;
    tools: { name: string; description: string; inputSchema: unknown }[];
  };
  assert.deepEqual(
    printed.tools.map((tool) => tool.name),
    ['repl'],
  );
  const replSpec = printed.tools[0]!;
  assert.match(replSpec.description, /readNodes\(/);
  assert.match(replSpec.description, /find\(/);
  assert.match(printed.instructions, /background mode by default/i);
  assert.match(printed.instructions, /foreground\(\)/);

  const server = await createComputerMcpServer({
    driver: makeFakeDriver({
      apps: [],
      tree: { title: '', nodes: [] },
      shot: { data: '', mimeType: 'image/png', width: 1, height: 1 },
    }),
  });
  try {
    const init = await Effect.runPromise(handle(server.target, 'n1', 'initialize', {}, 1));
    const listed = await Effect.runPromise(handle(server.target, 'n1', 'tools/list', {}, 2));
    assert.equal(printed.instructions, (init as { instructions: string }).instructions);
    assert.deepEqual(printed.tools, (listed as { tools: unknown[] }).tools);
  } finally {
    await server.close();
  }
});

test('a dependent batch stops on uncertain delivery and reads the attempted window', async (t) => {
  const app = { id: 'local.fixture', name: 'Fixture', signer: 'Fixture', running: true };
  const trace: string[] = [];
  const makeTree = (windowId?: number | string) => ({
    title: windowId === 42 ? 'Requested document' : 'Other document',
    windowId: windowId ?? 17,
    nodes: ['Prepare', 'Advance'].map((label, i) => ({
      id: String(i + 1),
      role: 'AXButton',
      label,
      depth: 0,
      verbs: ['click' as const],
    })),
  });
  const server = await createComputerMcpServer({
    allowedApps: [app.id],
    driver: Layer.succeed(Driver, {
      kind: 'memory',
      permissions: () => Effect.succeed({ accessibility: 'granted', screen: 'granted' }),
      apps: () => Effect.succeed([app]),
      windows: () =>
        Effect.succeed([
          { id: 17, title: 'Other document', focused: true, minimized: false },
          { id: 42, title: 'Requested document', focused: false, minimized: false },
        ]),
      open: () => Effect.void,
      read: (_app, _surface, meta) =>
        Effect.sync(() => {
          trace.push(`read:${meta?.windowId ?? 'default'}`);
          return makeTree(meta?.windowId);
        }),
      act: (_app, step) =>
        Effect.sync(() => {
          trace.push(`click:${step.node}`);
          return { effect: 'partial' as const, delivered_count: 1, summary: 'the GUI did not confirm the effect' };
        }),
      screenshot: (_app, meta) =>
        Effect.succeed({
          data: 'AA==',
          mimeType: 'image/png',
          width: 10,
          height: 10,
          tree: makeTree(meta?.windowId),
        }),
    }),
  });
  t.after(() => server.close());
  let id = 0;
  const runRepl = (code: string) =>
    Effect.runPromise(handle(server.target, 'window-probe', 'tools/call', { name: 'repl', arguments: { code } }, ++id));
  await Effect.runPromise(handle(server.target, 'window-probe', 'initialize', {}, ++id));
  const replyText = (reply: Awaited<ReturnType<typeof runRepl>>) =>
    (reply as { content?: { text?: string }[] }).content?.[0]?.text ?? '';

  const state = await runRepl(`return await computer.read(${JSON.stringify(app.id)}, { windowId: 42 });`);
  const refs = [...replyText(state).matchAll(/\[(@[0-9a-f]+:e[12])\]/g)].map((m) => m[1]!);
  assert.equal(refs.length, 2, replyText(state));
  trace.length = 0;
  const batch = await runRepl(
    `return await computer.batch(${JSON.stringify(app.id)}, ${JSON.stringify(refs.map((ref) => ({ action: 'click', ref })))});`,
  );
  assert.deepEqual(trace, ['click:1', 'read:42']);
  assert.match(replyText(batch), /paused.*partial/i);
  assert.match(replyText(batch), /Requested document/);
  assert.doesNotMatch(replyText(batch), /did 2 of 2/i);
});

test('an allowed app exposes its windows and can capture the explicitly selected one', async (t) => {
  const server = await createComputerMcpServer({
    allowedApps: ['Fixture'],
    findInstalled: async () => undefined,
    driver: Layer.succeed(Driver, {
      kind: 'memory',
      permissions: () => Effect.succeed({ accessibility: 'granted', screen: 'granted' }),
      apps: () =>
        Effect.succeed([
          { id: 'fixture', name: 'Fixture', signer: '', running: true },
          { id: 'excluded', name: 'Excluded', signer: '', running: true },
        ]),
      windows: (app) =>
        Effect.sync(() => {
          assert.equal(app, 'fixture');
          return [{ id: 42, title: 'Requested document', focused: false, minimized: false }];
        }),
      open: () => Effect.void,
      read: () => Effect.die('unexpected read'),
      act: () => Effect.die('unexpected act'),
      screenshot: (_app, meta) =>
        Effect.sync(() => {
          assert.equal(meta?.windowId, 42);
          return {
            data: 'AA==',
            mimeType: 'image/png',
            width: 10,
            height: 10,
            tree: { title: 'Requested document', windowId: 42, nodes: [] },
          };
        }),
    }),
  });
  t.after(() => server.close());
  let id = 0;
  const run = (method: string, args = {}) =>
    Effect.runPromise(handle(server.target, 'windows-test', method, args, ++id));
  await run('initialize');
  const windows = await run('tools/call', {
    name: 'repl',
    arguments: {
      code: 'console.log(await computer.getApp("Fixture").listWindows())',
      title: 'Find document',
    },
  });
  assert.match(JSON.stringify(windows), /Requested document/);
  const denied = await run('tools/call', {
    name: 'repl',
    arguments: { code: 'return await computer.getApp("Excluded").listWindows();' },
  });
  assert.match(JSON.stringify(denied), /Excluded is off limits/);
  assert.doesNotMatch(JSON.stringify(denied), /No app matches|computah-error/);
  const deniedCode = await run('tools/call', {
    name: 'repl',
    arguments: {
      code: 'try { await computer.getApp("Excluded").listWindows(); } catch (e) { return `${e.code}:${e.refusal}`; }',
    },
  });
  assert.match(JSON.stringify(deniedCode), /blocked:blocked_app/);
  const typo = await run('tools/call', {
    name: 'repl',
    arguments: { code: 'return await computer.getApp("Exclded").listWindows();' },
  });
  assert.match(JSON.stringify(typo), /No app matches/);
  const shot = await run('tools/call', {
    name: 'repl',
    arguments: { code: 'return await computer.getApp("Fixture").screenshot({ windowId: 42 });' },
  });
  assert.match(JSON.stringify(shot), /Requested document/);
});

test('repeated observations in one app preserve the latest ref in another app', async (t) => {
  const amber = { id: 'org.example.amber', name: 'Amber', signer: 'Fixture', running: true };
  const cobalt = { id: 'org.example.cobalt', name: 'Cobalt', signer: 'Fixture', running: true };
  const acted: string[] = [];
  const server = await createComputerMcpServer({
    allowedApps: [amber.id, cobalt.id],
    driver: makeFakeDriver({
      apps: [amber, cobalt],
      tree: { title: 'Document', nodes: [{ id: '1', role: 'AXButton', label: 'Mark', depth: 0, verbs: ['click'] }] },
      shot: { data: 'AA==', mimeType: 'image/png', width: 1, height: 1 },
      onAct: (app) => acted.push(app),
    }),
  });
  t.after(() => server.close());
  let id = 0;
  await Effect.runPromise(handle(server.target, 'observation-retention', 'initialize', {}, ++id));
  const call = (code: string) =>
    Effect.runPromise(
      handle(server.target, 'observation-retention', 'tools/call', { name: 'repl', arguments: { code } }, ++id),
    );
  const first = await call(`return await computer.read(${JSON.stringify(amber.id)});`);
  const ref = /(@[a-f0-9]+:e1)/.exec(JSON.stringify(first))?.[1];
  assert(ref);
  for (let i = 0; i < 5; i++) await call(`return await computer.read(${JSON.stringify(cobalt.id)});`);
  await call(`return await computer.click(${JSON.stringify(ref)});`);
  assert.deepEqual(acted, [amber.id]);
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
  const server = await createComputerMcpServer({ allowedApps: [app], supervisor: helper });
  t.after(() => server.close());
  let id = 0;
  await Effect.runPromise(handle(server.target, 'native-wire', 'initialize', {}, ++id));
  const run = async (action: string, args: Record<string, import('../contracts/json.ts').Json> = {}) => {
    const payload = { action, app, ...args };
    const code = `return await __computerStructured(${JSON.stringify(payload)}).then(r => r.text);`;
    const reply = (await Effect.runPromise(
      handle(server.target, 'native-wire', 'tools/call', { name: 'repl', arguments: { code } }, ++id),
    )) as { content?: { text?: string }[]; isError?: boolean };
    return { text: reply.content?.[0]?.text ?? '', isError: reply.isError ?? false };
  };
  assert.match((await run('windows')).text, new RegExp(wideId));
  assert.match((await run('read', { windowId: wideId })).text, /AT-SPI document/);
  assert.match((await run('wait', { surface: 'sheet', text: 'Receipt is ready', timeoutMs: 300 })).text, /^Found/);
  assert.equal(
    (await run('wait', { surface: 'sheet', text: 'Receipt is ready', state: 'absent', timeoutMs: 250 })).isError,
    true,
  );
  const unobserved = await run('wait', { windowId: 99, text: 'Unobserved', state: 'absent', timeoutMs: 250 });
  assert.equal(unobserved.isError, true);
  assert.match(unobserved.text, /incomplete/i);
  const dense = await run('read', { windowId: 99 });
  assert.match(dense.text, /Fixture row 1 /);
  assert.doesNotMatch(dense.text, /Fixture row 2 /);
  assert.match(dense.text, /Tree incomplete/);
  const huge = await run('read', { windowId: 100 });
  assert(Buffer.byteLength(huge.text) <= 32_768);
  assert.match(huge.text, /Tree incomplete/);
  t.diagnostic(
    `Observation sizes: ${Buffer.byteLength(dense.text)} bytes (one shown row), ${Buffer.byteLength(huge.text)} bytes (UTF-8 cap)`,
  );
  const projected = await run('read', { query: 'Mark count' });
  assert.match(projected.text, /:e2\] Mark count 0/);
  assert.doesNotMatch(projected.text, /Mark item/);

  const state = await run('read');
  const ref = /\[(@[a-f0-9]+:e1)\]/.exec(state.text)?.[1];
  assert(ref, state.text);
  const wrongWindow = await run('click', { ref, windowId: 99 });
  assert.equal(wrongWindow.isError, true);
  assert.match(wrongWindow.text, /does not belong to the specified window/);
  const wrongApp = await run('click', { ref, app: 'Other fixture' });
  assert.equal(wrongApp.isError, true);
  assert.match(wrongApp.text, /does not belong to the specified app/);
  const click = await run('batch', {
    windowId: '41',
    steps: [
      { action: 'click', ref },
      { action: 'click', ref },
    ],
  });
  assert.equal(click.isError, true);
  assert.match(click.text, /unverifiable|may have taken effect/i);
  assert.match((await run('read')).text, /Mark count 1/);
  assert(helper.activeLeases().length > 0);
  assert.match((await run('stop')).text, /release/i);
  assert.equal(helper.activeLeases().length, 0);
});

test('an action verifies a scoped outcome with its readback and never repeats input', async (t) => {
  const app = { id: 'org.example.document-fixture', name: 'Document Fixture', signer: '', running: true };
  type Case = {
    name: string;
    expect: import('../contracts/json.ts').Json;
    mode: string;
    result: RegExp;
    reads: number;
    error: boolean;
  };
  const cases: Case[] = [
    {
      name: 'immediate match reuses the one readback',
      expect: { kind: 'text', text: 'Saved' },
      mode: 'instant',
      result: /Expected state observed.*unverifiable/i,
      reads: 1,
      error: false,
    },
    {
      name: 'delayed match polls but never repeats the click',
      expect: { kind: 'text', text: 'Saved', timeoutMs: 500 },
      mode: 'delayed',
      result: /Expected state observed/i,
      reads: 2,
      error: false,
    },
    {
      name: 'native confirmation does not satisfy a contrary expectation',
      expect: { kind: 'text', text: 'Saved', timeoutMs: 0 },
      mode: 'confirmed',
      result: /Expected state not observed.*native effect: confirmed/i,
      reads: 1,
      error: true,
    },
    {
      name: 'refusal cannot turn preexisting state into action success',
      expect: { kind: 'text', text: 'Saved', timeoutMs: 0 },
      mode: 'refused',
      result: /fixture refused input/i,
      reads: 1,
      error: true,
    },
    {
      name: 'absence is verified on a complete observation',
      expect: { kind: 'text', text: 'Draft', state: 'absent', timeoutMs: 0 },
      mode: 'instant',
      result: /Expected state observed/i,
      reads: 1,
      error: false,
    },
    {
      name: 'incomplete negative evidence is unknown',
      expect: { kind: 'text', text: 'Draft', state: 'absent', timeoutMs: 0 },
      mode: 'incomplete',
      result: /Could not verify expected state/i,
      reads: 1,
      error: true,
    },
    {
      name: 'secure values cannot prove a text match',
      expect: { kind: 'text', text: 'Saved', timeoutMs: 0 },
      mode: 'hidden',
      result: /Expected state not observed/i,
      reads: 1,
      error: true,
    },
    {
      name: 'checked state uses an exact label and explicit flag',
      expect: { kind: 'checked', label: 'Auto save', checked: true },
      mode: 'instant',
      result: /Expected state observed/i,
      reads: 1,
      error: false,
    },
    {
      name: 'ambiguous labels are unknown',
      expect: { kind: 'checked', label: 'Auto save', checked: true, timeoutMs: 0 },
      mode: 'ambiguous',
      result: /Could not verify expected state/i,
      reads: 1,
      error: true,
    },
    {
      name: 'a different window is never used as proof',
      expect: { kind: 'text', text: 'Saved', timeoutMs: 0 },
      mode: 'wrong-window',
      result: /Could not verify expected state/i,
      reads: 1,
      error: true,
    },
    {
      name: 'a changed lease is never used as proof',
      expect: { kind: 'text', text: 'Saved', timeoutMs: 0 },
      mode: 'wrong-lease',
      result: /Could not verify expected state/i,
      reads: 1,
      error: true,
    },
  ];
  for (const c of cases)
    await t.test(c.name, async (sub) => {
      let actions = 0,
        reads = 0;
      const server = await createComputerMcpServer({
        allowedApps: [app.id],
        driver: Layer.succeed(Driver, {
          kind: 'memory',
          apps: () => Effect.succeed([app]),
          windows: () => Effect.succeed([]),
          permissions: () => Effect.succeed({ accessibility: 'granted', screen: 'granted' }),
          open: () => Effect.void,
          screenshot: () => Effect.die('must not capture an image to verify'),
          act: () =>
            Effect.gen(function* () {
              actions++;
              if (c.mode === 'refused') return yield* new DriverError({ message: 'Fixture refused input' });
              if (c.mode === 'confirmed') {
                return {
                  effect: 'confirmed' as const,
                  evidence: { kind: 'focus_changed' as const, detail: 'Focus updated' },
                };
              }
              return { effect: 'unverifiable' as const, summary: 'native dispatch' };
            }),
          read: (_app, surface, meta) =>
            Effect.sync(() => {
              assert.equal(surface, 'window');
              assert.equal(meta?.windowId, 42);
              reads++;
              const updated =
                actions > 0 &&
                (c.mode === 'instant' ||
                  c.mode === 'wrong-window' ||
                  c.mode === 'wrong-lease' ||
                  c.mode === 'refused' ||
                  (c.mode === 'delayed' && reads >= 3));
              return {
                title: 'Document',
                windowId: actions && c.mode === 'wrong-window' ? 17 : 42,
                leaseId: actions && c.mode === 'wrong-lease' ? 'replacement' : 'test',
                snapshotId: String(reads),
                generation: 1,
                traversalComplete: c.mode !== 'incomplete',
                nodes: [
                  { id: '1', role: 'AXButton', label: 'Save', depth: 0, verbs: ['click' as const] },
                  {
                    id: '2',
                    role: 'AXStaticText',
                    label: updated ? 'Saved' : c.mode === 'incomplete' ? 'Visible section' : 'Draft',
                    depth: 0,
                    verbs: [],
                  },
                  {
                    id: '3',
                    role: 'AXCheckBox',
                    label: 'Auto save',
                    depth: 0,
                    flags: [updated ? 'checked' : 'unchecked'],
                    verbs: [],
                  },
                  ...(c.mode === 'ambiguous'
                    ? [{ id: '4', role: 'AXCheckBox', label: 'Auto save', depth: 0, flags: ['checked'], verbs: [] }]
                    : []),
                  ...(c.mode === 'hidden'
                    ? [
                        {
                          id: '5',
                          role: 'AXTextField',
                          label: 'Secret',
                          depth: 0,
                          secure: true,
                          value: 'Saved',
                          verbs: [],
                        },
                      ]
                    : []),
                ],
              };
            }),
        }),
      });
      sub.after(() => server.close());
      let id = 0;
      await Effect.runPromise(handle(server.target, 'postcondition', 'initialize', {}, ++id));
      const run = (arguments_: import('../contracts/json.ts').Json) =>
        Effect.runPromise(
          handle(
            server.target,
            'postcondition',
            'tools/call',
            {
              name: 'repl',
              arguments: { code: `return await __computerStructured(${JSON.stringify(arguments_)}).then(r => r.text);` },
            },
            ++id,
          ),
        ) as Promise<{ content?: { text?: string }[]; isError?: boolean }>;
      const initial = await run({ action: 'read', app: app.id, windowId: 42 });
      const ref = /\[(@[a-f0-9]+:e1)\]/.exec(initial.content?.[0]?.text ?? '')?.[1];
      assert(ref);
      const result = await run({ action: 'click', ref, expect: c.expect });
      assert.match(result.content?.[0]?.text ?? '', c.result);
      assert.equal(result.isError, c.error);
      assert.equal(actions, 1);
      assert.equal(reads - 1, c.reads);
    });
});

test('QuickJS app scroll supports window center, element refs, and point overloads', async (t) => {
  const app = { id: 'org.example.reader', name: 'Reader', signer: 'Example', running: true };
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
    nodes: [{ id: 'scrollpane', role: 'AXScrollArea', label: 'Document', depth: 0, verbs: ['scroll'] }],
  };
  const server = await createComputerMcpServer({
    allowedApps: [app.id],
    driver: Layer.succeed(Driver, {
      kind: 'memory',
      permissions: () => Effect.succeed({ accessibility: 'granted', screen: 'granted' }),
      apps: () => Effect.succeed([app]),
      windows: () => Effect.succeed([]),
      open: () => Effect.void,
      read: () => Effect.succeed(tree),
      act: (_app, step) =>
        Effect.sync(() => {
          steps.push(step);
          return { effect: 'unverifiable' as const, summary: 'dispatched' };
        }),
      screenshot: () => Effect.succeed({ data: 'AA==', mimeType: 'image/png', width: 1600, height: 1200, tree }),
    }),
  });
  t.after(() => server.close());
  const code = `
    const app = computer.getApp("Reader");
    const { nodes: [pane] } = await app.readNodes({ windowId: 12 });
    await app.scroll("down", 3);
    await app.scroll(pane.ref, "down", 3);
    await app.scroll({ ref: pane.ref }, "up", 5);
    await app.scroll({ x: 400, y: 400 }, "left", 2);
    await app.scroll({ x: 500, y: 500, direction: "right", amount: 7 });
    await app.scroll({ direction: "up", amount: 1 });
  `;
  const reply = (await Effect.runPromise(
    handle(server.target, 'repl-scroll', 'tools/call', { name: 'repl', arguments: { code } }, 1),
  )) as { content?: { text?: string }[]; isError?: boolean };
  assert.equal(reply.isError ?? false, false, reply.content?.[0]?.text);
  assert.deepEqual(
    steps.map(({ value, amount, node, point }) => [value, amount, node ?? point]),
    [
      ['down', 3, { x: 800, y: 600 }],
      ['down', 3, 'scrollpane'],
      ['up', 5, 'scrollpane'],
      ['left', 2, { x: 400, y: 400 }],
      ['right', 7, { x: 500, y: 500 }],
      ['up', 1, { x: 800, y: 600 }],
    ],
  );
});

test('REPL drag accepts point, ref, {point}/{toPoint}, {from, to}, and computer.drag(app, ...)', async (t) => {
  const app = { id: 'org.example.canvas', name: 'Canvas', signer: 'Dev', running: true };
  const steps: Step[] = [];
  const tree: Tree = {
    title: 'Board',
    windowId: 12,
    leaseId: 'lease',
    snapshotId: 'snap',
    bounds: { x: 0, y: 0, width: 1600, height: 1200 },
    scaleX: 1,
    scaleY: 1,
    imageWidth: 1600,
    imageHeight: 1200,
    nodes: [
      { id: 'card1', role: 'AXGroup', label: 'Card 1', depth: 0, verbs: ['click', 'drag'] },
      { id: 'col2', role: 'AXGroup', label: 'Column 2', depth: 0, verbs: ['click', 'drag'] },
    ],
  };
  const server = await createComputerMcpServer({
    allowedApps: [app.id],
    driver: Layer.succeed(Driver, {
      kind: 'memory',
      permissions: () => Effect.succeed({ accessibility: 'granted', screen: 'granted' }),
      apps: () => Effect.succeed([app]),
      windows: () => Effect.succeed([{ id: 12, title: 'Board', focused: true, minimized: false }]),
      open: () => Effect.void,
      read: () => Effect.succeed(tree),
      act: (_app, step) =>
        Effect.sync(() => {
          steps.push(step);
          return { effect: 'unverifiable' as const, summary: 'dispatched' };
        }),
      screenshot: () => Effect.succeed({ data: 'AA==', mimeType: 'image/png', width: 1600, height: 1200, tree }),
    }),
  });
  t.after(() => server.close());
  const code = `
    const app = computer.getApp("Canvas");
    await app.screenshot({ windowId: 12 });
    const { nodes: [c1, c2] } = await app.readNodes({ windowId: 12 });
    await app.drag(c1.ref, c2.ref);
    await app.drag(c1.ref, { toPoint: { x: 300, y: 200 } });
    await app.drag({ x: 100, y: 120 }, { x: 400, y: 220 });
    await app.drag({ point: { x: 110, y: 130 } }, { x: 410, y: 230 });
    await app.drag({ from: { x: 120, y: 140 }, to: { x: 420, y: 240 } });
    await app.drag({ from: c1.ref, to: c2.ref });
    await computer.drag("Canvas", { x: 130, y: 150 }, { x: 430, y: 250 });
  `;
  const reply = (await Effect.runPromise(
    handle(server.target, 'repl-drag', 'tools/call', { name: 'repl', arguments: { code } }, 1),
  )) as { content?: { text?: string }[]; isError?: boolean };
  assert.equal(reply.isError ?? false, false, reply.content?.[0]?.text);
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
});

test('REPL exposes structured readNodes/find, preserves store() writes when a later line throws, allows computer.read().slice(), and foreground() returns fresh state', async (t) => {
  const app = { id: 'org.example.calc', name: 'SheetPad', signer: 'TDF', running: true };
  const server = await createComputerMcpServer({
    allowedApps: [app.id],
    driver: Layer.succeed(Driver, {
      kind: 'memory',
      permissions: () => Effect.succeed({ accessibility: 'granted', screen: 'granted' }),
      apps: () => Effect.succeed([app]),
      windows: () => Effect.succeed([{ id: 12, title: 'Budget.csv', focused: true, minimized: false }]),
      open: () => Effect.void,
      read: (_app, _surface, meta) =>
        Effect.succeed({
          title: 'Budget.csv',
          windowId: meta?.windowId ?? 12,
          nodes: [
            {
              id: '1',
              role: 'AXTextField',
              label: 'Search Field',
              value: 'Q1',
              depth: 0,
              flags: ['settable'],
              verbs: ['click', 'type'],
              bounds: { x: 10, y: 10, width: 80, height: 24 },
            },
            {
              id: '2',
              role: 'AXButton',
              label: 'Save',
              depth: 0,
              verbs: ['click'],
            },
          ],
        }),
      act: () => Effect.succeed({ effect: 'unverifiable' as const, summary: 'dispatched' }),
      screenshot: () => Effect.succeed({ data: 'AA==', mimeType: 'image/png', width: 10, height: 10 }),
    }),
  });
  t.after(() => server.close());
  let id = 0;
  const runRepl = async (code: string) => {
    const reply = (await Effect.runPromise(
      handle(server.target, 'repl-overhaul', 'tools/call', { name: 'repl', arguments: { code } }, ++id),
    )) as { content?: { text?: string }[]; isError?: boolean };
    return { text: reply.content?.[0]?.text ?? '', isError: reply.isError ?? false };
  };
  await Effect.runPromise(handle(server.target, 'repl-overhaul', 'initialize', {}, ++id));

  // 1. Structured readNodes/find + computer.read().slice() + foreground() returning fresh state.
  const structured = await runRepl(`
    const calc = computer.getApp("SheetPad");
    const data = await calc.readNodes(undefined, { windowId: 77 });
    const boxes = await calc.find({ role: "AXTextField", label: "Search Field" }, undefined, { windowId: 77 });
    const head = (await computer.read("SheetPad", undefined, { windowId: 77 })).slice(0, 8);
    const fg = await calc.foreground({ windowId: 12 });
    return {
      windowId: data.windowId,
      firstNode: data.nodes[0],
      foundRef: boxes[0]?.ref,
      foundVerbs: boxes[0]?.verbs,
      head,
      fgHasWindow: fg.includes("Budget.csv") && fg.includes("Search Field"),
    };
  `);
  assert.equal(structured.isError, false, structured.text);
  const parsed = JSON.parse(structured.text) as {
    windowId: number;
    firstNode: { ref: string; value: string; bounds?: { width: number } };
    foundRef: string;
    foundVerbs: string[];
    head: string;
    fgHasWindow: boolean;
  };
  assert.equal(parsed.windowId, 77);
  assert.equal(parsed.firstNode.value, 'Q1');
  assert.equal(parsed.firstNode.bounds?.width, 80);
  assert.match(parsed.foundRef, /^@[0-9a-f]+:e1$/);
  assert.deepEqual(parsed.foundVerbs, ['click', 'type']);
  assert.equal(parsed.head, 'SheetPad');
  assert.equal(parsed.fgHasWindow, true);

  // 2. store() writes survive a later throw in the same repl call!
  const threw = await runRepl(`
    store("checkpoint", { tab: "Summary", done: true });
    throw new Error("simulated step failure");
  `);
  assert.equal(threw.isError, true);
  assert.match(threw.text, /simulated step failure/);

  const recovered = await runRepl(`return load("checkpoint");`);
  assert.equal(recovered.isError, false, recovered.text);
  assert.deepEqual(JSON.parse(recovered.text), { tab: 'Summary', done: true });
});

test('install and uninstall cleanly round-trip across cursor, opencode, codex, antigravity, and claude-desktop without disturbing other servers', () => {
  const home = mkdtempSync(join(tmpdir(), 'computah-install-test-'));
  try {
    // Pre-populate existing user entries in cursor + codex to ensure we never clobber them.
    mkdirSync(join(home, '.cursor'), { recursive: true });
    writeFileSync(
      join(home, '.cursor', 'mcp.json'),
      JSON.stringify({ mcpServers: { other: { command: 'node', args: ['other.js'] } } }, null, 2),
    );
    mkdirSync(join(home, '.codex'), { recursive: true });
    writeFileSync(
      join(home, '.codex', 'config.toml'),
      '[mcp_servers.other]\ncommand = "node"\nargs = ["other.js"]\n',
    );

    for (const client of ['cursor', 'opencode', 'codex', 'antigravity', 'claude-desktop'] as const) {
      const msg = applyInstallConfig(client, { homeDir: home, entryPath: '/tmp/computah-cli.js', allowedApps: ['Notes'] });
      assert.match(msg, /Updated|Appended/);
      const rmMsg = applyUninstallConfig(client, { homeDir: home });
      assert.match(rmMsg, /Removed/);
    }

    const cursorAfter = JSON.parse(readFileSync(join(home, '.cursor', 'mcp.json'), 'utf8'));
    assert.deepEqual(cursorAfter.mcpServers, { other: { command: 'node', args: ['other.js'] } });
    const codexAfter = readFileSync(join(home, '.codex', 'config.toml'), 'utf8');
    assert.match(codexAfter, /\[mcp_servers\.other\]/);
    assert.doesNotMatch(codexAfter, /\[mcp_servers\.computah\]/);
  } finally {
    rmSync(home, { recursive: true, force: true });
  }
});

test('parseCliArgs handles eval, uninstall, --deny-app, --scrub-cards, and createComputah SDK eval()', async () => {
  const evalArgs = parseCliArgs(['eval', 'return 42;', '--json', '--deny-app', 'Mail', '--scrub-cards']);
  assert.equal(evalArgs.evalCode, 'return 42;');
  assert.equal(evalArgs.json, true);
  assert.deepEqual(evalArgs.deniedApps, ['Mail']);
  assert.equal(evalArgs.scrubCards, true);

  const uninstallArgs = parseCliArgs(['uninstall', 'antigravity']);
  assert.equal(uninstallArgs.uninstallClient, 'antigravity');

  const remoteArgs = parseCliArgs([
    '--http',
    '--port',
    '4318',
    '--token-file',
    '/tmp/tok',
    '--helper-ssh',
    'user@box',
    '--remote-bin',
    '/opt/computah',
  ]);
  assert.equal(remoteArgs.transport, 'http');
  assert.equal(remoteArgs.httpPort, 4318);
  assert.equal(remoteArgs.tokenFile, '/tmp/tok');
  assert.equal(remoteArgs.helperPath, 'ssh');
  assert.deepEqual(remoteArgs.helperArgs, ['-T', '-o', 'BatchMode=yes', '--', 'user@box', '/opt/computah']);

  const cu = await createComputah({
    driver: makeFakeDriver({
      apps: [{ id: 'com.demo.app', name: 'DemoApp', signer: 'Apple', running: true }],
      tree: { title: 'Demo', nodes: [] },
      shot: { data: '', mimeType: 'image/png', width: 1, height: 1 },
    }),
  });
  try {
    const res = await cu.eval('return await computer.listApps();');
    assert.equal(res.ok, true, res.text);
    assert.match(res.text, /DemoApp/);
  } finally {
    await cu.close();
  }
});

test('setFrame({ displayId }) resolves target display visibleBounds (including negative origins)', async () => {
  const seenBounds: { x: number; y: number; width: number; height: number }[] = [];
  const cu = await createComputah({
    driver: Layer.succeed(Driver, {
      kind: 'memory',
      permissions: () => Effect.succeed({ accessibility: 'granted', screen: 'granted' }),
      displays: () =>
        Effect.succeed([
          {
            id: 1,
            bounds: { x: 0, y: 0, width: 1800, height: 1169 },
            visibleBounds: { x: 0, y: 39, width: 1800, height: 1130 },
            scale: 2,
            isMain: true,
          },
          {
            id: 5,
            bounds: { x: 843, y: -1440, width: 2560, height: 1440 },
            visibleBounds: { x: 843, y: -1440, width: 2560, height: 1440 },
            scale: 1,
            isMain: false,
          },
        ]),
      apps: () => Effect.succeed([{ id: 'com.demo.app', name: 'DemoApp', signer: 'Apple', running: true }]),
      windows: () => Effect.succeed([{ id: 7, title: 'Doc', focused: true, minimized: false }]),
      open: () => Effect.void,
      read: () => Effect.succeed({ title: 'Doc', windowId: 7, nodes: [] }),
      act: (_app, step) =>
        Effect.sync(() => {
          if (step.verb === 'set_frame' && step.bounds) seenBounds.push(step.bounds);
          return {
            effect: 'confirmed' as const,
            evidence: { kind: 'window_state_changed' as const, detail: 'frame_updated' },
          };
        }),
      screenshot: () => Effect.succeed({ data: '', mimeType: 'image/png', width: 1, height: 1 }),
    }),
  });
  try {
    const res = await cu.eval(`
      const app = computer.getApp("DemoApp");
      await app.readNodes();
      await app.setFrame({ displayId: 5, x: 40, y: 60, width: 1000, height: 700 });
      await app.setFrame({ displayId: 5, width: 1000, height: 700 });
      return "ok";
    `);
    assert.equal(res.ok, true, res.text);
    assert.deepEqual(seenBounds, [
      { x: 883, y: -1380, width: 1000, height: 700 },
      { x: 1623, y: -1070, width: 1000, height: 700 },
    ]);
  } finally {
    await cu.close();
  }
});

test('HTTP GET /preview/stream requires Bearer auth, streams multipart JPEG, forwards ifChangedHash, and stops on disconnect', async () => {
  const seenHashes: (string | undefined)[] = [];
  const server = await createComputerMcpServer({
    driver: Layer.succeed(Driver, {
      kind: 'memory',
      permissions: () => Effect.succeed({ accessibility: 'granted', screen: 'granted' }),
      apps: () => Effect.succeed([{ id: 'com.demo.app', name: 'DemoApp', signer: 'Apple', running: true }]),
      windows: () => Effect.succeed([{ id: 7, title: 'Doc', focused: true, minimized: false }]),
      open: () => Effect.void,
      read: () => Effect.succeed({ title: 'Doc', windowId: 7, nodes: [] }),
      act: () =>
        Effect.succeed({
          effect: 'confirmed' as const,
          evidence: { kind: 'window_state_changed' as const, detail: 'ok' },
        }),
      screenshot: () => Effect.succeed({ data: '', mimeType: 'image/jpeg', width: 1, height: 1 }),
    }),
  });
  let calls = 0;
  try {
    await Effect.runPromise(
      Effect.scoped(
        Effect.gen(function* () {
          let resolveSecondCall!: () => void;
          const secondCallDone = new Promise<void>((r) => {
            resolveSecondCall = r;
          });
          const addr = yield* server.serveHttp({
            previewFrame: async (req) => {
              calls += 1;
              seenHashes.push(req.ifChangedHash);
              if (calls === 1) {
                return { dataUrl: 'data:image/jpeg;base64,/9j/4AAQ', frameHash: 'h1', unchanged: false };
              }
              if (calls === 2) resolveSecondCall();
              return { frameHash: 'h1', unchanged: true };
            },
          });
          const streamUrl = addr.url.replace(/\/mcp$/, '/preview/stream?app=DemoApp&fps=5');

          // Unauthorized must be 401.
          const unauth = yield* Effect.promise(() => fetch(streamUrl));
          assert.equal(unauth.status, 401);

          // Authorized streams multipart JPEG and stops cleanly on abort.
          const ac = new AbortController();
          const res = yield* Effect.promise(() =>
            fetch(streamUrl, {
              headers: { authorization: `Bearer ${addr.token}` },
              signal: ac.signal,
            }),
          );
          assert.equal(res.status, 200);
          assert.ok((res.headers.get('content-type') ?? '').includes('multipart/x-mixed-replace'));
          const reader = res.body!.getReader();
          const firstChunk = yield* Effect.promise(() => reader.read());
          const text = Buffer.from(firstChunk.value ?? []).toString('latin1');
          assert.ok(text.includes('--computah-frame'));
          assert.ok(text.includes('Content-Type: image/jpeg'));
          // Deterministically wait for the 2nd dedup poll before aborting so dedup is always verified.
          yield* Effect.promise(() =>
            Promise.race([
              secondCallDone,
              new Promise<void>((_, rej) => setTimeout(() => rej(new Error('timed out waiting for 2nd preview poll')), 2000)),
            ]),
          );
          ac.abort();
          yield* Effect.promise(() => reader.cancel().catch(() => undefined));
          const callsAtClose = calls;
          yield* Effect.promise(() => new Promise((r) => setTimeout(r, 300)));
          assert.ok(calls >= 2);
          assert.ok(calls - callsAtClose <= 1, `expected polling to halt on disconnect (before=${callsAtClose}, after=${calls})`);
          assert.equal(seenHashes[0], undefined);
          assert.equal(seenHashes[1], 'h1');
        }),
      ),
    );
  } finally {
    await server.close();
  }
});

test('findInstalledLinuxApp (.desktop scan) and findInstalledWindowsApp (.exe/AUMID/name) resolve closed apps cleanly', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'computah-desktop-'));
  try {
    writeFileSync(
      join(dir, 'org.mozilla.firefox.desktop'),
      '[Desktop Entry]\nType=Application\nName=Firefox Web Browser\nExec=/usr/bin/firefox %u\nStartupWMClass=firefox\n',
    );
    writeFileSync(
      join(dir, 'libreoffice-calc-target.desktop.src'),
      '[Desktop Entry]\nType=Application\nName=LibreOffice Calc\nExec=libreoffice --calc %U\nStartupWMClass=libreoffice-calc\n',
    );
    // Debian/Ubuntu packages install symlinked `.desktop` entries under `/usr/share/applications`.
    symlinkSync(join(dir, 'libreoffice-calc-target.desktop.src'), join(dir, 'libreoffice-calc.desktop'));
    writeFileSync(
      join(dir, 'libreoffice-startcenter.desktop'),
      '[Desktop Entry]\nType=Application\nName=LibreOffice\nExec=libreoffice %U\nStartupWMClass=libreoffice-startcenter\n',
    );
    writeFileSync(
      join(dir, 'chromium-browser.desktop'),
      '[Desktop Entry]\nType=Application\nName=Chromium Web Browser\nExec=/usr/bin/chromium-browser %U\nStartupWMClass=chromium-browser\n',
    );
    writeFileSync(
      join(dir, 'hidden-tool.desktop'),
      '[Desktop Entry]\nType=Application\nName=Hidden Tool\nExec=/usr/bin/hidden\nNoDisplay=true\n',
    );
    const ff = await findInstalledLinuxApp('Firefox Web Browser', [dir]);
    assert.deepEqual(ff, { id: 'org.mozilla.firefox', name: 'Firefox Web Browser', signer: 'unverified', running: false });
    const ffByExec = await findInstalledLinuxApp('firefox', [dir]);
    assert.equal(ffByExec?.id, 'org.mozilla.firefox');
    const calc = await findInstalledLinuxApp('LibreOffice Calc', [dir]);
    assert.deepEqual(calc, { id: 'libreoffice-calc', name: 'LibreOffice Calc', signer: 'unverified', running: false });
    const calcByStem = await findInstalledLinuxApp('libreoffice-calc', [dir]);
    assert.equal(calcByStem?.id, 'libreoffice-calc');
    const officeSuite = await findInstalledLinuxApp('LibreOffice', [dir]);
    assert.deepEqual(officeSuite, {
      id: 'libreoffice-startcenter',
      name: 'LibreOffice',
      signer: 'unverified',
      running: false,
    });
    const chromium = await findInstalledLinuxApp('Chromium', [dir]);
    assert.deepEqual(chromium, {
      id: 'chromium-browser',
      name: 'Chromium Web Browser',
      signer: 'unverified',
      running: false,
    });
    const hidden = await findInstalledLinuxApp('Hidden Tool', [dir]);
    assert.equal(hidden, undefined);

    // Allowlist matches hyphen/space variants and Linux `-browser` suffixes without admitting generic-runtime spoofs.
    assert.equal(matchesAllowedApp({ id: 'soffice.bin', name: 'libreoffice-calc' }, ['LibreOffice Calc']), true);
    assert.equal(matchesAllowedApp({ id: 'chromium-browser', name: 'Chromium Web Browser' }, ['Chromium']), true);
    assert.equal(matchesAllowedApp({ id: 'python3#42', name: 'LibreOffice Calc' }, ['LibreOffice Calc']), false);

    const notepad = await findInstalledWindowsApp('Notepad');
    assert.deepEqual(notepad, { id: 'notepad.exe', name: 'Notepad', signer: 'unverified', running: false });
    const customExe = await findInstalledWindowsApp('mytool.exe');
    assert.equal(customExe?.id, 'mytool.exe');
    const uwp = await findInstalledWindowsApp('Microsoft.WindowsCalculator_8wekyb3d8bbwe!App');
    assert.equal(uwp?.id, 'Microsoft.WindowsCalculator_8wekyb3d8bbwe!App');
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('computer.createDisplay() and computer.removeDisplay() round-trip virtual display metadata', async () => {
  const removedIds: number[] = [];
  const cu = await createComputah({
    driver: Layer.succeed(Driver, {
      kind: 'memory',
      permissions: () => Effect.succeed({ accessibility: 'granted', screen: 'granted' }),
      createDisplay: (opts) =>
        Effect.succeed({
          id: 99,
          bounds: { x: 3403, y: 0, width: opts.width ?? 1920, height: opts.height ?? 1080 },
          visibleBounds: { x: 3403, y: 0, width: opts.width ?? 1920, height: opts.height ?? 1080 },
          scale: opts.hiDpi === false ? 1 : 2,
          isMain: false,
        }),
      removeDisplay: (id) =>
        Effect.sync(() => {
          removedIds.push(id);
          return id === 99;
        }),
      apps: () => Effect.succeed([]),
      windows: () => Effect.succeed([]),
      open: () => Effect.void,
      read: () => Effect.succeed({ title: '', windowId: 1, nodes: [] }),
      act: () =>
        Effect.succeed({
          effect: 'confirmed' as const,
          evidence: { kind: 'window_state_changed' as const, detail: 'ok' },
        }),
      screenshot: () => Effect.succeed({ data: '', mimeType: 'image/jpeg', width: 1, height: 1 }),
    }),
  });
  try {
    const res = await cu.eval(`
      const d = await computer.createDisplay({ width: 1600, height: 900, hiDpi: false });
      const ok = await computer.removeDisplay(d.id);
      return JSON.stringify({ id: d.id, width: d.bounds.width, scale: d.scale, ok });
    `);
    assert.equal(res.ok, true, res.text);
    assert.match(res.text, /"id":99/);
    assert.match(res.text, /"width":1600/);
    assert.match(res.text, /"scale":1/);
    assert.match(res.text, /"ok":true/);
    assert.deepEqual(removedIds, [99]);
  } finally {
    await cu.close();
  }
});

test('parseCliArgs handles eval flags in any order, eval stdin with flags, and rejects invalid args', () => {
  const stdinJson = parseCliArgs(['eval', '--json']);
  assert.equal(stdinJson.evalStdin, true);
  assert.equal(stdinJson.evalCode, undefined);
  assert.equal(stdinJson.json, true);

  const stdinScoped = parseCliArgs(['eval', '--app', 'Calculator', '--deny-app', 'Mail', '--scrub-cards', '--json']);
  assert.equal(stdinScoped.evalStdin, true);
  assert.deepEqual(stdinScoped.allowedApps, ['Calculator']);
  assert.deepEqual(stdinScoped.deniedApps, ['Mail']);
  assert.equal(stdinScoped.scrubCards, true);
  assert.equal(stdinScoped.json, true);

  const flagsBeforeCode = parseCliArgs(['eval', '--app', 'Calculator', 'return await computer.listApps();']);
  assert.equal(flagsBeforeCode.evalCode, 'return await computer.listApps();');
  assert.equal(flagsBeforeCode.evalStdin, undefined);
  assert.deepEqual(flagsBeforeCode.allowedApps, ['Calculator']);

  const codeBeforeFlags = parseCliArgs(['eval', 'return 1 + 1;', '--app', 'Calculator', '--json']);
  assert.equal(codeBeforeFlags.evalCode, 'return 1 + 1;');
  assert.equal(codeBeforeFlags.evalStdin, undefined);
  assert.deepEqual(codeBeforeFlags.allowedApps, ['Calculator']);
  assert.equal(codeBeforeFlags.json, true);

  const dashScript = parseCliArgs(['eval', '--json', '--', '-1 + 2']);
  assert.equal(dashScript.evalCode, '-1 + 2');
  assert.equal(dashScript.json, true);

  const fileAfterFlag = parseCliArgs(['eval', '--json', '-f', 'script.js']);
  assert.equal(fileAfterFlag.evalFile, 'script.js');
  assert.equal(fileAfterFlag.evalStdin, undefined);
  assert.equal(fileAfterFlag.json, true);

  assert.throws(() => parseCliArgs(['eval', '--unknown-flag']), /Unknown argument/);
  assert.throws(() => parseCliArgs(['eval', 'return 1;', 'extra']), /Unknown argument/);
  assert.throws(() => parseCliArgs(['eval', '-f', 'a.js', 'return 1;']), /Unknown argument/);
});

test('install client preserves repeatable --deny-app, --scrub-cards, and avoids Homebrew Cellar node paths', () => {
  const home = mkdtempSync(join(tmpdir(), 'computah-install-flags-'));
  try {
    const fakeBrew = join(home, 'brew');
    const fakeBrewPosix = fakeBrew.replace(/\\/g, '/');
    const fakeCellarNode = `${fakeBrewPosix}/Cellar/node/26.13.0_2/bin/node`;
    const fakeStableNode = `${fakeBrewPosix}/bin/node`;
    mkdirSync(join(fakeBrew, 'bin'), { recursive: true });
    writeFileSync(join(fakeBrew, 'bin', 'node'), '');

    const rendered = renderInstallInstructions('cursor', {
      entryPath: '/tmp/computah-cli.js',
      allowedApps: ['Calculator'],
      deniedApps: ['System Settings', 'Mail'],
      scrubCards: true,
      nodePath: fakeCellarNode,
    });
    const jsonStart = rendered.indexOf('{');
    const parsed = JSON.parse(rendered.slice(jsonStart)) as { 'computah-driver': { command: string; args: string[] } };
    assert.deepEqual(parsed['computah-driver'].args, [
      '/tmp/computah-cli.js',
      '--app',
      'Calculator',
      '--deny-app',
      'System Settings',
      '--deny-app',
      'Mail',
      '--scrub-cards',
    ]);
    assert.equal(parsed['computah-driver'].command, fakeStableNode);

    const claudeOut = renderInstallInstructions('claude', {
      entryPath: '/tmp/computah-cli.js',
      allowedApps: ['Calculator'],
      deniedApps: ['System Settings'],
      scrubCards: true,
      nodePath: fakeCellarNode,
    });
    assert.match(claudeOut, /--deny-app "System Settings" --scrub-cards/);
    assert.ok(claudeOut.includes(fakeStableNode));

    applyInstallConfig('cursor', {
      homeDir: home,
      entryPath: '/tmp/computah-cli.js',
      allowedApps: ['Calculator'],
      deniedApps: ['System Settings', 'Mail'],
      scrubCards: true,
      nodePath: fakeCellarNode,
    });
    const cursorCfg = JSON.parse(readFileSync(join(home, '.cursor', 'mcp.json'), 'utf8')) as {
      mcpServers: { 'computah-driver': { command: string; args: string[] } };
    };
    assert.deepEqual(cursorCfg.mcpServers['computah-driver'].args, [
      '/tmp/computah-cli.js',
      '--app',
      'Calculator',
      '--deny-app',
      'System Settings',
      '--deny-app',
      'Mail',
      '--scrub-cards',
    ]);
    assert.equal(cursorCfg.mcpServers['computah-driver'].command, fakeStableNode);

    applyInstallConfig('codex', {
      homeDir: home,
      entryPath: '/tmp/computah-cli.js',
      deniedApps: ['System Settings'],
      scrubCards: true,
      nodePath: fakeCellarNode,
    });
    const codexCfg = readFileSync(join(home, '.codex', 'config.toml'), 'utf8');
    assert.match(codexCfg, /"--deny-app","System Settings","--scrub-cards"/);
    assert.ok(codexCfg.includes(JSON.stringify(fakeStableNode)));
  } finally {
    rmSync(home, { recursive: true, force: true });
  }
});

test('resolvePortableNodePath normalizes Homebrew Cellar paths without breaking non-Cellar binaries', () => {
  assert.equal(
    resolvePortableNodePath(
      '/opt/homebrew/Cellar/node/26.13.0_2/bin/node',
      (p) => p === '/opt/homebrew/bin/node',
    ),
    '/opt/homebrew/bin/node',
  );
  assert.equal(
    resolvePortableNodePath(
      '/opt/homebrew/Cellar/node/26.13.0_2/bin/node',
      (p) => p === '/opt/homebrew/opt/node/bin/node',
    ),
    '/opt/homebrew/opt/node/bin/node',
  );
  assert.equal(
    resolvePortableNodePath(
      '/usr/local/Cellar/node/22.12.0/bin/node',
      (p) => p === '/usr/local/bin/node',
    ),
    '/usr/local/bin/node',
  );
  assert.equal(
    resolvePortableNodePath(
      '/opt/homebrew/Cellar/node@22/22.14.0/bin/node',
      (p) => p === '/opt/homebrew/bin/node' || p === '/opt/homebrew/opt/node@22/bin/node',
    ),
    '/opt/homebrew/opt/node@22/bin/node',
  );
  assert.equal(
    resolvePortableNodePath('/opt/homebrew/Cellar/node/26.13.0_2/bin/node', () => false),
    '/opt/homebrew/Cellar/node/26.13.0_2/bin/node',
  );
  assert.equal(resolvePortableNodePath('/usr/bin/node', () => true), '/usr/bin/node');
  // nvm / fnm / volta / asdf / mise normalization avoids version-pinned paths
  assert.equal(resolvePortableNodePath('/Users/alice/.nvm/versions/node/v24.18.0/bin/node', () => false), 'node');
  assert.equal(
    resolvePortableNodePath(
      '/Users/alice/.nvm/versions/node/v24.18.0/bin/node',
      (p) => p === '/Users/alice/.nvm/current/bin/node',
    ),
    '/Users/alice/.nvm/current/bin/node',
  );
  assert.equal(
    resolvePortableNodePath(
      '/Users/alice/.volta/tools/image/node/24.1.0/bin/node',
      (p) => p === '/Users/alice/.volta/bin/node',
    ),
    '/Users/alice/.volta/bin/node',
  );
});

test('resolveInstalledHelperPathSync never selects a Node CLI symlink named computah', (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'computah-symlink-test-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const jsCli = join(dir, 'cli.js');
  writeFileSync(jsCli, '#!/usr/bin/env node\nconsole.log("not native");\n', 'utf8');
  const binDir = join(dir, 'bin');
  mkdirSync(binDir, { recursive: true });
  const shim = join(binDir, 'computah');
  symlinkSync(jsCli, shim);

  const realNative = join(dir, 'repo', 'target', 'release', 'computah');
  mkdirSync(join(dir, 'repo', 'target', 'release'), { recursive: true });
  writeFileSync(realNative, Buffer.from([0xcf, 0xfa, 0xed, 0xfe, 0x00, 0x00]));

  const resolved = resolveInstalledHelperPathSync({
    homeDir: join(dir, 'home'),
    execPath: join(dir, 'node'),
    scriptPath: shim,
    repoRoot: join(dir, 'repo'),
    platform: 'darwin',
  });
  assert.equal(resolved, realNative);
});

test('parseCliArgs unions --deny-app with COMPUTAH_DENY_APPS and supports --allow-host-app', () => {
  const prevDeny = process.env.COMPUTAH_DENY_APPS;
  const prevAllow = process.env.COMPUTAH_ALLOW_HOST_APP;
  try {
    process.env.COMPUTAH_DENY_APPS = 'Safari,Mail';
    delete process.env.COMPUTAH_ALLOW_HOST_APP;
    const parsed = parseCliArgs(['--deny-app', 'Notes', '--deny-app', 'Safari']);
    assert.deepEqual(parsed.deniedApps, ['Safari', 'Mail', 'Notes']);
    assert.equal(parsed.allowHostApp, undefined);

    const optOut = parseCliArgs(['--allow-host-app']);
    assert.equal(optOut.allowHostApp, true);
  } finally {
    if (prevDeny === undefined) delete process.env.COMPUTAH_DENY_APPS;
    else process.env.COMPUTAH_DENY_APPS = prevDeny;
    if (prevAllow === undefined) delete process.env.COMPUTAH_ALLOW_HOST_APP;
    else process.env.COMPUTAH_ALLOW_HOST_APP = prevAllow;
  }
});

test('install codex handles comments, quoted headers, sub-tables, .bak backups, and opencode JSONC', (t) => {
  const home = mkdtempSync(join(tmpdir(), 'computah-toml-jsonc-'));
  t.after(() => rmSync(home, { recursive: true, force: true }));
  mkdirSync(join(home, '.codex'), { recursive: true });
  const codexPath = join(home, '.codex', 'config.toml');
  writeFileSync(
    codexPath,
    [
      '[mcp_servers.other]',
      'command = "other"',
      '',
      '[mcp_servers."computah-driver"] # existing comment',
      'command = "old-node"',
      '[mcp_servers."computah-driver".env]',
      'FOO = "bar"',
      '',
    ].join('\n'),
  );
  applyInstallConfig('codex', { homeDir: home, entryPath: '/opt/cli.js', nodePath: '/usr/bin/node' });
  const afterInstall = readFileSync(codexPath, 'utf8');
  assert.ok(existsSync(`${codexPath}.bak`), 'backup file should be created before overwrite');
  assert.equal((afterInstall.match(/\[mcp_servers\.(?:"computah-driver"|computah-driver)\]/g) ?? []).length, 1);
  assert.doesNotMatch(afterInstall, /old-node/);
  assert.doesNotMatch(afterInstall, /FOO = "bar"/);
  assert.match(afterInstall, /\[mcp_servers\.other\]/);

  applyUninstallConfig('codex', { homeDir: home });
  const afterUninstall = readFileSync(codexPath, 'utf8');
  assert.doesNotMatch(afterUninstall, /computah-driver/);
  assert.match(afterUninstall, /\[mcp_servers\.other\]/);

  mkdirSync(join(home, '.config', 'opencode'), { recursive: true });
  const opencodePath = join(home, '.config', 'opencode', 'opencode.json');
  writeFileSync(
    opencodePath,
    `{\n  // user comment\n  "mcp": {\n    "keep": { "type": "local", /* inline */ },\n  },\n}\n`,
  );
  applyInstallConfig('opencode', { homeDir: home, entryPath: '/opt/cli.js', nodePath: '/usr/bin/node' });
  const opencodeCfg = JSON.parse(readFileSync(opencodePath, 'utf8')) as { mcp: Record<string, unknown> };
  assert.ok('keep' in opencodeCfg.mcp);
  assert.ok('computah-driver' in opencodeCfg.mcp);
});

test('MCP HTTP enforces Origin validation, returns 403 for denied preview, and caps concurrent preview streams', async (t) => {
  const server = await createComputerMcpServer({ allowedApps: [], allowHostApp: true });
  t.after(() => server.close());

  let releaseFrames!: () => void;
  const hold = new Promise<void>((r) => {
    releaseFrames = r;
  });

  await Effect.runPromise(
    Effect.scoped(
      Effect.gen(function* () {
        const { url, token } = yield* server.serveHttp({
          previewFrame: async (req) => {
            if (req.app === 'DeniedApp') throw new PreviewHttpError(403, 'denied');
            if (!req.ifChangedHash) {
              return { dataUrl: 'data:image/jpeg;base64,/9j/4AAQ', frameHash: 'h1' };
            }
            await hold;
            return { unchanged: true, frameHash: 'h1' };
          },
        });
        const base = url.replace(/\/mcp$/, '');

        // 1. Cross-origin request is rejected with 403
        const evilRes = yield* Effect.promise(() =>
          fetch(url, {
            method: 'POST',
            headers: {
              authorization: `Bearer ${token}`,
              origin: 'https://evil.example',
              'content-type': 'application/json',
            },
            body: JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'ping' }),
          }),
        );
        assert.equal(evilRes.status, 403);

        // 2. Loopback Origin succeeds
        const localRes = yield* Effect.promise(() =>
          fetch(url, {
            method: 'POST',
            headers: {
              authorization: `Bearer ${token}`,
              origin: 'http://127.0.0.1:5173',
              'content-type': 'application/json',
            },
            body: JSON.stringify({ jsonrpc: '2.0', id: 2, method: 'ping' }),
          }),
        );
        assert.equal(localRes.status, 200);

        // 3. Denied app preview returns 403 JSON (never 200 with 0 bytes)
        const deniedPrev = yield* Effect.promise(() =>
          fetch(`${base}/preview/stream?app=DeniedApp`, {
            headers: { authorization: `Bearer ${token}` },
          }),
        );
        assert.equal(deniedPrev.status, 403);

        // 4. Exceeding MAX_PREVIEW_STREAMS returns 429
        const controllers: AbortController[] = [];
        try {
          for (let i = 0; i < MAX_PREVIEW_STREAMS; i++) {
            const ac = new AbortController();
            controllers.push(ac);
            const res = yield* Effect.promise(() =>
              fetch(`${base}/preview/stream?app=AllowedApp`, {
                headers: { authorization: `Bearer ${token}` },
                signal: ac.signal,
              }),
            );
            assert.equal(res.status, 200);
          }
          const overflow = yield* Effect.promise(() =>
            fetch(`${base}/preview/stream?app=AllowedApp`, {
              headers: { authorization: `Bearer ${token}` },
            }),
          );
          assert.equal(overflow.status, 429);
        } finally {
          releaseFrames();
          for (const ac of controllers) ac.abort();
        }
      }),
    ),
  );
});

test('app.text preserves newlines, supports from/length paging, refuses password fields, and scrubs cards', async () => {
  const longDoc = Array.from({ length: 40 }, (_, i) => `Paragraph ${i + 1}: value=${1000 + i}`).join('\n');
  const cardDoc = 'Line 1\nCard: 4532 0151 1283 0366\nLine 3';
  let sawReadTextCall = false;
  const driver = Layer.succeed(Driver, {
    kind: 'memory',
    permissions: () => Effect.succeed({ accessibility: 'granted', screen: 'granted' }),
    apps: () =>
      Effect.succeed([{ id: 'com.apple.TextEdit', name: 'TextEdit', signer: 'Apple', running: true }]),
    windows: () =>
      Effect.succeed([
        {
          id: 42,
          title: 'Notes.txt',
          bounds: { x: 0, y: 0, width: 800, height: 600 },
          focused: true,
          minimized: false,
        },
      ]),
    open: () => Effect.void,
    read: () =>
      Effect.succeed({
        title: 'Notes.txt',
        windowId: 42,
        snapshotId: 'snap-1',
        leaseId: 'lease-1',
        generation: 1,
        traversalComplete: true,
        nodes: [
          {
            id: '1',
            role: 'AXTextArea',
            label: 'Document',
            value: longDoc.slice(0, 200),
            depth: 1,
            verbs: ['type', 'click'],
            pin: { leaseId: 'lease-1', snapshotId: 'snap-1', generation: 1, elementId: 1, elementToken: 'tok-1' },
          },
          {
            id: '2',
            role: 'AXSecureTextField',
            label: 'Password',
            secure: true,
            depth: 1,
            verbs: ['type', 'click'],
            pin: { leaseId: 'lease-1', snapshotId: 'snap-1', generation: 1, elementId: 2, elementToken: 'tok-2' },
          },
          {
            id: '3',
            role: 'AXTextArea',
            label: 'Receipt',
            value: cardDoc,
            depth: 1,
            verbs: ['type', 'click'],
            pin: { leaseId: 'lease-1', snapshotId: 'snap-1', generation: 1, elementId: 3, elementToken: 'tok-3' },
          },
        ],
      }),
    readText: (_app, pin, opts) => {
      sawReadTextCall = true;
      const src = pin.elementId === 1 ? longDoc : cardDoc;
      const from = opts.from ?? 0;
      const len = opts.length ?? 32_768;
      const slice = src.slice(from, from + len);
      return Effect.succeed({
        text: slice,
        from,
        length: slice.length,
        totalChars: src.length,
        truncated: from + len < src.length,
      });
    },
    act: () => Effect.succeed({ effect: 'unverifiable', summary: 'ok' }),
    screenshot: () => Effect.succeed({ data: 'iVBORw0KGgo=', mimeType: 'image/png', width: 100, height: 100 }),
  });

  const cu = await createComputah({ driver, scrubCards: true });
  try {
    const res = await cu.eval(`
      const app = computer.getApp("TextEdit");
      const byTitle = await app.find({ role: "AXTextArea", title: "Receipt" });
      const byName = await app.find({ name: "Document" });
      const { nodes } = await app.readNodes();
      const docNode = nodes.find((n) => n.label === "Document");
      const full = await app.text(docNode);
      const page = await app.text(docNode.ref, { from: 0, length: 24 });
      let pwErr = "";
      try {
        await app.text(nodes.find((n) => n.label === "Password"));
      } catch (e) {
        pwErr = String(e.message || e);
      }
      const receipt = await app.text(nodes.find((n) => n.label === "Receipt"));
      let shotErr = "";
      try {
        await app.screenshot();
      } catch (e) {
        shotErr = String(e.message || e);
      }
      return JSON.stringify({
        byTitleLabels: byTitle.map((n) => n.label),
        byNameLabels: byName.map((n) => n.label),
        hasP33: full.includes("Paragraph 33: value=1032"),
        lineCount: full.split("\\n").length,
        page,
        pwErr,
        receipt,
        shotErr,
      });
    `);
    assert.equal(res.ok, true, res.text);
    assert.equal(sawReadTextCall, true);
    const parsed = JSON.parse(res.text) as {
      byTitleLabels: string[];
      byNameLabels: string[];
      hasP33: boolean;
      lineCount: number;
      page: string;
      pwErr: string;
      receipt: string;
      shotErr: string;
    };
    assert.deepEqual(parsed.byTitleLabels, ['Receipt']);
    assert.deepEqual(parsed.byNameLabels, ['Document']);
    assert.equal(parsed.hasP33, true);
    assert.equal(parsed.lineCount, 40);
    assert.equal(parsed.page, longDoc.slice(0, 24));
    assert.match(parsed.pwErr, /password or sensitive/i);
    assert.ok(!parsed.receipt.includes('4532'));
    assert.ok(parsed.receipt.includes('\n'));
    assert.match(parsed.shotErr, /paused|card|sensitive/i);
  } finally {
    await cu.close();
  }
});

test('bare windows auto-attach a calibrated screenshot on open() and read() while normal AX apps skip it', async () => {
  let bareShotCount = 0;
  let normalShotCount = 0;
  const driver = Layer.succeed(Driver, {
    kind: 'memory',
    permissions: () => Effect.succeed({ accessibility: 'granted', screen: 'granted' }),
    apps: () =>
      Effect.succeed([
        { id: 'org.example.bare', name: 'CanvasApp', signer: 'Test', running: true },
        { id: 'org.example.normal', name: 'FormApp', signer: 'Test', running: true },
      ]),
    windows: (appId) =>
      Effect.succeed([
        {
          id: appId === 'org.example.bare' ? 10 : 20,
          title: appId === 'org.example.bare' ? 'Canvas' : 'Form',
          bounds: { x: 0, y: 0, width: 800, height: 600 },
          focused: true,
          minimized: false,
        },
      ]),
    open: () => Effect.void,
    read: (appId) => {
      if (appId === 'org.example.bare') {
        return Effect.succeed({
          title: 'Canvas',
          windowId: 10,
          bounds: { x: 0, y: 0, width: 800, height: 600 },
          traversalComplete: true,
          nodes: [
            { id: '1', role: 'AXWindow', label: 'Canvas', depth: 0, verbs: ['click'] },
            { id: '2', role: 'AXButton', label: '', depth: 1, verbs: ['click'] },
            { id: '3', role: 'AXStaticText', label: 'Canvas', depth: 1, verbs: ['click'] },
            { id: '4', role: 'AXMenuBar', label: '', depth: 0, verbs: [] },
            { id: '5', role: 'AXMenuBarItem', label: 'File', depth: 1, verbs: ['click'] },
          ],
        });
      }
      return Effect.succeed({
        title: 'Form',
        windowId: 20,
        bounds: { x: 0, y: 0, width: 800, height: 600 },
        traversalComplete: true,
        nodes: [
          { id: '1', role: 'AXWindow', label: 'Form', depth: 0, verbs: ['click'] },
          { id: '2', role: 'AXButton', label: 'Submit', depth: 1, verbs: ['click'] },
        ],
      });
    },
    screenshot: (appId) => {
      if (appId === 'org.example.bare') {
        bareShotCount += 1;
        return Effect.succeed({
          data: 'iVBORw0KGgo=',
          mimeType: 'image/jpeg',
          width: 800,
          height: 600,
          tree: {
            title: 'Canvas',
            windowId: 10,
            bounds: { x: 0, y: 0, width: 800, height: 600 },
            imageWidth: 800,
            imageHeight: 600,
            traversalComplete: true,
            nodes: [
              { id: '1', role: 'AXWindow', label: 'Canvas', depth: 0, verbs: ['click'] },
              { id: '2', role: 'AXButton', label: '', depth: 1, verbs: ['click'] },
              { id: '5', role: 'AXMenuBarItem', label: 'File', depth: 1, verbs: ['click'] },
            ],
          },
        });
      }
      normalShotCount += 1;
      return Effect.succeed({ data: 'iVBORw0KGgo=', mimeType: 'image/jpeg', width: 800, height: 600 });
    },
    act: () => Effect.succeed({ effect: 'unverifiable', summary: 'clicked' }),
  });

  const cu = await createComputah({ driver });
  try {
    const bareRes = await cu.eval(`
      const c = computer.getApp("CanvasApp");
      const txt = await c.open();
      await c.click({ x: 120, y: 240 });
      return txt;
    `);
    assert.equal(bareRes.ok, true, bareRes.text);
    assert.equal(bareShotCount, 1);
    assert.equal(bareRes.images.length, 1);
    assert.match(bareRes.text, /Screenshot of CanvasApp, 800×600/);

    const normalRes = await cu.eval(`
      const f = computer.getApp("FormApp");
      await f.open();
      return await f.read();
    `);
    assert.equal(normalRes.ok, true, normalRes.text);
    assert.equal(normalShotCount, 0);
    assert.equal(normalRes.images.length, 0);
  } finally {
    await cu.close();
  }
});

test('code-mode prelude supports point-target type/press, scroll options object, and wait({ ms })', async () => {
  const seenActions: Array<Record<string, unknown>> = [];
  const driver = Layer.succeed(Driver, {
    kind: 'memory',
    apps: () => Effect.succeed([{ id: 'org.example.grid', name: 'Grid', signer: '', running: true }]),
    windows: () =>
      Effect.succeed([
        { id: 10, title: 'Grid', bounds: { x: 0, y: 0, width: 800, height: 600 }, focused: true, minimized: false },
      ]),
    permissions: () => Effect.succeed({ accessibility: 'granted', screen: 'granted' }),
    open: () => Effect.void,
    read: () =>
      Effect.succeed({
        title: 'Grid',
        windowId: 10,
        bounds: { x: 0, y: 0, width: 800, height: 600 },
        traversalComplete: true,
        nodes: [{ id: '1', role: 'AXWindow', label: 'Grid', depth: 0, verbs: ['click'] }],
      }),
    screenshot: () =>
      Effect.succeed({
        data: 'iVBORw0KGgo=',
        mimeType: 'image/jpeg',
        width: 800,
        height: 600,
        tree: {
          title: 'Grid',
          windowId: 10,
          bounds: { x: 0, y: 0, width: 800, height: 600 },
          imageWidth: 800,
          imageHeight: 600,
          scaleX: 1,
          scaleY: 1,
          traversalComplete: true,
          nodes: [{ id: '1', role: 'AXWindow', label: 'Grid', depth: 0, verbs: ['click'] }],
        },
      }),
    act: (_app, step) => {
      seenActions.push(step as unknown as Record<string, unknown>);
      return Effect.succeed({ effect: 'unverifiable', summary: 'ok' });
    },
  });

  const cu = await createComputah({ driver });
  try {
    const res = await cu.eval(`
      const g = computer.getApp("Grid");
      await g.screenshot();
      await g.type({ x: 80, y: 118 }, "E2\\n", { mode: "keys" });
      await g.press({ x: 60, y: 167 }, "Shift+ArrowRight");
      await g.scroll({ x: 400, y: 300 }, { direction: "right", amount: 15 });
      await g.wait({ ms: 50 });
      return "ok";
    `);
    assert.equal(res.ok, true, res.text);
    const verbs = seenActions.map((s) => s.verb);
    assert.deepEqual(verbs, ['click', 'type', 'click', 'press', 'scroll']);
    assert.deepEqual(seenActions[0]?.point, { x: 80, y: 118 });
    assert.equal(seenActions[1]?.value, 'E2\n');
    assert.equal(seenActions[1]?.mode, 'keys');
    assert.deepEqual(seenActions[2]?.point, { x: 60, y: 167 });
    assert.equal(seenActions[3]?.value, 'Shift+ArrowRight');
    assert.equal(seenActions[4]?.value, 'right');
    assert.equal(seenActions[4]?.amount, 15);
  } finally {
    await cu.close();
  }
});

test('sibling visible windows are surfaced on read/screenshot and type({ref}, text) + press({keys}) work cleanly', async () => {
  const seenActions: Array<Record<string, unknown>> = [];
  const driver = Layer.succeed(Driver, {
    kind: 'memory',
    apps: () => Effect.succeed([{ id: 'org.example.ledger', name: 'Ledger', signer: '', running: true }]),
    windows: () =>
      Effect.succeed([
        { id: 10, title: 'Main Ledger', bounds: { x: 0, y: 0, width: 900, height: 700 }, focused: true, minimized: false },
        { id: 22, title: 'Save changes?', bounds: { x: 200, y: 200, width: 320, height: 180 }, focused: false, minimized: false },
        { id: 26, title: '', bounds: { x: 220, y: 240, width: 530, height: 251 }, focused: false, minimized: false },
        { id: 23, title: '', bounds: { x: 0, y: 0, width: 40, height: 40 }, focused: false, minimized: false },
        { id: 24, title: 'Minimized', bounds: { x: 0, y: 0, width: 300, height: 200 }, focused: false, minimized: true },
        { id: 25, title: 'Other Space', bounds: { x: 0, y: 0, width: 300, height: 200 }, focused: false, minimized: false, offSpace: true },
      ]),
    permissions: () => Effect.succeed({ accessibility: 'granted', screen: 'granted' }),
    open: () => Effect.void,
    read: () =>
      Effect.succeed({
        title: 'Main Ledger',
        windowId: 10,
        bounds: { x: 0, y: 0, width: 900, height: 700 },
        traversalComplete: true,
        nodes: [
          { id: '1', role: 'AXWindow', label: 'Main Ledger', depth: 0, verbs: ['click'] },
          { id: '2', role: 'AXTextField', label: 'Name Box', depth: 1, flags: ['settable'], verbs: ['click', 'type', 'press'] },
        ],
      }),
    screenshot: () =>
      Effect.succeed({
        data: 'iVBORw0KGgo=',
        mimeType: 'image/jpeg',
        width: 900,
        height: 700,
        tree: {
          title: 'Main Ledger',
          windowId: 10,
          bounds: { x: 0, y: 0, width: 900, height: 700 },
          imageWidth: 900,
          imageHeight: 700,
          scaleX: 1,
          scaleY: 1,
          traversalComplete: true,
          nodes: [
            { id: '1', role: 'AXWindow', label: 'Main Ledger', depth: 0, verbs: ['click'] },
            { id: '2', role: 'AXTextField', label: 'Name Box', depth: 1, flags: ['settable'], verbs: ['click', 'type', 'press'] },
          ],
        },
      }),
    act: (_app, step) => {
      seenActions.push(step as unknown as Record<string, unknown>);
      return Effect.succeed({ effect: 'unverifiable', summary: 'ok' });
    },
  });

  const cu = await createComputah({ driver });
  try {
    const res = await cu.eval(`
      const l = computer.getApp("Ledger");
      const r = await l.read();
      const s = await l.screenshot();
      await l.type({ ref: "@1:e2" }, "E1\\n");
      await l.press({ keys: ["Meta", "z"] });
      return r + "\\n---\\n" + s;
    `);
    assert.equal(res.ok, true, res.text);
    assert.match(res.text, /Other visible windows in Ledger: id=22 “Save changes\?”, id=26 \(untitled 530×251\)/);
    assert.doesNotMatch(res.text, /Minimized|Other Space|id=23/);
    assert.equal(seenActions[0]?.verb, 'type');
    assert.equal(seenActions[0]?.node, '2');
    assert.equal(seenActions[0]?.value, 'E1\n');
    assert.equal(seenActions[1]?.verb, 'press');
    assert.equal(seenActions[1]?.value, 'Meta+z');
  } finally {
    await cu.close();
  }
});

test('untargeted keyboard actions rebind cleanly after a transient modal window closes', async () => {
  let activeWindow = 108;
  const actSnapshots: Array<string | undefined> = [];
  const driver = Layer.succeed(Driver, {
    kind: 'memory',
    apps: () => Effect.succeed([{ id: 'org.example.calc', name: 'Calc', signer: '', running: true }]),
    windows: () =>
      Effect.succeed([
        { id: 61, title: 'Sheet.ods', bounds: { x: 0, y: 0, width: 900, height: 700 }, focused: true, minimized: false },
      ]),
    permissions: () => Effect.succeed({ accessibility: 'granted', screen: 'granted' }),
    open: () => Effect.void,
    read: (_app, _surface, meta) => {
      if (meta?.windowId === 108 && activeWindow !== 108) {
        return Effect.fail(new DriverError({ message: 'requested window 108 is not present in accessible windows (window_moved)' }));
      }
      const wid = activeWindow;
      return Effect.succeed({
        title: wid === 108 ? 'Confirmation' : 'Sheet.ods',
        windowId: wid,
        leaseId: 'lease-1',
        snapshotId: `snap-${wid}`,
        generation: 1,
        bounds: { x: 0, y: 0, width: 900, height: 700 },
        traversalComplete: true,
        nodes: [
          { id: '1', role: 'AXWindow', label: wid === 108 ? 'Confirmation' : 'Sheet.ods', depth: 0, verbs: ['press'] },
          { id: '2', role: 'AXButton', label: wid === 108 ? 'Yes' : 'Cell A1', depth: 1, verbs: ['click'] },
        ],
      });
    },
    screenshot: () => Effect.die('unexpected screenshot'),
    act: (_app, step) => {
      actSnapshots.push(step.snapshotPin?.snapshotId);
      if (step.snapshotPin?.snapshotId === 'snap-108') {
        activeWindow = 61;
        return Effect.fail(new DriverError({ message: 'window 108 is no longer present' }));
      }
      return Effect.succeed({ effect: 'unverifiable', summary: 'delivered' });
    },
  });

  const cu = await createComputah({ driver });
  try {
    const res = await cu.eval(`
      const c = computer.getApp("Calc");
      await c.read();
      return await c.press("Control+Home");
    `);
    assert.equal(res.ok, true, res.text);
    assert.deepEqual(actSnapshots, ['snap-108', 'snap-61']);
  } finally {
    await cu.close();
  }
});

test('empty keystroke type("") succeeds as a clean no-op while settable ref type(ref, "") still clears', async () => {
  const seenSteps: Array<{ verb: string; node?: string; value?: string; mode?: string }> = [];
  const driver = Layer.succeed(Driver, {
    kind: 'memory',
    apps: () => Effect.succeed([{ id: 'org.example.calc', name: 'Calc', signer: '', running: true }]),
    windows: () =>
      Effect.succeed([{ id: 64, title: 'Sheet', bounds: { x: 0, y: 0, width: 800, height: 600 }, focused: true, minimized: false }]),
    permissions: () => Effect.succeed({ accessibility: 'granted', screen: 'granted' }),
    open: () => Effect.void,
    read: () =>
      Effect.succeed({
        title: 'Sheet',
        windowId: 64,
        leaseId: 'lease-1',
        snapshotId: 'snap-64',
        generation: 1,
        bounds: { x: 0, y: 0, width: 800, height: 600 },
        traversalComplete: true,
        nodes: [
          { id: '1', role: 'AXWindow', label: 'Sheet', depth: 0, verbs: [] },
          { id: '2', role: 'AXTextField', label: 'Cell', value: 'old', depth: 1, flags: ['settable'], verbs: ['type'] },
        ],
      }),
    screenshot: () => Effect.die('unexpected screenshot'),
    act: (_app, step) => {
      seenSteps.push({
        verb: step.verb,
        ...(step.node ? { node: step.node } : {}),
        ...(step.value !== undefined ? { value: step.value } : {}),
        ...(step.mode ? { mode: step.mode } : {}),
      });
      return Effect.succeed({ effect: 'unverifiable', summary: 'ok' });
    },
  });

  const cu = await createComputah({ driver });
  try {
    const res = await cu.eval(`
      const c = computer.getApp("Calc");
      await c.read();
      const hits = await c.find({ query: "Cell", windowId: 64 });
      if (hits.length !== 1 || hits[0].role !== "AXTextField") {
        throw new Error("unexpected find({query}) hits: " + JSON.stringify(hits));
      }
      await c.type("", { mode: "keys" });
      await c.type("hello", { mode: "keys" });
      const cell = (await c.find({ label: "Cell" }))[0];
      await c.type(cell, "");
      return "ok";
    `);
    assert.equal(res.ok, true, res.text);
    assert.deepEqual(seenSteps, [
      { verb: 'type', value: 'hello', mode: 'keys' },
      { verb: 'type', node: '2', value: '' },
    ]);
  } finally {
    await cu.close();
  }
});

test('bare windows surface calibrated OCR, app.ocr()/app.zoom()/find() OCR fallback work, and find() ranks editable controls ahead of static text', async () => {
  const seenClicks: Array<unknown> = [];
  let dialogWindowId = 157;
  let requestedZoomRegion: unknown;
  const driver = Layer.succeed(Driver, {
    kind: 'memory',
    apps: () =>
      Effect.succeed([
        { id: 'org.example.canvas', name: 'CanvasApp', signer: '', running: true },
        { id: 'org.example.form', name: 'FormApp', signer: '', running: true },
      ]),
    windows: (appId) => {
      if (appId === 'org.example.canvas') {
        return Effect.succeed([
          { id: 100, title: 'Ledger', bounds: { x: 0, y: 0, width: 1000, height: 700 }, focused: true, minimized: false },
          { id: dialogWindowId, title: 'Reconcile', bounds: { x: 100, y: 100, width: 600, height: 420 }, focused: false, minimized: false },
        ]);
      }
      return Effect.succeed([
        { id: 201, title: 'Window A', bounds: { x: 0, y: 0, width: 800, height: 600 }, focused: true, minimized: false },
        { id: 202, title: 'Window B', bounds: { x: 50, y: 50, width: 800, height: 600 }, focused: false, minimized: false },
      ]);
    },
    permissions: () => Effect.succeed({ accessibility: 'granted', screen: 'granted' }),
    open: () => Effect.void,
    read: (appId, _surface, meta) => {
      if (appId === 'org.example.canvas') {
        if (meta?.windowId !== undefined && Number(meta.windowId) !== 100 && Number(meta.windowId) !== dialogWindowId) {
          return Effect.fail(
            new DriverError({ code: 'window_moved', message: `window ${meta.windowId} is no longer present` }),
          );
        }
        const wid = meta?.windowId !== undefined ? Number(meta.windowId) : 100;
        const title = wid === 100 ? 'Ledger' : 'Reconcile';
        return Effect.succeed({
          title,
          windowId: wid,
          bounds: { x: 0, y: 0, width: 1000, height: 700 },
          traversalComplete: true,
          nodes: [{ id: '1', role: 'AXWindow', label: title, depth: 0, verbs: ['click'] }],
        });
      }
      const wid = meta?.windowId !== undefined ? Number(meta.windowId) : 201;
      return Effect.succeed({
        title: wid === 201 ? 'Window A' : 'Window B',
        windowId: wid,
        bounds: { x: 0, y: 0, width: 800, height: 600 },
        traversalComplete: true,
        nodes: [
          { id: '1', role: 'AXStaticText', label: 'Room', value: 'Room', depth: 1, verbs: [] },
          { id: '2', role: 'AXTextField', label: 'Room', value: 'A1', depth: 1, flags: ['settable'], verbs: ['click', 'type'] },
        ],
      });
    },
    screenshot: (_appId, meta) => {
      if (meta?.region) requestedZoomRegion = meta.region;
      const wid = meta?.windowId !== undefined ? Number(meta.windowId) : 100;
      return Effect.succeed({
        data: 'iVBORw0KGgo=',
        mimeType: 'image/jpeg',
        width: meta?.region ? 400 : 1000,
        height: meta?.region ? 200 : 700,
        ...(meta?.region ? { region: meta.region } : {}),
        ocr: [
          { text: 'Reconcile', x: 940, y: 50, width: 90, height: 24, cx: 985, cy: 62 },
          { text: 'Finish', x: 520, y: 380, width: 70, height: 26, cx: 555, cy: 393 },
        ],
        tree: {
          title: wid === 100 ? 'Ledger' : 'Reconcile',
          windowId: wid,
          bounds: { x: 0, y: 0, width: 1000, height: 700 },
          imageWidth: 1000,
          imageHeight: 700,
          scaleX: 1,
          scaleY: 1,
          traversalComplete: true,
          nodes: [{ id: '1', role: 'AXWindow', label: wid === 100 ? 'Ledger' : 'Reconcile', depth: 0, verbs: ['click'] }],
        },
      });
    },
    ocr: (_appId, meta) => {
      const wid = meta?.windowId !== undefined ? Number(meta.windowId) : 100;
      return Effect.succeed({
        title: wid === 100 ? 'Ledger' : 'Reconcile',
        windowId: wid,
        bounds: { x: 0, y: 0, width: 1000, height: 700 },
        imageWidth: 1000,
        imageHeight: 700,
        scaleX: 1,
        scaleY: 1,
        traversalComplete: true,
        nodes: [{ id: '1', role: 'AXWindow', label: 'Ledger', depth: 0, verbs: ['click'] }],
        ocr: [{ text: 'Reconcile', x: 940, y: 50, width: 90, height: 24, cx: 985, cy: 62 }],
      });
    },
    act: (_appId, step) => {
      seenClicks.push(step.point ?? step.node);
      return Effect.succeed({ effect: 'unverifiable', summary: 'ok' });
    },
  });

  const cu = await createComputah({ driver });
  try {
    // 1. Bare window auto-OCR + find() OCR fallback + click(ocrHit) + zoom(region) + last-app computer.screenshot()
    const canvasRes = await cu.eval(`
      const c = computer.getApp("CanvasApp");
      const text = await c.read();
      if (!text.includes("Reconcile") || !text.includes("@(985, 62)")) {
        throw new Error("missing OCR text in bare window read: " + text);
      }
      const hits = await c.find("Reconcile");
      if (hits.length !== 1 || hits[0].cx !== 985 || hits[0].cy !== 62) {
        throw new Error("unexpected OCR find hits: " + JSON.stringify(hits));
      }
      await c.click(hits[0]);
      const ocrList = await c.ocr();
      if (ocrList.length !== 1 || ocrList[0].text !== "Reconcile") {
        throw new Error("unexpected app.ocr() result: " + JSON.stringify(ocrList));
      }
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
      return "ok";
    `);
    assert.equal(canvasRes.ok, true, canvasRes.text);
    assert.deepEqual(seenClicks, [
      { x: 985, y: 62 },
      { x: 555, y: 393 },
    ]);
    assert.deepEqual(requestedZoomRegion, { x: 400, y: 300, width: 400, height: 200 });

    // Simulate recreated Reconcile dialog (157 -> 160)
    dialogWindowId = 160;
    const reboundRes = await cu.eval(`
      const c = computer.getApp("CanvasApp");
      return await c.read({ windowId: 157 });
    `);
    assert.equal(reboundRes.ok, true, reboundRes.text);
    assert.match(reboundRes.text, /recreated as window 160/);

    // 2. find({ name: "Room" }) ranks AXTextField before AXStaticText, and bare "e2" is refused across 2 read windows
    const formRes = await cu.eval(`
      const f = computer.getApp("FormApp");
      const matches = await f.find({ name: "Room" });
      if (matches.length !== 2 || matches[0].role !== "AXTextField" || matches[1].role !== "AXStaticText") {
        throw new Error("expected editable control ranked first: " + JSON.stringify(matches));
      }
      await f.read({ windowId: 201 });
      await f.read({ windowId: 202 });
      let bareErr = "";
      try {
        await f.click("e2");
      } catch (e) {
        bareErr = String(e && e.message ? e.message : e);
      }
      if (!bareErr) throw new Error("expected ambiguous bare e2 across two windows to fail");
      return "ok";
    `);
    assert.equal(formRes.ok, true, formRes.text);
  } finally {
    await cu.close();
  }
});

test('untitled bare dialogs get OCR, calibration survives generation bumps, and select() works on menu items & empty combo boxes', async () => {
  let gen = 1;
  const recordedSteps: { readonly verb: string; readonly node?: string; readonly value?: string }[] = [];
  const driver = Layer.succeed(Driver, {
    kind: 'memory',
    permissions: () => Effect.succeed({ accessibility: 'granted', screen: 'granted' }),
    apps: () =>
      Effect.succeed([
        { id: 'org.example.dialog', name: 'DialogApp', signer: 'Test', running: true },
        { id: 'org.example.combo', name: 'ComboApp', signer: 'Test', running: true },
      ]),
    windows: (appId) =>
      Effect.succeed([
        {
          id: appId === 'org.example.dialog' ? 77 : 88,
          title: appId === 'org.example.dialog' ? '' : 'Combo',
          bounds: { x: 100, y: 100, width: 530, height: 251 },
          focused: true,
          minimized: false,
        },
      ]),
    open: () => Effect.void,
    read: (appId) => {
      if (appId === 'org.example.dialog') {
        return Effect.succeed({
          title: '',
          windowId: 77,
          leaseId: 'lease-d',
          snapshotId: `snap-${gen}`,
          generation: gen,
          bounds: { x: 100, y: 100, width: 530, height: 251 },
          scaleX: 2,
          scaleY: 2,
          traversalComplete: true,
          nodes: [
            { id: '1', role: 'AXWindow', label: '', depth: 0, verbs: ['click'] },
            { id: '2', role: 'AXButton', label: '', depth: 1, verbs: ['click'] },
            { id: '3', role: 'AXStaticText', label: '', depth: 1, verbs: [] },
          ],
        });
      }
      return Effect.succeed({
        title: 'Combo',
        windowId: 88,
        leaseId: 'lease-c',
        snapshotId: 'snap-c',
        generation: 1,
        bounds: { x: 0, y: 0, width: 400, height: 300 },
        traversalComplete: true,
        nodes: [
          { id: '1', role: 'frame', label: 'Combo', depth: 0, verbs: [] },
          { id: '2', role: 'combo_box', label: 'Team', depth: 1, verbs: ['select', 'click'] },
          { id: '3', role: 'menu_item', label: 'Research', depth: 2, verbs: ['click'] },
        ],
      });
    },
    screenshot: () =>
      Effect.succeed({
        data: 'iVBORw0KGgo=',
        mimeType: 'image/jpeg',
        width: 530,
        height: 251,
        tree: {
          title: '',
          windowId: 77,
          leaseId: 'lease-d',
          snapshotId: `snap-${gen}`,
          generation: gen,
          bounds: { x: 100, y: 100, width: 530, height: 251 },
          scaleX: 2,
          scaleY: 2,
          imageWidth: 530,
          imageHeight: 251,
          traversalComplete: true,
          nodes: [
            { id: '1', role: 'AXWindow', label: '', depth: 0, verbs: ['click'] },
            { id: '2', role: 'AXButton', label: '', depth: 1, verbs: ['click'] },
            { id: '3', role: 'AXStaticText', label: '', depth: 1, verbs: [] },
          ],
          ocr: [{ text: 'Save Changes', x: 380, y: 200, width: 100, height: 24, cx: 430, cy: 212, confidence: 0.99 }],
        },
      }),
    act: (_appId, step) => {
      recordedSteps.push({ verb: step.verb, node: step.node, value: step.value });
      return Effect.succeed({ effect: 'unverifiable', summary: 'ok' });
    },
  });

  const cu = await createComputah({ driver });
  try {
    // 1. Untitled bare dialog (empty AXStaticText "") gets automatic OCR
    const dlgRes = await cu.eval(`
      const d = computer.getApp("DialogApp");
      const text = await d.read();
      if (!text.includes("Save Changes")) throw new Error("expected OCR on untitled bare dialog: " + text);
      return "ok";
    `);
    assert.equal(dlgRes.ok, true, dlgRes.text);

    // 2. Generation bump on same window + identical bounds preserves calibration for coordinate clicks
    gen = 2;
    const clickRes = await cu.eval(`
      const d = computer.getApp("DialogApp");
      await d.read({ includeScreenshot: false });
      await d.click({ x: 430, y: 212 });
      return "ok";
    `);
    assert.equal(clickRes.ok, true, clickRes.text);

    // 3. select() on click-only menu_item normalizes empty value to click and non-empty to select
    const comboRes = await cu.eval(`
      const c = computer.getApp("ComboApp");
      await c.read();
      const [item] = await c.find({ role: "menu_item", label: "Research" });
      await c.select(item.ref);
      await c.select(item.ref, "Research");
      const [box] = await c.find({ role: "combo_box", label: "Team" });
      await c.select(box.ref, "");
      return "ok";
    `);
    assert.equal(comboRes.ok, true, comboRes.text);
    assert.deepEqual(recordedSteps.slice(-3), [
      { verb: 'click', node: '3', value: undefined },
      { verb: 'select', node: '3', value: 'Research' },
      { verb: 'select', node: '2', value: '' },
    ]);
  } finally {
    await cu.close();
  }
});

test('install --apply from the npx cache writes `npx -y computah-driver@<ver>` and keeps COMPUTAH_BIN (Revyl B1)', () => {
  const npxCli = '/Users/u/.npm/_npx/493395eba4349356/node_modules/computah-driver/dist/host/computer-use-mcp-cli.js';
  assert.deepEqual(resolveInstallLaunch(npxCli, './computah', '0.1.0', '/work'), {
    npxPackage: 'computah-driver@0.1.0',
    helperBin: resolve('/work', 'computah'),
  });
  assert.deepEqual(resolveInstallLaunch('/repo/mcp/dist/host/computer-use-mcp-cli.js', undefined, '0.1.0'), {});
  assert.match(MISSING_DRIVER_HINT, /github\.com\/kaanarici\/computah\/releases/);
  assert.match(MISSING_DRIVER_HINT, /COMPUTAH_BIN/);

  const home = mkdtempSync(join(tmpdir(), 'computah-install-launch-'));
  const launch = { npxPackage: 'computah-driver@0.1.0', helperBin: '/opt/computah' };
  const opts = { homeDir: home, entryPath: npxCli, nodePath: '/usr/bin/node', allowedApps: ['Notes'] };
  try {
    applyInstallWithLaunch('cursor', opts, launch);
    const cursor = JSON.parse(readFileSync(join(home, '.cursor', 'mcp.json'), 'utf8')).mcpServers['computah-driver'];
    assert.deepEqual(cursor, {
      command: 'npx',
      args: ['-y', 'computah-driver@0.1.0', '--app', 'Notes'],
      env: { COMPUTAH_BIN: '/opt/computah' },
    });

    applyInstallWithLaunch('opencode', opts, launch);
    const oc = JSON.parse(readFileSync(join(home, '.config', 'opencode', 'opencode.json'), 'utf8')).mcp['computah-driver'];
    assert.deepEqual(oc.command, ['npx', '-y', 'computah-driver@0.1.0', '--app', 'Notes']);
    assert.deepEqual(oc.environment, { COMPUTAH_BIN: '/opt/computah' });

    mkdirSync(join(home, '.codex'), { recursive: true });
    writeFileSync(join(home, '.codex', 'config.toml'), '[mcp_servers.other]\ncommand = "node"\n');
    applyInstallWithLaunch('codex', opts, launch);
    const codex = readFileSync(join(home, '.codex', 'config.toml'), 'utf8');
    assert.match(codex, /command = "npx"\nargs = \["-y","computah-driver@0\.1\.0","--app","Notes"\]/);
    assert.match(codex, /\[mcp_servers\.computah-driver\.env\]\nCOMPUTAH_BIN = "\/opt\/computah"/);
    assert.doesNotMatch(codex, /_npx/);
    applyInstallWithLaunch('codex', opts, launch);
    assert.equal((readFileSync(join(home, '.codex', 'config.toml'), 'utf8').match(/COMPUTAH_BIN/g) ?? []).length, 1);
    applyUninstallConfig('codex', { homeDir: home });
    const removed = readFileSync(join(home, '.codex', 'config.toml'), 'utf8');
    assert.doesNotMatch(removed, /computah-driver/);
    assert.match(removed, /\[mcp_servers\.other\]/);

    applyInstallWithLaunch('cursor', { ...opts, entryPath: '/repo/cli.js' }, { helperBin: '/opt/computah' });
    const local = JSON.parse(readFileSync(join(home, '.cursor', 'mcp.json'), 'utf8')).mcpServers['computah-driver'];
    assert.deepEqual(local, { command: '/usr/bin/node', args: ['/repo/cli.js', '--app', 'Notes'], env: { COMPUTAH_BIN: '/opt/computah' } });
  } finally {
    rmSync(home, { recursive: true, force: true });
  }
});
