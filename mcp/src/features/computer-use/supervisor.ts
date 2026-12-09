import { type ChildProcessWithoutNullStreams, spawn } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import type { Json } from '../../contracts/json.ts';
import { log } from '../../domain/log.ts';
import { type AppWindow, DriverError, type Surface } from './driver.ts';
import {
  helperEnv,
  resolveHelperBinaryCandidates,
  resolveInstalledHelperPathSync,
  shouldDisclaimHelper,
  stageHelperBundle,
} from './helper-bundle.ts';
import {
  buildActionKind,
  makeHelperDriver,
  parseHelperPermissions,
  parseHelperWindows,
  snapshotWindowCenter,
} from './helper-driver.ts';
import { matchesAppIdentifier, normalizeAppId } from './policy.ts';
import {
  type ActionReceipt,
  type ForegroundState as HelperForegroundState,
  type HelperMethod,
  type HelperPushEvent,
  type HelperRequest,
  parseHelperPushEvent,
  readWindowId,
  type WindowId,
  type PlaceKind,
  validateActionReceipt,
} from './protocol.ts';

export {
  buildActionKind,
  helperEnv,
  makeHelperDriver,
  parseHelperPermissions,
  resolveHelperBinaryCandidates,
  resolveInstalledHelperPathSync,
  shouldDisclaimHelper,
  snapshotWindowCenter,
  stageHelperBundle,
};

type ForegroundState = HelperForegroundState & { readonly workspace?: string };

export const HEARTBEAT_CHECK_MS = 10_000;
export const HEARTBEAT_KILL_MS = 35_000;
export const IDLE_BEFORE_USE_MS = 5 * 60_000;
export const IDLE_AFTER_USE_MS = 30 * 60_000;
export const LEASE_KEEPALIVE_MS = 240_000;

const MAX_LINE_BYTES = 16 * 1024 * 1024;
export const MAX_STDERR_BYTES = 4096;
const REQUEST_TIMEOUT_MS = 15_000;

export type LeaseOptions = {
  readonly targetApp: string;
  readonly bundleId?: string;
  readonly displayName?: string;
  readonly sessionKey: string;
  readonly conversation?: number;
  readonly runId?: string;
  readonly permissionFingerprint?: string;
  readonly launchIfClosed?: boolean;
  readonly timeoutMs?: number;
  readonly deadlineMs?: number;
  readonly expectedPid?: number;
};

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

export type CachedElementRef = {
  readonly elementId: number;
  readonly elementToken: string;
};

