import assert from 'node:assert/strict';
import { test } from 'node:test';
import { Effect, Layer } from 'effect';
import { handle } from '../../domain/agent-mcp.ts';
import { createComputerMcpServer } from '../../host/computer-use-mcp.ts';
import { Driver, DriverError, type ActionOutcome, type AppInfo, type AppWindow, type Node, type Tree } from './driver.ts';
import { createComputerEngine } from './engine.ts';
import { ObservationHistory } from './history.ts';
import type { HelperSupervisor } from './supervisor.ts';

const CARD = /4111[\s-]?1111[\s-]?1111[\s-]?1111/;
const app: AppInfo = { id: 'com.test.editor#42', name: 'Editor', signer: '', running: true };

const button = (id: string, label: string): Node => ({ id, role: 'AXButton', label, depth: 0, verbs: ['click'] });

function fakeDriver(opts: {
  readonly apps?: () => readonly AppInfo[];
  readonly captures?: boolean[];
  readonly read?: (windowId?: Tree['windowId']) => Effect.Effect<Tree, DriverError>;
  readonly nodes?: readonly Node[];
  readonly windows?: readonly AppWindow[];
  readonly act?: () => Effect.Effect<ActionOutcome, DriverError>;
}) {
  const tree: Tree = { title: 'Checkout', windowId: 1, traversalComplete: true, nodes: opts.nodes ?? [],
    ...(opts.captures ? { bounds: { x: 0, y: 0, width: 800, height: 600 } } : {}) };
  return Layer.succeed(Driver, {
    kind: 'memory',
    permissions: () => Effect.succeed({ accessibility: 'granted', screen: 'granted' }),
    apps: () => Effect.succeed(opts.apps?.() ?? [app]),
    windows: () => Effect.succeed(opts.windows ?? []),
    open: () => Effect.void,
    read: (_app, _surface, meta) => opts.read?.(meta?.windowId) ?? Effect.succeed(tree),
    act: () => opts.act?.() ?? Effect.succeed({ effect: 'confirmed', evidence: { kind: 'value_readback', detail: 'ok' } }),
    screenshot: (_app, meta) => {
      opts.captures?.push(!!meta?.includeOcr);
      return Effect.succeed({ data: 'AA==', mimeType: 'image/png', width: 10, height: 10, tree });
    },
  });
}

test('catalog rechecks retained refs and only scans installed apps once per open', async t => {
  let current = app, scans = 0, acts = 0;
  const engine = createComputerEngine(fakeDriver({
    apps: () => [current],
    nodes: [button('1', 'Save')],
    act: () => { acts++; return Effect.succeed({ effect: 'unverifiable' }); },
  }), {
    deniedApps: ['Private'],
    findInstalled: async () => { scans++; return undefined; },
  });
  t.after(() => engine.close());
  const read = await engine.execute({ action: 'read', app: app.id }, 'read');
  assert.match(read.text, /@1:e1/);
  current = { ...app, name: 'Private' };
  const refreshed = await engine.execute({ action: 'apps' }, 'refresh');
  assert.doesNotMatch(refreshed.text, /Private/);
  const click = await engine.execute({ action: 'click', ref: '@1:e1' }, 'click');
  assert.equal(click.code, 'revoked');
  assert.equal(acts, 0);
  await engine.execute({ action: 'open', app: 'Missing' }, 'missing');
  assert.equal(scans, 1);
});

test('plain screenshots skip repeat OCR without disabling card screening or text requests', async context => {
  for (const scrubCards of [false, true]) {
    const captures: boolean[] = [];
    const engine = createComputerEngine(fakeDriver({ captures }), { scrubCards, findInstalled: async () => undefined });
    context.after(() => engine.close());
    const view = { app: 'Editor', windowId: 1 };
    await engine.execute({ ...view, action: 'read' }, 'open');
    const requests: Record<string, boolean | string>[] = [{}, { ocr: true }, { query: 'Total' }, { ocr: false }];
    for (const options of requests) {
      const shot = await engine.execute({ ...view, action: 'screenshot', ...options }, 'shot');
      assert.equal(shot.images?.length, 1, shot.text);
    }
    assert.deepEqual(captures, [scrubCards, true, true, false]);
  }
});

