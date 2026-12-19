// Match the fixture PID, find its accessible button and require an independent
// signal from the app. An acknowledged action on the wrong window cannot pass.
import { spawn } from 'node:child_process';
import { setTimeout as sleep } from 'node:timers/promises';
import { startNativeClient } from '../../bench/lib.mjs';

const app = spawn('python3', ['tests/linux-compat/button.py', process.argv[2]], {
  stdio: ['ignore', 'pipe', 'inherit'],
});
let output = '';
app.stdout.on('data', chunk => output += chunk);
const driver = startNativeClient(process.env.COMPUTAH_BIN, 8000);
async function call(method, params) {
  const { msg } = await driver.call(method, params);
  if (!msg.ok) throw Error(method + ': ' + JSON.stringify(msg.error));
  return msg.result;
}
try {
  let lease_id, button, view;
  for (let i = 0; i < 40; i++) {
    await sleep(200);
    if (app.exitCode !== null || app.signalCode) throw Error('fixture exited');
    if (!lease_id) {
      const target = (await call('apps')).find(a => a.pid === app.pid);
      if (!target) continue;
      ({ lease_id } = await call('start', { session_id: 'compat', target_app: target.app_id }));
    }
    view = await call('observe', { lease_id, disable_diffing: true });
    button = view.elements.find(e => e.label === 'Activate probe');
    if (button) break;
  }
  if (!lease_id) throw Error('fixture PID missing from apps');
  if (!button) throw Error('button absent from accessibility tree: ' + view.tree_markdown);
  const { element_id, element_token } = button;
  await call('act', {
    lease_id, snapshot_id: view.snapshot_id,
    kind: { action: 'click', target: { kind: 'element', element_id, element_token },
      button: 'left', click_count: 1, modifiers: [] },
  });
  for (let i = 0; !output && i < 20; i++) await sleep(100);
  if (output.trim() !== 'activated') throw Error('expected one widget activation, got ' + JSON.stringify(output));
  console.log('widget activated');
} finally {
  driver.close();
  app.kill();
}
