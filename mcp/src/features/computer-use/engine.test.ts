import assert from 'node:assert/strict';
import { test } from 'node:test';
import { Effect, Layer } from 'effect';
import { handle } from '../../domain/agent-mcp.ts';
import { createComputerMcpServer } from '../../host/computer-use-mcp.ts';
import { Driver, DriverError, type ActionOutcome, type AppInfo, type AppWindow, type Node, type Tree } from './driver.ts';
import { createComputerEngine, mayOpenDialog } from './engine.ts';
import { recordRead, resolveReadRef, type Read } from './render.ts';
import type { HelperSupervisor } from './supervisor.ts';

const CARD = /4111[\s-]?1111[\s-]?1111[\s-]?1111/;
const app: AppInfo = { id: 'com.test.editor#42', name: 'Editor', signer: '', running: true };

const button = (id: string, label: string): Node => ({ id, role: 'AXButton', label, depth: 0, verbs: ['click'] });

function fakeDriver(opts: {
  readonly nodes?: readonly Node[];
  readonly windows?: readonly AppWindow[];
  readonly act?: () => Effect.Effect<ActionOutcome, DriverError>;
}) {
  const tree: Tree = { title: 'Checkout', windowId: 1, traversalComplete: true, nodes: opts.nodes ?? [] };
  return Layer.succeed(Driver, {
    kind: 'memory',
    permissions: () => Effect.succeed({ accessibility: 'granted', screen: 'granted' }),
    apps: () => Effect.succeed([app]),
    windows: () => Effect.succeed(opts.windows ?? []),
    open: () => Effect.void,
    read: () => Effect.succeed(tree),
    act: () => opts.act?.() ?? Effect.succeed({ effect: 'confirmed', evidence: { kind: 'value_readback', detail: 'ok' } }),
    screenshot: () => Effect.succeed({ data: 'AA==', mimeType: 'image/png', width: 10, height: 10, tree }),
  });
}

test('action summaries, failures and pauses never echo a card number from a label (TEAR-01)', async () => {
  const outcomes: (() => Effect.Effect<ActionOutcome, DriverError>)[] = [
    () => Effect.succeed({ effect: 'confirmed', evidence: { kind: 'value_readback', detail: 'ok' } }),
    () => Effect.succeed({ effect: 'suspected_noop' }),
    () => Effect.fail(new DriverError({ message: 'helper broke' })),
  ];
  for (const act of outcomes) {
    const engine = createComputerEngine(fakeDriver({ nodes: [button('1', 'Pay 4111 1111 1111 1111')], act }), {
      scrubCards: true,
      findInstalled: async () => undefined,
    });
    await engine.execute({ action: 'read', app: 'Editor' }, 'r');
    for (const readback of ['none', 'full'] as const) {
      const res = await engine.execute({ action: 'click', app: 'Editor', ref: 'e1', readback }, 'c');
      assert.doesNotMatch(res.text, CARD, res.text);
    }
    await engine.close();
  }
});

test('a card number in a sibling window title blocks the screenshot it was found during (TEAR-02)', async () => {
  const engine = createComputerEngine(
    fakeDriver({
      windows: [
        { id: 1, title: 'Checkout', focused: true, minimized: false },
        { id: 2, title: 'Card 4111 1111 1111 1111', focused: false, minimized: false },
      ],
    }),
    { scrubCards: true, findInstalled: async () => undefined },
  );
  const res = await engine.execute({ action: 'screenshot', app: 'Editor', ocr: true }, 's');
  assert.equal(res.images, undefined);
  assert.equal(res.isError, true);
  assert.equal(res.code, 'sensitive-screen');
  assert.doesNotMatch(res.text, CARD);
});

test('stop({ app }) with a PID-stripped alias drops that app’s cached reads (TEAR-12)', async () => {
  const engine = createComputerEngine(fakeDriver({ nodes: [button('1', 'OK')] }), { findInstalled: async () => undefined });
  await engine.execute({ action: 'read', app: 'Editor' }, 'r');
  await engine.execute({ action: 'stop', app: 'com.test.editor' }, 's');
  const res = await engine.execute({ action: 'click', app: 'Editor', ref: 'e1', readback: 'none' }, 'c');
  assert.equal(res.code, 'unknown-ref', res.text);
});

