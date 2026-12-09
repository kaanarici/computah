import { HostError, type HostErrorCode } from '../contracts/host.ts';
import { log } from './log.ts';

// D5.4: what reaches the wire is the person's words; raw text (a stack path, SQLite's words, a schema dump) goes to
// the log only.
export const FAILED = 'Something went wrong and Lumen couldn’t finish this. What happened is in Lumen’s log.';

const raw = (cause: unknown) => {
  try {
    return cause instanceof Error ? (cause.stack ?? cause.message) : String(cause);
  } catch {
    return 'an error that could not be read';
  }
};

/** An error that is not already a sentence for the person, as `sentence`: its raw text is logged under `what`. */
export function logged(cause: unknown, what: string, sentence: string, code: HostErrorCode = 'failed'): HostError {
  if (cause instanceof HostError) return cause;
  log(`${what} failed: ${raw(cause)}`);
  if (cause instanceof Error && cause.name === 'SchemaVersionError') {
    return new HostError(code, 'This folder was opened by a newer version of Lumen. Update Lumen to open it.');
  }
  return new HostError(code, sentence);
}

/** An error that is not already a sentence for the person, as the plain one: its raw text is logged under `what`. */
export const plain = (cause: unknown, what: string): HostError => logged(cause, what, FAILED);

/** A request whose arguments did not decode: one sentence, the schema's report in the log. */
export function unreadable(cause: unknown, what = 'a request'): HostError {
  log(`${what} had unreadable arguments: ${raw(cause)}`);
  return new HostError(
    'invalid',
    'Lumen couldn’t read that request. Its arguments aren’t in the shape this action takes.',
  );
}
