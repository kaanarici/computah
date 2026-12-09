import type { AgentMode, AgentState, ConversationDocs, Delivery, Thinking } from './conversation.ts';
import type { LumenEntry } from './entries.ts';
import { normalizeToolSchema, type Json, type JsonSchema, type WireValue } from './json.ts';
import type { SignalDef } from './signals.ts';
import type { Database } from './sql.ts';

/** `halted`: the daily cap stopped a judge, so the turn ends whatever else is open. */
export type GuardsOutcome = {
  readonly open: readonly { readonly id: string; readonly text: string }[];
  readonly voided: readonly string[];
  readonly halted?: true;
};

export type SignalState<T> = { kind: 'value'; value: T } | { kind: 'expired' } | undefined;
export type SignalResult = 'delivered' | 'duplicate' | 'invalid' | 'closed' | 'not_found';

/** Takes a key in process, so a secret an op hands back never crosses the wire (agents-pi.withKey). */
export type KeyReceiver = (key: string | undefined) => void;
/** An op's arguments: a JSON object parsed off the wire, or the same shape from a caller inside the service. */
export type OpArgs = { readonly [key: string]: WireValue | KeyReceiver | undefined };
export type CallOp = (op: string, args: OpArgs) => Promise<object>;

export type ToolCall = {
  readonly conversationId: number;
  readonly callId: string;
  readonly taskId: number;
  readonly key: string;
  readonly woken: boolean;
  readonly db: Database;
  readonly engine: RuntimeEngine;
  readonly call: CallOp;
  /** The engine's clock (epoch ms); falls back to `Date.now` when omitted. */
  readonly now?: () => number;
  /** Epoch ms watermark of the latest compaction/context clear; diff caches older than this must force a full resync. */
  readonly clearedBefore?: number;
  readonly controls?: {
    readBlob(ref: string, offset: number): Promise<ToolResult>;
    exportBlob?(ref: string, path: string, overwrite?: boolean): Promise<ToolResult>;
    loadTool(name: string): Promise<ToolResult>;
    loadTools?(names: readonly string[]): Promise<ToolResult>;
    searchTools(query: string): Promise<ToolResult>;
    searchHistory(query: string, limit?: number): Promise<ToolResult>;
    compact(focus?: string): Promise<void>;
    checkpoint(note: string): Promise<void>;
    /** The context window in use, what is left of it, and where summaries start. */
    contextLeft(): Promise<string>;
    /** `summary` with the chat's exact references and the features' summaries, for a fresh window. */
    carried(summary: string): Promise<string>;
  };
  memo<T extends Json>(name: string, candidate: T): Promise<T>;
  readSignal<T>(signal: SignalDef<T>, key: string): Promise<SignalState<T>>;
  output(text: string): void;
  /** Present only during speculative pre-execution; defer side effects (e.g. file observation) until served. */
  readonly onSpeculativeServe?: (fn: (call: ToolCall) => Promise<void>) => void;
};
/** `handoff` continues the run in a fresh context window that holds only this text. */
export type ToolResult = {
  text: string;
  details?: Json;
  structuredOutput?: Json;
  isError?: boolean;
  images?: { data: string; mimeType: string }[];
  durationMs?: number;
  handoff?: string;
};
/** `card`, the title of the person's card the park waits on (keyed `key`), lets a caller outside Pi say so. */
export type ToolPark = { park: { signal: SignalDef<unknown>; key: string; until?: number; card?: string } };
export type LumenTool = {
  readonly name: string;
  readonly description: string;
  readonly parameters: JsonSchema;
  readonly structuredOutputSchema?: JsonSchema;
  readonly replaySafe?: boolean;
  /** False keeps the tool out of the model's offered list right now; executing it anyway refuses in plain words. */
  readonly available?: (db?: Database) => boolean;
  execute(args: never, call: ToolCall): Promise<ToolResult | ToolPark>;
};
export const defineLumenTool = <A>(
  tool: Omit<LumenTool, 'execute'> & { execute(args: A, call: ToolCall): Promise<ToolResult | ToolPark> },
): LumenTool => ({ ...tool, parameters: normalizeToolSchema(tool.parameters) });
export type ToolSpec = { readonly name: string; readonly description: string; readonly parameters: JsonSchema };

export type SectionRead = {
  readonly conversationId: number;
  readonly agent: AgentState | undefined;
  readonly db: Database;
};
/**
 * A system prompt section. `stable` text (guidance that does not change within a chat) leads the prompt in feature order,
 * byte-identical across turns, so provider prompt caches hit; every other section follows them, always present.
 */
export type PromptSection = {
  readonly name: string;
  readonly stable?: boolean;
  render(read: SectionRead): Promise<string | undefined>;
};

