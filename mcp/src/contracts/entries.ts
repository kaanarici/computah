import type { ClaimKind, RunState, TaskStatus } from './records.ts';

export type NoticeCode =
  | 'source-drift'
  | 'kernel-restart'
  | 'kernel-died'
  | 'guardrail-skipped'
  | 'guardrail-limit'
  | 'task-faulted'
  | 'task-interrupted'
  | 'stuck'
  | 'source-missing'
  | 'claim-contested'
  | 'unbacked-number';

export type LumenEntry =
  | {
      kind: 'lumen.run';
      data: { run: string; kernel: string; epoch: number; cell: string | null; state: RunState; captures: string[] };
    }
  | { kind: 'lumen.claim'; data: { claim: string; kind: ClaimKind; statement: string; by: 'person' | 'agent' } }
  | {
      kind: 'lumen.task';
      data: { task: string; change: 'created' | 'edited' | 'status' | 'variable'; status: TaskStatus };
    }
  | { kind: 'lumen.notice'; data: { code: NoticeCode; text: string; refs: string[] } }
  | {
      kind: 'lumen.acp';
      data: {
        kind: 'message' | 'thought' | 'tool' | 'plan';
        text: string;
        toolCallId: string | null;
        title: string | null;
        status: string | null;
      };
    };

type LumenEntryKind = LumenEntry['kind'];
export const LUMEN_ENTRY_KINDS: readonly LumenEntryKind[] = [
  'lumen.run',
  'lumen.claim',
  'lumen.task',
  'lumen.notice',
  'lumen.acp',
];
