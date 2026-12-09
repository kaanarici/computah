import { execFile, spawn } from 'node:child_process';
import { createCipheriv, createDecipheriv, createHash, randomBytes, scryptSync } from 'node:crypto';
import {
  chmodSync,
  closeSync,
  constants,
  existsSync,
  fchmodSync,
  fstatSync,
  lstatSync,
  mkdirSync,
  openSync,
  readFileSync,
  renameSync,
  rmSync,
  writeFileSync,
} from 'node:fs';
import { homedir, userInfo } from 'node:os';
import { dirname, join } from 'node:path';
import { Context, Data, Effect, Layer, Schema } from 'effect';
import { HostError } from '../contracts/host.ts';
import type { Database } from '../contracts/sql.ts';
import { childEnv } from './child-env.ts';
import { ensureIdentity, identify } from './install-state.ts';
import { cardParts, verifier } from './seal.ts';
import { DEFAULT_SECRET_TTL_MS, secretScrubberFor } from './secret-scrub.ts';
import { stateRoot } from './state-root.ts';

export class SecretError extends Data.TaggedError('SecretError')<{
  readonly account: string;
  readonly message: string;
}> {}

type SecretsShape = {
  readonly get: (account: string) => Effect.Effect<string | undefined, SecretError>;
  readonly set: (account: string, secret: string) => Effect.Effect<void, SecretError>;
  readonly remove: (account: string) => Effect.Effect<void, SecretError>;
};
export class Secrets extends Context.Service<Secrets, SecretsShape>()('lumen/connectors-local/Secrets') {}

const SERVICE = 'dev.lumen.connectors';
const NOT_FOUND = 44;
const quote = (value: string) => `"${value.replace(/["\\]/g, '\\$&')}"`;

// A line break or NUL would end the `security -i` command early and start another (D4-5), so no value carries one.
const unsafeLine = /[\r\n\0]/;

const SECURITY = '/usr/bin/security';
const security = (account: string, command: string) =>
  Effect.callback<{ code: number; out: string }, SecretError>((resume, signal) => {
    if (unsafeLine.test(command))
      return resume(
        Effect.fail(
          new SecretError({ account, message: 'a secret or account name with a line break cannot be stored' }),
        ),
      );
    // Decided again at every call: a test, or one that changes HOME after load, never reaches the login keychain.
    if (!keychainAllowed())
      return resume(
        Effect.fail(
          new SecretError({
            account,
            message: 'the login keychain is not used under tests, another HOME or LUMEN_SECRETS=memory',
          }),
        ),
      );
    // `security -i` reads at most 4,095 bytes a line and runs the rest as another command.
    if (Buffer.byteLength(command) > 4_094)
      return resume(
        Effect.fail(new SecretError({ account, message: 'a secret or account name this long cannot be stored' })),
      );
    const child = spawn(SECURITY, ['-i'], { stdio: ['pipe', 'pipe', 'ignore'], signal });
    let out = '';
    child.stdout.on('data', (chunk: Buffer) => (out += chunk));
    child.stdin.on('error', (e) => resume(Effect.fail(new SecretError({ account, message: e.message }))));
    child.on('error', (e) => resume(Effect.fail(new SecretError({ account, message: e.message }))));
    child.on('close', (code) => resume(Effect.succeed({ code: code ?? 1, out })));
    child.stdin.end(`${command}\n`);
  });
const done =
  (account: string, ok: (code: number) => boolean) =>
  ({ code }: { code: number }) =>
    ok(code) ? Effect.void : Effect.fail(new SecretError({ account, message: `security exited ${code}` }));

const accountQuery = (service: string) => `
ObjC.import('Foundation');
ObjC.import('Security');
const text = (value) => ObjC.unwrap(ObjC.castRefToObject(value));
const query = $({
  [text($.kSecClass)]: text($.kSecClassGenericPassword),
  [text($.kSecAttrService)]: ${JSON.stringify(service)},
  [text($.kSecReturnAttributes)]: true,
  [text($.kSecMatchLimit)]: text($.kSecMatchLimitAll),
});
const items = Ref();
const status = Number($.SecItemCopyMatching(ObjC.castObjectToRef(query), items));
if (status === Number($.errSecItemNotFound)) '[]';
else if (status !== 0) throw new Error('Keychain query failed');
else {
  const rows = ObjC.castRefToObject(items[0]);
  const account = ObjC.castRefToObject($.kSecAttrAccount);
  const names = [];
  for (let i = 0; i < rows.count; i++) names.push(ObjC.unwrap(rows.objectAtIndex(i).objectForKey(account)));
  JSON.stringify(names);
}
`;
const decodeAccounts = Schema.decodeUnknownEffect(Schema.fromJsonString(Schema.Array(Schema.String)));

/** The login keychain under one service name, its account names listed too. */
export const keychainService = (service: string) => {
  const listError = () => new SecretError({ account: service, message: 'could not list keychain accounts' });
  return {
    get: (account: string) =>
      security(account, `find-generic-password -s ${quote(service)} -a ${quote(account)} -w`).pipe(
        Effect.map(({ code, out }) => (code === 0 ? out.trim() || undefined : undefined)),
      ),
    /** Like get, but only a missing item is undefined: a locked or refused keychain fails. */
    read: (account: string) =>
      security(account, `find-generic-password -s ${quote(service)} -a ${quote(account)} -w`).pipe(
        Effect.flatMap(({ code, out }) =>
          code === 0
            ? Effect.succeed(out.trim() || undefined)
            : code === NOT_FOUND
              ? Effect.succeed(undefined)
              : Effect.fail(new SecretError({ account, message: `security exited ${code}` })),
        ),
      ),
    set: (account: string, secret: string) =>
      security(account, `add-generic-password -U -s ${quote(service)} -a ${quote(account)} -w ${quote(secret)}`).pipe(
        Effect.flatMap(done(account, (c) => c === 0)),
      ),
    /** Adds an item no app reads without asking the person (-T ""); fails if one exists, never replacing it. */
    add: (account: string, secret: string) =>
      security(
        account,
        `add-generic-password -s ${quote(service)} -a ${quote(account)} -T "" -w ${quote(secret)}`,
      ).pipe(Effect.flatMap(done(account, (c) => c === 0))),
    remove: (account: string) =>
      security(account, `delete-generic-password -s ${quote(service)} -a ${quote(account)}`).pipe(
        Effect.flatMap(done(account, (c) => c === 0 || c === NOT_FOUND)),
      ),
    list: () =>
      Effect.callback<string, SecretError>((resume, signal) => {
        if (!keychainAllowed()) return resume(Effect.fail(listError()));
        execFile('/usr/bin/osascript', ['-l', 'JavaScript', '-e', accountQuery(service)], { signal }, (error, out) =>
          resume(error ? Effect.fail(listError()) : Effect.succeed(out)),
        );
      }).pipe(
        Effect.flatMap(decodeAccounts),
        Effect.mapError(listError),
        Effect.map((accounts): readonly string[] => [...new Set(accounts)].sort()),
      ),
  };
};
const keychain: SecretsShape = keychainService(SERVICE);

