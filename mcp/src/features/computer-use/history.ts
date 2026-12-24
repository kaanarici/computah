import type { AppInfo, Node, Rect, SnapshotPin, Step, Surface, Tree } from './driver.ts';
import { lookupAppGuidance } from './app-guidance.ts';
import { stripPidSuffix } from './apps.ts';
import { normalizeAppId } from './policy.ts';
import { readWindowId, type WindowId } from './protocol.ts';
import { renderTree } from './render.ts';

export type Read = {
  readonly app: AppInfo;
  readonly bare: boolean;
  readonly complete: boolean;
  readonly surface: Surface;
  readonly nodes: ReadonlyMap<string, Node>;
  readonly snapshotPin?: SnapshotPin;
  readonly nativeScaleX?: number;
  readonly nativeScaleY?: number;
  /** Bounds of the read that first set this calibration; inherited calibration never drifts past them. */
  readonly calibratedOriginBounds?: Rect;
} & Pick<Tree, 'bounds' | 'scaleX' | 'scaleY' | 'imageWidth' | 'imageHeight' | 'windowId' | 'outputMode'>;

export function sameWindowId(a: WindowId | undefined, b: WindowId | undefined): boolean {
  if (a === undefined && b === undefined) return true;
  if (a === undefined || b === undefined) return false;
  return readWindowId(a) === readWindowId(b);
}

export function boundsWithinTolerance(a: Rect | undefined, b: Rect | undefined, tol = 1.0): boolean {
  if (!a || !b) return false;
  return (
    Math.abs(a.x - b.x) <= tol &&
    Math.abs(a.y - b.y) <= tol &&
    Math.abs(a.width - b.width) <= tol &&
    Math.abs(a.height - b.height) <= tol
  );
}

export function snapshotWindowCenter(bounds: Pick<Rect, 'width' | 'height'>, scaleX: number, scaleY: number) {
  return { x: bounds.width / (2 * scaleX), y: bounds.height / (2 * scaleY) };
}

export function windowGeometry(read: Read | undefined, allowUncalibrated = false) {
  if (!read?.bounds) return undefined;
  if (read.bounds.width <= 0 || read.bounds.height <= 0) return undefined;
  const calibrated =
    read.imageWidth !== undefined &&
    read.imageHeight !== undefined &&
    read.imageWidth > 0 &&
    read.imageHeight > 0 &&
    read.scaleX !== undefined &&
    read.scaleY !== undefined &&
    read.scaleX > 0 &&
    read.scaleY > 0;
  if (!calibrated && !allowUncalibrated) return undefined;
  return {
    bounds: read.bounds,
    scaleX: calibrated ? read.scaleX! : 1,
    scaleY: calibrated ? read.scaleY! : 1,
    imageWidth: calibrated ? read.imageWidth! : read.bounds.width,
    imageHeight: calibrated ? read.imageHeight! : read.bounds.height,
  };
}

/** The nodes above `node`, outermost first, by role and name. */
function trail(read: Read, node: Node): string {
  const up: string[] = [], nodes = [...read.nodes.values()];
  let depth = node.depth;
  for (const n of nodes.slice(0, nodes.indexOf(node)).reverse()) {
    if (n.depth < depth) { up.push(`${n.role}\0${n.label}`); depth = n.depth; }
  }
  return up.join('\n');
}

const state = (node: Node) => (node.flags ?? []).filter(f => /^(?:un)?checked$|^selected$|^expanded$|^collapsed$/.test(f)).join();

/**
 * A page that redraws replaces its elements, so an older ref is dead although the item is still there.
 * Follow it only to the one item with the same specific name, state and place. "OK" or "Delete" names nothing in particular.
 */
function redrawn(read: Read, node: Node, latest: Read): Node | undefined {
  const label = node.label.trim();
  if (label.length < 12 || !label.includes(' ') || !read.complete || !latest.complete) return;
  const named = (r: Read) => [...r.nodes.values()].filter(n => n.role === node.role && n.label === node.label);
  const [twin, ...more] = named(latest);
  if (!twin || more.length || named(read).length !== 1) return;
  return state(twin) === state(node) && trail(latest, twin) === trail(read, node) ? twin : undefined;
}

function matchesReadApp(read: Read, appName: string): boolean {
  const norm = normalizeAppId(appName);
  return normalizeAppId(read.app.id) === norm || normalizeAppId(read.app.name) === norm;
}

