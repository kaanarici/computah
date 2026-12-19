import { randomBytes, timingSafeEqual } from 'node:crypto';
import { createServer, type IncomingMessage, type Server, type ServerResponse } from 'node:http';
import type { Readable, Writable } from 'node:stream';
import { Data, Effect, Schema } from 'effect';
import { normalizeToolSchema, type Json, type JsonSchema } from '../contracts/json.ts';

const PROTOCOL_VERSION = '2025-06-18';
const MAX_MESSAGE_BYTES = 16 * 1024 * 1024;
const MAX_STDIO_IN_FLIGHT = 64;
const MAX_HTTP_SESSIONS = 256;
export const MAX_PREVIEW_STREAMS = 4;

export class PreviewHttpError extends Error {
  readonly status: number;
  constructor(status: number, message: string) {
    super(message);
    this.status = status;
  }
}

export type ToolImage = { readonly data: string; readonly mimeType: string };

export type ToolResult = {
  readonly text: string;
  readonly notice?: string;
  readonly guidance?: string;
  readonly imageSource?: string;
  readonly isError?: boolean;
  readonly details?: Json;
  readonly images?: readonly ToolImage[];
  /** Error block code (`blocked`, `person`, `failed`, `suspected_noop`, ...) when `isError`. */
  readonly code?: string;
  /** Native refusal code (`blocked_app`, `password_field`, ...) behind `code`, when known. */
  readonly refusal?: string;
};

export type ToolSpec = {
  readonly name: string;
  readonly description: string;
  readonly parameters: JsonSchema;
};

export type McpEngine = {
  readonly toolCatalog: (sessionId?: number) => Promise<readonly ToolSpec[]>;
  readonly runTool: (sessionId: number, name: string, args: Json) => Promise<ToolResult>;
};

export type Target = {
  readonly engine: McpEngine;
  readonly instructions: string;
  readonly serverName?: string;
  readonly serverVersion?: string;
  /** Called with the client's `clientInfo.name` on `initialize`. */
  readonly onClientName?: (name: string) => void;
};

export class McpToolError extends Error {
  readonly code: string;
  constructor(code: string, message: string) {
    super(message);
    this.code = code;
  }
}

class RpcError extends Data.TaggedError('RpcError')<{
  readonly code: number;
  readonly message: string;
  readonly httpStatus?: number;
  readonly id?: string | number | null;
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

const decodeCall = Schema.decodeUnknownEffect(CallParams);
const decodeRequest = Schema.decodeUnknownEffect(Request);
const invalidParams = Effect.mapError((e: Schema.SchemaError) => new RpcError({ code: -32602, message: String(e) }));
type RawParams = Parameters<typeof decodeCall>[0];

export type Address = { readonly url: string; readonly token: string };

export type StdioOptions = {
  readonly input?: Readable;
  readonly output?: Writable;
  readonly signal?: AbortSignal;
};

type JsonRpcResponse =
  | { readonly jsonrpc: '2.0'; readonly id: string | number; readonly result: unknown }
  | {
      readonly jsonrpc: '2.0';
      readonly id: string | number | null;
      readonly error: { readonly code: number; readonly message: string };
    };

function formatToolResult(result: ToolResult) {
  const images = Array.isArray(result.images)
    ? result.images.map((img) => ({ type: 'image' as const, data: img.data, mimeType: img.mimeType }))
    : [];
  return {
    content: [{ type: 'text' as const, text: result.text }, ...(result.notice ? [{ type: 'text' as const, text: result.notice }] : []), ...images],
    isError: result.isError ?? false,
  };
}

export const handle = (
  target: Target,
  _nonce: string,
  method: string,
  params: RawParams,
  _id: string | number | undefined,
  closing = false,
) =>
  Effect.gen(function* () {
    switch (method) {
      case 'initialize': {
        const clientName = (params as { clientInfo?: { name?: unknown } } | undefined)?.clientInfo?.name;
        if (typeof clientName === 'string' && clientName.trim()) target.onClientName?.(clientName.trim());
        return {
          protocolVersion: PROTOCOL_VERSION,
          capabilities: { tools: {} },
          serverInfo: {
            name: target.serverName ?? 'computah-driver',
            version: target.serverVersion ?? '0.1.0',
          },
          instructions: target.instructions,
        };
      }
      case 'ping':
        return {};
      case 'tools/list': {
        const tools = yield* Effect.tryPromise({
          try: () => target.engine.toolCatalog(1),
          catch: (e) => new RpcError({ code: -32603, message: e instanceof Error ? e.message : String(e) }),
        });
        return {
          tools: tools.map((t) => ({
            name: t.name,
            description: t.description,
            inputSchema: normalizeToolSchema(t.parameters),
          })),
        };
      }
      case 'tools/call': {
        const call = yield* decodeCall(params).pipe(invalidParams);
        if (closing) return yield* new RpcError({ code: -32603, message: 'server is closing' });
        const result = yield* Effect.tryPromise({
          try: () => target.engine.runTool(1, call.name, call.arguments ?? {}),
          catch: (e) => (e instanceof McpToolError ? e : new RpcError({ code: -32603, message: String(e) })),
        }).pipe(
          Effect.catchIf(
            (e): e is McpToolError => e instanceof McpToolError,
            (e) => Effect.succeed<ToolResult>({ text: e.message, isError: true }),
          ),
        );
        return formatToolResult(result);
      }
      case 'resources/list':
        return { resources: [] };
      case 'resources/read':
        return yield* new RpcError({ code: -32002, message: 'resources disabled' });
      default:
        return yield* new RpcError({ code: -32601, message: `unknown method ${method}` });
    }
  });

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
      for await (const chunk of req.iterator({ destroyOnReturn: false })) {
        if (!body.append(chunk)) throw tooLarge();
      }
      return JSON.parse(body.take());
    },
    catch: (e) => (e instanceof RpcError ? e : new RpcError({ code: -32700, message: 'parse error' })),
  });

