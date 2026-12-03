//! File and module transfers. Planning never mutates the workspace. The legacy
//! segment/path rules are kept here; item transfers use the semantic mover.
#![allow(dead_code)]

mod core;
mod publish;
mod root;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use rmcp::schemars;
use syn::spanned::Spanned;
use syn::visit::Visit;

use super::{FileRewrite, MoveEdit, TextChange};
use core::{Collector, Edit, FileCtx, LineIndex, MoveSpec, canonicalize_new, seg_of};
use core::path_rebase::{MovePair, MoveTable};

#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
pub(crate) struct Pair {
    /// Absolute source path, or an absolute Rust module path for an inline module.
    pub source: String,
    /// Absolute destination path.
    pub destination: String,
}

#[derive(Debug, Clone)]
pub(crate) struct Request {
    pub modules: bool,
    pub moves: Vec<Pair>,
    pub strings: bool,
    pub strict: bool,
    pub skip_manifests: bool,
}

/// A checked filesystem state transition. Absent is distinct from empty, and
/// binary resources retain their bytes. Text rewrites share the same writer.
#[derive(Debug, Clone)]
pub(crate) struct Resource {
    pub path: PathBuf,
    pub before: Option<Vec<u8>>,
    pub after: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Directory {
    pub source: PathBuf,
    pub destination: PathBuf,
    pub entries: Vec<PathBuf>,
    pub subdirectories: Vec<PathBuf>,
    /// Only root extraction may merge into an existing destination directory.
    pub merge: bool,
}

pub(crate) fn directory_entries(path: &Path) -> Result<(Vec<PathBuf>,Vec<PathBuf>)> {
    let mut entries = Vec::new();
    let mut directories = Vec::new();
    for entry in walkdir::WalkDir::new(path).min_depth(1) {
        let entry = entry?;
        ensure!(!entry.file_type().is_symlink(), "symlink in transferred directory: {}", entry.path().display());
        let relative = entry.path().strip_prefix(path)?.to_path_buf();
        if entry.file_type().is_dir() { directories.push(relative.clone()); }
        entries.push(relative);
    }
    entries.sort(); directories.sort();
    Ok((entries,directories))
}

#[derive(Default)]
struct Tree {
    before: BTreeMap<PathBuf, Vec<u8>>,
    now: BTreeMap<PathBuf, Vec<u8>>,
    moves: Vec<Pair>,
    notes: Vec<serde_json::Value>,
    directories: Vec<Directory>,
    origins: BTreeMap<PathBuf,PathBuf>,
    root_merges: BTreeMap<PathBuf,PathBuf>,
}

fn entries(root: &Path) -> impl Iterator<Item = walkdir::DirEntry> {
    walkdir::WalkDir::new(root).into_iter().filter_entry(|e| {
        !e.file_type().is_dir() || !(matches!(e.file_name().to_str(),
            Some(".git" | ".jj" | "node_modules" | ".venv"))
            || (e.file_name() == "target" && e.path().parent().is_some_and(|p| p.join("Cargo.toml").is_file())))
    }).filter_map(|e| e.ok())
}

impl Tree {
    fn load(&mut self, path: &Path) -> Result<()> {
        if self.now.contains_key(path) || self.before.contains_key(path) { return Ok(()); }
        let metadata = fs::symlink_metadata(path)?;
        ensure!(metadata.is_file() && !metadata.file_type().is_symlink(),
            "{} is not a regular file (symlinks are refused)", path.display());
        let bytes = fs::read(path)?;
        self.before.insert(path.to_path_buf(), bytes.clone());
        self.now.insert(path.to_path_buf(), bytes);
        Ok(())
    }

    fn text(&self, path: &Path) -> Result<&str> {
        std::str::from_utf8(self.now.get(path)
            .with_context(|| format!("file not in transfer tree: {}", path.display()))?)
            .with_context(|| format!("not UTF-8: {}", path.display()))
    }

    fn put(&mut self, path: &Path, text: String) {
        self.now.insert(path.to_path_buf(), text.into_bytes());
    }

