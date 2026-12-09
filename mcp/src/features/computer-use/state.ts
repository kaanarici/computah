import { realpath } from 'node:fs/promises';
import type { AppGrantView } from '../../contracts/computer-use.ts';
import { HostError } from '../../contracts/host.ts';
import type { Json } from '../../contracts/json.ts';
import type { Database, Sql } from '../../contracts/sql.ts';
import { workspaceDir, workspaceDirSync } from '../../domain/db-path.ts';
import {
  changeGrants,
  changeInstallGrants,
  grants,
  installGrants,
  readInstallScopeSync,
  readWorkspaceScopeSync,
  stateFolder,
} from '../../domain/install-state.ts';
import { matchesAppIdentifier, normalizeAppId } from './policy.ts';

// Whether computer use is on, which apps the person let a chat use, and which chats they stopped belong to this
// install (decision D2), never to the workspace database: a copied folder or a planted row cannot turn it on or grant
// an app. Turning it on starts a new epoch, and grants carry the epoch they were given in, so nothing granted before
// it was last turned off counts again.

type Setting = { readonly enabled: boolean; readonly epoch: number; readonly explicit?: boolean };

type GrantMeta = {
  readonly bundleId?: string;
  readonly displayName?: string;
  readonly scope?: string;
  readonly grantedAt?: number;
};

type Scopes = {
  enabled: Record<string, Json>;
  grants: Record<string, Json>;
  stops: Record<string, Json>;
};

// Written in this order: the switch first (its pass reads the epoch), then Stop's marker before the grants it drops,
// so no moment has the grants gone and the chat not yet stopped.
const SCOPES = {
  enabled: 'computer-use.enabled',
  stops: 'computer-use.stops',
  grants: 'computer-use.grants',
} as const;

const grantKey = (conversation: number, epoch: number, app: string) =>
  `${conversation}:${epoch}:${normalizeAppId(app)}`;

type ParsedGrant = {
  readonly allow: boolean;
  readonly targetApp?: string;
  readonly bundleId?: string;
  readonly displayName?: string;
  readonly scope?: string;
  readonly grantedAt?: number;
};

function parseGrantEntry(raw: Json | undefined): ParsedGrant | undefined {
  if (typeof raw === 'boolean') return { allow: raw };
  if (typeof raw !== 'object' || raw === null || Array.isArray(raw)) return undefined;
  if (typeof raw.allow !== 'boolean') return undefined;
  return {
    allow: raw.allow,
    ...(typeof raw.targetApp === 'string' ? { targetApp: raw.targetApp } : {}),
    ...(typeof raw.bundleId === 'string' ? { bundleId: raw.bundleId } : {}),
    ...(typeof raw.displayName === 'string' ? { displayName: raw.displayName } : {}),
    ...(typeof raw.scope === 'string' ? { scope: raw.scope } : {}),
    ...(typeof raw.grantedAt === 'number' ? { grantedAt: raw.grantedAt } : {}),
  };
}

function parseGrantKey(
  key: string,
): { readonly conversation: number; readonly epoch: number; readonly app: string } | undefined {
  const first = key.indexOf(':');
  if (first <= 0) return undefined;
  const second = key.indexOf(':', first + 1);
  if (second <= first + 1) return undefined;
  const conversation = Number(key.slice(0, first));
  const epoch = Number(key.slice(first + 1, second));
  const app = key.slice(second + 1);
  if (!Number.isInteger(conversation) || !Number.isInteger(epoch) || !app) return undefined;
  return { conversation, epoch, app };
}

function formatGrantRecord(allow: boolean, app: string, meta?: GrantMeta): Json {
  return {
    allow,
    targetApp: meta?.bundleId ?? app,
    ...(meta?.bundleId !== undefined ? { bundleId: meta.bundleId } : { bundleId: app }),
    ...(meta?.displayName !== undefined ? { displayName: meta.displayName } : {}),
    ...(meta?.scope !== undefined ? { scope: meta.scope } : {}),
    ...(meta?.grantedAt !== undefined ? { grantedAt: meta.grantedAt } : {}),
  };
}

