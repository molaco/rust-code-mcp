//! Project loading with rust-analyzer

use anyhow::{Context, Result};
use ra_ap_ide::AnalysisHost;
use ra_ap_ide_db::RootDatabase;
use ra_ap_ide_db::base_db::file_text_store::FileTextStore;
use ra_ap_ide_db::base_db::{
    AbsPathBuf, Crate, LibraryRoots, LocalRoots, SourceDatabase, SourceRootId, all_crates, salsa,
};
use ra_ap_ide_db::prime_caches::parallel_prime_caches;
use ra_ap_load_cargo::{
    LoadCargoConfig, ProcMacroServerChoice, ProjectFolders, SourceRootConfig,
    load_workspace_into_db, project_workspace_at,
};
use ra_ap_project_model::{
    CargoConfig, CargoFeatures, ProjectWorkspace, ProjectWorkspaceKind, RustLibSource,
};
use ra_ap_vfs::{Vfs, VfsPath};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::mcp::project_paths::data_dir;

/// Where a load put files: which directories its file loader read, and how
/// their files were cut into source roots. Kept beside the database so a file
/// added afterwards goes where a reload would put it, without the reload —
/// see `refresh_if_stale` in the parent module.
///
/// This is what rust-analyzer's own main loop keeps for the same purpose
/// (`GlobalState::{vfs_config, source_root_config}`): a created file the
/// watcher reports is loaded when one of the loader's entries contains it, and
/// the roots are re-cut from the configuration, not by reloading the
/// workspace.
#[derive(Default)]
pub(crate) struct SourceLayout {
    /// The prefix map from paths to source root indices, and which of them are
    /// local. Indices are fixed for the life of the load: the partition always
    /// has one set per configured root plus the catch-all.
    roots: SourceRootConfig,
    /// The loader's entries: directories with their extensions and excludes
    /// (`target/`, `.git`), plus single files.
    load: Vec<ra_ap_vfs::loader::Entry>,
    /// The directory the load was asked about: `cargo metadata` ran there, so
    /// the lockfile, toolchain file and cargo configuration it read are there.
    root: PathBuf,
    /// The manifest of every package in the loaded crate graph (members and
    /// path dependencies), plus the workspace's own.
    manifests: HashSet<PathBuf>,
    /// The database's id of each set `roots` partitions into, by set index —
    /// the catch-all last. A load numbers them as the partition does (`0..n`);
    /// a reload in place keeps the ids of the roots it finds again and gives
    /// new roots ids no root ever had (`super::reload_in_place`), so the two
    /// orders part there.
    pub(crate) root_ids: Vec<SourceRootId>,
    /// The first id no root of this database has had: what a reload in place
    /// numbers new roots from. Ids of roots gone stay retired (an empty root),
    /// never handed out again.
    pub(crate) next_root_id: u32,
}

/// How a file changed between two stamp sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileChange {
    Edited,
    Added,
    Removed,
}

impl SourceLayout {
    /// The layout of `workspace` loaded fresh: `root_ids` as the partition
    /// numbers its sets — `root_count` of them (the catch-all included), which
    /// is what the load gave the database.
    fn of(
        folders: ProjectFolders,
        root: &Path,
        manifests: HashSet<PathBuf>,
        root_count: usize,
    ) -> Self {
        let count = u32::try_from(root_count).expect("fewer than 2^32 source roots");
        SourceLayout {
            roots: folders.source_root_config,
            load: folders.load,
            root: root.to_path_buf(),
            manifests,
            root_ids: (0..count).map(SourceRootId).collect(),
            next_root_id: count,
        }
    }

