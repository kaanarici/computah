import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
import type { AppInfo, Node, Tree, Verb } from './driver.ts';
import { ObservationHistory } from './history.ts';
import { diffTree, renderTree } from './render.ts';

const APP: AppInfo = { id: 'dev.computah.compress', name: 'CompressApp', signer: 'test', running: true };
const PRELUDE = readFileSync(new URL('../../runtime/code-mode-prelude.js', import.meta.url), 'utf8');

const makeNode = (id: string, role: string, depth: number, extra: Partial<Node> = {}): Node => ({
  id,
  role,
  label: '',
  depth,
  verbs: [],
  ...extra,
});

const toMap = (nodes: readonly Node[]) => new Map(nodes.map((n, i) => [`e${i + 1}`, n]));

function makePreludeRuntime(handler: (args: Record<string, unknown>) => Promise<unknown>) {
  const ctx = vm.createContext({
    __computerStructured: handler,
    tools: { computer: async (args: Record<string, unknown>) => ((await handler(args)) as { text: string }).text },
  });
  return vm.runInContext(`${PRELUDE};\ncomputer;`, ctx);
}

test('collapses nested structural wrapper chains with accurate indentation and original refs', () => {
  const nodes: Node[] = [
    makeNode('1', 'AXWindow', 0, { label: 'Workspace' }),
    makeNode('2', 'AXGroup', 1),
    makeNode('3', 'generic', 2),
    makeNode('4', 'panel', 3),
    makeNode('5', 'section', 4),
    makeNode('6', 'AXButton', 5, { label: 'Save', verbs: ['click'] }),
    makeNode('7', 'AXButton', 5, { label: 'Cancel', verbs: ['click'] }),
    makeNode('8', 'AXGroup', 2, { label: 'Sidebar' }),
    makeNode('9', 'filler', 3),
    makeNode('10', 'AXLink', 4, { label: 'Inbox', verbs: ['click'] }),
  ];
  const tree: Tree = { title: 'Workspace', windowId: 1, nodes, outputMode: 'full', traversalComplete: true };
  const out = renderTree('1', APP, 'window', tree, toMap(nodes), (s) => s);
  const bodyLines = out.text.split('\n').slice(1);

  assert.deepEqual(bodyLines, [
    '[@1:e1] AXWindow “Workspace”',
    '  [@1:e6] AXButton “Save”',
    '  [@1:e7] AXButton “Cancel”',
    '  [@1:e8] AXGroup “Sidebar”',
    '    [@1:e10] AXLink “Inbox”',
  ]);
  assert.equal((out.details.nodes as unknown[]).length, 10);
});

test('never folds actionable, labeled, valued, flagged, secret, shortcut, or landmark nodes', () => {
  const secret = 'TOP_SECRET_VALUE_98765';
  const nodes: Node[] = [
    makeNode('1', 'AXWindow', 0, { label: 'Guard' }),
    makeNode('2', 'AXGroup', 1, { label: 'Named Group' }),
    makeNode('3', 'generic', 1, { value: 'Valued Generic' }),
    makeNode('4', 'panel', 1, { verbs: ['click'] }),
    makeNode('5', 'section', 1, { secondaryActions: ['AXShowMenu'] }),
    makeNode('6', 'AXGroup', 1, { flags: ['focused'] }),
    makeNode('7', 'AXGroup', 1, { flags: ['disabled'] }),
    makeNode('8', 'AXGroup', 1, { flags: ['selected'] }),
    makeNode('9', 'AXGroup', 1, { flags: ['expanded'] }),
    makeNode('10', 'AXGroup', 1, { flags: ['collapsed'] }),
    makeNode('11', 'AXGroup', 1, { flags: ['scrollable'] }),
    makeNode('12', 'AXGroup', 1, { secure: true, value: secret }),
    makeNode('13', 'panel', 1, { sensitive: true, value: secret }),
    makeNode('14', 'AXGroup', 1, { shortcut: 'Cmd+K' }),
    makeNode('15', 'navigation', 1),
    makeNode('16', 'main', 1),
    makeNode('17', 'AXToolbar', 1),
    makeNode('18', 'AXScrollArea', 1),
    makeNode('19', 'region', 1),
    makeNode('20', 'AXGroup', 1), // the ONLY foldable wrapper
  ];
  const tree: Tree = { title: 'Guard', windowId: 2, nodes, outputMode: 'full', traversalComplete: true };
  const out = renderTree('1', APP, 'window', tree, toMap(nodes), (s) => s);

  for (let i = 1; i <= 19; i++) {
    assert.ok(out.text.includes(`[@1:e${i}]`), `must keep node e${i} (${nodes[i - 1]!.role})`);
  }
  assert.ok(!out.text.includes('[@1:e20]'), 'unlabeled non-actionable AXGroup e20 should fold');
  assert.ok(!out.text.includes(secret), 'secret must never leak into rendered text');
  assert.match(out.text, /\[@1:e12\] AXGroup “” \(secret, hidden\)/);
  assert.match(out.text, /\[@1:e13\] panel “” \(secret, hidden\)/);
  assert.match(out.text, /Focused UI element: \[@1:e6\] AXGroup/);
});

