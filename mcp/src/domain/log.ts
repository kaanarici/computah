import { redactTokens } from './secrets.ts';

// One line per entry on stderr, with credentials redacted. A cause (a stack, SQLite's words) is kept whole up to 8 KB,
// because a failure's sentence on the wire points here.
const MAX_LINE = 8192;
export function log(...parts: unknown[]): void {
  let line = redactTokens(
    parts
      .map((p) => (typeof p === 'string' ? p : JSON.stringify(p)))
      .join(' ')
      .replace(/\s+/g, ' '),
  );
  if (line.length > MAX_LINE) line = `${line.slice(0, MAX_LINE)}...`;
  process.stderr.write(`${new Date().toISOString()} ${line}\n`);
}
