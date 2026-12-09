import type { Database } from '../contracts/sql.ts';

export const STICKY_SENSITIVE_MS = 10 * 60_000;
export const DEFAULT_SECRET_TTL_MS = 12 * 60 * 60_000;
export const ONE_TIME_SECRET_TTL_MS = 5 * 60_000;
export const REDACTED_SECRET = '[redacted secret]';

const MAX_SECRETS_PER_CONVERSATION = 200;
const MIN_SECRET_LENGTH = 3;
const SHORT_SECRET_MAX_LENGTH = 5;

export type SecretKind = 'password' | 'card' | 'cvv' | 'pin' | 'otp' | 'api_key' | 'token' | 'generic';

type RegisterSecretOptions = {
  readonly kind: SecretKind;
  readonly origin?: string;
  readonly scope?: string;
  readonly ttlMs?: number;
  /** Whether registering pauses screenshots (default true): a value the person typed or a page showed may be on screen. */
  readonly latch?: boolean;
};

type ScrubOptions = {
  readonly scope?: string;
  /** Whether a match here is a fresh exposure that pauses screenshots (default true); a history replay is not. */
  readonly armLatch?: boolean;
};

/** Why screenshots are paused: a card or a live secret showed up, or the person entered a secret of this kind. */
type LatchReason = 'payment_card' | 'secret_exposure' | `secret:${SecretKind}`;

type ScrubResult = {
  readonly text: string;
  readonly redacted: boolean;
  readonly matches: number;
};

type ScrubbableJson =
  | null
  | boolean
  | number
  | string
  | readonly ScrubbableJson[]
  | { readonly [key: string]: ScrubbableJson };

type ScrubbablePart = {
  readonly type: string;
  readonly text?: string;
  readonly thinking?: string;
  readonly thinkingSignature?: string;
  readonly redacted?: boolean;
  readonly arguments?: { readonly [key: string]: ScrubbableJson };
};

type ScrubbableMessage = {
  readonly role: string;
  readonly content: string | readonly ScrubbablePart[];
  readonly errorMessage?: string;
  readonly details?: ScrubbableJson;
  readonly sections?: Readonly<Record<string, string | null>>;
};

type CompiledMatcher = {
  readonly rank: number;
  readonly regex: RegExp;
};

type RegisteredSecret = {
  readonly key: string;
  readonly kind: SecretKind;
  readonly origin?: string;
  readonly scope: string;
  readonly registeredAt: number;
  readonly expiresAt: number;
  readonly matchers: readonly CompiledMatcher[];
  /** The longest text any of its matchers can match. */
  readonly span: number;
};

type SensitiveLatch = {
  readonly scope: string;
  readonly activatedAt: number;
  expiresAt: number;
  readonly reasons: Set<LatchReason>;
};

// No fixed digit cap: a long row of numbers before a card never splits the card across two regex matches;
// `cardWindows` already caps every window at 19 digits.
const CARD_CANDIDATE_RE = /(?<![0-9A-Za-z])(?:\d[\s.-]?){11,}\d(?![0-9A-Za-z])/g;
/** The longest card text: 19 digits, each pair split by one separator. */
const CARD_SPAN = 37;
const ISO_DATE_RE = /(?:19|20)\d{2}[-.](?:0[1-9]|1[0-2])[-.](?:0[1-9]|[12]\d|3[01])/;
const SINGLE_SEP_8X8_RE = /^\d{8}[\s-]\d{8}$/;
const DIGIT_GROUP_RE = /\d+/g;
const IPV4_QUAD_RE = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/;
const CARD_NETWORK_PREFIX_RE = /^(?:[2-6]|8[12]|9792)/;
const REGEX_META_RE = /[.*+?^${}()|[\]\\]/g;
const PERCENT_ESCAPE_RE = /%([0-9A-F])([0-9A-F])/g;

/** Strictly linear backwards scan for trailing digit/separator chars (bounded to CARD_SPAN, matching `[\d\s.-]`). */
function trailingCardRunLength(text: string): number {
  let i = text.length;
  const floor = Math.max(0, text.length - CARD_SPAN);
  while (i > floor) {
    const c = text.charCodeAt(i - 1);
    const isCardChar = (c >= 48 && c <= 57) || c === 45 || c === 46 || /\s/.test(text[i - 1]!);
    if (!isCardChar) break;
    i--;
  }
  return text.length - i;
}

function escapeRegex(value: string): string {
  return value.replace(REGEX_META_RE, '\\$&');
}

