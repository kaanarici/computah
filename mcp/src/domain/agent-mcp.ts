import { randomBytes, timingSafeEqual } from 'node:crypto';
import { createServer, type IncomingMessage, type Server, type ServerResponse } from 'node:http';
import type { Readable, Writable } from 'node:stream';
import { Data, Effect, Schema } from 'effect';
import type { Database } from '../contracts/sql.ts';
import { HostError } from '../contracts/host.ts';
import { normalizeToolSchema, type Json } from '../contracts/json.ts';
import { readResource, RESOURCES, StateError, type Target } from './agent-resources.ts';

const PROTOCOL_VERSION = '2025-06-18';
const MAX_MESSAGE_BYTES = 16 * 1024 * 1024;
export const INSTRUCTIONS =
  'Lumen research tools. Evidence comes only from values captured by run or run_cells and from quotes the service read. ' +
  'After your context is compacted, read lumen://state/task and lumen://state/knowledge before you continue.';

// Monotonic per-conversation tool dispatch counter (R-027 replay-safety fence): incremented synchronously at
// dispatch before `engine.runTool` or native vendor tools execute, so mid-turn crash recovery fails closed even
// if the subprocess dies before emitting a transcript entry.
const dispatches = new WeakMap<Database, Map<number, number>>();
export const recordToolDispatch = (db: Database, conversationId: number): void => {
  const byConv = dispatches.get(db) ?? dispatches.set(db, new Map()).get(db)!;
  byConv.set(conversationId, (byConv.get(conversationId) ?? 0) + 1);
};
export const toolDispatchCount = (db: Database, conversationId: number): number =>
  dispatches.get(db)?.get(conversationId) ?? 0;

/** The tool a reshaped catalog offers for the tools it leaves out (see Target.catalog). */
export const RUN_TOOL = 'run_tool';

class RpcError extends Data.TaggedError('RpcError')<{
  readonly code: number;
  readonly message: string;
  readonly httpStatus?: number;
}> {}
class ListenError extends Data.TaggedError('ListenError')<{ readonly cause: unknown }> {}

const Id = Schema.Union([Schema.String, Schema.Number]);
const Params = Schema.Record(Schema.String, Schema.MutableJson);
const Request = Schema.Struct({
  jsonrpc: Schema.Literal('2.0'),
  id: Schema.optional(Id),
  method: Schema.String,
  params: Schema.optional(Params),
});
const CallParams = Schema.Struct({ name: Schema.String, arguments: Schema.optional(Params) });
const ReadParams = Schema.Struct({ uri: Schema.String });

const decodeCall = Schema.decodeUnknownEffect(CallParams);
const decodeRead = Schema.decodeUnknownEffect(ReadParams);
const decodeRequest = Schema.decodeUnknownEffect(Request);
const invalidParams = Effect.mapError((e: Schema.SchemaError) => new RpcError({ code: -32602, message: String(e) }));
/** A request's params as its transport delivered them, not decoded yet: each method decodes them with its own schema. */
type RawParams = Parameters<typeof decodeCall>[0];

const engineCall = <A>(run: () => Promise<A>) =>
  Effect.tryPromise({
    try: run,
    catch: (e) => new RpcError({ code: -32603, message: e instanceof Error ? e.message : String(e) }),
  });

export type Address = { readonly url: string; readonly token: string };
/** serveHttp's address, interim-answer detector, and whether any MCP tool call is in flight or parked. */
type Served = Address & {
  readonly interim: (reported: string) => boolean;
  readonly busy: () => boolean;
  readonly waiting: () => boolean;
};

/** MCP clients give up on a call after a fixed timeout (Claude Code's is about 40 s), so a call still waiting on the
 * person or still at work answers well before that; the agent calls again with the same arguments and picks it up. */
const INTERIM_MS = 15_000;
/**
 * The key of each same call (tool and arguments) whose final answer is not delivered yet; per same call, its requests in
 * flight and the final answers owed to requests that did not get theirs (cancelled, or lost on the way).
 */
