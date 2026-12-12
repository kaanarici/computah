"""Run /usr/bin/python3 scenarios/linux-grid-typing.py target/debug/computah.

Needs LibreOffice Calc (GTK3), python3-uno, python3-gi, GTK3, Xvfb, openbox,
dbus-run-session, AT-SPI2, xdotool and xclip. Uses a private desktop and profile.
"""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

import uno
from com.sun.star.connection import NoConnectException


def desktop(pipe):
    context = uno.getComponentContext()
    resolver = context.ServiceManager.createInstanceWithContext('com.sun.star.bridge.UnoUrlResolver', context)
    for _ in range(100):
        try:
            remote = resolver.resolve(f'uno:{pipe};urp;StarOffice.ComponentContext')
            return remote.ServiceManager.createInstanceWithContext('com.sun.star.frame.Desktop', remote)
        except NoConnectException:
            time.sleep(0.1)
    raise RuntimeError('Calc did not start')


def editor():
    import gi
    gi.require_version('Gtk', '3.0')
    gi.require_version('Gdk', '3.0')
    from gi.repository import Gdk, Gtk

    def record_return(_view, event):
        if event.keyval == Gdk.KEY_Return:
            with (Path.home() / 'returns').open('a') as stream:
                stream.write('shift_enter\n' if event.state & Gdk.ModifierType.SHIFT_MASK else 'enter\n')
        return False

    window = Gtk.Window(title='Orchard notes')
    view = Gtk.TextView()
    view.connect('key-press-event', record_return)
    window.add(view)
    window.show_all()
    view.grab_focus()
    output = Path.home() / 'notes'
    view.get_buffer().connect('changed', lambda buf: output.write_text(buf.get_text(*buf.get_bounds(), True)))
    output.touch()
    Gtk.main()


def witness():
    def read(*command):
        return subprocess.check_output(command, text=True).strip()

    assert read('xclip', '-selection', 'clipboard', '-o') == 'clipboard sentinel'
    return (read('xdotool', 'getactivewindow'), read('xdotool', 'getwindowfocus', '-f'),
            read('xdotool', 'getmouselocation'))


def exercise(helper, office):
    def rpc(method, **params):
        print(json.dumps(dict(request_id=method, method=method, params=params)), file=helper.stdin, flush=True)
        for line in helper.stdout:
            reply = json.loads(line)
            if reply.get('request_id') == method:
                assert reply['ok'], reply
                return reply['result']
        raise RuntimeError('native helper exited')

    def start(app):
        lease = rpc('start', app_id=app)['lease_id']
        assert rpc('foreground', lease_id=lease, reason='Type into isolated test window')['active']
        return lease

    def observe():
        return rpc('observe', lease_id=lease, whole=True, disable_diffing=True)

    def act(snapshot, **kind):
        return rpc('act', lease_id=lease, snapshot_id=snapshot['snapshot_id'], delivery_mode='foreground', kind=kind)

    def ref(node):
        return {key: node[key] for key in ('element_id', 'element_token')}

    def type_keys(snapshot, text, **options):
        before = witness()
        result = act(snapshot, action='type_text', text=text, **options)
        assert result['effect'] in ('confirmed', 'unverifiable'), result
        time.sleep(0.3)
        after = witness()
        assert after == before, (before, after)
        print('Typed', repr(text), result['effect'], 'active, focus, pointer unchanged:', after, flush=True)

    book = office.loadComponentFromURL('private:factory/scalc', '_blank', 0, ())
    sheet = book.Sheets[0]
    expected = {f'{col}{row}': f'guard-{col}{row}' for row in range(1, 10) for col in 'ABCDEFGHI'}
    for address, value in expected.items():
        sheet.getCellRangeByName(address).String = value
    path = Path.home() / 'Orchard.ods'
    book.storeAsURL(path.as_uri(), ())
    lease = start('libreoffice')
    subprocess.run(['xclip', '-selection', 'clipboard', '-i'], input='clipboard sentinel', text=True, check=True)
    wrong_selections = []
    for columns, row, targeted, mode, step in [('BCD', 3, True, None, 1), ('FGH', 3, False, None, 1),
                                               ('BCD', 8, True, 'shift_enter', -1), ('FGH', 7, True, 'enter', 1)]:
        address = f'{columns[0]}{row}'
        snapshot = observe()
        cell, = [node for node in snapshot['elements'] if node['role'] == 'table cell' and node['label'] == address]
        clicked = act(snapshot, action='click', target=dict(kind='element', **ref(cell)))
        assert clicked['effect'] == 'confirmed', clicked
        snapshot = observe()
        focused, = [node for node in snapshot['elements']
                    if node['role'] == 'table cell' and 'focused' in node.get('flags', ())]
        assert focused['label'] == address, focused
        options = {'target': ref(focused)} if targeted else {}
        if mode:
            options['newline_mode'] = mode
        rows = [[f"O'Brien {address}", 'Green  pear', "'0012"], ['  West', 'Lake  ', f'Bay {address}']]
        newline = '\r\n' if targeted else '\n'
        type_keys(snapshot, ''.join('\t'.join(line) + newline for line in rows), **options)
        for offset, line in enumerate(rows):
            for column, value in zip(columns, line):
                expected[f'{column}{row + offset * step}'] = value.removeprefix("'")
        wanted = sheet.getCellRangeByName(f'{columns[0]}{row + 2 * step}').AbsoluteName
        actual = book.CurrentController.Selection.AbsoluteName
        print(address, 'targeted:', targeted, mode or 'auto', 'selection:', actual, 'expected:', wanted)
        if actual != wanted:
            wrong_selections.append((address, actual, wanted))
    book.store()
    rpc('end_foreground', lease_id=lease)
    copy = path.with_name('Reopened.ods')
    shutil.copyfile(path, copy)
    reopened = office.loadComponentFromURL(copy.as_uri(), '_blank', 0, ())
    saved = {addr: reopened.Sheets[0].getCellRangeByName(addr).String for addr in expected}
    mismatches = {addr: (value, saved[addr]) for addr, value in expected.items() if saved[addr] != value}
    print('Reopened', len(saved), 'cells; differences (expected, actual):', mismatches, flush=True)

    notes = subprocess.Popen([sys.executable, __file__, sys.argv[1], str(Path.home()), 'editor'])
    try:
        output = Path.home() / 'notes'
        for _ in range(100):
            if output.exists():
                break
            time.sleep(0.05)
        app, = [item for item in rpc('apps') if item['pid'] == notes.pid]
        lease = start(app['app_id'])
        snapshot = observe()
        field, = [node for node in snapshot['elements']
                  if 'focused' in node.get('flags', ()) and 'type' in node.get('verbs', ())]
        text = "It's a  note\r\nSecond line\twith tab\r\n"
        type_keys(snapshot, text, target=ref(field))
        assert output.read_bytes() == text.replace('\r\n', '\n').encode(), repr(output.read_bytes())
        returns = (Path.home() / 'returns').read_text().splitlines()
        print('GTK TextView:', repr(output.read_text()), returns)
        assert returns == ['shift_enter', 'shift_enter'], returns
        rpc('end_foreground', lease_id=lease)
    finally:
        notes.terminate()
        notes.wait(timeout=10)
    assert not mismatches and not wrong_selections, (mismatches, wrong_selections)


