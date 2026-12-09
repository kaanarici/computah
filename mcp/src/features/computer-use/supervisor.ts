import { type ChildProcessWithoutNullStreams, execFile, spawn } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { constants, existsSync } from 'node:fs';
import { lstat, mkdir, open, readlink, rename, rm, symlink, unlink } from 'node:fs/promises';
import { homedir } from 'node:os';
import { basename, dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { Effect, Layer } from 'effect';
import type { Json } from '../../contracts/json.ts';
import { childEnv } from '../../domain/child-env.ts';
import { log } from '../../domain/log.ts';
import {
  type AppInfo,
  type AppWindow,
  type CallMeta,
  type DisplayInfo,
  Driver,
  DriverError,
  type ElementPin,
  type Node,
  type Permissions,
  type Point,
  type Rect,
  type Shot,
  type Step,
  type Surface,
  type Tree,
  type TreeOutputMode,
  type Verb,
} from './driver.ts';
import { combineKeyChord, matchesAppIdentifier, normalizeAppId } from './policy.ts';
import {
  type ActionReceipt,
  type ForegroundState as HelperForegroundState,
  type HelperMethod,
  type HelperPushEvent,
  type HelperRequest,
  parseHelperPushEvent,
  parseHelperSelfTest,
  readWindowId,
  type WindowId,
  type PlaceKind,
  validateActionReceipt,
} from './protocol.ts';

type ForegroundState = HelperForegroundState & { readonly workspace?: string };

const DEFAULT_RUNTIME_HELPER_DIR = () => join(homedir(), '.lumen', 'runtime-computer-use');
const DEFAULT_RUNTIME_HELPER_APP = 'Lumen Computer Use.app';
const DEFAULT_HELPER_BINARY_NAME = 'lumen-computer';

export const HEARTBEAT_CHECK_MS = 10_000;
export const HEARTBEAT_KILL_MS = 35_000;
export const IDLE_BEFORE_USE_MS = 5 * 60_000;
export const IDLE_AFTER_USE_MS = 30 * 60_000;
export const LEASE_KEEPALIVE_MS = 240_000;

const MAX_LINE_BYTES = 16 * 1024 * 1024;
export const MAX_STDERR_BYTES = 4096;
const REQUEST_TIMEOUT_MS = 15_000;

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
  'LUMEN_COMPUTER_FOREGROUND_LOCK',
  'LUMEN_COMPUTER_FOREGROUND_WAIT_MS',
] as const;

/** Minimal clean environment for the native `lumen-computer` helper, adding OS display/accessibility session vars on Linux/Windows without exposing secrets. */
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

type CommandResult = { readonly stdout: string; readonly stderr: string };
type CommandRunner = (command: string, args: readonly string[]) => Promise<CommandResult>;

