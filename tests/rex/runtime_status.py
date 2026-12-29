"""Run with python3 tests/rex/runtime_status.py target/debug/rexipe on Rex API 69."""

from contextlib import contextmanager
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time


@contextmanager
def server(root, name):
    endpoint = f'unix://{root}/{name}.sock'

    def rex(*args):
        return subprocess.check_output(['rex', '-S', endpoint, '--autostart=false', *args],
                                       cwd=root, env=env, text=True, timeout=8)

    try:
        rex('server', 'start', '--config', root / 'init.lua', '--state-dir', root / name)
        assert json.loads(rex('whoami', '--json'))['endpoint'] == endpoint
        session = json.loads(rex('new', name, '--json'))['session_id']
        manager = json.loads(rex('do', '-s', session, 'rexipe_open', '--json'))['block_ids'][0]
        rex('block', 'call', '-b', manager, 'resize', '{"columns":140,"rows":32}')

        def screen(expected, refresh=False):
            if refresh:
                rex('send-key', '-b', manager, 'r')
            deadline = time.monotonic() + 5
            while time.monotonic() < deadline:
                frame = rex('capture', '-b', manager, '--trim')
                runtime = next((line.split('Runtime', 1)[1].strip() for line in frame.splitlines()
                                if 'Runtime' in line), '')
                if runtime == expected:
                    assert 'installed' in frame and 'not declared' in frame, frame
                    return frame
                time.sleep(0.05)
            raise AssertionError((name, expected, frame))

        yield rex, screen
    finally:
        rex('server', 'stop')