    /// The layout of `workspace` reloaded into a database that keeps its
    /// roots: `root_ids` and `next_root_id` as the reload numbered them.
    pub(crate) fn reloaded(
        roots: SourceRootConfig,
        load: Vec<ra_ap_vfs::loader::Entry>,
        root: &Path,
        manifests: HashSet<PathBuf>,
        root_ids: Vec<SourceRootId>,
        next_root_id: u32,
    ) -> Self {
        SourceLayout {
            roots,
            load,
            root: root.to_path_buf(),
            manifests,
            root_ids,
            next_root_id,
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test(root: &Path, manifests: &[&Path]) -> Self {
        SourceLayout {
            root: root.to_path_buf(),
            manifests: manifests.iter().map(|path| path.to_path_buf()).collect(),
            ..SourceLayout::default()
        }
    }

    /// Whether a change to the workspace-shape file `path` can change what a
    /// load builds — and so has to reload.
    ///
    /// - `Cargo.toml`: added or removed anywhere (a new member under a
    ///   `members` glob is nothing but a new manifest), edited when it is the
    ///   manifest of a package the load has. An edit to the manifest of an
    ///   unrelated nested project changes nothing here.
    /// - `Cargo.lock`, `rust-toolchain{,.toml}`, `.cargo/config{,.toml}`: only
    ///   the root's. A nested project's lockfile is rewritten by every build of
    ///   it, and reloading for that cost the first live hour two minutes
    ///   (2026-11-26).
    pub(crate) fn reloads_for(&self, path: &Path, change: FileChange) -> bool {
        let name = path.file_name().and_then(|name| name.to_str());
        let parent = path.parent();
        match name {
            Some("Cargo.toml") => change != FileChange::Edited || self.manifests.contains(path),
            Some("Cargo.lock" | "rust-toolchain" | "rust-toolchain.toml") => {
                parent == Some(self.root.as_path())
            }
            Some("config" | "config.toml") => {
                parent.and_then(Path::parent) == Some(self.root.as_path())
            }
            _ => false,
        }
    }

    /// Whether the file loader of a fresh load would read `path` — the test
    /// rust-analyzer applies to a file its watcher reports as created.
    pub(crate) fn loads(&self, path: &Path) -> bool {
        let Some(path) = path
            .to_str()
            .and_then(|path| AbsPathBuf::try_from(path).ok())
        else {
            return false;
        };
        self.load.iter().any(|entry| entry.contains_file(&path))
    }

    /// The database's id of the source root `path` belongs to, or `None` for
    /// the catch-all set of files under no configured root.
    pub(crate) fn root_of(&self, path: &VfsPath) -> Option<SourceRootId> {
        self.roots
            .fsc
            .classify_path(path)
            .map(|index| self.root_ids[index])
    }
}

/// The manifests of every package `cargo metadata` gave the workspace, and the
/// workspace's own; none for a `rust-project.json` workspace.
pub(crate) fn package_manifests(workspace: &ProjectWorkspace) -> HashSet<PathBuf> {
    let cargo = match &workspace.kind {
        ProjectWorkspaceKind::Cargo { cargo, .. } => Some(cargo),
        ProjectWorkspaceKind::DetachedFile { cargo, .. } => cargo.as_ref().map(|(cargo, ..)| cargo),
        ProjectWorkspaceKind::Json(_) => None,
    };
    let Some(cargo) = cargo else {
        return HashSet::new();
    };
    let root_manifest: &Path = cargo.workspace_root().as_ref();
    cargo
        .packages()
        .map(|package| AsRef::<Path>::as_ref(&cargo[package].manifest).to_path_buf())
        .chain(std::iter::once(root_manifest.join("Cargo.toml")))
        .collect()
}

/// What a load returns: the database, the paths of its files, and where files go.
pub(crate) type Loaded = (AnalysisHost, Vfs, SourceLayout);

/// Load a Cargo project for semantic analysis
/// A full load includes dependency edges; a fast load uses no_deps=true.
/// An omitted target follows Cargo configuration without overriding it.
pub(crate) fn load_project_for_target(path: &Path, full: bool, target: Option<&str>) -> Result<Loaded> {
    load_project_with_config(path, cargo_config_for_target(full, target)?)
}

pub(crate) fn cargo_config_for_target(full: bool, target: Option<&str>) -> Result<CargoConfig> {
    let mut config = cargo_config_of(full)?;
    config.target = target.map(str::to_owned);
    Ok(config)
}

#[cfg(test)]
pub(super) fn load_project_full(path: &Path) -> Result<Loaded> {
    load_project_for_target(path, true, None)
}

fn fast_project_cargo_config() -> CargoConfig {
    CargoConfig {
        sysroot: None,
        no_deps: true,
        ..Default::default()
    }
}

fn full_workspace_cargo_config() -> Result<CargoConfig> {
    Ok(CargoConfig {
        sysroot: Some(RustLibSource::Discover),
        no_deps: false,
        features: CargoFeatures::All,
        all_targets: true,
        set_test: true,
        load_weak_only_optional_deps: parse_weak_optional_deps(
            std::env::var(WEAK_OPTIONAL_DEPS_ENV).ok().as_deref(),
        )?,
        ..Default::default()
    })
}

/// On-switch for loading the optional dependencies cargo never builds:
/// `RMC_LOAD_WEAK_OPTIONAL_DEPS=1` loads them, as it was before.
///
/// # What they are
///
/// `cargo metadata` lists an optional dependency that only a weak `dep?/feat`
/// feature names, though no build compiles it (`cargo tree` leaves it out).
/// nalgebra 0.34's default `std` names glam 0.14 … 0.32 that way. On a large
/// workspace that was 74 of 2023 packages — 18 glam versions alone ≈ 90 MiB of
/// def maps, plus item trees, signatures and trait impls every crate depending
/// on nalgebra had in scope. rust-analyzer now drops them; see
/// `project_model::unbuilt_optional_deps`.
pub(crate) const WEAK_OPTIONAL_DEPS_ENV: &str = "RMC_LOAD_WEAK_OPTIONAL_DEPS";

/// Default is off, like cargo; `1` is the only other setting.
fn parse_weak_optional_deps(value: Option<&str>) -> Result<bool> {
    match value.map(str::trim) {
        None => Ok(false),
        Some("1") => Ok(true),
        Some(other) => {
            anyhow::bail!("{WEAK_OPTIONAL_DEPS_ENV}={other:?}: the only setting is `1`")
        }
    }
}

/// Off-switch for running build scripts: `RMC_BUILD_SCRIPTS=0` (`off`/`false`/
/// `no`) loads the workspace without them, as it was before.
pub(crate) const BUILD_SCRIPTS_ENV: &str = "RMC_BUILD_SCRIPTS";

/// Whether to discover `OUT_DIR` by running the workspace's build scripts.
///
/// # What is invisible without it
///
/// Code pulled in with `include!(concat!(env!("OUT_DIR"), …))` — prost message
/// types, generated tables — has no `OUT_DIR` to expand until build scripts
/// have run, so the generated module is not in the tree at all and every
/// reference *into* it resolves to nothing. Measured on a large workspace: seven reads
/// of a proto field in `roundtrip_invariants.rs` counted as zero. That is the
/// same silent zero the rest of this file's switches produce — indistinguishable
/// from "nobody reads this".
///
/// # What it costs
///
/// One cargo invocation per project load, sharing the workspace's own `target/`
/// (so it reuses what is already built, and can block on the directory lock
/// while another cargo holds it) — with the workspace's default features, not
/// the load's `All`, or nothing is reused (`build_scripts_cargo_config`). With cargo ≥ 1.89 rust-analyzer passes
/// `--compile-time-deps`, which builds *only* build scripts and proc macros
/// rather than checking the workspace; older cargo falls back to a full
/// `cargo check`, which is where the cost would actually bite.
///
/// `wrap_rustc_in_build_scripts` stays off deliberately: it points
/// `RUSTC_WRAPPER` at `current_exe()`, which is rust-analyzer's own binary in
/// rust-analyzer and *ours* here — we do not implement the `RA_RUSTC_WRAPPER`
/// protocol, so turning it on would wreck the build rather than speed it up.
fn build_scripts_enabled() -> bool {
    parse_build_scripts(std::env::var(BUILD_SCRIPTS_ENV).ok().as_deref())
}

/// Default is on: the switch exists to be turned off, not to be turned on.
fn parse_build_scripts(value: Option<&str>) -> bool {
    let Some(value) = value else {
        return true;
    };
    !matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "0" | "off" | "false" | "no"
    )
}

fn load_project_with_config(path: &Path, cargo_config: CargoConfig) -> Result<Loaded> {
    let (mut db, vfs, layout) = load_unprimed(path, &cargo_config)?;

    prime_in_batches(&mut db, prime_batch_files(), num_cpus::get_physical());

    let host = AnalysisHost::with_database(db);

    Ok((host, vfs, layout))
}

/// The cargo configuration a load of `full` (`LoadKind::Full`) or fast kind
/// asks `cargo metadata` with.
pub(crate) fn cargo_config_of(full: bool) -> Result<CargoConfig> {
    if full {
        full_workspace_cargo_config()
    } else {
        Ok(fast_project_cargo_config())
    }
}

/// How every load reads a workspace; no proc-macro server, so every proc
/// macro is "disabled" (`super::reload_in_place` writes the same).
pub(crate) fn load_config() -> LoadCargoConfig {
    LoadCargoConfig {
        load_out_dirs_from_check: build_scripts_enabled(),
        with_proc_macro_server: ProcMacroServerChoice::None,
        // Primed by the caller instead, in batches: see `prime_in_batches`.
        prefill_caches: false,
        num_worker_threads: num_cpus::get_physical(),
        proc_macro_processes: 1,
    }
}

/// The workspace at `path` as `cargo metadata` (and the build scripts, when
/// on) describe it now — the part of a load that reads no source file.
pub(crate) fn project_workspace(
    path: &Path,
    cargo_config: &CargoConfig,
    load_config: &LoadCargoConfig,
) -> Result<ProjectWorkspace> {
    // Metadata with `cargo_config` as given (`All` for a full load: the index
    // sees every feature); the build scripts separately, see
    // `build_scripts_cargo_config`.
    let metadata_only = LoadCargoConfig {
        load_out_dirs_from_check: false,
        // `self::`: the parameter `load_config` shadows the function
        ..self::load_config()
    };
    let mut workspace = project_workspace_at(path, cargo_config, &metadata_only, &|_| {})
        .context("Failed to load workspace")?;
    // rust-analyzer can retain a workspace with an unknown target and a
    // failed data layout. A refactoring request must fail before computing
    // edits, rather than silently using a host-shaped partial crate graph.
    if let Some(target) = &cargo_config.target {
        workspace.target.as_ref().map_err(|error| anyhow::anyhow!("cannot load target {target:?}: {error}"))?;
    }
    if load_config.load_out_dirs_from_check {
        let scripts = workspace
            .run_build_scripts(&build_scripts_cargo_config(cargo_config), &|_| {})
            .context("Failed to run build scripts")?;
        if let Some(error) = scripts.error() {
            tracing::debug!(
                "Errors occurred while running build scripts for {}: {error}",
                path.display()
            );
        }
        workspace.set_build_scripts(scripts);
    }
    Ok(workspace)
}

/// The configuration the build scripts run with: the load's own, but the
/// workspace's default features instead of `--all-features`.
///
/// # Why not `All`
///
/// The run builds into the workspace's own `target/` to reuse what its cargo
/// commands already built. Nobody there builds `--all-features`, so with `All`
/// every build script and proc macro was a variant of its own: one large
/// workspace compiled 3.1k unit-seconds across 125 daily loads,
/// each manifest edit twice, plus crates only `--all-features` pulls in
/// (`libsql-ffi`, `whisper-rs-sys`, `aws-lc-sys`). With the default features
/// (and `resolver.feature-unification = "workspace"`) the units are the
/// ones the workspace's own `check` already has.
///
/// # What it costs
///
/// A crate that only a non-default feature brings into the graph gets no
/// `OUT_DIR`: its `include!`d generated code is invisible to the index, as
/// with `RMC_BUILD_SCRIPTS=0`, for that crate alone.
fn build_scripts_cargo_config(cargo_config: &CargoConfig) -> CargoConfig {
    CargoConfig {
        features: CargoFeatures::default(),
        ..cargo_config.clone()
    }
}

/// Warm the caches of every crate, in batches: what a load does last, and a
/// reload in place after its change.
pub(crate) fn prime(db: &mut RootDatabase) {
    prime_in_batches(db, prime_batch_files(), num_cpus::get_physical());
}

/// The workspace loaded into a database, caches cold.
fn load_unprimed(
    path: &Path,
    cargo_config: &CargoConfig,
) -> Result<(RootDatabase, Vfs, SourceLayout)> {
    let load_config = load_config();

    // `load_workspace_at`, opened up so the store goes in before any text does.
    let workspace = project_workspace(path, cargo_config, &load_config)?;
    // Read here because `load_workspace` reads it, and `lru_sweep` drives it.
    let lru_cap = std::env::var("RA_LRU_CAP")
        .ok()
        .and_then(|it| it.parse::<u16>().ok());
    let mut db = RootDatabase::new(lru_cap);
    apply_query_lru_capacities(
        &mut db,
        &parse_query_lru_capacities(std::env::var(QUERY_LRU_CAPS_ENV).ok().as_deref())?,
    )?;
    apply_forget_evicted(
        &mut db,
        &parse_forget_evicted(std::env::var(FORGET_EVICTED_ENV).ok().as_deref()),
    )?;
    if let Some(store) = file_text_store()? {
        db.set_file_text_store(store);
    }
    // The same call `load_workspace_into_db` makes on the same workspace (it is
    // a pure function of it), made here because that function keeps its
    // result to itself. Paths only — the workspace's package roots, nothing read
    // from disk.
    let folders = ProjectFolders::new(std::slice::from_ref(&workspace), &[], None);
    let manifests = package_manifests(&workspace);
    let (vfs, _) =
        load_workspace_into_db(workspace, &cargo_config.extra_env, &load_config, &mut db)
            .context("Failed to load workspace")?;
    rmc_graph::vfs_text::restore_line_endings(&mut db, &vfs)?;
    // The load set every set of the partition as a root, numbered by its index.
    let root_count = LocalRoots::get(&db).roots(&db).len() + LibraryRoots::get(&db).roots(&db).len();
    let layout = SourceLayout::of(folders, path, manifests, root_count);
    Ok((db, vfs, layout))
}

/// Per-query LRU capacities applied at load, before any memo exists:
/// `RMC_LRU_CAPS=MacroCallId::macro_arg_=0,EditionedFileId::parse_=64`. The
/// names are salsa `debug_name`s exactly as `lru_capacity_names()` gives them
/// (an associated query carries a trailing `_`); `0` disables eviction. This is
/// rust-analyzer's `lruQueryCapacities` for the daemon, and the knob a capacity
/// sweep turns: set at load, because a capacity changed afterwards cannot
/// bring back what the load already evicted, and a zero set afterwards forgets
/// the use order (see `lru_sweep`).
pub(crate) const QUERY_LRU_CAPS_ENV: &str = "RMC_LRU_CAPS";

/// `name=capacity` pairs, comma-separated; unset or empty is no override.
fn parse_query_lru_capacities(value: Option<&str>) -> Result<Vec<(String, usize)>> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    value
        .split(',')
        .map(str::trim)
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            // `rsplit_once`: a self type in a name may hold `=`-free generics
            // and spaces, but the capacity is always the last field.
            let (name, capacity) = pair.rsplit_once('=').with_context(|| {
                format!("{QUERY_LRU_CAPS_ENV}: `{pair}` is not `query_name=capacity`")
            })?;
            let capacity = capacity.trim().parse::<usize>().with_context(|| {
                format!("{QUERY_LRU_CAPS_ENV}: the capacity in `{pair}` is not a whole number")
            })?;
            Ok((name.trim().to_owned(), capacity))
        })
        .collect()
}

