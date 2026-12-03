//! Complete the source-side coverage of the fork's item/crate mover. Queries
//! use declaration identity, not a textual replacement of a spelling. Keep the
//! compensation here while the daemon and the fork have separate consumers.
use std::path::Path;

use anyhow::{Result, bail, ensure};
use ra_ap_hir::{self as hir, HasSource, Semantics};
use ra_ap_ide::{Analysis, FilePosition, RootDatabase, SourceChange};
use ra_ap_ide_db::text_edit::TextEdit;
use ra_ap_syntax::{ast::{self, HasName, HasVisibility}, AstNode, SyntaxKind, TextRange, TextSize};
use ra_ap_vfs::{FileId, Vfs};

use super::{FileRewrite, MoveEdit, MoverRequest, REFUSED, TextChange};
use super::super::position;

fn module(db: &RootDatabase, path: &str) -> Result<hir::Module> {
    let mut parts = path.split("::");
    let head = parts.next().unwrap_or("");
    let tail: Vec<_> = parts.collect();
    let mut found = Vec::new();
    for krate in hir::Crate::all(db) {
        if !krate.display_name(db).is_some_and(|n| n.crate_name().to_string() == head) {
            continue;
        }
        let mut current = Some(krate.root_module(db));
        for name in &tail {
            current = current.and_then(|m| m.children(db).find(|m| m.name(db).is_some_and(|n| n.as_str() == *name)));
        }
        if let Some(m) = current {
            if !found.contains(&m) { found.push(m); }
        }
    }
    if tail.is_empty() && found.len() > 1 {
        let candidates = found.clone();
        found.retain(|m| !m.krate(db).dependencies(db).iter().any(|d| candidates.iter().any(|c| c.krate(db) == d.krate)));
    }
    ensure!(found.len() == 1, "{REFUSED} resolve module `{path}` unambiguously");
    Ok(found[0])
}

/// SyntaxEditor::last_child_of puts an insertion *after* the closing brace of
/// an ItemList. Re-anchor the insertion before that brace, for populated inline
/// modules as well as empty ones. File modules have no such boundary.
pub(super) fn inline_destination(db: &RootDatabase, request: &MoverRequest, mut change: SourceChange) -> Result<SourceChange> {
    let MoverRequest::MoveItem { destination, .. } = request else { return Ok(change) };
    let source = module(db, destination)?.definition_source(db);
    if let hir::ModuleSource::Module(m) = source.value {
        let list = m.item_list().ok_or_else(|| anyhow::anyhow!("destination has no item list"))?;
        let close = list.r_curly_token().ok_or_else(|| anyhow::anyhow!("destination has no closing brace"))?;
        let file = source.file_id.original_file(db).file_id(db);
        if let Some((edits, _)) = change.source_file_edits.get_mut(&file) {
            let mut builder = TextEdit::builder();
            for edit in edits.iter() {
                let range = if edit.delete.is_empty() && edit.delete.start() == list.syntax().text_range().end() {
                    TextRange::empty(close.text_range().start())
                } else { edit.delete };
                builder.replace(range, edit.insert.clone());
            }
            *edits = builder.finish();
        }
    }
    Ok(change)
}

/// A range unaffected by the fork's diff can be addressed in the resulting
/// text. Covered ranges already belong to that diff and must not be rewritten
/// a second time (notably aliases and grouped imports).
fn mapped(range: TextRange, file: FileId, change: &SourceChange) -> Option<TextRange> {
    let mut shift: i64 = 0;
    if let Some((edits, _)) = change.source_file_edits.get(&file) {
        for e in edits.iter() {
            if !e.delete.is_empty() && e.delete.intersect(range).is_some_and(|r| !r.is_empty()) {
                return None;
            }
            if e.delete.is_empty() && range.contains(e.delete.start()) && range.start() != e.delete.start() {
                return None;
            }
            if e.delete.end() <= range.start() {
                shift += e.insert.len() as i64 - u32::from(e.delete.len()) as i64;
            }
        }
    }
    Some(TextRange::new(TextSize::new((u32::from(range.start()) as i64 + shift) as u32), TextSize::new((u32::from(range.end()) as i64 + shift) as u32)))
}

