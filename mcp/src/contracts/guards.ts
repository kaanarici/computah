import type { AgentState } from './conversation.ts';
import type { CallOp, CompleteRequest, GuardsOutcome } from './engine.ts';
import type { LumenEntry } from './entries.ts';
import type { Database } from './sql.ts';

export type { GuardsOutcome };

export type GuardRead = {
  readonly conversationId: number;
  readonly run: number;
  readonly agent: AgentState | undefined;
  readonly db: Database;
  /** The op callback: a guard reaches another feature through its ops. */
  readonly call: CallOp;
  /** Whether another agent still has foreground work, or a task this conversation could take is open or ready. */
  othersWorking(): Promise<boolean>;
  /** Adds an entry to this conversation's transcript, such as a notice the person sees. */
  write?(entry: LumenEntry): Promise<void>;
  /** The answer the agent is stopping with, when it is not in the transcript yet (Pi's yield). */
  readonly reply?: string;
};
export type Judge = { readonly request: CompleteRequest; readonly version: number };
export type GuardVerdict = string | { readonly judge: Judge } | undefined;
/** A judge answer the check cannot read: the runtime asks again, and after the last attempt lets the stop through. */
export const UNREADABLE = Symbol('unreadable verdict');
export type GuardCheck = {
  readonly id: string;
  check(read: GuardRead): Promise<GuardVerdict>;
  version?(read: GuardRead): Promise<number>;
  verdict?(answer: string, read: GuardRead): Promise<string | undefined | typeof UNREADABLE>;
  /**
   * The daily spending cap refused the judge asked about `version`: the check pauses itself and says whether it did (not
   * when the check changed since, or the person paused it). The turn ends either way.
   */
  halted?(read: GuardRead, why: 'cap', version: number): Promise<boolean>;
};
