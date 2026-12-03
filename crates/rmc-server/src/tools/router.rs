//! MCP tool router for `rust-code-mcp`.
//!
//! `SearchToolRouter` is the MCP-protocol entry point. Every tool the server
//! exposes is declared here as a `#[tool]` method; bodies delegate to focused
//! modules under `endpoints/` (`query`, `analysis`, `index`, `health`,
//! `cache`) and `tools::graph`. The router itself
//! only does parameter wrapping, response formatting, and optional sync-manager
//! plumbing — no business logic.
//!
//! ```text
//! MCP Client
//!     ↓
//! SearchToolRouter (this module)
//!     ├─→ endpoints::query / endpoints::analysis (search, navigation, similarity)
//!     ├─→ tools::graph                           (persisted-hypergraph endpoints)
//!     ├─→ endpoints::index                       (hypergraph build, codebase index)
//!     ├─→ endpoints::health                      (health_check)
//!     └─→ endpoints::cache                       (clear_cache)
//! ```
//!
//! External callers should use the stable facade path:
//!
//! ```rust,no_run
//! use rmc_server::tools::SearchTool;
//!
//! let _router = SearchTool::new();
//! ```

use rmcp::{
    ErrorData as McpError, ServerHandler,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, Implementation, ProtocolVersion, ServerCapabilities, ServerInfo},
    tool, tool_router,
};

use crate::tools::params::{
    AnalyzeComplexityParams, FileContentParams, FindDefinitionParams, FindReferencesParams,
    GetCallGraphParams, GetDependenciesParams, GetSimilarCodeParams, MoveItemParams,
    RenameBatchParams, RenameCrateParams, RenameSymbolParams, SearchParams, TransferParams,
};

/// Main tool router struct
#[derive(Clone)]
pub struct SearchToolRouter {
    tool_router: ToolRouter<Self>,
    /// Clones serving one connection retain its diagnostic identity.
    connection: u64,
    /// Runtime-owned sync, cache, semantic, and lifecycle state.
    runtime: crate::mcp::RuntimeState,
}

impl SearchToolRouter {
    fn semantic_on_target(&self, target: Option<&str>) -> Result<std::sync::Arc<crate::semantic::SemanticService>, McpError> {
        self.runtime.semantic().on_target(target)
            .map(std::sync::Arc::new)
            .map_err(|error| McpError::invalid_params(error.to_string(), None))
    }

    async fn transfer(&self, params: TransferParams, modules: bool) -> Result<CallToolResult, McpError> {
        let semantic = self.semantic_on_target(params.target.as_deref())?;
        crate::tools::endpoints::analysis::mover_with_semantic(
            &semantic, &params.directory,
            crate::semantic::mover::MoverRequest::Transfer(crate::semantic::mover::transfer::Request {
                modules, moves:params.moves, strings:params.strings.unwrap_or(true),
                strict:params.strict.unwrap_or(true), skip_manifests:params.skip_manifests.unwrap_or(false),
            }), params.apply.unwrap_or(false), params.show_edits.unwrap_or(false),
        ).await
    }

    pub fn new() -> Self {
        Self {
            tool_router: Self::tool_router(),
            connection: super::refactor_log::next_id(),
            runtime: crate::mcp::RuntimeState::standalone(),
        }
    }

    /// Create a new SearchToolRouter with background sync manager
    pub fn with_sync_manager(sync_manager: std::sync::Arc<crate::mcp::SyncManager>) -> Self {
        Self::with_runtime_state(crate::mcp::RuntimeState::with_sync_manager(sync_manager))
    }

    pub fn with_server_runtime(runtime: &crate::mcp::ServerRuntime) -> Self {
        Self::with_runtime_state(runtime.state())
    }

    pub fn with_runtime_state(runtime: crate::mcp::RuntimeState) -> Self {
        Self {
            tool_router: Self::tool_router(),
            connection: super::refactor_log::next_id(),
            runtime,
        }
    }

    /// Names of every tool this server offers — what `tools/list` answers,
    /// without a client. The daemon's client checks its list of state-changing
    /// tools against it.
    pub fn tool_names(&self) -> Vec<String> {
        self.tool_router
            .list_all()
            .into_iter()
            .map(|tool| tool.name.to_string())
            .collect()
    }
}

#[tool_router]
impl SearchToolRouter {
    /// Read and return the content of a specified file
    #[tool(description = "Read the content of a file from the specified path")]
    async fn read_file_content(
        &self,
        Parameters(FileContentParams { file_path }): Parameters<FileContentParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::endpoints::query::read_file_content(&file_path).await
    }

