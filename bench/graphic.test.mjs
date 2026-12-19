import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';
import { esc, findChrome, renderHtml } from './graphic.mjs';

const SCRIPT = fileURLToPath(new URL('./graphic.mjs', import.meta.url));

const DELTA = {
  mode: 'delta',
  version: '0.1.6',
  baseVersion: 'v0.1.5',
  candVersion: 'v0.1.6',
  context: 'Paired AB/BA vs v0.1.5 · p50',
  headline1: '5× faster tool calls.',
  headline2: 'Zero focus steals.',
  groups: [
    {
      title: 'MCP server',
      note: 'QuickJS VM snapshots',
      rows: [
        { label: 'Per-call repl', sub: 'macOS', base: 8, cand: 2, baseText: '8 ms', candText: '2 ms' },
        { label: 'Cold initialize', base: 150, cand: 50, baseText: '150 ms', candText: '50 ms', speedup: '3.0×' },
      ],
    },
    { title: 'Linux', rows: [{ label: 'Regression', base: 10, cand: 20, baseText: '10 ms', candText: '20 ms' }] },
  ],
  footerNote: 'Interleaved AB/BA medians.',
};

// The 0.1.5 launch graphic, as a compare spec.
const COMPARE = {
  mode: 'compare',
  version: '0.1.5',
  context: 'CUA Driver Bench v2 · Claude Sonnet 5.5 · 90 tasks per OS',
  headline1: 'Background computer use for agents.',
  headline2: 'macOS, Windows and Linux. Open source.',
  axis: { min: 0, max: 90, ticks: [0, 30, 60, 90] },
  columns: { value: 'Passed', extra: 'API cost' },
  groups: [
    {
      title: 'macOS',
      note: 'Computah costs 1.8× less than Aside',
      rows: [
        { label: 'Aside', sub: '1.26.1111.1046', value: 87, extra: '$16.49' },
        { label: 'Computah', sub: 'v0.1.5', value: 80, extra: '$9.22', highlight: true },
        { label: 'Cua Driver', sub: '0.47.10', value: 66, extra: '$42.70' },
      ],
    },
    {
      title: 'Windows',
      note: 'Computah costs 5.7× less than Cua Driver',
      rows: [
        { label: 'Computah', sub: 'fe5b959', value: 62, extra: '$10.38', highlight: true },
        { label: 'Cua Driver', sub: '0.38.0', value: 46, extra: '$59.16' },
      ],
    },
    {
      title: 'Linux',
      note: 'Computah costs 6.5× less than Cua Driver',
      rows: [
        { label: 'Computah', sub: '5f957ba', value: 61, extra: '$7.66', highlight: true },
        { label: 'Cua Driver', sub: '0.38.0', value: 47, extra: '$50.17' },
      ],
    },
  ],
  footerNote: 'Computah runs are self-run; others are the benchmark’s published runs. Same 90-task schedule.',
};

const widths = (html, color) => [...html.matchAll(new RegExp(`class="bar ${color}" style="width:([\\d.]+)%"`, 'g'))].map((m) => Number(m[1]));
const rowsOf = (html) => html.split('<div class="row').slice(1);

