import { createHash, randomUUID } from 'node:crypto';
import { closeSync, constants, fstatSync, lstatSync, openSync, readFileSync, realpathSync, statSync } from 'node:fs';
import { link, lstat, mkdir, open, realpath, rename, rm, stat, writeFile } from 'node:fs/promises';
import { basename, isAbsolute, join, relative, sep } from 'node:path';
import { HostError } from '../contracts/host.ts';
import type { Json } from '../contracts/json.ts';
import { workspaceDir } from './db-path.ts';
import { serialRunner } from './serial.ts';

// Authority belongs to this install, never to the workspace (decision D2). Everything the person granted a workspace
// (trust aside, which trust/store.ts keeps) lives here: one file per workspace identity in the service's state folder,
// split into scopes a feature owns ('web.hosts', 'hooks', ...). The identity is the folder's real path, its device and
// inode, and the id in .lumen/workspace.json, so a copied folder, or another folder put where an old one was, starts
// with nothing granted.

type Identity = {
  readonly folder: string;
  readonly id: string;
  readonly key: string;
  readonly dev: string;
  readonly ino: string;
  readonly workspaceId: string;
  readonly hasMetadata: boolean;
};
type CanonicalWorkspace = { readonly folder: string; readonly dev: string; readonly ino: string };
type Scopes = Record<string, Record<string, Json>>;
type File = { version: 1; scopes: Scopes };

const CANONICAL_SCOPE = 'workspaces.canonical';