const BARE_CHROME_BUTTON_RE = /^(?:close|minimize|zoom|full\s*screen|maximize|restore)(?:\s+button)?|this button also has an action to zoom the window$/i;

/**
 * True when a window's AX tree exposes no real in-window controls or content (only the window root,
 * titlebar chrome buttons, window title text, and/or the app's native menubar) — e.g. GTK3/Quartz,
 * SDL, Canvas, or custom-rendered windows where an agent needs a calibrated screenshot to act.
 */
export function isBareWindowTree(tree: Tree): boolean {
  if (tree.traversalComplete === false) return false;
  if (!tree.bounds || tree.bounds.width < 160 || tree.bounds.height < 80) return false;
  const title = (tree.title ?? '').trim();
  return tree.nodes.every(node => {
    const role = (node.role ?? '').trim().toLowerCase();
    if (node.depth === 0 && (role.includes('window') || ['frame', 'dialog', 'panel'].includes(role))) return true;
    if (['axmenubar', 'axmenubaritem', 'axmenu', 'axmenuitem', 'menu bar', 'menu item', 'check menu item', 'radio menu item', 'menu_bar', 'menubar', 'menu_item', 'menuitem'].includes(role)) return true;
    const label = (node.label ?? '').trim();
    if (['axbutton', 'button', 'push_button'].includes(role)) return !label || BARE_CHROME_BUTTON_RE.test(label);
    const text = label || (node.value ?? '').trim();
    return ['axstatictext', 'static_text', 'text'].includes(role) && (!text || text === title);
  });
}

function geometry(tree: Tree, previous?: Read) {
  const { bounds, scaleX, scaleY, imageWidth, imageHeight } = tree;
  const origin = previous?.calibratedOriginBounds ?? previous?.bounds;
  const prior = boundsWithinTolerance(origin, bounds) ? previous : undefined;
  const nativeScaleX = scaleX ?? prior?.nativeScaleX ?? prior?.scaleX;
  const nativeScaleY = scaleY ?? prior?.nativeScaleY ?? prior?.scaleY;
  const sameScale = (value?: number, old?: number) => value === undefined || (old !== undefined && Math.abs(value - old) < 0.01);
  const inherit = imageWidth === undefined && imageHeight === undefined && prior && windowGeometry(prior)
    && sameScale(scaleX, prior.nativeScaleX ?? prior.scaleX) && sameScale(scaleY, prior.nativeScaleY ?? prior.scaleY);
  return {
    bounds, nativeScaleX, nativeScaleY,
    calibratedOriginBounds: inherit ? origin : imageWidth !== undefined && imageHeight !== undefined ? bounds : undefined,
    scaleX: inherit ? prior.scaleX : scaleX, scaleY: inherit ? prior.scaleY : scaleY,
    imageWidth: inherit ? prior.imageWidth : imageWidth, imageHeight: inherit ? prior.imageHeight : imageHeight,
  };
}

export class ObservationHistory {
  readonly #reads = new Map<string, Read>();
  readonly #emittedReads = new WeakSet<Read>();
  readonly #emittedBaselines = new Set<string>();
  readonly #guidedApps = new Set<string>();
  readonly #used = new WeakMap<Read, number>();
  #order = 0;
  #seq = 0;
  readonly #scrub: (value: string) => string;

  constructor(scrub: (value: string) => string) {
    this.#scrub = scrub;
  }

  resolve(rawRef: string | undefined, preferredApp?: string, preferredWindowId?: WindowId) {
    const m = /^@([0-9a-f]+):(e\d+)$/.exec(rawRef ?? '');
    if (m) {
      const read = this.#reads.get(m[1]!);
      const node = read?.nodes.get(m[2]!);
      if (!read || !node) return undefined;
      return { read, node };
    }
    if (!rawRef || !/^e\d+$/.test(rawRef)) return undefined;
    // eN is a display position. Filtering and list edits can reuse it for another control.
    const reads = [...this.#reads.values()].filter(r => (!preferredApp || matchesReadApp(r, preferredApp)) &&
      (!preferredApp || preferredWindowId === undefined || sameWindowId(r.windowId, preferredWindowId)));
    const read = reads.at(-1), node = read?.nodes.get(rawRef);
    if (!read || !node) return;
    for (const prior of reads) {
      const old = prior.nodes.get(rawRef);
      if (prior.app.id !== read.app.id || (old && (!sameWindowId(prior.windowId, read.windowId) ||
        prior.surface !== read.surface || old.id !== node.id || old.role !== node.role || old.label !== node.label ||
        old.pin?.leaseId !== node.pin?.leaseId || old.pin?.generation !== node.pin?.generation ||
        old.pin?.elementToken !== node.pin?.elementToken))) return;
    }
    return { read, node };
  }