/// A name that matches no tunable query is an error, not a no-op: a probe run
/// under a misspelt name would price the default and report it as the override.
fn apply_query_lru_capacities(db: &mut RootDatabase, capacities: &[(String, usize)]) -> Result<()> {
    for (name, capacity) in capacities {
        if salsa::Database::set_lru_capacity_by_name(db, name, *capacity) == 0 {
            anyhow::bail!(
                "{QUERY_LRU_CAPS_ENV}: no query named `{name}` has a tunable LRU capacity; \
                 tunable names are {:?}",
                salsa::Database::lru_capacity_names(db)
            );
        }
        tracing::info!("LRU capacity of `{name}` set to {capacity} ({QUERY_LRU_CAPS_ENV})");
    }
    Ok(())
}

/// Queries whose LRU eviction drops the whole memo, dependency edges included,
/// instead of leaving a value-less shell (salsa fork,
/// `set_forget_evicted_memos_by_name`): `RMC_FORGET_EVICTED=name,name`; empty
/// turns it off for all, unset is [`DEFAULT_FORGET_EVICTED`]. Names as for
/// [`QUERY_LRU_CAPS_ENV`].
pub(crate) const FORGET_EVICTED_ENV: &str = "RMC_FORGET_EVICTED";

/// Type inference of bodies: the builder of the table of uses infers every body
/// of the workspace, and LRU keeps 2024 values, so on a large workspace ≈ 110
/// thousand shells of ≈ 2.4 KB stay — 0.27 GB, almost all edges — for a few
/// thousand dependents (`rpit_hidden_types`, MIR bodies, const evaluation),
/// which re-execute instead of validating by those edges after an edit.
pub(crate) const DEFAULT_FORGET_EVICTED: &[&str] = &["InferenceResult < 'db >::for_body_"];