const readLocalSync = (file: string): string | undefined => {
  let fd: number;
  try {
    fd = openSync(file, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
  } catch (e) {
    if (e instanceof Error && 'code' in e && e.code === 'ENOENT') return undefined;
    throw e;
  }
  try {
    if (!fstatSync(fd).isFile()) throw new Error(`${file} is not a regular file`);
    return readFileSync(fd, 'utf8');
  } finally {
    closeSync(fd);
  }
};

const isCanonicalWorkspace = (v: Json | undefined): v is CanonicalWorkspace =>
  typeof v === 'object' &&
  v !== null &&
  !Array.isArray(v) &&
  typeof v.folder === 'string' &&
  v.folder.length > 0 &&
  typeof v.dev === 'string' &&
  v.dev.length > 0 &&
  typeof v.ino === 'string' &&
  v.ino.length > 0;

const missing = (e: NodeJS.ErrnoException) => (e.code === 'ENOENT' ? undefined : Promise.reject(e));
const readLocal = async (file: string) => {
  const handle = await open(file, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK).catch(missing);
  if (!handle) return undefined;
  try {
    if (!(await handle.stat()).isFile()) throw new Error(`${file} is not a regular file`);
    return await handle.readFile('utf8');
  } finally {
    await handle.close();
  }
};

/** The service's state folder, refused when it lies inside the workspace (an agent there could rewrite its grants). */
export const stateFolder = async (folder: string) => {
  // SAFETY: LUMEN_SERVICE_DIRS is a JSON string array written by the service launcher.
  const dirs = JSON.parse(process.env.LUMEN_SERVICE_DIRS ?? '[]') as Json;
  const dir = Array.isArray(dirs) ? dirs[1] : undefined;
  if (typeof dir !== 'string' || !isAbsolute(dir))
    throw new HostError('refused', 'Lumen has no state folder, so it keeps no permissions.');
  const state = await realpath(dir);
  const inside = relative(folder, state);
  if (inside !== '..' && !inside.startsWith(`..${sep}`) && !isAbsolute(inside))
    throw new HostError('refused', 'Lumen’s state folder is inside the workspace.');
  return state;
};

/** `${dev}:${ino}:${workspace id}` for the folder's real path, and a file-safe key of path and identity together. */
export const identify = async (workspace: string): Promise<Identity> => {
  const folder = await realpath(workspace);
  const { dev, ino } = await stat(folder, { bigint: true });
  const meta = await lstat(join(folder, '.lumen')).catch(missing);
  if (meta && !meta.isDirectory()) throw new HostError('invalid', 'invalid workspace metadata directory');
  const text = meta ? await readLocal(join(folder, '.lumen', 'workspace.json')) : undefined;
  let named = '';
  if (text !== undefined) {
    // SAFETY: workspace.json contains a JSON object; we validate `id` is a non-empty string below.
    const parsed = JSON.parse(text) as Json;
    if (
      !parsed ||
      typeof parsed !== 'object' ||
      Array.isArray(parsed) ||
      typeof parsed.id !== 'string' ||
      !parsed.id.trim()
    ) {
      throw new HostError('invalid', 'invalid workspace identity');
    }
    named = parsed.id;
  }
  const devStr = String(dev);
  const inoStr = String(ino);
  const id = `${devStr}:${inoStr}:${named}`;
  return {
    folder,
    id,
    key: createHash('sha256')
      .update(JSON.stringify([folder, id]))
      .digest('hex'),
    dev: devStr,
    ino: inoStr,
    workspaceId: named,
    hasMetadata: meta !== undefined,
  };
};

/** Synchronous counterpart of `identify()` for hot-path transport checks; returns undefined on any error. */
export const identifySync = (workspace: string): Identity | undefined => {
  try {
    const folder = realpathSync(workspace);
    const { dev, ino } = statSync(folder, { bigint: true });
    const meta = lstatSync(join(folder, '.lumen'), { throwIfNoEntry: false });
    if (meta && !meta.isDirectory()) return undefined;
    const text = meta ? readLocalSync(join(folder, '.lumen', 'workspace.json')) : undefined;
    let named = '';
    if (text !== undefined) {
      // SAFETY: workspace.json contains a JSON object; we validate `id` is a non-empty string below.
      const parsed = JSON.parse(text) as Json;
      if (
        !parsed ||
        typeof parsed !== 'object' ||
        Array.isArray(parsed) ||
        typeof parsed.id !== 'string' ||
        !parsed.id.trim()
      )
        return undefined;
      named = parsed.id;
    }
    const devStr = String(dev);
    const inoStr = String(ino);
    const id = `${devStr}:${inoStr}:${named}`;
    return {
      folder,
      id,
      key: createHash('sha256')
        .update(JSON.stringify([folder, id]))
        .digest('hex'),
      dev: devStr,
      ino: inoStr,
      workspaceId: named,
      hasMetadata: meta !== undefined,
    };
  } catch {
    return undefined;
  }
};

/**
 * Records the canonical `(folder, dev, ino)` for a workspace UUID in install state.
 * Never overwrites an existing `(dev, ino)` with a different inode so a `cp -r` copy cannot steal ownership;
 * updates `folder` when `(dev, ino)` matches (legitimate `mv`).
 */
export async function recordCanonicalWorkspace(workspace: string): Promise<void> {
  const folder = await realpath(workspace);
  const wsId = await workspaceIdOf(folder, false);
  const { dev, ino } = await stat(folder, { bigint: true });
  const devStr = dev.toString();
  const inoStr = ino.toString();
  await changeInstallGrants(CANONICAL_SCOPE, (entries) => {
    const existing = Object.hasOwn(entries, wsId) ? entries[wsId] : undefined;
    if (isCanonicalWorkspace(existing)) {
      if (existing.dev === devStr && existing.ino === inoStr && existing.folder !== folder) {
        entries[wsId] = { folder, dev: devStr, ino: inoStr };
      }
      return;
    }
    entries[wsId] = { folder, dev: devStr, ino: inoStr };
  });
}

/** Synchronous lookup of one scope from the install's own `install.json`; returns `{}` if absent or unreadable. */
export function readInstallScopeSync<T extends Json = Json>(scope: string): Record<string, T> {
  try {
    // SAFETY: LUMEN_SERVICE_DIRS is a JSON string array written by the service launcher.
    const dirs = JSON.parse(process.env.LUMEN_SERVICE_DIRS ?? '[]') as Json;
    const dir = Array.isArray(dirs) ? dirs[1] : undefined;
    if (typeof dir !== 'string' || !isAbsolute(dir)) return {};
    const file = join(realpathSync(dir), 'install-state', 'install.json');
    const text = readLocalSync(file);
    if (text === undefined) return {};
    // SAFETY: install.json is validated for `version === 1` and object `scopes` immediately below.
    const data = JSON.parse(text) as File;
    if (data?.version !== 1 || typeof data.scopes !== 'object' || data.scopes === null || Array.isArray(data.scopes)) {
      return {};
    }
    const entries = Object.hasOwn(data.scopes, scope) ? data.scopes[scope] : undefined;
    if (typeof entries !== 'object' || entries === null || Array.isArray(entries)) return {};
    // SAFETY: Scope `scope` is owned by its caller, which writes and reads values of type T.
    return entries as Record<string, T>;
  } catch {
    return {};
  }
}

/** Synchronous lookup of one workspace scope from `<state>/install-state/<workspace-key>.json`; returns `{}` if absent or unreadable. */
export function readWorkspaceScopeSync<T extends Json = Json>(workspace: string, scope: string): Record<string, T> {
  try {
    const who = identifySync(workspace);
    if (!who) return {};
    // SAFETY: LUMEN_SERVICE_DIRS is a JSON string array written by the service launcher.
    const dirs = JSON.parse(process.env.LUMEN_SERVICE_DIRS ?? '[]') as Json;
    const dir = Array.isArray(dirs) ? dirs[1] : undefined;
    if (typeof dir !== 'string' || !isAbsolute(dir)) return {};
    const state = realpathSync(dir);
    const inside = relative(who.folder, state);
    if (inside !== '..' && !inside.startsWith(`..${sep}`) && !isAbsolute(inside)) return {};
    const file = join(state, 'install-state', `${who.key}.json`);
    const text = readLocalSync(file);
    if (text === undefined) return {};
    // SAFETY: workspace install-state JSON is validated for `version === 1` and object `scopes` immediately below.
    const data = JSON.parse(text) as File;
    if (data?.version !== 1 || typeof data.scopes !== 'object' || data.scopes === null || Array.isArray(data.scopes)) {
      return {};
    }
    const entries = Object.hasOwn(data.scopes, scope) ? data.scopes[scope] : undefined;
    if (typeof entries !== 'object' || entries === null || Array.isArray(entries)) return {};
    // SAFETY: Scope `scope` is owned by its caller, which writes and reads values of type T.
    return entries as Record<string, T>;
  } catch {
    return {};
  }
}

/** Synchronous lookup of the install's canonical `(folder, dev, ino)` record for `wsId`. */
export function canonicalWorkspaceSync(wsId: string): CanonicalWorkspace | undefined {
  if (!wsId) return undefined;
  try {
    // SAFETY: LUMEN_SERVICE_DIRS is a JSON string array written by the service launcher.
    const dirs = JSON.parse(process.env.LUMEN_SERVICE_DIRS ?? '[]') as Json;
    const dir = Array.isArray(dirs) ? dirs[1] : undefined;
    if (typeof dir !== 'string' || !isAbsolute(dir)) return undefined;
    const file = join(realpathSync(dir), 'install-state', 'install.json');
    const text = readLocalSync(file);
    if (text === undefined) return undefined;
    // SAFETY: install.json is validated for `version === 1` and object `scopes` immediately below.
    const data = JSON.parse(text) as File;
    if (data?.version !== 1 || typeof data.scopes !== 'object' || data.scopes === null) return undefined;
    const canonicalScope = data.scopes[CANONICAL_SCOPE];
    const direct = canonicalScope && Object.hasOwn(canonicalScope, wsId) ? canonicalScope[wsId] : undefined;
    if (isCanonicalWorkspace(direct)) return direct;
    const sealScope = data.scopes['answers.workspaces'];
    const sealed = sealScope && Object.hasOwn(sealScope, wsId) ? sealScope[wsId] : undefined;
    if (isCanonicalWorkspace(sealed)) return { folder: sealed.folder, dev: sealed.dev, ino: sealed.ino };
    return undefined;
  } catch {
    return undefined;
  }
}

const place = async (workspace: string) => {
  const who = await identify(workspace);
  const state = await stateFolder(who.folder);
  const dir = join(state, 'install-state');
  return { dir, file: join(dir, `${who.key}.json`) };
};

const load = async (file: string): Promise<File> => {
  const text = await readLocal(file);
  if (text === undefined) return { version: 1, scopes: {} };
  // SAFETY: install-state JSON is validated for `version === 1` and plain-object `scopes` on the next line.
  const data = JSON.parse(text) as File;
  if (data?.version !== 1 || typeof data.scopes !== 'object' || data.scopes === null || Array.isArray(data.scopes))
    throw new Error(`${file} is unreadable`);
  return data;
};

// One write to an install-state file at a time, from every workspace in this process.
const serial = serialRunner();

type Place = { dir: string; file: string };

/**
 * Everything granted in one scope; nothing when the file, the state folder or the identity cannot be read, unless
 * `strict`, when that failure throws (for a caller that must not take a damaged record for an empty one).
 */
export async function grants<T extends Json = Json>(
  workspace: string,
  scope: string,
  strict = false,
): Promise<Record<string, T>> {
  return readScope<T>(() => place(workspace), scope, strict);
}

/**
 * One scope read strictly: {} with no state folder or no file yet (the defaults hold); undefined when the identity, the
 * file or the scope cannot be read, which callers read as nothing granted.
 */
export async function savedScope(workspace: string, scope: string): Promise<Record<string, Json> | undefined> {
  const state = await stateFolder(workspace).catch(() => undefined);
  if (!state) return {};
  try {
    const { scopes } = await load(join(state, 'install-state', `${(await identify(workspace)).key}.json`));
    const entries = Object.hasOwn(scopes, scope) ? scopes[scope] : {};
    return typeof entries === 'object' && entries !== null && !Array.isArray(entries) ? entries : undefined;
  } catch {
    return undefined;
  }
}

export const grant = async <T extends Json = Json>(
  workspace: string,
  scope: string,
  key: string,
): Promise<T | undefined> => (await grants<T>(workspace, scope))[key];

/**
 * Gives the workspace its id (.lumen/workspace.json) unless it has one, so what is granted now is keyed by the identity
 * the folder keeps once the app registers it (PG-19). An id already there is never replaced.
 */
export async function ensureIdentity(workspace: string): Promise<void> {
  const folder = await realpath(workspace);
  const metadata = join(folder, '.lumen');
  if (await lstat(join(metadata, 'workspace.json')).then(() => true, missing)) return;
  await mkdir(metadata, { recursive: true });
  if (!(await lstat(metadata)).isDirectory()) throw new HostError('refused', `${metadata} is not a folder`);
  const path = join(metadata, 'workspace.json');
  const tmp = `${path}.${randomUUID()}.tmp`;
  await writeFile(
    tmp,
    `${JSON.stringify({ id: randomUUID(), name: basename(folder), createdAt: Date.now() }, null, 2)}\n`,
    { flag: 'wx' },
  );
  try {
    await link(tmp, path);
  } catch (e) {
    if (!(e instanceof Error && 'code' in e && e.code === 'EEXIST')) throw e;
  } finally {
    await rm(tmp, { force: true });
  }
  await recordCanonicalWorkspace(folder).catch(() => undefined);
}

/**
 * Returns the portable workspace UUID from `.lumen/workspace.json`.
 * When `ensure` is true, creates `.lumen/workspace.json` via `ensureIdentity` if absent.
 */
export async function workspaceIdOf(workspace: string, ensure = false): Promise<string> {
  if (ensure) await ensureIdentity(workspace);
  const folder = await realpath(workspace);
  const meta = await lstat(join(folder, '.lumen')).catch(missing);
  const text = meta?.isDirectory() ? await readLocal(join(folder, '.lumen', 'workspace.json')) : undefined;
  if (text === undefined) throw new HostError('not_found', 'workspace has no identity');
  let parsed: Json;
  try {
    // SAFETY: JSON.parse returns Json; object and non-empty string `id` are validated below.
    parsed = JSON.parse(text) as Json;
  } catch {
    throw new HostError('invalid', 'invalid workspace identity');
  }
  if (
    !parsed ||
    typeof parsed !== 'object' ||
    Array.isArray(parsed) ||
    typeof parsed.id !== 'string' ||
    !parsed.id.trim()
  ) {
    throw new HostError('invalid', 'invalid workspace identity');
  }
  return parsed.id;
}

/** Changes one scope in place; the change runs on a fresh read, one write at a time per workspace. */
export async function changeGrants(
  workspace: string,
  scope: string,
  change: (entries: Record<string, Json>) => void,
): Promise<void> {
  await ensureIdentity(workspace);
  await changeScope(await place(workspace), scope, change);
}

// The install's own file, for what holds across every workspace (D11's network list). Its name is not a sha256 key,
// so it never meets a workspace's file.
const installPlace = async (): Promise<Place> => {
  // SAFETY: LUMEN_SERVICE_DIRS is a JSON string array written by the service launcher.
  const dirs = JSON.parse(process.env.LUMEN_SERVICE_DIRS ?? '[]') as Json;
  const dir = Array.isArray(dirs) ? dirs[1] : undefined;
  if (typeof dir !== 'string' || !isAbsolute(dir))
    throw new HostError('refused', 'Lumen has no state folder, so it keeps no permissions.');
  const at = join(await realpath(dir), 'install-state');
  return { dir: at, file: join(at, 'install.json') };
};
/** One scope of the install's own file: nothing with no state folder or no file yet; a file that cannot be read fails. */
export const installGrants = async <T extends Json = Json>(scope: string): Promise<Record<string, T>> => {
  const at = await installPlace().catch(() => undefined);
  // SAFETY: Each install-state scope is owned by its caller, which writes and reads values of type T.
  return at ? (((await load(at.file)).scopes[scope] ?? {}) as Record<string, T>) : {};
};
/** Changes one scope of the install's own file. */
export const changeInstallGrants = async (scope: string, change: (entries: Record<string, Json>) => void) =>
  changeScope(await installPlace(), scope, change);

async function readScope<T extends Json>(
  where: () => Promise<Place>,
  scope: string,
  strict = false,
): Promise<Record<string, T>> {
  try {
    // SAFETY: Each install-state scope is owned by its caller, which writes and reads values of type T.
    return ((await load((await where()).file)).scopes[scope] ?? {}) as Record<string, T>;
  } catch (e) {
    if (strict) throw e;
    return {};
  }
}

async function changeScope(at: Place, scope: string, change: (entries: Record<string, Json>) => void): Promise<void> {
  await serial(at.file, async () => {
    const data = await load(at.file);
    const entries = { ...data.scopes[scope] };
    change(entries);
    data.scopes[scope] = entries;
    await mkdir(at.dir, { recursive: true, mode: 0o700 });
    const tmp = `${at.file}.${randomUUID()}.tmp`;
    await writeFile(tmp, `${JSON.stringify(data)}\n`, { flag: 'wx', mode: 0o600 });
    await rename(tmp, at.file);
  });
}

export const setGrant = (workspace: string, scope: string, key: string, value: Json | undefined) =>
  changeGrants(workspace, scope, (entries) => (value === undefined ? delete entries[key] : (entries[key] = value)));

/** The workspace folder a database belongs to (`<folder>/.lumen/<db>` or relocated synced DB), for code that holds only the database. */
export const workspaceFolder = async (db: { all<T extends object>(sql: string): Promise<T[]> }) => {
  const folder = await workspaceDir(db);
  if (!folder) throw new HostError('failed', 'this database has no workspace folder');
  return folder;
};
