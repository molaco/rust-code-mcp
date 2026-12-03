#!/usr/bin/env python3
"""Exercise rename and both CLI batch modes on fixtures and a private socket."""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
from repro_mover_reliability import Client, write
from repro_target_context import tree, text_of, refused


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument('--binary', required=True, type=Path)
    ap.add_argument('--scratch', required=True, type=Path)
    ap.add_argument('--client-dir', required=True, type=Path)
    ap.add_argument('--output', required=True, type=Path)
    args = ap.parse_args()
    args.scratch.mkdir(parents=True, exist_ok=True)
    report = {}
    with tempfile.TemporaryDirectory(prefix='rename-', dir=args.scratch.resolve()) as tmp:
        scratch = Path(tmp)
        binary = scratch / 'rust-code-mcp'
        shutil.copy2(args.binary, binary)
        sock = scratch / 'mcp.sock'
        env = dict(os.environ, CARGO_TARGET_DIR=str(scratch/'target'), CARGO_BUILD_BUILD_DIR=str(scratch/'build'),
                   RMC_BACKGROUND_SYNC='0', RMC_EP_CENSUS='0', RMC_EMBEDDING_PROFILE='local-cpu-small')
        env.pop('RMC_DAEMON', None)
        daemon = client = None
        try:
            with (scratch/'daemon.log').open('w') as log:
                daemon = subprocess.Popen([binary,'--daemon','--socket',sock,'--idle-secs','0'],
                                          env=env,cwd=scratch,stdout=log,stderr=log)
                deadline = time.monotonic()+45
                while not sock.exists():
                    assert daemon.poll() is None and time.monotonic()<deadline
                    time.sleep(.05)
                client = Client(sock)
                relay = scratch/'relay'
                relay.write_text(f'#!{sys.executable}\nimport os\nos.execv({str(binary)!r}, [{str(binary)!r}, "--client", "--socket", {str(sock)!r}])\n')
                relay.chmod(0o700)
                env['RMC_BIN'] = str(relay)
                root = scratch/'workspace'
                write(root,'Cargo.toml','[package]\nname="rename_fixture"\nversion="0.1.0"\nedition="2021"\n[workspace]\n')
                write(root,'src/lib.rs','''#![no_std]
pub mod old;
pub mod folder;
pub mod shape;
pub mod sweep;
pub mod other;
#[cfg(not(target_os="none"))]
pub fn selected_host() -> u32 { 1 }
#[cfg(target_os="none")]
pub fn selected_arm() -> u32 { 2 }
pub fn unicode() -> u32 { let _ = "😀"; let café = 3; let second = 4; café + second }
pub fn raw() -> u32 { let r#type = 1; r#type }
#[cfg(test)] mod tests {
    #[test] fn value() { assert_eq!(super::shape::value(), 14); }
}
''')
                write(root,'src/folder/mod.rs','pub fn kept() {}\n')
                write(root,'src/old.rs','pub mod child;\npub fn first() -> u32 { child::number() }\n')
                write(root,'src/old/child.rs','pub fn number() -> u32 { 5 }\n')
                write(root,'src/old/asset.bin',b'\x00\xff'.hex())
                (root/'src/old/asset.bin').write_bytes(b'\x00\xff')
                (root/'src/old/empty').mkdir()
                write(root,'src/shape.rs','''pub struct Record { pub x: u32 }
pub fn value() -> u32 {
    let x = 7;
    let r = Record { x };
    r.x + x
}
''')
                write(root,'src/other.rs','pub struct Shared { pub cluster: u32 }\npub struct Record;\n')
                write(root,'src/sweep.rs','''use crate::other::Shared;
pub fn sweep() -> u32 {
    let cluster = 2;
    let r = Shared { cluster };
    // cluster is prose
    let _ = "cluster";
    cluster + r.cluster
}
''')
                def run(label, command, expect=0):
                    done = subprocess.run([str(x) for x in command],cwd=root,env=env,text=True,
                                          stdout=subprocess.PIPE,stderr=subprocess.STDOUT,timeout=180)
                    report[label]={'code':done.returncode,'output':done.stdout}
                    assert done.returncode==expect, report[label]
                    return done.stdout
                def call(label, tool='rename_symbol', **kw):
                    reply=client.tool(tool,root,**kw);report[label]=reply;return reply
                def result(label,tool='rename_symbol',**kw):
                    return json.loads(text_of(call(label,tool,**kw)))
                def cli(label, steps, *opts, expect=0):
                    plan=scratch/(label+'.json');plan.write_text(json.dumps(steps))
                    return json.loads(run(label,[sys.executable,args.client_dir/'ra_rename_batch.py',plan,'--root',root,'--json',*opts],expect))
                run('compile_before',['cargo','test','--offline','-q','--lib'])
                run('git_init',['git','init','-q'])
                run('git_add',['git','add','.'])
                run('git_commit',['git','-c','user.name=Fixture','-c','user.email=fixture@example.invalid','commit','-qm','fixture'])
                listing=client.request('tools/list',{})['result']['tools']
                for name in ('rename_symbol','rename_batch'):
                    props=next(t for t in listing if t['name']==name)['inputSchema']['properties']
                    assert {'target','apply'}<=props.keys()
                before=tree(root)
                refused(call('ambiguous',symbol_name='Record',new_name='Renamed',apply=True))
                refused(call('wrong_kind',symbol_name='Record',new_name='Renamed',file_path='src/shape.rs',kind='enum',apply=True))
                refused(call('wrong_position',symbol_name='second',new_name='Renamed',file_path='src/lib.rs',line=11,column=1,apply=True))
                refused(call('unknown_target',symbol_name='Record',new_name='Renamed',target='bad-target',apply=True))
                assert tree(root)==before
                p=result('kind_preview',symbol_name='Record',new_name='Renamed',file_path='src/shape.rs',kind='struct',show_edits=True)
                assert p['changed'] and not p['written'] and tree(root)==before
                a=result('kind_apply',symbol_name='Record',new_name='Renamed',file_path='src/shape.rs',kind='struct',show_edits=True,apply=True)
                assert a['changed']==p['changed']
                steps=[{'symbol':'x','file':'src/shape.rs','kind':'field','new':'field'},
                       {'file':'src/shape.rs','line':3,'character':9,'new':'local'}]
                before=tree(root)
                cli('atomic_preview',steps,'--atomic','--dry-run')
                assert tree(root)==before
                cli('atomic_apply',steps,'--atomic')
                assert 'field: local' in (root/'src/shape.rs').read_text()
                before=tree(root)
                conflict=[{'symbol':'Renamed','file':'src/shape.rs','new':'One'},
                          {'symbol':'Renamed','file':'src/shape.rs','new':'Two'}]
                cli('atomic_conflict',conflict,'--atomic',expect=1)
                cli('atomic_error_no_partial',[conflict[0],{'symbol':'absent','new':'Missing'}],'--atomic','--keep-going',expect=1)
                cli('atomic_refuses_resources',[{'symbol':'old','new':'newmod'}],'--atomic',expect=1)
                assert tree(root)==before
                swept=cli('sweep',[{'file':'src/sweep.rs','ident':'cluster','new':'local_cluster'}],'--atomic')
                content=(root/'src/sweep.rs').read_text()
                assert 'let local_cluster' in content and '// cluster is prose' in content and 'r.cluster' in content
                assert swept['notes'][0]['escaped'], swept
                # Byte columns from MCP and UTF-16 editor columns from the CLI.
                source=(root/'src/lib.rs').read_text().splitlines()[10]
                col=len(source[:source.index('café')].encode('utf-16-le'))//2+1
                before=tree(root)
                run('unicode_preview',[sys.executable,args.client_dir/'ra.py','rename',root/'src/lib.rs',11,col,'résultat','--root',root,'--dry-run'])
                assert tree(root)==before
                run('unicode_apply',[sys.executable,args.client_dir/'ra.py','rename',root/'src/lib.rs',11,col,'résultat','--root',root])
                spec=scratch/'batch.txt'
                spec.write_text(f'{root}/src/lib.rs 11 résultat valeur_longue\n{root}/src/lib.rs 11 second other\n')
                run('two_on_line',[sys.executable,args.client_dir/'ra.py','rename-batch',spec,'--root',root])
                source=(root/'src/lib.rs').read_text().splitlines()[11]
                cli('raw_ident',[{'file':'src/lib.rs','line':12,'character':source.index('r#type')+3,'new':'r#match'}])
                before=tree(root)
                identity=result('module_identity_preview',symbol_name='old',new_name='old',show_edits=True)
                assert not identity['resources'] and not identity['directories'] and tree(root)==before
                module=result('module_preview',symbol_name='old',new_name='newmod',show_edits=True)
                assert module['resources'] and module['directories'] and tree(root)==before
                # Rename module, then two names addressed at their ORIGINAL file paths.
                cli('sequential_moves',[{'symbol':'old','new':'newmod'},
                    {'symbol':'first','file':'src/old.rs','kind':'function','new':'renamed_first'},
                    {'file':'src/old/child.rs','line':1,'character':8,'new':'renamed_number'}])
                assert not (root/'src/old.rs').exists() and not (root/'src/old').exists()
                assert (root/'src/newmod/asset.bin').read_bytes()==b'\x00\xff'
                assert (root/'src/newmod/empty').is_dir()
                assert 'renamed_number' in (root/'src/newmod/child.rs').read_text()
                report['git_status']=run('git_status',['git','status','--short'])
                assert 'old/child.rs' in report['git_status'] and 'newmod/child.rs' in report['git_status']
                before=tree(root)
                result('mod_rs_preview',symbol_name='folder',new_name='renamed_folder',show_edits=True)
                assert tree(root)==before
                result('mod_rs_apply',symbol_name='folder',new_name='renamed_folder',apply=True)
                assert (root/'src/renamed_folder/mod.rs').exists() and not (root/'src/folder').exists()
                # An occupied resource destination is refused before touching source.
                write(root,'src/occupied.rs','// keep\n')
                before=tree(root)
                refused(call('occupied_destination',symbol_name='newmod',new_name='occupied',apply=True))
                assert tree(root)==before
                # A token starting with a multi-byte character uses a valid
                # boundary during name-based resolution as well.
                write(root,'src/nonascii.rs','pub fn é() -> u32 { 1 }\n')
                with (root/'src/lib.rs').open('a') as out: out.write('pub mod nonascii;\n')
                result('unicode_single_name',symbol_name='é',new_name='renommé',apply=True)
                for target,symbol in [('x86_64-unknown-linux-gnu','selected_host'),('thumbv7em-none-eabihf','selected_arm')]:
                    before=tree(root)
                    p=result('target_preview_'+target,symbol_name=symbol,new_name=symbol+'_new',target=target)
                    assert tree(root)==before and p['changed']
                    cli('target_cli_'+target,[{'symbol':symbol,'new':symbol+'_new'}],
                        '--target',target,*(['--atomic'] if 'none' in target else []))
                    found=text_of(call('target_after_'+target,'find_definition',symbol_name=symbol+'_new',exact=True,target=target))
                    assert 'No definition' not in found
                run('compile_after',['cargo','test','--offline','-q','--lib'])
                run('compile_embedded',['cargo','check','--offline','-q','--lib','--target','thumbv7em-none-eabihf'])
                print('OK: JSON preview/apply, exact/file/kind/position, Unicode, raw identifiers, atomic conflicts/shorthand/sweep, sequential moved files, targets, compilation')
        finally:
            if client is not None: client.close()
            if daemon is not None:
                daemon.terminate()
                try: daemon.wait(timeout=15)
                except subprocess.TimeoutExpired: daemon.kill();daemon.wait()
            report['daemon_log']=(scratch/'daemon.log').read_text() if (scratch/'daemon.log').exists() else ''
            args.output.write_text(json.dumps(report,indent=2))

if __name__=='__main__':
    main()
