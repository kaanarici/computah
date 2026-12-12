"""Run with python3 scenarios/linux-product-identity.py target/debug/computah /path/to/dist/electron."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time


def exercise(driver, electron):
    if not (electron.parent / 'resources/default_app.asar').is_file():
        raise ValueError('Use the stock Electron binary, not a launcher')

    def query(method, **params):
        result = subprocess.check_output([driver, method, '--json', json.dumps(params)], timeout=15)
        return json.loads(result)['result']

    processes = [subprocess.Popen(['openbox'], stderr=subprocess.DEVNULL)]

    def launch(product, mode, document=None):
        root = Path.home() / f'fixture {mode}'
        if mode == 'bundle':
            shutil.copytree(electron.parent, root, symlinks=True)
            package = root / 'resources/app'
        else:
            package = root
        package.mkdir(parents=True)
        entry = package / 'start here.js'
        manifest = dict(name=product.lower().replace(' ', '-'), productName=product, main=entry.name, version='1.0.0')
        (package / 'package.json').write_text(json.dumps(manifest))
        entry.write_text("""
            const { app, BrowserWindow } = require('electron');
            app.setName('Session Label');
            app.whenReady().then(() => {
                global.win = new BrowserWindow({ title: 'Same document' });
            });
        """)
        binary = root / 'electron' if mode == 'bundle' else electron
        args = [binary, '--no-sandbox', '--disable-gpu', '--class=SharedClass', f'--user-data-dir={root}/profile']
        if mode != 'bundle':
            args.append(entry if mode == 'js' else package)
        if document:
            args.append(document)
        process = subprocess.Popen(args, stderr=subprocess.DEVNULL)
        processes.append(process)
        return process.pid

    try:
        expected = {'Pine Studio': launch('Pine Studio', 'dir'), 'Ash Journal': launch('Ash Journal', 'js')}
        document = Path.home() / 'fixture dir' / 'notes.txt'
        document.touch()
        expected['Oak Gallery'] = launch('Oak Gallery', 'bundle', document)
        for _ in range(100):
            if set(expected.values()) <= {win['pid'] for win in query('windows') if win['title'] == 'Same document'}:
                break
            time.sleep(0.1)
        else:
            raise RuntimeError('Electron windows not ready')
        actual = {app['pid']: (app['name'], app['app_id']) for app in query('apps') if app['pid'] in expected.values()}
        print(actual, flush=True)
        assert actual == {pid: (name, name) for name, pid in expected.items()}
        for name, pid in expected.items():
            assert {window['pid'] for window in query('windows', app_id=name)} == {pid}, name
        for alias in ('Same document', 'Session Label', 'SharedClass'):
            assert not query('windows', app_id=alias), alias
    finally:
        for process in reversed(processes):
            process.terminate()
            process.wait(timeout=5)


if __name__ == '__main__':
    if sys.argv[1] == '--isolated':
        exercise(*map(Path, sys.argv[2:]))
    else:
        with tempfile.TemporaryDirectory() as home:
            env = dict(HOME=home, PATH=os.environ['PATH'], XDG_RUNTIME_DIR=home, CODEX_HOME=home,
                       CLAUDE_CONFIG_DIR=home, GDK_BACKEND='x11', GTK_MODULES='gail:atk-bridge', NO_AT_BRIDGE='0')
            session = subprocess.run(['xvfb-run', '-a', 'dbus-run-session', '--', sys.executable, __file__,
                                      '--isolated', *[Path(arg).resolve() for arg in sys.argv[1:]]], env=env)
            for _ in range(100):
                if f' {home}/doc ' not in Path('/proc/self/mountinfo').read_text():
                    break
                time.sleep(0.02)
            sys.exit(session.returncode)
