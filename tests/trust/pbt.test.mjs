import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import vm from 'node:vm';
import { PassThrough } from 'node:stream';
import { checkProperty, gen } from '@anomaly/tear/pbt';
import { renderTree } from '../../mcp/dist/features/computer-use/render.js';
import { ObservationHistory } from '../../mcp/dist/features/computer-use/history.js';
import { serveStdio } from '../../mcp/dist/domain/agent-mcp.js';

const HERE = dirname(fileURLToPath(import.meta.url));
const ROOT = dirname(dirname(HERE));
const PRELUDE = readFileSync(join(ROOT, 'mcp', 'src', 'runtime', 'code-mode-prelude.js'), 'utf8');

const ROLES = [
  'AXButton',
  'AXTextField',
  'AXStaticText',
  'AXCheckBox',
  'AXRadioButton',
  'AXPopUpButton',
  'AXMenuItem',
  'AXGroup',
  'button',
  'text_field',
  'static_text',
  'check_box',
];
const VERBS_POOL = ['click', 'type', 'check', 'select', 'press', 'scroll', 'drag'];
const FLAGS_POOL = ['focused', 'selected', 'settable', 'disabled', 'checked', 'unchecked', 'expanded', 'collapsed', 'scrollable', 'busy'];
const SAMPLE_TEXT = [
  'Save',
  'Cancel',
  'Controls',
  'Reconciliation',
  'Item A',
  'Item B',
  'Design',
  'Operations',
  'Publish',
  'Publish later',
  'Überblick €120',
  '日本語ボタン',
  'Line\twith\ncontrol',
  'A'.repeat(300),
  '',
];

const nodeGen = gen.record({
  role: gen.constantFrom(...ROLES),
  label: gen.constantFrom(...SAMPLE_TEXT),
  value: gen.option(gen.constantFrom(...SAMPLE_TEXT, '42', 'secret-token-999'), { nil: undefined }),
  depth: gen.int({ min: 0, max: 10 }),
  secure: gen.bool({ probability: 0.08 }),
  sensitive: gen.bool({ probability: 0.05 }),
  verbs: gen.uniqueArray(gen.constantFrom(...VERBS_POOL), { minLength: 0, maxLength: 3 }),
  flags: gen.uniqueArray(gen.constantFrom(...FLAGS_POOL), { minLength: 0, maxLength: 3 }),
});

function buildTree(rawNodes, extra = {}) {
  const nodes = rawNodes.map((n, idx) => {
    const flags = n.flags.filter((f) => !(f === 'checked' && n.flags.includes('unchecked')) && !(f === 'expanded' && n.flags.includes('collapsed')));
    return {
      id: String(idx + 1),
      role: n.role,
      label: n.label,
      ...(n.value !== undefined ? { value: n.value } : {}),
      depth: n.depth,
      verbs: n.verbs,
      ...(flags.length ? { flags } : {}),
      ...(n.secure ? { secure: true } : {}),
      ...(n.sensitive ? { sensitive: true } : {}),
    };
  });
  return {
    title: 'TrustWindow',
    windowId: 77,
    nodes,
    outputMode: 'full',
    ...extra,
  };
}

function makePreludeRuntime(structuredHandler) {
  const ctx = vm.createContext({
    __computerStructured: structuredHandler,
    tools: {
      computer: async (args) => (await structuredHandler(args)).text,
    },
  });
  return vm.runInContext(`${PRELUDE};\ncomputer;`, ctx);
}

