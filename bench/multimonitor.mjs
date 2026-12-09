#!/usr/bin/env node
import { performance } from 'node:perf_hooks';
import { startMacWitness, startMcpClient } from './lib.mjs';

const witness = startMacWitness();
const mcp = startMcpClient(['--all-apps']);

try {
  await mcp.init();
  const t0 = performance.now();
  const watched = await witness.watch(async () => {
    const res = await mcp.repl(`
      const parseWins = (text) => {
        const out = [];
        for (const line of String(text || "").split("\\n")) {
          const m = /^(\\d+):\\s+"((?:\\\\.|[^"\\\\])*)"\\s+\\[(-?\\d+),\\s*(-?\\d+),\\s*(\\d+)[×x](\\d+)\\](.*)$/.exec(line.trim());
          if (!m) continue;
          out.push({
            id: Number(m[1]),
            title: JSON.parse('"' + m[2] + '"'),
            bounds: { x: Number(m[3]), y: Number(m[4]), width: Number(m[5]), height: Number(m[6]) },
            minimized: /\\(minimized\\)/.test(m[7] || ""),
            offSpace: /\\(off-space\\)/.test(m[7] || ""),
          });
        }
        return out;
      };

      const displays = await computer.listDisplays();
      if (displays.length < 2) {
        return JSON.stringify({ skipped: true, reason: "need >=2 displays", displays });
      }
      const te = computer.getApp("TextEdit");
      const beforeIds = new Set(parseWins(await te.listWindows().catch(() => "")).map((w) => w.id));
      await te.open();
      let wins = parseWins(await te.listWindows());
      let docWin = wins.find((w) => !beforeIds.has(w.id) && w.title !== "Open");
      if (!docWin) {
        const openWin = wins.find((w) => w.title === "Open");
        if (openWin) {
          const { nodes } = await te.readNodes({ windowId: openWin.id });
          const newDoc = nodes.find((n) => /button$/i.test(n.role) && /new document/i.test(n.label));
          if (newDoc) await te.click(newDoc);
        } else {
          const menu = await te.readNodes("menubar", { query: "New" });
          const newItem = menu.nodes.find((n) => /menu_?item$/i.test(n.role) && /^New$/i.test(n.label));
          if (newItem) await te.click(newItem);
        }
        for (let i = 0; i < 15; i++) {
          wins = parseWins(await te.listWindows());
          docWin = wins.find((w) => !beforeIds.has(w.id) && w.title !== "Open");
          if (docWin) break;
          await computer.wait(100);
        }
      }
      if (!docWin) throw new Error("Failed to open scratch TextEdit document: " + JSON.stringify(wins));

      const results = [];
      const main = displays.find((d) => d.isMain) ?? displays[0];
      const stops = [
        ...displays.map((d) => ({
          displayId: d.id,
          scale: d.scale,
          frame: {
            x: Math.round(d.visibleBounds.x + 80),
            y: Math.round(d.visibleBounds.y + 80),
            width: 720,
            height: 480,
          },
          token: "display-" + d.id + "-scale-" + d.scale + "x",
        })),
        {
          displayId: main.id,
          scale: main.scale,
          frame: {
            x: Math.round(main.visibleBounds.x + 120),
            y: Math.round(main.visibleBounds.y + 90),
            width: 820,
            height: 520,
          },
          token: "return-main-" + main.id + "-resized",
        },
      ];

      try {
        for (const stop of stops) {
          await te.readNodes({ windowId: docWin.id });
          await te.setFrame(stop.frame, { windowId: docWin.id });
          const landed = parseWins(await te.listWindows()).find((w) => w.id === docWin.id);
          if (!landed) throw new Error("Window disappeared after move to display " + stop.displayId);
          const dx = Math.abs(landed.bounds.x - stop.frame.x);
          const dy = Math.abs(landed.bounds.y - stop.frame.y);
          if (dx > 8 || dy > 8) {
            throw new Error(
              "Display " + stop.displayId + " move landed at " + JSON.stringify(landed.bounds) + " vs requested " + JSON.stringify(stop.frame),
            );
          }

          const shot = await te.screenshot({ windowId: docWin.id });
          const read1 = await te.readNodes({ windowId: docWin.id });
          const area = read1.nodes.find((n) => /text_?area$/i.test(n.role));
          if (!area) throw new Error("Missing text_area on display " + stop.displayId);

          let clicked = false;
          if (!landed.minimized && !landed.offSpace) {
            await te.click(area);
            clicked = true;
          }
          await te.type(area, stop.token);
          const read2 = await te.readNodes({ windowId: docWin.id });
          const areaAfter = read2.nodes.find((n) => /text_?area$/i.test(n.role));
          if (!areaAfter || !String(areaAfter.value ?? "").includes(stop.token)) {
            throw new Error(
              "Readback mismatch on display " + stop.displayId + ": expected " + stop.token + ", got " + JSON.stringify(areaAfter?.value),
            );
          }
          results.push({
            displayId: stop.displayId,
            scale: stop.scale,
            landed: landed.bounds,
            offSpace: Boolean(landed.offSpace || landed.minimized),
            clicked,
            shotText: String(shot).split("\\n")[0],
            verifiedToken: stop.token,
          });
        }
      } finally {
        try {
          await te.readNodes({ windowId: docWin.id });
          await te.press("cmd+w", { windowId: docWin.id });
          await computer.wait(200);
          const sheet = await te.readNodes("sheet", { windowId: docWin.id }).catch(() => null);
          const delBtn = sheet?.nodes?.find((n) => /button$/i.test(n.role) && /delete/i.test(n.label));
          if (delBtn) await te.click(delBtn);
        } catch {}
        await te.stop().catch(() => {});
      }
      return JSON.stringify({ displays: displays.length, stops: results });
    `);
    if (res.isError) throw new Error(res.text);
    return res.text;
  });

  const ms = Number((performance.now() - t0).toFixed(1));
  const parsed = JSON.parse(watched.value);
  const fullClickDisplays = (parsed.stops || []).filter((s) => s.clicked);
  const hasRetina = fullClickDisplays.some((s) => s.scale >= 2);
  const hasExternalNeg = fullClickDisplays.some((s) => s.landed.x < 0 || s.landed.y < 0);
  const strictCursor = process.env.BENCH_STRICT_CURSOR === '1';
  const payload = {
    passed: !watched.focusStole && (!strictCursor || !watched.cursorMoved) && hasRetina && hasExternalNeg,
    ms,
    focusStole: watched.focusStole,
    cursorMoved: watched.cursorMoved,
    strictCursor,
    samples: watched.samples,
    hasRetina,
    hasExternalNeg,
    result: parsed,
  };
  console.log(JSON.stringify(payload, null, 2));
  if (!payload.passed) process.exit(1);
} finally {
  mcp.close();
  witness.close();
}
