import { Context, Data, Effect, Layer } from 'effect';
import { MISSING_DRIVER_HINT } from './helper-bundle.ts';
import type { ActionReceipt, Permission, WindowId } from './protocol.ts';

// The desktop side of computer use. A driver reads apps through the accessibility tree and acts on their elements; it
// never moves the pointer or takes focus unless foreground mode was explicitly approved. Element ids are the driver's
// own and must still name the same element when an action reaches it, or the driver refuses.

export type DisplayInfo = {
  readonly id: number;
  readonly bounds: Rect;
  readonly visibleBounds: Rect;
  readonly scale: number;
  readonly isMain: boolean;
};
export type AppInfo = {
  readonly id: string;
  readonly name: string;
  readonly signer: string;
  readonly running: boolean;
};
export type AppWindow = {
  readonly id: WindowId;
  readonly title: string;
  readonly bounds?: Rect;
  readonly focused: boolean;
  readonly dialog?: boolean;
  readonly minimized: boolean;
  readonly offSpace?: boolean;
};
export type ActionOutcome = Exclude<ActionReceipt, { effect: 'refused' }>;
export type Surface = 'window' | 'focused' | 'menubar' | 'menu' | 'sheet' | 'popover' | 'alert';
export type Point = { readonly x: number; readonly y: number };
export type Rect = {
  readonly x: number;
  readonly y: number;
  readonly width: number;
  readonly height: number;
};
export type MouseButton = 'left' | 'right' | 'middle';
export type TreeOutputMode = 'full' | 'diff' | 'unchanged' | 'full_fallback' | 'query_projection';
export type Verb =
  | (typeof import('./schema.ts').WINDOW_CONTROLS)[number]
  | 'click'
  | 'hover'
  | 'drag'
  | 'input'
  | 'type'
  | 'paste'
  | 'press'
  | 'select'
  | 'select_text'
  | 'check'
  | 'scroll'
  | 'secondary_action'
  | 'expand'
  | 'collapse'
  | 'set_frame';

/** Pinned snapshot/element identity returned by a helper read so stale refs genuinely fail closed against Rust. */
export type ElementPin = {
  readonly leaseId: string;
  readonly snapshotId: string;
  readonly generation?: number;
  readonly elementId: number;
  readonly elementToken: string;
};

/** Pinned snapshot identity for window-level `press` or coordinate (`point`) targets. */
export type SnapshotPin = {
  readonly leaseId: string;
  readonly snapshotId: string;
  readonly generation?: number;
};

export type Node = {
  readonly id: string;
  readonly role: string;
  readonly label: string;
  readonly value?: string;
  readonly secure?: boolean;
  readonly sensitive?: boolean;
  readonly shortcut?: string;
  readonly depth: number;
  readonly flags?: readonly string[];
  readonly bounds?: Rect;
  readonly verbs: readonly Verb[];
  readonly secondaryActions?: readonly string[];
  readonly pin?: ElementPin;
};
export type Tree = {
  readonly title: string;
  readonly windowId?: WindowId;
  readonly nodes: readonly Node[];
  readonly bounds?: Rect;
  readonly scaleX?: number;
  readonly scaleY?: number;
  readonly imageWidth?: number;
  readonly imageHeight?: number;
  readonly snapshotId?: string;
  readonly leaseId?: string;
  readonly generation?: number;
  readonly outputMode?: TreeOutputMode;
  readonly rootKind?: 'window' | 'menu';
  readonly treeMarkdown?: string;
  readonly traversalComplete?: boolean;
  readonly incompleteReason?: string;
  readonly truncated?: boolean;
  readonly shownNodes?: number;
  readonly totalNodes?: number;
  readonly captureBackend?: string;
  readonly screenshotRegion?: Rect;
};
export type Shot = {
  readonly tree?: Tree;
  readonly data: string;
  readonly mimeType: 'image/png' | 'image/jpeg';
  readonly width: number;
  readonly height: number;
  readonly captureBackend?: string;
  readonly region?: Rect;
};
export type ReadTextResult = {
  readonly text: string;
  readonly from: number;
  readonly length: number;
  readonly totalChars?: number;
  readonly truncated: boolean;
};
export type Permissions = { readonly accessibility: Permission; readonly screen: Permission };
export type Step = {
  readonly events?: import('./schema.ts').StepArgs['events'];
  readonly format?: import('./schema.ts').ClipboardFormat;
  readonly verb: Verb | 'invoke_menu';
  readonly path?: readonly string[];
  readonly node?: string;
  readonly value?: string;
  readonly button?: MouseButton;
  readonly clicks?: 1 | 2 | 3;
  readonly modifiers?: readonly string[];
  readonly mode?: 'value' | 'keys';
  readonly newlineMode?: 'enter' | 'shift_enter';
  readonly selectionMode?: 'select' | 'before' | 'after';
  readonly prefix?: string;
  readonly suffix?: string;
  readonly bounds?: Rect;
  readonly amount?: number;
  readonly actionName?: string;
  readonly point?: Point;
  readonly toNode?: string;
  readonly toPoint?: Point;
  readonly pin?: ElementPin;
  readonly toPin?: ElementPin;
  readonly snapshotPin?: SnapshotPin;
  readonly nodeFlags?: readonly string[];
  readonly nodeSecondaryActions?: readonly string[];
};
export type CallMeta = {
  readonly sessionKey?: string;
  readonly recordBaseline?: boolean;
  readonly query?: string;
  readonly actionId?: string;
  readonly windowId?: WindowId;
  readonly disableDiffing?: boolean;
  readonly whole?: boolean;
  readonly region?: Rect;
};

