import type { Snapshot } from 'quickjs-wasi';

type Sandbox = import('@earendil-works/pi-codemode').CodemodeSandbox;
type SandboxOptions = NonNullable<ConstructorParameters<typeof import('@earendil-works/pi-codemode').CodemodeSandbox>[0]> & {
  readonly interruptBudget?: number;
};
type VmLauncher = ConstructorParameters<typeof import('@earendil-works/pi-codemode/portable').CodemodeSandboxBase>[1];

const INLINE_MAX_STACK_SIZE = 256 * 1024;
const JOBS_PER_POLL = 50;
const snapshotCache = new Map<string, Promise<{ readonly snapshot: Snapshot; readonly apiToken: number }>>();

const discardOutput = (memory: WebAssembly.Memory) => ({
  fd_write(_fd: number, iovsPtr: number, iovsLen: number, nwrittenPtr: number) {
    const view = new DataView(memory.buffer);
    let written = 0;
    for (let i = 0; i < iovsLen; i++) written += view.getUint32(iovsPtr + i * 8 + 4, true);
    view.setUint32(nwrittenPtr, written, true);
    return 0;
  },
});

const describeException = (error: { readonly name: string; readonly message: string; readonly stack?: string }) => {
  const head = error.message ? `${error.name}: ${error.message}` : error.name;
  const stack = error.stack?.trimEnd();
  return JSON.stringify({ name: error.name, message: error.message, stack: stack ? `${head}\n${stack}` : head });
};

const crashMessage = (error: unknown) => ({
  type: 'crash' as const,
  message: error instanceof Error ? `${error.name}: ${error.message}` : String(error),
});