fn parse_forget_evicted(value: Option<&str>) -> Vec<String> {
    match value {
        None => DEFAULT_FORGET_EVICTED.iter().map(|name| (*name).to_owned()).collect(),
        Some(value) => value
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect(),
    }
}

/// A name that matches no query with an LRU is an error, as for the capacities:
/// a probe under a misspelt name would measure shells and call it forgetting.
fn apply_forget_evicted(db: &mut RootDatabase, names: &[String]) -> Result<()> {
    for name in names {
        if salsa::Database::set_forget_evicted_memos_by_name(db, name, true) == 0 {
            anyhow::bail!(
                "{FORGET_EVICTED_ENV}: no query named `{name}` has an LRU; names with one are {:?}",
                salsa::Database::lru_capacity_names(db)
            );
        }
        tracing::info!("LRU eviction of `{name}` drops the whole memo ({FORGET_EVICTED_ENV})");
    }
    Ok(())
}

/// Off-switch for keeping file texts out of the heap: `RMC_FILE_TEXTS=heap`
/// keeps every text in the heap, as rust-analyzer does.
pub(crate) const FILE_TEXTS_ENV: &str = "RMC_FILE_TEXTS";

/// Where the loaded workspace keeps its file texts; see
/// `base_db::file_text_store`.
///
/// # Why
///
/// The texts are an input, and salsa never evicts an input: on a large
/// workspace with its dependencies that is ≈ 49 000 files and ≈ 780 MiB of
/// heap for the life of the context, 85 % of it library sources read once at
/// load. With the store, library sources under the cargo registry, git
/// checkouts and toolchains are read back from disk when wanted again (length
/// and hash checked), every other text — the workspace's own, build-script
/// output — is a private copy in an unlinked file, mapped, and the heap holds
/// only the few texts read recently.
///
/// # What a changed original costs
///
/// A read-back file found changed (cargo's cache GC, a toolchain reinstalled
/// in place) fails the call that read it, and `with_semantic` unloads the
/// context so the next call loads it afresh — see
/// [`super::SemanticService::unload_drifted`].
fn file_text_store() -> Result<Option<FileTextStore>> {
    match std::env::var(FILE_TEXTS_ENV) {
        Ok(value) if value.trim() == "heap" => return Ok(None),
        Ok(value) => anyhow::bail!("{FILE_TEXTS_ENV}={value:?}: the only setting is `heap`"),
        Err(_) => {}
    }
    let copy_dir = data_dir().join("file-texts");
    std::fs::create_dir_all(&copy_dir)
        .with_context(|| format!("creating {}", copy_dir.display()))?;
    let copy_dir = AbsPathBuf::try_from(copy_dir.to_string_lossy().as_ref())
        .map_err(|path| anyhow::anyhow!("{path} is not an absolute path"))?;
    Ok(Some(FileTextStore {
        read_back_dirs: read_back_dirs(),
        copy_dir,
    }))
}