function defaultCommandRunner(command: string, args: readonly string[]): Promise<CommandResult> {
  return new Promise((resolve, reject) => {
    execFile(
      command,
      [...args],
      {
        env: childEnv(),
        encoding: 'utf8',
        timeout: REQUEST_TIMEOUT_MS,
        maxBuffer: 4 * 1024 * 1024,
      },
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

type StageHelperOptions = {
  readonly sourcePath: string;
  readonly targetPath?: string;
  readonly binaryRelativePath?: string;
  readonly runner?: CommandRunner;
  readonly nonce?: string;
  /** Optional expected Apple Developer Team ID verified before stripping quarantine. */
  readonly expectedTeamId?: string;
  /** Optional codesign designated requirement expression verified via `-R` before stripping quarantine. */
  readonly designatedRequirement?: string;
  /** Injectable atomic rename for testing rollback/error paths. */
  readonly swap?: (from: string, to: string) => Promise<void>;
  /** Injectable logger for surfacing rollback errors in tests and production. */
  readonly onErrorLog?: (message: string) => void;
};

type StageHelperResult = {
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
    if (code === 'EEXIST') {
      throw new DriverError({ message: 'Helper bundle staging is already in progress.' });
    }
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
 * Stages a helper bundle at a fixed runtime path so OS grants survive updates:
 * 1. Acquire exclusive sibling lock file
 * 2. Copy into immutable versioned path (`ditto`)
 * 3. Verify signature (`codesign --verify --deep --strict` + designated requirement / Team ID) BEFORE stripping quarantine
 * 4. Strip quarantine (`xattr -dr com.apple.quarantine`)
 * 5. Protocol probe (`--self-test`)
 * 6. Atomic symlink swap (`symlink` + single `rename`), surfacing any rollback failure cleanly.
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
      options.expectedTeamId ?? process.env.LUMEN_HELPER_TEAM_ID,
      options.designatedRequirement,
    );
    await runner('/usr/bin/xattr', ['-dr', 'com.apple.quarantine', stagedPath]);
    const selfTest = await runner(stagedProbePath, ['--self-test']);
    const parsed = parseHelperSelfTest(selfTest.stdout);
    if (!parsed) {
      throw new DriverError({
        message: 'Helper --self-test probe did not return valid protocol_version JSON.',
      });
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

export type TimerHandle = { readonly cancel: () => void };

export type TimerDriver = {
  readonly now: () => number;
  readonly setInterval: (fn: () => void, ms: number) => TimerHandle;
  readonly setTimeout: (fn: () => void, ms: number) => TimerHandle;
};

function defaultTimerDriver(): TimerDriver {
  return {
    now: () => Date.now(),
    setInterval: (fn, ms) => {
      const id = setInterval(fn, ms);
      id.unref();
      return { cancel: () => clearInterval(id) };
    },
    setTimeout: (fn, ms) => {
      const id = setTimeout(fn, ms);
      id.unref();
      return { cancel: () => clearTimeout(id) };
    },
  };
}

type CachedElementRef = {
  readonly elementId: number;
  readonly elementToken: string;
};

type ActiveLease = {
  readonly leaseId: string;
  readonly generation?: number;
  readonly targetApp: string;
  readonly bundleId?: string;
  readonly displayName?: string;
  readonly sessionKey: string;
  readonly conversation?: number;
  readonly runId?: string;
  readonly permissionFingerprint: string;
  lastKeepaliveAt: number;
  lastSnapshotId?: string;
  elements?: Map<string, CachedElementRef>;
};

type HelperSupervisorOptions = {
  readonly command: string;
  readonly args?: readonly string[];
  readonly timers?: TimerDriver;
  readonly heartbeatCheckMs?: number;
  readonly heartbeatKillMs?: number;
  readonly idleBeforeUseMs?: number;
  readonly idleAfterUseMs?: number;
  readonly leaseKeepaliveMs?: number;
  readonly requestTimeoutMs?: number;
  readonly onForegroundChange?: (state: ForegroundState) => void;
  readonly onHelperEvent?: (event: HelperPushEvent) => void;
  readonly onStderr?: (chunk: string) => void;
};

type PendingCall = {
  readonly method: HelperMethod;
  readonly resolve: (value: Json) => void;
  readonly reject: (err: DriverError) => void;
  readonly timeout: TimerHandle;
};

type JsonObject = { readonly [key: string]: Json | undefined };

function asJsonObject(value: Json | undefined): JsonObject | undefined {
  if (typeof value !== 'object' || value === null || Array.isArray(value)) return undefined;
  return value;
}

class AsyncMutex {
  #tail: Promise<void> = Promise.resolve();

  async run<T>(fn: () => Promise<T>): Promise<T> {
    let release!: () => void;
    const gate = new Promise<void>((resolve) => {
      release = resolve;
    });
    const prev = this.#tail;
    this.#tail = prev.then(() => gate);
    await prev;
    try {
      return await fn();
    } finally {
      release();
    }
  }
}

function userStopKey(runId: string, appIdentity: string): string {
  return `${runId}\u0000${normalizeAppId(appIdentity)}`;
}

function rpcDeliveryError(method: HelperMethod, message: string): DriverError {
  return new DriverError({ message, ...(method === 'act' ? { code: 'action_delivery_unknown' } : {}) });
}

function isDataLaneMethod(method: HelperMethod): boolean {
  return (
    method === 'displays' ||
    method === 'apps' ||
    method === 'windows' ||
    method === 'start' ||
    method === 'observe' ||
    method === 'act' ||
    method === 'preview' ||
    method === 'foreground'
  );
}

function observeBaselineKey(sessionKey: string, targetApp: string, surface: Surface, windowId?: WindowId): string {
  return `${sessionKey}\u0000${normalizeAppId(targetApp)}\u0000${surface}\u0000${windowId ?? 'selected'}`;
}

/**
 * Supervises one `lumen-computer` NDJSON stdio child process:
 * - Global launch mutex + per-session serialization mutex
 * - O(n) chunked Buffer NDJSON line framing + 16 MiB frame cap
 * - Continuous stderr draining into a 4 KiB ring buffer (never deadlocks pipe > 64 KiB)
 * - Handled `child.stdin` EPIPE / error routing to `#handleChildDeath`
 * - 10 s heartbeat checks / 35 s kill on hang
 * - 5 min pre-use / 30 min post-use idle shutdown (never reset by keepalives or health probes)
 * - 240 s active-lease keepalive
 * - User-stop memory scoped by `(runId, appIdentity)` with full wildcard lookup (`*`)
 * - Schema-validated action receipts (rejects `confirmed` without evidence, `partial` without `delivered_count`).
 */
export class HelperSupervisor {
  readonly #command: string;
  readonly #args: readonly string[];
  readonly #timers: TimerDriver;
  readonly #heartbeatCheckMs: number;
  readonly #heartbeatKillMs: number;
  readonly #idleBeforeUseMs: number;
  readonly #idleAfterUseMs: number;
  readonly #leaseKeepaliveMs: number;
  readonly #requestTimeoutMs: number;
  #onForegroundChange: ((state: ForegroundState) => void) | undefined;
  readonly #onHelperEvent: ((event: HelperPushEvent) => void) | undefined;
  readonly #onStderr: ((chunk: string) => void) | undefined;

  readonly #launchMutex = new AsyncMutex();
  readonly #sessionLocks = new Map<string, AsyncMutex>();
  readonly #pending = new Map<string, PendingCall>();
  readonly #timedOutStartRequests = new Set<string>();
  readonly #timedOutForegroundRequests = new Map<string, { readonly leaseId: string; readonly seq: number }>();
  readonly #latestForegroundSeqByLease = new Map<string, number>();
  readonly #conversationStopGen = new Map<string, number>();
  #foregroundAttemptSeq = 0;
  readonly #leases = new Map<string, ActiveLease>();
  readonly #userStopped = new Set<string>();
  readonly #nativeStops = new Map<string, { generation: number; stopped: boolean }>();
  readonly #resetOnStart = new Set<string>();
  // When each observe baseline last got a full tree: query projections and diffs never count as one.
  readonly #lastFullObserveAt = new Map<string, number>();

  #child: ChildProcessWithoutNullStreams | undefined;
  #stdoutChunks: Buffer[] = [];
  #stdoutBytes = 0;
  #stderrTail: Buffer = Buffer.alloc(0);
  #nextRequestId = 1;
  #lastResponseAt = 0;
  #lastActivityAt = 0;
  #usedAppSession = false;
  #heartbeatTimer: TimerHandle | undefined;
  #foreground: ForegroundState | null = null;
  #foregroundLeaseId: string | undefined;
  #foregroundId: string | undefined;
  #healthInFlight = false;
  #consecutiveDataTimeouts = 0;
  #closed = false;

  constructor(options: HelperSupervisorOptions) {
    this.#command = options.command;
    this.#args = options.args ?? [];
    this.#timers = options.timers ?? defaultTimerDriver();
    this.#heartbeatCheckMs = options.heartbeatCheckMs ?? HEARTBEAT_CHECK_MS;
    this.#heartbeatKillMs = options.heartbeatKillMs ?? HEARTBEAT_KILL_MS;
    this.#idleBeforeUseMs = options.idleBeforeUseMs ?? IDLE_BEFORE_USE_MS;
    this.#idleAfterUseMs = options.idleAfterUseMs ?? IDLE_AFTER_USE_MS;
    this.#leaseKeepaliveMs = options.leaseKeepaliveMs ?? LEASE_KEEPALIVE_MS;
    this.#requestTimeoutMs = options.requestTimeoutMs ?? REQUEST_TIMEOUT_MS;
    this.#onForegroundChange = options.onForegroundChange;
    this.#onHelperEvent = options.onHelperEvent;
    this.#onStderr = options.onStderr;
  }

  /** Attaches or replaces the foreground-change listener (used by the service feature to push `computer-use.foreground`). */
  setForegroundListener(listener: ((state: ForegroundState) => void) | undefined): void {
    this.#onForegroundChange = listener;
  }

  get running(): boolean {
    return this.#child !== undefined && !this.#child.killed && this.#child.exitCode === null;
  }

  get pid(): number | undefined {
    return this.#child?.pid;
  }

  get foregroundState(): ForegroundState | null {
    return this.#foreground ? { ...this.#foreground } : null;
  }

  get recentStderr(): string {
    return this.#stderrTail.toString('utf8');
  }

  activeLeases(): readonly ActiveLease[] {
    return [...this.#leases.values()].map((lease) => ({ ...lease }));
  }

  /** Marks `(runId, appIdentity)` user-stopped until cleared (supports `'*'` wildcards on runId and/or appIdentity). */
  async markUserStopped(runId: string, appIdentity: string): Promise<void> {
    this.#userStopped.add(userStopKey(runId, appIdentity));
    const matching = [...this.#leases.values()].filter(
      (lease) => (runId === '*' || lease.runId === runId) && matchesAppIdentifier(lease, appIdentity),
    );
    for (const lease of matching) {
      await this.stopLease(lease.leaseId, { userInitiated: true }).catch(() => undefined);
    }
    if (this.#foreground?.active && matchesAppIdentifier(this.#foreground, appIdentity)) {
      await this.endForeground().catch(() => undefined);
    }
  }

  /** Checks exact and wildcard (`'*'`) stop markers across `(runId, appIdentity)`. */
  isUserStopped(runId: string | undefined, appIdentity: string): boolean {
    const normApp = normalizeAppId(appIdentity);
    if (!normApp) return false;
    if (this.#userStopped.has(userStopKey('*', '*')) || this.#userStopped.has(userStopKey('*', normApp))) {
      return true;
    }
    if (!runId) return false;
    return this.#userStopped.has(userStopKey(runId, normApp)) || this.#userStopped.has(userStopKey(runId, '*'));
  }

  /** Clears user-stop markers for one `runId`, one `appIdentity`, both, or all markers when both are omitted. */
  async clearUserStop(
    runId?: string,
    appIdentity?: string,
    approved?: { readonly sessionKey: string; readonly permissionFingerprint: string },
  ): Promise<void> {
    if (approved) {
      const { sessionKey, permissionFingerprint } = approved;
      await this.#sessionMutex(sessionKey).run(async () => {
        if (this.running) {
          const reply = asJsonObject(
            await this.#sendRaw('update_permissions', {
              session_id: sessionKey,
              permission_fingerprint: permissionFingerprint,
              reset_user_stop: true,
            }),
          );
          if (Array.isArray(reply?.revoked_leases)) {
            for (const id of reply.revoked_leases) {
              if (typeof id !== 'string') continue;
              this.#leases.delete(id);
              if (id === this.#foregroundLeaseId) this.#setForeground(null);
            }
          }
        }
        const native = this.#nativeStops.get(sessionKey);
        if (native) this.#nativeStops.set(sessionKey, { ...native, stopped: false });
        this.#resetOnStart.add(sessionKey);
      });
    } else if (runId === undefined && appIdentity === undefined) {
      this.#nativeStops.clear();
      this.#resetOnStart.clear();
    }
    const normApp = appIdentity !== undefined ? normalizeAppId(appIdentity) : undefined;
    for (const key of this.#userStopped) {
      const sep = key.indexOf('\u0000');
      const keyRun = sep >= 0 ? key.slice(0, sep) : key;
      const keyApp = sep >= 0 ? key.slice(sep + 1) : '';
      const runMatches = runId === undefined || keyRun === runId || keyRun === '*';
      const appMatches = normApp === undefined || keyApp === normApp || keyApp === '*';
      if (runMatches && appMatches) this.#userStopped.delete(key);
    }
  }

  nativeStop(sessionKey: string): Readonly<{ generation: number; stopped: boolean }> {
    return this.#nativeStops.get(sessionKey) ?? { generation: 0, stopped: false };
  }

  #markNativeStop(sessionKey: string): void {
    this.#nativeStops.set(sessionKey, { generation: this.nativeStop(sessionKey).generation + 1, stopped: true });
    this.#resetOnStart.delete(sessionKey);
  }

  #assertNotUserStopped(runId: string | undefined, appIdentity: string | undefined): void {
    if (!appIdentity) return;
    if (this.isUserStopped(runId, appIdentity)) {
      throw new DriverError({
        message: `User stopped computer use for ${appIdentity} in this run; wait for the next user message or approve a fresh grant.`,
      });
    }
  }

  #sessionMutex(sessionKey: string): AsyncMutex {
    let lock = this.#sessionLocks.get(sessionKey);
    if (!lock) {
      lock = new AsyncMutex();
      this.#sessionLocks.set(sessionKey, lock);
    }
    return lock;
  }

  async #ensureStarted(): Promise<ChildProcessWithoutNullStreams> {
    if (this.#closed) throw new DriverError({ message: 'Computer-use helper supervisor is closed.' });
    if (this.running && this.#child) return this.#child;
    return this.#launchMutex.run(async () => {
      if (this.#closed) throw new DriverError({ message: 'Computer-use helper supervisor is closed.' });
      if (this.running && this.#child) return this.#child;
      const child = spawn(this.#command, [...this.#args], {
        env: helperEnv(),
        stdio: ['pipe', 'pipe', 'pipe'],
      });
      this.#child = child;
      this.#stdoutChunks = [];
      this.#stdoutBytes = 0;
      this.#stderrTail = Buffer.alloc(0);
      const now = this.#timers.now();
      this.#lastResponseAt = now;
      this.#lastActivityAt = now;
      this.#healthInFlight = false;
      this.#consecutiveDataTimeouts = 0;

      child.stdin.on('error', (err) => {
        this.#handleChildDeath(child, `Helper stdin error: ${err.message}`);
      });
      child.stdout.on('data', (chunk: Buffer) => {
        if (this.#child === child) this.#onStdoutChunk(chunk);
      });
      child.stdout.on('error', (err) => {
        this.#handleChildDeath(child, `Helper stdout error: ${err.message}`);
      });
      child.stderr.on('data', (chunk: Buffer) => this.#onStderrChunk(chunk));
      child.stderr.on('error', () => {
        // Stderr stream error is non-fatal; exit/error handlers tear down the child.
      });
      let exitReason: string | undefined;
      let closeFallbackTimer: TimerHandle | undefined;
      child.on('error', (err) => {
        closeFallbackTimer?.cancel();
        closeFallbackTimer = undefined;
        this.#handleChildDeath(child, `Helper process error: ${err.message}`);
      });
      child.on('exit', (code, signal) => {
        exitReason = signal ? `Helper exited on signal ${signal}` : `Helper exited with code ${String(code)}`;
        // Wait for `close` so buffered stdout replies drain before rejecting pending calls,
        // with a bounded fallback in case an inherited pipe keeps stdout open.
        if (this.#child === child && !closeFallbackTimer) {
          closeFallbackTimer = this.#timers.setTimeout(() => {
            closeFallbackTimer = undefined;
            this.#handleChildDeath(child, exitReason ?? 'Helper exited.');
          }, 250);
        }
      });
      child.once('close', (code, signal) => {
        closeFallbackTimer?.cancel();
        closeFallbackTimer = undefined;
        const why =
          exitReason ?? (signal ? `Helper exited on signal ${signal}` : `Helper exited with code ${String(code)}`);
        this.#handleChildDeath(child, why);
      });

      this.#startHeartbeatLoop();
      return child;
    });
  }

  #startHeartbeatLoop(): void {
    this.#heartbeatTimer?.cancel();
    this.#heartbeatTimer = this.#timers.setInterval(() => {
      void this.heartbeatOnce();
    }, this.#heartbeatCheckMs);
  }

  /** Runs one maintenance tick (35 s hang kill, 5/30 min idle exit, 240 s lease keepalive, 10 s health probe). */
  async heartbeatOnce(options: { readonly waitHealth?: boolean } = {}): Promise<void> {
    const child = this.#child;
    if (!child || !this.running) return;
    const now = this.#timers.now();
    if (now - this.#lastResponseAt >= this.#heartbeatKillMs) {
      this.#killHelper(child, `Helper unresponsive for ${this.#heartbeatKillMs} ms; killed by heartbeat monitor.`);
      return;
    }

    const idleLimit = this.#usedAppSession ? this.#idleAfterUseMs : this.#idleBeforeUseMs;
    if (this.#pending.size === 0 && now - this.#lastActivityAt >= idleLimit) {
      await this.shutdown().catch(() => undefined);
      return;
    }

    for (const lease of this.#leases.values()) {
      if (now - lease.lastKeepaliveAt >= this.#leaseKeepaliveMs) {
        lease.lastKeepaliveAt = now;
        await this.#sendRaw('keepalive', {
          lease_id: lease.leaseId,
          permission_fingerprint: lease.permissionFingerprint,
          ...(lease.generation !== undefined ? { generation: lease.generation } : {}),
        }).catch(() => undefined);
      }
    }

    if (!this.#healthInFlight) {
      this.#healthInFlight = true;
      const probe = this.#sendRaw('health', {})
        .catch(() => undefined)
        .finally(() => {
          this.#healthInFlight = false;
        });
      if (options.waitHealth) await probe;
    }
  }

  #killHelper(child: ChildProcessWithoutNullStreams, reason: string): void {
    try {
      child.kill('SIGKILL');
    } catch {
      // Child already exited.
    }
    this.#handleChildDeath(child, reason);
  }

  #handleChildDeath(child: ChildProcessWithoutNullStreams, reason: string): void {
    if (this.#child !== child) return;
    this.#child = undefined;
    this.#stdoutChunks = [];
    this.#stdoutBytes = 0;
    this.#healthInFlight = false;
    this.#consecutiveDataTimeouts = 0;
    this.#heartbeatTimer?.cancel();
    this.#heartbeatTimer = undefined;
    this.#leases.clear();
    this.#lastFullObserveAt.clear();
    if (this.#foreground?.active) {
      this.#setForeground(null);
    }
    for (const pending of this.#pending.values()) {
      pending.timeout.cancel();
      pending.reject(rpcDeliveryError(pending.method, reason));
    }
    this.#pending.clear();
    this.#timedOutStartRequests.clear();
    this.#timedOutForegroundRequests.clear();
    this.#latestForegroundSeqByLease.clear();
  }

  #onStderrChunk(chunk: Buffer): void {
    if (chunk.length === 0) return;
    if (chunk.length >= MAX_STDERR_BYTES) {
      this.#stderrTail = Buffer.from(chunk.subarray(chunk.length - MAX_STDERR_BYTES));
    } else {
      const combined = Buffer.concat([this.#stderrTail, chunk]);
      this.#stderrTail =
        combined.length > MAX_STDERR_BYTES ? combined.subarray(combined.length - MAX_STDERR_BYTES) : combined;
    }
    this.#onStderr?.(chunk.toString('utf8'));
  }

  /** O(n) NDJSON line framing: scans only newly arrived bytes for `\n` (0x0a). */
  #onStdoutChunk(chunk: Buffer): void {
    let offset = 0;
    while (offset < chunk.length) {
      const newlineIndex = chunk.indexOf(0x0a, offset);
      if (newlineIndex === -1) {
        const tail = offset === 0 ? chunk : chunk.subarray(offset);
        this.#stdoutBytes += tail.length;
        if (this.#stdoutBytes > MAX_LINE_BYTES) {
          const child = this.#child;
          if (child) this.#killHelper(child, 'Helper emitted an over-long NDJSON frame.');
          return;
        }
        this.#stdoutChunks.push(tail);
        return;
      }
      const part = chunk.subarray(offset, newlineIndex);
      const lineBytes = this.#stdoutBytes + part.length;
      if (lineBytes > MAX_LINE_BYTES) {
        const child = this.#child;
        if (child) this.#killHelper(child, 'Helper emitted an over-long NDJSON frame.');
        return;
      }
      let line: string;
      if (this.#stdoutChunks.length === 0) {
        line = part.toString('utf8').trim();
      } else {
        this.#stdoutChunks.push(part);
        line = Buffer.concat(this.#stdoutChunks, lineBytes).toString('utf8').trim();
        this.#stdoutChunks = [];
        this.#stdoutBytes = 0;
      }
      if (line) this.#handleResponseLine(line);
      offset = newlineIndex + 1;
    }
  }

  #handleHelperPushEvent(event: HelperPushEvent): void {
    this.#onHelperEvent?.(event);
    if (event.event === 'foreground_ended') {
      if (this.#foreground?.active) {
        if (this.#foregroundId !== undefined && event.foreground_id !== this.#foregroundId) return;
        this.#setForeground(null);
      } else {
        this.#onForegroundChange?.({ active: false });
      }
      return;
    }
    if (event.event === 'lease_stopped') {
      const removed = event.lease_id ? this.#leases.get(event.lease_id) : undefined;
      if (event.lease_id) this.#leases.delete(event.lease_id);
      if (removed && (event.reason === 'escape_pressed' || event.reason === 'sharing_stopped')) {
        this.#markNativeStop(removed.sessionKey);
      }
      if (
        this.#foreground?.active &&
        (event.foreground_id !== undefined ||
          this.#leases.size === 0 ||
          (removed !== undefined && matchesAppIdentifier(this.#foreground, removed.bundleId ?? removed.targetApp)))
      ) {
        this.#setForeground(null);
      }
    }
  }

  #formatHelperError(raw: Json | undefined): string {
    if (typeof raw === 'string' && raw.trim().length > 0) return raw;
    const obj = asJsonObject(raw);
    if (obj) {
      const msg = typeof obj.message === 'string' && obj.message.trim().length > 0 ? obj.message.trim() : undefined;
      const code = typeof obj.code === 'string' && obj.code.trim().length > 0 ? obj.code.trim() : undefined;
      const refusal = typeof obj.refusal === 'string' && obj.refusal.trim().length > 0 ? obj.refusal.trim() : undefined;
      if (msg && refusal && refusal !== msg) return `${msg} (${refusal})`;
      if (msg) return msg;
      if (refusal) return refusal;
      if (code) return `Helper RPC error: ${code}`;
    }
    return 'Helper RPC failed.';
  }

  #handleResponseLine(line: string): void {
    let parsed: Json;
    try {
      // SAFETY: JSON.parse returns valid JSON matching `Json`; fields are checked immediately below.
      parsed = JSON.parse(line) as Json;
    } catch {
      return;
    }
    const obj = asJsonObject(parsed);
    if (!obj) return;
    this.#lastResponseAt = this.#timers.now();

    const pushEvent = parseHelperPushEvent(parsed);
    if (pushEvent) {
      this.#handleHelperPushEvent(pushEvent);
      return;
    }

    if (typeof obj.request_id !== 'string') return;
    const pending = this.#pending.get(obj.request_id);
    if (!pending) {
      const timedOutFg = this.#timedOutForegroundRequests.get(obj.request_id);
      if (timedOutFg !== undefined) {
        this.#timedOutForegroundRequests.delete(obj.request_id);
        const result = obj.ok === true ? asJsonObject(obj.result) : undefined;
        const foregroundId = result?.foreground_id;
        const leaseId = result?.lease_id;
        const child = this.#child;
        // Never cancel a newer foreground retry on the same lease (renewals reuse `foreground_id`).
        const supersededByRetry =
          timedOutFg.leaseId.length > 0 &&
          (this.#latestForegroundSeqByLease.get(timedOutFg.leaseId) ?? 0) > timedOutFg.seq;
        if (
          !supersededByRetry &&
          child &&
          this.running &&
          typeof foregroundId === 'string' &&
          foregroundId &&
          typeof leaseId === 'string' &&
          leaseId
        ) {
          void this.#sendRaw(
            'end_foreground',
            {
              foreground_id: foregroundId,
              lease_id: leaseId,
              reason: 'late_foreground_cleanup',
            },
            { expectedPid: child.pid },
          ).catch(() => {
            if (this.#child === child) this.#killHelper(child, 'Could not release a late foreground reservation.');
          });
        }
      }
      if (this.#timedOutStartRequests.delete(obj.request_id) && obj.ok === true) {
        const lateLeaseId = asJsonObject(obj.result)?.lease_id;
        if (typeof lateLeaseId === 'string' && lateLeaseId.length > 0 && this.running) {
          void this.#sendRaw('stop', { lease_id: lateLeaseId }).catch(() => undefined);
        }
      }
      return;
    }
    this.#pending.delete(obj.request_id);
    pending.timeout.cancel();
    if (isDataLaneMethod(pending.method)) {
      this.#consecutiveDataTimeouts = 0;
    }
    if (obj.ok === true) {
      pending.resolve(obj.result ?? null);
    } else {
      const wireError = asJsonObject(obj.error);
      const rawCode = wireError?.code;
      const reason = wireError?.message;
      const code =
        rawCode === 'lease_revoked' &&
        typeof reason === 'string' &&
        reason.startsWith('user stopped automated control of ')
          ? 'user_stopped'
          : rawCode;
      pending.reject(
        new DriverError({
          message: this.#formatHelperError(obj.error),
          ...(typeof code === 'string' && code.length > 0 ? { code } : {}),
        }),
      );
    }
  }

  async #sendRaw(
    method: HelperMethod,
    params?: { readonly [key: string]: Json },
    opts?: {
      readonly timeoutMs?: number;
      readonly deadlineMs?: number;
      readonly expectedPid?: number;
    },
  ): Promise<Json> {
    if (opts?.expectedPid !== undefined && (!this.running || this.#child?.pid !== opts.expectedPid)) {
      throw new DriverError({ message: `Helper disconnected before sending "${method}".` });
    }
    // Close may send teardown to the current child, but must never allow it to restart.
    const teardown = method === 'stop' || method === 'end_foreground' || method === 'shutdown';
    const child = this.#closed && teardown && this.running ? this.#child! : await this.#ensureStarted();
    if (opts?.expectedPid !== undefined && child.pid !== opts.expectedPid) {
      throw new DriverError({ message: `Helper restarted before sending "${method}".` });
    }
    let requestedTimeoutMs = opts?.timeoutMs;
    if (opts?.deadlineMs !== undefined) {
      const remaining = opts.deadlineMs - this.#timers.now();
      if (remaining <= 0) {
        throw new DriverError({
          message: `Helper RPC "${method}" deadline expired before dispatch.`,
        });
      }
      requestedTimeoutMs = requestedTimeoutMs !== undefined ? Math.min(requestedTimeoutMs, remaining) : remaining;
    }
    const requestId = `req-${this.#nextRequestId++}`;
    const payload: HelperRequest = { request_id: requestId, method, params: params ?? {} };
    if (method !== 'health' && method !== 'keepalive') {
      this.#lastActivityAt = this.#timers.now();
    }
    if (child.stdin.destroyed || child.stdin.writableEnded) {
      const reason = `Helper stdin is closed before sending "${method}".`;
      this.#handleChildDeath(child, reason);
      throw new DriverError({ message: reason });
    }
    const effectiveTimeoutMs =
      requestedTimeoutMs !== undefined
        ? Math.max(1, Math.min(this.#requestTimeoutMs, requestedTimeoutMs))
        : this.#requestTimeoutMs;
    const fgLeaseId = method === 'foreground' && typeof params?.lease_id === 'string' ? params.lease_id : '';
    const fgAttemptSeq = method === 'foreground' ? ++this.#foregroundAttemptSeq : 0;
    if (method === 'foreground' && fgLeaseId) {
      this.#latestForegroundSeqByLease.set(fgLeaseId, fgAttemptSeq);
    }
    return new Promise<Json>((resolve, reject) => {
      const timeout = this.#timers.setTimeout(() => {
        if (!this.#pending.delete(requestId)) return;
        if (method === 'start') {
          this.#timedOutStartRequests.add(requestId);
          if (this.#timedOutStartRequests.size > 64) {
            const oldest = this.#timedOutStartRequests.values().next().value;
            if (oldest !== undefined) this.#timedOutStartRequests.delete(oldest);
          }
        }
        if (method === 'foreground') {
          this.#timedOutForegroundRequests.set(requestId, { leaseId: fgLeaseId, seq: fgAttemptSeq });
          if (this.#timedOutForegroundRequests.size > 64) {
            this.#killHelper(child, 'Too many unresolved foreground reservations.');
          }
        }
        reject(rpcDeliveryError(method, `Helper RPC "${method}" timed out after ${effectiveTimeoutMs} ms.`));
        // Control-lane `health` replies can keep the heartbeat fresh even if the serial data-lane
        // worker is wedged in a native OS call. Restart after two consecutive full-budget data-lane
        // timeouts so the next call recovers cleanly instead of timing out forever.
        if (isDataLaneMethod(method) && requestedTimeoutMs === undefined && this.#child === child) {
          this.#consecutiveDataTimeouts += 1;
          if (this.#consecutiveDataTimeouts >= 2) {
            this.#killHelper(child, 'Helper data lane unresponsive across consecutive RPC timeouts; restarting.');
          }
        }
      }, effectiveTimeoutMs);
      this.#pending.set(requestId, { method, resolve, reject, timeout });
      try {
        child.stdin.write(`${JSON.stringify(payload)}\n`, (err) => {
          if (!err) return;
          if (this.#pending.delete(requestId)) {
            timeout.cancel();
            reject(rpcDeliveryError(method, `Failed writing helper RPC "${method}": ${err.message}`));
          }
          this.#handleChildDeath(child, `Helper stdin write error: ${err.message}`);
        });
      } catch (err) {
        const message = err instanceof Error ? err.message : String(err);
        if (this.#pending.delete(requestId)) {
          timeout.cancel();
          reject(new DriverError({ message: `Failed writing helper RPC "${method}": ${message}` }));
        }
        this.#handleChildDeath(child, `Helper stdin write error: ${message}`);
      }
    });
  }

  #setForeground(next: ForegroundState | null): void {
    this.#foreground = next;
    if (!next?.active) {
      this.#foregroundLeaseId = undefined;
      this.#foregroundId = undefined;
    }
    this.#onForegroundChange?.(next ?? { active: false });
  }

  #findLease(sessionKey: string, _targetApp?: string): ActiveLease | undefined {
    for (const lease of this.#leases.values()) {
      if (lease.sessionKey === sessionKey) return lease;
    }
    return undefined;
  }

  async #authorizedLeaseLocked(options: LeaseOptions, start: boolean): Promise<ActiveLease | undefined> {
    const current = this.#findLease(options.sessionKey);
    if (
      current &&
      (options.permissionFingerprint === undefined || current.permissionFingerprint === options.permissionFingerprint)
    )
      return current;
    if (current) await this.stopLease(current.leaseId);
    return start ? this.#startLeaseLocked(options) : undefined;
  }

  async #startLeaseLocked(options: LeaseOptions): Promise<ActiveLease> {
    const appId = options.bundleId ?? options.targetApp;
    this.#assertNotUserStopped(options.runId, appId);
    if (this.nativeStop(options.sessionKey).stopped)
      throw new DriverError({
        code: 'lease_revoked',
        message: 'A fresh app grant is required after the user stopped sharing.',
      });
    const permissionFingerprint = options.permissionFingerprint ?? 'default';
    const stopGenBefore = this.#conversationStopGeneration(options.sessionKey, options.conversation);
    const sendOpts =
      options.timeoutMs !== undefined || options.deadlineMs !== undefined || options.expectedPid !== undefined
        ? {
            ...(options.timeoutMs !== undefined ? { timeoutMs: options.timeoutMs } : {}),
            ...(options.deadlineMs !== undefined ? { deadlineMs: options.deadlineMs } : {}),
            ...(options.expectedPid !== undefined ? { expectedPid: options.expectedPid } : {}),
          }
        : undefined;
    const reply = await this.#sendRaw(
      'start',
      {
        session_id: options.sessionKey,
        app_id: appId,
        permission_fingerprint: permissionFingerprint,
        ...(this.#resetOnStart.has(options.sessionKey) ? { reset_user_stop: true } : {}),
        ...(options.conversation !== undefined ? { conversation: options.conversation } : {}),
        ...(options.launchIfClosed === true ? { launch_if_closed: true } : {}),
      },
      sendOpts,
    ).catch((error) => {
      if (error instanceof DriverError && error.code === 'user_stopped') {
        const stale = this.#findLease(options.sessionKey);
        if (stale) {
          this.#leases.delete(stale.leaseId);
          if (stale.leaseId === this.#foregroundLeaseId) this.#setForeground(null);
        }
        this.#markNativeStop(options.sessionKey);
      }
      throw error;
    });
    const obj = asJsonObject(reply);
    const leaseId = obj?.lease_id;
    if (typeof leaseId !== 'string' || !leaseId)
      throw new DriverError({ message: 'Helper start did not return a lease ID.' });
    const generation = typeof obj?.generation === 'number' ? obj.generation : undefined;
    this.#resetOnStart.delete(options.sessionKey);
    if (
      this.isUserStopped(options.runId, appId) ||
      this.nativeStop(options.sessionKey).stopped ||
      this.#conversationStopGeneration(options.sessionKey, options.conversation) !== stopGenBefore
    ) {
      await this.stopLease(leaseId, { userInitiated: true });
      throw new DriverError({
        code: 'lease_revoked',
        message: 'The person stopped computer use while the lease was starting.',
      });
    }
    const lease: ActiveLease = {
      leaseId,
      permissionFingerprint,
      ...(generation !== undefined ? { generation } : {}),
      targetApp: options.targetApp,
      bundleId: appId,
      ...(options.displayName !== undefined ? { displayName: options.displayName } : {}),
      sessionKey: options.sessionKey,
      ...(options.conversation !== undefined ? { conversation: options.conversation } : {}),
      ...(options.runId !== undefined ? { runId: options.runId } : {}),
      lastKeepaliveAt: this.#timers.now(),
    };
    const previous = this.#findLease(options.sessionKey);
    if (previous && previous.leaseId !== leaseId) {
      this.#leases.delete(previous.leaseId);
      if (previous.leaseId === this.#foregroundLeaseId) this.#setForeground(null);
    }
    this.#leases.set(leaseId, lease);
    this.#usedAppSession = true;
    return lease;
  }

  #recordObserveSnapshot(lease: ActiveLease | undefined, reply: Json): void {
    if (!lease) return;
    const obj = asJsonObject(reply);
    if (!obj) return;
    if (typeof obj.snapshot_id === 'string' && obj.snapshot_id.length > 0) {
      lease.lastSnapshotId = obj.snapshot_id;
    }
    if (!Array.isArray(obj.elements)) return;
    const map = new Map<string, CachedElementRef>();
    for (const item of obj.elements) {
      const entry = asJsonObject(item);
      if (!entry || typeof entry.element_id !== 'number' || typeof entry.element_token !== 'string') continue;
      const ref: CachedElementRef = {
        elementId: entry.element_id,
        elementToken: entry.element_token,
      };
      map.set(String(entry.element_id), ref);
      map.set(entry.element_token, ref);
    }
    lease.elements = map;
  }

  /** Sends a session-serialized RPC to the helper. */
  async request(
    method: HelperMethod,
    params?: { readonly [key: string]: Json },
    sessionKey?: string,
    opts?: {
      readonly timeoutMs?: number;
      readonly deadlineMs?: number;
      readonly expectedPid?: number;
    },
  ): Promise<Json> {
    if (!sessionKey) return this.#sendRaw(method, params, opts);
    return this.#sessionMutex(sessionKey).run(() => this.#sendRaw(method, params, opts));
  }

  async startLease(options: LeaseOptions): Promise<ActiveLease> {
    const appId = options.bundleId ?? options.targetApp;
    this.#assertNotUserStopped(options.runId, appId);
    return this.#sessionMutex(options.sessionKey).run(async () => ({
      ...(await this.#startLeaseLocked(options)),
    }));
  }

  /** Fences in-flight `start` calls for `(workspace, conversation)` against a concurrent Stop. */
  fenceConversationStop(conversation: number, workspace?: string): void {
    const key = workspace !== undefined ? `ws:${workspace}:conv:${conversation}` : `conv:${conversation}`;
    this.#conversationStopGen.set(key, (this.#conversationStopGen.get(key) ?? 0) + 1);
  }

  #conversationStopGeneration(sessionKey: string, conversation?: number): number {
    if (conversation === undefined) return 0;
    const wsPrefix = sessionKey.split(':conv:')[0];
    const scoped =
      wsPrefix && wsPrefix.startsWith('ws:')
        ? (this.#conversationStopGen.get(`${wsPrefix}:conv:${conversation}`) ?? 0)
        : 0;
    const globalConv = this.#conversationStopGen.get(`conv:${conversation}`) ?? 0;
    return scoped + globalConv;
  }

  async stopLease(
    leaseId: string,
    opts?: {
      readonly timeoutMs?: number;
      readonly deadlineMs?: number;
      readonly expectedPid?: number;
      readonly userInitiated?: boolean;
    },
  ): Promise<boolean> {
    const existing = this.#leases.get(leaseId);
    this.#leases.delete(leaseId);
    if (existing && opts?.userInitiated) this.#markNativeStop(existing.sessionKey);
    if (!this.running) return existing !== undefined;
    await this.#sendRaw(
      'stop',
      {
        lease_id: leaseId,
        ...(opts?.userInitiated ? { user_initiated: true } : {}),
      },
      opts,
    ).catch(() => undefined);
    return true;
  }

  async stopAllLeases(targetApp?: string): Promise<number> {
    const matching = [...this.#leases.values()].filter(
      (lease) => targetApp === undefined || matchesAppIdentifier(lease, targetApp),
    );
    let stopped = 0;
    for (const lease of matching) {
      if (await this.stopLease(lease.leaseId).catch(() => false)) stopped++;
    }
    return stopped;
  }

  async windows(options: LeaseOptions): Promise<readonly AppWindow[]> {
    return this.#sessionMutex(options.sessionKey).run(async () => {
      this.#assertNotUserStopped(options.runId, options.targetApp);
      const lease = (await this.#authorizedLeaseLocked(options, true))!;
      return parseHelperWindows(await this.#sendRaw('windows', { lease_id: lease.leaseId }));
    });
  }

  async observe(options: {
    readonly targetApp: string;
    readonly surface?: Surface;
    readonly sessionKey: string;
    readonly conversationId?: number;
    readonly runId?: string;
    readonly permissionFingerprint?: string;
    readonly query?: string;
    readonly clearedBefore?: number;
    readonly recordBaseline?: boolean;
    readonly disableDiffing?: boolean;
    readonly whole?: boolean;
    readonly includeScreenshot?: boolean;
    readonly windowId?: WindowId;
    readonly ensureLease?: boolean;
  }): Promise<Json> {
    this.#assertNotUserStopped(options.runId, options.targetApp);
    return this.#sessionMutex(options.sessionKey).run(async () => {
      this.#assertNotUserStopped(options.runId, options.targetApp);
      const lease = await this.#authorizedLeaseLocked(
        {
          ...options,
          ...(options.conversationId !== undefined ? { conversation: options.conversationId } : {}),
        },
        options.ensureLease === true,
      );
      this.#usedAppSession = true;
      const surface = options.surface ?? 'window';
      const obsKey = observeBaselineKey(options.sessionKey, options.targetApp, surface, options.windowId);
      const lastFull = this.#lastFullObserveAt.get(obsKey);
      const evictedByCompaction = options.clearedBefore !== undefined && (lastFull ?? 0) < options.clearedBefore;
      const disableDiffing = options.disableDiffing === true || evictedByCompaction;
      // The helper answers a full tree when diffing is off or it has no baseline yet; a query answers a projection.
      const full = options.query === undefined && (disableDiffing || lastFull === undefined);
      const reply = await this.#sendRaw('observe', {
        ...(lease ? { lease_id: lease.leaseId, permission_fingerprint: lease.permissionFingerprint } : {}),
        ...(lease?.generation !== undefined ? { generation: lease.generation } : {}),
        target_app: options.targetApp,
        surface,
        ...(options.windowId !== undefined ? { window_id: options.windowId } : {}),
        ...(options.query !== undefined ? { query: options.query } : {}),
        ...(options.recordBaseline === false ? { skip_diff_baseline: true } : {}),
        ...(disableDiffing ? { disable_diffing: true } : {}),
        ...(options.whole ? { whole: true } : {}),
        ...(options.includeScreenshot ? { include_screenshot: true } : {}),
      });
      if (
        options.windowId !== undefined &&
        surface === 'window' &&
        readWindowId(asJsonObject(reply)?.window_id) !== readWindowId(options.windowId)
      ) {
        throw new DriverError({ code: 'window_moved', message: 'The helper did not observe the requested window.' });
      }
      this.#recordObserveSnapshot(lease, reply);
      if (options.windowId !== undefined && surface === 'window') {
        this.#lastFullObserveAt.delete(observeBaselineKey(options.sessionKey, options.targetApp, surface));
      }
      if (full && options.recordBaseline !== false) {
        this.#lastFullObserveAt.set(obsKey, Math.max(this.#timers.now(), options.clearedBefore ?? 0));
      }
      return reply;
    });
  }

  /** Resolves cached snapshot + element token for a session lease (used when translating high-level `Step` into Rust `ActRequest`). */
  cachedTargetFor(
    sessionKey: string,
    targetApp: string,
    nodeId: string,
  ):
    | {
        readonly leaseId: string;
        readonly generation?: number;
        readonly snapshotId: string;
        readonly element: CachedElementRef;
      }
    | undefined {
    const lease = this.#findLease(sessionKey, targetApp);
    if (!lease?.lastSnapshotId || !lease.elements) return undefined;
    const element = lease.elements.get(nodeId);
    if (!element) return undefined;
    return {
      leaseId: lease.leaseId,
      ...(lease.generation !== undefined ? { generation: lease.generation } : {}),
      snapshotId: lease.lastSnapshotId,
      element,
    };
  }

  /**
   * Executes an action in the helper and schema-validates its returned `ActionReceipt`.
   * Rejects `confirmed` without evidence and `partial` without `delivered_count`.
   */
  async act(options: {
    readonly targetApp: string;
    readonly sessionKey: string;
    readonly runId?: string;
    readonly permissionFingerprint?: string;
    readonly params: { readonly [key: string]: Json };
  }): Promise<ActionReceipt> {
    this.#assertNotUserStopped(options.runId, options.targetApp);
    return this.#sessionMutex(options.sessionKey).run(async () => {
      this.#assertNotUserStopped(options.runId, options.targetApp);
      this.#usedAppSession = true;
      const lease = this.#findLease(options.sessionKey, options.targetApp);
      if (options.permissionFingerprint !== undefined && lease?.permissionFingerprint !== options.permissionFingerprint)
        throw new DriverError({
          code: 'lease_revoked',
          message: 'The app lease no longer matches the approved permissions. Read the app again.',
        });
      let reply: Json;
      try {
        reply = await this.#sendRaw('act', {
          ...(lease && options.params.lease_id === undefined ? { lease_id: lease.leaseId } : {}),
          ...(lease?.lastSnapshotId && options.params.snapshot_id === undefined
            ? { snapshot_id: lease.lastSnapshotId }
            : {}),
          ...(lease?.generation !== undefined && options.params.generation === undefined
            ? { generation: lease.generation }
            : {}),
          ...options.params,
          target_app: options.targetApp,
          ...(lease ? { permission_fingerprint: lease.permissionFingerprint } : {}),
        });
      } catch (error) {
        if (!(error instanceof DriverError) || error.code !== 'action_delivery_unknown') throw error;
        return {
          effect: 'unverifiable',
          deliveryUncertain: true,
          summary: `Input may have taken effect. ${error.message}`,
        };
      }
      const validated = validateActionReceipt(reply);
      if (!validated.ok) {
        return {
          effect: 'unverifiable',
          deliveryUncertain: true,
          summary: `Input may have taken effect, but the reply was invalid. ${validated.reason}`,
        };
      }
      return validated.receipt;
    });
  }

  /** Sends an `ActionKind::Paste` action to the helper (targeting an observed element when `nodeId` is given). */
  async paste(options: {
    readonly targetApp: string;
    readonly sessionKey: string;
    readonly text: string;
    readonly nodeId?: string;
    readonly runId?: string;
  }): Promise<ActionReceipt> {
    const cached =
      options.nodeId !== undefined
        ? this.cachedTargetFor(options.sessionKey, options.targetApp, options.nodeId)
        : undefined;
    // Pasting into whatever has focus instead of the element asked for would put the text somewhere unseen.
    if (options.nodeId !== undefined && !cached) {
      throw new DriverError({
        message: `Element ${options.nodeId} is not in the last read of ${options.targetApp}; read the app again before pasting.`,
        code: 'stale_element',
      });
    }
    const kind: Json = cached
      ? {
          action: 'paste',
          text: options.text,
          target: {
            element_id: cached.element.elementId,
            element_token: cached.element.elementToken,
          },
        }
      : { action: 'paste', text: options.text };
    return this.act({
      targetApp: options.targetApp,
      sessionKey: options.sessionKey,
      ...(options.runId !== undefined ? { runId: options.runId } : {}),
      params: {
        ...(cached ? { lease_id: cached.leaseId, snapshot_id: cached.snapshotId } : {}),
        ...(cached?.generation !== undefined ? { generation: cached.generation } : {}),
        kind,
      },
    });
  }

  async beginForeground(options: {
    readonly targetApp: string;
    readonly bundleId?: string;
    readonly place?: string;
    readonly placeKind?: PlaceKind;
    readonly conversation?: number;
    readonly workspace?: string;
    readonly action?: string;
    readonly sessionKey: string;
    readonly runId?: string;
    readonly permissionFingerprint?: string;
  }): Promise<ForegroundState> {
    const appId = options.bundleId ?? options.targetApp;
    this.#assertNotUserStopped(options.runId, appId);
    return this.#sessionMutex(options.sessionKey).run(async () => {
      this.#assertNotUserStopped(options.runId, appId);
      const lease = (await this.#authorizedLeaseLocked(options, true))!;
      this.#assertNotUserStopped(options.runId, appId);
      this.#usedAppSession = true;
      if (
        this.#foreground?.active &&
        this.#foregroundLeaseId !== undefined &&
        this.#foregroundLeaseId !== lease.leaseId &&
        this.#foreground.workspace === options.workspace &&
        this.#foreground.conversation === options.conversation
      ) {
        await this.endForeground();
      }
      const reply = await this.#sendRaw('foreground', {
        lease_id: lease.leaseId,
        reason: options.action ?? 'foreground action',
        target_app: appId,
        ...(options.bundleId !== undefined ? { bundle_id: options.bundleId } : {}),
        ...(options.conversation !== undefined ? { conversation: options.conversation } : {}),
        ...(options.action !== undefined ? { action: options.action } : {}),
      });
      if (this.#leases.get(lease.leaseId) !== lease)
        throw new DriverError({
          code: 'lease_revoked',
          message: 'The person stopped computer use during foreground takeover.',
        });
      const obj = asJsonObject(reply);
      this.#foregroundLeaseId = typeof obj?.lease_id === 'string' ? obj.lease_id : lease.leaseId;
      this.#foregroundId = typeof obj?.foreground_id === 'string' ? obj.foreground_id : undefined;
      const state: ForegroundState = {
        active: true,
        targetApp: options.targetApp,
        bundleId: appId,
        place: options.place ?? 'local',
        placeKind: options.placeKind ?? 'local',
        ...(options.workspace !== undefined ? { workspace: options.workspace } : {}),
        ...(options.conversation !== undefined ? { conversation: options.conversation } : {}),
        ...(options.action !== undefined ? { action: options.action } : {}),
      };
      this.#setForeground(state);
      return state;
    });
  }

  async endForeground(): Promise<void> {
    if (this.running) {
      await this.#sendRaw('end_foreground', {
        ...(this.#foregroundLeaseId !== undefined ? { lease_id: this.#foregroundLeaseId } : {}),
        ...(this.#foregroundId !== undefined ? { foreground_id: this.#foregroundId } : {}),
      }).catch(() => undefined);
    }
    this.#setForeground(null);
  }

  async shutdown(): Promise<void> {
    const child = this.#child;
    if (!child) {
      this.#leases.clear();
      this.#lastFullObserveAt.clear();
      if (this.#foreground?.active) this.#setForeground(null);
      return;
    }
    this.#heartbeatTimer?.cancel();
    this.#heartbeatTimer = undefined;
    await this.stopAllLeases().catch(() => undefined);
    if (this.#foreground?.active) {
      await this.endForeground().catch(() => undefined);
    }
    try {
      if (this.running) {
        await this.#sendRaw('shutdown', {});
      }
    } catch {
      // Force kill below if graceful shutdown did not settle.
    }
    if (this.#child === child) {
      this.#killHelper(child, 'Helper shut down.');
    }
  }

  async close(): Promise<void> {
    this.#closed = true;
    await this.shutdown();
  }
}

