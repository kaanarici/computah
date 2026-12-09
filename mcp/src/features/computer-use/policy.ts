import type { AppInfo, Node, Verb } from './driver.ts';

// What the agent may never drive, and which steps ask the person first. Apps are matched by bundle
// id, never by display name, so a look-alike name does not inherit a grant.

const BLOCKED: readonly [RegExp, string][] = [
  [/^(app|dev)\.lumen\./i, 'Lumen itself, so the agent cannot answer its own cards'],
  [/^(lumen|lumen-computer)$/i, 'Lumen itself, so the agent cannot answer its own cards'],
  [
    /^(me\.proton\.pass(?:\.|$)|com\.nordpass(?:\.|$)|in\.sinew\.enpass-desktop$|com\.mcguill\.strongbox(?:\.|$)|com\.1password\.|com\.agilebits\.|com\.bitwarden\.|com\.apple\.keychainaccess$|com\.apple\.Passwords$|com\.lastpass\.|com\.dashlane\.|org\.keepassxc\.keepassxc$)/i,
    'a password manager',
  ],
  [
    /^(1password|1password-cli|bitwarden|lastpass|dashlane|keepassxc|keychain\s*access|passwords)$/i,
    'a password manager',
  ],
  [
    /^(com\.apple\.authenticationservices(?:\.|$)|com\.apple\.passbookuiservice$|com\.apple\.tcc(?:\.|$)|com\.apple\.systempreferences|com\.apple\.SystemSettings|com\.apple\.SecurityAgent|com\.apple\.CoreAuthA|com\.apple\.AuthorizationHost|com\.apple\.LocalAuthenticationUIAgent|com\.apple\.security\.|com\.apple\.Settings|com\.apple\.DiskUtility|com\.apple\.loginwindow$|com\.apple\.ScreenSaver\.Engine$)/i,
    'system settings and security',
  ],
  [
    /^(securityagent|coreautha|authorizationhost|localauthenticationuiagent|authtrampoline|loginwindow|screensaverengine)$/i,
    'system settings and security',
  ],
];

/** Why an app can never be driven, or undefined. */
export const blocked = (app: AppInfo) => BLOCKED.find(([re]) => re.test(app.id))?.[1];

// Apps where any step can reach other people or money: every acting step asks there.
const SENSITIVE =
  /^(com\.apple\.mail|com\.apple\.MobileSMS|com\.apple\.iChat|com\.tinyspeck\.slackmacgap|com\.microsoft\.(Outlook|teams2?)|ru\.keepcoder\.Telegram|net\.whatsapp\.WhatsApp|com\.hnc\.Discord|com\.apple\.AppStore|com\.apple\.iBooksX|com\.apple\.Music|com\.apple\.FaceTime|us\.zoom\.xos)$/i;

/** True when `app` can reach external people, accounts, or payments. */
export const isSensitiveApp = (app: Pick<AppInfo, 'id'>): boolean => SENSITIVE.test(app.id);

// Narrowed to genuine external, financial, auth-session, or permanent destructive finality (default safety floor).
const IRREVERSIBLE =
  /\b(send|reply|forward|post|publish|share|delete|erase|trash|buy|purchase|pay|checkout|subscribe|transfer|sign in|log in|sign out|log out|uninstall)\b/i;

const TEXT_INPUT_ROLE = /text|field|edit|input|search|combo|entry|spin/i;

const SENSITIVE_FIELD_LABEL =
  /\b(password|passcode|pin code|pin|card number|credit card|cvv|cvc|otp|one[- ]time|verification code|security code|secret key|api key|recovery key)\b/i;

type Tier = { readonly tier: 'free' | 'ask' | 'person'; readonly why: string };

/** One acting step on a node: free inside an app the chat was given, asked first, or left to the person. */
export function classify(
  app: AppInfo,
  node: Pick<Node, 'role' | 'label' | 'secure' | 'sensitive'>,
  verb: Verb,
  actionName = '',
): Tier {
  if (node.secure || /secure|password/i.test(node.role)) return { tier: 'person', why: 'a password or secret field' };
  if (node.sensitive || (TEXT_INPUT_ROLE.test(node.role) && SENSITIVE_FIELD_LABEL.test(node.label))) {
    return { tier: 'person', why: 'a payment, secret, or one-time code field' };
  }
  const passive = verb === 'scroll' || verb === 'hover';
  if (SENSITIVE.test(app.id) && !passive) {
    return { tier: 'ask', why: `acts in ${app.name}, which can reach other people` };
  }
  if ((IRREVERSIBLE.test(node.label) || (actionName && IRREVERSIBLE.test(actionName))) && !passive) {
    const label = actionName && IRREVERSIBLE.test(actionName) ? actionName : node.label;
    return { tier: 'ask', why: `“${label}” may not be undoable` };
  }
  return { tier: 'free', why: '' };
}