// A chat's Stop record: how many times it was stopped since the switch was turned on (its generation, which every card
// key carries, so a card asked before a Stop never counts after it) and whether it is stopped now.
type Stop = { n: number; on: boolean };
const stopOf = (v: Json | undefined): Stop =>
  typeof v === 'number'
    ? { n: 1, on: true }
    : v && typeof v === 'object' && !Array.isArray(v)
      ? { n: Number(v.n) || 0, on: v.on === true }
      : { n: 0, on: false };

function parseSwitch(enabledScope: Readonly<Record<string, Json>>): Setting {
  const raw = enabledScope.switch;
  if (typeof raw !== 'object' || raw === null || Array.isArray(raw)) {
    return { enabled: false, epoch: 0, explicit: false };
  }
  const on = raw.on === true;
  const explicit = typeof raw.on === 'boolean';
  const epoch = typeof raw.epoch === 'number' ? raw.epoch : 0;
  return { enabled: on, epoch, explicit };
}

function collectGrants(entries: Readonly<Record<string, Json>>, epoch: number, conversation?: number): AppGrantView[] {
  const byApp = new Map<string, AppGrantView>();
  for (const [key, raw] of Object.entries(entries)) {
    const parsedKey = parseGrantKey(key);
    if (!parsedKey || parsedKey.epoch !== epoch) continue;
    if (conversation !== undefined && parsedKey.conversation !== conversation) continue;
    const entry = parseGrantEntry(raw);
    if (!entry || !entry.allow) continue;
    const bundleId = entry.bundleId ?? entry.targetApp ?? parsedKey.app;
    const targetApp = entry.targetApp ?? bundleId;
    byApp.set(normalizeAppId(bundleId), {
      targetApp,
      bundleId,
      ...(entry.displayName !== undefined ? { displayName: entry.displayName } : {}),
      ...(entry.scope !== undefined ? { scope: entry.scope } : { scope: `chat:${parsedKey.conversation}` }),
      ...(entry.grantedAt !== undefined ? { grantedAt: entry.grantedAt } : {}),
    });
  }
  return [...byApp.values()].sort((a, b) => a.targetApp.localeCompare(b.targetApp));
}

function matchesGrantRecord(
  parsedKey: { readonly app: string },
  entry: ParsedGrant | undefined,
  query: string,
): boolean {
  return matchesAppIdentifier(
    {
      targetApp: entry?.targetApp ?? parsedKey.app,
      bundleId: entry?.bundleId ?? parsedKey.app,
      displayName: entry?.displayName,
    },
    query,
  );
}

function grantIn(entries: Readonly<Record<string, Json>>, conversation: number, epoch: number, app: string) {
  const direct = parseGrantEntry(entries[grantKey(conversation, epoch, app)]);
  if (direct !== undefined) return direct.allow;
  for (const [key, raw] of Object.entries(entries)) {
    const parsed = parseGrantKey(key);
    if (!parsed || parsed.conversation !== conversation || parsed.epoch !== epoch) continue;
    const entry = parseGrantEntry(raw);
    if (entry && matchesGrantRecord(parsed, entry, app)) return entry.allow;
  }
  return undefined;
}

/**
 * Folds answers across the whole delegation lineage (`chain`: the chat, its parent, up to the root): an explicit
 * decline (`false`) ANYWHERE in the lineage always wins over an allow (`true`).
 */
function lineageGrantIn(entries: Readonly<Record<string, Json>>, chain: readonly number[], epoch: number, app: string) {
  const answers = chain.map((c) => grantIn(entries, c, epoch, app));
  return answers.includes(false) ? false : answers.includes(true) ? true : undefined;
}

