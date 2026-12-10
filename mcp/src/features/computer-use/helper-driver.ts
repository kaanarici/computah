import { execFile } from 'node:child_process';
import { Effect, Layer } from 'effect';
import type { Json } from '../../contracts/json.ts';
import { childEnv } from '../../domain/child-env.ts';
import {
  Driver,
  DriverError,
  type AppInfo,
  type AppWindow,
  type CallMeta,
  type DisplayInfo,
  type ElementPin,
  type Node,
  type OcrBox,
  type Permissions,
  type Point,
  type Rect,
  type Shot,
  type Step,
  type Surface,
  type Tree,
  type TreeOutputMode,
  type Verb,
} from './driver.ts';
import { combineKeyChord, normalizeAppId } from './policy.ts';
import { readWindowId } from './protocol.ts';
import type { ActiveLease, CachedElementRef, HelperSupervisor, LeaseOptions } from './supervisor.ts';

type JsonObject = { readonly [key: string]: Json };

function asJsonObject(value: Json | undefined): JsonObject | undefined {
  return value !== null && typeof value === 'object' && !Array.isArray(value) ? (value as JsonObject) : undefined;
}

const VALID_VERBS = new Set<string>([
  'click',
  'hover',
  'drag',
  'type',
  'paste',
  'press',
  'select',
  'select_text',
  'check',
  'scroll',
  'secondary_action',
  'expand',
  'collapse',
  'set_frame',
]);
const VALID_OUTPUT_MODES = new Set<string>(['full', 'diff', 'unchanged', 'full_fallback', 'query_projection']);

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

function parseHelperOcr(raw: Json | undefined): readonly OcrBox[] | undefined {
  if (!Array.isArray(raw) || raw.length === 0) return undefined;
  const out: OcrBox[] = [];
  for (const item of raw) {
    const obj = asJsonObject(item);
    if (
      !obj ||
      typeof obj.text !== 'string' ||
      typeof obj.x !== 'number' ||
      typeof obj.y !== 'number' ||
      typeof obj.width !== 'number' ||
      typeof obj.height !== 'number' ||
      typeof obj.cx !== 'number' ||
      typeof obj.cy !== 'number'
    ) {
      continue;
    }
    out.push({
      text: obj.text,
      x: obj.x,
      y: obj.y,
      width: obj.width,
      height: obj.height,
      cx: obj.cx,
      cy: obj.cy,
    });
  }
  return out.length > 0 ? out : undefined;
}

function parseStringList(raw: Json | undefined): readonly string[] | undefined {
  if (!Array.isArray(raw)) return undefined;
  const out = raw.filter((v): v is string => typeof v === 'string' && v.length > 0);
  return out.length > 0 ? out : undefined;
}

function parseVerbList(raw: Json | undefined): readonly Verb[] | undefined {
  if (!Array.isArray(raw)) return undefined;
  const verbs: Verb[] = [];
  for (const v of raw) {
    if (typeof v === 'string' && VALID_VERBS.has(v)) verbs.push(v as Verb);
  }
  return verbs;
}

