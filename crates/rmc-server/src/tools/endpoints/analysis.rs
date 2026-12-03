//! Analysis tools module
//!
//! This module provides MCP tools for static analysis of Rust codebases using rust-analyzer.
//! It enables code understanding through symbol analysis, complexity metrics, and
//! relationship mapping.
//!
//! ## Overview
//!
//! The analysis tools provide deep code insights through:
//! - **Symbol Analysis**: Find definitions and references (functions, structs, traits)
//! - **Call Graph Analysis**: Map function call relationships
//! - **Dependency Analysis**: Track imports and module relationships
//! - **Complexity Metrics**: Calculate LOC, cyclomatic complexity, and function counts
//!
//! ## MCP Tools
//!
//! - [`find_definition`]: Locate where symbols (functions, structs, traits) are defined
//! - [`find_references`]: Find all usages of a symbol (calls + type references)
//! - [`get_call_graph`]: Analyze function call relationships (callers/callees)
//! - [`get_dependencies`]: List file imports and dependencies
//! - [`analyze_complexity`]: Calculate code complexity metrics
//!
//! ## Rust-Analyzer Integration
//!
//! All analysis tools use rust-analyzer for accurate Rust parsing:
//! - AST-based symbol extraction (not regex)
//! - Full Rust syntax support (2021 edition)
//! - Fast incremental parsing
//!
//! ## Examples
//!
//! ### Find Symbol Definition
//! ```rust,ignore
//! use rmc_server::tools::endpoints::analysis::find_definition;
//!
//! # async fn example() -> Result<(), rmcp::ErrorData> {
//! // Find where a function is defined
//! let result = find_definition(
//!     "parse_tokens",
//!     "/path/to/rust/project"
//! ).await?;
//! # Ok(())
//! # }
//! ```
//!
//! ### Analyze Code Complexity
//! ```rust,ignore
//! use rmc_server::tools::endpoints::analysis::analyze_complexity;
//!
//! # async fn example() -> Result<(), rmcp::ErrorData> {
//! // Get complexity metrics for a file
//! let metrics = analyze_complexity(
//!     "/path/to/rust/project/src/main.rs"
//! ).await?;
//! // Returns: LOC, cyclomatic complexity, function count, etc.
//! # Ok(())
//! # }
//! ```
//!
//! ### Get Call Graph
//! ```rust,ignore
//! use rmc_server::tools::endpoints::analysis::get_call_graph;
//!
//! # async fn example() -> Result<(), rmcp::ErrorData> {
//! // Get call graph for a specific function
//! let graph = get_call_graph(
//!     "/path/to/file.rs",
//!     Some("process_data")  // Optional: specific symbol
//! ).await?;
//! // Shows what it calls and what calls it
//! # Ok(())
//! # }
//! ```
//!
//! ## Architecture
//!
//! This module is part of the refactored tools layer (Phase 1 refactoring).
//! It uses:
//! - `RustParser` for rust-analyzer-based AST parsing
//! - `CallGraph` for tracking function relationships
//! - `TypeReference` for type usage analysis

use rmcp::{
    ErrorData as McpError,
    model::{CallToolResult, Content},
};
use std::fs;
use std::path::Path;
use std::sync::Arc;
use tracing;

use rmc_engine::parser::RustParser;

use crate::deep_stack::with_semantic;
use crate::semantic::SemanticService;
use crate::tools::paths::require_absolute;

fn validate_cargo_project_directory(project_path: &Path) -> Result<(), McpError> {
    // Absolute first: the daemon does not share a cwd with the caller, so a
    // relative directory would resolve — and then quietly answer — elsewhere.
    require_absolute("directory", project_path)?;

    if !project_path.exists() {
        return Err(McpError::invalid_params(
            format!("directory does not exist: {}", project_path.display()),
            None,
        ));
    }

    if !project_path.is_dir() {
        return Err(McpError::invalid_params(
            format!("path is not a directory: {}", project_path.display()),
            None,
        ));
    }

    if !project_path.join("Cargo.toml").is_file() {
        return Err(McpError::invalid_params(
            format!(
                "directory is not a Cargo project: {}",
                project_path.display()
            ),
            None,
        ));
    }

    Ok(())
}

