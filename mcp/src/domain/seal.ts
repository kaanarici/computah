import { createHmac, randomBytes, timingSafeEqual } from 'node:crypto';
import { constants } from 'node:fs';
import { lstat, open, realpath, stat } from 'node:fs/promises';
import { join } from 'node:path';
import type { Json } from '../contracts/json.ts';
import {
  changeGrants,
  changeInstallGrants,
  grant,
  installGrants,
  stateFolder,
  workspaceFolder,
  workspaceIdOf,
} from './install-state.ts';

// A card's answer is authority (D2): one stored in a workspace counts only when this install wrote it. Each answer
// carries an HMAC under a key kept in install state keyed by the workspace's portable workspaceId (with fallback to
// legacy `who.key`), so answers survive folder moves and Local <-> Cloud handoffs while an imported, edited, or
// duplicate copied database never verifies.
const SCOPE = 'answers';
const WORKSPACE_SCOPE = 'answers.workspaces';

type WorkspaceSealEntry = {
  readonly key: string;
  readonly folder: string;
  readonly dev?: string;
  readonly ino?: string;
};

const isEntry = (v: Json | undefined): v is WorkspaceSealEntry =>
  typeof v === 'object' &&
  v !== null &&
  !Array.isArray(v) &&
  typeof v.key === 'string' &&
  v.key.length > 0 &&
  typeof v.folder === 'string' &&
  v.folder.length > 0 &&
  (v.dev === undefined || typeof v.dev === 'string') &&
  (v.ino === undefined || typeof v.ino === 'string');

const statIdentity = async (realFolder: string): Promise<{ readonly dev: string; readonly ino: string }> => {
  const s = await stat(realFolder, { bigint: true });
  return { dev: s.dev.toString(), ino: s.ino.toString() };
};

// Fallback for pre-upgrade entries that did not yet record (dev, ino).
const isDuplicateCopyLegacy = async (
  recordedFolder: string,
  wsId: string,
  currentRealFolder: string,
): Promise<boolean> => {
  if (recordedFolder === currentRealFolder) return false;
  const recordedReal = await realpath(recordedFolder).catch(() => undefined);
  if (!recordedReal || recordedReal === currentRealFolder) return false;
  const stillId = await workspaceIdOf(recordedReal, false).catch(() => undefined);
  return stillId === wsId;
};

// Same-filesystem `mv` preserves `(dev, ino)` while `cp -r` allocates a fresh inode even if the original is later moved away.
const matchesRecordedEntry = async (
  entry: WorkspaceSealEntry,
  wsId: string,
  currentRealFolder: string,
  currentStat: { readonly dev: string; readonly ino: string },
): Promise<boolean> => {
  if (typeof entry.dev === 'string' && entry.dev.length > 0 && typeof entry.ino === 'string' && entry.ino.length > 0) {
    return entry.dev === currentStat.dev && entry.ino === currentStat.ino;
  }
  return !(await isDuplicateCopyLegacy(entry.folder, wsId, currentRealFolder));
};

const key = async (folder: string) => {
  const real = await realpath(folder);
  await stateFolder(real);
  const wsId = await workspaceIdOf(real, true);
  const cur = await statIdentity(real);
  const legacy = await grant<string>(real, SCOPE, 'key');
  const existingMap = await installGrants<WorkspaceSealEntry>(WORKSPACE_SCOPE);
  const existing = Object.hasOwn(existingMap, wsId) ? existingMap[wsId] : undefined;

  if (isEntry(existing)) {
    if (!(await matchesRecordedEntry(existing, wsId, real, cur))) {
      let copyKey = legacy ?? '';
      if (!copyKey) {
        await changeGrants(real, SCOPE, (entries) => {
          const next = typeof entries.key === 'string' && entries.key ? entries.key : randomBytes(32).toString('hex');
          entries.key = next;
          copyKey = next;
        });
      }
      return copyKey;
    }
    if (existing.folder !== real || existing.dev !== cur.dev || existing.ino !== cur.ino) {
      await changeInstallGrants(WORKSPACE_SCOPE, (entries) => {
        const rec = entries[wsId];
        if (isEntry(rec)) entries[wsId] = { key: rec.key, folder: real, dev: cur.dev, ino: cur.ino };
      });
    }
    if (legacy !== existing.key) {
      await changeGrants(real, SCOPE, (entries) => void (entries.key = existing.key));
    }
    return existing.key;
  }

  let made = '';
  await changeInstallGrants(WORKSPACE_SCOPE, (entries) => {
    const rec = entries[wsId];
    if (isEntry(rec)) {
      made = rec.key;
    } else {
      made = legacy || randomBytes(32).toString('hex');
      entries[wsId] = { key: made, folder: real, dev: cur.dev, ino: cur.ino };
    }
  });
  if (legacy !== made) {
    await changeGrants(real, SCOPE, (entries) => void (entries.key = made));
  }
  return made;
};

