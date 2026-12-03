//! A garbage collection without a revision bump must leave nothing behind that
//! still points into what the sweep freed (plan item `gc-segfault`).
//!
//! # The defect
//!
//! [`SemanticService::collect_garbage`] evicts LRU memos and sweeps the type
//! interner (`hir::collect_ty_garbage`) without the synthetic write that
//! rust-analyzer's own `trigger_garbage_collection` makes first. The sweep frees
//! every interned type nothing holds a refcount on. The trait solver keeps a
//! per-thread cache of canonical query responses (`hir_ty`'s `tls_cache`) whose
//! types are *not* refcounted, and that cache is dropped only when the thread
//! next sees a different `(database nonce, revision)`. A bump changed the
//! revision; without one, the next query on the same thread — the daemon's one
//! long-lived analysis thread — reads the old responses and dereferences freed
//! types: a SEGFAULT in `instantiate_and_apply_query_response` on a ~9000-file
//! workspace, 2 runs out of 2.
//!
//! # Why the oracle is shaped as it is
//!
//! The crash needs three things at once, and the fixture and the knobs below
//! supply each of them on purpose rather than hoping a small workspace happens
//! to:
//!
//! - inference that goes through the solver with responses worth caching:
//!   unsizing coercions to `dyn`, iterator adaptors, `Deref` coercions, in many
//!   bodies;
//! - the same bodies inferred *again* after the sweep, on the same thread: the
//!   capacity of `InferenceResult::for_body` is set to one, so the collection's
//!   eviction drops nearly every result and the repeated query recomputes them;
//! - freed memory that does not still look like a live type. glibc's tcache
//!   hands a freed chunk back untouched but for its first two words, so a
//!   dangling read on a small workspace mostly reads the old type and passes
//!   (measured: the unfixed fork passed this test 1 run in 1 with default
//!   malloc). With the tcache off and `MALLOC_PERTURB_` on, every freed chunk
//!   is filled, and the unfixed fork fails: SIGSEGV or SIGABRT (a refcount read
//!   from the fill overflows in `triomphe`), 2 runs in 3 at 16 modules and three
//!   rounds. Those are process-start settings, so the test runs its body in a
//!   child process of itself — which also turns a SIGSEGV into a failed test
//!   instead of a dead test binary.
//!
//! The answer must also be the same before and after: a collection changes no
//! answer, only memory.

use std::fs;
use std::path::{Path, PathBuf};

use super::SemanticService;
use crate::deep_stack::test_sweeping_alone as sweeping_alone;

/// Modules of the fixture: enough distinct inference work that the solver
/// cache holds many responses, small enough for a `Full` load in seconds.
const MODULES: usize = 32;

/// Collections, each followed by the same queries.
const ROUNDS: usize = 6;

/// Set in the child process, which runs the body; unset, the test spawns it.
const CHILD_ENV: &str = "RMC_GC_SOUNDNESS_CHILD";

/// The full name of the test, as `--exact` wants it.
const TEST_NAME: &str =
    "semantic::gc_soundness::a_collection_without_a_bump_leaves_no_dangling_solver_cache";

/// What the salsa `debug_name` of the inference query contains (associated
/// tracked fns carry a decoration of the macro's, so the name is matched, not
/// spelled out).
const INFER_QUERY: &str = "for_body";

fn solver_heavy_workspace(root: &Path) -> PathBuf {
    fs::create_dir_all(root.join("src")).expect("create src");
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"gc_probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [lib]\npath = \"src/lib.rs\"\n",
    )
    .expect("write manifest");
    let mut lib = String::from(
        "pub trait Shape {\n    fn gc_probe_area(&self) -> f64;\n}\n\n\
         pub trait Named {\n    fn gc_probe_name(&self) -> String;\n}\n\n",
    );
    for module in 0..MODULES {
        lib.push_str(&format!("pub mod part{module};\n"));
        fs::write(
            root.join(format!("src/part{module}.rs")),
            format!(
                r#"use crate::{{Named, Shape}};
use std::collections::HashMap;

pub struct Square{module}(pub f64);
pub struct Label{module}<T>(pub T);

impl Shape for Square{module} {{
    fn gc_probe_area(&self) -> f64 {{
        self.0 * self.0
    }}
}}

impl<T: std::fmt::Display> Named for Label{module}<T> {{
    fn gc_probe_name(&self) -> String {{
        format!("{{}}", self.0)
    }}
}}

pub fn total{module}(sides: &[f64]) -> f64 {{
    let shapes: Vec<Box<dyn Shape>> = sides
        .iter()
        .copied()
        .map(|side| Box::new(Square{module}(side)) as Box<dyn Shape>)
        .collect();
    let by_name: HashMap<String, &Box<dyn Shape>> = shapes
        .iter()
        .enumerate()
        .map(|(i, shape)| (Label{module}(i).gc_probe_name(), shape))
        .collect();
    let owned = String::from("x");
    let borrowed: &str = &owned;
    let first: Option<&dyn Shape> = shapes.first().map(|b| b.as_ref());
    by_name.values().map(|shape| shape.gc_probe_area()).sum::<f64>()
        + first.map_or(0.0, |shape| shape.gc_probe_area())
        + borrowed.len() as f64
}}
"#
            ),
        )
        .expect("write module");
    }
    fs::write(root.join("src/lib.rs"), lib).expect("write lib");
    root.to_path_buf()
}

