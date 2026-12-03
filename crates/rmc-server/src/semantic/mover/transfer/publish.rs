//! Recoverable publication of a plan containing creations and removals. Uses the
//! same workspace/file lock anchors and typed failure as text-only movers.
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use tempfile::NamedTempFile;

use super::super::{ApplyFailure, MoveEdit};
use super::Resource;

fn check(path: &Path, expected: Option<&[u8]>) -> Result<()> {
    match (fs::symlink_metadata(path), expected) {
        (Err(e), None) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        (Ok(meta), Some(bytes)) => {
            ensure!(meta.is_file() && !meta.file_type().is_symlink(), "not a regular file: {}", path.display());
            ensure!(fs::read(path)? == bytes, "file changed while preparing the edit: {}", path.display());
            Ok(())
        }
        _ => anyhow::bail!("file changed while preparing the edit (existence): {}", path.display()),
    }
}

fn temp(path: &Path, bytes: &[u8], permissions: Option<fs::Permissions>) -> Result<NamedTempFile> {
    let mut file = tempfile::Builder::new().prefix(".rmc-mover-").suffix(".tmp")
        .tempfile_in(path.parent().context("no parent")?)?;
    file.write_all(bytes)?;
    if let Some(permissions) = permissions { file.as_file().set_permissions(permissions)?; }
    Ok(file)
}

struct Stage {
    resource: Resource,
    after: Option<NamedTempFile>,
    backup: Option<NamedTempFile>,
}

struct Directories(Vec<PathBuf>);
impl Drop for Directories {
    fn drop(&mut self) {
        for path in self.0.iter().rev() { let _ = fs::remove_dir(path); }
    }
}

fn prepare(edit: &MoveEdit, dirs: &mut Directories) -> Result<(Vec<fs::File>, Vec<Stage>)> {
    let mut resources: BTreeMap<PathBuf, Resource> = BTreeMap::new();
    for file in &edit.files {
        ensure!(resources.insert(file.path.clone(), Resource { path:file.path.clone(),
            before:Some(file.before.as_bytes().to_vec()), after:Some(file.after.as_bytes().to_vec()) }).is_none(), "duplicate file");
    }
    for resource in &edit.resources {
        ensure!(resources.insert(resource.path.clone(),resource.clone()).is_none(), "duplicate resource");
    }
    let mut lock_paths: Vec<_> = resources.keys().cloned().chain(edit.directories.iter()
        .flat_map(|d| [d.source.clone(),d.destination.clone()])).collect();
    lock_paths.sort(); lock_paths.dedup();
    let locks = lock_paths.iter().map(|p| super::super::write::lock_path("file",p)).collect::<Result<Vec<_>>>()?;
    for directory in &edit.directories {
        ensure!(super::directory_entries(&directory.source)?.0 == directory.entries,
            "directory changed while preparing the edit: {}", directory.source.display());
        ensure!(!directory.destination.exists() || (directory.merge && directory.destination.is_dir()
            && !directory.destination.is_symlink()), "destination directory already exists");
        for relative in &directory.subdirectories {
            let path = directory.destination.join(relative);
            for ancestor in path.ancestors() {
                if let Ok(meta) = fs::symlink_metadata(ancestor) {
                    ensure!(!meta.file_type().is_symlink() && meta.is_dir(), "invalid destination directory: {}", ancestor.display());
                }
            }
        }
    }
    for resource in resources.values() {
        // Do not follow a symlink introduced after computation in a parent.
        for ancestor in resource.path.ancestors().skip(1) {
            if let Ok(meta) = fs::symlink_metadata(ancestor) {
                ensure!(!meta.file_type().is_symlink(), "symlink in publish path: {}", ancestor.display());
            }
        }
        check(&resource.path, resource.before.as_deref())?;
    }
    for directory in &edit.directories {
        for relative in std::iter::once(PathBuf::new()).chain(directory.subdirectories.iter().cloned()) {
            let path = directory.destination.join(relative);
            let mut missing = Vec::new();
            for ancestor in path.ancestors() {
                if ancestor.exists() { break; }
                missing.push(ancestor.to_path_buf());
            }
            for path in missing.into_iter().rev() { fs::create_dir(&path)?; dirs.0.push(path); }
        }
    }
    let mut stages = Vec::new();
    for resource in resources.into_values() {
        let mut missing = Vec::new();
        for ancestor in resource.path.parent().context("no parent")?.ancestors() {
            if ancestor.exists() { break; }
            missing.push(ancestor.to_path_buf());
        }
        for path in missing.into_iter().rev() {
            fs::create_dir(&path)?;
            dirs.0.push(path);
        }
        let permission_path = edit.moves.iter().find(|p| Path::new(&p.destination) == resource.path)
            .map(|p| Path::new(&p.source)).unwrap_or(&resource.path);
        let permissions = fs::metadata(permission_path).ok().map(|m| m.permissions());
        let after = resource.after.as_deref().map(|bytes| temp(&resource.path,bytes,permissions.clone())).transpose()?;
        let backup = resource.before.as_deref().map(|bytes| temp(&resource.path,bytes,permissions)).transpose()?;
        stages.push(Stage { resource, after, backup });
    }
    // Create the new names before removing old ones. Any late failure rolls the
    // whole plan back; a failed rollback retains originals for manual recovery.
    stages.sort_by_key(|s| s.resource.after.is_none());
    Ok((locks, stages))
}