/// Directories whose files do not change under a loaded workspace: the
/// registry's unpacked crates (one directory per version), git dependencies
/// (one checkout per revision) and toolchains (one directory per toolchain).
/// `CARGO_HOME` and `RUSTUP_HOME` as cargo and rustup resolve them.
fn read_back_dirs() -> Vec<AbsPathBuf> {
    let home = std::env::home_dir();
    let under = |var: &str, default: &str| {
        std::env::var_os(var)
            .map(std::path::PathBuf::from)
            .or_else(|| home.as_ref().map(|home| home.join(default)))
    };
    let cargo = under("CARGO_HOME", ".cargo");
    let rustup = under("RUSTUP_HOME", ".rustup");
    [
        cargo
            .as_ref()
            .map(|cargo| cargo.join("registry").join("src")),
        cargo
            .as_ref()
            .map(|cargo| cargo.join("git").join("checkouts")),
        rustup.map(|rustup| rustup.join("toolchains")),
    ]
    .into_iter()
    .flatten()
    // A relative `CARGO_HOME` is cargo's business to resolve, not ours to
    // guess: such a directory is simply not read back, its files are copied.
    .filter_map(|dir| AbsPathBuf::try_from(dir.to_str()?).ok())
    .collect()
}

/// Size of one priming batch, in files: `RMC_PRIME_BATCH_FILES=<n>`; `0`
/// primes the whole crate graph in one pass, as `load-cargo`'s own
/// `prefill_caches` does.
pub(crate) const PRIME_BATCH_FILES_ENV: &str = "RMC_PRIME_BATCH_FILES";

/// Default batch: a few percent of a large workspace's files (≈ 49 000 with
/// dependencies), so the syntax trees alive at once are a few hundred MB, not
/// the 8 GB of the whole graph — while one batch still holds enough crates to
/// keep every worker thread busy.
const DEFAULT_PRIME_BATCH_FILES: usize = 2000;

fn prime_batch_files() -> usize {
    match std::env::var(PRIME_BATCH_FILES_ENV) {
        Ok(value) => value
            .trim()
            .parse()
            .unwrap_or_else(|_| panic!("{PRIME_BATCH_FILES_ENV}={value:?} is not a file count")),
        Err(_) => DEFAULT_PRIME_BATCH_FILES,
    }
}

/// Warm the caches crate batch by crate batch, evicting the LRU-capped memos
/// between batches.
///
/// # The peak this removes
///
/// `parallel_prime_caches` over all crates runs inside one revision, and salsa
/// evicts LRU-capped memos only when told to (a new revision or
/// `trigger_lru_eviction`). So during a one-pass prime the capacities of
/// `parse` (128) and `parse_macro_expansion` (512) do nothing: on a large
/// workspace every syntax tree of the graph — ≈ 4 + 4.3 GB — is alive at the
/// end of the load. The first garbage collection drops them, but the holes
/// they leave between the load's long-lived objects (item trees, def maps,
/// macro arguments) stay resident: that is the allocator's floor after trim.
/// Evicting after each batch keeps the trees alive at once to those of one
/// batch, and the next batch reuses the holes of the last.
///
/// # Why the batches are sound
///
/// `all_crates` is in topological order (dependencies first), and a batch is
/// a contiguous slice of it, so every dependency of a batch crate is in an
/// earlier batch — already primed — or in the same one, where the scheduler
/// of `parallel_prime_caches` orders it. Nothing is computed that the
/// one-pass prime would not compute; only trees are dropped earlier, and a
/// tree asked for again is re-parsed (same text, same tree).
///
/// # Why `trigger_lru_eviction`, not a revision bump
///
/// A synthetic write (what `trigger_garbage_collection` does) would make
/// every low-durability memo — the workspace's own crates — re-verify on its
/// next read, once per batch. Eviction without a new revision costs nothing
/// to verify. rust-analyzer avoids it in its main loop because a *cancelled*
/// fixpoint cycle is only cleared by a revision bump; here nothing is
/// cancelled: this function holds `&mut` on the only database, and each
/// `parallel_prime_caches` has returned, its workers gone, before the call.
fn prime_in_batches(db: &mut RootDatabase, batch_files: usize, num_worker_threads: usize) {
    let all = all_crates(db);
    if batch_files == 0 {
        parallel_prime_caches(db, &all, num_worker_threads, &|_| ());
        return;
    }
    let batches = prime_batches(db, &all, batch_files);
    tracing::info!(
        "priming {} crates in {} batch(es) of ≤ {batch_files} files",
        all.len(),
        batches.len()
    );
    for batch in batches {
        parallel_prime_caches(db, &batch, num_worker_threads, &|_| ());
        salsa::Database::trigger_lru_eviction(db);
    }
}

