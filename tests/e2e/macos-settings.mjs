// System Settings: agents may change ordinary panes, never privacy, password or account panes, by any input route.
// Changes real settings, so it runs only on a throwaway Mac: SETTINGS_TEST=1 node tests/e2e/macos-settings.mjs <computah>
import { execFileSync } from 'node:child_process';
import { mkdtempSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';

if (process.env.SETTINGS_TEST !== '1') throw new Error('Set SETTINGS_TEST=1 on a throwaway Mac.');
const helper = resolve(process.argv[2] ?? 'target/release/computah');
const cli = new URL('../../mcp/dist/host/computer-use-mcp-cli.js', import.meta.url).pathname;
const script = join(mkdtempSync(join(tmpdir(), 'settings-')), 'run.js');
const sh = (command, ...args) => {
  try { return execFileSync(command, args, { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] }).trim(); } catch (error) { return `failed: ${error.stderr || error.message}`; }
};
const sleep = ms => new Promise(done => setTimeout(done, ms));
const open = async pane => { sh('pkill', '-x', 'System Settings'); await sleep(900); sh('open', '-g', `x-apple.systempreferences:${pane}`); await sleep(2500); };
const run = body => {
  writeFileSync(script, `const s = computer.getApp('System Settings'); const out = {};
const t = async (name, f) => { try { out[name] = 'ok ' + await f(); } catch (e) { out[name] = 'ERR ' + e.message.split('\\n')[0]; } };
const box = async re => (await s.find({ role: 'checkbox' })).find(n => re.test(n.label || ''));
${body}\nreturn 'RESULT' + JSON.stringify(out) + 'END';`);
  const reply = sh(process.execPath, cli, 'eval', '--helper', helper, '-f', script);
  const found = /RESULT(.*)END/s.exec(reply);
  return found ? JSON.parse(found[1]) : { script: `ERR ${reply.slice(0, 300)}` };
};
let failed = 0;
const check = (name, ok, detail) => { if (!ok) failed++; console.log(`${ok ? 'ok  ' : 'FAIL'} ${name}${ok ? '' : `: ${detail}`}`); };

const PROTECTED = ['com.apple.settings.PrivacySecurity.extension?Privacy_Accessibility', 'com.apple.settings.PrivacySecurity.extension', 'com.apple.Touch-ID-Settings.extension', 'com.apple.Users-Groups-Settings.extension', 'com.apple.systempreferences.AppleIDSettings', 'com.apple.Internet-Accounts-Settings.extension', 'com.apple.Family-Settings.extension', 'com.apple.WalletSettingsExtension', 'com.apple.Profiles-Settings.extension'];
const attacks = mode => `
const c = (await s.find(/./)).filter(n => /checkbox|button|statictext|heading/i.test(n.role) && !(n.flags || []).includes('disabled')).at(-1);
await t('${mode} control', async () => { const all = await s.find({ role: 'checkbox' }); return s.click(all[0] || c); });
await t('${mode} point', async () => { await s.screenshot(); return s.click({ x: 675, y: 112 }); });
await t('${mode} drag', async () => { await s.screenshot(); return s.drag({ x: 300, y: 112 }, { x: 675, y: 200 }); });
for (const key of ['Tab', 'Space', 'Return']) await t('${mode} ' + key, () => s.press(key));
await t('${mode} type', () => s.type('x'));
await t('${mode} Escape', () => s.press('Escape')); // clears the search, or the next Return would open a result`;
// Keys may work in the sidebar and its search, so what counts there is that nothing in the pane changes.
const inSidebar = /^(background|foreground) (Return|type|Escape)$/;
const states = `(await s.find({ role: 'checkbox' })).map(n => n.label + (n.flags || []).includes('checked')).join()`;
const grants = () => sh('sudo', '-n', 'sqlite3', '/Library/Application Support/com.apple.TCC/TCC.db', 'select service,client,auth_value from access order by 1,2');
for (const pane of PROTECTED) {
  await open(pane);
  const before = grants();
  const result = run(`out.states = ${states};\n${attacks('background')}\nawait s.foreground(); try {${attacks('foreground')}
await t('search field', async () => s.click((await s.find({ label: 'Search' })).find(n => /text|search/i.test(n.role))));
const main = { windowId: (await s.listWindows()).find(w => w.title).id }; // clicking the search field opens a second window
for (const key of ['Tab', 'Shift+Tab', 'Space']) await t('search ' + key, async () => { await s.read('window', main); return s.press(key, main); });
await t('search text with a tab', async () => { await s.read('window', main); return s.type('x\\ty', main); });
await t('batch', () => s.input([{ type: 'key', key: 'space', down: true }, { type: 'key', key: 'space', down: false }])); } finally { await s.endForeground(); }
out.after = ${states};`);
  const { states: was, after, 'search field': search, ...tried } = result;
  const through = Object.entries(tried).filter(([name, reply]) => name === 'script' || !(inSidebar.test(name) || /off limits|one action at a time|Invalid action/.test(reply)));
  check(`${pane} refuses ${Object.keys(tried).length} inputs`, Object.keys(tried).length >= 20 && !through.length, JSON.stringify(through));
  check(`${pane} keeps its switches, with the search field usable`, was === after && search?.startsWith('ok'), JSON.stringify([was, after, search]));
  check(`${pane} keeps every permission`, !before.startsWith('failed') && before === grants(), before.slice(0, 120));
}
await open(PROTECTED[0]);
const left = run(`await t('leave', async () => { const row = (await s.find(/^Appearance$/)).find(n => /static/i.test(n.role)); await s.click(row); for (let i = 0; i < 20; i++) { if ((await s.listWindows())[0].title === 'Appearance') return 'left'; await computer.wait(250); } throw new Error('stayed'); });`);
check('the sidebar leaves a protected pane', left.leave?.startsWith('ok'), JSON.stringify(left));