    fn edit(&mut self, path: &Path, mut edits: Vec<Edit>) -> Result<()> {
        let text = self.text(path)?;
        edits.sort_by_key(|e| (e.start, e.end));
        edits.dedup_by(|a,b| a.start == b.start && a.end == b.end && a.replacement == b.replacement);
        let mut end = 0;
        for e in &edits {
            ensure!(e.start >= end && text.get(e.start..e.end) == Some(e.old_text.as_str()),
                "conflicting or stale edits in {} at {}", path.display(), e.start);
            end = e.end;
        }
        let after = core::apply_edits(text, &mut edits);
        self.put(path, after);
        Ok(())
    }

    fn relocate(&mut self, pairs: &[MovePair]) -> Result<()> {
        let table = MoveTable::new(pairs.to_vec());
        let mut targets = BTreeSet::new();
        let moved: Vec<_> = self.now.keys().filter_map(|old| {
            let pair = pairs.iter().find(|p| !p.done && old.starts_with(&p.old))?;
            Some((old.clone(), table.map(old).unwrap(), pair))
        }).collect();
        for (old, new, _) in &moved {
            ensure!(targets.insert(new.clone()) && (self.root_merges.get(old) == Some(new)
                || (!self.now.contains_key(new) && fs::symlink_metadata(new).is_err())),
                "destination already exists: {}", new.display());
        }
        for (old, new, _) in moved {
            let data = self.now.remove(&old).unwrap();
            if self.root_merges.get(&old) == Some(&new) {
                let merged = root::merge(std::str::from_utf8(&data)?, self.text(&new)?)?;
                self.put(&new, merged);
            } else { self.now.insert(new.clone(), data); }
            self.moves.push(Pair { source: old.display().to_string(), destination: new.display().to_string() });
        }
        Ok(())
    }

    fn finish(self) -> MoveEdit {
        let paths: BTreeSet<_> = self.before.keys().chain(self.now.keys()).cloned().collect();
        let mut edit = MoveEdit::default();
        for path in paths {
            let before = self.before.get(&path);
            let after = self.now.get(&path);
            if before == after { continue; }
            if let (Some(before), Some(after)) = (before, after) {
                if let (Ok(before), Ok(after)) = (String::from_utf8(before.clone()), String::from_utf8(after.clone())) {
                    edit.files.push(FileRewrite { path, changes: vec![TextChange {
                        line: 1, deleted: before.clone(), inserted: after.clone(),
                    }], before, after });
                    continue;
                }
            }
            edit.resources.push(Resource { path, before: before.cloned(), after: after.cloned() });
        }
        edit.moves = self.moves;
        edit.notes = self.notes;
        edit.directories = self.directories;
        edit
    }
}

fn absolute(path: &str, root: &Path) -> Result<PathBuf> {
    let path = Path::new(path);
    ensure!(path.is_absolute(), "transfer paths must be absolute: {}", path.display());
    // Refuse symlink traversal instead of canonicalizing it into another tree.
    for ancestor in path.ancestors() {
        if let Ok(meta) = fs::symlink_metadata(ancestor) {
            if meta.file_type().is_symlink() {
                let target = ancestor.canonicalize()?;
                ensure!(ancestor != path && !ancestor.starts_with(root) && root.starts_with(target),
                    "symlink in transfer path: {}", ancestor.display());
            }
        }
    }
    let path = canonicalize_new(path);
    ensure!(path.starts_with(root) && path != root, "transfer path is outside directory: {}", path.display());
    Ok(path)
}

fn load_resources(tree: &mut Tree, pair: &MovePair) -> Result<()> {
    let path = if pair.done { &pair.new } else { &pair.old };
    if tree.now.contains_key(path) { return Ok(()); }
    if path.is_dir() {
        let (entries,subdirectories) = directory_entries(path)?;
        if !pair.done && !tree.directories.iter().any(|d| d.source == *path) {
            tree.directories.push(Directory { source:path.clone(), destination:pair.new.clone(), entries, subdirectories, merge:false });
        }
        for entry in walkdir::WalkDir::new(path).into_iter().filter_map(|e| e.ok()) {
            ensure!(!entry.file_type().is_symlink(), "symlink in moved directory: {}", entry.path().display());
            if entry.file_type().is_file() { tree.load(entry.path())?; }
        }
    } else { tree.load(path)?; }
    Ok(())
}

fn rebase(tree: &mut Tree, pairs: &[MovePair], root: &Path, request: &Request) -> Result<()> {
    let table = MoveTable::new(pairs.to_vec());
    for pair in pairs { load_resources(tree, pair)?; }
    let plans = core::path_rebase::plan_all(&table, root);
    for plan in &plans {
        if plan.read_at.is_file() && !plan.read_at.is_symlink() { tree.load(&plan.read_at)?; }
    }
    for path in tree.now.keys().cloned().collect::<Vec<_>>() {
        if request.skip_manifests && path.file_name().is_some_and(|n| n == "Cargo.toml") { continue; }
        if !core::path_rebase::is_text_kind(&path) { continue; }
        let Some((old, new, done)) = pairs.iter().find_map(|pair| {
            let base = if pair.done { &pair.new } else { &pair.old };
            let rest = path.strip_prefix(base).ok()?;
            Some((pair.old.join(rest), pair.new.join(rest), pair.done))
        }).or_else(|| Some((path.clone(), path.clone(), false))) else { continue; };
        let old = tree.origins.get(&path).cloned().unwrap_or(old);
        let Ok(text) = tree.text(&path) else { continue; };
        let (rebases, refusals) = core::path_rebase::plan_file(text, &old, &new, done, &table);
        for refusal in &refusals {
            tree.notes.push(serde_json::json!({"kind":"path_refusal", "path":path,
                "line":refusal.line, "token":refusal.token, "reason":refusal.reason}));
        }
        ensure!(!request.strict || refusals.is_empty(),
            "strict transfer refused unresolved paths in {}: {:?}", path.display(), refusals);
        if !rebases.is_empty() {
            tree.edit(&path, rebases.into_iter().map(|r| Edit {
                start:r.start, end:r.end, old_text:r.old, replacement:r.new,
            }).collect())?;
        }
    }
    Ok(())
}

#[derive(Clone)]
struct Declaration {
    file: PathBuf,
    module: syn::ItemMod,
    segs: Vec<String>,
    target: PathBuf,
    child_dir: PathBuf,
}

fn path_attr(module: &syn::ItemMod) -> Option<String> {
    module.attrs.iter().find_map(|a| {
        if !a.path().is_ident("path") { return None; }
        match &a.meta {
            syn::Meta::NameValue(nv) => match &nv.value {
                syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(s), .. }) => Some(s.value()),
                _ => None,
            },
            _ => None,
        }
    })
}

