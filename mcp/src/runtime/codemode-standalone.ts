type Sandbox = import('@earendil-works/pi-codemode').CodemodeSandbox;
type SandboxOptions = ConstructorParameters<typeof import('@earendil-works/pi-codemode').CodemodeSandbox>[0];
type ExecuteOptions = Parameters<Sandbox['execute']>[1];

export async function createLumenCodeModeSandbox(
  { namespaces: _namespaces, ...options }: SandboxOptions & { readonly namespaces?: readonly 'computer'[] },
): Promise<Sandbox> {
  const [{ CodemodeSandbox }, { CODE_MODE_MEMORY_LIMIT_BYTES, prepareCodeModeScript }] = await Promise.all([
    import('@earendil-works/pi-codemode'),
    import('./code-mode-helpers.ts'),
  ]);

  class StandaloneSandbox extends CodemodeSandbox {
    override execute(code: string, executeOptions?: ExecuteOptions): ReturnType<Sandbox['execute']> {
      const prepared = prepareCodeModeScript(code);
      return super.execute(prepared.code, executeOptions);
    }
  }

  return new StandaloneSandbox({ memoryLimitBytes: CODE_MODE_MEMORY_LIMIT_BYTES, ...options });
}