export async function createCodeModeSandbox(options: SandboxOptions): Promise<Sandbox> {
  const piEntryUrl = import.meta.resolve('@earendil-works/pi-codemode');
  const [
    { loadQuickJSWasm },
    { CodemodeSandboxBase },
    { QuickJS, JSException },
    { PRELUDE_SOURCE },
    { CODE_MODE_HELPER_PRELUDE, CODE_MODE_INTERRUPT_BUDGET, CODE_MODE_MEMORY_LIMIT_BYTES },
  ] = await Promise.all([
    import('@earendil-works/pi-codemode'),
    import('@earendil-works/pi-codemode/portable'),
    import('quickjs-wasi'),
    import(new URL('./runtime/prelude-source.js', piEntryUrl).href) as Promise<{ PRELUDE_SOURCE: string }>,
    import('./code-mode-helpers.ts'),
  ]);

  const wasmPromise = loadQuickJSWasm();
  const interruptBudget = options.interruptBudget ?? CODE_MODE_INTERRUPT_BUDGET;
  // The library runs one script per VM. `reset` lets the next script use the same one, with everything the last one left.
  const prelude = PRELUDE_SOURCE.replace('\treturn {\n\t\tsettle(',
    '\treturn {\n\t\treset() { finished = false; outputChars = outputItems = 0; pending.clear(); writes.clear(); },\n\t\tsettle(');
  if (prelude === PRELUDE_SOURCE) throw new Error('pi-codemode changed: its prelude no longer fits this launcher.');
  let kept: Snapshot | undefined;

  const getSnapshot = (wasm: WebAssembly.Module, toolsJson: string, globalsJson: string, memoryLimit?: number) => {
    const key = `${memoryLimit ?? 'none'}\0${toolsJson}\0${globalsJson}`;
    let cached = snapshotCache.get(key);
    if (!cached) {
      cached = (async () => {
        const vm = await QuickJS.create({ wasm, memoryLimit, maxStackSize: INLINE_MAX_STACK_SIZE, wasi: discardOutput });
        try {
          const placeholder = vm.newFunction('bridge', () => vm.undefined);
          const api = vm.withScope((scope) =>
            scope.escape(
              vm.callFunction(
                vm.evalCode(prelude, 'codemode-prelude.js'),
                vm.undefined, placeholder, vm.newString(toolsJson), vm.newString(globalsJson), vm.newString('{}'),
              ),
            ),
          );
          placeholder.dispose();
          vm.evalCode(
            `(function () {\n${CODE_MODE_HELPER_PRELUDE}\nObject.defineProperty(globalThis, "computer", { value: computer, enumerable: true });\n})();`,
            'code-mode-prelude.js',
          ).dispose();
          const apiToken = vm.exportHandle(api);
          const snapshot = vm.snapshot();
          api.dispose();
          return { snapshot, apiToken };
        } finally {
          vm.dispose();
        }
      })().catch((err) => { snapshotCache.delete(key); throw err; });
      snapshotCache.set(key, cached);
    }
    return cached;
  };

  const launcher: VmLauncher = async (data, events) => {
    const wasm = await wasmPromise.catch((error) => {
      throw new Error(`Failed to load QuickJS: ${error instanceof Error ? error.message : String(error)}`);
    });
    const { snapshot, apiToken } = await getSnapshot(wasm, JSON.stringify(data.tools), JSON.stringify(data.globals), data.memoryLimitBytes);

    let stopped = false, settled = false, clean = false, polls = 0, exhausted = false, disposed = false;
    const shouldInterrupt = () => stopped || settled || exhausted || (++polls > interruptBudget ? (exhausted = true) : false);
    const post = (message: { readonly type: string; [key: string]: unknown }) => {
      const terminal = message.type === 'done' || message.type === 'crash';
      if (terminal && settled) return;
      if (terminal) { settled = true; clean = message.type === 'done'; }
      queueMicrotask(() => {
        if (stopped) return;
        if (exhausted && terminal) {
          events.failure({ kind: 'timeout', message: `Execution exceeded its interrupt budget of ${interruptBudget}` });
        } else {
          events.message(message);
        }
      });
    };

    const vm = await QuickJS.restore(kept ?? snapshot, {
      wasm, memoryLimit: data.memoryLimitBytes, maxStackSize: INLINE_MAX_STACK_SIZE,
      interruptHandler: shouldInterrupt, wasi: discardOutput,
    });
    vm.registerHostCallback('bridge', (kind, a, b, c) => {
      const tag = kind.toString();
      if (tag === 'call' || tag === 'global') {
        post({ type: 'call', id: a.toNumber(), target: tag === 'call' ? 'tool' : 'global', name: b.toString(), args: c === undefined || c.isUndefined ? undefined : c.toString() });
      } else if (tag === 'output') {
        const outKind = a.toString();
        post({
          type: 'output',
          item: outKind === 'image' ? { type: 'image', data: b.toString(), mimeType: c.toString() }
            : outKind === 'console' ? { type: 'text', text: b.toString(), console: true }
            : { type: 'text', text: b.toString() },
        });
      } else if (tag === 'done') {
        post(a.toBoolean()
          ? { type: 'done', ok: true, value: b === undefined || b.isUndefined ? undefined : b.toString(), writes: c.toString() }
          : { type: 'done', ok: false, error: b.toString() });
      }
      return vm.undefined;
    });

    let api, settle, run, stalled;
    try {
      api = vm.importHandle(apiToken);
      settle = api.getProp('settle'), run = api.getProp('run'), stalled = api.getProp('stalled');
      // A new session starts from the shared image, whose random numbers would be the same every time.
      if (!kept) vm.evalCode(`for (let i = ${Math.floor(Math.random() * 20_000)}; i--;) Math.random();`, 'seed.js').dispose();
      vm.withScope(() => vm.callFunction(api!.getProp('reset'), api!));
    } catch (error) {
      vm.dispose();
      throw error;
    }
    const exports = vm._getExports();
    const drain = () => {
      for (let jobs = 0; exports.qjs_is_job_pending(); ) {
        if (exports.qjs_execute_pending_job() < 0) throw new Error('Promise job failed');
        if (++jobs % JOBS_PER_POLL === 0 && shouldInterrupt()) throw new Error('Execution interrupted');
      }
      vm.callFunction(stalled, api).dispose();
    };
    const stop = async () => {
      if (stopped) return;
      stopped = true;
      if (disposed) return;
      disposed = true;
      // A script that finished hands its variables to the next one. One cut short leaves them as they were.
      if (clean && !exhausted) kept = vm.snapshot();
      vm.dispose();
    };

    try {
      let fn;
      try {
        fn = vm.evalCode(`(async () => {${data.code}\n})`, 'codemode.js');
      } catch (error) {
        if (!(error instanceof JSException)) throw error;
        post({ type: 'done', ok: false, error: describeException(error) });
        return { post: () => undefined, stop };
      }
      vm.callFunction(run, api, fn).dispose();
      fn.dispose();
      drain();
    } catch (error) {
      post(crashMessage(error));
    }

    return {
      post: (message) => {
        if (stopped || disposed) return;
        try {
          vm.withScope(() => {
            vm.callFunction(
              settle, api, vm.newNumber(message.id), message.ok ? vm.true : vm.false,
              message.payload === undefined ? vm.undefined : vm.newString(message.payload),
              message.properties === undefined ? vm.undefined : vm.newString(message.properties),
            );
          });
          drain();
        } catch (error) {
          post(crashMessage(error));
        }
      },
      stop,
    };
  };

  return new CodemodeSandboxBase({ memoryLimitBytes: CODE_MODE_MEMORY_LIMIT_BYTES, ...options }, launcher) as unknown as Sandbox;
}
