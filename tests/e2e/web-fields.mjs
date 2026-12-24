// Web fields, settled reads and foreground keys, judged by what the page heard. Opens a browser and takes the front, so
// run it on a throwaway machine with another app in front: node tests/e2e/web-fields.mjs <computah> [browser] [slow-tap binary]
import { execFileSync, spawn } from 'node:child_process';
import http from 'node:http';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import readline from 'node:readline';
import { fileURLToPath } from 'node:url';

const [helper = 'target/release/computah', browser = process.platform === 'win32' ? 'Microsoft Edge' : 'Google Chrome', slowTap] = process.argv.slice(2);
const HTML = `<!doctype html><meta charset=utf-8><title>Fields</title>
<label>Plain field <input id=plain value=old></label><label>Notes area <textarea id=notes>old</textarea></label>
<label>Amount <input id=amount type=number value=1></label><label>Day <input id=day type=date></label>
<div id=rich contenteditable role=textbox aria-label="Rich box"></div><div id=filled contenteditable role=textbox aria-label="Filled box">old <b>bold</b> text</div>
<style>div{border:1px solid;min-height:30px}</style><p id=out role=status>idle</p><p id=clock></p><script>
let n = 0; const tell = (k, v) => fetch('/', { method: 'POST', body: JSON.stringify([k, v, n++]) }), $ = id => document.getElementById(id);
for (const id of ['plain', 'notes', 'amount', 'day', 'rich', 'filled']) $(id).oninput = () => tell(id, $(id).value ?? $(id).innerText);
$('plain').onkeydown = e => tell('key', e.key);
let timer; const say = (text, ms) => setTimeout(() => $('out').textContent = text, ms);
const tick = redraw => timer = setInterval(() => redraw ? $('clock').innerHTML = '<span>' + Date.now() + '</span>' : $('clock').textContent = Date.now(), 100);
for (const [name, run] of Object.entries({ Quick: () => $('out').textContent = 'DONE', Slow: () => say('DONE', 300),
  Loading: () => { $('out').textContent = 'Loading…'; say('DONE', 1500); },
  Chain: () => { for (let i = 1; i < 6; i++) say('step ' + i, i * 250); say('DONE', 1500); },
  Clock: () => { tick(false); say('DONE', 350); }, Redrawn: () => { tick(true); say('DONE', 350); } })) {
  const b = document.createElement('button'); b.textContent = name; document.body.append(b);
  b.onclick = () => { clearInterval(timer); $('clock').textContent = ''; $('out').textContent = 'idle'; run(); };
}</script>`;

let heard = [], failed = 0;
const check = (name, ok, detail) => { failed += !ok; console.log(`${ok ? 'ok  ' : 'FAIL'} ${name}: ${detail}`); };
const sleep = ms => new Promise(done => setTimeout(done, ms));
const server = http.createServer((request, reply) => {
  if (request.method === 'GET') { reply.setHeader('content-type', 'text/html'); reply.end(HTML); return; }
  let body = '';
  request.on('data', part => body += part).on('end', () => { heard.push(JSON.parse(body)); reply.end(); });
});
await new Promise(done => server.listen(0, '127.0.0.1', done));