  latest(appId: string, windowId?: WindowId, surface: Surface = 'window'): Read | undefined {
    const norm = normalizeAppId(appId);
    return [...this.#reads.values()].findLast(read => read.surface === surface &&
      normalizeAppId(read.app.id) === norm && (windowId === undefined || sameWindowId(read.windowId, windowId)));
  }

  markUsed(read: Read) {
    if (read.surface !== 'window' || read.windowId === undefined) return;
    const current = this.latest(read.app.id, read.windowId);
    if (current) this.#used.set(current, ++this.#order);
  }

  // Keep ref order intact. A successful action on a prior window changes keyboard intent only.
  keyboardTarget(latest: Read, skip: (id: WindowId) => boolean): Read | undefined {
    let best: Read | undefined;
    for (const read of this.#reads.values()) {
      if (read.surface !== 'window' || read.windowId === undefined || read.app.id !== latest.app.id ||
        read.snapshotPin?.leaseId !== latest.snapshotPin?.leaseId ||
        read.snapshotPin?.generation !== latest.snapshotPin?.generation || skip(read.windowId)) continue;
      if (!best || this.#used.get(read)! > this.#used.get(best)!) best = read;
    }
    return best;
  }

  /**
   * Rebind only within the same live snapshot lineage. A query may omit a matching element, but a full
   * read's omission or a changed identity in any newer read must not rebind through older evidence.
   */
  rebind(read: Read, node: Node, action: Node['verbs'][number]) {
    const { pin } = node;
    if (!read.snapshotPin || !pin) return { read, node };
    const app = normalizeAppId(read.app.id);
    let rebound = { read, node };
    for (const latest of [...this.#reads.values()].reverse()) {
      if (latest === read) return rebound;
      if (latest.surface !== read.surface || normalizeAppId(latest.app.id) !== app ||
        !sameWindowId(latest.windowId, read.windowId)) continue;
      if (
        latest.snapshotPin?.leaseId !== read.snapshotPin.leaseId ||
        latest.snapshotPin.generation !== read.snapshotPin.generation ||
        (read.bounds && latest.bounds && !boundsWithinTolerance(read.bounds, latest.bounds, 1.0))
      )
        break;

      const same = [...latest.nodes.values()].find((n) => n.pin?.elementId === pin.elementId);
      if (!same && latest.outputMode === 'query_projection') continue;
      const kept = same?.pin?.elementToken === pin.elementToken;
      const candidate = kept || action !== 'click' ? same : redrawn(read, node, latest);
      if (
        !candidate?.pin || (!kept && candidate === same) ||
        candidate.role !== node.role ||
        candidate.label !== node.label ||
        ((action === 'type' || action === 'select' || action === 'drag') && candidate.value !== node.value) ||
        Boolean(candidate.secure) !== Boolean(node.secure) ||
        Boolean(candidate.sensitive) !== Boolean(node.sensitive) ||
        (node.label.trim() === '' &&
          node.bounds &&
          candidate.bounds &&
          !boundsWithinTolerance(node.bounds, candidate.bounds, 1.0)) ||
        // Any visible element can be dragged, whether or not it says so.
        !(candidate.verbs.includes(action) || action === 'drag' || (action === 'paste' && candidate.verbs.includes('type')))
      )
        break;

      if (rebound.read === read) rebound = { read: latest, node: candidate };
    }
    return { read, node };
  }

  #baselineKey(appId: string, windowId?: WindowId): string {
    return `${normalizeAppId(appId)}:${readWindowId(windowId) ?? 'default'}`;
  }

  hasEmittedBaseline(appId: string, windowId?: WindowId): boolean {
    if (windowId !== undefined) return this.#emittedBaselines.has(this.#baselineKey(appId, windowId));
    const latest = this.latest(appId);
    return latest !== undefined && this.#emittedBaselines.has(this.#baselineKey(appId, latest.windowId));
  }

  markEmittedBaseline(appId: string, windowId?: WindowId): void {
    const read = this.latest(appId, windowId);
    if (read) this.#emittedReads.add(read);
    this.#emittedBaselines.add(this.#baselineKey(appId, windowId));
  }

  claimGuidance(app: AppInfo): string {
    const key = normalizeAppId(stripPidSuffix(app.id));
    if (this.#guidedApps.has(key)) return '';
    const found = lookupAppGuidance(app);
    if (!found) return '';
    this.#guidedApps.add(key);
    return `\n[App guidance — ${found.app}]\n${found.guidance}`;
  }

  forget(matches: (app: AppInfo) => boolean, windowId?: WindowId) {
    for (const [id, read] of this.#reads) {
      if (matches(read.app) && (windowId === undefined || sameWindowId(windowId, read.windowId))) {
        this.#reads.delete(id);
        this.#emittedBaselines.delete(this.#baselineKey(read.app.id, read.windowId));
        if (windowId === undefined) this.#guidedApps.delete(normalizeAppId(stripPidSuffix(read.app.id)));
      }
    }
  }

  record(app: AppInfo, tree: Tree, surface: Surface = 'window', recovery?: { read?: Read; node?: Node; step: Step }) {
    const id = String(++this.#seq);
    const nodes = new Map<string, Node>(tree.nodes.map((node, index) => [`e${index + 1}`, node]));
    const { leaseId, snapshotId, generation, windowId, outputMode } = tree;
    const snapshotPin = leaseId && snapshotId ? { leaseId, snapshotId, generation } : undefined;
    const last = surface === 'window' ? this.latest(app.id, windowId) : undefined;
    const prior = last && sameWindowId(last.windowId, windowId) && last.snapshotPin?.leaseId === snapshotPin?.leaseId
      && last.snapshotPin?.generation === snapshotPin?.generation ? last : undefined;
    const partial = !tree.bounds || tree.traversalComplete === false || outputMode === 'query_projection'
      || outputMode === 'diff' || outputMode === 'unchanged';
    const bare = surface === 'window' && windowId !== undefined && (partial ? !!prior?.bare : isBareWindowTree(tree));
    const complete = tree.traversalComplete === true && !tree.truncated && tree.rootKind !== 'menu' &&
      (outputMode === undefined || outputMode === 'full' || outputMode === 'full_fallback') &&
      (tree.shownNodes ?? nodes.size) === nodes.size && (tree.totalNodes ?? nodes.size) === nodes.size;
    // An error may have exposed only a subset of this tree. The next visible
    // read must re-establish its own baseline, even if the helper sees no diff.
    if (recovery) this.#emittedBaselines.delete(this.#baselineKey(app.id, windowId));
    const target = recovery?.node;
    const previous = complete && prior?.complete && recovery?.read === prior && target && surface === 'window'
      ? { nodes: this.#emittedReads.has(prior) ? prior.nodes : undefined, target, verb: recovery.step.verb }
      : undefined;
    const result = renderTree(id, app, surface, tree, nodes, this.#scrub, previous);
    this.#reads.set(id, { app, surface, nodes, snapshotPin, windowId, outputMode, bare, ...geometry(tree, prior),
      complete: complete && !result.details.truncated });
    this.#used.set(this.#reads.get(id)!, ++this.#order);
    this.#trim(normalizeAppId(app.id), windowId);
    return result;
  }

  #trim(appId: string, windowId?: WindowId) {
    if (this.#reads.size <= 64) return;
    let windowCount = 0;
    let appCount = 0;
    const apps = new Set<string>();
    let superseded: string | undefined;
    for (const [id, read] of [...this.#reads].reverse()) {
      const key = normalizeAppId(read.app.id);
      if (key === appId) {
        const sameWindow = sameWindowId(read.windowId, windowId);
        if (sameWindow) windowCount++;
        if (appCount >= 80 || (sameWindow && windowCount > 64)) {
          this.#reads.delete(id);
          continue;
        }
        appCount++;
      }
      if (apps.has(key)) superseded = id;
      apps.add(key);
    }
    if (this.#reads.size > 96) this.#reads.delete(superseded ?? this.#reads.keys().next().value!);
  }
}