export type SecretProcessRequest = {
  readonly command: string;
  readonly args: readonly string[];
  readonly stdin: string;
  readonly env: Record<string, string>;
  readonly signal?: AbortSignal;
};
export type SecretProcessResult = {
  readonly code: number;
  readonly stdout: string;
  readonly stderr: string;
};
export type SecretProcessRunner = (request: SecretProcessRequest) => Effect.Effect<SecretProcessResult, SecretError>;

const runSecretProcess = (
  account: string,
  request: SecretProcessRequest,
): Effect.Effect<SecretProcessResult, SecretError> =>
  Effect.callback<SecretProcessResult, SecretError>((resume, signal) => {
    const child = spawn(request.command, [...request.args], {
      stdio: ['pipe', 'pipe', 'pipe'],
      env: request.env,
      signal: request.signal ?? signal,
      windowsHide: true,
    });
    let stdout = '';
    let stderr = '';
    child.stdout.on('data', (chunk: Buffer) => (stdout += chunk.toString('utf8')));
    child.stderr.on('data', (chunk: Buffer) => (stderr += chunk.toString('utf8')));
    child.stdin.on('error', (e) => resume(Effect.fail(new SecretError({ account, message: e.message }))));
    child.on('error', (e) => resume(Effect.fail(new SecretError({ account, message: e.message }))));
    child.on('close', (code) => resume(Effect.succeed({ code: code ?? 1, stdout, stderr })));
    child.stdin.end(request.stdin);
  });

const pickEnv = (source: NodeJS.ProcessEnv, keys: readonly string[]) => {
  const out: Record<string, string> = {};
  for (const key of keys) {
    const value = source[key];
    if (value !== undefined) out[key] = value;
  }
  return out;
};

const WinCredGetResponse = Schema.fromJsonString(
  Schema.Struct({
    found: Schema.Boolean,
    secret: Schema.optional(Schema.String),
  }),
);
const decodeWinCredGet = Schema.decodeUnknownSync(WinCredGetResponse);

const WIN_POWERSHELL_ENV_KEYS = [
  'SYSTEMROOT',
  'WINDIR',
  'COMSPEC',
  'PATHEXT',
  'TEMP',
  'TMP',
  'USERPROFILE',
  'APPDATA',
  'LOCALAPPDATA',
  'PSModulePath',
] as const;

const LINUX_KEYRING_ENV_KEYS = ['DBUS_SESSION_BUS_ADDRESS', 'XDG_RUNTIME_DIR', 'DISPLAY'] as const;

