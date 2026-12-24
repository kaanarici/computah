import assert from 'node:assert/strict';
import { test, type TestContext } from 'node:test';
import { Effect, Layer } from 'effect';
import type { Json } from '../../contracts/json.ts';
import { handle } from '../../domain/agent-mcp.ts';
import { createComputerMcpServer } from '../../host/computer-use-mcp.ts';
import { Driver, DriverError, type ActionOutcome, type AppInfo, type AppWindow, type Node, type Step, type Tree } from './driver.ts';
import { createComputerEngine } from './engine.ts';
import { ObservationHistory } from './history.ts';
import { Stillness } from './settle.ts';
import type { HelperSupervisor } from './supervisor.ts';

const CARD = /4111[\s-]?1111[\s-]?1111[\s-]?1111/;
const app: AppInfo = { id: 'com.test.editor#42', name: 'Editor', signer: '', running: true };

const button = (id: string, label: string): Node => ({ id, role: 'AXButton', label, depth: 0, verbs: ['click'] });

type Fake = {
  readonly clipboardRead?: () => readonly { format: string; data: string }[];
  readonly apps?: () => readonly AppInfo[];
  readonly read?: (windowId?: Tree['windowId'], surface?: string) => Effect.Effect<Tree, DriverError>;
  readonly nodes?: readonly Node[];
  readonly windows?: readonly AppWindow[];
  readonly open?: (running?: boolean) => Effect.Effect<void, DriverError>;
  readonly act?: (step: Step) => Effect.Effect<ActionOutcome, DriverError>;
  /** Whole driver methods, for tests that need every argument. */
  readonly driver?: Partial<Driver['Service']>;
};

function fakeDriver(opts: Fake) {
  const tree: Tree = { title: 'Checkout', windowId: 1, traversalComplete: true, nodes: opts.nodes ?? [] };
  return Layer.succeed(Driver, {
    kind: 'memory',
    ...(opts.clipboardRead ? { clipboardRead: () => Effect.sync(opts.clipboardRead!) } : {}),
    permissions: () => Effect.succeed({ accessibility: 'granted', screen: 'granted' }),
    apps: () => Effect.succeed(opts.apps?.() ?? [app]),
    windows: () => Effect.succeed(opts.windows ?? []),
    open: (_app, meta) => opts.open?.(meta?.running) ?? Effect.void,
    read: (_app, surface, meta) => opts.read?.(meta?.windowId, surface) ?? Effect.succeed(tree),
    act: (_app, step) => opts.act?.(step) ?? Effect.succeed({ effect: 'confirmed', evidence: { kind: 'value_readback', detail: 'ok' } }),
    screenshot: () => Effect.succeed({ data: 'AA==', mimeType: 'image/png', width: 10, height: 10, tree }),
    ...opts.driver,
  });
}

const findInstalled = async () => undefined;

function startEngine(t: TestContext, fake: Fake, options: Parameters<typeof createComputerEngine>[1] = {}) {
  const engine = createComputerEngine(fakeDriver(fake), { findInstalled, ...options });
  t.after(() => engine.close());
  return engine;
}

test('a spreadsheet read says when the data runs past the screen', () => {
  const calc = { ...app, id: 'org.libreoffice.script', name: 'LibreOffice' };
  const read = (cells: Record<string, string>) => {
    const node = (label: string, role: string, depth: number, value?: string): Node => ({ ...button(label, label), role, depth, ...(value ? { value } : {}) });
    const nodes = [node('Book', 'AXWindow', 0), node('Sheet One', 'AXTable', 1), ...Object.entries(cells).map(([at, value]) => node(at, 'AXTextField', 2, value)),
      node('Sheets', 'AXTabGroup', 1), { ...node('One', 'AXRadioButton', 2), flags: ['selected'] }, node('Two', 'AXRadioButton', 2), node('A1', 'AXComboBox', 1, 'A1')];
    return new ObservationHistory(String).record(calc, { title: 'Book', windowId: 1, nodes }).text.split('\n').find(line => line.startsWith('Sheets'))!;
  };
  assert.match(read({ Y1: 'Name', Z1: 'Amount', Y2: 'x', Z2: '' }), /Only Y1:Z2 is on screen.*jump to AA1 and Y3 and read/);
  assert.match(read({ A1: 'Name', B1: 'Amount', A2: '', B2: '' }), /jump to C1 and read/);
  assert.doesNotMatch(read({ A1: 'Name', B1: '', A2: '', B2: '' }), /on screen/, 'everything is visible');
});

async function readEngine(t: TestContext, fake: Fake, windowId?: number, options?: Parameters<typeof createComputerEngine>[1]) {
  const engine = startEngine(t, fake, options);
  await engine.execute({ action: 'read', app: app.id, ...(windowId ? { windowId } : {}) }, 'read');
  return engine;
}

async function startRepl(t: TestContext, fake: Fake, options: Parameters<typeof createComputerMcpServer>[0] = {}) {
  const server = await createComputerMcpServer({ findInstalled, driver: fakeDriver(fake), ...options });
  t.after(() => server.close());
  await Effect.runPromise(handle(server.target, 'n', 'initialize', {}, 1));
  return async (code: string) => {
    const reply = await Effect.runPromise(handle(server.target, 'n', 'tools/call', { name: 'repl', arguments: { code } }, 2)) as
      { content?: { text?: string }[]; isError?: boolean };
    return { text: reply.content?.[0]?.text ?? '', isError: reply.isError ?? false };
  };
}

