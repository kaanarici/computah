import { createHash } from 'node:crypto';
import { closeSync, constants, fstatSync, lstatSync, openSync, readFileSync, realpathSync } from 'node:fs';
import { basename, dirname, isAbsolute, join } from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import type { Sql } from '../contracts/sql.ts';

type DatabaseListReader = Pick<Sql, 'all'>;

export const WORKSPACE_FOLDER_KV_KEY = 'lumen.workspace_folder';

/**
 * Caches the main SQLite database file path per Database instance so hot-path
 * tools and features avoid running `PRAGMA database_list` on every single call.
 */
const cache = new WeakMap<DatabaseListReader, string | null>();

/** Maps relocated synced-storage SQLite file realpaths back to their real workspace folder. */
const relocationRegistry = { byDbPath: new Map<string, string>() };

const safeRealpathSync = (path: string): string | undefined => {
  try {
    return realpathSync(path);
  } catch {
    return undefined;
  }
};

function readRegularFileNoFollowSync(path: string): string | undefined {
  let fd: number;
  try {
    fd = openSync(path, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
  } catch {
    return undefined;
  }
  try {
    if (!fstatSync(fd).isFile()) return undefined;
    return readFileSync(fd, 'utf8');
  } finally {
    closeSync(fd);
  }
}

export function registerRelocatedWorkspace(dbPath: string, folder: string): void {
  const realDb = safeRealpathSync(dbPath) ?? dbPath;
  const realFolder = safeRealpathSync(folder) ?? folder;
  relocationRegistry.byDbPath.set(realDb, realFolder);
}

/**
 * Reads and verifies `<realFolder>/.lumen/local-state.json` when a workspace runs on synced storage
 * with a relocated local SQLite WAL file. Verifies the cryptographic folder key (`sha256(realFolder).slice(0, 32)`)
 * and any recorded `kv['lumen.workspace_folder']` back-pointer so a crafted pointer cannot redirect to another workspace.
 */
function readRelocatedDbPathSync(realFolder: string): string | undefined {
  const pointerFile = join(realFolder, '.lumen', 'local-state.json');
  const text = readRegularFileNoFollowSync(pointerFile);
  if (text === undefined) return undefined;
  let parsed: { version?: unknown; mode?: unknown; key?: unknown; dbPath?: unknown };
  try {
    // SAFETY: JSON.parse returns arbitrary JSON; version/mode/key/dbPath are validated immediately below.
    parsed = JSON.parse(text) as { version?: unknown; mode?: unknown; key?: unknown; dbPath?: unknown };
  } catch {
    return undefined;
  }
  if (
    parsed?.version !== 1 ||
    parsed.mode !== 'local-wal' ||
    typeof parsed.dbPath !== 'string' ||
    !isAbsolute(parsed.dbPath) ||
    basename(parsed.dbPath) !== 'state.sqlite'
  ) {
    return undefined;
  }
  const dbDir = dirname(parsed.dbPath);
  if (basename(dbDir) === '.lumen') return undefined;

  const expectedKey = createHash('sha256').update(realFolder).digest('hex').slice(0, 32);
  if (typeof parsed.key === 'string' && parsed.key !== expectedKey) return undefined;
  if (basename(dbDir) !== expectedKey || basename(dirname(dbDir)) !== 'workspaces') return undefined;

  const dirStat = lstatSync(dbDir, { throwIfNoEntry: false });
  if (!dirStat || dirStat.isSymbolicLink() || !dirStat.isDirectory()) return undefined;
  const dbStat = lstatSync(parsed.dbPath, { throwIfNoEntry: false });
  if (!dbStat || dbStat.isSymbolicLink() || !dbStat.isFile()) return undefined;

  const realDb = safeRealpathSync(parsed.dbPath);
  if (!realDb) return undefined;

  const known = relocationRegistry.byDbPath.get(realDb);
  if (known !== undefined && known !== realFolder) return undefined;

  let raw: DatabaseSync | undefined;
  try {
    raw = new DatabaseSync(realDb, { readOnly: true, timeout: 1000 });
    // SAFETY: SQLite returns `{ hit: 1 }` or undefined for `SELECT 1 AS hit`.
    const hasKv = raw.prepare("SELECT 1 AS hit FROM sqlite_schema WHERE type = 'table' AND name = 'kv'").get() as
      | { hit?: number }
      | undefined;
    if (hasKv) {
      // SAFETY: kv schema defines `value TEXT`; checked via `typeof row?.value === 'string'` below.
      const row = raw.prepare('SELECT value FROM kv WHERE key = ?').get(WORKSPACE_FOLDER_KV_KEY) as
        | { value?: unknown }
        | undefined;
      if (typeof row?.value === 'string' && row.value.length > 0) {
        const recorded = safeRealpathSync(row.value) ?? row.value;
        if (recorded !== realFolder) return undefined;
      }
    }
  } catch {
    // Allow fallback when SQLite cannot inspect kv right now; folder-hash binding already verified above.
  } finally {
    raw?.close();
  }

  return realDb;
}

/**
 * Resolves the active SQLite database path for `folder`, checking `<folder>/.lumen/local-state.json`
 * for synced-storage relocated databases first and falling back to `<folder>/.lumen/state.sqlite`.
 */
export function resolveWorkspaceDbPathSync(folder: string): string | undefined {
  const realFolder = safeRealpathSync(folder);
  if (!realFolder) return undefined;
  const dotLumen = join(realFolder, '.lumen');
  const dotStat = lstatSync(dotLumen, { throwIfNoEntry: false });
  if (!dotStat || dotStat.isSymbolicLink() || !dotStat.isDirectory()) return undefined;

  const relocated = readRelocatedDbPathSync(realFolder);
  if (relocated) return relocated;

  const direct = join(dotLumen, 'state.sqlite');
  const dbStat = lstatSync(direct, { throwIfNoEntry: false });
  if (!dbStat || dbStat.isSymbolicLink() || !dbStat.isFile()) return undefined;
  return safeRealpathSync(direct) ?? direct;
}

export async function mainDatabaseFile(db: DatabaseListReader): Promise<string | undefined> {
  if (cache.has(db)) return cache.get(db) ?? undefined;
  const rows = await db.all<{ name: string; file: string }>('PRAGMA database_list');
  const file = rows.find((row) => row.name === 'main')?.file || null;
  cache.set(db, file);
  return file ?? undefined;
}

/**
 * Synchronous workspace folder lookup for a `Database` carrying a `.filename` (or already cached by `mainDatabaseFile`).
 * Returns undefined for in-memory databases or databases whose folder is not yet known synchronously.
 */
export function workspaceDirSync(db: DatabaseListReader): string | undefined {
  let file = cache.get(db) ?? undefined;
  if (!file && 'filename' in db) {
    // SAFETY: `SqliteFile` instances carry a string `filename` property checked immediately below.
    const candidate = (db as { readonly filename?: string }).filename;
    if (typeof candidate === 'string' && candidate.length > 0 && candidate !== ':memory:') {
      file = candidate;
      cache.set(db, file);
    }
  }
  if (!file) return undefined;
  if (basename(dirname(file)) === '.lumen') return dirname(dirname(file));
  const realFile = safeRealpathSync(file) ?? file;
  return relocationRegistry.byDbPath.get(realFile);
}

/**
 * Resolves the workspace folder that owns `db`.
 * Standard workspaces keep `<folder>/.lumen/state.sqlite` (`dirname(dirname(file))`).
 * Synced-storage workspaces keep a relocated SQLite file under `<localStateDir>/workspaces/<hash>/state.sqlite`,
 * mapped back via in-process registration or a verified `kv['lumen.workspace_folder']` back-pointer.
 */
export async function workspaceDir(db: DatabaseListReader): Promise<string | undefined> {
  const file = await mainDatabaseFile(db);
  if (!file) return undefined;
  if (basename(dirname(file)) === '.lumen') return dirname(dirname(file));

  const realFile = safeRealpathSync(file) ?? file;
  const mapped = relocationRegistry.byDbPath.get(realFile);
  if (mapped) return mapped;

  try {
    const rows = await db.all<{ value: string }>(
      `SELECT value FROM kv WHERE key = '${WORKSPACE_FOLDER_KV_KEY}' LIMIT 1`,
    );
    const candidate = rows[0]?.value;
    if (typeof candidate === 'string' && isAbsolute(candidate)) {
      const realFolder = safeRealpathSync(candidate);
      if (realFolder && readRelocatedDbPathSync(realFolder) === realFile) {
        relocationRegistry.byDbPath.set(realFile, realFolder);
        return realFolder;
      }
    }
  } catch {
    // Database has no `kv` table or cannot be queried for back-pointer.
  }
  return undefined;
}
