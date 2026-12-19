import { isJsonObject, type Json } from '../../contracts/json.ts';
import {
  DriverError,
  type AppInfo,
  type AppWindow,
  type DisplayInfo,
  type ElementPin,
  type Node,
  type OcrBox,
  type Permissions,
  type Point,
  type Rect,
  type Shot,
  type SnapshotPin,
  type Step,
  type Tree,
  type TreeOutputMode,
  type Verb,
} from './driver.ts';
import { combineKeyChord } from './policy.ts';
import { readWindowId, type Permission } from './protocol.ts';
import { VERBS } from './schema.ts';

type CachedElementRef = Pick<ElementPin, 'elementId' | 'elementToken'>;

type JsonObject = { readonly [key: string]: Json | undefined };

export const asJsonObject = (value: Json | undefined): JsonObject | undefined => (isJsonObject(value) ? value : undefined);
const nonEmptyString = (value: Json | undefined): string | undefined =>
  typeof value === 'string' && value.length > 0 ? value : undefined;
const trimmedString = (value: Json | undefined): string | undefined =>
  typeof value === 'string' && value.trim().length > 0 ? value.trim() : undefined;
const validCount = (value: Json | undefined): value is number =>
  typeof value === 'number' && Number.isSafeInteger(value) && value >= 0;

const VALID_VERBS: ReadonlySet<string> = new Set<Verb>(VERBS);
const VALID_OUTPUT_MODES: ReadonlySet<string> = new Set<TreeOutputMode>([
  'full',
  'diff',
  'unchanged',
  'full_fallback',
  'query_projection',
]);

const isOutputMode = (value: Json | undefined): value is TreeOutputMode =>
  typeof value === 'string' && VALID_OUTPUT_MODES.has(value);

function parseRect(raw: Json | undefined): Rect | undefined {
  const obj = asJsonObject(raw);
  if (
    !obj ||
    typeof obj.x !== 'number' ||
    typeof obj.y !== 'number' ||
    typeof obj.width !== 'number' ||
    typeof obj.height !== 'number'
  ) {
    return undefined;
  }
  return { x: obj.x, y: obj.y, width: obj.width, height: obj.height };
}

function mapDefined<T, U>(items: readonly T[], fn: (item: T) => U | undefined): U[] {
  const out: U[] = [];
  for (const item of items) {
    const value = fn(item);
    if (value !== undefined) out.push(value);
  }
  return out;
}

function parseHelperOcr(raw: Json | undefined): readonly OcrBox[] | undefined {
  if (!Array.isArray(raw)) return undefined;
  const out = mapDefined(raw, (item): OcrBox | undefined => {
    const obj = asJsonObject(item);
    const rect = parseRect(item);
    return obj && rect && typeof obj.text === 'string' && typeof obj.cx === 'number' && typeof obj.cy === 'number'
      ? { text: obj.text, ...rect, cx: obj.cx, cy: obj.cy }
      : undefined;
  });
  return out.length > 0 ? out : undefined;
}

function parseStringList(raw: Json | undefined): readonly string[] | undefined {
  if (!Array.isArray(raw)) return undefined;
  const out = raw.filter((v): v is string => typeof v === 'string' && v.length > 0);
  return out.length > 0 ? out : undefined;
}

const parseVerbList = (raw: Json | undefined): readonly Verb[] | undefined =>
  Array.isArray(raw) ? raw.filter((v): v is Verb => typeof v === 'string' && VALID_VERBS.has(v)) : undefined;

export function parseHelperApps(raw: Json): readonly AppInfo[] {
  if (!Array.isArray(raw)) return [];
  return mapDefined(raw, (item): AppInfo | undefined => {
    const entry = asJsonObject(item);
    const id = nonEmptyString(entry?.app_id);
    if (!entry || !id || typeof entry.name !== 'string') return undefined;
    return {
      id,
      name: entry.name,
      signer: typeof entry.code_identity === 'string' ? entry.code_identity : 'unverified',
      running: typeof entry.pid === 'number',
    };
  });
}

function defaultVerbsForRole(role: string, secure: boolean): readonly Verb[] {
  const r = role.toLowerCase();
  if (r.includes('textfield') || r.includes('textarea') || r.includes('searchfield') || r.includes('edit')) {
    return secure ? ['click'] : ['click', 'type', 'press'];
  }
  if (r.includes('checkbox') || r.includes('switch') || r.includes('radio')) return ['click', 'check'];
  if (r.includes('scroll')) return ['scroll'];
  if (r.includes('disclosure') || r.includes('outline') || r.includes('row')) return ['click', 'expand', 'collapse'];
  return ['click'];
}

