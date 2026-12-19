#!/usr/bin/env node
import { existsSync, readFileSync, realpathSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { Effect } from 'effect';
import { MISSING_DRIVER_HINT } from '../features/computer-use/helper-bundle.ts';
import {
  HelperSupervisor,
  resolveInstalledHelperPathSync,
  shouldDisclaimHelper,
} from '../features/computer-use/supervisor.ts';
import { ensureNativeHelper, installRuntimeBinary } from './auto-install.ts';
import { createComputerMcpServer } from './computer-use-mcp.ts';
import {
  applyInstallConfig,
  applyUninstallConfig,
  installScopeWarning,
  isInstallClient,
  renderInstallInstructions,
  resolvePortableNodePath,
  type ApplyInstallOptions,
  type InstallClient,
  type InstallOptions,
} from './install-client.ts';

export { MISSING_DRIVER_HINT, RELEASES_URL } from '../features/computer-use/helper-bundle.ts';
const PACKAGE_NAME = 'computah-driver';

/** How a client should launch this server: npx (stable across npx cache wipes) and/or a pinned COMPUTAH_BIN. */
export type InstallLaunch = { readonly npxPackage?: string; readonly helperBin?: string };

export function resolveInstallLaunch(
  cliPath: string,
  helperPath: string | undefined,
  version: string | undefined,
  cwd: string = process.cwd(),
): InstallLaunch {
  const fromNpxCache = /[\\/](?:_npx|dlx|bunx-[^\\/]+)[\\/]/.test(cliPath) && version !== undefined;
  return {
    ...(fromNpxCache ? { npxPackage: `${PACKAGE_NAME}@${version}` } : {}),
    ...(helperPath ? { helperBin: resolve(cwd, helperPath) } : {}),
  };
}

export function installOptionsWithLaunch<T extends InstallOptions>(
  options: T,
  launch: InstallLaunch,
  platform: NodeJS.Platform = process.platform,
): T {
  // Windows clients spawn without a shell, and `npx` there is `npx.cmd`, so it needs `cmd /c`.
  const npx =
    platform === 'win32'
      ? { command: 'cmd', commandPrefixArgs: ['/c', 'npx', '-y', launch.npxPackage!] }
      : { command: 'npx', commandPrefixArgs: ['-y', launch.npxPackage!] };
  if (platform === 'darwin' && launch.npxPackage) {
    const node = resolvePortableNodePath(options.nodePath);
    const dir = dirname(node);
    if (dir.startsWith('/') && existsSync(join(dir, 'npx'))) {
      npx.command = '/usr/bin/env';
      npx.commandPrefixArgs.unshift(`PATH=${dir}:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin`, 'npx');
    }
  }
  return {
    ...options,
    ...(launch.npxPackage ? npx : {}),
    ...(launch.helperBin ? { env: { ...options.env, COMPUTAH_BIN: launch.helperBin } } : {}),
  };
}

export function applyInstallWithLaunch(client: InstallClient, options: ApplyInstallOptions, launch: InstallLaunch): string {
  return applyInstallConfig(client, installOptionsWithLaunch(options, launch));
}

function packageVersion(): string | undefined {
  try {
    const pkg = JSON.parse(readFileSync(new URL('../../package.json', import.meta.url), 'utf8')) as { version?: unknown };
    return typeof pkg.version === 'string' ? pkg.version : undefined;
  } catch {
    return undefined;
  }
}

type CliArgs = {
  readonly transport: 'stdio' | 'http';
  readonly allowedApps?: readonly string[];
  readonly deniedApps?: readonly string[];
  readonly allowHostApp?: boolean;
  readonly scrubCards?: boolean;
  readonly helperPath?: string;
  readonly helperArgs?: readonly string[];
  readonly httpPort?: number;
  readonly tokenFile?: string;
  readonly printManifest: boolean;
  readonly doctor: boolean;
  readonly json?: boolean;
  readonly installClient?: InstallClient;
  readonly uninstallClient?: InstallClient;
  readonly installRuntime?: boolean;
  readonly applyInstall?: boolean;
  readonly evalCode?: string;
  readonly evalFile?: string;
  readonly evalStdin?: boolean;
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
  let allApps = false;
  let allowHostApp = process.env.COMPUTAH_ALLOW_HOST_APP === '1';
  let scrubCards = process.env.COMPUTAH_SCRUB_CARDS === '1';
  let helperPath: string | undefined = process.env.COMPUTAH_BIN?.trim() || undefined;
  let helperArgs: string[] | undefined;
  let httpPort: number | undefined;
  let tokenFile: string | undefined;
  let helperSsh: string | undefined;
  let remoteBin = 'computah';
  let printManifest = false;
  let doctor = false;
  let json = false;
  let installClient: InstallClient | undefined;
  let uninstallClient: InstallClient | undefined;
  let installRuntime = false;
  let applyInstall = false;
  let evalMode = false;
  let evalCode: string | undefined;
  let evalFile: string | undefined;
  let evalStdin = false;

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i]!;
    if (arg === 'doctor' && i === 0) {
      doctor = true;
    } else if (arg === 'install' && i === 0) {
      const target = argv[++i];
      if (!target || !isInstallClient(target)) {
        throw new Error('install requires one of: claude, claude-desktop, codex, cursor, opencode, antigravity');
      }
      installClient = target;
    } else if (arg === 'uninstall' && i === 0) {
      const target = argv[++i];
      if (!target || !isInstallClient(target)) {
        throw new Error('uninstall requires one of: claude, claude-desktop, codex, cursor, opencode, antigravity');
      }
      uninstallClient = target;
    } else if (arg === 'install-runtime' && i === 0) installRuntime = true;
    else if (arg === 'eval' && i === 0) {
      evalMode = true;
    } else if (arg === '--' && evalMode && evalCode === undefined && evalFile === undefined) {
      const val = argv[++i];
      if (val === undefined) throw new Error('eval -- requires a script argument');
      evalCode = val;
    } else if (arg === '--file' || arg === '-f') {
      const val = argv[++i];
      if (!val || !val.trim()) throw new Error('--file requires a script file path');
      evalFile = val.trim();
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
      denied.push(val.trim());
    } else if (arg === '--allow-host-app') {
      allowHostApp = true;
    } else if (arg === '--scrub-cards') {
      scrubCards = true;
    } else if (arg === '--no-app-guidance') {
      process.env.COMPUTAH_APP_GUIDANCE = '0';
    } else if (arg === '--all-apps') {
      allApps = true;
    } else if (arg === '--helper') {
      const val = argv[++i];
      if (!val || !val.trim()) throw new Error('--helper requires a path to computah');
      helperPath = val.trim();
    } else if (arg === '--helper-ssh') {
      const val = argv[++i];
      if (!val || !val.trim()) throw new Error('--helper-ssh requires a destination (e.g. user@host)');
      helperSsh = val.trim();
    } else if (arg === '--remote-bin') {
      const val = argv[++i];
      if (!val || !val.trim()) throw new Error('--remote-bin requires a remote binary path');
      remoteBin = val.trim();
    } else if (arg === '--port') {
      const val = argv[++i];
      const parsed = val ? Number(val) : Number.NaN;
      if (!Number.isInteger(parsed) || parsed < 1 || parsed > 65535) {
        throw new Error(`Invalid --port: ${val ?? '(missing)'} (expected 1..65535)`);
      }
      httpPort = parsed;
    } else if (arg === '--token-file') {
      const val = argv[++i];
      if (!val || !val.trim()) throw new Error('--token-file requires a file path');
      tokenFile = val.trim();
    } else if (arg === '--print-manifest') {
      printManifest = true;
    } else if (arg === '--doctor') {
      doctor = true;
    } else if (arg === '--json') {
      json = true;
    } else if (arg === '--help' || arg === '-h') {
      process.stderr.write(
        [
          'Usage: computah-driver [mcp|doctor|eval <code>|install <client>|uninstall <client>|install-runtime] [options]',
          '',
          'Options:',
          '  --app <name|bundleId>   Allow a specific app (repeatable)',
          '  --deny-app <name|id>    Deny a specific app (repeatable; unions with COMPUTAH_DENY_APPS)',
          '  --all-apps              Allow all non-blocked apps (still auto-denies own host app)',
          '  --allow-host-app        Opt out of auto-denying the agent host / launching terminal',
          '  --scrub-cards           Redact Luhn payment card numbers and pause screenshots',
          '  --no-app-guidance       Disable built-in per-app UI guidance notes (or set COMPUTAH_APP_GUIDANCE=0)',
          '  --transport stdio|http  MCP transport (default: stdio)',
          '  --port <1..65535>       Loopback port for --http (127.0.0.1 only; pair with tailscale serve or ssh -L)',
          '  --token-file <path>     Read Bearer token for --http from a file instead of generating a random one',
          '  --helper <path>         Path to native computah binary',
          '  --helper-ssh <u@host>   Drive a remote Linux/VM host over SSH stdio (`ssh -T -o BatchMode=yes --`)',
          '  --remote-bin <path>     Remote computah binary path for --helper-ssh (default: computah)',
          '  --version               Print the installed CLI version',
          '  --doctor, doctor        Check binary, permissions, displays, and live read',
          '  eval <code> | -f <file> Run a one-shot QuickJS script against the `computer` API',
          '  install <client>        Print MCP config (claude, claude-desktop, codex, cursor, opencode, antigravity); --apply to write',
          '  uninstall <client>      Remove computah-driver MCP config from a client',
          '  install-runtime         Download and verify the native computah binary into ~/.computah/runtime',
          '  --json                  Machine-readable JSON output for doctor/eval',
          '  --print-manifest        Print deterministic MCP manifest JSON',
        ].join('\n') + '\n',
      );
      process.exit(0);
    } else if (evalMode && !arg.startsWith('-') && evalCode === undefined && evalFile === undefined) {
      evalCode = arg;
    } else {
      throw new Error(`Unknown argument: ${arg}`);
    }
  }

  if (evalMode && evalCode === undefined && evalFile === undefined) {
    evalStdin = true;
  }

  if (helperSsh) {
    helperPath = 'ssh';
    helperArgs = ['-T', '-o', 'BatchMode=yes', '--', helperSsh, remoteBin];
  }
  const allowedApps = allApps ? undefined : hasAppFlag ? apps : parseAppListEnv('COMPUTAH_ALLOWED_APPS');
  const envDenied = parseAppListEnv('COMPUTAH_DENY_APPS') ?? [];
  const mergedDenied = [...new Set([...envDenied, ...denied])];
  const deniedApps = mergedDenied.length > 0 ? mergedDenied : undefined;
  return {
    transport,
    ...(allowedApps !== undefined ? { allowedApps } : {}),
    ...(deniedApps !== undefined ? { deniedApps } : {}),
    ...(allowHostApp ? { allowHostApp: true } : {}),
    ...(scrubCards ? { scrubCards: true } : {}),
    ...(helperPath !== undefined ? { helperPath } : {}),
    ...(helperArgs !== undefined ? { helperArgs } : {}),
    ...(httpPort !== undefined ? { httpPort } : {}),
    ...(tokenFile !== undefined ? { tokenFile } : {}),
    printManifest,
    doctor,
    ...(json ? { json: true } : {}),
    ...(installClient !== undefined ? { installClient } : {}),
    ...(uninstallClient !== undefined ? { uninstallClient } : {}),
    ...(installRuntime ? { installRuntime: true } : {}),
    ...(applyInstall ? { applyInstall: true } : {}),
    ...(evalCode !== undefined ? { evalCode } : {}),
    ...(evalFile !== undefined ? { evalFile } : {}),
    ...(evalStdin ? { evalStdin: true } : {}),
  };
}

