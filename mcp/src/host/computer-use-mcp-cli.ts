import { realpathSync } from 'node:fs';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { Effect } from 'effect';
import { HelperSupervisor, resolveInstalledHelperPathSync } from '../features/computer-use/supervisor.ts';
import { createComputerMcpServer } from './computer-use-mcp.ts';

type CliArgs = {
  readonly transport: 'stdio' | 'http';
  readonly allowedApps?: readonly string[];
  readonly helperPath?: string;
  readonly printManifest: boolean;
  readonly doctor: boolean;
};

function parseAllowedAppsEnv(): readonly string[] | undefined {
  const raw = process.env.LUMEN_ALLOWED_APPS?.trim();
  if (!raw) return undefined;
  try {
    const parsed: unknown = JSON.parse(raw);
    if (Array.isArray(parsed) && parsed.every((item): item is string => typeof item === 'string')) {
      return parsed;
    }
  } catch {
    return raw
      .split(',')
      .map((s) => s.trim())
      .filter(Boolean);
  }
  throw new Error('LUMEN_ALLOWED_APPS must be a JSON string array or comma-separated list');
}

export function parseCliArgs(argv: readonly string[]): CliArgs {
  let transport: 'stdio' | 'http' = 'stdio';
  const apps: string[] = [];
  let hasAppFlag = false;
  let helperPath: string | undefined = process.env.LUMEN_COMPUTER_BIN?.trim() || undefined;
  let printManifest = false;
  let doctor = false;

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i]!;
    if (arg === '--stdio') {
      transport = 'stdio';
    } else if (arg === '--http') {
      transport = 'http';
    } else if (arg === '--transport') {
      const val = argv[++i];
      if (val !== 'stdio' && val !== 'http') throw new Error(`Invalid --transport: ${val ?? '(missing)'}`);
      transport = val;
    } else if (arg === '--app') {
      const val = argv[++i];
      if (!val || !val.trim()) throw new Error('--app requires a non-empty app name or bundle ID');
      hasAppFlag = true;
      apps.push(val.trim());
    } else if (arg === '--helper') {
      const val = argv[++i];
      if (!val || !val.trim()) throw new Error('--helper requires a path to lumen-computer');
      helperPath = val.trim();
    } else if (arg === '--print-manifest') {
      printManifest = true;
    } else if (arg === '--doctor') {
      doctor = true;
    } else if (arg === '--help' || arg === '-h') {
      process.stderr.write(
        'Usage: node computer-use-mcp-cli.ts [--transport stdio|http] [--app <name-or-bundle-id>]... [--helper <path>] [--print-manifest] [--doctor]\n',
      );
      process.exit(0);
    } else {
      throw new Error(`Unknown argument: ${arg}`);
    }
  }

  const allowedApps = hasAppFlag ? apps : parseAllowedAppsEnv();
  return {
    transport,
    ...(allowedApps !== undefined ? { allowedApps } : {}),
    ...(helperPath !== undefined ? { helperPath } : {}),
    printManifest,
    doctor,
  };
}

async function runDoctor(helperPathOverride?: string): Promise<void> {
  const binaryPath = helperPathOverride ?? resolveInstalledHelperPathSync();
  const report: Record<string, unknown> = {
    platform: process.platform,
    arch: process.arch,
    node: process.version,
    helperBinary: binaryPath ?? null,
  };
  if (!binaryPath) {
    report.ok = false;
    report.nextSteps = ['Build the native driver first: cargo build --release'];
    process.stdout.write(`${JSON.stringify(report, null, 2)}\n`);
    process.exitCode = 1;
    return;
  }
  const supervisor = new HelperSupervisor({ command: binaryPath });
  try {
    const status = await supervisor.request('status', {});
    const displays = await supervisor.request('displays', {});
    const statusObj = status && typeof status === 'object' && !Array.isArray(status) ? status : {};
    const perms =
      'permissions' in statusObj &&
      statusObj.permissions &&
      typeof statusObj.permissions === 'object' &&
      !Array.isArray(statusObj.permissions)
        ? (statusObj.permissions as Record<string, unknown>)
        : {};
    const missing: string[] = [];
    if (process.platform === 'darwin') {
      if (perms.accessibility_trusted === false) {
        missing.push('Grant Accessibility: System Settings -> Privacy & Security -> Accessibility');
      }
      if (perms.screen_recording_trusted === false) {
        missing.push('Grant Screen Recording: System Settings -> Privacy & Security -> Screen & System Audio Recording');
      }
      if (perms.input_monitoring_trusted === false) {
        missing.push(
          'Optional (for foreground Escape lock): System Settings -> Privacy & Security -> Input Monitoring',
        );
      }
    }
    report.ok = missing.filter((m) => !m.startsWith('Optional')).length === 0;
    report.status = statusObj;
    report.displayCount = Array.isArray(displays) ? displays.length : 0;
    report.displays = displays;
    if (missing.length > 0) report.nextSteps = missing;
    process.stdout.write(`${JSON.stringify(report, null, 2)}\n`);
    if (!report.ok) process.exitCode = 1;
  } finally {
    await supervisor.shutdown().catch(() => undefined);
  }
}

