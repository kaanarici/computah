import { readFileSync } from 'node:fs';

type CodeModeLintCode = 'snapshot_truncation' | 'redundant_post_action_sleep';
type CodeModeLintSeverity = 'error' | 'warning';

type CodeModeLintIssue = {
  readonly code: CodeModeLintCode;
  readonly severity: CodeModeLintSeverity;
  readonly message: string;
  readonly guidance: string;
  readonly snippet: string;
};

type PreparedCodeModeScript =
  | { readonly ok: true; readonly code: string; readonly warnings: readonly CodeModeLintIssue[] }
  | {
      readonly ok: false;
      readonly issues: readonly CodeModeLintIssue[];
      readonly warnings: readonly CodeModeLintIssue[];
      readonly message: string;
    };

export const CODE_MODE_MEMORY_LIMIT_BYTES = 256 * 1024 * 1024;

export const CODE_MODE_HELPER_GUIDE = [
  'Frozen read-only helper proxies available in Code mode scripts (every call runs through the chat’s gated Lumen tools):',
  '- browser: open, snapshot, click, doubleClick, rightClick, hover, fill, type, press, select, scroll, drag, screenshot, navigate, wait, tabs, fetch, download(url, saveTo, opts?)',
  '- web: fetch, search',
  '- machine: start, run',
  '- computer (when enabled): listDisplays, listApps, getApp, open, listWindows, read, readNodes, find, parseNodes, click, hover, drag, type, paste, press, select, selectText, check, scroll, secondaryAction, expand, collapse, setFrame, batch, wait, screenshot, foreground, endForeground, stop',
].join('\n');

type CodeModeNamespace = 'browser' | 'web' | 'machine' | 'computer';

type CodeModePrepareOptions = {
  /** Restrict which helper namespaces are bound in the script scope (defaults to all 4). */
  readonly namespaces?: readonly CodeModeNamespace[];
};

const REGEX_PRECEDING_KEYWORDS: ReadonlySet<string> = new Set([
  'return',
  'case',
  'throw',
  'in',
  'instanceof',
  'typeof',
  'void',
  'delete',
  'new',
  'of',
  'await',
  'yield',
  'else',
  'do',
]);

const REGEX_PRECEDING_PUNCT = new Set([
  '(',
  '[',
  '{',
  ',',
  ';',
  ':',
  '?',
  '!',
  '~',
  '+',
  '-',
  '*',
  '%',
  '&',
  '|',
  '^',
  '=',
  '<',
  '>',
]);

const isIdentStart = (ch: string) => /[A-Za-z_$]/.test(ch);
const isIdentPart = (ch: string) => /[A-Za-z0-9_$]/.test(ch);

type ScanResult = { readonly text: string; readonly next: number };

function skipQuoted(source: string, start: number, quote: string): ScanResult {
  let out = quote;
  let i = start + 1;
  while (i < source.length && source[i] !== quote) {
    if (source[i] === '\\' && i + 1 < source.length) {
      out += source[i + 1] === '\n' ? ' \n' : '  ';
      i += 2;
      continue;
    }
    out += source[i] === '\n' ? '\n' : ' ';
    i++;
  }
  if (i < source.length) {
    out += quote;
    i++;
  }
  return { text: out, next: i };
}

function skipRegexLiteral(source: string, start: number): ScanResult {
  let out = '/';
  let i = start + 1;
  let inClass = false;
  while (i < source.length) {
    const ch = source[i]!;
    if (ch === '\\' && i + 1 < source.length) {
      out += source[i + 1] === '\n' ? ' \n' : '  ';
      i += 2;
      continue;
    }
    if (ch === '\n') {
      out += '\n';
      i++;
      break;
    }
    if (ch === '[') {
      inClass = true;
      out += ' ';
      i++;
      continue;
    }
    if (ch === ']') {
      inClass = false;
      out += ' ';
      i++;
      continue;
    }
    if (ch === '/' && !inClass) {
      out += '/';
      i++;
      while (i < source.length && /[A-Za-z]/.test(source[i]!)) {
        out += source[i]!;
        i++;
      }
      break;
    }
    out += ' ';
    i++;
  }
  return { text: out, next: i };
}