// Globally refused destructive session / OS chords; clipboard chords are refused in background mode only.
const CHORDS = new Set([
  'cmd+q',
  'ctrl+cmd+q',
  'shift+cmd+q',
  'alt+shift+cmd+q',
  'alt+cmd+escape',
  'cmd+tab',
  'cmd+space',
  'ctrl+cmd+power',
  'alt+f4',
  'ctrl+alt+delete',
  'shift+cmd+backspace',
  'shift+cmd+delete',
  'alt+shift+cmd+backspace',
  'alt+shift+cmd+delete',
  'alt+cmd+backspace',
  'alt+cmd+delete',
]);
const BASE_KEY =
  /^([a-z0-9]|[-=[\]\\;',./`]|return|tab|escape|space|backspace|delete|up|down|left|right|home|end|pageup|pagedown|power|f([1-9]|1[0-2]))$/;
const KEY_ALIAS = new Map<string, string>([
  ['enter', 'return'],
  ['kp_enter', 'return'],
  ['esc', 'escape'],
  ['del', 'delete'],
  ['arrowup', 'up'],
  ['arrowdown', 'down'],
  ['arrowleft', 'left'],
  ['arrowright', 'right'],
  ['page_up', 'pageup'],
  ['page_down', 'pagedown'],
  ['comma', ','],
  ['period', '.'],
  ['kp_decimal', '.'],
  ['slash', '/'],
  ['kp_divide', '/'],
  ['backslash', '\\'],
  ['minus', '-'],
  ['kp_subtract', '-'],
  ['equal', '='],
  ['equals', '='],
  ['semicolon', ';'],
  ['quote', "'"],
  ['grave', '`'],
  ['backquote', '`'],
  ['bracketleft', '['],
  ['bracketright', ']'],
]);
const SHIFTED_KEY_ALIAS = new Map<string, string>([
  ['!', '1'],
  ['@', '2'],
  ['#', '3'],
  ['$', '4'],
  ['%', '5'],
  ['^', '6'],
  ['&', '7'],
  ['*', '8'],
  ['asterisk', '8'],
  ['star', '8'],
  ['kp_multiply', '8'],
  ['(', '9'],
  [')', '0'],
  ['_', '-'],
  ['+', '='],
  ['plus', '='],
  ['add', '='],
  ['kp_add', '='],
  ['{', '['],
  ['}', ']'],
  ['|', '\\'],
  [':', ';'],
  ['"', "'"],
  ['<', ','],
  ['>', '.'],
  ['?', '/'],
  ['~', '`'],
]);
const ORDER = ['ctrl', 'alt', 'shift', 'cmd'];
const ORDER_SET = new Set(ORDER);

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

export function normalizeKey(key: string): string | undefined {
  const split = splitChordParts(key);
  if (!split) return undefined;
  const mods: string[] = [];
  for (const rawMod of split.modParts) {
    const mod = normalizeModifierToken(rawMod);
    if (!ORDER_SET.has(mod)) return undefined;
    if (!mods.includes(mod)) mods.push(mod);
  }
  const rawLast = split.keyRaw.toLowerCase();
  const shifted = SHIFTED_KEY_ALIAS.get(rawLast);
  const last = shifted ?? KEY_ALIAS.get(rawLast) ?? rawLast;
  if (!BASE_KEY.test(last)) return undefined;
  if (shifted && !mods.includes('shift')) mods.push('shift');
  mods.sort((a, b) => ORDER.indexOf(a) - ORDER.indexOf(b));
  return [...mods, last].join('+');
}

/** True when `key` is a Command clipboard chord (`cmd+c`, `cmd+x`, `cmd+v`, or any modifier variant). */
function isClipboardChord(key: string): boolean {
  const norm = normalizeKey(key);
  if (!norm) return false;
  const parts = norm.split('+');
  const last = parts.at(-1);
  return parts.includes('cmd') && (last === 'c' || last === 'x' || last === 'v');
}

/** Why a key chord is refused (clipboard chords refused only when `foreground` is false), or undefined. */
export function keyRefused(key: string, foreground = false): string | undefined {
  const norm = normalizeKey(key);
  if (!norm) return `“${key}” is not a key this tool can press`;
  if (CHORDS.has(norm)) return `${key} quits, switches, or locks apps, so it is the person's`;
  if (!foreground && isClipboardChord(norm)) {
    return `${key} touches the clipboard and is refused in background mode; request foreground mode first`;
  }
  return undefined;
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

/** What a card or an activity line shows for a label from an app: no hidden or direction characters, and short. */
export const plain = (text: string, max = 80) => {
  let stripped = '';
  for (const ch of text) {
    const cp = ch.codePointAt(0);
    if (cp !== undefined && !isHiddenControlCodePoint(cp)) stripped += ch;
  }
  const clean = stripped.replace(/\s+/g, ' ').trim();
  return clean.length > max ? `${clean.slice(0, max - 1)}…` : clean;
};