if __name__ == '__main__':
    binary = Path(sys.argv[1]).resolve()
    with tempfile.TemporaryDirectory(prefix='rexipe-runtime-', dir='/tmp') as sandbox:
        root = Path(sandbox)
        env = {k: v for k, v in os.environ.items() if not k.startswith(('REX_', 'REXIPE_'))}
        env.update(HOME=sandbox, XDG_CONFIG_HOME=sandbox, XDG_DATA_HOME=sandbox)
        plugin = root / 'plugin'
        plugin.mkdir()
        config = root / 'plugins.toml'
        config.write_text(f'schema=1\n[plugins.sample]\nsource="path:{plugin}"\nadapter="lua-file"\nentry="init.lua"\n')
        setup = 'return {setup=function() rex.bind("ctrl+alt+g", "pane.zoom") %s end}'
        entry = plugin / 'init.lua'
        entry.write_text(setup % 'error("setup broke", 0)')
        (root / 'init.lua').write_text('rex.bind("ctrl+alt+g", "pane.balance")\n'
                                       f'dofile("{root}/data/loader.lua").load()\n')

        def sync():
            subprocess.run([binary, '--config', config, '--data-dir', root / 'data',
                            'sync', '--no-reload'], cwd=root, env=env, check=True, timeout=8)

        sync()
        # Delayed runtime query (1s) must not block list rendering or close on stdio manager.
        slow_rex = root / 'slow-rex'
        slow_pid = root / 'slow.pid'
        slow_rex.write_text('#!/bin/sh\ntrap "" TERM\nprintf "%s\\n" "$$" > "$PROBE_PID"\nexec /bin/sleep 8\n')
        slow_rex.chmod(0o755)
        slow_env = dict(env, REXIPE_REX_BIN=str(slow_rex), REX_SERVER=f'unix://{root}/slow.sock',
                        PROBE_PID=str(slow_pid))
        worker = subprocess.Popen([binary, '--config', config, '--data-dir', root / 'data',
                                   'manager', '--stdio'],
                                  stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, env=slow_env)
        try:
            t0 = time.monotonic()
            worker.stdin.write('{"op":"init","version":1,"width":120,"height":24}\n')
            worker.stdin.flush()
            ready = json.loads(worker.stdout.readline())
            assert ready['op'] == 'ready', ready
            listed = None
            while time.monotonic() - t0 < 0.8:
                msg = json.loads(worker.stdout.readline())
                if msg['op'] == 'render' and '1/1 plugins' in json.dumps(msg['view']):
                    listed = msg
                    break
            assert listed is not None, 'list did not render before delayed runtime probe'
            deadline = time.monotonic() + 1
            while not slow_pid.is_file() and time.monotonic() < deadline:
                time.sleep(0.01)
            pid = int(slow_pid.read_text())
            worker.stdin.write('{"op":"key","key":"q"}\n')
            worker.stdin.flush()
            worker.wait(timeout=0.5)
            deadline = time.monotonic() + 1
            while time.monotonic() < deadline:
                try:
                    os.kill(pid, 0)
                except ProcessLookupError:
                    break
                time.sleep(0.01)
            else:
                raise AssertionError('TERM-resistant runtime probe survived Manager exit')
        finally:
            if worker.poll() is None:
                worker.kill()
                worker.wait()

        # Offline PTY/stdio Manager without Rex stays usable with Unknown runtime and no error,
        # and does not auto-start a Rex server.
        offline = subprocess.Popen([binary, '--config', config, '--data-dir', root / 'data',
                                    'manager', '--stdio'],
                                   stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, env=env)
        try:
            offline.stdin.write('{"op":"init","version":1,"width":120,"height":24}\n')
            offline.stdin.flush()
            assert json.loads(offline.stdout.readline())['op'] == 'ready'
            saw_unknown = False
            deadline = time.monotonic() + 3
            while time.monotonic() < deadline:
                msg = json.loads(offline.stdout.readline())
                if msg['op'] == 'render':
                    dumped = json.dumps(msg['view'])
                    if '1/1 plugins' in dumped:
                        assert msg['view']['status_tone'] == 'ok', msg
                        if 'Unknown' in dumped:
                            saw_unknown = True
                            break
            assert saw_unknown, 'offline list did not settle to Unknown runtime'
            offline.stdin.write('{"op":"key","key":"q"}\n')
            offline.stdin.flush()
            offline.wait(timeout=1)
        finally:
            if offline.poll() is None:
                offline.kill()
                offline.wait()
        # Verify no server socket was auto-started under isolated HOME.
        assert not list(root.glob('**/server.sock')), 'offline probe auto-started a Rex server'

        with server(root, 'first') as (first, failed):
            assert 'setup broke' in failed('Failed')
            entry.write_text(setup % '')
            with server(root, 'second') as (_, loaded):
                frame = loaded('Loaded')
                assert 'ctrl+alt+g' in frame and 'pane.balance' in frame, frame
                assert 'generation 1' in frame, frame
                assert 'setup broke' in failed('Failed', refresh=True)
                first('config', 'reload')
                reloaded = failed('Loaded', refresh=True)
                assert 'setup broke' not in reloaded and 'generation 2' in reloaded, reloaded
                # Verify another session's active window/focus is untouched by runtime refreshes.
                extra_sid = json.loads(first('new', 'FocusCheck', '--json'))['session_id']
                first('window', 'new', 'SecondTab', '-s', extra_sid, '--json')
                before_focus = json.loads(first('session', 'inspect', extra_sid, '--json'))
                failed('Loaded', refresh=True)
                after_focus = json.loads(first('session', 'inspect', extra_sid, '--json'))
                assert before_focus['active_window_id'] == after_focus['active_window_id']
                assert (
                    [w['focused_block_id'] for w in before_focus['windows']]
                    == [w['focused_block_id'] for w in after_focus['windows']]
                )
                config.write_text(config.read_text() + 'opts={changed=true}\n')
                sync()
                loaded('Pending reload', refresh=True)
                first('config', 'reload')
                failed('Loaded', refresh=True)
                loaded('Pending reload', refresh=True)
        print('PASS isolated same-generation servers, setup failure, conflict, reload, focus, offline, delay and stale manifest')