function assertClean(html) {
  assert.match(html, /^<!DOCTYPE html>/);
  assert.doesNotMatch(html, /NaN|undefined|null|Infinity|\[object/);
  assert.doesNotMatch(html, /<(script|link|img|iframe)\b|https?:\/\/|url\(|@import/i, 'self-contained: no scripts or external assets');
  assert.doesNotMatch(html, /box-shadow|text-shadow|filter:/, 'no shadows');
  assert.doesNotMatch(html, /border:\s*1px|border-radius:\s*(999|50%)|pill|dot|card/i, 'no cards, panel borders, pills or dots');
  for (const c of ['#F6F5F1', '#2B5BD7', '#C9C6BD', '#E4E2DA']) assert.ok(html.includes(c), `palette ${c}`);
  assert.match(html, /width:1600px; height:900px/);
}

test('esc escapes every HTML-significant character', () => {
  assert.equal(esc(`<a href="x">'&'</a>`), '&lt;a href=&quot;x&quot;&gt;&#39;&amp;&#39;&lt;/a&gt;');
  assert.equal(esc(undefined), '');
});

test('delta mode: base bar full, candidate bar exact share, centered 0/50/100 axis', () => {
  const html = renderHtml(DELTA);
  assertClean(html);
  assert.deepEqual(widths(html, 'gray'), [100, 100, 50]);
  assert.deepEqual(widths(html, 'blue'), [25, 33.33, 100]);
  assert.match(html, /left:0%;transform:translateX\(0\)">0%</);
  assert.match(html, /left:50%;transform:translateX\(-50%\)">50%</);
  assert.match(html, /left:100%;transform:translateX\(-100%\)">100%</);
  const rows = rowsOf(html);
  assert.equal(rows.length, 3);
  assert.match(rows[0], /4\.0×/, 'computed speedup');
  assert.match(rows[1], /3\.0×/, 'explicit speedup wins');
  assert.match(rows[2], /0\.5×/, 'a regression shows as < 1×');
  assert.match(html, /<div class="val">v0\.1\.5<\/div>[\s\S]*<div class="val">v0\.1\.6<\/div>[\s\S]*<div class="val">Faster<\/div>/);
});

test('compare mode: one bar per driver on the shared axis, Computah blue, leader bold', () => {
  const html = renderHtml(COMPARE);
  assertClean(html);
  assert.deepEqual(widths(html, 'blue'), [88.89, 68.89, 67.78]);
  assert.deepEqual(widths(html, 'gray'), [96.67, 73.33, 51.11, 52.22]);
  for (const [t, at] of [['0', '0%'], ['30', '33.33%'], ['60', '66.67%'], ['90', '100%']]) assert.match(html, new RegExp(`left:${at};[^"]*">${t}<`));
  const rows = rowsOf(html);
  assert.equal(rows.length, 7);
  assert.match(rows[0], /^ lead">/, 'Aside leads macOS');
  assert.match(rows[1], /^ hl">/, 'Computah highlighted, not leading on macOS');
  assert.match(rows[3], /^ hl lead">/, 'Computah leads Windows');
  assert.match(rows[0], /class="val ink heavy">87<[\s\S]*\$16\.49/);
  assert.match(html, />Passed<[\s\S]*>API cost</);
  assert.ok(html.includes('benchmark&#39;s') || html.includes('benchmark’s'));
});

test('user text is escaped everywhere it lands', () => {
  const evil = '<script>alert("x")</script>';
  const spec = structuredClone(COMPARE);
  Object.assign(spec, { context: evil, headline1: evil, footerNote: evil, version: evil });
  Object.assign(spec.groups[0], { title: evil, note: evil });
  Object.assign(spec.groups[0].rows[0], { label: evil, sub: evil, extra: evil });
  spec.columns.extra = evil;
  const html = renderHtml(spec);
  assert.doesNotMatch(html, /<script/);
  assert.equal(html.split('&lt;script&gt;').length - 1, 11);
});

test('bad specs fail loudly instead of drawing NaN', () => {
  assert.throws(() => renderHtml({ ...DELTA, mode: 'bars' }), /mode must be/);
  assert.throws(() => renderHtml({ ...DELTA, groups: [] }), /non-empty/);
  assert.throws(() => renderHtml({ ...DELTA, groups: [{ title: 'x', rows: [{ label: 'a', base: 'fast', cand: 1 }] }] }), /finite number/);
  assert.throws(() => renderHtml({ ...DELTA, groups: [{ title: 'x', rows: [{ label: 'a', base: 0, cand: 1 }] }] }), /> 0/);
  assert.throws(() => renderHtml({ ...COMPARE, axis: { max: 50 } }), /outside axis/);
  assert.throws(() => renderHtml({ ...COMPARE, axis: { min: 5, max: 5 } }), /greater than/);
});

test('findChrome honours CHROME_PATH, then platform paths, then PATH', () => {
  assert.equal(findChrome({ CHROME_PATH: '/x/chrome' }, 'linux', () => false), '/x/chrome');
  assert.equal(findChrome({}, 'darwin', (p) => p.includes('Chromium')), '/Applications/Chromium.app/Contents/MacOS/Chromium');
  assert.equal(findChrome({ PATH: '/a:/b' }, 'linux', (p) => p === '/b/chromium'), '/b/chromium');
  assert.equal(findChrome({ PATH: '/a' }, 'linux', () => false), null);
});

test('CLI --html-only writes the same HTML with no browser', () => {
  const dir = mkdtempSync(join(tmpdir(), 'graphic-test-'));
  try {
    writeFileSync(join(dir, 'spec.json'), JSON.stringify(DELTA));
    execFileSync(process.execPath, [SCRIPT, join(dir, 'spec.json'), join(dir, 'out.html'), '--html-only'], { env: { PATH: '' } });
    assert.equal(readFileSync(join(dir, 'out.html'), 'utf8'), renderHtml(DELTA));
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('CLI renders a 3200x1800 PNG when Chrome is present', { skip: !findChrome() && 'no Chrome/Chromium' }, () => {
  const dir = mkdtempSync(join(tmpdir(), 'graphic-test-'));
  try {
    writeFileSync(join(dir, 'spec.json'), JSON.stringify(COMPARE));
    execFileSync(process.execPath, [SCRIPT, join(dir, 'spec.json'), join(dir, 'out.png')]);
    const png = readFileSync(join(dir, 'out.png'));
    assert.equal(png.subarray(1, 4).toString(), 'PNG');
    assert.deepEqual([png.readUInt32BE(16), png.readUInt32BE(20)], [3200, 1800]);
    assert.ok(!existsSync(join(dir, 'out.html')), 'no stray HTML beside the PNG');
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