const VALID_VERBS: ReadonlySet<string> = new Set<Verb>([
  'click',
  'hover',
  'drag',
  'type',
  'paste',
  'press',
  'select',
  'check',
  'scroll',
  'secondary_action',
  'expand',
  'collapse',
]);

const VALID_OUTPUT_MODES: ReadonlySet<string> = new Set<TreeOutputMode>([
  'full',
  'diff',
  'unchanged',
  'full_fallback',
  'query_projection',
]);

function parseRect(raw: Json | undefined): Rect | undefined {
  const obj = asJsonObject(raw);
  if (
    !obj ||
    typeof obj.x !== 'number' ||
    typeof obj.y !== 'number' ||
    typeof obj.width !== 'number' ||
    typeof obj.height !== 'number'
  ) {
    return undefined;
  }
  return { x: obj.x, y: obj.y, width: obj.width, height: obj.height };
}

function parseStringList(raw: Json | undefined): readonly string[] | undefined {
  if (!Array.isArray(raw)) return undefined;
  const out = raw.filter((v): v is string => typeof v === 'string' && v.length > 0);
  return out.length > 0 ? out : undefined;
}

function parseVerbList(raw: Json | undefined): readonly Verb[] | undefined {
  if (!Array.isArray(raw)) return undefined;
  const verbs: Verb[] = [];
  for (const v of raw) {
    if (typeof v === 'string' && VALID_VERBS.has(v)) {
      // SAFETY: `v` was verified against `VALID_VERBS`.
      verbs.push(v as Verb);
    }
  }
  return verbs;
}