test('action readback never substitutes an identically titled sibling for a closed target', async () => {
  for (const outcome of ['confirmed', 'suspected_noop', 'stale_element'] as const) {
    const reads: Array<Tree['windowId']> = [];
    const engine = createComputerEngine(fakeDriver({
      read: (windowId) => {
        reads.push(windowId);
        if (reads.length > 1 && windowId === 1) {
          return Effect.fail(new DriverError({ code: 'window_moved', message: 'window 1 is no longer present' }));
        }
        return Effect.succeed({ title: 'Ledger', windowId: windowId ?? 2, traversalComplete: true,
          nodes: [button('1', windowId === 1 ? 'Close' : 'Decoy')] });
      },
      act: () => outcome === 'stale_element'
        ? Effect.fail(new DriverError({ code: outcome, message: 'gone' }))
        : Effect.succeed(outcome === 'confirmed'
          ? { effect: outcome, evidence: { kind: 'value_readback', detail: 'ok' } } : { effect: outcome }),
    }), { findInstalled: async () => undefined });
    try {
      await engine.execute({ action: 'read', app: 'Editor', windowId: 1 }, 'read');
      const result = await engine.execute({ action: 'click', app: 'Editor', ref: '@1:e1', readback: 'full' }, 'click');
      assert.deepEqual(reads, [1, 1], result.text);
      assert.doesNotMatch(result.text, /Decoy/);
      assert.match(result.text, /listWindows/);
      const retry = await engine.execute({ action: 'click', app: 'Editor', ref: '@1:e1' }, 'retry');
      assert.equal(retry.code, 'unknown-ref', retry.text);
    } finally {
      await engine.close();
    }
  }
});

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

test('stop reaches the helper during a blocked batch and prevents its second action', async t => {
  const started = Promise.withResolvers<void>();
  const release = Promise.withResolvers<void>();
  let acts = 0;
  let sessionKey = '';
  const supervisor = {
    nativeStop: (key: string) => { sessionKey = key; return { generation: 0, stopped: false }; },
    activeLeases: () => [{ sessionKey, bundleId: app.id, leaseId: 'held' }],
    stopLease: async () => { release.resolve(); return true; },
    shutdown: async () => {},
  } as unknown as HelperSupervisor;
  const engine = createComputerEngine(fakeDriver({
    nodes: [button('1', 'First'), button('2', 'Next')],
    act: () => Effect.promise(async () => {
      acts++;
      started.resolve();
      await release.promise;
      return { effect: 'unverifiable' as const };
    }),
  }), { supervisor });
  t.after(() => engine.close());
  await engine.execute({ action: 'read', app: 'Editor' }, 'read');
  const batch = engine.execute({ action: 'batch', app: 'Editor', steps: ['e1', 'e2'].map(ref => ({ action: 'click', ref })) }, 'batch');
  await started.promise;
  const deadline = setTimeout(() => release.resolve(), 500);
  const stop = await engine.execute({ action: 'stop', app: 'Editor' }, 'stop');
  clearTimeout(deadline);
  assert.match(stop.text, /Requested release/);
  assert.equal((await batch).code, 'revoked');
  assert.equal(acts, 1);
});

