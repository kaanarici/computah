import type { AppInfo, Node, Rect, SnapshotPin, Step, Surface, Tree } from './driver.ts';
import { lookupAppGuidance } from './app-guidance.ts';
import { stripPidSuffix } from './apps.ts';
import { normalizeAppId } from './policy.ts';
import { readWindowId, type WindowId } from './protocol.ts';
import { renderTree } from './render.ts';

export type Read = {
  readonly app: AppInfo;
  readonly bare: boolean;
  readonly surface: Surface;
  readonly nodes: ReadonlyMap<string, Node>;
  readonly snapshotPin?: SnapshotPin;
  readonly nativeScaleX?: number;
  readonly nativeScaleY?: number;
  /** Bounds of the read that first set this calibration; inherited calibration never drifts past them. */
  readonly calibratedOriginBounds?: Rect;
} & Pick<Tree, 'pid' | 'bounds' | 'scaleX' | 'scaleY' | 'imageWidth' | 'imageHeight' | 'windowId' | 'outputMode'>;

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
  readonly #emittedBaselines = new Set<string>();
  readonly #guidedApps = new Set<string>();
  #seq = 0;
  readonly #scrub: (value: string) => string;

  constructor(scrub: (value: string) => string) {
    this.#scrub = scrub;
  }

  resolve(
    rawRef: string | undefined,
    preferredApp?: string,
    preferredWindowId?: WindowId,
  ) {
    const m = /^@([0-9a-f]+):(e\d+)$/.exec(rawRef ?? '');
    if (m) {
      const read = this.#reads.get(m[1]!);
      const node = read?.nodes.get(m[2]!);
      if (!read || !node) return undefined;
      return { read, node };
    }
    if (!/^e\d+$/.test(rawRef ?? '')) return undefined;
    const bareId = rawRef!;
    const candidates = [...this.#reads.values()].filter(read => !preferredApp || matchesReadApp(read, preferredApp));
    if (!preferredApp && new Set(candidates.map(r => normalizeAppId(r.app.id))).size !== 1) return;
    const resolved = (read?: Read) => read && { read, node: read.nodes.get(bareId)! };
    if (preferredApp && preferredWindowId !== undefined) {
      const hit = candidates.findLast(read => sameWindowId(read.windowId, preferredWindowId) && read.nodes.has(bareId));
      if (hit) return resolved(hit);
    }
    const windows = new Map<string, { latest: Read; full?: Read }>();
    for (const read of candidates) {
      const key = `${normalizeAppId(read.app.id)}:${readWindowId(read.windowId) ?? 'default'}`;
      const full = read.outputMode === 'query_projection' ? windows.get(key)?.full : read;
      windows.set(key, { latest: read, full });
    }
    let match: Read | undefined;
    for (const { latest, full } of windows.values()) {
      const candidate = latest.nodes.has(bareId) ? latest : full;
      if (!candidate?.nodes.has(bareId)) continue;
      if (match) return;
      match = candidate;
    }
    return resolved(match ?? (windows.size === 1 ? candidates.findLast(read => read.nodes.has(bareId)) : undefined));
  }

  latest(
    appId: string,
    windowId?: WindowId,
  ): Read | undefined {
    const norm = normalizeAppId(appId);
    return [...this.#reads.values()].findLast(read => read.surface === 'window' &&
      normalizeAppId(read.app.id) === norm && (windowId === undefined || sameWindowId(read.windowId, windowId)));
  }

  /**
   * Rebind only within the same live snapshot lineage. A query may omit a matching element, but a full
   * read's omission or a changed identity in any newer read must not rebind through older evidence.
   */
  rebind(read: Read, node: Node, action: Step['verb']) {
    const { pin } = node;
    if (!read.snapshotPin || !pin) return { read, node };
    const app = normalizeAppId(read.app.id);
    for (const latest of [...this.#reads.values()].reverse()) {
      if (latest === read) break;
      if (
        latest.surface !== read.surface ||
        normalizeAppId(latest.app.id) !== app ||
        !sameWindowId(latest.windowId, read.windowId)
      )
        continue;
      if (
        latest.snapshotPin?.leaseId !== read.snapshotPin.leaseId ||
        latest.snapshotPin.generation !== read.snapshotPin.generation ||
        (read.bounds && latest.bounds && !boundsWithinTolerance(read.bounds, latest.bounds, 1.0))
      )
        break;

      const candidate = [...latest.nodes.values()].find((n) => n.pin?.elementId === pin.elementId);
      if (!candidate && latest.outputMode === 'query_projection') continue;
      if (
        candidate?.pin?.elementToken !== pin.elementToken ||
        candidate.role !== node.role ||
        candidate.label !== node.label ||
        ((action === 'type' || action === 'select' || action === 'drag') && candidate.value !== node.value) ||
        Boolean(candidate.secure) !== Boolean(node.secure) ||
        Boolean(candidate.sensitive) !== Boolean(node.sensitive) ||
        (node.label.trim() === '' &&
          node.bounds &&
          candidate.bounds &&
          !boundsWithinTolerance(node.bounds, candidate.bounds, 1.0)) ||
        !(candidate.verbs.includes(action) || (action === 'paste' && candidate.verbs.includes('type')))
      )
        break;

      return { read: latest, node: candidate };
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

  record(app: AppInfo, tree: Tree, surface: Surface = 'window') {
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
    const read = { app, pid: tree.pid, surface, nodes, snapshotPin, windowId, outputMode, bare, ...geometry(tree, prior) };
    this.#reads.set(id, read);
    this.#trim(normalizeAppId(app.id), windowId);
    return renderTree(id, app, surface, tree, nodes, this.#scrub);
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
