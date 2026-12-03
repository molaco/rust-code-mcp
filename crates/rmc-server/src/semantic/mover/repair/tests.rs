use std::{fs, path::Path};

use super::*;
use crate::{deep_stack::test_holding_an_analysis, semantic::SemanticService};

fn write(root: &Path, file: &str, text: &str) {
    let path = root.join(file);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn fixture(root: &Path, lib: &str) {
    write(root, "Cargo.toml", "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n");
    write(root, "src/lib.rs", lib);
}

fn request(item: &str, destination: &str) -> MoverRequest {
    MoverRequest::MoveItem { item: item.into(), destination: destination.into() }
}

#[test]
fn supplements_macro_and_test_references_and_preserves_shadowed_names() {
    let _analysis = test_holding_an_analysis();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fixture(root, r#"
pub mod source { pub fn foo() -> u32 { 7 } }
pub mod destination {}
macro_rules! fixed { () => { crate::source::foo() } }
pub fn through_body() -> u32 { fixed!() }
#[cfg(test)] mod tests {
    #[test] fn paths() { assert_eq!(crate /* keep */ :: source :: foo(), 7); }
    #[test] fn shadowed() { fn foo() -> u32 { 3 } assert_eq!(foo(), 3); }
}
"#);
    write(root, "tests/external.rs", "#[test] fn external() { assert_eq!(fixture::source::foo(), 7); }\n");
    let service = SemanticService::new();
    let req = request("fixture::source::foo", "fixture::destination");
    let preview = service.mover_edit(root, &req).unwrap();
    let original = fs::read_to_string(root.join("src/lib.rs")).unwrap();
    assert!(original.contains("crate::source::foo()"));
    let result = service.run_mover(root, &req, true).unwrap();
    assert_eq!(result.edit.files.len(), preview.files.len());
    let after = fs::read_to_string(root.join("src/lib.rs")).unwrap();
    assert!(!after.contains("crate::source::foo()"), "{after}");
    assert!(after.contains("fn foo() -> u32 { 3 } assert_eq!(foo(), 3)"), "{after}");
    assert!(after.contains("pub mod destination {pub fn foo()"), "{after}");
    let test = fs::read_to_string(root.join("tests/external.rs")).unwrap();
    assert!(test.contains("fixture::destination::foo()"), "{test}");
}

#[test]
fn child_move_preserves_record_and_tuple_field_visibility_domains() {
    let _analysis = test_holding_an_analysis();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fixture(root, "pub mod source;\n");
    write(root, "src/source.rs", r#"
pub mod child;
struct Record { /// keep documentation
    value: u32, pub(super) wide: u32 }
struct Tuple(u32);
impl Record { fn get(&self) -> u32 { self.value } }
impl Tuple { fn get(&self) -> u32 { self.0 } }
pub fn answer() -> u32 { Record { value: 7, wide: 1 }.get() + Tuple(8).get() }
"#);
    write(root, "src/source/child.rs", "");
    let service = SemanticService::new();
    for name in ["Record", "Tuple"] {
        service.run_mover(root, &request(&format!("fixture::source::{name}"), "fixture::source::child"), true).unwrap();
    }
    let child = fs::read_to_string(root.join("src/source/child.rs")).unwrap();
    assert!(child.contains("pub(in crate::source) value"), "{child}");
    assert!(child.contains("Tuple(pub(in crate::source) u32)"), "{child}");
    assert!(child.contains("pub(crate) wide"), "{child}");
    assert!(child.contains("/// keep documentation"), "{child}");
}

#[test]
fn unused_macro_body_is_refused_without_changing_any_file() {
    let _analysis = test_holding_an_analysis();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let source = "pub mod source { pub fn foo() {} }\npub mod destination {}\nmacro_rules! unused { () => { crate::source::foo() }; }\n";
    fixture(root, source);
    let service = SemanticService::new();
    for apply in [false, true] {
        let error = service.run_mover(root, &request("fixture::source::foo", "fixture::destination"), apply).unwrap_err();
        assert!(error.to_string().starts_with(REFUSED), "{error:#}");
        assert!(error.to_string().contains("macro token"), "{error:#}");
        assert_eq!(fs::read_to_string(root.join("src/lib.rs")).unwrap(), source);
    }
}

#[test]
fn one_macro_body_cannot_be_rewritten_for_different_call_site_definitions() {
    let _analysis = test_holding_an_analysis();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let source = r#"
pub mod source { pub fn foo() -> u32 { 7 } }
pub mod destination {}
use source::foo;
macro_rules! invoke { () => { foo() } }
pub fn first() -> u32 { invoke!() }
mod different {
    fn foo() -> u32 { 9 }
    pub fn second() -> u32 { invoke!() }
}
"#;
    fixture(root, source);
    let service = SemanticService::new();
    let error = service.run_mover(root, &request("fixture::source::foo", "fixture::destination"), true).unwrap_err();
    assert!(error.to_string().contains("macro"), "{error:#}");
    assert_eq!(fs::read_to_string(root.join("src/lib.rs")).unwrap(), source);
}