/** A driver failure; `code` is the helper's typed refusal or error code when it sent one (e.g. `stale_element`). */
export class DriverError extends Data.TaggedError('DriverError')<{
  readonly message: string;
  readonly code?: string;
}> {}

export class Driver extends Context.Service<
  Driver,
  {
    readonly kind: 'none' | 'memory' | 'helper';
    readonly permissions: () => Effect.Effect<Permissions>;
    readonly clipboardRead?: () => Effect.Effect<readonly { format: string; data: string }[], DriverError>;
    readonly displays?: () => Effect.Effect<readonly DisplayInfo[], DriverError>;
    readonly createDisplay?: (opts: {
      readonly width?: number;
      readonly height?: number;
      readonly hiDpi?: boolean;
      readonly name?: string;
    }) => Effect.Effect<DisplayInfo, DriverError>;
    readonly removeDisplay?: (displayId: number) => Effect.Effect<boolean, DriverError>;
    readonly apps: () => Effect.Effect<readonly AppInfo[], DriverError>;
    readonly settle?: (app: string, meta: CallMeta, timeoutMs: number) => Effect.Effect<boolean, DriverError>;
    readonly windows: (app: string, meta: CallMeta) => Effect.Effect<readonly AppWindow[], DriverError>;
    readonly open: (
      app: string,
      meta?: CallMeta & { readonly running?: boolean; readonly openPaths?: readonly string[] },
    ) => Effect.Effect<void, DriverError>;
    readonly read: (app: string, surface: Surface, meta?: CallMeta) => Effect.Effect<Tree, DriverError>;
    readonly readText?: (
      app: string,
      pin: ElementPin,
      opts: { readonly from?: number; readonly length?: number },
      meta?: CallMeta,
    ) => Effect.Effect<ReadTextResult, DriverError>;
    readonly act: (app: string, step: Step, meta?: CallMeta) => Effect.Effect<ActionOutcome, DriverError>;
    readonly screenshot: (app: string, meta?: CallMeta) => Effect.Effect<Shot, DriverError>;
  }
>()('computah/Driver') {}

const none = () => Effect.fail(new DriverError({ message: MISSING_DRIVER_HINT }));

/** No desktop driver: every action fails (an OS without a helper binary, or default when uninstalled). */
export const NoDriver = Layer.succeed(Driver, {
  kind: 'none',
  permissions: () =>
    Effect.succeed({
      accessibility: process.platform === 'darwin' ? 'not-checked' : 'unsupported',
      screen: process.platform === 'darwin' ? 'not-checked' : 'unsupported',
    }),
  displays: none,
  apps: none,
  windows: none,
  open: none,
  read: none,
  act: none,
  screenshot: none,
});