function parseHelperApps(raw: Json): readonly AppInfo[] {
  const obj = asJsonObject(raw);
  const list = Array.isArray(raw) ? raw : Array.isArray(obj?.apps) ? obj.apps : [];
  const out: AppInfo[] = [];
  for (const item of list) {
    const entry = asJsonObject(item);
    const id = typeof entry?.app_id === 'string' ? entry.app_id : typeof entry?.id === 'string' ? entry.id : undefined;
    if (!entry || !id || typeof entry.name !== 'string') continue;
    const signer =
      typeof entry.code_identity === 'string'
        ? entry.code_identity
        : typeof entry.signer === 'string'
          ? entry.signer
          : 'unverified';
    const running = typeof entry.running === 'boolean' ? entry.running : typeof entry.pid === 'number';
    out.push({ id, name: entry.name, signer, running });
  }
  return out;
}

function defaultVerbsForRole(role: string, secure: boolean): readonly Verb[] {
  const r = role.toLowerCase();
  if (r.includes('textfield') || r.includes('textarea') || r.includes('searchfield') || r.includes('edit')) {
    return secure ? ['click'] : ['click', 'type', 'press'];
  }
  if (r.includes('checkbox') || r.includes('switch') || r.includes('radio')) return ['click', 'check'];
  if (r.includes('scroll')) return ['scroll'];
  if (r.includes('disclosure') || r.includes('outline') || r.includes('row')) return ['click', 'expand', 'collapse'];
  return ['click'];
}

