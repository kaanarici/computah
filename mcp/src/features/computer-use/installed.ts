import { execFile } from 'node:child_process';
import { lstat, readdir, readFile, stat } from 'node:fs/promises';
import { homedir } from 'node:os';
import { basename, join } from 'node:path';
import { promisify } from 'node:util';
import { childEnv } from '../../domain/child-env.ts';
import type { AppInfo } from './driver.ts';
import { normalizeAppId } from './policy.ts';

/** An installed app that matches a name or bundle id, not running: `open` launches it once the person allowed it. */
export type FindInstalledApp = (query: string) => Promise<AppInfo | undefined>;
export type ListInstalledApps = () => Promise<readonly AppInfo[]>;

const run = promisify(execFile);
const READS_AT_ONCE = 32;
const TOTAL_SCAN_BUDGET_MS = 4_000;

type Bundle = { readonly id: string; readonly names: readonly string[] };

type DirCheck = 'dir' | 'absent' | 'error';

async function inspectRealDirectory(path: string): Promise<DirCheck> {
  try {
    const info = await lstat(path);
    return !info.isSymbolicLink() && info.isDirectory() ? 'dir' : 'absent';
  } catch (err) {
    const code = err instanceof Error && 'code' in err && typeof err.code === 'string' ? err.code : undefined;
    return code === 'ENOENT' || code === 'ENOTDIR' ? 'absent' : 'error';
  }
}

async function isRealDirectory(path: string): Promise<boolean> {
  return (await inspectRealDirectory(path)) === 'dir';
}

async function withBudget<T>(
  work: Promise<T>,
  deadline: number,
  fallback: T,
): Promise<{ value: T; timedOut: boolean }> {
  const remaining = deadline - Date.now();
  if (remaining <= 0) return { value: fallback, timedOut: true };
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    return await Promise.race([
      work.then((value) => ({ value, timedOut: false })),
      new Promise<{ value: T; timedOut: boolean }>((resolve) => {
        timer = setTimeout(() => resolve({ value: fallback, timedOut: true }), remaining);
      }),
    ]);
  } finally {
    if (timer !== undefined) clearTimeout(timer);
  }
}

function decodeXmlEntities(text: string): string {
  return text
    .replace(/&amp;/g, '&')
    .replace(/&lt;/g, '<')
    .replace(/&gt;/g, '>')
    .replace(/&quot;/g, '"')
    .replace(/&apos;/g, "'");
}

/** Extract top-level string values from an XML plist without failing on `<date>`/`<data>` keys. */
function extractXmlPlistString(xml: string, key: string): string | undefined {
  const re = new RegExp(`<key>${key}</key>\\s*<string>([^<]*)</string>`);
  const match = re.exec(xml);
  const value = match?.[1] ? decodeXmlEntities(match[1]).trim() : '';
  return value || undefined;
}

type BundleRead =
  | { readonly kind: 'bundle'; readonly bundle: Bundle }
  | { readonly kind: 'skip' }
  | { readonly kind: 'truncated' };

async function readPlistXml(plist: string, remaining: number): Promise<string | undefined> {
  const buf = await readFile(plist);
  // Most macOS app Info.plists are plain UTF-8 XML: parse in-process (~0.1 ms, zero subprocess spawn).
  if (buf.length >= 6 && buf.subarray(0, 6).toString('ascii') === 'bplist') {
    const { stdout } = await run('/usr/bin/plutil', ['-convert', 'xml1', '-o', '-', plist], {
      env: childEnv(),
      timeout: Math.min(1_000, remaining),
      maxBuffer: 4 * 1024 * 1024,
    });
    return stdout;
  }
  return buf.toString('utf8');
}