test('oversized wrapper-heavy Electron tree surfaces all tail actionable controls within 32 KiB budget', () => {
  const nodes: Node[] = [makeNode('1', 'AXWindow', 0, { label: 'Electron Workspace' })];
  let seq = 1;
  const actionableRefs: string[] = [];
  for (let row = 0; row < 250; row++) {
    for (let w = 0; w < 4; w++) {
      nodes.push(makeNode(String(++seq), w % 2 === 0 ? 'AXGroup' : 'generic', w + 1));
    }
    const id = String(++seq);
    nodes.push(makeNode(id, 'AXButton', 5, { label: `Approve Row ${row}`, verbs: ['click'] }));
    actionableRefs.push(`@1:e${nodes.length}`);
  }
  const tree: Tree = { title: 'Electron Workspace', windowId: 3, nodes, outputMode: 'full', traversalComplete: true };
  const out = renderTree('1', APP, 'window', tree, toMap(nodes), (s) => s);

  assert.ok(Buffer.byteLength(out.text) <= 32_768);
  assert.equal(out.details.truncated, false, 'folding 1,000 wrappers lets all 250 controls fit under 32 KiB');
  for (const ref of actionableRefs) {
    assert.ok(out.text.includes(`[${ref}]`), `missing actionable control ${ref}`);
  }
  assert.equal((out.details.nodes as unknown[]).length, nodes.length);
});

test('preserves exact shownNodes/totalNodes semantics, inherited-ref exclusion, and all-wrapper fallback', () => {
  const nodes: Node[] = [
    makeNode('1', 'AXGroup', 1),
    makeNode('2', 'AXButton', 2, { label: 'Visible', verbs: ['click'] }),
    makeNode('3', 'AXButton', 2, { label: 'BeyondShown', verbs: ['click'] }),
    makeNode('4', 'AXButton', 2, { label: 'Inherited', verbs: ['click'] }),
  ];
  const tree: Tree = { title: 'Paged', windowId: 4, nodes, shownNodes: 2, totalNodes: 3, outputMode: 'full' };
  const out = renderTree('1', APP, 'window', tree, toMap(nodes), (s) => s);

  assert.ok(out.text.includes('[@1:e2] AXButton “Visible”'));
  assert.ok(!out.text.includes('[@1:e1]'));
  assert.ok(!out.text.includes('[@1:e3]'));
  assert.ok(!out.text.includes('[@1:e4]'));
  assert.equal(out.details.truncated, true);
  assert.equal((out.details.nodes as unknown[]).length, 3);

  const emptyWrappers = [makeNode('1', 'AXGroup', 0), makeNode('2', 'generic', 1), makeNode('3', 'panel', 2)];
  const emptyOut = renderTree('2', APP, 'window', { title: 'Empty', nodes: emptyWrappers, outputMode: 'full' }, toMap(emptyWrappers), (s) => s);
  assert.match(emptyOut.text, /\(nothing here\)/);
  assert.equal((emptyOut.details.nodes as unknown[]).length, 3);
});

