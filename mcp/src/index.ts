import {
  createComputerMcpServer,
  type ComputerMcpOptions,
  type ComputerMcpServer,
} from './host/computer-use-mcp.ts';

export {
  createComputerMcpServer,
  type ComputerMcpOptions,
  type ComputerMcpServer,
} from './host/computer-use-mcp.ts';
export { parseCliArgs, runDoctor } from './host/computer-use-mcp-cli.ts';
export {
  applyInstallConfig,
  applyUninstallConfig,
  isInstallClient,
  renderInstallInstructions,
  type InstallClient,
} from './host/install-client.ts';
export {
  HelperSupervisor,
  resolveInstalledHelperPathSync,
  shouldDisclaimHelper,
} from './features/computer-use/supervisor.ts';
export type {
  AppInfo,
  AppWindow,
  DisplayInfo,
  Point,
  Rect,
  Step,
  Surface,
  Tree,
  Verb,
} from './features/computer-use/driver.ts';

export type ComputahEvalResult = {
  readonly ok: boolean;
  readonly text: string;
  readonly notice?: string;
  readonly images: readonly { readonly data: string; readonly mimeType: string }[];
};

export type ComputahSession = {
  readonly eval: (code: string, title?: string) => Promise<ComputahEvalResult>;
  readonly server: ComputerMcpServer;
  readonly close: () => Promise<void>;
};

/**
 * Create an embedded `computah` desktop automation session in Node/TypeScript.
 *
 * Example:
 * ```ts
 * const cu = await createComputah();
 * const res = await cu.eval('return await computer.listDisplays();');
 * await cu.close();
 * ```
 */
export async function createComputah(options: ComputerMcpOptions = {}): Promise<ComputahSession> {
  const server = await createComputerMcpServer(options);
  return {
    server,
    eval: async (code: string, title?: string) => {
      const res = await server.target.engine.runTool(1, 'repl', title ? { code, title } : { code });
      return {
        ok: !res.isError,
        text: res.text ?? '',
        ...(res.notice ? { notice: res.notice } : {}),
        images: (res.images ?? []).map((img) => ({ data: img.data, mimeType: img.mimeType })),
      };
    },
    close: () => server.close(),
  };
}