/// Cut the topological order into contiguous batches of about `batch_files`
/// files each (a crate bigger than that is a batch of its own).
///
/// A crate weighs the files of its source root. Crates of one package share
/// the root (lib, bins, tests), so a root counts once per batch: its files are
/// parsed once for all of them.
fn prime_batches(db: &RootDatabase, all: &[Crate], batch_files: usize) -> Vec<Vec<Crate>> {
    let mut batches = Vec::new();
    let mut batch = Vec::new();
    let mut roots_in_batch = HashSet::new();
    let mut files_in_batch = 0;
    let root_files = |root| db.source_root(root).source_root(db).iter().count();
    for &krate in all {
        let root = db
            .file_source_root(krate.data(db).root_file_id)
            .source_root_id(db);
        let files = if roots_in_batch.contains(&root) {
            0
        } else {
            root_files(root)
        };
        // A crate whose root is already in the batch adds nothing to parse,
        // so it never closes the batch — even one already over budget because
        // a single root is bigger than the budget.
        if files > 0 && !batch.is_empty() && files_in_batch + files > batch_files {
            batches.push(std::mem::take(&mut batch));
            roots_in_batch.clear();
            files_in_batch = 0;
        }
        roots_in_batch.insert(root);
        files_in_batch += files;
        batch.push(krate);
    }
    if !batch.is_empty() {
        batches.push(batch);
    }
    batches
}

#[cfg(test)]
mod tests {
    use super::{
        build_scripts_cargo_config, full_workspace_cargo_config, load_unprimed,
        parse_build_scripts, prime_batches,
    };
    use ra_ap_ide_db::base_db::{Crate, SourceDatabase, all_crates};
    use ra_ap_project_model::CargoFeatures;
    use std::collections::{HashMap, HashSet};
    use std::path::Path;