// Static PowerShell P/Invoke script for Windows Credential Manager (advapi32.dll).
// Carries ZERO secrets, accounts, or service names in argv or env: all request fields arrive via JSON on stdin.
const WINDOWS_CRED_SCRIPT = [
  "$ErrorActionPreference = 'Stop'",
  '$raw = [Console]::In.ReadToEnd()',
  '$req = $raw | ConvertFrom-Json',
  "if (-not ([System.Management.Automation.PSTypeName]'LumenWinCred').Type) {",
  "Add-Type -TypeDefinition @'",
  'using System;',
  'using System.Collections.Generic;',
  'using System.Runtime.InteropServices;',
  'using System.Text;',
  'public static class LumenWinCred {',
  '  public const uint CRED_TYPE_GENERIC = 1;',
  '  public const uint CRED_PERSIST_LOCAL_MACHINE = 2;',
  '  public const int ERROR_NOT_FOUND = 1168;',
  '  [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]',
  '  public struct CREDENTIAL {',
  '    public uint Flags;',
  '    public uint Type;',
  '    public string TargetName;',
  '    public string Comment;',
  '    public System.Runtime.InteropServices.ComTypes.FILETIME LastWritten;',
  '    public uint CredentialBlobSize;',
  '    public IntPtr CredentialBlob;',
  '    public uint Persist;',
  '    public uint AttributeCount;',
  '    public IntPtr Attributes;',
  '    public string TargetAlias;',
  '    public string UserName;',
  '  }',
  '  [DllImport("advapi32.dll", SetLastError = true, CharSet = CharSet.Unicode)]',
  '  public static extern bool CredReadW(string target, uint type, uint flags, out IntPtr credentialPtr);',
  '  [DllImport("advapi32.dll", SetLastError = true, CharSet = CharSet.Unicode)]',
  '  public static extern bool CredWriteW(ref CREDENTIAL credential, uint flags);',
  '  [DllImport("advapi32.dll", SetLastError = true, CharSet = CharSet.Unicode)]',
  '  public static extern bool CredDeleteW(string target, uint type, uint flags);',
  '  [DllImport("advapi32.dll", SetLastError = true, CharSet = CharSet.Unicode)]',
  '  public static extern bool CredEnumerateW(string filter, uint flags, out uint count, out IntPtr credentialsPtr);',
  '  [DllImport("advapi32.dll", SetLastError = true)]',
  '  public static extern void CredFree(IntPtr buffer);',
  '  public static string Read(string target) {',
  '    IntPtr ptr;',
  '    if (!CredReadW(target, CRED_TYPE_GENERIC, 0, out ptr)) {',
  '      int err = Marshal.GetLastWin32Error();',
  '      if (err == ERROR_NOT_FOUND) return null;',
  '      throw new System.ComponentModel.Win32Exception(err);',
  '    }',
  '    try {',
  '      CREDENTIAL cred = Marshal.PtrToStructure<CREDENTIAL>(ptr);',
  '      if (cred.CredentialBlobSize == 0 || cred.CredentialBlob == IntPtr.Zero) return "";',
  '      byte[] bytes = new byte[cred.CredentialBlobSize];',
  '      Marshal.Copy(cred.CredentialBlob, bytes, 0, (int)cred.CredentialBlobSize);',
  '      return Encoding.UTF8.GetString(bytes);',
  '    } finally { CredFree(ptr); }',
  '  }',
  '  public static void Write(string target, string userName, string secret) {',
  '    byte[] bytes = Encoding.UTF8.GetBytes(secret ?? "");',
  '    IntPtr blob = bytes.Length > 0 ? Marshal.AllocHGlobal(bytes.Length) : IntPtr.Zero;',
  '    try {',
  '      if (bytes.Length > 0) Marshal.Copy(bytes, 0, blob, bytes.Length);',
  '      CREDENTIAL cred = new CREDENTIAL {',
  '        Type = CRED_TYPE_GENERIC,',
  '        TargetName = target,',
  '        UserName = userName,',
  '        CredentialBlobSize = (uint)bytes.Length,',
  '        CredentialBlob = blob,',
  '        Persist = CRED_PERSIST_LOCAL_MACHINE',
  '      };',
  '      if (!CredWriteW(ref cred, 0)) throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error());',
  '    } finally {',
  '      if (blob != IntPtr.Zero) {',
  '        for (int i = 0; i < bytes.Length; i++) Marshal.WriteByte(blob, i, 0);',
  '        Marshal.FreeHGlobal(blob);',
  '      }',
  '    }',
  '  }',
  '  public static void Delete(string target) {',
  '    if (!CredDeleteW(target, CRED_TYPE_GENERIC, 0)) {',
  '      int err = Marshal.GetLastWin32Error();',
  '      if (err != ERROR_NOT_FOUND) throw new System.ComponentModel.Win32Exception(err);',
  '    }',
  '  }',
  '  public static string[] List(string prefix) {',
  '    uint count; IntPtr ptr;',
  '    if (!CredEnumerateW(prefix + "*", 0, out count, out ptr)) {',
  '      int err = Marshal.GetLastWin32Error();',
  '      if (err == ERROR_NOT_FOUND) return new string[0];',
  '      throw new System.ComponentModel.Win32Exception(err);',
  '    }',
  '    try {',
  '      var names = new List<string>();',
  '      int ptrSize = IntPtr.Size;',
  '      for (uint i = 0; i < count; i++) {',
  '        IntPtr itemPtr = Marshal.ReadIntPtr(ptr, (int)(i * ptrSize));',
  '        CREDENTIAL cred = Marshal.PtrToStructure<CREDENTIAL>(itemPtr);',
  '        if (cred.TargetName != null && cred.TargetName.StartsWith(prefix, StringComparison.Ordinal)) {',
  '          names.Add(cred.TargetName.Substring(prefix.Length));',
  '        }',
  '      }',
  '      return names.ToArray();',
  '    } finally { CredFree(ptr); }',
  '  }',
  '}',
  "'@",
  '}',
  'switch ($req.op) {',
  "  'get' {",
  '    $val = [LumenWinCred]::Read($req.target)',
  '    if ($null -eq $val) { Write-Output \'{"found":false}\' }',
  '    else { Write-Output (@{ found = $true; secret = $val } | ConvertTo-Json -Compress) }',
  '  }',
  "  'set' { [LumenWinCred]::Write($req.target, $req.account, $req.secret); Write-Output '{\"ok\":true}' }",
  "  'remove' { [LumenWinCred]::Delete($req.target); Write-Output '{\"ok\":true}' }",
  "  'list' { Write-Output (ConvertTo-Json -Compress -InputObject @([LumenWinCred]::List($req.prefix))) }",
  "  default { throw 'unsupported operation' }",
  '}',
].join('\n');

const WIN_CRED_MAX_BYTES = 2_560; // CRED_MAX_CREDENTIAL_BLOB_SIZE (5 * 512)

const windowsPowerShellPath = (env: NodeJS.ProcessEnv): string => {
  const sysRoot = env.SYSTEMROOT ?? env.SystemRoot;
  return sysRoot
    ? `${sysRoot.replace(/[\\/]+$/, '')}\\System32\\WindowsPowerShell\\v1.0\\powershell.exe`
    : 'powershell.exe';
};

type WindowsCredentialOptions = {
  readonly runner?: SecretProcessRunner;
  readonly allowed?: () => boolean;
  readonly env?: NodeJS.ProcessEnv;
  readonly powershell?: string;
};

/**
 * Windows Credential Manager backend using PowerShell + advapi32.dll P/Invoke (`CredReadW`/`CredWriteW`/`CredDeleteW`).
 * Passes every secret and account strictly via stdin JSON — never in argv or environment variables — with `childEnv`.
 */
