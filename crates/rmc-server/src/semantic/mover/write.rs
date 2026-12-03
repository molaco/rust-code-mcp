//! Cooperating writers are serialized; external writers are checked by text.
//! Per-file rename is atomic. The batch is recoverable, not crash-atomic.

use std::fs::{File, OpenOptions};
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use tempfile::NamedTempFile;

use super::{FileRewrite, MoveEdit};

/// A failed apply's observable outcome. Kept typed through anyhow for the
/// endpoint's error.data and the diagnostic series. No source text is logged.
#[derive(Debug, serde::Serialize)]
pub(crate) struct ApplyFailure {
    pub cause: String,
    /// unchanged | rolled_back | partial | applied
    pub disk_state: &'static str,
    /// Replacements not restored, or all files when analysis synchronization
    /// failed. Paths in `uncertain` may since have changed externally.
    pub written: Vec<PathBuf>,
    pub restored: Vec<PathBuf>,
    /// An external change or failed rollback prevents claiming a known result.
    pub uncertain: Vec<PathBuf>,
    /// Originals retained for manual recovery; never overwrite external edits.
    pub backups: Vec<PathBuf>,
    /// not_attempted | invalidated (the next query loads from disk)
    pub analysis_state: &'static str,
    pub retry_safe: bool,
}

impl ApplyFailure {
    pub(crate) fn new(cause: impl std::fmt::Display) -> Self {
        Self {
            cause: cause.to_string(),
            disk_state: "unchanged",
            written: Vec::new(),
            restored: Vec::new(),
            uncertain: Vec::new(),
            backups: Vec::new(),
            analysis_state: "not_attempted",
            retry_safe: false,
        }
    }
}

impl std::fmt::Display for ApplyFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}; apply_state={}; inspect disk before any new apply; do not replay a lost response",
            self.cause, serde_json::to_string(self).expect("apply outcome serializes"))
    }
}

impl std::error::Error for ApplyFailure {}

/// Lock files are stable anchors, outside the source tree. Never unlink them:
/// another process may already be waiting on the old inode. File::lock also
/// serializes separate handles in one process; drop releases it after a panic.
pub(super) fn lock_path(kind: &str, path: &Path) -> Result<File> {
    let root = directories::ProjectDirs::from("com", "rust-code-mcp", "rust-code-mcp")
        .context("no cache directory for mover locks")?
        .cache_dir().join("mover-locks");
    std::fs::create_dir_all(&root)?;
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    path.hash(&mut hash);
    let file = OpenOptions::new().create(true).truncate(false).read(true).write(true)
        .open(root.join(format!("{kind}-{:016x}.lock", hash.finish())))?;
    file.lock().with_context(|| format!("locking {}", path.display()))?;
    Ok(file)
}

/// Held from computing an apply until its analysis is current or invalidated.
/// Preview/read queries do not wait on this lock. Canonicalization unifies aliases.
pub(crate) fn apply_lock(project: &Path) -> Result<File> {
    lock_path("workspace", &project.canonicalize()?)
}

pub(crate) fn write_all(edit: &MoveEdit) -> Result<Vec<PathBuf>, ApplyFailure> {
    if !edit.resources.is_empty() || !edit.directories.is_empty() { return super::transfer::write(edit); }
    write_with(edit, |from, to| std::fs::rename(from, to))
}

/// A synchronization panic is also a post-write failure. Catch it here so
/// the generic semantic panic boundary cannot recommend replaying an apply.
/// The caller invalidates the interrupted context on both Err paths.
pub(crate) fn synchronize(work: impl FnOnce() -> Result<usize>) -> Result<usize> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).unwrap_or_else(|panic| {
        Err(anyhow::anyhow!("analysis synchronization panicked: {}",
            crate::panic_boundary::panic_message(panic.as_ref())))
    })
}

struct Staged<'a> {
    file: &'a FileRewrite,
    after: NamedTempFile,
    before: NamedTempFile,
}

fn sibling(file: &FileRewrite, text: &str) -> Result<NamedTempFile> {
    let parent = file.path.parent().context("file has no parent")?;
    let mut temp = tempfile::Builder::new().prefix(".rmc-mover-").suffix(".tmp")
        .tempfile_in(parent).with_context(|| format!("staging {}", file.path.display()))?;
    temp.write_all(text.as_bytes())?;
    temp.as_file().set_permissions(std::fs::metadata(&file.path)?.permissions())?;
    Ok(temp)
}

fn check_text(path: &Path, expected: &str) -> Result<()> {
    let meta = std::fs::symlink_metadata(path)
        .with_context(|| format!("reading {}", path.display()))?;
    anyhow::ensure!(meta.is_file() && !meta.file_type().is_symlink(),
        "{} is not a regular file (symbolic links are refused)", path.display());
    let now = std::fs::read_to_string(path)
        .with_context(|| format!("reading {}", path.display()))?;
    anyhow::ensure!(now == expected,
        "file changed while preparing the edit: {}", path.display());
    Ok(())
}

