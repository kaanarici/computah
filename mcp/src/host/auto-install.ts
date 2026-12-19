import { execFile } from 'node:child_process';
import { createHash, timingSafeEqual } from 'node:crypto';
import { accessSync, chmodSync, constants, lstatSync, mkdirSync, mkdtempSync, renameSync, rmSync, writeFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { join } from 'node:path';
import { promisify } from 'node:util';
import { resolveInstalledHelperPathSync } from '../features/computer-use/helper-bundle.ts';

const execFileAsync = promisify(execFile);
const RELEASE_DOWNLOAD_ROOT = 'https://github.com/kaanarici/computah/releases/download';
const MAX_SUMS_BYTES = 64 * 1024;
const MAX_ARCHIVE_BYTES = 100 * 1024 * 1024;
const DEFAULT_TIMEOUT_MS = 60_000;

const RELEASE_ASSETS: Readonly<Record<string, string>> = {
  'darwin:arm64': 'computah-darwin-arm64.tar.gz',
  'darwin:x64': 'computah-darwin-x64.tar.gz',
  'linux:x64': 'computah-linux-x64.tar.gz',
  'linux:arm64': 'computah-linux-arm64.tar.gz',
  'win32:x64': 'computah-win32-x64.zip',
  'win32:arm64': 'computah-win32-arm64.zip',
};

export type AutoInstallOptions = {
  readonly version?: string;
  readonly platform?: NodeJS.Platform;
  readonly arch?: string;
  readonly runtimeDir?: string;
  readonly homeDir?: string;
  readonly releaseBaseUrl?: string;
  readonly helperPath?: string;
  readonly env?: Readonly<Record<string, string | undefined>>;
  readonly findInstalled?: () => string | undefined;
  readonly log?: (line: string) => void;
  readonly timeoutMs?: number;
};

export function releaseAssetName(platform: NodeJS.Platform = process.platform, arch: string = process.arch): string {
  const asset = RELEASE_ASSETS[`${platform}:${arch}`];
  if (!asset) throw new Error(`Unsupported platform/arch for native computah auto-install: ${platform}/${arch}`);
  return asset;
}

export function parseSha256Sums(text: string): ReadonlyMap<string, string> {
  const entries = new Map<string, string>();
  for (const raw of text.split(/\r?\n/)) {
    const line = raw.trim();
    if (!line) continue;
    const match = /^([0-9a-fA-F]{64})[ \t]+\*?([^\s/\\]+)$/.exec(line);
    if (!match) throw new Error(`Malformed SHA256SUMS.txt line: ${line.slice(0, 80)}`);
    const hash = match[1]!.toLowerCase();
    const file = match[2]!;
    const prev = entries.get(file);
    if (prev && prev !== hash) throw new Error(`Conflicting SHA256SUMS.txt entries for ${file}`);
    entries.set(file, hash);
  }
  return entries;
}

function isExecutableFile(path: string): boolean {
  try {
    accessSync(path, constants.X_OK);
    return lstatSync(path).isFile();
  } catch {
    return false;
  }
}

async function fetchBytes(url: string, maxBytes: number, timeoutMs: number): Promise<Buffer> {
  const res = await fetch(url, { redirect: 'follow', signal: AbortSignal.timeout(timeoutMs) });
  if (!res.ok) throw new Error(`HTTP ${res.status} fetching ${url}`);
  const declared = Number(res.headers.get('content-length'));
  if (Number.isFinite(declared) && declared > maxBytes) throw new Error(`Response too large from ${url}`);
  if (!res.body) return Buffer.alloc(0);
  const reader = res.body.getReader();
  const chunks: Uint8Array[] = [];
  let total = 0;
  while (true) {
    const { done, value } = await reader.read();
    if (done) break;
    total += value.byteLength;
    if (total > maxBytes) {
      await reader.cancel().catch(() => {});
      throw new Error(`Response exceeded ${maxBytes} bytes from ${url}`);
    }
    chunks.push(value);
  }
  return Buffer.concat(chunks, total);
}

function resolveRuntimeDir(options: AutoInstallOptions, env: Readonly<Record<string, string | undefined>>): string {
  return options.runtimeDir?.trim() || env.COMPUTAH_RUNTIME_DIR?.trim() || join(options.homeDir ?? homedir(), '.computah', 'runtime');
}

async function extractArchive(archivePath: string, extractDir: string, platform: NodeJS.Platform): Promise<void> {
  if (archivePath.endsWith('.tar.gz')) {
    await execFileAsync('tar', ['-xzf', archivePath, '-C', extractDir]);
    return;
  }
  if (platform === 'win32') {
    await execFileAsync('tar', ['-xf', archivePath, '-C', extractDir]);
    return;
  }
  await execFileAsync('unzip', ['-q', archivePath, '-d', extractDir]);
}

export async function installRuntimeBinary(options: AutoInstallOptions = {}): Promise<string> {
  const env = options.env ?? process.env;
  const platform = options.platform ?? process.platform;
  const arch = options.arch ?? process.arch;
  const asset = releaseAssetName(platform, arch);
  const binName = platform === 'win32' ? 'computah.exe' : 'computah';
  const baseUrl =
    (options.releaseBaseUrl ?? env.COMPUTAH_RELEASE_BASE_URL)?.trim().replace(/\/+$/, '') ||
    (options.version ? `${RELEASE_DOWNLOAD_ROOT}/v${options.version}` : undefined);
  if (!baseUrl) throw new Error('Cannot determine computah release URL: package version is missing');

  const timeoutMs = options.timeoutMs ?? DEFAULT_TIMEOUT_MS;
  const log = options.log ?? ((line: string) => { process.stderr.write(`${line}\n`); });
  log(`computah-driver: downloading ${asset} checksums from ${baseUrl}`);

  const sumsText = (await fetchBytes(`${baseUrl}/SHA256SUMS.txt`, MAX_SUMS_BYTES, timeoutMs)).toString('utf8');
  const expected = parseSha256Sums(sumsText).get(asset);
  if (!expected) throw new Error(`SHA256SUMS.txt is missing entry for ${asset}`);

  log(`computah-driver: downloading ${asset}`);
  const archiveBytes = await fetchBytes(`${baseUrl}/${asset}`, MAX_ARCHIVE_BYTES, timeoutMs);
  const actual = createHash('sha256').update(archiveBytes).digest('hex');
  if (!timingSafeEqual(Buffer.from(actual, 'hex'), Buffer.from(expected, 'hex'))) {
    throw new Error(`SHA-256 mismatch for ${asset}: expected ${expected}, got ${actual}`);
  }

  const runtimeDir = resolveRuntimeDir(options, env);
  mkdirSync(runtimeDir, { recursive: true });
  const stagingDir = mkdtempSync(join(runtimeDir, '.tmp-computah-'));
  try {
    const archivePath = join(stagingDir, asset);
    const extractDir = join(stagingDir, 'extract');
    mkdirSync(extractDir);
    writeFileSync(archivePath, archiveBytes);
    await extractArchive(archivePath, extractDir, platform);
    const extracted = join(extractDir, binName);
    if (!lstatSync(extracted, { throwIfNoEntry: false })?.isFile()) {
      throw new Error(`Extracted archive ${asset} did not contain ${binName}`);
    }
    if (platform !== 'win32') chmodSync(extracted, 0o755);
    const dest = join(runtimeDir, binName);
    renameSync(extracted, dest);
    log(`computah-driver: installed ${dest}`);
    return dest;
  } finally {
    rmSync(stagingDir, { recursive: true, force: true });
  }
}

export async function ensureNativeHelper(options: AutoInstallOptions = {}): Promise<string | undefined> {
  const env = options.env ?? process.env;
  if ((options.helperPath ?? env.COMPUTAH_BIN)?.trim()) return undefined;
  const existing = options.findInstalled ? options.findInstalled() : resolveInstalledHelperPathSync();
  if (existing) return existing;
  const platform = options.platform ?? process.platform;
  const dest = join(resolveRuntimeDir(options, env), platform === 'win32' ? 'computah.exe' : 'computah');
  if (isExecutableFile(dest)) return dest;
  if (env.COMPUTAH_NO_AUTO_DOWNLOAD === '1') return undefined;
  return installRuntimeBinary(options);
}
