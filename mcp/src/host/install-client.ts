import { randomBytes } from 'node:crypto';
import { copyFileSync, existsSync, mkdirSync, readFileSync, renameSync, writeFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

export type InstallClient = 'claude' | 'claude-desktop' | 'codex' | 'cursor' | 'opencode' | 'antigravity';

export const MCP_SERVER_KEY = 'computah-driver';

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

export type InstallOptions = {
  readonly allowedApps?: readonly string[];
  readonly deniedApps?: readonly string[];
  readonly allowHostApp?: boolean;
  readonly scrubCards?: boolean;
  readonly entryPath?: string;
  readonly nodePath?: string;
  readonly command?: string;
  readonly commandPrefixArgs?: readonly string[];
  readonly env?: Readonly<Record<string, string>>;
};

export type ApplyInstallOptions = InstallOptions & {
  readonly homeDir?: string;
};

function defaultCliEntrypoint(): string {
  return resolve(dirname(fileURLToPath(import.meta.url)), 'computer-use-mcp-cli.js');
}

/**
 * Normalize version-pinned Node paths (Homebrew Cellar, nvm, fnm, volta, asdf, mise)
 * to a stable symlink or bare `node` so client configs survive Node upgrades.
 */
export function resolvePortableNodePath(
  execPath: string = process.execPath,
  exists: (path: string) => boolean = existsSync,
): string {
  const cellarMatch = /^(.*)\/Cellar\/([^/]+)\/[^/]+\/bin\/(node(?:\.exe)?)$/.exec(execPath);
  if (cellarMatch) {
    const [, prefix, formula, bin] = cellarMatch;
    if (formula === 'node') {
      const linked = `${prefix}/bin/${bin}`;
      if (exists(linked)) return linked;
    }
    const optStable = `${prefix}/opt/${formula}/bin/${bin}`;
    if (exists(optStable)) return optStable;
  }

  const nvmMatch = /^(.*\/\.nvm)\/versions\/node\/[^/]+\/bin\/(node(?:\.exe)?)$/.exec(execPath);
  if (nvmMatch) {
    const [, nvmDir, bin] = nvmMatch;
    const current = `${nvmDir}/current/bin/${bin}`;
    if (exists(current)) return current;
    return bin!;
  }

  const fnmMatch = /^(.*\/fnm)\/node-versions\/[^/]+\/installation\/bin\/(node(?:\.exe)?)$/.exec(execPath);
  if (fnmMatch) {
    const [, fnmDir, bin] = fnmMatch;
    const aliasDefault = `${fnmDir}/aliases/default/bin/${bin}`;
    if (exists(aliasDefault)) return aliasDefault;
    return bin!;
  }

  const voltaMatch = /^(.*\/\.volta)\/tools\/image\/node\/[^/]+\/bin\/(node(?:\.exe)?)$/.exec(execPath);
  if (voltaMatch) {
    const [, voltaDir, bin] = voltaMatch;
    const shim = `${voltaDir}/bin/${bin}`;
    if (exists(shim)) return shim;
    return bin!;
  }

  const asdfMatch = /^(.*\/\.asdf)\/installs\/nodejs\/[^/]+\/bin\/(node(?:\.exe)?)$/.exec(execPath);
  if (asdfMatch) {
    const [, asdfDir, bin] = asdfMatch;
    const shim = `${asdfDir}/shims/${bin}`;
    if (exists(shim)) return shim;
    return bin!;
  }

  const miseMatch = /^(.*\/mise)\/installs\/node\/[^/]+\/bin\/(node(?:\.exe)?)$/.exec(execPath);
  if (miseMatch) {
    const [, miseDir, bin] = miseMatch;
    const shim = `${miseDir}/shims/${bin}`;
    if (exists(shim)) return shim;
    return bin!;
  }

  return execPath;
}

function serverArgs(options: InstallOptions, previous: unknown): string[] {
  if (!Array.isArray(previous) || previous.some(arg => typeof arg !== 'string')) throw new Error('Invalid existing server arguments');
  const allowed: string[] = [], denied: string[] = [];
  let host = false, scrub = false;
  for (let i = 0; i < previous.length; i++) {
    const flag = previous[i];
    if (flag === '--app' || flag === '--deny-app') {
      const value = previous[++i];
      if (!value?.trim()) throw new Error('Missing existing app restriction');
      (flag === '--app' ? allowed : denied).push(value);
    } else if (flag === '--allow-host-app') host = true;
    else if (flag === '--scrub-cards') scrub = true;
    else if (flag.startsWith('--') && flag !== '--stdio') throw new Error('Custom server arguments require a manual update');
  }
  const args: string[] = [];
  if (options.allowedApps?.length === 0) throw new Error('An empty allowlist cannot be represented by --app flags.');
  for (const app of options.allowedApps ?? allowed) args.push('--app', app);
  for (const app of new Set([...denied, ...(options.deniedApps ?? [])])) args.push('--deny-app', app);
  if (options.allowHostApp ?? host) args.push('--allow-host-app');
  if (options.scrubCards ?? scrub) args.push('--scrub-cards');
  return args;
}

function claudeDesktopConfigPath(home: string, platform: NodeJS.Platform = process.platform): string {
  if (platform === 'darwin') {
    return join(home, 'Library', 'Application Support', 'Claude', 'claude_desktop_config.json');
  }
  if (platform === 'win32') {
    const appData = (home === homedir() && process.env.APPDATA?.trim()) || join(home, 'AppData', 'Roaming');
    return join(appData, 'Claude', 'claude_desktop_config.json');
  }
  return join(home, '.config', 'Claude', 'claude_desktop_config.json');
}

function antigravityConfigPath(home: string): string {
  return join(home, '.gemini', 'antigravity', 'mcp_config.json');
}

/** Strip JSONC comments (`//`, `/* ... *\/`) and trailing commas outside string literals. */
export function stripJsonc(raw: string): string {
  let out = '';
  let inString = false;
  let escaped = false;
  for (let i = 0; i < raw.length; i++) {
    const ch = raw[i]!;
    const next = raw[i + 1];
    if (inString) {
      out += ch;
      if (escaped) {
        escaped = false;
      } else if (ch === '\\') {
        escaped = true;
      } else if (ch === '"') {
        inString = false;
      }
      continue;
    }
    if (ch === '"') {
      inString = true;
      out += ch;
      continue;
    }
    if (ch === '/' && next === '/') {
      while (i < raw.length && raw[i] !== '\n') i++;
      if (i < raw.length) out += '\n';
      continue;
    }
    if (ch === '/' && next === '*') {
      i += 2;
      while (i < raw.length && !(raw[i] === '*' && raw[i + 1] === '/')) {
        if (raw[i] === '\n') out += '\n';
        i++;
      }
      i++;
      continue;
    }
    out += ch;
  }
  // Remove trailing commas before `}` or `]` outside strings.
  let cleaned = '';
  inString = false;
  escaped = false;
  for (let i = 0; i < out.length; i++) {
    const ch = out[i]!;
    if (inString) {
      cleaned += ch;
      if (escaped) escaped = false;
      else if (ch === '\\') escaped = true;
      else if (ch === '"') inString = false;
      continue;
    }
    if (ch === '"') {
      inString = true;
      cleaned += ch;
      continue;
    }
    if (ch === ',') {
      let j = i + 1;
      while (j < out.length && /\s/.test(out[j]!)) j++;
      if (out[j] === '}' || out[j] === ']') continue;
    }
    cleaned += ch;
  }
  return cleaned;
}

function writeFileAtomicWithBackup(targetPath: string, content: string): void {
  mkdirSync(dirname(targetPath), { recursive: true });
  if (existsSync(targetPath)) {
    copyFileSync(targetPath, `${targetPath}.bak`);
  }
  const tmpPath = `${targetPath}.tmp-${process.pid}-${randomBytes(4).toString('hex')}`;
  writeFileSync(tmpPath, content, { mode: 0o600, flag: 'wx' });
  renameSync(tmpPath, targetPath);
}

/** Parse a TOML `[a.b."c"]` table header line into unquoted path segments, stripping trailing `# comments`. */
function parseTomlTableHeader(line: string): readonly string[] | undefined {
  const trimmed = line.trim();
  if (!trimmed.startsWith('[') || trimmed.startsWith('[[')) return undefined;
  let inQuote: '"' | "'" | null = null;
  let escaped = false;
  let closeIdx = -1;
  for (let i = 1; i < trimmed.length; i++) {
    const ch = trimmed[i]!;
    if (inQuote) {
      if (inQuote === '"' && escaped) {
        escaped = false;
      } else if (inQuote === '"' && ch === '\\') {
        escaped = true;
      } else if (ch === inQuote) {
        inQuote = null;
      }
      continue;
    }
    if (ch === '"' || ch === "'") {
      inQuote = ch;
    } else if (ch === ']') {
      closeIdx = i;
      break;
    }
  }
  if (closeIdx < 0) return undefined;
  const trailing = trimmed.slice(closeIdx + 1).trim();
  if (trailing && !trailing.startsWith('#')) return undefined;
  const inner = trimmed.slice(1, closeIdx);
  const segments: string[] = [];
  let cur = '';
  let quote: '"' | "'" | null = null;
  escaped = false;
  for (let i = 0; i < inner.length; i++) {
    const ch = inner[i]!;
    if (quote) {
      if (quote === '"' && escaped) {
        cur += ch;
        escaped = false;
      } else if (quote === '"' && ch === '\\') {
        escaped = true;
      } else if (ch === quote) {
        quote = null;
      } else {
        cur += ch;
      }
      continue;
    }
    if (ch === '"' || ch === "'") {
      quote = ch;
    } else if (ch === '.') {
      segments.push(cur.trim());
      cur = '';
    } else {
      cur += ch;
    }
  }
  segments.push(cur.trim());
  return segments.every((s) => s.length > 0) ? segments : undefined;
}

/**
 * Remove a TOML table and all of its sub-tables (e.g. `[mcp_servers."computah-driver"]` and
 * `[mcp_servers."computah-driver".env]`), tolerating comments, whitespace, and quoted keys.
 */
function removeTomlTableTree(
  content: string,
  targetPrefix: readonly string[],
): { readonly changed: boolean; readonly text: string } {
  const lines = content.split('\n');
  const out: string[] = [];
  let skipping = false;
  let changed = false;
  for (const line of lines) {
    const trimmed = line.trim();
    const header = parseTomlTableHeader(trimmed);
    if (header) {
      const matchesTarget =
        header.length >= targetPrefix.length && targetPrefix.every((seg, idx) => header[idx] === seg);
      if (matchesTarget) {
        skipping = true;
        changed = true;
        continue;
      }
      skipping = false;
    } else if (skipping && trimmed.startsWith('[[')) {
      skipping = false;
    }
    if (!skipping) out.push(line);
  }
  const cleaned = out.join('\n').replace(/\n{3,}/g, '\n\n').trimEnd();
  return { changed, text: cleaned ? `${cleaned}\n` : '' };
}

/** Warns when an install has no `--app` scope: the agent can then reach every app the safety floor allows. */
export function installScopeWarning(options: Pick<InstallOptions, 'allowedApps'> = {}): string | undefined {
  if (options.allowedApps && options.allowedApps.length > 0) return undefined;
  return [
    'Warning: no --app given, so whole-desktop access is enabled: the agent can drive every app that is not blocked',
    '(including other terminals and editors). To scope it, re-run with one or more --app flags, for example:',
    '  computah-driver install <client> --app <name> --apply',
  ].join('\n');
}

function resolveLaunchSpec(options: InstallOptions, previous: unknown = []): {
  readonly command: string;
  readonly args: string[];
  readonly env?: Readonly<Record<string, string>>;
} {
  const command = options.command ?? resolvePortableNodePath(options.nodePath);
  const baseArgs = options.commandPrefixArgs
    ? [...options.commandPrefixArgs]
    : [options.entryPath ?? defaultCliEntrypoint()];
  const args = [...baseArgs, ...serverArgs(options, previous)];
  const envEntries = options.env ? Object.entries(options.env).filter(([, v]) => v.length > 0) : [];
  const env = envEntries.length > 0 ? Object.fromEntries(envEntries) : undefined;
  return { command, args, ...(env ? { env } : {}) };
}

/** Quote one argument for the shell a user on `platform` pastes into: PowerShell on Windows, POSIX sh elsewhere. */
function shellQuote(arg: string, platform: NodeJS.Platform): string {
  if (/^[\w%+=:./\\-][\w@%+=:./\\-]*$/.test(arg)) return arg;
  return platform === 'win32' ? `'${arg.replace(/'/g, "''")}'` : `'${arg.replace(/'/g, `'\\''`)}'`;
}

export function renderInstallInstructions(
  client: InstallClient,
  options: InstallOptions = {},
  platform: NodeJS.Platform = process.platform,
): string {
  const { command: cmd, args, env } = resolveLaunchSpec(options);

  if (client === 'claude') {
    const q = (a: string) => shellQuote(a, platform);
    const envFlags = Object.entries(env ?? {}).map(([k, v]) => `-e ${q(`${k}=${v}`)} `).join('');
    const base = [cmd, ...(options.commandPrefixArgs ?? [options.entryPath ?? defaultCliEntrypoint()])];
    // PowerShell: `npx` resolves to npx.ps1, which the default execution policy blocks; `cmd /c npx` is
    // what clients spawn, so the doctor line runs `npx.cmd` directly. A quoted path needs the call operator.
    const doctorArgs = platform === 'win32' && base[0] === 'cmd' ? ['npx.cmd', ...base.slice(3)] : base;
    const doctor = `${platform === 'win32' && q(doctorArgs[0]!).startsWith("'") ? '& ' : ''}${doctorArgs.map(q).join(' ')} doctor`;
    const doctorEnv = Object.entries(env ?? {})
      .map(([k, v]) => (platform === 'win32' ? `$env:${k} = '${v.replace(/'/g, "''")}'; ` : `${k}=${q(v)} `))
      .join('');
    return [
      `# Register ${MCP_SERVER_KEY} with Claude Code:`,
      // The name goes before `-e`: Claude Code reads every argument after `-e` as another variable.
      `claude mcp add --scope user ${MCP_SERVER_KEY} ${envFlags}-- ${[cmd, ...args].map(q).join(' ')}`,
      '',
      '# Then verify permissions and displays:',
      `${doctorEnv}${doctor}`,
    ].join('\n');
  }

  if (client === 'codex') {
    const lines = [
      '# Add to ~/.codex/config.toml:',
      `[mcp_servers.${MCP_SERVER_KEY}]`,
      `command = ${JSON.stringify(cmd)}`,
      `args = ${JSON.stringify(args)}`,
    ];
    if (env) {
      lines.push('', `[mcp_servers.${MCP_SERVER_KEY}.env]`);
      for (const [k, v] of Object.entries(env)) lines.push(`${k} = ${JSON.stringify(v)}`);
    }
    return lines.join('\n');
  }

  const { path, section } = jsonLocation(client, '~');
  return [
    `# Add to ${path} (inside "${section}"):`,
    JSON.stringify({ [MCP_SERVER_KEY]: jsonEntry(client, options) }, null, 2),
  ].join('\n');
}