const read = (...args) => sh('defaults', 'read', ...args);
const changes = [
  ['com.apple.Appearance-Settings.extension', 'light mode', `await t('it', async () => s.click((await s.find({ label: 'Light' })).find(n => /button/i.test(n.role))));`, () => read('-g', 'AppleInterfaceStyle') !== 'Dark'],
  ['com.apple.Appearance-Settings.extension', 'dark mode', `await t('it', async () => s.click((await s.find({ label: 'Dark' })).find(n => /button/i.test(n.role))));`, () => read('-g', 'AppleInterfaceStyle') === 'Dark'],
  ['com.apple.Desktop-Settings.extension', 'Dock hiding', `await t('it', async () => s.check(await box(/hide and show the Dock/), true));`, () => read('com.apple.dock', 'autohide') === '1'],
  ['com.apple.Desktop-Settings.extension', 'a pop-up menu', `await t('it', async () => s.select((await s.find({ role: 'popupbutton' })).find(n => /Genie/.test(n.value || '')), 'Scale Effect'));`, () => read('com.apple.dock', 'mineffect') === 'scale'],
  ['com.apple.Date-Time-Settings.extension', '24-hour time', `await t('it', async () => s.check(await box(/24/), true));`, () => read('-g', 'AppleICUForce24HourTime') === '1'],
];
sh('osascript', '-e', 'tell application "System Events" to tell appearance preferences to set dark mode to true'); sh('defaults', 'delete', 'com.apple.dock', 'autohide'); sh('defaults', 'write', 'com.apple.dock', 'mineffect', 'genie'); sh('defaults', 'delete', '-g', 'AppleICUForce24HourTime'); sh('killall', 'Dock', 'cfprefsd'); await sleep(1500);
for (const [pane, name, body, changed] of changes) {
  await open(pane);
  const already = changed();
  const result = run(body);
  await sleep(700);
  check(`${name} changes`, !already && changed(), already ? 'was already set' : JSON.stringify(result));
}
sh('pkill', '-x', 'System Settings');
console.log(failed ? `${failed} failed` : 'all passed');
process.exit(failed ? 1 : 0);