const sendJson = (res: ServerResponse, status: number, body: unknown): void => {
  res.writeHead(status, { 'content-type': 'application/json' }).end(JSON.stringify(body));
};

const reply = (res: ServerResponse, status: number, body?: unknown) =>
  Effect.sync(() => {
    if (body === undefined) res.writeHead(status).end();
    else sendJson(res, status, body);
  });

type HttpSession = {
  readonly target: Target;
  readonly close: () => Promise<void>;
  readonly hasDisplay?: () => boolean;
};
const authorized = (req: IncomingMessage, token: string) => {
  const given = Buffer.from(req.headers.authorization ?? '');
  const want = Buffer.from(`Bearer ${token}`);
  return given.length === want.length && timingSafeEqual(given, want);
};

export function isAllowedLoopbackOrigin(origin: string | undefined): boolean {
  if (origin === undefined) return true;
  const trimmed = origin.trim();
  if (!trimmed) return false;
  try {
    const parsed = new URL(trimmed);
    if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') return false;
    return parsed.hostname === '127.0.0.1' || parsed.hostname === 'localhost' || parsed.hostname === '[::1]';
  } catch {
    return false;
  }
}

export type PreviewFrameRequest = {
  readonly displayId?: number;
  readonly app: string;
  readonly windowId?: number;
  readonly maxSide?: number;
  readonly ifChangedHash?: string;
};

export type PreviewFrameResult = {
  readonly dataUrl?: string;
  readonly frameHash?: string;
  readonly unchanged?: boolean;
};

export type HttpOptions = {
  readonly port?: number;
  readonly token?: string;
  readonly previewFrame?: (req: PreviewFrameRequest, owner?: Target) => Promise<PreviewFrameResult>;
};

function decodeDataUrlBytes(dataUrl: string): { readonly mimeType: string; readonly bytes: Buffer } | undefined {
  const m = /^data:([^;,]+);base64,(.+)$/.exec(dataUrl);
  if (!m?.[1] || !m[2]) return undefined;
  return { mimeType: m[1], bytes: Buffer.from(m[2], 'base64') };
}

