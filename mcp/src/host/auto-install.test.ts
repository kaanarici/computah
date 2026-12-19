import assert from 'node:assert/strict';
import { execFile, execFileSync, spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import { accessSync, chmodSync, constants, existsSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { createServer, type IncomingMessage, type ServerResponse } from 'node:http';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import { ensureNativeHelper, installRuntimeBinary, parseSha256Sums, releaseAssetName } from './auto-install.ts';
import { parseCliArgs } from './computer-use-mcp-cli.ts';

const execFileAsync = promisify(execFile);

function makeTarGzFixture(root: string, binName: string, body = '#!/bin/sh\necho computah-fixture\n') {
  const srcDir = join(root, 'src');
  const binPath = join(srcDir, binName);
  const archivePath = join(root, 'fixture.tar.gz');
  execFileSync('mkdir', ['-p', srcDir]);
  writeFileSync(binPath, body, { mode: 0o755 });
  chmodSync(binPath, 0o755);
  execFileSync('tar', ['-czf', archivePath, '-C', srcDir, binName]);
  const archive = readFileSync(archivePath);
  const sha256 = createHash('sha256').update(archive).digest('hex');
  return { archive, sha256, body };
}

async function startFixtureServer(handler: (req: IncomingMessage, res: ServerResponse) => void) {
  const requests: string[] = [];
  const server = createServer((req, res) => {
    requests.push(req.url ?? '');
    handler(req, res);
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  const addr = server.address();
  assert(addr && typeof addr === 'object');
  return {
    baseUrl: `http://127.0.0.1:${addr.port}`,
    requests,
    close: () => new Promise<void>((resolve) => server.close(() => resolve())),
  };
}

test('releaseAssetName maps all supported targets and rejects unknown ones', () => {
  assert.equal(releaseAssetName('darwin', 'arm64'), 'computah-darwin-arm64.tar.gz');
  assert.equal(releaseAssetName('darwin', 'x64'), 'computah-darwin-x64.tar.gz');
  assert.equal(releaseAssetName('linux', 'x64'), 'computah-linux-x64.tar.gz');
  assert.equal(releaseAssetName('linux', 'arm64'), 'computah-linux-arm64.tar.gz');
  assert.equal(releaseAssetName('win32', 'x64'), 'computah-win32-x64.zip');
  assert.equal(releaseAssetName('win32', 'arm64'), 'computah-win32-arm64.zip');
  assert.throws(() => releaseAssetName('freebsd' as NodeJS.Platform, 'x64'), /Unsupported platform/);
});

test('parseSha256Sums parses valid entries and fails closed on malformed lines', () => {
  const hash = 'a'.repeat(64);
  const sums = parseSha256Sums(`${hash}  computah-darwin-arm64.tar.gz\n`);
  assert.equal(sums.get('computah-darwin-arm64.tar.gz'), hash);
  assert.throws(() => parseSha256Sums('not-a-valid-line\n'), /Malformed SHA256SUMS/);
  assert.throws(() => parseSha256Sums(`${hash}  ../escape.tar.gz\n`), /Malformed SHA256SUMS/);
});

test('happy path downloads .tar.gz, verifies SHA-256, atomically installs executable, and writes zero stdout', async (t) => {
  if (process.platform === 'win32') return t.skip('tar.gz unix test');
  const work = mkdtempSync(join(tmpdir(), 'computah-auto-ok-'));
  t.after(() => rmSync(work, { recursive: true, force: true }));
  const asset = releaseAssetName(process.platform, process.arch);
  const { archive, sha256, body } = makeTarGzFixture(work, 'computah');
  const runtimeDir = join(work, 'runtime');
  const srv = await startFixtureServer((req, res) => {
    if (req.url === '/SHA256SUMS.txt') {
      res.writeHead(200, { 'content-type': 'text/plain' });
      res.end(`${sha256}  ${asset}\n`);
    } else if (req.url === `/${asset}`) {
      res.writeHead(200, { 'content-type': 'application/gzip' });
      res.end(archive);
    } else {
      res.writeHead(404).end();
    }
  });
  t.after(() => srv.close());

  const autoInstallUrl = new URL('./auto-install.ts', import.meta.url).href;
  const { stdout, stderr } = await execFileAsync(process.execPath, [
    '--input-type=module',
    '-e',
    `import { ensureNativeHelper } from ${JSON.stringify(autoInstallUrl)};
     const p = await ensureNativeHelper({ version: '0.1.6', runtimeDir: ${JSON.stringify(runtimeDir)}, releaseBaseUrl: ${JSON.stringify(srv.baseUrl)}, env: {}, findInstalled: () => undefined });
     if (p !== ${JSON.stringify(join(runtimeDir, 'computah'))}) process.exit(2);`,
  ]);
  const installed = join(runtimeDir, 'computah');
  assert.equal(readFileSync(installed, 'utf8'), body);
  accessSync(installed, constants.X_OK);
  assert.deepEqual(readdirSync(runtimeDir), ['computah']);
  assert.equal(stdout, '', 'must write zero bytes to stdout');
  assert.match(stderr, /computah-driver:/, 'should log progress to stderr');
});

test('corrupted archive SHA-256 mismatch is refused and installs nothing', async (t) => {
  if (process.platform === 'win32') return t.skip('tar.gz unix test');
  const work = mkdtempSync(join(tmpdir(), 'computah-auto-badhash-'));
  t.after(() => rmSync(work, { recursive: true, force: true }));
  const asset = releaseAssetName(process.platform, process.arch);
  const { archive } = makeTarGzFixture(work, 'computah');
  const wrongHash = '0'.repeat(64);
  const runtimeDir = join(work, 'runtime');
  const srv = await startFixtureServer((req, res) => {
    if (req.url === '/SHA256SUMS.txt') res.writeHead(200).end(`${wrongHash}  ${asset}\n`);
    else if (req.url === `/${asset}`) res.writeHead(200).end(archive);
    else res.writeHead(404).end();
  });
  t.after(() => srv.close());

  await assert.rejects(
    ensureNativeHelper({
      version: '0.1.6',
      runtimeDir,
      releaseBaseUrl: srv.baseUrl,
      env: {},
      findInstalled: () => undefined,
      log: () => undefined,
    }),
    /SHA-256 mismatch/,
  );
  assert.equal(existsSync(join(runtimeDir, 'computah')), false);
});

test('missing asset entry in SHA256SUMS.txt is refused before downloading archive', async (t) => {
  const work = mkdtempSync(join(tmpdir(), 'computah-auto-missing-'));
  t.after(() => rmSync(work, { recursive: true, force: true }));
  const runtimeDir = join(work, 'runtime');
  const srv = await startFixtureServer((req, res) => {
    if (req.url === '/SHA256SUMS.txt') res.writeHead(200).end(`${'f'.repeat(64)}  computah-other-target.tar.gz\n`);
    else res.writeHead(500).end('archive must not be requested');
  });
  t.after(() => srv.close());

  await assert.rejects(
    installRuntimeBinary({
      version: '0.1.6',
      runtimeDir,
      releaseBaseUrl: srv.baseUrl,
      env: {},
      log: () => undefined,
    }),
    /missing entry/i,
  );
  assert.deepEqual(srv.requests, ['/SHA256SUMS.txt']);
  assert.equal(existsSync(join(runtimeDir, 'computah')), false);

  const notFound = await startFixtureServer((_req, res) => res.writeHead(404).end('not found'));
  t.after(() => notFound.close());
  await assert.rejects(
    installRuntimeBinary({ version: '0.1.6', runtimeDir, releaseBaseUrl: notFound.baseUrl, env: {}, log: () => undefined }),
    /HTTP 404/,
  );
  assert.equal(existsSync(join(runtimeDir, 'computah')), false);
});

test('COMPUTAH_NO_AUTO_DOWNLOAD=1 skips download without network requests', async (t) => {
  const work = mkdtempSync(join(tmpdir(), 'computah-auto-optout-'));
  t.after(() => rmSync(work, { recursive: true, force: true }));
  const srv = await startFixtureServer((_req, res) => res.writeHead(500).end());
  t.after(() => srv.close());

  const res = await ensureNativeHelper({
    version: '0.1.6',
    runtimeDir: join(work, 'runtime'),
    releaseBaseUrl: srv.baseUrl,
    env: { COMPUTAH_NO_AUTO_DOWNLOAD: '1' },
    findInstalled: () => undefined,
    log: () => undefined,
  });
  assert.equal(res, undefined);
  assert.deepEqual(srv.requests, []);
});

test('explicit missing COMPUTAH_BIN does not silently download over user override', async (t) => {
  const work = mkdtempSync(join(tmpdir(), 'computah-auto-override-'));
  t.after(() => rmSync(work, { recursive: true, force: true }));
  const runtimeDir = join(work, 'runtime');
  const srv = await startFixtureServer((_req, res) => res.writeHead(500).end());
  t.after(() => srv.close());

  const res = await ensureNativeHelper({
    version: '0.1.6',
    runtimeDir,
    releaseBaseUrl: srv.baseUrl,
    env: { COMPUTAH_BIN: join(work, 'nonexistent-computah') },
    findInstalled: () => undefined,
    log: () => undefined,
  });
  assert.equal(res, undefined);
  assert.deepEqual(srv.requests, []);
  assert.equal(existsSync(join(runtimeDir, 'computah')), false);
});

test('CLI parseCliArgs and install-runtime subcommand install verified binary', async (t) => {
  if (process.platform === 'win32') return t.skip('tar.gz unix test');
  assert.equal(parseCliArgs(['install-runtime']).installRuntime, true);

  const work = mkdtempSync(join(tmpdir(), 'computah-auto-cli-'));
  t.after(() => rmSync(work, { recursive: true, force: true }));
  const asset = releaseAssetName(process.platform, process.arch);
  const { archive, sha256 } = makeTarGzFixture(work, 'computah');
  const runtimeDir = join(work, 'runtime');
  const srv = await startFixtureServer((req, res) => {
    if (req.url === '/SHA256SUMS.txt') res.writeHead(200).end(`${sha256}  ${asset}\n`);
    else if (req.url === `/${asset}`) res.writeHead(200).end(archive);
    else res.writeHead(404).end();
  });
  t.after(() => srv.close());

  const cli = fileURLToPath(new URL('./computer-use-mcp-cli.ts', import.meta.url));
  const { stdout, stderr } = await execFileAsync(process.execPath, [cli, 'install-runtime'], {
    env: { ...process.env, COMPUTAH_RELEASE_BASE_URL: srv.baseUrl, COMPUTAH_RUNTIME_DIR: runtimeDir },
  });
  assert.equal(stdout.trim(), join(runtimeDir, 'computah'));
  assert.match(stderr, /computah/);
  accessSync(join(runtimeDir, 'computah'), constants.X_OK);

  // Also verify stdio MCP stays pure JSON-RPC on stdout even when env points at local server.
  const child = spawn(process.execPath, [cli, '--stdio'], {
    stdio: ['pipe', 'pipe', 'pipe'],
    env: { ...process.env, COMPUTAH_RELEASE_BASE_URL: srv.baseUrl, COMPUTAH_RUNTIME_DIR: runtimeDir },
  });
  t.after(() => { if (child.exitCode === null) child.kill(); });
  child.stdin.write('{"jsonrpc":"2.0","id":1,"method":"initialize"}\n');
  child.stdin.end();
  let mcpOut = '';
  for await (const chunk of child.stdout) mcpOut += chunk.toString('utf8');
  const reply = JSON.parse(mcpOut.trim()) as { id?: number; result?: unknown };
  assert.equal(reply.id, 1);
  assert.ok(reply.result);
});
