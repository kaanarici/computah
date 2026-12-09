#!/usr/bin/env node
import { realpathSync } from 'node:fs';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { Effect } from 'effect';
import {
  HelperSupervisor,
  resolveInstalledHelperPathSync,
  shouldDisclaimHelper,
} from '../features/computer-use/supervisor.ts';
import { createComputerMcpServer } from './computer-use-mcp.ts';
import {
  applyInstallConfig,
  isInstallClient,
  renderInstallInstructions,
  type InstallClient,
} from './install-client.ts';

type CliArgs = {
  readonly transport: 'stdio' | 'http';
  readonly allowedApps?: readonly string[];
  readonly deniedApps?: readonly string[];
  readonly scrubCards?: boolean;
  readonly helperPath?: string;
  readonly printManifest: boolean;
  readonly doctor: boolean;
  readonly json?: boolean;
  readonly installClient?: InstallClient;
  readonly applyInstall?: boolean;
};

function parseAppListEnv(envName: string): readonly string[] | undefined {
  const raw = process.env[envName]?.trim();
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
  throw new Error(`${envName} must be a JSON string array or comma-separated list`);
}

export function parseCliArgs(argv: readonly string[]): CliArgs {
  let transport: 'stdio' | 'http' = 'stdio';
  const apps: string[] = [];
  const denied: string[] = [];
  let hasAppFlag = false;
  let hasDenyFlag = false;
  let allApps = false;
  let scrubCards = process.env.COMPUTAH_SCRUB_CARDS === '1';
  let helperPath: string | undefined = process.env.COMPUTAH_BIN?.trim() || undefined;
  let printManifest = false;
  let doctor = false;
  let json = false;
  let installClient: InstallClient | undefined;
  let applyInstall = false;

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i]!;
    if (arg === 'doctor' && i === 0) {
      doctor = true;
    } else if (arg === 'install' && i === 0) {
      const target = argv[++i];
      if (!target || !isInstallClient(target)) {
        throw new Error('install requires one of: claude, codex, cursor, opencode');
      }
      installClient = target;
    } else if (arg === '--apply') {
      applyInstall = true;
    } else if (arg === 'mcp' && i === 0) {
      continue;
    } else if (arg === '--stdio') {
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
    } else if (arg === '--deny-app') {
      const val = argv[++i];
      if (!val || !val.trim()) throw new Error('--deny-app requires a non-empty app name or bundle ID');
      hasDenyFlag = true;
      denied.push(val.trim());
    } else if (arg === '--scrub-cards') {
      scrubCards = true;
    } else if (arg === '--all-apps') {
      allApps = true;
    } else if (arg === '--helper') {
      const val = argv[++i];
      if (!val || !val.trim()) throw new Error('--helper requires a path to computah');
      helperPath = val.trim();
    } else if (arg === '--print-manifest') {
      printManifest = true;
    } else if (arg === '--doctor') {
      doctor = true;
    } else if (arg === '--json') {
      json = true;
    } else if (arg === '--help' || arg === '-h') {
      process.stderr.write(
        [
          'Usage: computah [mcp|doctor|install <client>] [options]',
          '',
          'Options:',
          '  --app <name|bundleId>   Allow a specific app (repeatable)',
          '  --deny-app <name|id>    Deny a specific app (repeatable)',
          '  --all-apps              Allow all non-blocked apps',
          '  --scrub-cards           Redact Luhn payment card numbers and pause screenshots',
          '  --transport stdio|http  MCP transport (default: stdio)',
          '  --helper <path>         Path to native computah binary',
          '  --doctor, doctor        Check binary, permissions, displays, and live read',
          '  install <client>        Print MCP config (claude, codex, cursor, opencode); add --apply to write',
          '  --json                  Machine-readable JSON output for doctor',
          '  --print-manifest        Print deterministic MCP manifest JSON',
        ].join('\n') + '\n',
      );
      process.exit(0);
    } else {
      throw new Error(`Unknown argument: ${arg}`);
    }
  }

  const allowedApps = allApps ? undefined : hasAppFlag ? apps : parseAppListEnv('COMPUTAH_ALLOWED_APPS');
  const deniedApps = hasDenyFlag ? denied : parseAppListEnv('COMPUTAH_DENY_APPS');
  return {
    transport,
    ...(allowedApps !== undefined ? { allowedApps } : {}),
    ...(deniedApps !== undefined ? { deniedApps } : {}),
    ...(scrubCards ? { scrubCards: true } : {}),
    ...(helperPath !== undefined ? { helperPath } : {}),
    printManifest,
    doctor,
    ...(json ? { json: true } : {}),
    ...(installClient !== undefined ? { installClient } : {}),
    ...(applyInstall ? { applyInstall: true } : {}),
  };
}

