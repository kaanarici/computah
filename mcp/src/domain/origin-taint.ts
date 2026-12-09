import { realpathSync } from 'node:fs';
import { homedir } from 'node:os';
import { dirname, posix, resolve } from 'node:path';
import { type Caller, HostError } from '../contracts/host.ts';
import type { Json } from '../contracts/json.ts';
import type { Database } from '../contracts/sql.ts';
import { personOnly } from './person.ts';

export type TrustLevel = 'owner' | 'tainted';

export type TaintSourceKind = 'web' | 'browser' | 'screen' | 'external_event' | 'untrusted_mcp';

export type TaintOriginToken = `site:${string}` | 'untrusted_mcp' | 'external_screen' | 'external_event';

type TaintOrigin = 'owner' | 'external_event';

type GrantMode = 'clean' | 'tainted';

type SensitiveCategory = 'payment' | 'passkey' | 'login' | 'general';

export type TaintActionKind =
  | 'read'
  | 'local'
  | 'send'
  | 'sensitive_app'
  | 'foreground_screen'
  | 'schedule_create'
  | 'instruction_write';

type TaintRecord = {
  readonly source: TaintSourceKind;
  readonly detail: string;
  readonly at: number;
  readonly tool?: string;
};

type RememberedGrant = {
  readonly scope: string;
  readonly mode: GrantMode;
  readonly grantedAt: number;
  readonly generation: number;
};

type ConversationTaintSnapshot = {
  readonly conversationId: number;
  readonly origin: TaintOrigin;
  readonly trust: TrustLevel;
  readonly taintedBy: ReadonlySet<TaintOriginToken>;
  readonly sources: readonly TaintRecord[];
  readonly cleanGrants: readonly RememberedGrant[];
  readonly taintedGrants: readonly RememberedGrant[];
  readonly taintGeneration: number;
};

type TaintActionRequest = {
  readonly action: TaintActionKind;
  readonly scope?: string;
  readonly targetPath?: string;
  readonly targetSite?: string;
  readonly expectedSite?: string;
  readonly siteMismatch?: boolean;
  readonly sensitiveCategory?: SensitiveCategory;
  readonly isSubagent?: boolean;
};

export type TaintDecision =
  | {
      readonly kind: 'allow';
      readonly reason:
        | 'owner_clean'
        | 'same_origin_clean'
        | 'remembered_clean_grant'
        | 'remembered_tainted_grant'
        | 'safe_read';
      readonly trust: TrustLevel;
    }
  | {
      readonly kind: 'confirm';
      readonly action: TaintActionKind;
      readonly reason: string;
      readonly trust: TrustLevel;
      readonly sources: readonly TaintSourceKind[];
    }
  | {
      readonly kind: 'deny';
      readonly code: 'subagent_cannot_ask';
      readonly action: TaintActionKind;
      readonly reason: string;
      readonly trust: TrustLevel;
      readonly sources: readonly TaintSourceKind[];
    };

type BatchTrustEvent = {
  readonly trust: TrustLevel;
  readonly source?: TaintSourceKind;
  readonly detail?: string;
  readonly at: number;
  readonly tool?: string;
};

type BatchTrustResult = {
  readonly trust: TrustLevel;
  readonly sources: readonly TaintRecord[];
};

const CONFIRM_WHEN_TAINTED: ReadonlySet<TaintActionKind> = new Set([
  'send',
  'sensitive_app',
  'foreground_screen',
  'schedule_create',
  'instruction_write',
]);

const NEVER_SAME_ORIGIN_ACTIONS: ReadonlySet<TaintActionKind> = new Set([
  'instruction_write',
  'schedule_create',
  'foreground_screen',
]);

const GRANT_REQUIRED_SAME_ORIGIN: ReadonlySet<TaintActionKind> = new Set(['send', 'sensitive_app']);

const ALLOWED_URL_PROTOCOLS: ReadonlySet<string> = new Set(['http:', 'https:']);

/** Hosting suffixes whose subdomains belong to different tenants: each host is its own site. */
const MULTI_TENANT_SUFFIXES: readonly string[] = [
  'github.io',
  'vercel.app',
  'herokuapp.com',
  'pages.dev',
  'netlify.app',
  'fly.dev',
  'onrender.com',
  'appspot.com',
  'cloudfront.net',
  's3.amazonaws.com',
  'workers.dev',
  'web.app',
  'firebaseapp.com',
  'blogspot.com',
  'azurewebsites.net',
  'gitlab.io',
  'localhost',
];

// A second-level label under a country code that is a public suffix whether or not it is listed below.
const COUNTRY_SECOND_LEVEL_RE = /^(?:com|co|net|org|gov|edu|ac)\.[a-z]{2}$/;

const TWO_LABEL_PUBLIC_SUFFIXES: ReadonlySet<string> = new Set([
  'co.uk',
  'org.uk',
  'ac.uk',
  'gov.uk',
  'me.uk',
  'net.uk',
  'sch.uk',
  'ltd.uk',
  'or.at',
  'gob.mx',
  'ca.us',
  'com.au',
  'org.au',
  'net.au',
  'edu.au',
  'gov.au',
  'co.jp',
  'ne.jp',
  'or.jp',
  'go.jp',
  'ac.jp',
  'com.br',
  'org.br',
  'net.br',
  'gov.br',
  'co.kr',
  'or.kr',
  'go.kr',
  'co.cn',
  'com.cn',
  'org.cn',
  'net.cn',
  'gov.cn',
  'co.in',
  'org.in',
  'net.in',
  'gov.in',
  'co.nz',
  'org.nz',
  'net.nz',
  'govt.nz',
  'com.sg',
  'com.hk',
  'com.mx',
  'com.tw',
  'co.za',
  'co.il',
  'com.tr',
]);