export function parseDisplay(raw: Json | undefined): DisplayInfo | undefined {
  const obj = asJsonObject(raw);
  const id = typeof obj?.display_id === 'number' && Number.isSafeInteger(obj.display_id) ? obj.display_id : undefined;
  const bounds = parseRect(obj?.bounds);
  if (id === undefined || !bounds) return undefined;
  const visibleBounds = parseRect(obj?.visible_bounds) ?? bounds;
  const scale = typeof obj?.scale === 'number' && Number.isFinite(obj.scale) && obj.scale > 0 ? obj.scale : 1;
  return { id, bounds, visibleBounds, scale, isMain: obj?.is_main === true };
}

export function parseHelperDisplays(raw: Json): readonly DisplayInfo[] {
  if (!Array.isArray(raw)) throw new DriverError({ message: 'The helper did not return a display list.' });
  return mapDefined(raw, parseDisplay);
}

export function parseHelperWindows(raw: Json): readonly AppWindow[] {
  if (!Array.isArray(raw)) throw new DriverError({ message: 'The helper did not return a window list.' });
  return mapDefined(raw, (entry): AppWindow | undefined => {
    const win = asJsonObject(entry);
    const id = readWindowId(win?.window_id);
    if (!win || win.selectable !== true || id === undefined || typeof win.title !== 'string') return undefined;
    const bounds = parseRect(win.bounds);
    return {
      id,
      title: win.title,
      ...(bounds ? { bounds } : {}),
      focused: win.focused === true,
      minimized: win.minimized === true,
      ...(win.off_space === true ? { offSpace: true } : {}),
    };
  });
}

function parseElement(raw: Json, pinBase: SnapshotPin | undefined): Node | undefined {
  const entry = asJsonObject(raw);
  if (!entry || typeof entry.element_id !== 'number' || typeof entry.role !== 'string') return undefined;
  const secure = entry.secure === true;
  const sensitive = entry.sensitive === true;
  const flags = parseStringList(entry.flags);
  const secondaryActions = parseStringList(entry.secondary_actions);
  const bounds = parseRect(entry.bounds);
  const shortcut = nonEmptyString(entry.shortcut);
  const pin: ElementPin | undefined =
    pinBase && typeof entry.element_token === 'string'
      ? { ...pinBase, elementId: entry.element_id, elementToken: entry.element_token }
      : undefined;
  return {
    id: String(entry.element_id),
    role: entry.role,
    label: typeof entry.label === 'string' ? entry.label : '',
    depth: typeof entry.depth === 'number' ? entry.depth : 0,
    verbs: parseVerbList(entry.verbs) ?? defaultVerbsForRole(entry.role, secure),
    ...(secure ? { secure: true } : {}),
    ...(sensitive ? { sensitive: true } : {}),
    ...(!secure && !sensitive && typeof entry.value === 'string' ? { value: entry.value } : {}),
    ...(shortcut !== undefined ? { shortcut } : {}),
    ...(flags !== undefined ? { flags } : {}),
    ...(bounds !== undefined ? { bounds } : {}),
    ...(secondaryActions !== undefined ? { secondaryActions } : {}),
    ...(pin !== undefined ? { pin } : {}),
  };
}