function formatDoctorHuman(report: Record<string, unknown>, missing: readonly string[]): string {
  const ok = report.ok === true;
  const mark = (pass: boolean) => (pass ? 'PASS' : 'FAIL');
  const lines: string[] = [
    `computah-driver doctor (${String(report.platform)}/${String(report.arch)}, Node ${String(report.node)})`,
    `[${mark(Boolean(report.helperBinary))}] Native driver: ${report.helperBinary ?? 'not found'}`,
  ];
  if (report.platform === 'darwin' && report.helperBinary) {
    const disclaimed = report.tccSelfDisclaim === true;
    lines.push(
      `[INFO] macOS TCC attribution: ${
        disclaimed
          ? 'helper .app bundle (--disclaim active)'
          : 'parent terminal / host app (macOS attributes Accessibility & Screen Recording to the launching terminal or IDE)'
      }`,
    );
  }
  const status = report.status as Record<string, unknown> | undefined;
  if (status) lines.push(`[INFO] CLI ${report.version}, native driver ${status.version ?? 'version unavailable'}`);
  const perms = status?.permissions as Record<string, unknown> | undefined;
  if (perms) {
    lines.push(`[${mark(perms.accessibility_trusted !== false)}] Accessibility permission`);
    lines.push(`[${mark(perms.screen_recording_trusted !== false)}] Screen recording / capture`);
    lines.push(`[${mark(perms.screen_locked !== true)}] Screen unlocked`);
    if (report.platform === 'linux' && perms.accessibility_trusted === true) {
      lines.push('[INFO] Run doctor before opening Chromium or Electron apps. Apps opened earlier may need to be restarted.');
    }
    if (report.platform === 'darwin') {
      const im = perms.input_monitoring_trusted === true;
      lines.push(`[${im ? 'PASS' : 'INFO'}] Input Monitoring (optional; enables hardware Escape foreground lock)`);
    }
  }
  if (typeof report.displayCount === 'number') {
    lines.push(`[${mark(report.displayCount > 0)}] Displays detected: ${report.displayCount}`);
  }
  if (typeof report.runningApps === 'number') {
    lines.push(`[${report.runningApps > 0 ? 'PASS' : 'INFO'}] Live app probe: ${report.runningApps} running app(s)`);
  }
  if (missing.length > 0) {
    lines.push('', 'Next steps:');
    for (const step of missing) lines.push(`  - ${step}`);
  }
  lines.push('', ok ? 'Ready.' : 'Setup incomplete.');
  return `${lines.join('\n')}\n`;
}