export const windowsCredentialService = (service: string, options: WindowsCredentialOptions = {}) => {
  const isAllowed = options.allowed ?? (() => process.platform === 'win32' && !memorySecrets());
  const prefix = `${service}/`;
  const invoke = (account: string, payload: Record<string, string>) =>
    Effect.gen(function* () {
      if (!isAllowed()) {
        return yield* Effect.fail(
          new SecretError({
            account,
            message: 'Windows Credential Manager is not used under tests, another HOME or LUMEN_SECRETS=memory',
          }),
        );
      }
      if (!service || service.includes('\0') || account.includes('\0')) {
        return yield* Effect.fail(
          new SecretError({ account, message: 'a secret service or account name with a NUL byte cannot be stored' }),
        );
      }
      const envSource = options.env ?? process.env;
      const command = options.powershell ?? windowsPowerShellPath(envSource);
      const args = ['-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-Command', WINDOWS_CRED_SCRIPT];
      const env = childEnv(pickEnv(envSource, WIN_POWERSHELL_ENV_KEYS));
      const request: SecretProcessRequest = { command, args, stdin: JSON.stringify(payload), env };
      const runner = options.runner ?? ((req) => runSecretProcess(account, req));
      const result = yield* runner(request);
      if (result.code !== 0) {
        return yield* Effect.fail(
          new SecretError({
            account,
            message: result.stderr.trim() || `Windows Credential Manager exited ${result.code}`,
          }),
        );
      }
      return result.stdout.trim();
    });

  return {
    get: (account: string): Effect.Effect<string | undefined, SecretError> =>
      invoke(account, { op: 'get', target: `${prefix}${account}` }).pipe(
        Effect.flatMap((out) =>
          Effect.try({
            try: () => {
              const parsed = decodeWinCredGet(out);
              return parsed.found ? parsed.secret : undefined;
            },
            catch: () => new SecretError({ account, message: 'invalid Windows Credential Manager response' }),
          }),
        ),
      ),
    set: (account: string, secret: string): Effect.Effect<void, SecretError> => {
      if (secret.includes('\0')) {
        return Effect.fail(new SecretError({ account, message: 'a secret with a NUL byte cannot be stored' }));
      }
      if (Buffer.byteLength(secret, 'utf8') > WIN_CRED_MAX_BYTES) {
        return Effect.fail(
          new SecretError({
            account,
            message: 'a secret longer than 2560 bytes cannot be stored in Windows Credential Manager',
          }),
        );
      }
      return invoke(account, { op: 'set', target: `${prefix}${account}`, account, secret }).pipe(Effect.asVoid);
    },
    remove: (account: string): Effect.Effect<void, SecretError> =>
      invoke(account, { op: 'remove', target: `${prefix}${account}` }).pipe(Effect.asVoid),
    list: (): Effect.Effect<readonly string[], SecretError> =>
      invoke(service, { op: 'list', prefix }).pipe(
        Effect.flatMap(decodeAccounts),
        Effect.mapError(
          () => new SecretError({ account: service, message: 'could not list Windows Credential Manager accounts' }),
        ),
        Effect.map((accounts): readonly string[] => [...new Set(accounts)].sort()),
      ),
  };
};

type LinuxSecretToolOptions = {
  readonly runner?: SecretProcessRunner;
  readonly allowed?: () => boolean;
  readonly env?: NodeJS.ProcessEnv;
  readonly secretTool?: string;
};

const LINUX_SECRET_TOOL = '/usr/bin/secret-tool';

/** Linux desktop keyring backend via `/usr/bin/secret-tool`, passing secrets strictly via stdin and `childEnv`. */
export const linuxSecretToolService = (service: string, options: LinuxSecretToolOptions = {}): SecretsShape => {
  const isAllowed = options.allowed ?? (() => process.platform === 'linux' && !memorySecrets());
  const run = (account: string, args: readonly string[], stdin = '') =>
    Effect.gen(function* () {
      if (!isAllowed()) {
        return yield* Effect.fail(
          new SecretError({
            account,
            message: 'secret-tool is not used under tests, another HOME or LUMEN_SECRETS=memory',
          }),
        );
      }
      if (!service || !account || service.includes('\0') || account.includes('\0') || stdin.includes('\0')) {
        return yield* Effect.fail(
          new SecretError({ account, message: 'a secret or account name with a NUL byte cannot be stored' }),
        );
      }
      const envSource = options.env ?? process.env;
      const command = options.secretTool ?? LINUX_SECRET_TOOL;
      const env = childEnv(pickEnv(envSource, LINUX_KEYRING_ENV_KEYS));
      const runner = options.runner ?? ((req) => runSecretProcess(account, req));
      return yield* runner({ command, args, stdin, env });
    });

  return {
    get: (account) =>
      run(account, ['lookup', 'service', service, 'account', account]).pipe(
        Effect.flatMap(({ code, stdout, stderr }) =>
          code === 0
            ? Effect.succeed(stdout.replace(/\r?\n$/, '') || undefined)
            : code === 1
              ? Effect.succeed(undefined)
              : Effect.fail(new SecretError({ account, message: stderr.trim() || `secret-tool exited ${code}` })),
        ),
      ),
    set: (account, secret) =>
      run(account, ['store', `--label=Lumen (${service})`, 'service', service, 'account', account], secret).pipe(
        Effect.flatMap(({ code, stderr }) =>
          code === 0
            ? Effect.void
            : Effect.fail(new SecretError({ account, message: stderr.trim() || `secret-tool exited ${code}` })),
        ),
      ),
    remove: (account) =>
      run(account, ['clear', 'service', service, 'account', account]).pipe(
        Effect.flatMap(({ code, stderr }) =>
          code === 0 || code === 1
            ? Effect.void
            : Effect.fail(new SecretError({ account, message: stderr.trim() || `secret-tool exited ${code}` })),
        ),
      ),
  };
};

const EncryptedVaultEnvelopeSchema = Schema.fromJsonString(
  Schema.Struct({
    version: Schema.Literal(1),
    kdf: Schema.Literal('scrypt'),
    cipher: Schema.Literal('aes-256-gcm'),
    salt: Schema.String,
    iv: Schema.String,
    tag: Schema.String,
    ciphertext: Schema.String,
  }),
);
type EncryptedVaultEnvelope = Schema.Schema.Type<typeof EncryptedVaultEnvelopeSchema>;
const decodeEncryptedEnvelope = Schema.decodeUnknownSync(EncryptedVaultEnvelopeSchema);
const decodeSecretRecords = Schema.decodeUnknownSync(
  Schema.fromJsonString(Schema.Record(Schema.String, Schema.String)),
);
type VaultRead = { readonly records: Record<string, string>; readonly salt?: Buffer };

type EncryptedSecretsOptions = {
  readonly passphrase?: string;
  readonly machineKeyMaterial?: () => string;
  readonly keyFilePath?: string;
  readonly scryptCost?: number;
};