test('catalog rechecks retained refs and only scans installed apps once per open', async t => {
  let current = app, scans = 0, acts = 0;
  const engine = startEngine(t, {
    apps: () => [current],
    nodes: [button('1', 'Save')],
    act: () => { acts++; return Effect.succeed({ effect: 'unverifiable' }); },
  }, { deniedApps: ['Private'], findInstalled: async () => { scans++; return undefined; } });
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

test('open() can bring back an app this session closed that has no launcher, but not one it never saw', async t => {
  let apps = [app];
  const opened: (boolean | undefined)[] = [];
  const engine = startEngine(t, {
    apps: () => apps,
    open: running => Effect.sync(() => { opened.push(running); apps = [app]; }),
  });
  await engine.execute({ action: 'apps' }, 'apps');
  apps = [];
  const missing = await engine.execute({ action: 'open', app: 'Never Seen' }, 'missing');
  assert.match(missing.text, /No app matches/);
  assert.deepEqual(opened, []);
  await engine.execute({ action: 'open', app: app.id }, 'again');
  assert.deepEqual(opened, [false], 'the driver is asked to launch it, not to focus a running copy');
});

test('a card in accessibility text blocks the same screenshot only when scrubbing is enabled', async t => {
  for (const scrubCards of [false, true]) {
    const shot = await startEngine(t, { nodes: [button('1', 'Pay 4111 1111 1111 1111')] }, { scrubCards })
      .execute({ action: 'screenshot', app: 'Editor' }, 'shot');
    assert.equal(shot.code, scrubCards ? 'sensitive-screen' : undefined, shot.text);
    assert.equal(shot.images?.length, scrubCards ? undefined : 1);
    if (scrubCards) assert.doesNotMatch(JSON.stringify(shot), CARD);
  }
});

test('action readback never substitutes an identically titled sibling for a closed target', async t => {
  for (const outcome of ['confirmed', 'suspected_noop', 'stale_element'] as const) {
    const reads: Array<Tree['windowId']> = [];
    const engine = await readEngine(t, {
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
    }, 1);
    const result = await engine.execute({ action: 'click', app: 'Editor', ref: '@1:e1', readback: 'full' }, 'click');
    assert.deepEqual(reads, [1, 1], result.text);
    assert.doesNotMatch(result.text, /Decoy/);
    assert.match(result.text, /listWindows/);
    const retry = await engine.execute({ action: 'click', app: 'Editor', ref: '@1:e1' }, 'retry');
    assert.equal(retry.code, 'unknown-ref', retry.text);
  }
});

test('action summaries, failures and pauses never echo a card number from a label (TEAR-01)', async t => {
  const outcomes: (() => Effect.Effect<ActionOutcome, DriverError>)[] = [
    () => Effect.succeed({ effect: 'confirmed', evidence: { kind: 'value_readback', detail: 'ok' } }),
    () => Effect.succeed({ effect: 'suspected_noop' }),
    () => Effect.fail(new DriverError({ message: 'helper broke' })),
  ];
  for (const act of outcomes) {
    const engine = await readEngine(t, { nodes: [button('1', 'Pay 4111 1111 1111 1111')], act }, undefined, { scrubCards: true });
    for (const readback of ['none', 'full'] as const) {
      const res = await engine.execute({ action: 'click', app: 'Editor', ref: 'e1', readback }, 'c');
      assert.doesNotMatch(res.text, CARD, res.text);
    }
  }
});

test('a card number in a sibling window title blocks the screenshot it was found during (TEAR-02)', async t => {
  const engine = startEngine(t, {
    windows: [
      { id: 1, title: 'Checkout', focused: true, minimized: false },
      { id: 2, title: 'Card 4111 1111 1111 1111', focused: false, minimized: false },
    ],
  }, { scrubCards: true });
  const res = await engine.execute({ action: 'screenshot', app: 'Editor' }, 's');
  assert.equal(res.images, undefined);
  assert.equal(res.isError, true);
  assert.equal(res.code, 'sensitive-screen');
  assert.doesNotMatch(res.text, CARD);
});

test('stop({ app }) with a PID-stripped alias drops that app’s cached reads (TEAR-12)', async t => {
  const engine = await readEngine(t, { nodes: [button('1', 'OK')] });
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
  const engine = startEngine(t, {
    nodes: [button('1', 'First'), button('2', 'Next')],
    act: () => Effect.promise(async () => {
      acts++;
      started.resolve();
      await release.promise;
      return { effect: 'unverifiable' as const };
    }),
  }, { supervisor });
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

test('native refusals carry their block and code; uncertain or no-op single steps are errors', async t => {
  const click = { action: 'click', ref: 'e1' };
  const cases: [ActionOutcome | DriverError, string | undefined, string | undefined, RegExp, Json?][] = [
    [new DriverError({ code: 'password_field', message: 'secret field' }), 'person', 'password_field', /secret field/],
    [new DriverError({ code: 'blocked_key_chord', message: 'lock chord' }), 'key', 'blocked_key_chord', /lock chord/],
    [new DriverError({ code: 'blocked_app', message: 'off limits' }), 'blocked', 'blocked_app', /off limits/],
    [new DriverError({ code: 'foreground_busy', message: 'another window kept it' }), 'foreground', 'foreground_busy', /Editor.*another window kept it/],
    [new DriverError({ code: 'human_cancelled', message: 'cancelled' }), 'stopped', 'human_cancelled', /stopped/i],
    [new DriverError({ code: 'stale_element', message: 'gone' }), 'failed', 'stale_element', /gone.*find.*fresh.*ref/is],
    [new DriverError({ code: 'covered_target', message: 'Focus belongs to window 2' }), 'failed', 'covered_target', /window 2/, { action: 'press', key: 'Escape', windowId: 1 }],
    [new DriverError({ code: 'background_unavailable', message: 'external/shared Xvfb' }), 'failed', 'background_unavailable', /external\/shared Xvfb.*app\.foreground\(\).*app\.endForeground\(\)/s],
    [{ effect: 'suspected_noop' }, 'suspected_noop', undefined, /Verify the fresh state/],
    [{ effect: 'unverifiable', deliveryUncertain: true }, 'delivery_uncertain', undefined, /Verify the fresh state/],
    // A clean dispatch without readback stays a success.
    [{ effect: 'unverifiable' }, undefined, undefined, /Click/],
  ];
  for (const [outcome, code, refusal, text, request = click] of cases) {
    const engine = await readEngine(t, {
      nodes: [button('1', 'Submit')],
      act: () => (outcome instanceof DriverError ? Effect.fail(outcome) : Effect.succeed(outcome)),
    });
    const res = await engine.execute({ ...request as object, app: 'Editor', readback: 'none' }, 'c');
    assert.equal(res.isError, code ? true : undefined, res.text);
    assert.equal(res.code, code, res.text);
    assert.equal(res.refusal, refusal, res.text);
    assert.match(res.text, text);
  }
});

test('targeted edit failures keep the focused dialog in the REPL error without blocking recovery', async t => {
  for (const refusal of [false, true]) {
    let acts = 0;
    const windows: AppWindow[] = [];
    const repl = await startRepl(t, {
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
    });
    const reply = await repl(`
      const a = computer.getApp("Editor");
      await a.read();
      try { await a.type("e1", ""); } catch (error) { return error.message; }`);
    assert.equal(acts, 1);
    assert.match(reply.text, /id=7.{1,20}Confirm/);
  }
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
  const repl = await startRepl(t, {
    nodes: [button('1', 'Submit'), button('2', 'Confirm')],
    act: () => { acts += 1; return Effect.succeed({ effect: 'suspected_noop' }); },
  }, { supervisor });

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
  let lastStep: Step | undefined;
  let dialogOpen = false;
  const repl = await startRepl(t, { driver: {
    windows: () => Effect.succeed([{ id: 1, title: 'Main', focused: !dialogOpen, minimized: false },
      ...(dialogOpen ? [{ id: 2, title: 'Reconcile', focused: true, minimized: false }] : [])]),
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
    act: (_app, step) => {
      lastStep = step;
      if (step.verb !== 'click') return Effect.succeed({ effect: 'confirmed', evidence: { kind: 'value_readback', detail: 'ok' } });
      dialogOpen = true;
      return Effect.succeed({ effect: 'unverifiable', summary: 'AXPress dispatched' });
    },
  } });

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
  assert.equal(lastStep?.value, 'hello');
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
  const repl = await startRepl(t, { driver: {
    windows: () => Effect.succeed([{ id: 10, title: 'Ledger', focused: true, minimized: false }]),
    open: (_app, meta) => { openPathsSeen = meta?.openPaths; return Effect.void; },
    read: (_app, _surface, meta) => {
      readCalls++;
      readMetaSeen.push({ disableDiffing: meta?.disableDiffing, recordBaseline: meta?.recordBaseline });
      if (closed && meta?.windowId === 10) return Effect.fail(new DriverError({ message: 'window 10 is no longer present' }));
      return Effect.succeed({
        title: 'Ledger',
        windowId: 10,
        ...(rootKind ? { rootKind } : {}),
        traversalComplete: true,
        nodes: [
          { id: '1', role: 'AXTextField', label: 'Ending Balance', value: '100', flags: ['focused', 'settable'], depth: 0, verbs: ['type'] },
          button('2', 'OK'),
          ...Array.from({ length: largeTree ? 48 : 0 }, (_, i) => button(String(i + 3), `Row ${i + 1}`)),
        ],
      });
    },
    act: () => { closed = true; return Effect.succeed({ effect: 'unverifiable' }); },
  } });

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
  assert.match(lookupAppGuidance({ id: 'org.libreoffice.script', name: 'LibreOffice' }, 'darwin')?.guidance ?? '', /Name Box text ref the address: app\.type\(ref, "C9\\n"/);
  assert.match(lookupAppGuidance({ id: 'soffice.bin', name: 'LibreOffice' }, 'win32')?.guidance ?? '', /Control\+Shift\+t/);
  assert.match(lookupAppGuidance({ id: 'org.gnucash.Gnucash', name: 'Gnucash' }, 'darwin')?.guidance ?? '', /Reconcile/);
  assert.equal(lookupAppGuidance({ id: 'com.unknown.customapp', name: 'Custom' }, 'darwin'), undefined);

  const run = await startRepl(t, { apps: () => [{ ...app, id: 'org.libreoffice.script', name: 'LibreOffice' }], nodes: [button('1', 'OK')] });
  const repl = async (code: string) => (await run(code)).text;

  assert.equal(await repl('await computer.getApp("org.libreoffice.script").read({ emit: false }); return "ok";'), 'ok');
  assert.match(await repl('return await computer.getApp("org.libreoffice.script").read();'), /\[App guidance — LibreOffice\]/);
  assert.doesNotMatch(await repl('return await computer.getApp("org.libreoffice.script").read();'), /\[App guidance — LibreOffice\]/);
  const prevEnv = process.env.COMPUTAH_APP_GUIDANCE;
  process.env.COMPUTAH_APP_GUIDANCE = '0';
  try { assert.equal(lookupAppGuidance({ id: 'org.gnucash.Gnucash', name: 'Gnucash' }, 'darwin'), undefined); }
  finally { if (prevEnv === undefined) delete process.env.COMPUTAH_APP_GUIDANCE; else process.env.COMPUTAH_APP_GUIDANCE = prevEnv; }
});

test('short refs cannot switch controls or resurrect omitted entries after filtering', () => {
  const reads = new ObservationHistory(String);
  const record = (nodes: Node[], outputMode: Tree['outputMode']) =>
    reads.record(app, { title: 'Tools', windowId: 3, nodes, outputMode });
  const save = button('7', 'Save'), cancel = button('9', 'Cancel');
  record([save, cancel], 'full');
  record([cancel], 'query_projection');
  for (const window of [undefined, 3]) {
    assert.equal(reads.resolve('e1', app.id, window), undefined);
    assert.equal(reads.resolve('e2', app.id, window), undefined);
  }
  assert.equal(reads.resolve('@2:e1')?.node, cancel);
  record([cancel, save], 'full');
  assert.equal(reads.resolve('e2', app.id), undefined);
  reads.record({ ...app, id: 'other' }, { title: 'Other', windowId: 4, nodes: [save] });
  assert.equal(reads.resolve('e1', undefined, 4), undefined);
});

test('an unseen window needs a first observation, not a mismatched-ref diagnosis', async t => {
  const engine = startEngine(t, { act: () => assert.fail('sent before observation') });
  const result = await engine.execute({ action: 'press', key: 'Escape', app: app.id, windowId: 8 }, 'key');
  assert.match(result.text, /app\.read.*windowId: 8/);
});

test('a pinned action cannot rebind across a full read where the target vanished', () => {
  const reads = new ObservationHistory(String);
  const pin = { leaseId: 'tools', snapshotId: 'old', elementId: 7, elementToken: 'seven' };
  const save = { ...button('7', 'Save'), pin };
  for (const snapshotId of ['old', 'gap', 'new']) {
    reads.record(app, { title: 'Tools', windowId: 3, leaseId: 'tools', snapshotId,
      nodes: snapshotId === 'gap' ? [] : [{ ...save, pin: { ...pin, snapshotId } }] });
  }
  const { read, node } = reads.resolve('@1:e1')!;
  assert.equal(reads.rebind(read, node, 'click').read, read);
});

test('a ref follows an item the page redrew, and only that item', () => {
  let made = 0;
  const item = (label: string, flags: string[] = []): Node => ({ ...button(String(++made), label), depth: 2, flags });
  const page = (list: string, ...items: Node[]): Node[] =>
    [{ ...button(String(++made), 'Page'), role: 'AXWebArea', depth: 0 }, { ...button(String(++made), list), role: 'AXList', depth: 1 }, ...items];
  const follow = (before: Node[], ...after: Node[][]) => {
    const reads = new ObservationHistory(String);
    for (const [i, nodes] of [before, ...after].entries()) {
      reads.record(app, { title: 'Cases', windowId: 3, bounds: { x: 0, y: 0, width: 800, height: 600 }, leaseId: 'lease', snapshotId: String(i),
        traversalComplete: true, nodes: nodes.map(n => ({ ...n, pin: { leaseId: 'lease', snapshotId: String(i), elementId: Number(n.id), elementToken: `t${n.id}` } })) });
    }
    const { read, node } = reads.resolve('@1:e3')!;
    const to = reads.rebind(read, node, 'click');
    return to.read === read ? 'stays' : to.node.id;
  };
  const name = 'RWC-193: overlay has no panel (open)';
  const fresh = item(name);
  assert.equal(follow(page('Cases', item(name)), page('Cases', item('RWC-184: other case (open)'), fresh)), fresh.id);
  assert.equal(follow(page('Cases', item(name)), page('Cases', item(name)), page('Cases', fresh)), fresh.id, 'through several redraws');
  assert.equal(follow(page('Cases', item(name)), page('Cases', item(name), item(name))), 'stays', 'two of them now');
  assert.equal(follow(page('Cases', item(name), item(name)), page('Cases', item(name))), 'stays', 'two of them before');
  assert.equal(follow(page('Cases', item(name)), page('Archive', item(name))), 'stays', 'another list');
  assert.equal(follow(page('Cases', item(name, ['unchecked'])), page('Cases', item(name, ['checked']))), 'stays', 'its state changed');
  assert.equal(follow(page('Cases', item(name)), page('Cases'), page('Cases', item(name))), 'stays', 'it was gone in between');
  assert.equal(follow(page('Delete one?', item('Delete')), page('Delete one?', item('Delete'))), 'stays', 'a name that says nothing');
});

test('an accepted menu command does not stop a script when the window can never confirm it', async t => {
  const root: Node = { ...button('1', 'File'), role: 'AXMenuBar', pin: { leaseId: 'l', snapshotId: 's', elementId: 1, elementToken: 'bar' } };
  const run = async (nodes: Node[]) => {
    const engine = startEngine(t, {
      windows: [{ id: 1, title: 'Ledger', focused: true, minimized: false }],
      read: (_window, surface) => Effect.succeed({ title: 'Ledger', windowId: 1, traversalComplete: true, bounds: { x: 0, y: 0, width: 900, height: 700 },
        nodes: surface === 'menubar' ? [root] : nodes }),
      act: () => Effect.succeed({ effect: 'unverifiable' }),
    });
    return engine.execute({ action: 'invoke_menu', app: app.id, path: ['View', 'Journal'] }, 'menu');
  };
  const window: Node = { ...button('1', 'Ledger'), role: 'AXWindow', depth: 0 };
  const opaque = await run([window]);
  assert.ok(!opaque.isError, opaque.text);
  assert.match(opaque.text, /accepted View > Journal[\s\S]*screenshot/);
  assert.equal((await run([window, button('2', 'Post entry')])).isError, true, 'a readable window that shows no change still stops it');
});

test('variables and functions persist between calls, and a call cut short changes nothing', async t => {
  const repl = await startRepl(t, { nodes: [button('1', 'Submit')] }), other = await startRepl(t, { nodes: [button('1', 'Submit')] });
  await repl(`const app = computer.getApp("Editor"); let n = 1, label = 'a'; var seen = new Map([['k', 2]]); const { width, sizes: [first] } = { width: 5, sizes: [7] };
    async function read() { n++; return (await app.read()).includes('Submit'); }
    class Box { size = 3 } { const inner = 9; }`);
  assert.equal((await repl('return [await read(), n, label, seen.get("k"), width, first, new Box().size, typeof inner].join()')).text, 'true,2,a,2,5,7,3,undefined');
  assert.equal((await repl('const app = "again"; let n = 10; return app + n')).text, 'again10', 'declaring a name again is fine');
  assert.equal((await repl('return app + n')).text, 'again10');
  const thrown = await repl('const before = 4; missing.call(); const after = 5;');
  assert.match(thrown.text, /ReferenceError: .*missing/);
  assert.equal((await repl('return before + typeof after')).text, '4undefined', 'what ran before the error is kept');
  assert.equal((await repl('n = 99; while (true) {}')).isError, true);
  assert.equal((await repl('return n')).text, '10', 'a hung call leaves the last good state');
  assert.equal((await repl('const JSON = 1, computer = 2; return "ok"')).text, 'ok');
  assert.equal((await repl('return JSON.stringify([typeof computer.getApp])')).text, '["function"]', 'built-ins cannot be replaced');
  assert.equal((await repl('store("k", { a: 1 }); return 1')).text, '1');
  assert.equal((await repl('return load("k").a')).text, '1');
  assert.equal((await other('return typeof n + typeof app')).text, 'undefinedundefined', 'sessions stay apart');
  assert.notEqual((await repl('return Math.random()')).text, (await other('return Math.random()')).text);
});

test('repeated shortcuts still check for new dialogs on every dispatch', async t => {
  const wins = [{ id: 1, title: 'Document', focused: true, minimized: false }];
  let calls = 0;
  const engine = await readEngine(t, {
    windows: wins, nodes: [button('1', 'Tools')],
    act: () => { calls++; return Effect.succeed({ effect: 'unverifiable' }); },
  });
  const press = () => engine.execute({ action: 'press', key: 'Meta+k', app: app.id, readback: 'none' }, 'press');
  await press();
  const start = performance.now();
  for (let i = 0; i < 3; i++) assert.ok(!(await press()).isError);
  const ms = performance.now() - start;
  wins.push({ id: 3, title: 'Confirm', focused: true, minimized: false });
  const result = await press();
  assert.match(result.text, /New window.*Confirm/);
  assert.equal(calls, 4);
  assert.ok(ms < 1000, `repeats spent ${ms}ms waiting for windows`);
});

test('a closed dialog is evicted without reading it again or replaying input on its sibling', async t => {
  for (const [key, target] of [['Return', { windowId: 9 }], ['Control+Home', {}]] as const) {
    let reads = 0;
    const pins: (string | undefined)[] = [];
    const engine = await readEngine(t, {
      windows: [{ id: 4, title: 'Draft', focused: true, minimized: false }],
      read: (windowId = 9) => {
        reads++;
        return Effect.succeed({ title: 'Sheet', windowId, leaseId: 'l', snapshotId: 'pin-' + windowId, nodes: [button('1', 'Close')] });
      },
      act: step => {
        pins.push(step.snapshotPin?.snapshotId);
        return step.snapshotPin?.snapshotId === 'pin-9'
          ? Effect.fail(new DriverError({ code: 'window_moved', message: 'window 9 is no longer present' })) : Effect.succeed({ effect: 'unverifiable' });
      },
    }, 9);
    const result = await engine.execute({ action: 'press', key, ...target, app: app.id, readback: 'none' }, 'press');
    assert.ok(result.isError);
    assert.match(result.text, /app\.read.*windowId[\s\S]*id=4.*Draft/);
    assert.equal(reads, 1);
    assert.equal((await engine.execute({ action: 'click', app: app.id, ref: '@1:e1' }, 'retry')).code, 'unknown-ref');
    assert.deepEqual(pins, ['pin-9']);
    await engine.execute({ action: 'read', app: app.id, windowId: 4 }, 'sibling');
    const next = await engine.execute({ action: 'press', key, app: app.id, readback: 'none' }, 'press');
    assert.ok(!next.isError, next.text);
    assert.deepEqual(pins, ['pin-9', 'pin-4']);
  }
});

test('stale button recovery shows fresh matches and changes without repeating unchanged rows', async t => {
  const nodes = Array.from({ length: 120 }, (_, i) => button(String(i), 'Unrelated document ' + i));
  nodes.push(button('120', 'Publish'));
  let calls = 0;
  const engine = await readEngine(t, {
    read: () => Effect.succeed({ title: 'Draft', windowId: 1, traversalComplete: true,
      nodes: nodes.map((n, i) => i === 50 && calls ? button('50', 'Unsaved changes') : n) }),
    act: () => { calls++; return Effect.fail(new DriverError({ code: 'stale_element', message: 'stale button' })); },
  });
  const request = { action: 'click', app: app.id, ref: '@1:e121' };
  const res = await engine.execute({ ...request, readback: 'none' }, 'attempt');
  assert.equal(res.refusal, 'stale_element');
  assert.equal(calls, 1);
  assert.match(res.text, /@2:e121.*Publish/);
  assert.match(res.text, /Unsaved changes/);
  assert.equal((res.details as { nodes: { ref: string }[] }).nodes[0]?.ref, '@2:e1');
  assert.doesNotMatch(res.text, /Unrelated document|Next: read/i, String(Buffer.byteLength(res.text)));
  const full = await engine.execute({ ...request, readback: 'full' }, 'explicit');
  assert.match(full.text, /Unrelated document/);
  assert.doesNotMatch(full.text, /Next: read/i);
});

test('missing and locator click targets explain how to check matches without dispatching', async t => {
  const repl = await startRepl(t, {
    nodes: [button('1', 'Publish')], act: () => assert.fail('unexpected input'),
  });
  for (const target of ['{text:"Publish"}', '(await a.find("Missing"))[0]']) {
    const reply = await repl(`const a = computer.getApp("Editor"); await a.click(${target});`);
    assert.equal(reply.isError, true);
    assert.match(reply.text, /app\.find.*length/);
  }
});

test('reporting a new dialog does not authorize another shortcut on the old window', async t => {
  const windows = [{ id: 1, title: 'Draft', focused: true, minimized: false }];
  let actions = 0;
  const engine = await readEngine(t, {
    windows,
    act: () => {
      if (++actions === 1) windows.push({ id: 2, title: 'Inspector', focused: true, minimized: false });
      return Effect.succeed({ effect: 'unverifiable' });
    },
  });
  const press = () => engine.execute({ action: 'press', app: app.id, key: 'Meta+i', readback: 'none' }, 'key');
  assert.match((await press()).text, /Opened window.*Inspector/);
  const next = await press();
  assert.equal(actions, 1);
  assert.match(next.text, /Inspector.*No input sent/);
});

test('popup hints never suggest selecting a changed, ambiguous or incomplete match', async t => {
  const popup: Node = { ...button('1', 'Size'), role: 'AXPopUpButton', value: 'Small', verbs: ['click', 'select'] };
  for (const mode of ['original', 'changed', 'duplicate', 'partial', 'unknown'] as const) {
    let calls = 0;
    const engine = await readEngine(t, {
      read: () => Effect.succeed({ title: 'Styles', windowId: 1, ...(!calls || mode !== 'unknown' ? { traversalComplete: !calls || mode !== 'partial' } : {}),
        nodes: calls && mode === 'changed' ? [{ ...popup, value: 'Medium' }]
          : calls && mode === 'duplicate' ? [popup, { ...popup, id: '2' }] : [popup] }),
      act: () => { calls++; return Effect.fail(new DriverError({ code: 'background_unavailable', message: 'use select(ref, value)' })); },
    });
    const reply = await engine.execute({ action: 'click', app: app.id, ref: '@1:e1', readback: 'none' }, 'click');
    assert.equal(calls, 1);
    assert.equal(reply.refusal, 'background_unavailable');
    assert.equal(reply.text.includes('app.select("@2:e1"'), mode === 'original', reply.text);
  }
});

test('a quiet lookup cannot replace the visible baseline for error recovery', async t => {
  const nodes = Array.from({ length: 50 }, (_, i) => button(String(i), 'Row ' + i));
  const act = () => Effect.fail(new DriverError({ code: 'stale_element', message: 'gone' }));
  const engine = await readEngine(t, { nodes, act });
  nodes[2] = button('2', 'Previously unseen change');
  await engine.execute({ action: 'read', app: app.id, emit: false }, 'quiet');
  const reply = await engine.execute({ action: 'click', app: app.id, ref: '@2:e1', readback: 'none' }, 'click');
  assert.match(reply.text, /Previously unseen change/);
});

test('unverified selection stops before the next step and shows the current value', async t => {
  let calls = 0;
  const engine = await readEngine(t, {
    nodes: [{ ...button('1', 'Size'), role: 'AXPopUpButton', verbs: ['select'], value: 'Small' }],
    act: () => { calls++; return Effect.succeed({ effect: 'unverifiable' }); },
  });
  const steps: Record<string, string>[] = [{ action: 'select', ref: '@1:e1', value: 'Large' }, { action: 'press', key: 'Return' }];
  const res = await engine.execute({ action: 'batch', app: app.id, steps, readback: 'none' }, 'pick');
  assert.equal(calls, 1);
  assert.equal(res.code, 'delivery_uncertain', res.text);
  assert.match(res.text, /Small/);
});

test('open asks a running Mac app without a window to show one', { skip: process.platform !== 'darwin' }, async t => {
  const opens: Array<boolean | undefined> = [];
  const shown = () => opens.length === 2;
  const engine = startEngine(t, {
    open: running => { opens.push(running); return Effect.void; },
    read: () => shown() ? Effect.succeed({ title: 'Untitled', windowId: 5, nodes: [button('1', 'Bold')] })
      : Effect.fail(new DriverError({ message: 'target application exposes no accessible window' })),
  });
  const result = await engine.execute({ action: 'open', app: app.id }, 'open');
  assert.deepEqual(opens, [true, false]);
  assert.match(result.text, /Bold/);
});

test('web loading retries keep the original window for reads and queries', async t => {
  for (const query of [undefined, 'AXButton']) {
    const windows: Array<Tree['windowId']> = [];
    const engine = startEngine(t, {
      read: windowId => {
        windows.push(windowId);
        return Effect.succeed(windows.length === 1
          ? { title: 'Browser', windowId: 42, nodes: [], traversalComplete: false, incompleteReason: 'web content still loading' }
          : { title: 'Browser', windowId, nodes: [button('1', windowId === 42 ? 'Reserve berth' : 'Wrong window')] });
      },
    });
    const result = await engine.execute({ action: 'read', app: app.id, ...(query ? { query } : {}) }, 'read');
    assert.deepEqual(windows, [undefined, 42]);
    assert.match(result.text, /Reserve berth/);
  }
});

test('a read that lands on a closing pop-up moves on to the page once the pop-up is gone', async t => {
  const windows: Array<Tree['windowId']> = [];
  const engine = startEngine(t, {
    read: windowId => {
      windows.push(windowId);
      if (windowId === 9) return Effect.fail(new DriverError({ message: 'requested window 9 is not present in accessible windows' }));
      return Effect.succeed(windows.length === 1
        ? { title: '', windowId: 9, nodes: [], traversalComplete: false, incompleteReason: 'web content still loading' }
        : { title: 'Browser', windowId: 42, nodes: [button('1', 'Reserve berth')] });
    },
  });
  const result = await engine.execute({ action: 'read', app: app.id }, 'read');
  assert.deepEqual(windows, [undefined, 9, undefined]);
  assert.match(result.text, /Reserve berth/);
});

test('web dropdown failures keep fresh alternatives and the next read usable across repeated recovery', async t => {
  const nodes: Node[] = [
    { ...button('1', 'Requests'), role: 'AXWebArea', verbs: [] },
    { ...button('2', 'Status'), role: 'AXPopUpButton', verbs: ['select', 'click'], value: 'Open', depth: 1 },
    { ...button('3', 'Pending'), role: 'AXMenuItem', depth: 1 },
    ...Array.from({ length: 50 }, (_, i) => ({ ...button(String(i + 4), 'Request ' + i), depth: 1 })),
  ];
  const engine = startEngine(t, { driver: {
    screenshot: () => assert.fail('recovery must not require a screenshot'),
    read: (_id, _surface, meta) => Effect.succeed({
      title: 'Requests', windowId: 4, traversalComplete: true, nodes,
      outputMode: meta?.disableDiffing ? 'full' as const : 'unchanged' as const,
    }),
    act: () => Effect.fail(new DriverError({ code: 'background_unavailable', message: 'use select(ref, option)' })),
  } });
  const read = () => engine.execute({ action: 'read', app: app.id }, 'read');
  let page = await read();
  for (let i = 0; i < 20; i++) {
    const ref = /(@\d+:e2).*Status/.exec(page.text)?.[1];
    assert.ok(ref, page.text);
    const failure = await engine.execute({ action: 'click', app: app.id, ref, readback: 'none' }, 'click');
    assert.equal(failure.refusal, 'background_unavailable');
    assert.match(failure.text, new RegExp('@' + (2*i + 2) + ':e3.*Pending'));
    assert.match(failure.text, /app\.select.*Status.*Open/s);
    page = await read();
    assert.match(page.text, new RegExp('@' + (2*i + 3) + ':e2.*Status.*Open'));
  }
});

test('compact reads round-trip refs, roles, depth, quoted labels, values, flags and shortcuts', async t => {
  const nodes: Node[] = [
    { ...button('1', 'Say "go"'), shortcut: 'Cmd+G' },
    { ...button('2', 'Price'), role: 'AXStaticText', depth: 2, value: '$6' },
    { ...button('3', ''), role: 'AXTextField', value: 'A = "B"', depth: 3, flags: ['focused', 'settable'] },
    { ...button('4', 'Private'), role: 'AXTextField', secure: true, value: 'hidden text', flags: ['disabled'] },
    { ...button('5', ''), role: 'panel', depth: 3 },
  ];
  const repl = await startRepl(t, { nodes });
  const reply = await repl('return computer.parseNodes(await computer.getApp("Editor").read())');
  assert.doesNotMatch(reply.text, /hidden text/);
  assert.deepEqual(JSON.parse(reply.text), nodes.map(({ id, verbs: _verbs, ...node }) => ({
    ...node, ref: `@1:e${id}`, ...(node.secure ? { value: '[redacted]' } : {}),
  })));
});

test('a numeric wait lasts as long as asked whatever changes meanwhile, text waits still verify', async t => {
  let reads = 0;
  const engine = startEngine(t, {
    act: () => assert.fail(),
    read: () => Effect.succeed({ title: 'Tasks', windowId: 9, nodes: [button('1', ++reads === 1 ? 'Busy' : 'Ready')] }),
    driver: { screenshot: () => assert.fail(), settle: () => Effect.succeed(true) },
  });
  const wait = { action: 'wait', app: app.id, windowId: 9, timeoutMs: 400 };
  const asked = performance.now();
  assert.equal((await engine.execute(wait, 'pause')).text, 'Waited 400 ms.');
  assert.ok(performance.now() - asked >= 395);
  assert.equal(reads, 0);
  const ready = await engine.execute({ ...wait, timeoutMs: 500, text: 'Ready' }, 'verify');
  assert.match(ready.text, /Found.*Ready/);
  assert.equal(reads, 2);
});

const line = (value: string): Node => ({ ...button('1', ''), role: 'AXStaticText', value });

test('stillness waits out answers, chains and Loading, and looks past a clock', () => {
  // Each case: what line two shows at a time, and when the window counts as settled.
  const cases: [string, (ms: number) => string, number, number][] = [
    ['nothing moves', () => 'Done', 400, 450],
    ['a late answer', ms => ms < 300 ? 'Sending' : 'Done', 700, 750],
    ['a chain', ms => ms < 1500 ? `step ${Math.floor(ms / 250)}` : 'Done', 1900, 1950],
    ['Loading…', ms => ms < 1500 ? 'Loading…' : 'Done', 1900, 1950],
    ['a clock', ms => `${Math.floor(ms / 100)}`, 2350, 2550],
  ];
  for (const [name, at, from, to] of cases) {
    const quiet = new Stillness([line('Title')]);
    let ms = 0;
    while (!quiet.still({ title: '', nodes: [line('Title'), line(at(ms))] }, 10_000 + ms) && ms < 6000) ms += 50;
    assert.ok(ms >= from && ms <= to, `${name}: ${ms} ms`);
  }
  // Text that was already there, or a list of shortened titles, is not work in progress.
  for (const [before, now] of [[['Saving…'], ['Saving…']], [[], ['One…', 'Two…', 'Three…']]]) {
    const quiet = new Stillness(before!.map(line)), tree = { title: '', nodes: now!.map(line) };
    quiet.still(tree, 0);
    assert.ok(quiet.still(tree, 400));
  }
});

test('a settled read returns the answer, and says so when the window never settles', async t => {
  let reads = 0, restless = false;
  const repl = await startRepl(t, {
    read: () => Effect.sync(() => ({ title: 'Tasks', windowId: 1, nodes: [++reads, ...restless ? Array(reads).keys() : []].map(n => line(restless ? `row ${n} ${reads}` : reads < 4 ? 'Sending' : 'Sent')) })),
  });
  assert.match((await repl('return await computer.getApp("Editor").read({ settled: true })')).text, /Sent/);
  restless = true;
  assert.match((await repl('return await computer.getApp("Editor").read({ settled: true, timeoutMs: 700 })')).text, /^Still changing after 700 ms/);
  assert.match((await repl('return await computer.getApp("Editor").click("@1:e1", { settled: true })')).text, /settled is only available for read and screenshot/);
});

test('a screenshot can carry the text of the same moment', async t => {
  const repl = await startRepl(t, { nodes: [button('1', 'Save')] });
  assert.doesNotMatch((await repl('return await computer.getApp("Editor").screenshot()')).text, /Save/);
  assert.match((await repl('return await computer.getApp("Editor").screenshot({ tree: true })')).text, /@\d+:e1.*Save/);
});

test('clipboard reads are explicit and always scrubbed, private writes stay in this workspace', async t => {
  let reads = 0;
  const pasted: Step[] = [];
  const fake: Fake = {
    nodes: [{ id: '1', role: 'AXTextArea', label: 'Destination', depth: 0, verbs: ['type'] }],
    act: step => { pasted.push(step); return Effect.succeed({ effect: 'confirmed', evidence: { kind: 'value_readback', detail: 'ok' } }); },
    clipboardRead: () => {
      reads++;
      return [{ format: 'text', data: '4111 1111 1111 1111' }, { format: 'png', data: 'iVBORw0KGgo=' }];
    },
  };
  const repl = await startRepl(t, fake);
  const write = await repl('await computer.clipboard.write({format:"markdown",data:"**private**"}); return "ok"');
  assert.equal(write.isError, false, write.text);
  assert.doesNotMatch(write.text, /private/);
  assert.equal(reads, 0);
  const paste = await repl('const a=computer.getApp("Editor"); await a.read(); return await a.pasteClipboard("@1:e1");');
  assert.equal(paste.isError, false, paste.text);
  assert.deepEqual(pasted.map(s => [s.verb, s.format, s.value]), [['paste', 'markdown', '**private**']]);
  assert.doesNotMatch(paste.text, /private/);
  assert.equal(reads, 0);
  const reply = await repl('return await computer.clipboard.read()');
  assert.equal(reads, 1);
  assert.doesNotMatch(reply.text, CARD);
  assert.match(reply.text, /redacted card/);
  assert.match(reply.text, /iVBORw0KGgo=/);
  const shot = await repl('await computer.getApp("Editor").screenshot()');
  assert.equal(shot.isError, true, shot.text);
  assert.match(shot.text, /sensitive|card/i);
  const other = await startRepl(t, fake);
  const empty = await other('await computer.getApp("Editor").pasteClipboard("@1:e1")');
  assert.match(empty.text, /private clipboard is empty/i);
  assert.equal(reads, 1);
});

test('desktop refs are scoped, single-use, scrubbed and never target dialogs or coordinates', async t => {
  const calls: string[] = [];
  const supervisor = {
    activeLeases: () => [],
    shutdown: async () => {},
    request: async (method: string) => {
      calls.push(method);
      return {
        displays: [{ display_id: 1, bounds: { x: -900, y: 0, width: 900, height: 800 } }], items: [
          { kind: 'dialog', role: 'AXButton', label: 'Allow', pid: 1, owner: 'Prompt', action: 'AXPress' },
          { kind: 'notification', role: 'AXStaticText', label: '4111 1111 1111 1111', pid: 2, owner: 'Notifications' },
          { kind: 'dock', role: 'AXDockItem', label: 'Editor', pid: 3, owner: 'Dock', action: 'AXPress' },
        ]
      };
    },
  } as unknown as HelperSupervisor;
  const read = { action: 'read', surface: 'desktop' };
  for (const policy of [{ allowedApps: ['Editor'] }, { deniedApps: ['Private'] }, { resolveDeniedApps: async () => ['Host'] }]) {
    assert.equal((await startEngine(t, {}, { supervisor, ...policy }).execute(read, 'r')).isError, true);
  }
  assert.deepEqual(calls, []);
  const engine = startEngine(t, {}, { supervisor });
  const view = await engine.execute(read, 'r');
  assert.match(view.text, /untrusted/);
  assert.doesNotMatch(JSON.stringify(view), CARD);
  const nodes = (view.details as { nodes: { ref: string, verbs: string[] }[] }).nodes;
  assert.deepEqual(nodes[0]?.verbs, []);
  assert.deepEqual(nodes[2]?.verbs, ['click']);
  const click = { action: 'click', surface: 'desktop', ref: nodes[2]!.ref };
  for (const bad of [{ ...click, ref: nodes[0]!.ref }, { ...click, point: { x: 1, y: 1 } }, { ...read, action: 'screenshot' }]) {
    assert.equal((await engine.execute(bad, 'x')).isError, true);
  }
  await engine.execute(read, 'new');
  assert.equal((await engine.execute(click, 'old')).isError, true);
  assert.deepEqual(calls, ['desktop', 'desktop']);
});

test('desktop REPL consumes a ref even when native delivery cannot be verified', async t => {
  const posts: unknown[] = [];
  const item = { owner: 'Shell', pid: 42, kind: 'extra', role: 'button', label: 'Clock', action: 'press', anchor: 'private-locator' };
  const supervisor = {
    activeLeases: () => [],
    startLease: async () => ({ leaseId: 'shell-lease' }),
    nativeStop: () => ({ generation: 0, stopped: false }),
    shutdown: async () => { },
    request: async (method: string, params: Record<string, unknown>) => {
      assert.equal(method, 'desktop');
      if ('target' in params) {
        posts.push(params);
        return { evidence: null };
      }
      return {
        displays: [{ display_id: 1, bounds: { x: 0, y: 0, width: 800, height: 600 } }],
        items: [item],
      };
    },
  } as unknown as HelperSupervisor;
  const repl = await startRepl(t, {}, { supervisor, allowHostApp: true });
  const result = await repl(`
    const view = await computer.readNodes({surface:"desktop"});
    if (JSON.stringify(view).includes("private-locator")) throw Error("private locator escaped");
    const errors = [];
    for (const target of [view.nodes[0], view.nodes[0].ref]) {
      try { await computer.click(target); return "unexpected success" } catch(e) { errors.push(e.message); }
    }
    return errors.join(" ");
  `);
  assert.match(result.text, /unverified.*stale desktop ref/s);
  assert.deepEqual(posts, [{ lease_id: 'shell-lease', target: item }]);
});

test('a focused dialog gets a real pin before the next unscoped key, never a parent ref', async t => {
  const windows = [{ id: 1, title: 'Draft', focused: true, minimized: false, dialog: false }];
  const pins: string[] = [];
  const engine = await readEngine(t, {
    windows,
    read: (id = 1) => Effect.succeed({ windowId: id, title: id === 1 ? 'Draft' : 'Confirm',
      leaseId: 'editor', generation: 1, snapshotId: 'pin-' + id, nodes: [button('1', id === 1 ? 'Open' : 'Discard')] }),
    act: step => {
      pins.push(step.snapshotPin!.snapshotId);
      if (pins.length === 1) {
        windows[0]!.focused = false;
        windows.push({ id: 2, title: 'Confirm', focused: true, minimized: false, dialog: true });
      }
      return Effect.succeed({ effect: 'unverifiable' });
    },
  });
  const reply = await engine.execute({ action: 'click', app: app.id, ref: '@1:e1', readback: 'none' }, 'click');
  assert.match(reply.text, /dialog.*2[\s\S]*@2:e1.*Discard/i);
  const key = await engine.execute({ action: 'press', key: 'Escape', app: app.id, readback: 'none' }, 'key');
  assert.ok(!key.isError, key.text);
  assert.deepEqual(pins, ['pin-1', 'pin-2']);
});

test('a dialog that appears between calls gets inspected without replaying a shortcut', async t => {
  const engine = await readEngine(t, {
    windows: [{ id: 8, title: 'Save', focused: true, dialog: true, minimized: false }],
    read: (id = 1) => Effect.succeed({ windowId: id, title: 'Draft', leaseId: 'editor',
      snapshotId: 'pin-' + id, nodes: [button('1', id === 1 ? 'Open' : 'Cancel')] }),
    act: () => assert.fail('unexpected input'),
  });
  const reply = await engine.execute({ action: 'press', key: 'Meta+s', app: app.id, readback: 'none' }, 'key');
  assert.equal(reply.isError, true);
  assert.match(reply.text, /No input sent[\s\S]*@2:e1.*Cancel/);
});

test('ambiguous short refs and wrong-window refs return fresh controls without dispatch', async t => {
  let reads = 0;
  const engine = await readEngine(t, {
    read: (id = 1) => Effect.succeed({ windowId: id, title: 'Draft', traversalComplete: true,
      nodes: [button(String(++reads), id === 2 ? 'Second document' : 'Version ' + reads)] }),
    act: () => assert.fail('unexpected input'),
  });
  await engine.execute({ action: 'read', app: app.id }, 'read');
  const stale = await engine.execute({ action: 'click', app: app.id, ref: 'e1' }, 'short');
  assert.equal(stale.code, 'unknown-ref');
  assert.match(stale.text, /@3:e1.*Version 3/);
  const wrong = await engine.execute({ action: 'click', app: app.id, ref: '@1:e1', windowId: 2 }, 'wrong');
  assert.equal(wrong.code, 'invalid');
  assert.match(wrong.text, /@4:e1.*Second document/);
});

test('a stale match beyond the REPL error cap is surfaced first', async t => {
  const nodes = Array.from({ length: 500 }, (_, i) => button(String(i), 'A different item with a long name ' + i));
  nodes.push(button('501', 'North'));
  const engine = await readEngine(t, {
    read: () => Effect.succeed({ title: 'List', windowId: 1, traversalComplete: false, nodes }),
    act: () => Effect.fail(new DriverError({ code: 'stale_element', message: 'gone' })),
  });
  const result = await engine.execute({ app: app.id, action: 'click', ref: '@1:e501', readback: 'none' }, 'click');
  assert.match(result.text.slice(0, 1000), /@2:e501.*North/);
});

test('unobserved shortcuts and parent-pinned keys cannot cross a dialog', async t => {
  const windows = [{ id: 1, title: 'Draft', focused: true, minimized: false, dialog: false }];
  const engine = startEngine(t, {
    windows, act: () => assert.fail('unexpected input'),
    read: (id = 1) => Effect.succeed({ windowId: id, title: 'Draft', snapshotId: 'pin-' + id,
      leaseId: 'editor', nodes: [button('1', id === 1 ? 'Open' : 'Cancel')] }),
  });
  const key = { action: 'press', key: 'Meta+s', app: app.id, readback: 'none' };
  const first = await engine.execute(key, 'first');
  assert.equal(first.isError, true);
  assert.match(first.text, /No key sent[\s\S]*@1:e1.*Open/);
  windows[0]!.focused = false;
  windows.push({ id: 2, title: 'Save', focused: true, minimized: false, dialog: true });
  const next = await engine.execute({ ...key, windowId: 1 }, 'parent');
  assert.equal(next.isError, true);
  assert.match(next.text, /No input sent[\s\S]*@2:e1.*Cancel/);
});

test('page dialog is scoped to its modal and rejects authentication before acting', async t => {
  const actions: Step[] = [];
  const message = { id: '1', role: 'AXStaticText', label: '', value: 'Proceed?', depth: 1, verbs: [] } as const;
  const tree: Tree = { title: 'Alert', windowId: 42, traversalComplete: true,
    nodes: [message, button('2', 'Cancel'), button('3', 'OK')] };
  let current = tree;
  const engine = startEngine(t, {
    read: () => actions.length && current === tree ? Effect.fail(new DriverError({ message: 'no active alert found' })) : Effect.succeed(current),
    act: step => { actions.push(step); return Effect.succeed({ effect: 'unverifiable' }); },
  });
  const call = (value = 'read') => engine.execute({ action: 'dialog', app: 'Editor', value }, 'dialog');
  assert.deepEqual((await call()).details, { kind: 'confirm', message: 'Proceed?', windowId: 42 });
  assert.equal((await call('dismiss')).isError, undefined);
  assert.equal(actions[0]?.node, '2');
  for (const unsafe of [
    { ...tree, truncated: true },
    { ...tree, nodes: [...tree.nodes, { ...message, secure: true }] },
    { ...tree, nodes: [...tree.nodes, { ...message, role: 'password' }] },
    { ...tree, nodes: [...tree.nodes, { ...message, value: 'Sign in to continue' }] },
    { ...tree, nodes: [...tree.nodes, button('4', 'OK')] },
  ]) {
    current = unsafe;
    assert.equal((await call('accept')).isError, true);
  }
  assert.equal(actions.length, 1);
});

test('UIA and AT-SPI file fields and prompt responses use the modal controls', async t => {
  const { fileField } = await import('./browser.ts');
  for (const [role, fieldRole] of [['button', 'edit'], ['push button', 'entry']]) {
    const field: Node = { role: fieldRole!, label: 'File name:', id: '3', depth: 1, verbs: ['type'] };
    const modal = (label: string): Tree => ({ title: 'Dialog', windowId: 7, traversalComplete: true,
      nodes: [{ ...button('1', label), role: role! }, { ...button('2', 'Cancel'), role: role! }, field] });
    const picker = modal('Open');
    assert.equal(fileField(picker), field);
    assert.equal(fileField({ ...picker, nodes: [...picker.nodes, field] }), undefined);
    assert.equal(fileField({ ...picker, nodes: [...picker.nodes, { ...field, secure: true }] }), undefined);
    const actions: Step[] = [];
    const prompt = modal('OK');
    const repl = await startRepl(t, {
      read: () => actions.some(a => a.verb === 'click') ? Effect.fail(new DriverError({ message: 'no active alert found' }))
        : Effect.succeed({ ...prompt, nodes: [...prompt.nodes.slice(0, 2), { ...field, label: 'Color?', value: actions[0]?.value ?? '' }] }),
      act: step => { actions.push(step); return Effect.succeed({ effect: 'unverifiable' }); },
    });
    const answer = await repl('return await computer.getApp("Editor").dialog("accept", "blue")');
    assert.equal(answer.isError, false, answer.text);
    assert.equal(JSON.parse(answer.text).sent, 'accept');
    assert.equal(JSON.parse(answer.text).closed, true);
    assert.deepEqual(actions.map(a => [a.verb, a.node]), [['type', '3'], ['click', '1']]);
  }
});

test('a pop-up that drops the first press is pressed again on a Mac, and one that stays open is reported', async t => {
  const question = (id: number, text: string): Tree => ({ title: 'Dialog', windowId: id, traversalComplete: true,
    nodes: [button('1', 'OK'), button('2', 'Cancel'), { id: '3', role: 'AXStaticText', label: '', value: text, depth: 1, verbs: [] }] });
  const run = async (closes: (presses: number) => Tree | undefined) => {
    let presses = 0;
    const repl = await startRepl(t, {
      read: () => { const open = closes(presses); return open ? Effect.succeed(open) : Effect.fail(new DriverError({ message: 'no active alert found' })); },
      act: () => { presses++; return Effect.succeed({ effect: 'unverifiable' }); },
    });
    const result = await repl('return await computer.getApp("Editor").dialog("accept")');
    assert.equal(result.isError, false, result.text);
    return { presses, ...JSON.parse(result.text) };
  };
  const mac = process.platform === 'darwin';
  const dropped = await run(n => n < 2 ? question(7, 'Delete?') : undefined);
  assert.deepEqual([dropped.presses, dropped.closed], mac ? [2, true] : [1, false]);
  const stuck = await run(() => question(7, 'Delete?'));
  assert.deepEqual([stuck.presses, stuck.closed], [mac ? 2 : 1, false]);
  assert.match(stuck.next, /still open/);
  // The page's next question is a different pop-up and must not get the answer meant for the first.
  for (const next of [question(8, 'Delete?'), question(7, 'Really?')]) {
    const chained = await run(n => n < 1 ? question(7, 'Delete?') : next);
    assert.deepEqual([chained.presses, chained.closed], [1, true]);
  }
});

test('a Mac pop-up is waited for until its window is listed, and until its emptied window is gone', { skip: process.platform !== 'darwin' }, async t => {
  const popup: Tree = { title: 'site says', windowId: 7, traversalComplete: true,
    nodes: [{ id: '1', role: 'AXStaticText', label: '', value: 'Go?', depth: 1, verbs: [] }, button('2', 'Cancel'), button('3', 'OK')] };
  const emptied: Tree = { title: 'site says', windowId: 7, nodes: [{ id: '1', role: 'AXMenuBar', label: '', depth: 0, verbs: [] }] };
  const steps = ['unlisted', popup, 'none', emptied, 'none', { ...popup, windowId: 3, title: 'Page' }];
  let pressed = 0;
  const repl = await startRepl(t, {
    read: () => {
      const next = steps.shift();
      return typeof next === 'object' ? Effect.succeed(next as Tree) : Effect.fail(new DriverError({
        message: next === 'unlisted' ? 'surface window 7 could not be verified in CGWindowList' : 'no active alert found' }));
    },
    act: () => { pressed++; return Effect.succeed({ effect: 'unverifiable' }); },
  });
  const result = await repl('return await computer.getApp("Editor").dialog("accept")');
  assert.deepEqual(JSON.parse(result.text), { kind: 'confirm', windowId: 7, sent: 'accept', closed: true });
  assert.deepEqual([pressed, steps.length], [1, 0]);
});

test('a Linux Chromium pop-up gives its question, and the notice strip left behind is not another pop-up', async t => {
  const node = (id: string, role: string, label = '', depth = 1): Node => ({ id, role, label, depth, verbs: role === 'button' ? ['click'] : [] });
  const popup: Tree = { title: 'site says', windowId: 7, traversalComplete: true, nodes: [node('1', 'dialog', 'site says', 0),
    node('2', 'heading', 'site says'), node('3', 'static'), node('4', 'static', 'Really delete?'), node('5', 'button', 'Cancel'), node('6', 'button', 'OK')] };
  const strip: Tree = { title: 'Infobar', windowId: 7, traversalComplete: true,
    nodes: [node('1', 'alert', 'Infobar', 0), node('2', 'static', 'Unsupported flag'), node('3', 'button', 'Close')] };
  const pressed: string[] = [];
  const repl = await startRepl(t, {
    read: () => Effect.succeed(pressed.length ? strip : popup),
    act: step => { pressed.push(step.node!); return Effect.succeed({ effect: 'unverifiable' }); },
  });
  assert.equal(JSON.parse((await repl('return await computer.getApp("Editor").dialog()')).text).message, 'Really delete?');
  assert.deepEqual(JSON.parse((await repl('return await computer.getApp("Editor").dialog("accept")')).text),
    { kind: 'confirm', windowId: 7, sent: 'accept', closed: true });
  assert.deepEqual(pressed, ['6']);
  assert.equal((await repl('return await computer.getApp("Editor").dialog("accept")')).isError, true);
  assert.equal(pressed.length, 1);
});

test('download observation ignores old files and tracks temporary names and direct writes', async t => {
  const { Downloads } = await import('./browser.ts');
  const { mkdtemp, mkdir, writeFile, rename, rm, open } = await import('node:fs/promises');
  const { tmpdir } = await import('node:os');
  const { join } = await import('node:path');
  const dir = await mkdtemp(join(tmpdir(), 'downloads-'));
  t.after(() => rm(dir, { recursive: true }));
  const watch = new Downloads(dir);
  const poll = async () => {
    const result = await watch.poll(false);
    assert.ok('files' in result);
    return result.files;
  };
  await writeFile(join(dir, 'old'), 'old');
  await watch.poll(true);
  const file = await open(join(dir, 'direct.txt'), 'w');
  try {
    await file.write('partial');
    if (process.platform === 'darwin') await file.utimes(1, 1);
    assert.deepEqual(await poll(), [{ name: 'direct.txt', status: 'in_progress' }]);
  } finally { await file.close(); }
  await watch.poll(true);
  await mkdir(join(dir, 'a.txt.download'));
  await writeFile(join(dir, 'Unconfirmed 73.crdownload'), 'chrome');
  await writeFile(join(dir, 'b.txt.part'), 'firefox');
  const active = await poll();
  assert.equal(active.length, 3);
  assert.ok(active.every(f => f.status === 'in_progress'));
  await rename(join(dir, 'Unconfirmed 73.crdownload'), join(dir, 'final.txt'));
  await rename(join(dir, 'b.txt.part'), join(dir, 'b.txt'));
  const after = await poll();
  assert.deepEqual(after.filter(f => f.status === 'complete').map(f => f.name).sort(), ['b.txt', 'final.txt']);
  assert.equal(after.length, 3);
  assert.deepEqual(await poll(), after);
});

test('Safari download permission binds Allow to the origin and never accepts another permission', async t => {
  const safari = { ...app, id: 'com.apple.Safari', name: 'Safari' };
  const question = 'Do you want to allow downloads on “files.example.org”?';
  const origin = 'https://files.example.org:8443';
  const nodes: Node[] = [
    { id: '1', role: 'AXGroup', label: question, depth: 0, verbs: [] },
    { id: '2', role: 'AXStaticText', value: origin + '/report.pdf?year=2026', label: '', depth: 1, verbs: [] },
    { id: '3', role: 'AXTextArea', value: 'You can change which websites can download files in the Websites section of Safari Settings.', label: '', depth: 2, verbs: ['type'] },
    button('4', 'Cancel'), button('5', 'Allow'),
    { id: '6', role: 'AXStaticText', value: question, label: '', depth: 1, verbs: [] },
  ];
  let current = nodes;
  const actions: Step[] = [];
  const repl = await startRepl(t, {
    apps: () => [safari, app],
    read: () => Effect.succeed({ title: 'Alert', windowId: 18, traversalComplete: true, nodes: current }),
    act: step => { actions.push(step); return Effect.succeed({ effect: 'unverifiable' }); },
  });
  const call = (args: string, target = 'Safari') => repl('return await computer.getApp("' + target + '").dialog(' + args + ')');
  const result = await call('');
  assert.equal(result.isError, false, result.text);
  assert.deepEqual(JSON.parse(result.text), { kind: 'download_permission', message: question, origin, windowId: 18 });
  assert.equal((await call('"dismiss"')).isError, false);
  assert.equal((await call('"accept", "' + origin + '"')).isError, false);
  assert.equal((await call('"accept"')).isError, true);
  assert.equal((await call('"accept", "https://files.example.org"')).isError, true);
  assert.equal((await call('"accept", "' + origin + '"', 'Editor')).isError, true);
  for (current of [
    nodes.with(0, { ...nodes[0]!, label: 'Allow camera access?' }),
    nodes.with(1, { ...nodes[1]!, value: 'https://another.example.org/file' }),
    nodes.with(1, { ...nodes[1]!, value: 'file:///tmp/report' }),
    [...nodes, button('7', 'Allow')],
    [...nodes, { ...nodes[2]!, role: 'AXTextField', secure: true }],
  ]) assert.equal((await call('"accept", "' + origin + '"')).isError, true);
  assert.deepEqual(actions.map(a => [a.verb, a.node]), [['click', '4'], ['click', '5']]);
});

test('a short blank notice cannot steal a key or block a shortcut to the last document', async t => {
  const windows: AppWindow[] = [
    { id: 41, title: 'Sketchpad', focused: false, minimized: false },
    { id: 53, title: ' ', focused: true, minimized: false, bounds: { x: 2, y: 5, width: 310, height: 97 } },
  ];
  const pins: string[] = [];
  const engine = await readEngine(t, {
    windows, read: (id = 41) => Effect.succeed({ windowId: id, title: id === 41 ? 'Sketchpad' : '',
      snapshotId: 'snap-' + id, leaseId: 'draw', nodes: [button('1', 'Pen')] }),
    act: s => { pins.push(s.snapshotPin!.snapshotId); return Effect.succeed({ effect: 'confirmed',
      evidence: { kind: 'value_readback', detail: 'changed' } }); },
  });
  const press = (key: string) => engine.execute({ action: 'press', app: app.id, key, readback: 'none' }, key);
  const shortcut = await press('Meta+j');
  assert.ok(!shortcut.isError, shortcut.text);
  await engine.execute({ action: 'read', app: app.id, windowId: 53 }, 'notice');
  await press('ArrowDown');
  assert.deepEqual(pins, ['snap-41', 'snap-41']);
  windows.push({ id: 65, title: 'Palette', focused: false, minimized: false });
  const blocked = await press('Meta+j');
  assert.match(blocked.text, /Palette.*windowId: 41/);
  assert.equal(pins.length, 2);
});

test('an unscoped key follows the last successful ref action even without readback', async t => {
  const pins: string[] = [];
  const engine = await readEngine(t, {
    windows: [7, 9].map(id => ({ id, title: 'Board ' + id, minimized: false, focused: id === 9 })),
    read: (id = 7) => Effect.succeed({ windowId: id, title: 'Board ' + id, nodes: [button('1', 'Pen')],
      leaseId: 'draw', snapshotId: 'snap-' + id }),
    act: s => { pins.push(s.snapshotPin!.snapshotId); return Effect.succeed({ effect: 'unverifiable' }); },
  });
  await engine.execute({ action: 'read', app: app.id, windowId: 9 }, 'other');
  await engine.execute({ action: 'click', ref: '@1:e1', readback: 'none' }, 'pen');
  await engine.execute({ action: 'press', app: app.id, key: 'ArrowUp', readback: 'none' }, 'up');
  assert.deepEqual(pins, ['snap-7', 'snap-7']);
});

test('a notice without a document pin refuses implicit keys and identifies the document', async t => {
  const engine = await readEngine(t, {
    windows: [{ id: 1, title: '', focused: true, minimized: false, bounds: { x: 0, y: 0, width: 390, height: 92 } },
      { id: 71, title: 'Canvas', focused: false, minimized: false }],
    act: () => assert.fail('unobserved document or notice received input'),
  });
  const result = await engine.execute({ action: 'press', app: app.id, key: 'Return' }, 'key');
  assert.match(result.text, /No input sent.*71/);
});

test('spreadsheet tab inventory survives truncated and unchanged reads and excludes tool tabs', () => {
  for (const [id, group, role, flag] of [
    ['org.libreoffice.script#123', 'AXTabGroup', 'AXRadioButton', 'checked'],
    ['com.apple.Numbers', 'AXRadioGroup', 'AXRadioButton', 'selected'],
    ['com.apple.iWork.Numbers', 'AXTabBar', 'AXButton', 'selected'],
    ['excel.exe', 'tab_group', 'tab', 'selected'],
  ] as const) {
    const reads = new ObservationHistory(String);
    const nodes: Node[] = [
      { ...button('1', 'Ribbon'), role: group },
      { ...button('2', 'Paint'), role, depth: 1, flags: [flag] },
      { ...button('3', 'Sheet tabs'), role: group },
      ...['Canopy', 'Reef', 'Tundra'].map((label, i) => ({ ...button(String(4 + i), label), depth: 1, role,
        flags: i === 1 ? [flag] : [] })),
    ];
    for (const outputMode of ['full', 'unchanged'] as const) {
      const result = reads.record({ ...app, id }, { title: 'Biomes', windowId: 41, nodes,
        totalNodes: nodes.length, shownNodes: 2, truncated: true, outputMode });
      const inventory = result.text.split('\n').find(l => l.startsWith('Sheets'));
      assert.match(inventory ?? '', /Canopy.*Reef" \(active\).*Tundra/, id);
      assert.doesNotMatch(inventory!, /Paint/);
      assert.match(inventory!, /@\d+:e6/);
    }
  }
});

test('a sheet click checks the newly active tab before another batch edit', async t => {
  for (const switches of [true, false]) {
    const calc = { ...app, id: 'org.libreoffice.script', name: 'LibreOffice' };
    let clicks = 0, reads = 0;
    const engine = startEngine(t, {
      apps: () => [calc],
      read: () => Effect.succeed({ title: 'Biomes', windowId: 41, leaseId: 'grid', snapshotId: String(++reads),
        nodes: [{ ...button('1', ''), role: 'AXTabGroup' }, ...['Canopy', 'Reef'].map((label, i) => ({
          ...button(String(i + 2), label), depth: 1, role: 'AXRadioButton',
          flags: [i === (switches && clicks ? 1 : 0) ? 'checked' : 'unchecked'],
        }))] }),
      act: () => { clicks++; return Effect.succeed({ effect: 'unverifiable' }); },
    });
    await engine.execute({ action: 'read', app: calc.id }, 'read');
    const result = await engine.execute({ action: 'batch', app: calc.id, readback: 'none',
      steps: [{ action: 'click', ref: '@1:e3' }, { action: 'press', key: 'ArrowRight' }] }, 'switch');
    assert.ok(reads >= 2, result.text);
    assert.equal(clicks, switches ? 2 : 1);
    assert.equal(!!result.isError, !switches, result.text);
    assert.match(result.text, switches ? /Reef.*active/i : /Canopy.*active/i);
  }
});

test('a sheet click waits for a read slower than the usual check', async t => {
  const calc = { ...app, id: 'libreoffice', name: 'LibreOffice' };
  let clicked = false, reads = 0;
  const engine = startEngine(t, {
    apps: () => [calc],
    read: () => Effect.sync(() => ({ title: 'Biomes', windowId: 41, leaseId: 'grid', snapshotId: String(++reads),
      nodes: [{ ...button('1', ''), role: 'page tab list' }, ...['Canopy', 'Reef'].map((label, i) => ({
        ...button(String(i + 2), label), depth: 1, role: 'page tab', flags: i === Number(clicked) ? ['selected'] : [] }))],
    })).pipe(Effect.delay(clicked ? 900 : 0)),
    act: () => { clicked = true; return Effect.succeed({ effect: 'unverifiable' }); },
  });
  await engine.execute({ action: 'read', app: calc.id }, 'read');
  const result = await engine.execute({ action: 'click', app: calc.id, ref: '@1:e3', readback: 'none' }, 'switch');
  assert.ok(!result.isError, result.text);
  assert.match(result.text, /Reef.*active/i);
});

test('opening a closed app waits for its controls, and a constantly changing one only briefly', async t => {
  for (const [name, count] of [['grows', (reads: number) => Math.min(reads, 4)], ['never settles', (reads: number) => reads]] as const) {
    const closed = { ...app, running: false };
    let reads = 0;
    const engine = startEngine(t, {
      apps: () => [closed],
      read: () => Effect.sync(() => ({ title: 'Notes', windowId: 7, traversalComplete: true,
        nodes: Array.from({ length: count(++reads) }, (_, i) => button(String(i + 1), `Control ${i + 1}`)) })),
    });
    const started = Date.now();
    const result = await engine.execute({ action: 'open', app: closed.id }, 'open');
    assert.ok(!result.isError, result.text);
    assert.match(result.text, /Control 4/, name);
    assert.ok(Date.now() - started < 3_000, name);
  }
});

test('acting on a disabled control names that as the reason', async t => {
  let acts = 0;
  const engine = startEngine(t, {
    nodes: [{ ...button('1', 'Count'), verbs: [], flags: ['disabled'] }],
    act: () => { acts++; return Effect.succeed({ effect: 'unverifiable' }); },
  });
  await engine.execute({ action: 'read', app: app.id }, 'read');
  const result = await engine.execute({ action: 'click', app: app.id, ref: '@1:e1' }, 'click');
  assert.ok(result.isError);
  assert.match(result.text, /Count.*is disabled/);
  assert.equal(acts, 0);
});

test('plain text rows can be dragged by ref, but not secret ones', async t => {
  const bounds = { x: 10, y: 10, width: 200, height: 30 };
  const label = (id: string, text: string, extra: Partial<Node> = {}): Node =>
    ({ ...button(id, text), role: 'label', verbs: [], bounds, ...extra });
  const steps: Step[] = [];
  const engine = startEngine(t, {
    nodes: [label('1', 'Order lunch'), label('2', 'Share notes'), label('3', 'Recovery phrase', { sensitive: true }), { ...label('4', 'Buy milk'), bounds: undefined }],
    act: step => { steps.push(step); return Effect.succeed({ effect: 'unverifiable' }); },
  });
  const drag = async (ref: string) => {
    const read = await engine.execute({ action: 'read', app: app.id, disableDiffing: true }, 'read');
    const at = read.text.match(/@(\d+):e1/)![1];
    return engine.execute({ action: 'drag', app: app.id, ref: `@${at}:${ref}`, toRef: `@${at}:e2`, readback: 'none' }, 'drag');
  };
  // Linux leaves the position of plain text out of a read; the driver looks it up.
  for (const ref of ['e1', 'e4']) assert.ok(!(await drag(ref)).isError, ref);
  assert.equal(steps.length, 2);
  assert.ok((await drag('e3')).isError);
  assert.equal(steps.length, 2);
});

test("a dialog's tabs are not worksheets", () => {
  const nodes = [{ ...button('1', 'Format Cells'), role: 'dialog' }, { ...button('2', ''), role: 'page tab list', depth: 1 },
    ...['Numbers', 'Font'].map((label, i) => ({ ...button(String(i + 3), label), depth: 2, role: 'page tab', flags: i ? [] : ['selected'] }))];
  const result = new ObservationHistory(String).record({ ...app, id: 'libreoffice' }, { title: 'Format Cells', nodes });
  assert.doesNotMatch(result.text, /Sheets/);
});

test('sheet reads report unknown selection when evidence conflicts, without exposing hidden labels', () => {
  const reads = new ObservationHistory(String);
  const book = { ...app, id: 'excel.exe#104' };
  const tabs = ['Canopy', 'Reef', 'Tundra'].map((label, i) => ({
    ...button(String(i + 2), label), depth: 1, role: 'tab', flags: ['selected'], sensitive: i === 0,
  }));
  const result = reads.record(book, { title: 'Biomes', nodes: [{ ...button('1', 'Sheet tabs'), role: 'tab_group' },
    ...tabs], outputMode: 'diff', treeMarkdown: 'Changed cell' });
  assert.match(result.text, /Sheets \(active unknown\).*Reef.*Tundra/);
  assert.doesNotMatch(result.text, /Canopy|\(active\)/);
});

test('a flattened Calc tab strip can identify the active tab by its grid name', () => {
  const reads = new ObservationHistory(String);
  const book = { ...app, id: 'org.libreoffice.script' };
  const nodes = [{ ...button('1', 'Biomes'), role: 'AXWindow' }, { ...button('2', 'Reef'), role: 'AXTable', depth: 1 },
    ...['Canopy', 'Reef'].map((label, i) => ({ ...button(String(i + 3), label), depth: 1, role: 'AXRadioButton' }))];
  const result = reads.record(book, { title: 'Biomes', nodes });
  assert.match(result.text, /Sheets.*Canopy.*Reef" \(active\)/);
});