test('diffTree stays clean when a leaf changes inside folded wrappers, ignores wrapper-only churn, and redacts secrets', () => {
  const prevNodes: Node[] = [
    makeNode('1', 'AXWindow', 0, { label: 'Editor' }),
    makeNode('2', 'AXGroup', 1),
    makeNode('3', 'generic', 2),
    makeNode('4', 'panel', 3),
    makeNode('5', 'AXButton', 4, { label: 'Save', verbs: ['click'] }),
    makeNode('6', 'AXTextField', 4, { label: 'Title', value: 'Draft 1', verbs: ['type'] }),
    makeNode('7', 'AXTextField', 4, { label: 'Token', value: 'OLD_SECRET_1', secure: true, verbs: ['type'] }),
    makeNode('8', 'AXButton', 4, { label: 'Delete', verbs: ['click'] }),
  ];
  // 1. Wrapper-only churn: extra wrappers inserted, nothing meaningful changed -> unchanged
  const churnNodes: Node[] = [
    makeNode('1', 'AXWindow', 0, { label: 'Editor' }),
    makeNode('20', 'div', 1),
    makeNode('21', 'section', 2),
    makeNode('22', 'AXGroup', 3),
    makeNode('23', 'generic', 4),
    makeNode('24', 'panel', 5),
    makeNode('5', 'AXButton', 6, { label: 'Save', verbs: ['click'] }),
    makeNode('6', 'AXTextField', 6, { label: 'Title', value: 'Draft 1', verbs: ['type'] }),
    makeNode('7', 'AXTextField', 6, { label: 'Token', value: 'OLD_SECRET_1', secure: true, verbs: ['type'] }),
    makeNode('8', 'AXButton', 6, { label: 'Delete', verbs: ['click'] }),
  ];
  const unchanged = diffTree(toMap(prevNodes), toMap(churnNodes), '2');
  assert.equal(unchanged.mode, 'unchanged');
  assert.equal(unchanged.text, 'No changes in the accessibility tree.');

  // 2. Leaf changes + new control added inside wrappers + old control removed + secret updated
  const nextNodes: Node[] = [
    makeNode('1', 'AXWindow', 0, { label: 'Editor' }),
    makeNode('2', 'AXGroup', 1),
    makeNode('3', 'generic', 2),
    makeNode('4', 'panel', 3),
    makeNode('5', 'AXButton', 4, { label: 'Saved', verbs: ['click'] }),
    makeNode('6', 'AXTextField', 4, { label: 'Title', value: 'Draft 1', verbs: ['type'] }),
    makeNode('7', 'AXTextField', 4, { label: 'Token', value: 'NEW_SECRET_2', secure: true, flags: ['focused'], verbs: ['type'] }),
    makeNode('90', 'generic', 4),
    makeNode('91', 'AXButton', 5, { label: 'Publish', verbs: ['click'] }),
  ];
  const diff = diffTree(toMap(prevNodes), toMap(nextNodes), '3');
  assert.equal(diff.mode, 'diff');
  assert.equal(diff.changed, 2);
  assert.equal(diff.added, 1);
  assert.equal(diff.removed, 1);
  assert.ok(diff.text.includes('~   [@3:e5] AXButton “Saved”'), diff.text);
  assert.ok(diff.text.includes('+   [@3:e9] AXButton “Publish”'), diff.text);
  assert.ok(diff.text.includes('Removed IDs: 8'), diff.text);
  assert.ok(!diff.text.includes('[@3:e8]'), 'added wrapper e8 must be folded out of diff');
  assert.ok(!diff.text.includes('NEW_SECRET_2'), 'secret value must never leak in diffTree');
  assert.ok(diff.text.includes('(secret, hidden) (focused)'), diff.text);

  // 3. Full fallback when diff is not strictly shorter than folded full tree
  const smallPrev = [makeNode('1', 'AXButton', 0, { label: 'A', verbs: ['click'] })];
  const smallNext = [makeNode('1', 'AXButton', 0, { label: 'B', verbs: ['click'] })];
  const fb = diffTree(toMap(smallPrev), toMap(smallNext), '4');
  assert.equal(fb.mode, 'full_fallback');
  assert.equal(fb.text, '[@4:e1] AXButton “B”');

  // 4. Depth shift under a kept container triggers a diff change
  const flatPrev = [
    makeNode('1', 'AXWindow', 0, { label: 'W' }),
    makeNode('2', 'AXGroup', 1, { label: 'Panel' }),
    makeNode('3', 'AXButton', 1, { label: 'MoveMe', verbs: ['click'] }),
    ...Array.from({ length: 10 }, (_, i) => makeNode(String(10 + i), 'AXButton', 1, { label: `Keep ${i}`, verbs: ['click'] })),
  ];
  const nestedNext = [
    makeNode('1', 'AXWindow', 0, { label: 'W' }),
    makeNode('2', 'AXGroup', 1, { label: 'Panel' }),
    makeNode('3', 'AXButton', 2, { label: 'MoveMe', verbs: ['click'] }),
    ...Array.from({ length: 10 }, (_, i) => makeNode(String(10 + i), 'AXButton', 1, { label: `Keep ${i}`, verbs: ['click'] })),
  ];
  const moved = diffTree(toMap(flatPrev), toMap(nestedNext), '5');
  assert.equal(moved.mode, 'diff');
  assert.equal(moved.changed, 1);
  assert.ok(moved.text.includes('~     [@5:e3] AXButton “MoveMe”'), moved.text);
});

