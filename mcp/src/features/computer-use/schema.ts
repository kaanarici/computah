import { Schema } from 'effect';
import { normalizeToolSchema, type JsonSchema } from '../../contracts/json.ts';
import { readWindowId } from './protocol.ts';

export const WINDOW_CONTROLS = ['minimize', 'restore', 'hide', 'show', 'raise', 'maximize', 'close', 'quit'] as const;
export const isWindowControl = (verb: string) => WINDOW_CONTROLS.some(v => v === verb);

export const VERBS = [
  ...WINDOW_CONTROLS,
  'click',
  'hover',
  'drag',
  'input',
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
] as const;

const PointSchema = Schema.Struct({ x: Schema.Finite, y: Schema.Finite });
const RectSchema = Schema.Struct({
  x: Schema.Finite,
  y: Schema.Finite,
  width: Schema.Finite,
  height: Schema.Finite,
});
const SelectionModeSchema = Schema.Literals(['select', 'before', 'after']);
const ModifiersSchema = Schema.Array(Schema.Literals(['ctrl', 'alt', 'shift', 'cmd'])).check(Schema.isMaxLength(4));
const ExpectationText = Schema.String.check(
  Schema.isMinLength(1),
  Schema.isMaxLength(300),
  Schema.makeFilter((s) => s.trim().length > 0),
);
const SettleMs = Schema.optionalKey(Schema.Int.check(Schema.isBetween({ minimum: 0, maximum: 3000 })));

export const Expectation = Schema.Union([
  Schema.Struct({
    kind: Schema.Literal('text'),
    text: ExpectationText,
    state: Schema.optionalKey(Schema.Literals(['present', 'absent'])),
    timeoutMs: SettleMs,
  }),
  Schema.Struct({
    kind: Schema.Literal('checked'),
    label: ExpectationText,
    checked: Schema.Boolean,
    timeoutMs: SettleMs,
  }),
]).annotate({
  description:
    'Verify a single action in the same window using its readback. Text can be present or absent. Checked needs a unique exact label. Optional settle timeout in ms (750 default, 0 means read once).',
});

export const ClipboardFormat = Schema.Literals(['text', 'markdown', 'html', 'png', 'jpeg', 'tiff', 'fileUrl']);
export type ClipboardFormat = typeof ClipboardFormat.Type;
const Ms = Schema.Int.check(Schema.isBetween({ minimum: 0, maximum: 4000 }));
const InputEvent = Schema.Union([
  Schema.Struct({ op: Schema.Literals(['keyDown','keyUp']), key: Schema.String }),
  Schema.Struct({ op: Schema.Literals(['mouseDown','mouseUp']), button: Schema.optionalKey(Schema.Literals(['left','middle','right'])) }),
  Schema.Struct({ op: Schema.Literal('mouseMove'), x: Schema.Finite, y: Schema.Finite, control: Schema.optionalKey(PointSchema), ms: Schema.optionalKey(Ms) }),
  Schema.Struct({ op: Schema.Literal('mouseMoveBy'), dx: Schema.Finite, dy: Schema.Finite, ms: Schema.optionalKey(Ms) }),
  Schema.Struct({ op: Schema.Literal('wait'), ms: Ms }),
  Schema.Struct({ op: Schema.Literal('magnify'), amount: Schema.Finite }),
  Schema.Struct({ op: Schema.Literal('rotate'), degrees: Schema.Finite }),
  Schema.Struct({ op: Schema.Literal('smartZoom') }),
  Schema.Struct({ op: Schema.Literal('swipe'), direction: Schema.Literals(['up','down','left','right']) }),
]);
const actionFields = {
  events: Schema.optionalKey(Schema.Array(InputEvent).check(Schema.isMinLength(1), Schema.isMaxLength(512))),
  format: Schema.optionalKey(ClipboardFormat),
  ref: Schema.optionalKey(Schema.String),
  text: Schema.optionalKey(Schema.String),
  key: Schema.optionalKey(Schema.String),
  value: Schema.optionalKey(Schema.String),
  checked: Schema.optionalKey(Schema.Boolean),
  direction: Schema.optionalKey(Schema.Literals(['up', 'down', 'left', 'right'])),
  amount: Schema.optionalKey(Schema.Finite),
  button: Schema.optionalKey(Schema.Literals(['left', 'right', 'middle'])),
  clicks: Schema.optionalKey(Schema.Literals([1, 2, 3])),
  modifiers: Schema.optionalKey(ModifiersSchema),
  mode: Schema.optionalKey(Schema.Literals(['value', 'keys'])),
  newlineMode: Schema.optionalKey(Schema.Literals(['enter', 'shift_enter'])),
  selectionMode: Schema.optionalKey(SelectionModeSchema),
  prefix: Schema.optionalKey(Schema.String),
  suffix: Schema.optionalKey(Schema.String),
  bounds: Schema.optionalKey(RectSchema),
  actionName: Schema.optionalKey(Schema.String),
  point: Schema.optionalKey(PointSchema),
  toRef: Schema.optionalKey(Schema.String),
  toPoint: Schema.optionalKey(PointSchema),
};
export const StepArgs = Schema.Struct({
  action: Schema.Literals(VERBS),
  app: Schema.optionalKey(Schema.String),
  ...actionFields,
});

