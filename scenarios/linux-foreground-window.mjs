import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { once } from 'node:events';
import { setTimeout as wait } from 'node:timers/promises';
import { createComputah } from '../mcp/dist/index.js';

assert.equal(process.env.REPRO_DESKTOP, '1', 'Use an isolated X11 desktop with Openbox, GTK3 and xdotool');
const fixture = spawn('/usr/bin/python3', ['-c', `
import gi
gi.require_version('Gtk', '3.0')
from gi.repository import Gtk, GLib
GLib.set_prgname('OrchardDesk')
GLib.set_application_name('OrchardDesk')
windows = []
for index, title in enumerate(('Cedar', 'Maple')):
    window = Gtk.Window(title=title)
    window.move(80 + 380 * index, 100)
    window.set_default_size(330, 240)
    button = Gtk.Button(label='Dismiss ' + title)
    button.connect('clicked', lambda item: item.get_toplevel().destroy())
    window.add(button)
    window.show_all()
    windows.append(window)
GLib.idle_add(lambda: print('ready', flush=True))
Gtk.main()
`], { stdio: ['ignore', 'pipe', 'inherit'] });
const active = () => execFileSync('xdotool', ['getactivewindow', 'getwindowname'], { encoding: 'utf8' }).trim();
let session;
try {
  await once(fixture.stdout, 'data', { signal: AbortSignal.timeout(5000) });
  await wait(500);
  session = await createComputah();
  const request = async (code, expected, success = true) => {
    const result = await session.eval(`
      const app = computer.getApp((await computer.listApps()).find(item => item.name === 'OrchardDesk').id);
      const windows = await app.listWindows();
      const cedar = windows.find(item => item.title === 'Cedar');
      const maple = windows.find(item => item.title === 'Maple');
      ${code}`);
    assert.equal(result.ok, success, result.text);
    if (expected) assert.equal(active(), expected, code);
    if (!success) assert.match(result.text, /window_moved/);
  };
  await request('await app.read({windowId:maple.id})');
  await request('await app.foreground({windowId:cedar.id})', 'Cedar');
  await request('await app.foreground({windowId:maple.id})', 'Maple');
  await request('await app.foreground({windowId:99999999})', 'Maple', false);
  await request('await app.foreground({windowId:cedar.id})', 'Cedar');
  await request('await app.click((await app.find("Dismiss Cedar", {windowId:cedar.id}))[0]); await computer.wait(250)', 'Maple');
  await request('await app.foreground()', 'Maple');
  await request('await app.endForeground()');
  console.log('Foreground targets, renewal, missing ID and closed-window recovery passed');
} finally {
  fixture.kill();
  await session?.close();
}
