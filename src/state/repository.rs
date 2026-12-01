//! Per-repository state: loading reconciled against Git, recovery of orphaned worktrees, locked access.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::error::{AcreError, Result, exit};
use crate::git::repository::Repository;
use crate::git::worktrees::GitWorktree;
use crate::model::{
    AcreConfig, FeatureRecord, RepositoryState, StoredTarget, TargetKind, TrustLevel, WorkspaceOwnership,
    WorkspaceRecord, WorkspaceStatus,
};
use crate::state::lock::{RepositoryLock, is_pid_alive};
use crate::state::paths::{active_root, repository_lock_path, repository_state_path, slots_root};
use crate::state::storage::{read_json, write_json};
use crate::util::{canonical_or_absolute, is_inside, now_iso, short_hash};

pub fn load_repository_state(config: &AcreConfig, repository: &Repository) -> Result<RepositoryState> {
    let state = match stored_repository_state(config, repository)? {
        Some(state) => reconcile_state(state, &repository.worktrees),
        None => empty_state(repository),
    };
    Ok(recover_owned_worktrees(config, repository, state))
}

/// The state persisted for this repository, before reconciliation and recovery.
///
/// A file that exists but cannot be read is an error, never "no state": saving over it would
/// drop live leases and trust records, or a newer Acre's data. `acre system repair` sets it aside.
pub fn stored_repository_state(
    config: &AcreConfig,
    repository: &Repository,
) -> Result<Option<RepositoryState>> {
    let path = repository_state_path(config, repository);
    let state =
        read_json::<RepositoryState>(&path).map_err(|error| unreadable_state(&path, &error.message))?;
    match state {
        Some(state) if state.schema_version != 1 => Err(unreadable_state(
            &path,
            &format!("unsupported schema version {}", state.schema_version),
        )),
        // Another repository's state in a legacy directory: not ours to read.
        Some(state) if state.repository_common_dir != repository.common_dir => Ok(None),
        Some(mut state) => {
            state.repository_id.clone_from(&repository.id);
            state.repository_name.clone_from(&repository.name);
            for workspace in &mut state.workspaces {
                workspace.repository_id.clone_from(&repository.id);
            }
            Ok(Some(state))
        }
        None => Ok(None),
    }
}

fn unreadable_state(path: &Path, reason: &str) -> AcreError {
    AcreError::new(
        STATE_UNREADABLE,
        format!("Acre state for this repository could not be read: {reason}"),
        exit::ENVIRONMENT,
    )
    .with_details(serde_json::json!({ "path": path, "hint": "acre system repair" }))
}

const STATE_UNREADABLE: &str = "ACRE_STATE_UNREADABLE";

/// Moves an unreadable state file aside so recovery can rebuild from Git, keeping the original
/// for inspection. Returns where it went, or `None` when the state was readable.
pub fn quarantine_unreadable_state(config: &AcreConfig, repository: &Repository) -> Result<Option<PathBuf>> {
    let _lock = RepositoryLock::try_acquire(&repository_lock_path(config, repository))?;
    match stored_repository_state(config, repository) {
        Err(error) if error.code == STATE_UNREADABLE => {
            let path = repository_state_path(config, repository);
            let destination = path.with_file_name(format!(
                "state.unreadable-{}.json",
                now_iso().replace([':', '.'], "-")
            ));
            std::fs::rename(&path, &destination)
                .map_err(|error| AcreError::io(format!("could not move {} aside", path.display()), error))?;
            Ok(Some(destination))
        }
        Err(error) => Err(error),
        Ok(_) => Ok(None),
    }
}

pub fn save_repository_state(
    config: &AcreConfig,
    repository: &Repository,
    state: &RepositoryState,
) -> Result<()> {
    let mut state = state.clone();
    state.updated_at = now_iso();
    write_json(&repository_state_path(config, repository), &state)
}

