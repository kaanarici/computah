#!/usr/bin/env node
// Computah release graphic: one JSON spec -> self-contained HTML -> 3200x1800 PNG (1600x900 @ 2x).
//   node bench/graphic.mjs <spec.json> <out.png>              render with Chrome/Chromium (CHROME_PATH overrides)
//   node bench/graphic.mjs <spec.json> <out.html> --html-only  write HTML only, no browser
// mode "delta":   version over version. Per row { label, sub?, base, cand, baseText, candText, speedup? };
//                 the base bar is full width, the candidate bar is cand/base of it, axis 0% / 50% / 100%.
// mode "compare": drivers on one numeric axis. spec.axis { min, max, ticks }, spec.columns { value, extra? };
//                 per row { label, sub?, value, valueText?, extra?, highlight? }. highlight paints the row
//                 Computah blue; the top value in each group is set in bold ink.
// large: true     compare mode with columns.extra at 1600x850, with type that stays readable when shown about 330 px wide. Leaves out the axis, legend
//                 and group notes; the footer is footerNote alone.
import { execFileSync } from 'node:child_process';
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

export const esc = (s) =>
  String(s ?? '')
    .replaceAll('&', '&amp;')
    .replaceAll('<', '&lt;')
    .replaceAll('>', '&gt;')
    .replaceAll('"', '&quot;')
    .replaceAll("'", '&#39;');

const num = (v, where) => {
  if (typeof v !== 'number' || !Number.isFinite(v)) throw new Error(`${where}: expected a finite number, got ${JSON.stringify(v)}`);
  return v;
};
const pct = (x) => `${+x.toFixed(2)}%`;
const fmt = (v) => String(+v.toFixed(2));

function deltaRow(r, where) {
  const base = num(r.base, `${where}.base`);
  const cand = num(r.cand, `${where}.cand`);
  if (base <= 0 || cand <= 0) throw new Error(`${where}: base and cand must be > 0`);
  const top = Math.max(base, cand);
  return {
    name: r,
    bars: `<div class="bars"><div class="track thin"><div class="bar gray" style="width:${pct((base / top) * 100)}"></div></div><div class="track"><div class="bar blue" style="width:${pct((cand / top) * 100)}"></div></div></div>`,
    cells: [
      `<div class="val muted">${esc(r.baseText ?? fmt(base))}</div>`,
      `<div class="val blue strong">${esc(r.candText ?? fmt(cand))}</div>`,
      `<div class="val ink heavy">${esc(r.speedup ?? `${(base / cand).toFixed(1)}×`)}</div>`,
    ],
  };
}

function compareRow(r, where, axis, best, hasExtra) {
  const v = num(r.value, `${where}.value`);
  if (v < axis.min || v > axis.max) throw new Error(`${where}: value ${v} is outside axis ${axis.min}..${axis.max}`);
  const lead = v === best;
  return {
    name: r,
    cls: `${r.highlight ? ' hl' : ''}${lead ? ' lead' : ''}`,
    bars: `<div class="bars"><div class="track"><div class="bar ${r.highlight ? 'blue' : 'gray'}" style="width:${pct(((v - axis.min) / (axis.max - axis.min)) * 100)}"></div></div></div>`,
    cells: [
      `<div class="val ${lead ? 'ink heavy' : 'muted'}">${esc(r.valueText ?? fmt(v))}</div>`,
      ...(hasExtra ? [`<div class="val muted">${esc(r.extra ?? '')}</div>`] : []),
    ],
  };
}

export const canvasHeight = (spec) => (spec.large ? 850 : 900);

