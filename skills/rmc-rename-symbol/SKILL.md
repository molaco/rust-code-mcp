---
name: rmc-rename-symbol
description: Preview or apply a checked Rust rename through shared MCP.
argument-hint: "<symbol-name> [new-name]"
allowed-tools: Read, mcp__rust-code-mcp__*
---

# Checked Rust rename

Use `rename_symbol` for a single symbol or module, `rename_batch` for an atomic
family rename. Neither requires a hypergraph or a separate rust-analyzer.
Pass the absolute Cargo workspace as `directory`. Preserve the requested
`target`; omission uses Cargo configuration.

Preview with `apply=false, show_edits=true`. Inspect the JSON `changed`,
`resources`, `directories`, `moves` and `notes`. `changed[].changes` contains
line/deleted/inserted text; resources list creations/deletions and sizes.
Name search is exact, including fields and `Type::method` paths. Ambiguous or
incomplete results are refused. `file_path` and `kind` filter candidates;
`file_path`, `line`, `column` select an exact position (1-based UTF-8 bytes).
The expected token must match `symbol_name`; Unicode/raw names are supported.

When the user requested execution, apply with `apply=true`. The shared writer
checks original source bytes and resource existence, serializes cooperating
writers, recovers failed publication where possible and synchronizes analysis
before responding. It is recoverable, not crash-atomic. Errors carry typed
`apply_state`; inspect `disk_state`, `written`, `restored`, `uncertain` and
`backups`. Never repeat a lost apply automatically.

For sequential steps, wait for each successful response, then follow returned
`moves` for later paths. Module file operations belong in sequential mode.
`rename_batch` computes every step on the untouched tree, merges identical and
struct-shorthand edits, refuses conflicts/resource operations, then writes
once. Any failed step prevents the entire atomic write. Steps accept exact
`symbol` with optional `file`/`kind`, or file/line and byte `column` or UTF-16
`character`. An `ident`/file/new sweep can restrict edits with `confine`;
inspect reported escaping occurrences rather than silently widening the scope.

RA can miss macro-body and generated references, and may allow local shadowing.
Inspect remaining old names and destination bindings; compile affected targets.
Comments, strings and documentation may need separate edits. A rename-to-self
preview is a reference probe within these limits; a small edit set does not
prove a symbol is dead.

Supported shell clients: `tools/refactor/ra.py rename`, `ra.py rename-batch`
(FILE LINE OLD NEW spec), and `ra_rename_batch.py` (JSON steps, `--atomic`).
These use MCP, preserve `--target` and reject old daemons lacking apply support.
See `TOOLS.md#rename_symbol` and `TOOLS.md#rename_batch` for the full contracts.