const IPV4_RE = /^\d{1,3}(?:\.\d{1,3}){3}$/;
const DNS_LABEL_RE = /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/;
const TLD_LABEL_RE = /^(?:[a-z]{2,}|xn--[a-z0-9-]+)$/;

/** The hostname of an `http:`/`https:` URL; bare hosts and every other scheme have none, so they never match a site. */
function extractNormalizedHostname(input: string): string | undefined {
  const trimmed = input.trim();
  if (!trimmed || /\s/.test(trimmed) || !URL.canParse(trimmed)) return undefined;
  const parsed = new URL(trimmed);
  if (!ALLOWED_URL_PROTOCOLS.has(parsed.protocol)) return undefined;
  const host = parsed.hostname.toLowerCase().replace(/\.+$/, '');
  return host || undefined;
}

const isMultiTenantHost = (host: string): boolean =>
  MULTI_TENANT_SUFFIXES.some((suffix) => host === suffix || host.endsWith(`.${suffix}`));

/**
 * Computes the deterministic registrable site (eTLD+1) of an `http:`/`https:` URL, stripping auth, ports and paths.
 * IP addresses, `localhost` hosts, multi-tenant hosting hosts, and hosts under an unlisted country second level keep
 * their exact host, so two tenants never share a site.
 */
export function registrableSiteOf(url: string): string | undefined {
  const host = extractNormalizedHostname(url);
  if (!host) return undefined;
  if (host.startsWith('[') && host.endsWith(']')) {
    const bareV6 = host.slice(1, -1);
    return bareV6.includes(':') ? bareV6 : undefined;
  }
  if (IPV4_RE.test(host)) {
    const octets = host.split('.').map(Number);
    return octets.every((n) => Number.isInteger(n) && n >= 0 && n <= 255) ? host : undefined;
  }
  if (isMultiTenantHost(host)) return host;
  const labels = host.split('.');
  if (labels.length < 2) return undefined;
  for (const label of labels) {
    if (!DNS_LABEL_RE.test(label)) return undefined;
  }
  const tld = labels.at(-1)!;
  if (!TLD_LABEL_RE.test(tld)) return undefined;
  const lastTwo = `${labels[labels.length - 2]!}.${tld}`;
  if (TWO_LABEL_PUBLIC_SUFFIXES.has(lastTwo)) {
    if (labels.length < 3) return undefined;
    return `${labels[labels.length - 3]!}.${lastTwo}`;
  }
  if (COUNTRY_SECOND_LEVEL_RE.test(lastTwo)) return labels.length < 3 ? undefined : host;
  return lastTwo;
}

function taintTokenForObservation(source: TaintSourceKind, rawDetail: string): TaintOriginToken {
  if (source === 'external_event') return 'external_event';
  if (source === 'untrusted_mcp') return 'untrusted_mcp';
  if (source === 'screen') return 'external_screen';
  const site = registrableSiteOf(rawDetail);
  return site ? `site:${site}` : 'site:*';
}

function isValidTaintOriginToken(raw: string): raw is TaintOriginToken {
  if (raw === 'untrusted_mcp' || raw === 'external_screen' || raw === 'external_event') return true;
  return raw.startsWith('site:') && raw.length > 5;
}

const MAX_DETAIL_LENGTH = 200;

/**
 * What `sources_json` keeps of an observation: a web or browser read keeps only its site token, and anything else
 * that looks like a URL keeps no query, fragment or credentials.
 */
