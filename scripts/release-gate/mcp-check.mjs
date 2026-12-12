// Starts the computah server exactly as a client config says (command, args, env) and speaks MCP to it over stdio:
// initialize, tools/list, then one `repl` call. Prints the call's text; exits 0 only when it contains <expect>.
// Usage: node mcp-check.mjs <config.json> <code> <expect>   (config: Cursor/Claude Desktop shape, mcpServers.<name>)
import { spawn } from 'node:child_process';
import { readFileSync } from 'node:fs';

const [configPath, code, expect] = process.argv.slice(2);
const servers = JSON.parse(readFileSync(configPath, 'utf8')).mcpServers;
const [name, spec] = Object.entries(servers).find(([k]) => /computah/.test(k));
console.log(`mcp-check: ${name}: ${JSON.stringify(spec)}`);
const child = spawn(spec.command, spec.args ?? [], { env: { ...process.env, ...spec.env }, stdio: ['pipe', 'pipe', 'inherit'] });
const pending = new Map();
let buf = '';
child.stdout.on('data', (d) => {
  buf += d;
  for (let i; (i = buf.indexOf('\n')) >= 0; ) {
    const line = buf.slice(0, i).trim();
    buf = buf.slice(i + 1);
    if (!line) continue;
    const msg = JSON.parse(line);
    pending.get(msg.id)?.(msg);
  }
});
let next = 1;
const rpc = (method, params) =>
  new Promise((resolve, reject) => {
    const id = next++;
    pending.set(id, (m) => (m.error ? reject(new Error(JSON.stringify(m.error))) : resolve(m.result)));
    child.stdin.write(`${JSON.stringify({ jsonrpc: '2.0', id, method, params })}\n`);
  });
const timer = setTimeout(() => { console.error('mcp-check: timed out'); process.exit(1); }, 240_000);
try {
  await rpc('initialize', { protocolVersion: '2025-06-18', capabilities: {}, clientInfo: { name: 'release-gate', version: '1' } });
  child.stdin.write(`${JSON.stringify({ jsonrpc: '2.0', method: 'notifications/initialized' })}\n`);
  const tools = (await rpc('tools/list', {})).tools.map((t) => t.name);
  console.log(`mcp-check: tools ${tools.join(', ')}`);
  const result = await rpc('tools/call', { name: 'repl', arguments: { code } });
  const text = result.content.filter((c) => c.type === 'text').map((c) => c.text).join('\n');
  console.log(text);
  process.exitCode = !result.isError && text.includes(expect) ? 0 : 1;
} catch (err) {
  console.error(`mcp-check: ${err.message}`);
  process.exitCode = 1;
} finally {
  clearTimeout(timer);
  child.kill();
}