export function parseHelperTree(raw: Json): Tree {
  const obj = asJsonObject(raw);
  const snapshotId = nonEmptyString(obj?.snapshot_id);
  const leaseId = nonEmptyString(obj?.lease_id);
  const generation = typeof obj?.generation === 'number' ? obj.generation : undefined;
  const pinBase: SnapshotPin | undefined =
    leaseId !== undefined && snapshotId !== undefined
      ? { leaseId, snapshotId, ...(generation !== undefined ? { generation } : {}) }
      : undefined;
  const windowId = readWindowId(obj?.window_id);
  const incompleteReason = nonEmptyString(obj?.incomplete_reason);
  const bounds = parseRect(obj?.bounds);
  const captureBackend =
    trimmedString(obj?.capture_backend) ?? trimmedString(asJsonObject(obj?.screenshot)?.capture_backend);
  const ocr = parseHelperOcr(obj?.ocr);
  const screenshotRegion = parseRect(obj?.screenshot_region);
  const nodes = Array.isArray(obj?.elements) ? mapDefined(obj.elements, (item) => parseElement(item, pinBase)) : [];

  return {
    ...(validCount(obj?.pid) && obj.pid > 0 ? { pid: obj.pid } : {}),
    title: typeof obj?.title === 'string' ? obj.title : '',
    nodes,
    ...(windowId !== undefined ? { windowId } : {}),
    ...(typeof obj?.traversal_complete === 'boolean' ? { traversalComplete: obj.traversal_complete } : {}),
    ...(incompleteReason !== undefined ? { incompleteReason } : {}),
    ...(typeof obj?.truncated === 'boolean' ? { truncated: obj.truncated } : {}),
    ...(validCount(obj?.shown_nodes) ? { shownNodes: obj.shown_nodes } : {}),
    ...(validCount(obj?.total_nodes) ? { totalNodes: obj.total_nodes } : {}),
    ...(bounds !== undefined ? { bounds } : {}),
    ...(typeof obj?.scale_x === 'number' ? { scaleX: obj.scale_x } : {}),
    ...(typeof obj?.scale_y === 'number' ? { scaleY: obj.scale_y } : {}),
    ...(typeof obj?.image_width === 'number' ? { imageWidth: obj.image_width } : {}),
    ...(typeof obj?.image_height === 'number' ? { imageHeight: obj.image_height } : {}),
    ...(snapshotId !== undefined ? { snapshotId } : {}),
    ...(leaseId !== undefined ? { leaseId } : {}),
    ...(generation !== undefined ? { generation } : {}),
    ...(isOutputMode(obj?.output_mode) ? { outputMode: obj.output_mode } : {}),
    ...(obj?.root === 'menu' ? { rootKind: 'menu' as const } : {}),
    ...(typeof obj?.tree_markdown === 'string' ? { treeMarkdown: obj.tree_markdown } : {}),
    ...(captureBackend !== undefined ? { captureBackend } : {}),
    ...(ocr !== undefined ? { ocr } : {}),
    ...(screenshotRegion !== undefined ? { screenshotRegion } : {}),
  };
}

export function parseHelperShot(raw: Json | undefined): Shot {
  const obj = asJsonObject(raw);
  if (!obj || typeof obj.width !== 'number' || typeof obj.height !== 'number') {
    throw new DriverError({ message: 'Helper screenshot did not return valid image dimensions.' });
  }
  if (typeof obj.data_url !== 'string') {
    throw new DriverError({ message: 'Helper screenshot did not return valid image data.' });
  }
  const match = /^data:(image\/(?:png|jpeg));base64,([A-Za-z0-9+/=]+)$/.exec(obj.data_url.trim());
  if (!match) {
    throw new DriverError({ message: 'Helper screenshot returned an unsupported image data URL.' });
  }
  const captureBackend = trimmedString(obj.capture_backend);
  return {
    data: match[2]!,
    mimeType: match[1] === 'image/png' ? 'image/png' : 'image/jpeg',
    width: obj.width,
    height: obj.height,
    ...(captureBackend !== undefined ? { captureBackend } : {}),
  };
}

function wireActionTarget(element: CachedElementRef | undefined, point: Point | undefined): Json {
  if (element) return { kind: 'element', element_id: element.elementId, element_token: element.elementToken };
  if (point) return { kind: 'point', x: point.x, y: point.y };
  throw new DriverError({ code: 'invalid_action', message: 'Action requires a pinned element or coordinate target.' });
}

