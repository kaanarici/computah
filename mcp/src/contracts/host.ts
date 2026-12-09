import type { CallOp, OpArgs, RuntimeEngine } from './engine.ts';
import type { WireValue } from './json.ts';
import type { Database } from './sql.ts';

export type HostErrorCode = 'invalid' | 'not_found' | 'busy' | 'conflict' | 'refused' | 'failed';

export class HostError extends Error {
  readonly code: HostErrorCode;
  constructor(code: HostErrorCode, message: string) {
    super(message);
    this.code = code;
  }
}

export const refuse = (message: string): never => {
  throw new HostError('refused', message);
};

export type HostEvent = { readonly event: string; readonly [field: string]: WireValue | undefined };
type EmitEvent = (event: HostEvent) => void;
type SendTo = (connectionId: string, event: HostEvent) => boolean;

// Who sent an op (D5.5): the app's own connection, which showed the key the app handed the service it started; any
// other client holding service.json's token; the service itself (a tool, a worker, another op); or a scoped
// external agent authenticated via PeerAuth. Only 'app' may answer a card. A context without one is not the app.
export type Caller = 'app' | 'client' | 'internal' | 'external-agent';
export type TurnOrigin = 'human' | 'app' | 'agent';

export type WorkspaceHandle = { readonly folder: string; readonly engine: RuntimeEngine; readonly db: Database };
export type OpContext = {
  readonly workspace: WorkspaceHandle;
  readonly emit: EmitEvent;
  readonly sendTo?: SendTo;
  readonly hold?: (key: string) => () => void;
  readonly call?: CallOp;
  readonly caller?: Caller;
  readonly turnOrigin?: TurnOrigin;
  // The wire request this op serves, kept through the ops it calls: an event it raises (trust.needed) names the request,
  // so the client can tell which of its replies the event explains.
  readonly request?: WireRequest;
  // The wire connection that asked, kept through the ops it calls: a stable id, and a hook that runs once when that
  // connection closes, so a feature reclaims what a dropped client left behind (D5).
  readonly connection?: Connection;
};
export type WireRequest = { readonly id: WireValue | undefined; readonly op: string };
export type Principal = { readonly id: string; readonly device?: string };
export type Connection = {
  readonly id: string;
  readonly principal?: Principal;
  readonly allowOps?: readonly string[];
  readonly workspaces?: readonly string[];
  readonly sendTo?: SendTo;
  onClose(run: () => void): void;
};
export type HostOp = (args: OpArgs, ctx: OpContext) => Promise<object>;
export type HostOps = Readonly<Record<string, HostOp>>;
// An op served with no folder: it touches only state outside every workspace (the keychain, the home config folder,
// the device registry). Its events carry no folder and reach every connected client (D5.2).
// `call` reaches a folder op on the folder its arguments name, as the service itself (the D3 gate for a path the op is
// given). `connection` is the wire connection that asked, as on OpContext.
export type GlobalContext = {
  readonly emit: EmitEvent;
  readonly sendTo?: SendTo;
  /** Present when the originating connection is workspace-scoped; global ops must filter cross-workspace reads through it. */
  readonly allowWorkspace?: (folderOrId: string) => boolean;
  readonly caller: Caller;
  readonly turnOrigin?: TurnOrigin;
  readonly call?: CallOp;
  readonly connection?: Connection;
};
export type GlobalOp = (args: OpArgs, ctx: GlobalContext) => Promise<object>;