function readCaptureBackend(obj: JsonObject | undefined): string | undefined {
  if (!obj) return undefined;
  const direct = obj.capture_backend;
  if (typeof direct === 'string' && direct.trim().length > 0) return direct.trim();
  const shot = asJsonObject(obj.screenshot);
  const nested = shot?.capture_backend;
  return typeof nested === 'string' && nested.trim().length > 0 ? nested.trim() : undefined;
}

function parseHelperDisplays(raw: Json): readonly DisplayInfo[] {
  if (!Array.isArray(raw)) throw new DriverError({ message: 'The helper did not return a display list.' });
  return raw.flatMap((entry) => {
    const obj = asJsonObject(entry);
    const id = typeof obj?.display_id === 'number' && Number.isSafeInteger(obj.display_id) ? obj.display_id : undefined;
    const bounds = parseRect(obj?.bounds);
    const visibleBounds = parseRect(obj?.visible_bounds) ?? bounds;
    const scale = typeof obj?.scale === 'number' && Number.isFinite(obj.scale) && obj.scale > 0 ? obj.scale : 1;
    return id !== undefined && bounds && visibleBounds
      ? [{ id, bounds, visibleBounds, scale, isMain: obj?.is_main === true }]
      : [];
  });
}

function parseHelperWindows(raw: Json): readonly AppWindow[] {
  if (!Array.isArray(raw)) throw new DriverError({ message: 'The helper did not return a window list.' });
  return raw.flatMap((entry) => {
    const win = asJsonObject(entry);
    const id = readWindowId(win?.window_id);
    const bounds = parseRect(win?.bounds);
    return win?.selectable === true && id !== undefined && typeof win.title === 'string'
      ? [
          {
            id,
            title: win.title,
            ...(bounds ? { bounds } : {}),
            focused: win.focused === true,
            minimized: win.minimized === true,
          },
        ]
      : [];
  });
}