fn declarations(tree: &Tree, src: &Path) -> Result<Vec<Declaration>> {
    fn visit(tree: &Tree, file: &Path, dir: &Path, inline: bool, segs: &[String], items: &[syn::Item],
        out: &mut Vec<Declaration>, seen: &mut BTreeSet<PathBuf>) -> Result<()> {
        for item in items {
            let syn::Item::Mod(module) = item else { continue; };
            let mut segs = segs.to_vec();
            let name = module.ident.to_string().trim_start_matches("r#").to_string();
            segs.push(name.clone());
            let attr = path_attr(module);
            let has_path = attr.is_some();
            let target = if let Some(attr) = attr {
                // External path attributes are relative to the declaring file;
                // attributes nested in inline modules use the inline directory.
                let base = if inline { dir.to_path_buf() } else { file.parent().unwrap().to_path_buf() };
                core::normalize(&base.join(attr))
            } else {
                let flat = dir.join(format!("{name}.rs"));
                if tree.now.contains_key(&flat) || module.content.is_some() { flat }
                else { dir.join(&name).join("mod.rs") }
            };
            let child_dir = if module.content.is_some() { dir.join(&name) }
                else if has_path || target.file_name().is_some_and(|n| n == "mod.rs") { target.parent().unwrap().to_path_buf() }
                else { target.with_extension("") };
            out.push(Declaration { file:file.to_path_buf(), module:module.clone(), segs:segs.clone(), target:target.clone(), child_dir:child_dir.clone() });
            if let Some((_, items)) = &module.content {
                visit(tree, file, &child_dir, true, &segs, items, out, seen)?;
            } else if let Some(bytes) = tree.now.get(&target) {
                if seen.insert(target.clone()) {
                    let ast = syn::parse_file(std::str::from_utf8(bytes)?)
                        .with_context(|| format!("parse module {}", target.display()))?;
                    visit(tree, &target, &child_dir, false, &segs, &ast.items, out, seen)?;
                }
            }
        }
        Ok(())
    }
    let root = if tree.now.contains_key(&src.join("lib.rs")) { src.join("lib.rs") } else { src.join("main.rs") };
    let ast = syn::parse_file(tree.text(&root)?)?;
    let mut out = Vec::new();
    visit(tree, &root, src, false, &[], &ast.items, &mut out, &mut BTreeSet::from([root.clone()]))?;
    Ok(out)
}

