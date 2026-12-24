import assert from 'node:assert/strict';
import { execFile, execFileSync, spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import { accessSync, constants, existsSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test, type TestContext } from 'node:test';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import { ensureNativeHelper, installRuntimeBinary, parseSha256Sums, releaseAssetName } from './auto-install.ts';
import { parseCliArgs } from './computer-use-mcp-cli.ts';

const execFileAsync = promisify(execFile);

const BODY = '#!/bin/sh\necho computah-fixture\n';

/** Serves `files` by path as a release would, and 404s anything else. */
async function release(t: TestContext, files: (work: string, asset: string) => Record<string, string | Buffer>) {
  const work = mkdtempSync(join(tmpdir(), 'computah-auto-'));
  t.after(() => rmSync(work, { recursive: true, force: true }));
  const served = files(work, releaseAssetName(process.platform, process.arch));
  const requests: string[] = [];
  const server = createServer((req, res) => {
    requests.push(req.url!);
    const file = served[req.url!.slice(1)];
    res.writeHead(file === undefined ? 404 : 200).end(file);
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  t.after(() => new Promise((resolve) => server.close(resolve)));
  const { port } = server.address() as { port: number };
  const runtimeDir = join(work, 'runtime');
  const options = { version: '0.1.6', runtimeDir, releaseBaseUrl: `http://127.0.0.1:${port}`, env: {}, findInstalled: () => undefined, log: () => undefined };
  return { work, requests, runtimeDir, options, installed: join(runtimeDir, 'computah') };
}

/** A real archive of the runtime, listed under `hash` or its true SHA-256. */
const archived = (hash?: string) => (work: string, asset: string) => {
  writeFileSync(join(work, 'computah'), BODY, { mode: 0o755 });
  execFileSync('tar', ['-czf', join(work, 'fixture.tar.gz'), '-C', work, 'computah']);
  const archive = readFileSync(join(work, 'fixture.tar.gz'));
  return { 'SHA256SUMS.txt': `${hash ?? createHash('sha256').update(archive).digest('hex')}  ${asset}\n`, [asset]: archive };
};
const unixArchive = { skip: process.platform === 'win32' && 'tar.gz unix test' };

test('releaseAssetName maps all supported targets and rejects unknown ones', () => {
  for (const [platform, ext] of [['darwin', 'tar.gz'], ['linux', 'tar.gz'], ['win32', 'zip']] as const) {
    for (const arch of ['arm64', 'x64']) assert.equal(releaseAssetName(platform, arch), `computah-${platform}-${arch}.${ext}`);
  }
  assert.throws(() => releaseAssetName('freebsd' as NodeJS.Platform, 'x64'), /Unsupported platform/);
});

test('parseSha256Sums parses valid entries and fails closed on malformed lines', () => {
  const hash = 'a'.repeat(64);
  const sums = parseSha256Sums(`${hash}  computah-darwin-arm64.tar.gz\n`);
  assert.equal(sums.get('computah-darwin-arm64.tar.gz'), hash);
  assert.throws(() => parseSha256Sums('not-a-valid-line\n'), /Malformed SHA256SUMS/);
  assert.throws(() => parseSha256Sums(`${hash}  ../escape.tar.gz\n`), /Malformed SHA256SUMS/);
});

test('happy path downloads .tar.gz, verifies SHA-256, atomically installs executable, and writes zero stdout', unixArchive, async (t) => {
  const { runtimeDir, options, installed } = await release(t, archived());
  const { version, releaseBaseUrl } = options;
  const { stdout, stderr } = await execFileAsync(process.execPath, ['--input-type=module', '-e', `
    import { ensureNativeHelper } from ${JSON.stringify(new URL('./auto-install.ts', import.meta.url).href)};
    const p = await ensureNativeHelper({ ...${JSON.stringify({ version, runtimeDir, releaseBaseUrl })}, env: {}, findInstalled: () => undefined });
    if (p !== ${JSON.stringify(installed)}) process.exit(2);`]);
  assert.equal(readFileSync(installed, 'utf8'), BODY);
  accessSync(installed, constants.X_OK);
  assert.deepEqual(readdirSync(runtimeDir), ['computah']);
  assert.equal(stdout, '', 'must write zero bytes to stdout');
  assert.match(stderr, /computah-driver:/, 'should log progress to stderr');
});

test('corrupted archive SHA-256 mismatch is refused and installs nothing', unixArchive, async (t) => {
  const { options, installed } = await release(t, archived('0'.repeat(64)));
  await assert.rejects(ensureNativeHelper(options), /SHA-256 mismatch/);
  assert.equal(existsSync(installed), false);
});

test('a release without this asset or without checksums is refused before downloading an archive', async (t) => {
  for (const [files, error] of [
    [{ 'SHA256SUMS.txt': `${'f'.repeat(64)}  computah-other-target.tar.gz\n` }, /missing entry/i],
    [{}, /HTTP 404/],
  ] as [Record<string, string>, RegExp][]) {
    const { options, requests, installed } = await release(t, () => files);
    await assert.rejects(installRuntimeBinary(options), error);
    assert.deepEqual(requests, ['/SHA256SUMS.txt']);
    assert.equal(existsSync(installed), false);
  }
});

test('COMPUTAH_NO_AUTO_DOWNLOAD=1 or an explicit missing COMPUTAH_BIN never downloads', async (t) => {
  const { options, requests, work, installed } = await release(t, () => ({}));
  for (const env of [{ COMPUTAH_NO_AUTO_DOWNLOAD: '1' }, { COMPUTAH_BIN: join(work, 'nonexistent-computah') }]) {
    assert.equal(await ensureNativeHelper({ ...options, env }), undefined);
    assert.deepEqual(requests, []);
    assert.equal(existsSync(installed), false);
  }
});

test('CLI parseCliArgs and install-runtime subcommand install verified binary', unixArchive, async (t) => {
  assert.equal(parseCliArgs(['install-runtime']).installRuntime, true);
  const { options, runtimeDir, installed } = await release(t, archived());
  const env = { ...process.env, COMPUTAH_RELEASE_BASE_URL: options.releaseBaseUrl, COMPUTAH_RUNTIME_DIR: runtimeDir };
  const cli = fileURLToPath(new URL('./computer-use-mcp-cli.ts', import.meta.url));
  const { stdout, stderr } = await execFileAsync(process.execPath, [cli, 'install-runtime'], { env });
  assert.equal(stdout.trim(), installed);
  assert.match(stderr, /computah/);
  accessSync(installed, constants.X_OK);

  // Also verify stdio MCP stays pure JSON-RPC on stdout even when env points at local server.
  const child = spawn(process.execPath, [cli, '--stdio'], { stdio: ['pipe', 'pipe', 'pipe'], env });
  t.after(() => { if (child.exitCode === null) child.kill(); });
  child.stdin.end('{"jsonrpc":"2.0","id":1,"method":"initialize"}\n');
  let mcpOut = '';
  for await (const chunk of child.stdout) mcpOut += chunk.toString('utf8');
  const reply = JSON.parse(mcpOut.trim()) as { id?: number; result?: unknown };
  assert.equal(reply.id, 1);
  assert.ok(reply.result);
});