const over = (
  read: () => Promise<Scopes>,
  write: (change: (s: Scopes) => void) => Promise<void>,
  readSync?: () => Setting,
  fallbackSetting?: () => Promise<Setting>,
  emergencyGeneration: () => Promise<number> = async () => 0,
) => {
  const settingOf = async (s: Scopes): Promise<Setting> => {
    const own = parseSwitch(s.enabled);
    if (own.explicit || !fallbackSetting) return own;
    const inherited = await fallbackSetting();
    return inherited.explicit ? inherited : own;
  };
  return {
    settingSync: (): Setting => (readSync ? readSync() : { enabled: false, epoch: 0, explicit: false }),
    setting: async (): Promise<Setting> => {
      const setting = await settingOf(await read());
      return { ...setting, epoch: setting.epoch + (await emergencyGeneration()) };
    },
    /** On starts a new epoch; off drops every grant and stop, since none can count again. */
    setEnabled: async (on: boolean): Promise<Setting> => {
      let out: Setting | undefined;
      const inherited = await fallbackSetting?.();
      await write((s) => {
        const own = parseSwitch(s.enabled);
        const now = !own.explicit && inherited?.explicit ? inherited : own;
        out ??= { enabled: on, epoch: now.epoch + (on && !own.enabled ? 1 : 0), explicit: true };
        s.enabled.switch = { on, epoch: out.epoch };
        if (!on) {
          for (const scope of [s.grants, s.stops]) {
            for (const k of Object.keys(scope)) delete scope[k];
          }
        }
      });
      return { ...out!, epoch: out!.epoch + (await emergencyGeneration()) };
    },
    stopAll: async () => {
      const inherited = await fallbackSetting?.();
      await write((s) => {
        const own = parseSwitch(s.enabled);
        const now = !own.explicit && inherited?.explicit ? inherited : own;
        s.enabled.switch = { on: now.enabled, epoch: now.epoch + 1 };
        for (const k of Object.keys(s.grants)) delete s.grants[k];
      });
    },
    /**
     * A chat's standing with the chats it was delegated from (`chain`: the chat, its parent, up to the root): their
     * Stops add up, so a Stop anywhere above moves every card key below, and a grant is inherited (lineageGrantIn).
     */
    standing: async (chain: readonly number[], epoch: number, app?: string) => {
      const s = await read();
      const stops = chain.map((conversation) => stopOf(s.stops[String(conversation)]));
      return {
        generation: stops.reduce((n, stop) => n + stop.n, 0),
        ancestorStopped: stops.slice(1).some((stop) => stop.on),
        grant: app === undefined ? undefined : lineageGrantIn(s.grants, chain, epoch, app),
        grantSet:
          app === undefined
            ? []
            : Object.keys(s.grants)
                .filter((key) => {
                  const parsed = parseGrantKey(key);
                  return (
                    parsed?.epoch === epoch &&
                    chain.includes(parsed.conversation) &&
                    matchesGrantRecord(parsed, parseGrantEntry(s.grants[key]), app)
                  );
                })
                .sort()
                .map((key) => [key, parseGrantEntry(s.grants[key])?.allow]),
      };
    },
    granted: async (conversation: number, epoch: number): Promise<string[]> =>
      collectGrants((await read()).grants, epoch, conversation).map((g) => g.bundleId ?? g.targetApp),
    listGrants: async (epoch: number, conversation?: number): Promise<AppGrantView[]> =>
      collectGrants((await read()).grants, epoch, conversation),
    revokeGrant: async (
      targetApp: string,
      epoch: number,
      conversation?: number,
    ): Promise<{ readonly revoked: boolean; readonly grants: readonly AppGrantView[] }> => {
      let revoked = false;
      await write((s) => {
        for (const key of Object.keys(s.grants)) {
          const parsed = parseGrantKey(key);
          if (!parsed || parsed.epoch !== epoch) continue;
          if (conversation !== undefined && parsed.conversation !== conversation) continue;
          const entry = parseGrantEntry(s.grants[key]);
          if (matchesGrantRecord(parsed, entry, targetApp)) {
            delete s.grants[key];
            revoked = true;
          }
        }
      });
      return { revoked, grants: collectGrants((await read()).grants, epoch, conversation) };
    },
    /** The person's answer for one app in one chat; an allow also lifts a Stop on that chat. */
    setGrant: (conversation: number, epoch: number, app: string, allow: boolean, meta?: GrantMeta) =>
      write((s) => {
        s.grants[grantKey(conversation, epoch, app)] = formatGrantRecord(allow, app, meta);
        const stop = stopOf(s.stops[String(conversation)]);
        if (allow && stop.on) s.stops[String(conversation)] = { n: stop.n, on: false };
      }),
    stopped: async (conversation: number) => stopOf((await read()).stops[String(conversation)]).on,
    generation: async (conversation: number) => stopOf((await read()).stops[String(conversation)]).n,
    /** Stop: the chat loses every app it was given, and nothing runs for it until the person allows an app again. */
    stop: (conversation: number) =>
      write((s) => {
        for (const k of Object.keys(s.grants)) {
          if (k.startsWith(`${conversation}:`)) delete s.grants[k];
        }
        s.stops[String(conversation)] = {
          n: stopOf(s.stops[String(conversation)]).n + 1,
          on: true,
        };
      }),
  };
};

