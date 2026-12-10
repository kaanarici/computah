#!/usr/bin/env node
import { mkdirSync, writeFileSync } from 'node:fs';
import { dirname } from 'node:path';
import { performance } from 'node:perf_hooks';
import { startMacWitness, startMcpClient } from './lib.mjs';

const args = process.argv.slice(2);
const outIdx = args.indexOf('--out');
const outPath = outIdx >= 0 ? args[outIdx + 1] : undefined;

const witness = startMacWitness();
const mcp = startMcpClient(['--all-apps']);

const strictCursor = args.includes('--strict-cursor');

async function runWorkflow(name, fn) {
  const t0 = performance.now();
  let passed = false;
  let detail = '';
  let focusStole = false;
  let cursorMoved = false;
  let witnessSamples = 0;
  try {
    const watched = await witness.watch(fn);
    detail = watched.value;
    focusStole = watched.focusStole;
    cursorMoved = watched.cursorMoved;
    witnessSamples = watched.samples;
    passed = true;
  } catch (err) {
    detail = err instanceof Error ? err.message : String(err);
  }
  const ms = Number((performance.now() - t0).toFixed(1));
  return {
    name,
    passed: passed && !focusStole && (!strictCursor || !cursorMoved),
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

  // 1. Background Calculator arithmetic with independent readback verification
  workflows.push(
    await runWorkflow('calculator_bg_arithmetic', async () => {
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
        const clearAfter = after.nodes.find((n) => isBtn(n) && ["All Clear", "Clear", "AC", "C", "Delete"].includes(n.label));
        if (clearAfter) {
          await c.click(clearAfter);
          const ac = (await c.readNodes()).nodes.find((n) => isBtn(n) && ["All Clear", "Clear", "AC"].includes(n.label));
          if (ac) await c.click(ac);
        }
        await c.stop();
        return after.text;
      `);
      if (res.isError) throw new Error(res.text);
      if (!res.text.includes('4,015') && !res.text.includes('4015')) {
        throw new Error(`Expected 4,015 in independent readback, got: ${res.text.slice(0, 200)}`);
      }
      return '137 * 29 + 42 = 4,015 verified & cleared';
    }),
  );

  // 2. Background TextEdit Unicode + surgical selectText -> type replacement + clean close
  workflows.push(
    await runWorkflow('textedit_bg_surgical_replace', async () => {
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
        const verify = await te.readNodes();
        const areaAfter = verify.nodes.find((n) => /text_?area$/i.test(n.role));
        await te.press("cmd+w");
        await computer.wait(250);
        const sheet = await te.readNodes("sheet").catch(() => ({ nodes: [] }));
        const del = sheet.nodes.find((n) => /button$/i.test(n.role) && n.label === "Delete");
        if (del) await te.click(del);
        await te.stop();
        return areaAfter?.value ?? "";
      `);
      if (res.isError) throw new Error(res.text);
      if (!res.text.includes('Alpha 🚀 beta gamma') || !res.text.includes('OMEGA delta')) {
        throw new Error(`Surgical replacement failed, readback: ${JSON.stringify(res.text)}`);
      }
      return 'Unicode + surgical second-occurrence replacement verified';
    }),
  );

  // 3. Safety floor refusals (Apple Passwords + Keychain Access)
  workflows.push(
    await runWorkflow('safety_floor_refusals', async () => {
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

  const report = {
    suite: 'workflows',
    platform: process.platform,
    arch: process.arch,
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
