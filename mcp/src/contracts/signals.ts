import type { JsonSchema } from './json.ts';

export type SignalDef<T> = {
  readonly name: string;
  readonly version: number;
  readonly schema: JsonSchema;
  readonly '~value'?: T;
};

const strings = { type: 'array', items: { type: 'string' } } as const;
const object = (properties: Record<string, JsonSchema>): JsonSchema => ({
  type: 'object',
  properties,
  required: Object.keys(properties),
  additionalProperties: false,
});

export type KernelRunDoneValue = {
  status: 'ok' | 'error' | 'interrupted' | 'died' | 'cleared';
  captureIds: string[];
  rejected: { name: string; reason: string }[];
  outputRef: string;
  /** Set when the person moved the run to the background (chat.background): the id it runs under there. */
  moved?: string;
};
const runDone = {
  status: { enum: ['ok', 'error', 'interrupted', 'died', 'cleared'] },
  captureIds: strings,
  rejected: { type: 'array', items: object({ name: { type: 'string' }, reason: { type: 'string' } }) },
  outputRef: { type: 'string' },
} satisfies Record<string, JsonSchema>;
export const KernelRunDone: SignalDef<KernelRunDoneValue> = {
  name: 'lumen.kernel-run-done',
  version: 1,
  schema: { ...object(runDone), properties: { ...runDone, moved: { type: 'string' } } },
};

export const PlanChanged: SignalDef<{ tasks: string[] }> = {
  name: 'lumen.plan-changed',
  version: 1,
  schema: object({ tasks: strings }),
};
export const FilesChanged: SignalDef<{ paths: string[] }> = {
  name: 'lumen.files-changed',
  version: 1,
  schema: object({ paths: strings }),
};
// `seal` is this install's mark on the answer (domain/seal.ts): the engine adds it when it delivers the signal, and an
// answer without it, as a copied database carries one, reads as a decline (D2).
export const ApprovalDecision: SignalDef<{ allow: boolean; seal?: string }> = {
  name: 'lumen.approval',
  version: 1,
  schema: {
    type: 'object',
    properties: { allow: { type: 'boolean' }, seal: { type: 'string' } },
    required: ['allow'],
    additionalProperties: false,
  },
};

export type RunSettledValue = {
  conversation: number;
  reason: 'answer' | 'terminate' | 'failed' | 'aborted';
  answer: string;
  startedAt?: number;
};
const runSettled = {
  conversation: { type: 'integer' },
  reason: { enum: ['answer', 'terminate', 'failed', 'aborted'] },
  answer: { type: 'string' },
} satisfies Record<string, JsonSchema>;
export const RunSettled: SignalDef<RunSettledValue> = {
  name: 'lumen.run-settled',
  version: 1,
  schema: { ...object(runSettled), properties: { ...runSettled, startedAt: { type: 'integer' } } },
};
export type ToolSettledValue = { conversation: number; tool: string; callId: string; isError: boolean };
export const ToolSettled: SignalDef<ToolSettledValue> = {
  name: 'lumen.tool-settled',
  version: 1,
  schema: object({
    conversation: { type: 'integer' },
    tool: { type: 'string' },
    callId: { type: 'string' },
    isError: { type: 'boolean' },
  }),
};

export type SubmissionSettledValue = {
  submission: number;
  conversation: number;
  status: 'done' | 'unanswered';
  answer: string;
  reason: string;
};
export const SubmissionSettled: SignalDef<SubmissionSettledValue> = {
  name: 'pi.submission-settled',
  version: 1,
  schema: object({
    submission: { type: 'integer' },
    conversation: { type: 'integer' },
    status: { enum: ['done', 'unanswered'] },
    answer: { type: 'string' },
    reason: { type: 'string' },
  }),
};

/** Durable submission-settled signal emitted by vendor (Claude SDK / ACP) turns to wake parked tools such as `delegate`. */
export const AcpSubmissionSettled: SignalDef<SubmissionSettledValue> = {
  name: 'lumen.acp-submission-settled',
  version: 1,
  schema: SubmissionSettled.schema,
};

type ComputeJobDoneValue = {
  status: 'exited' | 'stopped' | 'timed_out' | 'failed' | 'lost';
  exitCode: number;
};
export const ComputeJobDone: SignalDef<ComputeJobDoneValue> = {
  name: 'lumen.compute-job-done',
  version: 1,
  schema: object({
    status: { enum: ['exited', 'stopped', 'timed_out', 'failed', 'lost'] },
    exitCode: { type: 'integer' },
  }),
};
