//! Request-selected Cargo targets share the registry, admission gate and LRU.
//! A missing target retains Cargo's default (including build.target); it is a
//! separate identity from an explicit triple, even when they currently agree.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;

use super::SemanticService;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct ContextKey {
    pub(super) path: PathBuf,
    pub(super) target: Option<String>,
}

impl ContextKey {
    pub(super) fn new(path: &Path, target: Option<String>) -> Self {
        Self { path: path.to_path_buf(), target }
    }
}

impl std::ops::Deref for ContextKey {
    type Target = Path;
    fn deref(&self) -> &Path { &self.path }
}

impl SemanticService {
    /// A request view, never a second runtime: GC, clearing, admission and the
    /// context budget still see every target. No process environment or Cargo
    /// configuration is changed to select one.
    pub(crate) fn on_target(&self, target: Option<&str>) -> Result<Self> {
        if target.is_some_and(|target| {
            target.is_empty() || target.trim() != target || target.starts_with('-')
                || ((target.contains('/') || target.contains('\\') || target.ends_with(".json"))
                    && !Path::new(target).is_absolute())
        }) {
            anyhow::bail!("target must be a nonempty Cargo target triple or an absolute target specification path");
        }
        Ok(Self {
            registry: Arc::clone(&self.registry),
            gate: Arc::clone(&self.gate),
            target: target.map(str::to_owned),
            evict_after_queries: self.evict_after_queries,
        })
    }

    /// A successful apply must not leave a sibling eligible to answer from
    /// unchanged timestamps (including same-length writes). Drop siblings
    /// before answering; even a rolled-back write may have changed stamps.
    pub(super) fn invalidate_other_targets(&self, canonical: &Path) {
        let removed: Vec<_> = {
            let mut registry = self.registry();
            let keys: Vec<_> = registry.projects.keys()
                .filter(|key| key.path == canonical && key.target != self.target)
                .cloned().collect();
            keys.into_iter().filter_map(|key| registry.projects.remove(&key)).collect()
        };
        drop(removed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_contexts_share_budget_clearing_and_workspace_writes() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().canonicalize().unwrap();
        let service = SemanticService::with_max_projects(2);
        let host = service.on_target(Some("x86_64-unknown-linux-gnu")).unwrap();
        let arm = service.on_target(Some("thumbv7em-none-eabihf")).unwrap();
        let default_slot = service.slot_for(&path);
        let host_slot = host.slot_for(&path);
        let arm_slot = arm.slot_for(&path);
        assert!(!Arc::ptr_eq(&default_slot, &host_slot));
        assert!(!Arc::ptr_eq(&host_slot, &arm_slot));
        assert!(Arc::ptr_eq(&arm_slot, &arm.slot_for(&path)));
        assert_eq!(service.project_count(), 3);
        // The cap is global, not one cap per target. Hold the retained slot
        // as up_to_date does while ordering it against the LRU budget.
        let evicted = service.registry().evict_to_capacity(&ContextKey::new(&path, arm.target.clone()));
        assert_eq!(evicted.len(), 1);
        assert_eq!(host.project_count(), 2);
        host.invalidate_other_targets(&path);
        assert_eq!(arm.project_count(), 1);
        assert!(Arc::ptr_eq(&host_slot, &host.slot_for(&path)));
        arm.slot_for(&path);
        assert_eq!(service.clear_project(&path), 2);
        assert_eq!(host.project_count(), 0);
        assert!(service.on_target(Some("")).is_err());
        assert!(service.on_target(Some(" --target")).is_err());
    }
}
