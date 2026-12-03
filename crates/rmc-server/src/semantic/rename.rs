//! Symbol renaming via rust-analyzer

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use ra_ap_ide::{
    Analysis, FilePosition, Query, RenameConfig, SourceChange,
};
use ra_ap_vfs::Vfs;

use super::position;
pub(crate) mod plan;

/// A single text edit to apply to a file
#[derive(Debug, Clone)]
pub(crate) struct RenameEdit {
    pub file_path: PathBuf,
    pub start_line: u32,
    pub start_column: u32,
    pub end_line: u32,
    pub end_column: u32,
    pub new_text: String,
}

impl std::fmt::Display for RenameEdit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}:{}:{}-{}:{} → {:?}",
            self.file_path.display(),
            self.start_line,
            self.start_column,
            self.end_line,
            self.end_column,
            self.new_text,
        )
    }
}

/// Preview of a rename operation
#[derive(Debug, Clone, Default)]
pub(crate) struct RenamePreview {
    pub edits: Vec<RenameEdit>,
    pub plan: super::mover::MoveEdit,
}

/// Rename the symbol at the given symbol-name. Returns a preview without touching disk.
///
/// Resolves the symbol by name first; fails if multiple symbols match (ambiguous rename
/// is dangerous). Use rename_by_position to disambiguate.
///
/// # Which declarations a name has: `find_definition`'s answer
///
/// The declarations are found exactly as `find_definition` with `exact=true`
/// finds them ([`position::symbol_search_within`]): the index's full-name
/// query, a `Type::method` / `Trait::method` path through the type, and the
/// fields the index does not carry, from the word index's candidate files.
/// Before (plan item `no-brute-sweeps`, 2026-11-27) this was a *fuzzy* index
/// query cut at 50 and filtered for the name afterwards, which
///
/// - answered "No exact match" for a name declared in the project whenever
///   fifty longer names holding its letters sorted ahead of it — the crowding
///   `position::index_navs` describes (`spawn` behind fifty test functions);
/// - never matched a path (`App::new`, `crate_a::Widget`): the whole path was
///   compared with the leaf name;
/// - never found a field: the index does not carry fields, so renaming one by
///   name answered "No symbol found", the words a misspelling gets.
///
/// # Cost
///
/// That of `find_definition`: index lookups, plus — for a name the index has
/// no full match of, or that may also be a field — lexing the files the word
/// index has the name in and a `find_all_refs` per not-yet-covered occurrence
/// there, bounded by `budget`. No other file is read. An answer the budget cut
/// is refused rather than renamed on: which declarations exist is exactly
/// what it could not finish saying.
pub(crate) fn rename_by_name(
    analysis: &Analysis,
    db: &ra_ap_ide::RootDatabase,
    vfs: &Vfs,
    words: &super::word_index::WordIndex,
    symbol_name: &str,
    new_name: &str,
    budget: position::SweepBudget,
) -> Result<RenamePreview> {
    let found =
        position::symbol_search_within(analysis, db, vfs, words, symbol_name, 50, true, budget)?;
    if let Some(why) = &found.incomplete {
        anyhow::bail!(
            "Cannot tell which declarations '{symbol_name}' has: {why}. Pass file_path, line, \
             and column of the one to rename."
        );
    }
    let leaf = symbol_name.rsplit("::").next().unwrap_or(symbol_name);

    let target = match found.locations.as_slice() {
        [] => {
            // Fuzzy candidates are listed from the index alone — no sweep, no
            // reference search: a hint, not an answer.
            let symbols = analysis
                .symbol_search(Query::new(symbol_name.to_string()), 50)
                .context("symbol_search query failed")?;
            if symbols.is_empty() {
                anyhow::bail!("No symbol found matching '{}'", symbol_name);
            }
            let fuzzy: Vec<_> = symbols.iter().collect();
            let locs = format_nav_candidates(vfs, &analysis, &fuzzy);
            anyhow::bail!(
                "No exact match for '{}'. Found {} fuzzy candidates. rename_symbol matches the leaf symbol name; use file_path, line, and column to disambiguate a candidate.\n{}",
                symbol_name,
                symbols.len(),
                locs
            )
        }
        [single] => single,
        multiple => {
            let locs = multiple
                .iter()
                .map(|location| {
                    let path = location.file_path.display();
                    let (line, column) = (location.line, location.column);
                    format!(
                        "  - {path}:{line}:{column} ({leaf}) - rerun with file_path=\"{path}\", line={line}, column={column}"
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            anyhow::bail!(
                "Ambiguous symbol '{}': {} exact matches.\n{}",
                symbol_name,
                multiple.len(),
                locs
            )
        }
    };

    // One character into the identifier, not at its first byte: a field asked
    // at its first character answers nothing in rust-analyzer (see
    // `position::collect_by_token_scan`). Single-character names have no inside.
    let column = if leaf.chars().count() > 1 {
        target.column + leaf.chars().next().unwrap().len_utf8() as u32
    } else {
        target.column
    };
    rename_by_position(
        analysis,
        vfs,
        &target.file_path,
        target.line,
        column,
        leaf,
        new_name,
    )
}

fn nav_position(
    analysis: &ra_ap_ide::Analysis,
    nav: &ra_ap_ide::NavigationTarget,
) -> Result<(u32, u32)> {
    let line_index = analysis.file_line_index(nav.file_id)?;
    let offset = nav.focus_range.unwrap_or(nav.full_range).start();
    let line_col = line_index.line_col(offset);

    Ok((line_col.line + 1, line_col.col + 1))
}

fn format_nav_candidates(
    vfs: &Vfs,
    analysis: &ra_ap_ide::Analysis,
    navs: &[&ra_ap_ide::NavigationTarget],
) -> String {
    navs.iter()
        .map(|nav| format_nav_candidate(vfs, analysis, nav))
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_nav_candidate(
    vfs: &Vfs,
    analysis: &ra_ap_ide::Analysis,
    nav: &ra_ap_ide::NavigationTarget,
) -> String {
    let path = vfs
        .file_path(nav.file_id)
        .as_path()
        .map(|p| p.to_string())
        .unwrap_or_else(|| "<virtual>".to_string());
    let (line, column) = nav_position(analysis, nav)
        .map(|(line, column)| (line.to_string(), column.to_string()))
        .unwrap_or_else(|_| ("?".to_string(), "?".to_string()));

    format!(
        "  - {}:{}:{} ({}) - rerun with file_path=\"{}\", line={}, column={}",
        path, line, column, nav.name, path, line, column
    )
}

/// Rename the symbol at a concrete file position. Returns a preview without touching disk.
pub(crate) fn rename_by_position(
    analysis: &Analysis,
    vfs: &Vfs,
    file_path: &Path,
    line: u32,
    column: u32,
    expected_symbol_name: &str,
    new_name: &str,
) -> Result<RenamePreview> {
    let position = position::file_position(&analysis, vfs, file_path, line, column)?;

    verify_expected_symbol_at_position(&analysis, position, expected_symbol_name)
        .with_context(|| {
            format!(
                "Expected rename position {}:{}:{} to be on symbol '{}'",
                file_path.display(),
                line,
                column,
                expected_symbol_name
            )
        })?;

    rename_at_file_position(vfs, &analysis, position, new_name)
}

fn rename_at_file_position(
    vfs: &Vfs,
    analysis: &ra_ap_ide::Analysis,
    position: FilePosition,
    new_name: &str,
) -> Result<RenamePreview> {
    let config = RenameConfig {
        prefer_no_std: false,
        prefer_prelude: true,
        prefer_absolute: false,
        show_conflicts: true,
    };

    let source_change: SourceChange = analysis
        .rename(position, new_name, &config)
        .context("rename query cancelled")?
        .map_err(|e| anyhow::anyhow!("rust-analyzer rename refused: {}", e))?;

    source_change_to_preview(vfs, analysis, source_change)
}

fn verify_expected_symbol_at_position(
    analysis: &ra_ap_ide::Analysis,
    position: FilePosition,
    expected_symbol_name: &str,
) -> Result<()> {
    let expected = expected_symbol_name
        .rsplit("::")
        .next()
        .unwrap_or(expected_symbol_name)
        .trim();

    if expected.is_empty() {
        anyhow::bail!("symbol_name must not be empty");
    }

    let text = analysis
        .file_text(position.file_id)
        .context("Failed to read file text for rename position")?;
    let offset = usize::from(position.offset);
    let token = identifier_at_offset(&text, offset)
        .ok_or_else(|| anyhow::anyhow!("position is not on an identifier token"))?;

    if token.trim_start_matches("r#") != expected.trim_start_matches("r#") {
        anyhow::bail!("position is on '{}', not '{}'", token, expected);
    }

    Ok(())
}

fn identifier_at_offset(text: &str, offset: usize) -> Option<&str> {
    if !text.is_char_boundary(offset) { return None; }
    let parse = ra_ap_syntax::SourceFile::parse(text, ra_ap_ide::Edition::CURRENT);
    parse.syntax_node().descendants_with_tokens().filter_map(|e| e.into_token())
        .find(|t| matches!(t.kind(), ra_ap_syntax::SyntaxKind::IDENT | ra_ap_syntax::SyntaxKind::LIFETIME_IDENT)
            && usize::from(t.text_range().start()) <= offset
            && offset < usize::from(t.text_range().end()))
        .and_then(|t| text.get(usize::from(t.text_range().start())..usize::from(t.text_range().end())))
}

fn source_change_to_preview(
    vfs: &Vfs,
    analysis: &ra_ap_ide::Analysis,
    change: SourceChange,
) -> Result<RenamePreview> {
    let mut preview = RenamePreview::default();
    preview.plan = plan::source_edit(analysis, vfs, &change)?;

    for (file_id, (text_edit, _snippet)) in &change.source_file_edits {
        let vfs_path = vfs.file_path(*file_id);
        let file_path: PathBuf = vfs_path
            .as_path()
            .ok_or_else(|| anyhow::anyhow!("Edit refers to non-real path"))?
            .to_path_buf()
            .into();

        let line_index = analysis
            .file_line_index(*file_id)
            .context("Failed to get line index for edit")?;

        for indel in text_edit.iter() {
            let start = line_index.line_col(indel.delete.start());
            let end = line_index.line_col(indel.delete.end());
            preview.edits.push(RenameEdit {
                file_path: file_path.clone(),
                start_line: start.line + 1,
                start_column: start.col + 1,
                end_line: end.line + 1,
                end_column: end.col + 1,
                new_text: indel.insert.clone(),
            });
        }
    }

    preview.edits.sort_by(|a, b| {
        a.file_path
            .cmp(&b.file_path)
            .then(a.start_line.cmp(&b.start_line))
            .then(a.start_column.cmp(&b.start_column))
    });

    Ok(preview)
}