fn span(text: &str, value: impl Spanned) -> (usize, usize) {
    let index = LineIndex::new(text);
    (index.byte(value.span().start()), index.byte(value.span().end()))
}

fn crate_src(path: &Path) -> Result<PathBuf> {
    path.ancestors().find(|p| p.join("Cargo.toml").is_file() && p.join("src").is_dir())
        .map(|p| p.join("src")).context("no Cargo.toml/src above transfer path")
}

fn crate_name(src: &Path) -> Result<String> {
    let manifest: toml::Value = toml::from_str(&fs::read_to_string(src.parent().unwrap().join("Cargo.toml"))?)?;
    manifest.get("lib").and_then(|v| v.get("name")).or_else(|| manifest.get("package")?.get("name"))
        .and_then(|v| v.as_str()).map(|s| s.replace('-', "_")).context("missing crate name")
}

fn extract_inline(tree: &mut Tree, module_path: &str, destination: &Path) -> Result<PathBuf> {
    let parts: Vec<_> = module_path.split("::").collect();
    ensure!(parts.len() > 1, "inline module must be named by crate::module");
    let mut found = Vec::new();
    let sources: BTreeSet<_> = tree.now.keys().filter_map(|p| crate_src(p).ok()).collect();
    for src in sources {
        if crate_name(&src)? != parts[0] { continue; }
        for decl in declarations(tree, &src)? {
            if decl.segs.iter().map(String::as_str).eq(parts[1..].iter().copied()) { found.push(decl); }
        }
    }
    ensure!(found.len() == 1, "module path must select exactly one module: {module_path}");
    let decl = found.remove(0);
    let Some((brace, _)) = decl.module.content.as_ref() else { return Ok(decl.target); };
    ensure!(path_attr(&decl.module).is_none(), "extract inline #[path] module explicitly first");
    let text = tree.text(&decl.file)?;
    let index = LineIndex::new(text);
    let start = index.byte(brace.span.open().start());
    let end = index.byte(brace.span.close().end());
    let contents = text[start+1..end-1].trim().to_string() + "\n";
    ensure!(!tree.now.contains_key(&decl.target), "inline extraction destination exists");
    let mut after = text.to_string();
    after.replace_range(text[..start].trim_end().len()..end, ";");
    tree.put(&decl.file, after);
    tree.put(&decl.target, contents);
    tree.origins.insert(decl.target.clone(), decl.file.clone());
    tree.notes.push(serde_json::json!({"kind":"inline_extraction", "module":module_path, "destination":destination}));
    Ok(decl.target)
}

/// Append inside the chosen parent, preserving inline braces. Missing parents
/// are created with public declarations; existing visibility is never widened.
fn insert_module(tree: &mut Tree, src: &Path, segs: &[String], declaration: &str) -> Result<()> {
    if segs.is_empty() {
        let root = if tree.now.contains_key(&src.join("lib.rs")) { src.join("lib.rs") } else { src.join("main.rs") };
        let text = tree.text(&root)?;
        tree.put(&root, format!("{text}\n{declaration}\n"));
        return Ok(());
    }
    if let Some(decl) = declarations(tree, src)?.into_iter().find(|d| d.segs == segs) {
        if let Some((brace, _)) = &decl.module.content {
            let text = tree.text(&decl.file)?;
            let pos = LineIndex::new(text).byte(brace.span.close().start());
            let mut after = text.to_string();
            after.insert_str(pos, &format!("\n{declaration}\n"));
            tree.put(&decl.file, after);
        } else {
            let text = tree.now.get(&decl.target).map(|b| std::str::from_utf8(b)).transpose()?.unwrap_or("");
            tree.put(&decl.target, format!("{text}\n{declaration}\n"));
        }
        return Ok(());
    }
    let (leaf, parent) = segs.split_last().unwrap();
    insert_module(tree, src, parent, &format!("pub mod {leaf};"))?;
    tree.put(&src.join(format!("{}.rs", segs.join("/"))), format!("{declaration}\n"));
    Ok(())
}