export type Calls = {
  readonly interimMs: number;
  readonly parked: Map<string, string>;
  closing: boolean;
  readonly interims: Map<string, number>;
  readonly flying: Map<string, number>;
  readonly owed: Map<string, number>;
  readonly waiting: Set<string>;
};
export const calls = (interimMs = INTERIM_MS): Calls => ({
  interimMs,
  parked: new Map(),
  closing: false,
  interims: new Map(),
  flying: new Map(),
  owed: new Map(),
  waiting: new Set(),
});
const count = (map: Map<string, number>, key: string, by: number) => {
  const n = (map.get(key) ?? 0) + by;
  if (n > 0) map.set(key, n);
  else map.delete(key);
};

/** Whether a reported tool result is one of the interim answers handed out (each counts once), by its text. */
export function interimOf(pending: Calls, reported: string) {
  const text = [...pending.interims.keys()].find((t) => reported.trimEnd().endsWith(t.trimEnd()));
  if (text === undefined) return false;
  const left = pending.interims.get(text)! - 1;
  if (left) pending.interims.set(text, left);
  else pending.interims.delete(text);
  return true;
}
/** Marks an interim answer (still waiting on the person, still running): the call has not finished, so it is not work done. */
export const PENDING = 'lumen/pending';

const canonical = (value: Schema.MutableJson): Schema.MutableJson =>
  Array.isArray(value)
    ? value.map(canonical)
    : value && typeof value === 'object'
      ? Object.fromEntries(
          Object.entries(value)
            .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
            .map(([k, v]) => [k, canonical(v)]),
        )
      : value;

/** Whether a final answer reached the agent, told once it did or did not; `owe` is for a transport that learns only later that it did not. */
export type Delivered = (owe: () => void) => boolean | Promise<boolean>;

type ToolImage = { readonly data: string; readonly mimeType: string };
type FinishedToolResult = {
  readonly text: string;
  readonly isError?: boolean;
  readonly details?: Json;
  readonly images?: readonly ToolImage[];
};

function formatToolContent(result: FinishedToolResult) {
  const images = Array.isArray(result.images)
    ? result.images.map((img) => ({ type: 'image' as const, data: img.data, mimeType: img.mimeType }))
    : [];
  return [{ type: 'text' as const, text: result.text }, ...images];
}

function finalizeToolResult(pending: Calls, result: FinishedToolResult) {
  const content = formatToolContent(result);
  const details = result.details;
  if (details && typeof details === 'object' && !Array.isArray(details) && details.waiting === true) {
    pending.interims.set(result.text, (pending.interims.get(result.text) ?? 0) + 1);
    return { content, isError: result.isError ?? false, _meta: { [PENDING]: true } };
  }
  return { content, isError: result.isError ?? false };
}

