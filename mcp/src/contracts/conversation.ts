import type { Json } from './json.ts';
import type { MachineSpec } from './records.ts';

export type Level = 'low' | 'medium' | 'high';
/** How often the agent stops to ask the person, and how far it may go beyond the request. Auto Mode: the person is away. */
export const CHECKINS = ['often', 'decisions'] as const;
export const RANGES = ['focused', 'leads', 'explore'] as const;
export type Checkins = (typeof CHECKINS)[number];
export type Range = (typeof RANGES)[number];
export type Style = { checkins: Checkins; auto: boolean; range: Range; verbosity: Level };

/** Agent state stored before version 2 kept curiosity, independence and parallelism. Parallelism is dropped. */
export function upgradeStyle(old: Readonly<Record<string, Json>>): Style {
  const range = old.curiosity === 'low' ? 'focused' : old.curiosity === 'high' ? 'explore' : 'leads';
  const verbosity = old.verbosity === 'low' || old.verbosity === 'high' ? old.verbosity : 'medium';
  return {
    checkins: old.independence === 'low' ? 'often' : 'decisions',
    auto: old.independence === 'high' || old.independence === 'autonomous',
    range,
    verbosity,
  };
}
export type Delivery = 'next-step' | 'new-turn';
export const FRESH_KERNEL = 'fresh';
/** How hard the chat's model thinks (A3-38). Each engine maps it in its adapter; unset is the engine's own default. */
export const THINKING = ['off', 'low', 'medium', 'high', 'xhigh', 'max', 'ultra'] as const;
export type Thinking = (typeof THINKING)[number];
/**
 * A vendor agent's own mode a chat can turn on: Claude Code's ultracode and fast mode, Codex's fast and ultrafast service
 * tiers. fastMode and ultrafast are two speeds of one tier, so turning one on turns the other off.
 */
export const AGENT_MODES = ['ultracode', 'fastMode', 'ultrafast'] as const;
export type AgentMode = (typeof AGENT_MODES)[number];

export type AgentState = {
  backend: string;
  mode: 'notebook' | 'script';
  notebook: string | null;
  kernel: string | null;
  task: string | null;
  idea: string | null;
  style: Style;
  delivery: Delivery;
  compute: { provider: string; spec: MachineSpec | null };
  // The model is the service's own, set by the engine rather than chosen by the person or a workspace default.
  serviceModel?: boolean;
  thinking?: Thinking;
  // The chat's vendor modes; unset keeps the agent's own setting.
  ultracode?: boolean;
  fastMode?: boolean;
  ultrafast?: boolean;
  // Whether Auto Mode may move this chat to another signed-in account of its engine when a plan runs out; absent is off.
  otherAccounts?: boolean;
};

export const defaultAgentState = (): AgentState => ({
  backend: 'pi',
  mode: 'notebook',
  notebook: null,
  kernel: null,
  task: null,
  idea: null,
  style: { checkins: 'decisions', auto: false, range: 'leads', verbosity: 'medium' },
  delivery: 'next-step',
  compute: { provider: 'local', spec: null },
});

export type QueueItem = {
  id: string;
  text: string;
  attachments: string[];
  mode: Delivery;
  hold: { token: string; until: number } | null;
};
/** `paused`: the items and the turn to continue that a pause parked, held until the chat resumes. */
export type QueuePause = { items: QueueItem[]; continuation: string | null };
export type Queue = { items: QueueItem[]; paused?: QueuePause };

export type GuardSkip = { id: string; reason: string };
/**
 * `mark` is the work mark (domain/guards.ts workMark) at the last refused stop; `held` counts every refused stop of the
 * run, work or not; `open` names the checks the last refusal sent, the only ids request_stop may skip.
 */
export type Guards = {
  run: number | null;
  continues: number;
  skips: GuardSkip[];
  mark?: number;
  held?: number;
  open?: string[];
};

export type AcpTool = { title: string; status: string; text: string };
export type AcpLive = { message: string; thinking: string; tools: Record<string, AcpTool> };

export type ConversationDocs = {
  'lumen.agent-state': AgentState;
  'lumen.queue': Queue;
  'lumen.guards': Guards;
  'lumen.acp-live': AcpLive;
};