    /// Perform hybrid search (BM25 + Vector) on Rust code in the specified directory
    #[tool(
        description = "Search for keywords in Rust code using hybrid search (BM25 + semantic vectors)"
    )]
    async fn search(
        &self,
        Parameters(SearchParams {
            directory,
            keyword,
            embedding_profile,
        }): Parameters<SearchParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::endpoints::query::search(
            &directory,
            &keyword,
            embedding_profile.as_deref(),
            self.runtime.background_sync_manager(),
            self.runtime.workspace_locks(),
            Some(self.runtime.search_cache()),
        )
        .await
    }

    /// Find the definition of a symbol by name
    #[tool(
        description = "Find where a Rust symbol (function, struct, trait, const, etc.) is defined. Default matching preserves rust-analyzer substring/fuzzy search and ranks exact hits first; set `exact=true` to return only full-name matches. Each result line is tagged with `exact=true/false`."
    )]
    async fn find_definition(
        &self,
        Parameters(FindDefinitionParams {
            target,
            symbol_name,
            directory,
            exact,
        }): Parameters<FindDefinitionParams>,
    ) -> Result<CallToolResult, McpError> {
        let semantic = self.semantic_on_target(target.as_deref())?;
        crate::tools::endpoints::analysis::find_definition_with_semantic(
            &semantic,
            &symbol_name,
            &directory,
            exact.unwrap_or(false),
        )
        .await
    }

    /// Find all references to a symbol by name
    #[tool(description = "Find all places where a symbol is used (calls, type references, etc.). References are resolved for full-name matches; by default the fuzzy matches of the name are listed too, by their declarations only (`exact=false` lines) — ask for the full name of the one you meant. Set `exact=true` to drop them. Each result line is tagged with `exact=true/false`.")]
    async fn find_references(
        &self,
        Parameters(FindReferencesParams {
            target,
            symbol_name,
            directory,
            exact,
        }): Parameters<FindReferencesParams>,
    ) -> Result<CallToolResult, McpError> {
        let semantic = self.semantic_on_target(target.as_deref())?;
        crate::tools::endpoints::analysis::find_references_with_semantic(
            &semantic,
            &symbol_name,
            &directory,
            exact.unwrap_or(false),
        )
        .await
    }

    /// Checked semantic rename, preview by default.
    #[tool(description = "Rename an exact Rust symbol. JSON preview by default; apply=true writes through the checked workspace writer, including module files. Position uses 1-based UTF-8 byte columns; file_path alone filters name candidates. Optional kind uses LSP kind names. Macro-body coverage is limited; inspect remaining names. Details: TOOLS.md.")]
    async fn rename_symbol(&self, Parameters(p): Parameters<RenameSymbolParams>) -> Result<CallToolResult, McpError> {
        let semantic = self.semantic_on_target(p.target.as_deref())?;
        crate::tools::endpoints::analysis::rename_symbol_with_semantic(&semantic,
            &p.symbol_name, &p.new_name, &p.directory, p.file_path.as_deref(), p.line, p.column,
            p.kind, p.apply.unwrap_or(false), p.show_edits.unwrap_or(false)).await
    }

    /// All atomic steps are computed against the same source snapshot.
    #[tool(description = "Atomic rename batch: exact symbol/file/kind or position steps, and ident/confine sweeps. Compute on the untouched tree, merge shorthand edits, refuse conflicts and resource operations before writing. apply defaults false. Sequential module renames use rename_symbol calls, following returned moves. Details: TOOLS.md.")]
    async fn rename_batch(&self, Parameters(p): Parameters<RenameBatchParams>) -> Result<CallToolResult, McpError> {
        let semantic = self.semantic_on_target(p.target.as_deref())?;
        crate::tools::endpoints::analysis::mover_with_semantic(&semantic, &p.directory,
            crate::semantic::mover::MoverRequest::Rename { steps:p.steps, atomic:true },
            p.apply.unwrap_or(false), p.show_edits.unwrap_or(false)).await
    }

    /// Move an item into another module (writes files only with apply=true)
    #[tool(
        description = "Move a Rust item into another existing module with rust-analyzer, rewriting every reference. Both ends are absolute paths (`my_crate::a::foo` into `my_crate::b`). Writes only with apply=true, all files or none. Answer: JSON with the changed files. Details: TOOLS.md."
    )]
    async fn move_item(
        &self,
        Parameters(MoveItemParams {
            target,
            directory,
            item,
            destination,
            apply,
            show_edits,
        }): Parameters<MoveItemParams>,
    ) -> Result<CallToolResult, McpError> {
        let semantic = self.semantic_on_target(target.as_deref())?;
        crate::tools::endpoints::analysis::mover_with_semantic(
            &semantic,
            &directory,
            crate::semantic::mover::MoverRequest::MoveItem { item, destination },
            apply.unwrap_or(false),
            show_edits.unwrap_or(false),
        )
        .await
    }

    #[tool(description = "Move Rust file modules with their subtrees, including across crates, merge mod.rs and its tree into another library root while preserving existing contents, or extract and move an inline module. Plans mod declarations, grouped imports, workspace references, attribute strings and relative paths together. Creates missing parents. Preview by default; apply=true physically transfers files and stages resource paths in Git. Cargo dependency changes are reported as CROSS-CRATE for the caller. Details: TOOLS.md.")]
    async fn mod_mv(&self, Parameters(params): Parameters<TransferParams>) -> Result<CallToolResult, McpError> {
        self.transfer(params, true).await
    }

    #[tool(description = "Move files/directories in a batch and rebase relative paths, include_* paths, CARGO_MANIFEST_DIR expressions and inbound Markdown links. Rust module identifiers are handled by mod_mv instead. Already moved pairs repair paths in place. Preview by default; strict=true refuses unresolved paths before any write. skip_manifests=true leaves Cargo.toml to ra_crate_mv. Details: TOOLS.md.")]
    async fn file_mv(&self, Parameters(params): Parameters<TransferParams>) -> Result<CallToolResult, McpError> {
        self.transfer(params, false).await
    }

    #[tool(description = "Move a Rust item using the semantic move_item implementation and the shared checked apply. Both item and destination are Rust paths. Preview by default; apply=true writes the plan. Details: TOOLS.md.")]
    async fn item_mv(&self, Parameters(params): Parameters<MoveItemParams>) -> Result<CallToolResult, McpError> {
        self.move_item(Parameters(params)).await
    }

    /// Rename a workspace crate in `.rs` files (writes files only with apply=true)
    #[tool(
        description = "Rename a workspace crate (lib name as `use` spells it) in `.rs` files with rust-analyzer; manifests, directory and Cargo.lock are the caller's. Writes only with apply=true, all files or none. Answer: JSON with the changed files. Details: TOOLS.md."
    )]
    async fn rename_crate(
        &self,
        Parameters(RenameCrateParams {
            target,
            directory,
            crate_name,
            new_name,
            apply,
            show_edits,
        }): Parameters<RenameCrateParams>,
    ) -> Result<CallToolResult, McpError> {
        let semantic = self.semantic_on_target(target.as_deref())?;
        crate::tools::endpoints::analysis::mover_with_semantic(
            &semantic,
            &directory,
            crate::semantic::mover::MoverRequest::RenameCrate {
                crate_name,
                new_name,
            },
            apply.unwrap_or(false),
            show_edits.unwrap_or(false),
        )
        .await
    }

    /// Get dependencies for a file (imports and files that depend on it)
    #[tool(description = "Get import dependencies for a Rust source file")]
    async fn get_dependencies(
        &self,
        Parameters(GetDependenciesParams { file_path }): Parameters<GetDependenciesParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::endpoints::analysis::get_dependencies(&file_path).await
    }

    /// Get call graph for a file or specific symbol
    #[tool(description = "Get the call graph showing function call relationships")]
    async fn get_call_graph(
        &self,
        Parameters(GetCallGraphParams {
            file_path,
            symbol_name,
        }): Parameters<GetCallGraphParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::endpoints::analysis::get_call_graph(&file_path, symbol_name.as_deref()).await
    }

    /// Analyze code complexity metrics for a file
    #[tool(
        description = "Analyze code complexity metrics (LOC, cyclomatic complexity, function count)"
    )]
    async fn analyze_complexity(
        &self,
        Parameters(AnalyzeComplexityParams { file_path }): Parameters<AnalyzeComplexityParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::endpoints::analysis::analyze_complexity(&file_path).await
    }

    /// Check system health status
    #[tool(
        description = "Check the health status of the code search system (BM25, Vector store, Merkle tree, index coverage and freshness). Pass 'directory': without it neither coverage nor freshness can be judged."
    )]
    async fn health_check(
        &self,
        Parameters(params): Parameters<crate::tools::endpoints::health::HealthCheckParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::endpoints::health::health_check(Parameters(params)).await
    }

    /// Find semantically similar code using vector search
    #[tool(description = "Find code snippets semantically similar to a query using embeddings")]
    async fn get_similar_code(
        &self,
        Parameters(GetSimilarCodeParams {
            query,
            directory,
            limit,
            embedding_profile,
        }): Parameters<GetSimilarCodeParams>,
    ) -> Result<CallToolResult, McpError> {
        let limit = limit.unwrap_or(5);
        crate::tools::endpoints::query::get_similar_code(
            &query,
            &directory,
            limit,
            embedding_profile.as_deref(),
            self.runtime.workspace_locks(),
            Some(self.runtime.search_cache()),
        )
        .await
    }

    /// Manually index a codebase directory with automatic change detection
    #[tool(
        description = "Manually index a codebase directory (incremental indexing with Merkle tree change detection)"
    )]
    async fn index_codebase(
        &self,
        Parameters(params): Parameters<crate::tools::endpoints::index::IndexCodebaseParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::endpoints::index::index_codebase(
            params,
            self.runtime.background_sync_manager(),
            self.runtime.workspace_locks(),
            Some(self.runtime.search_cache()),
        )
        .await
    }

    /// Clear corrupted cache, index, and vector store files
    #[tool(
        description = "Delete the on-disk metadata cache, tantivy index and vector store (fixes 'Failed to open MetadataCache'). include_hypergraph=true also wipes the persisted graph snapshot, so the next build is full; dry_run=true only lists what would go. The response names every directory cleared."
    )]
    async fn clear_cache(
        &self,
        Parameters(params): Parameters<crate::tools::endpoints::cache::ClearCacheParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::endpoints::cache::clear_cache(
            params,
            self.runtime.sync_manager(),
            self.runtime.workspace_locks(),
            Some(self.runtime.search_cache()),
        )
        .await
    }

    /// Report runtime-owned background task, sync, cache, semantic, and process state
    #[tool(
        description = "Report MCP server runtime state: tracked sync directories, search cache keys, semantic project cache, background sync task status, PID, and RSS."
    )]
    async fn runtime_status(
        &self,
        Parameters(params): Parameters<crate::tools::endpoints::runtime::RuntimeStatusParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::endpoints::runtime::runtime_status(&self.runtime, params).await
    }

    /// Report per-query memory of one loaded rust-analyzer analysis
    #[tool(
        description = "Memory of an ALREADY LOADED rust-analyzer analysis per salsa ingredient (memo count, heap where measured, largest first), plus a whole-daemon breakdown of rss + swap (mappings, allocator free space, salsa, interners, unattributed). Never loads a workspace to answer. `heap` is a lower bound: compare accounted_bytes with rss_kib. `top` caps the lists."
    )]
    async fn analysis_memory(
        &self,
        Parameters(params): Parameters<crate::tools::endpoints::runtime::AnalysisMemoryParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::endpoints::runtime::analysis_memory(&self.runtime, params).await
    }

    /// Clear runtime-owned in-memory caches and sync tracking
    #[tool(
        description = "Clear MCP runtime caches and sync tracking. scope values: all, workspace, semantic_only, search_cache_only, sync_tracking_only. Pass workspace to target one workspace. This does not stop the background sync task; process shutdown cancels tasks through ServerRuntime."
    )]
    async fn clear_runtime(
        &self,
        Parameters(params): Parameters<crate::tools::endpoints::runtime::ClearRuntimeParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::endpoints::runtime::clear_runtime(&self.runtime, params).await
    }

    // ----- Hypergraph tools (Layer 7) -----

    #[tool(
        description = "Build or reuse the immutable HIR graph that graph and audit tools read (all features, lib/bin targets; no test cfg or build-script outputs). Scope = `directory`: a workspace root, one member, or any directory inside a workspace (a group of members, no Cargo.toml of its own needed), optionally narrowed by `crates`; calls between the scope's crates are edges, calls leaving it are TargetOutsideGraph. The response lists the crates the graph holds. Source edits during the build reload a fresh slice; after three changed attempts it fails without replacing CURRENT. force_rebuild makes a fresh instance. Ambiguous paths take target selectors: app[lib]::helper / app[bin]::helper."
    )]
    async fn build_hypergraph(
        &self,
        Parameters(params): Parameters<crate::tools::params::BuildHypergraphParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::core::build_hypergraph(params).await
    }

    #[tool(
        description = "Lossless machine-readable export of an immutable HIR graph, paged by table. Call without `table` for metadata, coverage and graph_id, then page each listed table with graph_id and next_cursor. A CURRENT change mid-export is an error, never mixed pages. For bulk offline export use the rmc-graph graph_export example (JSONL)."
    )]
    async fn export_graph(
        &self,
        Parameters(params): Parameters<crate::tools::params::GraphExportParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::core::export_graph(params).await
    }

    #[tool(
        description = "List `use`/extern-crate imports in a module from the persisted hypergraph. For complete module-level dependencies including fully-qualified inline references, use module_dependencies."
    )]
    async fn get_imports(
        &self,
        Parameters(params): Parameters<crate::tools::params::GraphImportsParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::core::get_imports(params).await
    }

    #[tool(
        description = "List modules referenced by a module, combining `use`/extern-crate imports with non-import usage edges, including fully-qualified inline paths. Results are grouped by target module and include import/usage counts plus contributing symbols unless `summary=true`."
    )]
    async fn module_dependencies(
        &self,
        Parameters(params): Parameters<crate::tools::params::ModuleDependenciesParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::core::module_dependencies(params).await
    }

    #[tool(
        description = "List items declared in or re-exported from a module that are visible from a given consumer module"
    )]
    async fn get_exports(
        &self,
        Parameters(params): Parameters<crate::tools::params::GraphExportsParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::core::get_exports(params).await
    }

    #[tool(
        description = "List re-exports (the subset of get_exports that came via `pub use`) visible from a given consumer module"
    )]
    async fn get_reexports(
        &self,
        Parameters(params): Parameters<crate::tools::params::GraphReexportsParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::core::get_reexports(params).await
    }

    #[tool(
        description = "List every explicit `pub use` (or `pub(crate)` / `pub(in path)` / `pub(super)`) declared in a module, regardless of whether it's reachable from any specific consumer. Use this to audit a module's declared re-export surface; for visibility-filtered re-exports use get_reexports instead."
    )]
    async fn get_declared_reexports(
        &self,
        Parameters(params): Parameters<crate::tools::params::GraphDeclaredReexportsParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::core::get_declared_reexports(params).await
    }

    #[tool(
        description = "Find every workspace module that imports the given symbol (matched by qualified name)"
    )]
    async fn who_imports(
        &self,
        Parameters(params): Parameters<crate::tools::params::WhoImportsParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::core::who_imports(params).await
    }

    #[tool(
        description = "List resolved non-import references to a symbol, with file/byte range, semantic relation (Call, TraitDispatch, FunctionReference, TypeRef, Construct, Read, Write, Use, Implements), category and consumer_item/consumer_function. Imports are separate bindings. Includes aliases, fields and trait implementation bodies. This is configured-loader coverage, not a completeness claim."
    )]
    async fn who_uses(
        &self,
        Parameters(params): Parameters<crate::tools::params::WhoUsesParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::core::who_uses(params).await
    }

    #[tool(
        description = "Aggregation rollup of resolved non-import references, grouped by lexical consumer module with total count and Read/Write/Test/Other category breakdown. Category is independent of semantic relation: these counts are not call counts. Unresolved indirect calls are separate records returned by calls_from."
    )]
    async fn who_uses_summary(
        &self,
        Parameters(params): Parameters<crate::tools::params::WhoUsesSummaryParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::core::who_uses_summary(params).await
    }

    #[tool(
        description = "Call/TraitDispatch sites targeting a function, from function bodies, with relation, category and source site. Concrete trait calls name the impl; generic/dyn calls name the trait method. Excludes function values, types and imports — use who_uses for every resolved reference. Closures count toward the enclosing fn."
    )]
    async fn who_calls(
        &self,
        Parameters(params): Parameters<crate::tools::params::WhoCallsParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::core::who_calls(params).await
    }

    #[tool(
        description = "Outgoing Call/TraitDispatch sites from a function body (relation, category), plus every unresolved call of that body with range and reason (IndirectCallable, TargetOutsideGraph, Unresolved), not paginated. Excludes type and function-value references and imports. No points-to analysis. Closures count toward the enclosing fn."
    )]
    async fn calls_from(
        &self,
        Parameters(params): Parameters<crate::tools::params::CallsFromParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::core::calls_from(params).await
    }

    #[tool(
        description = "Tree of outgoing calls from `root`, `depth` default 3, max 8. Each node: fn_qualified_name, crate_name, callees; truncated_at_cycle = already expanded elsewhere in the tree, truncated_at_depth = unvisited callees remain."
    )]
    async fn call_graph(
        &self,
        Parameters(params): Parameters<crate::tools::params::CallGraphParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::core::call_graph(params).await
    }

    #[tool(
        description = "`who_calls(target)` filtered to call sites whose *caller fn* lives in the named crate. Note: this filters by the caller's crate, not the target's. Useful for asking 'which fns inside crate X call Y?' regardless of which crate Y lives in."
    )]
    async fn callers_in_crate(
        &self,
        Parameters(params): Parameters<crate::tools::params::CallersInCrateParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::core::callers_in_crate(params).await
    }

    #[tool(
        description = "Reverse BFS from `target`: counts distinct caller fns reachable backward up to `depth` hops. Returns { direct_callers, transitive_callers, depth_reached, truncated_at_depth }. Counts *fns*, not call sites — a fn that calls target 5 times counts as 1 caller. `depth` defaults to 3 and is capped at 8. depth=0 returns zeros; depth=1 is just the direct caller count."
    )]
    async fn recursive_callers_count(
        &self,
        Parameters(params): Parameters<crate::tools::params::RecursiveCallersCountParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::core::recursive_callers_count(params).await
    }

    #[tool(
        description = "Scan a local crate for `pub` items with no cross-crate importer or reference — candidates for downgrading to `pub(crate)`. Conservative: may miss items used only through public type signatures."
    )]
    async fn dead_pub_in_crate(
        &self,
        Parameters(params): Parameters<crate::tools::params::DeadPubParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::surface::dead_pub_in_crate(params).await
    }

    #[tool(
        description = "Run dead_pub_in_crate over every local crate in the workspace and return a single aggregated report. Each finding includes file path + byte span so callers can navigate directly to the declaration."
    )]
    async fn dead_pub_report(
        &self,
        Parameters(params): Parameters<crate::tools::params::DeadPubReportParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::surface::dead_pub_report(params).await
    }

    #[tool(
        description = "All cross-crate consumer→producer edges in the workspace, with the symbols carrying each edge (sorted by total ref count desc). Local inherent method calls and local trait-declaration dispatch are captured in usage counts as Method items; unresolved indirect calls such as external dyn-trait dispatch or generic Fn calls remain blind spots."
    )]
    async fn crate_edges(
        &self,
        Parameters(params): Parameters<crate::tools::params::CrateEdgesParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::crates::crate_edges(params).await
    }

    #[tool(
        description = "Architecture rule check over crate_edges. Each rule: glob `consumer`/`producer` crate patterns, optional consumer_kinds (default lib, bin), except, severity, message. Returns one violation per rule × matching edge with sample symbols and ref counts. Blind to unresolved indirect calls (external dyn-trait, generic Fn), as crate_edges is."
    )]
    async fn forbidden_dependency_check(
        &self,
        Parameters(params): Parameters<crate::tools::params::ForbiddenDependencyCheckParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::crates::forbidden_dependency_check(params).await
    }

    #[tool(
        description = "Enumerate the variants of an enum: returns one row per variant with display_name, qualified_name, and (file, byte span) so callers can navigate to the declaration. `target` is the enum's qualified name (e.g. `my_crate::ErrorKind`). Use this with who_uses(MyEnum::SomeVariant) to investigate per-variant fan-in."
    )]
    async fn enum_variants(
        &self,
        Parameters(params): Parameters<crate::tools::params::EnumVariantsParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::surface::enum_variants(params).await
    }

    #[tool(
        description = "Outer attributes and doc-comment lines recorded for the Item at `target`. Returns the trimmed source text of each `#[...]` attribute (e.g. `#[derive(Debug, Clone)]`, `#[must_use]`, `#[non_exhaustive]`, `#[inline]`) and each doc-comment line as `/// ...` (one entry per line). Source order preserved. Empty list when the item has no attributes or its AST source can't be resolved."
    )]
    async fn item_attributes(
        &self,
        Parameters(params): Parameters<crate::tools::params::ItemAttributesParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::surface::item_attributes(params).await
    }

    #[tool(
        description = "Items in a crate with an attribute or `///` doc line matching `attribute_pattern`: a bare path (`derive`, `must_use`, `cfg`) or a doc-body prefix (`SAFETY`). Matching is anchored at the attribute start, so a mention inside another attribute does not count. Each row has match_location attr|doc."
    )]
    async fn items_with_attribute(
        &self,
        Parameters(params): Parameters<crate::tools::params::ItemsWithAttributeParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::surface::items_with_attribute(params).await
    }

    #[tool(
        description = "Heuristic: `pub type` aliases in a crate whose module also has `pub use … as <alias>` — possibly a re-export disguised as an alias. Cannot confirm both point at the same target; verify with find_definition."
    )]
    async fn pub_use_pub_type_audit(
        &self,
        Parameters(params): Parameters<crate::tools::params::PubUsePubTypeAuditParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::surface::pub_use_pub_type_audit(params).await
    }

    #[tool(
        description = "Walk every `pub use` re-export of `target` (and every re-export of those re-exports) up to 8 hops with cycle detection. Returns one link per visited binding, breadth-first, with the from-module qualified name, visible_name, and depth. Useful for auditing the public surface of a type — i.e. \"every place `Token` is re-exported and the canonical declaration\"."
    )]
    async fn re_export_chain(
        &self,
        Parameters(params): Parameters<crate::tools::params::ReExportChainParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::surface::re_export_chain(params).await
    }

    #[tool(
        description = "Per local crate: efferent (Ce) and afferent (Ca) crate counts, Martin instability Ce/(Ce+Ca) (0 stable, 1 unstable) and abstractness (traits + pub type aliases) / items; 0.0 on degenerate counts. sort_by: instability | item_count | afferent | efferent | abstractness (descending); top_n caps rows."
    )]
    async fn crate_dependency_metric(
        &self,
        Parameters(params): Parameters<crate::tools::params::CrateDependencyMetricParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::crates::crate_dependency_metric(params).await
    }

    #[tool(
        description = "Workspace-wide name-collision report: cross-crate type collisions, module names that shadow another crate, within-crate type duplicates, and fn names that appear in 4+ crates. Optional `scope`: `all` (default, current behavior), `local` (lib/bin targets only), or `local_no_vendor` (lib/bin targets excluding source under vendor/)."
    )]
    async fn overlaps(
        &self,
        Parameters(params): Parameters<crate::tools::params::OverlapsParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::surface::overlaps(params).await
    }

    #[tool(
        description = "Recursive module/item tree of a crate. Without `depth`, a tree over 400 nodes is cut at the deepest level that fits, with truncated_at_depth and counts in the response."
    )]
    async fn module_tree(
        &self,
        Parameters(params): Parameters<crate::tools::params::ModuleTreeParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::core::module_tree(params).await
    }

    #[tool(
        description = "List crate-owned type items from the hypergraph snapshot. Defaults to Struct, Enum, Union, Trait, and TypeAlias; optional filters support pure `pub` only, associated types, test-module exclusion, and pagination. Requires build_hypergraph to have created a snapshot first."
    )]
    async fn crate_types(
        &self,
        Parameters(params): Parameters<crate::tools::params::CrateTypesParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::surface::crate_types(params).await
    }

    #[tool(
        description = "WRITES files: parseable Rust skeletons (function bodies and initializers stripped) under `<directory>/.skeleton/`, mirroring the source layout, plus one aggregate `<package>.rs` per package — compact codebase context. Requires build_hypergraph."
    )]
    async fn crate_skeleton(
        &self,
        Parameters(params): Parameters<crate::tools::params::CrateSkeletonParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::skeleton::crate_skeleton(params).await
    }

    #[tool(
        description = "Workspace-wide counters: nodes by kind, items by ItemKind, bindings by kind, visibility breakdown, pub_crate/total_items encapsulation ratio. In `visibility`, module_private is the canonical private bucket; pub_self/private are legacy aliases (see visibility_notes); restricted_to covers pub(super)/pub(in path)."
    )]
    async fn workspace_stats(
        &self,
        Parameters(params): Parameters<crate::tools::params::WorkspaceStatsParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::core::workspace_stats(params).await
    }

    #[tool(
        description = "Recorded signature of a function (free, inherent, trait declaration): is_async, self_param, params (name, type, by_ref, mutability), return_type, generics with declaration-site bounds — where-clause bounds are NOT included. Types rendered by rust-analyzer with allocator/hasher noise trimmed. `signature: null` when the target is not a fn."
    )]
    async fn function_signature(
        &self,
        Parameters(params): Parameters<crate::tools::params::FunctionSignatureParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::surface::function_signature(params).await
    }

    #[tool(
        description = "Local functions in a crate whose signature matches every given filter: has_param_type / returns_type_pattern (case-sensitive substrings of rendered types), self_kind (none | owned | ref | ref_mut). Trait-impl methods excluded. Sorted by qualified name, paged; `summary` drops the signature payload."
    )]
    async fn functions_with_filter(
        &self,
        Parameters(params): Parameters<crate::tools::params::FunctionsWithFilterParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::surface::functions_with_filter(params).await
    }

    #[tool(
        description = "Every `unsafe { }` block in local crates: file, span, line count, enclosing fn, has_safety_comment (`SAFETY` within the 5 preceding lines). Use to find unsafe blocks missing `// SAFETY:` or to review unsafe size. Live syntax walk; the cost is the workspace load."
    )]
    async fn unsafe_audit(
        &self,
        Parameters(params): Parameters<crate::tools::params::UnsafeAuditParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::audits::unsafe_audit(params).await
    }

    #[tool(
        description = "Local `static` items holding global mutable state — `static mut`, LazyLock, OnceLock, OnceCell — classified by HIR type, not text. One finding per matched pattern: qualified_name, pattern, type, file, span. `lazy_static!` is NOT detected; use items_with_attribute or grep for it. Finds hidden singletons (config, clocks, RNGs)."
    )]
    async fn mut_static_audit(
        &self,
        Parameters(params): Parameters<crate::tools::params::MutStaticAuditParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::audits::mut_static_audit(params).await
    }

    #[tool(
        description = "Pure `pub` local items without a `///` doc comment (pub(crate) and private are skipped). Optional crate_name and item_kind (default: documentable kinds, no variants or associated items); test items skipped by default. Each finding: qualified_name, kind, file, span. Reads the hypergraph snapshot, no rust-analyzer load."
    )]
    async fn missing_docs_audit(
        &self,
        Parameters(params): Parameters<crate::tools::params::MissingDocsAuditParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::surface::missing_docs_audit(params).await
    }

    #[tool(
        description = "Local structs/enums/unions (pub only by default) missing any of `required_derives`, e.g. [\"Debug\", \"Clone\"]; path qualifiers are ignored. Each finding: qualified_name, kind, file, span, current_derives, missing_derives. Optional crate_name, item_kind; test items skipped by default. Reads the hypergraph snapshot, no rust-analyzer load."
    )]
    async fn derive_audit(
        &self,
        Parameters(params): Parameters<crate::tools::params::DeriveAuditParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::surface::derive_audit(params).await
    }

    #[tool(
        description = "Functions in recursion cycles (self or mutual), by bounded DFS over the call graph up to max_cycle_length (default 5, max 12); each cycle reported once. Per cycle: fns in order, cycle_length, direct_recursion. crate_name keeps cycles with at least one member in that crate."
    )]
    async fn recursion_check(
        &self,
        Parameters(params): Parameters<crate::tools::params::RecursionCheckParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::audits::recursion_check(params).await
    }

    #[tool(
        description = "Channel constructors in local crates — tokio and std mpsc, crossbeam, flume, bounded and unbounded; aliased imports resolved. Each finding: kind, bounded, literal capacity if any, file, span, enclosing fn. Use to find unbounded channels. Tests skipped by default; the cost is the workspace load."
    )]
    async fn channel_capacity_audit(
        &self,
        Parameters(params): Parameters<crate::tools::params::ChannelCapacityAuditParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::audits::channel_capacity_audit(params).await
    }

    #[tool(
        description = "Pattern hits in local fn bodies: unwrap, expect, panic_macros, unwrap_unchecked, transmute, await_in_guard_scope, self_recursion, unbounded_loop (pick with `patterns`). Each finding: enclosing fn, pattern, file, span, short context. Heuristic: unwrap is by method name, guard scope by text, event loops get flagged. Tests skipped by default. Requires build_hypergraph."
    )]
    async fn fn_body_audit(
        &self,
        Parameters(params): Parameters<crate::tools::params::FnBodyAuditParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::audits::fn_body_audit(params).await
    }

    #[tool(
        description = "Semantic neighbours of an item: takes the source of `target` (qualified name) and runs vector search with it, self-match dropped. Optional threshold, limit (default 10), item_kind. For \"what else looks like X\" — duplicate error types, parser variants. Requires both build_hypergraph and index_codebase."
    )]
    async fn similar_to_item(
        &self,
        Parameters(params): Parameters<crate::tools::params::SimilarToItemParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::similarity::similar_to_item(
            params,
            self.runtime.workspace_locks(),
            Some(self.runtime.search_cache()),
        )
        .await
    }

    #[tool(
        description = "Workspace-wide near-duplicate audit: embeds every item's source and returns similar pairs or single-linkage clusters (output_mode, default clusters) above `threshold` (default: the embedding profile's tuned cutoff). For duplicate detection and refactor planning. First run embeds everything (seconds to minutes), reruns are cached. Requires build_hypergraph, not index_codebase."
    )]
    async fn semantic_overlaps(
        &self,
        Parameters(params): Parameters<crate::tools::params::SemanticOverlapsParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::similarity::semantic_overlaps(
            params,
            self.runtime.workspace_locks(),
        )
        .await
    }

    #[tool(
        description = "Task-focused subgraph (nodes, typed edges, hierarchy) of the workspace graph, seeded by `seed_qualified_names` (exact; best for pinpoint navigation) or `task_prompt` (hybrid search; needs index_codebase). Bounded view — max_nodes 80, depth 3 — not a complete export; unresolved seeds go to diagnostics. format: json | mermaid | outline | all. Requires build_hypergraph."
    )]
    async fn build_codemap(
        &self,
        Parameters(crate::tools::params::BuildCodemapParams {
            directory,
            task_prompt,
            embedding_profile,
            seed_qualified_names,
            max_nodes,
            depth,
            max_incoming_per_node,
            embedding_policy,
            format,
            include_snippets,
        }): Parameters<crate::tools::params::BuildCodemapParams>,
    ) -> Result<CallToolResult, McpError> {
        crate::tools::graph::codemap::handle_build_codemap(
            &directory,
            task_prompt.as_deref(),
            embedding_profile.as_deref(),
            seed_qualified_names.as_deref(),
            max_nodes,
            depth,
            max_incoming_per_node,
            embedding_policy.as_deref(),
            format.as_deref(),
            include_snippets,
            self.runtime.workspace_locks(),
            Some(self.runtime.search_cache()),
        )
        .await
    }
}