export type State = ReturnType<typeof over>;

const MAX_LINEAGE = 16;

/**
 * The chat a delegated helper chat was started from, read from `lm_chat_helpers` and cross-checked against
 * Pi's `pi_conversations.owner_conversation_id`. Returns `undefined` for a root chat (including Pi's `0`
 * missing-owner sentinel) and `null` when both tables name conflicting parents (so callers fail closed).
 */
async function delegatedFrom(db: Sql, child: number): Promise<number | undefined | null> {
  const helper = await db
    .get<{ parent: number }>('SELECT parent FROM lm_chat_helpers WHERE child = ?', child)
    .catch(() => undefined);
  const ownerRow = await db
    .get<{ owner: number | null }>('SELECT owner_conversation_id AS owner FROM pi_conversations WHERE id = ?', child)
    .catch(() => undefined);
  const fromHelpers = typeof helper?.parent === 'number' && helper.parent > 0 ? helper.parent : undefined;
  const owner = typeof ownerRow?.owner === 'number' && ownerRow.owner > 0 ? ownerRow.owner : undefined;
  if (fromHelpers !== undefined && owner !== undefined && fromHelpers !== owner) return null;
  return fromHelpers ?? owner;
}

/**
 * The chats `conversation` was delegated from, nearest first, at most 16 and never one twice.
 * Returns `null` if any step detects conflicting parent records across `lm_chat_helpers` and `pi_conversations`.
 */
export async function resolveConversationAncestors(db: Sql, conversation: number): Promise<number[] | null> {
  const up: number[] = [];
  for (let at = conversation; up.length < MAX_LINEAGE;) {
    const parent = await delegatedFrom(db, at);
    if (parent === null) return null;
    if (parent === undefined || parent === conversation || up.includes(parent)) break;
    up.push((at = parent));
  }
  return up;
}

const empty = (): Scopes => ({ enabled: {}, grants: {}, stops: {} });

export const memoryState = (): State => {
  let data = empty();
  return over(
    async () => structuredClone(data),
    async (change) => {
      const next = structuredClone(data);
      change(next);
      data = next;
    },
    () => parseSwitch(data.enabled),
  );
};

const none: State = over(
  async () => empty(),
  async () => {
    throw new HostError('refused', 'Lumen cannot keep computer use settings for this workspace.');
  },
  () => ({ enabled: false, epoch: 0, explicit: false }),
);

function readInstallSettingSync(): Setting {
  return parseSwitch(readInstallScopeSync(SCOPES.enabled));
}

