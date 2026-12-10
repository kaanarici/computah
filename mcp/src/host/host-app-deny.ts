import { execFileSync } from 'node:child_process';
import { existsSync, readFileSync, readlinkSync } from 'node:fs';
import { basename, join } from 'node:path';

export type ProcessEntry = {
  readonly pid: number;
  readonly ppid: number;
  readonly name: string;
  readonly exe?: string;
  readonly desktopId?: string;
};

export type HostAppDenyResult = {
  readonly apps: readonly string[];
  readonly source: 'parent-chain' | 'fallback' | 'disabled';
};

export const KNOWN_HOST_APPS_MACOS: readonly string[] = [
  'com.anthropic.claudefordesktop',
  'Claude',
  'com.openai.chat',
  'com.openai.codex',
  'ChatGPT',
  'Codex',
  'com.todesktop.230313mzl4w4u92',
  'Cursor',
  'Antigravity',
  'T3 Code',
  'com.t3tools.t3code',
];

export const KNOWN_HOST_APPS_LINUX: readonly string[] = [
  'claude',
  'claude-desktop',
  'codex',
  'chatgpt',
  'cursor',
  'antigravity',
  't3-code',
  't3code',
];

export const KNOWN_HOST_APPS_WINDOWS: readonly string[] = [
  'Claude',
  'Codex',
  'ChatGPT',
  'Cursor',
  'Antigravity',
  'T3 Code',
  'T3Code',
  'WindowsTerminal',
];

const NEUTRAL_ANCESTORS = new Set([
  'node',
  'nodejs',
  'npm',
  'npx',
  'pnpm',
  'yarn',
  'bun',
  'deno',
  'sh',
  'bash',
  'zsh',
  'fish',
  'dash',
  'ash',
  'ksh',
  'csh',
  'tcsh',
  'env',
  'sudo',
  'su',
  'doas',
  'systemd',
  'init',
  'launchd',
  'sshd',
  'ssh',
  'tmux',
  'screen',
  'login',
  'python',
  'python3',
  'uv',
  'dbus-run-session',
  'xvfb-run',
  'computah',
  'computah-driver',
  'docker-init',
  'tini',
  'dumb-init',
  'catatonit',
  'cmd',
  'powershell',
  'pwsh',
  'conhost',
  'openconsole',
  'explorer',
  'sihost',
  'svchost',
  'services',
  'wininit',
  'winlogon',
  'csrss',
  'smss',
  'system',
  'idle',
  'runtimebroker',
  'applicationframehost',
]);

const KNOWN_CLI_HOST_ALIASES: Readonly<Record<string, readonly string[]>> = {
  t3: ['T3 Code', 'com.t3tools.t3code', 't3-code', 't3code'],
  't3-code': ['T3 Code', 'com.t3tools.t3code', 't3-code', 't3code'],
  agy: ['Antigravity', 'antigravity'],
  antigravity: ['Antigravity', 'antigravity'],
  'antigravity-acp': ['Antigravity', 'antigravity'],
  claude: ['Claude', 'com.anthropic.claudefordesktop', 'claude', 'claude-desktop'],
  codex: ['Codex', 'com.openai.codex', 'codex'],
  cursor: ['Cursor', 'com.todesktop.230313mzl4w4u92', 'cursor'],
};

const KNOWN_LINUX_GUI_HOSTS = new Set([
  'claude',
  'claude-desktop',
  'codex',
  'chatgpt',
  'cursor',
  'code',
  'code-insiders',
  'codium',
  'antigravity',
  't3-code',
  't3code',
  'opencode',
  'windsurf',
  'zed',
  'gnome-terminal-server',
  'gnome-terminal',
  'konsole',
  'alacritty',
  'kitty',
  'wezterm-gui',
  'wezterm',
  'ghostty',
  'foot',
  'xfce4-terminal',
  'mate-terminal',
  'tilix',
  'terminator',
  'xterm',
  'urxvt',
  'rxvt',
  'st',
  'ptyxis',
  'kgx',
]);

/** Extract the outermost `.app` bundle path from a macOS executable path (skipping nested Helper.app sub-bundles). */
export function extractOuterMacAppBundle(execPath: string): string | undefined {
  const idx = execPath.indexOf('.app/');
  if (idx > 0) return execPath.slice(0, idx + 4);
  if (execPath.endsWith('.app')) return execPath;
  return undefined;
}

export function readMacBundleIdentifier(appBundlePath: string): string | undefined {
  const plistPath = join(appBundlePath, 'Contents', 'Info.plist');
  if (!existsSync(plistPath)) return undefined;
  try {
    const raw = readFileSync(plistPath);
    if (!raw.subarray(0, 8).equals(Buffer.from('bplist00'))) {
      const text = raw.toString('utf8');
      const m = /<key>\s*CFBundleIdentifier\s*<\/key>\s*<string>\s*([^<\s][^<]*?)\s*<\/string>/.exec(text);
      if (m?.[1]) return m[1].trim();
    }
    const out = execFileSync('/usr/bin/plutil', ['-extract', 'CFBundleIdentifier', 'raw', '-o', '-', plistPath], {
      encoding: 'utf8',
      timeout: 1_000,
      stdio: ['ignore', 'pipe', 'ignore'],
    }).trim();
    return out || undefined;
  } catch {
    return undefined;
  }
}