pub(super) fn write(edit: &MoveEdit) -> Result<Vec<PathBuf>, ApplyFailure> {
    write_with(edit, |from,to| fs::rename(from,to))
}

fn write_with(edit: &MoveEdit, mut rename: impl FnMut(&Path,&Path)->std::io::Result<()>) -> Result<Vec<PathBuf>, ApplyFailure> {
    let mut dirs = Directories(Vec::new());
    let (_locks, mut stages) = prepare(edit,&mut dirs).map_err(|e| ApplyFailure::new(format!("{e:#}")))?;
    for index in 0..stages.len() {
        let stage = &stages[index];
        let resource = &stage.resource;
        let result = check(&resource.path, resource.before.as_deref()).and_then(|()| {
            match (&stage.after, &resource.before) {
                (Some(after),None) => fs::hard_link(after.path(),&resource.path).context("creating destination without overwrite"),
                (Some(after),Some(_)) => rename(after.path(),&resource.path).context("publishing replacement"),
                (None,Some(_)) => fs::remove_file(&resource.path).context("removing source"),
                (None,None) => anyhow::bail!("empty resource operation"),
            }
        });
        if let Err(error) = result {
            let mut failure = ApplyFailure::new(format!("{error:#}"));
            for stage in stages.drain(..index).rev() {
                let resource = &stage.resource;
                let restored = check(&resource.path,resource.after.as_deref()).and_then(|()| {
                    match stage.backup.as_ref() {
                        Some(backup) if resource.after.is_none() => fs::hard_link(backup.path(),&resource.path).context("restoring deleted source"),
                        Some(backup) => rename(backup.path(),&resource.path).context("restoring original"),
                        None => fs::remove_file(&resource.path).context("removing created file"),
                    }
                });
                if restored.is_ok() { failure.restored.push(resource.path.clone()); }
                else {
                    failure.uncertain.push(resource.path.clone());
                    failure.written.push(resource.path.clone());
                    if let Some(backup) = stage.backup {
                        match backup.keep() {
                            Ok((_,path)) => failure.backups.push(path),
                            Err(e) => { failure.backups.push(e.file.path().to_path_buf()); std::mem::forget(e.file); }
                        }
                    }
                }
            }
            failure.disk_state = if !failure.uncertain.is_empty() { "partial" } else if index > 0 { "rolled_back" } else { "unchanged" };
            return Err(failure);
        }
    }
    let written: Vec<_> = stages.iter().map(|s| s.resource.path.clone())
        .chain(edit.directories.iter().flat_map(|d| [d.source.clone(),d.destination.clone()])).collect();
    if let Err(error) = stage_git(edit) {
        let mut failure = ApplyFailure::new(format!("files applied but Git tracking failed: {error:#}"));
        failure.disk_state = "applied";
        failure.written = written;
        return Err(failure);
    }
    drop(stages);
    for directory in &edit.directories {
        let mut old: Vec<_> = directory.subdirectories.iter().map(|p| directory.source.join(p))
            .chain(std::iter::once(directory.source.clone())).collect();
        old.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
        for path in old {
            if let Err(error) = fs::remove_dir(&path) {
                if error.kind() == std::io::ErrorKind::NotFound { continue; }
                let mut failure = ApplyFailure::new(format!("files applied but source directory could not be removed: {}: {error}",path.display()));
                failure.disk_state = "partial";
                failure.written = written;
                failure.uncertain.push(path);
                return Err(failure);
            }
        }
    }
    for pair in &edit.moves {
        let mut parent = Path::new(&pair.source).parent();
        while let Some(path) = parent {
            if fs::remove_dir(path).is_err() { break; }
            parent = path.parent();
        }
    }
    dirs.0.clear();
    Ok(written)
}

