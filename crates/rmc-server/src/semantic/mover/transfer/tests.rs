use super::*;

fn write(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path,text).unwrap();
}

fn fixture(root: &Path) {
    write(root,"Cargo.toml","[workspace]\nmembers=[\"base\",\"other\"]\nresolver=\"2\"\n");
    write(root,"base/Cargo.toml","[package]\nname=\"base\"\nversion=\"0.1.0\"\nedition=\"2021\"\n");
    write(root,"other/Cargo.toml","[package]\nname=\"other\"\nversion=\"0.1.0\"\nedition=\"2021\"\n[dependencies]\nbase={path=\"../base\"}\n");
    write(root,"base/src/lib.rs","pub mod source;\npub mod destination;\npub mod commands;\n");
    write(root,"base/src/source.rs","pub mod child;\npub fn answer() -> u32 { child::value() }\n");
    write(root,"base/src/source/child.rs","pub fn value() -> u32 { 42 }\n");
    write(root,"base/src/source/asset.bin","asset");
    write(root,"base/src/destination.rs", "// destination\n");
    write(root,"base/src/commands.rs", "#[cfg(test)]\nmod tests {\n #[test]\n fn smoke() { assert_eq!(crate::source::answer(), 42); }\n}\n");
    write(root,"other/src/lib.rs","use base::{source::{self, child}, destination};\npub fn answer() -> u32 { /* 🦀 */ source::answer() + child::value() }\n");
}

fn request(root: &Path, modules: bool, pairs: &[(&str,&str)]) -> Request {
    Request { modules, moves:pairs.iter().map(|(a,b)| Pair {
        source:if a.contains("::") { a.to_string() } else { root.join(a).display().to_string() },
        destination:root.join(b).display().to_string(),
    }).collect(), strings:true, strict:true, skip_manifests:false }
}

fn apply(root: &Path, request: &Request) -> MoveEdit {
    let edit = compute(root,request).unwrap();
    super::super::write_all(&edit).unwrap();
    edit
}

#[test]
fn module_preview_and_apply_transfer_the_subtree_and_grouped_uses() {
    let dir = tempfile::tempdir().unwrap();
    let root=dir.path(); fixture(root);
    let request=request(root,true,&[("base/src/source.rs","base/src/nested/destination/source.rs")]);
    let preview=compute(root,&request).unwrap();
    assert!(root.join("base/src/source.rs").exists());
    assert!(!root.join("base/src/nested.rs").exists());
    assert!(preview.resources.len() >= 6);
    super::super::write_all(&preview).unwrap();
    assert!(!root.join("base/src/source.rs").exists());
    assert!(!root.join("base/src/source").exists());
    assert!(root.join("base/src/nested/destination/source/child.rs").exists());
    assert_eq!(fs::read(root.join("base/src/nested/destination/source/asset.bin")).unwrap(),b"asset");
    let consumer=fs::read_to_string(root.join("other/src/lib.rs")).unwrap();
    assert!(consumer.contains("nested::destination::source"),"{consumer}");
    assert!(consumer.contains("🦀"));
    let tests=fs::read_to_string(root.join("base/src/commands.rs")).unwrap();
    assert!(tests.contains("crate::nested::destination::source::answer"),"{tests}");
}

#[test]
fn an_inline_test_module_is_extracted_with_its_cfg_and_keeps_the_test() {
    let dir=tempfile::tempdir().unwrap(); let root=dir.path(); fixture(root);
    apply(root,&request(root,true,&[("base::commands::tests","base/src/destination/tests.rs")]));
    let source=fs::read_to_string(root.join("base/src/commands.rs")).unwrap();
    assert!(!source.contains("mod tests"),"{source}");
    let parent=fs::read_to_string(root.join("base/src/destination.rs")).unwrap();
    assert!(parent.contains("#[cfg(test)]") && parent.contains("mod tests;"),"{parent}");
    let tests=fs::read_to_string(root.join("base/src/destination/tests.rs")).unwrap();
    assert!(tests.contains("#[test]") && tests.contains("assert_eq!"),"{tests}");
}