export function walkProcessTable(
  table: ReadonlyMap<number, ProcessEntry>,
  startPid: number,
  maxHops = 24,
): readonly ProcessEntry[] {
  const chain: ProcessEntry[] = [];
  const visited = new Set<number>();
  let cur = startPid;
  for (let hop = 0; hop < maxHops && cur > 1 && !visited.has(cur); hop++) {
    visited.add(cur);
    const entry = table.get(cur);
    if (!entry) break;
    chain.push(entry);
    if (entry.ppid <= 1 || entry.ppid === cur) break;
    cur = entry.ppid;
  }
  return chain;
}

function normalizeProcStem(raw: string): string {
  const base = basename(raw.trim().replace(/\\/g, '/'));
  return base.replace(/\.exe$/i, '').toLowerCase();
}

export function knownHostFallback(platform: NodeJS.Platform): readonly string[] {
  if (platform === 'darwin') return KNOWN_HOST_APPS_MACOS;
  if (platform === 'win32') return KNOWN_HOST_APPS_WINDOWS;
  return KNOWN_HOST_APPS_LINUX;
}

/**
 * Given an ancestor process chain (starting from the MCP server's parent PID upwards),
 * resolve the responsible host application identifiers to auto-deny.
 * Falls back to a per-OS known agent-host list when parent-chain detection yields no GUI host.
 */
export function resolveHostAppsFromChain(
  chain: readonly ProcessEntry[],
  platform: NodeJS.Platform,
  readBundleId: (appBundlePath: string) => string | undefined = readMacBundleIdentifier,
): HostAppDenyResult {
  const found: string[] = [];
  const pushUnique = (id: string | undefined) => {
    const clean = id?.trim();
    if (clean && !found.some((existing) => existing.toLowerCase() === clean.toLowerCase())) {
      found.push(clean);
    }
  };

  if (platform === 'darwin') {
    for (const entry of chain) {
      const target = entry.exe || entry.name;
      const bundle = extractOuterMacAppBundle(target);
      if (bundle) {
        pushUnique(readBundleId(bundle));
        pushUnique(basename(bundle, '.app'));
        continue;
      }
      const stem = normalizeProcStem(target);
      const aliases = KNOWN_CLI_HOST_ALIASES[stem];
      if (aliases) {
        for (const alias of aliases) pushUnique(alias);
      }
    }
  } else if (platform === 'linux') {
    for (const entry of chain) {
      if (entry.desktopId) {
        pushUnique(entry.desktopId);
      }
      const stem = normalizeProcStem(entry.exe || entry.name);
      if (!stem || NEUTRAL_ANCESTORS.has(stem)) continue;
      const aliases = KNOWN_CLI_HOST_ALIASES[stem];
      if (aliases) {
        for (const alias of aliases) pushUnique(alias);
      } else if (KNOWN_LINUX_GUI_HOSTS.has(stem) || entry.desktopId) {
        pushUnique(stem);
      }
    }
  } else if (platform === 'win32') {
    for (const entry of chain) {
      const rawName = entry.exe ? basename(entry.exe.replace(/\\/g, '/')) : entry.name;
      const stem = normalizeProcStem(rawName);
      if (!stem || NEUTRAL_ANCESTORS.has(stem)) continue;
      const aliases = KNOWN_CLI_HOST_ALIASES[stem];
      if (aliases) {
        for (const alias of aliases) pushUnique(alias);
      }
      pushUnique(rawName.replace(/\.exe$/i, ''));
      if (rawName.toLowerCase().endsWith('.exe')) pushUnique(rawName);
      // Stop at the first responsible non-shell host app on Windows.
      break;
    }
  }

  if (found.length > 0) {
    return { apps: found, source: 'parent-chain' };
  }
  return { apps: knownHostFallback(platform), source: 'fallback' };
}

function readMacProcessTable(): Map<number, ProcessEntry> {
  const table = new Map<number, ProcessEntry>();
  try {
    const out = execFileSync('/bin/ps', ['-axo', 'pid=,ppid=,comm='], {
      encoding: 'utf8',
      timeout: 2_000,
      maxBuffer: 4 * 1024 * 1024,
      stdio: ['ignore', 'pipe', 'ignore'],
    });
    for (const line of out.split('\n')) {
      const m = /^\s*(\d+)\s+(\d+)\s+(.+)$/.exec(line);
      if (!m) continue;
      const pid = Number(m[1]);
      const ppid = Number(m[2]);
      const comm = m[3]!.trim();
      table.set(pid, { pid, ppid, name: basename(comm), exe: comm });
    }
  } catch {
    // Fall back to known-host list below.
  }
  return table;
}

