import { readFileSync } from 'node:fs';

export const CODE_MODE_MEMORY_LIMIT_BYTES = 256 * 1024 * 1024;
export const CODE_MODE_INTERRUPT_BUDGET = 100_000;

export const CODE_MODE_HELPER_PRELUDE = readFileSync(new URL('./code-mode-prelude.js', import.meta.url), 'utf8').trim();

const NAME = /[A-Za-z_$][\w$]*/g;
const RESERVED = new Set(`await break case catch class const continue debugger default delete do else enum export extends false finally for function
  if implements import in instanceof interface let new null package private protected public return static super switch this throw true try typeof
  var void while with yield async of`.split(/\s+/));

/**
 * Names a script may declare. Too many is harmless: one that is not in scope when the script ends is skipped.
 */
export function declaredNames(code: string): string[] {
  const names = new Set<string>();
  const add = (text = '') => { for (const [name] of text.matchAll(NAME)) if (!RESERVED.has(name)) names.add(name); };
  for (const m of code.matchAll(/\b(?:const|let|var|class|function\s*\*?)\s*(?:([A-Za-z_$][\w$]*)|([{[][^=]*?[}\]])\s*=)/g)) add(m[1] ?? m[2]);
  for (const m of code.matchAll(/,\s*([A-Za-z_$][\w$]*)\s*=(?![=>])/g)) add(m[1]);
  return [...names];
}