function safeTaintDetail(source: TaintSourceKind, detail: string): string {
  if (source === 'web' || source === 'browser') return taintTokenForObservation(source, detail);
  const trimmed = detail.trim();
  if (trimmed.includes('://') || trimmed.includes('@')) return `site:${registrableSiteOf(trimmed) ?? '*'}`;
  return trimmed.replace(/[?#].*$/s, '').slice(0, MAX_DETAIL_LENGTH);
}

/** The token a persisted source stands for: a stored site token as is, or the token of a legacy raw detail. */
function tokenOfPersistedSource(record: TaintRecord): TaintOriginToken {
  if ((record.source === 'web' || record.source === 'browser') && isValidTaintOriginToken(record.detail)) {
    return record.detail;
  }
  return taintTokenForObservation(record.source, record.detail);
}

const PROTECTED_BASENAMES: ReadonlySet<string> = new Set([
  'agents.md',
  'claude.md',
  'memory.md',
  'gemini.md',
  '.cursorrules',
  '.bashrc',
  '.bash_profile',
  '.bash_login',
  '.profile',
  '.zshrc',
  '.zprofile',
  '.zshenv',
  '.zlogin',
  '.gitconfig',
  '.gitmodules',
  '.claude.json',
  '.mcp.json',
  '.envrc',
  'microsoft.powershell_profile.ps1',
]);

const PROTECTED_SEGMENTS: readonly string[] = [
  '.git/hooks',
  '.git/config',
  '.husky',
  '.lumen/rules',
  '.lumen/skills',
  '.lumen/memory',
  '.config/git/config',
  '.config/fish/config.fish',
  '.config/fish/conf.d',
  'library/launchagents',
  '.config/autostart',
  '.config/systemd',
  '.ssh',
  '.gnupg',
  '.claude',
  '.codex',
  '.cursor',
  '.vscode',
];

const PROTECTED_GIT_MODULES_RE = /(?:^|\/)\.git\/modules\/.+\/(?:hooks(?:\/|$)|config$)/i;

function normalizePosixPath(rawPath: string): string {
  const trimmed = rawPath.trim();
  if (!trimmed) return '';
  let slashed = trimmed.replaceAll('\\', '/');
  if (slashed === '~') {
    slashed = homedir().replaceAll('\\', '/');
  } else if (slashed.startsWith('~/')) {
    slashed = `${homedir().replaceAll('\\', '/')}/${slashed.slice(2)}`;
  }
  const drive = /^[A-Za-z]:/.exec(slashed);
  const body = drive ? slashed.slice(2) : slashed;
  const normalized = posix.normalize(body).replace(/\/+$/, '');
  const cleaned = normalized === '.' ? '' : normalized.replace(/^\.\//, '');
  return (drive ? `${drive[0].toLowerCase()}${cleaned}` : cleaned).toLowerCase();
}

function resolveRealpathWithParentFallback(rawPath: string): string | undefined {
  const trimmed = rawPath.trim();
  if (!trimmed || /^[A-Za-z]:[\\/]/.test(trimmed)) return undefined;
  const expanded =
    trimmed === '~' ? homedir() : trimmed.startsWith('~/') ? `${homedir()}/${trimmed.slice(2)}` : trimmed;
  let current = resolve(expanded);
  const tail: string[] = [];
  for (let depth = 0; depth < 64; depth++) {
    try {
      const real = realpathSync(current);
      return tail.length > 0 ? posix.normalize([real.replaceAll('\\', '/'), ...tail].join('/')) : real;
    } catch {
      const parent = dirname(current);
      if (parent === current) return undefined;
      const base = current.slice(parent.length).replace(/^[\\/]+/, '');
      if (base) tail.unshift(base);
      current = parent;
    }
  }
  return undefined;
}

function matchesProtectedNormalized(normalized: string): boolean {
  if (!normalized) return false;
  const parts = normalized.split('/');
  const base = parts.at(-1) ?? '';
  if (PROTECTED_BASENAMES.has(base)) return true;
  if (PROTECTED_GIT_MODULES_RE.test(normalized)) return true;
  for (const segment of PROTECTED_SEGMENTS) {
    if (normalized === segment) return true;
    if (normalized.startsWith(`${segment}/`)) return true;
    if (normalized.includes(`/${segment}/`)) return true;
    if (normalized.endsWith(`/${segment}`)) return true;
  }
  return false;
}

/**
 * Returns true if `targetPath` names a self-instruction, memory, git hook/config, credential,
 * persistence, or shell startup file that must require fresh owner confirmation on writes when tainted.
 * Normalizes `.`/`..` segments and resolves symlinks (falling back to the deepest existing ancestor).
 */
export function isProtectedInstructionPath(targetPath: string): boolean {
  const lexical = normalizePosixPath(targetPath);
  if (matchesProtectedNormalized(lexical)) return true;
  const real = resolveRealpathWithParentFallback(targetPath);
  if (!real) return false;
  return matchesProtectedNormalized(normalizePosixPath(real));
}

type ToolTaintOptions = {
  readonly untrustedMcp?: boolean;
  readonly args?: Readonly<Record<string, Json | undefined>>;
};

/** Maps a tool name (consolidated or legacy) to its deterministic taint source kind, if reading introduces untrusted data. */
export function taintSourceForTool(toolName: string, options: ToolTaintOptions = {}): TaintSourceKind | undefined {
  if (toolName === 'web' || toolName === 'web_fetch' || toolName === 'web_search') return 'web';
  if (toolName === 'browser' || toolName.startsWith('browser_')) return 'browser';
  if (toolName === 'computer') {
    const action = typeof options.args?.action === 'string' ? options.args.action : undefined;
    if (action === 'end_foreground' || action === 'apps') return undefined;
    return 'screen';
  }
  if (toolName === 'mcp' || toolName === 'mcp_call') {
    if (options.untrustedMcp === false) return undefined;
    const action = typeof options.args?.action === 'string' ? options.args.action : undefined;
    if (action === 'list') return undefined;
    return 'untrusted_mcp';
  }
  return undefined;
}

/** Monotonically combines trust across a batch of events: any tainted item makes the whole batch tainted. */
export function mergeBatchTrust(events: readonly BatchTrustEvent[]): BatchTrustResult {
  let trust: TrustLevel = 'owner';
  const sources: TaintRecord[] = [];
  for (const event of events) {
    if (event.trust === 'tainted') {
      trust = 'tainted';
      sources.push({
        source: event.source ?? 'external_event',
        detail: event.detail ?? 'batched external event',
        at: event.at,
        ...(event.tool !== undefined ? { tool: event.tool } : {}),
      });
    }
  }
  return { trust, sources };
}

type MutableConversationState = {
  readonly conversationId: number;
  origin: TaintOrigin;
  trust: TrustLevel;
  readonly taintedBy: Set<TaintOriginToken>;
  sources: TaintRecord[];
  readonly cleanGrants: Map<string, RememberedGrant>;
  readonly taintedGrants: Map<string, RememberedGrant>;
  taintGeneration: number;
};

type PersistedTaintRow = {
  readonly conversation: number;
  readonly origin: string;
  readonly tainted: number;
  readonly generation: number;
  readonly sources_json: string;
  readonly tainted_by_json?: string;
  readonly clean_scopes_json: string;
  readonly tainted_scopes_json: string;
};

const VALID_SOURCES: ReadonlySet<string> = new Set<TaintSourceKind>([
  'web',
  'browser',
  'screen',
  'external_event',
  'untrusted_mcp',
]);

const schemaReady = new WeakMap<Database, Promise<void>>();

function ensureOriginTaintSchema(db: Database): Promise<void> {
  let pending = schemaReady.get(db);
  if (!pending) {
    pending = (async () => {
      await db.exec('PRAGMA secure_delete = ON;');
      await db.exec(`
        CREATE TABLE IF NOT EXISTS lm_origin_taint (
          conversation INTEGER PRIMARY KEY,
          origin TEXT NOT NULL,
          tainted INTEGER NOT NULL,
          generation INTEGER NOT NULL,
          sources_json TEXT NOT NULL,
          tainted_by_json TEXT NOT NULL DEFAULT '[]',
          clean_scopes_json TEXT NOT NULL,
          tainted_scopes_json TEXT NOT NULL,
          updated_at INTEGER NOT NULL
        );
      `);
      const cols = await db.all<{ name: string }>('PRAGMA table_info(lm_origin_taint)');
      if (!cols.some((col) => col.name === 'tainted_by_json')) {
        try {
          await db.exec("ALTER TABLE lm_origin_taint ADD COLUMN tainted_by_json TEXT NOT NULL DEFAULT '[]'");
        } catch (err) {
          if (!String(err).includes('duplicate column name')) throw err;
        }
      }
    })().catch((error) => {
      schemaReady.delete(db);
      throw error;
    });
    schemaReady.set(db, pending);
  }
  return pending;
}

function parseJsonArray(raw: string): Json[] {
  try {
    // SAFETY: JSON.parse returns arbitrary JSON; we verify Array.isArray immediately below.
    const parsed = JSON.parse(raw) as Json;
    return Array.isArray(parsed) ? parsed : [];
  } catch {
    return [];
  }
}

function parsePersistedSources(raw: string): TaintRecord[] {
  const out: TaintRecord[] = [];
  for (const item of parseJsonArray(raw)) {
    if (typeof item !== 'object' || item === null || Array.isArray(item)) continue;
    if (typeof item.source !== 'string' || !VALID_SOURCES.has(item.source)) continue;
    if (typeof item.detail !== 'string' || typeof item.at !== 'number') continue;
    // SAFETY: `item.source` was checked against `VALID_SOURCES` above.
    const source = item.source as TaintSourceKind;
    out.push({
      source,
      detail: item.detail,
      at: item.at,
      ...(typeof item.tool === 'string' ? { tool: item.tool } : {}),
    });
  }
  return out;
}

function parsePersistedTaintTokens(raw: string | undefined): TaintOriginToken[] {
  if (!raw) return [];
  const out: TaintOriginToken[] = [];
  for (const item of parseJsonArray(raw)) {
    if (typeof item === 'string' && isValidTaintOriginToken(item)) out.push(item);
  }
  return out;
}

function parsePersistedGrants(raw: string, mode: GrantMode): RememberedGrant[] {
  const out: RememberedGrant[] = [];
  for (const item of parseJsonArray(raw)) {
    if (typeof item !== 'object' || item === null || Array.isArray(item)) continue;
    if (typeof item.scope !== 'string' || typeof item.grantedAt !== 'number' || typeof item.generation !== 'number') {
      continue;
    }
    out.push({ scope: item.scope, mode, grantedAt: item.grantedAt, generation: item.generation });
  }
  return out;
}

function distinctSources(records: readonly TaintRecord[]): readonly TaintSourceKind[] {
  const seen = new Set<TaintSourceKind>();
  for (const record of records) seen.add(record.source);
  return [...seen];
}

function actionReason(action: TaintActionKind, targetPath: string | undefined): string {
  switch (action) {
    case 'send':
      return 'Outbound send requires fresh owner confirmation after untrusted content entered this chat.';
    case 'sensitive_app':
      return 'Acting in a sensitive app requires fresh owner confirmation after untrusted content entered this chat.';
    case 'foreground_screen':
      return 'Taking foreground screen control requires fresh owner confirmation after untrusted content entered this chat.';
    case 'schedule_create':
      return 'Creating a schedule or monitor requires fresh owner confirmation after untrusted content entered this chat.';
    case 'instruction_write':
      return targetPath
        ? `Writing protected instruction or startup file (${targetPath}) requires fresh owner confirmation in a tainted chat.`
        : 'Writing self-instruction, memory, hook, or shell config files requires fresh owner confirmation in a tainted chat.';
    case 'local':
      return 'A previously remembered clean grant no longer applies after untrusted content entered this chat.';
    case 'read':
      return 'Read-only access.';
  }
}

function isSameOriginSet(state: MutableConversationState, targetSite: string | undefined): boolean {
  if (state.origin === 'external_event' || !targetSite) return false;
  const resolved = registrableSiteOf(targetSite);
  if (!resolved) return false;
  return state.taintedBy.size === 1 && state.taintedBy.has(`site:${resolved}`);
}

function isSiteMismatchRequest(request: TaintActionRequest, resolvedTarget: string | undefined): boolean {
  if (request.siteMismatch === true) return true;
  if (request.expectedSite === undefined) return false;
  const resolvedExpected = registrableSiteOf(request.expectedSite);
  return resolvedExpected === undefined || resolvedTarget === undefined || resolvedExpected !== resolvedTarget;
}

function confirmOrDeny(
  request: TaintActionRequest,
  action: TaintActionKind,
  reason: string,
  trust: TrustLevel,
  sources: readonly TaintSourceKind[],
): TaintDecision {
  if (request.isSubagent) {
    return { kind: 'deny', code: 'subagent_cannot_ask', action, reason, trust, sources };
  }
  return { kind: 'confirm', action, reason, trust, sources };
}

function sensitiveReason(request: TaintActionRequest, siteMismatch: boolean): string {
  if (siteMismatch) {
    return 'Site mismatch detected; fresh owner confirmation is required before continuing.';
  }
  if (request.sensitiveCategory === 'payment') {
    return 'Payment and card actions always require fresh owner confirmation.';
  }
  return 'Passkey actions always require fresh owner confirmation.';
}

type OriginTaintTrackerOptions = {
  readonly now?: () => number;
  readonly db?: Database;
};

/**
 * Deterministic per-conversation sticky origin-taint state machine with optional SQLite persistence.
 *
 * Invariants:
 * - Observing any taint source flips the conversation to `tainted`; remembered `clean` grants stop counting immediately.
 * - Once tainted, outbound `send`, `sensitive_app`, `foreground_screen`, `schedule_create`, and protected
 *   self-instruction/memory/hook/shell-rc writes always require fresh owner confirmation.
 * - Plain `read` actions are NEVER upgraded to `instruction_write`.
 * - `clearTaint` is strictly owner-only (`caller === 'app'`) and permanently refused on `external_event` sessions.
 * - Child tasks and batched events monotonically inherit the weaker trust.
 * - When backed by a SQLite `Database`, taint state persists across service restarts.
 */
export class OriginTaintTracker {
  readonly #now: () => number;
  readonly #db: Database | undefined;
  readonly #states = new Map<number, MutableConversationState>();
  readonly #hydrated = new Set<number>();
  // Conversations whose SQLite row could not be read: their writes only raise the row's taint, never replace it.
  readonly #unhydrated = new Set<number>();
  #writeChain: Promise<void> = Promise.resolve();

  constructor(nowOrOptions: (() => number) | OriginTaintTrackerOptions = Date.now) {
    if (typeof nowOrOptions === 'function') {
      this.#now = nowOrOptions;
      this.#db = undefined;
    } else {
      this.#now = nowOrOptions.now ?? Date.now;
      this.#db = nowOrOptions.db;
    }
  }

  #ensure(conversationId: number): MutableConversationState {
    let state = this.#states.get(conversationId);
    if (!state) {
      state = {
        conversationId,
        origin: 'owner',
        trust: 'owner',
        taintedBy: new Set(),
        sources: [],
        cleanGrants: new Map(),
        taintedGrants: new Map(),
        taintGeneration: 0,
      };
      this.#states.set(conversationId, state);
    }
    return state;
  }

  #enqueuePersist(conversationId: number, deleted = false): void {
    const db = this.#db;
    if (!db) return;
    const snap = deleted ? undefined : this.snapshot(conversationId);
    const updatedAt = this.#now();
    // Unread, the row's origin set is unknown: a taint adds its tokens and `site:*` to it, so no restart before the row
    // reads again can find a lone same-site origin there and revive a clean grant.
    const onConflict = this.#unhydrated.has(conversationId)
      ? `tainted = MAX(lm_origin_taint.tainted, excluded.tainted),
            generation = MAX(lm_origin_taint.generation, excluded.generation),
            tainted_by_json = CASE WHEN excluded.tainted = 1 THEN (
              SELECT json_group_array(value) FROM (
                SELECT value FROM json_each(CASE WHEN json_valid(lm_origin_taint.tainted_by_json)
                  THEN lm_origin_taint.tainted_by_json ELSE '[]' END)
                UNION SELECT value FROM json_each(excluded.tainted_by_json)
                UNION SELECT 'site:*'))
              ELSE lm_origin_taint.tainted_by_json END,
            updated_at = excluded.updated_at`
      : `origin = excluded.origin,
            tainted = excluded.tainted,
            generation = excluded.generation,
            sources_json = excluded.sources_json,
            tainted_by_json = excluded.tainted_by_json,
            clean_scopes_json = excluded.clean_scopes_json,
            tainted_scopes_json = excluded.tainted_scopes_json,
            updated_at = excluded.updated_at`;
    this.#writeChain = this.#writeChain
      .then(async () => {
        await ensureOriginTaintSchema(db);
        if (!snap) {
          await db.run('DELETE FROM lm_origin_taint WHERE conversation = ?', conversationId);
          return;
        }
        await db.run(
          `INSERT INTO lm_origin_taint
            (conversation, origin, tainted, generation, sources_json, tainted_by_json, clean_scopes_json, tainted_scopes_json, updated_at)
           VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
           ON CONFLICT(conversation) DO UPDATE SET ${onConflict}`,
          snap.conversationId,
          snap.origin,
          snap.trust === 'tainted' ? 1 : 0,
          snap.taintGeneration,
          JSON.stringify(snap.sources),
          JSON.stringify([...snap.taintedBy]),
          JSON.stringify(snap.cleanGrants),
          JSON.stringify(snap.taintedGrants),
          updatedAt,
        );
      })
      .catch(() => undefined);
  }

  /** Waits for all queued SQLite taint writes to finish. */
  flush(): Promise<void> {
    return this.#writeChain;
  }

  /** Hydrates persisted taint state for `conversationId` from SQLite (monotonically merging if already touched in memory). */
  async hydrate(conversationId: number): Promise<ConversationTaintSnapshot> {
    const db = this.#db;
    if (!db || this.#hydrated.has(conversationId)) return this.snapshot(conversationId);
    await this.#writeChain;
    let row: PersistedTaintRow | undefined;
    try {
      await ensureOriginTaintSchema(db);
      row = await db.get<PersistedTaintRow>(
        'SELECT conversation, origin, tainted, generation, sources_json, tainted_by_json, clean_scopes_json, tainted_scopes_json FROM lm_origin_taint WHERE conversation = ?',
        conversationId,
      );
    } catch (error) {
      this.#unhydrated.add(conversationId);
      throw error;
    }
    this.#hydrated.add(conversationId);
    this.#unhydrated.delete(conversationId);
    if (!row) return this.snapshot(conversationId);

    const state = this.#ensure(conversationId);
    if (row.origin === 'external_event') state.origin = 'external_event';
    const rowSources = parsePersistedSources(row.sources_json);
    const rowTokens = parsePersistedTaintTokens(row.tainted_by_json);
    const rowClean = parsePersistedGrants(row.clean_scopes_json, 'clean');
    const rowTainted = parsePersistedGrants(row.tainted_scopes_json, 'tainted');

    if (row.tainted === 1) {
      state.trust = 'tainted';
      state.taintGeneration = Math.max(state.taintGeneration, Math.max(1, row.generation));
      if (state.sources.length === 0) state.sources = rowSources;
      else if (rowSources.length > 0) state.sources = [...rowSources, ...state.sources];
      for (const token of rowTokens) state.taintedBy.add(token);
      if (rowTokens.length === 0) {
        for (const record of rowSources) state.taintedBy.add(tokenOfPersistedSource(record));
      }
      if (row.origin === 'external_event') state.taintedBy.add('external_event');
    } else {
      state.taintGeneration = Math.max(state.taintGeneration, row.generation);
    }
    for (const grant of rowClean) {
      if (!state.cleanGrants.has(grant.scope)) state.cleanGrants.set(grant.scope, grant);
    }
    for (const grant of rowTainted) {
      if (!state.taintedGrants.has(grant.scope)) state.taintedGrants.set(grant.scope, grant);
    }
    return this.snapshot(conversationId);
  }

  /** Returns an immutable snapshot of a conversation's current taint state. */
  snapshot(conversationId: number): ConversationTaintSnapshot {
    const state = this.#ensure(conversationId);
    return {
      conversationId: state.conversationId,
      origin: state.origin,
      trust: state.trust,
      taintedBy: new Set(state.taintedBy),
      sources: state.sources.map((record) => ({ ...record })),
      cleanGrants: [...state.cleanGrants.values()].map((grant) => ({ ...grant })),
      taintedGrants: [...state.taintedGrants.values()].map((grant) => ({ ...grant })),
      taintGeneration: state.taintGeneration,
    };
  }

  /** Returns true when the conversation is currently tainted. */
  isTainted(conversationId: number): boolean {
    return this.#ensure(conversationId).trust === 'tainted';
  }

  /** Marks a conversation as triggered by an untrusted external event; it starts tainted and can never be untainted. */
  initExternalEvent(conversationId: number, detail: string): ConversationTaintSnapshot {
    const state = this.#ensure(conversationId);
    state.origin = 'external_event';
    if (state.trust !== 'tainted') {
      state.trust = 'tainted';
      state.taintGeneration += 1;
    }
    state.taintedBy.add('external_event');
    state.sources.push({
      source: 'external_event',
      detail: safeTaintDetail('external_event', detail),
      at: this.#now(),
    });
    this.#hydrated.add(conversationId);
    this.#enqueuePersist(conversationId);
    return this.snapshot(conversationId);
  }

  /** Records an observation of an untrusted source, adding its origin token and flipping trust to `tainted`. */
  observe(conversationId: number, source: TaintSourceKind, detail: string, tool?: string): ConversationTaintSnapshot {
    const state = this.#ensure(conversationId);
    if (state.trust === 'owner') {
      state.trust = 'tainted';
      state.taintGeneration += 1;
    }
    state.taintedBy.add(taintTokenForObservation(source, detail));
    state.sources.push({
      source,
      detail: safeTaintDetail(source, detail),
      at: this.#now(),
      ...(tool !== undefined ? { tool } : {}),
    });
    this.#enqueuePersist(conversationId);
    return this.snapshot(conversationId);
  }

  /**
   * Remembers an "Always allow" grant for `scope` under the conversation's current trust mode (`clean` vs `tainted`).
   * Clean grants stop counting automatically once the conversation becomes tainted.
   */
  rememberGrant(conversationId: number, scope: string): RememberedGrant {
    const state = this.#ensure(conversationId);
    const mode: GrantMode = state.trust === 'owner' ? 'clean' : 'tainted';
    const record: RememberedGrant = {
      scope,
      mode,
      grantedAt: this.#now(),
      generation: state.taintGeneration,
    };
    if (mode === 'clean') state.cleanGrants.set(scope, record);
    else state.taintedGrants.set(scope, record);
    this.#enqueuePersist(conversationId);
    return record;
  }

  /** Revokes one remembered grant scope (across both clean and tainted tables) or all grants for a conversation. */
  revokeGrant(conversationId: number, scope?: string): void {
    const state = this.#states.get(conversationId);
    if (!state) return;
    if (scope === undefined) {
      state.cleanGrants.clear();
      state.taintedGrants.clear();
    } else {
      state.cleanGrants.delete(scope);
      state.taintedGrants.delete(scope);
    }
    this.#enqueuePersist(conversationId);
  }

  /**
   * Checks whether a remembered "Always allow" grant for `scope` is currently active.
   * Clean grants stop counting when tainted unless `targetSite` is provided and `taintedBy` contains only `site:<targetSite>`.
   */
  hasActiveGrant(conversationId: number, scope: string, targetSite?: string): boolean {
    const state = this.#ensure(conversationId);
    if (state.trust === 'owner') return state.cleanGrants.has(scope);
    if (isSameOriginSet(state, targetSite) && state.cleanGrants.has(scope)) return true;
    const taintedGrant = state.taintedGrants.get(scope);
    return taintedGrant !== undefined && taintedGrant.generation === state.taintGeneration;
  }

  /** Deterministically evaluates whether an action may proceed or must ask the owner. */
  evaluate(conversationId: number, request: TaintActionRequest): TaintDecision {
    const state = this.#ensure(conversationId);
    const effectiveAction: TaintActionKind =
      request.action !== 'read' && request.targetPath !== undefined && isProtectedInstructionPath(request.targetPath)
        ? 'instruction_write'
        : request.action;

    if (effectiveAction === 'read') {
      return { kind: 'allow', reason: 'safe_read', trust: state.trust };
    }

    const sources = distinctSources(state.sources);
    const resolvedTarget = request.targetSite !== undefined ? registrableSiteOf(request.targetSite) : undefined;
    const siteMismatch = isSiteMismatchRequest(request, resolvedTarget);
    const sensitiveGate =
      siteMismatch || request.sensitiveCategory === 'payment' || request.sensitiveCategory === 'passkey';
    if (sensitiveGate) {
      return confirmOrDeny(request, effectiveAction, sensitiveReason(request, siteMismatch), state.trust, sources);
    }

    if (state.trust === 'owner') {
      if (request.scope !== undefined && state.cleanGrants.has(request.scope)) {
        return { kind: 'allow', reason: 'remembered_clean_grant', trust: 'owner' };
      }
      return { kind: 'allow', reason: 'owner_clean', trust: 'owner' };
    }

    if (!NEVER_SAME_ORIGIN_ACTIONS.has(effectiveAction) && isSameOriginSet(state, request.targetSite)) {
      if (request.scope !== undefined && state.cleanGrants.has(request.scope)) {
        return { kind: 'allow', reason: 'remembered_clean_grant', trust: 'tainted' };
      }
      const taintedGrant = request.scope !== undefined ? state.taintedGrants.get(request.scope) : undefined;
      if (taintedGrant !== undefined && taintedGrant.generation === state.taintGeneration) {
        return { kind: 'allow', reason: 'remembered_tainted_grant', trust: 'tainted' };
      }
      // The site that tainted the chat can ask it to send or act in a sensitive app: that needs a grant the person gave.
      if (!GRANT_REQUIRED_SAME_ORIGIN.has(effectiveAction)) {
        return { kind: 'allow', reason: 'same_origin_clean', trust: 'tainted' };
      }
    }

    if (CONFIRM_WHEN_TAINTED.has(effectiveAction)) {
      return confirmOrDeny(
        request,
        effectiveAction,
        actionReason(effectiveAction, request.targetPath),
        'tainted',
        sources,
      );
    }

    if (request.scope !== undefined) {
      const taintedGrant = state.taintedGrants.get(request.scope);
      if (taintedGrant !== undefined && taintedGrant.generation === state.taintGeneration) {
        return { kind: 'allow', reason: 'remembered_tainted_grant', trust: 'tainted' };
      }
      return confirmOrDeny(
        request,
        effectiveAction,
        actionReason(effectiveAction, request.targetPath),
        'tainted',
        sources,
      );
    }

    return { kind: 'allow', reason: 'owner_clean', trust: 'tainted' };
  }

  /**
   * Owner-only taint reset. Never exposed as an agent tool.
   * Refuses non-`app` callers and permanently refuses sessions triggered from `external_event`.
   */
  clearTaint(conversationId: number, caller: Caller | undefined): ConversationTaintSnapshot {
    if (caller !== 'app') {
      throw new HostError('refused', 'Only the person, in the Lumen app, can clear taint.');
    }
    const state = this.#ensure(conversationId);
    if (state.origin === 'external_event') {
      throw new HostError('refused', 'Sessions started from untrusted external events cannot clear taint.');
    }
    state.trust = 'owner';
    state.taintedBy.clear();
    state.sources = [];
    state.taintedGrants.clear();
    state.taintGeneration += 1;
    this.#enqueuePersist(conversationId);
    return this.snapshot(conversationId);
  }

  /**
   * Monotonically propagates trust from parent conversation to a spawned child task/conversation.
   * Child inherits the weaker trust, origin, origin-set taint tokens, and taint sources, never widening grants.
   */
  inheritToChild(parentConversationId: number, childConversationId: number): ConversationTaintSnapshot {
    const parent = this.#ensure(parentConversationId);
    const child = this.#ensure(childConversationId);
    if (parent.origin === 'external_event') {
      child.origin = 'external_event';
    }
    if (parent.trust === 'tainted') {
      if (child.trust !== 'tainted') {
        child.trust = 'tainted';
        child.taintGeneration += 1;
      }
      for (const token of parent.taintedBy) child.taintedBy.add(token);
      for (const record of parent.sources) child.sources.push({ ...record });
    }
    this.#enqueuePersist(childConversationId);
    return this.snapshot(childConversationId);
  }

  /** Applies a batch of events to a conversation, monotonically taking the weakest trust. */
  applyBatch(conversationId: number, events: readonly BatchTrustEvent[]): ConversationTaintSnapshot {
    const merged = mergeBatchTrust(events);
    if (merged.trust === 'tainted') {
      const state = this.#ensure(conversationId);
      if (state.trust !== 'tainted') {
        state.trust = 'tainted';
        state.taintGeneration += 1;
      }
      for (const record of merged.sources) {
        state.taintedBy.add(taintTokenForObservation(record.source, record.detail));
        state.sources.push({ ...record, detail: safeTaintDetail(record.source, record.detail) });
      }
      this.#enqueuePersist(conversationId);
    }
    return this.snapshot(conversationId);
  }

  /** Drops tracked state when a conversation is closed or disposed. */
  delete(conversationId: number): void {
    this.#states.delete(conversationId);
    this.#hydrated.delete(conversationId);
    this.#unhydrated.delete(conversationId);
    this.#enqueuePersist(conversationId, true);
  }
}

const trackersByDb = new WeakMap<Database, OriginTaintTracker>();

/** Shared per-workspace persistent `OriginTaintTracker` instance bound to `db`. */
export function originTaintFor(db: Database, now: () => number = Date.now): OriginTaintTracker {
  let tracker = trackersByDb.get(db);
  if (!tracker) {
    tracker = new OriginTaintTracker({ db, now });
    trackersByDb.set(db, tracker);
  }
  return tracker;
}

/** Hydrates and observes an untrusted tool source on `db`'s shared sticky taint tracker, flushing to SQLite. */
export async function observeConversationTaint(
  db: Database,
  conversationId: number,
  source: TaintSourceKind,
  detail: string,
  tool?: string,
): Promise<ConversationTaintSnapshot> {
  const tracker = originTaintFor(db);
  // An unreadable row must not drop the taint: it is kept in memory and only ever raised in SQLite.
  await tracker.hydrate(conversationId).catch(() => undefined);
  const snap = tracker.observe(conversationId, source, detail, tool);
  await tracker.flush();
  return snap;
}

/** Whether a tool result says the tool refused before reaching anything outside (so it carries nothing to taint). */
export const refusedLocally = (details: Json | undefined): boolean =>
  typeof details === 'object' && details !== null && 'localRefusal' in details && details.localRefusal === true;

/** Taints `conversationId` for a call of `tool` that may have read untrusted content, by the site or app it reached. */
export async function observeToolTaint(
  db: Database,
  conversationId: number,
  tool: string,
  args: NonNullable<ToolTaintOptions['args']>,
): Promise<void> {
  const source = taintSourceForTool(tool, { args });
  if (!source) return;
  const named = [args.url, args.app, args.server].find((value) => typeof value === 'string');
  const detail = typeof named === 'string' ? named : tool;
  await observeConversationTaint(db, conversationId, source, detail, tool).catch(() => undefined);
}

/** Wraps `OriginTaintTracker.clearTaint` with Lumen's canonical `personOnly` host-op guard. */
export function createClearTaintOp(tracker: OriginTaintTracker) {
  return personOnly(async (args, ctx) => {
    const conversation = args.conversation;
    if (typeof conversation !== 'number' || !Number.isInteger(conversation) || conversation <= 0) {
      throw new HostError('invalid', 'conversation must be a positive integer');
    }
    await tracker.hydrate(conversation);
    const state = tracker.clearTaint(conversation, ctx.caller);
    await tracker.flush();
    return { state: { ...state, taintedBy: [...state.taintedBy] } };
  });
}