function parseHelperTree(raw: Json): Tree {
  const obj = asJsonObject(raw);
  const title = typeof obj?.title === 'string' ? obj.title : '';
  const captureBackend = readCaptureBackend(obj);
  const snapshotId = typeof obj?.snapshot_id === 'string' && obj.snapshot_id.length > 0 ? obj.snapshot_id : undefined;
  const leaseId = typeof obj?.lease_id === 'string' && obj.lease_id.length > 0 ? obj.lease_id : undefined;
  const generation = typeof obj?.generation === 'number' ? obj.generation : undefined;
  const rawMode =
    typeof obj?.output_mode === 'string' && VALID_OUTPUT_MODES.has(obj.output_mode) ? obj.output_mode : undefined;
  // SAFETY: `rawMode` was verified against `VALID_OUTPUT_MODES`.
  const outputMode = rawMode as TreeOutputMode | undefined;
  const treeMarkdown = typeof obj?.tree_markdown === 'string' ? obj.tree_markdown : undefined;
  const bounds = parseRect(obj?.bounds);
  const windowId = readWindowId(obj?.window_id);
  const metaFields = {
    ...(windowId !== undefined ? { windowId } : {}),
    ...(typeof obj?.traversal_complete === 'boolean' ? { traversalComplete: obj.traversal_complete } : {}),
    ...(typeof obj?.truncated === 'boolean' ? { truncated: obj.truncated } : {}),
    ...(typeof obj?.shown_nodes === 'number' && Number.isSafeInteger(obj.shown_nodes) && obj.shown_nodes >= 0
      ? { shownNodes: obj.shown_nodes }
      : {}),
    ...(bounds !== undefined ? { bounds } : {}),
    ...(typeof obj?.scale_x === 'number' ? { scaleX: obj.scale_x } : {}),
    ...(typeof obj?.scale_y === 'number' ? { scaleY: obj.scale_y } : {}),
    ...(typeof obj?.image_width === 'number' ? { imageWidth: obj.image_width } : {}),
    ...(typeof obj?.image_height === 'number' ? { imageHeight: obj.image_height } : {}),
    ...(snapshotId !== undefined ? { snapshotId } : {}),
    ...(leaseId !== undefined ? { leaseId } : {}),
    ...(generation !== undefined ? { generation } : {}),
    ...(outputMode !== undefined ? { outputMode } : {}),
    ...(treeMarkdown !== undefined ? { treeMarkdown } : {}),
    ...(captureBackend !== undefined ? { captureBackend } : {}),
  };
  const nodes: Node[] = [];
  // Canonical Rust ObserveResponse emits `elements[]` with depth, value, flags, verbs, secondary_actions, and tokens.
  if (Array.isArray(obj?.elements)) {
    for (const item of obj.elements) {
      const entry = asJsonObject(item);
      if (!entry || typeof entry.element_id !== 'number' || typeof entry.role !== 'string') continue;
      const secure = entry.secure === true;
      const sensitive = entry.sensitive === true;
      const explicitVerbs = parseVerbList(entry.verbs);
      const flags = parseStringList(entry.flags);
      const secondaryActions = parseStringList(entry.secondary_actions);
      const bounds = parseRect(entry.bounds);
      const pin: ElementPin | undefined =
        leaseId !== undefined && snapshotId !== undefined && typeof entry.element_token === 'string'
          ? {
              leaseId,
              snapshotId,
              ...(generation !== undefined ? { generation } : {}),
              elementId: entry.element_id,
              elementToken: entry.element_token,
            }
          : undefined;
      nodes.push({
        id: String(entry.element_id),
        role: entry.role,
        label: typeof entry.label === 'string' ? entry.label : '',
        depth: typeof entry.depth === 'number' ? entry.depth : 0,
        verbs: explicitVerbs !== undefined ? explicitVerbs : defaultVerbsForRole(entry.role, secure),
        ...(secure ? { secure: true } : {}),
        ...(sensitive ? { sensitive: true } : {}),
        ...(!secure && !sensitive && typeof entry.value === 'string' ? { value: entry.value } : {}),
        ...(typeof entry.shortcut === 'string' && entry.shortcut.length > 0 ? { shortcut: entry.shortcut } : {}),
        ...(flags !== undefined ? { flags } : {}),
        ...(bounds !== undefined ? { bounds } : {}),
        ...(secondaryActions !== undefined ? { secondaryActions } : {}),
        ...(pin !== undefined ? { pin } : {}),
      });
    }
    return { title, nodes, ...metaFields };
  }
  if (Array.isArray(obj?.nodes)) {
    for (const item of obj.nodes) {
      const entry = asJsonObject(item);
      if (!entry || typeof entry.id !== 'string' || typeof entry.role !== 'string') continue;
      const verbs = parseVerbList(entry.verbs) ?? [];
      const flags = parseStringList(entry.flags);
      const secondaryActions = parseStringList(entry.secondary_actions);
      nodes.push({
        id: entry.id,
        role: entry.role,
        label: typeof entry.label === 'string' ? entry.label : '',
        depth: typeof entry.depth === 'number' ? entry.depth : 0,
        verbs,
        ...(entry.secure === true ? { secure: true } : typeof entry.value === 'string' ? { value: entry.value } : {}),
        ...(flags !== undefined ? { flags } : {}),
        ...(secondaryActions !== undefined ? { secondaryActions } : {}),
      });
    }
  }
  return { title, nodes, ...metaFields };
}

function parseHelperShot(raw: Json | undefined): Shot {
  const obj = asJsonObject(raw);
  if (!obj || typeof obj.width !== 'number' || typeof obj.height !== 'number') {
    throw new DriverError({ message: 'Helper screenshot did not return valid image dimensions.' });
  }
  const captureBackend = readCaptureBackend(obj);
  const backendField = captureBackend !== undefined ? { captureBackend } : {};
  if (typeof obj.data_url === 'string') {
    const match = /^data:(image\/(?:png|jpeg));base64,([A-Za-z0-9+/=]+)$/.exec(obj.data_url.trim());
    if (!match) {
      throw new DriverError({ message: 'Helper screenshot returned an unsupported image data URL.' });
    }
    // SAFETY: regex capture group 1 strictly matches `'image/png' | 'image/jpeg'`.
    const mimeType = match[1] as 'image/png' | 'image/jpeg';
    return { data: match[2]!, mimeType, width: obj.width, height: obj.height, ...backendField };
  }
  if (typeof obj.data === 'string' && obj.data.length > 0) {
    return {
      data: obj.data,
      mimeType: 'image/png',
      width: obj.width,
      height: obj.height,
      ...backendField,
    };
  }
  throw new DriverError({ message: 'Helper screenshot did not return valid image data.' });
}

// The helper maps a point by applying the snapshot scale and then adding the window's screen origin.
export function snapshotWindowCenter(bounds: Pick<Rect, 'width' | 'height'>, scaleX: number, scaleY: number): Point {
  return { x: bounds.width / (2 * scaleX), y: bounds.height / (2 * scaleY) };
}

