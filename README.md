# rust-code-mcp

An MCP server for searching and analyzing Rust codebases. Combines hybrid BM25 + vector search with a HIR-driven workspace **hypergraph** built on rust-analyzer, exposing 45+ tools for symbol navigation, call-graph traversal, structural audits, and semantic neighborhood queries.

**Links:** [Website](https://rust-code-mcp.pages.dev/) · [Discord](https://discord.com/invite/dENhfbtCa) — come share how you're using it; we want to hear about people's workflows.

## Architecture

![Architecture](architecture.mmd.svg)

See [.docs/ARCHITECTURE.md](.docs/ARCHITECTURE.md) for the per-module breakdown, [TOOLS.md](TOOLS.md) for the full MCP tool reference, [.docs/configure-models-guide.md](.docs/configure-models-guide.md) for embedding-model configuration, and [THEORY.md](THEORY.md) for the principles each diagnostic maps to.

## Features

- **Hybrid search** - BM25 keyword search + semantic vector similarity (RRF fusion)
- **Pluggable embedding models** - local GPU (Qwen3 via Candle/CUDA), local CPU (BGE via ONNX), or API-backed (OpenRouter); new API models are added through a config file with no recompile
- **Symbol navigation** - rust-analyzer–backed `find_definition` / `find_references` / `rename_symbol` (rename previews by default, checked apply includes module files)
- **Persisted hypergraph** - HIR-driven workspace snapshot (LMDB) with cross-crate imports, exports, re-exports, call edges, attributes, signatures, statics, and `unsafe` blocks
- **Call-graph traversal** - `who_calls` / `calls_from` / `call_graph` / `callers_in_crate` / `recursive_callers_count`
- **Structural audits** - dead public items, name collisions, module shadowing, forbidden cross-crate edges, Robert Martin instability/abstractness
- **Safety audits** - `unsafe_audit`, `mut_static_audit`, `recursion_check`, `channel_capacity_audit`, `fn_body_audit` (unwrap/panic/lock-across-await detection)
- **Doc & API hygiene audits** - `missing_docs_audit`, `derive_audit`, `pub_use_pub_type_audit`, `re_export_chain`
- **Semantic neighbors** - `similar_to_item` and workspace-wide `semantic_overlaps` clustering via cached embeddings
- **Codemap** - `build_codemap` produces a task-conditioned subgraph (seeded by symbols, expanded over hypergraph edges) with Mermaid + outline rendering
- **Complexity metrics** - LOC, cyclomatic complexity, function counts
- **Incremental indexing** - Merkle-tree change detection; background re-sync every 5 minutes

## Tools

45+ MCP tools grouped by category. Full parameter reference in [TOOLS.md](TOOLS.md).

| Category | Tools |
|----------|-------|
| Query | `search`, `get_similar_code`, `read_file_content` |
| Symbol analysis | `find_definition`, `find_references`, `rename_symbol`, `rename_batch`, `get_dependencies`, `get_call_graph`, `analyze_complexity` |
| Index lifecycle | `index_codebase`, `health_check`, `clear_cache` |
| Hypergraph build | `build_hypergraph` |
| Imports / exports | `get_imports`, `get_exports`, `get_reexports`, `get_declared_reexports` |
| Reverse lookup | `who_imports`, `who_uses`, `who_uses_summary` |
| Call graph | `who_calls`, `calls_from`, `call_graph`, `callers_in_crate`, `recursive_callers_count` |
| Workspace structure | `dead_pub_in_crate`, `dead_pub_report`, `crate_edges`, `overlaps`, `module_tree`, `crate_types`, `crate_skeleton`, `workspace_stats` |
| Architecture rules | `forbidden_dependency_check`, `crate_dependency_metric` |
| Signatures & attributes | `function_signature`, `functions_with_filter`, `enum_variants`, `item_attributes`, `items_with_attribute` |
| Safety & quality audits | `unsafe_audit`, `mut_static_audit`, `recursion_check`, `channel_capacity_audit`, `fn_body_audit` |
| Doc / API audits | `missing_docs_audit`, `derive_audit`, `pub_use_pub_type_audit`, `re_export_chain` |
| Semantic | `similar_to_item`, `semantic_overlaps` |
| Codemap | `build_codemap` |

## Skills

The [`skills/`](./skills) directory ships 26 [Claude Code skills](https://docs.claude.com/en/docs/claude-code/skills) that compose these MCP tools into ready-made audit recipes. Each skill is a self-contained `SKILL.md` with prerequisites, step-by-step prompts, and hand-offs to related skills — invoke them in Claude Code as `/<skill-name>` once installed.

| Scope | Skill | Purpose |
|-------|-------|---------|
| Workspace | `rmc-workspace-overview` | First-look audit of a Rust workspace |
| Workspace | `rmc-architecture-rules` | Enforce crate-edge rules |
| Workspace | `rmc-dependency-metric` | Rank crates by Robert Martin instability / abstractness |
| Workspace | `rmc-imports-exports` | Cross-crate imports and exports audit |
| Workspace | `rmc-type-overlaps` | Name collisions and module shadows |
| Workspace | `rmc-semantic-overlaps` | Duplicate logic detection by embedding similarity |
| Workspace | `rmc-snapshot-diff` | Compare two workspace snapshots (e.g. across branches) |
| Crate | `rmc-crate-audit` | Audit one crate end-to-end |
| Crate | `rmc-api-surface` | Audit a crate's public API |
| Crate | `rmc-module-audit` | Audit a single module |
| Symbol | `rmc-find-symbol` | Resolve a symbol's qualified name |
| Symbol | `rmc-symbol-forensics` | Deep dive on one symbol (refs, callers, attrs) |
| Symbol | `rmc-method-api` | Audit a type's methods |
| Symbol | `rmc-trait-audit` | Audit a trait and its impls |
| Symbol | `rmc-enum-variants` | Inspect an enum's variants |
| Symbol | `rmc-rename-symbol` | Preview a rename — exact reference set & refactor probe |
| Symbol | `rmc-signature-search` | Find fns by signature shape |
| Quality | `rmc-unsafe-audit` | Audit `unsafe` blocks |
| Quality | `rmc-mut-static-audit` | Audit global mutable state |
| Quality | `rmc-attribute-audit` | Audit attributes and doc-comments |
| Quality | `rmc-complexity` | Complexity hotspots by blast radius |
| Quality | `rmc-test-vs-prod` | Test vs production split |
| Quality | `rmc-call-graph` | Fn-level call graphs |
| Quality | `rmc-reexport-chain` | Trace `pub use` re-export chains |
| Planning | `rmc-codemap` | Task-conditioned workspace subgraph (nodes / edges / hierarchy) |
| Planning | `rmc-refactor-plan` | Plan a refactor with evidence from the hypergraph |

**Install** by symlinking (or copying) the directories into your Claude Code skills folder:

```bash
mkdir -p ~/.claude/skills
ln -s "$(pwd)/skills/"rmc-* ~/.claude/skills/
```

Then in Claude Code, type `/rmc-` to discover them, or `/rmc-workspace-overview` to kick off a tour of a new repo.

## Installation

### 1. Build the binary

```bash
git clone https://github.com/molaco/rust-code-mcp.git
cd rust-code-mcp
cargo build --release
```

The binary is at `target/release/rust-code-mcp`.

> **Build prerequisite:** the default embedding backend (Qwen3) runs on Candle
> with CUDA, so the build needs the CUDA toolkit (`nvcc`) on `PATH`. The
> simplest way to get a correct toolchain is the Nix dev shell (see [Nix](#nix))
> — `nix develop` provides nightly Rust plus the CUDA toolkit, cuDNN, and
> cuBLAS. See [GPU & CUDA](#gpu--cuda) for details.

Optionally, copy it somewhere on your PATH:

```bash
cp target/release/rust-code-mcp ~/.local/bin/
```

### 2. Add to Claude Code

In your Rust project directory, create `.mcp.json`:

```json
{
  "mcpServers": {
    "rust-code-mcp": {
      "command": "/absolute/path/to/rust-code-mcp"
    }
  }
}
```

Or add it globally in `~/.claude.json` so it's available in all projects:

```json
{
  "mcpServers": {
    "rust-code-mcp": {
      "command": "/absolute/path/to/rust-code-mcp"
    }
  }
}
```

### 3. Index your codebase

Once Claude Code starts, the server is running. Use the `index_codebase` tool to index your project:

```
> index my codebase at /absolute/path/to/my-rust-project
```

Or call the tool directly with the `directory` parameter set to your project root. Pass an optional `embedding_profile` to choose the embedding model (see [Embedding Models](#embedding-models)); the default is a local GPU model. Indexing is incremental — subsequent runs only process changed files (via Merkle tree change detection). A background sync also re-indexes every 5 minutes automatically, using the profile each index was built with.

### 4. Start using it

All tools accept a `directory` parameter pointing to your project root. Examples:

- **Search code**: `search` with a query like "error handling in parser"
- **Find definitions**: `find_definition` for a symbol name
- **Find references**: `find_references` to see all usages of a symbol
- **Rename**: `rename_symbol` returns a JSON preview by default; `apply=true` writes a checked plan. `rename_batch` merges atomic family renames
- **Call graph**: `get_call_graph` or `who_calls` / `calls_from` to trace function relationships
- **Skeleton facade**: `crate_skeleton` writes a stripped mirrored source tree under `.skeleton/`
- **Similar code**: `get_similar_code` for semantic similarity search

For Rust-specific workspace analysis, first call `build_hypergraph` once (reuses a fingerprinted snapshot on subsequent calls), then run audits like `unsafe_audit`, `dead_pub_report`, `overlaps`, `crate_dependency_metric`, or `semantic_overlaps`. The codemap tool (`build_codemap`) produces a Mermaid-renderable subgraph seeded by symbols of interest. The skeleton tool (`crate_skeleton`) writes generated facade files to `<workspace>/.skeleton/`, mirroring source-relative paths.

Index data is stored in `~/Library/Application Support/dev.rust-code-mcp.search/` (macOS) or `~/.local/share/search/` (Linux), keyed by a hash of the project path **and the active embedding profile** — so different profiles get independent indexes. It does not write index/cache data to your project directory; `crate_skeleton` is the explicit exception and writes generated files under `.skeleton/`. The persisted hypergraph lives alongside the index data (under `graph/<workspace_hash>/`, in LMDB). `clear_cache` with `include_hypergraph=true` wipes both.

## Shared daemon (one server per project)

The stdio transport is 1:1 with its client by construction: every editor window or
agent session used to spawn its own server process — and with it another copy of the
loaded rust-analyzer context (~1.5 GB per workspace) plus another ONNX/GPU context.
Eight sessions on one repository meant eight copies of the same analysis.

Since the runtime state was already shareable (`RuntimeState` is a bundle of `Arc`s,
semantic contexts are cached per project path, and locking is per workspace), the only
missing piece was a transport that accepts more than one client. It now ships:

- running the binary **with no arguments** makes it a *client* of a shared daemon,
  spawning that daemon on first use — no config change needed in `.mcp.json`;
- the daemon serves every connection from one shared `RuntimeState` and exits after
  30 minutes with no clients (`--idle-secs` / `RMC_DAEMON_IDLE_SECS`, `0` = never);
- if the daemon cannot be reached or started, the client serves the session in-process,
  exactly as before — the daemon is a memory optimisation, not a new point of failure.

The socket key covers the binary's size/mtime and the env vars that change what the
server computes (`RMC_EMBEDDING_PROFILE`, `RMC_BACKGROUND_SYNC`, `RMC_EP_CENSUS`). A
rebuilt binary or a different profile therefore gets its own daemon instead of silently
attaching to one that answers differently.

**One daemon serves every working directory.** The key deliberately excludes the
directory a session starts in. It used to include it, and the result was one daemon per
directory: measured on one machine, 11 processes holding 12.5 GB between them, several
analysing the same repository. The cwd never selected the project in the first place —
every tool takes its `directory` as a parameter — so keying on it bought no isolation,
only duplication.

The consequence for callers: **path parameters must be absolute**. The daemon shares no
working directory with the session asking, so a relative path is refused rather than
resolved against a directory nobody chose (which would answer about the wrong tree
without saying so).

```bash
rust-code-mcp --print-socket   # which socket this configuration resolves to
rust-code-mcp --in-process     # old behaviour (same as RMC_DAEMON=0)
rust-code-mcp --daemon         # run the daemon in the foreground
```

Sockets live in `$XDG_RUNTIME_DIR/rust-code-mcp/`, falling back to
`/run/user/<uid>/rust-code-mcp/` when that variable is unset (a session started outside a
login shell) and to `/tmp/rust-code-mcp-$USER/` when there is no runtime directory at
all; override with `RMC_DAEMON_DIR`. Daemon logs of the default socket go to
`$XDG_STATE_HOME/rust-code-mcp/<key>.log` (`~/.local/state/rust-code-mcp/`), so they
survive a reboot; logs untouched for two weeks are deleted on the next spawn. With
`RMC_DAEMON_DIR` or `--socket` the log stays next to the socket. The fallback order matters: computing the same key
but looking for it in a different directory is another way to end up with two daemons.
Unix only; on other platforms the server stays in-process.

### Keeping the daemon's memory bounded

A daemon outlives its clients by design, so nothing bounds it the way a session used
to. Six knobs do that instead, all in seconds or MB, all with `0` meaning *off*:

| Knob | Default | What it does |
|---|---:|---|
| `RMC_MAX_PROJECTS` | 3 | How many rust-analyzer contexts stay loaded. Past the cap, the least recently used one is dropped; the project being queried is never the victim. |
| `RMC_GC_INTERVAL_SECS` | 300 | How often loaded analyses are garbage-collected. This is also what makes salsa's LRU capacities do anything: they only evict while the revision bumps, and a project nobody edits never bumps on its own. |
| `RMC_USES_THREADS` | 0 | Threads of the background builder of the table of uses: after a load it resolves every word of every project file once, in batches (the analysis gate let go between two, a collection the gate turned away let in first), so that the references of a library item come from the table instead of a sweep. `0` — no builder. Off by default for now: any change to the tree still makes every file pending again. Log line when a table is complete: `use table of <dir>: N files, R rows in T s`. |
| `RMC_RSS_SOFT_MB` | 38% of `MemTotal` (24576 if unreadable) | RSS above which the daemon unloads *all* contexts (at most one unload per `RMC_RSS_COOLDOWN_SECS`, default 300). Sized above the working point of one `Full` context of a large workspace (18–26 GB measured) — every analysis is loaded `Full`, so the old 12288, priced at `Fast` loads, unloaded a healthy daemon on every cooldown and reloaded it on the next question. |
| `RMC_MIN_AVAILABLE_MB` | 10% of `MemTotal` (6144 if unreadable) | Machine-wide floor on `MemAvailable`: below it the daemon unloads even though its own RSS is fine. The same machine watch also reads `/proc/pressure/memory` and the swap: memory stall (PSI `some avg10` >= 10%) or half the swap used under twice the floor unloads under the usual cooldown; stall that lasts (`some avg60` >= 20%) or stops everything (`full avg10` >= 10%), or swap 90% used under twice the floor, unloads with a one-minute cooldown. `MemAvailable` drops to the floor last: on a 61 GB desktop the swap was already empty at 4–8 GB available. `0` turns the whole machine watch off. The only reading here that sees pressure the daemon did not cause — a build, a second analyser, the application under development — and the caches belong to whoever needs the memory more. It never retires the daemon; that pressure usually passes with the build that caused it. |
| `RMC_RSS_HARD_MB` | 45% of `MemTotal` (28672 if unreadable) | RSS above which unloading is judged hopeless: the daemon unlinks its socket so new clients start a fresh one, unloads its contexts on that same tick, and finishes serving the clients it has. Sized above the measured 15–21 GB working range of one `Full` context — at 20480 it retired a *healthy* daemon three times in two hours. |
| `RMC_RETIRE_GRACE_SECS` | 1800 | How long a retired daemon waits for those clients before exiting anyway. It has to end: a client session runs for hours, and a retired daemon holding 24 GB next to its successor is the failure this bounds. Exiting on the deadline **drops those connections** — the affected session loses its MCP tools until restarted. |

The first two keep the working set from growing; the rest are the guard for when it
grows anyway. Note which question each asks: three of them ask "is this process too
big?", and `RMC_MIN_AVAILABLE_MB` asks "does the machine still have room?" — a daemon
can answer the first comfortably while the machine around it goes to swap.

The cooldown does not apply to a retired daemon's *first* unload. Retirement changes the
economics of unloading rather than its nature: that daemon takes no new clients and its
successor is already loading its own context, so it must not sit on 20+ GB waiting out a
countdown that was armed for a different situation.

Nor does a retired daemon load anything again. The sessions still attached get every tool
that does not load rust-analyzer (search, the persisted graph queries, status); the ones
that do — definitions, references, rename, building the graph, the audits — answer with a
refusal that says how to reach the successor (reconnect the MCP server). Before this, each
of their questions loaded a `Full` context back into the retired process, so for the whole
grace period the machine held two analyses instead of one.

⚠ Every `RMC_*` variable is part of the daemon key. Setting one of these knobs in one
client's environment does not retune the running daemon — it starts a second one beside
it. Change them for every client at once, or not at all.

### Keeping the index honest when the disk fills

| Knob | Default | What it does |
|---|---:|---|
| `RMC_MIN_INDEX_FREE_MB` | 2048 | Refuse persistent index writes below this much free space, checked before a run, before each file and before every batch. `0` disables the guard. |

The failure this prevents is not "indexing stops" but "indexing stops and says it
finished": an `ENOSPC` mid-run used to leave a *complete* Merkle snapshot behind, so
every later background sync compared the tree against it and found nothing to do, while
the files whose writes had failed stayed missing from the vector store. The snapshot now
keeps the previous node for every path whose write failed — the retry falls out of the
comparison itself — and it is written to a temporary file and renamed rather than
truncating the last good one. `index_codebase` reports `⚠ Partially indexed` with the
number of retryable failures instead of a checkmark.

## Embedding Models

Semantic search and the embedding-backed audits (`get_similar_code`, `similar_to_item`, `semantic_overlaps`) run on a configurable embedding **profile**. Built-in profiles:

| Profile | Model | Runtime | Dim |
|---------|-------|---------|----:|
| `local-cpu-small` *(default)* | BGE-small-en-v1.5 | local ONNX/CPU | 384 |
| `local-gpu-small` | Qwen3-Embedding-0.6B | local Candle/CUDA | 1024 |
| `local-qwen3-4b` | Qwen3-Embedding-4B | local Candle/CUDA | 2560 |
| `local-qwen3-8b` | Qwen3-Embedding-8B | local Candle/CUDA | 4096 |
| `openrouter-qwen3-8b` | Qwen3-Embedding-8B | OpenRouter API | 4096 |

The default when `embedding_profile` is omitted is `local-cpu-small`. Select another profile by passing `embedding_profile` to `index_codebase` and the search tools. Each profile gets its own independent index, and search must use the profile its index was built with.

**API models** (OpenRouter) require an API key in the environment — keys are never read from config files:

```sh
export OPENROUTER_API_KEY=sk-or-...
```

**Adding an API model is a config change, no recompile** — drop an `embedding_profiles.toml` in your project root:

```toml
[[profile]]
name     = "openrouter-text-embedding-3-small"
model_id = "openai/text-embedding-3-small"
dim      = 1536
max_len  = 8191
```

Local models (Candle/ONNX) are code-bound and ship as built-ins. See [.docs/configure-models-guide.md](.docs/configure-models-guide.md) for the full TOML schema, OpenRouter tuning knobs, and the trade-offs between models.

## Nix

A Nix flake is provided for easy setup:

```bash
# Enter dev shell with all dependencies
nix develop github:molaco/rust-code-mcp

# Build the binary
nix build github:molaco/rust-code-mcp
```

The dev shell includes nightly Rust, ONNX Runtime, and the full CUDA toolchain (toolkit, cuDNN, cuBLAS) needed when you opt into the GPU embedding path.

## GPU & CUDA

The default embedding profile (`local-cpu-small`, BGE) runs on ONNX/CPU and needs no GPU. Local Qwen3 profiles (`local-gpu-small`, `local-qwen3-4b`, `local-qwen3-8b`) run on [Candle](https://github.com/huggingface/candle) with CUDA; OpenRouter profiles offload embedding to the API and need no local GPU.

### Requirements

- NVIDIA GPU — ≥8 GB VRAM is comfortable for the default 0.6B model; the local 8B profile needs ~16 GB
- CUDA toolkit (`nvcc`) at **build** time — Candle's CUDA backend (`cudarc`) requires it during compilation
- CUDA runtime + cuDNN + cuBLAS libraries at **run** time

### Setup

The Nix dev shell provides the full CUDA build and runtime environment — this is the supported path:

```bash
nix develop          # nightly Rust + CUDA toolkit + cuDNN/cuBLAS
cargo build --release --features cuda
```

When using a local CUDA profile and the MCP server is spawned by Claude Code (rather than launched from the Nix shell), its process still needs the CUDA runtime libraries on `LD_LIBRARY_PATH`. Set them in your MCP client config:

```json
{
  "mcpServers": {
    "rust-code-mcp": {
      "command": "/path/to/rust-code-mcp",
      "env": {
        "RUST_LOG": "info",
        "CUDA_HOME": "/usr/local/cuda",
        "LD_LIBRARY_PATH": "/usr/local/cuda/lib64:/usr/lib/x86_64-linux-gnu"
      }
    }
  }
}
```

Adjust the paths to your CUDA installation.

### Running without a GPU

A GPU is not required. The default build and default embedding profile are CPU-only:

```bash
cargo build --release
```

Index and search with the omitted/default profile or `embedding_profile = "local-cpu-small"` (BGE on ONNX/CPU). OpenRouter profiles also avoid local GPU use, but require `OPENROUTER_API_KEY`.

## Performance

Indexing throughput measured on this repository (~2,280 chunks) with an RTX 3090:

| Profile | Indexing throughput | Notes |
|---------|--------------------:|-------|
| `local-gpu-small` (Qwen3-0.6B) | ~55 chunks/sec | local GPU; private, deterministic |
| `openrouter-qwen3-8b` (Qwen3-8B) | ~45–50 chunks/sec | API; per-request latency varies run-to-run |
| `openrouter` text-embedding-3-small | ~220 chunks/sec | API; fastest, general-purpose (not code-tuned) |

Embedding is ~95%+ of indexing time. Larger / higher-quality models embed more slowly; `text-embedding-3-small` is fastest but not code-tuned. Vector search is exact brute-force KNN — fast at workspace scale regardless of dimension. Pick a profile for your quality / speed / privacy trade-off; see the [config guide](.docs/configure-models-guide.md).

## Stack

- [tantivy](https://github.com/quickwit-oss/tantivy) - Full-text BM25 search
- [fastembed](https://github.com/Anush008/fastembed-rs) - Embedding models: Qwen3 via Candle (GPU), BGE via ONNX (CPU)
- [candle](https://github.com/huggingface/candle) - GPU embedding runtime for Qwen3 (CUDA)
- [reqwest](https://github.com/seanmonstar/reqwest) - OpenRouter API embedding client
- [lancedb](https://lancedb.com/) - Embedded vector storage
- [ra_ap_syntax](https://github.com/rust-lang/rust-analyzer) - AST parsing
- [ra_ap_ide](https://github.com/rust-lang/rust-analyzer) - Semantic analysis (goto definition, find references, rename)
- [ra_ap_hir](https://github.com/rust-lang/rust-analyzer) - HIR-driven hypergraph extraction
- [heed](https://github.com/meilisearch/heed) - LMDB-backed persisted hypergraph store
- [sled](https://github.com/spacejam/sled) - Embedded KV for indexing metadata cache
- [rmcp](https://github.com/modelcontextprotocol/rust-sdk) - MCP protocol

## Screenshots

![Screenshot](./assets/screenshot-2026-01-06-10-25-00.png)

<details>
<summary>More screenshots</summary>

![Screenshot 2](./assets/screenshot-2026-01-06-10-25-31.png)
![Screenshot 3](./assets/screenshot-2026-01-06-10-25-54.png)
![Screenshot 4](./assets/screenshot-2026-01-06-10-26-16.png)
![Screenshot 5](./assets/screenshot-2026-01-06-10-26-34.png)

</details>

## License

MIT