type JsonClient = Exclude<InstallClient, 'claude' | 'codex'>;

function jsonLocation(client: JsonClient, home: string) {
  const paths = {
    cursor: join(home, '.cursor', 'mcp.json'),
    'claude-desktop': claudeDesktopConfigPath(home),
    antigravity: antigravityConfigPath(home),
    opencode: join(home, '.config', 'opencode', 'opencode.json'),
  };
  return { path: paths[client], section: client === 'opencode' ? 'mcp' as const : 'mcpServers' as const };
}

function jsonEntry(client: JsonClient, options: InstallOptions, prior: Record<string, unknown> = {}) {
  const combined = client === 'opencode';
  const key = combined ? 'environment' : 'env';
  const { command, args, env } = resolveLaunchSpec(options, combined ? prior.command : prior.args);
  const oldEnv = prior[key];
  if (oldEnv !== undefined && (!oldEnv || typeof oldEnv !== 'object' || Array.isArray(oldEnv))) throw new Error('Invalid server environment');
  return {
    ...(combined ? { enabled: true } : {}),
    ...prior,
    ...(combined ? { type: 'local', command: [command, ...args] } : { command, args }),
    ...(env ? { [key]: { ...oldEnv, ...env } } : {}),
  };
}

function removeJsonServer(configPath: string, sectionKey: 'mcpServers' | 'mcp'): string {
  if (!existsSync(configPath)) return `${configPath} does not exist; nothing to remove.`;
  const current = JSON.parse(stripJsonc(readFileSync(configPath, 'utf8')));
  if (!current || typeof current !== 'object' || !current[sectionKey] || !(MCP_SERVER_KEY in current[sectionKey])) {
    return `No ${MCP_SERVER_KEY} entry found in ${configPath}.`;
  }
  const rest = { ...current[sectionKey] };
  delete rest[MCP_SERVER_KEY];
  const next = { ...current, [sectionKey]: rest };
  writeFileAtomicWithBackup(configPath, `${JSON.stringify(next, null, 2)}\n`);
  return `Removed ${MCP_SERVER_KEY} from ${configPath}`;
}

