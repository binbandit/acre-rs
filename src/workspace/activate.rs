//! Opens a target in a stable workspace, reusing compatible caches and seeding local files.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use crate::environment::clone::{discard_cache_roots, prepare_environment};
use crate::environment::fingerprint::{EnvironmentPlan, build_environment_plan};
use crate::environment::inspect::inspect_environment;
use crate::environment::roots::unknown_ignored_files;
use crate::environment::seed::{clear_seed_files, seed_files_only, snapshot_seed_files};
use crate::error::{AcreError, Result, exit};
use crate::git::operations::{bind_target, delete_branch_if_expected, detach_workspace, reset_workspace};
use crate::git::repository::Repository;
use crate::model::{
    AcreConfig, CloneMode, EnvironmentSnapshot, FeatureRecord, RepositoryState, StoredTarget, TargetKind,
    WorkspaceLease, WorkspaceOwnership, WorkspaceRecord, WorkspaceSlot, WorkspaceStatus,
};
use crate::state::index::remember_repository;
use crate::state::paths::trash_root;
use crate::state::repository::{LockedRepository, save_repository_state};
use crate::util::{canonical_or_absolute, now_iso, random_short};
use crate::workspace::lease::{self, LeaseRequest};
use crate::workspace::pool::{find_environment_source, idle_slot_count, select_slot};
use crate::workspace::resolve::{Lineage, ResolvedTarget, feature_missing};

#[derive(Debug, Clone)]
pub struct MaterializedWorkspace {
    pub repository: Repository,
    pub target: ResolvedTarget,
    pub workspace: WorkspaceRecord,
    pub path: PathBuf,
    pub created: bool,
    pub reused: bool,
    pub elapsed_ms: u128,
    pub lease: Option<WorkspaceLease>,
}

/// Opens `target` in a workspace, taking `lease` on it for the caller when one is asked for.
pub fn materialize_workspace(
    config: &AcreConfig,
    repository: &Repository,
    target: &ResolvedTarget,
    lease: Option<&LeaseRequest>,
) -> Result<MaterializedWorkspace> {
    let started = Instant::now();
    let mut locked = LockedRepository::open(config, repository)?;
    // Rediscovered under the lock; the caller's copy may predate another process's changes.
    let repository = locked.repository.clone();
    // Release discovers leases through this index. Fail before issuing one if it cannot be saved.
    remember_repository(config, &repository)?;
    let state = &mut locked.state;

    // An existing worktree, Acre-owned or not, is opened where it already is.
    if let Some(existing) = &target.existing_worktree {
        if repository
            .worktree_at(&existing.path)
            .is_none_or(|current| !current.exists || current.branch != existing.branch)
        {
            return Err(AcreError::new(
                "ACRE_TARGET_MOVED",
                "The worktree changed while Acre was opening it. Run the command again.",
                exit::CONFLICT,
            ));
        }
        // Reopening a known slot reserves it; other unrecorded worktrees remain external.
        let workspace =
            match state.workspace_at(&existing.path) {
                Some(workspace) => workspace.clone(),
                None => {
                    let mut workspace = external_workspace(&repository, target, &existing.path);
                    if let Some(slot) = state.slots.iter_mut().find(|slot| {
                        canonical_or_absolute(&slot.path) == canonical_or_absolute(&existing.path)
                    }) {
                        workspace.ownership = WorkspaceOwnership::Acre;
                        workspace.slot_id = Some(slot.id.clone());
                        workspace.environment = slot.environment.clone();
                        slot.status = WorkspaceStatus::Active;
                    }
                    state.workspaces.push(workspace.clone());
                    workspace
                }
            };
        let lease = lease.map(|request| lease::acquire(state, &workspace.id, request));
        locked.save(config)?;
        return Ok(materialized(
            &repository,
            target,
            workspace,
            false,
            true,
            started,
            lease,
        ));
    }

    // A workspace already bound to this target is reused rather than duplicated.
    let stored_target = StoredTarget::from(target);
    if let Some(active) = state
        .workspace_for_target(&stored_target)
        // A record whose directory is gone is a broken workspace, not one we can reopen.
        .filter(|active| repository.worktree_at(&active.path).is_some_and(|worktree| {
            worktree.exists && (target.local_branch.is_none() || worktree.branch == target.local_branch)
        }))
        .cloned()
    {
        // A workspace still claims this branch name even though git lost the ref; don't pile a new branch onto it.
        if target.kind == TargetKind::NewBranch {
            return Err(AcreError::new(
                "ACRE_BRANCH_EXISTS",
                format!("{} already exists.", target.display_name),
                exit::CONFLICT,
            )
            .with_details(serde_json::json!({ "branch": target.display_name, "path": active.path })));
        }
        let lease = lease.map(|request| lease::acquire(state, &active.id, request));
        locked.save(config)?;
        return Ok(materialized(
            &repository,
            target,
            active,
            false,
            true,
            started,
            lease,
        ));
    }

    // The plan comes from the target commit's manifests, not from whatever the primary has checked out.
    let plan = build_environment_plan(&repository, &target.oid, config)?;
    let (slot, existing_slot) = select_slot(config, &repository, state, &plan, &target.oid)?;
    // Withdraw the slot before changing files. A crash or failed activation then recovers it
    // as retained, never as an idle slot with an obsolete cache fingerprint.
    state.slots.retain(|candidate| candidate.id != slot.id);
    save_repository_state(config, &repository, state)?;
    let reused = existing_slot
        && slot
            .environment
            .as_ref()
            .is_some_and(|environment| environment.fingerprint == plan.fingerprint);
    if !reused {
        // The slot holds another generation's caches: drop them and reset to the target commit.
        let roots: Vec<String> = slot
            .environment
            .iter()
            .flat_map(|environment| environment.cache_roots.iter())
            .chain(plan.cache_roots.iter())
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if discard_cache_roots(&slot.path, &roots, &trash_root(config, &repository))?.is_some() {
            launch_background("__purge", &repository.common_dir);
        }
        reset_workspace(&slot.path, &target.oid)?;
    }
    let active_path = slot.path.clone();

    // Filled by activate as it copies, so the rollback below knows exactly what to remove.
    let mut seeded_paths = Vec::new();
    let mut created_branch = None;
    let activation = activate(
        config,
        &repository,
        state,
        target,
        lease,
        &plan,
        slot,
        &active_path,
        reused,
        &mut seeded_paths,
        &mut created_branch,
    );
    let (workspace, lease) = match activation {
        Ok(activated) => activated,
        Err(error) => {
            rollback(
                &repository,
                target,
                &active_path,
                &seeded_paths,
                created_branch.as_deref(),
            );
            return Err(error);
        }
    };
    let replenish = config.pool.replenish && idle_slot_count(state) < config.pool.min_slots;
    // Release the lock before spawning: the replenisher needs it.
    drop(locked);
    if replenish {
        launch_background("__replenish", &repository.common_dir);
    }
    Ok(materialized(
        &repository,
        target,
        workspace,
        true,
        reused,
        started,
        lease,
    ))
}

