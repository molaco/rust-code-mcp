#!/usr/bin/env python3
"""Probe mover coverage on disposable Cargo fixtures and a private daemon.

Run inside the project's nix dev shell (or with local Cargo when that shell is
unavailable, as documented in docs/GRAPH_TRUTH_CORPUS.md). --scratch is a session directory
on disk, not /tmp. The binary is copied before starting it; the shared socket,
binary and workspaces are never modified. JSON output includes full MCP replies
and compiler diagnostics, including expected failures. This is a triage probe,
not a test which blesses the currently observed semantic failures.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import tempfile
import time


def write(root, name, text):
    path = root / name
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)


def references(root, proc_macros=False, target_only=False):
    members = ['base', 'consumer'] + (['macros'] if proc_macros else [])
    write(root, 'Cargo.toml', '[workspace]\nresolver = "2"\nmembers = ' + json.dumps(members) + '\n')
    write(root, 'base/Cargo.toml', '[package]\nname = "base"\nversion = "0.1.0"\nedition = "2021"\n')
    write(root, 'base/src/lib.rs', '''pub mod source;
pub mod destination;
pub use source::foo as exported;
#[cfg(test)]
mod tests {
    #[test]
    fn direct() { assert_eq!(crate::source::foo(), 7); }
}
''')
    write(root, 'base/src/source.rs', 'pub fn foo() -> u32 { 7 }\npub fn bar() -> u32 { 8 }\n')
    write(root, 'base/src/destination.rs', '')
    deps = 'base = { path = "../base" }\n'
    if proc_macros:
        deps += 'macros = { path = "../macros" }\n'
        write(root, 'macros/Cargo.toml', '[package]\nname = "macros"\nversion = "0.1.0"\nedition = "2021"\n[lib]\nproc-macro = true\n')
        write(root, 'macros/src/lib.rs', '''extern crate proc_macro;
use proc_macro::TokenStream;
#[proc_macro]
pub fn identity(input: TokenStream) -> TokenStream { input }
#[proc_macro_attribute]
pub fn passthrough(_: TokenStream, input: TokenStream) -> TokenStream { input }
''')
    write(root, 'consumer/Cargo.toml', '''[package]
name = "consumer"
version = "0.1.0"
edition = "2021"
[features]
extra = []
[[example]]
name = "sample"
required-features = ["extra"]
[dependencies]
''' + deps)
    body = '''pub use base::exported as again;
use base::source::*;
macro_rules! invoke { ($path:path) => { $path() }; }
macro_rules! fixed { () => { base::source::foo() }; }
pub fn paths() -> u32 {
    base::source::foo() + foo() + again() + invoke!(base::source::foo) + fixed!()
}
'''
    if proc_macros:
        body += '''pub fn function_macro() -> u32 { macros::identity!(base::source::foo()) }
#[macros::passthrough]
pub fn attribute_macro() -> u32 { base::source::foo() }
'''
    write(root, 'consumer/src/lib.rs', body)
    write(root, 'consumer/src/main.rs', 'fn main() { assert_eq!(base::source::foo(), 7); }\n')
    write(root, 'consumer/tests/paths.rs', '#[test]\nfn paths() { assert_eq!(base::source::foo(), 7); assert_eq!(consumer::paths(), 35); }\n')
    write(root, 'consumer/examples/sample.rs', 'fn main() { assert_eq!(base::source::foo(), 7); }\n')
    if target_only:
        write(root, 'base/src/lib.rs', 'pub mod source;\npub mod destination;\npub use source::foo as exported;\n')
        write(root, 'consumer/src/lib.rs', 'pub fn paths() -> u32 { base::exported() * 5 }\n')


def targets(root):
    write(root, 'Cargo.toml', '[package]\nname = "dual"\nversion = "0.1.0"\nedition = "2021"\n[workspace]\n')
    write(root, 'src/lib.rs', '#![no_std]\npub fn library() -> u32 { 7 }\n')
    write(root, 'src/main.rs', '''#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]
#[cfg(not(target_os = "none"))]
mod source { pub struct HostOnly; }
#[cfg(not(target_os = "none"))]
mod destination {}
#[cfg(not(target_os = "none"))]
fn main() { let _ = source::HostOnly; }
''')
    write(root, '.cargo/config.toml', '[build]\ntarget = "thumbv7em-none-eabihf"\n')


class Client:
    def __init__(self, path):
        self.socket = socket.socket(socket.AF_UNIX)
        self.socket.settimeout(120)
        self.socket.connect(str(path))
        self.stream = self.socket.makefile('rw')
        self.serial = 0
        self.request('initialize', {'protocolVersion': '2025-06-18', 'capabilities': {},
                                   'clientInfo': {'name': 'mover-reliability', 'version': '1'}})
        self.send({'jsonrpc': '2.0', 'method': 'notifications/initialized'})

    def send(self, value):
        self.stream.write(json.dumps(value) + '\n')
        self.stream.flush()

    def request(self, method, params):
        self.serial += 1
        self.send({'jsonrpc': '2.0', 'id': self.serial, 'method': method, 'params': params})
        deadline = time.monotonic() + 120
        while True:
            self.socket.settimeout(max(0.001, deadline - time.monotonic()))
            if time.monotonic() >= deadline:
                raise TimeoutError(f'{method}: no response within 120 seconds')
            line = self.stream.readline()
            if not line:
                raise RuntimeError('private daemon closed the connection')
            message = json.loads(line)
            if message.get('id') == self.serial:
                return message

    def tool(self, name, root, **arguments):
        return self.request('tools/call', {'name': name, 'arguments': {'directory': str(root), **arguments}})

    def close(self):
        self.stream.close()
        self.socket.close()


def compile_fixture(root, env, *arguments):
    result = subprocess.run(['cargo', *arguments], cwd=root, env=env, text=True,
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=120)
    return {'code': result.returncode, 'output': result.stdout}


def mover_result(response):
    if 'error' in response or response['result'].get('isError'):
        raise RuntimeError(f'mover unexpectedly refused the probe: {response}')
    return json.loads(''.join(part.get('text', '') for part in response['result']['content']))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', type=Path, required=True)
    parser.add_argument('--scratch', type=Path, required=True)
    parser.add_argument('--output', type=Path, required=True)
    parser.add_argument('--cases', nargs='+', choices=['references', 'proc_macros', 'target_references', 'private_fields', 'rename_crate', 'rename_declarative', 'targets'],
                        default=['references', 'proc_macros', 'target_references', 'private_fields', 'rename_crate', 'rename_declarative', 'targets'])
    parser.add_argument('--assert-fixed', action='store_true', help='Fail on semantic regressions; require opaque proc-macro refusal before writing')
    args = parser.parse_args()
    args.scratch.mkdir(parents=True, exist_ok=True)
    report = {'cases': {}}
    with tempfile.TemporaryDirectory(prefix='probe-', dir=args.scratch.resolve()) as temporary:
        scratch = Path(temporary)
        binary = scratch / 'rust-code-mcp'
        shutil.copy2(args.binary, binary)
        report['binary_sha256'] = hashlib.sha256(binary.read_bytes()).hexdigest()
        sock = scratch / 'mcp.sock'
        env = dict(os.environ, RMC_BACKGROUND_SYNC='0', RMC_EP_CENSUS='0',
                   CARGO_TARGET_DIR=str(scratch / 'target'))
        env.pop('RMC_DAEMON', None)
        daemon = None
        client = None
        try:
            with (scratch / 'stderr.log').open('w') as stderr:
                daemon = subprocess.Popen([str(binary), '--daemon', '--socket', str(sock), '--idle-secs', '0'],
                                          cwd=scratch, env=env, stdout=stderr, stderr=stderr)
                deadline = time.monotonic() + 30
                while not sock.exists():
                    if daemon.poll() is not None or time.monotonic() > deadline:
                        raise RuntimeError('private daemon did not start')
                    time.sleep(0.05)
                client = Client(sock)
                for case in args.cases:
                    if case == 'targets':
                        continue
                    root = scratch / case
                    references(root, case in ['proc_macros', 'rename_crate'], case in ['target_references', 'private_fields'])
                    if case == 'private_fields':
                        write(root, 'base/src/source.rs', '''pub mod child;
struct Sample { value: u32 }
impl Sample { fn get(&self) -> u32 { self.value } }
pub fn foo() -> u32 { Sample { value: 7 }.get() }
pub fn bar() -> u32 { 8 }
''')
                        write(root, 'base/src/source/child.rs', '')
                    result = report['cases'][case] = {}
                    command = ('test', '-p', 'base', '-p', 'consumer', '--all-targets', '--all-features')
                    result['before'] = compile_fixture(root, env, *command)
                    if result['before']['code']:
                        raise RuntimeError(f'{case}: baseline does not compile')
                    symbol = 'Sample' if case == 'private_fields' else 'foo'
                    result['definition'] = client.tool('find_definition', root, symbol_name=symbol, exact=True)
                    result['references'] = client.tool('find_references', root, symbol_name=symbol, exact=True)
                    if case in ['rename_crate', 'rename_declarative']:
                        operation = 'rename_crate'
                        arguments = {'crate_name': 'base', 'new_name': 'renamed_base', 'show_edits': True}
                    else:
                        operation = 'move_item'
                        arguments = {'item': 'base::source::foo', 'destination': 'base::destination', 'show_edits': True}
                        if case == 'private_fields':
                            arguments.update(item='base::source::Sample', destination='base::source::child')
                    before = {str(p): p.read_bytes() for p in root.rglob('*.rs')}
                    result['preview'] = client.tool(operation, root, **arguments)
                    assert all(p.read_bytes() == before[str(p)] for p in root.rglob('*.rs')), 'preview wrote a file'
                    result['apply'] = client.tool(operation, root, **arguments, apply=True)
                    if args.assert_fixed and case in ['proc_macros', 'rename_crate']:
                        for phase in ['preview', 'apply']:
                            response = result[phase]
                            assert response.get('error', {}).get('code') == -32602, response
                            assert 'macro' in response['error']['message'], response
                        assert all(p.read_bytes() == before[str(p)] for p in root.rglob('*.rs')), 'refused operation wrote a file'
                        print(case, 'opaque macro refused without writes', flush=True)
                        continue
                    preview, applied = mover_result(result['preview']), mover_result(result['apply'])
                    assert not preview['written'] and not preview['applied'], 'preview claims a write'
                    assert applied['applied'] and applied['written'], 'apply did not write'
                    assert preview['changed'] == applied['changed'], 'preview and apply edits differ'
                    if case in ['rename_crate', 'rename_declarative']:
                        # Manifests are explicitly the caller's part of crate rename.
                        manifest = root / 'base/Cargo.toml'
                        manifest.write_text(manifest.read_text().replace('name = "base"', 'name = "renamed_base"'))
                        manifest = root / 'consumer/Cargo.toml'
                        manifest.write_text(manifest.read_text().replace('base = {', 'renamed_base = {'))
                        command = ('test', '-p', 'renamed_base', '-p', 'consumer', '--all-targets', '--all-features')
                    result['after_sources'] = {str(p.relative_to(root)): p.read_text() for p in root.rglob('*.rs')}
                    result['after'] = compile_fixture(root, env, *command)
                    if args.assert_fixed:
                        assert result['after']['code'] == 0, result['after']['output']
                    result['next_definition'] = client.tool('find_definition', root, symbol_name=symbol, exact=True)
                    crate = 'renamed_base' if case in ['rename_crate', 'rename_declarative'] else 'base'
                    result['second_move'] = client.tool('move_item', root, item=f'{crate}::source::bar',
                                                        destination=f'{crate}::destination', apply=True)
                    result['second_sources'] = {str(p.relative_to(root)): p.read_text() for p in (root / 'base/src').glob('*.rs')}
                    assert mover_result(result['second_move'])['written'], 'second move did not write'
                    destination = result['second_sources']['base/src/destination.rs']
                    assert 'fn bar()' in destination, 'second move lost the item'
                    if case not in ['rename_crate', 'rename_declarative', 'private_fields']:
                        assert 'fn foo()' in destination, 'second move overwrote the first'
                    result['missing_item'] = client.tool('move_item', root)
                    result['module'] = client.tool('move_item', root, item='base::source', destination='base::destination')
                    print(case, 'baseline', result['before']['code'], 'after', result['after']['code'], flush=True)
                if 'targets' in args.cases:
                    root = scratch / 'targets'
                    targets(root)
                    result = report['cases']['targets'] = {}
                    arguments = {'item': 'dual::source::HostOnly', 'destination': 'dual::destination', 'show_edits': True}
                    result['host_before'] = compile_fixture(root, env, 'check', '-p', 'dual', '--bin', 'dual', '--target', 'x86_64-unknown-linux-gnu')
                    if result['host_before']['code']:
                        raise RuntimeError('targets: baseline does not compile')
                    result['embedded'] = client.tool('move_item', root, **arguments)
                    write(root, '.cargo/config.toml', '[build]\ntarget = "x86_64-unknown-linux-gnu"\n')
                    result['host_definition'] = client.tool('find_definition', root, symbol_name='HostOnly', exact=True)
                    host_before = (root / 'src/main.rs').read_bytes()
                    result['host_preview'] = client.tool('move_item', root, **arguments)
                    assert (root / 'src/main.rs').read_bytes() == host_before, 'host preview wrote a file'
                    result['host_apply'] = client.tool('move_item', root, **arguments, apply=True)
                    assert mover_result(result['host_apply'])['written'], 'host move did not write'
                    assert mover_result(result['host_preview'])['changed'] == mover_result(result['host_apply'])['changed'], 'host preview/apply differ'
                    result['after_source'] = (root / 'src/main.rs').read_text()
                    result['host_check'] = compile_fixture(root, env, 'test', '-p', 'dual', '--all-targets')
                    if args.assert_fixed:
                        assert result['host_check']['code'] == 0, result['host_check']['output']
                    print('targets', 'host check', result['host_check']['code'], flush=True)
        finally:
            if client:
                client.close()
            if daemon:
                daemon.terminate()
                try:
                    daemon.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    daemon.kill()
                    daemon.wait()
            report['daemon_log'] = '\n'.join(p.read_text() for p in scratch.glob('*.log'))
            args.output.write_text(json.dumps(report, indent=2) + '\n')
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