export function applyInstallConfig(client: InstallClient, options: ApplyInstallOptions = {}): string {
  const home = options.homeDir ?? homedir();
  if (client === 'claude') return `Run the printed command directly:\n${renderInstallInstructions(client, options)}`;
  if (client !== 'codex') {
    const { path, section } = jsonLocation(client, home);
    const current = existsSync(path) ? JSON.parse(stripJsonc(readFileSync(path, 'utf8'))) : {};
    const servers = current[section] ??= {};
    if (!servers || typeof servers !== 'object' || Array.isArray(servers)) throw new Error('Invalid server configuration');
    servers[MCP_SERVER_KEY] = jsonEntry(client, options, servers[MCP_SERVER_KEY]);
    writeFileAtomicWithBackup(path, JSON.stringify(current, null, 2) + '\n');
    return 'Updated ' + path;
  }
  const path = join(home, '.codex', 'config.toml');
  const current = existsSync(path) ? readFileSync(path, 'utf8') : '';
  const table = 'mcp_servers.' + MCP_SERVER_KEY;
  const lines = current.split('\n');
  const headers = lines.map(line => {
    const parts = parseTomlTableHeader(line);
    if (!parts) return line.trim().startsWith('[[') ? '' : undefined;
    return parts.some(part => part.includes('.')) ? '' : parts.join('.');
  });
  const update = (name: string, entries: Record<string, unknown>) => {
    let index = headers.indexOf(name);
    if (index < 0) {
      lines.push('[' + name + ']');
      index = headers.length;
      headers.push(name);
    }
    let end = index + 1;
    while (end < headers.length && headers[end] === undefined) end++;
    const fields = new Map(Object.entries(entries));
    for (let i = index + 1; i < end; i++) {
      const field = /^\s*["']?([\w-]+)["']?\s*=\s*(.*)$/.exec(lines[i]!);
      if (!field || !fields.has(field[1]!)) continue;
      const key = field[1]!;
      let value = fields.get(key);
      if (name === table && key === 'args') {
        try {
          value = resolveLaunchSpec(options, JSON.parse(field[2]!)).args;
        } catch {
          throw new Error('Cannot safely update custom Codex arguments. Leave the existing flags in place and edit the launcher manually.');
        }
      }
      lines[i] = key + ' = ' + JSON.stringify(value);
      fields.delete(key);
    }
    const extra = Array.from(fields, ([k, v]) => k + ' = ' + JSON.stringify(v));
    lines.splice(end, 0, ...extra);
    headers.splice(end, 0, ...extra.map(() => undefined));
  };
  const { command, args, env } = resolveLaunchSpec(options);
  const existed = headers.includes(table);
  update(table, { command, args });
  if (env) update(table + '.env', env);
  writeFileAtomicWithBackup(path, lines.join('\n').trimEnd() + '\n');
  return (existed ? 'Updated' : 'Appended') + ' [' + table + '] in ' + path;
}

export function applyUninstallConfig(
  client: InstallClient,
  options: { readonly homeDir?: string } = {},
): string {
  const home = options.homeDir ?? homedir();

  if (client === 'claude') {
    return `Run: claude mcp remove --scope user ${MCP_SERVER_KEY}`;
  }
  if (client !== 'codex') {
    const { path, section } = jsonLocation(client, home);
    return removeJsonServer(path, section);
  }
  const configPath = join(home, '.codex', 'config.toml');
  if (!existsSync(configPath)) return `${configPath} does not exist; nothing to remove.`;
  const current = readFileSync(configPath, 'utf8');
  const stripped = removeTomlTableTree(current, ['mcp_servers', MCP_SERVER_KEY]);
  if (!stripped.changed) return `No [mcp_servers.${MCP_SERVER_KEY}] block found in ${configPath}.`;
  writeFileAtomicWithBackup(configPath, stripped.text);
  return `Removed [mcp_servers.${MCP_SERVER_KEY}] from ${configPath}`;
}