/// Binds the target inside its active path, seeds caches and local files, and records the
/// workspace. Every local file it copies lands in `seeded_paths` so a failure can undo it.
#[allow(clippy::too_many_arguments)]
fn activate(
    config: &AcreConfig,
    repository: &Repository,
    state: &mut RepositoryState,
    target: &ResolvedTarget,
    lease: Option<&LeaseRequest>,
    plan: &EnvironmentPlan,
    mut slot: WorkspaceSlot,
    active_path: &Path,
    reused: bool,
    seeded_paths: &mut Vec<String>,
    created_branch: &mut Option<String>,
) -> Result<(WorkspaceRecord, Option<WorkspaceLease>)> {
    // Bind before seeding: the baseline below reads ignore rules, and those belong to the target commit.
    bind_target(
        repository,
        active_path,
        &StoredTarget::from(target),
        created_branch,
    )?;
    // Seed files always come from the primary checkout, the one copy the user actually maintains.
    let seed_source = repository.primary_path();
    // Three ways to arrive at caches: already in the slot, cloned from a sibling, or none yet.
    let environment = if reused {
        EnvironmentSnapshot {
            source: Some(slot.path.clone()),
            clone_mode: Some(CloneMode::Reuse),
            ..inspect_environment(active_path, plan)?
        }
    } else if let Some(source) = find_environment_source(config, repository, state, plan, active_path) {
        match prepare_environment(&source.path, active_path, plan)
            .ok()
            .filter(|_| source.is_unchanged())
            .and_then(|prepared| prepared.publish(active_path, plan).ok())
        {
            Some(snapshot) => snapshot,
            // A failed clone is not fatal: the workspace opens cold and the user installs as usual.
            None => inspect_environment(active_path, plan)?,
        }
    } else {
        inspect_environment(active_path, plan)?
    };
    seed_files_only(
        seed_source,
        active_path,
        &plan.seed_files,
        target.trust,
        seeded_paths,
    )?;

    // Whatever is ignored now was ours; only additions count against `done` later.
    let baseline_ignored = unknown_ignored_files(active_path, &environment.cache_roots, &plan.output_roots)?;
    // Hash what we copied so `done` can tell an edited .env from an untouched one.
    let baseline_seed_files = snapshot_seed_files(active_path, seeded_paths)?;
    let timestamp = now_iso();
    let workspace = WorkspaceRecord {
        id: random_short(24),
        repository_id: repository.id.clone(),
        path: active_path.to_path_buf(),
        ownership: WorkspaceOwnership::Acre,
        status: WorkspaceStatus::Active,
        slot_id: Some(slot.id.clone()),
        target: StoredTarget::from(target),
        trust: target.trust,
        environment: Some(environment.clone()),
        baseline_ignored,
        seeded_paths: seeded_paths.clone(),
        baseline_seed_files,
        activated_at: timestamp.clone(),
        last_used_at: timestamp.clone(),
    };
    // The directory stays in place; the slot is now active.
    slot.head = Some(target.oid.clone());
    slot.status = WorkspaceStatus::Active;
    slot.environment = Some(environment);
    slot.last_used_at = timestamp.clone();
    state.slots.push(slot);
    let active_key = canonical_or_absolute(active_path);
    state
        .workspaces
        // A stale record for this path (a broken earlier activation) would shadow the new one.
        .retain(|candidate| canonical_or_absolute(&candidate.path) != active_key);
    state.workspaces.push(workspace.clone());
    record_lineage(state, target, &timestamp)?;
    let lease = lease.map(|request| lease::acquire(state, &workspace.id, request));
    // Saved inside the fallible section on purpose: if this fails, the rollback still runs.
    save_repository_state(config, repository, state)?;
    Ok((workspace, lease))
}

