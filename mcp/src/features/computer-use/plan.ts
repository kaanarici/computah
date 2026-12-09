import { Effect } from 'effect';
import type { AppInfo, Node, Point, SnapshotPin, Step } from './driver.ts';
import { classify, combineKeyChord, keyRefused, normalizeAppId, plain } from './policy.ts';
import { readWindowId, type WindowId } from './protocol.ts';
import {
  describeNode,
  describeTarget,
  latestWindowReadForApp,
  resolveReadRef,
  tryRebindNodeToLatest,
  windowGeometry,
  type Read,
} from './render.ts';
import { VERBS, type Params, type StepArgs } from './schema.ts';
import { snapshotWindowCenter } from './helper-driver.ts';

export type Refusal = {
  readonly code: string;
  readonly params?: Readonly<Record<string, string>>;
};
export const fail = (code: string, params?: Readonly<Record<string, string>>) => Effect.fail<Refusal>({ code, params });

export type Planned = {
  readonly ref?: string;
  readonly node?: Node;
  readonly toNode?: Node;
  readonly read?: Read;
  readonly step: Step;
  readonly what: string;
};

export type PlanContext = {
  readonly reads: ReadonlyMap<string, Read>;
  readonly isForegroundForApp: (appId: string) => boolean;
  readonly activeForegroundApp?: string;
  readonly resolveApp: (name: string | undefined, installed: boolean) => Effect.Effect<AppInfo, Refusal>;
};

const POINT_VERBS = new Set(['click', 'hover', 'scroll', 'drag']);
const CONTAINER_ROLES = new Set([
  'window',
  'group',
  'scroll_area',
  'split_group',
  'sheet',
  'dialog',
  'toolbar',
  'tab_group',
  'web_area',
  'pane',
  'application',
  'frame',
  'document',
  'outline',
  'table',
  'list',
  'layout_area',
]);

function verbLine(s: StepArgs, app: AppInfo, n?: Node, toN?: Node): string {
  const target = describeTarget(n, s.point, app);
  if (s.action === 'type') return `type ${JSON.stringify(plain(s.text ?? '', 60))} into ${target}`;
  if (s.action === 'paste') return `paste ${JSON.stringify(plain(s.text ?? '', 60))} into ${target}`;
  if (s.action === 'press') return `press ${plain(combineKeyChord(s.key ?? '', s.modifiers), 40)} in ${target}`;
  if (s.action === 'select') return `choose “${plain(s.value ?? '', 60)}” in ${target}`;
  if (s.action === 'select_text') return `select ${JSON.stringify(plain(s.text ?? '', 40))} in ${target}`;
  if (s.action === 'set_frame') {
    const b = s.bounds;
    return b
      ? `move/resize ${target} to (${Math.round(b.x)}, ${Math.round(b.y)}, ${Math.round(b.width)}x${Math.round(b.height)})`
      : `set_frame ${target}`;
  }
  if (s.action === 'check') return `${s.checked === false ? 'uncheck' : 'check'} ${target}`;
  if (s.action === 'scroll') return `scroll ${s.direction ?? 'down'} in ${target}`;
  if (s.action === 'drag') return `drag ${target} to ${describeTarget(toN, s.toPoint, app)}`;
  if (s.action === 'secondary_action') return `run ${plain(s.actionName ?? '', 40)} on ${target}`;
  return `${s.action} ${target}`;
}

const stepValue = (s: StepArgs) =>
  s.action === 'type' || s.action === 'paste' || s.action === 'select_text'
    ? s.text
    : s.action === 'press'
      ? combineKeyChord(s.key ?? '', s.modifiers)
      : s.action === 'select'
        ? s.value
        : s.action === 'check'
          ? s.checked === false
            ? 'off'
            : 'on'
          : s.action === 'scroll'
            ? (s.direction ?? 'down')
            : undefined;

function hitTestPoint(app: AppInfo, read: Read | undefined, pt: Point, verb: Step['verb']) {
  const geometry = windowGeometry(read);
  if (!read || !geometry) return { tier: 'free' as const, why: '' };
  const screenX = geometry.bounds.x + pt.x / geometry.scaleX;
  const screenY = geometry.bounds.y + pt.y / geometry.scaleY;
  const hits: { readonly node: Node; readonly area: number; readonly container: boolean }[] = [];
  for (const node of read.nodes.values()) {
    const b = node.bounds;
    if (!b || b.width <= 0 || b.height <= 0) continue;
    if (screenX >= b.x && screenX <= b.x + b.width && screenY >= b.y && screenY <= b.y + b.height) {
      hits.push({ node, area: b.width * b.height, container: CONTAINER_ROLES.has(node.role) });
    }
  }
  hits.sort((a, b) => Number(a.container) - Number(b.container) || b.node.depth - a.node.depth || a.area - b.area);
  for (const { node } of hits) {
    const tier = classify(app, node, verb);
    if (tier.tier === 'person') return tier;
  }
  return { tier: 'free' as const, why: '' };
}