/// Tools whose schemas Claude Code loads into the prompt at session start; every
/// other tool stays deferred behind its tool search.
///
/// Why only these: with tool search on, an agent reaches for `grep` before it
/// spends a search call on loading a schema, and these three are what replaces
/// `grep` over code. Each costs a few hundred tokens up front; the whole set of
/// ~60 tools inline cost ~50k per session start, which is why deferral is on.
/// Graph tools (`who_calls`, …) are left out: they answer only after
/// `build_hypergraph`, so they are not a cold-start grep replacement.
///
/// Mechanism: Claude Code reads `_meta["anthropic/alwaysLoad"] = true` on a
/// listed tool as "never defer this one", independent of the server-level
/// `alwaysLoad` in `.mcp.json`. Other clients ignore the key.
const EAGER_TOOLS: &[&str] = &["search", "find_definition", "find_references"];

fn tools_with_load_hints(mut tools: Vec<rmcp::model::Tool>) -> Vec<rmcp::model::Tool> {
    for tool in &mut tools {
        if EAGER_TOOLS.contains(&tool.name.as_ref()) {
            let mut meta = rmcp::model::Meta::new();
            meta.0
                .insert("anthropic/alwaysLoad".into(), serde_json::Value::Bool(true));
            tool.meta = Some(meta);
        }
    }
    tools
}