pub fn empty_state(repository: &Repository) -> RepositoryState {
    RepositoryState {
        schema_version: 1,
        repository_id: repository.id.clone(),
        repository_common_dir: repository.common_dir.clone(),
        repository_name: repository.name.clone(),
        updated_at: now_iso(),
        slots: Vec::new(),
        workspaces: Vec::new(),
        leases: Vec::new(),
        features: Vec::new(),
    }
}

fn reconcile_state(mut state: RepositoryState, worktrees: &[GitWorktree]) -> RepositoryState {
    let registered: BTreeMap<PathBuf, &GitWorktree> = worktrees
        .iter()
        .map(|worktree| (canonical_or_absolute(&worktree.path), worktree))
        .collect();

    // Git is the authority: a record whose worktree is gone or prunable is broken, never silently kept.
    for workspace in &mut state.workspaces {
        let path = canonical_or_absolute(&workspace.path);
        match registered.get(&path) {
            Some(worktree) if worktree.exists && !worktree.prunable => {
                // Keep the original binding when detached: it is the baseline protecting
                // new detached commits and lets `done <original-name>` report that refusal.
                if let Some(branch) = &worktree.branch
                    && workspace.target.local_branch.as_ref() != Some(branch)
                {
                    workspace.target = StoredTarget {
                        kind: TargetKind::LocalBranch,
                        display_name: branch.clone(),
                        oid: worktree.head.clone(),
                        local_branch: Some(branch.clone()),
                        remote_branch: None,
                        pull_request: None,
                    };
                }
            }
            _ => workspace.status = WorkspaceStatus::Broken,
        }
    }
    for slot in &mut state.slots {
        let path = canonical_or_absolute(&slot.path);
        match registered.get(&path) {
            Some(worktree) if worktree.exists && !worktree.prunable => {}
            _ => slot.status = WorkspaceStatus::Broken,
        }
    }

    // Leases on broken workspaces would block a repair forever.
    let valid: BTreeSet<&str> = state
        .workspaces
        .iter()
        .filter(|workspace| workspace.status != WorkspaceStatus::Broken)
        .map(|workspace| workspace.id.as_str())
        .collect();
    state.leases.retain(|lease| {
        // A lease without a pid (a shell session) can't be probed, so it stays until released.
        valid.contains(lease.workspace_id.as_str()) && lease.pid.map(is_pid_alive).unwrap_or(true)
    });
    state.updated_at = now_iso();
    state
}

impl RepositoryState {
    /// The active workspace at `path`, compared after canonicalization.
    pub fn workspace_at(&self, path: &Path) -> Option<&WorkspaceRecord> {
        let path = canonical_or_absolute(path);
        self.workspaces
            .iter()
            .find(|workspace| canonical_or_absolute(&workspace.path) == path)
    }

    /// The usable workspace already bound to `target`, if any.
    pub fn workspace_for_target(&self, target: &StoredTarget) -> Option<&WorkspaceRecord> {
        self.workspaces.iter().find(|workspace| {
            if workspace.status == WorkspaceStatus::Broken {
                return false;
            }
            // By number and repository, not oid: the head moves with every push, but it's the same PR.
            if let Some(pull_request) = &target.pull_request {
                return workspace.target.pull_request.as_ref().is_some_and(|candidate| {
                    candidate.number == pull_request.number && candidate.repository == pull_request.repository
                });
            }
            if let Some(local_branch) = &target.local_branch {
                return workspace.target.local_branch.as_ref() == Some(local_branch);
            }
            workspace.target.kind == target.kind && workspace.target.oid == target.oid
        })
    }

    /// The open feature named `branch`.
    pub fn feature(&self, branch: &str) -> Option<&FeatureRecord> {
        self.features.iter().find(|feature| feature.branch == branch)
    }

    /// The feature that `part` was created from and has not yet landed in.
    pub fn feature_of(&self, part: &str) -> Option<&FeatureRecord> {
        self.features
            .iter()
            .find(|feature| feature.parts.iter().any(|candidate| candidate == part))
    }

    /// Drops every record of `branch`: the feature it names, and its place as a part.
    pub fn forget_branch(&mut self, branch: &str) {
        self.features.retain(|feature| feature.branch != branch);
        for feature in &mut self.features {
            feature.parts.retain(|part| part != branch);
        }
    }
}