fn module_transfer(tree: &mut Tree, old: &Path, new: &Path, request: &Request) -> Result<Vec<MovePair>> {
    let src = crate_src(old)?;
    let dst = crate_src(new)?;
    let decl = declarations(tree, &src)?.into_iter().find(|d| d.target == old)
        .context("source has no module declaration in the crate tree")?;
    ensure!(decl.module.content.is_none(), "inline module must be selected by Rust path");
    let new_segs = seg_of(new, &dst).context("destination is not a Rust module file")?;
    let to_root = new_segs.is_empty();
    if to_root { root::validate(tree, &decl, &src, &dst, old, new)?; }
    let new_child_dir = if to_root { dst.clone() } else if new.file_name().is_some_and(|n| n == "mod.rs") { new.parent().unwrap().to_path_buf() } else { new.with_extension("") };
    let mut pairs = vec![MovePair { old:old.to_path_buf(), new:new.to_path_buf(), done:false }];
    if old.file_name().is_some_and(|n| n == "mod.rs") {
        // A mod.rs owns its containing directory, including non-Rust assets.
        // Expand it into disjoint file pairs so the root can become foo.rs.
        let (entries,subdirectories) = directory_entries(&decl.child_dir)?;
        if to_root {
            for relative in &subdirectories {
                let path = new_child_dir.join(relative);
                for ancestor in path.ancestors() {
                    if let Ok(meta) = fs::symlink_metadata(ancestor) {
                        ensure!(meta.is_dir() && !meta.file_type().is_symlink(),
                            "destination directory conflict: {}", ancestor.display());
                    }
                }
            }
        }
        tree.directories.push(Directory { source:decl.child_dir.clone(), destination:new_child_dir.clone(), entries, subdirectories, merge:to_root });
        for entry in walkdir::WalkDir::new(&decl.child_dir).into_iter().filter_map(|e| e.ok()) {
            ensure!(!entry.file_type().is_symlink(), "symlink in module subtree");
            if entry.file_type().is_file() && entry.path() != old {
                pairs.push(MovePair { old:entry.path().to_path_buf(),
                    new:new_child_dir.join(entry.path().strip_prefix(&decl.child_dir)?), done:false });
            }
        }
    } else if path_attr(&decl.module).is_some() {
        // A #[path] module owns declared descendants, not its containing
        // directory (which can hold unrelated siblings and the root itself).
        for child in declarations(tree, &src)?.into_iter().filter(|d| d.module.content.is_none()
            && d.segs.len() > decl.segs.len() && d.segs.starts_with(&decl.segs)) {
            let relative = child.target.strip_prefix(&decl.child_dir)
                .context("#[path] descendant outside its parent directory")?.to_path_buf();
            pairs.push(MovePair { old:child.target, new:new_child_dir.join(relative), done:false });
        }
    } else if decl.child_dir.is_dir() || tree.now.keys().any(|p| p.starts_with(&decl.child_dir)) {
        ensure!(!new_child_dir.exists(), "destination subtree already exists");
        pairs.push(MovePair { old:decl.child_dir.clone(), new:new_child_dir, done:false });
    }
    let spec = MoveSpec { old_segs:decl.segs.clone(), new_segs:new_segs.clone(),
        extern_name:crate_name(&src)?, new_extern_name:crate_name(&dst)?, crate_src:src.clone(),
        new_crate_src:dst.clone(), old_file:old.to_path_buf(), new_file:new.to_path_buf(), leaf_only:false };
    let locations: BTreeMap<_,_> = declarations(tree, &src)?.into_iter().filter(|d| d.module.content.is_none()).map(|d| (d.target, d.segs)).collect();
    for path in tree.now.keys().cloned().collect::<Vec<_>>() {
        if path.extension().is_none_or(|e| e != "rs") { continue; }
        let content = tree.text(&path)?;
        let ast = match syn::parse_file(content) {
            Ok(ast) => ast,
            Err(error) => {
                ensure!(!request.strict, "parse {}: {error}", path.display());
                tree.notes.push(serde_json::json!({"kind":"parse_refusal", "path":path, "reason":error.to_string()}));
                continue;
            }
        };
        let internal = path.starts_with(&src) && !core::is_separate_target(&path, &src, src.join("lib.rs").exists());
        let modpath = locations.get(&path).cloned().unwrap_or_else(|| seg_of(&path, &src).unwrap_or_default());
        let subtree_depth = if pairs.iter().any(|p| path.starts_with(&p.old)) { Some(modpath.len().saturating_sub(decl.segs.len())) } else { None };
        let ctx = FileCtx { internal, modpath, is_moved_file:false, subtree_depth,
            in_new_crate:if spec.cross_crate() { path.starts_with(&dst) && !core::is_separate_target(&path, &dst, dst.join("lib.rs").exists()) } else { internal } };
        let index = LineIndex::new(content);
        let mut collector = Collector { li:&index, ctx:&ctx, spec:&spec, edits:Vec::new(),
            inline_path:Vec::new(), in_visibility:false, aliases:core::use_aliases(&ast, &ctx, &spec.extern_name) };
        collector.visit_file(&ast);
        let mut edits = collector.edits;
        if to_root && subtree_depth.is_some() {
            edits.extend(root::visibility_edits(content, &ast, &ctx, &spec)?);
        }
        let mut notes = Vec::new();
        for hit in core::scan_strings(content, &ctx, &spec) {
            if request.strings { edits.push(Edit { start:hit.start, end:hit.end, old_text:hit.original, replacement:hit.suggestion }); }
            else { notes.push(serde_json::json!({"kind":"attribute_string", "path":path, "line":hit.line, "old":hit.original, "new":hit.suggestion})); }
        }
        tree.notes.extend(notes);
        if !edits.is_empty() { tree.edit(&path, edits)?; }
    }
    // Reparse after reference rewriting: no stale spans or coarse mod-tree diff.
    let decl = declarations(tree, &src)?.into_iter().find(|d| d.target == old).context("module declaration disappeared during planning")?;
    let text = tree.text(&decl.file)?;
    let (start, end) = span(text, &decl.module);
    let mut declaration = text[start..end].to_string();
    let parsed: syn::ItemMod = syn::parse_str(&declaration)?;
    let (ns, ne) = span(&declaration, &parsed.ident);
    if let Some(name) = new_segs.last() { declaration.replace_range(ns..ne, name); }
    // The moved module is now at the standard destination; the old #[path]
    // belongs to its former location and must not be carried verbatim.
    let parsed: syn::ItemMod = syn::parse_str(&declaration)?;
    let mut attrs: Vec<_> = parsed.attrs.iter().filter(|a| a.path().is_ident("path")).map(|a| span(&declaration,a)).collect();
    attrs.sort_by_key(|p| std::cmp::Reverse(p.0));
    for (s,e) in attrs { declaration.replace_range(s..e, ""); }
    let mut after = text.to_string();
    after.replace_range(start..end, "");
    tree.put(&decl.file, after);
    if to_root {
        tree.root_merges.insert(old.to_path_buf(), new.to_path_buf());
        tree.notes.push(serde_json::json!({"kind":"crate_root_merge", "source":old, "destination":new}));
    } else { insert_module(tree, &dst, &new_segs[..new_segs.len()-1], &declaration)?; }
    if spec.cross_crate() { cross_crate(tree, &spec, &pairs)?; }
    Ok(pairs)
}

