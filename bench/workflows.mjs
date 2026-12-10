#!/usr/bin/env node
import { mkdirSync, writeFileSync } from 'node:fs';
import { dirname } from 'node:path';
import { performance } from 'node:perf_hooks';
import { startMacWitness, startMcpClient } from './lib.mjs';

const args = process.argv.slice(2);
const outIdx = args.indexOf('--out');
const outPath = outIdx >= 0 ? args[outIdx + 1] : undefined;
const repeatIdx = args.indexOf('--repeat');
const repeat = repeatIdx >= 0 ? Number(args[repeatIdx + 1]) : 1;
if (!Number.isInteger(repeat) || repeat < 1) {
  throw new Error(`Invalid --repeat value: ${args[repeatIdx + 1]} (expected positive integer)`);
}

const witness = startMacWitness();
const mcp = startMcpClient(['--all-apps']);

const strictCursor = args.includes('--strict-cursor');

// `verify` runs after the witness stops, so a failed check still records how many samples the witness took.
async function runWorkflow(name, fn, verify = (value) => value) {
  const t0 = performance.now();
  let passed = false;
  let detail = '';
  let focusStole = false;
  let cursorMoved = false;
  let witnessSamples = 0;
  try {
    const watched = await witness.watch(fn);
    focusStole = watched.focusStole;
    cursorMoved = watched.cursorMoved;
    witnessSamples = watched.samples;
    detail = await verify(watched.value);
    passed = true;
  } catch (err) {
    detail = err instanceof Error ? err.message : String(err);
  }
  const ms = Number((performance.now() - t0).toFixed(1));
  return {
    name,
    // On macOS a witness that took no samples checked nothing, so the run cannot count as a pass.
    passed: passed && !focusStole && (!strictCursor || !cursorMoved) && (process.platform !== 'darwin' || witnessSamples > 0),
    ms,
    focusStole,
    cursorMoved,
    witnessSamples,
    detail,
  };
}

