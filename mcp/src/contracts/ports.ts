import type { Thinking } from './conversation.ts';
import type { OpContext } from './host.ts';
import type { Json } from './json.ts';
import type { Database } from './sql.ts';

type JsonRecord = { readonly [key: string]: Json | undefined };

export type ExecutionTarget = {
  readonly engine: string;
  readonly provider: string;
  readonly route: string;
  readonly accountId?: string | null;
  readonly modelId: string;
  readonly thinking?: Thinking | string | null;
  readonly agentProfile?: string;
};

export type AgentProfile = {
  readonly id: string;
  readonly allowedTools?: readonly string[];
  readonly deniedTools?: readonly string[];
  readonly systemSuffix?: string;
};

export type SessionBinding = {
  readonly sessionId: string;
  readonly conversationId: number;
  readonly placeId: string;
  readonly target: ExecutionTarget;
  readonly profile?: AgentProfile;
};

export type TurnEngineModel = {
  readonly id: string;
  readonly provider: string;
  readonly label?: string;
};

export type TurnEngineMessage = {
  readonly text: string;
  readonly attachments?: readonly unknown[];
};

export type TurnEngineSendResult = {
  readonly ok: boolean;
  readonly status: string;
  readonly detail?: string;
};

export type TurnEngine = {
  readonly id: string;
  capabilities(model?: string): Promise<JsonRecord>;
  models(): Promise<readonly TurnEngineModel[]>;
  send(ctx: OpContext, session: SessionBinding, message: TurnEngineMessage): Promise<TurnEngineSendResult>;
  stop(ctx: OpContext, conversationId: number): Promise<void>;
};

export type AttentionItem = {
  readonly id: string;
  readonly kind: 'approval' | 'question' | 'review';
  readonly conversationId?: number;
  readonly title: string;
  readonly body?: string;
  readonly actionHash?: string;
  readonly createdAt: number;
  readonly data?: JsonRecord;
};

export type AttentionSource = {
  readonly id: string;
  pending(db: Database, folder?: string): Promise<readonly AttentionItem[]>;
};