test('native refusals carry their block and code; uncertain or no-op single steps are errors', async () => {
  const cases: [ActionOutcome | DriverError, string | undefined, string | undefined, RegExp][] = [
    [new DriverError({ code: 'password_field', message: 'secret field' }), 'person', 'password_field', /ask the user/],
    [new DriverError({ code: 'blocked_key_chord', message: 'lock chord' }), 'key', 'blocked_key_chord', /shortcut/],
    [new DriverError({ code: 'blocked_app', message: 'off limits' }), 'blocked', 'blocked_app', /off limits/],
    [new DriverError({ code: 'foreground_busy', message: 'another window kept it' }), 'foreground', 'foreground_busy', /^Editor could not take the foreground: another window kept it\.\r?\n/],
    [new DriverError({ code: 'human_cancelled', message: 'cancelled' }), 'stopped', 'human_cancelled', /stopped/],
    [new DriverError({ code: 'stale_element', message: 'gone' }), 'failed', 'stale_element', /before retrying/],
    [new DriverError({ code: 'background_unavailable', message: 'external/shared Xvfb' }), 'failed', 'background_unavailable', /external\/shared Xvfb.*app\.foreground\(\).*app\.endForeground\(\)/s],
    [{ effect: 'suspected_noop' }, 'suspected_noop', undefined, /Paused/],
    [{ effect: 'unverifiable', deliveryUncertain: true }, 'delivery_uncertain', undefined, /Paused/],
  ];
  for (const [outcome, code, refusal, text] of cases) {
    const engine = createComputerEngine(
      fakeDriver({
        nodes: [button('1', 'Submit')],
        act: () => (outcome instanceof DriverError ? Effect.fail(outcome) : Effect.succeed(outcome)),
      }),
      { findInstalled: async () => undefined },
    );
    await engine.execute({ action: 'read', app: 'Editor' }, 'r');
    const res = await engine.execute({ action: 'click', app: 'Editor', ref: 'e1', readback: 'none' }, 'c');
    assert.equal(res.isError, true, res.text);
    assert.equal(res.code, code, res.text);
    assert.equal(res.refusal, refusal, res.text);
    assert.match(res.text, text);
  }
  const clean = createComputerEngine(
    fakeDriver({ nodes: [button('1', 'Submit')], act: () => Effect.succeed({ effect: 'unverifiable' }) }),
    { findInstalled: async () => undefined },
  );
  await clean.execute({ action: 'read', app: 'Editor' }, 'r');
  const res = await clean.execute({ action: 'click', app: 'Editor', ref: 'e1', readback: 'none' }, 'c');
  assert.equal(res.isError, undefined, 'a clean dispatch without readback stays a success');
});

test('repl scripts stop on a suspected no-op, read e.code, and never leave foreground on after a throw', async (t) => {
  let ends = 0;
  let acts = 0;
  const supervisor = {
    nativeStop: () => ({ generation: 0, stopped: false }),
    activeLeases: () => [],
    beginForeground: async () => ({ active: true, targetApp: 'Editor' }),
    endForeground: async () => {
      ends += 1;
    },
    stopLease: async () => undefined,
    shutdown: async () => undefined,
  } as unknown as HelperSupervisor;
  const server = await createComputerMcpServer({
    supervisor,
    findInstalled: async () => undefined,
    driver: fakeDriver({
      nodes: [button('1', 'Submit'), button('2', 'Confirm')],
      act: () => {
        acts += 1;
        return Effect.succeed({ effect: 'suspected_noop' });
      },
    }),
  });
  t.after(() => server.close());
  let id = 0;
  const repl = async (code: string) => {
    const reply = (await Effect.runPromise(
      handle(server.target, 'engine-test', 'tools/call', { name: 'repl', arguments: { code } }, ++id),
    )) as { content?: { text?: string }[]; isError?: boolean };
    return { text: reply.content?.[0]?.text ?? '', isError: reply.isError === true };
  };
  await Effect.runPromise(handle(server.target, 'engine-test', 'initialize', {}, ++id));

  const caught = await repl(`
    const app = computer.getApp("Editor");
    await app.read();
    try {
      await app.click("e1");
      await app.click("e2");
      return "submitted twice";
    } catch (e) {
      return e.code + "|" + (e.message.startsWith("computah-error") ? "raw" : "clean");
    }
  `);
  assert.equal(caught.text, 'suspected_noop|clean');
  assert.equal(acts, 1, 'the second click never runs');

  const kept = await repl('await computer.getApp("Editor").foreground(); return "ok";');
  assert.equal(kept.isError, false, kept.text);
  assert.equal(ends, 0, 'a successful script may keep foreground');

  const thrown = await repl('await computer.getApp("Editor").foreground(); throw new Error("boom");');
  assert.equal(thrown.isError, true);
  assert.equal(ends, 1, 'a failed script releases the foreground it entered');
});

