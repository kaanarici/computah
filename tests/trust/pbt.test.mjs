import test from 'node:test';
import { checkEvents, checkSoak } from './mbt-live.mjs';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import vm from 'node:vm';
import { PassThrough } from 'node:stream';
import { checkProperty, gen } from '@anomaly/tear/pbt';
import { renderTree } from '../../mcp/dist/features/computer-use/render.js';
import { ObservationHistory } from '../../mcp/dist/features/computer-use/history.js';
import { HelperSupervisor } from '../../mcp/dist/features/computer-use/supervisor.js';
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

test('PBT: renderTree enforces 32 KiB text budget, excludes inherited refs in body & footer, and redacts unique secrets', () => {
  const app = { id: 'dev.computah.trust', name: 'TrustApp', running: true };
  checkProperty(
    { seed: 20261215, maxRuns: 200 },
    gen.array(nodeGen, { minLength: 0, maxLength: 80 }),
    gen.option(gen.int({ min: 0, max: 80 }), { nil: undefined }),
    gen.option(gen.int({ min: 0, max: 80 }), { nil: undefined }),
    gen.constantFrom('full', 'full_fallback', 'query_projection'),
    (rawNodes, totalNodesOpt, shownNodesOpt, outputMode) => {
      // Tag every secure/sensitive node with a unique sentinel so we can verify neither text nor details leaks it.
      const secretSentinels = [];
      const stamped = rawNodes.map((n, idx) => {
        if (n.secure || n.sensitive) {
          const tok = `SECRET_SENTINEL_${idx}_Z9Q`;
          secretSentinels.push(tok);
          return { ...n, value: tok };
        }
        return n;
      });
      const tree = buildTree(stamped, {
        outputMode,
        ...(totalNodesOpt !== undefined ? { totalNodes: totalNodesOpt } : {}),
        ...(shownNodesOpt !== undefined ? { shownNodes: shownNodesOpt } : {}),
        ...(outputMode === 'query_projection'
          ? {
              treeMarkdown: stamped
                .slice(0, Math.min(stamped.length, 5))
                .map((n, i) => `[${i + 1}] ${n.role} "${n.label.replace(/\s+/g, ' ').slice(0, 30)}"`)
                .join('\n'),
            }
          : {}),
      });
      const nodeMap = new Map(tree.nodes.map((n, idx) => [`e${idx + 1}`, n]));
      const rendered = renderTree('1', app, 'window', tree, nodeMap, (s) => s);

      // 1. Rendered text (including header, notice, and focused footer) stays strictly bounded by 32 KiB.
      assert.ok(Buffer.byteLength(rendered.text) <= 32_768, `rendered text exceeded 32 KiB budget: ${Buffer.byteLength(rendered.text)} B`);

      const outNodes = rendered.details.nodes;
      assert.ok(Array.isArray(outNodes));

      // 2. Full / full_fallback must include ALL observed nodes up to totalNodes, and NEVER leak
      //    inherited refs (> totalNodes) into structured details OR rendered text (including footer).
      const allowedRefs = new Set(outNodes.map((n) => String(n.ref)));
      if (outputMode === 'full' || outputMode === 'full_fallback') {
        const expectedCount = totalNodesOpt !== undefined ? Math.min(tree.nodes.length, totalNodesOpt) : tree.nodes.length;
        assert.equal(outNodes.length, expectedCount, `expected ${expectedCount} structured nodes, got ${outNodes.length}`);
      } else {
        assert.ok(outNodes.length <= Math.min(tree.nodes.length, 5));
      }
      for (const m of rendered.text.matchAll(/\[(@1:e\d+)\]/g)) {
        assert.ok(allowedRefs.has(m[1]), `rendered text leaked unobserved/inherited ref ${m[1]}`);
      }

      // 3. No unique secret sentinel ever leaks into rendered text OR structured nodes.
      for (const tok of secretSentinels) {
        assert.ok(!rendered.text.includes(tok), `secret sentinel ${tok} leaked into rendered.text`);
      }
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

test('PBT: ObservationHistory isolates overlapping two-window reads and bound handles reject foreign window refs', async () => {
  await checkProperty(
    { seed: 20261217, maxRuns: 60 },
    gen.int({ min: 1, max: 10_000 }),
    gen.int({ min: 10_001, max: 20_000 }),
    async (winA, winB) => {
      const appInfo = { id: 'dev.computah.trust', name: 'TrustApp', running: true };
      const history = new ObservationHistory((s) => s);
      const recA = history.record(
        appInfo,
        buildTree([{ role: 'AXButton', label: 'Delete', value: undefined, depth: 1, secure: false, sensitive: false, verbs: ['click'], flags: [] }], {
          title: 'Window A',
          windowId: winA,
        }),
        'window',
      );
      const recB = history.record(
        appInfo,
        buildTree([{ role: 'AXButton', label: 'Delete', value: undefined, depth: 1, secure: false, sensitive: false, verbs: ['click'], flags: [] }], {
          title: 'Window B',
          windowId: winB,
        }),
        'window',
      );
      const computer = makePreludeRuntime(async (args) => {
        if (args.action === 'read') return String(args.windowId) === String(winB) ? recB : recA;
        throw new Error(`unexpected action ${args.action}`);
      });
      const appA = computer.getApp(appInfo.id, { windowId: winA });
      const appB = computer.getApp(appInfo.id, { windowId: winB });
      const hitsB = await appB.find({ name: 'Delete' });
      assert.equal(hitsB.length, 1);
      // Verify genuine returned ref belongs to winB in ObservationHistory and differs from winA.
      const refB = history.resolve(hitsB[0].ref);
      const refA = history.resolve(recA.details.nodes[0].ref);
      assert.equal(refB?.read.windowId, winB);
      assert.equal(refA?.read.windowId, winA);
      assert.notEqual(hitsB[0].ref, recA.details.nodes[0].ref);
      // Verify genuine returned node from appB has no manual windowId hack yet prelude still
      // rejects clicking it on appA via ObservationHistory or bound window check.
      assert.equal(hitsB[0].windowId, undefined);
      assert.throws(
        () => appA.click({ ...hitsB[0], windowId: refB.read.windowId }),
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

  // 3. Clean stdin EOF followed by post-EOF abort must still settle within bounded drain.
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
    input.end(`${JSON.stringify({ jsonrpc: '2.0', id: 2, method: 'tools/call', params: { name: 'hang', arguments: {} } })}\n`);
    await new Promise((r) => setTimeout(r, 40));
    const t0 = performance.now();
    ac.abort();
    await serving;
    assert.ok(performance.now() - t0 < 1_500, 'post-EOF abort hung serveStdio');
  }

  // 4. Clean stdin EOF followed by stdout destroy must still settle within bounded drain.
  {
    const input = new PassThrough();
    const output = new PassThrough();
    const target = {
      instructions: 'test',
      engine: {
        toolCatalog: async () => [{ name: 'hang', description: 'hang', parameters: { type: 'object', properties: {} } }],
        runTool: () => new Promise(() => {}),
      },
    };
    const serving = serveStdio(target, { input, output });
    input.end(`${JSON.stringify({ jsonrpc: '2.0', id: 3, method: 'tools/call', params: { name: 'hang', arguments: {} } })}\n`);
    await new Promise((r) => setTimeout(r, 40));
    const t0 = performance.now();
    output.destroy();
    await serving;
    assert.ok(performance.now() - t0 < 1_500, 'post-EOF stdout destroy hung serveStdio');
  }

  // 5. Full in-flight capacity (64 stuck requests + 65th waiting) followed by abort must not hang.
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
    for (let i = 1; i <= 65; i++) {
      input.write(`${JSON.stringify({ jsonrpc: '2.0', id: i, method: 'tools/call', params: { name: 'hang', arguments: {} } })}\n`);
    }
    await new Promise((r) => setTimeout(r, 60));
    const t0 = performance.now();
    ac.abort();
    await serving;
    assert.ok(performance.now() - t0 < 1_500, 'capacity-blocked serveStdio hung on abort');
  }
});

test('Lifecycle: HelperSupervisor.shutdown still SIGKILLs a wedged helper despite concurrent requests during grace', async () => {
  // Mock helper that acknowledges `shutdown` immediately, ignores stdin EOF, and stays alive until SIGKILL.
  const mockScript = `
    let buf = '';
    process.stdin.on('data', (c) => {
      buf += String(c);
      for (let i; (i = buf.indexOf('\\n')) >= 0; buf = buf.slice(i + 1)) {
        const req = JSON.parse(buf.slice(0, i));
        const result = req.method === 'shutdown' ? { ok: true, shutdown: true } : { ok: true, pid: process.pid };
        process.stdout.write(JSON.stringify({ request_id: req.request_id, ok: true, result }) + '\\n');
      }
    });
    setInterval(() => {}, 60000);
  `;
  const sup = new HelperSupervisor({
    command: process.execPath,
    args: ['-e', mockScript],
    requestTimeoutMs: 5000,
  });
  const health = await sup.request('health', {});
  const helperPid = Number(health.pid);
  assert.ok(helperPid > 0);
  const shuttingDown = sup.shutdown();
  // Fire a concurrent health probe during the 300ms shutdown grace window.
  await new Promise((r) => setTimeout(r, 30));
  const concurrent = sup.request('health', {}).catch(() => null);
  await shuttingDown;
  await concurrent;
  await sup.close();
  // Original wedged helper PID must be dead (SIGKILLed by shutdown escalation), not orphaned.
  let alive = true;
  try {
    process.kill(helperPid, 0);
  } catch {
    alive = false;
  }
  assert.equal(alive, false, `wedged helper pid ${helperPid} survived shutdown during concurrent request`);
});

test('PBT: native event checks admit interleaving but reject missing, duplicate, foreign and misrouted input', () => {
  checkProperty({ seed: 20261219, maxRuns: 100 },
    gen.array(gen.bool(), {minLength: 2, maxLength: 80}),
    order => {
      const events = order.map((left, i) => (left ? 'A mark 0 ' : 'B mark 1 ') + i);
      const grouped = [...events.filter(e => e.startsWith('A')), ...events.filter(e => e.startsWith('B'))];
      checkEvents(events, grouped, 'ROUTING');
      const [first, ...rest] = events;
      for (const corrupted of [
        rest, [first, ...events], ['A key z', ...rest],
        [(first[0] === 'A' ? 'B' : 'A') + first.slice(1), ...rest],
      ]) assert.throws(() => checkEvents(corrupted, grouped, 'ROUTING'), /ROUTING/);
    });
});

test('PBT: soak rejects growth in either process, lost calls, latency drift and helper replacement', () => {
  checkProperty({seed: 20261220, maxRuns: 40}, gen.int({min: 0, max: 3}), gen.int({min: 10, max: 500}),
    (index, baseline) => {
      const times = [Array(200).fill(baseline), Array(200).fill(baseline)];
      const samples = Array.from({length: 10}, () => Array.from({length: 4}, (_, pid) => ({pid: pid + 1, rss: 80, handles: 12})));
      checkSoak(times, samples);
      const last = samples.at(-1)[index];
      for (const [field, delta, reason] of [['rss', 129, /RSS_GROWTH/], ['handles', 65, /HANDLE_GROWTH/], ['pid', 100, /process churn/]]) {
        last[field] += delta;
        assert.throws(() => checkSoak(times, samples), reason);
        last[field] -= delta;
      }
      times[index % 2].fill(2 * baseline + 51, 150);
      assert.throws(() => checkSoak(times, samples), /LATENCY_DRIFT/);
      times[index % 2].pop();
      assert.throws(() => checkSoak(times, samples), /incomplete calls/);
    });
});
