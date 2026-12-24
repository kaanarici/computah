import { Effect } from 'effect';
import type { AppInfo, Node, SnapshotPin, Step } from './driver.ts';
import { combineKeyChord, normalizeAppId, plain } from './policy.ts';
import { readWindowId, type WindowId } from './protocol.ts';
import { describeNode, describeTarget } from './render.ts';
import { snapshotWindowCenter, windowGeometry, type ObservationHistory, type Read } from './history.ts';
import { isWindowControl, VERBS, type Params, type StepArgs } from './schema.ts';

export type Refusal = {
  readonly code: string;
  readonly params?: Readonly<Record<string, string>>;
  readonly native?: string;
  readonly inspectWindow?: boolean;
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
  readonly reads: Pick<ObservationHistory, 'latest' | 'resolve' | 'rebind'>;
  readonly activeForegroundApp?: string;
  readonly resolveApp: (name: string | undefined, installed: boolean) => Effect.Effect<AppInfo, Refusal>;
};

const POINT_VERBS = new Set(['click', 'hover', 'scroll', 'drag']);
const SELECTABLE_OPTION_ROLES = new Set([
  'menu_item',
  'menu item',
  'menuitem',
  'axmenuitem',
  'radio_menu_item',
  'radio menu item',
  'check_menu_item',
  'check menu item',
  'list_item',
  'list item',
  'listitem',
  'option',
]);

function isSelectableOptionRole(role: string | undefined): boolean {
  return role !== undefined && SELECTABLE_OPTION_ROLES.has(role.trim().toLowerCase());
}