/// Arguments that name WHAT a call asked, logged as ` key=value` pairs.
/// Strings are quoted (`{:?}`) so a value with spaces stays one token.
const LOGGED_NAME_ARGUMENTS: &[&str] = &[
    "symbol_name",
    "target",
    "crate_name",
    "krate",
    "module",
    "new_name",
    "consumer",
];

/// Free-text arguments: only their length is logged (a prompt can be long
/// and is not what tells one slow call from another).
const LOGGED_TEXT_LENGTHS: &[&str] = &["keyword", "query", "task_prompt"];

/// A logged name longer than this is cut (with `…`): the line stays a line.
const LOGGED_VALUE_CHARS: usize = 80;

/// ` [symbol_name="spawn" exact=true at=/w/src/lib.rs:12:5 keyword_len=9]`, or
/// empty when the call carries none of the arguments above.
///
/// Why: a slow `find_references` in the log said only the tool and the
/// directory, so it could not be pinned on a request (34 s on a large
/// workspace, 2026-11-26: std path or not?). `--tool-latency` reads the bracket back
/// (`tool_latency::parse_mem`): it follows the directory, opens with ` [`,
/// and is the last thing before ` took`.
fn call_arguments_summary(arguments: Option<&rmcp::model::JsonObject>) -> String {
    let Some(arguments) = arguments else {
        return String::new();
    };
    let mut parts = Vec::new();
    for key in LOGGED_NAME_ARGUMENTS {
        if let Some(value) = arguments.get(*key).and_then(|v| v.as_str()) {
            let value: String = if value.chars().count() > LOGGED_VALUE_CHARS {
                value.chars().take(LOGGED_VALUE_CHARS).chain(['…']).collect()
            } else {
                value.to_string()
            };
            parts.push(format!("{key}={value:?}"));
        }
    }
    if let Some(exact) = arguments.get("exact").and_then(|v| v.as_bool()) {
        parts.push(format!("exact={exact}"));
    }
    if let Some(file) = arguments.get("file_path").and_then(|v| v.as_str()) {
        let mut at = format!("at={file}");
        for key in ["line", "column"] {
            match arguments.get(key).and_then(|v| v.as_u64()) {
                Some(n) => at += &format!(":{n}"),
                None => break,
            }
        }
        parts.push(at);
    }
    for key in LOGGED_TEXT_LENGTHS {
        if let Some(text) = arguments.get(*key).and_then(|v| v.as_str()) {
            parts.push(format!("{key}_len={}", text.chars().count()));
        }
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" [{}]", parts.join(" "))
    }
}