async function streamMjpegPreview(
  req: IncomingMessage,
  res: ServerResponse,
  previewFrame: (req: PreviewFrameRequest) => Promise<PreviewFrameResult>,
  isClosing: () => boolean,
  onFinished: () => void,
): Promise<void> {
  const url = new URL(req.url ?? '/preview/stream', 'http://127.0.0.1');
  const app = url.searchParams.get('app')?.trim();
  if (!app) {
    sendJson(res, 400, { error: 'missing ?app=<app>' });
    onFinished();
    return;
  }
  const rawDisplay = url.searchParams.get('displayId');
  if (rawDisplay !== null && !/^[1-9]\d{0,9}$/.test(rawDisplay)) {
    sendJson(res, 400, { error: 'Invalid displayId.' });
    onFinished();
    return;
  }
  const rawWin = url.searchParams.get('windowId');
  const windowId = rawWin && /^\d+$/.test(rawWin) ? Number(rawWin) : undefined;
  const clamp = (raw: string | null, fallback: number, min: number, max: number) => {
    const n = Number(raw ?? String(fallback));
    return Number.isFinite(n) ? Math.max(min, Math.min(max, Math.round(n))) : fallback;
  };
  const fps = clamp(url.searchParams.get('fps'), 2, 1, 5);
  const maxSide = clamp(url.searchParams.get('maxSide'), 960, 128, 1280);
  const baseReq = { app, maxSide, ...(windowId !== undefined ? { windowId } : {}),
    ...(rawDisplay !== null ? { displayId: Number(rawDisplay) } : {}) };

  let closed = false;
  let started = false;
  const onClose = () => { closed = true; };
  const alive = () => !closed && !isClosing() && !res.writableEnded && !res.destroyed;
  const waitClose = (on: 'drain' | number) =>
    new Promise<void>((resolve) => {
      const done = () => {
        if (typeof on === 'number') clearTimeout(timer);
        else res.off('drain', done);
        req.off('close', done);
        res.off('close', done);
        resolve();
      };
      const timer = typeof on === 'number' ? setTimeout(done, on) : undefined;
      if (on === 'drain') res.once('drain', done);
      req.once('close', done);
      res.once('close', done);
    });
  req.on('close', onClose);
  res.on('close', onClose);

  try {
    // Preflight the first frame BEFORE writing 200 headers so denied/paused apps return 403 JSON
    // instead of a 200 response with 0 bytes.
    let frame: PreviewFrameResult;
    try {
      frame = await previewFrame(baseReq);
    } catch (err) {
      const status = err instanceof PreviewHttpError ? err.status : 502;
      if (!res.writableEnded && !res.destroyed) {
        sendJson(res, status, { error: err instanceof Error ? err.message : String(err) });
      }
      return;
    }
    if (!alive()) return;

    const boundary = 'computah-frame';
    started = true;
    res.writeHead(200, {
      'content-type': `multipart/x-mixed-replace; boundary=${boundary}`,
      'cache-control': 'no-store, no-cache, must-revalidate',
      pragma: 'no-cache',
      connection: 'close',
    });

    const baseDelayMs = Math.round(1000 / fps);
    let lastHash: string | undefined;
    let idleStreak = 0;

    while (alive()) {
      if (frame.frameHash) lastHash = frame.frameHash;
      const decoded = !frame.unchanged && frame.dataUrl ? decodeDataUrlBytes(frame.dataUrl) : undefined;
      if (decoded) {
        idleStreak = 0;
        const header = `--${boundary}\r\nContent-Type: ${decoded.mimeType}\r\nContent-Length: ${decoded.bytes.length}\r\n\r\n`;
        const chunk = Buffer.concat([Buffer.from(header, 'utf8'), decoded.bytes, Buffer.from('\r\n', 'utf8')]);
        if (!res.write(chunk) && alive()) await waitClose('drain');
      } else if (frame.unchanged || !frame.dataUrl) {
        idleStreak = Math.min(idleStreak + 1, 4);
      }
      if (!alive()) break;
      await waitClose(idleStreak > 0 ? Math.min(1000, baseDelayMs * (idleStreak + 1)) : baseDelayMs);
      if (!alive()) break;
      try {
        frame = await previewFrame({ ...baseReq, ...(lastHash !== undefined ? { ifChangedHash: lastHash } : {}) });
      } catch {
        break;
      }
    }
  } finally {
    req.off('close', onClose);
    res.off('close', onClose);
    if (started && !res.writableEnded && !res.destroyed) res.end();
    onFinished();
  }
}

