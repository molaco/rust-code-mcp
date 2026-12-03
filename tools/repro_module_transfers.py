#!/usr/bin/env python3
"""Accept mod_mv/file_mv/item_mv on tiny workspaces through a private MCP socket.

Never replaces the installed binary. Artifacts live under --scratch and are
removed on success or failure; --output retains replies and compiler evidence.
"""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

from repro_mover_reliability import Client, mover_result, write


def fixture(root):
    write(root, 'Cargo.toml', '[workspace]\nmembers=["base","destination","consumer"]\nresolver="2"\n')
    for package, deps in [('base', 'destination={path="../destination"}\n'), ('destination', ''),
                          ('consumer', 'base={path="../base"}\ndestination={path="../destination"}\n')]:
        write(root, f'{package}/Cargo.toml', f'[package]\nname="{package}"\nversion="0.1.0"\nedition="2021"\n[dependencies]\n{deps}')
    write(root, 'base/src/lib.rs', 'pub mod source;\npub mod target;\npub mod commands;\npub mod extra;\n')
    write(root, 'base/src/source.rs', 'pub mod child;\npub fn answer() -> u32 { child::value() }\npub const TEXT: &str = include_str!("source/asset.txt");\n')
    write(root, 'base/src/source/child.rs', 'pub fn value() -> u32 { 42 }\n')
    write(root, 'base/src/source/asset.txt', 'hello\n')
    write(root, 'base/src/extra.rs', 'pub fn value() -> u32 { 1 }\n')
    write(root, 'base/src/target.rs', '// destination\n')
    write(root, 'base/src/commands.rs', '#[cfg(test)]\nmod tests {\n    #[test]\n    fn smoke() { assert_eq!(crate::source::answer(), 42); }\n}\n')
    write(root, 'destination/src/lib.rs', '// destination crate\n')
    write(root, 'consumer/src/lib.rs', '''use base::{source::{self, child}, extra};
pub fn answer() -> u32 { /* 🦀 */ source::answer() + child::value() + extra::value() }
#[cfg(test)] mod tests { #[test] fn answer() { assert_eq!(super::answer(), 85); } }
''')
    write(root, 'docs/manual.md', '[module](../base/src/source.rs) [asset](../base/src/source/asset.txt)\n')


def root_fixture(root):
    fixture(root)
    write(root, 'base/src/lib.rs', 'pub mod state;\npub mod extra;\npub use crate::state::trajectory::answer;\n')
    write(root, 'base/src/state/mod.rs', 'pub mod trajectory;\npub use trajectory::answer as reexported;\npub fn caller() -> u32 { trajectory::answer() }\n')
    write(root, 'base/src/state/trajectory/mod.rs', '//! Trajectory docs.\npub mod a;\npub mod b;\npub use self::a::value as answer;\npub const TEXT: &str = include_str!("data.txt");\n')
    write(root, 'base/src/state/trajectory/a.rs', 'pub fn value() -> u32 { super::b::VALUE }\npub(in crate::state::trajectory) fn local() {}\n')
    write(root, 'base/src/state/trajectory/b.rs', 'pub const VALUE: u32 = 42;\npub fn back() -> u32 { crate::state::trajectory::a::value() }\n')
    write(root, 'base/src/state/trajectory/data.txt', 'data\n')
    (root / 'base/src/state/trajectory/empty/nested').mkdir(parents=True)
    write(root, 'destination/src/lib.rs', '#![allow(dead_code)]\npub fn existing() {}\n')
    write(root, 'consumer/src/lib.rs', '''pub use base::state::{trajectory::{self, b}, trajectory as tr};
pub fn answer() -> u32 { /* 🦀 */ trajectory::answer() + tr::answer() + base::extra::value() }
#[cfg(test)] mod tests { #[test] fn answer() { assert_eq!(super::answer(), 85); assert_eq!(super::b::back(), 42); assert_eq!(base::state::caller(), 42); assert_eq!(base::state::reexported(), 42); } }
''')
    write(root, 'docs/manual.md', '[module](../base/src/state/trajectory/mod.rs) [asset](../base/src/state/trajectory/data.txt)\n')


