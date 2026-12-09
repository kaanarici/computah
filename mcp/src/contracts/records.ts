import type { Json } from './json.ts';

export type ClaimKind = 'value' | 'figure' | 'table' | 'quote' | 'finding' | 'note' | 'live';
export type ReviewState = 'unreviewed' | 'verified' | 'contested' | 'stale' | 'retracted';
export type SourceStatus = 'ok' | 'diverged' | 'missing' | 'foreign';
export type Priority = 'low' | 'medium' | 'high';
export type AssociationKind = 'related' | 'contradicts';
export type Author = { kind: 'person' } | { kind: 'agent'; conversation: number; callId: string };
export type FileQuote = {
  path: string;
  lines: [number, number] | null;
  page: number | null;
  text: string;
  fileSha: string;
  /** The file's digest when drift found the quoted text again after it changed; `fileSha` stays the one quoted. */
  revalidatedSha?: string;
};
export type ChatQuote = { conversation: number; message: number; text: string; messageSha: string; path?: undefined };
/** A quote from a page of a paper the service read; it has no `path`, so file drift never rechecks it. */
export type PaperQuote = { paper: string; page: number; text: string; sha: string; path?: undefined };
export type Quote = FileQuote | ChatQuote | PaperQuote;

export type Claim = {
  id: string;
  kind: ClaimKind;
  statement: string;
  review: ReviewState;
  priority: Priority;
  requestedPriority: Priority | null;
  sourceStatus: SourceStatus;
  quote: Quote | null;
  notes: string;
  author: Author;
  researchTask: string | null;
  captures: string[];
  sources: string[];
  createdAt: number;
  updatedAt: number;
};

export type CaptureType = 'number' | 'string' | 'boolean' | 'null' | 'list' | 'table' | 'figure' | 'summary';
export type Capture = {
  id: string;
  run: string;
  kernel: string;
  epoch: number;
  name: string;
  type: CaptureType;
  value: Json;
  valueSha: string;
  size: number;
  blob: string | null;
  codeSha: string;
  cell: string | null;
  notebook: string | null;
  notebookSha: string | null;
  executionCount: number | null;
  conversation: number | null;
  callId: string | null;
  provider: string;
  machine: string | null;
  frozen: Record<string, string>;
  at: number;
};

export type TaskKind = 'work' | 'idea';
export type TaskStatus = 'planned' | 'in_progress' | 'completed' | 'failed' | 'cancelled' | 'paused';
export type Variable = {
  name: string;
  state: 'open' | 'filled' | 'skipped';
  capture: string | null;
  reason: string | null;
};
export type ResearchTask = {
  id: string;
  kind: TaskKind;
  title: string;
  objective: string;
  status: TaskStatus;
  assignee: number | null;
  dependsOn: string[];
  variables: Variable[];
  result: string | null;
  notes: string;
  createdAt: number;
  updatedAt: number;
};

export type KernelState = 'starting' | 'ready' | 'busy' | 'dead' | 'ended';
export type RunState = 'queued' | 'running' | 'ok' | 'error' | 'interrupted' | 'died' | 'not-run';
export type RunSource =
  // `code` is the text the run executed: the cell as the person or agent saw it when they ran it.
  | { kind: 'cells'; notebook: string; cells: string[]; code?: string }
  | { kind: 'code'; code: string }
  | { kind: 'script'; path: string; args: string[] };
export type Requester = { kind: 'person' } | { kind: 'agent'; conversation: number; taskId: number };
export type MachineSpec = {
  cpu: number | null;
  memoryGb: number | null;
  gpu: string | null;
  gpuCount?: number | null;
  diskGb: number | null;
  image: string | null;
  idleStopMinutes: number;
};
export type Kernel = {
  id: string;
  notebook: string | null;
  script: string | null;
  provider: string;
  machine: string | null;
  epoch: number;
  state: KernelState;
  endReason: string | null;
  clearNo: number;
};
export type Run = {
  id: string;
  kernel: string;
  source: RunSource;
  capture: string[];
  requester: Requester;
  epoch: number;
  clearNo: number;
  state: RunState;
  reason: string | null;
  sourceSha: string | null;
  queuedAt: number;
  startedAt: number | null;
  endedAt: number | null;
  signalledAt: number | null;
};