/// Find the definition of a symbol using an explicit semantic service.
pub(crate) async fn find_definition_with_semantic(
    semantic: &Arc<SemanticService>,
    symbol_name: &str,
    directory: &str,
    exact: bool,
) -> Result<CallToolResult, McpError> {
    let project_path = Path::new(directory);
    validate_cargo_project_directory(project_path)?;

    tracing::debug!(
        "Searching for definition of '{}' (exact={})",
        symbol_name,
        exact
    );

    let project = project_path.to_path_buf();
    let symbol = symbol_name.to_string();
    let budget = sweep_budget();
    let answer = with_semantic(semantic, "find_definition", move |service| {
        service
            .symbol_search_within(&project, &symbol, 50, exact, budget)
            .map_err(|e| McpError::internal_error(format!("Symbol search failed: {}", e), None))
    })
    .await?;
    Ok(CallToolResult::success(vec![Content::text(swept_text(
        "find_definition",
        Noun::Definition,
        symbol_name,
        directory,
        &answer,
    ))]))
}

/// Find all references to a symbol using an explicit semantic service.
pub(crate) async fn find_references_with_semantic(
    semantic: &Arc<SemanticService>,
    symbol_name: &str,
    directory: &str,
    exact: bool,
) -> Result<CallToolResult, McpError> {
    let project_path = Path::new(directory);
    validate_cargo_project_directory(project_path)?;

    tracing::debug!(
        "Searching for references to '{}' (exact={})",
        symbol_name,
        exact
    );

    let project = project_path.to_path_buf();
    let symbol = symbol_name.to_string();
    let budget = sweep_budget();
    let answer = with_semantic(semantic, "find_references", move |service| {
        service
            .find_references_within(&project, &symbol, exact, budget)
            .map_err(|e| McpError::internal_error(format!("Find references failed: {}", e), None))
    })
    .await?;
    Ok(CallToolResult::success(vec![Content::text(swept_text(
        "find_references",
        Noun::Reference,
        symbol_name,
        directory,
        &answer,
    ))]))
}

/// The configured time budget is shared with rename planning.
fn sweep_budget() -> std::time::Duration {
    crate::semantic::position::sweep_duration()
}

/// What a swept answer lists.
#[derive(Clone, Copy)]
enum Noun {
    Definition,
    Reference,
}

/// The tool's text. An incomplete answer says so on its FIRST line, so a
/// reader skimming the head of the list cannot take it for the whole, and
/// the daemon log gets a line naming the call.
fn swept_text(
    tool: &str,
    noun: Noun,
    symbol_name: &str,
    directory: &str,
    answer: &crate::semantic::position::SweptAnswer,
) -> String {
    if let Some(why) = &answer.incomplete {
        tracing::info!("{tool} '{symbol_name}' in {directory} is INCOMPLETE: {why}");
    }
    // A sweep that ran at all says what it cost, so a slow call in the log is
    // told apart by its candidates and queries rather than guessed at.
    let cost = answer.cost;
    if cost.files_read > 0 {
        tracing::info!(
            "{tool} '{symbol_name}' in {directory}: name sweep read {} candidate file(s), {} \
             rust-analyzer quer(ies); {} declaration search(es)",
            cost.files_read,
            cost.ra_queries,
            cost.declaration_searches
        );
    }
    let (plural, none) = match noun {
        Noun::Definition => ("definition(s)", "No definition found"),
        Noun::Reference => ("reference(s)", "No references found"),
    };
    let head = match &answer.incomplete {
        Some(_) => "INCOMPLETE: ",
        None => "",
    };
    let tail = answer
        .incomplete
        .as_deref()
        .map_or_else(String::new, |why| format!("\nINCOMPLETE: {why}"));
    if answer.locations.is_empty() {
        // A path that resolved to nothing is not "unused": no declaration was
        // found to have uses. Said so, with what was tried and what to ask
        // instead, rather than in the words a dead item gets.
        let unresolved = match symbol_name.rsplit_once("::") {
            Some((owner, leaf)) if !owner.is_empty() && !leaf.is_empty() => format!(
                ": the path resolves to no declaration — `{owner}` is neither a module \
                 holding `{leaf}` nor a type or trait with an associated item `{leaf}`. \
                 This does not mean unused; ask for `{leaf}` with exact=true"
            ),
            _ => String::new(),
        };
        format!("{head}{none} for symbol '{symbol_name}'{unresolved}{tail}")
    } else {
        let result = answer
            .locations
            .iter()
            .map(|loc| loc.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "{head}Found {} {plural} for '{}':\n{}{tail}",
            answer.locations.len(),
            symbol_name,
            result
        )
    }
}