/// Records a new feature, or a new part in its feature, in the same save as the workspace, and
/// drops any lineage left over from a deleted branch the new one reuses the name of.
fn record_lineage(state: &mut RepositoryState, target: &ResolvedTarget, timestamp: &str) -> Result<()> {
    let Some(branch) = target.local_branch.as_ref() else {
        return Ok(());
    };
    match &target.lineage {
        // A branch Acre just created is new, whatever a deleted branch of that name once was.
        None if matches!(target.kind, TargetKind::NewBranch | TargetKind::RemoteBranch) => {
            state.forget_branch(branch);
        }
        None => {}
        Some(Lineage::Feature) => {
            // A leftover record for a deleted branch of the same name is not this feature.
            state.forget_branch(branch);
            state.features.push(FeatureRecord {
                branch: branch.clone(),
                start_oid: target.oid.clone(),
                parts: Vec::new(),
                created_at: timestamp.to_owned(),
            });
        }
        Some(Lineage::PartOf(feature)) => {
            state.forget_branch(branch);
            // Checked again under the lock: the feature may have been cleaned up since resolving.
            let record = state
                .features
                .iter_mut()
                .find(|candidate| &candidate.branch == feature)
                .ok_or_else(|| feature_missing(feature))?;
            record.parts.push(branch.clone());
        }
    }
    Ok(())
}

/// Scrubs a half-activated slot and removes any branch created for it.
fn rollback(
    repository: &Repository,
    target: &ResolvedTarget,
    active_path: &Path,
    seeded_paths: &[String],
    created_branch: Option<&str>,
) {
    if active_path.exists() {
        let _ = detach_workspace(active_path);
        if clear_seed_files(active_path, seeded_paths).is_err() {
            return;
        }
    }
    // Only branches we created ourselves, and delete_branch_if_expected still refuses if they moved.
    if let Some(branch) = created_branch {
        let _ = delete_branch_if_expected(repository, branch, &target.oid);
    }
}

fn materialized(
    repository: &Repository,
    target: &ResolvedTarget,
    workspace: WorkspaceRecord,
    created: bool,
    reused: bool,
    started: Instant,
    lease: Option<WorkspaceLease>,
) -> MaterializedWorkspace {
    MaterializedWorkspace {
        repository: repository.clone(),
        target: target.clone(),
        path: workspace.path.clone(),
        workspace,
        created,
        reused,
        elapsed_ms: started.elapsed().as_millis(),
        lease,
    }
}

fn external_workspace(repository: &Repository, target: &ResolvedTarget, path: &Path) -> WorkspaceRecord {
    let timestamp = now_iso();
    WorkspaceRecord {
        id: format!("external-{}", random_short(16)),
        repository_id: repository.id.clone(),
        path: path.to_path_buf(),
        ownership: WorkspaceOwnership::External,
        status: WorkspaceStatus::Active,
        slot_id: None,
        target: StoredTarget::from(target),
        trust: target.trust,
        environment: None,
        baseline_ignored: Vec::new(),
        seeded_paths: Vec::new(),
        baseline_seed_files: Vec::new(),
        activated_at: timestamp.clone(),
        last_used_at: timestamp,
    }
}

/// Runs a hidden pool maintenance command, such as `__replenish`, in a detached background
/// process so the caller returns immediately.
fn launch_background(command: &str, common_dir: &Path) {
    // Best effort: without a path to ourselves the pool stays as it is, and discarded caches
    // wait for `system gc`.
    let Ok(executable) = std::env::current_exe() else {
        return;
    };
    let _ = Command::new(executable)
        .arg(command)
        .arg(common_dir)
        // Anywhere but the caller's directory: a workspace with our process in it can't be returned.
        .current_dir(common_dir)
        // Tells the child to swallow failures: nobody is watching its output.
        .env("ACRE_BACKGROUND", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}