const verifyKeys = async (folder: string | undefined): Promise<readonly string[]> => {
  if (folder === undefined) return [];
  const real = await realpath(folder).catch(() => undefined);
  if (!real) return [];
  if (!(await stateFolder(real).catch(() => undefined))) return [];
  const cur = await statIdentity(real).catch(() => undefined);
  const keys = new Set<string>();
  const wsId = await workspaceIdOf(real, false).catch(() => undefined);
  if (wsId && cur) {
    const map = await installGrants<WorkspaceSealEntry>(WORKSPACE_SCOPE).catch(
      (): Record<string, WorkspaceSealEntry> => ({}),
    );
    const entry = Object.hasOwn(map, wsId) ? map[wsId] : undefined;
    if (isEntry(entry) && (await matchesRecordedEntry(entry, wsId, real, cur))) {
      keys.add(entry.key);
    }
  }
  const legacy = await grant<string>(real, SCOPE, 'key').catch(() => undefined);
  if (typeof legacy === 'string' && legacy) keys.add(legacy);
  return [...keys];
};

const mac = (k: string, parts: readonly Json[]) =>
  createHmac('sha256', Buffer.from(k, 'hex')).update(JSON.stringify(parts)).digest('hex');

const matchesAny = (keys: readonly string[], parts: readonly Json[], given: Json | undefined): boolean => {
  if (!keys.length || typeof given !== 'string') return false;
  const got = Buffer.from(given);
  return keys.some((k) => {
    const want = Buffer.from(mac(k, parts));
    return got.length === want.length && timingSafeEqual(got, want);
  });
};

/** The seal for `parts` in this folder; fails when install state cannot be written (nothing is answered then). */
export const seal = async (folder: string, parts: readonly Json[]) => mac(await key(folder), parts);

/** A check of seals in this folder: whether `given` is this install's seal for `parts`, false on any doubt. */
export const verifier = async (folder: string | undefined) => {
  const keys = await verifyKeys(folder);
  return (parts: readonly Json[], given: Json | undefined) => matchesAny(keys, parts, given);
};

/** What an answer to a stored card is sealed over: the card as asked, and the answer's stored text. */
export const cardParts = (
  asked: { card: string; kind: string; conversation: number; task: number | null; body: string },
  answer: string,
): Json[] => [asked.card, asked.kind, asked.conversation, asked.task, asked.body, answer];

// An approval answer delivered to a parked call is stored in the workspace database too. It is sealed under the
// workspace's install key, or, where there is none (no workspace folder or no state folder), under a key this process
// made, which nothing stored can carry.
const PROCESS_KEY = randomBytes(32).toString('hex');
const signalKey = (db: { all<T extends object>(sql: string): Promise<T[]> }) =>
  workspaceFolder(db)
    .then(key)
    .catch(() => PROCESS_KEY);
const signalParts = (card: string, allow: boolean, task: number): Json[] => ['approval-signal', task, card, allow];

/** This install's seal on the answer `allow` to card `card` for the parked call `task`, in the workspace `db` belongs to. */
export const sealAnswer = async (
  db: { all<T extends object>(sql: string): Promise<T[]> },
  card: string,
  allow: boolean,
  task: number,
) => mac(await signalKey(db), signalParts(card, allow, task));

type MovedOrigin = {
  readonly epoch: number;
  readonly movedFrom?: string;
};