const hexCase = (digit: string) => (/[A-F]/.test(digit) ? `[${digit}${digit.toLowerCase()}]` : digit);

/** Escapes `variant` for a regex whose `%XX` escapes match either hex case, without folding the secret's own letters. */
function variantPattern(variant: string): string {
  return escapeRegex(variant).replace(
    PERCENT_ESCAPE_RE,
    (_, hi: string, lo: string) => `%${hexCase(hi)}${hexCase(lo)}`,
  );
}

/** Validates a 12–19 digit payment card number using the Luhn checksum (stripping `[\s.-]` separators). */
export function luhnCheck(raw: string): boolean {
  const digits = raw.replace(/[\s.-]/g, '');
  if (!/^\d{12,19}$/.test(digits)) return false;
  if (/^0+$/.test(digits)) return false;
  let sum = 0;
  let doubleNext = false;
  for (let i = digits.length - 1; i >= 0; i--) {
    let n = digits.charCodeAt(i) - 48;
    if (doubleNext) {
      n *= 2;
      if (n > 9) n -= 9;
    }
    sum += n;
    doubleNext = !doubleNext;
  }
  return sum % 10 === 0;
}

function isIpv4Address(candidate: string): boolean {
  const match = IPV4_QUAD_RE.exec(candidate);
  if (!match) return false;
  return [match[1], match[2], match[3], match[4]].every((part) => Number(part) <= 255);
}

function isLikelyPaymentCard(candidate: string): boolean {
  if (isIpv4Address(candidate)) return false;
  // ISO calendar dates (e.g. `2026-12-06 2026-12-08`) are never payment cards; an adjacent card still matches its own window.
  if (ISO_DATE_RE.test(candidate)) return false;
  const digits = candidate.replace(/[\s.-]/g, '');
  if (digits.length < 12 || digits.length > 19) return false;
  if (!CARD_NETWORK_PREFIX_RE.test(digits)) return false;
  // A single separator is only a card for an exact 8+8 split (`41111111-11111111`), never a decimal or `YYYYMMDD-HHMMSS` stamp.
  if (candidate.length - digits.length === 1 && !SINGLE_SEP_8X8_RE.test(candidate)) return false;
  return luhnCheck(digits);
}

type Range = readonly [number, number];

/** Sorted, overlapping or touching ranges joined. */
function mergeRanges(ranges: readonly Range[]): Range[] {
  const sorted = [...ranges].sort((a, b) => a[0] - b[0]);
  const out: [number, number][] = [];
  for (const [start, end] of sorted) {
    const last = out.at(-1);
    if (last && start <= last[1]) last[1] = Math.max(last[1], end);
    else out.push([start, end]);
  }
  return out;
}

/**
 * Character ranges of every payment card inside a `CARD_CANDIDATE_RE` match: the union of all windows of whole digit
 * groups that read as a card, so a card stays caught whatever quantity, year, date, expiry or CVV sits next to it.
 */
function cardWindows(candidate: string): Range[] {
  const groups = [...candidate.matchAll(DIGIT_GROUP_RE)].map((m): Range => [m.index, m.index + m[0].length]);
  const windows: Range[] = [];
  for (let i = 0; i < groups.length; i++) {
    let digits = 0;
    for (let j = i; j < groups.length; j++) {
      digits += groups[j]![1] - groups[j]![0];
      if (digits > 19) break;
      const range: Range = [groups[i]![0], groups[j]![1]];
      if (digits >= 12 && isLikelyPaymentCard(candidate.slice(range[0], range[1]))) windows.push(range);
    }
  }
  return mergeRanges(windows);
}

/** Card ranges in `text`, as `scrubText` redacts them. */
function cardRanges(text: string): Range[] {
  const out: Range[] = [];
  for (const m of text.matchAll(CARD_CANDIDATE_RE)) {
    for (const [start, end] of cardWindows(m[0])) out.push([m.index + start, m.index + end]);
  }
  return out;
}

function buildEncodingVariants(secret: string): readonly string[] {
  const seen = new Set<string>();
  const add = (value: string) => {
    if (value.length >= MIN_SECRET_LENGTH) seen.add(value);
  };
  add(secret);
  const urlEncoded = encodeURIComponent(secret);
  add(urlEncoded);
  if (urlEncoded.includes('%20')) add(urlEncoded.replaceAll('%20', '+'));
  const b64 = Buffer.from(secret, 'utf8').toString('base64');
  const b64Unpadded = b64.replace(/=+$/, '');
  const b64UrlPadded = b64.replaceAll('+', '-').replaceAll('/', '_');
  const b64UrlUnpadded = b64Unpadded.replaceAll('+', '-').replaceAll('/', '_');
  add(b64);
  add(b64Unpadded);
  add(b64UrlPadded);
  add(b64UrlUnpadded);
  return [...seen].sort((a, b) => b.length - a.length);
}