def run():
    profile = Path.home() / 'profile'
    (profile / 'user').mkdir(parents=True)
    (profile / 'user/registrymodifications.xcu').write_text(
        '<oor:items xmlns:oor="http://openoffice.org/2001/registry">'
        '<item oor:path="/org.openoffice.Office.Common/Misc"><prop oor:name="ShowTipOfTheDay" '
        'oor:op="fuse"><value>false</value></prop></item>'
        '<item oor:path="/org.openoffice.Office.Common/AutoCorrect"><prop oor:name="ReplaceSingleQuote" '
        'oor:op="fuse"><value>false</value></prop></item></oor:items>')
    pipe = f'pipe,name=grid{os.getpid()}'
    wm = subprocess.Popen(['openbox'])
    calc = subprocess.Popen(['libreoffice', f'-env:UserInstallation={profile.as_uri()}', '--norestore',
                             '--nodefault', '--nofirststartwizard', f'--accept={pipe};urp;StarOffice.ComponentContext'])
    try:
        with subprocess.Popen([sys.argv[1]], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as helper:
            exercise(helper, desktop(pipe))
    finally:
        calc.terminate()
        wm.terminate()
        calc.wait(timeout=10)
        wm.wait(timeout=10)


if __name__ == '__main__':
    if len(sys.argv) == 2:
        with tempfile.TemporaryDirectory() as private:
            env = dict(os.environ, HOME=private, CODEX_HOME=private, CLAUDE_CONFIG_DIR=private,
                       XDG_CONFIG_HOME=private, XDG_CACHE_HOME=private, XDG_DATA_HOME=private,
                       GTK_MODULES='gail:atk-bridge', NO_AT_BRIDGE='0', SAL_USE_VCLPLUGIN='gtk3', GDK_BACKEND='x11')
            for key in ('WAYLAND_DISPLAY', 'AT_SPI_BUS_ADDRESS', 'DBUS_SESSION_BUS_ADDRESS', 'COMPUTAH_XVFB_PRIVATE'):
                env.pop(key, None)
            sys.exit(subprocess.call(['xvfb-run', '-a', '-s', '-screen 0 1440x900x24', 'dbus-run-session', '--',
                                      sys.executable, __file__, sys.argv[1], private], env=env))
    assert Path.home() == Path(sys.argv[2]) and Path.home().parent == Path(tempfile.gettempdir())
    if sys.argv[3:] == ['editor']:
        editor()
    else:
        run()