fn cross_crate(tree: &mut Tree, spec: &MoveSpec, pairs: &[MovePair]) -> Result<()> {
    let mut required = BTreeSet::new();
    let mut back = Vec::new();
    for (path, bytes) in &tree.now {
        let Ok(text) = std::str::from_utf8(bytes) else { continue; };
        if pairs.iter().any(|p| path.starts_with(&p.old)) {
            if text.contains(&format!("{}::", spec.extern_name)) { back.push(path.clone()); }
        } else if !path.starts_with(&spec.new_crate_src) && (text.contains(&format!("{}::", spec.new_extern_name))
            || text.contains(&format!("use {} as ", spec.new_extern_name))) {
            if let Ok(src) = crate_src(path) { required.insert(src.parent().unwrap().join("Cargo.toml")); }
        }
    }
    let destination_manifest = spec.new_crate_src.parent().unwrap().join("Cargo.toml");
    let mut edges = Vec::new();
    let cycle = if spec.new_segs.is_empty() {
        root::cycle_path(&destination_manifest, &required, &spec.crate_src.parent().unwrap().join("Cargo.toml"), !back.is_empty())?
    } else { Vec::new() };
    for manifest in required {
        let value: toml::Value = toml::from_str(&fs::read_to_string(&manifest)?)?;
        let declared = ["dependencies","dev-dependencies"].iter().any(|table| value.get(table).and_then(|v| v.as_table()).is_some_and(|t| t.contains_key(&spec.new_extern_name) || t.contains_key(&spec.new_extern_name.replace('_',"-"))));
        if !declared { edges.push(manifest); }
    }
    tree.notes.push(serde_json::json!({"kind":"CROSS-CRATE", "source":spec.extern_name,
        "destination":spec.new_extern_name, "destination_manifest":destination_manifest,
        "missing_dependency_manifests":edges, "back_references":back,
        "cycle_risk":!back.is_empty() || !cycle.is_empty(), "dependency_cycle_path":cycle, "cargo_edits":"caller_owned"}));
    Ok(())
}