export function classifyPlannedStep(app: AppInfo, s: Planned) {
  if (s.node) {
    const tier = classify(app, s.node, s.step.verb);
    if (tier.tier === 'person') return tier;
  }
  if (s.toNode) {
    const tier = classify(app, s.toNode, s.step.verb);
    if (tier.tier === 'person') return tier;
  }
  if (!s.node && s.step.point) {
    const tier = hitTestPoint(app, s.read, s.step.point, s.step.verb);
    if (tier.tier === 'person') return tier;
  }
  if (s.step.verb === 'drag' && !s.toNode && s.step.toPoint) {
    const tier = hitTestPoint(app, s.read, s.step.toPoint, s.step.verb);
    if (tier.tier === 'person') return tier;
  }
  return { tier: 'free' as const, why: '' };
}

function validateStepFields(ctx: PlanContext, s: StepArgs, app: AppInfo, node?: Node): Refusal | undefined {
  if (node) {
    const allowed =
      node.verbs.includes(s.action) ||
      (s.action === 'paste' && node.verbs.includes('type')) ||
      (s.action === 'select_text' && node.verbs.includes('type')) ||
      (s.action === 'hover' && node.bounds !== undefined);
    if (!allowed) {
      const hint =
        s.action === 'expand' && node.verbs.includes('select') ? '; use select(ref, value) to choose an option' : '';
      return { code: 'invalid', params: { message: `${describeNode(node)} cannot ${s.action}${hint}` } };
    }
  }
  if (s.action === 'paste' && !s.text) return { code: 'invalid', params: { message: 'paste needs text' } };
  if (s.action === 'select_text' && !s.text) {
    return { code: 'invalid', params: { message: 'select_text needs non-empty text' } };
  }
  if (s.action === 'set_frame' && (!s.bounds || s.bounds.width <= 0 || s.bounds.height <= 0)) {
    return { code: 'invalid', params: { message: 'set_frame needs bounds { x, y, width > 0, height > 0 }' } };
  }
  if (s.action === 'type') {
    if (s.text === undefined) return { code: 'invalid', params: { message: 'type needs text' } };
    const usesKeysOnly =
      !node || s.mode === 'keys' || (node.flags !== undefined && !node.flags.includes('settable'));
    if (s.text === '' && usesKeysOnly) {
      return { code: 'invalid', params: { message: 'type needs non-empty text unless clearing a settable element ref' } };
    }
  }
  if (s.action === 'secondary_action') {
    if (!s.actionName?.trim()) return { code: 'invalid', params: { message: 'secondary_action needs actionName' } };
    if (!node || !(node.secondaryActions ?? []).includes(s.actionName)) {
      return {
        code: 'invalid',
        params: { message: `secondary action “${plain(s.actionName, 40)}” is not advertised on this element` },
      };
    }
  }
  if (s.action === 'press') {
    const why = keyRefused(combineKeyChord(s.key ?? '', s.modifiers), ctx.isForegroundForApp(app.id));
    if (why) return { code: 'key', params: { why } };
  }
  return undefined;
}

function buildStepObject(
  s: StepArgs,
  node: Node | undefined,
  toNode: Node | undefined,
  snapshotPin: SnapshotPin | undefined,
): Step {
  const val = stepValue(s);
  return {
    verb: s.action,
    ...(node ? { node: node.id } : {}),
    ...(val !== undefined ? { value: val } : {}),
    ...(s.button !== undefined ? { button: s.button } : {}),
    ...(s.clicks !== undefined ? { clicks: s.clicks } : {}),
    ...(s.modifiers !== undefined && s.modifiers.length > 0 ? { modifiers: s.modifiers } : {}),
    ...(s.mode !== undefined ? { mode: s.mode } : {}),
    ...(s.newlineMode !== undefined ? { newlineMode: s.newlineMode } : {}),
    ...(s.selectionMode !== undefined ? { selectionMode: s.selectionMode } : {}),
    ...(s.prefix !== undefined ? { prefix: s.prefix } : {}),
    ...(s.suffix !== undefined ? { suffix: s.suffix } : {}),
    ...(s.bounds !== undefined ? { bounds: s.bounds } : {}),
    ...(s.amount !== undefined ? { amount: s.amount } : {}),
    ...(s.actionName !== undefined ? { actionName: s.actionName } : {}),
    ...(s.point !== undefined ? { point: s.point } : {}),
    ...(toNode ? { toNode: toNode.id } : {}),
    ...(s.toPoint !== undefined ? { toPoint: s.toPoint } : {}),
    ...(node?.pin ? { pin: node.pin } : {}),
    ...(toNode?.pin ? { toPin: toNode.pin } : {}),
    ...(snapshotPin ? { snapshotPin } : {}),
    ...(node?.flags ? { nodeFlags: node.flags } : {}),
    ...(node?.secondaryActions ? { nodeSecondaryActions: node.secondaryActions } : {}),
  };
}