#[test]
fn file_batches_rebase_includes_and_inbound_markdown_together() {
    let dir=tempfile::tempdir().unwrap(); let root=dir.path(); fixture(root);
    write(root,"base/src/asset.txt","hello");
    write(root,"base/src/include.rs","pub const TEXT: &str = include_str!(\"./asset.txt\");\n");
    write(root,"docs/manual.md","[asset](../base/src/asset.txt)\n");
    apply(root,&request(root,false,&[("base/src/include.rs","base/tests/include.rs"),("base/src/asset.txt","base/tests/asset.txt")]));
    assert!(fs::read_to_string(root.join("base/tests/include.rs")).unwrap().contains("./asset.txt"));
    assert!(fs::read_to_string(root.join("docs/manual.md")).unwrap().contains("../base/tests/asset.txt"));
}

#[test]
fn a_cross_crate_transfer_reports_required_edges() {
    let dir=tempfile::tempdir().unwrap(); let root=dir.path(); fixture(root);
    let edit=apply(root,&request(root,true,&[("base/src/source.rs","other/src/moved.rs")]));
    assert!(root.join("other/src/moved/child.rs").exists());
    assert!(edit.notes.iter().any(|n| n["kind"]=="CROSS-CRATE"));
    assert!(fs::read_to_string(root.join("other/src/lib.rs")).unwrap().contains("crate::moved"));
}

#[test]
fn a_strict_refusal_and_a_conflicting_batch_write_nothing() {
    let dir=tempfile::tempdir().unwrap(); let root=dir.path(); fixture(root);
    write(root,"base/src/data.md","[unknown](../../../../missing/file.txt)");
    assert!(compute(root,&request(root,false,&[("base/src/data.md","base/tests/data.md")])).is_err());
    assert!(root.join("base/src/data.md").exists());
    assert!(!root.join("base/tests").exists());
    assert!(compute(root,&request(root,false,&[("base/src/source.rs","base/tests/a.rs"),("base/src/source.rs","base/tests/b.rs")])).is_err());
    assert!(root.join("base/src/source.rs").exists());
}

#[test]
fn path_modules_move_declared_children_and_keep_unrelated_siblings() {
    let dir=tempfile::tempdir().unwrap(); let root=dir.path(); fixture(root);
    write(root,"base/src/lib.rs","#[path=\"custom/source.rs\"]\npub mod source;\npub mod destination;\npub mod commands;\n");
    fs::create_dir_all(root.join("base/src/custom")).unwrap();
    fs::rename(root.join("base/src/source.rs"),root.join("base/src/custom/source.rs")).unwrap();
    fs::rename(root.join("base/src/source/child.rs"),root.join("base/src/custom/child.rs")).unwrap();
    write(root,"base/src/custom/unrelated.rs","pub struct Unrelated;\n");
    apply(root,&request(root,true,&[("base/src/custom/source.rs","base/src/destination/source.rs")]));
    assert!(root.join("base/src/destination/source/child.rs").exists());
    assert!(root.join("base/src/custom/unrelated.rs").exists());
    assert!(!fs::read_to_string(root.join("base/src/destination.rs")).unwrap().contains("#[path"));
}

#[test]
fn mod_rs_transfers_all_children_and_assets_to_a_file_module() {
    let dir=tempfile::tempdir().unwrap(); let root=dir.path(); fixture(root);
    fs::rename(root.join("base/src/source.rs"),root.join("base/src/source/mod.rs")).unwrap();
    apply(root,&request(root,true,&[("base/src/source/mod.rs","base/src/destination/source.rs")]));
    assert!(!root.join("base/src/source").exists());
    assert!(root.join("base/src/destination/source/child.rs").exists());
    assert!(root.join("base/src/destination/source/asset.bin").exists());
}

#[test]
fn module_batches_compose_parent_declarations_in_memory() {
    let dir=tempfile::tempdir().unwrap(); let root=dir.path(); fixture(root);
    write(root,"base/src/extra.rs","pub fn value() {}\n");
    write(root,"base/src/lib.rs","pub mod source;\npub mod extra;\npub mod destination;\npub mod commands;\n");
    apply(root,&request(root,true,&[("base/src/source.rs","base/src/destination/source.rs"),("base/src/extra.rs","base/src/destination/extra.rs")]));
    let text=fs::read_to_string(root.join("base/src/destination.rs")).unwrap();
    assert!(text.contains("mod source;") && text.contains("mod extra;"),"{text}");
}