export const handle = (
  target: Target,
  nonce: string,
  method: string,
  params: RawParams,
  id: string | number | undefined,
  pending: Calls = calls(),
  session = nonce,
  delivered: Delivered = () => true,
) =>
  Effect.gen(function* () {
    switch (method) {
      case 'initialize':
        return {
          protocolVersion: PROTOCOL_VERSION,
          capabilities: target.resources === false ? { tools: {} } : { tools: {}, resources: {} },
          serverInfo: { name: 'lumen', version: '0.1.0' },
          instructions: target.instructions ?? INSTRUCTIONS,
        };
      case 'ping':
        return {};
      case 'tools/list': {
        const all = yield* engineCall(() => target.engine.toolCatalog(target.conversationId));
        const tools = target.catalog ? yield* engineCall(() => Promise.resolve(target.catalog!(all))) : all;
        return {
          tools: tools.map((t) => ({
            name: t.name,
            description: t.description,
            inputSchema: normalizeToolSchema(t.parameters),
          })),
        };
      }
      case 'tools/call': {
        recordToolDispatch(target.db, target.conversationId);
        const asked = yield* decodeCall(params).pipe(invalidParams);
        // `run_tool` carries a tool the agent was not shown; it runs as that tool, through the same gates.
        const call =
          target.catalog && asked.name === RUN_TOOL
            ? yield* decodeCall({ name: asked.arguments?.name, arguments: asked.arguments?.arguments ?? {} }).pipe(
                invalidParams,
              )
            : asked;
        if (pending.closing) return yield* new RpcError({ code: -32603, message: 'the Lumen session is closing' });
        // Calls with the same tool and arguments share a key until the call's final answer has reached the agent with no
        // identical request still in flight or owed it, however long that takes, so a retry after an interim answer (or a
        // duplicate sent alongside it) reaches the same call and the person gets one card. After that, a repeat is a new
        // run. When the agent session ends or is stopped, the calls still owed are abandoned and run nothing.
        const same = yield* Effect.try({
          try: () => `${session}\n${JSON.stringify([call.name, canonical(call.arguments ?? {})])}`,
          catch: () => new RpcError({ code: -32602, message: 'arguments are nested too deeply' }),
        });
        let key = pending.parked.get(same);
        if (key === undefined)
          pending.parked.set(same, (key = `mcp:${target.conversationId}:${nonce}:${JSON.stringify(id)}`));
        // A request that comes while an answer is owed is that answer's retry: it takes the debt on, and pays it only if the
        // final answer reaches the agent. A result whose request is gone (the client hung up) stays owed for the next retry.
        const claimed = pending.owed.has(same);
        if (claimed) count(pending.owed, same, -1);
        count(pending.flying, same, 1);
        const owe = () => {
          count(pending.owed, same, 1);
          if (!pending.parked.has(same)) pending.parked.set(same, key);
        };
        const end = (given: boolean) => {
          count(pending.flying, same, -1);
          if (!given) owe();
          else if (!pending.flying.has(same) && !pending.owed.has(same) && pending.parked.get(same) === key)
            pending.parked.delete(same);
        };
        // An interim answer leaves the call parked for the retry it asks for, and hands a debt it took on back.
        const settle = (final: boolean) =>
          Effect.sync(() => {
            if (!final) return (count(pending.flying, same, -1), claimed && count(pending.owed, same, 1));
            const given = delivered(owe);
            if (typeof given === 'boolean') end(given);
            else void given.then(end, () => end(false));
          });
        const result = yield* Effect.tryPromise({
          try: () =>
            target.engine.runTool(target.conversationId, call.name, call.arguments ?? {}, key, {
              interimMs: pending.interimMs,
            }),
          catch: (e) => (e instanceof HostError ? e : new RpcError({ code: -32603, message: String(e) })),
        }).pipe(
          Effect.catchIf(
            (e): e is HostError => e instanceof HostError,
            (e) => Effect.succeed({ text: e.message, isError: true }),
          ),
          Effect.tapError(() => (pending.waiting.delete(same), settle(true))),
        );
        const waiting = 'waiting' in result ? result.waiting : undefined;
        if (waiting) pending.waiting.add(same);
        else pending.waiting.delete(same);
        const interim = waiting
          ? `Waiting for the person to answer in the Lumen chat: "${waiting.title}" ` +
            `Call ${asked.name} again with the same arguments to wait for their answer and get the result.`
          : 'running' in result && result.running
            ? `${asked.name} is still running. Call it again with the same arguments to wait for its result; ` +
              'that does not run it a second time.'
            : undefined;
        yield* settle(interim === undefined);
        // An ACP agent reports a call's result without its _meta, so the text is kept to tell the interim answer apart.
        if (interim !== undefined) pending.interims.set(interim, (pending.interims.get(interim) ?? 0) + 1);
        if (interim !== undefined)
          return { content: [{ type: 'text', text: interim }], isError: false, _meta: { [PENDING]: true } };
        return finalizeToolResult(pending, result);
      }
      case 'resources/list':
        return { resources: target.resources === false ? [] : RESOURCES };
      case 'resources/read': {
        const { uri } = yield* decodeRead(params).pipe(invalidParams);
        if (target.resources === false) {
          return yield* new RpcError({ code: -32002, message: `resource ${uri}: resources disabled` });
        }
        return yield* readResource(target, uri).pipe(
          Effect.mapError(
            (e: StateError) => new RpcError({ code: -32002, message: `resource ${e.uri}: ${String(e.cause)}` }),
          ),
        );
      }
      default:
        return yield* new RpcError({ code: -32601, message: `unknown method ${method}` });
    }
  });

