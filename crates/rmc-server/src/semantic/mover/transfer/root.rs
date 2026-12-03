//! A module directory becoming another library's root. Both roots are rewritten
//! in their original scopes and their relative paths rebased before merging.
use super::*;

pub(super) fn validate(tree: &Tree, decl: &Declaration, src: &Path, dst: &Path, old: &Path, new: &Path) -> Result<()> {
    ensure!(src != dst && old.file_name().is_some_and(|n| n == "mod.rs") && new == dst.join("lib.rs"),
        "crate-root extraction requires mod.rs -> another crate's src/lib.rs");
    ensure!(matches!(decl.module.vis, syn::Visibility::Public(_)),
        "crate-root visibility conflict: source module must be public");
    ensure!(decl.module.attrs.iter().all(|a| a.path().is_ident("path")),
        "crate-root attribute conflict: source declaration attributes need an explicit placement");
    ensure!(tree.now.contains_key(new), "destination library root must exist");
    for child in declarations(tree, src)?.iter().filter(|d| d.segs.starts_with(&decl.segs) && d.module.content.is_none()) {
        ensure!(child.target.starts_with(&decl.child_dir),
            "crate-root descendant outside module directory: {}", child.target.display());
    }
    merge(tree.text(old)?, tree.text(new)?)?;
    Ok(())
}

// Conservatively check bindings in both namespaces, including imports. Glob
// imports and opaque item macros cannot supply a complete binding inventory.
fn names(file: &syn::File) -> Result<BTreeSet<String>> {
    fn imports(tree: &syn::UseTree, parent: Option<&syn::Ident>, out: &mut BTreeSet<String>) -> Result<()> {
        match tree {
            syn::UseTree::Path(p) => imports(&p.tree, Some(&p.ident), out)?,
            syn::UseTree::Group(g) => for t in &g.items { imports(t, parent, out)?; },
            syn::UseTree::Name(n) => { if let Some(n) = if n.ident == "self" { parent } else { Some(&n.ident) } { out.insert(n.to_string()); } },
            syn::UseTree::Rename(r) => { if r.rename != "_" { out.insert(r.rename.to_string()); } },
            syn::UseTree::Glob(_) => anyhow::bail!("crate-root name conflict cannot be checked through a glob import"),
        }
        Ok(())
    }
    let mut out = BTreeSet::new();
    for item in &file.items {
        let ident = match item {
            syn::Item::Const(i) => Some(&i.ident),
            syn::Item::Enum(i) => Some(&i.ident),
            syn::Item::ExternCrate(i) => Some(i.rename.as_ref().map(|(_, n)| n).unwrap_or(&i.ident)),
            syn::Item::Fn(i) => Some(&i.sig.ident),
            syn::Item::Mod(i) => Some(&i.ident),
            syn::Item::Static(i) => Some(&i.ident),
            syn::Item::Struct(i) => Some(&i.ident),
            syn::Item::Trait(i) => Some(&i.ident),
            syn::Item::TraitAlias(i) => Some(&i.ident),
            syn::Item::Type(i) => Some(&i.ident),
            syn::Item::Union(i) => Some(&i.ident),
            syn::Item::Macro(i) => Some(i.ident.as_ref().context("crate-root names cannot be checked through an item macro")?),
            syn::Item::Use(i) => { imports(&i.tree, None, &mut out)?; None },
            syn::Item::ForeignMod(i) => {
                for item in &i.items {
                    let ident = match item {
                        syn::ForeignItem::Fn(i) => &i.sig.ident,
                        syn::ForeignItem::Static(i) => &i.ident,
                        syn::ForeignItem::Type(i) => &i.ident,
                        _ => anyhow::bail!("unsupported foreign item for crate-root name conflict checking"),
                    };
                    out.insert(ident.to_string());
                }
                None
            },
            syn::Item::Impl(_) => None,
            _ => anyhow::bail!("unsupported crate-root item for name conflict checking"),
        };
        if let Some(ident) = ident { out.insert(ident.to_string().trim_start_matches("r#").to_string()); }
    }
    Ok(out.into_iter().map(|n| n.trim_start_matches("r#").to_string()).collect())
}

pub(super) fn merge(source: &str, destination: &str) -> Result<String> {
    let ast = syn::parse_file(source)?;
    let dst = syn::parse_file(destination)?;
    ensure!(ast.shebang.is_none() && dst.shebang.is_none(), "crate-root shebang needs explicit placement");
    let incoming = names(&ast)?;
    let existing = names(&dst)?;
    let conflicts: Vec<_> = incoming.intersection(&existing).collect();
    ensure!(conflicts.is_empty(), "crate-root name conflict: {conflicts:?}");
    let mut body = source.to_string();
    let mut docs = String::new();
    let mut ranges = Vec::new();
    for attr in &ast.attrs {
        ensure!(attr.path().is_ident("doc"), "crate-root inner attribute conflict: only module documentation can be merged");
        let (s,e) = span(source, attr);
        docs.push_str(&source[s..e]); docs.push('\n');
        ranges.push((s,e));
    }
    for (s,e) in ranges.into_iter().rev() { body.replace_range(s..e, ""); }
    Ok(format!("{docs}{destination}\n{body}"))
}