export function parseHelperApps(raw: Json): readonly AppInfo[] {
  const obj = asJsonObject(raw);
  const list = Array.isArray(raw) ? raw : Array.isArray(obj?.apps) ? obj.apps : [];
  const out: AppInfo[] = [];
  for (const item of list) {
    const entry = asJsonObject(item);
    const id = typeof entry?.app_id === 'string' ? entry.app_id : typeof entry?.id === 'string' ? entry.id : undefined;
    if (!entry || !id || typeof entry.name !== 'string') continue;
    const signer =
      typeof entry.code_identity === 'string'
        ? entry.code_identity
        : typeof entry.signer === 'string'
          ? entry.signer
          : 'unverified';
    const running = typeof entry.running === 'boolean' ? entry.running : typeof entry.pid === 'number';
    out.push({ id, name: entry.name, signer, running });
  }
  return out;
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

function readCaptureBackend(obj: JsonObject | undefined): string | undefined {
  if (!obj) return undefined;
  const direct = obj.capture_backend;
  if (typeof direct === 'string' && direct.trim().length > 0) return direct.trim();
  const shot = asJsonObject(obj.screenshot);
  const nested = shot?.capture_backend;
  return typeof nested === 'string' && nested.trim().length > 0 ? nested.trim() : undefined;
}

export function parseHelperDisplays(raw: Json): readonly DisplayInfo[] {
  if (!Array.isArray(raw)) throw new DriverError({ message: 'The helper did not return a display list.' });
  return raw.flatMap((entry) => {
    const obj = asJsonObject(entry);
    const id = typeof obj?.display_id === 'number' && Number.isSafeInteger(obj.display_id) ? obj.display_id : undefined;
    const bounds = parseRect(obj?.bounds);
    const visibleBounds = parseRect(obj?.visible_bounds) ?? bounds;
    const scale = typeof obj?.scale === 'number' && Number.isFinite(obj.scale) && obj.scale > 0 ? obj.scale : 1;
    return id !== undefined && bounds && visibleBounds
      ? [{ id, bounds, visibleBounds, scale, isMain: obj?.is_main === true }]
      : [];
  });
}

export function parseHelperWindows(raw: Json): readonly AppWindow[] {
  if (!Array.isArray(raw)) throw new DriverError({ message: 'The helper did not return a window list.' });
  return raw.flatMap((entry) => {
    const win = asJsonObject(entry);
    const id = readWindowId(win?.window_id);
    const bounds = parseRect(win?.bounds);
    return win?.selectable === true && id !== undefined && typeof win.title === 'string'
      ? [
          {
            id,
            title: win.title,
            ...(bounds ? { bounds } : {}),
            focused: win.focused === true,
            minimized: win.minimized === true,
            ...(win.off_space === true ? { offSpace: true } : {}),
          },
        ]
      : [];
  });
}

function parseHelperTree(raw: Json): Tree {
  const obj = asJsonObject(raw);
  const title = typeof obj?.title === 'string' ? obj.title : '';
  const captureBackend = readCaptureBackend(obj);
  const snapshotId = typeof obj?.snapshot_id === 'string' && obj.snapshot_id.length > 0 ? obj.snapshot_id : undefined;
  const leaseId = typeof obj?.lease_id === 'string' && obj.lease_id.length > 0 ? obj.lease_id : undefined;
  const generation = typeof obj?.generation === 'number' ? obj.generation : undefined;
  const rawMode =
    typeof obj?.output_mode === 'string' && VALID_OUTPUT_MODES.has(obj.output_mode) ? obj.output_mode : undefined;
  const outputMode = rawMode as TreeOutputMode | undefined;
  const treeMarkdown = typeof obj?.tree_markdown === 'string' ? obj.tree_markdown : undefined;
  const bounds = parseRect(obj?.bounds);
  const windowId = readWindowId(obj?.window_id);
  const ocr = parseHelperOcr(obj?.ocr);
  const screenshotRegion = parseRect(obj?.screenshot_region);
  const metaFields = {
    ...(windowId !== undefined ? { windowId } : {}),
    ...(typeof obj?.traversal_complete === 'boolean' ? { traversalComplete: obj.traversal_complete } : {}),
    ...(typeof obj?.incomplete_reason === 'string' && obj.incomplete_reason.length > 0
      ? { incompleteReason: obj.incomplete_reason }
      : {}),
    ...(typeof obj?.truncated === 'boolean' ? { truncated: obj.truncated } : {}),
    ...(typeof obj?.shown_nodes === 'number' && Number.isSafeInteger(obj.shown_nodes) && obj.shown_nodes >= 0
      ? { shownNodes: obj.shown_nodes }
      : {}),
    ...(bounds !== undefined ? { bounds } : {}),
    ...(typeof obj?.scale_x === 'number' ? { scaleX: obj.scale_x } : {}),
    ...(typeof obj?.scale_y === 'number' ? { scaleY: obj.scale_y } : {}),
    ...(typeof obj?.image_width === 'number' ? { imageWidth: obj.image_width } : {}),
    ...(typeof obj?.image_height === 'number' ? { imageHeight: obj.image_height } : {}),
    ...(snapshotId !== undefined ? { snapshotId } : {}),
    ...(leaseId !== undefined ? { leaseId } : {}),
    ...(generation !== undefined ? { generation } : {}),
    ...(outputMode !== undefined ? { outputMode } : {}),
    ...(treeMarkdown !== undefined ? { treeMarkdown } : {}),
    ...(captureBackend !== undefined ? { captureBackend } : {}),
    ...(ocr !== undefined ? { ocr } : {}),
    ...(screenshotRegion !== undefined ? { screenshotRegion } : {}),
  };
  const nodes: Node[] = [];
  if (Array.isArray(obj?.elements)) {
    for (const item of obj.elements) {
      const entry = asJsonObject(item);
      if (!entry || typeof entry.element_id !== 'number' || typeof entry.role !== 'string') continue;
      const secure = entry.secure === true;
      const sensitive = entry.sensitive === true;
      const explicitVerbs = parseVerbList(entry.verbs);
      const flags = parseStringList(entry.flags);
      const secondaryActions = parseStringList(entry.secondary_actions);
      const elBounds = parseRect(entry.bounds);
      const pin: ElementPin | undefined =
        leaseId !== undefined && snapshotId !== undefined && typeof entry.element_token === 'string'
          ? {
              leaseId,
              snapshotId,
              ...(generation !== undefined ? { generation } : {}),
              elementId: entry.element_id,
              elementToken: entry.element_token,
            }
          : undefined;
      nodes.push({
        id: String(entry.element_id),
        role: entry.role,
        label: typeof entry.label === 'string' ? entry.label : '',
        depth: typeof entry.depth === 'number' ? entry.depth : 0,
        verbs: explicitVerbs !== undefined ? explicitVerbs : defaultVerbsForRole(entry.role, secure),
        ...(secure ? { secure: true } : {}),
        ...(sensitive ? { sensitive: true } : {}),
        ...(!secure && !sensitive && typeof entry.value === 'string' ? { value: entry.value } : {}),
        ...(typeof entry.shortcut === 'string' && entry.shortcut.length > 0 ? { shortcut: entry.shortcut } : {}),
        ...(flags !== undefined ? { flags } : {}),
        ...(elBounds !== undefined ? { bounds: elBounds } : {}),
        ...(secondaryActions !== undefined ? { secondaryActions } : {}),
        ...(pin !== undefined ? { pin } : {}),
      });
    }
    return { title, nodes, ...metaFields };
  }
  if (Array.isArray(obj?.nodes)) {
    for (const item of obj.nodes) {
      const entry = asJsonObject(item);
      if (!entry || typeof entry.id !== 'string' || typeof entry.role !== 'string') continue;
      const verbs = parseVerbList(entry.verbs) ?? [];
      const flags = parseStringList(entry.flags);
      const secondaryActions = parseStringList(entry.secondary_actions);
      nodes.push({
        id: entry.id,
        role: entry.role,
        label: typeof entry.label === 'string' ? entry.label : '',
        depth: typeof entry.depth === 'number' ? entry.depth : 0,
        verbs,
        ...(entry.secure === true ? { secure: true } : typeof entry.value === 'string' ? { value: entry.value } : {}),
        ...(flags !== undefined ? { flags } : {}),
        ...(secondaryActions !== undefined ? { secondaryActions } : {}),
      });
    }
  }
  return { title, nodes, ...metaFields };
}

function parseHelperShot(raw: Json | undefined): Shot {
  const obj = asJsonObject(raw);
  if (!obj || typeof obj.width !== 'number' || typeof obj.height !== 'number') {
    throw new DriverError({ message: 'Helper screenshot did not return valid image dimensions.' });
  }
  const captureBackend = readCaptureBackend(obj);
  const backendField = captureBackend !== undefined ? { captureBackend } : {};
  if (typeof obj.data_url === 'string') {
    const match = /^data:(image\/(?:png|jpeg));base64,([A-Za-z0-9+/=]+)$/.exec(obj.data_url.trim());
    if (!match) {
      throw new DriverError({ message: 'Helper screenshot returned an unsupported image data URL.' });
    }
    const mimeType = match[1] as 'image/png' | 'image/jpeg';
    return { data: match[2]!, mimeType, width: obj.width, height: obj.height, ...backendField };
  }
  if (typeof obj.data === 'string' && obj.data.length > 0) {
    return { data: obj.data, mimeType: 'image/png', width: obj.width, height: obj.height, ...backendField };
  }
  throw new DriverError({ message: 'Helper screenshot did not return valid image data.' });
}

export function snapshotWindowCenter(bounds: Pick<Rect, 'width' | 'height'>, scaleX: number, scaleY: number): Point {
  return { x: bounds.width / (2 * scaleX), y: bounds.height / (2 * scaleY) };
}

function wireActionTarget(element: CachedElementRef | undefined, point: Point | undefined): Json {
  if (element) return { kind: 'element', element_id: element.elementId, element_token: element.elementToken };
  if (point) return { kind: 'point', x: point.x, y: point.y };
  throw new DriverError({ code: 'invalid_action', message: 'Action requires a pinned element or coordinate target.' });
}

export function buildActionKind(step: Step, element?: CachedElementRef, secondaryElement?: CachedElementRef): Json {
  const elRef = element ? { element_id: element.elementId, element_token: element.elementToken } : undefined;
  if (step.verb === 'hover') return { action: 'hover', target: wireActionTarget(element, step.point) };
  if (step.verb === 'drag') {
    return {
      action: 'drag',
      from: wireActionTarget(element, step.point),
      to: wireActionTarget(secondaryElement, step.toPoint),
    };
  }
  if (step.verb === 'type') {
    const useKeys =
      step.mode === 'keys' || !elRef || (step.nodeFlags !== undefined && !step.nodeFlags.includes('settable'));
    if (useKeys) {
      return {
        action: 'type_text',
        text: step.value ?? '',
        ...(elRef ? { target: elRef } : {}),
        ...(step.newlineMode ? { newline_mode: step.newlineMode } : {}),
      };
    }
    return { action: 'set_value', target: elRef, value: step.value ?? '' };
  }
  if (step.verb === 'paste') return { action: 'paste', text: step.value ?? '', ...(elRef ? { target: elRef } : {}) };
  if (step.verb === 'press') {
    return {
      action: 'press_key',
      chord: combineKeyChord(step.value ?? '', step.modifiers),
      ...(elRef ? { target: elRef } : {}),
    };
  }
  if (step.verb === 'scroll') {
    const dir =
      step.value === 'up' || step.value === 'down' || step.value === 'left' || step.value === 'right'
        ? step.value
        : 'down';
    const amount = step.amount !== undefined ? Math.max(1, Math.min(20, Math.round(step.amount))) : 3;
    return { action: 'scroll', target: wireActionTarget(element, step.point), direction: dir, amount };
  }
  if (step.verb === 'secondary_action') {
    if (!elRef) throw new DriverError({ code: 'invalid_action', message: 'secondary_action requires a pinned element target.' });
    return { action: 'secondary_action', target: elRef, action_name: step.actionName ?? step.value ?? '' };
  }
  if (step.verb === 'check') {
    if (!elRef) throw new DriverError({ code: 'invalid_action', message: 'check requires a pinned element target.' });
    const desired = step.value !== 'off' && step.value !== 'false' && step.value !== '0';
    return { action: 'set_checked', target: elRef, checked: desired };
  }
  if (step.verb === 'expand' || step.verb === 'collapse') {
    if (!elRef) throw new DriverError({ code: 'invalid_action', message: `${step.verb} requires a pinned element target.` });
    return { action: 'set_expanded', target: elRef, expanded: step.verb === 'expand' };
  }
  if (step.verb === 'select_text') {
    if (!elRef) throw new DriverError({ code: 'invalid_action', message: 'select_text requires a pinned element target.' });
    return {
      action: 'select_text',
      target: elRef,
      text: step.value ?? '',
      ...(step.prefix !== undefined ? { prefix: step.prefix } : {}),
      ...(step.suffix !== undefined ? { suffix: step.suffix } : {}),
      mode: step.selectionMode ?? 'select',
    };
  }
  if (step.verb === 'set_frame') {
    if (!step.bounds) throw new DriverError({ code: 'invalid_action', message: 'set_frame requires finite bounds { x, y, width, height }.' });
    return {
      action: 'window_op',
      operation: {
        op: 'set_frame',
        bounds: { x: step.bounds.x, y: step.bounds.y, width: step.bounds.width, height: step.bounds.height },
      },
    };
  }
  if (step.verb === 'select' && elRef) {
    if (!step.value && step.nodeSecondaryActions?.includes('AXPick')) {
      return { action: 'secondary_action', target: elRef, action_name: 'AXPick' };
    }
    if (step.value !== undefined && step.value !== '') {
      if (step.nodeFlags?.includes('settable')) return { action: 'set_value', target: elRef, value: step.value };
      return { action: 'select_option', target: elRef, value: step.value };
    }
    if (step.nodeSecondaryActions?.includes('AXShowMenu')) {
      return { action: 'secondary_action', target: elRef, action_name: 'AXShowMenu' };
    }
  }
  return {
    action: 'click',
    target: wireActionTarget(element, step.point),
    button: step.button ?? 'left',
    click_count: step.clicks ?? 1,
    ...(step.modifiers && step.modifiers.length > 0 ? { modifiers: [...step.modifiers] } : {}),
  };
}

export function parseHelperPermissions(raw: Json): Permissions {
  const obj = asJsonObject(raw);
  const perms = asJsonObject(obj?.permissions) ?? obj;
  const mapPerm = (boolVal: Json | undefined, strVal: Json | undefined): Permissions['accessibility'] => {
    if (typeof boolVal === 'boolean') return boolVal ? 'granted' : 'missing';
    if (strVal === 'granted' || strVal === 'ok' || strVal === 'authorized') return 'granted';
    if (strVal === 'denied' || strVal === 'missing' || strVal === 'revoked') return 'missing';
    if (strVal === 'unsupported' || strVal === 'unavailable') return 'unsupported';
    return 'not-checked';
  };
  return {
    accessibility: mapPerm(perms?.accessibility_trusted, perms?.accessibility),
    screen: mapPerm(perms?.screen_recording_trusted, perms?.screenRecording ?? perms?.screen),
  };
}

type Launcher = (file: string, args: readonly string[], timeoutMs?: number) => Promise<void>;
export type HelperDriverOptions = {
  readonly launch?: Launcher;
  readonly sleep?: (ms: number) => Promise<void>;
  readonly now?: () => number;
};

const LAUNCH_WAIT_MS = 15_000;
const LAUNCH_POLL_MS = 250;
const LAUNCHABLE_BUNDLE_ID_RE = /^[A-Za-z0-9][A-Za-z0-9.-]*$/;
const isLaunchableBundleId = (id: string): boolean =>
  id.length <= 255 && id.includes('.') && LAUNCHABLE_BUNDLE_ID_RE.test(id);

const execLauncher: Launcher = (file, args, timeoutMs = LAUNCH_WAIT_MS) =>
  new Promise((resolve, reject) =>
    execFile(file, [...args], { env: childEnv(), timeout: Math.max(1, timeoutMs) }, (error) =>
      error ? reject(error) : resolve(),
    ),
  );

async function openClosedApp(
  supervisor: HelperSupervisor,
  targetApp: string,
  lease: LeaseOptions,
  launch: Launcher | undefined,
  sleep: (ms: number) => Promise<void>,
  now: () => number,
): Promise<void> {
  const helperPid = supervisor.pid;
  const assertHelperAlive = () => {
    if (!supervisor.running || (helperPid !== undefined && supervisor.pid !== helperPid)) {
      throw new DriverError({ message: `Helper disconnected while launching ${targetApp}.` });
    }
  };
  const deadline = now() + LAUNCH_WAIT_MS;
  const launchTimeout = () => new DriverError({ message: `${targetApp} did not start within ${LAUNCH_WAIT_MS / 1_000} s` });
  const remainingMs = () => {
    const rem = deadline - now();
    if (rem <= 0) throw launchTimeout();
    return rem;
  };
  const checkRunning = async (): Promise<boolean> => {
    assertHelperAlive();
    const apps = parseHelperApps(
      await supervisor.request('apps', {}, undefined, {
        deadlineMs: deadline,
        ...(helperPid !== undefined ? { expectedPid: helperPid } : {}),
      }),
    );
    assertHelperAlive();
    if (deadline - now() <= 0) throw launchTimeout();
    return apps.some((a) => a.running && normalizeAppId(a.id) === normalizeAppId(targetApp));
  };
  let helperLease: ActiveLease | undefined;
  let keepHelperLease = false;
  try {
    try {
      helperLease = await supervisor.startLease({
        ...lease,
        launchIfClosed: true,
        deadlineMs: deadline,
        ...(helperPid !== undefined ? { expectedPid: helperPid } : {}),
      });
    } catch (err) {
      assertHelperAlive();
      if (!(err instanceof DriverError) || (err.code !== undefined && err.code !== 'driver_error')) throw err;
    }
    if (await checkRunning()) {
      keepHelperLease = true;
      return;
    }
  } finally {
    if (helperLease && !keepHelperLease) {
      await supervisor
        .stopLease(helperLease.leaseId, {
          timeoutMs: Math.max(1, Math.min(1_000, Math.max(1, deadline - now()))),
          ...(helperPid !== undefined ? { expectedPid: helperPid } : {}),
        })
        .catch(() => undefined);
    }
  }
  assertHelperAlive();
  if (!launch) throw new DriverError({ message: `${targetApp} is not running` });
  if (!isLaunchableBundleId(targetApp)) {
    throw new DriverError({ code: 'invalid_action', message: `"${targetApp}" is not a valid bundle identifier for background launch` });
  }
  await launch('/usr/bin/open', ['-g', '-b', targetApp], remainingMs());
  let waited = 0;
  while (!(await checkRunning())) {
    const remaining = Math.min(deadline - now(), LAUNCH_WAIT_MS - waited);
    if (remaining <= 0) throw launchTimeout();
    const step = Math.min(LAUNCH_POLL_MS, remaining);
    await sleep(step);
    waited += step;
  }
  assertHelperAlive();
  await supervisor.startLease({ ...lease, deadlineMs: deadline, ...(helperPid !== undefined ? { expectedPid: helperPid } : {}) });
}

function pinnedActParams(step: Step) {
  const actionPin = step.pin ?? step.toPin ?? step.snapshotPin;
  if (!actionPin) {
    throw new DriverError({ code: 'stale_snapshot', message: 'Action has no pinned read snapshot; read the app before acting.' });
  }
  const matchesActionPin = (pin: { readonly leaseId: string; readonly snapshotId: string; readonly generation?: number }) =>
    pin.leaseId === actionPin.leaseId &&
    pin.snapshotId === actionPin.snapshotId &&
    (pin.generation === undefined || actionPin.generation === undefined || pin.generation === actionPin.generation);
  if (step.snapshotPin && !matchesActionPin(step.snapshotPin)) {
    throw new DriverError({ code: 'stale_snapshot', message: 'Action target and snapshot pins come from different reads; read the app again.' });
  }
  if (step.pin && !matchesActionPin(step.pin)) {
    throw new DriverError({ code: 'stale_snapshot', message: 'Action element pin does not match the active snapshot; read the app again.' });
  }
  if (step.toPin && !matchesActionPin(step.toPin)) {
    throw new DriverError({ code: 'stale_snapshot', message: 'Drag source and destination refs must come from the same read snapshot.' });
  }
  const primary: CachedElementRef | undefined = step.pin ? { elementId: step.pin.elementId, elementToken: step.pin.elementToken } : undefined;
  const secondary: CachedElementRef | undefined = step.toPin ? { elementId: step.toPin.elementId, elementToken: step.toPin.elementToken } : undefined;
  return {
    lease_id: actionPin.leaseId,
    snapshot_id: actionPin.snapshotId,
    ...(actionPin.generation !== undefined ? { generation: actionPin.generation } : {}),
    kind: buildActionKind(step, primary, secondary),
  };
}

export function makeHelperDriver(supervisor: HelperSupervisor, options: HelperDriverOptions = {}): Layer.Layer<Driver> {
  const launch = options.launch ?? (process.platform === 'darwin' ? execLauncher : undefined);
  const sleep = options.sleep ?? ((ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms)));
  const now = options.now ?? (() => Date.now());
  const toEffect = <T>(work: () => Promise<T>): Effect.Effect<T, DriverError> =>
    Effect.tryPromise({
      try: work,
      catch: (err) => (err instanceof DriverError ? err : new DriverError({ message: err instanceof Error ? err.message : String(err) })),
    });
  const sessionFor = (targetApp: string, meta?: CallMeta) => meta?.sessionKey ?? targetApp;

  return Layer.succeed(Driver, {
    kind: 'helper',
    permissions: () =>
      toEffect(async () => parseHelperPermissions(await supervisor.request('status', {}))).pipe(
        Effect.orElseSucceed((): Permissions => ({ accessibility: 'not-checked', screen: 'not-checked' })),
      ),
    displays: () => toEffect(async () => parseHelperDisplays(await supervisor.request('displays', {}))),
    createDisplay: (opts) =>
      toEffect(async () => {
        const res = await supervisor.request('create_display', {
          ...(opts.width !== undefined ? { width: opts.width } : {}),
          ...(opts.height !== undefined ? { height: opts.height } : {}),
          ...(opts.hiDpi !== undefined ? { hi_dpi: opts.hiDpi } : {}),
          ...(opts.name !== undefined ? { name: opts.name } : {}),
        });
        const obj = res && typeof res === 'object' ? (res as Record<string, unknown>) : undefined;
        const raw = obj?.display ?? obj;
        const parsed = parseHelperDisplays(raw ? [raw as never] : []);
        const first = parsed[0];
        if (!first) throw new Error('create_display returned no display info');
        return first;
      }),
    removeDisplay: (displayId) =>
      toEffect(async () => {
        const res = await supervisor.request('remove_display', { display_id: displayId });
        return Boolean(res && typeof res === 'object' && (res as Record<string, unknown>).removed);
      }),
    apps: () => toEffect(async () => parseHelperApps(await supervisor.request('apps', {}))),
    windows: (targetApp, meta) =>
      toEffect(() =>
        supervisor.windows({
          targetApp,
          sessionKey: sessionFor(targetApp, meta),
        }),
      ),
    open: (targetApp, meta) =>
      toEffect(async () => {
        const lease: LeaseOptions = {
          targetApp,
          bundleId: targetApp,
          sessionKey: sessionFor(targetApp, meta),
        };
        const running = async () =>
          parseHelperApps(await supervisor.request('apps', {})).some(
            (a) => a.running && normalizeAppId(a.id) === normalizeAppId(targetApp),
          );
        if (await running()) {
          await supervisor.startLease(lease);
          return;
        }
        await openClosedApp(supervisor, targetApp, lease, launch, sleep, now);
      }),
    read: (targetApp, surface: Surface, meta) =>
      toEffect(async () =>
        parseHelperTree(
          await supervisor.observe({
            targetApp,
            surface,
            ...(meta?.windowId !== undefined ? { windowId: meta.windowId } : {}),
            ...(meta?.query !== undefined ? { query: meta.query } : {}),
            sessionKey: sessionFor(targetApp, meta),
            ensureLease: true,
            ...(meta?.disableDiffing !== undefined ? { disableDiffing: meta.disableDiffing } : {}),
            ...(meta?.whole !== undefined ? { whole: meta.whole } : {}),
            ...(meta?.recordBaseline !== undefined ? { recordBaseline: meta.recordBaseline } : {}),
          }),
        ),
      ),
    readText: (targetApp, pin, opts, meta) =>
      toEffect(() =>
        supervisor.readText({
          targetApp,
          sessionKey: sessionFor(targetApp, meta),
          leaseId: pin.leaseId,
          snapshotId: pin.snapshotId,
          ...(pin.generation !== undefined ? { generation: pin.generation } : {}),
          elementId: pin.elementId,
          elementToken: pin.elementToken,
          ...(opts.from !== undefined ? { from: opts.from } : {}),
          ...(opts.length !== undefined ? { length: opts.length } : {}),
        }),
      ),
    act: (targetApp, step: Step, meta) =>
      toEffect(async () => {
        const receipt = await supervisor.act({
          targetApp,
          sessionKey: sessionFor(targetApp, meta),
          params: { ...pinnedActParams(step), ...(meta?.actionId ? { tool_call_id: meta.actionId } : {}) },
        });
        if (receipt.effect === 'refused') {
          throw new DriverError({ message: receipt.reason, ...(receipt.code !== undefined ? { code: receipt.code } : {}) });
        }
        return receipt;
      }),
    screenshot: (targetApp, meta) =>
      toEffect(async (): Promise<Shot> => {
        const reply = await supervisor.observe({
          targetApp,
          sessionKey: sessionFor(targetApp, meta),
          ensureLease: true,
          includeScreenshot: true,
          ...(meta?.includeOcr ? { includeOcr: true } : {}),
          ...(meta?.region ? { region: meta.region } : {}),
          disableDiffing: true,
          ...(meta?.windowId !== undefined ? { windowId: meta.windowId } : {}),
        });
        const shot = parseHelperShot(asJsonObject(reply)?.screenshot);
        const tree = parseHelperTree(reply);
        return {
          ...shot,
          ...(tree.ocr ? { ocr: tree.ocr } : {}),
          ...(tree.screenshotRegion ? { region: tree.screenshotRegion } : {}),
          tree: {
            ...tree,
            imageWidth: tree.imageWidth ?? shot.width,
            imageHeight: tree.imageHeight ?? shot.height,
          },
        };
      }),
    ocr: (targetApp, meta) =>
      toEffect(async (): Promise<Tree> =>
        parseHelperTree(
          await supervisor.observe({
            targetApp,
            sessionKey: sessionFor(targetApp, meta),
            ensureLease: true,
            includeScreenshot: false,
            includeOcr: true,
            ...(meta?.region ? { region: meta.region } : {}),
            disableDiffing: true,
            ...(meta?.windowId !== undefined ? { windowId: meta.windowId } : {}),
          }),
        ),
      ),
  });
}
