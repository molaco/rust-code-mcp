#!/usr/bin/env python3
"""Check refactor lifecycle logs through a private daemon and client relay.

Use an empty --scratch under the session's scratch directory. The chosen
binary is copied there; the installed binary and live daemons are untouched.
Logs and results remain in --scratch for inspection; only our processes stop.
"""

import argparse
import json
import os
from pathlib import Path
import queue
import re
import shutil
import subprocess
import threading
import time


def stop(process):
    if process is not None and process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', type=Path, required=True)
    parser.add_argument('--scratch', type=Path, required=True)
    args = parser.parse_args()
    scratch = args.scratch.resolve()
    scratch.mkdir(parents=True, exist_ok=False)
    binary = scratch / 'rust-code-mcp'
    shutil.copy2(args.binary, binary)
    sock = scratch / 'mcp.sock'
    root = scratch / 'fixture'
    marker = 'LOG_PATCH_SENTINEL'
    files = {
        'Cargo.toml': '[package]\nname="log_fixture"\nversion="0.1.0"\nedition="2021"\n[workspace]\n',
        'src/lib.rs': 'pub mod a;\npub mod b;\npub fn use_it() -> u32 { a::foo() }\n',
        'src/a.rs': f'/// {marker}\npub fn foo() -> u32 {{ 7 }}\n',
        'src/b.rs': '',
    }
    for name, text in files.items():
        path = root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
    env = dict(os.environ, RMC_BACKGROUND_SYNC='0', RMC_EP_CENSUS='0',
               CARGO_TARGET_DIR=str(scratch / 'fixture-target'),
               TMPDIR=str(scratch),
               XDG_CACHE_HOME=str(scratch / 'cache'), XDG_DATA_HOME=str(scratch / 'data'))
    env.pop('RMC_DAEMON', None)
    env.pop('RUST_LOG', None)  # Check the binary's default logging filter.
    daemon = relay = None
    results = {}
    with (scratch / 'daemon.log').open('w') as daemon_log, (scratch / 'relay.log').open('w') as relay_log:
        try:
            daemon = subprocess.Popen([binary, '--daemon', '--socket', sock, '--idle-secs', '0'],
                                      cwd=scratch, env=env, stdout=daemon_log, stderr=daemon_log)
            deadline = time.monotonic() + 30
            while not sock.exists():
                if daemon.poll() is not None or time.monotonic() > deadline:
                    raise RuntimeError('private daemon failed to start; see daemon.log')
                time.sleep(.05)
            relay = subprocess.Popen([binary, '--client', '--socket', sock], cwd=scratch, env=env,
                                     stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=relay_log, text=True)
            inbox = queue.Queue()

            def read():
                for line in relay.stdout:
                    inbox.put(json.loads(line))
                inbox.put(None)

            threading.Thread(target=read, daemon=True).start()

            def send(value):
                relay.stdin.write(json.dumps(value) + '\n')
                relay.stdin.flush()

            def rpc(serial, method, params):
                send({'jsonrpc': '2.0', 'id': serial, 'method': method, 'params': params})
                deadline = time.monotonic() + 90
                while True:
                    response = inbox.get(timeout=max(.01, deadline - time.monotonic()))
                    if response is None:
                        raise RuntimeError('relay closed before answering')
                    if response.get('id') == serial:
                        results[str(serial)] = response
                        return response

            def tool(serial, name='move_item', **arguments):
                return rpc(serial, 'tools/call', {'name': name, 'arguments': {'directory': str(root), **arguments}})

            def result(response):
                assert 'error' not in response, response
                assert not response['result'].get('isError'), response
                return json.loads(response['result']['content'][0]['text'])

            rpc(1, 'initialize', {'protocolVersion': '2024-11-05', 'capabilities': {},
                                 'clientInfo': {'name': 'refactor-log-probe', 'version': '1'}})
            send({'jsonrpc': '2.0', 'method': 'notifications/initialized'})
            arguments = dict(item='log_fixture::a::foo', destination='log_fixture::b', show_edits=True)
            preview = result(tool(2, **arguments))
            assert preview['written'] == []
            assert (root / 'src/a.rs').read_text() == files['src/a.rs']
            applied = result(tool(3, **arguments, apply=True))
            assert len(applied['written']) == len(preview['changed']) > 0
            assert marker in (root / 'src/b.rs').read_text()
            assert marker in json.dumps(preview), 'the response must actually carry patch text'
            refused = tool(4, item='log_fixture::a', destination='log_fixture::b', apply=True)
            assert 'Cannot move a module as an item' in refused['error']['message'], refused
            invalid = tool(5, destination='log_fixture::b', apply=True)
            assert 'failed to deserialize parameters' in invalid['error']['message'], invalid
            renamed = tool(6, 'rename_symbol', symbol_name='log_fixture::b::foo', new_name='bar')
            assert 'error' not in renamed, renamed
            result(tool(7, 'rename_crate', crate_name='log_fixture', new_name='renamed_fixture'))
            # Keep the cached stamps while changing full text. Checked apply
            # must reject its stale edit and expose typed error.data.
            for target in [root / 'src/b.rs', root / 'src/lib.rs']:
                stat = target.stat()
                target.write_text(target.read_text().replace('foo', 'zip'))
                os.utime(target, ns=(stat.st_atime_ns, stat.st_mtime_ns))
                assert target.stat().st_size == stat.st_size and target.stat().st_mtime_ns == stat.st_mtime_ns
            write_error = tool(8, item='log_fixture::b::foo', destination='log_fixture::a', apply=True)
            state = write_error['error']['data']['apply_state']
            assert state['disk_state'] == 'unchanged' and state['written'] == [], write_error
            assert state['analysis_state'] == 'invalidated', write_error
            checked = subprocess.run(['cargo', 'check', '--offline', '--manifest-path', root / 'Cargo.toml'],
                                     cwd=root, env=env, capture_output=True, text=True, timeout=90)
            assert checked.returncode == 0, checked.stderr
            (scratch / 'results.json').write_text(json.dumps(results, indent=2))
        finally:
            stop(relay)
            stop(daemon)

    daemon_text = (scratch / 'daemon.log').read_text()
    relay_text = (scratch / 'relay.log').read_text()
    for layer, text, phase in [('server', daemon_text, 'finish'), ('relay', relay_text, 'response_received')]:
        events = [line for line in text.splitlines() if 'rmc_server::refactor:' in line and f'layer="{layer}"' in line]
        assert len([line for line in events if 'phase="start"' in line]) == 7, events
        finished = [line for line in events if f'phase="{phase}"' in line]
        assert len(finished) == 7, events
        for serial, outcome, disk in [(2, 'success', 'not_written'), (3, 'success', 'written'),
                                      (4, 'analyzer_refused', 'not_written'), (5, 'invalid_params', 'not_written'),
                                      (8, 'write_error', 'unchanged')]:
            event = next(line for line in finished if f'request_id={serial} ' in line)
            assert f'outcome="{outcome}"' in event and f'disk_state="{disk}"' in event, event
        starts = {re.search(r' call=(\d+)', line).group(1) for line in events if 'phase="start"' in line}
        ends = {re.search(r' call=(\d+)', line).group(1) for line in finished}
        assert starts == ends and len(starts) == 7, events
    assert marker not in daemon_text + relay_text, 'patch text leaked into log'
    diagnostic = subprocess.run([binary, '--tool-latency', scratch / 'daemon.log'], env=env,
                                capture_output=True, text=True, timeout=30)
    assert diagnostic.returncode == 0, diagnostic.stdout + diagnostic.stderr
    assert 'unfinished: 0 tool call(s)' in diagnostic.stdout, diagnostic.stdout
    (scratch / 'latency.txt').write_text(diagnostic.stdout)
    print('OK: private socket; preview/apply/refusal/invalid parameters/typed write error; all three refactoring tools; '
          'correlated server/relay events; no patch text; fixture compiles; latency parser accepts log')


if __name__ == '__main__':
    main()