/// The injected rename makes late publication/rollback failures deterministic
/// in tests without a production failpoint, timing race, or root permissions.
fn write_with(
    edit: &MoveEdit,
    mut rename: impl FnMut(&Path, &Path) -> std::io::Result<()>,
) -> Result<Vec<PathBuf>, ApplyFailure> {
    let prepare = || -> Result<(Vec<File>, Vec<Staged<'_>>)> {
        // File locks cover even overlapping projects, in a stable order.
        let mut paths = edit.files.iter().map(|file| file.path.canonicalize())
            .collect::<std::io::Result<Vec<_>>>()?;
        paths.sort();
        paths.dedup();
        anyhow::ensure!(paths.len() == edit.files.len(), "duplicate paths in mover edit");
        let locks = paths.iter().map(|path| lock_path("file", path))
            .collect::<Result<Vec<_>>>()?;
        for file in &edit.files {
            check_text(&file.path, &file.before)?;
        }
        let mut staged = Vec::new();
        for file in &edit.files {
            staged.push(Staged {
                file,
                after: sibling(file, &file.after)?,
                before: sibling(file, &file.before)?,
            });
        }
        for file in &edit.files {
            check_text(&file.path, &file.before)?;
        }
        Ok((locks, staged))
    };
    let (_locks, staged) = prepare().map_err(|error| ApplyFailure::new(format!("{error:#}")))?;
    let mut written = Vec::new();
    for (index, stage) in staged.iter().enumerate() {
        let result = check_text(&stage.file.path, &stage.file.before).and_then(|()| {
            rename(stage.after.path(), &stage.file.path)
                .with_context(|| format!("writing {}", stage.file.path.display()))
        });
        if let Err(error) = result {
            let mut failure = ApplyFailure::new(format!("{error:#}"));
            // Restore only our replacements, in reverse order. An editor need
            // not take our locks, so inspect the text again before rollback.
            for stage in staged.into_iter().take(index).rev() {
                let result = check_text(&stage.file.path, &stage.file.after).and_then(|()| {
                    rename(stage.before.path(), &stage.file.path).context("restoring original")
                });
                if let Err(error) = result {
                    failure.cause.push_str(&format!("; restoring {} failed: {error:#}", stage.file.path.display()));
                    failure.written.push(stage.file.path.clone());
                    failure.uncertain.push(stage.file.path.clone());
                    // Keep the original even if its publication failed. A keep
                    // error still owns the tempfile: prevent its cleanup too.
                    match stage.before.keep() {
                        Ok((_, path)) => failure.backups.push(path),
                        Err(error) => {
                            failure.cause.push_str(&format!("; retaining original failed: {}", error.error));
                            failure.backups.push(error.file.path().to_path_buf());
                            std::mem::forget(error.file.into_temp_path());
                        }
                    }
                } else {
                    failure.restored.push(stage.file.path.clone());
                }
            }
            failure.disk_state = if !failure.uncertain.is_empty() { "partial" }
                else if index > 0 { "rolled_back" } else { "unchanged" };
            return Err(failure);
        }
        written.push(stage.file.path.clone());
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::{Arc, Barrier};

    fn edit(root: &Path) -> MoveEdit {
        MoveEdit { files: ["a.rs", "b.rs"].into_iter().map(|name| {
            let path = root.join(name);
            fs::write(&path, "before").unwrap();
            FileRewrite { path, before: "before".into(), after: "after!".into(), changes: Vec::new() }
        }).collect(), ..Default::default() }
    }

    fn assert_clean(root: &Path) {
        assert!(fs::read_dir(root).unwrap().all(|entry| {
            !entry.unwrap().file_name().to_string_lossy().starts_with(".rmc-mover-")
        }), "temporary originals or stagings leaked");
    }

    #[test]
    fn a_sync_panic_is_an_error_before_the_generic_retry_advice() {
        let error = synchronize(|| panic!("injected synchronization panic")).unwrap_err();
        assert!(error.to_string().contains("analysis synchronization panicked"));
        assert!(!error.to_string().contains("retrying is safe"));
    }

    #[test]
    fn late_rename_failure_restores_all_published_files() {
        let dir = tempfile::tempdir().unwrap();
        let edit = edit(dir.path());
        let mut calls = 0;
        let failure = write_with(&edit, |from, to| {
            calls += 1;
            if calls == 2 { Err(std::io::Error::other("late rename")) }
            else { fs::rename(from, to) }
        }).unwrap_err();
        assert_eq!(failure.disk_state, "rolled_back");
        assert_eq!(failure.restored, [edit.files[0].path.clone()]);
        assert!(failure.written.is_empty() && failure.uncertain.is_empty());
        for file in &edit.files { assert_eq!(fs::read_to_string(&file.path).unwrap(), file.before); }
        assert_clean(dir.path());
        assert_eq!(write_all(&edit).unwrap().len(), 2, "a fresh apply remains usable");
    }

    #[test]
    fn rollback_failure_reports_residual_paths_and_keeps_original() {
        let dir = tempfile::tempdir().unwrap();
        let edit = edit(dir.path());
        let mut calls = 0;
        let failure = write_with(&edit, |from, to| {
            calls += 1;
            if calls >= 2 { Err(std::io::Error::other("publication and rollback failed")) }
            else { fs::rename(from, to) }
        }).unwrap_err();
        assert_eq!(failure.disk_state, "partial");
        assert_eq!(failure.written, [edit.files[0].path.clone()]);
        assert_eq!(failure.uncertain, failure.written);
        assert_eq!(fs::read_to_string(&edit.files[0].path).unwrap(), "after!");
        assert_eq!(fs::read_to_string(&edit.files[1].path).unwrap(), "before");
        assert_eq!(failure.backups.len(), 1);
        assert_eq!(fs::read_to_string(&failure.backups[0]).unwrap(), "before");
        assert!(!failure.retry_safe);
        fs::remove_file(&failure.backups[0]).unwrap();
        assert_clean(dir.path());
    }

    #[test]
    fn a_late_external_change_is_preserved_and_earlier_writes_are_restored() {
        let dir = tempfile::tempdir().unwrap();
        let edit = edit(dir.path());
        let mut calls = 0;
        let failure = write_with(&edit, |from, to| {
            fs::rename(from, to)?;
            calls += 1;
            if calls == 1 { fs::write(&edit.files[1].path, "theirs")?; }
            Ok(())
        }).unwrap_err();
        assert_eq!(failure.disk_state, "rolled_back");
        assert_eq!(fs::read_to_string(&edit.files[0].path).unwrap(), "before");
        assert_eq!(fs::read_to_string(&edit.files[1].path).unwrap(), "theirs");
        assert_clean(dir.path());
    }

    #[test]
    fn rollback_does_not_overwrite_an_external_edit() {
        let dir = tempfile::tempdir().unwrap();
        let edit = edit(dir.path());
        let mut calls = 0;
        let failure = write_with(&edit, |from, to| {
            calls += 1;
            if calls == 2 {
                fs::write(&edit.files[0].path, "theirs")?;
                Err(std::io::Error::other("late rename"))
            } else { fs::rename(from, to) }
        }).unwrap_err();
        assert_eq!(failure.disk_state, "partial");
        assert_eq!(fs::read_to_string(&edit.files[0].path).unwrap(), "theirs");
        assert_eq!(failure.uncertain, [edit.files[0].path.clone()]);
        assert_eq!(fs::read_to_string(&failure.backups[0]).unwrap(), "before");
        fs::remove_file(&failure.backups[0]).unwrap();
        assert_clean(dir.path());
    }

    #[test]
    fn concurrent_overlapping_batches_have_one_winner_and_no_mixed_result() {
        let dir = tempfile::tempdir().unwrap();
        let first = edit(dir.path());
        let mut second = first.clone();
        for file in &mut second.files { file.after = "other!".into(); }
        let start = Arc::new(Barrier::new(2));
        let results = std::thread::scope(|scope| {
            let threads: Vec<_> = [first, second].into_iter().map(|edit| {
                let start = start.clone();
                scope.spawn(move || {
                    let expected = edit.files[0].after.clone();
                    start.wait();
                    (expected, write_all(&edit))
                })
            }).collect();
            threads.into_iter().map(|thread| thread.join().unwrap()).collect::<Vec<_>>()
        });
        assert_eq!(results.iter().filter(|(_, result)| result.is_ok()).count(), 1, "{results:?}");
        let (expected, _) = results.iter().find(|(_, result)| result.is_ok()).unwrap();
        let failure = results.iter().find_map(|(_, result)| result.as_ref().err()).unwrap();
        assert_eq!(failure.disk_state, "unchanged");
        for name in ["a.rs", "b.rs"] {
            assert_eq!(fs::read_to_string(dir.path().join(name)).unwrap(), *expected,
                "the successful call published the other call's staging");
        }
        assert_clean(dir.path());
    }

    #[test]
    fn stagings_in_one_process_are_exclusive_and_unique() {
        let dir = tempfile::tempdir().unwrap();
        let edit = edit(dir.path());
        let first = sibling(&edit.files[0], "first").unwrap();
        let second = sibling(&edit.files[0], "second").unwrap();
        assert_ne!(first.path(), second.path());
        assert_eq!(fs::read_to_string(first.path()).unwrap(), "first");
        assert_eq!(fs::read_to_string(second.path()).unwrap(), "second");
        drop((first, second));
        assert_clean(dir.path());
    }
}