fn stage_git(edit: &MoveEdit) -> Result<()> {
    // Resource paths only. Never stage a whole workspace or another editor's
    // unrelated modifications. A Git failure is an applied outcome, not a replay.
    for resource in &edit.resources {
        let cwd = resource.path.ancestors().skip(1).find(|p| p.is_dir()).context("no existing parent")?;
        let probe = std::process::Command::new("git").current_dir(cwd)
            .args(["rev-parse","--show-toplevel"]).output()?;
        if !probe.status.success() { continue; }
        let root = PathBuf::from(String::from_utf8(probe.stdout)?.trim());
        if resource.after.is_none() {
            let tracked = std::process::Command::new("git").current_dir(&root)
                .args(["ls-files","--error-unmatch","--"]).arg(&resource.path).output()?;
            if !tracked.status.success() { continue; }
        }
        let result = std::process::Command::new("git").current_dir(&root)
            .args(["add","-f","-A","--"]).arg(&resource.path).output()?;
        ensure!(result.status.success(), "git add {}: {}", resource.path.display(), String::from_utf8_lossy(&result.stderr));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_late_resource_failure_rolls_back_created_files_and_rewrites() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let old = root.join("z.rs");
        fs::write(&old,"source").unwrap();
        let existing = root.join("b.rs");
        fs::write(&existing,"before").unwrap();
        let created = root.join("a/new.rs");
        let edit = MoveEdit { resources:vec![
            Resource { path:created.clone(), before:None, after:Some(b"source".to_vec()) },
            Resource { path:existing.clone(), before:Some(b"before".to_vec()), after:Some(b"after".to_vec()) },
            Resource { path:old.clone(), before:Some(b"source".to_vec()), after:None },
        ], ..Default::default() };
        let failure = write_with(&edit, |_,_| Err(std::io::Error::other("injected publish failure"))).unwrap_err();
        assert_eq!(failure.disk_state,"rolled_back");
        assert!(!created.exists());
        assert!(!created.parent().unwrap().exists());
        assert_eq!(fs::read_to_string(&old).unwrap(),"source");
        assert_eq!(fs::read_to_string(&existing).unwrap(),"before");
    }

    #[test]
    fn an_occupied_destination_refuses_the_whole_plan() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("new");
        fs::write(&path,"theirs").unwrap();
        let edit = MoveEdit { resources:vec![Resource { path:path.clone(), before:None, after:Some(vec![1]) }], ..Default::default() };
        assert_eq!(write(&edit).unwrap_err().disk_state,"unchanged");
        assert_eq!(fs::read_to_string(path).unwrap(),"theirs");
    }
}