/// Checked rename using the selected target's shared semantic service.
pub(crate) async fn rename_symbol_with_semantic(
    semantic: &Arc<SemanticService>,
    symbol_name: &str, new_name: &str, directory: &str,
    file_path: Option<&str>, line: Option<u32>, column: Option<u32>,
    kind: Option<String>, apply: bool, show_edits: bool,
) -> Result<CallToolResult, McpError> {
    validate_cargo_project_directory(Path::new(directory))?;
    if line.is_some() != column.is_some() || (line.is_some() && file_path.is_none()) {
        return Err(McpError::invalid_params("file_path, line, and column must be provided together for position-based rename", None));
    }
    if line == Some(0) || column == Some(0) {
        return Err(McpError::invalid_params("line and column must be 1-based positive integers", None));
    }
    let step = crate::semantic::rename::plan::Step {
        symbol: (!symbol_name.is_empty()).then(||symbol_name.to_owned()), new: new_name.to_owned(),
        file: file_path.map(str::to_owned), line, column, kind, ..Default::default()
    };
    mover_with_semantic(semantic, directory, crate::semantic::mover::MoverRequest::Rename {
        steps: vec![step], atomic: false,
    }, apply, show_edits).await
}

/// Run a mover request (`move_item`, `rename_crate`) and answer with JSON:
///
/// ```json
/// {"request": "move `a::foo` into `a::b`", "applied": true,
///  "changed": [{"path": "/abs/src/b.rs", "edits": 1}],
///  "written": ["/abs/src/b.rs"], "taken_in_directly": 0}
/// ```
///
/// `changed` lists the files the edit touches whether or not it was applied;
/// `written` the ones on disk now (empty without `apply`). With `show_edits`
/// each changed file also carries its `changes` (`line`, `deleted`,
/// `inserted`). JSON rather than prose because the main callers are scripts
/// (the crate mover needs the file list) and an agent reads it as well.
pub(crate) async fn mover_with_semantic(
    semantic: &Arc<SemanticService>,
    directory: &str,
    request: crate::semantic::mover::MoverRequest,
    apply: bool,
    show_edits: bool,
) -> Result<CallToolResult, McpError> {
    let project_path = Path::new(directory);
    validate_cargo_project_directory(project_path)?;
    let project = project_path.to_path_buf();
    let described = request.describe();
    let outcome = with_semantic(semantic, "mover", move |service| {
        service
            .run_mover(&project, &request, apply)
            .map_err(mover_mcp_error)
    })
    .await?;

    let changed: Vec<serde_json::Value> = outcome
        .edit
        .files
        .iter()
        .map(|file| {
            let mut entry = serde_json::json!({
                "path": file.path,
                "edits": file.changes.len(),
            });
            if show_edits {
                entry["changes"] = serde_json::json!(file.changes);
            }
            entry
        })
        .collect();
    let answer = serde_json::json!({
        "request": described,
        "applied": apply,
        "changed": changed,
        "resources": outcome.edit.resources.iter().map(|r| serde_json::json!({
            "path":r.path, "operation":if r.before.is_none() { "create" } else if r.after.is_none() { "delete" } else { "replace" },
            "bytes_before":r.before.as_ref().map(Vec::len), "bytes_after":r.after.as_ref().map(Vec::len),
            "contents":if show_edits { r.after.as_ref().and_then(|b| std::str::from_utf8(b).ok()) } else { None },
        })).collect::<Vec<_>>(),
        "moves": outcome.edit.moves,
        "directories": outcome.edit.directories,
        "notes": outcome.edit.notes,
        "written": outcome.written,
        "taken_in_directly": outcome.taken_in_directly,
    });
    Ok(CallToolResult::success(vec![Content::text(
        serde_json::to_string_pretty(&answer).expect("a JSON value serializes"),
    )]))
}