/**
 * Strips comments, string/template literal text, and regex literal bodies (preserving character indices,
 * newlines, and `${...}` template expressions) so quotes inside regexes (`/"/`) never blind the linter.
 */
export function stripCommentsStringsAndRegexes(source: string): string {
  let out = '';
  let i = 0;
  let regexAllowed = true;
  const templateBraceDepth: number[] = [];

  while (i < source.length) {
    const ch = source[i]!;
    const next = source[i + 1];

    if (ch === '/' && next === '/') {
      while (i < source.length && source[i] !== '\n') {
        out += ' ';
        i++;
      }
      continue;
    }

    if (ch === '/' && next === '*') {
      out += '  ';
      i += 2;
      while (i < source.length && !(source[i] === '*' && source[i + 1] === '/')) {
        out += source[i] === '\n' ? '\n' : ' ';
        i++;
      }
      if (i < source.length) {
        out += '  ';
        i += 2;
      }
      continue;
    }

    if (ch === '/' && regexAllowed) {
      const skipped = skipRegexLiteral(source, i);
      out += skipped.text;
      i = skipped.next;
      regexAllowed = false;
      continue;
    }

    if (ch === "'" || ch === '"') {
      const skipped = skipQuoted(source, i, ch);
      out += skipped.text;
      i = skipped.next;
      regexAllowed = false;
      continue;
    }

    if (ch === '`') {
      out += '`';
      i++;
      while (i < source.length) {
        const tc = source[i]!;
        if (tc === '\\' && i + 1 < source.length) {
          out += source[i + 1] === '\n' ? ' \n' : '  ';
          i += 2;
          continue;
        }
        if (tc === '`') {
          out += '`';
          i++;
          regexAllowed = false;
          break;
        }
        if (tc === '$' && source[i + 1] === '{') {
          out += '${';
          i += 2;
          templateBraceDepth.push(0);
          regexAllowed = true;
          break;
        }
        out += tc === '\n' ? '\n' : ' ';
        i++;
      }
      continue;
    }

    if (ch === '{' && templateBraceDepth.length > 0) {
      templateBraceDepth[templateBraceDepth.length - 1] = templateBraceDepth.at(-1)! + 1;
      out += ch;
      i++;
      regexAllowed = true;
      continue;
    }

    if (ch === '}' && templateBraceDepth.length > 0) {
      const depth = templateBraceDepth.at(-1)!;
      if (depth > 0) {
        templateBraceDepth[templateBraceDepth.length - 1] = depth - 1;
        out += ch;
        i++;
        regexAllowed = false;
        continue;
      }
      templateBraceDepth.pop();
      out += '}';
      i++;
      while (i < source.length) {
        const tc = source[i]!;
        if (tc === '\\' && i + 1 < source.length) {
          out += source[i + 1] === '\n' ? ' \n' : '  ';
          i += 2;
          continue;
        }
        if (tc === '`') {
          out += '`';
          i++;
          regexAllowed = false;
          break;
        }
        if (tc === '$' && source[i + 1] === '{') {
          out += '${';
          i += 2;
          templateBraceDepth.push(0);
          regexAllowed = true;
          break;
        }
        out += tc === '\n' ? '\n' : ' ';
        i++;
      }
      continue;
    }

    if (isIdentStart(ch)) {
      const start = i;
      while (i < source.length && isIdentPart(source[i]!)) i++;
      const word = source.slice(start, i);
      out += word;
      regexAllowed = REGEX_PRECEDING_KEYWORDS.has(word);
      continue;
    }

    if (/[0-9]/.test(ch)) {
      while (i < source.length && /[0-9a-fA-FxXoObBn._]/.test(source[i]!)) {
        out += source[i]!;
        i++;
      }
      regexAllowed = false;
      continue;
    }

    if (ch === '+' && next === '+') {
      out += '++';
      i += 2;
      regexAllowed = false;
      continue;
    }
    if (ch === '-' && next === '-') {
      out += '--';
      i += 2;
      regexAllowed = false;
      continue;
    }

    out += ch;
    i++;
    if (!/\s/.test(ch)) {
      if (ch === ')' || ch === ']' || ch === '}') regexAllowed = false;
      else if (REGEX_PRECEDING_PUNCT.has(ch)) regexAllowed = true;
    }
  }
  return out;
}