const ENCRYPTED_VAULT_AAD = Buffer.from('lumen-secrets-v1', 'utf8');
const KEY_FILE_HEX = /^[a-f0-9]{64}$/;
const KEY_READ_FLAGS = constants.O_RDONLY | (constants.O_NOFOLLOW ?? 0);
const KEY_CREATE_FLAGS = constants.O_WRONLY | constants.O_CREAT | constants.O_EXCL | (constants.O_NOFOLLOW ?? 0);

const readStrictKeyFile = (keyPath: string): string => {
  const linkInfo = lstatSync(keyPath, { throwIfNoEntry: false });
  if (!linkInfo) throw new Error('encrypted secret store key file is missing');
  if (linkInfo.isSymbolicLink() || !linkInfo.isFile()) {
    throw new Error('encrypted secret store key file must be a regular file');
  }
  if (process.platform !== 'win32' && (linkInfo.mode & 0o077) !== 0) {
    throw new Error('encrypted secret store key file must be owner-only (0600)');
  }
  const fd = openSync(keyPath, KEY_READ_FLAGS);
  try {
    const st = fstatSync(fd);
    if (!st.isFile()) throw new Error('encrypted secret store key file must be a regular file');
    if (process.platform !== 'win32' && (st.mode & 0o077) !== 0) {
      throw new Error('encrypted secret store key file must be owner-only (0600)');
    }
    const hex = readFileSync(fd, 'utf8').trim();
    if (!KEY_FILE_HEX.test(hex)) {
      throw new Error('encrypted secret store key file is invalid');
    }
    return `keyfile:${hex}`;
  } finally {
    closeSync(fd);
  }
};

const loadOrCreateLocalKeyFile = (keyPath: string, createIfMissing: boolean): string => {
  const existing = lstatSync(keyPath, { throwIfNoEntry: false });
  if (existing) return readStrictKeyFile(keyPath);
  if (!createIfMissing) throw new Error('encrypted secret store key file is missing');
  mkdirSync(dirname(keyPath), { recursive: true, mode: 0o700 });
  const keyHex = randomBytes(32).toString('hex');
  let fd = -1;
  try {
    fd = openSync(keyPath, KEY_CREATE_FLAGS, 0o600);
    if (process.platform !== 'win32') fchmodSync(fd, 0o600);
    writeFileSync(fd, `${keyHex}\n`);
  } catch (error) {
    const code = error instanceof Error && 'code' in error && typeof error.code === 'string' ? error.code : undefined;
    if (code === 'EEXIST') return readStrictKeyFile(keyPath);
    throw error;
  } finally {
    if (fd >= 0) closeSync(fd);
  }
  return `keyfile:${keyHex}`;
};

const assertRegularIfExists = (path: string): void => {
  const info = lstatSync(path, { throwIfNoEntry: false });
  if (!info) return;
  if (info.isSymbolicLink() || !info.isFile()) {
    throw new Error('encrypted secret store path must be a regular file');
  }
};

/**
 * Headless AES-256-GCM encrypted `0600` secret store (scrypt-derived passphrase or OS CSPRNG `0600` local key file)
 * for environments without a desktop keyring daemon.
 */
export const encryptedSecretsStore = (
  path: string,
  options: EncryptedSecretsOptions = {},
): SecretsShape & { readonly list: () => Effect.Effect<readonly string[], SecretError> } => {
  const scryptCost = options.scryptCost ?? 16_384;
  const keyPath = options.keyFilePath ?? `${path}.key`;
  let cachedSaltHex = '';
  let cachedMaterialHash = '';
  let cachedKey: Buffer | undefined;

  const material = (createKeyIfMissing: boolean): string => {
    if (options.passphrase !== undefined) return `passphrase:${options.passphrase}`;
    if (options.machineKeyMaterial) return options.machineKeyMaterial();
    const fromEnv = process.env.LUMEN_SECRETS_PASSPHRASE;
    if (fromEnv && fromEnv.length > 0) return `passphrase:${fromEnv}`;
    return loadOrCreateLocalKeyFile(keyPath, createKeyIfMissing);
  };

  const deriveKey = (salt: Buffer, createKeyIfMissing: boolean): Buffer => {
    const raw = material(createKeyIfMissing);
    const saltHex = salt.toString('hex');
    const matHash = createHash('sha256').update(raw).digest('hex');
    if (cachedKey && cachedSaltHex === saltHex && cachedMaterialHash === matHash) {
      return cachedKey;
    }
    const derived = scryptSync(raw, salt, 32, { N: scryptCost, r: 8, p: 1 });
    cachedSaltHex = saltHex;
    cachedMaterialHash = matHash;
    cachedKey = derived;
    return derived;
  };

  const readVault = (): VaultRead => {
    assertRegularIfExists(path);
    if (!existsSync(path)) return { records: {} };
    const parsed = decodeEncryptedEnvelope(readFileSync(path, 'utf8'));
    const salt = Buffer.from(parsed.salt, 'base64');
    const iv = Buffer.from(parsed.iv, 'base64');
    const tag = Buffer.from(parsed.tag, 'base64');
    const ciphertext = Buffer.from(parsed.ciphertext, 'base64');
    if (salt.length !== 16 || iv.length !== 12 || tag.length !== 16) {
      throw new Error('encrypted secret store cryptographic parameters are invalid');
    }
    const key = deriveKey(salt, false);
    const decipher = createDecipheriv('aes-256-gcm', key, iv);
    decipher.setAAD(ENCRYPTED_VAULT_AAD);
    decipher.setAuthTag(tag);
    const plaintext = Buffer.concat([decipher.update(ciphertext), decipher.final()]).toString('utf8');
    const records = { ...decodeSecretRecords(plaintext) };
    return { records, salt };
  };

  const writeVault = (account: string, change: (records: Record<string, string>) => void) =>
    Effect.try({
      try: () => {
        const { records, salt: existingSalt } = readVault();
        change(records);
        const salt = existingSalt ?? randomBytes(16);
        const iv = randomBytes(12);
        const key = deriveKey(salt, true);
        const cipher = createCipheriv('aes-256-gcm', key, iv);
        cipher.setAAD(ENCRYPTED_VAULT_AAD);
        const ciphertext = Buffer.concat([cipher.update(JSON.stringify(records), 'utf8'), cipher.final()]);
        const tag = cipher.getAuthTag();
        const envelope: EncryptedVaultEnvelope = {
          version: 1,
          kdf: 'scrypt',
          cipher: 'aes-256-gcm',
          salt: salt.toString('base64'),
          iv: iv.toString('base64'),
          tag: tag.toString('base64'),
          ciphertext: ciphertext.toString('base64'),
        };
        const dir = dirname(path);
        mkdirSync(dir, { recursive: true, mode: 0o700 });
        const tmp = `${path}.${randomBytes(6).toString('hex')}.tmp`;
        writeFileSync(tmp, `${JSON.stringify(envelope)}\n`, { flag: 'wx', mode: 0o600 });
        try {
          chmodSync(tmp, 0o600);
          assertRegularIfExists(path);
          renameSync(tmp, path);
        } catch (err) {
          rmSync(tmp, { force: true });
          throw err;
        }
      },
      catch: (e) => new SecretError({ account, message: e instanceof Error ? e.message : String(e) }),
    });

  return {
    get: (account) =>
      Effect.try({
        try: () => readVault().records[account],
        catch: (e) => new SecretError({ account, message: e instanceof Error ? e.message : String(e) }),
      }),
    set: (account, secret) => writeVault(account, (records) => void (records[account] = secret)),
    remove: (account) => writeVault(account, (records) => void delete records[account]),
    list: () =>
      Effect.try({
        try: () => Object.keys(readVault().records).sort(),
        catch: (e) => new SecretError({ account: path, message: e instanceof Error ? e.message : String(e) }),
      }),
  };
};

