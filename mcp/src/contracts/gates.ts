import type { AgentState } from './conversation.ts';
import type { CallOp } from './engine.ts';
import type { Json } from './json.ts';
import type { Database } from './sql.ts';

export type GateCall = {
  readonly conversationId: number;
  readonly callId: string;
  /** The durable task running the call; a gate that asks the person wakes it with its decision. */
  readonly taskId?: number;
  readonly tool: string;
  readonly args: { readonly [key: string]: Json };
  readonly nested: boolean;
  readonly woken: boolean;
  readonly agent: AgentState | undefined;
  readonly db: Database;
  readonly call?: CallOp;
};

const isolationKey = Symbol('command isolation');
const networkKey = Symbol('command network');
// What a gate decided about a shell command travels with its arguments to the gates after it, never to the model.
type Marks = { readonly [isolationKey]?: 'skip' | 'required'; readonly [networkKey]?: readonly string[] };
type Marked = GateCall['args'] & Marks;
const marked = <K extends keyof Marks>(args: Marked, key: K, value: NonNullable<Marks[K]>): Marked => {
  const out: Marked = { ...args };
  for (const k of [isolationKey, networkKey] as const)
    if (args[k] !== undefined) Object.defineProperty(out, k, { value: args[k] });
  return Object.defineProperty(out, key, { value });
};
export const shellIsolation = (args: Marked) => args[isolationKey];
export const withIsolation = (args: Marked, isolation: NonNullable<Marks[typeof isolationKey]>) =>
  marked(args, isolationKey, isolation);
/** TE3-22: the hosts a command may reach, through Lumen's egress proxy, when the gate that read it knows (a package install). */
export const commandNetwork = (args: Marked) => args[networkKey];
export const withNetwork = (args: Marked, hosts: readonly string[]) => marked(args, networkKey, hosts);

/** The named risk classes of an action that can ask the person (best-of row 1). domain/risks.ts decides from them. */
export const RISKS = [
  'catastrophic-delete',
  'network',
  'outside-write',
  'mcp',
  'browser',
  'computer-use',
  'package-install',
  'unlisted-command',
  'spending',
  'secret',
] as const;
export type Risk = (typeof RISKS)[number];
/** What a call site says its action does: its classes, and for `network` the URLs or hosts it reaches. */
export type Declared = { readonly classes: readonly Risk[]; readonly hosts?: readonly string[] };

export type AskCard = {
  readonly kind: string;
  readonly title: string;
  readonly body: string;
  readonly data: Json;
  readonly risks?: Declared;
};
export type GateDecision =
  | { readonly kind: 'allow' }
  | { readonly kind: 'deny'; readonly text: string }
  | { readonly kind: 'ask'; readonly card: AskCard; readonly key: string }
  | { readonly kind: 'rewrite'; readonly args: { readonly [key: string]: Json } };
export type GateOutcome = { readonly text: string; readonly isError: boolean };
export type Gate = {
  readonly id: string;
  readonly match: { readonly tools: readonly string[] | '*' };
  /** Changes calls (hooks): runs before every other gate, so the approval gate and the guardian judge the call that runs. */
  readonly first?: boolean;
  before?(call: GateCall): Promise<GateDecision>;
  after?(call: GateCall, outcome: GateOutcome): Promise<{ readonly note: string } | undefined>;
};