#[test]
fn directories_preserve_empty_descendants_and_check_their_snapshot() {
    let dir=tempfile::tempdir().unwrap(); let root=dir.path(); fixture(root);
    fs::create_dir_all(root.join("data/empty/child")).unwrap();
    let request=request(root,false,&[("data","relocated/data")]);
    let plan=compute(root,&request).unwrap();
    write(root,"data/late.txt","late");
    let failure=super::super::write_all(&plan).unwrap_err();
    assert_eq!(failure.disk_state,"unchanged");
    assert!(!root.join("relocated").exists());
    fs::remove_file(root.join("data/late.txt")).unwrap();
    super::super::write_all(&plan).unwrap();
    assert!(!root.join("data").exists());
    assert!(root.join("relocated/data/empty/child").is_dir());
}

#[test]
fn extracting_an_inline_module_rebases_includes_from_its_original_file() {
    let dir=tempfile::tempdir().unwrap(); let root=dir.path(); fixture(root);
    write(root,"base/src/commands.rs","#[cfg(test)] mod tests { const TEXT: &str = include_str!(\"source/asset.bin\"); }\n");
    apply(root,&request(root,true,&[("base::commands::tests","base/src/destination/tests.rs")]));
    let text=fs::read_to_string(root.join("base/src/destination/tests.rs")).unwrap();
    assert!(text.contains("../source/asset.bin"),"{text}");
}

#[test]
fn file_transfer_can_leave_cargo_manifests_to_the_caller() {
    let dir=tempfile::tempdir().unwrap(); let root=dir.path(); fixture(root);
    let manifest=fs::read_to_string(root.join("other/Cargo.toml")).unwrap();
    let mut request=request(root,false,&[("base","group/base")]);
    request.skip_manifests=true;
    // References in source files still rebase, while the Cargo-aware caller
    // retains sole ownership of workspace members and dependency path tables.
    apply(root,&request);
    assert_eq!(fs::read_to_string(root.join("other/Cargo.toml")).unwrap(),manifest);
    assert!(root.join("group/base/src/source/child.rs").exists());
}

#[test]
fn explicit_transfers_track_ignored_destinations_and_untracked_sources() {
    use std::process::Command;
    let dir=tempfile::tempdir().unwrap(); let root=dir.path(); fixture(root);
    let git=|args: &[&str]| { let result=Command::new("git").current_dir(root).args(args).output().unwrap(); assert!(result.status.success(),"{}",String::from_utf8_lossy(&result.stderr)); };
    git(&["init","-q"]);
    write(root,".gitignore","target/\n");
    git(&["add","."]);
    write(root,"base/src/source/untracked.bin","untracked");
    apply(root,&request(root,true,&[("base/src/source.rs","base/src/target/source.rs")]));
    git(&["ls-files","--error-unmatch","base/src/target/source/untracked.bin","base/src/target/source.rs"]);
}

fn root_fixture(root: &Path) {
    fixture(root);
    write(root,"base/src/lib.rs","pub mod state;\npub use crate::state::trajectory::answer;\n");
    write(root,"base/src/state/mod.rs","pub mod trajectory;\npub use trajectory::answer as reexported;\npub fn caller() -> u32 { trajectory::answer() }\n");
    write(root,"base/src/state/trajectory/mod.rs","//! Trajectory docs.\npub mod a;\npub mod b;\npub use self::a::value as answer;\npub const TEXT: &str = include_str!(\"data.txt\");\n");
    write(root,"base/src/state/trajectory/a.rs","pub fn value() -> u32 { super::b::VALUE }\npub(in crate::state::trajectory) fn local() {}\n");
    write(root,"base/src/state/trajectory/b.rs","pub const VALUE: u32 = 42;\npub fn back() -> u32 { crate::state::trajectory::a::value() }\n");
    write(root,"base/src/state/trajectory/data.txt","data\n");
    write(root,"other/src/lib.rs","#![allow(dead_code)]\npub fn existing() {}\n");
    write(root,"consumer.rs","pub use base::state::{trajectory::{self, a}, trajectory as tr};\nfn f() { trajectory::answer(); tr::answer(); base::state::trajectory::answer(); }\n");
}

