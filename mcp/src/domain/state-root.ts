import { homedir } from 'node:os';
import { isAbsolute, join, posix, resolve, win32 } from 'node:path';

export type StateRootOptions = {
  readonly env?: NodeJS.ProcessEnv;
  readonly platform?: NodeJS.Platform;
  readonly home?: string;
};

const nonEmpty = (value: string | undefined): string | undefined => {
  const trimmed = value?.trim();
  return trimmed ? trimmed : undefined;
};

const parseServiceStateDir = (raw: string | undefined, platform: NodeJS.Platform): string | undefined => {
  if (!raw) return undefined;
  try {
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed)) return undefined;
    const candidate = typeof parsed[1] === 'string' ? nonEmpty(parsed[1]) : undefined;
    if (!candidate) return undefined;
    const abs = platform === 'win32' ? win32.isAbsolute(candidate) : posix.isAbsolute(candidate);
    return abs ? candidate : undefined;
  } catch {
    return undefined;
  }
};

const normalizeFor = (platform: NodeJS.Platform, value: string): string => {
  if (platform === 'win32') return win32.normalize(value);
  if (platform === process.platform) return isAbsolute(value) ? posix.normalize(value) : resolve(value);
  return posix.normalize(value);
};

const joinFor = (platform: NodeJS.Platform, ...parts: string[]): string =>
  platform === 'win32' ? win32.join(...parts) : posix.join(...parts);

/**
 * Resolves Lumen's unified machine-local state root across operating systems.
 * Precedence:
 *   1. LUMEN_STATE_HOME
 *   2. LUMEN_SERVICE_DIRS[1]
 *   3. XDG_STATE_HOME/lumen
 *   4. Windows %LOCALAPPDATA%\Lumen
 *   5. POSIX ~/.local/state/lumen
 */
export function stateRoot(options: StateRootOptions = {}): string {
  const env = options.env ?? process.env;
  const platform = options.platform ?? process.platform;

  const explicit = nonEmpty(env.LUMEN_STATE_HOME);
  if (explicit) return normalizeFor(platform, explicit);

  const serviceState = parseServiceStateDir(env.LUMEN_SERVICE_DIRS, platform);
  if (serviceState) return normalizeFor(platform, serviceState);

  const xdgState = nonEmpty(env.XDG_STATE_HOME);
  if (xdgState) return joinFor(platform, xdgState, 'lumen');

  if (platform === 'win32') {
    const localAppData = nonEmpty(env.LOCALAPPDATA);
    if (localAppData) return joinFor(platform, localAppData, 'Lumen');
  }

  const home =
    nonEmpty(options.home) ??
    nonEmpty(env.HOME) ??
    (platform === 'win32' ? nonEmpty(env.USERPROFILE) : undefined) ??
    homedir();
  return joinFor(platform, home, '.local', 'state', 'lumen');
}

/**
 * Legacy XDG data directory for sealed splits (`$XDG_DATA_HOME/lumen/sealed` or `~/.local/share/lumen/sealed`).
 */
export function sealedDataDir(home = homedir(), env: NodeJS.ProcessEnv = process.env): string {
  return join(nonEmpty(env.XDG_DATA_HOME) ?? join(home, '.local', 'share'), 'lumen', 'sealed');
}

/**
 * Normalizes a relative path for cross-OS SQLite storage: converts `\` to `/`,
 * collapses redundant separators, and strips leading `./`.
 */
export function toPosixRelPath(p: string): string {
  const slashed = p.replaceAll('\\', '/');
  if (!slashed) return '';
  const normalized = posix.normalize(slashed);
  if (normalized === '.' || normalized === './') return '';
  const stripped = normalized.replace(/^(?:\.\/)+/, '');
  return stripped.length > 1 ? stripped.replace(/\/+$/, '') : stripped;
}
