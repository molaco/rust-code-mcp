//! Search and navigation parameter structs.

use rmcp::schemars;

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub(crate) struct SearchParams {
    #[schemars(description = "Path to the directory to search")]
    pub directory: String,
    #[schemars(description = "Keyword to search for")]
    pub keyword: String,
    #[schemars(
        description = "Embedding profile; default local-cpu-small (must match the index)."
    )]
    pub embedding_profile: Option<String>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub(crate) struct FileContentParams {
    #[schemars(description = "Path to the file to read")]
    pub file_path: String,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub(crate) struct FindDefinitionParams {
    #[schemars(description = "Cargo target triple (or absolute target JSON path). Omit to use Cargo configuration, including build.target. Explicit targets have separate cached analysis contexts; files and the workspace writer lock remain shared.")]
    pub target: Option<String>,
    #[schemars(description = "Symbol name to find the definition for (function, struct, trait, const, etc.). An item of std or a dependency is named by its path: `std::thread::spawn`.")]
    pub symbol_name: String,
    #[schemars(description = "Project root directory containing Cargo.toml")]
    pub directory: String,
    #[schemars(description = "When true, only return full symbol-name matches. Default false preserves substring/fuzzy search behavior.")]
    #[serde(default)]
    pub exact: Option<bool>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub(crate) struct FindReferencesParams {
    #[schemars(description = "Cargo target triple (or absolute target JSON path). Omit to use Cargo configuration, including build.target. Explicit targets have separate cached analysis contexts; files and the workspace writer lock remain shared.")]
    pub target: Option<String>,
    #[schemars(description = "Symbol name to find all references for. An item of std or a dependency is named by its path (`std::thread::spawn`); its references are searched in the project's own files.")]
    pub symbol_name: String,
    #[schemars(description = "Project root directory containing Cargo.toml")]
    pub directory: String,
    #[schemars(description = "When true, only resolve references for full symbol-name matches. Default false preserves substring/fuzzy search behavior.")]
    #[serde(default)]
    pub exact: Option<bool>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RenameSymbolParams {
    /// Write the checked plan. Default false: preview only.
    pub apply: Option<bool>,
    /// Include deleted/inserted text and resource contents.
    pub show_edits: Option<bool>,
    /// Optional LSP kind name filtering exact symbol candidates.
    pub kind: Option<String>,

    #[schemars(description = "Cargo target triple (or absolute target JSON path). Omit to use Cargo configuration, including build.target. Explicit targets have separate cached analysis contexts; files and the workspace writer lock remain shared.")]
    pub target: Option<String>,
    #[schemars(description = "Exact symbol name/path to rename. At a concrete position an empty string asks the Rust lexer to infer the identifier. Ambiguous names are refused.")]
    pub symbol_name: String,
    #[schemars(description = "New name for the symbol (valid Rust identifier)")]
    pub new_name: String,
    #[schemars(description = "Project root directory containing Cargo.toml")]
    pub directory: String,
    #[schemars(description = "Optional candidate file filter. With line and column selects a position. Relative paths are resolved from directory.")]
    pub file_path: Option<String>,
    #[schemars(description = "Optional 1-based line for position-based disambiguation. Provide together with file_path and column.")]
    pub line: Option<u32>,
    #[schemars(description = "Optional 1-based UTF-8 byte column for position-based disambiguation. Provide together with file_path and line.")]
    pub column: Option<u32>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub(crate) struct MoveItemParams {
    #[schemars(description = "Cargo target triple (or absolute target JSON path). Omit to use Cargo configuration, including build.target. Explicit targets have separate cached analysis contexts; files and the workspace writer lock remain shared.")]
    pub target: Option<String>,
    #[schemars(description = "Project root directory containing Cargo.toml (absolute)")]
    pub directory: String,
    #[schemars(description = "Absolute Rust path of the item to move, as `use` spells it: `my_crate::a::foo`")]
    pub item: String,
    #[schemars(description = "Absolute Rust path of an existing module to move it into: `my_crate::b`")]
    pub destination: String,
    #[schemars(description = "Write the files. Default false: compute the edit and report it, writing nothing.")]
    #[serde(default)]
    pub apply: Option<bool>,
    #[schemars(description = "Include every text edit (line, deleted, inserted) in the answer. Default false: files and edit counts only.")]
    #[serde(default)]
    pub show_edits: Option<bool>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub(crate) struct RenameCrateParams {
    #[schemars(description = "Cargo target triple (or absolute target JSON path). Omit to use Cargo configuration, including build.target. Explicit targets have separate cached analysis contexts; files and the workspace writer lock remain shared.")]
    pub target: Option<String>,
    #[schemars(description = "Project root directory containing Cargo.toml (absolute)")]
    pub directory: String,
    #[schemars(description = "Current lib name of the workspace crate, as `use` spells it (`my_crate`, not `my-crate`)")]
    pub crate_name: String,
    #[schemars(description = "New lib name")]
    pub new_name: String,
    #[schemars(description = "Write the files. Default false: compute the edit and report it, writing nothing.")]
    #[serde(default)]
    pub apply: Option<bool>,
    #[schemars(description = "Include every text edit (line, deleted, inserted) in the answer. Default false: files and edit counts only.")]
    #[serde(default)]
    pub show_edits: Option<bool>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub(crate) struct TransferParams {
    #[schemars(description = "Cargo target triple (or absolute target JSON path). Omit to use Cargo configuration, including build.target. Explicit targets have separate cached analysis contexts; files and the workspace writer lock remain shared.")]
    pub target: Option<String>,
    #[schemars(description = "Absolute Cargo workspace directory")]
    pub directory: String,
    #[schemars(description = "Transfers planned together. Paths must be absolute; mod_mv also accepts a Rust module path as source to extract an inline module.")]
    pub moves: Vec<crate::semantic::mover::transfer::Pair>,
    #[serde(default)]
    pub apply: Option<bool>,
    #[serde(default)]
    pub show_edits: Option<bool>,
    #[schemars(description = "Rewrite Rust path strings in attributes. Default true; false reports suggestions.")]
    pub strings: Option<bool>,
    #[schemars(description = "Refuse unresolved filesystem paths before writing. Default true.")]
    pub strict: Option<bool>,
    #[schemars(description = "Leave Cargo.toml path edits to the caller (ra_crate_mv). Default false.")]
    pub skip_manifests: Option<bool>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub(crate) struct GetDependenciesParams {
    #[schemars(description = "Path to the file to analyze")]
    pub file_path: String,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub(crate) struct GetCallGraphParams {
    #[schemars(description = "Path to the file to analyze")]
    pub file_path: String,
    #[schemars(description = "Optional: specific symbol to get call graph for")]
    pub symbol_name: Option<String>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub(crate) struct AnalyzeComplexityParams {
    #[schemars(description = "Path to the file to analyze")]
    pub file_path: String,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub(crate) struct GetSimilarCodeParams {
    #[schemars(description = "Code snippet or query to find similar code")]
    pub query: String,
    #[schemars(description = "Directory containing the codebase")]
    pub directory: String,
    #[schemars(description = "Number of similar results to return (default 5)")]
    pub limit: Option<usize>,
    #[schemars(
        description = "Embedding profile; default local-cpu-small (must match the index)."
    )]
    pub embedding_profile: Option<String>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RenameBatchParams {
    pub directory: String,
    pub target: Option<String>,
    /// All steps refer to the untouched tree. Resource operations are refused.
    pub steps: Vec<crate::semantic::rename::plan::Step>,
    /// Write only after all steps and merging succeed. Default false.
    pub apply: Option<bool>,
    /// Include deleted/inserted text in the JSON response.
    pub show_edits: Option<bool>,
}
