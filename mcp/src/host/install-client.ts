import { existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

export type InstallClient = 'claude' | 'codex' | 'cursor' | 'opencode';

const VALID_CLIENTS = new Set<InstallClient>(['claude', 'codex', 'cursor', 'opencode']);

export function isInstallClient(raw: string): raw is InstallClient {
  return VALID_CLIENTS.has(raw as InstallClient);
}

function defaultCliEntrypoint(): string {
  return resolve(dirname(fileURLToPath(import.meta.url)), 'computer-use-mcp-cli.js');
}

function serverArgs(entry: string, allowedApps?: readonly string[]): string[] {
  const args = [entry];
  if (allowedApps && allowedApps.length > 0) {
    for (const app of allowedApps) args.push('--app', app);
  }
  return args;
}

export function renderInstallInstructions(
  client: InstallClient,
  options: { readonly allowedApps?: readonly string[]; readonly entryPath?: string } = {},
): string {
  const entry = options.entryPath ?? defaultCliEntrypoint();
  const args = serverArgs(entry, options.allowedApps);
  const cmd = process.execPath;

  if (client === 'claude') {
    const quoted = args.map((a) => (/\s/.test(a) ? JSON.stringify(a) : a)).join(' ');
    return [
      '# Register lumen-computer with Claude Code:',
      `claude mcp add lumen-computer -- ${cmd} ${quoted}`,
      '',
      '# Then verify permissions and displays:',
      `${cmd} ${entry} doctor`,
    ].join('\n');
  }

  if (client === 'codex') {
    return [
      '# Add to ~/.codex/config.toml:',
      '[mcp_servers.lumen-computer]',
      `command = ${JSON.stringify(cmd)}`,
      `args = ${JSON.stringify(args)}`,
    ].join('\n');
  }

  if (client === 'cursor') {
    return [
      '# Add to ~/.cursor/mcp.json (inside "mcpServers"):',
      JSON.stringify({ 'lumen-computer': { command: cmd, args } }, null, 2),
    ].join('\n');
  }

  return [
    '# Add to ~/.config/opencode/opencode.json (inside "mcp"):',
    JSON.stringify({ 'lumen-computer': { type: 'local', command: [cmd, ...args], enabled: true } }, null, 2),
  ].join('\n');
}

export function applyInstallConfig(
  client: InstallClient,
  options: { readonly allowedApps?: readonly string[]; readonly entryPath?: string; readonly homeDir?: string } = {},
): string {
  const home = options.homeDir ?? homedir();
  const entry = options.entryPath ?? defaultCliEntrypoint();
  const args = serverArgs(entry, options.allowedApps);
  const cmd = process.execPath;

  if (client === 'cursor') {
    const configPath = join(home, '.cursor', 'mcp.json');
    const current = existsSync(configPath) ? JSON.parse(readFileSync(configPath, 'utf8')) : {};
    const next = {
      ...current,
      mcpServers: {
        ...(current.mcpServers ?? {}),
        'lumen-computer': { command: cmd, args },
      },
    };
    mkdirSync(dirname(configPath), { recursive: true });
    writeFileSync(configPath, `${JSON.stringify(next, null, 2)}\n`, 'utf8');
    return `Updated ${configPath}`;
  }

  if (client === 'opencode') {
    const configPath = join(home, '.config', 'opencode', 'opencode.json');
    const current = existsSync(configPath) ? JSON.parse(readFileSync(configPath, 'utf8')) : {};
    const next = {
      ...current,
      mcp: {
        ...(current.mcp ?? {}),
        'lumen-computer': { type: 'local', command: [cmd, ...args], enabled: true },
      },
    };
    mkdirSync(dirname(configPath), { recursive: true });
    writeFileSync(configPath, `${JSON.stringify(next, null, 2)}\n`, 'utf8');
    return `Updated ${configPath}`;
  }

  if (client === 'codex') {
    const configPath = join(home, '.codex', 'config.toml');
    const current = existsSync(configPath) ? readFileSync(configPath, 'utf8') : '';
    if (current.includes('[mcp_servers.lumen-computer]')) {
      return `${configPath} already contains [mcp_servers.lumen-computer]; update it manually or remove the old block first.`;
    }
    const block = `\n[mcp_servers.lumen-computer]\ncommand = ${JSON.stringify(cmd)}\nargs = ${JSON.stringify(args)}\n`;
    mkdirSync(dirname(configPath), { recursive: true });
    writeFileSync(configPath, `${current.trimEnd()}\n${block}`, 'utf8');
    return `Appended [mcp_servers.lumen-computer] to ${configPath}`;
  }

  return `Run the printed command directly:\n${renderInstallInstructions(client, options)}`;
}