const LARGE = `
  .large.canvas { padding:46px 64px 40px; }
  .large .axis, .large .legend, .large .g-note { display:none; }
  .large .brand { font-size:40px; }
  .large .context { font-size:36px; }
  .large .hero { margin-top:14px; font-size:72px; }
  .large .table { margin-bottom:14px; }
  .large .group, .large .head { grid-template-columns:200px 1fr; column-gap:24px; }
  .large .head-right, .large .row { grid-template-columns:372px 1fr 122px 176px; }
  .large .head-right { padding-bottom:10px; }
  .large .head-right .val { font-size:36px; line-height:40px; grid-row:1; }
  .large .head-right .val:nth-last-child(2) { grid-column:3; }
  .large .head-right .val:last-child { grid-column:4; }
  .large .g-left { padding:10px 0; }
  .large .g-title { font-size:42px; margin:0; }
  .large .g-right { padding:12px 0; gap:3px; }
  .large .name { gap:12px; }
  .large .name .main, .large .val, .large .val.heavy { font-size:40px; line-height:46px; }
  .large .name .sub { font-size:36px; color:var(--muted); }
  .large .track { height:22px; border-radius:11px; }
  .large .foot { font-size:36px; padding-top:0; }
  .large .foot > :first-child { display:none; }`;