#[test]
fn crate_root_merge_plans_the_entire_tree_and_keeps_existing_root_contents() {
    let dir=tempfile::tempdir().unwrap(); let root=dir.path(); root_fixture(root);
    fs::create_dir_all(root.join("base/src/state/trajectory/empty/nested")).unwrap();
    fs::create_dir_all(root.join("other/src/empty")).unwrap();
    let request=request(root,true,&[("base/src/state/trajectory/mod.rs","other/src/lib.rs")]);
    let plan=compute(root,&request).unwrap();
    assert!(root.join("base/src/state/trajectory/mod.rs").exists());
    assert!(!root.join("other/src/a.rs").exists());
    let cargo=plan.notes.iter().find(|n| n["kind"] == "CROSS-CRATE").unwrap();
    assert_eq!(cargo["cycle_risk"],true);
    assert_eq!(cargo["dependency_cycle_path"].as_array().unwrap().len(),3);
    assert!(cargo["missing_dependency_manifests"].as_array().unwrap().iter().any(|v| v.as_str().unwrap().ends_with("base/Cargo.toml")));
    super::super::write_all(&plan).unwrap();
    assert!(!root.join("base/src/state/trajectory").exists());
    let dst=fs::read_to_string(root.join("other/src/lib.rs")).unwrap();
    assert!(dst.starts_with("//! Trajectory docs."),"{dst}");
    assert!(dst.contains("#![allow(dead_code)]") && dst.contains("pub fn existing()"),"{dst}");
    assert!(dst.contains("pub mod a;") && !dst.contains("mod trajectory;"),"{dst}");
    assert!(fs::read_to_string(root.join("other/src/a.rs")).unwrap().contains("pub(in crate)"));
    assert!(fs::read_to_string(root.join("other/src/b.rs")).unwrap().contains("crate::a::value()"));
    let parent=fs::read_to_string(root.join("base/src/state/mod.rs")).unwrap();
    assert!(parent.contains("pub use other::answer as reexported;") && parent.contains("other::answer()"),"{parent}");
    let consumer=fs::read_to_string(root.join("consumer.rs")).unwrap();
    assert!(consumer.contains("pub use other as trajectory;") && consumer.contains("pub use other as tr;"),"{consumer}");
    assert!(consumer.contains("other::answer()"),"{consumer}");
    assert_eq!(fs::read_to_string(root.join("other/src/data.txt")).unwrap(),"data\n");
    assert!(root.join("other/src/empty/nested").is_dir());
}

#[test]
fn crate_root_conflicts_and_escaping_visibility_refuse_before_writing() {
    let dir=tempfile::tempdir().unwrap(); let root=dir.path(); root_fixture(root);
    let request=request(root,true,&[("base/src/state/trajectory/mod.rs","other/src/lib.rs")]);
    for (path, text, message) in [
        ("other/src/lib.rs","pub mod a {}\n", "name conflict"),
        ("other/src/lib.rs","pub use base::state::trajectory::a;\n", "name conflict"),
        ("other/src/lib.rs","pub struct r#a;\n", "name conflict"),
        ("other/src/lib.rs","pub use base::state::trajectory::*;\n", "glob import"),
        ("base/src/state/trajectory/b.rs","pub(in crate::state) fn f() {}\n", "visibility conflict"),
        ("base/src/state/trajectory/mod.rs","pub(super) fn f() {}\n", "visibility conflict"),
        ("base/src/state/trajectory/mod.rs","#![no_std]\npub mod a;\n", "inner attribute conflict"),
        ("base/src/state/mod.rs","pub(crate) mod trajectory;\n", "visibility conflict"),
        ("base/src/state/mod.rs","#[cfg(test)] pub mod trajectory;\n", "attribute conflict"),
    ] {
        root_fixture(root); write(root,path,text);
        let before=fs::read(root.join("other/src/lib.rs")).unwrap();
        let error=compute(root,&request).unwrap_err().to_string();
        assert!(error.contains(message),"{error}");
        assert_eq!(fs::read(root.join("other/src/lib.rs")).unwrap(),before);
        assert!(root.join("base/src/state/trajectory/mod.rs").exists());
        assert!(!root.join("other/src/a.rs").exists());
    }
    root_fixture(root); write(root,"other/src/a.rs","// occupied\n");
    assert!(compute(root,&request).unwrap_err().to_string().contains("destination already exists"));
}

#[test]
fn crate_root_merge_rechecks_both_roots_before_apply() {
    let dir=tempfile::tempdir().unwrap(); let root=dir.path(); root_fixture(root);
    let request=request(root,true,&[("base/src/state/trajectory/mod.rs","other/src/lib.rs")]);
    let plan=compute(root,&request).unwrap();
    write(root,"other/src/lib.rs","pub fn concurrent_edit() {}\n");
    let failure=super::super::write_all(&plan).unwrap_err();
    assert_eq!(failure.disk_state,"unchanged");
    assert!(root.join("base/src/state/trajectory/mod.rs").exists());
    assert!(!root.join("other/src/a.rs").exists());
}