async function main() {
  const args = parseCliArgs(process.argv.slice(2));
  if (args.doctor) {
    await runDoctor(args.helperPath);
    return;
  }
  const server = await createComputerMcpServer({
    ...(args.allowedApps !== undefined ? { allowedApps: args.allowedApps } : {}),
    ...(args.helperPath !== undefined ? { helperPath: args.helperPath } : {}),
  });

  const abort = new AbortController();
  const stop = () => abort.abort();
  const close = () => {
    stop();
    void server.close().catch(() => {
      process.exitCode = 1;
      process.stderr.write('lumen computer-use mcp: shutdown failed\n');
    });
  };
  const onStdoutError = (err: NodeJS.ErrnoException) => {
    if (err.code !== 'EPIPE' && err.code !== 'ERR_STREAM_DESTROYED') {
      process.exitCode = 1;
      process.stderr.write('lumen computer-use mcp: stdout failed\n');
    }
    close();
  };
  const onUnhandledRejection = () => {
    process.exitCode = 1;
    process.stderr.write('lumen computer-use mcp: unexpected rejection, shutting down\n');
    close();
  };
  process.stdout.on('error', onStdoutError);
  process.on('unhandledRejection', onUnhandledRejection);
  process.once('SIGINT', stop);
  process.once('SIGTERM', stop);

  try {
    if (args.printManifest) {
      const manifest = await server.manifest();
      await new Promise<void>((resolve) =>
        process.stdout.write(`${JSON.stringify(manifest, null, 2)}\n`, () => resolve()),
      );
      return;
    }
    const scopeLabel =
      args.allowedApps === undefined
        ? 'unrestricted (all non-blocked apps)'
        : args.allowedApps.length === 0
          ? 'none (empty allowlist)'
          : args.allowedApps.join(', ');
    process.stderr.write(
      `lumen computer-use mcp: headless pre-authorized mode active (scope: ${scopeLabel})\n`,
    );
    if (args.transport === 'stdio') {
      await server.serveStdio({ signal: abort.signal });
      return;
    }
    await Effect.runPromise(
      Effect.scoped(
        Effect.gen(function* () {
          const served = yield* server.serveHttp();
          process.stdout.write(`${JSON.stringify({ url: served.url, token: served.token })}\n`);
          yield* Effect.callback<void>((resume) => {
            if (abort.signal.aborted) return resume(Effect.void);
            abort.signal.addEventListener('abort', () => resume(Effect.void), { once: true });
          });
        }),
      ),
    );
  } finally {
    process.off('SIGINT', stop);
    process.off('SIGTERM', stop);
    try {
      await server.close();
    } finally {
      process.off('unhandledRejection', onUnhandledRejection);
    }
  }
}

function isMainEntrypoint(): boolean {
  const arg = process.argv[1];
  if (!arg) return false;
  if (import.meta.url === pathToFileURL(arg).href) return true;
  try {
    return realpathSync(arg) === realpathSync(fileURLToPath(import.meta.url));
  } catch {
    return false;
  }
}

if (isMainEntrypoint()) {
  main().catch((err) => {
    process.stderr.write(`lumen computer-use mcp error: ${err instanceof Error ? err.message : String(err)}\n`);
    process.exitCode = 1;
  });
}
