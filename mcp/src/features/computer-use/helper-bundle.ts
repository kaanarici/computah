import { closeSync, existsSync, openSync, readSync, realpathSync, statSync } from 'node:fs';
import { homedir } from 'node:os';
import { dirname, extname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { childEnv } from '../../domain/child-env.ts';

const DEFAULT_RUNTIME_HELPER_APP = 'Computah.app';
export const RELEASES_URL = 'https://github.com/kaanarici/computah/releases';
export const MISSING_DRIVER_HINT = `No native computah driver found. Extract it from ${RELEASES_URL} into ~/.computah/runtime, or set COMPUTAH_BIN=/absolute/path/to/computah (or build from source: cargo build --release)`;
const DEFAULT_HELPER_BINARY_NAME = 'computah';
const NON_NATIVE_EXTENSIONS = new Set(['.js', '.mjs', '.cjs', '.ts', '.mts', '.cts', '.json']);

const LINUX_DESKTOP_ENV_VARS = [
  'DISPLAY',
  'XAUTHORITY',
  'WAYLAND_DISPLAY',
  'DBUS_SESSION_BUS_ADDRESS',
  'AT_SPI_BUS_ADDRESS',
  'XDG_RUNTIME_DIR',
  'XDG_SESSION_TYPE',
  'XDG_CURRENT_DESKTOP',
] as const;

const WINDOWS_DESKTOP_ENV_VARS = [
  'SystemRoot',
  'SystemDrive',
  'windir',
  'ComSpec',
  'APPDATA',
  'LOCALAPPDATA',
  'USERPROFILE',
  'HOMEDRIVE',
  'HOMEPATH',
  'TEMP',
  'TMP',
  'ProgramData',
  'ProgramFiles',
  'ProgramFiles(x86)',
] as const;

const COMMON_HELPER_ENV_VARS = [
  'COMPUTAH_FOREGROUND_LOCK',
  'COMPUTAH_FOREGROUND_WAIT_MS',
  'COMPUTAH_IDLE_EXIT_SECS',
  'COMPUTAH_AGENT_CURSOR',
  'COMPUTAH_AGENT_NAME',
  'COMPUTAH_SHARED_DAEMON',
  'COMPUTAH_XVFB_PRIVATE',
  'COMPUTAH_LINUX_SCREEN_READER',
] as const;

/** Minimal clean environment for the native helper, preserving OS display/accessibility vars without leaking secrets. */
export function helperEnv(
  platform: NodeJS.Platform = process.platform,
  source: Readonly<Record<string, string | undefined>> = process.env,
): Record<string, string> {
  const extra: Record<string, string> = {};
  const keys = platform === 'linux' ? LINUX_DESKTOP_ENV_VARS : platform === 'win32' ? WINDOWS_DESKTOP_ENV_VARS : [];
  for (const name of [...COMMON_HELPER_ENV_VARS, ...keys]) {
    const value = source[name];
    if (value !== undefined) extra[name] = value;
  }
  return childEnv(extra);
}

/** True on macOS when launching a `.app` bundle (or explicitly requested) so TCC attributes permissions to the helper itself. */
export function shouldDisclaimHelper(
  command: string,
  platform: NodeJS.Platform = process.platform,
  env: Readonly<Record<string, string | undefined>> = process.env,
): boolean {
  if (platform !== 'darwin') return false;
  const disclaim = env.COMPUTAH_DISCLAIM;
  if (disclaim === '0') return false;
  if (disclaim === '1') return true;
  return command.includes('.app/Contents/MacOS/');
}

export type HelperDiscoveryOptions = {
  readonly homeDir?: string;
  readonly execPath?: string;
  readonly scriptPath?: string;
  readonly repoRoot?: string;
  readonly platform?: NodeJS.Platform;
  readonly envHelperPath?: string;
  readonly pathEnv?: string;
};

/**
 * Resolves candidate paths for the native `computah` binary in strict precedence order:
 * 1. Explicit override (`--helper` / `COMPUTAH_BIN`)
 * 2. Bundled beside the package/entrypoint (`bin/`, `scriptDir`, `execDir`)
 * 3. Workspace release build (`target/release-quick`, `target/release`)
 * 4. `computah` on PATH
 * 5. Fixed installed runtime location (`~/.computah/runtime/...`)
 */
export function resolveHelperBinaryCandidates(options: HelperDiscoveryOptions = {}): readonly string[] {
  const platform = options.platform ?? process.platform;
  const binName = platform === 'win32' ? `${DEFAULT_HELPER_BINARY_NAME}.exe` : DEFAULT_HELPER_BINARY_NAME;
  const home = options.homeDir ?? homedir();
  const execDir = dirname(options.execPath ?? process.execPath);
  const scriptDir = options.scriptPath
    ? dirname(options.scriptPath)
    : process.argv[1]
      ? dirname(process.argv[1])
      : undefined;
  const repoRoot = options.repoRoot ?? fileURLToPath(new URL('../../../..', import.meta.url));
  const pkgRoot = fileURLToPath(new URL('../../..', import.meta.url));

  const candidates: string[] = [];
  const pushUnique = (candidate: string) => {
    if (candidate && !candidates.includes(candidate)) candidates.push(candidate);
  };

  if (options.envHelperPath?.trim()) pushUnique(options.envHelperPath.trim());

  // 1. Bundled beside the package / entrypoint.
  pushUnique(join(pkgRoot, 'bin', binName));
  for (const dir of [scriptDir, execDir]) {
    if (!dir) continue;
    if (platform === 'darwin') {
      pushUnique(join(dir, DEFAULT_RUNTIME_HELPER_APP, 'Contents', 'MacOS', binName));
      pushUnique(join(dir, '..', 'Helpers', DEFAULT_RUNTIME_HELPER_APP, 'Contents', 'MacOS', binName));
    }
    pushUnique(join(dir, binName));
    pushUnique(join(dir, '..', 'Helpers', binName));
  }

  // 2. Built release artifacts inside the workspace checkout.
  pushUnique(join(repoRoot, 'target', 'release-quick', binName));
  pushUnique(join(repoRoot, 'target', 'release', binName));

  const pathEnv = options.pathEnv ?? process.env.PATH ?? '';
  for (const dir of pathEnv.split(platform === 'win32' ? ';' : ':')) {
    if (dir.trim()) pushUnique(join(dir.trim(), binName));
  }

  // 3. Fixed installed runtime path (never shadows a freshly built workspace binary).
  const runtimeDir = join(home, '.computah', 'runtime');
  if (platform === 'darwin') {
    pushUnique(join('/Applications', DEFAULT_RUNTIME_HELPER_APP, 'Contents', 'MacOS', binName));
    pushUnique(join(runtimeDir, DEFAULT_RUNTIME_HELPER_APP, 'Contents', 'MacOS', binName));
  }
  pushUnique(join(runtimeDir, binName));

  return candidates;
}

function safeRealpath(target: string | undefined): string | undefined {
  if (!target) return undefined;
  try {
    return realpathSync(target);
  } catch {
    return undefined;
  }
}

function isNodeScriptShim(target: string): boolean {
  const ext = extname(target).toLowerCase();
  if (NON_NATIVE_EXTENSIONS.has(ext)) return true;
  let fd: number | undefined;
  try {
    fd = openSync(target, 'r');
    const buf = Buffer.alloc(64);
    const n = readSync(fd, buf, 0, buf.length, 0);
    if (n >= 2 && buf[0] === 0x23 && buf[1] === 0x21) {
      const firstLine = buf.subarray(0, n).toString('utf8').split('\n')[0] ?? '';
      if (/\bnode\b/i.test(firstLine)) return true;
    }
    return false;
  } catch {
    return false;
  } finally {
    if (fd !== undefined) {
      try {
        closeSync(fd);
      } catch {
        // ignore
      }
    }
  }
}

function isUsableNativeHelper(candidate: string, selfRealpaths: ReadonlySet<string>): boolean {
  if (!existsSync(candidate)) return false;
  try {
    if (!statSync(candidate).isFile()) return false;
  } catch {
    return false;
  }
  const resolved = safeRealpath(candidate);
  if (resolved && selfRealpaths.has(resolved)) return false;
  if (isNodeScriptShim(resolved ?? candidate)) return false;
  return true;
}

/** Synchronously resolves the first existing native `computah` binary on disk, skipping any Node CLI shim. */
export function resolveInstalledHelperPathSync(options: HelperDiscoveryOptions = {}): string | undefined {
  const selfRealpaths = new Set<string>();
  for (const p of [
    options.scriptPath,
    process.argv[1],
    fileURLToPath(new URL('../../host/computer-use-mcp-cli.js', import.meta.url)),
    fileURLToPath(new URL('../../host/computer-use-mcp-cli.ts', import.meta.url)),
  ]) {
    const rp = safeRealpath(p);
    if (rp) selfRealpaths.add(rp);
  }
  return resolveHelperBinaryCandidates(options).find((candidate) => isUsableNativeHelper(candidate, selfRealpaths));
}