test('native refusals carry their block and code; uncertain or no-op single steps are errors', async () => {
  const cases: [ActionOutcome | DriverError, string | undefined, string | undefined, RegExp][] = [
    [new DriverError({ code: 'password_field', message: 'secret field' }), 'person', 'password_field', /secret field/],
    [new DriverError({ code: 'blocked_key_chord', message: 'lock chord' }), 'key', 'blocked_key_chord', /lock chord/],
    [new DriverError({ code: 'blocked_app', message: 'off limits' }), 'blocked', 'blocked_app', /off limits/],
    [new DriverError({ code: 'foreground_busy', message: 'another window kept it' }), 'foreground', 'foreground_busy', /Editor.*another window kept it/],
    [new DriverError({ code: 'human_cancelled', message: 'cancelled' }), 'stopped', 'human_cancelled', /stopped/i],
    [new DriverError({ code: 'stale_element', message: 'gone' }), 'failed', 'stale_element', /gone/],
    [new DriverError({ code: 'background_unavailable', message: 'external/shared Xvfb' }), 'failed', 'background_unavailable', /external\/shared Xvfb.*app\.foreground\(\).*app\.endForeground\(\)/s],
    [{ effect: 'suspected_noop' }, 'suspected_noop', undefined, /Verify the fresh state/],
    [{ effect: 'unverifiable', deliveryUncertain: true }, 'delivery_uncertain', undefined, /Verify the fresh state/],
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

test('targeted edit failures keep the focused dialog in the REPL error without blocking recovery', async t => {
  for (const refusal of [false, true]) {
    let acts = 0;
    const windows: AppWindow[] = [];
    const server = await createComputerMcpServer({ driver: fakeDriver({
      windows,
      nodes: [
        { id: '1', label: 'Quantity', role: 'AXTextField', flags: ['settable'], depth: 0, verbs: ['type'], value: '7' },
        ...Array.from({ length: 150 }, (_, i) => button(String(i + 2), 'Other entry with a long label ' + i)),
      ],
      act: () => {
        acts++;
        for (let id = 2; id <= 7; id++) windows.push({ id, title: id === 7 ? 'Confirm' : 'Document', focused: id === 7, minimized: false });
        return refusal ? Effect.fail(new DriverError({ code: 'covered_target', message: 'Window focus changed' }))
          : Effect.succeed({ effect: 'unverifiable', deliveryUncertain: true });
      },
    }) });
    t.after(() => server.close());
    const reply = await Effect.runPromise(handle(server.target, 'dialog', 'tools/call', { name: 'repl', arguments: { code: `
      const a = computer.getApp("Editor");
      await a.read();
      try { await a.type("e1", ""); } catch (error) {
        return error.message;
      }` } }, 1));
    assert.equal(acts, 1);
    assert.match(JSON.stringify(reply), /id=7.{1,20}Confirm/);
  }
});

test('a refused window shortcut leaves a newly inspected panel actionable', async t => {
  const engine = createComputerEngine(fakeDriver({
    nodes: [button('1', 'Open')],
    act: () => Effect.fail(new DriverError({ code: 'covered_target', message: 'Focus belongs to window 2' })),
  }));
  t.after(() => engine.close());
  await engine.execute({ action: 'read', app: 'Editor', windowId: 1 }, 'read');
  const result = await engine.execute({ action: 'press', app: 'Editor', key: 'Escape', windowId: 1 }, 'key');
  assert.equal(result.refusal, 'covered_target');
});

test('a changed choice cannot inherit a stale select pin', () => {
  const pin = { leaseId: 'editor', snapshotId: 'first', elementId: 1, elementToken: 'stock' };
  const node: Node = { id: '1', role: 'AXPopUpButton', label: 'Stock', depth: 1, verbs: ['select'], value: 'Pearl', pin };
  const reads = new ObservationHistory(String);
  for (const [snapshotId, value] of [['first', 'Pearl'], ['second', 'Ink']] as const) {
    reads.record(app, { leaseId: pin.leaseId, snapshotId, title: 'Main', windowId: 1,
      nodes: [{ ...node, value, pin: { ...pin, snapshotId } }] });
  }
  assert.equal(reads.rebind(reads.resolve('@1:e1')!.read, node, 'select').node.value, 'Pearl');
});

test('repl scripts stop on a suspected no-op, read e.code, and never leave foreground on after a throw', async (t) => {
  let ends = 0;
  let acts = 0;
  let focused = false;
  const supervisor = {
    nativeStop: () => ({ generation: 0, stopped: false }),
    activeLeases: () => [],
    foregroundFor() { return focused ? { active: true, targetApp: app.name, bundleId: app.id } : null; },
    beginForeground: async () => { focused = true; return supervisor.foregroundFor('test'); },
    endForeground: async () => {
      focused = false;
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
  focused = false;
  const expired = await repl('await computer.press("F6")');
  assert.match(expired.text, /without ref needs app/);
  assert.equal(acts, 1, 'an expired grant is not an implicit input target');

  const thrown = await repl('await computer.getApp("Editor").foreground(); throw new Error("boom");');
  assert.equal(thrown.isError, true);
  assert.equal(ends, 1, 'a failed script releases the foreground it entered');
  await repl('await computer.getApp("Editor").foreground()');
  await repl('throw new Error("later failure")');
  assert.equal(ends, 2, 'failure also releases foreground retained by the previous script');
});

test('structured lookup keeps the observed tail, not inherited refs or nodes outside a query', () => {
  const nodes = [button('1', 'Publish later'), button('2', 'Publish'), button('3', 'Inherited')];
  const tree: Tree = { title: 'Form', nodes, shownNodes: 1, totalNodes: 2, truncated: true, outputMode: 'full' };
  const render = (input: Tree) => new ObservationHistory(String).record(app, input);
  const result = render(tree);
  assert.doesNotMatch(result.text, /e2|Inherited/);
  assert.deepEqual((result.details.nodes as { label: string }[]).map(node => node.label), ['Publish later', 'Publish']);
  const filtered = render({ ...tree, outputMode: 'query_projection', treeMarkdown: '[1] Publish later' });
  assert.equal((filtered.details.nodes as unknown[]).length, 1);
});

test('reordered rows cannot acquire a fresh drag pin by retaining their position', () => {
  const reads = new ObservationHistory(String);
  for (const value of ['East', 'West']) {
    const pin = { leaseId: 'table', snapshotId: value, elementId: 1, elementToken: 'row' };
    reads.record(app, { ...pin, windowId: 9, title: 'Orders',
      nodes: [{ ...button('1', ''), role: 'AXStaticText', verbs: ['drag'], value, pin }] });
  }
  const { read, node } = reads.resolve('@1:e1')!;
  assert.equal(reads.rebind(read, node, 'drag').node.value, 'East');
});

test('bare refs stay ambiguous after a query read, and calibration never inherits stale scale or drift (TEAR-11, TEAR-13)', () => {
  const reads = new ObservationHistory(String);
  const record = (t: Partial<Tree>) => reads.record(app, { title: 'w', nodes: [], ...t });
  const latest = () => reads.latest(app.id)!;

  record({ windowId: 1, nodes: [button('1', 'Cancel'), button('2', 'OK')] });
  record({ windowId: 1, outputMode: 'query_projection', nodes: [button('2', 'OK')] });
  record({ windowId: 2, nodes: [button('3', 'Back'), button('4', 'Next')] });
  assert.equal(reads.resolve('e2', 'Editor'), undefined);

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
  const pinned = { windowId: 11, leaseId: 'same', bounds };
  record({ ...pinned, generation: 1, snapshotId: 'old', imageWidth: 800, imageHeight: 600, scaleX: 0.5, scaleY: 0.5 });
  record({ ...pinned, generation: 2, snapshotId: 'new' });
  assert.equal(latest().imageWidth, undefined, 'a new lease generation needs fresh calibration');
});

test('select/selectText object-ref overloads, find() query fallback, and opened-window note after unverifiable click', async (t) => {
  let polls = 0;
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
      if (meta?.windowId === 42) {
        const ready = ++polls === 2;
        return Effect.succeed({ windowId: 42, title: 'Export', leaseId: 'l1', snapshotId: 'poll-' + polls,
          nodes: [button('8', ready ? 'Download' : 'Preparing')] });
      }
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
  assert.equal((await repl('return await computer.getApp("Editor").wait(50)')).text, 'Waited 50 ms.');
  assert.match((await repl('return await computer.getApp("Editor").wait(50, { readback: "full" })')).text, /Open Dialog/);
  const normal = await repl('return await computer.getApp("Editor").batch([{action:"press",key:"F6"},{action:"press",key:"F7"}])');
  assert.match(normal.text, /Did 2 of 2 steps/);
  const ready = await repl(`
    const result = await computer.getApp('Editor').waitFor('Download', {windowId:42, timeoutMs:1200});
    store('download', result.nodes[0]);
    return [result.windowId, result.nodes[0].label];
  `);
  assert.equal(ready.isError, false, ready.text);
  assert.deepEqual(JSON.parse(ready.text), [42, 'Download']);
  assert.equal(polls, 2);
  assert.equal((await repl("await computer.getApp('Editor').click(load('download'), {windowId:1})")).isError, true);
  const download = await repl("await computer.getApp('Editor').click(load('download'), {windowId:42})");
  assert.equal(download.isError, false, download.text);
  assert.equal(lastStep?.verb, 'click');
  assert.equal((await repl("await computer.getApp('Editor').waitFor('Download', {windowId:42, timeoutMs:80})")).isError, true);
  const absent = await repl("return (await computer.getApp('Editor').waitFor('Download', {windowId:1, state:'absent', timeoutMs:80})).title");
  assert.match(absent.text, /incomplete/i);
});

test('wait(ms) never reads a closed bound window; diff-by-default respects emit:false, menu-only notice, focus footer, and open({paths})', async t => {
  let closed = false;
  let readCalls = 0;
  let openPathsSeen: readonly string[] | undefined;
  const readMetaSeen: Array<{ disableDiffing?: boolean; recordBaseline?: boolean }> = [];
  let largeTree = false;
  let rootKind: 'window' | 'menu' | undefined;
  const server = await createComputerMcpServer({
    driver: Layer.succeed(Driver, {
      kind: 'memory',
      permissions: () => Effect.succeed({ accessibility: 'granted', screen: 'granted' }),
      apps: () => Effect.succeed([app]),
      windows: () => Effect.succeed([{ id: 10, title: 'Ledger', focused: true, minimized: false }]),
      open: (_app, meta) => {
        openPathsSeen = meta?.openPaths;
        return Effect.void;
      },
      read: (_app, _surface, meta) => {
        readCalls++;
        readMetaSeen.push({ disableDiffing: meta?.disableDiffing, recordBaseline: meta?.recordBaseline });
        if (closed && meta?.windowId === 10) return Effect.fail(new DriverError({ message: 'window 10 is no longer present' }));
        const extra = largeTree
          ? Array.from({ length: 48 }, (_, i) => button(String(i + 3), `Row ${i + 1}`))
          : [];
        return Effect.succeed({
          title: 'Ledger',
          windowId: 10,
          ...(rootKind ? { rootKind } : {}),
          traversalComplete: true,
          nodes: [
            { id: '1', role: 'AXTextField', label: 'Ending Balance', value: '100', flags: ['focused', 'settable'], depth: 0, verbs: ['type'] },
            button('2', 'OK'),
            ...extra,
          ],
        });
      },
      screenshot: () => Effect.succeed({ data: 'AA==', mimeType: 'image/png', width: 10, height: 10 }),
      act: () => {
        closed = true;
        return Effect.succeed({ effect: 'unverifiable' });
      },
    }),
  });
  t.after(() => server.close());
  let reqId = 0;
  await Effect.runPromise(handle(server.target, 'clean', 'initialize', {}, ++reqId));
  const repl = async (code: string) => {
    const reply = (await Effect.runPromise(
      handle(server.target, 'clean', 'tools/call', { name: 'repl', arguments: { code } }, ++reqId),
    )) as { content?: { text?: string }[]; isError?: boolean };
    return { text: reply.content?.[0]?.text ?? '', isError: reply.isError === true };
  };

  const opened = await repl('return await computer.getApp("Editor").open({ paths: ["/tmp/book.gnucash"] });');
  assert.equal(opened.isError, false, opened.text);
  assert.deepEqual(openPathsSeen, ['/tmp/book.gnucash']);
  assert.match(opened.text, /Focused UI element: \[@1:e1\] AXTextField “Ending Balance”/);

  // Small dialogs stay full on repeated reads
  const smallSecond = await repl('return await computer.getApp("Editor").read();');
  assert.equal(smallSecond.isError, false, smallSecond.text);
  assert.equal(readMetaSeen.at(-1)?.disableDiffing, true);

  // Quiet emit:false read on a large window must not establish baseline or emit implicit output
  largeTree = true;
  const quiet = await repl('await computer.getApp("Editor").read({ emit: false }); return "ok";');
  assert.equal(quiet.text, 'ok');
  assert.equal(readMetaSeen.at(-1)?.disableDiffing, true);
  assert.equal(readMetaSeen.at(-1)?.recordBaseline, false);

  // First visible large read stays full and establishes baseline; next visible read enables diffing
  const firstLarge = await repl('return await computer.getApp("Editor").read();');
  assert.equal(firstLarge.isError, false, firstLarge.text);
  assert.equal(readMetaSeen.at(-1)?.disableDiffing, true);
  const secondLarge = await repl('return await computer.getApp("Editor").read();');
  assert.equal(secondLarge.isError, false, secondLarge.text);
  assert.equal(readMetaSeen.at(-1)?.disableDiffing, false);
  largeTree = false;

  // Menu-only view emits clear notice
  rootKind = 'menu';
  const menu = await repl('return await computer.getApp("Editor").read();');
  assert.match(menu.text, /Only the open menu is shown/);
  rootKind = undefined;

  // Clicking OK closes dialog window 10; wait(50) on window-bound handle must NOT read window 10
  const afterClose = await repl(`
    const dlg = computer.getApp("Editor", { windowId: 10 });
    await dlg.click("e2");
    return await dlg.wait(50);
  `);
  assert.equal(afterClose.isError, false, afterClose.text);
  assert.equal(afterClose.text, 'Waited 50 ms.');
  const beforeCalls = readCalls;
  await repl('await computer.getApp("Editor", { windowId: 10 }).wait(10);');
  assert.equal(readCalls, beforeCalls);
});

test('general app guidance emits once per app on first emitted read, skips emit:false, and honors COMPUTAH_APP_GUIDANCE=0', async t => {
  const { lookupAppGuidance } = await import('./app-guidance.ts');
  assert.match(lookupAppGuidance({ id: 'org.libreoffice.script', name: 'LibreOffice' }, 'darwin')?.guidance ?? '', /Meta\+Shift\+t/);
  assert.match(lookupAppGuidance({ id: 'soffice.bin', name: 'LibreOffice' }, 'win32')?.guidance ?? '', /Control\+Shift\+t/);
  assert.match(lookupAppGuidance({ id: 'org.gnucash.Gnucash', name: 'Gnucash' }, 'darwin')?.guidance ?? '', /Reconcile/);
  assert.equal(lookupAppGuidance({ id: 'com.unknown.customapp', name: 'Custom' }, 'darwin'), undefined);

  const calcApp = { id: 'org.libreoffice.script', name: 'LibreOffice', signer: 'test', running: true };
  const server = await createComputerMcpServer({
    driver: Layer.succeed(Driver, {
      kind: 'memory',
      permissions: () => Effect.succeed({ accessibility: 'granted', screen: 'granted' }),
      apps: () => Effect.succeed([calcApp]),
      windows: () => Effect.succeed([{ id: 7, title: 'Sheet', focused: true, minimized: false }]),
      open: () => Effect.void,
      read: () => Effect.succeed({ title: 'Sheet', windowId: 7, traversalComplete: true, nodes: [button('1', 'OK')] }),
      screenshot: () => Effect.succeed({ data: 'AA==', mimeType: 'image/png', width: 10, height: 10 }),
      act: () => Effect.succeed({ effect: 'unverifiable' }),
    }),
  });
  t.after(() => server.close());
  let reqId = 0;
  await Effect.runPromise(handle(server.target, 'guide', 'initialize', {}, ++reqId));
  const repl = async (code: string) =>
    ((await Effect.runPromise(handle(server.target, 'guide', 'tools/call', { name: 'repl', arguments: { code } }, ++reqId))) as { content?: { text?: string }[] }).content?.[0]?.text ?? '';

  assert.equal(await repl('await computer.getApp("org.libreoffice.script").read({ emit: false }); return "ok";'), 'ok');
  assert.match(await repl('return await computer.getApp("org.libreoffice.script").read();'), /\[App guidance — LibreOffice\]/);
  assert.doesNotMatch(await repl('return await computer.getApp("org.libreoffice.script").read();'), /\[App guidance — LibreOffice\]/);
  const prevEnv = process.env.COMPUTAH_APP_GUIDANCE;
  process.env.COMPUTAH_APP_GUIDANCE = '0';
  try { assert.equal(lookupAppGuidance({ id: 'org.gnucash.Gnucash', name: 'Gnucash' }, 'darwin'), undefined); }
  finally { if (prevEnv === undefined) delete process.env.COMPUTAH_APP_GUIDANCE; else process.env.COMPUTAH_APP_GUIDANCE = prevEnv; }
});