/** Layer wrapping the encrypted `0600` headless secret store. */
export const encryptedSecretsFile = (path: string, options: EncryptedSecretsOptions = {}) =>
  Layer.succeed(Secrets, encryptedSecretsStore(path, options));

// The stand-in for the login keychain: like the keychain, one store for the whole process, so a secret one op sets
// under SecretsLive is there for the next op's SecretsLive.
const memoryStore = (): SecretsShape => {
  const secrets = new Map<string, string>();
  return {
    get: (account) => Effect.sync(() => secrets.get(account)),
    set: (account, value) => Effect.sync(() => void secrets.set(account, value)),
    remove: (account) => Effect.sync(() => void secrets.delete(account)),
  };
};
const memory = memoryStore();
// A service run under another HOME (tests, journeys) keeps secrets in memory: the login keychain would prompt the person.
const realHome = () => {
  try {
    return userInfo().homedir === homedir();
  } catch {
    return false;
  }
};
// Any process the Node test runner started (its own children carry NODE_TEST_CONTEXT; the runner itself has --test),
// whatever HOME and LUMEN_SECRETS say: a test file run on its own must not reach the person's keychain either.
const underTest = () =>
  process.env.NODE_TEST_CONTEXT !== undefined ||
  process.execArgv.some((a) => a === '--test' || a.startsWith('--test-'));
// The one rule for every secret store: tests, journeys and LUMEN_SECRETS=memory never touch the login keychain.
export const memorySecrets = () => process.env.LUMEN_SECRETS === 'memory' || underTest() || !realHome();
/** Whether a secret may reach the macOS login keychain now: the real HOME, no LUMEN_SECRETS=memory, on macOS. */
export const keychainAllowed = () => process.platform === 'darwin' && !memorySecrets();

type SecretBackendKind = 'memory' | 'darwin-keychain' | 'win32-credman' | 'linux-secret-tool' | 'encrypted-file';

type SelectSecretBackendOptions = {
  readonly platform?: NodeJS.Platform;
  readonly env?: NodeJS.ProcessEnv;
  readonly memory?: boolean;
  readonly hasSecretTool?: boolean;
  readonly hasWinCredMan?: boolean;
};

/** Selects the active secret backend for the current platform and environment without touching any OS daemon. */
export function selectSecretBackend(options: SelectSecretBackendOptions = {}): SecretBackendKind {
  if (options.memory ?? memorySecrets()) return 'memory';
  const env = options.env ?? process.env;
  const platform = options.platform ?? process.platform;
  if (env.LUMEN_SECRETS === 'encrypted') return 'encrypted-file';
  if (platform === 'darwin') return 'darwin-keychain';
  if (platform === 'win32') {
    const hasWinCredMan = options.hasWinCredMan ?? env.LUMEN_HEADLESS !== '1';
    return hasWinCredMan ? 'win32-credman' : 'encrypted-file';
  }
  if (platform === 'linux') {
    const hasDbus = Boolean(env.DBUS_SESSION_BUS_ADDRESS?.trim());
    const hasSecretTool = options.hasSecretTool ?? existsSync(LINUX_SECRET_TOOL);
    return hasDbus && hasSecretTool ? 'linux-secret-tool' : 'encrypted-file';
  }
  return 'encrypted-file';
}

const windowsCredentials: SecretsShape = windowsCredentialService(SERVICE);
const linuxSecretTool: SecretsShape = linuxSecretToolService(SERVICE);
const encryptedVaultPath = (env: NodeJS.ProcessEnv = process.env, platform: NodeJS.Platform = process.platform) =>
  join(stateRoot({ env, platform }), 'secrets.enc.json');

// Chosen on every call, never at import (D4): macOS uses login keychain, Windows uses Credential Manager, Linux uses
// secret-tool when a desktop keyring daemon is present and falls back to an AES-256-GCM 0600 file when headless.
const store = (): SecretsShape => {
  switch (selectSecretBackend()) {
    case 'memory':
      return memory;
    case 'darwin-keychain':
      return keychain;
    case 'win32-credman':
      return windowsCredentials;
    case 'linux-secret-tool':
      return linuxSecretTool;
    case 'encrypted-file':
      return encryptedSecretsStore(encryptedVaultPath());
  }
};
export const SecretsLive = Layer.succeed(Secrets, {
  get: (account) => Effect.suspend(() => store().get(account)),
  set: (account, secret) => Effect.suspend(() => store().set(account, secret)),
  remove: (account) => Effect.suspend(() => store().remove(account)),
});