/// The caller's mistake (rust-analyzer declined: no such item, name taken; a
/// file changed under the edit) is `invalid_params`; anything else is the
/// mover's own failure.
fn mover_mcp_error(error: anyhow::Error) -> McpError {
    let message = format!("{error:#}");
    let data = error.downcast_ref::<crate::semantic::mover::ApplyFailure>()
        .map(|failure| serde_json::json!({ "apply_state": failure }));
    if is_rename_invalid_params(&message) || message.contains("rename plan:")
        || message.starts_with(crate::semantic::mover::REFUSED)
        || message.contains("file changed while preparing the edit")
    {
        McpError::invalid_params(message, data)
    } else {
        McpError::internal_error(message, data)
    }
}

fn is_rename_invalid_params(message: &str) -> bool {
    message.contains("No symbol found matching")
        || message.contains("No exact match for")
        || message.contains("Ambiguous symbol")
        || message.contains("File not found in VFS")
        || message.contains("Invalid position")
        || message.contains("Expected rename position")
        || message.contains("symbol_name must not be empty")
        || message.contains("rust-analyzer rename refused")
}

/// Get dependencies for a file (imports and files that depend on it)
pub(crate) async fn get_dependencies(file_path: &str) -> Result<CallToolResult, McpError> {
    let file_path_obj = Path::new(file_path);

    if !file_path_obj.exists() {
        return Err(McpError::invalid_params(
            format!("File '{}' does not exist", file_path),
            None,
        ));
    }

    if !file_path_obj.is_file() {
        return Err(McpError::invalid_params(
            format!("'{}' is not a file", file_path),
            None,
        ));
    }

    let mut parser = RustParser::new().map_err(|e| {
        McpError::invalid_params(format!("Parser initialization error: {}", e), None)
    })?;
    let parse_result = parser
        .parse_file_complete(file_path_obj)
        .map_err(|e| McpError::invalid_params(format!("Parse error: {}", e), None))?;

    let mut result = format!("Dependencies for '{}':\n\n", file_path_obj.display());

    // List imports
    if parse_result.imports.is_empty() {
        result.push_str("No imports found.\n");
    } else {
        result.push_str(&format!("Imports ({}):\n", parse_result.imports.len()));
        for import in &parse_result.imports {
            result.push_str(&format!("- {}\n", import.path));
        }
    }

    Ok(CallToolResult::success(vec![Content::text(result)]))
}

/// Get call graph for a file or specific symbol
pub(crate) async fn get_call_graph(
    file_path: &str,
    symbol_name: Option<&str>,
) -> Result<CallToolResult, McpError> {
    let file_path_obj = Path::new(file_path);

    if !file_path_obj.exists() {
        return Err(McpError::invalid_params(
            format!("File '{}' does not exist", file_path),
            None,
        ));
    }

    if !file_path_obj.is_file() {
        return Err(McpError::invalid_params(
            format!("'{}' is not a file", file_path),
            None,
        ));
    }

    let mut parser = RustParser::new().map_err(|e| {
        McpError::invalid_params(format!("Parser initialization error: {}", e), None)
    })?;
    let parse_result = parser
        .parse_file_complete(file_path_obj)
        .map_err(|e| McpError::invalid_params(format!("Parse error: {}", e), None))?;

    let mut result = format!("Call graph for '{}':\n\n", file_path_obj.display());

    if let Some(symbol_name) = symbol_name {
        // Show call graph for specific symbol
        let callees = parse_result.call_graph.get_callees(symbol_name);
        let callers = parse_result.call_graph.get_callers(symbol_name);

        result.push_str(&format!("Symbol: {}\n\n", symbol_name));

        if callees.is_empty() && callers.is_empty() {
            result.push_str("No call relationships found.\n");
        } else {
            if !callees.is_empty() {
                result.push_str(&format!("Calls ({}):\n", callees.len()));
                for callee in callees {
                    result.push_str(&format!("  → {}\n", callee));
                }
            }

            if !callers.is_empty() {
                result.push_str(&format!("\nCalled by ({}):\n", callers.len()));
                for caller in callers {
                    result.push_str(&format!("  ← {}\n", caller));
                }
            }
        }
    } else {
        // Show entire call graph for file
        let all_functions = parse_result.call_graph.all_functions();
        let edge_count = parse_result.call_graph.edge_count();

        result.push_str(&format!("Functions: {}\n", all_functions.len()));
        result.push_str(&format!("Call relationships: {}\n\n", edge_count));

        if edge_count == 0 {
            result.push_str("No function calls found.\n");
        } else {
            result.push_str("Call relationships:\n");
            for function in all_functions {
                let callees = parse_result.call_graph.get_callees(function);
                if !callees.is_empty() {
                    result.push_str(&format!("{} → [{}]\n", function, callees.join(", ")));
                }
            }
        }
    }

    Ok(CallToolResult::success(vec![Content::text(result)]))
}