export function renderHtml(spec) {
  const mode = spec.mode ?? 'delta';
  const height = canvasHeight(spec);
  if (mode !== 'delta' && mode !== 'compare') throw new Error(`mode must be "delta" or "compare", got ${JSON.stringify(mode)}`);
  if (spec.large && !(mode === 'compare' && spec.columns?.extra)) throw new Error('large needs mode "compare" with columns.extra');
  if (!Array.isArray(spec.groups) || spec.groups.length === 0) throw new Error('spec.groups must be a non-empty array');

  let header;
  let cols;
  let build;
  if (mode === 'delta') {
    const baseVer = spec.baseVersion ?? 'base';
    const candVer = spec.candVersion ?? 'candidate';
    cols = '94px 94px 86px';
    header = {
      legend: `<span class="muted">${esc(baseVer)}</span><span class="blue strong">${esc(candVer)}</span>`,
      ticks: [0, 50, 100].map((t) => ({ at: t, text: `${t}%` })),
      cells: [baseVer, candVer, spec.speedupLabel ?? 'Faster'],
    };
    build = (g, gi) => g.rows.map((r, ri) => deltaRow(r, `groups[${gi}].rows[${ri}]`));
  } else {
    const axis = { min: num(spec.axis?.min ?? 0, 'axis.min'), max: num(spec.axis?.max, 'axis.max') };
    if (axis.max <= axis.min) throw new Error('axis.max must be greater than axis.min');
    const ticks = (spec.axis.ticks ?? [axis.min, axis.max]).map((t, i) => num(t, `axis.ticks[${i}]`));
    const hasExtra = Boolean(spec.columns?.extra);
    cols = hasExtra ? '94px 110px' : '94px';
    header = {
      legend: '',
      ticks: ticks.map((t) => ({ at: ((t - axis.min) / (axis.max - axis.min)) * 100, text: fmt(t) })),
      cells: [spec.columns?.value ?? 'Value', ...(hasExtra ? [spec.columns.extra] : [])],
    };
    build = (g, gi) => {
      const best = Math.max(...g.rows.map((r, ri) => num(r.value, `groups[${gi}].rows[${ri}].value`)));
      return g.rows.map((r, ri) => compareRow(r, `groups[${gi}].rows[${ri}]`, axis, best, hasExtra));
    };
  }

  const grid = `230px 1fr ${cols}`;
  const tick = ({ at, text }, i, all) => {
    const shift = i === 0 && at === 0 ? '0' : i === all.length - 1 && at === 100 ? '-100%' : '-50%';
    return `<span class="tick" style="left:${pct(at)};transform:translateX(${shift})">${esc(text)}</span>`;
  };
  const groups = spec.groups
    .map((g, gi) => {
      if (!Array.isArray(g.rows) || g.rows.length === 0) throw new Error(`groups[${gi}].rows must be a non-empty array`);
      const rows = build(g, gi)
        .map(
          (row) => `
        <div class="row${row.cls ?? ''}">
          <div class="name"><span class="main">${esc(row.name.label)}</span>${row.name.sub ? `<span class="sub">${esc(row.name.sub)}</span>` : ''}</div>
          ${row.bars}
          ${row.cells.join('\n          ')}
        </div>`,
        )
        .join('');
      return `
    <div class="group">
      <div class="g-left"><div class="g-title">${esc(g.title)}</div>${g.note ? `<div class="g-note">${esc(g.note)}</div>` : ''}</div>
      <div class="g-right">${rows}
      </div>
    </div>`;
    })
    .join('');

  return `<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>${esc(spec.brand ?? 'Computah')} ${esc(spec.version)}</title>
<style>
  :root { --bg:#F6F5F1; --ink:#141413; --muted:#7B7A74; --soft:#9C9A93; --rule:#E4E2DA; --gray:#C9C6BD; --track:#ECEAE3; --blue:#2B5BD7;
    --sans:-apple-system,BlinkMacSystemFont,"SF Pro Display","Helvetica Neue","Inter",Arial,sans-serif; }
  * { box-sizing:border-box; margin:0; padding:0; }
  html, body { width:1600px; height:${height}px; overflow:hidden; background:var(--bg); color:var(--ink); font-family:var(--sans); -webkit-font-smoothing:antialiased; }
  .canvas { width:1600px; height:${height}px; padding:68px 96px 56px; display:flex; flex-direction:column; }
  .top { display:flex; justify-content:space-between; align-items:baseline; }
  .brand { font-size:21px; font-weight:600; letter-spacing:-0.015em; }
  .brand span { font-weight:400; color:var(--muted); margin-left:6px; }
  .context { font-size:16px; color:var(--muted); letter-spacing:-0.005em; }
  .hero { margin-top:38px; font-size:56px; font-weight:650; line-height:1.1; letter-spacing:-0.032em; }
  .hero .l2 { color:var(--muted); }
  .table { margin-top:auto; margin-bottom:24px; }
  .group, .head { display:grid; grid-template-columns:274px 1fr; column-gap:44px; }
  .head-right, .row { display:grid; grid-template-columns:${grid}; column-gap:24px; }
  .head-right { align-items:end; font-size:13.5px; line-height:18px; color:var(--muted); padding-bottom:12px; border-bottom:1px solid var(--rule); font-variant-numeric:tabular-nums; }
  .legend { display:flex; gap:14px; }
  .axis { position:relative; height:18px; }
  .tick { position:absolute; top:0; white-space:nowrap; }
  .head-right .val { font-size:13.5px; }
  .g-left { padding:20px 0 22px; border-bottom:1px solid var(--rule); }
  .group:last-child .g-left { border-bottom:none; }
  .g-title { font-size:21px; font-weight:620; letter-spacing:-0.02em; margin-bottom:6px; }
  .g-note { font-size:14.5px; line-height:1.42; color:var(--muted); max-width:235px; }
  .g-right { padding:18px 0 20px; border-bottom:1px solid var(--rule); display:flex; flex-direction:column; justify-content:center; gap:15px; }
  .row { align-items:center; }
  .name { display:flex; align-items:baseline; gap:8px; white-space:nowrap; overflow:hidden; }
  .name .main { font-size:16.5px; font-weight:560; letter-spacing:-0.01em; }
  .name .sub { font-size:13.5px; color:var(--soft); }
  .compare .row .main { font-weight:400; color:var(--muted); }
  .compare .row.lead .main { font-weight:600; color:var(--ink); }
  .compare .row.lead .sub { font-weight:600; }
  .compare .row.hl .main { color:var(--blue); }
  .bars { display:flex; flex-direction:column; gap:5px; }
  .track { height:9px; border-radius:4.5px; background:var(--track); overflow:hidden; }
  .track.thin { height:6px; border-radius:3px; background:transparent; }
  .bar { height:100%; min-width:6px; border-radius:inherit; }
  .bar.gray { background:var(--gray); }
  .bar.blue { background:var(--blue); }
  .val { text-align:right; font-size:16px; font-variant-numeric:tabular-nums; white-space:nowrap; }
  .muted { color:var(--muted); }
  .blue { color:var(--blue); }
  .ink { color:var(--ink); }
  .strong { font-weight:600; }
  .heavy { font-weight:680; font-size:17px; letter-spacing:-0.015em; }
  .compare .val.heavy { font-size:16.5px; }
  .foot { display:flex; justify-content:space-between; align-items:baseline; gap:48px; font-size:14.5px; color:var(--muted); padding-top:6px; }
  .foot strong { color:var(--ink); font-weight:600; }
  .foot .note { text-align:right; }${spec.large ? LARGE : ''}
</style>
</head>
<body>
<div class="canvas ${mode}${spec.large ? ' large' : ''}">
  <div class="top">
    <div class="brand">${esc(spec.brand ?? 'Computah')}<span>${esc(spec.version)}</span></div>
    <div class="context">${esc(spec.context)}</div>
  </div>
  <div class="hero"><div>${esc(spec.headline1)}</div><div class="l2">${esc(spec.headline2)}</div></div>
  <div class="table">
    <div class="head">
      <div></div>
      <div class="head-right">
        <div class="legend">${header.legend}</div>
        <div class="axis">${header.ticks.map(tick).join('')}</div>
        ${header.cells.map((c) => `<div class="val">${esc(c)}</div>`).join('\n        ')}
      </div>
    </div>${groups}
  </div>
  <div class="foot">
    <div><strong>${esc(spec.footerCmd ?? 'npx computah-driver')}</strong> · ${esc(spec.footerRepo ?? 'github.com/kaanarici/computah')}</div>
    <div class="note">${esc(spec.footerNote)}</div>
  </div>
</div>
</body>
</html>
`;
}

