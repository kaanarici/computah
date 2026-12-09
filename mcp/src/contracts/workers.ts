import type { ComputeProvider } from './compute.ts';
import type { CallOp, RuntimeEngine } from './engine.ts';
import type { HostEvent } from './host.ts';
import type { Json } from './json.ts';
import type { SignalDef } from './signals.ts';
import type { Database } from './sql.ts';

export const WORKER_FAILURE_LIMIT = 5;

export type WakeOn =
  | { readonly signal: SignalDef<unknown>; readonly key?: string }
  | { readonly op: string }
  | { readonly everyMs: number };
export type Wake =
  | { readonly kind: 'start' }
  | { readonly kind: 'signal'; readonly signal: string; readonly key: string; readonly value: Json }
  | { readonly kind: 'op'; readonly op: string }
  | { readonly kind: 'timer'; readonly at: number };
export type WorkerStepResult = void | { readonly sleepMs?: number };
export type WorkerContext = {
  readonly worker: string;
  readonly key: string;
  readonly wake: Wake;
  readonly engine: RuntimeEngine;
  readonly db: Database;
  readonly compute?: ReadonlyMap<string, ComputeProvider>;
  readonly call: CallOp;
  readonly emit?: (event: HostEvent) => void;
  readonly signal?: AbortSignal;
  memo<T extends Json>(name: string, candidate: T): Promise<T>;
};
export type Worker = {
  readonly id: string;
  readonly wakeOn: readonly WakeOn[];
  /** Read outstanding work from durable state. Coalesced signals keep the latest wake, and interrupted steps may replay. */
  step(ctx: WorkerContext): Promise<WorkerStepResult>;
};