// Keep storage proportional to bytes, even if the client splits a message into tiny chunks.
class MessageBuffer {
  #buffer = Buffer.alloc(0);
  #length = 0;

  append(chunk: Buffer): boolean {
    const size = this.#length + chunk.length;
    if (size > MAX_MESSAGE_BYTES) return false;
    if (size > this.#buffer.length) {
      const next = Buffer.allocUnsafe(Math.min(MAX_MESSAGE_BYTES, Math.max(1024, size, this.#buffer.length * 2)));
      this.#buffer.copy(next, 0, 0, this.#length);
      this.#buffer = next;
    }
    chunk.copy(this.#buffer, this.#length);
    this.#length = size;
    return true;
  }

  take(): string {
    const value = this.#buffer.toString('utf8', 0, this.#length);
    this.#length = 0;
    if (this.#buffer.length > 64 * 1024) this.#buffer = Buffer.alloc(0);
    return value;
  }
}

const readBody = (req: IncomingMessage) =>
  Effect.tryPromise({
    try: async (): Promise<Schema.MutableJson> => {
      const tooLarge = () => new RpcError({ code: -32000, message: 'Payload Too Large', httpStatus: 413 });
      if (Number(req.headers['content-length']) > MAX_MESSAGE_BYTES) throw tooLarge();
      const body = new MessageBuffer();
      // Let the response send a 413 before the connection closes, even if the client has not finished uploading.
      for await (const chunk of req.iterator({ destroyOnReturn: false })) {
        if (!body.append(chunk)) throw tooLarge();
      }
      return JSON.parse(body.take());
    },
    catch: (e) => (e instanceof RpcError ? e : new RpcError({ code: -32700, message: 'parse error' })),
  });

const reply = (res: ServerResponse, status: number, json?: string) =>
  Effect.sync(() => {
    if (json === undefined) res.writeHead(status).end();
    else res.writeHead(status, { 'content-type': 'application/json' }).end(json);
  });

const authorized = (req: IncomingMessage, token: string) => {
  const given = Buffer.from(req.headers.authorization ?? '');
  const want = Buffer.from(`Bearer ${token}`);
  return given.length === want.length && timingSafeEqual(given, want);
};

const respond = (
  target: Target,
  token: string,
  connection: string,
  sessions: Set<string>,
  pending: Calls,
  req: IncomingMessage,
  res: ServerResponse,
) =>
  Effect.gen(function* () {
    if (!authorized(req, token)) return yield* reply(res, 401);
    if (req.method !== 'POST') return yield* reply(res, 405);
    const session = req.headers['mcp-session-id'];
    if (session !== undefined && (typeof session !== 'string' || !sessions.has(session))) return yield* reply(res, 404);
    const raw = yield* readBody(req);
    const msg = yield* decodeRequest(raw).pipe(
      Effect.mapError(() => new RpcError({ code: -32600, message: 'invalid request' })),
    );
    if (msg.id === undefined) return yield* reply(res, 202);
    if (msg.method === 'initialize') {
      const id = randomBytes(16).toString('hex');
      sessions.add(id);
      res.setHeader('Mcp-Session-Id', id);
    }
    // One server serves one agent for its whole ACP session, while Claude Code and Codex start a new CLI, with a new MCP
    // session, every turn: their calls share one scope, so a turn that ends on a waiting answer resumes it in the next.
    const body = yield* handle(
      target,
      session ?? connection,
      msg.method,
      msg.params,
      msg.id,
      pending,
      '',
      () => !req.socket.destroyed,
    ).pipe(
      Effect.map((result) => ({ jsonrpc: '2.0', id: msg.id, result })),
      Effect.catch((e: RpcError) =>
        Effect.succeed({ jsonrpc: '2.0', id: msg.id, error: { code: e.code, message: e.message } }),
      ),
    );
    return yield* reply(res, 200, JSON.stringify(body));
  }).pipe(
    Effect.catch((e: RpcError) => {
      if (e.httpStatus === 413) {
        res.setHeader('connection', 'close');
        req.resume();
      }
      return reply(
        res,
        e.httpStatus ?? 400,
        JSON.stringify({
          jsonrpc: '2.0',
          id: null,
          error: { code: e.code, message: e.message },
        }),
      );
    }),
  );

export const serveHttp = (target: Target, opts: { interimMs?: number } = {}) =>
  Effect.gen(function* () {
    const token = randomBytes(24).toString('base64url');
    const pending = calls(opts.interimMs);
    const connections = new WeakMap<IncomingMessage['socket'], string>();
    const sessions = new Set<string>();
    const server = yield* Effect.acquireRelease(
      Effect.callback<Server, ListenError>((resume) => {
        const s = createServer((req, res) => {
          let connection = connections.get(req.socket);
          if (!connection) connections.set(req.socket, (connection = randomBytes(16).toString('hex')));
          void Effect.runPromise(respond(target, token, connection, sessions, pending, req, res));
        });
        s.once('error', (cause) => resume(Effect.fail(new ListenError({ cause }))));
        s.listen(0, '127.0.0.1', () => resume(Effect.succeed(s)));
      }),
      (s) =>
        Effect.callback<void>((resume) => {
          pending.closing = true;
          s.closeAllConnections();
          // Committed before the scope ends, so a service that stops right after still finds the calls marked.
          const marks = [...pending.parked.values()].map((key) =>
            target.engine.abandonTool?.(target.conversationId, key).catch(() => {}),
          );
          void Promise.all(marks).then(() => s.close(() => resume(Effect.void)));
        }),
    );
    const address = server.address();
    if (address === null || typeof address === 'string')
      return yield* Effect.die(new Error('the Lumen MCP server is not listening on a TCP port'));
    const { port } = address;
    return {
      url: `http://127.0.0.1:${port}/mcp`,
      token,
      interim: (reported: string) => interimOf(pending, reported),
      waiting: () => pending.waiting.size > 0,
      busy: () => pending.flying.size > 0 || pending.parked.size > 0 || pending.owed.size > 0,
    } satisfies Served;
  });

export type StdioOptions = {
  readonly input?: Readable;
  readonly output?: Writable;
  readonly interimMs?: number;
  readonly signal?: AbortSignal;
};

type JsonRpcResponse =
  | { readonly jsonrpc: '2.0'; readonly id: string | number; readonly result: unknown }
  | {
      readonly jsonrpc: '2.0';
      readonly id: string | number | null;
      readonly error: { readonly code: number; readonly message: string };
    };

class StdioLineTooLarge extends Error {}

async function* stdioLines(input: Readable): AsyncGenerator<string> {
  const line = new MessageBuffer();
  for await (const data of input) {
    const chunk = Buffer.isBuffer(data) ? data : Buffer.from(data);
    let offset = 0;
    while (offset < chunk.length) {
      const newline = chunk.indexOf(0x0a, offset);
      if (!line.append(chunk.subarray(offset, newline < 0 ? chunk.length : newline))) throw new StdioLineTooLarge();
      if (newline < 0) break;
      yield line.take();
      offset = newline + 1;
    }
  }
  const tail = line.take();
  if (tail) yield tail;
}

const MAX_STDIO_IN_FLIGHT = 64;

/**
 * Serves MCP JSON-RPC 2.0 line-delimited messages over stdio (`stdin`/`stdout` by default), reusing `handle()` and
 * abandoning parked calls on EOF or abort.
 */
export async function serveStdio(target: Target, opts: StdioOptions = {}): Promise<void> {
  const input = opts.input ?? process.stdin;
  const output = opts.output ?? process.stdout;
  const pending = calls(opts.interimMs);
  const connection = randomBytes(16).toString('hex');
  const inFlight = new Set<Promise<void>>();
  let writeChain = Promise.resolve();
  let disconnected = false;
  let taskFailure: { error: unknown } | undefined;
  let finishWrite: (() => void) | undefined;
  const disconnect = () => {
    disconnected = true;
    pending.closing = true;
    input.destroy();
    finishWrite?.();
  };
  const connected = () => !disconnected && !output.writableEnded && !output.destroyed;

  const writeLine = (payload: JsonRpcResponse) => {
    writeChain = writeChain.then(
      () =>
        new Promise<void>((resolve) => {
          if (!connected()) return resolve();
          let settled = false;
          const done = () => {
            if (settled) return;
            settled = true;
            finishWrite = undefined;
            output.off('drain', done);
            resolve();
          };
          finishWrite = done;
          const ok = output.write(`${JSON.stringify(payload)}\n`, () => {
            if (ok) done();
          });
          if (!ok && connected()) {
            output.once('drain', done);
          }
        }),
    );
    return writeChain;
  };

  output.on('error', disconnect);
  output.on('close', disconnect);
  opts.signal?.addEventListener('abort', disconnect, { once: true });

  try {
    if (opts.signal?.aborted || !connected()) disconnect();
    for await (const rawLine of stdioLines(input)) {
      if (!connected()) break;
      // Apply backpressure when concurrent in-flight requests reach the cap.
      while (inFlight.size >= MAX_STDIO_IN_FLIGHT && connected()) {
        await Promise.race(inFlight).catch(() => undefined);
      }
      if (!connected()) break;
      const trimmed = rawLine.trim();
      if (!trimmed) continue;
      let parsed: unknown;
      try {
        parsed = JSON.parse(trimmed);
      } catch {
        await writeLine({ jsonrpc: '2.0', id: null, error: { code: -32700, message: 'parse error' } });
        continue;
      }
      const task = (async () => {
        const body = await Effect.runPromise(
          decodeRequest(parsed).pipe(
            Effect.mapError(() => new RpcError({ code: -32600, message: 'invalid request' })),
            Effect.flatMap((msg) => {
              if (msg.id === undefined) return Effect.succeed(undefined);
              return handle(target, connection, msg.method, msg.params, msg.id, pending, connection, connected).pipe(
                Effect.map((result): JsonRpcResponse => ({ jsonrpc: '2.0', id: msg.id!, result })),
                Effect.catch((e: RpcError) =>
                  Effect.succeed<JsonRpcResponse>({
                    jsonrpc: '2.0',
                    id: msg.id!,
                    error: { code: e.code, message: e.message },
                  }),
                ),
              );
            }),
            Effect.catch((e: RpcError) =>
              Effect.succeed<JsonRpcResponse>({
                jsonrpc: '2.0',
                id: null,
                error: { code: e.code, message: e.message },
              }),
            ),
          ),
        );
        if (body !== undefined) await writeLine(body);
      })();
      inFlight.add(task);
      void task.then(
        () => inFlight.delete(task),
        (error: unknown) => {
          inFlight.delete(task);
          disconnect();
          taskFailure ??= { error };
        },
      );
    }
  } catch (error) {
    if (error instanceof StdioLineTooLarge) {
      pending.closing = true;
      await writeLine({
        jsonrpc: '2.0',
        id: null,
        error: { code: -32000, message: 'MCP input line exceeds the byte limit' },
      });
    } else if (!disconnected) {
      throw error;
    }
  } finally {
    pending.closing = true;
    try {
      await Promise.allSettled(inFlight);
      const marks = [...pending.parked.values()].map((key) =>
        target.engine.abandonTool?.(target.conversationId, key).catch(() => {}),
      );
      await Promise.allSettled(marks);
      await writeChain;
    } finally {
      opts.signal?.removeEventListener('abort', disconnect);
      output.off('error', disconnect);
      output.off('close', disconnect);
    }
  }
  if (taskFailure) throw taskFailure.error;
}