function formatDoctorHuman(report: Record<string, unknown>, missing: readonly string[]): string {
  const ok = report.ok === true;
  const mark = (pass: boolean) => (pass ? 'PASS' : 'FAIL');
  const lines: string[] = [
    `computah doctor (${String(report.platform)}/${String(report.arch)}, Node ${String(report.node)})`,
    `[${mark(Boolean(report.helperBinary))}] Native driver: ${report.helperBinary ?? 'not found'}`,
  ];
  if (report.platform === 'darwin' && report.helperBinary) {
    const disclaimed = report.tccSelfDisclaim === true;
    lines.push(
      `[INFO] macOS TCC attribution: ${
        disclaimed
          ? 'helper .app bundle (--disclaim active; permissions stay attached across updates)'
          : 'parent terminal / host app (use a signed Computah.app bundle for persistent standalone permissions)'
      }`,
    );
  }
  const status = report.status as Record<string, unknown> | undefined;
  const perms = status?.permissions as Record<string, unknown> | undefined;
  if (perms) {
    lines.push(`[${mark(perms.accessibility_trusted !== false)}] Accessibility permission`);
    lines.push(`[${mark(perms.screen_recording_trusted !== false)}] Screen recording / capture`);
    if (report.platform === 'darwin') {
      const im = perms.input_monitoring_trusted === true;
      lines.push(`[${im ? 'PASS' : 'INFO'}] Input Monitoring (optional; enables hardware Escape foreground lock)`);
    }
  }
  if (typeof report.displayCount === 'number') {
    lines.push(`[${mark(report.displayCount > 0)}] Displays detected: ${report.displayCount}`);
  }
  if (typeof report.runningApps === 'number') {
    lines.push(`[${mark(report.runningApps > 0)}] Live app probe: ${report.runningApps} running app(s)`);
  }
  if (missing.length > 0) {
    lines.push('', 'Next steps:');
    for (const step of missing) lines.push(`  - ${step}`);
  }
  lines.push('', ok ? 'Ready.' : 'Setup incomplete.');
  return `${lines.join('\n')}\n`;
}

async function runDoctor(helperPathOverride: string | undefined, asJson: boolean): Promise<void> {
  const binaryPath = helperPathOverride ?? resolveInstalledHelperPathSync();
  const report: Record<string, unknown> = {
    platform: process.platform,
    arch: process.arch,
    node: process.version,
    helperBinary: binaryPath ?? null,
    tccSelfDisclaim: binaryPath ? shouldDisclaimHelper(binaryPath) : false,
  };
  if (!binaryPath) {
    const missing = ['Build or install the native driver first: cargo build --release'];
    report.ok = false;
    report.nextSteps = missing;
    process.stdout.write(asJson ? `${JSON.stringify(report, null, 2)}\n` : formatDoctorHuman(report, missing));
    process.exitCode = 1;
    return;
  }
  const supervisor = new HelperSupervisor({ command: binaryPath });
  try {
    const [status, displays, apps] = await Promise.all([
      supervisor.request('status', {}),
      supervisor.request('displays', {}),
      supervisor.request('apps', {}),
    ]);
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
        missing.push(
          'Grant Accessibility: open "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"',
        );
      }
      if (perms.screen_recording_trusted === false) {
        missing.push(
          'Grant Screen Recording: open "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"',
        );
      }
      if (perms.input_monitoring_trusted === false) {
        missing.push(
          'Optional (foreground Escape lock): open "x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent"',
        );
      }
    }
    report.ok = missing.filter((m) => !m.startsWith('Optional')).length === 0;
    report.status = statusObj;
    report.displayCount = Array.isArray(displays) ? displays.length : 0;
    report.displays = displays;
    report.runningApps = Array.isArray(apps) ? apps.length : 0;
    if (missing.length > 0) report.nextSteps = missing;
    process.stdout.write(asJson ? `${JSON.stringify(report, null, 2)}\n` : formatDoctorHuman(report, missing));
    if (!report.ok) process.exitCode = 1;
  } finally {
    await supervisor.shutdown().catch(() => undefined);
  }
}

async function main() {
  const args = parseCliArgs(process.argv.slice(2));
  if (args.installClient) {
    const out = args.applyInstall
      ? applyInstallConfig(args.installClient, {
          ...(args.allowedApps ? { allowedApps: args.allowedApps } : {}),
        })
      : renderInstallInstructions(args.installClient, {
          ...(args.allowedApps ? { allowedApps: args.allowedApps } : {}),
        });
    process.stdout.write(`${out}\n`);
    return;
  }
  if (args.doctor) {
    await runDoctor(args.helperPath, args.json === true);
    return;
  }
  const server = await createComputerMcpServer({
    ...(args.allowedApps !== undefined ? { allowedApps: args.allowedApps } : {}),
    ...(args.deniedApps !== undefined ? { deniedApps: args.deniedApps } : {}),
    ...(args.scrubCards ? { scrubCards: true } : {}),
    ...(args.helperPath !== undefined ? { helperPath: args.helperPath } : {}),
  });

  const abort = new AbortController();
  const stop = () => abort.abort();
  const close = () => {
    stop();
    void server.close().catch(() => {
      process.exitCode = 1;
      process.stderr.write('computah mcp: shutdown failed\n');
    });
  };
  const onStdoutError = (err: NodeJS.ErrnoException) => {
    if (err.code !== 'EPIPE' && err.code !== 'ERR_STREAM_DESTROYED') {
      process.exitCode = 1;
      process.stderr.write('computah mcp: stdout failed\n');
    }
    close();
  };
  const onUnhandledRejection = () => {
    process.exitCode = 1;
    process.stderr.write('computah mcp: unexpected rejection, shutting down\n');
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
        ? 'all non-blocked apps'
        : args.allowedApps.length === 0
          ? 'none (empty allowlist)'
          : args.allowedApps.join(', ');
    process.stderr.write(`computah mcp ready (scope: ${scopeLabel})\n`);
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
    process.stderr.write(`computah mcp error: ${err instanceof Error ? err.message : String(err)}\n`);
    process.exitCode = 1;
  });
}