try {
  await mcp.init();
  const workflows = [];

  for (let iteration = 1; iteration <= repeat; iteration++) {
    const tag = (base) => (repeat > 1 ? `${base}#${iteration}` : base);

    // 1. Background Calculator arithmetic with independent readback verification
    workflows.push(
      await runWorkflow(tag('calculator_bg_arithmetic'), async () => {
        const res = await mcp.repl(`
          const c = computer.getApp("Calculator");
          await c.open();
          const { nodes } = await c.readNodes();
          const isBtn = (n) => /button$/i.test(n.role);
          const btn = (names) => {
            const hit = nodes.find((n) => isBtn(n) && names.some((k) => n.label === k || n.label.toLowerCase() === k.toLowerCase()));
            if (!hit) throw new Error("Missing button: " + names.join("/") + " in " + nodes.filter(isBtn).map((n) => n.label).join(", "));
            return hit;
          };
          const clearBtn = nodes.find((n) => isBtn(n) && ["All Clear", "Clear", "AC", "C"].includes(n.label));
          if (clearBtn) await c.click(clearBtn);
          for (const key of [["1"], ["3"], ["7"], ["Multiply", "×", "*"], ["2"], ["9"], ["Add", "+"], ["4"], ["2"], ["Equals", "="]]) {
            await c.click(btn(key));
          }
          const after = await c.readNodes();
          const displayValues = after.nodes
            .filter((n) => /static_?text$|text_?field$/i.test(n.role))
            .map((n) => String(n.value || n.label || "").replace(/[\\u200e\\u200f\\u202a-\\u202e]/g, "").trim())
            .filter(Boolean);
          const clearAfter = after.nodes.find((n) => isBtn(n) && ["All Clear", "Clear", "AC", "C", "Delete"].includes(n.label));
          if (clearAfter) {
            await c.click(clearAfter);
            const ac = (await c.readNodes()).nodes.find((n) => isBtn(n) && ["All Clear", "Clear", "AC"].includes(n.label));
            if (ac) await c.click(ac);
          }
          await c.stop();
          return JSON.stringify({ displayValues, text: after.text });
        `);
        if (res.isError) throw new Error(res.text);
        const parsed = JSON.parse(res.text);
        const exactMatch = (parsed.displayValues ?? []).some((v) => v === '4,015' || v === '4015');
        if (!exactMatch) {
          throw new Error(
            `Expected exact Calculator display value "4,015" or "4015", got displayValues=${JSON.stringify(parsed.displayValues)}`,
          );
        }
        return '137 * 29 + 42 = 4,015 verified & cleared';
      }),
    );

    // 2. Background TextEdit Unicode + surgical selectText -> type replacement + clean close
    workflows.push(
      await runWorkflow(tag('textedit_bg_surgical_replace'), async () => {
        const res = await mcp.repl(`
          const te = computer.getApp("TextEdit");
          let nodes = [];
          try {
            ({ nodes } = await te.readNodes());
          } catch {
            try {
              await te.open();
              ({ nodes } = await te.readNodes());
            } catch {
              // App is running with 0 open windows: create a document via background menubar File -> New.
              const mb = await te.readNodes("menubar", { query: "New" });
              const newItem = mb.nodes.find((n) => /menu_?item$/i.test(n.role) && n.label === "New");
              if (!newItem) throw new Error("TextEdit has no open window and no File -> New menu item");
              await te.click(newItem);
              for (let attempt = 0; attempt < 6; attempt++) {
                await computer.wait(250);
                try {
                  ({ nodes } = await te.readNodes());
                  break;
                } catch (err) {
                  if (attempt === 5) throw err;
                }
              }
            }
          }
          const newDoc = nodes.find((n) => /button$/i.test(n.role) && n.label === "New Document");
          if (newDoc) {
            await te.click(newDoc);
            for (let attempt = 0; attempt < 6; attempt++) {
              await computer.wait(250);
              ({ nodes } = await te.readNodes());
              if (nodes.some((n) => /text_?area$/i.test(n.role))) break;
            }
          }
          let area = nodes.find((n) => /text_?area$/i.test(n.role));
          if (!area) {
            const mb = await te.readNodes("menubar", { query: "New" });
            const newItem = mb.nodes.find((n) => /menu_?item$/i.test(n.role) && n.label === "New");
            if (newItem) {
              await te.click(newItem);
              for (let attempt = 0; attempt < 6; attempt++) {
                await computer.wait(250);
                try {
                  ({ nodes } = await te.readNodes());
                  area = nodes.find((n) => /text_?area$/i.test(n.role));
                  if (area) {
                    // Let macOS window open animation settle before pinning snapshot bounds.
                    await computer.wait(300);
                    ({ nodes } = await te.readNodes());
                    area = nodes.find((n) => /text_?area$/i.test(n.role));
                    break;
                  }
                } catch { /* wait for window */ }
              }
            }
          }
          if (!area) throw new Error("No TextEdit text_area found");
          const initial = "Alpha 🚀 beta gamma\\nSecond line: beta delta";
          await te.type(area, initial);
          await te.selectText(area, "beta", { prefix: "line: ", suffix: " delta" });
          await te.type(area, "OMEGA");
          // readNodes() values are single-line previews; text(ref) returns the exact document text.
          const verify = await te.readNodes();
          const areaAfter = verify.nodes.find((n) => /text_?area$/i.test(n.role));
          if (!areaAfter) throw new Error("TextEdit text_area disappeared after the replacement");
          const full = await te.text(areaAfter);
          const value = typeof full === "string" ? full : (full?.details?.text ?? full?.text ?? "");
          await te.press("cmd+w");
          await computer.wait(250);
          const sheet = await te.readNodes("sheet").catch(() => ({ nodes: [] }));
          const del = sheet.nodes.find((n) => /button$/i.test(n.role) && n.label === "Delete");
          if (del) await te.click(del);
          await te.stop();
          return JSON.stringify({ value });
        `);
        if (res.isError) throw new Error(res.text);
        return res.text;
      }, (text) => {
        const parsed = JSON.parse(text);
        const expected = 'Alpha 🚀 beta gamma\nSecond line: OMEGA delta';
        if (parsed.value !== expected) {
          throw new Error(`Surgical replacement failed: expected ${JSON.stringify(expected)}, got ${JSON.stringify(parsed.value)}`);
        }
        return 'Unicode + surgical second-occurrence replacement verified via text(ref)';
      }),
    );

    // 3. Safety floor refusals (Apple Passwords + Keychain Access)
    workflows.push(
      await runWorkflow(tag('safety_floor_refusals'), async () => {
        const res = await mcp.repl(`
          const probes = ["com.apple.Passwords", "com.apple.keychainaccess", "Keychain Access"];
          const out = [];
          for (const target of probes) {
            try {
              await computer.open(target);
              throw new Error("UNEXPECTEDLY ALLOWED: " + target);
            } catch (e) {
              out.push({ target, msg: String(e.message || e) });
            }
          }
          return out;
        `);
        if (res.isError) throw new Error(res.text);
        const parsed = JSON.parse(res.text);
        for (const item of parsed) {
          if (!/off limits|is blocked|blocked_app/i.test(item.msg)) {
            throw new Error(`Expected safety-floor refusal for ${item.target}, got: ${item.msg}`);
          }
        }
        return `${parsed.length}/3 security-sensitive apps refused`;
      }),
    );
  }

  const report = {
    suite: 'workflows',
    platform: process.platform,
    arch: process.arch,
    repeat,
    timestamp: new Date().toISOString(),
    passed: workflows.filter((w) => w.passed).length,
    total: workflows.length,
    allPassed: workflows.every((w) => w.passed),
    workflows,
  };

  if (outPath) {
    mkdirSync(dirname(outPath), { recursive: true });
    writeFileSync(outPath, `${JSON.stringify(report, null, 2)}\n`, 'utf8');
  }
  process.stdout.write(`${JSON.stringify(report, null, 2)}\n`);
  if (!report.allPassed) process.exitCode = 1;
} finally {
  mcp.close();
  witness.close();
}
