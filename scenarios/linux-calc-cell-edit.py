"""Run with /usr/bin/python3 scenarios/linux-calc-cell-edit.py target/debug/computah.

Requires LibreOffice Calc with GTK3, python3-uno, Xvfb, openbox, xdotool and AT-SPI2.
Only the native helper edits cells after fixture setup. UNO checks the stored workbook.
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
    local = uno.getComponentContext()
    resolver = local.ServiceManager.createInstanceWithContext('com.sun.star.bridge.UnoUrlResolver', local)
    for _ in range(100):
        try:
            context = resolver.resolve(f'uno:{pipe};urp;StarOffice.ComponentContext')
            return context.ServiceManager.createInstanceWithContext('com.sun.star.frame.Desktop', context)
        except NoConnectException:
            time.sleep(0.1)
    raise RuntimeError('Calc did not start')


def exercise(helper, office, home):
    book = office.loadComponentFromURL('private:factory/scalc', '_blank', 0, ())
    book.Sheets[0].Name = 'Maple'
    book.Sheets.insertNewByName('Cedar', 1)
    addresses = ('A1', 'B2', 'C2', 'C1', 'C3', 'D2', 'M1200', 'M1199', 'M1201', 'L1200', 'N1200')
    expected = {}
    for sheet in book.Sheets:
        for address in addresses:
            value = 'shared' if address in ('A1', 'B2', 'C2', 'M1200') else f'{sheet.Name}-{address}'
            expected[sheet.Name, address] = value
            sheet.getCellRangeByName(address).String = value
    path = home / 'Inventory.ods'
    book.storeAsURL(path.as_uri(), ())
    controller = book.CurrentController

    def rpc(method, **params):
        packet = dict(request_id=method, method=method, params=params)
        print(json.dumps(packet), file=helper.stdin, flush=True)
        for line in helper.stdout:
            reply = json.loads(line)
            if reply.get('request_id') == method:
                assert reply['ok'], reply
                return reply['result']
        raise RuntimeError('native helper exited')

    lease = rpc('start', app_id='libreoffice')['lease_id']

    def observe(whole=True):
        return rpc('observe', lease_id=lease, whole=whole, disable_diffing=True)

    def act(snapshot, address, mode, **kind):
        cell, = [node for node in snapshot['elements'] if node['role'] == 'table cell' and node['label'] == address]
        target = {key: cell[key] for key in ('element_id', 'element_token')}
        if kind['action'] == 'click':
            target['kind'] = 'element'
        result = rpc('act', lease_id=lease, snapshot_id=snapshot['snapshot_id'], delivery_mode=mode,
                     kind=dict(target=target, **kind))
        return cell, result

    def click(snapshot, address, refusal=None, mode='foreground'):
        sheet = controller.ActiveSheet
        before = controller.Selection.AbsoluteName
        target = sheet.getCellRangeByName(address).AbsoluteName
        cell, result = act(snapshot, address, mode, action='click')
        after = controller.Selection.AbsoluteName
        print('Click', target, mode, result.get('code', result['effect']), before, '->', after, flush=True)
        if refusal:
            assert result['effect'] == 'refused' and result['code'] == refusal, result
            assert after == before
        else:
            assert result['effect'] == 'confirmed', result
            if before == target:
                evidence = dict(kind='value_readback', observed_value='focused', expected_value='focused')
            else:
                evidence = dict(kind='focus_changed', observed_role='table cell', observed_label=address)
            assert result['evidence'] == [dict(evidence, element_id=cell['element_id'])], result
            assert cell.get('value', '') == expected[sheet.Name, address], cell
            assert after == target
        assert controller.ActiveSheet.Name == sheet.Name
        assert sheet.getCellRangeByName(address).String == expected[sheet.Name, address]

    def edit(snapshot, address, value, refusal=None, mode='foreground'):
        cell, result = act(snapshot, address, mode, action='set_value', value=value)
        sheet = controller.ActiveSheet
        actual = sheet.getCellRangeByName(address).String
        print(sheet.Name, address, repr(value), result['effect'], 'stored in model:', repr(actual), flush=True)
        if refusal is None:
            assert result['effect'] == 'confirmed', result
            assert 'settable' in cell['flags'] and 'type' in cell['verbs'], cell
            assert cell.get('value', '') == expected[sheet.Name, address], cell
            assert actual == value, result
            expected[sheet.Name, address] = value
        else:
            assert result['effect'] == 'refused' and result['code'] == refusal, result
            assert actual == expected[sheet.Name, address]

    edit(observe(), 'C2', 'Background', 'background_unavailable', 'background')
    assert rpc('foreground', lease_id=lease, reason='Edit isolated Calc workbook')['active']
    click(observe(whole=False), 'C2')
    click(observe(), 'C2')
    click(observe(), 'B2', 'background_unavailable', 'background')
    click(observe(), 'B2')
    edit(observe(whole=False), 'C2', 'Juniper')
    for invalid in ('one\ttwo', 'one\ntwo', 'one\rtwo'):
        edit(observe(), 'C2', invalid, 'invalid_action')
    subprocess.run(['xdotool', 'key', 'F2'], check=True)
    click(observe(), 'B2', 'invalid_action')
    edit(observe(), 'B2', 'Pending', 'invalid_action')
    subprocess.run(['xdotool', 'key', 'Return'], check=True)
    stale = observe()
    controller.setActiveSheet(book.Sheets[1])
    click(stale, 'B2', 'stale_element')
    edit(stale, 'B2', '172', 'stale_element')
    edit(observe(), 'C2', 'Cypress')
    controller.select(book.Sheets[1].getCellRangeByName('B2:D2'))
    click(observe(), 'B2', 'invalid_action')
    edit(observe(), 'C2', '', 'invalid_action')
    controller.select(book.Sheets[1].getCellRangeByName('M1200'))
    click(observe(), 'C2', 'invalid_action')
    edit(observe(), 'M1200', 'Hemlock')
    subprocess.run(['xdotool', 'key', 'ctrl+End'], check=True)
    offscreen = observe()
    assert not any(cell.get('bounds') for cell in offscreen['elements'] if cell['label'] == 'B2')
    before = controller.Selection.AbsoluteName
    for options in (dict(button='right'), dict(button='middle'), dict(click_count=2), dict(modifiers=['shift'])):
        _, result = act(offscreen, 'B2', 'foreground', action='click', **options)
        assert result['effect'] == 'refused' and result['code'] == 'invalid_coordinate', result
        assert controller.Selection.AbsoluteName == before
    click(offscreen, 'B2')
    subprocess.run(['xdotool', 'key', 'ctrl+End'], check=True)
    distant = observe()
    assert not any(cell.get('bounds') for cell in distant['elements'] if cell['label'] == 'C2')
    edit(distant, 'C2', 'Birch')
    edit(observe(), 'B2', '')
    edit(observe(), 'D2', '47')
    rpc('end_foreground', lease_id=lease)
    click(observe(), 'C2', 'background_unavailable', 'background')
    book.store()
    copy = home / 'Reopened.ods'
    shutil.copyfile(path, copy)
    reopened = office.loadComponentFromURL(copy.as_uri(), '_blank', 0, ())
    for (name, address), value in expected.items():
        actual = reopened.Sheets[name].getCellRangeByName(address).String
        assert actual == value, (name, address, actual, value)
    print(f'Reopened {len(expected)} cells on two sheets; all values match.')


def run():
    home = Path.home()
    profile = home / 'profile'
    (profile / 'user').mkdir(parents=True)
    (profile / 'user/registrymodifications.xcu').write_text(
        '<oor:items xmlns:oor="http://openoffice.org/2001/registry">'
        '<item oor:path="/org.openoffice.Office.Common/Misc"><prop oor:name="ShowTipOfTheDay" '
        'oor:op="fuse"><value>false</value></prop></item></oor:items>')
    pipe = f'pipe,name=calc{os.getpid()}'
    wm = subprocess.Popen(['openbox'])
    calc = subprocess.Popen(['libreoffice', f'-env:UserInstallation={profile.as_uri()}', '--norestore',
                             '--nodefault', '--nofirststartwizard', f'--accept={pipe};urp;StarOffice.ComponentContext'])
    try:
        with subprocess.Popen([sys.argv[1]], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as helper:
            exercise(helper, desktop(pipe), home)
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
    assert len(sys.argv) == 3 and str(Path.home()) == sys.argv[2] and Path.home().parent == Path(tempfile.gettempdir())
    run()
