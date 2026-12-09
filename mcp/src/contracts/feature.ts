import type { ComputeProvider } from './compute.ts';
import type { LumenTool, PromptSection } from './engine.ts';
import type { Gate } from './gates.ts';
import type { GuardCheck } from './guards.ts';
import type { GlobalOp, HostOps } from './host.ts';
import type { JsonSchema } from './json.ts';
import type { AppSettingsReader, ModelConfiguration, PlanAuth } from './models.ts';
import type { AttentionSource, TurnEngine } from './ports.ts';
import type { SignalDef } from './signals.ts';
import type { Sql } from './sql.ts';
import type { Worker } from './workers.ts';

export type Migration = { readonly version: number; up(tx: Sql): Promise<void> };
export type EntryDecl = { readonly kind: string; readonly schema: JsonSchema };
export type FeatureNamespace = {
  readonly name?: string;
  readonly description: string;
  readonly instructions?: string;
};

export type Feature = {
  readonly id: string;
  readonly order: number;
  readonly namespace?: FeatureNamespace;
  readonly migrations?: readonly Migration[];
  readonly entries?: readonly EntryDecl[];
  readonly signals?: readonly SignalDef<unknown>[];
  readonly tools?: readonly LumenTool[];
  readonly sections?: readonly PromptSection[];
  readonly summaries?: readonly PromptSection[];
  /** The prompt for the prose half of a compaction summary; the service appends the summaries and exact references. */
  readonly compaction?: string;
  readonly guards?: readonly GuardCheck[];
  readonly gates?: readonly Gate[];
  readonly workers?: readonly Worker[];
  readonly ops?: HostOps;
  // Ops a request without `folder` reaches; with a folder the same name goes to `ops`.
  readonly globalOps?: Readonly<Record<string, GlobalOp>>;
  readonly turnEngines?: readonly TurnEngine[];
  readonly attentionSources?: readonly AttentionSource[];
  readonly compute?: readonly ComputeProvider[];
  readonly keys?: {
    read(provider: string): Promise<string | undefined>;
    list(): Promise<readonly string[]>;
    /** A subscription sign-in's access token, fresh for this request; it wins over an API key for that provider. */
    oauth?(provider: string): Promise<string | undefined>;
    /** Receives Pi's own refresh and sign-in flows, so the key store keeps subscription sign-ins without importing Pi. */
    usePlans?(plans: PlanAuth): void;
  };
  readonly models?: ModelConfiguration;
  readonly appSettings?: AppSettingsReader;
  /** Receives the collected settings reader; a feature keeps it in its own instance, never in contract module state. */
  useAppSettings?(reader: AppSettingsReader): void;
  /** Optional cleanup hook invoked when the host closes all workspaces. */
  close?(): Promise<void> | void;
};

export const defineFeature = (feature: Feature): Feature => feature;