/// Analyze code complexity metrics for a file
pub(crate) async fn analyze_complexity(file_path: &str) -> Result<CallToolResult, McpError> {
    let file_path_obj = Path::new(file_path);

    if !file_path_obj.exists() {
        return Err(McpError::invalid_params(
            format!("File '{}' does not exist", file_path),
            None,
        ));
    }

    if !file_path_obj.is_file() {
        return Err(McpError::invalid_params(
            format!("'{}' is not a file", file_path),
            None,
        ));
    }

    // Read source file
    let source = fs::read_to_string(file_path_obj)
        .map_err(|e| McpError::invalid_params(format!("Failed to read file: {}", e), None))?;

    // Parse file to get symbols
    let mut parser = RustParser::new().map_err(|e| {
        McpError::invalid_params(format!("Parser initialization error: {}", e), None)
    })?;
    let parse_result = parser
        .parse_file_complete(file_path_obj)
        .map_err(|e| McpError::invalid_params(format!("Parse error: {}", e), None))?;

    // Calculate metrics
    let lines_of_code = source.lines().count();
    let non_empty_loc = source.lines().filter(|l| !l.trim().is_empty()).count();
    let comment_lines = source
        .lines()
        .filter(|l| l.trim().starts_with("//"))
        .count();
    let function_count = parse_result
        .symbols
        .iter()
        .filter(|s| matches!(s.kind, rmc_engine::parser::SymbolKind::Function { .. }))
        .count();
    let struct_count = parse_result
        .symbols
        .iter()
        .filter(|s| matches!(s.kind, rmc_engine::parser::SymbolKind::Struct))
        .count();
    let trait_count = parse_result
        .symbols
        .iter()
        .filter(|s| matches!(s.kind, rmc_engine::parser::SymbolKind::Trait))
        .count();

    // Calculate cyclomatic complexity (simplified - count decision points)
    let complexity_keywords = ["if", "else if", "while", "for", "match", "&&", "||"];
    let cyclomatic_complexity: usize = source
        .lines()
        .map(|line| {
            complexity_keywords
                .iter()
                .map(|kw| line.matches(kw).count())
                .sum::<usize>()
        })
        .sum();

    // Calculate average function complexity
    let avg_complexity = if function_count > 0 {
        cyclomatic_complexity as f64 / function_count as f64
    } else {
        0.0
    };

    let mut result = format!("Complexity analysis for '{}':\n\n", file_path_obj.display());
    result.push_str("=== Code Metrics ===\n");
    result.push_str(&format!("Total lines:           {}\n", lines_of_code));
    result.push_str(&format!("Non-empty lines:       {}\n", non_empty_loc));
    result.push_str(&format!("Comment lines:         {}\n", comment_lines));
    result.push_str(&format!(
        "Code lines (approx):   {}\n\n",
        non_empty_loc - comment_lines
    ));

    result.push_str("=== Symbol Counts ===\n");
    result.push_str(&format!("Functions:             {}\n", function_count));
    result.push_str(&format!("Structs:               {}\n", struct_count));
    result.push_str(&format!("Traits:                {}\n\n", trait_count));

    result.push_str("=== Complexity ===\n");
    result.push_str(&format!(
        "Total cyclomatic:      {}\n",
        cyclomatic_complexity
    ));
    result.push_str(&format!("Avg per function:      {:.2}\n", avg_complexity));

    // Add call graph complexity
    let edge_count = parse_result.call_graph.edge_count();
    result.push_str(&format!("Function calls:        {}\n", edge_count));

    Ok(CallToolResult::success(vec![Content::text(result)]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::Arc;

    #[test]
    fn refactor_apply_error_keeps_typed_disk_state_for_logging() {
        let mut failure = crate::semantic::mover::ApplyFailure::new("analysis synchronization failed");
        failure.disk_state = "applied";
        failure.analysis_state = "invalidated";
        failure.written.push(Path::new("/fixture/src/a.rs").to_path_buf());
        let error = mover_mcp_error(failure.into());
        assert_eq!(error.code, rmcp::model::ErrorCode::INTERNAL_ERROR);
        let state = &error.data.unwrap()["apply_state"];
        assert_eq!(state["disk_state"], "applied");
        assert_eq!(state["written"].as_array().unwrap().len(), 1);
        assert_eq!(state["analysis_state"], "invalidated");

        let failure = crate::semantic::mover::ApplyFailure::new("file changed while preparing the edit");
        let error = mover_mcp_error(failure.into());
        assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
        assert_eq!(error.data.unwrap()["apply_state"]["disk_state"], "unchanged");
    }
    #[tokio::test]
    async fn test_find_definition_invalid_project() {
        // /tmp is not a valid Cargo project, should return an error
        let semantic = test_semantic();
        let result =
            find_definition_with_semantic(&semantic, "nonexistent_symbol_xyz", "/tmp", false).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_find_references_invalid_project() {
        // /tmp is not a valid Cargo project, should return an error
        let semantic = test_semantic();
        let result =
            find_references_with_semantic(&semantic, "nonexistent_symbol_xyz", "/tmp", false).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_get_dependencies_nonexistent_file() {
        let result = get_dependencies("/nonexistent/file.rs").await;
        assert!(result.is_err());
    }

    /// A partial answer says so in its first line and its last; a complete
    /// one carries no marker.
    #[test]
    fn an_incomplete_reference_answer_says_so_first() {
        use crate::semantic::position::SweptAnswer;
        let location = crate::semantic::Location {
            file_path: "/w/src/lib.rs".into(),
            line: 3,
            column: 5,
            name: "reference".into(),
            exact: true,
        };
        let partial = swept_text(
            "find_references",
            Noun::Reference,
            "spawn",
            "/w",
            &SweptAnswer {
                locations: vec![location.clone()],
                incomplete: Some("time budget of 30 s exhausted".into()),
                cost: Default::default(),
            },
        );
        let lines: Vec<&str> = partial.lines().collect();
        assert!(lines[0].starts_with("INCOMPLETE: Found 1 reference(s)"), "{partial}");
        assert_eq!(lines.last().unwrap(), &"INCOMPLETE: time budget of 30 s exhausted");
        let empty = swept_text(
            "find_definition",
            Noun::Definition,
            "spawn",
            "/w",
            &SweptAnswer {
                locations: Vec::new(),
                incomplete: Some("cut".into()),
                cost: Default::default(),
            },
        );
        assert!(empty.starts_with("INCOMPLETE: No definition found"), "{empty}");
        // An unresolved path says it did not resolve — not the words of an
        // unused item — and what to ask instead; a bare name does not.
        let unresolved = swept_text(
            "find_references",
            Noun::Reference,
            "App::missing",
            "/w",
            &SweptAnswer {
                locations: Vec::new(),
                incomplete: None,
                cost: Default::default(),
            },
        );
        assert!(
            unresolved.contains("resolves to no declaration")
                && unresolved.contains("ask for `missing` with exact=true"),
            "{unresolved}"
        );
        let bare = swept_text(
            "find_references",
            Noun::Reference,
            "missing",
            "/w",
            &SweptAnswer {
                locations: Vec::new(),
                incomplete: None,
                cost: Default::default(),
            },
        );
        assert_eq!(bare, "No references found for symbol 'missing'");
        let whole = swept_text(
            "find_references",
            Noun::Reference,
            "spawn",
            "/w",
            &SweptAnswer {
                locations: vec![location],
                incomplete: None,
                cost: Default::default(),
            },
        );
        assert!(!whole.contains("INCOMPLETE"), "{whole}");
    }

    #[tokio::test]
    async fn test_get_call_graph_nonexistent_file() {
        let result = get_call_graph("/nonexistent/file.rs", None).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_analyze_complexity_nonexistent_file() {
        let result = analyze_complexity("/nonexistent/file.rs").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_rename_symbol_invalid_project() {
        let semantic = test_semantic();
        let result = rename_symbol_with_semantic(
            &semantic,
            "nonexistent_symbol_xyz",
            "new_name",
            "/tmp",
            None,
            None,
            None,
            None,
            false,
            false,
        )
        .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_rename_symbol_position_params_must_be_together() {
        let project = valid_temp_project();
        let semantic = test_semantic();
        let result = rename_symbol_with_semantic(
            &semantic,
            "Engine",
            "RenamedEngine",
            project.path().to_str().unwrap(),
            Some("src/lib.rs"),
            Some(1),
            None,
            None,
            false,
            false,
        )
        .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_rename_symbol_position_params_are_one_based() {
        let project = valid_temp_project();
        let semantic = test_semantic();
        let result = rename_symbol_with_semantic(
            &semantic,
            "Engine",
            "RenamedEngine",
            project.path().to_str().unwrap(),
            Some("src/lib.rs"),
            Some(0),
            Some(1),
            None,
            false,
            false,
        )
        .await;
        assert!(result.is_err());
    }

    #[test]
    fn test_rename_invalid_params_classification() {
        assert!(is_rename_invalid_params(
            "Rename failed: Ambiguous symbol 'Engine': 4 exact matches."
        ));
        assert!(is_rename_invalid_params(
            "Rename failed: No exact match for 'crate::Engine'. Found 1 fuzzy candidates."
        ));
        assert!(is_rename_invalid_params(
            "Rename failed: Expected rename position src/lib.rs:1:1 to be on symbol 'Engine'"
        ));
        assert!(is_rename_invalid_params(
            "Rename failed: rust-analyzer rename refused: invalid identifier"
        ));
        assert!(!is_rename_invalid_params(
            "Rename failed: Failed to load workspace"
        ));
    }

    fn valid_temp_project() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("create temp project");
        fs::write(
            dir.path().join("Cargo.toml"),
            r#"
[package]
name = "rename_param_test"
version = "0.1.0"
edition = "2021"
"#
            .trim_start(),
        )
        .expect("write manifest");
        fs::create_dir_all(dir.path().join("src")).expect("create src dir");
        fs::write(dir.path().join("src/lib.rs"), "pub trait Engine {}\n").expect("write lib");
        dir
    }

    fn test_semantic() -> Arc<SemanticService> {
        Arc::new(SemanticService::new())
    }

    /// `find_definition`, `find_references`, `rename_symbol`, `get_dependencies`,
    /// `get_call_graph` and `analyze_complexity` all reach the filesystem through
    /// this one validator, so the gate lives here rather than six times over.
    ///
    /// Mutation that must fail it: drop the `require_absolute` call — a relative
    /// directory then passes whenever the daemon's own tree happens to contain a
    /// `Cargo.toml`, and the tool answers about that project instead.
    #[test]
    fn a_relative_project_directory_is_refused() {
        let err = validate_cargo_project_directory(Path::new("crates/rmc-server"))
            .expect_err("a relative directory must be refused");

        assert!(
            err.message.contains("must be an absolute path"),
            "got: {}",
            err.message
        );
    }

    /// Positive control: a real absolute project still validates, so the test
    /// above is about relativeness and not about rejecting everything.
    #[test]
    fn an_absolute_project_directory_still_validates() {
        let project = valid_temp_project();

        validate_cargo_project_directory(project.path()).expect("an absolute project is fine");
    }
}