export const EnvName = Schema.String.check(Schema.isPattern(/^[A-Za-z_][A-Za-z0-9_]*$/u));

// Keyed by the workspace's identity (D2), not its path: another folder put where this one was reads none of its secrets.
const account = (identity: string, conversation: number, card: string) =>
  `approval:${createHash('sha256')
    .update(JSON.stringify([identity, conversation, card]))
    .digest('hex')}`;
// The folder gets its id first (PG-19), so a secret bound before the app registered the folder still reads after.
const identityOf = (folder: string) =>
  Effect.tryPromise({
    try: async () => (await ensureIdentity(folder), (await identify(folder)).key),
    catch: () => unavailable(),
  });

const unavailable = () => new HostError('failed', 'The approved secret is unavailable in the secret store.');

export const bindSecret = (
  folder: string,
  {
    card,
    secret,
    retry,
  }: { card: { readonly conversation: number; readonly card: string }; secret: string; retry: boolean },
) =>
  Effect.gen(function* () {
    const vault = yield* Secrets;
    const key = account(yield* identityOf(folder), card.conversation, card.card);
    const encoded = Buffer.from(secret).toString('base64');
    if (retry) {
      const previous = yield* vault.get(key);
      if (previous === undefined) return yield* Effect.fail(unavailable());
      if (previous !== encoded)
        return yield* Effect.fail(new HostError('conflict', `Card ${card.card} already has a different answer.`));
    } else {
      yield* vault.set(key, encoded);
    }
  }).pipe(Effect.catchTag('SecretError', () => Effect.fail(unavailable())));

export const secretEnvironment = (db: Database, folder: string, conversation: number) =>
  Effect.gen(function* () {
    const tables = yield* Effect.promise(() =>
      db.all<{ name: string }>("SELECT name FROM sqlite_schema WHERE name = 'lm_action_states'"),
    );
    const env = new Map<string, string>();
    if (!tables.some(({ name }) => name === 'lm_action_states')) return Object.fromEntries(env);
    // Only answers this install sealed bind a secret (D2): one a copied database carries binds nothing.
    type Bound = {
      card: string;
      kind: string;
      conversation: number;
      task: number | null;
      body: string;
      answer: string;
      seal: string;
      env: string;
    };
    const rows = yield* Effect.promise(() =>
      db.all<Bound>(
        `
      SELECT a.card, a.kind, a.conversation, a.task, a.body, b.body AS answer, b.seal, json_extract(a.body, '$.data.env') AS env
      FROM lm_action_states a JOIN lm_action_states b ON b.card = a.card AND b.state = 'answered'
      WHERE a.state = 'asked' AND a.kind = 'secret' AND a.conversation = ? AND json_extract(b.body, '$.allow') = 1
      ORDER BY b.rowid`,
        conversation,
      ),
    );
    const check = yield* Effect.promise(() => verifier(folder));
    const bindings = rows.filter((r) => check(cardParts(r, r.answer), r.seal));
    const vault = yield* Secrets;
    if (!bindings.length) return Object.fromEntries(env);
    const root = yield* identityOf(folder);
    for (const [name, card] of new Map(bindings.map((b) => [b.env, b.card]))) {
      if (!Schema.is(EnvName)(name)) return yield* Effect.fail(unavailable());
      const value = yield* vault.get(account(root, conversation, card));
      if (value === undefined) return yield* Effect.fail(unavailable());
      env.set(name, Buffer.from(value, 'base64').toString('utf8'));
    }
    // A bound value is live for this chat: every tool output and request that would repeat it is scrubbed. Binding it
    // puts nothing on screen, so screenshots pause only if a tool output (including bash via terminalRedactor) shows it.
    const scrubber = secretScrubberFor(db);
    for (const [name, value] of env) {
      scrubber.register(conversation, value, {
        kind: 'api_key',
        scope: `env:${name}`,
        ttlMs: DEFAULT_SECRET_TTL_MS,
        latch: false,
      });
    }
    return Object.fromEntries(env);
  }).pipe(Effect.catchTag('SecretError', () => Effect.fail(unavailable())));

// A terminal escape, and one cut off at the end of a chunk: a value is matched through any escapes written inside it.
const ESCAPE = String.raw`(?:(?:\x1b\[|\x9b)[0-?]*[ -/]*[@-~]|(?:\x1b\]|\x9d)[^\x07\x1b\x9c\n]*(?:\x07|\x1b\\|\x9c)|\x1b(?![\[\]])[ -/]*[0-~])`;
const CUT_ESCAPE = String.raw`(?:(?:\x1b\[|\x9b)[0-?]*[ -/]*|(?:\x1b\]|\x9d)[^\x07\x1b\x9c\n]*\x1b?|\x1b[ -/]*)`;
const ANSI = new RegExp(ESCAPE, 'g');
const INCOMPLETE_ANSI = new RegExp(`${CUT_ESCAPE}$`);
/** Strips terminal formatting, then redacts `values`, for one stream: an escape inside a secret cannot split it past the match. */
export const terminalRedactor = (values: readonly string[], onHit?: (matched: string) => void) => {
  const redact = secretRedactor(values.map((value) => value.replace(ANSI, '')).filter(Boolean), onHit);
  let pending = '';
  return (chunk: string, done = false) => {
    const text = (pending + chunk).replace(ANSI, '');
    const cut = text.search(INCOMPLETE_ANSI);
    pending = cut < 0 || done ? '' : text.slice(cut);
    return redact(cut < 0 ? text : text.slice(0, cut), done);
  };
};
const literal = (c: string) => c.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');

