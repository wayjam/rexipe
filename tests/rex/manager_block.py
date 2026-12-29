"""Run with python3 tests/rex/manager_block.py target/debug/rexipe on Rex API 69."""

import fcntl
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time


def exercise(root, binary):
    cfg = root / 'plugins.toml'
    data = root / 'data'
    init = root / 'init.lua'
    server = f'unix://{root}/sock'
    env = {k: v for k, v in os.environ.items() if not k.startswith(('REX_', 'REXIPE_'))}
    env.update(REX_SERVER=server, REX_CONFIG=str(init), HOME=str(root),
               XDG_CONFIG_HOME=str(root / 'config'), XDG_DATA_HOME=str(root / 'xdg-data'))

    def run(*args):
        return subprocess.check_output(args, env=env, cwd=root, text=True, timeout=12)

    def rex(*args):
        return run('rex', '-S', server, '--autostart=false', *args)

    def start():
        rex('server', 'start', '--state-dir', root / 'state', '--config', init)
        assert json.loads(rex('whoami', '--json'))['endpoint'] == server

    def sync(*args):
        stream = run(binary, '--config', 'plugins.toml', '--data-dir', 'data',
                     '--json-events', 'sync', *args)
        last = json.loads(stream.splitlines()[-1])
        assert last['ok'] and last['result']['reloaded'] == (not args), last

    def screen(text, busy=False):
        deadline = time.monotonic() + 6
        while time.monotonic() < deadline:
            frame = rex('capture', '-b', manager, '--trim')
            if text in frame and (busy or '...' not in frame.partition('\n')[0]):
                print('\n'.join(line for line in frame.splitlines() if line.strip()))
                return frame
            time.sleep(0.1)
        raise AssertionError((text, frame, rex('server', 'status')))

    def key(k):
        rex('send-key', '-b', manager, k)

    def resize(columns, rows):
        rex('block', 'call', '-b', manager, 'resize', json.dumps(dict(columns=columns, rows=rows)))

    def review_pages(title):
        assert 'y Confirm' not in screen(title)
        key('y')
        screen('Scroll to the bottom')
        reviewed = ''
        for _ in range(20):
            before = rex('capture', '-b', manager, '--trim')
            if 'y Confirm' in before:
                reviewed = before
                break
            key('pagedown')
            deadline = time.monotonic() + 4
            while rex('capture', '-b', manager, '--trim') == before:
                if time.monotonic() >= deadline:
                    raise AssertionError('review page did not advance')
                time.sleep(0.05)
        assert reviewed, 'approval missing after last page'
        return reviewed

    def verify_build_log():
        resize(48, 10)
        screen('>     beta')
        key('b')
        reviewed = review_pages('Build review')
        assert 'reviewed-tail' in reviewed, reviewed
        key('y')
        try:
            resize(120, 24)
            screen('first-31', busy=True)
            (root / 'stdout-seen').touch()
            live = screen('warning-one', busy=True)
            assert 'Build log' in live and 'Follow' in live and 'stdout' in live and 'stderr' in live
            key('k')
            paused = screen('Paused', busy=True)
            (root / 'next').touch()
            updated = screen(' new', busy=True)
            assert 'Paused' in updated
            assert paused.splitlines()[2:-2] == updated.splitlines()[2:-2]
            key('shift+g')
            assert 'Follow' in screen('second-batch', busy=True)
        finally:
            (root / 'stdout-seen').touch()
            (root / 'next').touch()
            (root / 'finish').touch()
        assert 'done-building' in screen('build complete')
        key('esc')
        assert 'needs build' not in screen('>     beta')
        key('l')
        screen('done-building')
        key('esc')

    def open_manager(from_inactive_window=False):
        sid = session['session_id']
        args = []
        if from_inactive_window:
            rex('focus', other_window)
            before = json.loads(rex('session', 'inspect', sid, '--json'))
            assert before['active_window_id'] == other_window
            args = ['-b', origin_block, '--origin', 'palette']
        result = json.loads(rex('do', '-s', sid, *args, 'rexipe_open', '--json'))
        manager = result['block_ids'][0]
        state = json.loads(rex('session', 'inspect', sid, '--json'))
        active = next(w for w in state['windows'] if w['window_id'] == state['active_window_id'])
        assert active['focused_block_id'] == manager, (manager, active['focused_block_id'])
        if from_inactive_window:
            assert active['window_id'] == origin_window, (active['window_id'], origin_window)
        return manager

    def assert_closed():
        deadline = time.monotonic() + 6
        while time.monotonic() < deadline:
            blocks = rex('block', 'ls', '-s', session['session_id'], '-q', '--short=false')
            if manager not in blocks.splitlines():
                return
            time.sleep(0.1)
        raise AssertionError(f'Manager {manager} did not close')

    def pending():
        return [line for line in run('ps', '-axo', 'command').splitlines()
                if str(cfg) in line and '--json-events outdated' in line]

    def wait_for_child(running):
        deadline = time.monotonic() + 5
        while bool(pending()) != running:
            if time.monotonic() >= deadline:
                raise AssertionError(f'expected outdated running={running}')
            time.sleep(0.1)

    plugin = root / 'example'
    plugin.mkdir()
    (plugin / 'rexipe.toml').write_text('schema=1\nname="sample"\n[[blocks]]\n'
                                        'name="sample"\nscript="my-panel.lua"\n'
                                        'flavor="com.example.sample"\n')
    (plugin / 'my-panel.lua').write_text('rex.block_type{name="com.example.sample",title="Sample",draw=function() end}\n')
    raw = root / 'raw'
    raw.mkdir()
    (raw / 'init.lua').write_text('return {}\n')
    (raw / 'staged.sh').write_text(f'''set -eu
await_file() {{
    n=0
    while [ ! -f "$1" ]; do
        n=$((n+1))
        [ "$n" -lt 200 ] || exit 1
        sleep 0.1
    done
}}
i=0
while [ "$i" -lt 32 ]; do echo "first-$i"; i=$((i+1)); done
await_file "{root}/stdout-seen"
echo warning-one >&2
await_file "{root}/next"
echo second-batch
await_file "{root}/finish"
echo done-building
''')
    run('git', '-C', raw, 'init', '-q', '-b', 'main')
    run('git', '-C', raw, 'add', '.')
    run('git', '-C', raw, '-c', 'user.name=test', '-c', 'user.email=test@example.com', 'commit', '-qm', 'initial')
    build = "sh staged.sh && printf '%s' '" + "构建" * 40 + " reviewed-tail' >/dev/null"
    config = (f'schema=1\n[plugins.alpha]\nsource="path:{plugin}"\nadapter="native"\n'
              f'[plugins.beta]\nsource="git:{raw}"\nadapter="lua-file"\nentry="init.lua"\n'
              f'build={json.dumps(build, ensure_ascii=False)}\n')
    cfg.write_text(config)
    sync('--no-reload')
    init.write_text(f'assert(dofile("{data}/loader.lua").load(nil, {{strict=true}}))\n')
    run('rex', '--autostart=false', 'config', 'check', init)
    try:
        start()
        session = json.loads(rex('new', 'Lifecycle', '--json'))
        sid = session['session_id']
        initial = json.loads(rex('session', 'inspect', sid, '--json'))
        origin_window = initial['active_window_id']
        origin_block = next(w['focused_block_id'] for w in initial['windows'] if w['window_id'] == origin_window)
        other_window = json.loads(rex('window', 'new', '-s', sid, 'Other', '--json'))['window_id']
        creators = json.loads(rex('block', 'types', '--json'))['creators']
        assert 'com.example.sample' in [f['flavor'] for c in creators for f in c['flavors']]
        manager = open_manager(from_inactive_window=True)
        assert json.loads(rex('block', 'inspect', manager, '--json'))['block']['flavor'] == 'com.rexipe.manager'
        resize(120, 24)
        first = screen('Details   alpha')
        assert 'com.example.sample' in first
        assert 's Sync config' in first and 'o Check updates' in first and 'U Update all' in first
        key('tab')
        screen('Focus list')
        key('j')
        screen('Details   alpha')
        key('tab')
        screen('Focus details')
        key('j')
        assert 'sh staged.sh' in screen('Details   beta')
        resize(72, 16)
        assert '│' not in screen('>     beta')
        key('enter')
        screen('sh staged.sh')
        key('esc')
        resize(120, 24)
        screen('Details   beta')
        verify_build_log()
        key('k')
        resize(88, 21)
        screen('>     alpha')
        key('enter')
        screen('Location')
        key('shift+/')
        screen('> e  Disable')
        key('down')
        unavailable = screen('> u  Update plugin')
        assert 'Local directory' in unavailable and 'Enter Run' not in unavailable
        key('enter')
        screen('Local directory')
        key('esc')
        screen('Location')
        key('esc')
        key('/')
        screen('Enter Apply')
        for char in 'beta':
            key(char)
        key('enter')
        assert 'alpha' not in screen('>     beta')
        key('esc')
        key('up')
        key('space')
        key('down')
        key('space')
        key('x')
        screen('Remove 2')
        screen('y Confirm')
        key('n')
        assert cfg.read_text() == config
        key('esc')
        key('up')
        key('d')
        screen('No issues found')
        cfg.write_text(config + '[plugins.extra]\nsource="path:/no-such-rexipe-example"\nadapter="lua-file"\nentry="init.lua"\n')
        key('d')
        screen('not installed')
        cfg.write_text(config)
        key('o')
        screen('No updates')
        upload = root / 'delay-upload'
        upload.write_text(f'#!/bin/sh\necho $$ > "{root}/upload.pid"\nexec sleep 10\n')
        upload.chmod(0o700)
        repo = data / 'store' / 'beta'
        run('git', '-C', repo, 'config', 'remote.origin.uploadpack', upload)
        key('o')
        screen('fetch', busy=True)
        deadline = time.monotonic() + 4
        while not (root / 'upload.pid').exists():
            if time.monotonic() > deadline:
                raise AssertionError('Git did not start the local upload process')
            time.sleep(0.05)
        pid = int((root / 'upload.pid').read_text())
        key('c')
        screen('Cancelled')
        wait_for_child(False)
        assert str(pid) not in run('ps', '-axo', 'pid').split()
        run('git', '-C', repo, 'config', '--unset', 'remote.origin.uploadpack')
        key('r')
        screen('installed')
        with (data / '.lock').open('rb') as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            key('o')
            wait_for_child(True)
            key('j')
            screen('>     beta', busy=True)
            rex('config', 'reload')
            assert pending()
            key('c')
            screen('Cancelled')
            wait_for_child(False)
            key('o')
            wait_for_child(True)
            rex('block', 'close', manager)
            wait_for_child(False)
        manager = open_manager()
        key('r')
        screen('>     alpha')
        key('enter')
        screen('Location')
        key('shift+/')
        screen('> e  Disable')
        key('enter')
        screen('Disable alpha')
        screen('y Confirm')
        key('y')
        screen('disabled')
        assert 'enabled = false' in cfg.read_text()
        key('e')
        screen('Enable alpha')
        screen('y Confirm')
        key('y')
        screen('enable complete')
        key('l')
        screen('rexipe enable alpha')
        key('esc')
        key('v')
        screen('No services')
        key('esc')
        key('f')
        screen('No matches')
        key('esc')
        screen('>     alpha')
        key('j')
        screen('>     beta')
        before = run('git', '-C', repo, 'rev-parse', 'HEAD').strip()
        (raw / 'init.lua').write_text('return {updated = true}\n')
        run('git', '-C', raw, 'add', 'init.lua')
        run('git', '-C', raw, '-c', 'user.name=test', '-c', 'user.email=test@example.com', 'commit', '-qm', 'update')
        after = run('git', '-C', raw, 'rev-parse', 'HEAD').strip()
        assert before != after
        key('shift+/')
        screen('> s  Sync config')
        key('enter')
        screen('Confirm  Sync plugins')
        screen('y Confirm')
        key('y')
        screen('sync complete')
        assert run('git', '-C', repo, 'rev-parse', 'HEAD').strip() == before
        key('o')
        screen('u Review selected')
        resize(48, 10)
        key('u')
        reviewed = review_pages('Confirm  Update beta')
        assert 'update' in reviewed, reviewed
        assert run('git', '-C', repo, 'rev-parse', 'HEAD').strip() == before
        resize(120, 24)
        screen('y Confirm')
        key('y')
        screen('update complete (1 updated)')
        assert run('git', '-C', repo, 'rev-parse', 'HEAD').strip() == after
        with (data / '.lock').open('rb') as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            key('o')
            wait_for_child(True)
            with (data / 'rexipe_manager.lua').open('a') as module:
                module.write('\n')
            rex('config', 'reload')
            wait_for_child(False)
        key('r')
        screen('>     beta')
        rex('server', 'stop')
        start()
        key('r')
        screen('>     beta')
        with (data / '.lock').open('rb') as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            key('p')
            screen('Pin beta')
            screen('y Confirm')
            key('y')
            screen('Writing', busy=True)
            deadline = time.monotonic() + 5
            while not any(str(cfg) in cmd and '--json-events pin beta' in cmd and '--manager-write' not in cmd
                          for cmd in run('ps', '-axo', 'command').splitlines()):
                if time.monotonic() > deadline:
                    raise AssertionError('write did not start')
                time.sleep(0.05)
            rex('block', 'close', manager)
        deadline = time.monotonic() + 5
        while ('pin = true' not in cfg.read_text()
               or any(str(cfg) in cmd and '--json-events pin beta' in cmd
                      for cmd in run('ps', '-axo', 'command').splitlines())):
            if time.monotonic() > deadline:
                raise AssertionError('closing manager interrupted write')
            time.sleep(0.05)
        manager = open_manager()
        resize(88, 21)
        screen('>     alpha')
        for _ in range(3):
            key('f')
        frame = screen('1/2 plugins · Pinned')
        assert '>     beta' in frame and 'q Close' in frame
        key('q')
        assert_closed()
        manager = open_manager()
        resize(88, 21)
        screen('>     alpha')
        key('enter')
        screen('Location')
        key('esc')
        screen('>     alpha')
        key('esc')
        assert_closed()
        added = root / 'added'
        added.mkdir()
        (added / 'init.lua').write_text('return {}\n')
        (added / 'rexipe.toml').write_text('schema=1\nname="added"\n[lua]\nentry="init.lua"\n')
        manager = open_manager()
        resize(120, 24)
        screen('>     alpha')
        before = cfg.read_text()
        assert json.loads(rex('block', 'call', '-b', manager, 'add',
                              json.dumps({'source': f'path:{added}'})))['queued']
        screen('Add added')
        key('n')
        screen('Cancelled')
        assert cfg.read_text() == before
        assert json.loads(rex('block', 'call', '-b', manager, 'add',
                              json.dumps({'source': f'path:{added}'})))['queued']
        screen('y Confirm')
        key('y')
        screen('added path:')
        written = cfg.read_text()
        assert 'adapter = "native"' in written, written
        key('q')
        assert_closed()
        init.write_text(f'local ui = dofile("{data}/ui.lua")\n'
                        f'ui.register(dofile("{data}/manifest.lua").runtime)\n')
        rex('config', 'reload')
        manager = open_manager(from_inactive_window=True)
        assert json.loads(rex('block', 'inspect', manager, '--json'))['block']['flavor'] == 'com.superlogical.terminal.shell'
        resize(88, 21)
        screen('>     added')
        key('down')
        screen('>     alpha')
        for _ in range(3):
            key('f')
        frame = screen('1/3 plugins · Pinned')
        assert '>     beta' in frame and 'q Close' in frame
        key('q')
        assert_closed()
        print('PASS native manager, invoking window, selection, search, details, multi-select, diagnostics, action menu, sync, update, toggle, activity, cancellation, close during write, reload, restart, add cancel and confirm, anchored fallback')
    finally:
        rex('server', 'stop')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='rexipe-', dir='/tmp') as sandbox:
        exercise(Path(sandbox), Path(sys.argv[1]).resolve())