export const serveHttp = (target: Target, open: () => HttpSession | undefined, options: HttpOptions = {}) =>
  Effect.gen(function* () {
    const token = options.token?.trim() || randomBytes(24).toString('base64url');
    const port = options.port ?? 0;
    const sessions = new Map<string, HttpSession>();
    const closingSessions = new Set<Promise<void>>();
    // POST responses close the TCP connection, so HTTP disconnect is DELETE or
    // expiration of a display lease. Any MCP request (including ping) renews it.
    const expiry = new Map<HttpSession, NodeJS.Timeout>();
    const renew = (id: string, session: HttpSession) => {
      clearTimeout(expiry.get(session));
      expiry.delete(session);
      if (sessions.get(id) !== session || !session.hasDisplay?.()) return;
      expiry.set(session, setTimeout(() => {
        sessions.delete(id);
        void closeSession(session);
      }, 5 * 60_000).unref());
    };
    const closeSession = (session: HttpSession) => {
      clearTimeout(expiry.get(session));
      expiry.delete(session);
      const done = session.close().catch(() => undefined);
      closingSessions.add(done);
      void done.finally(() => closingSessions.delete(done));
      return done;
    };
    let activePreviewStreams = 0;
    let closing = false;
    const server = yield* Effect.acquireRelease(
      Effect.callback<Server, ListenError>((resume) => {
        const s = createServer((req, res) => {
          // Close loopback/tunnel sockets after each response so clients that ignore Keep-Alive timeouts (e.g. Bun) never hit ECONNRESET.
          res.setHeader('connection', 'close');
          const originHeader = Array.isArray(req.headers.origin) ? req.headers.origin[0] : req.headers.origin;
          if (!isAllowedLoopbackOrigin(originHeader)) return sendJson(res, 403, { error: 'forbidden origin' });
          if (req.method === 'GET' && (req.url ?? '').startsWith('/preview/stream')) {
            if (!authorized(req, token)) return void res.writeHead(401).end();
            if (!options.previewFrame) return sendJson(res, 404, { error: 'preview stream unavailable' });
            if (activePreviewStreams >= MAX_PREVIEW_STREAMS) {
              return sendJson(res, 429, { error: `too many concurrent preview streams (max ${MAX_PREVIEW_STREAMS})` });
            }
            const id = req.headers['mcp-session-id'];
            const owner = typeof id === 'string' ? sessions.get(id) : undefined;
            if (id !== undefined && !owner) return sendJson(res, 403, { error: 'Unknown preview session.' });
            activePreviewStreams++;
            let released = false;
            const ended = () => closing || (!!owner && sessions.get(String(id)) !== owner);
            void streamMjpegPreview(req, res, frame => options.previewFrame!(frame, owner?.target), ended, () => {
              if (released) return;
              released = true;
              activePreviewStreams = Math.max(0, activePreviewStreams - 1);
            });
            return;
          }
          let created: { readonly id: string; readonly session: HttpSession } | undefined;
          void Effect.runPromise(
            Effect.gen(function* () {
              if (!authorized(req, token)) return yield* reply(res, 401);
              const sessionHeader = req.headers['mcp-session-id'];
              if (req.method === 'DELETE') {
                const active = typeof sessionHeader === 'string' ? sessions.get(sessionHeader) : undefined;
                if (active && typeof sessionHeader === 'string') {
                  sessions.delete(sessionHeader);
                  yield* Effect.promise(() => closeSession(active));
                }
                return yield* reply(res, 204);
              }
              if (req.method !== 'POST') return yield* reply(res, 405);
              if (sessionHeader !== undefined && (typeof sessionHeader !== 'string' || !sessions.has(sessionHeader))) {
                return yield* reply(res, 404);
              }
              const raw = yield* readBody(req);
              const msg = yield* decodeRequest(raw).pipe(
                Effect.mapError(() => new RpcError({ code: -32600, message: 'invalid request' })),
              );
              let active = typeof sessionHeader === 'string' ? sessions.get(sessionHeader) : undefined;
              if (sessionHeader !== undefined && !active) return yield* reply(res, 404);
              if (msg.id === undefined) return yield* reply(res, 202);
              const failHttp = (httpStatus: number, code: number, message: string) =>
                new RpcError({ code, message, httpStatus, id: msg.id });
              let id = typeof sessionHeader === 'string' ? sessionHeader : 'http';
              if (msg.method === 'initialize') {
                if (sessionHeader !== undefined) return yield* failHttp(400, -32600, 'session already initialized');
                if (sessions.size + closingSessions.size >= MAX_HTTP_SESSIONS)
                  return yield* failHttp(429, -32000, 'Too many active sessions. Close unused sessions with DELETE.');
                const opened = closing ? undefined : open();
                if (!opened) return yield* failHttp(503, -32603, 'server is closing');
                id = randomBytes(16).toString('hex');
                active = opened;
                created = { id, session: active };
                sessions.set(id, active);
              } else if (msg.method !== 'ping' && !active) {
                return yield* failHttp(400, -32600, 'Mcp-Session-Id header required; call initialize first');
              }
              if (active) renew(id, active);
              const body = yield* handle(active?.target ?? target, id, msg.method, msg.params, msg.id, closing).pipe(
                Effect.map((result) => ({ jsonrpc: '2.0', id: msg.id, result })),
                Effect.catch((e: RpcError) =>
                  Effect.succeed({ jsonrpc: '2.0', id: msg.id, error: { code: e.code, message: e.message } }),
                ),
              );
              if (active?.hasDisplay?.()) {
                const session = active;
                const disconnected = () => {
                  if (res.writableFinished || sessions.get(id) !== session) return;
                  sessions.delete(id);
                  void closeSession(session);
                };
                if (res.destroyed) disconnected();
                else res.once('close', disconnected);
              }
              if (active) renew(id, active);
              if (created) {
                res.setHeader('Mcp-Session-Id', created.id);
                created = undefined;
              }
              return yield* reply(res, 200, body);
            }).pipe(
              Effect.catch((e: RpcError) => {
                if (e.httpStatus === 413) {
                  res.setHeader('connection', 'close');
                  req.resume();
                }
                return reply(res, e.httpStatus ?? 400, {
                  jsonrpc: '2.0', id: e.id ?? null, error: { code: e.code, message: e.message },
                });
              }),
            ),
          ).catch(() => {
            if (created) {
              sessions.delete(created.id);
              void closeSession(created.session);
            }
            if (!res.headersSent) res.writeHead(500).end();
            else if (!res.writableEnded) res.end();
          });
        });
        s.once('error', (cause) => resume(Effect.fail(new ListenError({ cause }))));
        s.listen(port, '127.0.0.1', () => resume(Effect.succeed(s)));
      }),
      (s) =>
        Effect.promise(async () => {
          closing = true;
          s.closeAllConnections();
          await new Promise<void>((resolve) => s.close(() => resolve()));
          const active = [...sessions.values()];
          sessions.clear();
          await Promise.allSettled([...active.map(closeSession), ...closingSessions]);
        }),
    );
    const address = server.address();
    if (address === null || typeof address === 'string') {
      return yield* Effect.die(new Error('MCP HTTP server is not listening on a TCP port'));
    }
    return { url: `http://127.0.0.1:${address.port}/mcp`, token } satisfies Address;
  });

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