pub(super) fn visibility_edits(text: &str, ast: &syn::File, ctx: &FileCtx, spec: &MoveSpec) -> Result<Vec<Edit>> {
    struct Vis<'a> { text: &'a str, spec: &'a MoveSpec, depth: usize, edits: Vec<Edit>, error: Option<String> }
    impl<'a, 'ast> Visit<'ast> for Vis<'a> {
        fn visit_item_mod(&mut self, module: &'ast syn::ItemMod) {
            self.visit_visibility(&module.vis);
            if let Some((_, items)) = &module.content {
                self.depth += 1;
                for item in items { self.visit_item(item); }
                self.depth -= 1;
            }
        }
        fn visit_visibility(&mut self, vis: &'ast syn::Visibility) {
            let syn::Visibility::Restricted(r) = vis else { return; };
            let segs: Vec<_> = r.path.segments.iter().map(|s| s.ident.to_string()).collect();
            match segs.first().map(String::as_str) {
                Some("self") => {},
                Some("super") if segs.len() <= self.depth => {},
                Some("crate") if segs.len() == 1 => {},
                Some("crate") if segs[1..].starts_with(&self.spec.old_segs) => {
                    let tail = &segs[1+self.spec.old_segs.len()..];
                    let replacement = if tail.is_empty() { "crate".to_string() } else { format!("crate::{}",tail.join("::")) };
                    let (start,end) = span(self.text, &r.path);
                    self.edits.push(Edit { start, end, old_text:self.text[start..end].to_string(), replacement });
                },
                _ => self.error = Some(format!("crate-root visibility conflict at {:?}: restriction escapes the moved tree", vis.span().start())),
            }
        }
    }
    let mut visitor = Vis { text, spec, depth:ctx.subtree_depth.unwrap(), edits:Vec::new(), error:None };
    visitor.visit_file(ast);
    ensure!(visitor.error.is_none(), "{}", visitor.error.unwrap_or_default());
    Ok(visitor.edits)
}

/// Follow local Cargo edges without invoking metadata (which could write a
/// lockfile during preview). Report a possible cycle closed by a required edge
/// into the destination, including edges already present before the move.
pub(super) fn cycle_path(destination: &Path, required: &BTreeSet<PathBuf>, source: &Path, back: bool) -> Result<Vec<PathBuf>> {
    fn dependencies(manifest: &Path) -> Result<Vec<PathBuf>> {
        let value: toml::Value = toml::from_str(&fs::read_to_string(manifest)?)?;
        let workspace = core::find_workspace_root(manifest.parent().unwrap());
        let inherited = workspace.as_ref().map(|root| fs::read_to_string(root.join("Cargo.toml")))
            .transpose()?.map(|s| toml::from_str::<toml::Value>(&s)).transpose()?;
        let mut out = Vec::new();
        fn tables(value: &toml::Value, manifest: &Path, workspace: Option<&Path>, inherited: Option<&toml::Value>, out: &mut Vec<PathBuf>) {
            for table in ["dependencies", "dev-dependencies", "build-dependencies"] {
                let Some(deps) = value.get(table).and_then(|v| v.as_table()) else { continue; };
                for (name, dep) in deps {
                    let (dep, base) = if dep.get("workspace").and_then(|v| v.as_bool()) == Some(true) {
                        let Some(dep) = inherited.and_then(|v| v.get("workspace"))
                            .and_then(|v| v.get("dependencies")).and_then(|v| v.get(name)) else { continue; };
                        (dep, workspace.unwrap())
                    } else { (dep, manifest.parent().unwrap()) };
                    if let Some(path) = dep.get("path").and_then(|v| v.as_str()) {
                        out.push(canonicalize_new(&base.join(path).join("Cargo.toml")));
                    }
                }
            }
            if let Some(targets) = value.get("target").and_then(|v| v.as_table()) {
                for target in targets.values() { tables(target, manifest, workspace, inherited, out); }
            }
        }
        tables(&value, manifest, workspace.as_deref(), inherited.as_ref(), &mut out);
        Ok(out)
    }
    fn visit(manifest: &Path, destination: &Path, required: &BTreeSet<PathBuf>, source: &Path, back: bool,
        seen: &mut BTreeSet<PathBuf>, path: &mut Vec<PathBuf>) -> Result<bool> {
        if !seen.insert(manifest.to_path_buf()) { return Ok(false); }
        path.push(manifest.to_path_buf());
        if manifest != destination && required.contains(manifest) {
            path.push(destination.to_path_buf());
            return Ok(true);
        }
        let mut edges = dependencies(manifest)?;
        if manifest == destination && back { edges.push(source.to_path_buf()); }
        for edge in edges.into_iter().filter(|p| p.is_file()) {
            if visit(&edge, destination, required, source, back, seen, path)? { return Ok(true); }
        }
        path.pop();
        Ok(false)
    }
    let mut path = Vec::new();
    visit(destination, destination, required, source, back, &mut BTreeSet::new(), &mut path)?;
    Ok(path)
}