fn replace(edit: &mut MoveEdit, path: &Path, before: &str, patches: Vec<(TextRange, String)>) -> Result<()> {
    if patches.is_empty() { return Ok(()); }
    let index = match edit.files.iter().position(|f| f.path == path) {
        Some(i) => i,
        None => {
            edit.files.push(FileRewrite { path: path.to_owned(), before: before.to_owned(), after: before.to_owned(), changes: Vec::new() });
            edit.files.len() - 1
        }
    };
    let file = &mut edit.files[index];
    let mut patches = patches;
    patches.sort_by_key(|(r, _)| (r.start(), r.end()));
    patches.dedup();
    ensure!(patches.windows(2).all(|w| w[0].0.end() <= w[1].0.start()), "overlapping source-side mover repairs");
    for (range, text) in patches.into_iter().rev() {
        file.after.replace_range(usize::from(range.start())..usize::from(range.end()), &text);
    }
    // A repaired file is a complete replacement against the same original
    // text: the preview describes exactly what the checked writer publishes.
    file.changes = vec![TextChange { line: 1, deleted: file.before.clone(), inserted: file.after.clone() }];
    Ok(())
}

// Token-tree paths have no ast::Path. Only accept an ordinary contiguous path,
// stopping at `$`, generic arguments and other macro syntax.
fn previous_code(token: &ra_ap_syntax::SyntaxToken) -> Option<ra_ap_syntax::SyntaxToken> {
    let mut previous = token.prev_token();
    while previous.as_ref().is_some_and(|t| t.kind().is_trivia()) {
        previous = previous.unwrap().prev_token();
    }
    previous
}

fn token_path(token: &ra_ap_syntax::SyntaxToken) -> (TextRange, String) {
    let mut start = token.clone();
    loop {
        let Some(mut colon) = previous_code(&start).filter(|t| t.text() == "::" || t.text() == ":") else { break };
        if colon.text() == ":" {
            let Some(first) = previous_code(&colon).filter(|t| t.text() == ":") else { break };
            colon = first;
        }
        let segment = previous_code(&colon);
        if let Some(segment) = segment.filter(|t| matches!(t.kind(), SyntaxKind::IDENT | SyntaxKind::CRATE_KW | SyntaxKind::SELF_KW | SyntaxKind::SUPER_KW)) {
            start = segment;
        } else {
            // Include an absolute prefix too. Non-path syntax before `::`
            // (generics, metavariables) is refused by the caller.
            start = colon;
            break;
        }
    }
    let range = TextRange::new(start.text_range().start(), token.text_range().end());
    let mut text = String::new();
    let mut current = Some(start);
    while let Some(t) = current {
        text.push_str(t.text());
        if t == *token { break; }
        current = t.next_token();
    }
    (range, text)
}