async function readMovedOrigin(folder: string): Promise<MovedOrigin | undefined> {
  const dotLumen = join(folder, '.lumen');
  const dotStat = await lstat(dotLumen).catch(() => undefined);
  if (!dotStat || dotStat.isSymbolicLink() || !dotStat.isDirectory()) return undefined;
  let handle;
  try {
    handle = await open(
      join(dotLumen, 'owner.json'),
      constants.O_RDONLY | (constants.O_NOFOLLOW ?? 0) | (constants.O_NONBLOCK ?? 0),
    );
  } catch {
    return undefined;
  }
  try {
    const info = await handle.stat();
    if (!info.isFile()) return undefined;
    // SAFETY: JSON.parse returns arbitrary JSON; plain object and field types are validated immediately below.
    const parsed = JSON.parse(await handle.readFile('utf8')) as Json;
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) return undefined;
    const epoch =
      typeof parsed.epoch === 'number' && Number.isSafeInteger(parsed.epoch) && parsed.epoch > 0 ? parsed.epoch : 0;
    const explicitOrigin =
      typeof parsed.movedFrom === 'string' && parsed.movedFrom.length > 0 ? parsed.movedFrom : undefined;
    const peerOrigin = typeof parsed.peer === 'string' && parsed.peer.length > 0 ? parsed.peer : undefined;
    if (epoch <= 0 && !explicitOrigin) return undefined;
    const movedFrom = explicitOrigin ?? peerOrigin;
    return { epoch, ...(movedFrom ? { movedFrom } : {}) };
  } catch {
    return undefined;
  } finally {
    await handle.close();
  }
}

type AnswerSealCheck =
  | { readonly ok: true }
  | {
      readonly ok: false;
      readonly allow: false;
      readonly unconfirmed: true;
      readonly reason: 'moved' | 'unconfirmed';
      readonly reconfirm: boolean;
      readonly movedFrom?: string;
      readonly epoch?: number;
    };

type NotAllowedValue = {
  readonly ok?: boolean;
  readonly allow?: boolean;
  readonly seal?: string;
  readonly unconfirmed?: boolean;
  readonly reason?: string;
  readonly reconfirm?: boolean;
  readonly moved?: boolean;
  readonly movedFrom?: string;
  readonly epoch?: number;
};

/**
 * Checks whether a stored answer to `card`, read by parked call `task`, carries this install's seal for that call.
 * Keeps D2 strict (never trusts an unsealed or foreign-install answer), and surfaces a `moved` / `reconfirm` diagnostic
 * when `.lumen/owner.json` records a cross-host move (`epoch > 0` or `movedFrom`).
 */
export const verifyAnswerSeal = async (
  db: { all<T extends object>(sql: string): Promise<T[]> },
  card: string,
  task: number,
  value: { allow: boolean; seal?: string },
): Promise<AnswerSealCheck> => {
  const folder = await workspaceFolder(db).catch(() => undefined);
  if (typeof value.seal === 'string') {
    const keys = folder ? await verifyKeys(folder) : [];
    const candidates = keys.length ? keys : [PROCESS_KEY];
    if (matchesAny(candidates, signalParts(card, value.allow, task), value.seal)) {
      return { ok: true };
    }
  }
  const moved = folder ? await readMovedOrigin(folder) : undefined;
  if (moved) {
    return {
      ok: false,
      allow: false,
      unconfirmed: true,
      reason: 'moved',
      reconfirm: true,
      ...(moved.movedFrom !== undefined && { movedFrom: moved.movedFrom }),
      ...(moved.epoch > 0 && { epoch: moved.epoch }),
    };
  }
  return { ok: false, allow: false, unconfirmed: true, reason: 'unconfirmed', reconfirm: false };
};

/** Whether a stored answer to `card`, read by the parked call `task`, carries this install's seal for that call. */
export const answerSealed = async (
  db: { all<T extends object>(sql: string): Promise<T[]> },
  card: string,
  task: number,
  value: { allow: boolean; seal?: string },
) => (await verifyAnswerSeal(db, card, task, value)).ok;

/** The result text for a parked call whose answer is not an allow: the person's decline, a moved-workspace reconfirmation, or an answer the adapter could not confirm (TE3-48). */
export const notAllowed = (title: string, value: NotAllowedValue) => {
  if (value.reason === 'moved' || value.reconfirm === true || value.moved === true) {
    return `${title}: this approval was recorded on another place before the move, so nothing ran — confirm again here.`;
  }
  if (value.unconfirmed === true || 'unconfirmed' in value) {
    return `${title}: the answer could not be confirmed for this call (it was given before Lumen updated, or not by this install), so nothing ran. Ask again for a new card.`;
  }
  return `${title}: declined`;
};
