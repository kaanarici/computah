// One line per entry on stderr, with common credentials redacted.
const MAX_LINE = 8192;
const TOKEN_RE = /\b(?:Bearer\s+[A-Za-z0-9._~+/=-]{8,}|sk-[A-Za-z0-9_-]{12,}|gh[pousr]_[A-Za-z0-9]{16,})\b/gi;

export function redactTokens(text: string): string {
  return text.replace(TOKEN_RE, '[redacted]');
}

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