pub(super) fn complete(analysis: &Analysis, db: &RootDatabase, vfs: &Vfs, root: &Path, request: &MoverRequest, change: &SourceChange, edit: &mut MoveEdit) -> Result<()> {
    let sema = Semantics::new(db);
    let (wanted, leaf, destination) = match request {
        MoverRequest::MoveItem { item, destination } => {
            let (parent, leaf) = item.rsplit_once("::").ok_or_else(|| anyhow::anyhow!("item has no module"))?;
            let src = module(db, parent)?;
            let def = src.declarations(db).into_iter().find(|d| d.name(db).is_some_and(|n| n.as_str() == leaf))
                .ok_or_else(|| anyhow::anyhow!("item has no declaration"))?;
            (def, leaf, Some(module(db, destination)?))
        }
        MoverRequest::RenameCrate { crate_name, .. } => (hir::ModuleDef::Module(module(db, crate_name)?), crate_name.as_str(), None),
        MoverRequest::Transfer(_) | MoverRequest::Rename { .. } => return Ok(()),
    };
    // Navigation identifies source tokens in cfg(test) and alternate target
    // identities, just as position::collect_library_refs does for library uses.
    let mut query = ra_ap_ide_db::symbol_index::Query::new(match request {
        MoverRequest::MoveItem { item, .. } => item.clone(),
        MoverRequest::RenameCrate { crate_name, .. } => crate_name.clone(),
        _ => unreachable!(),
    });
    query.exact();
    let navs = analysis.symbol_search(query, usize::MAX)?;
    let keys: Vec<_> = navs.iter().filter(|n| n.name.as_str() == leaf).map(position::nav_key).collect();
    for file in position::project_rust_files(db, vfs, root) {
        let before = analysis.file_text(file)?;
        if !before.contains(leaf) { continue; }
        let tree = sema.parse_guess_edition(file);
        let Some(path) = vfs.file_path(file).as_path() else { continue };
        let path: &Path = path.as_ref();
        let mut patches = Vec::new();
        for token in tree.syntax().descendants_with_tokens().filter_map(|e| e.into_token()).filter(|t| t.kind() == SyntaxKind::IDENT && t.text().trim_start_matches("r#") == leaf) {
            let parent = token.parent().unwrap();
            let in_tree = ast::TokenTree::can_cast(parent.kind());
            let (range, spelling) = if in_tree { token_path(&token) } else if let Some(path) = parent.ancestors().find_map(ast::Path::cast) {
                (path.syntax().text_range(), path.syntax().text().to_string())
            } else { continue };
            if mapped(range, file, change).is_none() { continue; }
            let probe = FilePosition { file_id: file, offset: token.text_range().start() + TextSize::new(1.min(token.text().len() as u32 - 1)) };
            let targets = analysis.goto_definition(probe, &position::goto_config())?;
            let by_identity = targets.is_some_and(|info| info.info.iter().any(|n| keys.contains(&position::nav_key(n))));
            let mut resolved = if in_tree {
                // Macro definition tokens can be resolved by their expansions;
                // a speculative lookup is only used to detect an unsafe hole,
                // never as permission to edit hygiene-sensitive source.
                sema.descend_into_macros_exact(token.clone()).into_iter().any(|t| {
                    t.parent().and_then(|p| p.ancestors().find_map(ast::Path::cast))
                        .and_then(|p| sema.resolve_path(&p)) == Some(hir::PathResolution::Def(wanted))
                })
            } else {
                parent.ancestors().find_map(ast::Path::cast).and_then(|p| sema.resolve_path(&p)) == Some(hir::PathResolution::Def(wanted))
            };
            if in_tree && let Some(rules) = parent.ancestors().find_map(ast::MacroRules::cast) {
                let verified = body_reference(&sema, db, vfs, root, &rules, &spelling, wanted)?;
                ensure!(!(by_identity || resolved) || verified, "{REFUSED} move: macro body cannot be verified at every invocation");
                resolved = verified;
            }
            if !by_identity && !resolved {
                if in_tree && sema.scope(&parent).and_then(|s| s.speculative_resolve(&ast::make::path_from_text(&spelling))) == Some(hir::PathResolution::Def(wanted)) {
                    bail!("{REFUSED} {}: cannot verify macro token `{spelling}` at {}:{}; no source edits were written", request.describe(), path.display(), u32::from(token.text_range().start()));
                }
                continue;
            }
            if in_tree {
                let start = tree.syntax().token_at_offset(range.start()).right_biased().unwrap();
                ensure!(!previous_code(&start).is_some_and(|t| t.text() == "$"), "{REFUSED} move: macro metavariable path `{spelling}` cannot be respelled safely");
                let parsed = ast::make::path_from_text(&spelling);
                let normalized = parsed.syntax().text().to_string();
                ensure!(normalized == spelling && !spelling.contains('$'), "{REFUSED} move: unsupported macro path `{spelling}`");
            }
            // A proc macro's input is arbitrary data even if it happens to look
            // like a Rust path. Without expansion there is no semantic proof.
            if in_tree && let Some(call) = parent.ancestors().find_map(ast::MacroCall::cast) {
                if sema.resolve_macro_call(&call).is_some_and(|m| m.is_proc_macro()) && sema.expand_macro_call(&call).is_none() {
                    bail!("{REFUSED} {}: opaque proc-macro input at {}; no source edits were written", request.describe(), path.display());
                }
            }
            let replacement = match request {
                MoverRequest::RenameCrate { new_name, .. } => new_name.clone(),
                MoverRequest::MoveItem { .. } => {
                    let dst = destination.unwrap();
                    let caller = sema.scope(&parent).ok_or_else(|| anyhow::anyhow!("reference has no scope"))?.krate();
                    let prefix = if caller == dst.krate(db) { "crate".to_owned() } else {
                        caller.dependencies(db).into_iter().find(|d| d.krate == dst.krate(db)).map(|d| d.name.as_str().to_owned())
                            .ok_or_else(|| anyhow::anyhow!("{REFUSED} move: target cannot depend on destination"))?
                    };
                    std::iter::once(prefix).chain(dst.path_segments(db).map(|n| n.as_str().to_owned())).chain(std::iter::once(leaf.to_owned())).collect::<Vec<_>>().join("::")
                }
                _ => unreachable!(),
            };
            // Bare aliases remain bound by their rewritten import. A bare
            // direct use is safe to qualify only when it names this definition.
            let range = if matches!(request, MoverRequest::RenameCrate { .. }) { token.text_range() } else { range };
            if let Some(range) = mapped(range, file, change) { patches.push((range, replacement)); }
        }
        replace(edit, path, &before, patches)?;
    }
    if let Some(dst) = destination { repair_fields(db, vfs, wanted, dst, edit)?; }
    edit.files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(())
}