export const Params = Schema.Struct({
  action: Schema.Literals([
    'clipboard_read', 'clipboard_write', 'paste_clipboard', 'displays', 'create_display', 'remove_display', 'apps', 'open', 'windows', 'read', 'read_text',
    'dialog', 'upload', 'downloads', 'watch_downloads',
    ...VERBS, 'invoke_menu', 'batch', 'wait', 'screenshot', 'foreground', 'end_foreground', 'stop',
  ]),
  app: Schema.optionalKey(Schema.String),
  surface: Schema.optionalKey(Schema.Literals(['desktop', 'window', 'focused', 'menubar', 'menu', 'sheet', 'popover', 'alert'])),
  disableDiffing: Schema.optionalKey(Schema.Boolean),
  emit: Schema.optionalKey(Schema.Boolean),
  path: Schema.optionalKey(Schema.Array(ExpectationText).check(Schema.isMinLength(1), Schema.isMaxLength(16))),
  openPaths: Schema.optionalKey(Schema.Array(Schema.String).check(Schema.isMaxLength(16))),
  whole: Schema.optionalKey(Schema.Boolean),
  tree: Schema.optionalKey(Schema.Boolean.annotate({ description: 'screenshot: also return the text read() gives.' })),
  settled: Schema.optionalKey(
    Schema.Boolean.annotate({ description: 'read or screenshot: first wait until the window stops changing, up to timeoutMs (5000).' }),
  ),
  installed: Schema.optionalKey(Schema.Boolean),
  region: Schema.optionalKey(RectSchema),
  windowId: Schema.optionalKey(
    Schema.Union([Schema.Int, Schema.String])
      .check(Schema.makeFilter((id) => readWindowId(id) !== undefined))
      .annotate({
        description:
          'ID from windows. Selects a read, screenshot, wait or foreground target. On input it cross-checks the window of the ref or screenshot.',
      }),
  ),
  query: Schema.optionalKey(Schema.String.check(Schema.isMinLength(1), Schema.isMaxLength(300))),
  ...actionFields,
  steps: Schema.optionalKey(Schema.Array(StepArgs).check(Schema.isMaxLength(10))),
  readback: Schema.optionalKey(
    Schema.Literals(['none', 'diff', 'full']).annotate({
      description:
        "Post-action observation for a verb or batch. Defaults to diff when available. 'none' skips clean readback; failures and expect still read.",
    }),
  ),
  expect: Schema.optionalKey(Expectation),
  state: Schema.optionalKey(Schema.Literals(['present', 'absent'])),
  displayId: Schema.optionalKey(Schema.Int),
  width: Schema.optionalKey(Schema.Int),
  height: Schema.optionalKey(Schema.Int),
  hiDpi: Schema.optionalKey(Schema.Boolean),
  name: Schema.optionalKey(Schema.String),
  timeoutMs: Schema.optionalKey(Schema.Int.check(Schema.isBetween({ minimum: 0, maximum: 10_000 }))),
  from: Schema.optionalKey(Schema.Int.check(Schema.isGreaterThanOrEqualTo(0))),
  length: Schema.optionalKey(Schema.Int.check(Schema.isBetween({ minimum: 1, maximum: 32_768 }))),
});

export type Params = typeof Params.Type;
export type StepArgs = typeof StepArgs.Type;
export type Expectation = typeof Expectation.Type;

export const COMPUTER_TOOL_PARAMETERS: JsonSchema = normalizeToolSchema(
  Schema.toStandardJSONSchemaV1(Params)['~standard'].jsonSchema.input({
    target: 'draft-2020-12',
  }) as unknown as JsonSchema,
);