function compileMatchers(secret: string) {
  const out: CompiledMatcher[] = [];
  const isShort = secret.length <= SHORT_SECRET_MAX_LENGTH;
  const variants = buildEncodingVariants(secret);

  for (const variant of variants) {
    const escaped = variantPattern(variant);
    if (variant.length <= SHORT_SECRET_MAX_LENGTH) {
      const boundary = variant === secret ? 'A-Za-z0-9' : 'A-Za-z0-9+/_-';
      out.push({
        rank: variant.length,
        regex: new RegExp(`(?<![${boundary}])${escaped}(?![${boundary}])`, 'g'),
      });
    } else if (isShort) {
      // Short-secret encoded variants (e.g. 4-char PIN -> 8-char base64 `NDgyOQ==`): keep non-base64 boundary without blocking `key=value`.
      out.push({
        rank: variant.length,
        regex: new RegExp(`(?<![A-Za-z0-9+/_-])${escaped}(?![A-Za-z0-9+/_-])`, 'g'),
      });
    } else {
      out.push({
        rank: variant.length,
        regex: new RegExp(escaped, 'g'),
      });
    }
  }

  let span = Math.max(0, ...variants.map((variant) => variant.length));
  const digitsOnly = secret.replace(/[\s.-]/g, '');
  if (/^\d{12,19}$/.test(digitsOnly)) {
    const separated = digitsOnly.split('').join('[\\s.-]?');
    out.push({
      rank: digitsOnly.length + 100,
      regex: new RegExp(`(?<![0-9A-Za-z])${separated}(?![0-9A-Za-z])`, 'g'),
    });
    span = Math.max(span, digitsOnly.length * 2 - 1);
  }

  return { matchers: out.sort((a, b) => b.rank - a.rank), span };
}

function defaultTtlFor(kind: SecretKind): number {
  return kind === 'otp' ? ONE_TIME_SECRET_TTL_MS : DEFAULT_SECRET_TTL_MS;
}

type ScrubPartsResult<P extends ScrubbablePart> = {
  readonly parts: readonly P[];
  readonly changed: boolean;
};

type ScrubSectionsResult = {
  readonly sections: Readonly<Record<string, string | null>>;
  readonly changed: boolean;
};

function scrubParts<P extends ScrubbablePart>(
  parts: readonly P[],
  scrubFn: (value: string) => ScrubResult,
  scrubJsonFn: (value: ScrubbableJson) => ScrubbableJson,
): ScrubPartsResult<P> {
  let changed = false;
  const next = parts.map((part): P => {
    if (part.type === 'text' && typeof part.text === 'string') {
      const res = scrubFn(part.text);
      if (res.redacted) {
        changed = true;
        return { ...part, text: res.text };
      }
      return part;
    }
    if (part.type === 'thinking' && typeof part.thinking === 'string') {
      // A provider-signed (or provider-redacted) block must go back byte for byte, or every retry is refused.
      if (part.thinkingSignature || part.redacted) return part;
      const res = scrubFn(part.thinking);
      if (res.redacted) {
        changed = true;
        return { ...part, thinking: res.text };
      }
      return part;
    }
    if (part.type === 'toolCall' && part.arguments && typeof part.arguments === 'object') {
      const scrubbedArgs = scrubJsonFn(part.arguments);
      if (
        scrubbedArgs !== part.arguments &&
        scrubbedArgs &&
        typeof scrubbedArgs === 'object' &&
        !Array.isArray(scrubbedArgs)
      ) {
        changed = true;
        return { ...part, arguments: scrubbedArgs };
      }
      return part;
    }
    return part;
  });
  return { parts: changed ? next : parts, changed };
}

function scrubSections(
  sections: Readonly<Record<string, string | null>>,
  scrubFn: (value: string) => ScrubResult,
): ScrubSectionsResult {
  let changed = false;
  const next: Record<string, string | null> = {};
  for (const [key, value] of Object.entries(sections)) {
    if (typeof value !== 'string') {
      next[key] = value;
      continue;
    }
    const res = scrubFn(value);
    if (res.redacted) changed = true;
    next[key] = res.text;
  }
  return { sections: changed ? next : sections, changed };
}