async function readBundle(path: string, deadline: number): Promise<BundleRead> {
  if (deadline - Date.now() <= 0) return { kind: 'truncated' };
  // Reject symlinked `.app`, `Contents`, and `Info.plist` components so discovery never leaves Applications dirs.
  if (!(await isRealDirectory(path))) return { kind: 'skip' };
  const contentsDir = join(path, 'Contents');
  if (!(await isRealDirectory(contentsDir))) return { kind: 'skip' };
  const plist = join(contentsDir, 'Info.plist');
  const plistStat = await lstat(plist).catch(() => undefined);
  if (!plistStat || plistStat.isSymbolicLink() || !plistStat.isFile() || plistStat.size > 4 * 1024 * 1024) return { kind: 'skip' };
  const remaining = deadline - Date.now();
  if (remaining <= 0) return { kind: 'truncated' };
  try {
    const xml = await readPlistXml(plist, remaining);
    if (!xml) return { kind: 'skip' };
    const id = extractXmlPlistString(xml, 'CFBundleIdentifier');
    if (!id) return { kind: 'skip' };
    const names = [
      extractXmlPlistString(xml, 'CFBundleDisplayName'),
      extractXmlPlistString(xml, 'CFBundleName'),
      basename(path, '.app'),
    ];
    return { kind: 'bundle', bundle: { id, names: names.filter((name) => name !== undefined) } };
  } catch {
    // Skip malformed/unreadable individual third-party plists rather than poisoning all display-name lookups.
    return { kind: 'skip' };
  }
}

async function macBundles(dirs: readonly string[] = [
    '/System/Applications',
    '/System/Applications/Utilities',
    '/System/Cryptexes/App/System/Applications',
    '/System/Library/CoreServices/Applications',
    '/Applications',
    '/Applications/Utilities',
    join(homedir(), 'Applications'),
  ]) {
  const deadline = Date.now() + TOTAL_SCAN_BUDGET_MS;
  let dirReadError = false;
  const dirScan = await withBudget<string[][]>(
    Promise.all(
      dirs.map(async (dir) => {
        const status = await inspectRealDirectory(dir);
        if (status === 'absent') return [];
        if (status === 'error') {
          dirReadError = true;
          return [];
        }
        try {
          const entries = await readdir(dir, { withFileTypes: true });
          return entries.filter((e) => !e.isSymbolicLink() && e.name.endsWith('.app')).map((e) => join(dir, e.name));
        } catch (err) {
          const code = err instanceof Error && 'code' in err && typeof err.code === 'string' ? err.code : undefined;
          if (code !== 'ENOENT' && code !== 'ENOTDIR') dirReadError = true;
          return [];
        }
      }),
    ),
    deadline,
    [],
  );
  const candidates = dirScan.value.flat();
  const bundles: Bundle[] = [];
  let scanned = 0;
  let truncated = dirScan.timedOut || dirReadError;
  for (let i = 0; i < candidates.length && Date.now() < deadline; i += READS_AT_ONCE) {
    const batch = candidates.slice(i, i + READS_AT_ONCE);
    const res = await withBudget<BundleRead[]>(
      Promise.all(batch.map((candidate) => readBundle(candidate, deadline))),
      deadline,
      [],
    );
    if (res.timedOut) {
      truncated = true;
      break;
    }
    scanned += batch.length;
    for (const item of res.value) {
      if (item.kind === 'truncated') truncated = true;
      else if (item.kind === 'bundle') bundles.push(item.bundle);
    }
  }
  if (scanned < candidates.length) truncated = true;
  return { bundles, truncated };
}

function macApp(bundle: Bundle): AppInfo {
  return { id: bundle.id, name: bundle.names[0]!, signer: 'unverified', running: false };
}

export async function listInstalledMacApps(dirs?: readonly string[]): Promise<AppInfo[]> {
  const { bundles } = await macBundles(dirs);
  return bundles.filter(b => !blockedLauncher(b.id) && !b.names.some(blockedLauncher)).map(macApp);
}