test('structured lookup keeps the observed tail, not inherited refs or nodes outside a query', () => {
  const nodes = [button('1', 'Publish later'), button('2', 'Publish'), button('3', 'Inherited')];
  const tree: Tree = { title: 'Form', nodes, shownNodes: 1, totalNodes: 2, truncated: true, outputMode: 'full' };
  const render = (input: Tree) => recordRead(new Map(), () => '1', app, 'window', input, String);
  const result = render(tree);
  assert.doesNotMatch(result.text, /e2|Inherited/);
  assert.deepEqual((result.details.nodes as { label: string }[]).map(node => node.label), ['Publish later', 'Publish']);
  const filtered = render({ ...tree, outputMode: 'query_projection', treeMarkdown: '[1] Publish later' });
  assert.equal((filtered.details.nodes as unknown[]).length, 1);
});

test('bare refs stay ambiguous after a query read, and calibration never inherits stale scale or drift (TEAR-11, TEAR-13)', () => {
  const reads = new Map<string, Read>();
  let seq = 0;
  const record = (t: Partial<Tree>) =>
    recordRead(reads, () => String(++seq), app, 'window', { title: 'w', nodes: [], ...t }, (s) => s);
  const latest = () => [...reads.values()].at(-1)!;

  record({ windowId: 1, nodes: [button('1', 'Cancel'), button('2', 'OK')] });
  record({ windowId: 1, outputMode: 'query_projection', nodes: [button('2', 'OK')] });
  record({ windowId: 2, nodes: [button('3', 'Back'), button('4', 'Next')] });
  assert.equal(resolveReadRef(reads, 'e2', 'Editor'), undefined);

  const bounds = { x: 0, y: 0, width: 400, height: 300 };
  record({ windowId: 9, bounds, imageWidth: 800, imageHeight: 600, scaleX: 0.5, scaleY: 0.5 });
  record({ windowId: 9, bounds });
  assert.equal(latest().nativeScaleX, 0.5, 'a scale-less read keeps the native scale it inherits');
  record({ windowId: 9, bounds, scaleX: 1, scaleY: 1 });
  assert.equal(latest().scaleX, 1, 'a fresh 1x read never takes the stale 2x calibration');
  assert.equal(latest().imageWidth, undefined);

  record({ windowId: 10, bounds, imageWidth: 800, imageHeight: 600, scaleX: 0.5, scaleY: 0.5 });
  record({ windowId: 10, bounds: { ...bounds, width: 400.9 } });
  assert.equal(latest().imageWidth, 800);
  record({ windowId: 10, bounds: { ...bounds, width: 401.8 } });
  assert.equal(latest().imageWidth, undefined, 'drift is measured from the calibrated screenshot, not chained');
});