const cli = fileURLToPath(new URL('../../mcp/dist/host/computer-use-mcp-cli.js', import.meta.url));
const mcp = spawn(process.execPath, [cli], { env: { ...process.env, COMPUTAH_BIN: resolve(helper) }, stdio: ['pipe', 'pipe', 'ignore'] });
mcp.on('exit', code => { console.log(`FAIL the MCP server stopped: ${code}`); process.exit(1); });
const waiting = new Map();
readline.createInterface({ input: mcp.stdout }).on('line', line => { const m = JSON.parse(line); waiting.get(m.id)?.(m.result); });
let id = 0;
const rpc = (method, params) => new Promise(done => { waiting.set(++id, done); mcp.stdin.write(JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n'); });
let page; // a browser's own bubble can be the app's front window, so bind the page's
const repl = async code => {
  heard = [];
  const { content } = await rpc('tools/call', { name: 'repl', arguments: { code: `const app = computer.getApp(${JSON.stringify(browser)}${page ? `, { windowId: ${page} }` : ''});
const field = async label => (await app.find({ label })).find(n => !/static/i.test(n.role));\n${code}` } });
  await sleep(150);
  heard.sort((a, b) => a[2] - b[2]); // two posts can arrive in either order
  return content.map(part => part.text ?? '').join('\n');
};
await rpc('initialize', { protocolVersion: '2025-06-18', capabilities: {}, clientInfo: { name: 'web-fields', version: '1' } });
const url = `http://127.0.0.1:${server.address().port}/`;
if (process.platform === 'win32') {
  spawn('cmd', ['/c', 'start', 'msedge', '--no-first-run', `--user-data-dir=${join(tmpdir(), 'web-fields')}`, `--app=${url}`], { stdio: 'ignore' });
} else execFileSync('open', ['-g', '-a', browser, url]);
for (let i = 0; i < 40 && !page; i++) {
  await sleep(250);
  page = /^\d+/.exec(await repl(`return (await app.listWindows()).find(w => /Fields/.test(w.title))?.id`))?.[0];
}
for (let i = 0; i < 40 && !(await repl('return await app.read()')).includes('Filled box'); i++) await sleep(250);

for (const [label, key, text] of [['Plain field', 'plain', 'new'], ['Notes area', 'notes', 'two\nlines'], ['Amount', 'amount', '42'],
  ...(browser === 'Safari' ? [] : [['Day', 'day', '2026-12-24']]), // Safari's date field takes no typing
  ['Rich box', 'rich', 'Hello çok güzel 🙂'], ['Filled box', 'filled', 'Replaced twice']]) {
  const type = `await app.type(await field(${JSON.stringify(label)}), ${JSON.stringify(text)})`;
  // On Windows a date field takes keys only in front.
  const reply = await repl(process.platform === 'win32' && label === 'Day'
    ? `await app.foreground(); try { return ${type}; } finally { await app.endForeground(); }` : `return ${type}`);
  const last = heard.filter(([k]) => k === key).at(-1)?.[1]?.replaceAll('\u{a0}', ' ').trimEnd();
  check(`the page hears ${label}`, last === text && !/^Error/.test(reply), `${JSON.stringify(last)}; ${reply.split('\n')[0].slice(0, 400)}`);
}
for (const name of ['Quick', 'Slow', 'Loading', 'Chain', 'Clock', 'Redrawn']) {
  const reply = await repl(`await app.click(await field(${JSON.stringify(name)})); const start = Date.now();
const text = await app.read({ settled: true, disableDiffing: true }); return [Date.now() - start, /DONE|idle|Loading…|step \\d/.exec(text)?.[0]]`);
  const [ms, saw] = JSON.parse(reply.split('\n')[0]);
  check(`a settled read after ${name}`, saw === 'DONE' && ms < 4000, `${saw} in ${ms} ms`);
}
for (const place of slowTap ? [undefined, 'session', 'hid'] : [undefined]) {
  const tool = place && spawn(slowTap, ['40', place], { stdio: ['ignore', 'pipe', 'ignore'] });
  if (tool) check(`a slow ${place} keyboard tool runs`, String((await new Promise(done => tool.stdout.once('data', done)))).trim() === 'on', '');
  await repl(`await app.foreground(); try { await app.click(await field('Plain field')); } finally { await app.endForeground(); }`);
  let sent = 0, arrived = 0, trouble = '';
  const took = [];
  for (let i = 0; i < 8; i++) {
    const reply = await repl(`const start = Date.now(); await app.foreground(); const ms = Date.now() - start;
try { await app.press('a'); await app.press('b'); } finally { await app.endForeground(); } return ms`);
    await sleep(tool ? 300 : 0);
    if (/^\d+/.test(reply)) took.push(parseInt(reply, 10)); else trouble ||= reply.slice(0, 160);
    sent += 2;
    arrived += heard.filter(([k]) => k === 'key').length;
  }
  tool?.kill();
  check(`foreground keys reach the page${place ? ` past a slow ${place} tool` : ''}`, arrived === sent, `${arrived} of ${sent} ${trouble}`);
  took.sort((a, b) => a - b);
  check('taking the front is quick', took[took.length >> 1] < 400, `${took[took.length >> 1]} ms`);
}
process.exit(failed ? 1 : 0);
