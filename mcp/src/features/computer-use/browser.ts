import { execFile } from 'node:child_process';
import { promisify } from 'node:util';
import { lstat, readdir } from 'node:fs/promises';
import { homedir } from 'node:os';
import { basename, isAbsolute, join, normalize } from 'node:path';
import type { Json } from '../../contracts/json.ts';
import { Effect } from 'effect';
import { DriverError, type Driver, type Node, type Step, type Tree } from './driver.ts';
import { stripPidSuffix } from './apps.ts';
import { plain } from './policy.ts';
import type { Params } from './schema.ts';

const problem = (message: string) => Effect.fail(new DriverError({ message }));
const buttons = (tree: Tree) => tree.nodes.filter(n => /^(AXButton|button|push button)$/i.test(n.role));
const editable = (n: Node) => /^(AXTextField|edit|entry|combo box|text)$/i.test(n.role) && n.verbs.includes('type');
const text = (n: Node) => (n.value || n.label).trim();
const auth = /password|passcode|passkey|passphrase|user[ -]?name|sign[ -]?in|log[ -]?in|authenticat|verification code|one.time|security code|credentials?|keychain|touch id|security key|two.factor|\b(?:pin|otp|2fa|mfa)\b/i;
const authText = (s: string) => auth.test(s.normalize('NFKC').replace(/\p{Cf}/gu, ''));
const sensitive = (n: Node) => n.secure || n.sensitive || /password|secure/i.test(n.role);
const complete = (t: Tree) => t.traversalComplete === true && !t.truncated && t.nodes.length > 0;