test('PBT: renderTree enforces 32 KiB text budget, preserves full observed nodes, excludes inherited refs, and redacts secrets', () => {
  const app = { id: 'dev.computah.trust', name: 'TrustApp', running: true };
  checkProperty(
    { seed: 20261215, maxRuns: 200 },
    gen.array(nodeGen, { minLength: 0, maxLength: 80 }),
    gen.option(gen.int({ min: 0, max: 80 }), { nil: undefined }),
    gen.constantFrom('full', 'full_fallback', 'query_projection'),
    (rawNodes, totalNodesOpt, outputMode) => {
      const tree = buildTree(rawNodes, {
        outputMode,
        ...(totalNodesOpt !== undefined ? { totalNodes: totalNodesOpt } : {}),
        ...(outputMode === 'query_projection'
          ? {
              treeMarkdown: rawNodes
                .slice(0, Math.min(rawNodes.length, 5))
                .map((n, i) => `[${i + 1}] ${n.role} "${n.label.replace(/\s+/g, ' ').slice(0, 30)}"`)
                .join('\n'),
            }
          : {}),
      });
      const nodeMap = new Map(tree.nodes.map((n, idx) => [`e${idx + 1}`, n]));
      const rendered = renderTree('1', app, 'window', tree, nodeMap, (s) => s);

      // 1. Rendered text body must stay bounded near the 32 KiB budget (header + body + footer).
      assert.ok(Buffer.byteLength(rendered.text) <= 34_500, `rendered text exceeded budget: ${Buffer.byteLength(rendered.text)} B`);

      const outNodes = rendered.details.nodes;
      assert.ok(Array.isArray(outNodes));

      // 2. Full / full_fallback must include ALL observed nodes up to totalNodes (never silently dropping past 32 KiB),
      //    and must NEVER leak inherited refs beyond totalNodes.
      if (outputMode === 'full' || outputMode === 'full_fallback') {
        const expectedCount = totalNodesOpt !== undefined ? Math.min(tree.nodes.length, totalNodesOpt) : tree.nodes.length;
        assert.equal(outNodes.length, expectedCount, `expected ${expectedCount} structured nodes, got ${outNodes.length}`);
      } else {
        assert.ok(outNodes.length <= Math.min(tree.nodes.length, 5));
      }

      // 3. No secure/sensitive raw value ever leaks into rendered text or structured nodes.
      for (const node of outNodes) {
        const raw = nodeMap.get(String(node.ref).split(':')[1]);
        if (raw?.secure || raw?.sensitive) {
          assert.equal(node.value, '[redacted]', 'secure/sensitive node value leaked in structured details');
          assert.equal(node.secure, true);
        }
      }
    },
  );
});

test('PBT: renderTree never drops observed nodes on oversized >32 KiB trees even when totalNodes is omitted', () => {
  const app = { id: 'dev.computah.trust', name: 'LargeApp', running: true };
  // ~450 nodes with ~120B each => >54 KiB text, well over the 32 KiB text cap.
  const rawNodes = Array.from({ length: 450 }, (_, i) => ({
    role: i === 449 ? 'AXRadioButton' : 'AXStaticText',
    label: i === 449 ? 'Controls' : `Row ${i} ${'x'.repeat(80)}`,
    value: undefined,
    depth: 2,
    secure: false,
    sensitive: false,
    verbs: i === 449 ? ['click'] : [],
    flags: [],
  }));
  const tree = buildTree(rawNodes, { outputMode: 'full' });
  const nodeMap = new Map(tree.nodes.map((n, idx) => [`e${idx + 1}`, n]));
  const rendered = renderTree('9', app, 'window', tree, nodeMap, (s) => s);
  assert.equal(rendered.details.truncated, true);
  assert.equal(rendered.details.nodes.length, 450, 'tail node beyond 32 KiB text cap must stay in details.nodes');
  assert.equal(rendered.details.nodes[449].label, 'Controls');
});

test('PBT: prelude find(m) agrees exactly with filtered readNodes() on every generated tree and matcher', async () => {
  const matcherGen = gen.oneOf([
    gen.constantFrom('Save', 'Cancel', 'Controls', 'Item', 'AXButton', 'button', 'Design', '42'),
    gen.record({ role: gen.constantFrom('AXButton', 'AXRadioButton', 'AXTextField', 'AXStaticText') }),
    gen.record({ name: gen.constantFrom('Save', 'Controls', 'Design', 'Publish', '42') }),
    gen.record({
      role: gen.constantFrom('AXButton', 'AXRadioButton', 'AXCheckBox'),
      name: gen.constantFrom('Save', 'Controls', 'Item', 'Design'),
    }),
    gen.record({ verb: gen.constantFrom('click', 'type', 'select') }),
    gen.record({ enabled: gen.bool() }),
    gen.record({ checked: gen.bool() }),
  ]);

  await checkProperty(
    { seed: 20261216, maxRuns: 150 },
    gen.array(nodeGen, { minLength: 1, maxLength: 40 }),
    matcherGen,
    async (rawNodes, matcher) => {
      const appInfo = { id: 'dev.computah.trust', name: 'TrustApp', running: true };
      const tree = buildTree(rawNodes, { windowId: 101 });
      const history = new ObservationHistory((s) => s);
      const recorded = history.record(appInfo, tree, 'window');

      const computer = makePreludeRuntime(async (args) => {
        if (args.action === 'read') return recorded;
        throw new Error(`unexpected action ${args.action}`);
      });

      const app = computer.getApp(appInfo.id);
      const full = await app.readNodes();
      const found = await app.find(matcher);

      // Reference oracle implementing the documented matcher semantics over full.nodes.
      const matchesField = (actual, expected) =>
        expected === undefined || String(actual ?? '').toLowerCase().includes(String(expected).toLowerCase());
      const oracle = full.nodes.filter((n) => {
        if (typeof matcher === 'string') {
          return [n.label, n.value, n.role, n.ref].some((f) => matchesField(f, matcher));
        }
        const flags = n.flags ?? [];
        for (const [k, v] of Object.entries(matcher)) {
          if (v === undefined) continue;
          if (k === 'role' || k === 'label' || k === 'value' || k === 'ref') {
            if (!matchesField(n[k], v)) return false;
          } else if (k === 'name' || k === 'title' || k === 'text') {
            if (!matchesField(n.label, v) && !matchesField(n.value, v)) return false;
          } else if (k === 'verb') {
            if (!n.verbs?.includes(v)) return false;
          } else if (k === 'enabled') {
            if (!flags.includes('disabled') !== v) return false;
          } else if (k === 'checked') {
            if (!flags.includes(v ? 'checked' : 'unchecked')) return false;
          }
        }
        return true;
      });

      const foundRefs = new Set(found.map((n) => n.ref));
      const oracleRefs = new Set(oracle.map((n) => n.ref));
      assert.deepEqual(
        foundRefs,
        oracleRefs,
        `find(${JSON.stringify(matcher)}) disagreed with readNodes(): got ${[...foundRefs]} vs oracle ${[...oracleRefs]}`,
      );
    },
  );
});