function findMatchingParen(cleaned: string, openParenIndex: number): number {
  let depth = 0;
  for (let i = openParenIndex; i < cleaned.length; i++) {
    const ch = cleaned[i]!;
    if (ch === '(') depth++;
    else if (ch === ')') {
      depth--;
      if (depth === 0) return i;
    }
  }
  return -1;
}

function snippetAt(raw: string, index: number, length: number): string {
  const start = Math.max(0, index - 10);
  const end = Math.min(raw.length, index + length + 30);
  return raw.slice(start, end).replace(/\s+/g, ' ').trim();
}

function extractActionLiteral(rawArgs: string): string | undefined {
  const match = /\baction\s*:\s*(['"`])([a-z-]+)\1/.exec(rawArgs);
  return match?.[2];
}

function isPropertyAccessBefore(cleaned: string, index: number): boolean {
  let pos = index - 1;
  while (pos >= 0 && /\s/.test(cleaned[pos]!)) pos--;
  if (pos < 0) return false;
  return cleaned[pos] === '.';
}

type SnapshotCallSpan = {
  readonly start: number;
  readonly openParen: number;
  readonly closeParen: number;
  readonly source: 'browser' | 'computer';
};

const SNAPSHOT_CALL_HEAD_RE =
  /\b(?:browser\s*\.\s*(?:snapshot|open)|computer\s*\.\s*read|tools\s*\.\s*(?:browser|computer))\s*\(/g;

function findSnapshotCalls(raw: string, cleaned: string): SnapshotCallSpan[] {
  const spans: SnapshotCallSpan[] = [];
  SNAPSHOT_CALL_HEAD_RE.lastIndex = 0;
  for (let match = SNAPSHOT_CALL_HEAD_RE.exec(cleaned); match !== null; match = SNAPSHOT_CALL_HEAD_RE.exec(cleaned)) {
    if (isPropertyAccessBefore(cleaned, match.index)) continue;
    const openParen = match.index + match[0].length - 1;
    const closeParen = findMatchingParen(cleaned, openParen);
    if (closeParen < 0) continue;
    const head = match[0];
    const rawArgs = raw.slice(openParen + 1, closeParen);
    let source: 'browser' | 'computer' = 'browser';
    if (/\btools\s*\.\s*computer\b/.test(head)) {
      const action = extractActionLiteral(rawArgs);
      if (action !== 'read') continue;
      source = 'computer';
    } else if (/\bcomputer\s*\.\s*read\b/.test(head)) {
      source = 'computer';
    } else if (/\btools\s*\.\s*browser\b/.test(head)) {
      const action = extractActionLiteral(rawArgs);
      if (action !== 'read' && action !== 'open') continue;
    }
    spans.push({ start: match.index, openParen, closeParen, source });
  }
  return spans;
}

const CHAINED_SLICE_RE = /^\s*(?:\?\.)?\s*\.\s*(?:text\s*(?:\?\.)?\s*\.\s*)?(?:slice|substring|substr)\s*\(/;

function countEnclosingOpenParens(cleaned: string, callStart: number): number {
  let pos = callStart - 1;
  while (pos >= 0 && /\s/.test(cleaned[pos]!)) pos--;
  // Skip optional `await` right before the call inside `(await browser.snapshot())`.
  if (pos >= 4 && cleaned.slice(pos - 4, pos + 1) === 'await' && (pos === 4 || !isIdentPart(cleaned[pos - 5]!))) {
    pos -= 5;
    while (pos >= 0 && /\s/.test(cleaned[pos]!)) pos--;
  }
  let count = 0;
  while (pos >= 0 && cleaned[pos] === '(') {
    count++;
    pos--;
    while (pos >= 0 && /\s/.test(cleaned[pos]!)) pos--;
  }
  return count;
}

function checkDirectSnapshotTruncation(
  raw: string,
  cleaned: string,
  spans: readonly SnapshotCallSpan[],
): CodeModeLintIssue[] {
  const issues: CodeModeLintIssue[] = [];
  for (const span of spans) {
    let cursor = span.closeParen + 1;
    let remainingWraps = countEnclosingOpenParens(cleaned, span.start);
    while (remainingWraps > 0) {
      let probe = cursor;
      while (probe < cleaned.length && /\s/.test(cleaned[probe]!)) probe++;
      if (cleaned[probe] !== ')') break;
      cursor = probe + 1;
      remainingWraps--;
    }
    const tail = cleaned.slice(cursor);
    const chained = CHAINED_SLICE_RE.exec(tail);
    if (!chained) continue;
    issues.push(
      span.source === 'computer'
        ? {
            code: 'snapshot_truncation',
            severity: 'warning',
            message: 'Slicing computer.read() output can drop element refs.',
            guidance:
              'Desktop reads are already bounded. Pass { query } to computer.read() or use computer.readNodes() / computer.find() for structured nodes instead of slicing raw text.',
            snippet: snippetAt(raw, span.start, cursor - span.start + chained[0].length),
          }
        : {
            code: 'snapshot_truncation',
            severity: 'error',
            message: 'Raw snapshots must not be sliced or truncated with .slice()/.substring()/.substr().',
            guidance:
              'Snapshots are already bounded. Pass { offset, max, tab } to browser.snapshot() or tools.browser({ action: "read", offset, max, tab }) and act on element refs directly.',
            snippet: snippetAt(raw, span.start, cursor - span.start + chained[0].length),
          },
    );
  }
  return issues;
}

type ScopedBinding = {
  readonly name: string;
  readonly isSnapshot: boolean;
  readonly source: 'browser' | 'computer' | undefined;
  readonly start: number;
  readonly end: number;
};

function computeBlockRanges(cleaned: string): Map<number, number> {
  const stack: number[] = [];
  const ranges = new Map<number, number>();
  for (let i = 0; i < cleaned.length; i++) {
    if (cleaned[i] === '{') stack.push(i);
    else if (cleaned[i] === '}' && stack.length > 0) {
      ranges.set(stack.pop()!, i);
    }
  }
  return ranges;
}

function enclosingBlockEnd(cleaned: string, blockRanges: ReadonlyMap<number, number>, index: number): number {
  let bestStart = -1;
  let bestEnd = cleaned.length;
  for (const [start, end] of blockRanges) {
    if (start < index && index < end && start > bestStart) {
      bestStart = start;
      bestEnd = end;
    }
  }
  return bestEnd;
}

const DECL_RE = /\b(?:const|let|var)\s+([A-Za-z_$][A-Za-z0-9_$]*)\s*=/g;

function checkScopedSnapshotVariableTruncation(
  raw: string,
  cleaned: string,
  spans: readonly SnapshotCallSpan[],
): CodeModeLintIssue[] {
  const issues: CodeModeLintIssue[] = [];
  if (spans.length === 0) return issues;
  const blockRanges = computeBlockRanges(cleaned);
  const bindings: ScopedBinding[] = [];

  DECL_RE.lastIndex = 0;
  for (let match = DECL_RE.exec(cleaned); match !== null; match = DECL_RE.exec(cleaned)) {
    const name = match[1]!;
    let rhsStart = match.index + match[0].length;
    while (rhsStart < cleaned.length && /\s/.test(cleaned[rhsStart]!)) rhsStart++;
    if (cleaned.startsWith('await', rhsStart) && !isIdentPart(cleaned[rhsStart + 5] ?? '')) {
      rhsStart += 5;
      while (rhsStart < cleaned.length && /\s/.test(cleaned[rhsStart]!)) rhsStart++;
    }
    while (cleaned[rhsStart] === '(') {
      rhsStart++;
      while (rhsStart < cleaned.length && /\s/.test(cleaned[rhsStart]!)) rhsStart++;
    }
    const matchedSpan = spans.find((s) => s.start === rhsStart);
    bindings.push({
      name,
      isSnapshot: matchedSpan !== undefined,
      source: matchedSpan?.source,
      start: match.index + match[0].length,
      end: enclosingBlockEnd(cleaned, blockRanges, match.index),
    });
  }

  for (const binding of bindings) {
    if (!binding.isSnapshot) continue;
    const escaped = binding.name.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
    const sliceRe = new RegExp(
      `\\b${escaped}\\s*(?:\\?\\.)?\\s*\\.\\s*(?:text\\s*(?:\\?\\.)?\\s*\\.\\s*)?(?:slice|substring|substr)\\s*\\(`,
      'g',
    );
    sliceRe.lastIndex = binding.start;
    for (let m = sliceRe.exec(cleaned); m !== null && m.index < binding.end; m = sliceRe.exec(cleaned)) {
      if (isPropertyAccessBefore(cleaned, m.index)) continue;
      // Skip if shadowed by an inner non-snapshot declaration of the same variable name.
      const shadowed = bindings.some(
        (other) =>
          other !== binding &&
          other.name === binding.name &&
          !other.isSnapshot &&
          other.start > binding.start &&
          other.start <= m.index &&
          m.index < other.end,
      );
      if (shadowed) continue;
      issues.push(
        binding.source === 'computer'
          ? {
              code: 'snapshot_truncation',
              severity: 'warning',
              message: `Slicing computer.read() variable "${binding.name}" can drop element refs.`,
              guidance:
                'Desktop reads are already bounded. Pass { query } to computer.read() or use computer.readNodes() / computer.find() for structured nodes instead of slicing raw text.',
              snippet: snippetAt(raw, m.index, m[0].length),
            }
          : {
              code: 'snapshot_truncation',
              severity: 'error',
              message: `Raw snapshot variable "${binding.name}" must not be sliced or truncated with .slice()/.substring()/.substr().`,
              guidance:
                'Snapshots are already bounded. Read specific sections with browser.snapshot({ offset, max, tab }) or tools.browser({ action: "read", offset, max, tab }) instead of truncating the string.',
              snippet: snippetAt(raw, m.index, m[0].length),
            },
      );
    }
  }
  return issues;
}

const BROWSER_HELPER_ACTION_RE =
  /\bbrowser\s*\.\s*(?:open|click|doubleClick|rightClick|hover|fill|type|press|select|scroll|drag|navigate)\s*\(/g;

const TOOLS_BROWSER_RE = /\btools\s*\.\s*browser\s*\(/g;

const BROWSER_MUTATING_ACTIONS: ReadonlySet<string> = new Set([
  'open',
  'click',
  'double-click',
  'right-click',
  'hover',
  'type',
  'press',
  'select',
  'scroll',
  'drag',
  'back',
  'forward',
  'reload',
]);

function firstBrowserActionIndex(raw: string, cleaned: string): number {
  let earliest = -1;
  BROWSER_HELPER_ACTION_RE.lastIndex = 0;
  for (let m = BROWSER_HELPER_ACTION_RE.exec(cleaned); m !== null; m = BROWSER_HELPER_ACTION_RE.exec(cleaned)) {
    if (isPropertyAccessBefore(cleaned, m.index)) continue;
    earliest = m.index;
    break;
  }
  TOOLS_BROWSER_RE.lastIndex = 0;
  for (let m = TOOLS_BROWSER_RE.exec(cleaned); m !== null; m = TOOLS_BROWSER_RE.exec(cleaned)) {
    if (isPropertyAccessBefore(cleaned, m.index)) continue;
    const openParen = m.index + m[0].length - 1;
    const closeParen = findMatchingParen(cleaned, openParen);
    if (closeParen < 0) continue;
    const action = extractActionLiteral(raw.slice(openParen + 1, closeParen));
    if (action && BROWSER_MUTATING_ACTIONS.has(action)) {
      if (earliest < 0 || m.index < earliest) earliest = m.index;
      break;
    }
  }
  return earliest;
}

const GLOBAL_SLEEP_RE = /(?:globalThis\s*\.\s*)?\b(?:sleep|setTimeout)\s*\(/g;

function isFunctionDeclarationAt(cleaned: string, index: number): boolean {
  let pos = index - 1;
  while (pos >= 0 && /\s/.test(cleaned[pos]!)) pos--;
  if (pos >= 7 && cleaned.slice(pos - 7, pos + 1) === 'function' && (pos === 7 || !isIdentPart(cleaned[pos - 8]!))) {
    return true;
  }
  return false;
}

function checkPostActionSleeps(raw: string, cleaned: string): CodeModeLintIssue[] {
  const issues: CodeModeLintIssue[] = [];
  const firstAction = firstBrowserActionIndex(raw, cleaned);
  if (firstAction < 0) return issues;

  GLOBAL_SLEEP_RE.lastIndex = firstAction;
  for (let match = GLOBAL_SLEEP_RE.exec(cleaned); match !== null; match = GLOBAL_SLEEP_RE.exec(cleaned)) {
    if (!match[0].startsWith('globalThis') && isPropertyAccessBefore(cleaned, match.index)) continue;
    if (isFunctionDeclarationAt(cleaned, match.index)) continue;
    issues.push({
      code: 'redundant_post_action_sleep',
      severity: 'warning',
      message: 'Redundant global sleep()/setTimeout() wait detected after a browser action.',
      guidance:
        'Lumen browser actions already auto-settle without manual delays (and QuickJS has no timers). Remove sleep()/setTimeout(); if waiting for specific content, use await browser.wait("expected text") or tools.browser({ action: "wait", text: "expected text" }).',
      snippet: snippetAt(raw, match.index, match[0].length),
    });
  }
  return issues;
}

/**
 * Statically lints a Code mode script before execution:
 * - Error (`snapshot_truncation`): slicing/truncating raw snapshots (`.slice()`/`.substring()`/`.substr()`).
 * - Warning (`redundant_post_action_sleep`): redundant global `sleep()`/`setTimeout()` after a browser action.
 */
export function lintCodeModeScript(code: string): readonly CodeModeLintIssue[] {
  const cleaned = stripCommentsStringsAndRegexes(code);
  const spans = findSnapshotCalls(code, cleaned);
  return [
    ...checkDirectSnapshotTruncation(code, cleaned, spans),
    ...checkScopedSnapshotVariableTruncation(code, cleaned, spans),
    ...checkPostActionSleeps(code, cleaned),
  ];
}

export function formatCodeModeLintError(issues: readonly CodeModeLintIssue[]): string {
  const lines = ['Code mode script rejected by anti-flake linter:'];
  for (const issue of issues) {
    lines.push(`- [${issue.code}] ${issue.message} (near: ${issue.snippet})`);
    lines.push(`  Fix: ${issue.guidance}`);
  }
  return lines.join('\n');
}

/**
 * Frozen, read-only-proxy helper prelude evaluated synchronously inside the QuickJS VM.
 * Targets Lumen's consolidated tools: `browser({ action, ... })`, `web({ url | query, ... })`,
 * `machine({ action, ... })`, and `computer({ action, ... })` (when enabled).
 */
export const CODE_MODE_HELPER_PRELUDE = readFileSync(new URL('./code-mode-prelude.js', import.meta.url), 'utf8').trim();

const ALL_CODE_MODE_NAMESPACES: readonly CodeModeNamespace[] = ['browser', 'web', 'machine', 'computer'];

function buildCodeModePrelude(namespaces?: readonly CodeModeNamespace[]): string {
  if (!namespaces) return CODE_MODE_HELPER_PRELUDE;
  const selected = ALL_CODE_MODE_NAMESPACES.filter((ns) => namespaces.includes(ns));
  if (selected.length === ALL_CODE_MODE_NAMESPACES.length) return CODE_MODE_HELPER_PRELUDE;
  const bindings = selected.length > 0 ? `{ ${selected.join(', ')} }` : '__unusedHelpers';
  return CODE_MODE_HELPER_PRELUDE.replace(/^const \{ browser, web, machine, computer \} = /, `const ${bindings} = `);
}

/** Wraps user Code mode JavaScript with the frozen helper prelude in an isolated lexical scope. */
export function wrapCodeModeScript(code: string, options?: CodeModePrepareOptions): string {
  return `${buildCodeModePrelude(options?.namespaces)}\nreturn await (async () => {\n${code}\n})();`;
}

/**
 * Runs static anti-flake linting and, when free of hard errors, wraps the script with the frozen Lumen helper prelude.
 * Warnings (such as `redundant_post_action_sleep`) are returned alongside `{ ok: true }` without hard-rejecting execution.
 */
export function prepareCodeModeScript(code: string, options?: CodeModePrepareOptions): PreparedCodeModeScript {
  const all = lintCodeModeScript(code);
  const errors = all.filter((i) => i.severity === 'error');
  const warnings = all.filter((i) => i.severity === 'warning');
  if (errors.length > 0) {
    return { ok: false, issues: errors, warnings, message: formatCodeModeLintError(errors) };
  }
  return { ok: true, code: wrapCodeModeScript(code, options), warnings };
}
