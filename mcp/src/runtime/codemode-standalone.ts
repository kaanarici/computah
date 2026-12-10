type Sandbox = import('@earendil-works/pi-codemode').CodemodeSandbox;
type SandboxOptions = ConstructorParameters<typeof import('@earendil-works/pi-codemode').CodemodeSandbox>[0];
type ExecuteOptions = Parameters<Sandbox['execute']>[1];

export async function createCodeModeSandbox(
  { namespaces: _namespaces, ...options }: SandboxOptions & { readonly namespaces?: readonly 'computer'[] },
): Promise<Sandbox> {
  const [
    { loadQuickJSWasm },
    { InlineCodemodeSandbox },
    { CODE_MODE_INTERRUPT_BUDGET, CODE_MODE_MEMORY_LIMIT_BYTES, prepareCodeModeScript },
  ] = await Promise.all([
    import('@earendil-works/pi-codemode'),
    import('@earendil-works/pi-codemode/portable'),
    import('./code-mode-helpers.ts'),
  ]);

  const wasm = loadQuickJSWasm();

  class StandaloneSandbox extends InlineCodemodeSandbox {
    override execute(code: string, executeOptions?: ExecuteOptions): ReturnType<Sandbox['execute']> {
      return super.execute(prepareCodeModeScript(code), executeOptions);
    }
  }

  return new StandaloneSandbox({
    wasm,
    memoryLimitBytes: CODE_MODE_MEMORY_LIMIT_BYTES,
    interruptBudget: CODE_MODE_INTERRUPT_BUDGET,
    ...options,
  }) as unknown as Sandbox;
}