    fn write_file(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().expect("a file has a parent")).expect("mkdir");
        std::fs::write(path, text).expect("write fixture file");
    }

    /// The batches are what the soundness argument of `prime_in_batches`
    /// says they are: the topological order cut into contiguous pieces,
    /// every dependency in the same or an earlier batch, and the file budget
    /// broken only by a single root bigger than it.
    ///
    /// The graph is a real one — a two-crate workspace plus the sysroot, whose
    /// roots run to hundreds of files — because the property that matters,
    /// "dependencies first", is `all_crates`' ordering, which only a loaded
    /// crate graph has.
    #[test]
    fn priming_batches_put_dependencies_first_and_keep_the_budget() {
        let _analysis = crate::deep_stack::test_holding_an_analysis();
        let workspace = tempfile::tempdir().expect("create workspace tempdir");
        let root = workspace.path();
        write_file(
            &root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"base\", \"top\"]\nresolver = \"2\"\n",
        );
        write_file(
            &root.join("base/Cargo.toml"),
            "[package]\nname = \"base\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write_file(&root.join("base/src/lib.rs"), "pub struct Base;\n");
        write_file(
            &root.join("top/Cargo.toml"),
            "[package]\nname = \"top\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\nbase = { path = \"../base\" }\n",
        );
        write_file(&root.join("top/src/lib.rs"), "pub use base::Base;\n");

        let (db, _vfs, _layout) = load_unprimed(
            root,
            &full_workspace_cargo_config().expect("the default config"),
        )
        .expect("load the fixture");
        let all = all_crates(&db);
        let budget = 50;
        let batches = prime_batches(&db, &all, budget);
        assert!(
            batches.len() > 2,
            "a {budget}-file budget over the sysroot must cut several batches, got {}",
            batches.len()
        );

        let flat: Vec<Crate> = batches.concat();
        assert_eq!(
            flat,
            all.to_vec(),
            "the batches must be the crate order itself, cut: nothing lost, nothing moved"
        );

        let batch_of: HashMap<Crate, usize> = batches
            .iter()
            .enumerate()
            .flat_map(|(index, batch)| batch.iter().map(move |&krate| (krate, index)))
            .collect();
        let mut edges_across = 0;
        for (index, batch) in batches.iter().enumerate() {
            for &krate in batch {
                for dep in &krate.data(&db).dependencies {
                    let dep_batch = batch_of[&dep.crate_id];
                    assert!(
                        dep_batch <= index,
                        "a dependency primed after its dependent: batch {dep_batch} > {index}"
                    );
                    edges_across += usize::from(dep_batch < index);
                }
            }

            let roots: HashSet<_> = batch
                .iter()
                .map(|krate| {
                    db.file_source_root(krate.data(&db).root_file_id)
                        .source_root_id(&db)
                })
                .collect();
            let files: usize = roots
                .iter()
                .map(|&root| db.source_root(root).source_root(&db).iter().count())
                .sum();
            assert!(
                files <= budget || roots.len() == 1,
                "batch {index} holds {files} files over {} roots, over the {budget}-file budget",
                roots.len()
            );
        }
        // Without edges between batches the ordering check above checked nothing.
        assert!(edges_across > 0, "no dependency crosses a batch boundary");
    }

    /// The direction matters more than the spellings: an unset variable has to
    /// mean *on*, or the fix ships switched off for everyone who never heard of
    /// it.
    #[test]
    fn build_scripts_are_on_unless_switched_off() {
        assert!(parse_build_scripts(None), "unset must mean on");
        for off in ["0", "off", "false", "no", " OFF ", "No"] {
            assert!(
                !parse_build_scripts(Some(off)),
                "{off:?} must switch build scripts off"
            );
        }
        for on in ["1", "true", "yes", "", "please"] {
            assert!(
                parse_build_scripts(Some(on)),
                "{on:?} is not an off-switch and must leave build scripts on"
            );
        }
    }

    /// A full load reads metadata with every feature, but its build scripts
    /// must run with the workspace's default ones — `--all-features` builds a
    /// variant nobody else in the shared `target/` uses (buildgrind s304).
    /// Everything else of the load's configuration is kept.
    #[test]
    fn build_scripts_run_with_default_features_of_a_full_load() {
        let full = full_workspace_cargo_config().expect("the default config");
        assert!(
            matches!(full.features, CargoFeatures::All),
            "the index still sees every feature"
        );
        let scripts = build_scripts_cargo_config(&full);
        assert!(
            matches!(
                &scripts.features,
                CargoFeatures::Selected { features, no_default_features: false } if features.is_empty()
            ),
            "build scripts: default features, got {:?}",
            scripts.features
        );
        assert_eq!(scripts.all_targets, full.all_targets);
        assert_eq!(scripts.set_test, full.set_test);
        assert_eq!(scripts.no_deps, full.no_deps);
    }

    /// Unset means "like cargo" — the fix ships on; a misspelt value fails
    /// the load instead of silently meaning one or the other.
    #[test]
    fn weak_optional_deps_stay_out_unless_switched_on() {
        use super::parse_weak_optional_deps;

        assert!(!parse_weak_optional_deps(None).expect("unset"));
        assert!(parse_weak_optional_deps(Some("1")).expect("on"));
        assert!(parse_weak_optional_deps(Some(" 1 ")).expect("on, padded"));
        for bad in ["0", "yes", "true", ""] {
            assert!(
                parse_weak_optional_deps(Some(bad)).is_err(),
                "{bad:?} must be refused"
            );
        }
    }

    /// The switch reaches rust-analyzer: a dependency outside the workspace
    /// names an optional `weak_only` only as `weak_only?/std`, which cargo
    /// never builds. Loaded by default it is no crate; with the switch it is,
    /// as before. The second load is the vacuity check: without it a fixture
    /// cargo never put into the metadata would pass too.
    #[test]
    fn weak_only_optional_deps_are_no_crates_unless_switched_on() {
        let _analysis = crate::deep_stack::test_holding_an_analysis();
        let fixture = tempfile::tempdir().expect("create fixture tempdir");
        let root = fixture.path();
        let package = |name: &str| {
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n")
        };
        write_file(
            &root.join("ws/Cargo.toml"),
            "[workspace]\nmembers = [\"app\"]\nresolver = \"2\"\n",
        );
        write_file(
            &root.join("ws/app/Cargo.toml"),
            &(package("app") + "\n[dependencies]\nfacade = { path = \"../../facade\" }\n"),
        );
        write_file(&root.join("ws/app/src/lib.rs"), "pub use facade::*;\n");
        write_file(
            &root.join("facade/Cargo.toml"),
            &(package("facade")
                + "\n[dependencies]\nweak_only = { path = \"../weak_only\", optional = true }\n\n\
                   [features]\ndefault = [\"std\"]\nstd = [\"weak_only?/std\"]\n"),
        );
        write_file(&root.join("facade/src/lib.rs"), "pub struct Facade;\n");
        write_file(
            &root.join("weak_only/Cargo.toml"),
            &(package("weak_only") + "\n[features]\nstd = []\n"),
        );
        write_file(&root.join("weak_only/src/lib.rs"), "pub struct WeakOnly;\n");

        let crate_names = |load_weak: bool| -> HashSet<String> {
            let config = ra_ap_project_model::CargoConfig {
                // The sysroot adds nothing to the question and costs a load.
                sysroot: None,
                load_weak_only_optional_deps: load_weak,
                ..full_workspace_cargo_config().expect("the default config")
            };
            let (db, _vfs, _layout) =
                load_unprimed(&root.join("ws"), &config).expect("load the fixture");
            all_crates(&db)
                .iter()
                .filter_map(|krate| {
                    let name = krate.extra_data(&db).display_name.as_ref()?;
                    Some(name.to_string())
                })
                .collect()
        };

        let default = crate_names(false);
        assert!(
            default.contains("app") && default.contains("facade"),
            "{default:?}"
        );
        assert!(!default.contains("weak_only"), "{default:?}");
        let switched_on = crate_names(true);
        assert!(switched_on.contains("weak_only"), "{switched_on:?}");
    }

    /// A per-query capacity lands on the query it names, and a name that
    /// matches nothing fails the load instead of pricing the default under the
    /// override's label.
    #[test]
    fn query_lru_capacities_apply_by_name_and_refuse_a_stranger() {
        use super::{apply_query_lru_capacities, parse_query_lru_capacities};

        assert!(parse_query_lru_capacities(None).expect("unset").is_empty());
        assert!(
            parse_query_lru_capacities(Some(" "))
                .expect("blank")
                .is_empty()
        );
        assert_eq!(
            parse_query_lru_capacities(Some(
                "MacroCallId::macro_arg_=0, EditionedFileId::parse_=64"
            ))
            .expect("two pairs"),
            vec![
                ("MacroCallId::macro_arg_".to_owned(), 0),
                ("EditionedFileId::parse_".to_owned(), 64)
            ]
        );
        assert!(parse_query_lru_capacities(Some("MacroCallId::macro_arg_")).is_err());
        assert!(parse_query_lru_capacities(Some("MacroCallId::macro_arg_=lots")).is_err());

        let mut db = ra_ap_ide_db::RootDatabase::new(None);
        // The query this knob was added for has to be tunable at all: without
        // the fork's `lru` attribute it is not, and the override fails loudly.
        apply_query_lru_capacities(&mut db, &[("MacroCallId::macro_arg_".to_owned(), 0)])
            .expect("`macro_arg` carries an LRU in the fork");
        let error =
            apply_query_lru_capacities(&mut db, &[("MacroCallId::macro_arg".to_owned(), 1)])
                .expect_err("the name without salsa's trailing `_` matches nothing");
        assert!(
            error.to_string().contains("MacroCallId::macro_arg_"),
            "{error}"
        );
    }

    #[test]
    fn forgetting_evicted_memos_is_on_for_inference_unless_switched_off() {
        use super::{
            DEFAULT_FORGET_EVICTED, FORGET_EVICTED_ENV, apply_forget_evicted, parse_forget_evicted,
        };
        assert_eq!(parse_forget_evicted(None), DEFAULT_FORGET_EVICTED);
        assert!(parse_forget_evicted(Some("")).is_empty());
        assert_eq!(
            parse_forget_evicted(Some(" MacroCallId::macro_arg_ ,")),
            ["MacroCallId::macro_arg_"]
        );

        let mut db = ra_ap_ide_db::RootDatabase::new(None);
        // The default must name a query that has an LRU in the fork, or every
        // load would fail; a name without one is refused, not ignored.
        apply_forget_evicted(&mut db, &parse_forget_evicted(None))
            .expect("inference carries an LRU in the fork");
        let error = apply_forget_evicted(&mut db, &["InferenceResult < 'db >::for_body".to_owned()])
            .expect_err("without salsa's trailing `_` the name matches nothing");
        assert!(error.to_string().contains(FORGET_EVICTED_ENV), "{error}");
    }

    /// Probe, not a test: where one fixture load spends its time. Prints
    /// the phases of a `Full` load of a one-file crate — `cargo metadata` of
    /// the fixture, the sysroot's own workspace, build scripts, reading the
    /// files into the database, priming — and the first query on it.
    ///
    /// `cargo test -p rmc-server --lib -- --ignored --nocapture fixture_load_phases`
    #[test]
    #[ignore = "probe: prints the phases of one fixture load"]
    fn fixture_load_phases() {
        use ra_ap_project_model::{ProjectManifest, ProjectWorkspace};
        use std::time::Instant;

        let fixture = tempfile::tempdir().expect("create fixture tempdir");
        let root = fixture.path();
        write_file(
            &root.join("Cargo.toml"),
            "[package]\nname = \"phases\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write_file(
            &root.join("src/lib.rs"),
            "pub fn target() {}\npub fn first() { target(); }\n",
        );
        let manifest = || {
            ProjectManifest::discover_single(&super::AbsPathBuf::assert_utf8(
                root.canonicalize().expect("fixture root"),
            ))
            .expect("discover the fixture")
        };
        let full = full_workspace_cargo_config().expect("the default config");
        let no_sysroot = ra_ap_project_model::CargoConfig {
            sysroot: None,
            ..full.clone()
        };

        let at = Instant::now();
        ProjectWorkspace::load(manifest(), &no_sysroot, &|_| {}).expect("metadata only");
        let metadata = at.elapsed();
        let at = Instant::now();
        let workspace = ProjectWorkspace::load(manifest(), &full, &|_| {}).expect("with sysroot");
        let with_sysroot = at.elapsed();
        let at = Instant::now();
        let scripts = workspace
            .run_build_scripts(&full, &|_| {})
            .expect("build scripts");
        let build_scripts = at.elapsed();
        drop(scripts);

        let at = Instant::now();
        let (mut db, primed_vfs, _layout) = load_unprimed(root, &full).expect("load unprimed");
        let unprimed = at.elapsed();
        let crates = all_crates(&db).len();
        let at = Instant::now();
        super::prime_in_batches(
            &mut db,
            super::prime_batch_files(),
            num_cpus::get_physical(),
        );
        let prime = at.elapsed();
        let primed = ra_ap_ide::AnalysisHost::with_database(db);
        let (primed_query, primed_refs) = time_refs(&primed, &primed_vfs, root);

        let (lazy, vfs, _layout) = load_unprimed(root, &full).expect("load unprimed again");
        let lazy = ra_ap_ide::AnalysisHost::with_database(lazy);
        let (lazy_query, lazy_refs) = time_refs(&lazy, &vfs, root);

        eprintln!(
            "fixture load phases ({crates} crates):\n  \
             cargo metadata, no sysroot   {metadata:?}\n  \
             metadata + sysroot workspace {with_sysroot:?}\n  \
             build scripts                {build_scripts:?}\n  \
             load_unprimed (all of it)    {unprimed:?}\n  \
             prime_in_batches             {prime:?}\n  \
             find_all_refs, primed        {primed_query:?} ({primed_refs} refs)\n  \
             find_all_refs, unprimed      {lazy_query:?} ({lazy_refs} refs)"
        );
    }

    /// `find_all_refs` on `target` at its declaration (offset 7 of
    /// `src/lib.rs`): its time and the number of references found.
    fn time_refs(
        host: &ra_ap_ide::AnalysisHost,
        vfs: &ra_ap_vfs::Vfs,
        root: &Path,
    ) -> (std::time::Duration, usize) {
        let path = root.join("src/lib.rs").canonicalize().expect("lib.rs");
        let (file_id, _) = vfs
            .file_id(&ra_ap_vfs::VfsPath::new_real_path(
                path.to_string_lossy().into_owned(),
            ))
            .expect("lib.rs is loaded");
        let at = std::time::Instant::now();
        let refs = host
            .analysis()
            .find_all_refs(
                ra_ap_ide::FilePosition {
                    file_id,
                    offset: 7.into(),
                },
                &super::super::position::all_refs_config(),
            )
            .expect("not cancelled")
            .unwrap_or_default();
        let count = refs
            .iter()
            .map(|found| found.references.values().map(Vec::len).sum::<usize>())
            .sum();
        (at.elapsed(), count)
    }
}