export type ActiveLease = {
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
 * Supervises one `computah` NDJSON stdio child process:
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
      const spawnArgs = shouldDisclaimHelper(this.#command) && !this.#args.includes('--disclaim') ? ['--disclaim', ...this.#args] : [...this.#args];
      const child = spawn(this.#command, spawnArgs, {
        env: helperEnv(),
        stdio: ['pipe', 'pipe', 'pipe'],
        windowsHide: true,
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
      if (pending.method === 'status' || pending.method === 'health') {
        const resObj = asJsonObject(obj.result);
        const pv = resObj?.protocol_version;
        if (typeof pv === 'number' && pv !== 1) {
          pending.reject(
            new DriverError({
              message: `Helper protocol version ${pv} is incompatible with this SDK (expected 1); rebuild or update computah.`,
            }),
          );
          return;
        }
      }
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

  /** Captures a lightweight preview frame for `targetApp` with optional frame-hash dedup. */
  async previewFrame(
    sessionKey: string,
    targetApp: string,
    opts?: { readonly windowId?: WindowId; readonly maxSide?: number; readonly ifChangedHash?: string },
  ): Promise<{ readonly dataUrl?: string; readonly frameHash?: string; readonly unchanged?: boolean }> {
    return this.#sessionMutex(sessionKey).run(async () => {
      const lease =
        this.#findLease(sessionKey) ??
        (await this.#startLeaseLocked({
          sessionKey,
          targetApp,
          ...(opts?.windowId !== undefined ? { windowId: opts.windowId } : {}),
        }));
      const reply = await this.#sendRaw('preview', {
        lease_id: lease.leaseId,
        ...(opts?.windowId !== undefined ? { window_id: opts.windowId } : {}),
        ...(opts?.maxSide !== undefined ? { max_side: opts.maxSide } : {}),
        ...(opts?.ifChangedHash !== undefined ? { if_changed_hash: opts.ifChangedHash } : {}),
      });
      const obj = asJsonObject(reply);
      const dataUrl = typeof obj?.data_url === 'string' && obj.data_url.length > 0 ? obj.data_url : undefined;
      const frameHash = typeof obj?.frame_hash === 'string' ? obj.frame_hash : undefined;
      const unchanged = obj?.unchanged === true;
      return {
        ...(dataUrl !== undefined ? { dataUrl } : {}),
        ...(frameHash !== undefined ? { frameHash } : {}),
        ...(unchanged ? { unchanged: true } : {}),
      };
    });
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

  async #invalidateStaleLeaseLocked(lease: ActiveLease, sessionKey: string, targetApp: string): Promise<void> {
    if (this.#leases.get(lease.leaseId) === lease) {
      this.#leases.delete(lease.leaseId);
    }
    if (this.#foregroundLeaseId === lease.leaseId) {
      this.#setForeground(null);
    }
    const prefix = `${sessionKey}\u0000${normalizeAppId(targetApp)}\u0000`;
    for (const key of this.#lastFullObserveAt.keys()) {
      if (key.startsWith(prefix)) this.#lastFullObserveAt.delete(key);
    }
    if (this.running) {
      await this.#sendRaw('stop', { lease_id: lease.leaseId }).catch(() => undefined);
    }
  }

  async windows(options: LeaseOptions): Promise<readonly AppWindow[]> {
    return this.#sessionMutex(options.sessionKey).run(async () => {
      this.#assertNotUserStopped(options.runId, options.targetApp);
      let lease = (await this.#authorizedLeaseLocked(options, true))!;
      try {
        return parseHelperWindows(await this.#sendRaw('windows', { lease_id: lease.leaseId }));
      } catch (error) {
        if (!(error instanceof DriverError) || error.code !== 'app_identity_changed') throw error;
        await this.#invalidateStaleLeaseLocked(lease, options.sessionKey, options.targetApp);
        lease = await this.#startLeaseLocked(options);
        return parseHelperWindows(await this.#sendRaw('windows', { lease_id: lease.leaseId }));
      }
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
      const leaseOpts: LeaseOptions = {
        ...options,
        ...(options.conversationId !== undefined ? { conversation: options.conversationId } : {}),
      };
      let lease = await this.#authorizedLeaseLocked(leaseOpts, options.ensureLease === true);
      this.#usedAppSession = true;
      const surface = options.surface ?? 'window';
      const obsKey = observeBaselineKey(options.sessionKey, options.targetApp, surface, options.windowId);
      const lastFull = this.#lastFullObserveAt.get(obsKey);
      const evictedByCompaction = options.clearedBefore !== undefined && (lastFull ?? 0) < options.clearedBefore;
      let disableDiffing = options.disableDiffing === true || evictedByCompaction;
      // The helper answers a full tree when diffing is off or it has no baseline yet; a query answers a projection.
      let full = options.query === undefined && (disableDiffing || lastFull === undefined);
      const sendObserve = (active: ActiveLease | undefined, forceFull: boolean) =>
        this.#sendRaw('observe', {
          ...(active ? { lease_id: active.leaseId, permission_fingerprint: active.permissionFingerprint } : {}),
          ...(active?.generation !== undefined ? { generation: active.generation } : {}),
          target_app: options.targetApp,
          surface,
          ...(options.windowId !== undefined ? { window_id: options.windowId } : {}),
          ...(options.query !== undefined ? { query: options.query } : {}),
          ...(options.recordBaseline === false ? { skip_diff_baseline: true } : {}),
          ...(forceFull ? { disable_diffing: true } : {}),
          ...(options.whole ? { whole: true } : {}),
          ...(options.includeScreenshot ? { include_screenshot: true } : {}),
        });
      let reply: Json;
      try {
        reply = await sendObserve(lease, disableDiffing);
      } catch (error) {
        if (!(error instanceof DriverError) || error.code !== 'app_identity_changed' || !lease) throw error;
        await this.#invalidateStaleLeaseLocked(lease, options.sessionKey, options.targetApp);
        if (options.ensureLease !== true) throw error;
        lease = await this.#startLeaseLocked(leaseOpts);
        disableDiffing = true;
        full = options.query === undefined;
        reply = await sendObserve(lease, true);
      }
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
        if (error instanceof DriverError && error.code === 'app_identity_changed' && lease) {
          await this.#invalidateStaleLeaseLocked(lease, options.sessionKey, options.targetApp);
          throw error;
        }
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
      if (validated.receipt.effect === 'refused' && validated.receipt.code === 'app_identity_changed' && lease) {
        await this.#invalidateStaleLeaseLocked(lease, options.sessionKey, options.targetApp);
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
      let lease = (await this.#authorizedLeaseLocked(options, true))!;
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
      const sendForeground = (active: ActiveLease) =>
        this.#sendRaw('foreground', {
          lease_id: active.leaseId,
          reason: options.action ?? 'foreground action',
          target_app: appId,
          ...(options.bundleId !== undefined ? { bundle_id: options.bundleId } : {}),
          ...(options.conversation !== undefined ? { conversation: options.conversation } : {}),
          ...(options.action !== undefined ? { action: options.action } : {}),
        });
      let reply: Json;
      try {
        reply = await sendForeground(lease);
      } catch (error) {
        if (!(error instanceof DriverError) || error.code !== 'app_identity_changed') throw error;
        await this.#invalidateStaleLeaseLocked(lease, options.sessionKey, options.targetApp);
        lease = await this.#startLeaseLocked(options);
        reply = await sendForeground(lease);
      }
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