export async function findInstalledMacApp(query: string, dirs?: readonly string[]): Promise<AppInfo | undefined> {
  const wanted = normalizeAppId(query);
  if (!wanted) return undefined;
  const { bundles, truncated } = await macBundles(dirs);
  const exactId = bundles.find((b) => normalizeAppId(b.id) === wanted);
  if (exactId) return macApp(exactId);
  if (truncated) return undefined;
  const byName = bundles.filter((b) => b.names.some((name) => normalizeAppId(name) === wanted));
  const hit = new Set(byName.map((b) => b.id)).size === 1 ? byName[0] : undefined;
  return hit && macApp(hit);
}

function normalizeAppWords(raw: string): string {
  return normalizeAppId(raw)
    .replace(/[-_]+/g, ' ')
    .replace(/\s+/g, ' ')
    .trim();
}

function expandDesktopTokens(values: readonly string[]): readonly string[] {
  const out = new Set<string>();
  for (const value of values) {
    const trimmed = value.trim();
    if (!trimmed) continue;
    out.add(trimmed);
    const words = normalizeAppWords(trimmed);
    if (words) out.add(words);
    // Standard Freedesktop suffixes: `chromium-browser` -> `chromium`, `google-chrome-stable` -> `google-chrome` / `chrome`.
    const strippedSuffix = trimmed
      .replace(/(?:[-_](?:browser|desktop|stable|beta|unstable)|\s+web\s+browser)$/i, '')
      .trim();
    if (strippedSuffix.length >= 2 && strippedSuffix !== trimmed) {
      out.add(strippedSuffix);
      out.add(normalizeAppWords(strippedSuffix));
    }
    const vendorStripped = (strippedSuffix || trimmed).replace(/^(?:google|org\.chromium)[-_.\s]+/i, '').trim();
    if (vendorStripped.length >= 2 && vendorStripped !== trimmed && vendorStripped !== strippedSuffix) {
      out.add(vendorStripped);
      out.add(normalizeAppWords(vendorStripped));
    }
  }
  return [...out];
}

