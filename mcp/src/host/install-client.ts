import { existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

export type InstallClient = 'claude' | 'claude-desktop' | 'codex' | 'cursor' | 'opencode' | 'antigravity';

const VALID_CLIENTS = new Set<InstallClient>([
  'claude',
  'claude-desktop',
  'codex',
  'cursor',
  'opencode',
  'antigravity',
]);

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

function claudeDesktopConfigPath(home: string, platform: NodeJS.Platform = process.platform): string {
  if (platform === 'darwin') {
    return join(home, 'Library', 'Application Support', 'Claude', 'claude_desktop_config.json');
  }
  if (platform === 'win32') {
    const appData = process.env.APPDATA?.trim() || join(home, 'AppData', 'Roaming');
    return join(appData, 'Claude', 'claude_desktop_config.json');
  }
  return join(home, '.config', 'Claude', 'claude_desktop_config.json');
}

function antigravityConfigPath(home: string): string {
  return join(home, '.gemini', 'antigravity', 'mcp_config.json');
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
      '# Register computah with Claude Code:',
      `claude mcp add computah -- ${cmd} ${quoted}`,
      '',
      '# Then verify permissions and displays:',
      `${cmd} ${entry} doctor`,
    ].join('\n');
  }

  if (client === 'claude-desktop') {
    return [
      `# Add to ${claudeDesktopConfigPath('~')} (inside "mcpServers"):`,
      JSON.stringify({ computah: { command: cmd, args } }, null, 2),
    ].join('\n');
  }

  if (client === 'codex') {
    return [
      '# Add to ~/.codex/config.toml:',
      '[mcp_servers.computah]',
      `command = ${JSON.stringify(cmd)}`,
      `args = ${JSON.stringify(args)}`,
    ].join('\n');
  }

  if (client === 'cursor') {
    return [
      '# Add to ~/.cursor/mcp.json (inside "mcpServers"):',
      JSON.stringify({ computah: { command: cmd, args } }, null, 2),
    ].join('\n');
  }

  if (client === 'antigravity') {
    return [
      '# Add to ~/.gemini/antigravity/mcp_config.json (inside "mcpServers"):',
      JSON.stringify({ computah: { command: cmd, args } }, null, 2),
    ].join('\n');
  }

  return [
    '# Add to ~/.config/opencode/opencode.json (inside "mcp"):',
    JSON.stringify({ computah: { type: 'local', command: [cmd, ...args], enabled: true } }, null, 2),
  ].join('\n');
}

function upsertJsonServer(
  configPath: string,
  sectionKey: 'mcpServers' | 'mcp',
  serverValue: Record<string, unknown>,
): string {
  const current = existsSync(configPath) ? JSON.parse(readFileSync(configPath, 'utf8')) : {};
  const next = {
    ...current,
    [sectionKey]: {
      ...(current[sectionKey] ?? {}),
      computah: serverValue,
    },
  };
  mkdirSync(dirname(configPath), { recursive: true });
  writeFileSync(configPath, `${JSON.stringify(next, null, 2)}\n`, 'utf8');
  return `Updated ${configPath}`;
}

function removeJsonServer(configPath: string, sectionKey: 'mcpServers' | 'mcp'): string {
  if (!existsSync(configPath)) return `${configPath} does not exist; nothing to remove.`;
  const current = JSON.parse(readFileSync(configPath, 'utf8'));
  if (!current || typeof current !== 'object' || !current[sectionKey] || !('computah' in current[sectionKey])) {
    return `No computah entry found in ${configPath}.`;
  }
  const rest = { ...current[sectionKey] };
  delete rest.computah;
  const next = { ...current, [sectionKey]: rest };
  writeFileSync(configPath, `${JSON.stringify(next, null, 2)}\n`, 'utf8');
  return `Removed computah from ${configPath}`;
}

function removeTomlSection(content: string, header: string): { readonly changed: boolean; readonly text: string } {
  const lines = content.split('\n');
  const out: string[] = [];
  let skipping = false;
  let changed = false;
  for (const line of lines) {
    const trimmed = line.trim();
    if (trimmed === header) {
      skipping = true;
      changed = true;
      continue;
    }
    if (skipping && trimmed.startsWith('[')) {
      skipping = false;
    }
    if (!skipping) out.push(line);
  }
  const cleaned = out.join('\n').replace(/\n{3,}/g, '\n\n').trimEnd();
  return { changed, text: cleaned ? `${cleaned}\n` : '' };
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
    return upsertJsonServer(join(home, '.cursor', 'mcp.json'), 'mcpServers', { command: cmd, args });
  }
  if (client === 'claude-desktop') {
    return upsertJsonServer(claudeDesktopConfigPath(home), 'mcpServers', { command: cmd, args });
  }
  if (client === 'antigravity') {
    return upsertJsonServer(antigravityConfigPath(home), 'mcpServers', { command: cmd, args });
  }
  if (client === 'opencode') {
    return upsertJsonServer(join(home, '.config', 'opencode', 'opencode.json'), 'mcp', {
      type: 'local',
      command: [cmd, ...args],
      enabled: true,
    });
  }
  if (client === 'codex') {
    const configPath = join(home, '.codex', 'config.toml');
    const current = existsSync(configPath) ? readFileSync(configPath, 'utf8') : '';
    const stripped = removeTomlSection(current, '[mcp_servers.computah]');
    const block = `[mcp_servers.computah]\ncommand = ${JSON.stringify(cmd)}\nargs = ${JSON.stringify(args)}\n`;
    mkdirSync(dirname(configPath), { recursive: true });
    const prefix = stripped.text.trimEnd();
    writeFileSync(configPath, prefix ? `${prefix}\n\n${block}` : block, 'utf8');
    return `${stripped.changed ? 'Updated' : 'Appended'} [mcp_servers.computah] in ${configPath}`;
  }

  return `Run the printed command directly:\n${renderInstallInstructions(client, options)}`;
}

export function applyUninstallConfig(
  client: InstallClient,
  options: { readonly homeDir?: string } = {},
): string {
  const home = options.homeDir ?? homedir();

  if (client === 'claude') {
    return 'Run: claude mcp remove computah';
  }
  if (client === 'cursor') {
    return removeJsonServer(join(home, '.cursor', 'mcp.json'), 'mcpServers');
  }
  if (client === 'claude-desktop') {
    return removeJsonServer(claudeDesktopConfigPath(home), 'mcpServers');
  }
  if (client === 'antigravity') {
    return removeJsonServer(antigravityConfigPath(home), 'mcpServers');
  }
  if (client === 'opencode') {
    return removeJsonServer(join(home, '.config', 'opencode', 'opencode.json'), 'mcp');
  }
  const configPath = join(home, '.codex', 'config.toml');
  if (!existsSync(configPath)) return `${configPath} does not exist; nothing to remove.`;
  const current = readFileSync(configPath, 'utf8');
  const stripped = removeTomlSection(current, '[mcp_servers.computah]');
  if (!stripped.changed) return `No [mcp_servers.computah] block found in ${configPath}.`;
  writeFileSync(configPath, stripped.text, 'utf8');
  return `Removed [mcp_servers.computah] from ${configPath}`;
}
