// Phase 1: Modular structure
mod endpoints;
mod params;
mod paths;
mod router;
pub mod refactor_log;

// Hypergraph (Layer 7): MCP tools backed by the persisted graph snapshot.
mod graph;

pub use router::SearchToolRouter;
pub use router::SearchToolRouter as SearchTool;
pub use endpoints::index::{index_codebase, IndexCodebaseParams};