/// `call_tool` and `list_tools` are written out rather than generated by
/// `#[tool_handler]`: the macro always emits both, and `call_tool` is the one
/// door every tool passes through — the place to log what each call did to
/// the daemon's memory (see `rmc_engine::mem_trace`). `list_tools` is the
/// macro's body verbatim.
impl ServerHandler for SearchToolRouter {
    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParam,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        // The directory is named because one daemon serves every checkout: a
        // call against a workspace nobody else uses loads its own analysis.
        let directory = request
            .arguments
            .as_ref()
            .and_then(|args| args.get("directory"))
            .and_then(|dir| dir.as_str())
            .map(|dir| format!(" {dir}"))
            .unwrap_or_default();
        let mut refactor = super::refactor_log::Call::start(
            "server", self.connection, serde_json::to_value(&context.id).expect("request id serializes"),
            &request.name, request.arguments.as_ref(),
        );
        let mem = rmc_engine::mem_trace::MemSpan::start_logged(format!(
            "tool {}{}{}{}",
            request.name,
            directory,
            call_arguments_summary(request.arguments.as_ref()),
            refactor.as_ref().map(|call| call.memory_tag()).unwrap_or_default(),
        ));
        let tool = request.name.clone();
        let cancellation = context.ct.clone();
        let tcc = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
        // rmcp sends the response from inside the task it spawned for this
        // request, so a panic that leaves this future sends none: the client
        // would wait out its timeout. See `panic_boundary`.
        let work = crate::panic_boundary::answer_or_error(&tool, self.tool_router.call(tcc));
        tokio::pin!(work);
        let result = if let Some(call) = &refactor {
            tokio::select! {
                result = &mut work => result,
                _ = cancellation.cancelled() => {
                    call.context_cancelled();
                    work.await
                }
            }
        } else {
            work.await
        };
        if let Some(call) = &mut refactor {
            call.finish_result(&result);
        }
        mem.finish();
        result
    }

    async fn list_tools(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParam>,
        _context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::ListToolsResult, McpError> {
        Ok(rmcp::model::ListToolsResult::with_all_items(
            tools_with_load_hints(self.tool_router.list_all()),
        ))
    }

    fn get_info(&self) -> ServerInfo {
        ServerInfo {
            protocol_version: ProtocolVersion::V_2024_11_05,
            capabilities: ServerCapabilities::builder()
                .enable_prompts()
                .enable_resources()
                .enable_tools()
                .build(),
            server_info: Implementation::from_build_env(),
            // Loaded into every client session at start: keep it to the
            // contracts shared by many tools. Per-tool detail lives in TOOLS.md.
            instructions: Some("Rust code intelligence server: search, definitions, references, renames, dependencies, call graphs, semantic similarity, persisted hypergraph queries, workspace audits, cache/index maintenance. Every path parameter (`directory`, `file_path`, …) must be ABSOLUTE: one daemon serves every working directory and shares no cwd with your session; relative paths are refused. `directory` is the workspace root (the directory with Cargo.toml); graph tools take the directory their graph was built for, which may also be one member or a group of members (see `build_hypergraph`). List tools page with `limit` (default 50), `offset` and `summary` (drops bulky per-item fields); the list is sorted first, then sliced, and the response carries `total_match_count` — more pages exist while it exceeds `offset + returned`. Graph and audit tools need `build_hypergraph` first. Full per-tool notes: TOOLS.md in the server repository."
                .into(),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_router_creation() {
        let _router = SearchToolRouter::new();
        // Just verify it can be created
        assert!(true);
    }

    /// Every name in EAGER_TOOLS is a real tool and carries the hint on the
    /// wire; a renamed tool would otherwise silently fall back to deferred.
    #[test]
    fn eager_tools_exist_and_carry_always_load() {
        let tools = tools_with_load_hints(SearchToolRouter::new().tool_router.list_all());
        for name in EAGER_TOOLS {
            let tool = tools
                .iter()
                .find(|t| t.name == *name)
                .unwrap_or_else(|| panic!("EAGER_TOOLS names unknown tool `{name}`"));
            let wire = serde_json::to_value(tool).unwrap();
            assert_eq!(wire["_meta"]["anthropic/alwaysLoad"], true, "{name}");
        }
        let marked = tools.iter().filter(|t| t.meta.is_some()).count();
        assert_eq!(marked, EAGER_TOOLS.len(), "only EAGER_TOOLS are marked");
    }

    /// What a call asked lands in its `mem:` line; arguments that do not say
    /// what was asked (directory, pagination) do not, free text only by length.
    #[test]
    fn the_log_line_names_what_a_call_asked() {
        let args = |value: serde_json::Value| value.as_object().unwrap().clone();
        assert_eq!(
            call_arguments_summary(Some(&args(serde_json::json!({
                "directory": "/w", "symbol_name": "std::thread::spawn", "exact": true,
            })))),
            r#" [symbol_name="std::thread::spawn" exact=true]"#
        );
        assert_eq!(
            call_arguments_summary(Some(&args(serde_json::json!({
                "directory": "/w", "symbol_name": "new", "file_path": "/w/src/a b.rs",
                "line": 12, "column": 5, "new_name": "make",
            })))),
            r#" [symbol_name="new" new_name="make" at=/w/src/a b.rs:12:5]"#
        );
        assert_eq!(
            call_arguments_summary(Some(&args(serde_json::json!({
                "directory": "/w", "keyword": "two wörds", "limit": 5,
            })))),
            // Characters, not bytes.
            " [keyword_len=9]"
        );
        let long = "x".repeat(200);
        let cut = call_arguments_summary(Some(&args(serde_json::json!({ "target": long }))));
        assert_eq!(cut, format!(" [target=\"{}…\"]", "x".repeat(LOGGED_VALUE_CHARS)));
        assert_eq!(
            call_arguments_summary(Some(&args(serde_json::json!({ "directory": "/w" })))),
            ""
        );
        assert_eq!(call_arguments_summary(None), "");
    }

    #[test]
    fn test_router_with_sync_manager() {
        use std::sync::Arc;
        let sync_mgr = Arc::new(crate::mcp::SyncManager::new(300));
        let _router = SearchToolRouter::with_sync_manager(sync_mgr);
        assert!(_router.runtime.sync_manager().is_some());
    }

    /// A tool that panics on the async side answers with an error, and the
    /// connection keeps serving. rmcp sends a response from inside the task it
    /// spawned for the request, so without the catch in `call_tool` the panic
    /// took the response with it and the client waited out its own timeout —
    /// here, the 10 s bound below.
    ///
    /// Raw JSON-RPC lines over a duplex pipe against the real `serve`, so what
    /// is checked is what a client reads off the wire.
    #[tokio::test]
    async fn a_panicking_tool_answers_with_an_error_and_the_server_keeps_serving() {
        use rmcp::ServiceExt;
        use rmcp::handler::server::router::tool::ToolRoute;
        use serde_json::{Value, json};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let mut router = SearchToolRouter::new();
        router.tool_router.add_route(ToolRoute::new_dyn(
            rmcp::model::Tool::new("panic_probe", "panics", std::sync::Arc::new(serde_json::Map::new())),
            |_| Box::pin(async { panic!("boom in a tool") }),
        ));
        let (server_io, client_io) = tokio::io::duplex(1 << 16);
        let server = tokio::spawn(async move {
            let service = router.serve(server_io).await.expect("handshake");
            let _ = service.waiting().await;
        });

        let (reader, mut writer) = tokio::io::split(client_io);
        let mut lines = BufReader::new(reader).lines();
        let mut send = async |message: Value| {
            writer.write_all(format!("{message}\n").as_bytes()).await.unwrap();
        };
        send(json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2024-11-05", "capabilities": {},
            "clientInfo": { "name": "test", "version": "0" } } }))
        .await;
        let mut answer = async |id: u64| loop {
            let line = tokio::time::timeout(std::time::Duration::from_secs(10), lines.next_line())
                .await
                .expect("an answer, not a client timeout")
                .unwrap()
                .expect("the connection is open");
            let value: Value = serde_json::from_str(&line).unwrap();
            if value["id"] == json!(id) {
                return value;
            }
        };
        answer(1).await;
        send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).await;

        send(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": { "name": "panic_probe", "arguments": {} } }))
        .await;
        let failed = answer(2).await;
        let message = failed["error"]["message"].as_str().unwrap_or_default().to_owned();
        assert!(
            message.contains("panic_probe") && message.contains("boom in a tool"),
            "the error names the tool and the panic: {failed}"
        );

        // Same connection, next request: the server is still there.
        send(json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list" })).await;
        assert!(answer(3).await["result"]["tools"].is_array());
        server.abort();
    }
}