test('select/selectText object-ref overloads, find() query fallback, and opened-window note after unverifiable click', async (t) => {
  let lastStep: { verb: string; value?: string; text?: string; mode?: string } | undefined;
  let dialogOpen = false;
  const driver = Layer.succeed(Driver, {
    kind: 'memory',
    permissions: () => Effect.succeed({ accessibility: 'granted', screen: 'granted' }),
    apps: () => Effect.succeed([app]),
    open: () => Effect.void,
    windows: () =>
      Effect.succeed([
        { id: 1, title: 'Main', bounds: { x: 0, y: 0, width: 800, height: 600 }, focused: !dialogOpen, minimized: false },
        ...(dialogOpen
          ? [{ id: 2, title: 'Reconcile', bounds: { x: 100, y: 100, width: 400, height: 300 }, focused: true, minimized: false }]
          : []),
      ]),
    read: (_app, _surface, meta) => {
      const offscreen = meta?.query === 'Offscreen';
      return Effect.succeed({
        windowId: offscreen ? 1 : meta?.windowId ?? 1, title: 'Main', leaseId: 'l1', snapshotId: offscreen ? 's2' : 's1',
        nodes: offscreen ? [button('9', 'Offscreen Attachment')] : [
          { id: '1', role: 'AXPopUpButton', label: 'Team', value: 'Choose', depth: 1, verbs: ['select'] },
          { id: '2', role: 'AXTextField', label: 'Note', value: 'hello world', depth: 1, verbs: ['type', 'select_text'] },
          button('3', 'Open Dialog'),
        ],
      });
    },
    screenshot: () => Effect.succeed({ mimeType: 'image/jpeg', data: 'AA==', width: 800, height: 600 }),
    act: (_app, step) => {
      lastStep = step as { verb: string; value?: string; text?: string };
      if (step.verb === 'click') {
        dialogOpen = true;
        return Effect.succeed({ effect: 'unverifiable' as const, summary: 'AXPress dispatched' });
      }
      return Effect.succeed({
        effect: 'confirmed' as const,
        evidence: { kind: 'value_readback' as const, detail: 'ok' },
      });
    },
  });
  const server = await createComputerMcpServer({ driver });
  t.after(() => server.close());
  let reqId = 0;
  await Effect.runPromise(handle(server.target, 'ergonomics', 'initialize', {}, ++reqId));
  const repl = async (code: string) => {
    const reply = (await Effect.runPromise(
      handle(server.target, 'ergonomics', 'tools/call', { name: 'repl', arguments: { code } }, ++reqId),
    )) as { content?: { text?: string }[]; isError?: boolean };
    return { text: reply.content?.[0]?.text ?? '', notice: reply.content?.[1]?.text, isError: reply.isError ?? false };
  };

  const res = await repl(`
    const a = computer.getApp("Editor");
    await a.read();
    await a.select({ ref: "@1:e1" }, "Research");
    return "ok";
  `);
  assert.equal(res.isError, false, res.text);
  assert.equal(lastStep?.verb, 'select');
  assert.equal(lastStep?.value, 'Research');

  const st = await repl(`
    const a = computer.getApp("Editor");
    await a.selectText({ ref: "@1:e2" }, "hello");
    return "ok";
  `);
  assert.equal(st.isError, false, st.text);
  assert.equal(lastStep?.verb, 'select_text');
  assert.equal(lastStep?.text ?? lastStep?.value, 'hello');
  const separate = await repl(`
    const editor = computer.getApp("Editor");
    const [field] = await editor.find('Note', { windowId: 9 });
    await editor.selectText('@1:e2', 'hello');
    await editor.type(field, 'Maple');
  `);
  assert.equal(separate.isError, false, separate.text);
  assert.equal(lastStep?.verb, 'type');
  assert.notEqual(lastStep?.mode, 'keys');

  const found = await repl(`
    const hits = await computer.getApp("Editor").find("Offscreen");
    return JSON.stringify(hits.map((h) => h.label));
  `);
  assert.equal(found.isError, false, found.text);
  assert.match(found.text, /Offscreen Attachment/);

  const explicit = await repl(`return await computer.getApp("Editor").click({ ref: "@1:e3" });`);
  assert.equal(explicit.isError, false, explicit.text);
  assert.match(explicit.text, /Opened window in Editor: id=2 “Reconcile”/);
  dialogOpen = false;
  const clicked = await repl(`
    const editor = computer.getApp("Editor");
    const [button] = await editor.find("Open Dialog");
    await editor.click(button);
  `);
  assert.equal(clicked.isError, false, clicked.text);
  assert.match(clicked.text, /Opened window in Editor: id=2 “Reconcile”/);
  assert.doesNotMatch(clicked.text, /Offscreen Attachment|hello world/);
  assert.equal(clicked.notice, undefined);
  assert.equal((await repl('return await computer.getApp("Editor").wait(50)')).text, 'Waited 50 ms.');
  for (const input of ['press("Enter")', 'type("test")', 'paste("test")']) {
    const stale = await repl(`await computer.getApp("Editor").${input};`);
    assert.equal(stale.isError, true, stale.text);
    assert.match(stale.text, /New window in Editor: id=2 .*No input sent/);
    assert.equal(lastStep?.verb, 'click');
  }
  dialogOpen = false;
  const batch = await repl(`
    const editor = computer.getApp("Editor");
    const [button] = await editor.find("Open Dialog");
    return await editor.batch([{ action: "click", ref: button.ref }, { action: "press", key: "F6" }]);
  `);
  assert.equal(batch.isError, true, batch.text);
  assert.match(batch.text, /Did 1 of 2 steps. No further input sent/);
  assert.match((await repl('await computer.getApp("Editor").press("F6")')).text, /No input sent/);
  assert.equal(lastStep?.verb, 'click');
  dialogOpen = false;
  assert.match((await repl('return await computer.getApp("Editor").wait(50, { readback: "full" })')).text, /Open Dialog/);
  const normal = await repl('return await computer.getApp("Editor").batch([{action:"press",key:"F6"},{action:"press",key:"F7"}])');
  assert.match(normal.text, /Did 2 of 2 steps/);
  const compound = await repl(`
    const editor = computer.getApp("Editor");
    await editor.click((await editor.find("Open Dialog"))[0]);
    return { title: (await editor.readNodes({ windowId: 1 })).title };
  `);
  assert.deepEqual(JSON.parse(compound.text), { title: 'Main' });
  assert.match(compound.notice ?? '', /Opened window in Editor: id=2 “Reconcile”/);
  assert.equal((await repl('return 1;')).notice, undefined);
});