/** Parse one FreeDesktop `.desktop` file's `[Desktop Entry]` section into an installable candidate. */
export function parseDesktopEntry(
  desktopFileName: string,
  content: string,
):
  | {
      readonly id: string;
      readonly name: string;
      readonly aliases: readonly string[];
      readonly primaryAliases: readonly string[];
      readonly execBase: string;
    }
  | undefined {
  let inDesktopEntry = false;
  let typeVal = '';
  let hidden = false;
  let noDisplay = false;
  let name = '';
  let execCmd = '';
  let wmClass = '';
  for (const rawLine of content.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line || line.startsWith('#')) continue;
    if (line.startsWith('[') && line.endsWith(']')) {
      inDesktopEntry = line === '[Desktop Entry]';
      continue;
    }
    if (!inDesktopEntry) continue;
    const eq = line.indexOf('=');
    if (eq <= 0) continue;
    const key = line.slice(0, eq).trim();
    const val = line.slice(eq + 1).trim();
    if (key === 'Type') typeVal = val;
    else if (key === 'Hidden' && val.toLowerCase() === 'true') hidden = true;
    else if (key === 'NoDisplay' && val.toLowerCase() === 'true') noDisplay = true;
    else if (key === 'Name' && !name) name = val;
    else if (key === 'Exec' && !execCmd) execCmd = val;
    else if (key === 'StartupWMClass' && !wmClass) wmClass = val;
  }
  if (hidden || noDisplay || (typeVal && typeVal !== 'Application') || !name) return undefined;
  const stem = basename(desktopFileName, '.desktop');
  const firstToken = execCmd
    .replace(/^env\s+(?:[A-Za-z_][A-Za-z0-9_]*=\S+\s+)*/i, '')
    .trim()
    .split(/\s+/)[0]
    ?.replace(/^["']|["']$/g, '');
  const execBase = firstToken ? basename(firstToken) : '';
  // Native Linux launcher resolves `<app_id>.desktop`, so the canonical ID is the `.desktop` stem.
  const id = stem || execBase;
  const primaryAliases = expandDesktopTokens([id, name, wmClass]);
  const aliases = expandDesktopTokens([id, execBase, name, wmClass]);
  return { id, name, aliases, primaryAliases, execBase };
}

async function linuxEntries(dirsOverride?: readonly string[]) {
  const deadline = Date.now() + TOTAL_SCAN_BUDGET_MS;
  const home = homedir();
  const dirs = dirsOverride ?? [
    join(home, '.local', 'share', 'applications'),
    '/usr/local/share/applications',
    '/usr/share/applications',
    '/var/lib/flatpak/exports/share/applications',
    '/var/lib/snapd/desktop/applications',
  ];
  const files: string[] = [];
  for (const dir of dirs) {
    if (Date.now() >= deadline) break;
    if (!(await isRealDirectory(dir))) continue;
    const entries = await readdir(dir, { withFileTypes: true }).catch(() => []);
    for (const entry of entries) {
      if (!entry.name.endsWith('.desktop')) continue;
      if (entry.isFile() || entry.isSymbolicLink()) {
        // Debian/Ubuntu packages (e.g. LibreOffice, Snap, Flatpak) install `.desktop` symlinks
        // inside `/usr/share/applications`; verify the target resolves to a bounded regular file.
        files.push(join(dir, entry.name));
      }
    }
  }
  const entries: NonNullable<ReturnType<typeof parseDesktopEntry>>[] = [];
  for (let i = 0; i < files.length && Date.now() < deadline; i += READS_AT_ONCE) {
    const batch = files.slice(i, i + READS_AT_ONCE);
    const parsed = await Promise.all(
      batch.map(async (filePath) => {
        const info = await stat(filePath).catch(() => undefined);
        // Localized suite entries (e.g. LibreOffice) can exceed 64 KiB; cap at 512 KiB.
        if (!info || !info.isFile() || info.size > 512 * 1024) return undefined;
        const text = await readFile(filePath, 'utf8').catch(() => undefined);
        return text ? parseDesktopEntry(basename(filePath), text) : undefined;
      }),
    );
    for (const entry of parsed) if (entry) entries.push(entry);
  }
  return entries;
}

const blockedIds = new Set([
  'com.apple.keychainaccess', 'com.apple.passwords', 'com.apple.loginwindow', 'com.apple.screensaver.engine',
  'securityagent', 'coreautha', 'authorizationhost', 'localauthenticationuiagent', 'authtrampoline',
  'screensaverengine', 'loginwindow', 'keychainaccess', 'passwords', 'computah', 'computah-driver',
  'org.keepassxc.keepassxc', 'keepassxc', 'keepass', '1password', '1password-cli', 'bitwarden', 'lastpass',
  'dashlane', 'keeper', 'keeperpasswordmanager', 'keeper-desktop', 'roboform', 'macpass', 'enpass',
  'in.sinew.enpass-desktop', 'consent', 'credentialuibroker', 'logonui', 'lockapp',
  'polkit-gnome-authentication-agent-1', 'polkit-kde-authentication-agent-1',
  'polkit-mate-authentication-agent-1', 'lxpolkit', 'xfce-polkit', 'hyprpolkitagent', 'gnome-keyring', 'seahorse',
  'org.kde.kwalletmanager', 'kwalletmanager', 'kwalletmanager5', 'kwalletmanager6', 'org.gpgtools.pinentry-mac',
  'gcr-prompter', 'gcr-ssh-askpass', 'gcr4-ssh-askpass', 'ssh-askpass', 'ssh-askpass-fullscreen',
  'gnome-ssh-askpass', 'x11-ssh-askpass', 'ksshaskpass', 'org.kde.ksshaskpass', 'lxqt-openssh-askpass',
]);
const blockedPrefixes = [
  'com.1password.', 'com.agilebits.', 'com.bitwarden.', 'com.lastpass.', 'com.dashlane.',
  'com.apple.securityagent', 'com.apple.coreautha', 'com.apple.authorizationhost',
  'com.apple.localauthenticationuiagent', 'com.apple.authenticationservices.', 'com.apple.passbookuiservice',
  'com.apple.tcc.', 'com.apple.security.', 'me.proton.pass.', 'com.nordpass.', 'com.mcguill.strongbox.',
  'com.keepersecurity.', 'com.siber.roboform', 'com.hicknhacksoftware.macpass', 'in.sinew.enpass.', 'pinentry',
];

function blockedLauncher(value: string): boolean {
  const id = normalizeAppId(value).replace(/#\d+$/, '').replace(/\.exe$/, '');
  return blockedIds.has(id) || blockedPrefixes.some((prefix) => id.startsWith(prefix));
}

export async function listInstalledLinuxApps(dirsOverride?: readonly string[]): Promise<AppInfo[]> {
  return (await linuxEntries(dirsOverride))
    .filter(({ id, execBase }) => execBase && !DISALLOWED_LINUX_BINARIES.has(execBase) &&
      !blockedLauncher(id) && !blockedLauncher(execBase))
    .map(({ id, name }) => ({ id, name, signer: 'unverified', running: false }));
}

export async function findInstalledLinuxApp(
  query: string,
  dirsOverride?: readonly string[],
): Promise<AppInfo | undefined> {
  const wanted = normalizeAppId(query);
  const wantedWords = normalizeAppWords(query);
  if (!wanted) return undefined;
  const matches = (value: string) => normalizeAppId(value) === wanted || normalizeAppWords(value) === wantedWords;
  const exactMatches = [], primaryMatches = [], execMatches = [];
  for (const entry of await linuxEntries(dirsOverride)) {
    if (normalizeAppId(entry.id) === wanted || normalizeAppId(entry.name) === wanted) {
      exactMatches.push(entry);
    } else if (entry.primaryAliases.some(matches)) {
      primaryMatches.push(entry);
    } else if (entry.execBase && matches(entry.execBase)) {
      execMatches.push(entry);
    }
  }
  const tier = exactMatches.length > 0 ? exactMatches : primaryMatches.length > 0 ? primaryMatches : execMatches;
  const uniqueIds = new Set(tier.map((m) => normalizeAppId(m.id)));
  if (uniqueIds.size === 1) {
    const hit = tier[0]!;
    return { id: hit.id, name: hit.name, signer: 'unverified', running: false };
  }
  // Minimal container fallback: when no `.desktop` file matches (e.g. headless Ubuntu/Debian containers
  // with `/usr/bin/chromium`, `/usr/bin/localc`, `/usr/bin/soffice`), check standard trusted bin dirs
  // for a safe non-shell GUI executable name (Rust `resolve_launch_command` enforces final allow/block).
  if (tier.length === 0 && !dirsOverride) {
    const safeBin = query.trim().toLowerCase();
    if (
      /^[a-z0-9][a-z0-9._+-]{1,63}$/.test(safeBin) &&
      !DISALLOWED_LINUX_BINARIES.has(safeBin)
    ) {
      for (const binDir of ['/usr/bin', '/usr/local/bin', '/snap/bin']) {
        const candidate = join(binDir, safeBin);
        const info = await stat(candidate).catch(() => undefined);
        if (info && info.isFile() && (info.mode & 0o111) !== 0) {
          return { id: safeBin, name: safeBin, signer: 'unverified', running: false };
        }
      }
    }
  }
  return undefined;
}

const DISALLOWED_LINUX_BINARIES = new Set([
  'sh',
  'bash',
  'zsh',
  'dash',
  'fish',
  'csh',
  'tcsh',
  'ksh',
  'env',
  'sudo',
  'su',
  'pkexec',
  'python',
  'python2',
  'python3',
  'perl',
  'ruby',
  'node',
  'nodejs',
  'npx',
  'npm',
  'xdg-open',
  'gio',
  'nohup',
  'setsid',
  'xargs',
  'find',
  'awk',
  'sed',
  'curl',
  'wget',
  'ssh',
  'scp',
  'nc',
  'netcat',
]);

const WELL_KNOWN_WINDOWS_APPS: Readonly<Record<string, { readonly id: string; readonly name: string }>> = {
  notepad: { id: 'notepad.exe', name: 'Notepad' },
  calculator: { id: 'calc.exe', name: 'Calculator' },
  calc: { id: 'calc.exe', name: 'Calculator' },
  paint: { id: 'mspaint.exe', name: 'Paint' },
  mspaint: { id: 'mspaint.exe', name: 'Paint' },
  explorer: { id: 'explorer.exe', name: 'File Explorer' },
  'file explorer': { id: 'explorer.exe', name: 'File Explorer' },
  'windows terminal': { id: 'wt.exe', name: 'Windows Terminal' },
  terminal: { id: 'wt.exe', name: 'Windows Terminal' },
  cmd: { id: 'cmd.exe', name: 'Command Prompt' },
  powershell: { id: 'powershell.exe', name: 'PowerShell' },
  edge: { id: 'msedge.exe', name: 'Microsoft Edge' },
  'microsoft edge': { id: 'msedge.exe', name: 'Microsoft Edge' },
  chrome: { id: 'chrome.exe', name: 'Google Chrome' },
  'google chrome': { id: 'chrome.exe', name: 'Google Chrome' },
  firefox: { id: 'firefox.exe', name: 'Firefox' },
  code: { id: 'Code.exe', name: 'Visual Studio Code' },
  'visual studio code': { id: 'Code.exe', name: 'Visual Studio Code' },
};

export async function listInstalledWindowsApps(dirs?: readonly string[]): Promise<AppInfo[]> {
  const root = process.env.SystemRoot;
  const paths = dirs ?? [
    ...(root ? [join(root, 'System32'), root] : []),
    ...(process.env.PATH ?? '').split(';').filter(p => /^[a-z]:[\\/]/i.test(p)),
  ];
  const apps = new Map(Object.values(WELL_KNOWN_WINDOWS_APPS).map(app => [app.id, app]));
  const found = await Promise.all([...apps.values()].map(async app => {
    for (const path of paths) {
      if ((await lstat(join(path, app.id)).catch(() => undefined))?.isFile()) {
        return { ...app, signer: 'unverified', running: false };
      }
    }
  }));
  return found.filter(app => app !== undefined);
}

export const listInstalledApps: ListInstalledApps =
  process.platform === 'darwin'
    ? () => listInstalledMacApps()
    : process.platform === 'win32'
      ? () => listInstalledWindowsApps()
      : () => listInstalledLinuxApps();

/** Resolve a Windows app by explicit `.exe` / AUMID or well-known system/browser display name. */
export async function findInstalledWindowsApp(query: string): Promise<AppInfo | undefined> {
  const trimmed = query.trim();
  const wanted = normalizeAppId(trimmed);
  if (!wanted) return undefined;
  const known = Object.hasOwn(WELL_KNOWN_WINDOWS_APPS, wanted) ? WELL_KNOWN_WINDOWS_APPS[wanted] : undefined;
  if (known) return { id: known.id, name: known.name, signer: 'unverified', running: false };
  if (/^[a-z0-9._-]+\.exe$/i.test(trimmed)) {
    return { id: trimmed, name: trimmed.replace(/\.exe$/i, ''), signer: 'unverified', running: false };
  }
  if (/^[A-Za-z0-9._-]+![A-Za-z0-9._-]+$/.test(trimmed)) {
    return { id: trimmed, name: trimmed, signer: 'unverified', running: false };
  }
  return undefined;
}

/** Platform-dispatched installed-app lookup for closed apps (`app.open()`). */
export async function findInstalledApp(query: string): Promise<AppInfo | undefined> {
  if (process.platform === 'darwin') return findInstalledMacApp(query);
  if (process.platform === 'linux') return findInstalledLinuxApp(query);
  if (process.platform === 'win32') return findInstalledWindowsApp(query);
  return undefined;
}