/// Exclusive access to a repository: the lock, Git's current view, and the state loaded under it.
pub struct LockedRepository {
    pub repository: Repository,
    pub state: RepositoryState,
    _lock: RepositoryLock,
}

impl LockedRepository {
    /// Waits for whoever holds the lock: another command, or a replenisher between cache copies.
    pub fn open(config: &AcreConfig, repository: &Repository) -> Result<Self> {
        let lock = RepositoryLock::acquire(&repository_lock_path(config, repository))?;
        Self::with_lock(config, repository, lock)
    }

    /// Fails at once when the lock is held, for bookkeeping that must never stall navigation.
    pub fn try_open(config: &AcreConfig, repository: &Repository) -> Result<Self> {
        let lock = RepositoryLock::try_acquire(&repository_lock_path(config, repository))?;
        Self::with_lock(config, repository, lock)
    }

    fn with_lock(config: &AcreConfig, repository: &Repository, lock: RepositoryLock) -> Result<Self> {
        // Another process may have added or pruned worktrees before we got the lock.
        let repository = repository.refreshed()?;
        let state = load_repository_state(config, &repository)?;
        Ok(Self {
            repository,
            state,
            _lock: lock,
        })
    }

    pub fn save(&self, config: &AcreConfig) -> Result<()> {
        save_repository_state(config, &self.repository, &self.state)
    }
}

fn recover_owned_worktrees(
    config: &AcreConfig,
    repository: &Repository,
    mut state: RepositoryState,
) -> RepositoryState {
    let slot_paths: BTreeSet<PathBuf> = state
        .slots
        .iter()
        .map(|slot| canonical_or_absolute(&slot.path))
        .collect();
    let workspace_paths: BTreeSet<PathBuf> = state
        .workspaces
        .iter()
        .map(|workspace| canonical_or_absolute(&workspace.path))
        .collect();
    let timestamp = now_iso();
    let active = active_root(config, repository);
    let slots = slots_root(config, repository);

    for worktree in &repository.worktrees {
        let path = canonical_or_absolute(&worktree.path);
        // An unrecorded worktree may hold detached commits or local data. Recover it as
        // retained, never infer permission to recycle it from its directory or branch state.
        if (is_inside(&active, &path) || is_inside(&slots, &path))
            && !slot_paths.contains(&path)
            && !workspace_paths.contains(&path)
        {
            let local_branch = worktree.branch.clone();
            // The id derives from the path so every load agrees on the identity of a
            // workspace that was never persisted.
            state.workspaces.push(WorkspaceRecord {
                id: format!("recovered-{}", short_hash(path.to_string_lossy().as_bytes(), 10)),
                repository_id: repository.id.clone(),
                path,
                ownership: WorkspaceOwnership::Acre,
                status: if worktree.exists && !worktree.prunable {
                    WorkspaceStatus::Retained
                } else {
                    WorkspaceStatus::Broken
                },
                // No slot to return to, so a recovered workspace is removed on done rather than pooled.
                slot_id: None,
                target: StoredTarget {
                    kind: if local_branch.is_some() {
                        TargetKind::LocalBranch
                    } else {
                        TargetKind::Worktree
                    },
                    // A recovered detached worktree is named by its commit; there is nothing better to call it.
                    display_name: local_branch.clone().unwrap_or_else(|| {
                        format!("detached-{}", &worktree.head[..worktree.head.len().min(8)])
                    }),
                    oid: worktree.head.clone(),
                    local_branch,
                    remote_branch: None,
                    pull_request: None,
                },
                // Trust only affects pooling and seeding; with no slot and no seeded paths, neither can happen.
                trust: TrustLevel::Trusted,
                environment: None,
                baseline_ignored: Vec::new(),
                seeded_paths: Vec::new(),
                baseline_seed_files: Vec::new(),
                activated_at: timestamp.clone(),
                last_used_at: timestamp.clone(),
            });
        }
    }
    state.updated_at = timestamp;
    state
}