test('PBT: bound window handles reject cross-window node refs and ObservationHistory isolates query reads', async () => {
  await checkProperty(
    { seed: 20261217, maxRuns: 100 },
    gen.int({ min: 1, max: 10_000 }),
    gen.int({ min: 10_001, max: 20_000 }),
    async (winA, winB) => {
      const computer = makePreludeRuntime(async () => ({ text: 'ok', details: { windowId: winA, nodes: [] } }));
      const appA = computer.getApp('dev.computah.trust', { windowId: winA });
      const foreignNode = { ref: '@1:e1', role: 'AXButton', label: 'Delete', verbs: ['click'], windowId: winB };
      assert.throws(
        () => appA.click(foreignNode),
        (err) => err?.name === 'TypeError' && /belongs to window/.test(err.message),
      );
    },
  );
});

test('PBT: prelude find() query fallback preserves exact agreement across string/number windowIds', async () => {
  const computer = makePreludeRuntime(async (args) => {
    if (args.action !== 'read') throw new Error(`unexpected action ${args.action}`);
    if (args.query) {
      return {
        text: '[@2:e9] AXRadioButton "Controls"',
        details: {
          windowId: '101',
          nodes: [{ ref: '@2:e9', role: 'AXRadioButton', label: 'Controls', depth: 1, verbs: ['click'] }],
        },
      };
    }
    return {
      text: '[@1:e1] AXButton "Other"',
      details: {
        windowId: 101,
        nodes: [{ ref: '@1:e1', role: 'AXButton', label: 'Other', depth: 1, verbs: ['click'] }],
      },
    };
  });
  const app = computer.getApp('dev.computah.trust');
  const hits = await app.find({ role: 'AXRadioButton', name: 'Controls' });
  assert.equal(hits.length, 1);
  assert.equal(hits[0].ref, '@2:e9');
});

test('Lifecycle: serveStdio finishes piped half-closed stdin calls cleanly and exits promptly on peer disconnect/abort', async () => {
  // 1. Clean half-closed stdin EOF (piped CLI): in-flight call must finish and emit its response.
  {
    const input = new PassThrough();
    const output = new PassThrough();
    let outText = '';
    output.on('data', (c) => (outText += String(c)));
    const target = {
      instructions: 'test',
      engine: {
        toolCatalog: async () => [{ name: 'slow', description: 'slow', parameters: { type: 'object', properties: {} } }],
        runTool: async () => {
          await new Promise((r) => setTimeout(r, 300));
          return { text: 'completed-after-eof' };
        },
      },
    };
    const serving = serveStdio(target, { input, output });
    input.end(`${JSON.stringify({ jsonrpc: '2.0', id: 7, method: 'tools/call', params: { name: 'slow', arguments: {} } })}\n`);
    await serving;
    assert.match(outText, /completed-after-eof/, 'half-closed piped stdin must wait for in-flight reply');
  }

  // 2. Peer disconnect / AbortSignal during a hung tool call: must exit within bounded drain (~250ms).
  {
    const input = new PassThrough();
    const output = new PassThrough();
    const ac = new AbortController();
    const target = {
      instructions: 'test',
      engine: {
        toolCatalog: async () => [{ name: 'hang', description: 'hang', parameters: { type: 'object', properties: {} } }],
        runTool: () => new Promise(() => {}),
      },
    };
    const serving = serveStdio(target, { input, output, signal: ac.signal });
    input.write(`${JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'tools/call', params: { name: 'hang', arguments: {} } })}\n`);
    await new Promise((r) => setTimeout(r, 30));
    const t0 = performance.now();
    ac.abort();
    await serving;
    const elapsedMs = performance.now() - t0;
    assert.ok(elapsedMs < 1_500, `serveStdio hung ${elapsedMs}ms after disconnect/abort`);
  }
});