function verbLine(s: StepArgs, app: AppInfo, n?: Node, toN?: Node): string {
  if (isWindowControl(s.action)) return s.action;
  const target = describeTarget(n, s.point, app);
  if (s.action === 'type') return `type ${JSON.stringify(plain(s.text ?? '', 60))} into ${target}`;
  if (s.action === 'paste') return `paste ${s.format ?? 'text'} into ${target}`;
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

function validateStepFields(s: StepArgs, node?: Node): Refusal | undefined {
  if (node) {
    const allowed =
      node.verbs.includes(s.action) ||
      (s.action === 'select' && node.verbs.includes('click') && isSelectableOptionRole(node.role)) ||
      (s.action === 'type' && s.mode === 'keys' && node.verbs.includes('press')) ||
      (s.action === 'paste' && node.verbs.includes('type')) ||
      (s.action === 'select_text' && node.verbs.includes('type')) ||
      // Rows and cards that can be dragged are often plain text to accessibility. The driver finds and checks the point.
      (s.action === 'drag' && !node.secure && !node.sensitive);
    if (!allowed) {
      if (node.flags?.includes('disabled')) {
        return { code: 'invalid', params: { message: `${describeNode(node)} is disabled, so it cannot ${s.action} until the app enables it` } };
      }
      const hint =
        s.action === 'expand' && node.verbs.includes('select')
          ? '; use select(ref, value) to choose an option'
          : s.action === 'select' && node.verbs.includes('click')
            ? '; use click(ref) on an option/menu item or select(comboBoxRef, value) on its combo box'
            : '';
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
  if (s.action === 'press' && s.key !== ' ' && !(s.key ?? '').trim()) {
    return { code: 'invalid', params: { message: 'press needs a key chord' } };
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
  const directOptionClick =
    s.action === 'select' &&
    node !== undefined &&
    !node.verbs.includes('select') &&
    node.verbs.includes('click') &&
    isSelectableOptionRole(node.role) &&
    !(val && val.trim().length > 0);
  return {
    ...(s.action === 'paste' && s.format ? { format: s.format } : {}),
    ...(s.action === 'input' && s.events ? { events: s.events } : {}),
    verb: directOptionClick ? 'click' : s.action,
    ...(node ? { node: node.id } : {}),
    ...(!directOptionClick && val !== undefined ? { value: val } : {}),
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

function scopedRef(ctx: PlanContext, ref: string, windowId: WindowId | undefined, current: AppInfo | undefined, ...names: (string | undefined)[]) {
  return Effect.gen(function* () {
    let hit = ctx.reads.resolve(ref, names.find(Boolean) ?? current?.id, windowId);
    for (const name of new Set(names)) {
      if (!name || (hit && normalizeAppId(name) === normalizeAppId(hit.read.app.id))) continue;
      const mismatch = fail('invalid', { message: 'The ref does not belong to the specified app. Read the intended app again.' });
      const app = yield* ctx.resolveApp(name, false).pipe(
        Effect.catch((error: Refusal) => error.code === 'unknown-app' && hit ? mismatch : Effect.fail(error)),
      );
      hit ??= ctx.reads.resolve(ref, app.id, windowId);
      if (hit && hit.read.app.id !== app.id) return yield* mismatch;
    }
    if (!hit) return yield* fail('unknown-ref', { ref: plain(ref, 30) });
    if (current && current.id !== hit.read.app.id) return yield* fail('mixed', { ref });
    return hit;
  });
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
      const hit = yield* scopedRef(ctx, s.ref, requestedWindowId, app, s.app, fallbackAppName);
      app = hit.read.app;
      if (s.action !== 'drag') {
        const rebound = ctx.reads.rebind(hit.read, hit.node, s.action);
        read = rebound.read;
        node = rebound.node;
      } else {
        read = hit.read;
        node = hit.node;
      }
    } else if (
      s.action === 'input' ||
      s.action === 'press' ||
      s.action === 'type' ||
      s.action === 'paste' ||
      s.action === 'scroll' ||
      isWindowControl(s.action) ||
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
      read = ctx.reads.latest(app.id, requestedWindowId);
    } else {
      return yield* fail('unknown-ref', { ref: plain(s.ref ?? '', 30) });
    }

    let toNode: Node | undefined;
    if (s.action === 'drag') {
      if (s.toRef !== undefined) {
        const dest = ctx.reads.resolve(s.toRef, app.id, requestedWindowId);
        if (!dest) return yield* fail('unknown-ref', { ref: plain(s.toRef, 30) });
        if (dest.read.app.id !== app.id) return yield* fail('mixed', { ref: s.toRef });
        const sourceSnapId = node?.pin?.snapshotId ?? read?.snapshotPin?.snapshotId;
        const destSnapId = dest.node.pin?.snapshotId ?? dest.read.snapshotPin?.snapshotId;
        if ((sourceSnapId && destSnapId && sourceSnapId !== destSnapId) || (read && dest.read !== read)) {
          return yield* fail('invalid', { message: 'drag source and toRef must come from the same read snapshot' });
        }
        if (node && read) {
          const reboundSrc = ctx.reads.rebind(read, node, 'drag');
          const reboundDest = ctx.reads.rebind(dest.read, dest.node, 'drag');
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
      } else if (node && read && !windowGeometry(read, false)) {
        // The point comes from a screenshot taken after the read that named the element.
        const rebound = ctx.reads.rebind(read, node, 'drag');
        read = rebound.read;
        node = rebound.node;
      }
    }

    const centeredScroll = s.action === 'scroll' && !node && s.point === undefined;
    const geometry = windowGeometry(read, centeredScroll);
    let point = s.point;
    if (centeredScroll) {
      if (!geometry) {
        return yield* fail('invalid', { message: 'Read the app window before scrolling without a target.' });
      }
      const positive = (v: number | undefined) => (v !== undefined && v > 0 && Number.isFinite(v) ? v : undefined);
      const nativeScaleX = positive(read?.nativeScaleX) ?? positive(read?.scaleX) ?? 1;
      const nativeScaleY = positive(read?.nativeScaleY) ?? positive(read?.scaleY) ?? 1;
      point = snapshotWindowCenter(geometry.bounds, nativeScaleX, nativeScaleY);
    }
    if (s.action === 'input' && (!s.events?.length || !read?.snapshotPin || s.ref !== undefined)) {
      return yield* fail('invalid', { message: 'input needs events and a recent window read or screenshot' });
    }
    const points = [
      ...(s.action === 'input' ? s.events?.filter(e => e.op === 'mouseMove') ?? [] : []),
      !centeredScroll && !node && POINT_VERBS.has(s.action) ? point : undefined,
      s.action === 'drag' && !toNode ? s.toPoint : undefined,
    ].filter((p) => p !== undefined);
    if (points.length > 0) {
      if (!geometry) {
        return yield* fail('invalid', {
          message: 'x,y points come from a screenshot: call await app.screenshot() first and use its coordinates, or use refs.',
        });
      }
      if (points.some(({ x, y }) => x < 0 || y < 0 || x > geometry.imageWidth || y > geometry.imageHeight)) {
        return yield* fail('invalid', { message: 'The point is outside the calibrated screenshot.' });
      }
    }

    const fieldErr = validateStepFields(s, node);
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
      return yield* fail('invalid', { message: 'query is read-only. Use await app.find({ name: "…" }), check the matches, then pass the intended node to the action.' });
    }
    if (p.tree !== undefined && p.action !== 'screenshot') {
      return yield* fail('invalid', { message: 'tree is only available for screenshot' });
    }
    if (p.settled !== undefined && p.action !== 'read' && p.action !== 'screenshot') {
      return yield* fail('invalid', { message: 'settled is only available for read and screenshot' });
    }
    if (p.whole !== undefined && p.action !== 'read') {
      return yield* fail('invalid', { message: 'whole is only available for read' });
    }
    if (p.region !== undefined && p.action !== 'screenshot') {
      return yield* fail('invalid', { message: 'region is only available for screenshot' });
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
    if (p.action === 'invoke_menu') {
      if (!p.app || !p.path || p.ref !== undefined || p.point !== undefined ||
          (p.surface && !['menubar', 'menu'].includes(p.surface)) || (p.surface !== 'menu' && p.path.length < 2)) {
        return yield* fail('invalid', { message: 'Specify an app and a menu path, or use surface "menu" for an open menu.' });
      }
      return { app: yield* ctx.resolveApp(p.app, false), steps: emptySteps };
    }
    if (p.action === 'read_text') {
      if (!p.ref) return yield* fail('unknown-ref', { ref: '' });
      const hit = yield* scopedRef(ctx, p.ref, p.windowId, undefined, p.app);
      if (p.windowId !== undefined && readWindowId(hit.read.windowId) !== readWindowId(p.windowId)) {
        return yield* fail('invalid', {
          message: 'The ref does not belong to the specified window. Read that window again.',
        });
      }
      return { app: hit.read.app, steps: emptySteps, readTextTarget: hit };
    }
    if (
      p.action === 'open' ||
      p.action === 'dialog' || p.action === 'upload' || p.action === 'downloads' || p.action === 'watch_downloads' ||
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
      if (isWindowControl(s.action) && (p.action === 'batch' || s.ref !== undefined || p.expect !== undefined || !p.app)) {
        return yield* fail('invalid', { message: 'Run window controls individually on a named app, without ref or expect.' });
      }
      const res = yield* planSingleStep(ctx, app, p.app, s, p.windowId);
      if (p.expect !== undefined && readWindowId(res.planned.read?.windowId) === undefined) {
        return yield* fail('invalid', { message: 'Read the intended window before using expect' });
      }
      if (
        p.windowId !== undefined &&
        !((isWindowControl(p.action) || p.action === 'set_frame') && !res.planned.read) &&
        readWindowId(res.planned.read?.windowId) !== readWindowId(p.windowId)
      ) {
        return yield* Effect.fail<Refusal>({ code: 'invalid', inspectWindow: true, params: {
          message: res.planned.read ? `The action ref or screenshot does not belong to the specified window (${p.windowId}).`
            : `Inspect the window first with await app.read("window", { windowId: ${JSON.stringify(p.windowId)} }).`,
        } });
      }
      app = res.app;
      steps.push(res.planned);
    }
    return { app: app!, steps };
  });
}