/// Moving a type into a child must retain its fields' original visibility
/// domain: the parent and its descendants. An impl left in that parent is
/// legal Rust and still needs field access. Do not silently widen sibling or
/// cross-crate moves; those require an explicit field visibility decision.
fn repair_fields(db: &RootDatabase, vfs: &Vfs, def: hir::ModuleDef, dst: hir::Module, edit: &mut MoveEdit) -> Result<()> {
    let node = match def {
        hir::ModuleDef::Adt(hir::Adt::Struct(s)) => s.source(db).map(|s| s.value.syntax().clone()),
        hir::ModuleDef::Adt(hir::Adt::Union(s)) => s.source(db).map(|s| s.value.syntax().clone()),
        _ => return Ok(()),
    };
    let Some(node) = node else { return Ok(()) };
    let fields = |node: &ra_ap_syntax::SyntaxNode| -> Vec<ra_ap_syntax::SyntaxNode> {
        node.children().find_map(ast::RecordFieldList::cast)
            .map(|l| l.fields().map(|f| f.syntax().clone()).collect())
            .or_else(|| node.children().find_map(ast::TupleFieldList::cast)
                .map(|l| l.fields().map(|f| f.syntax().clone()).collect()))
            .unwrap_or_default()
    };
    let src = def.module(db).unwrap();
    // Cross-crate moves carry impls and widen fields in the fork itself.
    if src.krate(db) != dst.krate(db) { return Ok(()); }
    let original = fields(&node);
    let semantic_fields = match def {
        hir::ModuleDef::Adt(hir::Adt::Struct(s)) => s.fields(db),
        hir::ModuleDef::Adt(hir::Adt::Union(s)) => s.fields(db),
        _ => unreachable!(),
    };
    ensure!(semantic_fields.len() == original.len(), "{REFUSED} move type: cfg-dependent field layout cannot be verified");
    let mut private = Vec::new();
    for (i, field) in semantic_fields.iter().enumerate() {
        use hir::HasVisibility;
        let hir::Visibility::Module(domain, _) = field.visibility(db) else { continue };
        let domain: hir::Module = domain.into();
        ensure!(dst.path_to_root(db).contains(&domain), "{REFUSED} move type: fields would change their visibility domain; make their visibility explicit first");
        let path = std::iter::once("crate".to_owned()).chain(domain.path_segments(db).map(|n| n.as_str().to_owned())).collect::<Vec<_>>().join("::");
        let visibility = if path == "crate" { "pub(crate)".to_owned() } else { format!("pub(in {path})") };
        private.push((i, visibility));
    }
    if private.is_empty() { return Ok(()); }
    let source = dst.definition_source(db);
    let file = source.file_id.original_file(db).file_id(db);
    let path = vfs.file_path(file).as_path().ok_or_else(|| anyhow::anyhow!("destination has no disk path"))?;
    let path: &Path = path.as_ref();
    let index = edit.files.iter().position(|f| f.path == path).ok_or_else(|| anyhow::anyhow!("destination not edited"))?;
    let after = edit.files[index].after.clone();
    let tree = ra_ap_syntax::SourceFile::parse(&after, ra_ap_syntax::Edition::CURRENT).tree();
    let inline_names = |node: &ra_ap_syntax::SyntaxNode| -> Vec<String> {
        node.ancestors().skip(1).filter_map(ast::Module::cast).filter_map(|m| m.name().map(|n| n.text().to_string())).collect()
    };
    let expected = match source.value {
        hir::ModuleSource::Module(m) => {
            let mut names = vec![m.name().unwrap().text().to_string()];
            names.extend(inline_names(m.syntax()));
            names
        }
        _ => Vec::new(),
    };
    let name = def.name(db).unwrap();
    let candidates: Vec<_> = tree.syntax().descendants().filter(|n| {
        let named = ast::Struct::cast(n.clone()).and_then(|s| s.name())
            .or_else(|| ast::Union::cast(n.clone()).and_then(|s| s.name()));
        named.is_some_and(|n| n.text() == name.as_str()) && inline_names(n) == expected
    }).collect();
    ensure!(candidates.len() == 1, "cannot locate relocated fields unambiguously");
    let moved = fields(&candidates[0]);
    ensure!(moved.len() == original.len(), "relocated field layout changed");
    let patches = private.into_iter().map(|(i, visibility)| {
        let field = &moved[i];
        let range = ast::AnyHasVisibility::cast(field.clone()).and_then(|f| f.visibility())
            .map(|v| v.syntax().text_range()).unwrap_or_else(|| {
                let anchor = field.children_with_tokens().find(|n| !n.kind().is_trivia() && !matches!(n.kind(), SyntaxKind::ATTR | SyntaxKind::DOC_COMMENT)).unwrap();
                TextRange::empty(anchor.text_range().start())
            });
        let text = if range.is_empty() { format!("{visibility} ") } else { visibility.clone() };
        (range, text)
    }).collect();
    let before = edit.files[index].before.clone();
    replace(edit, path, &before, patches)
}