function planSingleStep(
  ctx: PlanContext,
  currentApp: AppInfo | undefined,
  fallbackAppName: string | undefined,
  s: StepArgs,
  requestedWindowId?: WindowId,
) {
  return Effect.gen(function* () {
    let app = currentApp;
    let read: Read | undefined;
    let node: Node | undefined;
    if (s.ref !== undefined) {
      const hit = resolveReadRef(ctx.reads, s.ref, s.app ?? fallbackAppName ?? app?.id, requestedWindowId);
      if (!hit) return yield* fail('unknown-ref', { ref: plain(s.ref, 30) });
      if (app && app.id !== hit.read.app.id) return yield* fail('mixed', { ref: s.ref });
      if (
        [s.app, fallbackAppName].some(
          (name) =>
            name &&
            normalizeAppId(name) !== normalizeAppId(hit.read.app.id) &&
            normalizeAppId(name) !== normalizeAppId(hit.read.app.name),
        )
      ) {
        return yield* fail('invalid', { message: 'The action ref does not belong to the specified app.' });
      }
      app = hit.read.app;
      if (s.action !== 'drag') {
        const rebound = tryRebindNodeToLatest(ctx.reads, hit.read, hit.node, s.action);
        read = rebound.read;
        node = rebound.node;
      } else {
        read = hit.read;
        node = hit.node;
      }
    } else if (
      s.action === 'press' ||
      s.action === 'type' ||
      s.action === 'paste' ||
      s.action === 'scroll' ||
      s.action === 'set_frame' ||
      (POINT_VERBS.has(s.action) && s.point !== undefined)
    ) {
      const targetName = s.app ?? fallbackAppName ?? ctx.activeForegroundApp;
      if (!app) {
        if (!targetName) return yield* fail('invalid', { message: `${s.action} without ref needs app` });
        app = yield* ctx.resolveApp(targetName, false);
      } else if (
        targetName &&
        normalizeAppId(targetName) !== normalizeAppId(app.id) &&
        normalizeAppId(targetName) !== normalizeAppId(app.name)
      ) {
        return yield* fail('mixed', { ref: plain(targetName, 30) });
      }
      read = latestWindowReadForApp(ctx.reads, app.id, requestedWindowId);
    } else {
      return yield* fail('unknown-ref', { ref: plain(s.ref ?? '', 30) });
    }

    let toNode: Node | undefined;
    if (s.action === 'drag') {
      if (s.toRef !== undefined) {
        const dest = resolveReadRef(ctx.reads, s.toRef, s.app ?? fallbackAppName ?? app.id, requestedWindowId);
        if (!dest) return yield* fail('unknown-ref', { ref: plain(s.toRef, 30) });
        if (dest.read.app.id !== app.id) return yield* fail('mixed', { ref: s.toRef });
        const sourceSnapId = node?.pin?.snapshotId ?? read?.snapshotPin?.snapshotId;
        const destSnapId = dest.node.pin?.snapshotId ?? dest.read.snapshotPin?.snapshotId;
        if ((sourceSnapId && destSnapId && sourceSnapId !== destSnapId) || (read && dest.read !== read)) {
          return yield* fail('invalid', { message: 'drag source and toRef must come from the same read snapshot' });
        }
        if (node && read) {
          const reboundSrc = tryRebindNodeToLatest(ctx.reads, read, node, 'drag');
          const reboundDest = tryRebindNodeToLatest(ctx.reads, dest.read, dest.node, 'drag');
          if (reboundSrc.read === reboundDest.read) {
            read = reboundSrc.read;
            node = reboundSrc.node;
            toNode = reboundDest.node;
          } else {
            toNode = dest.node;
          }
        } else {
          toNode = dest.node;
          read ??= dest.read;
        }
      } else if (s.toPoint === undefined) {
        return yield* fail('invalid', { message: 'drag needs toRef or toPoint' });
      }
    }

    const centeredScroll = s.action === 'scroll' && !node && s.point === undefined;
    const geometry = windowGeometry(read, centeredScroll);
    let point = s.point;
    if (centeredScroll) {
      if (!geometry) {
        return yield* fail('invalid', { message: 'Read the app window before scrolling without a target.' });
      }
      const nativeScaleX =
        read?.nativeScaleX !== undefined && read.nativeScaleX > 0 && Number.isFinite(read.nativeScaleX)
          ? read.nativeScaleX
          : 1;
      const nativeScaleY =
        read?.nativeScaleY !== undefined && read.nativeScaleY > 0 && Number.isFinite(read.nativeScaleY)
          ? read.nativeScaleY
          : 1;
      point = snapshotWindowCenter(geometry.bounds, nativeScaleX, nativeScaleY);
    }
    const points = [
      !centeredScroll && !node && POINT_VERBS.has(s.action) ? point : undefined,
      s.action === 'drag' && !toNode ? s.toPoint : undefined,
    ].filter((p) => p !== undefined);
    if (points.length > 0) {
      if (!geometry) {
        return yield* fail('invalid', {
          message: 'Coordinate actions need a calibrated screenshot. Take a new screenshot of the app.',
        });
      }
      if (points.some(({ x, y }) => x < 0 || y < 0 || x > geometry.imageWidth || y > geometry.imageHeight)) {
        return yield* fail('invalid', { message: 'The point is outside the calibrated screenshot.' });
      }
    }

    const fieldErr = validateStepFields(ctx, s, app, node);
    if (fieldErr) return yield* Effect.fail(fieldErr);
    const step = buildStepObject(centeredScroll ? { ...s, point } : s, node, toNode, read?.snapshotPin);
    return {
      app,
      planned: {
        ...(s.ref !== undefined ? { ref: s.ref } : {}),
        ...(node ? { node } : {}),
        ...(toNode ? { toNode } : {}),
        ...(read ? { read } : {}),
        step,
        what: verbLine(s, app, node, toNode),
      } satisfies Planned,
    };
  });
}

