import { Effect, Layer } from 'effect';
import { Driver, DriverError, type CallMeta, type Permissions, type Shot, type Step, type Surface } from './driver.ts';
import {
  asJsonObject, parseDisplay, parseHelperApps, parseHelperDisplays, parseHelperPermissions,
  parseHelperShot, parseHelperTree, pinnedActParams,
} from './helper-wire.ts';
import { normalizeAppId } from './policy.ts';
import type { ActiveLease, HelperSupervisor, LeaseOptions } from './supervisor.ts';

const LAUNCH_WAIT_MS = 15_000;

/** Rust `start { launch_if_closed }` launches the app (on macOS: `/usr/bin/open -g -b`, then focus returns to the user). */
async function openClosedApp(supervisor: HelperSupervisor, targetApp: string, lease: LeaseOptions): Promise<void> {
  const helperPid = supervisor.pid;
  const pinned = { deadlineMs: Date.now() + LAUNCH_WAIT_MS, ...(helperPid !== undefined ? { expectedPid: helperPid } : {}) };
  let helperLease: ActiveLease | undefined;
  try {
    helperLease = await supervisor.startLease({ ...lease, launchIfClosed: true, ...pinned });
  } catch (err) {
    if (!(err instanceof DriverError) || (err.code !== undefined && err.code !== 'driver_error')) throw err;
  }
  if (!supervisor.running || (helperPid !== undefined && supervisor.pid !== helperPid)) {
    throw new DriverError({ message: `Helper disconnected while launching ${targetApp}.` });
  }
  if (helperLease?.appId && helperLease.appPid) return;
  // The launched app may run under another id than the one launched (Linux `org.gnome.gedit` runs as `gedit`).
  const ids = new Set([targetApp, helperLease?.appId].filter((id) => id !== undefined).map(normalizeAppId));
  const apps = parseHelperApps(await supervisor.request('apps', {}, undefined, pinned));
  if (apps.some((a) => a.running && ids.has(normalizeAppId(a.id)))) return;
  if (helperLease) {
    await supervisor
      .stopLease(helperLease.leaseId, { timeoutMs: 1_000, ...(helperPid !== undefined ? { expectedPid: helperPid } : {}) })
      .catch(() => undefined);
  }
  throw new DriverError({ message: `${targetApp} is not running` });
}

export function makeHelperDriver(supervisor: HelperSupervisor): Layer.Layer<Driver> {
  const toEffect = <T>(work: () => Promise<T>): Effect.Effect<T, DriverError> =>
    Effect.tryPromise({
      try: work,
      catch: (err) => (err instanceof DriverError ? err : new DriverError({ message: err instanceof Error ? err.message : String(err) })),
    });
  const sessionFor = (targetApp: string, meta?: CallMeta) => meta?.sessionKey ?? targetApp;
  const observeBase = (targetApp: string, meta?: CallMeta) => ({
    targetApp,
    sessionKey: sessionFor(targetApp, meta),
    ensureLease: true,
    ...(meta?.windowId !== undefined ? { windowId: meta.windowId } : {}),
  });

  return Layer.succeed(Driver, {
    kind: 'helper',
    permissions: () =>
      toEffect(async () => parseHelperPermissions(await supervisor.request('status', {}))).pipe(
        Effect.orElseSucceed((): Permissions => ({ accessibility: 'not-checked', screen: 'not-checked' })),
      ),
    clipboardRead: () => toEffect(async () => {
      const items = await supervisor.request('clipboard_read', {});
      if (!Array.isArray(items)) throw new Error('Invalid clipboard response');
      return items.map(item => {
        const value = asJsonObject(item);
        if (typeof value?.format !== 'string' || typeof value.data !== 'string') throw new Error('Invalid clipboard item');
        return { format: value.format, data: value.data };
      });
    }),
    displays: () => toEffect(async () => parseHelperDisplays(await supervisor.request('displays', {}))),
    createDisplay: (opts) =>
      toEffect(async () => {
        const res = await supervisor.request('create_display', {
          ...(opts.width !== undefined ? { width: opts.width } : {}),
          ...(opts.height !== undefined ? { height: opts.height } : {}),
          ...(opts.hiDpi !== undefined ? { hi_dpi: opts.hiDpi } : {}),
          ...(opts.name !== undefined ? { name: opts.name } : {}),
        });
        const display = parseDisplay(asJsonObject(res)?.display ?? res);
        if (!display) throw new Error('create_display returned no display info');
        return display;
      }),
    removeDisplay: (displayId) =>
      toEffect(async () => Boolean(asJsonObject(await supervisor.request('remove_display', { display_id: displayId }))?.removed)),
    apps: () => toEffect(async () => parseHelperApps(await supervisor.request('apps', {}))),
    ...(process.platform === 'darwin' ? {
      settle: (targetApp: string, meta: CallMeta, ms: number) =>
        toEffect(() => supervisor.settle(sessionFor(targetApp, meta), meta.windowId, ms)),
    } : {}),
    windows: (targetApp, meta) =>
      toEffect(() => supervisor.windows({ targetApp, sessionKey: sessionFor(targetApp, meta) })),
    open: (targetApp, meta) =>
      toEffect(async () => {
        const lease: LeaseOptions = {
          targetApp,
          bundleId: targetApp,
          sessionKey: sessionFor(targetApp, meta),
          ...(meta?.openPaths?.length ? { openPaths: meta.openPaths } : {}),
        };
        const running = meta?.running ?? parseHelperApps(await supervisor.request('apps', {}))
          .some(a => a.running && normalizeAppId(a.id) === normalizeAppId(targetApp));
        if (running) {
          await supervisor.startLease(lease);
        } else {
          await openClosedApp(supervisor, targetApp, lease);
        }
      }),
    read: (targetApp, surface: Surface, meta) =>
      toEffect(async () =>
        parseHelperTree(
          await supervisor.observe({
            ...observeBase(targetApp, meta),
            surface,
            ...(meta?.query !== undefined ? { query: meta.query } : {}),
            ...(meta?.disableDiffing !== undefined ? { disableDiffing: meta.disableDiffing } : {}),
            ...(meta?.whole !== undefined ? { whole: meta.whole } : {}),
            ...(meta?.recordBaseline !== undefined ? { recordBaseline: meta.recordBaseline } : {}),
          }),
        ),
      ),
    readText: (targetApp, pin, opts, meta) =>
      toEffect(() => supervisor.readText({ targetApp, sessionKey: sessionFor(targetApp, meta), ...pin, ...opts })),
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
          ...observeBase(targetApp, meta),
          includeScreenshot: true,
          ...(meta?.region ? { region: meta.region } : {}),
          disableDiffing: meta?.disableDiffing ?? true,
          recordBaseline: meta?.recordBaseline ?? false,
        });
        const shot = parseHelperShot(asJsonObject(reply)?.screenshot);
        const tree = parseHelperTree(reply);
        return {
          ...shot,
          ...(tree.screenshotRegion ? { region: tree.screenshotRegion } : {}),
          tree: {
            ...tree,
            imageWidth: tree.imageWidth ?? shot.width,
            imageHeight: tree.imageHeight ?? shot.height,
          },
        };
      }),
  });
}