pub(crate) fn compute(root: &Path, request: &Request) -> Result<MoveEdit> {
    let canonical_root = root.canonicalize()?;
    let root = canonical_root.as_path();
    ensure!(!request.moves.is_empty(), "at least one transfer is required");
    let mut tree = Tree::default();
    for entry in entries(root) {
        if entry.path().extension().is_some_and(|e| e == "rs") && entry.file_type().is_file() { tree.load(entry.path())?; }
    }
    if request.modules {
        // Compute each semantic step against the virtual result of the preceding
        // one; only the final plan is published. No broken intermediate tree.
        let mut all_pairs = Vec::new();
        for pair in &request.moves {
            let new = absolute(&pair.destination, root)?;
            let old = if Path::new(&pair.source).is_absolute() { absolute(&pair.source, root)? }
                else { extract_inline(&mut tree, &pair.source, &new)? };
            ensure!(old != new && !new.starts_with(old.with_extension("")), "transfer into itself or its subtree");
            let root_merge = new.file_name().is_some_and(|n| n == "lib.rs") && crate_src(&new)?.join("lib.rs") == new;
            ensure!(root_merge || (!tree.now.contains_key(&new) && !new.exists()), "destination already exists: {}", new.display());
            let pairs = module_transfer(&mut tree, &old, &new, request)?;
            // Paths are rebased once for the whole batch below, on the original
            // filesystem. Keep logical origins until every module is rewritten.
            all_pairs.extend(pairs);
        }
        validate_pairs(&all_pairs)?;
        rebase(&mut tree, &all_pairs, root, request)?;
        tree.relocate(&all_pairs)?;
    } else {
        let mut pairs = Vec::new();
        for pair in &request.moves {
            let old = absolute(&pair.source, root)?;
            let new = absolute(&pair.destination, root)?;
            ensure!(old != new && !new.starts_with(&old), "transfer into itself or its subtree");
            pairs.push(MovePair::from_args(&old, &new)?);
        }
        validate_pairs(&pairs)?;
        rebase(&mut tree, &pairs, root, request)?;
        tree.relocate(&pairs)?;
    }
    Ok(tree.finish())
}

fn validate_pairs(pairs: &[MovePair]) -> Result<()> {
    for (i,a) in pairs.iter().enumerate() {
        for b in &pairs[..i] {
            ensure!(!a.old.starts_with(&b.old) && !b.old.starts_with(&a.old)
                && !a.new.starts_with(&b.new) && !b.new.starts_with(&a.new)
                && !a.new.starts_with(&b.old) && !b.new.starts_with(&a.old),
                "overlapping or chained transfer pairs are refused");
        }
    }
    Ok(())
}

pub(crate) fn write(edit: &MoveEdit) -> Result<Vec<PathBuf>, super::ApplyFailure> { publish::write(edit) }
