function normalizeModifierToken(raw: string): string {
  return raw
    .trim()
    .toLowerCase()
    .replace(/\s+/g, '')
    .replace(/^(command|meta|super_l|super_r|super|win)$/, 'cmd')
    .replace(/^(option|alt_l|alt_r)$/, 'alt')
    .replace(/^(control_l|control_r|control)$/, 'ctrl')
    .replace(/^(shift_l|shift_r)$/, 'shift');
}

function splitChordParts(raw: string): { readonly modParts: readonly string[]; readonly keyRaw: string } | undefined {
  if (raw === ' ') return { modParts: [], keyRaw: 'space' };
  const compact = raw.replace(/\s+/g, '');
  if (!compact) return undefined;
  if (compact === '+') return { modParts: [], keyRaw: '+' };
  if (compact.endsWith('++')) {
    const prefix = compact.slice(0, -2);
    return { modParts: prefix ? prefix.split('+').filter(Boolean) : [], keyRaw: '+' };
  }
  const parts = compact.split('+');
  const keyRaw = parts.pop()!;
  return { modParts: parts, keyRaw };
}

/** Combines a key (which may already contain modifiers) with an explicit `modifiers` list without duplicating modifiers. */
export function combineKeyChord(key: string, modifiers?: readonly string[]): string {
  const base = key === ' ' ? 'space' : key.trim();
  if (!modifiers || modifiers.length === 0) return base;
  const normalizedMods = [...new Set(modifiers.map(normalizeModifierToken).filter((m) => m.length > 0))];
  if (!base) return normalizedMods.join('+');
  const split = splitChordParts(base);
  const existingMods = new Set((split?.modParts ?? []).map(normalizeModifierToken));
  const extraMods = normalizedMods.filter((m) => !existingMods.has(m));
  return extraMods.length > 0 ? `${extraMods.join('+')}+${base}` : base;
}

/** Normalizes an app identifier (bundle ID or display name) consistently across grants, stops, and foreground state. */
export function normalizeAppId(raw: string): string {
  return raw.trim().toLowerCase();
}

type AppIdentityLike = {
  readonly targetApp?: string;
  readonly bundleId?: string;
  readonly displayName?: string;
};

/** Returns true when `query` matches `candidate`'s `targetApp`, `bundleId`, or `displayName` (or wildcard `'*'`). */
export function matchesAppIdentifier(candidate: AppIdentityLike, query: string): boolean {
  const normQuery = normalizeAppId(query);
  if (!normQuery) return false;
  if (normQuery === '*') return true;
  if (candidate.targetApp && normalizeAppId(candidate.targetApp) === normQuery) return true;
  if (candidate.bundleId && normalizeAppId(candidate.bundleId) === normQuery) return true;
  if (candidate.displayName && normalizeAppId(candidate.displayName) === normQuery) return true;
  return false;
}

function isHiddenControlCodePoint(cp: number): boolean {
  if (cp <= 0x1f || (cp >= 0x7f && cp <= 0x9f)) return true;
  if (cp === 0xad || cp === 0x034f || cp === 0x061c || cp === 0x115f || cp === 0x1160) return true;
  if (cp === 0x17b4 || cp === 0x17b5 || (cp >= 0x180b && cp <= 0x180f)) return true;
  if ((cp >= 0x200b && cp <= 0x200f) || (cp >= 0x202a && cp <= 0x202e) || (cp >= 0x2060 && cp <= 0x206f)) return true;
  if (cp === 0x3164 || (cp >= 0xfe00 && cp <= 0xfe0f) || cp === 0xfeff || cp === 0xffa0) return true;
  return cp >= 0xe0000 && cp <= 0xe007f;
}

/** Strips hidden/bidi control characters and truncates untrusted app labels. */
export const plain = (text: string, max = 80) => {
  let stripped = '';
  for (const ch of text) {
    const cp = ch.codePointAt(0);
    if (cp !== undefined && !isHiddenControlCodePoint(cp)) stripped += ch;
  }
  const clean = stripped.replace(/\s+/g, ' ').trim();
  return clean.length > max ? `${clean.slice(0, max - 1)}…` : clean;
};
