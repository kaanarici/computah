"""Run /usr/bin/python3 scenarios/linux-bg-guard-shortcuts.py target/debug/computah.

Needs Xvfb, Openbox, dbus-run-session, GTK3, AT-SPI, python3-gi, python3-xlib and xdotool.
"""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

from Xlib import X, XK, Xatom, display
from Xlib.ext import xtest


def fixture():
    import gi
    gi.require_version('Gtk', '3.0')
    from gi.repository import GLib, Gtk

    GLib.set_prgname('Publisher')
    window = Gtk.Window(title='Publisher')
    button = Gtk.Button(label='Publish')
    window.add(button)

    def show_report():
        report = Gtk.Window(title='Report')
        report.set_focus_on_map(False)
        report.add(Gtk.Label(label='Ready'))
        report.show_all()

    button.connect('clicked', lambda *_: GLib.timeout_add(300, show_report))
    window.show_all()
    Gtk.main()


def exercise(binary, publisher, chord):
    def tool(*args):
        return int(subprocess.check_output(['xdotool', *args], text=True, timeout=4))

    def rpc(method, **params):
        print(json.dumps(dict(request_id=method, method=method, params=params)), file=helper.stdin, flush=True)
        for line in helper.stdout:
            reply = json.loads(line)
            if reply.get('request_id') == method:
                assert reply['ok'], reply
                return reply['result']
        raise RuntimeError('driver exited')

    server = display.Display()
    root = server.screen().root
    editor = root.create_window(20, 20, 320, 240, 0, X.CopyFromParent)
    editor.set_wm_name('Editor')
    editor.set_wm_class('editor', 'Editor')
    editor.change_property(server.intern_atom('_NET_WM_PID'), Xatom.CARDINAL, 32, [os.getpid()])
    editor.map()
    server.sync()
    subprocess.run(['xdotool', 'windowactivate', '--sync', str(editor.id)], check=True, timeout=4)

    def press(*keys):
        codes = [server.keysym_to_keycode(XK.string_to_keysym(key)) for key in keys]
        assert all(codes)
        server.grab_server()
        for code in codes:
            xtest.fake_input(server, X.KeyPress, code)
        for code in reversed(codes):
            xtest.fake_input(server, X.KeyRelease, code)
        server.ungrab_server()
        server.sync()

    with subprocess.Popen([binary], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as helper:
        app, = [item for item in rpc('apps') if item['pid'] == publisher.pid]
        lease = rpc('start', app_id=app['app_id'])['lease_id']
        snapshot = rpc('observe', lease_id=lease, whole=True)
        button, = [item for item in snapshot['elements'] if item['label'] == 'Publish']
        target = dict(kind='element', element_id=button['element_id'], element_token=button['element_token'])
        receipt = rpc('act', lease_id=lease, snapshot_id=snapshot['snapshot_id'], kind=dict(action='click', target=target))
        assert receipt['effect'] in ('confirmed', 'unverifiable'), receipt
        if not chord:
            for _ in range(6):
                press('a')
                time.sleep(0.075)
        report = tool('search', '--sync', '--onlyvisible', '--name', '^Report$')
        assert tool('getactivewindow') == editor.id
        child = server.create_resource_object('window', report)
        child.change_attributes(event_mask=X.FocusChangeMask)
        root.change_attributes(event_mask=X.FocusChangeMask)
        server.sync()
        if chord:
            press(*chord)
        else:
            subprocess.run(['xdotool', 'windowactivate', str(report)], check=True)
        for _ in range(8):
            time.sleep(0.075)
            if not chord:
                press('a')
        events = [server.next_event() for _ in range(server.pending_events())]
        assert any(event.type == X.FocusIn and event.window == child for event in events), 'report never focused'
        if chord:
            assert any(event.type == X.FocusIn and event.window == root and event.mode == X.NotifyGrab
                       for event in events), 'WM did not grab keyboard on root'
        expected = report if chord else editor.id
        active, focus = tool('getactivewindow'), tool('getwindowfocus')
        passed = active == focus == expected
        print('+'.join(chord) or 'continuous typing', 'PASS' if passed else 'FAIL', flush=True)
        server.close()
        return passed


def run(binary):
    config = Path.home() / 'rc.xml'
    bindings = ''.join(f'<keybind key="{key}"><action name="Execute"><command>xdotool search --name ^Report$ '
                       'windowactivate</command></action></keybind>' for key in ('C-F9', 'A-F10', 'F11'))
    config.write_text(f'<openbox_config><keyboard>{bindings}</keyboard></openbox_config>')
    wm = subprocess.Popen(['openbox', '--config-file', config])
    results = []
    try:
        for chord in ((), ('Control_L', 'F9'), ('Alt_L', 'F10'), ('F11',)):
            publisher = subprocess.Popen([sys.executable, __file__, binary, 'publisher'])
            try:
                subprocess.run(['xdotool', 'search', '--sync', '--onlyvisible', '--name', '^Publisher$'],
                               stdout=subprocess.DEVNULL, check=True, timeout=4)
                results.append(exercise(binary, publisher, chord))
            finally:
                publisher.terminate()
                publisher.wait(timeout=4)
    finally:
        wm.terminate()
        wm.wait(timeout=4)
    assert all(results)


if __name__ == '__main__':
    if len(sys.argv) == 2:
        with tempfile.TemporaryDirectory() as private:
            env = dict(os.environ, HOME=private, CODEX_HOME=private, CLAUDE_CONFIG_DIR=private,
                       XDG_CONFIG_HOME=private, XDG_CACHE_HOME=private, XDG_DATA_HOME=private,
                       GTK_MODULES='gail:atk-bridge', NO_AT_BRIDGE='0', GDK_BACKEND='x11',
                       GIO_USE_VFS='local', XDG_RUNTIME_DIR=private, GUARD_TEST_HOME=private)
            for key in ('WAYLAND_DISPLAY', 'AT_SPI_BUS_ADDRESS', 'DBUS_SESSION_BUS_ADDRESS', 'COMPUTAH_XVFB_PRIVATE'):
                env.pop(key, None)
            sys.exit(subprocess.call(['xvfb-run', '-a', 'dbus-run-session', '--', sys.executable,
                                      __file__, sys.argv[1], 'test'], env=env))
    elif len(sys.argv) != 3 or os.environ.get('GUARD_TEST_HOME') != str(Path.home()):
        sys.exit('usage: linux-bg-guard-shortcuts.py /path/to/computah')
    elif sys.argv[2] == 'publisher':
        fixture()
    elif sys.argv[2] == 'test':
        run(sys.argv[1])