/** `bytes`, when given, are the file's contents as the sender checked them: the engine sends those and never reads the path again. */
export type Attachment = { readonly path: string; readonly mime: string; readonly bytes?: Uint8Array };
/**
 * The turn fence (A3-02): a steer names the turn it aims at (`expectedTurnId`, the chat's turn id as chat.send returns it),
 * and every stage that would act on it, chat.send's entry and the engine's admission, refuses it with STALE_TURN once
 * that turn is no longer the chat's, so a late or retried steer never lands in the turn that took over or starts one.
 */
export type Outgoing = {
  requestId: string;
  text: string;
  whenBusy: 'steer' | 'followUp' | 'queue';
  mode?: Delivery;
  attachments?: readonly Attachment[];
  expectedTurnId?: string;
  notify?: { readonly taskId: number; readonly key: string };
};
export const STALE_TURN = 'The turn you were steering has ended. Send your message as a new one.';
export type SendResult = { kind: 'admitted'; submission: number } | { kind: 'queued' };
export type Settled = { status: 'done'; answer: string } | { status: 'unanswered'; reason: string };
/** `calls` (on an assistant entry) and `tool` (on a tool result) name the tool calls, for a transcript another engine reads. */
/** `calls` carry their call ids, and a tool result its call's id (`callId`) and whether it failed. */
export type EntryView = {
  id: number;
  kind: string;
  text: string;
  data: Json | null;
  calls?: { name: string; args: Json; id?: string }[];
  tool?: string;
  callId?: string;
  isError?: boolean;
};
export type FeatureEntry = { readonly kind: string; readonly data: Json };

export type ModelRef = { readonly provider: string; readonly modelId: string };
export type ConversationOptions = {
  readonly key?: string;
  readonly owner?: { readonly conversationId: number; readonly taskId: number };
  readonly model?: ModelRef;
  readonly state?: Partial<AgentState>;
};

/** A side job's model: the person's pick for the role, else a ranked default no pricier than the chat's model. */
export const MODEL_ROLES = ['main', 'judge', 'compaction', 'guardian', 'titles'] as const;
export type ModelRole = (typeof MODEL_ROLES)[number];
export type CompleteRequest = {
  readonly conversationId?: number;
  readonly role?: ModelRole;
  /** Optional isolated sub-session lane (e.g. `'writeup'`) so one-shot completions never collide with `conv:<id>:main`. */
  readonly session?: string;
  readonly system?: string;
  readonly prompt: string;
  readonly schema?: JsonSchema;
  readonly maxTokens?: number;
};
/**
 * What an engine can keep for one model, read at its own edge: a mode it cannot enforce is hidden, never faked. Each
 * engine serves it by op (agents-pi.capabilities, claude.capabilities); chat.settings returns it and refuses the rest.
 */
export type Capabilities = {
  readonly thinking: readonly Thinking[];
  /** The vendor modes it can run (Pi has none). */
  readonly modes?: readonly AgentMode[];
  readonly contextWindow?: number;
};
/** One model an engine can run now, its provider set up, with the thinking levels it takes (chat.models). */
export type EngineModel = {
  readonly provider: string;
  readonly id: string;
  readonly name: string;
  readonly thinking: readonly Thinking[];
};
export type CompleteUsage = {
  readonly input: number;
  readonly output: number;
  readonly reasoning?: number;
  readonly cacheRead?: number;
  readonly cacheWrite?: number;
  /** The prompt the model read: input plus cached tokens. */
  readonly context?: number;
  /** Its price; 0 on a plan, null when the price is unknown. */
  readonly usd?: number | null;
};
export type CompleteResult = { readonly text: string; readonly json: Json | null; readonly usage: CompleteUsage };

export type DeltaOp = readonly ['r' | 's' | 'd' | 'a' | 't' | 'p' | 'm', ...Json[]];
export type Frame = { readonly view: Json } | { readonly ops: readonly DeltaOp[] };
export type OnFrame = (frame: Frame) => void;
export type Unwatch = () => void;
/** History older than a watch window, oldest first; `before` is the entry just older, absent at the transcript's start. */
export type OlderPage = { entries: unknown[]; before?: number };
export type Spend = {
  conversationId: number;
  input: number;
  output: number;
  cacheRead: number;
  cacheWrite: number;
  cost: number;
};
export type OnSpend = (spend: Spend) => void;

export type JudgeModel = (request: CompleteRequest, signal: AbortSignal) => Promise<{ readonly text: string }>;