function readLinuxAncestorChain(startPid: number, maxHops = 24): readonly ProcessEntry[] {
  const chain: ProcessEntry[] = [];
  const visited = new Set<number>();
  let cur = startPid;
  for (let hop = 0; hop < maxHops && cur > 1 && !visited.has(cur); hop++) {
    visited.add(cur);
    let stat: string;
    try {
      stat = readFileSync(`/proc/${cur}/stat`, 'utf8');
    } catch {
      break;
    }
    const rparen = stat.lastIndexOf(')');
    const lparen = stat.indexOf('(');
    if (lparen < 0 || rparen <= lparen) break;
    const comm = stat.slice(lparen + 1, rparen);
    const rest = stat.slice(rparen + 2).split(' ');
    const ppid = Number(rest[1] ?? '0');
    let exe: string | undefined;
    try {
      exe = readlinkSync(`/proc/${cur}/exe`).replace(/ \(deleted\)$/, '');
    } catch {
      exe = undefined;
    }
    let desktopId: string | undefined;
    try {
      const environ = readFileSync(`/proc/${cur}/environ`, 'utf8');
      for (const entry of environ.split('\0')) {
        if (entry.startsWith('GIO_LAUNCHED_DESKTOP_FILE=')) {
          const val = entry.slice('GIO_LAUNCHED_DESKTOP_FILE='.length).trim();
          if (val) {
            desktopId = basename(val, '.desktop');
            break;
          }
        }
      }
    } catch {
      desktopId = undefined;
    }
    chain.push({
      pid: cur,
      ppid,
      name: comm,
      ...(exe ? { exe } : {}),
      ...(desktopId ? { desktopId } : {}),
    });
    if (!Number.isInteger(ppid) || ppid <= 1 || ppid === cur) break;
    cur = ppid;
  }
  return chain;
}

function readWindowsAncestorChain(startPid: number): readonly ProcessEntry[] {
  const psScript = [
    '$map = @{};',
    'Get-CimInstance Win32_Process | ForEach-Object { $map[[int]$_.ProcessId] = $_ };',
    `$cur = ${Math.trunc(startPid)}; $seen = @{}; $out = @();`,
    'for ($i = 0; $i -lt 24 -and $cur -gt 0 -and -not $seen.ContainsKey($cur); $i++) {',
    '  $seen[$cur] = $true;',
    '  $p = $map[$cur]; if (-not $p) { break }',
    '  $out += [pscustomobject]@{ pid = [int]$p.ProcessId; ppid = [int]$p.ParentProcessId; name = [string]$p.Name; exe = [string]$p.ExecutablePath };',
    '  $next = [int]$p.ParentProcessId; if ($next -le 0 -or $next -eq $cur) { break } $cur = $next',
    '}',
    '$out | ConvertTo-Json -Compress',
  ].join(' ');
  try {
    const raw = execFileSync(
      'powershell.exe',
      ['-NoProfile', '-NonInteractive', '-Command', psScript],
      {
        encoding: 'utf8',
        timeout: 4_000,
        maxBuffer: 1024 * 1024,
        stdio: ['ignore', 'pipe', 'ignore'],
      },
    ).trim();
    if (!raw) return [];
    const parsed: unknown = JSON.parse(raw);
    const items = Array.isArray(parsed) ? parsed : [parsed];
    return items.flatMap((item): ProcessEntry[] => {
      if (!item || typeof item !== 'object') return [];
      const rec = item as Record<string, unknown>;
      const pid = typeof rec.pid === 'number' ? rec.pid : Number(rec.pid);
      const ppid = typeof rec.ppid === 'number' ? rec.ppid : Number(rec.ppid);
      const name = typeof rec.name === 'string' ? rec.name : '';
      const exe = typeof rec.exe === 'string' && rec.exe.trim() ? rec.exe.trim() : undefined;
      return Number.isInteger(pid) && name ? [{ pid, ppid: Number.isInteger(ppid) ? ppid : 0, name, ...(exe ? { exe } : {}) }] : [];
    });
  } catch {
    return [];
  }
}

let cachedLiveDetection: HostAppDenyResult | undefined;

/**
 * Detect the agent's own host application (Claude, Codex, Cursor, T3 Code, Antigravity,
 * or launching terminal) by walking the parent process chain from `process.ppid`.
 */
export function detectHostAppDenyList(
  options: {
    readonly allowHostApp?: boolean;
    readonly platform?: NodeJS.Platform;
    readonly parentPid?: number;
  } = {},
): HostAppDenyResult {
  if (options.allowHostApp) {
    return { apps: [], source: 'disabled' };
  }
  const isDefaultLiveCall = options.platform === undefined && options.parentPid === undefined;
  if (isDefaultLiveCall && cachedLiveDetection) {
    return cachedLiveDetection;
  }

  const platform = options.platform ?? process.platform;
  const parentPid = options.parentPid ?? process.ppid;
  let chain: readonly ProcessEntry[] = [];
  if (platform === 'darwin') {
    chain = walkProcessTable(readMacProcessTable(), parentPid);
  } else if (platform === 'linux') {
    chain = readLinuxAncestorChain(parentPid);
  } else if (platform === 'win32') {
    chain = readWindowsAncestorChain(parentPid);
  }

  const result = resolveHostAppsFromChain(chain, platform);
  if (isDefaultLiveCall) {
    cachedLiveDetection = result;
  }
  return result;
}
