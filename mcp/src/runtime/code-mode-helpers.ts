import { readFileSync } from 'node:fs';

export const CODE_MODE_MEMORY_LIMIT_BYTES = 256 * 1024 * 1024;
export const CODE_MODE_INTERRUPT_BUDGET = 100_000;

export const CODE_MODE_HELPER_PRELUDE = readFileSync(new URL('./code-mode-prelude.js', import.meta.url), 'utf8').trim();

export function prepareCodeModeScript(code: string): string {
  return `${CODE_MODE_HELPER_PRELUDE}\nreturn await (async () => {\n${code}\n})();`;
}