export type RuntimeEngine = {
  root(): Promise<number>;
  createConversation(options?: ConversationOptions): Promise<number>;
  fork(conversationId: number, atEntry: number): Promise<number>;
  send(conversationId: number, message: Outgoing): Promise<SendResult>;
  /** Whether the input sent under this request id has finished: answered or ended unanswered. False while it waits in
   * the queue or its turn runs. Optional: an engine without it lets callers treat any settled turn as this one. */
  requestSettled?(conversationId: number, requestId: string): Promise<boolean>;
  /** Terminal outcome for the input sent under this request id, or undefined while queued/running or absent. */
  requestOutcome?(conversationId: number, requestId: string): Promise<Settled | undefined>;
  /** Holds a request another engine runs (a vendor agent's turn, its tool calls included) in flight until the release:
   * requestSettled reads false meanwhile, on every engine (CS5-07, OE3-07; contract approved by main). */
  inFlight?(conversationId: number, requestId: string): () => void;
  /** The id of the run going on now in this chat, the same for all its tool rounds; null when none runs. */
  turn?(conversationId: number): Promise<string | null>;
  wait(submission: number): Promise<Settled>;
  /** `context` is text the model reads from this point on, as part of the conversation (the turns another engine ran).
   * When `resetContext` is true, Pi also advances its compaction head boundary to this entry so earlier entries are cut. */
  write(
    conversationId: number,
    entry: LumenEntry | FeatureEntry,
    opts?: { readonly context?: string; readonly resetContext?: boolean },
  ): Promise<void>;
  abort(conversationId: number): Promise<void>;
  idle(conversationId: number): Promise<void>;
  signal<T>(taskId: number, signal: SignalDef<T>, key: string, value: T): Promise<SignalResult>;
  /** Nudges any worker subscribed to `op` via `wakeOn: [{ op }]` out of idle backoff. */
  wakeOp?(op: string): Promise<void> | void;
  /** Ascending from the start, or from entry `from` on. */
  entries(conversationId: number, limit: number, from?: number): Promise<EntryView[]>;
  read<K extends keyof ConversationDocs>(kind: K, conversationId: number): Promise<ConversationDocs[K] | undefined>;
  update<K extends keyof ConversationDocs>(
    kind: K,
    conversationId: number,
    change: (value: ConversationDocs[K]) => void,
  ): Promise<void>;
  tools(conversationId: number): Promise<string[]>;
  setAllowedTools?(conversationId: number, tools: readonly string[] | null): Promise<void>;
  /** Code mode: the model may write a script that calls the chat's tools, which resumes where it was after a crash. */
  codeMode?(conversationId: number, on?: boolean): Promise<boolean>;
  setModel(conversationId: number, model: ModelRef): Promise<void>;
  complete(request: CompleteRequest, signal?: AbortSignal): Promise<CompleteResult>;
  /** The usable model a role would run on for this chat, or undefined when no model here can (D1 model roles). */
  resolveRole?(role: ModelRole, conversationId?: number): Promise<ModelRef | undefined>;
  /** What `model` can do on this engine (thinking levels, context window). */
  capabilities?(model: ModelRef): Promise<Capabilities>;
  /** The models this engine can run now. */
  models?(): Promise<readonly EngineModel[]>;
  compact(conversationId: number, instructions?: string): Promise<void>;
  /** Lumen's compaction summary of `transcript` (a conversation rendered as text, from a vendor engine) on the chat's model. */
  summarize?(conversationId: number, transcript: string, instructions?: string): Promise<string>;
  watch(conversationId: number, from: number | undefined, onFrame: OnFrame): Promise<Unwatch>;
  /** The `limit` entries up to and including `through`, as a watch view carries them (`conversation.older`). */
  older(conversationId: number, through: number, limit: number): Promise<OlderPage>;
  watchDoc(kind: string, key: string | undefined, onFrame: OnFrame): Promise<Unwatch>;
  watchGraph(onFrame: OnFrame): Promise<Unwatch>;
  toolCatalog(conversationId: number): Promise<ToolSpec[]>;
  /** With `interimMs`, a call not done after that long returns `waiting` (on a person's card) or `running`; the same key resumes it. */
  runTool(
    conversationId: number,
    name: string,
    args: { readonly [key: string]: Json },
    key: string,
    opts?: { interimMs?: number },
  ): Promise<ToolResult & { waiting?: { card: string; title: string }; running?: true }>;
  /** Ends a call `runTool` returned as waiting, if it still waits, when nobody will call for its result. */
  abandonTool?(conversationId: number, key: string): Promise<void>;
  /** `judge` answers the goal judge in place of the engine's own model, as a vendor agent's one-shot completion does. */
  checkGuards(conversationId: number, judge?: JudgeModel): Promise<GuardsOutcome>;
  /** The feature prompt sections (goal, task, knowledge and the rest) as one text, for a turn that runs outside Pi (D7 item 3). */
  /** With `part`, only the stable sections (byte-identical within a chat) or only the others ('state'). */
  sections(conversationId: number, part?: 'stable' | 'state'): Promise<string>;
  // Optional until FakeEngine implements them (S1b.3); PiEngine has both.
  watchSpend?(onSpend: OnSpend): Unwatch;
  spend?(conversationId: number): Promise<Spend>;
};
