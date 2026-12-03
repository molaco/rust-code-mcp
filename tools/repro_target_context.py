#!/usr/bin/env python3
"""Accept request-selected Cargo targets on fixtures and a private daemon.

--client-dir optionally exercises ra_mv.py and ra_crate_mv.py from their checkout.
The installed daemon, binary and workspace configuration are never changed.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

from repro_mover_reliability import Client, mover_result, write

HOST = 'x86_64-unknown-linux-gnu'
ARM = 'thumbv7em-none-eabihf'


def fixture(root):
    write(root, 'Cargo.toml', '[workspace]\nmembers=["base", "consumer"]\nresolver="2"\n')
    write(root, 'base/Cargo.toml', '[package]\nname="base"\nversion="0.1.0"\nedition="2021"\n[[bin]]\nname="tool_cli"\npath="src/main.rs"\n')
    write(root, 'base/src/lib.rs', '''#![no_std]
#[cfg_attr(target_os = "none", path = "embedded.rs")]
#[cfg_attr(not(target_os = "none"), path = "host.rs")]
pub mod source;
pub mod destination;
''')
    write(root, 'base/src/host.rs', 'pub fn host_only() -> u32 { 11 }\n')
    write(root, 'base/src/embedded.rs', 'pub fn embedded_only() -> u32 { 22 }\n')
    write(root, 'base/src/destination.rs', 'pub fn keep() {}\n')
    write(root, 'base/src/main.rs', '''#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]
#[cfg(not(target_os = "none"))]
mod source { pub struct BinOnly; }
#[cfg(not(target_os = "none"))]
mod sink { pub fn keep() {} }
#[cfg(not(target_os = "none"))]
fn main() { let _ = source::BinOnly; }
''')
    write(root, 'consumer/Cargo.toml', '[package]\nname="consumer"\nversion="0.1.0"\nedition="2021"\n[dependencies]\nbase={path="../base"}\n')
    write(root, 'consumer/src/lib.rs', '''#![no_std]
#[cfg(not(target_os = "none"))]
pub fn host() -> u32 { base::source::host_only() }
#[cfg(target_os = "none")]
pub fn embedded() -> u32 { base::source::embedded_only() }
''')


def tree(root):
    return {str(p.relative_to(root)): p.read_bytes().hex() for p in root.rglob('*')
            if p.is_file() and '.git' not in p.parts and 'target' not in p.parts}


def text_of(reply):
    assert 'error' not in reply, reply
    result = reply['result']
    assert not result.get('isError'), reply
    return ''.join(p.get('text', '') for p in result.get('content', []))


def refused(reply):
    assert 'error' in reply or reply.get('result', {}).get('isError'), reply


def run(command, root, env):
    done = subprocess.run([str(x) for x in command], cwd=root, env=env, text=True,
                          stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=180)
    assert done.returncode == 0, f'{command}: {done.returncode}\n{done.stdout}'
    return done.stdout


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', required=True, type=Path)
    parser.add_argument('--scratch', required=True, type=Path)
    parser.add_argument('--output', required=True, type=Path)
    parser.add_argument('--client-dir', type=Path)
    args = parser.parse_args()
    args.scratch.mkdir(parents=True, exist_ok=True)
    report = {}
    with tempfile.TemporaryDirectory(prefix='targets-', dir=args.scratch.resolve()) as temporary:
        scratch = Path(temporary)
        binary = scratch / 'rust-code-mcp'
        shutil.copy2(args.binary, binary)
        sock = scratch / 'mcp.sock'
        env = dict(os.environ, CARGO_TARGET_DIR=str(scratch / 'target'),
                   CARGO_BUILD_BUILD_DIR=str(scratch / 'build'), RMC_BACKGROUND_SYNC='0',
                   RMC_EP_CENSUS='0', RMC_EMBEDDING_PROFILE='local-cpu-small')
        env.pop('RMC_DAEMON', None)
        daemon = client = None
        try:
            with (scratch / 'daemon.log').open('w') as log:
                daemon = subprocess.Popen([binary, '--daemon', '--socket', sock, '--idle-secs', '0'],
                                          env=env, cwd=scratch, stdout=log, stderr=log)
                deadline = time.monotonic() + 45
                while not sock.exists():
                    assert daemon.poll() is None and time.monotonic() < deadline, (scratch / 'daemon.log').read_text()
                    time.sleep(.05)
                client = Client(sock)
                root = scratch / 'workspace'
                fixture(root)
                tools = client.request('tools/list', {})['result']['tools']
                selected = {'find_definition', 'find_references', 'rename_symbol', 'move_item', 'item_mv', 'rename_crate', 'mod_mv', 'file_mv'}
                assert selected <= {tool['name'] for tool in tools}
                for tool in tools:
                    if tool['name'] in selected:
                        assert 'target' in tool['inputSchema']['properties'], tool['name']
                report['tools'] = sorted(selected)

                def call(label, tool='move_item', **kw):
                    reply = client.tool(tool, root, **kw)
                    report[label] = reply
                    return reply

                def move(label, leaf, target=None, **kw):
                    return call(label, item=f'base::source::{leaf}', destination='base::destination',
                                show_edits=True, **({'target': target} if target else {}), **kw)

                def present(label, leaf, target=None, filename=None):
                    reply = call(label, 'find_definition', symbol_name=leaf, exact=True,
                                 **({'target': target} if target else {}))
                    text = text_of(reply)
                    assert (filename or leaf) in text and 'No definition' not in text, reply

                # Each view sees the appropriate cfg. Cross-target source text
                # in the VFS must not make an inactive item movable.
                mover_result(move('default_host_preview', 'host_only'))
                present('arm_definition', 'embedded_only', ARM, 'embedded.rs')
                mover_result(move('arm_preview', 'embedded_only', ARM))
                refused(move('arm_refuses_host', 'host_only', ARM, apply=True))
                refused(move('host_refuses_embedded', 'embedded_only', HOST, apply=True))
                mover_result(move('host_preview', 'host_only', HOST))
                for leaf, target in [('host_only', HOST), ('embedded_only', ARM)]:
                    references = text_of(call('references_before_' + target, 'find_references', symbol_name='base::source::' + leaf, exact=True, target=target))
                    assert 'consumer/src/lib.rs' in references, references
                text_of(call('arm_rename_preview', 'rename_symbol', symbol_name='embedded_only', new_name='preview_only', target=ARM))
                before = tree(root)
                refused(move('unknown_refused', 'host_only', 'not-a-real-target', apply=True))
                assert tree(root) == before, 'unknown target wrote files'
                config = root / '.cargo/config.toml'
                write(root, '.cargo/config.toml', f'[build]\ntarget="{ARM}"\n')
                mover_result(move('default_now_arm', 'embedded_only'))
                present('default_now_arm_definition', 'embedded_only', filename='embedded.rs')
                mover_result(move('explicit_host_survives_config', 'host_only', HOST))
                config.write_text(f'[build]\ntarget="{HOST}"\n')
                mover_result(move('default_now_host', 'host_only'))
                mover_result(move('explicit_arm_survives_reload', 'embedded_only', ARM))
                status = client.request('tools/call', {'name': 'runtime_status', 'arguments': {}})
                report['three_contexts'] = status
                contexts = json.loads(text_of(status))['semantic']['projects']
                assert {p['target'] for p in contexts if p['path'] == str(root)} == {None, HOST, ARM}, contexts
                # Hypergraph labels are not Rust source paths accepted by RA.
                for label in ('base[lib]::source::host_only', 'tool_cli[bin]::source::BinOnly'):
                    refused(call('qualified_' + label, item=label, destination='base::destination', target=HOST, apply=True))
                before = tree(root)
                host_edit = mover_result(move('final_host_preview', 'host_only', HOST))
                arm_edit = mover_result(move('final_arm_preview', 'embedded_only', ARM))
                assert tree(root) == before, 'preview wrote files'
                for result, expected, absent in ((host_edit, 'host.rs', 'embedded.rs'), (arm_edit, 'embedded.rs', 'host.rs')):
                    names = [Path(c['path']).name for c in result['changed']]
                    assert expected in names and absent not in names, names
                if args.client_dir:
                    # This wrapper pins the normal stdio client to our socket.
                    relay = scratch / 'relay'
                    relay.write_text(f'#!{sys.executable}\nimport os\nos.execv({str(binary)!r}, [{str(binary)!r}, "--client", "--socket", {str(sock)!r}])\n')
                    relay.chmod(0o700)
                    env['RMC_BIN'] = str(relay)
                    for leaf, target in [('host_only', HOST), ('embedded_only', ARM)]:
                        preview = json.loads(run([sys.executable, args.client_dir / 'mcp_move.py', 'item_mv',
                            f'base::source::{leaf}', 'base::destination', '--root', root, '--target', target], root, env))
                        assert preview == (host_edit if target == HOST else arm_edit)
                        report['transfer_cli_preview_' + target] = preview
                    assert tree(root) == before, 'CLI target preview wrote sources'
                    # Concurrent callers target the same destination file;
                    # the common workspace writer lock must preserve both.
                    with ThreadPoolExecutor(max_workers=2) as pool:
                        moves = {target: pool.submit(run, [sys.executable, args.client_dir / 'ra_mv.py',
                            f'base::source::{leaf}', 'base::destination', '--root', root, '--target', target], root, env)
                            for leaf, target in [('embedded_only', ARM), ('host_only', HOST)]}
                        for target, done in moves.items():
                            report['client_move_' + target] = done.result()
                else:
                    mover_result(move('arm_apply', 'embedded_only', ARM, apply=True))
                    mover_result(move('host_apply', 'host_only', HOST, apply=True))
                assert config.read_text() == f'[build]\ntarget="{HOST}"\n', 'request changed Cargo config'
                assert not (root / 'base/src/embedded.rs').read_text().strip()
                assert not (root / 'base/src/host.rs').read_text().strip()
                present('host_after_both_writes', 'host_only', HOST, 'destination.rs')
                present('arm_after_both_writes', 'embedded_only', ARM, 'destination.rs')
                for leaf, target in [('host_only', HOST), ('embedded_only', ARM)]:
                    references = text_of(call('references_after_' + target, 'find_references', symbol_name='base::destination::' + leaf, exact=True, target=target))
                    assert 'consumer/src/lib.rs' in references, references
                # Distinct lib/bin target names use normal Rust paths.
                bin_args = dict(item='tool_cli::source::BinOnly', destination='tool_cli::sink', target=HOST, show_edits=True)
                mover_result(call('bin_preview', **bin_args))
                mover_result(call('bin_apply', **bin_args, apply=True))
                for target in (HOST, ARM):
                    report['compile_' + target] = run(['cargo', 'check', '--offline', '-q', '-p', 'base', '-p', 'consumer', '--lib', '--target', target], root, env)
                report['compile_bin'] = run(['cargo', 'check', '--offline', '-q', '-p', 'base', '--bin', 'tool_cli', '--target', HOST], root, env)
                if args.client_dir:
                    before = tree(root)
                    report['client_crate_preview'] = run([sys.executable, args.client_dir / 'ra_crate_mv.py', 'base', 'renamed', '--root', root, '--target', ARM, '--dry-run'], root, env)
                    assert tree(root) == before, 'crate preview wrote files'
                    report['client_crate_apply'] = run([sys.executable, args.client_dir / 'ra_crate_mv.py', 'base', 'renamed', '--root', root, '--target', ARM], root, env)
                    for target in (HOST, ARM):
                        report['compile_renamed_' + target] = run(['cargo', 'check', '--offline', '-q', '-p', 'renamed', '-p', 'consumer', '--lib', '--target', target], root, env)
                print('OK: default/config reload, host/embedded, no_std, unknown target, preview/apply, lib/bin, clients', flush=True)
        finally:
            if client is not None:
                client.close()
            if daemon is not None:
                daemon.terminate()
                try:
                    daemon.wait(timeout=15)
                except subprocess.TimeoutExpired:
                    daemon.kill()
                    daemon.wait()
            report['daemon_log'] = (scratch / 'daemon.log').read_text() if (scratch / 'daemon.log').exists() else ''
            args.output.write_text(json.dumps(report, indent=2))


if __name__ == '__main__':
    main()