/// A definition-body token is absent from source-side usages. Verify its
/// meaning in every local invocation before changing the shared definition.
/// Exported and uninstantiated macros cannot be proved by this workspace.
fn body_reference(sema: &Semantics<'_, RootDatabase>, db: &RootDatabase, vfs: &Vfs, root: &Path, rules: &ast::MacroRules, spelling: &str, wanted: hir::ModuleDef) -> Result<bool> {
    use ra_ap_syntax::ast::HasAttrs;
    let exported = rules.attrs().any(|a| a.syntax().text().to_string().contains("macro_export"));
    let Some(mac) = sema.to_def(&ast::Macro::MacroRules(rules.clone())) else { return Ok(false) };
    let mut found = false;
    let mut uncertain = false;
    for file in position::project_rust_files(db, vfs, root) {
        use ra_ap_ide_db::base_db::SourceDatabase;
        if !db.file_text(file).text(db).contains(rules.name().unwrap().text()) { continue; }
        let tree = sema.parse_guess_edition(file);
        for call in tree.syntax().descendants().filter_map(ast::MacroCall::cast) {
            if sema.resolve_macro_call(&call) != Some(mac) { continue; }
            let Some(expansion) = sema.expand_macro_call(&call) else { uncertain = true; continue };
            let mut matched = false;
            for path in expansion.value.descendants().filter_map(ast::Path::cast) {
                let key = |node: &ra_ap_syntax::SyntaxNode| node.descendants_with_tokens().filter_map(|e| e.into_token()).filter(|t| !t.kind().is_trivia()).map(|t| t.text().to_owned()).collect::<String>();
                if key(path.syntax()) != key(ast::make::path_from_text(spelling).syntax()) { continue; }
                matched = true;
                if sema.resolve_path(&path) == Some(hir::PathResolution::Def(wanted)) { found = true; }
                else { uncertain = true; }
            }
            if !matched { uncertain = true; }
        }
    }
    ensure!(!found || (!uncertain && !exported), "{REFUSED} move: macro body has ambiguous or external invocations; no source edits were written");
    Ok(found)
}

#[cfg(test)]
mod tests;