/** Replaces each of `values` with [redacted] in a stream of chunks, holding back a chunk's end that may begin one. */
export function secretRedactor(
  values: readonly string[],
  onHit?: (matched: string) => void,
): (chunk: string, done?: boolean) => string {
  const sorted = [...new Set(values)]
    .filter(Boolean)
    .sort((a, b) => b.length - a.length)
    .map((v) => [...v].map(literal));
  if (!sorted.length) return (chunk) => chunk;
  const whole = new RegExp(sorted.map((cs) => cs.join(`${ESCAPE}*`)).join('|'), 'g');
  const begun = sorted
    .filter((cs) => cs.length > 1)
    .map((cs) => cs.slice(0, -1).reduceRight((rest, c) => `${c}(?:${ESCAPE}*${rest})?`, ''));
  const tail = begun.length ? new RegExp(`(?:${begun.join('|')})${ESCAPE}*${CUT_ESCAPE}?$`) : undefined;
  let pending = '';
  return (chunk, done = false) => {
    const input = pending + chunk;
    let end = done || !tail ? input.length : ((i) => (i < 0 ? input.length : i))(input.search(tail));
    let output = '';
    let cursor = 0;
    for (const m of input.matchAll(whole)) {
      if (m.index >= end) break;
      if (m.index + m[0].length > end) {
        end = m.index;
        break;
      }
      onHit?.(m[0]);
      output += input.slice(cursor, m.index) + '[redacted]';
      cursor = m.index + m[0].length;
    }
    pending = input.slice(end);
    return output + input.slice(cursor, end);
  };
}

// Credential-shaped tokens and the values of credential-named fields, for text that is shown or stored (errors, indexes).
const credentialToken =
  /\b(?:sk[-_]|rk_live_|pk_live_|AIza|gh[pousr]_|github_pat_|hf_|xox[baprs]-|AKIA|ASIA)[\w-]{12,}\b|\beyJ[\w-]+\.[\w-]+\.[\w-]+\b|(?<=\bBearer |\bBasic )[\w.+/=-]{8,}/gi;
// TE5-04: the separator may be percent-encoded with the value after a space (password%3D SECRET), which no one run shows.
const credentialField =
  /(["']?\b(?:x-(?:[\w-]*-)?(?:api-key|token|secret)|api[_-]?key|access[_-]?token|authorization|credential|password|secret)\b["']?\s*(?:[:=]|%3[ad])\s*["']?(?:(?:Bearer|Basic) )?)(?!\[redacted\])[^\s"'\x60,;}\]]+/gi;
// OAuth values in a URL query, such as a sign-in callback a CLI prints: http://127.0.0.1:4312/?state=...&code=...
// A name or separator may be percent-encoded (%63ode, access%5Ftoken, a nested ...%3Fcode%3D...%26), which a URL parser
// still reads as the same parameter.
const encoded = (name: string) => [...name].map((c) => `(?:${c}|%${c.charCodeAt(0).toString(16)})`).join('');
const oauthParam = new RegExp(
  `((?:[?&]|%3F|%26)(?:${['code', 'state', 'id_token', 'access_token', 'refresh_token', 'client_secret'].map(encoded).join('|')})(?:=|%3D))(?:(?!%26)[^&\\s"'#])+`,
  'gi',
);
const plainTokens = (text: string) =>
  text
    .replace(credentialToken, '[redacted]')
    .replace(credentialField, '$1[redacted]')
    .replace(oauthParam, '$1[redacted]');
// One layer of the escapes a URL meets on its way into text: percent-encoding, JSON's \uXXXX, \" and \\ (TE5-04: JSON
// inside a JSON string), and HTML's entities.
const unescapeOnce = (text: string) =>
  text
    .replace(/%([0-9a-f]{2})/gi, (_, hex: string) => String.fromCharCode(parseInt(hex, 16)))
    .replace(/\\u([0-9a-f]{4})/gi, (_, hex: string) => String.fromCharCode(parseInt(hex, 16)))
    .replace(/\\(["\\/])/g, '$1')
    .replace(/&#x([0-9a-f]{1,6});|&#(\d{1,7});/gi, (whole, hex?: string, dec?: string) => {
      const code = hex ? parseInt(hex, 16) : Number(dec);
      return code <= 0x10ffff ? String.fromCodePoint(code) : whole;
    })
    .replace(
      /&(amp|quot|apos|lt|gt|equals|quest);/gi,
      (_, name: string) =>
        ({ amp: '&', quot: '"', apos: "'", lt: '<', gt: '>', equals: '=', quest: '?' })[name.toLowerCase()]!,
    );
// Layers past this many are not a URL on its way into text; such a run is treated as hiding a value.
const LAYERS = 8;
const hidesToken = (run: string) => {
  let text = run;
  for (let i = 0; i < LAYERS; i++) {
    const next = unescapeOnce(text);
    if (next === text) return plainTokens(text) !== text;
    text = next;
  }
  return true;
};
// Each stretch between unescaped quotes is judged alone, so a value inside a JSON string or an HTML attribute is cut
// from its first escape to its closing quote and the quoting around it stays whole.
const cutHidden = (part: string) => {
  const at = part.search(/[%\\&]/);
  return at < 0 || !hidesToken(part) ? part : `${part.slice(0, at)}[redacted]`;
};
/**
 * Credential-shaped tokens, credential fields and OAuth values cut from `text`, also where one shows only once its
 * escapes are undone (a callback nested twice, a JSON- or HTML-escaped ampersand, any mix: G4-07). Nothing unescaped
 * is written back, so the text keeps its lines, quotes and bytes as given.
 */
// A quote ends a stretch unless an odd number of backslashes escapes it.
const QUOTE = /(?<=(?:^|[^\\])(?:\\\\)*)(["'])/;
// What the stretches alone leave hidden (a name escaped in one stretch, its value in the next) is cut from the first escape on.
const cutRun = (run: string) => {
  const cut = run.split(QUOTE).map(cutHidden).join('');
  const at = cut.search(/[%\\&]/);
  return at < 0 || !hidesToken(cut) ? cut : `${cut.slice(0, at)}[redacted]`;
};
export const redactTokens = (text: string) =>
  plainTokens(text).replace(/\S+/g, (run) => (/[%\\&]/.test(run) ? cutRun(run) : run));