def tree(root):
    return {str(p.relative_to(root)): p.read_bytes().hex() for p in root.rglob('*')
            if p.is_file() and '.git' not in p.parts and 'target' not in p.parts}


def run(command, root, env):
    result = subprocess.run([str(x) for x in command], cwd=root, env=env, text=True,
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=180)
    if result.returncode:
        raise RuntimeError(f'{command}: exit {result.returncode}\n{result.stdout}')
    return result.stdout


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', type=Path, required=True)
    parser.add_argument('--scratch', type=Path, required=True)
    parser.add_argument('--output', type=Path, required=True)
    parser.add_argument('--client-dir', type=Path, help='ra_move checkout: exercise mcp_move.py preview/apply')
    parser.add_argument('--cases', nargs='+', default=['module', 'inline', 'batch', 'path', 'cross', 'files', 'item', 'root'])
    args = parser.parse_args()
    args.scratch.mkdir(parents=True, exist_ok=True)
    report = {}
    args.output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix='transfers-', dir=args.scratch.resolve()) as temporary:
        scratch = Path(temporary)
        binary = scratch / 'rust-code-mcp'
        shutil.copy2(args.binary, binary)
        sock = scratch / 'mcp.sock'
        env = dict(os.environ, CARGO_TARGET_DIR=str(scratch / 'target'),
                   CARGO_BUILD_BUILD_DIR=str(scratch / 'build'), RMC_BACKGROUND_SYNC='0',
                   RMC_EP_CENSUS='0', RMC_EMBEDDING_PROFILE='local-cpu-small')
        env.pop('RMC_DAEMON', None)
        if args.client_dir:
            relay = scratch / 'relay'
            relay.write_text(f'#!{sys.executable}\nimport os\nos.execv({str(binary)!r}, [{str(binary)!r}, "--client", "--socket", {str(sock)!r}])\n')
            relay.chmod(0o700)
            env['RMC_BIN'] = str(relay)
        daemon = client = None
        try:
            with (scratch / 'daemon.log').open('w') as log:
                daemon = subprocess.Popen([binary, '--daemon', '--socket', sock, '--idle-secs', '0'],
                                          env=env, cwd=scratch, stdout=log, stderr=log)
                deadline = time.monotonic() + 45
                while not sock.exists():
                    if daemon.poll() is not None or time.monotonic() > deadline:
                        raise RuntimeError('private daemon did not start: ' + (scratch / 'daemon.log').read_text())
                    time.sleep(.05)
                client = Client(sock)
                tools = client.request('tools/list', {})['result']['tools']
                assert {'mod_mv', 'file_mv', 'item_mv'} <= {t['name'] for t in tools}
                report['tools'] = [t for t in tools if t['name'] in ('mod_mv', 'file_mv', 'item_mv')]
                for case in args.cases:
                    root = scratch / case
                    fixture(root)
                    tool = 'mod_mv'
                    pairs = [('base/src/source.rs', 'base/src/nested/target/source.rs')]
                    if case == 'inline':
                        pairs = [('base::commands::tests', 'base/src/target/tests.rs')]
                    elif case == 'batch':
                        pairs = [('base/src/source.rs', 'base/src/target/source.rs'),
                                 ('base/src/extra.rs', 'base/src/target/extra.rs')]
                    elif case == 'path':
                        (root / 'base/src/lib.rs').write_text((root / 'base/src/lib.rs').read_text().replace('pub mod source;', '#[path="custom/source.rs"]\npub mod source;'))
                        (root / 'base/src/custom').mkdir()
                        shutil.move(root / 'base/src/source.rs', root / 'base/src/custom/source.rs')
                        shutil.move(root / 'base/src/source/child.rs', root / 'base/src/custom/child.rs')
                        # The asset stays at its old place; moving the module rebases its include.
                        path = root / 'base/src/custom/source.rs'
                        path.write_text(path.read_text().replace('"source/asset.txt"', '"../source/asset.txt"'))
                        pairs = [('base/src/custom/source.rs', 'base/src/target/source.rs')]
                    elif case == 'cross':
                        pairs = [('base/src/source.rs', 'destination/src/nested/source.rs')]
                    elif case == 'root':
                        root_fixture(root)
                        pairs = [('base/src/state/trajectory/mod.rs', 'destination/src/lib.rs')]
                    elif case == 'files':
                        tool = 'file_mv'
                        write(root, 'base/tests/data/check.rs', 'const VALUE: &str = include_str!("./value.txt");\nconst OUTSIDE: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/value.txt"));\n#[test] fn value() { assert_eq!(VALUE.trim(), "data"); assert_eq!(OUTSIDE.trim(), "outside"); }\n')
                        write(root, 'base/tests/data/value.txt', 'data\n')
                        write(root, 'fixtures/value.txt', 'outside\n')
                        write(root, 'base/tests/paths.rs', '#[path="data/check.rs"] mod checks;\n')
                        write(root, 'base/tests/data/paths.md', '[asset](../../src/source/asset.txt)\n')
                        write(root, 'docs/data.md', '[test](../base/tests/data/check.rs)\n')
                        pairs = [('base/tests/data', 'base/tests/moved'), ('base/src/source/asset.txt', 'base/src/source/relocated.txt'), ('fixtures/value.txt', 'references/value.txt')]
                    arguments = dict(moves=[dict(source=(a if '::' in a else str(root / a)), destination=str(root / b)) for a,b in pairs], show_edits=True)
                    if case == 'item':
                        tool = 'item_mv'
                        arguments = dict(item='base::extra::value', destination='base::target', show_edits=True)
                    result = report[case] = {}
                    run(['git', 'init', '-q'], root, env)
                    run(['git', 'add', '.'], root, env)
                    run(['git', '-c', 'user.name=Transfer Probe', '-c', 'user.email=probe@example.invalid', 'commit', '-qm', 'fixture'], root, env)
                    # An untracked resource must be moved and tracked, too.
                    if case in ('module', 'batch', 'cross'):
                        write(root, 'base/src/source/untracked.bin', 'untracked\0resource')
                    if case == 'root':
                        write(root, 'base/src/state/trajectory/untracked.bin', 'untracked\0resource')
                    result['before_compile'] = run(['cargo', 'test', '--offline', '-q', '-p', 'base', '-p', 'destination', '-p', 'consumer'], root, env)
                    before = tree(root)
                    index_before = run(['git', 'status', '--porcelain'], root, env)
                    if case == 'root':
                        for path, bad in [('destination/src/lib.rs', 'pub mod a {}\n'),
                                          ('destination/src/a.rs', '// occupied\n'),
                                          ('destination/src/empty', '// occupied directory\n'),
                                          ('base/src/state/trajectory/mod.rs', 'pub(super) fn hidden() {}\n')]:
                            path = root / path
                            original = path.read_bytes() if path.exists() else None
                            path.write_text(bad)
                            conflicted = tree(root)
                            git_before = run(['git', 'status', '--porcelain'], root, env)
                            refused = client.tool(tool, root, **arguments, apply=True)
                            assert refused.get('error') or refused.get('result', {}).get('isError'), refused
                            assert tree(root) == conflicted
                            assert run(['git', 'status', '--porcelain'], root, env) == git_before
                            if original is None:
                                path.unlink()
                            else:
                                path.write_bytes(original)
                        source = root / pairs[0][0]
                        original = source.read_text()
                        source.write_text(original + 'pub fn escape() -> u32 { crate::extra::value() }\n')
                        cycle = mover_result(client.tool(tool, root, **arguments))
                        assert any(n['kind'] == 'CROSS-CRATE' and n['cycle_risk'] and n['back_references'] for n in cycle['notes']), cycle
                        source.write_text(original)
                    result['preview'] = client.tool(tool, root, **arguments)
                    preview = mover_result(result['preview'])
                    assert tree(root) == before, 'preview mutated sources'
                    assert run(['git', 'status', '--porcelain'], root, env) == index_before, 'preview changed Git tracking'
                    assert not preview['written'] and not preview['applied']
                    if args.client_dir:
                        paths = [arguments['item'], arguments['destination']] if tool == 'item_mv' else [p for pair in pairs for p in pair]
                        command = [sys.executable, args.client_dir / 'mcp_move.py', tool, *paths, '--root', root]
                        result['cli_preview'] = json.loads(run(command, root, env))
                        assert result['cli_preview'] == preview, 'CLI changed preview'
                        assert tree(root) == before, 'CLI preview mutated sources'
                        assert run(['git', 'status', '--porcelain'], root, env) == index_before
                        applied = result['cli_apply'] = json.loads(run([*command, '--apply'], root, env))
                    else:
                        result['apply'] = client.tool(tool, root, **arguments, apply=True)
                        applied = mover_result(result['apply'])
                    for field in ('changed', 'resources', 'directories', 'moves', 'notes'):
                        assert preview[field] == applied[field], f'preview/apply differs: {field}'
                    assert applied['written']
                    if case != 'item':
                        for a,b in pairs:
                            assert (root / b).exists(), f'missing destination: {b}'
                            if '::' not in a:
                                assert not (root / a).exists(), f'source still exists: {a}'
                            run(['git', 'ls-files', '--error-unmatch', '--', b], root, env)
                    if case == 'root':
                        assert not (root / 'base/src/state/trajectory').exists()
                        assert (root / 'destination/src/empty/nested').is_dir()
                        assert (root / 'destination/src/lib.rs').read_text().startswith('//! Trajectory docs.')
                        assert 'pub fn existing()' in (root / 'destination/src/lib.rs').read_text()
                        assert 'destination as trajectory' in (root / 'consumer/src/lib.rs').read_text()
                        run(['git', 'ls-files', '--error-unmatch', '--', 'destination/src/a.rs', 'destination/src/b.rs', 'destination/src/data.txt', 'destination/src/untracked.bin'], root, env)
                    result['after_compile'] = run(['cargo', 'test', '--offline', '-q', '-p', 'base', '-p', 'destination', '-p', 'consumer'], root, env)
                    result['after_check'] = run(['cargo', 'check', '--offline', '-q', '-p', 'base', '-p', 'destination', '-p', 'consumer'], root, env)
                    symbol = 'smoke' if case == 'inline' else 'value' if case in ('files', 'item') else 'answer'
                    result['next_query'] = client.tool('find_definition', root, symbol_name=symbol, exact=True)
                    assert 'error' not in result['next_query']
                    expected = 'base/src/target.rs' if case == 'item' else pairs[0][1] + '/check.rs' if case == 'files' else pairs[0][1]
                    assert expected in json.dumps(result['next_query']), 'next query did not see transferred source'
                    if case == 'root':
                        result['references'] = client.tool('find_references', root, symbol_name='back', exact=True)
                        assert 'destination/src/b.rs' in json.dumps(result['references']), result['references']
                    if case == 'files':
                        result['done_preview'] = client.tool(tool, root, **arguments)
                        done = mover_result(result['done_preview'])
                        assert not done['changed'] and not done['resources'], 'already moved pairs rebased twice'
                    run(['git', 'add', '-A'], root, env)
                    run(['git', '-c', 'user.name=Transfer Probe', '-c', 'user.email=probe@example.invalid', 'commit', '-qm', 'applied'], root, env)
                    clean = scratch / f'{case}-clean'
                    run(['git', 'clone', '-q', '--no-hardlinks', root, clean], scratch, env)
                    result['clean_compile'] = run(['cargo', 'test', '--offline', '-q', '-p', 'base', '-p', 'destination', '-p', 'consumer'], clean, env)
                    result['tree'] = tree(root)
                    print(case, 'OK: preview, apply, Git, compile, next query, clean checkout', flush=True)
                    args.output.write_text(json.dumps(report, indent=2))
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
            if (scratch / 'daemon.log').exists():
                report['daemon_log'] = (scratch / 'daemon.log').read_text()
            args.output.write_text(json.dumps(report, indent=2))


if __name__ == '__main__':
    main()