export function findChrome(env = process.env, platform = process.platform, exists = existsSync) {
  if (env.CHROME_PATH) return env.CHROME_PATH;
  const fixed = {
    darwin: [
      '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
      '/Applications/Chromium.app/Contents/MacOS/Chromium',
      '/Applications/Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary',
    ],
    win32: [
      `${env.PROGRAMFILES ?? 'C:\\Program Files'}\\Google\\Chrome\\Application\\chrome.exe`,
      `${env['PROGRAMFILES(X86)'] ?? 'C:\\Program Files (x86)'}\\Google\\Chrome\\Application\\chrome.exe`,
      `${env.LOCALAPPDATA ?? ''}\\Google\\Chrome\\Application\\chrome.exe`,
    ],
  }[platform];
  if (fixed) return fixed.find((p) => exists(p)) ?? null;
  const dirs = (env.PATH ?? '').split(':').filter(Boolean);
  for (const bin of ['google-chrome', 'google-chrome-stable', 'chromium', 'chromium-browser']) {
    const hit = dirs.map((d) => join(d, bin)).find((p) => exists(p));
    if (hit) return hit;
  }
  return null;
}

export function renderPng(html, outPng, height = 900, chrome = findChrome()) {
  if (!chrome) throw new Error('no Chrome/Chromium found; set CHROME_PATH or pass --html-only');
  const dir = mkdtempSync(join(tmpdir(), 'computah-graphic-'));
  try {
    const page = join(dir, 'graphic.html');
    writeFileSync(page, html);
    execFileSync(
      chrome,
      ['--headless=new', '--disable-gpu', '--hide-scrollbars', '--force-device-scale-factor=2', `--window-size=1600,${height}`, `--user-data-dir=${join(dir, 'profile')}`, `--screenshot=${resolve(outPng)}`, pathToFileURL(page).href],
      { stdio: 'pipe' },
    );
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

if (process.argv[1] && fileURLToPath(import.meta.url) === resolve(process.argv[1])) {
  const htmlOnly = process.argv.includes('--html-only');
  const [specPath, out] = process.argv.slice(2).filter((a) => a !== '--html-only');
  if (!specPath || !out) {
    process.stderr.write('usage: node bench/graphic.mjs <spec.json> <out.png | out.html --html-only>\n');
    process.exit(2);
  }
  const spec = JSON.parse(readFileSync(specPath, 'utf8'));
  const html = renderHtml(spec);
  if (htmlOnly) writeFileSync(out, html);
  else renderPng(html, out, canvasHeight(spec));
  console.log(`wrote ${resolve(out)}`);
}