/// Every reference to `name`, as sorted `file:offset` strings, so two answers
/// compare as a whole.
fn references(service: &SemanticService, root: &Path, name: &str) -> Vec<String> {
    let mut found: Vec<String> = service
        .find_references_by_name_with_exact(root, name, true)
        .unwrap_or_else(|error| panic!("find_references `{name}` failed: {error:#}"))
        .into_iter()
        .map(|location| format!("{location:?}"))
        .collect();
    found.sort();
    found
}

/// Load → query → collect → the same query: no crash and the same answer.
///
/// The body runs in a child process with glibc's tcache off and every freed
/// chunk filled (module docs). Under the `mimalloc` feature those variables
/// are inert and the oracle loses its sharpness, not its correctness.
#[test]
fn a_collection_without_a_bump_leaves_no_dangling_solver_cache() {
    if std::env::var_os(CHILD_ENV).is_some() {
        collect_between_the_same_queries();
        return;
    }
    let mut child = std::process::Command::new(std::env::current_exe().expect("own test binary"));
    child
        .args(["--exact", TEST_NAME, "--nocapture", "--test-threads=1"])
        .env(CHILD_ENV, "1")
        .env("GLIBC_TUNABLES", "glibc.malloc.tcache_count=0")
        .env("MALLOC_PERTURB_", "165");
    // A crash of the child is the expected failure of a broken build, not an
    // incident: no core of a test binary into the system's coredump store.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        // SAFETY: `setrlimit` is async-signal-safe, the one kind of call
        // allowed between fork and exec.
        unsafe {
            child.pre_exec(|| {
                let none = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                libc::setrlimit(libc::RLIMIT_CORE, &none);
                Ok(())
            });
        }
    }
    let output = child.output().expect("spawn the test binary as the child");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "the child ended {} — a SIGSEGV/SIGABRT here is a read of a type the collection freed\n\
         --- stdout ---\n{stdout}\n--- stderr ---\n{stderr}",
        output.status
    );
    // The child must have run the body, not filtered it out by a stale name.
    assert!(
        stdout.contains("1 passed"),
        "the child ran no test named `{TEST_NAME}`; renamed?\n{stdout}"
    );
}

fn collect_between_the_same_queries() {
    let _sweep = sweeping_alone();
    let workspace = tempfile::tempdir().expect("create workspace tempdir");
    let root = solver_heavy_workspace(workspace.path());
    let canonical = root.canonicalize().expect("canonicalize the fixture");
    let service = SemanticService::new();

    let before_area = references(&service, &root, "gc_probe_area");
    let before_name = references(&service, &root, "gc_probe_name");
    assert!(
        before_area.len() >= MODULES * 2 && before_name.len() >= MODULES,
        "the fixture query found {} / {} references, so no body was inferred and the solver \
         cache this test is about is empty",
        before_area.len(),
        before_name.len()
    );

    service.with_context_for_test(&canonical, |ctx| {
        use ra_ap_ide_db::base_db::salsa::Database;
        let db = ctx.host.raw_database_mut();
        let names = Database::lru_capacity_names(db);
        let infer = names
            .iter()
            .find(|name| name.contains(INFER_QUERY))
            .unwrap_or_else(|| {
                panic!(
                    "no query named like `{INFER_QUERY}` has a tunable LRU capacity — upstream \
                 renamed it, and the collection below would evict no inference, re-run none \
                 and prove nothing; tunable: {names:?}"
                )
            });
        println!("capacity of `{infer}` set to 1");
        assert!(Database::set_lru_capacity_by_name(db, infer, 1) > 0);
    });

    for round in 1..=ROUNDS {
        assert_eq!(
            service.collect_garbage(),
            1,
            "round {round}: one context loaded"
        );
        assert_eq!(
            references(&service, &root, "gc_probe_area"),
            before_area,
            "round {round}: a collection changed the answer"
        );
        assert_eq!(
            references(&service, &root, "gc_probe_name"),
            before_name,
            "round {round}: a collection changed the answer"
        );
    }
}