export function planCall(ctx: PlanContext, p: Params) {
  return Effect.gen(function* () {
    const emptySteps: Planned[] = [];
    if (p.expect !== undefined && !VERBS.some((verb) => verb === p.action)) {
      return yield* fail('invalid', { message: 'expect is only available on a single action' });
    }
    if (
      p.windowId !== undefined &&
      ['displays', 'create_display', 'remove_display', 'apps', 'open', 'windows', 'end_foreground', 'stop'].includes(
        p.action,
      )
    ) {
      return yield* fail('invalid', {
        message: 'windowId only applies to a read, screenshot, wait, foreground, or pinned action',
      });
    }
    if (p.query !== undefined && p.action !== 'read') {
      return yield* fail('invalid', { message: 'query is only available for read' });
    }
    if (p.whole !== undefined && p.action !== 'read') {
      return yield* fail('invalid', { message: 'whole is only available for read' });
    }
    if (
      p.action === 'displays' ||
      p.action === 'create_display' ||
      p.action === 'remove_display' ||
      p.action === 'apps' ||
      p.action === 'end_foreground' ||
      p.action === 'stop'
    ) {
      return { app: undefined, steps: emptySteps };
    }
    if (p.action === 'wait' && !p.app && !p.text && p.state === undefined && p.windowId === undefined) {
      return { app: undefined, steps: emptySteps };
    }
    if (
      p.action === 'open' ||
      p.action === 'windows' ||
      p.action === 'read' ||
      p.action === 'wait' ||
      p.action === 'screenshot' ||
      p.action === 'foreground'
    ) {
      return { app: yield* ctx.resolveApp(p.app, p.action === 'open'), steps: emptySteps };
    }
    const raw: StepArgs[] = p.action === 'batch' ? [...(p.steps ?? [])] : [{ ...p, action: p.action } as StepArgs];
    if (raw.length === 0) return yield* fail('invalid', { message: 'a batch needs at least one step' });
    let app: AppInfo | undefined;
    const steps: Planned[] = [];
    for (const s of raw) {
      const res = yield* planSingleStep(ctx, app, p.app, s, p.windowId);
      if (p.expect !== undefined && readWindowId(res.planned.read?.windowId) === undefined) {
        return yield* fail('invalid', { message: 'Read the intended window before using expect' });
      }
      if (p.windowId !== undefined && readWindowId(res.planned.read?.windowId) !== readWindowId(p.windowId)) {
        return yield* fail('invalid', {
          message: 'The action ref or screenshot does not belong to the specified window. Read that window again.',
        });
      }
      app = res.app;
      steps.push(res.planned);
    }
    return { app: app!, steps };
  });
}
