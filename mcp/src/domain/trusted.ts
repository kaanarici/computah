import { constants, existsSync } from 'node:fs';
import { open, realpath, stat } from 'node:fs/promises';
import { basename, dirname, join } from 'node:path';
import type { CallOp } from '../contracts/engine.ts';
import { HostError } from '../contracts/host.ts';

// What a folder can make Lumen run. Each kind goes through the one gate in features/sandbox (decision D3).
export const EXECUTIONS = [
  'kernel',
  'environment',
  'evaluator',
  'schedule',
  'remote',
  'hook',
  'mcp',
  'eval',
  'training',
  'lint',
  'terminal',
  'open',
  'dashboard',
  'instructions',
  'agent',
  'files',
  'computer',
] as const;
type Execution = (typeof EXECUTIONS)[number];

/**
 * The gate's whole answer: whether this folder may run `kind`, and, when it may, since when the person has trusted it
 * (`trustedAt`, from sandbox.allows only; the fallback below gives none). A feature never reads trust itself (D3).
 */
export const execution = async (
  call: CallOp | undefined,
  kind: Execution,
  what: string = kind,
): Promise<{ readonly allowed: boolean; readonly trustedAt?: number }> => {
  const reply = await ask(call, { kind, what });
  if (!allowed(reply)) return { allowed: false };
  // sandbox.allows answers { allowed, trustedAt? } (features/sandbox/feature.ts); the trust.status fallback has none.
  const since = reply && 'trustedAt' in reply ? reply.trustedAt : undefined;
  return typeof since === 'number' ? { allowed: true, trustedAt: since } : { allowed: true };
};

/**
 * Whether this folder may run `kind` of its own code: asks the one gate (`sandbox.allows`). Settings and files that
 * came with the folder apply only after the person trusted it: no callback, no gate or a failed lookup all say no.
 */
export const mayExecute = async (call: CallOp | undefined, kind: Execution, what: string = kind) =>
  (await execution(call, kind, what)).allowed;

// TRANSITION: tests that stub `call` with only trust.status keep working until they load the sandbox feature: a gate
// that cannot be reached falls back to the trust record itself (still a no on any failure). Removed once they move.
type Question = { readonly kind: Execution; readonly what: string; readonly ask?: boolean };
type Reply = Awaited<ReturnType<CallOp>> | undefined;
const ask = async (call: CallOp | undefined, args: Question): Promise<Reply> =>
  call?.('sandbox.allows', args).catch(() => call('trust.status', {}).catch(() => undefined));
const allowed = (reply: Reply) => {
  const given = reply && 'allowed' in reply ? reply.allowed : undefined;
  return given === true || (given === undefined && reply !== undefined && 'trusted' in reply && reply.trusted === true);
};

/** The same gate for something the person asked for: a no raises the trust card in the app, then refuses. */
export const requireExecute = async (call: CallOp | undefined, kind: Execution, what: string) => {
  if (allowed(await ask(call, { kind, what, ask: true }))) return;
  throw new HostError(
    'refused',
    `${what} runs code from this folder, and you have not trusted it. Trust the folder to run it.`,
  );
};

/** The Lumen workspace (a folder whose `.lumen` holds its identity or state) that holds `path`, by real path. */
const workspaceAround = async (path: string): Promise<string | undefined> => {
  let dir = await realpath(path).catch(() => undefined);
  while (dir !== undefined) {
    if (['workspace.json', 'state.sqlite'].some((f) => existsSync(join(dir!, '.lumen', f)))) return dir;
    dir = dir === dirname(dir) ? undefined : dirname(dir);
  }
  return undefined;
};

/**
 * Where a path leads, taken once: its real path, the path in its real folder (`entry`: a venv's python stays the link
 * that makes it the venv's) and the identity of the file it names. What an op does after a check uses these, never the
 * path it was given again, so a link or folder swapped after the check leads nowhere new.
 */
export type Located = { readonly real: string; readonly entry: string; readonly dev: bigint; readonly ino: bigint };
export const locate = async (path: string): Promise<Located> => {
  const [at, real, dir] = await Promise.all([
    stat(path, { bigint: true }),
    realpath(path),
    realpath(dirname(path)),
  ]).catch(() => {
    throw new HostError('not_found', `${path} does not exist.`);
  });
  return { real, entry: join(dir, basename(path)), dev: at.dev, ino: at.ino };
};

/** The text of the file `locate` found: opened at its real path, not through a link, and only while it is that file. */
export const readLocated = async (file: Located) => {
  const handle = await open(file.real, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
  try {
    const at = await handle.stat({ bigint: true });
    if (!at.isFile() || at.dev !== file.dev || at.ino !== file.ino)
      throw new HostError('refused', `${file.real} changed while Lumen read it.`);
    return await handle.readFile('utf8');
  } finally {
    await handle.close();
  }
};

/**
 * D3.1: a global op given a path inside a workspace the person has not trusted refuses it, so a global link, import or
 * choice opens no side door into that folder. Real paths first, of the path and of its folder (a symlink out of the
 * workspace, or a venv's python linking out of it, is still inside); each workspace either lands in must answer yes
 * from the one gate for `kind`, asked without opening it (`sandbox.allowsAt`). `instead` is the other way out the
 * refusal offers. Returns what it checked, which the op uses from then on.
 */
export const refuseInsideUntrusted = async (
  call: CallOp | undefined,
  path: string,
  what: string,
  instead = 'copy the skill into your global skills folder',
  kind: Execution = 'instructions',
) => {
  const at = await locate(path);
  for (const root of new Set([await workspaceAround(at.real), await workspaceAround(dirname(at.entry))])) {
    if (
      root === undefined ||
      allowed(await call?.('sandbox.allowsAt', { at: root, kind, what }).catch(() => undefined))
    )
      continue;
    throw new HostError(
      'refused',
      `${path} is inside the workspace ${root}, which you have not trusted. Trust that workspace, or ${instead}.`,
    );
  }
  return at;
};
