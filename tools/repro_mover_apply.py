#!/usr/bin/env python3
"""Check mover writing on disposable workspaces and a private daemon/socket.

Failure injection and exact equal-stamp refresh are covered by semantic::mover
unit tests. This probe checks real MCP serialization, next queries, parallel
applies, recovery in cached target contexts and an unread apply response. It
matches server outcomes and write counts to client replies and filesystem
checks. It never replaces the installed binary.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import time

from repro_mover_reliability import Client, mover_result, write


def fixture(root):
    write(root, 'Cargo.toml', '[package]\nname="fixture"\nversion="0.1.0"\nedition="2021"\n[workspace]\n')
    write(root, 'src/lib.rs', '''pub mod source;
pub mod destination;
pub mod other;
pub fn call() -> u32 { source::foo() + source::bar() }
#[test]
fn answer() { assert_eq!(call(), 15); }
''')
    write(root, 'src/source.rs', 'pub fn foo() -> u32 { 7 }\npub fn bar() -> u32 { 8 }\n')
    write(root, 'src/destination.rs', '')
    write(root, 'src/other.rs', '')


def sources(root):
    return {str(p.relative_to(root)): p.read_text() for p in root.rglob('*.rs')}


def refused(reply):
    return 'error' in reply or reply.get('result', {}).get('isError', False)


def move(client, root, name):
    return client.tool('move_item', root, item=f'fixture::source::{name}',
                       destination='fixture::destination', apply=True, show_edits=True)


def check_log(log, replies, unread_id):
    """Match each response to one complete server call, including write counts.

    Probe clients use disjoint request IDs to locate events. Connection/call
    identity must still match between start and finish; IDs alone are not a
    production correlation key.
    """
    events = [line for line in log.splitlines()
              if 'rmc_server::refactor:' in line and 'layer="server"' in line]
    # Closing the unread connection may race with synchronization. A recorded
    # cancellation is compatible with the writer subsequently finishing.
    for line in events:
        assert any(f'phase="{phase}"' in line for phase in ('start', 'finish', 'cancel_observed')), line
    events = [line for line in events if 'phase="cancel_observed"' not in line]
    expected = {reply['id']: reply for reply in replies}
    assert len(expected) == len(replies) and unread_id not in expected
    assert len(events) == 2 * (len(expected) + 1), events
    for request_id in [*expected, unread_id]:
        pair = [line for line in events if f' request_id={request_id} ' in line]
        assert len(pair) == 2, pair
        start = next(line for line in pair if 'phase="start"' in line)
        finish = next(line for line in pair if 'phase="finish"' in line)
        for field in ('connection', 'call'):
            pattern = rf' {field}=(\d+) '
            assert re.search(pattern, start).group(1) == re.search(pattern, finish).group(1), pair
        if request_id == unread_id:
            # Only server completion is known: the client never read a reply.
            assert 'outcome="success"' in finish and 'disk_state="written"' in finish, finish
            assert 'written_files=Some(3)' in finish, finish
            continue
        reply = expected[request_id]
        if 'error' not in reply:
            result = mover_result(reply)
            count = len(result['written'])
            disk = 'written' if count else 'not_written'
            assert 'outcome="success"' in finish and f'disk_state="{disk}"' in finish, finish
            assert f'written_files=Some({count})' in finish, finish
            if count:
                assert set(result['written']) == {entry['path'] for entry in result['changed']}, result
        elif state := reply['error'].get('data', {}).get('apply_state'):
            assert 'outcome="write_error"' in finish, finish
            assert f'disk_state="{state["disk_state"]}"' in finish, finish
            assert f'analysis_state=Some("{state["analysis_state"]}")' in finish, finish
            for field, key in [('written_files', 'written'), ('restored_files', 'restored'), ('uncertain_files', 'uncertain')]:
                assert f'{field}=Some({len(state[key])})' in finish, finish
        else:
            assert 'outcome="analyzer_refused"' in finish and 'disk_state="not_written"' in finish, finish
        if 'error' in reply:
            assert f'error_code=Some({reply["error"]["code"]})' in finish, finish


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', type=Path, required=True)
    parser.add_argument('--scratch', type=Path, required=True)
    parser.add_argument('--output', type=Path, required=True)
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    host = next(line.removeprefix('host: ') for line in
                subprocess.check_output(['rustc', '-vV'], text=True).splitlines() if line.startswith('host: '))
    args.scratch.mkdir(parents=True, exist_ok=True)
    report = {}
    with tempfile.TemporaryDirectory(prefix='apply-', dir=args.scratch.resolve()) as temporary:
        scratch = Path(temporary)
        sock = scratch / 'mcp.sock'
        env = dict(os.environ, RMC_BACKGROUND_SYNC='0', RMC_EP_CENSUS='0',
                   CARGO_TARGET_DIR=str(scratch / 'target'), TMPDIR=str(scratch),
                   CARGO_BUILD_BUILD_DIR=str(scratch / 'build'),
                   XDG_CACHE_HOME=str(scratch / 'cache'), XDG_DATA_HOME=str(scratch / 'data'))
        env.pop('RMC_DAEMON', None)
        env.pop('RUST_LOG', None)
        clients = []
        daemon = None
        try:
            with (scratch / 'daemon.log').open('w') as log:
                daemon = subprocess.Popen([str(binary), '--daemon', '--socket', str(sock), '--idle-secs', '0'],
                                          cwd=scratch, env=env, stdout=log, stderr=log)
                deadline = time.monotonic() + 30
                while not sock.exists():
                    if daemon.poll() is not None or time.monotonic() >= deadline:
                        raise RuntimeError('private daemon did not start')
                    time.sleep(0.05)
                def connect():
                    client = Client(sock)
                    clients.append(client)
                    client.serial += len(clients) * 1000
                    return client
                client, other = connect(), connect()

                root = scratch / 'parallel'
                fixture(root)
                with ThreadPoolExecutor(max_workers=2) as pool:
                    futures = [pool.submit(move, c, root, name) for c, name in [(client, 'foo'), (other, 'bar')]]
                    report['parallel'] = [f.result() for f in futures]
                assert all(mover_result(reply)['written'] for reply in report['parallel'])
                text = (root / 'src/destination.rs').read_text()
                assert text.count('fn foo') == text.count('fn bar') == 1, text
                report['next_definition'] = client.tool('find_definition', root, symbol_name='foo', exact=True)
                assert 'destination.rs' in json.dumps(report['next_definition'])
                before = sources(root)
                report['replay'] = move(client, root, 'foo')
                assert refused(report['replay']) and sources(root) == before

                stale = scratch / 'same_stamps'
                fixture(stale)
                client.tool('find_definition', stale, symbol_name='foo', exact=True)
                report['other_target_before'] = other.tool('find_definition', stale,
                    symbol_name='foo', exact=True, target=host)
                assert 'source.rs' in json.dumps(report['other_target_before'])
                for path in [stale / 'src/source.rs', stale / 'src/lib.rs']:
                    stat = path.stat()
                    path.write_text(path.read_text().replace('foo', 'zip'))
                    os.utime(path, ns=(stat.st_atime_ns, stat.st_mtime_ns))
                    assert path.stat().st_size == stat.st_size and path.stat().st_mtime_ns == stat.st_mtime_ns
                before = sources(stale)
                report['stale_apply'] = move(client, stale, 'foo')
                assert refused(report['stale_apply']) and sources(stale) == before
                state = report['stale_apply']['error']['data']['apply_state']
                assert state['disk_state'] == 'unchanged' and state['written'] == [], state
                assert state['analysis_state'] == 'invalidated' and state['retry_safe'] is False, state
                report['after_stale'] = client.tool('find_definition', stale, symbol_name='zip', exact=True)
                assert 'source.rs' in json.dumps(report['after_stale'])
                report['other_target_after_stale'] = other.tool('find_definition', stale,
                    symbol_name='zip', exact=True, target=host)
                assert 'source.rs' in json.dumps(report['other_target_after_stale'])
                report['fresh_preview'] = client.tool('move_item', stale, item='fixture::source::zip',
                    destination='fixture::destination', show_edits=True)
                assert mover_result(report['fresh_preview'])['written'] == [] and sources(stale) == before
                report['fresh_apply'] = move(client, stale, 'zip')
                fresh = mover_result(report['fresh_apply'])
                assert fresh['written'] and fresh['changed'] == mover_result(report['fresh_preview'])['changed']
                report['recovered_definition'] = client.tool('find_definition', stale, symbol_name='zip', exact=True)
                assert 'destination.rs' in json.dumps(report['recovered_definition'])
                report['other_target_after_apply'] = other.tool('find_definition', stale,
                    symbol_name='zip', exact=True, target=host)
                assert 'destination.rs' in json.dumps(report['other_target_after_apply'])
                report['recovered_references'] = client.tool('find_references', stale,
                    symbol_name='fixture::destination::zip', exact=True)
                assert 'src/lib.rs' in json.dumps(report['recovered_references']), report['recovered_references']
                report['recovered_next_apply'] = move(client, stale, 'bar')
                assert mover_result(report['recovered_next_apply'])['written']
                destination = (stale / 'src/destination.rs').read_text()
                assert destination.count('fn zip') == destination.count('fn bar') == 1, destination

                lost = scratch / 'unread_response'
                fixture(lost)
                client.tool('find_definition', lost, symbol_name='foo', exact=True)
                unread = connect()
                unread.send({'jsonrpc': '2.0', 'id': 999, 'method': 'tools/call', 'params': {
                    'name': 'move_item', 'arguments': {'directory': str(lost),
                        'item': 'fixture::source::foo', 'destination': 'fixture::destination', 'apply': True}}})
                deadline = time.monotonic() + 30
                while ('fn foo' not in (lost / 'src/destination.rs').read_text()
                       or 'fn foo' in (lost / 'src/source.rs').read_text()
                       or 'destination::foo' not in (lost / 'src/lib.rs').read_text()):
                    if time.monotonic() >= deadline:
                        raise TimeoutError('apply did not publish before losing its response')
                    time.sleep(0.01)
                # The response is deliberately never read. The disk and a new
                # query, not a successful RPC, are the oracle of what happened.
                unread.close()
                clients.remove(unread)
                report['unread_next_definition'] = client.tool('find_definition', lost, symbol_name='foo', exact=True)
                assert 'destination.rs' in json.dumps(report['unread_next_definition'])
                before = sources(lost)
                report['unread_manual_replay'] = move(client, lost, 'foo')
                assert refused(report['unread_manual_replay']) and sources(lost) == before

                for root in [root, stale, lost]:
                    result = subprocess.run(['cargo', 'test', '-p', 'fixture', '--lib'], cwd=root, env=env,
                                            text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=120)
                    report[root.name + '_compile'] = {'code': result.returncode, 'output': result.stdout}
                    assert result.returncode == 0, result.stdout
                    assert not list(root.rglob('.rmc-mover-*')), 'staging files leaked'
                print('parallel, equal stamps, unread response, next queries and compilation: ok', flush=True)
        finally:
            for client in clients:
                client.close()
            if daemon is not None:
                daemon.terminate()
                try:
                    daemon.wait(timeout=15)
                except subprocess.TimeoutExpired:
                    daemon.kill()
                    daemon.wait()
            report['daemon_log'] = (scratch / 'daemon.log').read_text() if (scratch / 'daemon.log').exists() else ''
            args.output.parent.mkdir(parents=True, exist_ok=True)
            args.output.write_text(json.dumps(report, indent=2, ensure_ascii=False) + '\n')
        check_log(report['daemon_log'], report['parallel'] + [report[name] for name in
            ('replay', 'stale_apply', 'fresh_preview', 'fresh_apply', 'recovered_next_apply', 'unread_manual_replay')], 999)
        print('server start/finish, outcomes, disk/analysis state and written counts match MCP replies: ok', flush=True)


if __name__ == '__main__':
    main()