// Safari remembers this decision beyond the current tab. Do not treat a generic
// Allow button (camera, login, etc.) as permission to download.
function downloadPermission(tree: Tree, controls: Node[]) {
  const root = tree.nodes[0]!;
  const host = /^Do you want to allow downloads on [“"]([^”"]+)[”"]\?$/.exec(root.label)?.[1];
  const accept = controls.find(n => n.label === 'Allow');
  const cancel = controls.find(n => n.label === 'Cancel');
  if (!host || root.role !== 'AXGroup' || controls.length !== 2 || !accept || !cancel ||
      tree.nodes.some(n => editable(n) || n.flags?.includes('settable'))) return;
  const urls = tree.nodes.filter(n => n.role === 'AXStaticText' && /^https?:\/\//i.test(text(n)));
  if (urls.length !== 1) return;
  const url = URL.parse(text(urls[0]!));
  if (!url || url.username || url.password || url.hostname !== host.toLowerCase()) return;
  return { kind: 'download_permission', message: root.label, origin: url.origin, field: undefined, accept, cancel };
}

function pageDialog(tree: Tree, appId: string) {
  // Chromium's own notice strip above the page reads as an alert with a Close button on Linux.
  if (!complete(tree) || (/^alert$/i.test(tree.nodes[0]!.role) && tree.nodes[0]!.label === 'Infobar') || authText(tree.title) || tree.nodes.some(n =>
    sensitive(n) || authText(n.label) || authText(n.value ?? '') || /webarea|document|toolbar|checkbox/i.test(n.role))) return;
  const controls = buttons(tree);
  if (controls.some(n => n.label === 'Allow')) {
    return stripPidSuffix(appId) === 'com.apple.Safari' ? downloadPermission(tree, controls) : undefined;
  }
  const accept = controls.filter(n => /^(ok|close|leave( page| site)?|reload( page)?)$/i.test(n.label));
  const cancel = controls.filter(n => /^(cancel|stay( on page| on site)?)$/i.test(n.label));
  if (accept.length !== 1 || cancel.length > 1 || controls.length !== accept.length + cancel.length) return;
  const fields = tree.nodes.filter(editable);
  const field = fields[0];
  if (fields.length > 1 || field && (!cancel.length || !/^ok$/i.test(accept[0]!.label))) return;
  if (tree.nodes.some(n => n !== field && n.flags?.includes('settable') && n.verbs.includes('type'))) return;
  const body = tree.nodes.filter(n => /^(AXStaticText|AXTextArea|static( text)?|label|text)$/i.test(n.role)
    && !editable(n) && !n.flags?.includes('settable')).map(text).filter(Boolean);
  const message = body.join(' ') || field?.label || tree.nodes[0]?.label || '';
  const kind = field ? 'prompt' : !/^(ok|close)$/i.test(accept[0]!.label) ? 'beforeunload' : cancel.length ? 'confirm' : 'alert';
  return { kind, message, field, accept: accept[0]!, cancel: cancel[0] };
}

type IO = {
  read: (surface: 'alert' | 'sheet' | 'window') => ReturnType<Driver['Service']['read']>;
  act: (step: Step) => ReturnType<Driver['Service']['act']>;
};
function target(io: IO, n: Node, verb: 'click' | 'type', value?: string) {
  if (!n.verbs.includes(verb) || sensitive(n) || n.flags?.includes('disabled')) {
    return problem('The dialog control is unavailable. Check the open dialog.');
  }
  return io.act({ verb, value, node: n.id, pin: n.pin }).pipe(Effect.flatMap(r =>
    r.effect === 'suspected_noop' || r.effect === 'partial' || (r.effect === 'unverifiable' && r.deliveryUncertain)
      ? problem('Delivery uncertain. Check the dialog before retrying.') : Effect.void));
}

export function dialog(io: IO, p: Params, appId: string, scrub: (s: string) => string) {
  return Effect.gen(function* () {
    const read = () => io.read('alert').pipe(Effect.catch(e =>
      process.platform === 'win32' && /not found|no .*alert|could not prove HWND\/PID identity for Alert/i.test(e.message) ? io.read('sheet') : Effect.fail(e)));
    // macOS can show a pop-up a moment before it lists the window, and drop the window a moment after the pop-up.
    const unlisted = /could not be verified in CGWindowList/i;
    let opened = yield* Effect.result(read());
    for (let waited = 0; opened._tag === 'Failure' && unlisted.test(opened.failure.message) && waited < 2000; waited += 100) {
      yield* Effect.sleep(100);
      opened = yield* Effect.result(read());
    }
    if (opened._tag === 'Failure') return yield* Effect.fail(opened.failure);
    const tree = opened.success;
    let d = pageDialog(tree, appId);
    if (!d) return yield* problem('Incomplete, sensitive or unrecognized dialog. Ask the user to check it.');
    if (tree.windowId === undefined) return yield* problem('Cannot verify the dialog window. Read the app again.');
    const action = p.value ?? 'read';
    const result: Record<string, Json> = { kind: d.kind, windowId: tree.windowId };
    if ('origin' in d) {
      result.origin = d.origin;
      if (action === 'accept' ? p.text !== d.origin : p.text !== undefined) {
        return yield* problem('Safari remembers download permission. Check app.dialog() and use app.dialog("accept", origin) for the intended site.');
      }
    } else if (p.text !== undefined && (action !== 'accept' || !d.field || p.text.length > 1024 || /[\r\n\0]/.test(p.text))) {
      return yield* problem('Only accept on a prompt takes a single-line answer (up to 1024 characters).');
    }
    if (action === 'read') {
      result.message = scrub(plain(d.message, 512));
      return result;
    }
    if (action !== 'accept' && action !== 'dismiss') return yield* problem('Use read, accept or dismiss.');
    if (p.text !== undefined && d.field) {
      yield* target(io, d.field, 'type', p.text);
      const fresh = yield* read();
      const next = pageDialog(fresh, appId);
      if (!next?.field || next.message !== d.message || fresh.windowId !== tree.windowId ||
          (next.field.value ?? '') !== p.text) {
        return yield* problem('Prompt changed or answer did not match. Inspect it before accepting.');
      }
      d = next;
    }
    const press = (dialog: NonNullable<ReturnType<typeof pageDialog>>) =>
      target(io, action === 'dismiss' && dialog.cancel ? dialog.cancel : dialog.accept, 'click');
    // Chromium drops a click in the first half second a pop-up is on screen, and one it takes can need two seconds to
    // close. Mac window ids name the pop-up itself, so there the same one still open after 0.7 s gets a second press.
    // Elsewhere the id can be the page's, and a second press could answer the page's next question: wait first instead.
    if (process.platform !== 'darwin') {
      yield* Effect.sleep(600);
      const fresh = yield* read();
      const same = pageDialog(fresh, appId);
      if (!same || same.message !== d.message || fresh.windowId !== tree.windowId) {
        return yield* problem('The dialog changed before it was answered. Read it again.');
      }
      d = same;
    }
    yield* press(d);
    result.sent = action;
    let again = process.platform === 'darwin' && !('origin' in d);
    for (let waited = 100; waited <= 2500; waited += 100) {
      yield* Effect.sleep(100);
      const now = yield* read().pipe(Effect.catch(e => Effect.succeed(e.message)));
      if (typeof now === 'string') {
        if (unlisted.test(now)) continue;
        if (/not found|no .*(alert|sheet)/i.test(now)) {
          // The next read would land on the pop-up's emptied window, which has only the menu bar, or on a page whose
          // content is not back yet. Wait for one that is neither.
          if (process.platform === 'darwin') {
            const left = yield* Effect.result(io.read('window'));
            // An app the answer left without windows can't be read at all. That is closed too.
            const settling = left._tag === 'Failure' ? unlisted.test(left.failure.message) || /not present in accessible windows/i.test(left.failure.message)
              : left.success.nodes[0]?.role === 'AXMenuBar' || left.success.incompleteReason === 'web content still loading';
            if (settling) continue;
          }
          result.closed = true;
        }
        return result;
      }
      const open = pageDialog(now, appId);
      if (now.windowId !== tree.windowId || (open ? open.message !== d.message : complete(now))) {
        result.closed = true;
        if (open) result.next = 'Another dialog is open. Read it.';
        return result;
      }
      if (again && open && waited >= 700) {
        again = false;
        yield* press(open);
      }
    }
    result.closed = false;
    result.next = 'The dialog is still open. Read it before going on.';
    return result;
  });
}

const openButton = (tree: Tree) => {
  if (!complete(tree) || authText(tree.title) || tree.nodes.some(n =>
      sensitive(n) || authText(n.label) || /webarea|document/i.test(n.role))) return;
  const ok = buttons(tree).filter(n => /^(open|choose|upload)$/i.test(n.label));
  if (ok.length !== 1 || !buttons(tree).some(n => /^cancel$/i.test(n.label))) return;
  return ok[0];
};

export function fileField(tree: Tree) {
  if (!openButton(tree)) return;
  const fields = tree.nodes.filter(n => editable(n) && /^(file name|filename|location):?$/i.test(n.label.trim()));
  if (fields.length === 1) return fields[0];
}

function press(io: IO, tree: Tree, value: string) {
  const snapshotPin = tree.nodes[0]?.pin;
  if (!snapshotPin) return problem('File picker has no live snapshot. Open it again.');
  return io.act({ verb: 'press', snapshotPin, value }).pipe(Effect.flatMap(r =>
    r.effect === 'confirmed' || (r.effect === 'unverifiable' && !r.deliveryUncertain) ? Effect.void :
      problem('Key delivery uncertain. Inspect the picker before retrying.')));
}

export function upload(io: IO, path: string, foreground: boolean) {
  return Effect.gen(function* () {
    if (!isAbsolute(path) || normalize(path) !== path || /[\r\n\0]/.test(path) || path.length > 1024) {
      return yield* problem('Give a normalized absolute file path.');
    }
    const read = () => io.read('sheet');
    let tree = yield* read();
    const mac = process.platform === 'darwin';
    const panel = (t: Tree) => t.nodes[0]?.role === 'AXSheet' && /^open$/i.test(t.nodes[0].label) && openButton(t);
    const field = fileField(tree);
    if (mac ? !panel(tree) : !field) return yield* problem('Open a native file picker from the page first.');
    const file = yield* Effect.tryPromise(() => lstat(path)).pipe(Effect.orElseSucceed(() => undefined));
    if (!file?.isFile()) return yield* problem('Choose an existing regular file, not a folder or symbolic link.');
    const original = tree.windowId;
    if (original === undefined) return yield* problem('Cannot identify the picker window. Reopen the picker.');
    if (mac) {
      if (!foreground) return yield* problem('macOS requires foreground for the file panel. Call app.foreground(), upload, then app.endForeground() in finally.');
      yield* press(io, tree, 'cmd+shift+g');
      yield* Effect.sleep(350);
      tree = yield* read();
      const inputs = tree.nodes.filter(editable);
      if (!complete(tree) || tree.windowId === original || tree.nodes[0]?.role !== 'AXSheet' ||
          tree.nodes.some(n => sensitive(n) || authText(n.label)) || inputs.length !== 1 || !inputs[0]?.flags?.includes('focused') ||
          !buttons(tree).some(n => n.label === 'Close')) return yield* problem('Go to Folder did not open. Reopen the picker and retry.');
      yield* target(io, inputs[0], 'type', path);
      yield* Effect.sleep(400);
      const go = yield* read();
      if (go.windowId !== tree.windowId || !complete(go) || go.nodes.some(n => sensitive(n) || authText(n.label)) ||
          !go.nodes.some(n => editable(n) && n.flags?.includes('focused') && n.value === path) ||
          !go.nodes.some(n => n.role === 'AXStaticText' && text(n) === basename(path))) {
        return yield* problem('The picker did not resolve that path. Check its spelling and file type.');
      }
      yield* press(io, go, 'enter');
    } else if (field) {
      yield* target(io, field, 'type', path);
    }
    yield* Effect.sleep(350);
    const fresh = yield* read();
    const button = openButton(fresh);
    if (fresh.windowId !== original || !button || (mac ? !panel(fresh) ||
        !fresh.nodes.some(n => n.role === 'AXStaticText' && text(n) === basename(path)) : fileField(fresh)?.value !== path)) {
      return yield* problem('Could not verify the selected file. Check the picker before continuing.');
    }
    const selected = yield* Effect.tryPromise(() => lstat(path)).pipe(Effect.orElseSucceed(() => undefined));
    if (file.ino !== selected?.ino || file.dev !== selected.dev || !selected.isFile()) {
      return yield* problem('File changed while selecting it. Verify the path and reopen the picker.');
    }
    if (mac) {
      if (!button.verbs.includes('click') || button.flags?.includes('disabled')) {
        return yield* problem('The picker cannot open that file. Check its type.');
      }
      yield* press(io, fresh, 'enter');
    } else {
      yield* target(io, button, 'click');
    }
    return { name: basename(path), sent: 'open' };
  });
}

// Read browser chrome, not the document or old download history.
function progress(tree?: Tree) {
  let webDepth = Infinity;
  for (const n of tree?.nodes ?? []) {
    if (n.depth <= webDepth) webDepth = Infinity;
    if (/^(AXWebArea|document.*)$/i.test(n.role)) webDepth = n.depth;
    if (webDepth === Infinity && !sensitive(n) && /^(AXCheckBox|AXButton|button|push button|progress bar|AXProgressIndicator)$/i.test(n.role)
        && /^(\d+ )?downloads? in progress$/i.test(n.label)) return true;
  }
  return false;
}

// A quiet file can still be open for writing (for example a stalled Electron
// download). Ask macOS for access modes and inode numbers only, in one call.
async function openWriters(paths: string[]) {
  const writers = new Set<number>();
  if (process.platform !== 'darwin' || !paths.length) return writers;
  const { stdout } = await promisify(execFile)('/usr/sbin/lsof', ['-nP', '-Fai', '--', ...paths],
    { timeout: 1500 }).catch(e => {
      if (e.code === 1 && !e.stderr) return { stdout: String(e.stdout) };
      throw e;
    });
  for (const record of stdout.split(/^f/m)) {
    const inode = /^i(\d+)/m.exec(record);
    if (inode && /^a[uw]/m.test(record)) writers.add(Number(inode[1]));
  }
  return writers;
}

// The OS download directory is shared. Correlate only post-baseline names,
// including Chromium's anonymous temporary files, by filesystem identity.
export class Downloads {
  private baseline?: Set<string>;
  private partial = new Map<string, number>();
  private completed = new Map<string, number>();
  private readonly folder: string;
  constructor(folder = join(homedir(), 'Downloads')) { this.folder = folder; }

  async poll(start: boolean, tree?: Tree): Promise<
    { status: 'watching' } | { files: { name: string; status: string }[]; more: boolean; browserBusy: boolean }
  > {
    if (!start && !this.baseline) throw new Error('Call watchDownloads() before clicking the download link.');
    const entries = await readdir(this.folder, { withFileTypes: true });
    const names = entries.filter(e => e.isFile() || (e.isDirectory() && e.name.endsWith('.download'))).map(e => e.name);
    if (start) {
      this.baseline = new Set(names);
      this.partial.clear();
      this.completed.clear();
      return { status: 'watching' };
    }
    const active = new Map<string, number>(), finished = new Map<string, number>();
    const running = progress(tree);
    const recent = names.filter(name => !name.startsWith('.') && !this.baseline!.has(name));
    const files: { name: string; status: string }[] = [];
    for (const name of recent.slice(0, 24)) {
      const info = await lstat(join(this.folder, name)).catch(() => undefined);
      if (!info || info.isSymbolicLink()) continue;
      const stem = name.replace(/\.(crdownload|part|download)$/i, '');
      if (this.baseline!.has(stem)) continue;
      if (stem !== name) active.set(stem, info.ino);
      else if (info.isFile()) finished.set(name, info.ino);
    }
    const renamed = new Set(this.partial.values());
    const writers = await openWriters([...finished].filter(([name, ino]) =>
      !active.has(name) && !renamed.has(ino) && this.completed.get(name) !== ino).map(([name]) => join(this.folder, name)));
    for (const [name, ino] of finished) {
      if (active.has(name)) continue;
      // Electron can stream directly into the destination. A filename alone
      // is not evidence of completion. Require a quiet interval for direct writes.
      const info = await lstat(join(this.folder, name)).catch(() => undefined);
      if (!info?.isFile() || ino !== info.ino) continue;
      const moved = !!ino && (renamed.has(ino) || this.completed.get(name) === ino);
      const busy = !moved && (running || writers.has(ino) || Date.now() - info.mtimeMs < 2000);
      if (!busy) this.completed.set(name, ino);
      files.push({ name, status: busy ? 'in_progress' : 'complete' });
    }
    for (const name of active.keys()) files.push({ name, status: 'in_progress' });
    for (const [name, ino] of this.partial) {
      if (!active.has(name) && !finished.has(name) && ![...finished.values()].includes(ino)) {
        files.push({ name, status: 'disappeared' });
      }
    }
    this.partial = active;
    return { files: files.slice(0, 12), more: files.length > 12 || recent.length > 24, browserBusy: running };
  }
}