function wireActionTarget(element: CachedElementRef | undefined, point: Point | undefined): Json {
  if (element) return { kind: 'element', element_id: element.elementId, element_token: element.elementToken };
  if (point) return { kind: 'point', x: point.x, y: point.y };
  throw new DriverError({
    code: 'invalid_action',
    message: 'Action requires a pinned element or coordinate target.',
  });
}

export function buildActionKind(step: Step, element?: CachedElementRef, secondaryElement?: CachedElementRef): Json {
  const elRef = element ? { element_id: element.elementId, element_token: element.elementToken } : undefined;
  if (step.verb === 'hover') {
    return { action: 'hover', target: wireActionTarget(element, step.point) };
  }
  if (step.verb === 'drag') {
    return {
      action: 'drag',
      from: wireActionTarget(element, step.point),
      to: wireActionTarget(secondaryElement, step.toPoint),
    };
  }
  if (step.verb === 'type') {
    const useKeys =
      step.mode === 'keys' || !elRef || (step.nodeFlags !== undefined && !step.nodeFlags.includes('settable'));
    if (useKeys) {
      return { action: 'type_text', text: step.value ?? '', ...(elRef ? { target: elRef } : {}) };
    }
    return { action: 'set_value', target: elRef, value: step.value ?? '' };
  }
  if (step.verb === 'paste') {
    return { action: 'paste', text: step.value ?? '', ...(elRef ? { target: elRef } : {}) };
  }
  if (step.verb === 'press') {
    return {
      action: 'press_key',
      chord: combineKeyChord(step.value ?? '', step.modifiers),
      ...(elRef ? { target: elRef } : {}),
    };
  }
  if (step.verb === 'scroll') {
    const dir =
      step.value === 'up' || step.value === 'down' || step.value === 'left' || step.value === 'right'
        ? step.value
        : 'down';
    const amount = step.amount !== undefined ? Math.max(1, Math.min(20, Math.round(step.amount))) : 3;
    return {
      action: 'scroll',
      target: wireActionTarget(element, step.point),
      direction: dir,
      amount,
    };
  }
  if (step.verb === 'secondary_action') {
    if (!elRef) {
      throw new DriverError({
        code: 'invalid_action',
        message: 'secondary_action requires a pinned element target.',
      });
    }
    return {
      action: 'secondary_action',
      target: elRef,
      action_name: step.actionName ?? step.value ?? '',
    };
  }
  if (step.verb === 'check') {
    if (!elRef) {
      throw new DriverError({
        code: 'invalid_action',
        message: 'check requires a pinned element target.',
      });
    }
    const desired = step.value !== 'off' && step.value !== 'false' && step.value !== '0';
    return { action: 'set_checked', target: elRef, checked: desired };
  }
  if (step.verb === 'expand' || step.verb === 'collapse') {
    if (!elRef) {
      throw new DriverError({
        code: 'invalid_action',
        message: `${step.verb} requires a pinned element target.`,
      });
    }
    return { action: 'set_expanded', target: elRef, expanded: step.verb === 'expand' };
  }
  if (step.verb === 'select_text') {
    if (!elRef) {
      throw new DriverError({
        code: 'invalid_action',
        message: 'select_text requires a pinned element target.',
      });
    }
    return {
      action: 'select_text',
      target: elRef,
      text: step.value ?? '',
      ...(step.prefix !== undefined ? { prefix: step.prefix } : {}),
      ...(step.suffix !== undefined ? { suffix: step.suffix } : {}),
      mode: step.selectionMode ?? 'select',
    };
  }
  if (step.verb === 'set_frame') {
    if (!step.bounds) {
      throw new DriverError({
        code: 'invalid_action',
        message: 'set_frame requires finite bounds { x, y, width, height }.',
      });
    }
    return {
      action: 'window_op',
      operation: {
        op: 'set_frame',
        bounds: {
          x: step.bounds.x,
          y: step.bounds.y,
          width: step.bounds.width,
          height: step.bounds.height,
        },
      },
    };
  }
  if (step.verb === 'select' && elRef) {
    if (!step.value && step.nodeSecondaryActions?.includes('AXPick')) {
      return { action: 'secondary_action', target: elRef, action_name: 'AXPick' };
    }
    if (step.value !== undefined && step.value !== '') {
      if (step.nodeFlags?.includes('settable')) {
        return { action: 'set_value', target: elRef, value: step.value };
      }
      return { action: 'select_option', target: elRef, value: step.value };
    }
    if (step.nodeSecondaryActions?.includes('AXShowMenu')) {
      return { action: 'secondary_action', target: elRef, action_name: 'AXShowMenu' };
    }
  }
  return {
    action: 'click',
    target: wireActionTarget(element, step.point),
    button: step.button ?? 'left',
    click_count: step.clicks ?? 1,
    ...(step.modifiers && step.modifiers.length > 0 ? { modifiers: [...step.modifiers] } : {}),
  };
}

export function parseHelperPermissions(raw: Json): Permissions {
  const obj = asJsonObject(raw);
  const perms = asJsonObject(obj?.permissions) ?? obj;
  const mapPerm = (boolVal: Json | undefined, strVal: Json | undefined): Permissions['accessibility'] => {
    if (typeof boolVal === 'boolean') return boolVal ? 'granted' : 'missing';
    if (strVal === 'granted' || strVal === 'ok' || strVal === 'authorized') return 'granted';
    if (strVal === 'denied' || strVal === 'missing' || strVal === 'revoked') return 'missing';
    if (strVal === 'unsupported' || strVal === 'unavailable') return 'unsupported';
    return 'not-checked';
  };
  return {
    accessibility: mapPerm(perms?.accessibility_trusted, perms?.accessibility),
    screen: mapPerm(perms?.screen_recording_trusted, perms?.screenRecording ?? perms?.screen),
  };
}

type HelperDiscoveryOptions = {
  readonly homeDir?: string;
  readonly execPath?: string;
  readonly scriptPath?: string;
  readonly repoRoot?: string;
  readonly platform?: NodeJS.Platform;
  readonly envHelperPath?: string;
};

/**
 * Computes packaged and staged candidate locations for `lumen-computer` (Zero-Ambient-Binary Law:
 * never searches ambient `PATH` or requires test-only environment variables in production).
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

  const candidates: string[] = [];
  const pushUnique = (candidate: string) => {
    if (candidate && !candidates.includes(candidate)) candidates.push(candidate);
  };

  if (options.envHelperPath?.trim()) pushUnique(options.envHelperPath.trim());

  // 1. Fixed TCC-preserving runtime staging location.
  if (platform === 'darwin') {
    pushUnique(join(home, '.lumen', 'runtime-computer-use', DEFAULT_RUNTIME_HELPER_APP, 'Contents', 'MacOS', binName));
  }
  pushUnique(join(home, '.lumen', 'runtime-computer-use', binName));

  // 2. Bundled beside packaged service entrypoint (`lumen-service.mjs`) and runtime `execPath`.
  for (const dir of [scriptDir, execDir]) {
    if (!dir) continue;
    if (platform === 'darwin') {
      pushUnique(join(dir, DEFAULT_RUNTIME_HELPER_APP, 'Contents', 'MacOS', binName));
      pushUnique(join(dir, '..', 'Helpers', DEFAULT_RUNTIME_HELPER_APP, 'Contents', 'MacOS', binName));
      pushUnique(join(dir, '..', 'MacOS', DEFAULT_RUNTIME_HELPER_APP, 'Contents', 'MacOS', binName));
    }
    pushUnique(join(dir, binName));
    pushUnique(join(dir, '..', 'Helpers', binName));
  }

  // 3. Built release artifacts inside the workspace checkout (`target/release-quick` / `target/release`).
  pushUnique(join(repoRoot, 'target', 'release-quick', binName));
  pushUnique(join(repoRoot, 'target', 'release', binName));

  return candidates;
}

type LeaseOptions = {
  readonly targetApp: string;
  readonly bundleId?: string;
  readonly displayName?: string;
  readonly sessionKey: string;
  readonly conversation?: number;
  readonly runId?: string;
  readonly permissionFingerprint?: string;
  /** Asks the helper to launch the app in the background when it is closed. */
  readonly launchIfClosed?: boolean;
  /** Optional per-call RPC timeout cap (ms). */
  readonly timeoutMs?: number;
  /** Optional absolute deadline epoch (ms), enforced after session mutex acquisition. */
  readonly deadlineMs?: number;
  /** Optional expected helper PID; fails closed instead of auto-respawning if the helper exited. */
  readonly expectedPid?: number;
};

/** Synchronously resolves the first existing bundled/staged `lumen-computer` helper binary on disk. */
export function resolveInstalledHelperPathSync(options: HelperDiscoveryOptions = {}): string | undefined {
  const candidates = resolveHelperBinaryCandidates(options);
  return candidates.find((candidate) => existsSync(candidate));
}

/** Runs a program to completion (`execFile`), for launching an app. */
type Launcher = (file: string, args: readonly string[], timeoutMs?: number) => Promise<void>;

type HelperDriverOptions = {
  /** Launches a closed app when the helper cannot (macOS `open`; none elsewhere). */
  readonly launch?: Launcher;
  readonly sleep?: (ms: number) => Promise<void>;
  readonly now?: () => number;
};

const LAUNCH_WAIT_MS = 15_000;
const LAUNCH_POLL_MS = 250;
const LAUNCHABLE_BUNDLE_ID_RE = /^[A-Za-z0-9][A-Za-z0-9.-]*$/;

const isLaunchableBundleId = (id: string): boolean =>
  id.length <= 255 && id.includes('.') && LAUNCHABLE_BUNDLE_ID_RE.test(id);

const execLauncher: Launcher = (file, args, timeoutMs = LAUNCH_WAIT_MS) =>
  new Promise((resolve, reject) =>
    execFile(file, [...args], { env: childEnv(), timeout: Math.max(1, timeoutMs) }, (error) =>
      error ? reject(error) : resolve(),
    ),
  );