export async function serveStdio(target: Target, opts: StdioOptions = {}): Promise<void> {
  const input = opts.input ?? process.stdin;
  const output = opts.output ?? process.stdout;
  const connection = randomBytes(16).toString('hex');
  const inFlight = new Set<Promise<void>>();
  let writeChain = Promise.resolve();
  let disconnected = false;
  let closing = false;
  let taskFailure: { error: unknown } | undefined;
  let finishWrite: (() => void) | undefined;
  let notifyDisconnect!: () => void;
  const disconnectSignal = new Promise<void>((resolve) => {
    notifyDisconnect = resolve;
  });

  const disconnect = () => {
    disconnected = true;
    closing = true;
    input.destroy();
    finishWrite?.();
    notifyDisconnect();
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
          if (!ok && connected()) output.once('drain', done);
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
      while (inFlight.size >= MAX_STDIO_IN_FLIGHT && connected()) {
        await Promise.race([...inFlight, disconnectSignal]).catch(() => undefined);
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
              return handle(target, connection, msg.method, msg.params, msg.id, closing).pipe(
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
      closing = true;
      await writeLine({
        jsonrpc: '2.0',
        id: null,
        error: { code: -32000, message: 'MCP input line exceeds the byte limit' },
      });
    } else if (!disconnected) {
      throw error;
    }
  } finally {
    closing = true;
    let drainTimer: ReturnType<typeof setTimeout> | undefined;
    try {
      const drain = Promise.allSettled(inFlight).then(() => writeChain);
      const disconnectDeadline = disconnectSignal.then(
        () =>
          new Promise<void>((resolve) => {
            drainTimer = setTimeout(resolve, 250);
            drainTimer.unref?.();
          }),
      );
      await Promise.race([drain, disconnectDeadline]);
    } finally {
      if (drainTimer) clearTimeout(drainTimer);
      opts.signal?.removeEventListener('abort', disconnect);
      output.off('error', disconnect);
      output.off('close', disconnect);
    }
  }
  if (taskFailure) throw taskFailure.error;
}