test('renderTree in diff mode strips newly added foldable wrapper lines while preserving leaf diffs', () => {
  const nodes: Node[] = [
    makeNode('10', 'AXGroup', 1),
    makeNode('11', 'generic', 2),
    makeNode('12', 'AXButton', 3, { label: 'Confirm', verbs: ['click'] }),
    makeNode('13', 'AXButton', 3, { label: 'Saved', verbs: ['click'] }),
  ];
  const tree: Tree = {
    title: 'DiffWin',
    windowId: 5,
    nodes,
    outputMode: 'diff',
    treeMarkdown: [
      'Accessibility changes (~ changed, + added):',
      '+   [10] group',
      '+     [11] generic',
      '+       [12] button "Confirm"',
      '~       [13] button "Saved"',
    ].join('\n'),
  };
  const out = renderTree('4', APP, 'window', tree, toMap(nodes), (s) => s);
  assert.ok(!out.text.includes('[@4:e1]'));
  assert.ok(!out.text.includes('[@4:e2]'));
  assert.ok(out.text.includes('+       [@4:e3] button "Confirm"'));
  assert.ok(out.text.includes('~       [@4:e4] button "Saved"'));
});

test('PBT parity against live render.ts: 32 KiB cap, inherited refs, secret redaction, 450-node tail, and find()/readNodes()', async () => {
  let state = 20261215 >>> 0;
  const rand = () => ((state = (Math.imul(state, 1664525) + 1013904223) >>> 0) / 0x100000000);
  const pick = <T,>(arr: readonly T[]): T => arr[Math.floor(rand() * arr.length)]!;
  const roles = ['AXButton', 'AXTextField', 'AXStaticText', 'AXCheckBox', 'AXRadioButton', 'AXGroup', 'generic', 'panel', 'section', 'button'];
  const verbs: Verb[] = ['click', 'type', 'check', 'select', 'press'];
  const flags = ['focused', 'selected', 'settable', 'disabled', 'checked', 'expanded', 'scrollable'];
  const labels = ['Save', 'Cancel', 'Controls', 'Publish', 'Überblick €120', '日本語', 'A'.repeat(260), '', '', ''];

  for (let run = 0; run < 150; run++) {
    const n = Math.floor(rand() * 70);
    const sentinels: string[] = [];
    const nodes: Node[] = Array.from({ length: n }, (_, i) => {
      const secure = rand() < 0.08;
      const sensitive = rand() < 0.05;
      const tok = secure || sensitive ? `SECRET_SENTINEL_${run}_${i}_Z9Q` : undefined;
      if (tok) sentinels.push(tok);
      const nodeVerbs = rand() < 0.45 ? [] : [pick(verbs)];
      const nodeFlags = rand() < 0.65 ? [] : [pick(flags)];
      return {
        id: String(i + 1),
        role: pick(roles),
        label: pick(labels),
        ...(tok ? { value: tok } : rand() < 0.25 ? { value: pick(labels) } : {}),
        depth: Math.floor(rand() * 9),
        verbs: nodeVerbs,
        ...(nodeFlags.length ? { flags: nodeFlags } : {}),
        ...(secure ? { secure: true } : {}),
        ...(sensitive ? { sensitive: true } : {}),
      };
    });
    const totalNodes = rand() < 0.5 ? Math.floor(rand() * (n + 1)) : undefined;
    const shownNodes = rand() < 0.5 ? Math.floor(rand() * (n + 1)) : undefined;
    const outputMode = pick(['full', 'full_fallback', 'query_projection'] as const);
    const tree: Tree = {
      title: 'TrustWindow',
      windowId: 77,
      nodes,
      outputMode,
      ...(totalNodes !== undefined ? { totalNodes } : {}),
      ...(shownNodes !== undefined ? { shownNodes } : {}),
      ...(outputMode === 'query_projection'
        ? { treeMarkdown: nodes.slice(0, Math.min(n, 5)).map((x, idx) => `[${idx + 1}] ${x.role} "${x.label.slice(0, 20)}"`).join('\n') }
        : {}),
    };
    const map = toMap(nodes);
    const rendered = renderTree('1', APP, 'window', tree, map, (s) => s);
    assert.ok(Buffer.byteLength(rendered.text) <= 32_768);
    const outNodes = rendered.details.nodes as Array<{ ref: string; value?: string; secure?: boolean; label: string; role: string; verbs: string[]; flags?: string[] }>;
    const allowedRefs = new Set(outNodes.map((x) => x.ref));
    if (outputMode === 'full' || outputMode === 'full_fallback') {
      assert.equal(outNodes.length, totalNodes !== undefined ? Math.min(n, totalNodes) : n);
    } else {
      assert.ok(outNodes.length <= Math.min(n, 5));
    }
    for (const m of rendered.text.matchAll(/\[(@1:e\d+)\]/g)) {
      assert.ok(allowedRefs.has(m[1]!), `leaked ref ${m[1]}`);
    }
    for (const tok of sentinels) assert.ok(!rendered.text.includes(tok));
    for (const outNode of outNodes) {
      const raw = map.get(outNode.ref.split(':')[1]!);
      if (raw?.secure || raw?.sensitive) {
        assert.equal(outNode.value, '[redacted]');
        assert.equal(outNode.secure, true);
      }
    }

    // Verify find() / readNodes() exact parity on full trees
    if (outputMode === 'full' && n > 0 && totalNodes === undefined && run < 40) {
      const history = new ObservationHistory((s) => s);
      const recorded = history.record(APP, tree, 'window');
      const computer = makePreludeRuntime(async () => recorded);
      const handle = computer.getApp(APP.id);
      const full = await handle.readNodes();
      const matcher = pick(['Save', { role: 'AXButton' }, { verb: 'click' }, { name: 'Publish' }]);
      const found = await handle.find(matcher);
      const oracle = (full.nodes as typeof outNodes).filter((x) => {
        if (typeof matcher === 'string') {
          return [x.label, x.value, x.role, x.ref].some((f) => String(f ?? '').toLowerCase().includes(matcher.toLowerCase()));
        }
        if ('role' in matcher) return x.role.toLowerCase().includes(matcher.role!.toLowerCase());
        if ('verb' in matcher) return x.verbs.includes(matcher.verb!);
        return (x.label + ' ' + (x.value ?? '')).toLowerCase().includes(matcher.name!.toLowerCase());
      });
      assert.deepEqual(new Set(found.map((x: { ref: string }) => x.ref)), new Set(oracle.map((x) => x.ref)));
    }
  }

  // Oversized 450-node tail retention
  const bigNodes = Array.from({ length: 450 }, (_, i) =>
    makeNode(String(i + 1), i === 449 ? 'AXRadioButton' : 'AXStaticText', 2, {
      label: i === 449 ? 'Controls' : `Row ${i} ${'x'.repeat(80)}`,
      verbs: i === 449 ? ['click'] : [],
    }),
  );
  const bigOut = renderTree('9', APP, 'window', { title: 'Large', nodes: bigNodes, outputMode: 'full' }, toMap(bigNodes), (s) => s);
  assert.equal(bigOut.details.truncated, true);
  assert.equal((bigOut.details.nodes as unknown[]).length, 450);
});