async function openClosedApp(
  supervisor: HelperSupervisor,
  targetApp: string,
  lease: LeaseOptions,
  meta: CallMeta | undefined,
  launch: Launcher | undefined,
  sleep: (ms: number) => Promise<void>,
  now: () => number,
): Promise<void> {
  if (supervisor.isUserStopped(meta?.runId, targetApp)) {
    throw new DriverError({
      code: 'lease_revoked',
      message: `User stopped automated control of ${targetApp}; launch refused.`,
    });
  }
  const helperPid = supervisor.pid;
  const assertHelperAlive = () => {
    if (!supervisor.running || (helperPid !== undefined && supervisor.pid !== helperPid)) {
      throw new DriverError({ message: `Helper disconnected while launching ${targetApp}.` });
    }
  };
  const deadline = now() + LAUNCH_WAIT_MS;
  const launchTimeout = () =>
    new DriverError({ message: `${targetApp} did not start within ${LAUNCH_WAIT_MS / 1_000} s` });
  const remainingMs = () => {
    const rem = deadline - now();
    if (rem <= 0) throw launchTimeout();
    return rem;
  };
  const checkRunning = async (): Promise<boolean> => {
    assertHelperAlive();
    const apps = parseHelperApps(
      await supervisor.request('apps', {}, undefined, {
        deadlineMs: deadline,
        ...(helperPid !== undefined ? { expectedPid: helperPid } : {}),
      }),
    );
    assertHelperAlive();
    if (deadline - now() <= 0) throw launchTimeout();
    return apps.some((a) => a.running && normalizeAppId(a.id) === normalizeAppId(targetApp));
  };
  // Closed: ask the helper to launch it in the background first. Never swallow structured refusals
  // (blocked_app, lease_revoked, screen_locked, permission_denied, etc.), helper crashes, or a user Stop
  // into a fallback launch; only fall back on a plain driver_error from the same live helper instance.
  let helperLease: ActiveLease | undefined;
  let keepHelperLease = false;
  try {
    try {
      helperLease = await supervisor.startLease({
        ...lease,
        launchIfClosed: true,
        deadlineMs: deadline,
        ...(helperPid !== undefined ? { expectedPid: helperPid } : {}),
      });
    } catch (err) {
      if (supervisor.isUserStopped(meta?.runId, targetApp)) throw err;
      assertHelperAlive();
      if (!(err instanceof DriverError) || (err.code !== undefined && err.code !== 'driver_error')) throw err;
    }
    if (await checkRunning()) {
      keepHelperLease = true;
      return;
    }
  } finally {
    if (helperLease && !keepHelperLease) {
      await supervisor
        .stopLease(helperLease.leaseId, {
          timeoutMs: Math.max(1, Math.min(1_000, Math.max(1, deadline - now()))),
          ...(helperPid !== undefined ? { expectedPid: helperPid } : {}),
        })
        .catch(() => undefined);
    }
  }
  assertHelperAlive();
  if (supervisor.isUserStopped(meta?.runId, targetApp)) {
    throw new DriverError({
      code: 'lease_revoked',
      message: `User stopped automated control of ${targetApp}; launch refused.`,
    });
  }
  if (!launch) throw new DriverError({ message: `${targetApp} is not running` });
  if (!isLaunchableBundleId(targetApp)) {
    throw new DriverError({
      code: 'invalid_action',
      message: `"${targetApp}" is not a valid bundle identifier for background launch`,
    });
  }
  await launch('/usr/bin/open', ['-g', '-b', targetApp], remainingMs());
  let waited = 0;
  while (!(await checkRunning())) {
    if (supervisor.isUserStopped(meta?.runId, targetApp)) {
      throw new DriverError({
        code: 'lease_revoked',
        message: `User stopped automated control of ${targetApp}; launch aborted.`,
      });
    }
    const remaining = Math.min(deadline - now(), LAUNCH_WAIT_MS - waited);
    if (remaining <= 0) throw launchTimeout();
    const step = Math.min(LAUNCH_POLL_MS, remaining);
    await sleep(step);
    waited += step;
  }
  assertHelperAlive();
  if (supervisor.isUserStopped(meta?.runId, targetApp)) {
    throw new DriverError({
      code: 'lease_revoked',
      message: `User stopped automated control of ${targetApp}; lease refused.`,
    });
  }
  await supervisor.startLease({
    ...lease,
    deadlineMs: deadline,
    ...(helperPid !== undefined ? { expectedPid: helperPid } : {}),
  });
}

function pinnedActParams(step: Step) {
  const actionPin = step.pin ?? step.toPin ?? step.snapshotPin;
  if (!actionPin) {
    throw new DriverError({
      code: 'stale_snapshot',
      message: 'Action has no pinned read snapshot; read the app before acting.',
    });
  }
  const matchesActionPin = (pin: {
    readonly leaseId: string;
    readonly snapshotId: string;
    readonly generation?: number;
  }) =>
    pin.leaseId === actionPin.leaseId &&
    pin.snapshotId === actionPin.snapshotId &&
    (pin.generation === undefined || actionPin.generation === undefined || pin.generation === actionPin.generation);

  if (step.snapshotPin && !matchesActionPin(step.snapshotPin)) {
    throw new DriverError({
      code: 'stale_snapshot',
      message: 'Action target and snapshot pins come from different reads; read the app again.',
    });
  }
  if (step.pin && !matchesActionPin(step.pin)) {
    throw new DriverError({
      code: 'stale_snapshot',
      message: 'Action element pin does not match the active snapshot; read the app again.',
    });
  }
  if (step.toPin && !matchesActionPin(step.toPin)) {
    throw new DriverError({
      code: 'stale_snapshot',
      message: 'Drag source and destination refs must come from the same read snapshot.',
    });
  }
  const primary: CachedElementRef | undefined = step.pin
    ? { elementId: step.pin.elementId, elementToken: step.pin.elementToken }
    : undefined;
  const secondary: CachedElementRef | undefined = step.toPin
    ? { elementId: step.toPin.elementId, elementToken: step.toPin.elementToken }
    : undefined;
  return {
    lease_id: actionPin.leaseId,
    snapshot_id: actionPin.snapshotId,
    ...(actionPin.generation !== undefined ? { generation: actionPin.generation } : {}),
    kind: buildActionKind(step, primary, secondary),
  };
}

/** Adapts a `HelperSupervisor` into Lumen's `Driver` Effect Layer, threading `conversationId` and `runId` cleanly. */
export function makeHelperDriver(supervisor: HelperSupervisor, options: HelperDriverOptions = {}): Layer.Layer<Driver> {
  const launch = options.launch ?? (process.platform === 'darwin' ? execLauncher : undefined);
  const sleep = options.sleep ?? ((ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms)));
  const now = options.now ?? (() => Date.now());
  const toEffect = <T>(work: () => Promise<T>): Effect.Effect<T, DriverError> =>
    Effect.tryPromise({
      try: work,
      catch: (err) =>
        err instanceof DriverError
          ? err
          : new DriverError({ message: err instanceof Error ? err.message : String(err) }),
    });

  const sessionFor = (targetApp: string, meta?: CallMeta) =>
    meta?.sessionKey ??
    (meta?.conversationId !== undefined ? `conv:${meta.conversationId}:${normalizeAppId(targetApp)}` : targetApp);

  return Layer.succeed(Driver, {
    kind: 'helper',
    permissions: () =>
      toEffect(async () => parseHelperPermissions(await supervisor.request('status', {}))).pipe(
        Effect.orElseSucceed((): Permissions => ({
          accessibility: 'not-checked',
          screen: 'not-checked',
        })),
      ),
    displays: () => toEffect(async () => parseHelperDisplays(await supervisor.request('displays', {}))),
    apps: () => toEffect(async () => parseHelperApps(await supervisor.request('apps', {}))),
    windows: (targetApp, meta) =>
      toEffect(() =>
        supervisor.windows({
          targetApp,
          sessionKey: sessionFor(targetApp, meta),
          ...(meta.conversationId !== undefined ? { conversation: meta.conversationId } : {}),
          ...(meta.runId !== undefined ? { runId: meta.runId } : {}),
          ...(meta.permissionFingerprint !== undefined ? { permissionFingerprint: meta.permissionFingerprint } : {}),
        }),
      ),
    open: (targetApp, meta) =>
      toEffect(async () => {
        const lease: LeaseOptions = {
          targetApp,
          bundleId: targetApp,
          sessionKey: sessionFor(targetApp, meta),
          ...(meta?.conversationId !== undefined ? { conversation: meta.conversationId } : {}),
          ...(meta?.runId !== undefined ? { runId: meta.runId } : {}),
          ...(meta?.permissionFingerprint !== undefined ? { permissionFingerprint: meta.permissionFingerprint } : {}),
        };
        const running = async () =>
          parseHelperApps(await supervisor.request('apps', {})).some(
            (a) => a.running && normalizeAppId(a.id) === normalizeAppId(targetApp),
          );
        if (await running()) {
          await supervisor.startLease(lease);
          return;
        }
        await openClosedApp(supervisor, targetApp, lease, meta, launch, sleep, now);
      }),
    read: (targetApp, surface: Surface, meta) =>
      toEffect(async () =>
        parseHelperTree(
          await supervisor.observe({
            targetApp,
            surface,
            ...(meta?.windowId !== undefined ? { windowId: meta.windowId } : {}),
            ...(meta?.query !== undefined ? { query: meta.query } : {}),
            sessionKey: sessionFor(targetApp, meta),
            ensureLease: true,
            ...(meta?.conversationId !== undefined ? { conversationId: meta.conversationId } : {}),
            ...(meta?.runId !== undefined ? { runId: meta.runId } : {}),
            ...(meta?.permissionFingerprint !== undefined ? { permissionFingerprint: meta.permissionFingerprint } : {}),
            ...(meta?.clearedBefore !== undefined ? { clearedBefore: meta.clearedBefore } : {}),
            ...(meta?.disableDiffing !== undefined ? { disableDiffing: meta.disableDiffing } : {}),
            ...(meta?.whole !== undefined ? { whole: meta.whole } : {}),
            ...(meta?.recordBaseline !== undefined ? { recordBaseline: meta.recordBaseline } : {}),
          }),
        ),
      ),
    act: (targetApp, step: Step, meta) =>
      toEffect(async () => {
        const sessionKey = sessionFor(targetApp, meta);
        const receipt = await supervisor.act({
          targetApp,
          sessionKey,
          ...(meta?.runId !== undefined ? { runId: meta.runId } : {}),
          ...(meta?.permissionFingerprint !== undefined ? { permissionFingerprint: meta.permissionFingerprint } : {}),
          params: { ...pinnedActParams(step), ...(meta?.actionId ? { tool_call_id: meta.actionId } : {}) },
        });
        if (receipt.effect === 'refused') {
          throw new DriverError({
            message: receipt.reason,
            ...(receipt.code !== undefined ? { code: receipt.code } : {}),
          });
        }
        return receipt;
      }),
    screenshot: (targetApp, meta) =>
      toEffect(async (): Promise<Shot> => {
        const reply = await supervisor.observe({
          targetApp,
          sessionKey: sessionFor(targetApp, meta),
          ensureLease: true,
          includeScreenshot: true,
          disableDiffing: true,
          ...(meta?.windowId !== undefined ? { windowId: meta.windowId } : {}),
          ...(meta?.conversationId !== undefined ? { conversationId: meta.conversationId } : {}),
          ...(meta?.runId !== undefined ? { runId: meta.runId } : {}),
          ...(meta?.permissionFingerprint !== undefined ? { permissionFingerprint: meta.permissionFingerprint } : {}),
        });
        const shot = parseHelperShot(asJsonObject(reply)?.screenshot);
        return { ...shot, tree: { ...parseHelperTree(reply), imageWidth: shot.width, imageHeight: shot.height } };
      }),
  });
}
