import { HostError, type Caller, type HostOp } from '../contracts/host.ts';

// Every op, folder or global, takes the same decoded-later arguments: HostOp's.
type OpArgs = Parameters<HostOp>[0];

/** D5.5: answering a card, a question or a plan is the person's, so only the app's own connection may do it. */
export const personOnly =
  <Ctx extends { readonly caller?: Caller }>(op: (args: OpArgs, ctx: Ctx) => Promise<object>) =>
  (args: OpArgs, ctx: Ctx) =>
    ctx?.caller === 'app'
      ? op(args, ctx)
      : Promise.reject(new HostError('refused', 'Only the person, in the Lumen app, can do this.'));

/** True when the op was invoked directly by Lumen's own desktop app connection. */
export const isAppCaller = (ctx?: { readonly caller?: Caller }): boolean => ctx?.caller === 'app';

/** Allows only Lumen's own desktop app or internal workspace op routing, refusing remote clients and external agents. */
export const appOrInternalOnly =
  <Ctx extends { readonly caller?: Caller }>(
    op: (args: OpArgs, ctx: Ctx) => Promise<object>,
    message = 'Only Lumen chat operations may run this action.',
  ) =>
  (args: OpArgs, ctx: Ctx) =>
    ctx?.caller === 'app' || ctx?.caller === 'internal'
      ? op(args, ctx)
      : Promise.reject(new HostError('refused', message));