test('opened-window note diffs window ids: renames never fire, late sheets from menu chords do, no "in X in X" (Revyl B5/B9)', async () => {
  const main = { id: 1, title: 'Untitled', bounds: { x: 0, y: 0, width: 800, height: 600 }, focused: true, minimized: false };
  const other = { id: 7, title: 'Notes', bounds: { x: 900, y: 0, width: 600, height: 400 }, focused: false, minimized: false };
  let windows: AppWindow[] = [main, other];
  let windowCalls = 0;
  let onWindows: (call: number) => void = () => {};
  let actResult: ActionOutcome = { effect: 'unverifiable', summary: 'AXPress dispatched' };
  let onAct = () => {};
  const tree: Tree = { title: 'Untitled', windowId: 1, traversalComplete: true, leaseId: 'l1', snapshotId: 's1', nodes: [button('1', 'Save')] };
  const engine = createComputerEngine(
    Layer.succeed(Driver, {
      kind: 'memory',
      permissions: () => Effect.succeed({ accessibility: 'granted', screen: 'granted' }),
      apps: () => Effect.succeed([app]),
      windows: () => Effect.sync(() => (onWindows(++windowCalls), windows)),
      open: () => Effect.void,
      read: () => Effect.succeed(tree),
      act: () => Effect.sync(() => (onAct(), actResult)),
      screenshot: () => Effect.succeed({ data: 'AA==', mimeType: 'image/png', width: 10, height: 10, tree }),
    }),
    { findInstalled: async () => undefined },
  );
  try {
    await engine.execute({ action: 'read', app: 'Editor' }, 'r');

    // Save renames window 1 and nothing new appears: no note, even though window 7 was never read before.
    onAct = () => {
      windows = [{ ...main, title: 'saved.txt' }, other];
    };
    const saved = await engine.execute({ action: 'click', app: 'Editor', ref: 'e1', readback: 'none' }, 'c1');
    assert.equal(saved.isError ?? false, false, saved.text);
    assert.doesNotMatch(saved.text, /Opened window/, saved.text);
    assert.doesNotMatch(saved.text, /in Editor in Editor/, saved.text);

    // cmd+s resolves to "Save…" and the sheet attaches only after the first post-action poll.
    windows = [main, other];
    actResult = { effect: 'unverifiable', summary: 'dispatched via AXMenuItem "Save…"' };
    onAct = () => {
      const attachAt = windowCalls + 2;
      onWindows = (call) => {
        if (call >= attachAt) windows = [main, other, { id: 9, title: '', bounds: { x: 100, y: 22, width: 600, height: 400 }, focused: true, minimized: false }];
      };
    };
    const pressed = await engine.execute({ action: 'press', app: 'Editor', key: 's', modifiers: ['cmd'], readback: 'none' }, 'p1');
    assert.equal(pressed.isError ?? false, false, pressed.text);
    assert.match(pressed.text, /^Press cmd\+s in Editor \(dispatched via AXMenuItem "Save…"\)\./, pressed.text);
    assert.doesNotMatch(pressed.text, /in Editor in Editor/, pressed.text);
    assert.match(pressed.text, /Opened window in Editor: id=9 \(untitled sheet or dialog 600×400\)/, pressed.text);
    assert.doesNotMatch(pressed.text, /id=7|id=1\b/, pressed.text);
  } finally {
    await engine.close();
  }

  assert.equal(mayOpenDialog({ what: 'click AXButton “Save As…”' }, ''), true);
  assert.equal(mayOpenDialog({ what: 'press cmd+s in Editor' }, 'dispatched via AXMenuItem "Save..."'), true);
  assert.equal(mayOpenDialog({ what: 'press escape in Editor' }, 'key chord delivered'), false);
});
