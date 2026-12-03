//! Preserve disk byte offsets across rust-analyzer's VFS normalization.

use anyhow::{Context, Result};
use ra_ap_ide_db::{ChangeWithProcMacros, RootDatabase};
use ra_ap_vfs::{FileId, LineEndings, Vfs};

/// MCP spans, positions and source checks address the file's original bytes.
/// Restore CRLF sources after load-cargo normalizes them, before using offsets.
/// LF-only sources need no additional read.
pub fn restore_line_endings(db: &mut RootDatabase, vfs: &Vfs) -> Result<()> {
    let mut change = ChangeWithProcMacros::default();
    let mut changed = false;
    for (file_id, _) in vfs.iter() {
        if vfs.line_endings(file_id) == Some(LineEndings::Dos) {
            change.change_file(file_id, Some(raw_crlf_text(vfs, file_id)?));
            changed = true;
        }
    }
    if changed {
        db.apply_change(change);
    }
    Ok(())
}

/// Recover exact disk text for a source normalized by VFS. Expanding every LF
/// would change mixed endings. A failed read refuses the load/reload.
pub fn raw_crlf_text(vfs: &Vfs, file_id: FileId) -> Result<String> {
    let path = vfs.file_path(file_id).as_path().context("CRLF source has no disk path")?;
    std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read original line endings: {path}"))
}