export function buildActionKind(step: Step, element?: CachedElementRef, secondaryElement?: CachedElementRef): Json {
  const elRef = element ? { element_id: element.elementId, element_token: element.elementToken } : undefined;
  const requireEl = () => {
    if (elRef) return elRef;
    throw new DriverError({ code: 'invalid_action', message: `${step.verb} requires a pinned element target.` });
  };

  switch (step.verb) {
    case 'hover':
      return { action: 'hover', target: wireActionTarget(element, step.point) };
    case 'drag':
      return {
        action: 'drag',
        from: wireActionTarget(element, step.point),
        to: wireActionTarget(secondaryElement, step.toPoint),
      };
    case 'type':
      if (step.mode === 'keys' || !elRef || (step.nodeFlags !== undefined && !step.nodeFlags.includes('settable'))) {
        return {
          action: 'type_text',
          text: step.value ?? '',
          ...(elRef ? { target: elRef } : {}),
          ...(step.newlineMode ? { newline_mode: step.newlineMode } : {}),
        };
      }
      return { action: 'set_value', target: elRef, value: step.value ?? '' };
    case 'paste':
      return { action: 'paste', text: step.value ?? '', ...(elRef ? { target: elRef } : {}) };
    case 'press':
      return {
        action: 'press_key',
        chord: combineKeyChord(step.value ?? '', step.modifiers),
        ...(elRef ? { target: elRef } : {}),
      };
    case 'scroll': {
      const direction =
        step.value === 'up' || step.value === 'down' || step.value === 'left' || step.value === 'right'
          ? step.value
          : 'down';
      const amount = step.amount !== undefined ? Math.max(1, Math.min(20, Math.round(step.amount))) : 3;
      return { action: 'scroll', target: wireActionTarget(element, step.point), direction, amount };
    }
    case 'secondary_action':
      return { action: 'secondary_action', target: requireEl(), action_name: step.actionName ?? step.value ?? '' };
    case 'check':
      return {
        action: 'set_checked',
        target: requireEl(),
        checked: step.value !== 'off' && step.value !== 'false' && step.value !== '0',
      };
    case 'expand':
    case 'collapse':
      return { action: 'set_expanded', target: requireEl(), expanded: step.verb === 'expand' };
    case 'select_text':
      return {
        action: 'select_text',
        target: requireEl(),
        text: step.value ?? '',
        ...(step.prefix !== undefined ? { prefix: step.prefix } : {}),
        ...(step.suffix !== undefined ? { suffix: step.suffix } : {}),
        mode: step.selectionMode ?? 'select',
      };
    case 'set_frame': {
      if (!step.bounds) {
        throw new DriverError({ code: 'invalid_action', message: 'set_frame requires finite bounds { x, y, width, height }.' });
      }
      const { x, y, width, height } = step.bounds;
      return { action: 'window_op', operation: { op: 'set_frame', bounds: { x, y, width, height } } };
    }
    case 'select':
      if (elRef) {
        return !step.value && step.nodeSecondaryActions?.includes('AXPick')
          ? { action: 'secondary_action', target: elRef, action_name: 'AXPick' }
          : { action: 'select_option', target: elRef, value: step.value ?? '' };
      }
      break;
    case 'click':
      break;
  }

  return {
    action: 'click',
    target: wireActionTarget(element, step.point),
    button: step.button ?? 'left',
    click_count: step.clicks ?? 1,
    ...(step.modifiers && step.modifiers.length > 0 ? { modifiers: [...step.modifiers] } : {}),
  };
}

const mapPermission = (value: Json | undefined): Permission =>
  typeof value === 'boolean' ? (value ? 'granted' : 'missing') : 'not-checked';

export function parseHelperPermissions(raw: Json): Permissions {
  const obj = asJsonObject(raw);
  const perms = asJsonObject(obj?.permissions) ?? obj;
  return {
    accessibility: mapPermission(perms?.accessibility_trusted),
    screen: mapPermission(perms?.screen_recording_trusted),
  };
}

export function pinnedActParams(step: Step) {
  const actionPin = step.pin ?? step.toPin ?? step.snapshotPin;
  if (!actionPin) {
    throw new DriverError({ code: 'stale_snapshot', message: 'Action has no pinned read snapshot; read the app before acting.' });
  }
  const matchesActionPin = (pin: SnapshotPin) =>
    pin.leaseId === actionPin.leaseId &&
    pin.snapshotId === actionPin.snapshotId &&
    (pin.generation === undefined || actionPin.generation === undefined || pin.generation === actionPin.generation);
  if (step.snapshotPin && !matchesActionPin(step.snapshotPin)) {
    throw new DriverError({ code: 'stale_snapshot', message: 'Action target and snapshot pins come from different reads; read the app again.' });
  }
  if (step.toPin && !matchesActionPin(step.toPin)) {
    throw new DriverError({ code: 'stale_snapshot', message: 'Drag source and destination refs must come from the same read snapshot.' });
  }
  return {
    lease_id: actionPin.leaseId,
    snapshot_id: actionPin.snapshotId,
    ...(actionPin.generation !== undefined ? { generation: actionPin.generation } : {}),
    kind: buildActionKind(step, step.pin, step.toPin),
  };
}