function readWorkspaceSettingSync(folder: string): Setting {
  return parseSwitch(readWorkspaceScopeSync(folder, SCOPES.enabled));
}

const emergencyEpoch = (scope: Readonly<Record<string, Json>>) =>
  typeof scope.emergency === 'number' ? scope.emergency : 0;

const installEmergencyEpoch = async () => emergencyEpoch(await installGrants(SCOPES.enabled));

/** A durable install-wide fence, including workspaces with their own enabled switch. */
export async function stopAllComputerUse(): Promise<void> {
  await changeInstallGrants(SCOPES.enabled, (scope) => {
    scope.emergency = emergencyEpoch(scope) + 1;
  });
}

export function installWideState(): State {
  return over(
    async () => ({
      enabled: await installGrants(SCOPES.enabled),
      grants: await installGrants(SCOPES.grants),
      stops: await installGrants(SCOPES.stops),
    }),
    async (change) => {
      // SAFETY: `Object.entries(SCOPES)` yields exact `[keyof Scopes, string]` pairs.
      for (const [name, scope] of Object.entries(SCOPES) as [keyof Scopes, string][]) {
        await changeInstallGrants(scope, (entries) => {
          const data = { ...empty(), [name]: { ...entries } };
          change(data);
          for (const key of Object.keys(entries)) delete entries[key];
          Object.assign(entries, data[name]);
        });
      }
    },
    readInstallSettingSync,
    undefined,
    installEmergencyEpoch,
  );
}

const workspaceInstallState = (folder: string): State => {
  return over(
    async () => ({
      enabled: await grants(folder, SCOPES.enabled),
      grants: await grants(folder, SCOPES.grants),
      stops: await grants(folder, SCOPES.stops),
    }),
    async (change) => {
      // SAFETY: `Object.entries(SCOPES)` yields exact `[keyof Scopes, string]` pairs.
      for (const [name, scope] of Object.entries(SCOPES) as [keyof Scopes, string][]) {
        await changeGrants(folder, scope, (entries) => {
          const data = { ...empty(), [name]: { ...entries } };
          change(data);
          for (const key of Object.keys(entries)) delete entries[key];
          Object.assign(entries, data[name]);
        });
      }
    },
    () => {
      const own = readWorkspaceSettingSync(folder);
      return own.explicit ? own : readInstallSettingSync();
    },
    async () => parseSwitch(await installGrants(SCOPES.enabled)),
    installEmergencyEpoch,
  );
};

export async function stateForFolder(folder: string): Promise<State> {
  const real = await realpath(folder);
  const ok = await stateFolder(real).then(
    () => true,
    () => false,
  );
  return ok ? workspaceInstallState(real) : none;
}

const memory = new WeakMap<Database, State>();

export const stateFor = async (db: Database): Promise<State> => {
  const folder = await workspaceDir(db);
  // A database with no file is a test's or a scratch run's: nothing can copy it, so its state lives in memory with it.
  if (!folder) {
    let st = memory.get(db);
    if (!st) {
      st = memoryState();
      memory.set(db, st);
    }
    return st;
  }
  return stateForFolder(folder);
};

/**
 * Synchronous, strictly per-workspace availability check for the `computer` tool (zero process-wide boolean!).
 * - In-memory DB: reads its own `WeakMap<Database, State>` entry (never leaks across DBs).
 * - File-backed workspace DB: reads persisted install-state directly from disk on startup/open without needing an op.
 * - Undefined DB (default catalog probes): reads install-wide persisted switch (false by default).
 */
export function isComputerUseEnabledSync(db?: Database): boolean {
  if (db) {
    const inMem = memory.get(db);
    if (inMem) return inMem.settingSync().enabled;
    const folder = workspaceDirSync(db);
    if (!folder) return false;
    const own = readWorkspaceSettingSync(folder);
    if (own.explicit) return own.enabled;
    return readInstallSettingSync().enabled;
  }
  return readInstallSettingSync().enabled;
}
