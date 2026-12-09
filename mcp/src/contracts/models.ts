import type { ModelRef, ModelRole } from './engine.ts';
import type { SignalDef } from './signals.ts';
import type { Database } from './sql.ts';

/** The app-wide agent settings the service keeps outside every workspace. */
export type AppSettings = {
  readonly language: string | null;
  readonly compactionTokens: number | null;
  readonly webSearch: boolean;
  readonly webFetch: boolean;
  readonly webPreflightSkip: boolean;
  readonly searchSource: 'brave' | 'off';
  readonly notifyNeedsYou: boolean;
  readonly notifyFinish: boolean;
  readonly sounds: boolean;
  readonly followUp: 'queue' | 'send' | 'ask';
};
export type AppSettingKey = keyof AppSettings;
export type AppSettingsChange = { readonly revision: number; readonly key: AppSettingKey; readonly text: string };
export type AppSettingsSnapshot = {
  readonly values: AppSettings;
  readonly revision: number;
  /** Recent changes, oldest first; a runtime compares a conversation's last announced revision against them. */
  readonly changes: readonly AppSettingsChange[];
};
/** The settings feature's in-process reader, passed to the runtime through the feature collection (never imported there). */
export type AppSettingsReader = {
  read(): AppSettingsSnapshot;
  refresh(): Promise<void>;
};

export const DEFAULT_APP_SETTINGS: AppSettings = {
  language: null,
  compactionTokens: null,
  webSearch: true,
  webFetch: true,
  webPreflightSkip: false,
  searchSource: 'brave',
  notifyNeedsYou: true,
  notifyFinish: true,
  sounds: true,
  followUp: 'ask',
};
/** A snapshot with the untouched defaults, for a feature used where no settings feature was collected. */
export const defaultAppSettingsSnapshot = (): AppSettingsSnapshot => ({
  values: { ...DEFAULT_APP_SETTINGS },
  revision: 0,
  changes: [],
});

export type ModelEndpoint = {
  readonly id: string;
  readonly name: string;
  readonly baseUrl: string;
  readonly models: readonly string[];
  readonly dialect?: 'plain' | 'strict';
};

export type ModelKeySource = {
  /** The current minted key, or a failure that names the provider without the command's output. */
  readonly current: () => Promise<string>;
  /** Drops the cached key, so the next `current` mints again. */
  readonly invalidate: () => void;
};

export type ModelProviderSettings = {
  readonly baseUrl?: string | null;
  readonly auth?: 'x-api-key' | 'bearer' | null;
  readonly aliases?: Readonly<Record<string, string>>;
  readonly headers?: Readonly<Record<string, string>>;
  readonly keySource?: ModelKeySource;
  /** Lumen's own Sign in with ChatGPT token: the provider's requests go to OpenAI's public Responses API with it. */
  readonly siwc?: () => Promise<string | undefined>;
};

export type ModelFailure = { readonly stop: string; readonly message: string };

export type ModelUsage = {
  readonly input: number;
  readonly output: number;
  readonly reasoning?: number;
  readonly cacheRead?: number;
  readonly cacheWrite?: number;
  readonly totalTokens?: number;
};

export type ModelTurn = {
  readonly conversation: number;
  readonly reason: 'answer' | 'terminate' | 'failed' | 'aborted';
  readonly answer: string;
  readonly run?: number;
  readonly model?: ModelRef;
  readonly failure?: ModelFailure;
  readonly usage?: ModelUsage;
  readonly models?: Readonly<Record<string, ModelUsage>>;
  /** Each model response of the run, in order; `context` is the prompt it read, `usd` null an unknown price. */
  readonly responses?: readonly ModelResponse[];
  /** The service process that audited the turn (PROCESS_RUN). */
  readonly origin?: string;
};

export type ModelResponse = ModelUsage & {
  readonly provider: string;
  readonly model: string;
  readonly route: 'plan' | 'key' | 'env' | 'endpoint';
  readonly context: number;
  /** The model's context window, when the catalog knows it. */
  readonly window?: number;
  readonly usd: number | null;
};

export type ModelEndpointRegistry = {
  readonly reserved: ReadonlySet<string>;
  update(endpoint: ModelEndpoint, remove: boolean): void;
};

export type SubscriptionCatalogModel = { readonly slug: string; readonly display_name: string };

export type ModelConfiguration = {
  readProvider(db: Database, provider: string): Promise<ModelProviderSettings>;
  connectEndpoints(db: Database, registry: ModelEndpointRegistry): Promise<void>;
  /** A model advertised by a signed-in subscription catalog (e.g. OpenAI SIWC GET /v1/models) outside Pi's static list. */
  subscriptionModel?(provider: string, id: string): SubscriptionCatalogModel | undefined;
  /** The person's own pick for a role, as provider/model, or undefined for the ranked default. */
  roleModel?(db: Database, role: ModelRole): Promise<string | undefined>;
  readonly turns?: SignalDef<ModelTurn>;
  /** The usage account (Account.account) a request on this provider and route goes out on, null when not known. */
  accountOf?(provider: string, route: 'plan' | 'key'): Promise<string | null>;
};

/** A subscription sign-in's tokens; `expires` is epoch milliseconds. */
export type PlanCredential = { readonly access: string; readonly refresh: string; readonly expires: number };
/** Pi's own sign-in flows for one subscription provider, which the runtime lends the feature that keeps the sign-ins. */
export type PlanFlows = {
  refresh(credential: PlanCredential, signal: AbortSignal): Promise<PlanCredential>;
  login(interaction: {
    readonly signal: AbortSignal;
    notify(event: { readonly type: string; readonly userCode?: string; readonly verificationUri?: string }): void;
    prompt(): Promise<string>;
  }): Promise<PlanCredential>;
};
export type PlanAuth = (provider: 'openai-codex' | 'xai') => Promise<PlanFlows>;