export async function runDoctor(helperPathOverride: string | undefined, asJson: boolean): Promise<void> {
  const binaryPath = helperPathOverride ?? resolveInstalledHelperPathSync();
  const report: Record<string, unknown> = {
    platform: process.platform,
    arch: process.arch,
    node: process.version,
    version: packageVersion(),
    helperBinary: binaryPath ?? null,
    tccSelfDisclaim: binaryPath ? shouldDisclaimHelper(binaryPath) : false,
  };
  if (!binaryPath) {
    const missing = [MISSING_DRIVER_HINT];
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
    if (typeof statusObj.version === 'string' && report.version && statusObj.version !== report.version) {
      missing.push(`The native driver (${statusObj.version}) and CLI (${report.version}) differ. Install the matching driver at ${binaryPath}.`);
    }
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
    if (process.platform === 'linux') {
      if (perms.accessibility_trusted === false) {
        missing.push('Cannot reach AT-SPI. Run doctor in your graphical desktop session before opening Chromium or Electron apps.');
      }
      if (perms.screen_recording_trusted === false || !Array.isArray(displays) || !displays.length) {
        missing.push('No X11 display available. Run doctor from a terminal on your X11 desktop.');
      }
    }
    // Every action refuses while the driver sees the screen as locked, so doctor must not say Ready.
    if (perms.screen_locked === true) {
      missing.push(
        process.platform === 'linux'
          ? 'The screen reads as locked, so every action will be refused. Unlock it. If it is not locked, a screen locker computah cannot query is running (it asks GNOME, KDE, Cinnamon, MATE and XFCE over D-Bus; xscreensaver, i3lock and similar count as locked); stop it or switch to one of those.'
          : 'The screen is locked, so every action will be refused. Unlock it and run doctor again.',
      );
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
  if (process.argv[2] === '--version') {
    process.stdout.write((packageVersion() ?? 'unknown') + '\n');
    return;
  }
  const args = parseCliArgs(process.argv.slice(2));
  if (args.uninstallClient) {
    process.stdout.write(`${applyUninstallConfig(args.uninstallClient)}\n`);
    return;
  }
  if (args.installRuntime) { process.stdout.write(`${await installRuntimeBinary({ version: packageVersion() })}\n`); return; }
  const helperPath = args.helperPath ?? (args.helperArgs || args.printManifest ? undefined : await ensureNativeHelper({ version: packageVersion() }).catch((e) => { process.stderr.write(`computah-driver auto-install: ${e instanceof Error ? e.message : String(e)}\n`); return undefined; }));
  if (args.installClient) {
    const installOpts = {
      ...(args.allowedApps ? { allowedApps: args.allowedApps } : {}),
      ...(args.deniedApps ? { deniedApps: args.deniedApps } : {}),
      ...(args.allowHostApp ? { allowHostApp: true } : {}),
      ...(args.scrubCards ? { scrubCards: true } : {}),
    };
    const helper = args.helperArgs === undefined ? (helperPath ?? resolveInstalledHelperPathSync()) : undefined;
    if (args.helperArgs === undefined && !helper) process.stderr.write(`Warning: ${MISSING_DRIVER_HINT}\n`);
    const launch = resolveInstallLaunch(realpathSync(fileURLToPath(import.meta.url)), helper, packageVersion());
    const launchOpts = installOptionsWithLaunch(installOpts, launch);
    const out = args.applyInstall
      ? applyInstallConfig(args.installClient, launchOpts)
      : renderInstallInstructions(args.installClient, launchOpts);
    process.stdout.write(`${out}\n`);
    const warning = installScopeWarning(installOpts);
    if (warning) process.stderr.write(`${warning}\n`);
    return;
  }
  if (args.doctor) {
    await runDoctor(helperPath, args.json === true);
    return;
  }
  if (args.evalCode !== undefined || args.evalFile !== undefined || args.evalStdin) {
    const code =
      args.evalFile !== undefined
        ? readFileSync(args.evalFile, 'utf8')
        : args.evalCode !== undefined
          ? args.evalCode
          : readFileSync(0, 'utf8');
    if (!code.trim()) {
      throw new Error('eval requires JavaScript code as an argument, via --file, or on stdin');
    }
    const server = await createComputerMcpServer({
      ...(args.allowedApps !== undefined ? { allowedApps: args.allowedApps } : {}),
      ...(args.deniedApps !== undefined ? { deniedApps: args.deniedApps } : {}),
      ...(args.allowHostApp ? { allowHostApp: true } : {}),
      ...(args.scrubCards ? { scrubCards: true } : {}),
      ...(helperPath !== undefined ? { helperPath } : {}),
      ...(args.helperArgs !== undefined ? { helperArgs: args.helperArgs } : {}),
    });
    try {
      const result = await server.target.engine.runTool(1, 'repl', { code });
      const text = result.text ?? '';
      if (args.json) {
        process.stdout.write(`${JSON.stringify({ ok: !result.isError, text, notice: result.notice, images: result.images?.length ?? 0 }, null, 2)}\n`);
      } else {
        if (text) process.stdout.write(text.endsWith('\n') ? text : `${text}\n`);
        if (result.notice) process.stderr.write(`${result.notice}\n`);
      }
      if (result.isError) process.exitCode = 1;
    } finally {
      await server.close();
    }
    return;
  }
  const server = await createComputerMcpServer({
    ...(args.allowedApps !== undefined ? { allowedApps: args.allowedApps } : {}),
    ...(args.deniedApps !== undefined ? { deniedApps: args.deniedApps } : {}),
    ...(args.allowHostApp ? { allowHostApp: true } : {}),
    ...(args.scrubCards ? { scrubCards: true } : {}),
    ...(helperPath !== undefined ? { helperPath } : {}),
    ...(args.helperArgs !== undefined ? { helperArgs: args.helperArgs } : {}),
  });

  const abort = new AbortController();
  const stop = () => abort.abort();
  const close = () => {
    stop();
    void server.close().catch(() => {
      process.exitCode = 1;
      process.stderr.write('computah-driver mcp: shutdown failed\n');
    });
  };
  const onStdoutError = (err: NodeJS.ErrnoException) => {
    if (err.code !== 'EPIPE' && err.code !== 'ERR_STREAM_DESTROYED') {
      process.exitCode = 1;
      process.stderr.write('computah-driver mcp: stdout failed\n');
    }
    close();
  };
  const onUnhandledRejection = () => {
    process.exitCode = 1;
    process.stderr.write('computah-driver mcp: unexpected rejection, shutting down\n');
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
    process.stderr.write(`computah-driver mcp ready (scope: ${scopeLabel}, host-deny: ${server.hostDenySource})\n`);
    if (args.transport === 'stdio') {
      await server.serveStdio({ signal: abort.signal });
      return;
    }
    const httpToken = args.tokenFile ? readFileSync(args.tokenFile, 'utf8').trim() : undefined;
    if (args.tokenFile && !httpToken) {
      throw new Error(`--token-file ${args.tokenFile} is empty`);
    }
    await Effect.runPromise(
      Effect.scoped(
        Effect.gen(function* () {
          const served = yield* server.serveHttp({
            ...(args.httpPort !== undefined ? { port: args.httpPort } : {}),
            ...(httpToken !== undefined ? { token: httpToken } : {}),
          });
          const announcement = args.tokenFile
            ? { url: served.url, tokenSource: 'file' }
            : { url: served.url, token: served.token };
          process.stdout.write(`${JSON.stringify(announcement)}\n`);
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
    process.stderr.write(`computah-driver error: ${err instanceof Error ? err.message : String(err)}\n`);
    process.exitCode = 1;
  });
}
