import { execFile } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { constants, existsSync } from 'node:fs';
import { lstat, mkdir, open, readlink, rename, rm, symlink, unlink } from 'node:fs/promises';
import { homedir } from 'node:os';
import { basename, dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { childEnv } from '../../domain/child-env.ts';
import { log } from '../../domain/log.ts';
import { DriverError } from './driver.ts';
import { parseHelperSelfTest } from './protocol.ts';

const DEFAULT_RUNTIME_HELPER_DIR = () => join(homedir(), '.computah', 'runtime');
const DEFAULT_RUNTIME_HELPER_APP = 'Computah.app';
const LEGACY_RUNTIME_HELPER_APPS = ['Lumen Computer.app', 'Lumen Computer Use.app'] as const;
const DEFAULT_HELPER_BINARY_NAME = 'computah';
const LEGACY_HELPER_BINARY_NAME = 'lumen-computer';
const STAGE_COMMAND_TIMEOUT_MS = 15_000;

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
  'COMPUTAH_JOURNAL_DIR',
  'COMPUTAH_IDLE_EXIT_SECS',
  'LUMEN_COMPUTER_FOREGROUND_LOCK',
  'LUMEN_COMPUTER_FOREGROUND_WAIT_MS',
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

/** True on macOS when launching a signed `.app` bundle (or explicitly requested) so TCC attributes permissions to the helper itself. */
export function shouldDisclaimHelper(
  command: string,
  platform: NodeJS.Platform = process.platform,
  env: Readonly<Record<string, string | undefined>> = process.env,
): boolean {
  if (platform !== 'darwin') return false;
  const disclaim = env.COMPUTAH_DISCLAIM ?? env.LUMEN_COMPUTER_DISCLAIM;
  if (disclaim === '0') return false;
  if (disclaim === '1') return true;
  return command.includes('.app/Contents/MacOS/');
}

type CommandResult = { readonly stdout: string; readonly stderr: string };
type CommandRunner = (command: string, args: readonly string[]) => Promise<CommandResult>;

function defaultCommandRunner(command: string, args: readonly string[]): Promise<CommandResult> {
  return new Promise((resolve, reject) => {
    execFile(
      command,
      [...args],
      { env: childEnv(), encoding: 'utf8', timeout: STAGE_COMMAND_TIMEOUT_MS, maxBuffer: 4 * 1024 * 1024 },
      (err, stdout, stderr) => {
        if (err) {
          reject(new DriverError({ message: `${command} failed: ${stderr.trim() || err.message}` }));
          return;
        }
        resolve({ stdout, stderr });
      },
    );
  });
}

async function statOrUndefined(target: string) {
  try {
    return await lstat(target);
  } catch {
    return undefined;
  }
}

export type StageHelperOptions = {
  readonly sourcePath: string;
  readonly targetPath?: string;
  readonly binaryRelativePath?: string;
  readonly runner?: CommandRunner;
  readonly nonce?: string;
  readonly expectedTeamId?: string;
  readonly designatedRequirement?: string;
  readonly swap?: (from: string, to: string) => Promise<void>;
  readonly onErrorLog?: (message: string) => void;
};

export type StageHelperResult = {
  readonly targetPath: string;
  readonly stagedPath: string;
  readonly probePath: string;
  readonly protocolVersion: number;
  readonly swappedExisting: boolean;
};

function parseCodesignTeamId(output: string): string | undefined {
  const match = /^TeamIdentifier=(.+)$/m.exec(output);
  const raw = match?.[1]?.trim();
  if (!raw || raw.toLowerCase() === 'not set') return undefined;
  return raw;
}

async function verifyBundleSignature(
  runner: CommandRunner,
  stagedPath: string,
  expectedTeamId: string | undefined,
  designatedRequirement: string | undefined,
): Promise<void> {
  const verifyArgs = designatedRequirement
    ? ['--verify', '--deep', '--strict', '-R', designatedRequirement, stagedPath]
    : ['--verify', '--deep', '--strict', stagedPath];
  await runner('/usr/bin/codesign', verifyArgs);
  if (expectedTeamId) {
    const info = await runner('/usr/bin/codesign', ['-dv', '--verbose=4', stagedPath]);
    const teamId = parseCodesignTeamId(`${info.stderr}\n${info.stdout}`);
    if (teamId !== expectedTeamId) {
      throw new DriverError({
        message: `Helper bundle TeamIdentifier mismatch: expected "${expectedTeamId}", got "${teamId ?? 'none'}".`,
      });
    }
  }
}

async function acquireStagingLock(lockPath: string): Promise<() => Promise<void>> {
  let handle;
  try {
    handle = await open(lockPath, constants.O_CREAT | constants.O_EXCL | constants.O_WRONLY, 0o600);
    await handle.writeFile(`${process.pid}\n`, 'utf8');
  } catch (err) {
    const code = err instanceof Error && 'code' in err ? String(err.code) : '';
    if (code === 'EEXIST') throw new DriverError({ message: 'Helper bundle staging is already in progress.' });
    throw new DriverError({
      message: `Could not acquire helper staging lock: ${err instanceof Error ? err.message : String(err)}`,
    });
  } finally {
    await handle?.close().catch(() => undefined);
  }
  return async () => {
    await unlink(lockPath).catch(() => undefined);
  };
}

/**
 * Stages a signed helper `.app` bundle at a fixed path so macOS TCC permissions survive updates:
 * lock -> copy -> codesign verify (+ Team ID) -> strip quarantine -> `--self-test` -> atomic symlink swap.
 */
export async function stageHelperBundle(options: StageHelperOptions): Promise<StageHelperResult> {
  const targetPath = options.targetPath ?? join(DEFAULT_RUNTIME_HELPER_DIR(), DEFAULT_RUNTIME_HELPER_APP);
  const runner = options.runner ?? defaultCommandRunner;
  const doRename = options.swap ?? rename;
  const reportError = options.onErrorLog ?? log;
  const nonce = options.nonce ?? randomBytes(6).toString('hex');
  const parent = dirname(targetPath);
  const versionsDir = join(parent, '.versions');
  const stagedPath = join(versionsDir, `${basename(targetPath)}-${nonce}`);
  const tempLink = `${targetPath}.next-${nonce}`;
  const backupPath = `${targetPath}.backup-${nonce}`;
  const lockPath = join(parent, '.staging.lock');
  const binaryRel = options.binaryRelativePath ?? join('Contents', 'MacOS', DEFAULT_HELPER_BINARY_NAME);
  const stagedProbePath = binaryRel ? join(stagedPath, binaryRel) : stagedPath;
  const finalProbePath = binaryRel ? join(targetPath, binaryRel) : targetPath;

  await mkdir(parent, { recursive: true, mode: 0o700 });
  const releaseLock = await acquireStagingLock(lockPath);
  let swapped = false;
  try {
    await mkdir(versionsDir, { recursive: true, mode: 0o700 });
    await runner('/usr/bin/ditto', [options.sourcePath, stagedPath]);
    await verifyBundleSignature(
      runner,
      stagedPath,
      options.expectedTeamId ?? process.env.COMPUTAH_HELPER_TEAM_ID ?? process.env.LUMEN_HELPER_TEAM_ID,
      options.designatedRequirement,
    );
    await runner('/usr/bin/xattr', ['-dr', 'com.apple.quarantine', stagedPath]);
    const selfTest = await runner(stagedProbePath, ['--self-test']);
    const parsed = parseHelperSelfTest(selfTest.stdout);
    if (!parsed) {
      throw new DriverError({ message: 'Helper --self-test probe did not return valid protocol_version JSON.' });
    }

    const existingStat = await statOrUndefined(targetPath);
    const previousTarget = existingStat?.isSymbolicLink()
      ? await readlink(targetPath).catch(() => undefined)
      : undefined;
    const hadExisting = existingStat !== undefined;
    let movedLegacyDir = false;

    await symlink(stagedPath, tempLink);
    try {
      if (existingStat && !existingStat.isSymbolicLink()) {
        await doRename(targetPath, backupPath);
        movedLegacyDir = true;
      }
      await doRename(tempLink, targetPath);
      swapped = true;
    } catch (swapError) {
      await rm(tempLink, { force: true }).catch((cleanErr) => {
        reportError(
          `computer-use staging cleanup failed for ${tempLink}: ${cleanErr instanceof Error ? cleanErr.message : String(cleanErr)}`,
        );
      });
      let rollbackNote = '';
      if (movedLegacyDir) {
        try {
          await doRename(backupPath, targetPath);
        } catch (rollbackError) {
          const rollbackMsg = rollbackError instanceof Error ? rollbackError.message : String(rollbackError);
          reportError(`computer-use staging rollback failed (${backupPath} -> ${targetPath}): ${rollbackMsg}`);
          rollbackNote = `; rollback also failed: ${rollbackMsg}`;
        }
      }
      const baseMsg = swapError instanceof Error ? swapError.message : String(swapError);
      throw new DriverError({ message: `Atomic helper swap failed: ${baseMsg}${rollbackNote}` });
    }

    if (movedLegacyDir) {
      await rm(backupPath, { recursive: true, force: true }).catch((cleanErr) => {
        reportError(
          `computer-use staging backup cleanup failed (${backupPath}): ${cleanErr instanceof Error ? cleanErr.message : String(cleanErr)}`,
        );
      });
    } else if (previousTarget && previousTarget !== stagedPath && previousTarget.startsWith(versionsDir)) {
      await rm(previousTarget, { recursive: true, force: true }).catch((cleanErr) => {
        reportError(
          `computer-use previous version cleanup failed (${previousTarget}): ${cleanErr instanceof Error ? cleanErr.message : String(cleanErr)}`,
        );
      });
    }

    return {
      targetPath,
      stagedPath,
      probePath: finalProbePath,
      protocolVersion: parsed.protocol_version,
      swappedExisting: hadExisting,
    };
  } catch (error) {
    if (!swapped) {
      await rm(tempLink, { force: true }).catch(() => undefined);
      await rm(stagedPath, { recursive: true, force: true }).catch(() => undefined);
    }
    throw error;
  } finally {
    await releaseLock();
  }
}

export type HelperDiscoveryOptions = {
  readonly homeDir?: string;
  readonly execPath?: string;
  readonly scriptPath?: string;
  readonly repoRoot?: string;
  readonly platform?: NodeJS.Platform;
  readonly envHelperPath?: string;
};

/**
 * Resolves candidate paths for `computah` (falling back to legacy `lumen-computer` builds) in strict precedence order:
 * 1. Explicit override (`--helper` / `COMPUTAH_BIN` / `LUMEN_COMPUTER_BIN`)
 * 2. Bundled beside the package/entrypoint (`bin/`, `scriptDir`, `execDir`)
 * 3. Workspace release build (`target/release-quick`, `target/release`)
 * 4. Fixed installed `.app` bundle (`/Applications/Computah.app`, `~/.computah/runtime/...`)
 */
export function resolveHelperBinaryCandidates(options: HelperDiscoveryOptions = {}): readonly string[] {
  const platform = options.platform ?? process.platform;
  const binNames = [DEFAULT_HELPER_BINARY_NAME, LEGACY_HELPER_BINARY_NAME].map((name) =>
    platform === 'win32' ? `${name}.exe` : name,
  );
  const appBundles = [DEFAULT_RUNTIME_HELPER_APP, ...LEGACY_RUNTIME_HELPER_APPS];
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
  for (const binName of binNames) pushUnique(join(pkgRoot, 'bin', binName));
  for (const dir of [scriptDir, execDir]) {
    if (!dir) continue;
    if (platform === 'darwin') {
      for (const appName of appBundles) {
        for (const binName of binNames) {
          pushUnique(join(dir, appName, 'Contents', 'MacOS', binName));
          pushUnique(join(dir, '..', 'Helpers', appName, 'Contents', 'MacOS', binName));
        }
      }
    }
    for (const binName of binNames) {
      pushUnique(join(dir, binName));
      pushUnique(join(dir, '..', 'Helpers', binName));
    }
  }

  // 2. Built release artifacts inside the workspace checkout.
  for (const binName of binNames) {
    pushUnique(join(repoRoot, 'target', 'release-quick', binName));
    pushUnique(join(repoRoot, 'target', 'release', binName));
  }

  // 3. Fixed TCC-preserving installed runtime bundle (never shadows a freshly built workspace binary).
  const runtimeDirs = [join(home, '.computah', 'runtime'), join(home, '.lumen-computer', 'runtime')];
  if (platform === 'darwin') {
    for (const appName of appBundles) {
      for (const binName of binNames) {
        pushUnique(join('/Applications', appName, 'Contents', 'MacOS', binName));
        for (const rdir of runtimeDirs) {
          pushUnique(join(rdir, appName, 'Contents', 'MacOS', binName));
        }
      }
    }
  }
  for (const rdir of runtimeDirs) {
    for (const binName of binNames) pushUnique(join(rdir, binName));
  }

  return candidates;
}

/** Synchronously resolves the first existing `computah` helper binary on disk. */
export function resolveInstalledHelperPathSync(options: HelperDiscoveryOptions = {}): string | undefined {
  return resolveHelperBinaryCandidates(options).find((candidate) => existsSync(candidate));
}