/**
 * Pure, per-conversation secret output scrubber with:
 * - Short-secret (3–5 char CVV/PIN/OTP) strict boundary scrubbing (never skipped)
 * - >=6 char 5-encoding scrubbing (raw, URL-encoded, base64, unpadded base64, base64url)
 * - Automatic 12–19 digit payment card Luhn scrubbing with optional `[\s.-]?` separators
 * - 10-minute sticky sensitive latch per `(conversationId, scope)`, armed by a fresh exposure only (never a replay)
 * - Retroactive in-memory message history scrubbing.
 */
export class SecretScrubber {
  readonly #now: () => number;
  readonly #secrets = new Map<number, Map<string, RegisteredSecret>>();
  readonly #latches = new Map<number, Map<string, SensitiveLatch>>();

  constructor(now: () => number = Date.now) {
    this.#now = now;
  }

  #pruneSecrets(conversationId: number, now: number): Map<string, RegisteredSecret> | undefined {
    const bucket = this.#secrets.get(conversationId);
    if (!bucket) return undefined;
    for (const [key, entry] of bucket) {
      if (entry.expiresAt <= now) bucket.delete(key);
    }
    if (bucket.size === 0) {
      this.#secrets.delete(conversationId);
      return undefined;
    }
    return bucket;
  }

  #pruneLatches(conversationId: number, now: number): Map<string, SensitiveLatch> | undefined {
    const bucket = this.#latches.get(conversationId);
    if (!bucket) return undefined;
    for (const [scope, latch] of bucket) {
      if (latch.expiresAt <= now) bucket.delete(scope);
    }
    if (bucket.size === 0) {
      this.#latches.delete(conversationId);
      return undefined;
    }
    return bucket;
  }

  /** Registers a live session secret for `conversationId` and, unless `latch: false`, activates the sticky latch. */
  register(conversationId: number, secret: string, options: RegisterSecretOptions): void {
    if (secret.length < MIN_SECRET_LENGTH) return;
    const now = this.#now();
    const scope = options.scope ?? options.origin ?? 'default';
    let bucket = this.#pruneSecrets(conversationId, now);
    if (!bucket) {
      bucket = new Map();
      this.#secrets.set(conversationId, bucket);
    }
    const ttl = options.ttlMs ?? defaultTtlFor(options.kind);
    const key = `${options.kind}\u0000${secret}`;
    bucket.delete(key);
    bucket.set(key, {
      key,
      kind: options.kind,
      ...(options.origin !== undefined ? { origin: options.origin } : {}),
      scope,
      registeredAt: now,
      expiresAt: now + Math.max(1, ttl),
      ...compileMatchers(secret),
    });
    while (bucket.size > MAX_SECRETS_PER_CONVERSATION) {
      const oldest = bucket.keys().next().value;
      if (oldest === undefined) break;
      bucket.delete(oldest);
    }
    if (options.latch !== false) this.#activateLatch(conversationId, scope, `secret:${options.kind}`);
  }

  /** Activates or extends the 10-minute sticky sensitive latch for `(conversationId, scope)`. */
  #activateLatch(conversationId: number, scope: string, reason: LatchReason): void {
    const now = this.#now();
    let bucket = this.#pruneLatches(conversationId, now);
    if (!bucket) {
      bucket = new Map();
      this.#latches.set(conversationId, bucket);
    }
    const expiresAt = now + STICKY_SENSITIVE_MS;
    const existing = bucket.get(scope);
    if (existing) {
      existing.expiresAt = Math.max(existing.expiresAt, expiresAt);
      existing.reasons.add(reason);
    } else {
      bucket.set(scope, { scope, activatedAt: now, expiresAt, reasons: new Set([reason]) });
    }
  }

  /** Returns true when a sticky sensitive latch is currently active for `conversationId` (and optional `scope`). */
  isSensitiveLatchActive(conversationId: number, scope?: string): boolean {
    const bucket = this.#pruneLatches(conversationId, this.#now());
    if (!bucket) return false;
    return scope !== undefined ? bucket.has(scope) : bucket.size > 0;
  }

  /**
   * Scrubs all registered live secrets (3–5 char boundary + >=6 char 5-encoding) and Luhn payment cards from `text`.
   * A match arms the screenshot latch unless `armLatch: false` (text the chat has already seen, replayed).
   */
  scrubText(conversationId: number, text: string, options: ScrubOptions = {}): ScrubResult {
    if (!text) return { text, redacted: false, matches: 0 };
    const bucket = this.#pruneSecrets(conversationId, this.#now());
    let out = text;
    let matches = 0;

    for (const matcher of this.#matchers(bucket)) {
      matcher.regex.lastIndex = 0;
      out = out.replace(matcher.regex, () => {
        matches += 1;
        return REDACTED_SECRET;
      });
    }
    const secretMatches = matches;

    CARD_CANDIDATE_RE.lastIndex = 0;
    out = out.replace(CARD_CANDIDATE_RE, (candidate) => {
      const windows = cardWindows(candidate);
      if (windows.length === 0) return candidate;
      matches += windows.length;
      let redacted = '';
      let cursor = 0;
      for (const [start, end] of windows) {
        redacted += `${candidate.slice(cursor, start)}${REDACTED_SECRET}`;
        cursor = end;
      }
      return redacted + candidate.slice(cursor);
    });
    if (options.armLatch !== false) {
      if (matches > secretMatches) this.#activateLatch(conversationId, options.scope ?? 'payment', 'payment_card');
      if (secretMatches > 0) this.#activateLatch(conversationId, options.scope ?? 'default', 'secret_exposure');
    }

    return { text: out, redacted: matches > 0, matches };
  }

  #matchers(bucket: Map<string, RegisteredSecret> | undefined): CompiledMatcher[] {
    return bucket ? [...bucket.values()].flatMap((entry) => entry.matchers).sort((a, b) => b.rank - a.rank) : [];
  }

  /** Explicitly arms the sensitive screenshot latch for `conversationId` (e.g. when terminal redaction hits a bound secret). */
  armLatch(conversationId: number, scope: string, reason: LatchReason): void {
    this.#activateLatch(conversationId, scope, reason);
  }

  /**
   * Where a stream may cut `text` so that what comes before is final: short of the end by the longest secret this chat
   * has registered and by the trailing digits a card could still grow from, and never inside a card or secret the
   * buffer already holds whole.
   */
  safeCut(conversationId: number, text: string): number {
    const bucket = this.#pruneSecrets(conversationId, this.#now());
    const secretHold = Math.max(0, ...[...(bucket?.values() ?? [])].map((s) => s.span + 1));
    const cardHold = Math.min(trailingCardRunLength(text), CARD_SPAN);
    let cut = text.length - Math.max(secretHold, cardHold);
    if (cut <= 0) return 0;
    const ranges: Range[] = cardRanges(text);
    for (const matcher of this.#matchers(bucket)) {
      for (const m of text.matchAll(matcher.regex)) ranges.push([m.index, m.index + m[0].length]);
    }
    for (const [start, end] of mergeRanges(ranges).reverse()) {
      if (start < cut && cut < end) cut = start;
    }
    return cut;
  }

  /** Convenience wrapper returning only the scrubbed string. */
  scrub(conversationId: number, text: string, options?: ScrubOptions): string {
    return this.scrubText(conversationId, text, options).text;
  }

  /**
   * Recursively scrubs string leaves in a JSON value, and integer leaves that are a payment card or a registered
   * secret, preserving references when clean.
   */
  scrubJson<T extends ScrubbableJson>(conversationId: number, value: T, options?: ScrubOptions): T {
    // SAFETY: Only secret-bearing leaves are replaced; every other value keeps the caller's JSON subtype `T`.
    return this.#scrubJsonValue(conversationId, value, options) as T;
  }

  #scrubJsonValue(conversationId: number, value: ScrubbableJson, options?: ScrubOptions): ScrubbableJson {
    if (typeof value === 'string') return this.scrub(conversationId, value, options);
    if (typeof value === 'number') {
      if (!Number.isInteger(value) || value < 0) return value;
      // An unsafe 16-19 digit card integer (> MAX_SAFE_INTEGER) has already lost low-bit precision in IEEE-754 so Luhn
      // cannot be trusted: redact conservatively if it looks like a 16-19 digit card prefix.
      if (!Number.isSafeInteger(value) && value < 1e19) {
        const raw = BigInt(value).toString();
        if (/^\d{16,19}$/.test(raw) && CARD_NETWORK_PREFIX_RE.test(raw)) {
          if (options?.armLatch !== false)
            this.#activateLatch(conversationId, options?.scope ?? 'payment', 'payment_card');
          return REDACTED_SECRET;
        }
      }
      return this.scrubText(conversationId, String(value), options).redacted ? REDACTED_SECRET : value;
    }
    if (value === null || typeof value !== 'object') return value;
    if (Array.isArray(value)) {
      let changed = false;
      const next = value.map((item) => {
        const scrubbed = this.#scrubJsonValue(conversationId, item, options);
        if (scrubbed !== item) changed = true;
        return scrubbed;
      });
      return changed ? next : value;
    }
    let changed = false;
    const next: Record<string, ScrubbableJson> = {};
    for (const [key, item] of Object.entries(value)) {
      const scrubbed = item === undefined ? item : this.#scrubJsonValue(conversationId, item, options);
      if (scrubbed !== item) changed = true;
      if (scrubbed !== undefined) next[key] = scrubbed;
    }
    return changed ? next : value;
  }

  /**
   * Retroactively scrubs live secrets and Luhn payment cards from prior in-memory conversation messages
   * (such as `engine.sent` history and tool results), preserving references when no message changes. History is a
   * replay, not a fresh exposure: it never arms the screenshot latch, so an old number never pauses screenshots again.
   */
  retroactiveScrubMessages<M extends ScrubbableMessage>(conversationId: number, messages: readonly M[]): readonly M[] {
    if (messages.length === 0) return messages;
    const opts = { armLatch: false };
    const scrubFn = (value: string) => this.scrubText(conversationId, value, opts);
    const scrubJsonFn = (value: ScrubbableJson) => this.scrubJson(conversationId, value, opts);
    let anyChanged = false;
    const next = messages.map((msg): M => {
      let changed = false;
      let content = msg.content;
      if (typeof msg.content === 'string') {
        const res = scrubFn(msg.content);
        if (res.redacted) {
          content = res.text;
          changed = true;
        }
      } else if (Array.isArray(msg.content)) {
        const res = scrubParts(msg.content, scrubFn, scrubJsonFn);
        if (res.changed) {
          content = res.parts;
          changed = true;
        }
      }
      let errorMessage = msg.errorMessage;
      if (typeof msg.errorMessage === 'string') {
        const res = scrubFn(msg.errorMessage);
        if (res.redacted) {
          errorMessage = res.text;
          changed = true;
        }
      }
      let sections = msg.sections;
      if (msg.sections) {
        const res = scrubSections(msg.sections, scrubFn);
        if (res.changed) {
          sections = res.sections;
          changed = true;
        }
      }
      let details = msg.details;
      if (details !== undefined) {
        details = scrubJsonFn(details);
        if (details !== msg.details) changed = true;
      }
      if (!changed) return msg;
      anyChanged = true;
      // SAFETY: Replacing scrubbed text fields preserves the caller's exact message shape `M`.
      return {
        ...msg,
        content,
        ...(errorMessage !== undefined ? { errorMessage } : {}),
        ...(sections !== undefined ? { sections } : {}),
        ...(details !== undefined ? { details } : {}),
      } as M;
    });
    return anyChanged ? next : messages;
  }

  /** Clears all live secrets and sticky latches for `conversationId`. */
  clearConversation(conversationId: number): void {
    this.#secrets.delete(conversationId);
    this.#latches.delete(conversationId);
  }
}

/**
 * A scrubber for text that arrives in chunks: each `push` returns only text no later chunk can turn into part of a
 * card or secret, scrubbed; `flush` returns the scrubbed rest once the stream ends.
 */
export function createStreamingScrubber(scrubber: SecretScrubber, conversationId: number, options: ScrubOptions = {}) {
  let pending = '';
  return {
    push(chunk: string) {
      pending += chunk;
      const cut = scrubber.safeCut(conversationId, pending);
      if (cut === 0) return '';
      const ready = pending.slice(0, cut);
      pending = pending.slice(cut);
      return scrubber.scrub(conversationId, ready, options);
    },
    flush() {
      const rest = pending;
      pending = '';
      return scrubber.scrub(conversationId, rest, options);
    },
  };
}

const scrubbersByDb = new WeakMap<Database, SecretScrubber>();

/** Shared per-workspace `SecretScrubber` instance bound to `db`. */
export function secretScrubberFor(db: Database, now: () => number = Date.now): SecretScrubber {
  let scrubber = scrubbersByDb.get(db);
  if (!scrubber) {
    scrubber = new SecretScrubber(now);
    scrubbersByDb.set(db, scrubber);
  }
  return scrubber;
}
