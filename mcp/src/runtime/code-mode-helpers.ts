import { readFileSync } from 'node:fs';

type CodeModeLintIssue = {
  readonly code: 'snapshot_truncation';
  readonly severity: 'warning';
  readonly message: string;
  readonly guidance: string;
  readonly snippet: string;
};

type PreparedCodeModeScript = {
  readonly ok: true;
  readonly code: string;
  readonly warnings: readonly CodeModeLintIssue[];
};

export const CODE_MODE_MEMORY_LIMIT_BYTES = 256 * 1024 * 1024;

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
const REGEX_PRECEDING_PUNCT = new Set(['(', '[', '{', ',', ';', ':', '?', '!', '~', '+', '-', '*', '%', '&', '|', '^', '=', '<', '>']);
const isIdentStart = (ch: string) => /[A-Za-z_$]/.test(ch);
const isIdentPart = (ch: string) => /[A-Za-z0-9_$]/.test(ch);

function skipQuoted(source: string, start: number, quote: string) {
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

function skipRegexLiteral(source: string, start: number) {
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
    if (cleaned[i] === '(') depth++;
    else if (cleaned[i] === ')') {
      depth--;
      if (depth === 0) return i;
    }
  }
  return -1;
}

function snippetAt(raw: string, index: number, length: number): string {
  return raw.slice(Math.max(0, index - 10), Math.min(raw.length, index + length + 30)).replace(/\s+/g, ' ').trim();
}

const READ_CALL_RE = /\bcomputer\s*\.\s*read\s*\(/g;
const CHAINED_SLICE_RE = /^\s*(?:\?\.)?\s*\.\s*(?:text\s*(?:\?\.)?\s*\.\s*)?(?:slice|substring|substr)\s*\(/;

function countEnclosingOpenParens(cleaned: string, callStart: number): number {
  let pos = callStart - 1;
  while (pos >= 0 && /\s/.test(cleaned[pos]!)) pos--;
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

/** Warns when a script directly slices `computer.read()` text (which can drop element refs). */
export function lintCodeModeScript(code: string): readonly CodeModeLintIssue[] {
  const cleaned = stripCommentsStringsAndRegexes(code);
  const issues: CodeModeLintIssue[] = [];
  READ_CALL_RE.lastIndex = 0;
  for (let match = READ_CALL_RE.exec(cleaned); match !== null; match = READ_CALL_RE.exec(cleaned)) {
    const openParen = match.index + match[0].length - 1;
    const closeParen = findMatchingParen(cleaned, openParen);
    if (closeParen < 0) continue;
    let cursor = closeParen + 1;
    let remainingWraps = countEnclosingOpenParens(cleaned, match.index);
    while (remainingWraps > 0) {
      let probe = cursor;
      while (probe < cleaned.length && /\s/.test(cleaned[probe]!)) probe++;
      if (cleaned[probe] !== ')') break;
      cursor = probe + 1;
      remainingWraps--;
    }
    const chained = CHAINED_SLICE_RE.exec(cleaned.slice(cursor));
    if (!chained) continue;
    issues.push({
      code: 'snapshot_truncation',
      severity: 'warning',
      message: 'Slicing computer.read() output can drop element refs.',
      guidance:
        'Desktop reads are already bounded. Pass { query } to computer.read() or use computer.readNodes() / computer.find() instead of slicing raw text.',
      snippet: snippetAt(code, match.index, cursor - match.index + chained[0].length),
    });
  }
  return issues;
}

export const CODE_MODE_HELPER_PRELUDE = readFileSync(new URL('./code-mode-prelude.js', import.meta.url), 'utf8').trim();

export function prepareCodeModeScript(code: string): PreparedCodeModeScript {
  const warnings = lintCodeModeScript(code);
  return {
    ok: true,
    code: `${CODE_MODE_HELPER_PRELUDE}\nreturn await (async () => {\n${code}\n})();`,
    warnings,
  };
}
