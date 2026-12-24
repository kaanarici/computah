// node tests/e2e/macos-electron-dialogs.mjs <electron binary> <helper> <display id> <evidence dir>
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { mkdtemp, writeFile } from 'node:fs/promises';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { setTimeout as wait } from 'node:timers/promises';
import { createComputah } from '../../mcp/src/index.ts';

const [, , electron, helper, displayId, evidence] = process.argv;
const session = await createComputah({ helperPath: resolve(helper), helperArgs: ['--no-shared-daemon'] });
let child;
try {
  const displays = await session.eval('return await computer.listDisplays()');
  assert.ok(displays.ok, displays.text);
  assert.ok(JSON.parse(displays.text).some(d => String(d.id) === displayId), 'Requested display is offline');
  const fixture = fileURLToPath(new URL('../fixtures/electron/dialogs.js', import.meta.url));
  const profile = await mkdtemp(join(resolve(evidence), 'electron-'));
  child = spawn(resolve(electron), [fixture, displayId, '--user-data-dir=' + profile], { stdio: ['ignore', 'pipe', 'inherit'] });
  let events = '';
  child.stdout.on('data', data => { events += data; });
  const expectEvent = async name => {
    for (let i = 0; i < 100 && !events.includes(name) && child.exitCode === null; i++) await wait(100);
    assert.ok(events.includes(name), 'Missing fixture event ' + name);
  };
  await expectEvent('READY');
  const apps = await session.eval('return await computer.listApps()');
  const id = JSON.parse(apps.text).find(a => a.id === 'com.github.Electron#' + child.pid || a.id === 'com.github.Electron')?.id;
  assert.ok(id, 'Electron fixture not listed');
  const windows = await session.eval('return await computer.getApp(' + JSON.stringify(id) + ').listWindows()');
  assert.ok(windows.ok, windows.text);
  const targetWindow = JSON.parse(windows.text).find(w => w.title === 'Computah dialog check ' + child.pid);
  assert.ok(targetWindow, 'Electron window identity not verified');
  const run = async code => {
    const r = await session.eval('const a=computer.getApp(' + JSON.stringify(id) + ',' + JSON.stringify({ windowId: targetWindow.id }) + ');' + code);
    assert.ok(r.ok, r.text);
    return r;
  };
  const capture = async name => {
    const r = await run('await a.screenshot()');
    await writeFile(join(evidence, name + '.jpg'), Buffer.from(r.images[0].data, 'base64'));
  };
  const click = async label => {
    const target = JSON.stringify(label);
    await run('const matches=(await a.waitFor(' + target + ',{timeoutMs:3000})).nodes.filter(n=>n.label===' + target + ');' +
      'if(matches.length!==1)throw Error("Ambiguous fixture control");await a.click(matches[0],{readback:"none"})');
    await wait(450);
  };
  let promptError;
  try {
    await click('Ask for color');
    await capture('prompt');
    assert.equal(JSON.parse((await run('return await a.dialog()')).text).kind, 'prompt');
    await run('return await a.dialog("accept","violet")');
    await run('await a.waitFor("Answer received: violet")');
    await capture('answer');
    console.log('Prompt answer verified');
  } catch (error) {
    promptError = error;
    console.error('Prompt check failed:', error.message);
  }
  for (const action of ['dismiss', 'accept']) {
    await click('Leave page');
    await capture('leave-' + action);
    assert.equal(JSON.parse((await run('return await a.dialog()')).text).kind, 'beforeunload');
    await run('return await a.dialog("' + action + '")');
    await expectEvent(action === 'accept' ? 'LEFT' : 'STAY');
    await run('await a.waitFor("' + (action === 'accept' ? 'Navigation completed' : 'Leave page') + '")');
    await capture('after-' + action);
    console.log('Navigation verified after ' + action);
  }
  if (promptError) throw promptError;
} finally {
  child?.kill();
  await session.close();
}
