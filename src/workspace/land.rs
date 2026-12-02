//! Lands a part: merges it into its feature's workspace, then returns the part and deletes its branch.

use std::path::{Path, PathBuf};

use crate::error::{AcreError, Result, exit};
use crate::git::operations::{
    MergeOutcome, delete_branch_if_expected, ignored_paths_merge_would_overwrite, merge_commit,
};
use crate::git::refs::{count_commits_ahead, ref_exists, resolve_oid};
use crate::git::repository::Repository;
use crate::git::status::{in_progress_operation, read_status};
use crate::model::{AcreConfig, RepositoryState, WorkspaceOwnership, WorkspaceRecord};
use crate::state::repository::LockedRepository;
use crate::util::is_inside;
use crate::workspace::activate::materialize_workspace;
use crate::workspace::assess::{AssessOptions, DoneAssessment, assess_workspace, checked_out_plan};
use crate::workspace::release::{ReturnResult, return_workspace_locked};
use crate::workspace::resolve::{feature_missing, resolve_existing_target};

#[derive(Debug, Clone)]
pub enum LandOutcome {
    Landed(LandResult),
    /// The part's workspace holds something landing would leave behind; nothing changed.
    Refused(Box<DoneAssessment>),
}

#[derive(Debug, Clone)]
pub struct LandResult {
    pub part: String,
    pub feature: String,
    pub feature_path: PathBuf,
    /// The part's tip, which is what was merged.
    pub part_oid: String,
    /// The merge commit, or `None` when the feature already had everything.
    pub merge_oid: Option<String>,
    pub commits: u64,
    pub workspace: PartWorkspace,
    pub branch_deleted: bool,
}

#[derive(Debug, Clone)]
pub enum PartWorkspace {
    /// No worktree had the part checked out.
    None,
    /// Returned like `done`: pooled or removed.
    Returned(Box<ReturnResult>),
    /// Something changed between the assessment and the return; it stays where it is.
    Retained(Box<DoneAssessment>),
    /// The calling shell stands inside it, so it is returned once the shell has moved.
    AfterShellMoves {
        workspace: Box<WorkspaceRecord>,
        assessment: Box<DoneAssessment>,
    },
}

/// The feature `part` belongs to, or an error that says what `part` is instead.
pub fn feature_of_part(state: &RepositoryState, part: &str) -> Result<String> {
    if let Some(feature) = state.feature_of(part) {
        return Ok(feature.branch.clone());
    }
    if let Some(feature) = state.feature(part) {
        return Err(AcreError::new(
            "ACRE_NOT_A_PART",
            format!("{part} is a feature. Land one of its parts instead."),
            exit::USAGE,
        )
        .with_details(serde_json::json!({ "feature": part, "matches": feature.parts })));
    }
    Err(AcreError::new(
        "ACRE_NOT_A_PART",
        format!(
            "{part} is not part of a feature. Parts are created with acre new <branch> --part-of <feature>."
        ),
        exit::USAGE,
    )
    .with_details(serde_json::json!({ "branch": part })))
}

/// Opens `feature` in a workspace when nothing has it checked out, since the merge happens there.
/// A feature whose branch is gone is left for [`land_part`] to report.
pub fn open_feature_workspace(
    config: &AcreConfig,
    repository: &Repository,
    state: &RepositoryState,
    feature: &str,
) -> Result<()> {
    let checked_out = repository
        .worktrees
        .iter()
        .any(|worktree| worktree.branch.as_deref() == Some(feature));
    if checked_out || !ref_exists(&repository.top_level, &format!("refs/heads/{feature}"))? {
        return Ok(());
    }
    let target = resolve_existing_target(repository, state, &format!("branch:{feature}"))?;
    materialize_workspace(config, repository, &target, None)?;
    Ok(())
}

/// The assessment refusing `part` when its workspace holds something landing would leave
/// behind. Run before anything is opened for the landing; [`land_part`] checks again under the
/// lock.
pub fn refused_part(
    config: &AcreConfig,
    repository: &Repository,
    state: &RepositoryState,
    part: &str,
    options: &AssessOptions,
) -> Result<Option<Box<DoneAssessment>>> {
    Ok(match assess_part(config, repository, state, part, options)? {
        PartCheck::Refused(assessment) => Some(assessment),
        PartCheck::Ready(_) => None,
    })
}

enum PartCheck {
    /// The part's workspace and its assessment, or `None` when nothing has it checked out.
    Ready(Option<Box<(WorkspaceRecord, DoneAssessment)>>),
    Refused(Box<DoneAssessment>),
}

/// Uncommitted work in the part would not land, and an agent still holding it may not be done.
fn assess_part(
    config: &AcreConfig,
    repository: &Repository,
    state: &RepositoryState,
    part: &str,
    options: &AssessOptions,
) -> Result<PartCheck> {
    let Some(workspace) = owned_checkout(repository, state, part)?.cloned() else {
        return Ok(PartCheck::Ready(None));
    };
    let plan = checked_out_plan(repository, &workspace, config)?;
    let assessment = assess_workspace(repository, state, &workspace, &plan, config, options)?;
    Ok(if assessment.safe {
        PartCheck::Ready(Some(Box::new((workspace, assessment))))
    } else {
        PartCheck::Refused(Box::new(assessment))
    })
}

/// Merges `part` into its feature, which must already be checked out in an Acre workspace,
/// then returns the part's workspace and deletes its branch.
///
/// Every check that could stop the landing runs before the merge, so a refusal or a conflict
/// leaves both branches as they were. The part stays recorded until its branch is deleted, so
/// a part whose workspace could not be returned yet is finished by landing it again.
pub fn land_part(
    config: &AcreConfig,
    repository: &Repository,
    part: &str,
    options: &AssessOptions,
    shell_directory: &Path,
) -> Result<LandOutcome> {
    let mut locked = LockedRepository::open(config, repository)?;
    let feature = feature_of_part(&locked.state, part)?;
    let top_level = locked.repository.top_level.clone();
    let Some(part_oid) = resolve_oid(&top_level, &format!("refs/heads/{part}"))? else {
        locked.state.forget_branch(part);
        locked.save(config)?;
        return Err(AcreError::new(
            "ACRE_PART_MISSING",
            format!("The part branch {part} no longer exists; Acre has forgotten it."),
            exit::NOT_FOUND,
        ));
    };
    let Some(feature_oid) = resolve_oid(&top_level, &format!("refs/heads/{feature}"))? else {
        // Its parts are ordinary branches now; they keep their commits.
        locked.state.forget_branch(&feature);
        locked.save(config)?;
        return Err(feature_missing(&feature));
    };

    let feature_path = owned_checkout(&locked.repository, &locked.state, &feature)?
        .ok_or_else(|| {
            AcreError::new(
                "ACRE_FEATURE_NOT_OPEN",
                format!(
                    "{feature} is not open in a workspace. Open it with acre {feature}, then land again."
                ),
                exit::CONFLICT,
            )
        })?
        .path
        .clone();
    // An agent or editor that acquired the feature is working there; a shell standing in it is
    // a person, who sees the merge arrive like any other.
    let holders: Vec<String> = locked
        .state
        .workspace_at(&feature_path)
        .map(|workspace| {
            locked
                .state
                .leases
                .iter()
                .filter(|lease| lease.workspace_id == workspace.id && lease.session_id.is_none())
                .map(|lease| lease.holder.clone())
                .collect()
        })
        .unwrap_or_default();
    if !holders.is_empty() {
        return Err(AcreError::new(
            "ACRE_FEATURE_HELD",
            format!(
                "{feature} is held by {}. Release that lease, then land again.",
                holders.join(", ")
            ),
            exit::REFUSED,
        )
        .with_details(serde_json::json!({ "feature": feature, "holders": holders })));
    }
    if read_status(&feature_path)?.dirty || in_progress_operation(&feature_path)?.is_some() {
        return Err(AcreError::new(
            "ACRE_FEATURE_DIRTY",
            format!(
                "{feature} has uncommitted changes or an operation in progress. Commit or finish them in its workspace, then land again."
            ),
            exit::REFUSED,
        )
        .with_details(serde_json::json!({ "feature": feature, "path": feature_path })));
    }

    let overwritten = ignored_paths_merge_would_overwrite(&feature_path, &part_oid)?;
    if !overwritten.is_empty() {
        return Err(overwrites_ignored(part, &feature, &feature_path, overwritten));
    }

    let part_workspace = match assess_part(config, &locked.repository, &locked.state, part, options)? {
        PartCheck::Ready(workspace) => workspace,
        PartCheck::Refused(assessment) => return Ok(LandOutcome::Refused(assessment)),
    };

    let commits = count_commits_ahead(&top_level, &feature_oid, &part_oid)?;
    // Merge the exact commit that was assessed, even if the branch moves meanwhile.
    let merge_oid = match merge_commit(
        &feature_path,
        &feature,
        &part_oid,
        &format!("Land {part} into {feature}"),
    )? {
        MergeOutcome::Merged { oid } => Some(oid),
        MergeOutcome::UpToDate => None,
        MergeOutcome::Conflicted { paths } => return Err(conflict(part, &feature, paths)),
    };
    locked.repository = locked.repository.refreshed()?;

    let (workspace, branch_deleted) = match part_workspace.map(|checked| *checked) {
        Some((workspace, assessment)) if is_inside(&workspace.path, shell_directory) => (
            PartWorkspace::AfterShellMoves {
                workspace: Box::new(workspace),
                assessment: Box::new(assessment),
            },
            false,
        ),
        Some((workspace, _)) => {
            let result = return_workspace_locked(config, &mut locked, &workspace.id, options)?;
            if result.returned {
                let deleted = delete_landed_branch(config, &mut locked, part, &part_oid)?;
                (PartWorkspace::Returned(Box::new(result)), deleted)
            } else {
                (PartWorkspace::Retained(Box::new(result.assessment)), false)
            }
        }
        None => (
            PartWorkspace::None,
            delete_landed_branch(config, &mut locked, part, &part_oid)?,
        ),
    };
    Ok(LandOutcome::Landed(LandResult {
        part: part.to_owned(),
        feature,
        feature_path,
        part_oid,
        merge_oid,
        commits,
        workspace,
        branch_deleted,
    }))
}

/// Finishes a landed part whose workspace was returned after the shell moved out of it.
pub fn finish_landed_part(
    config: &AcreConfig,
    repository: &Repository,
    part: &str,
    part_oid: &str,
) -> Result<bool> {
    let mut locked = LockedRepository::open(config, repository)?;
    delete_landed_branch(config, &mut locked, part, part_oid)
}

/// Deletes the part branch while it still points at the landed commit, and only then forgets
/// the part. A branch that moved keeps its record, so landing it again picks up the new work.
fn delete_landed_branch(
    config: &AcreConfig,
    locked: &mut LockedRepository,
    part: &str,
    part_oid: &str,
) -> Result<bool> {
    let deleted = delete_branch_if_expected(&locked.repository, part, part_oid)?;
    if deleted {
        locked.state.forget_branch(part);
        locked.save(config)?;
    }
    Ok(deleted)
}

/// The Acre workspace that has `branch` checked out. A checkout Acre does not own is an error:
/// landing changes both sides, and Acre never changes worktrees it does not own.
fn owned_checkout<'a>(
    repository: &Repository,
    state: &'a RepositoryState,
    branch: &str,
) -> Result<Option<&'a WorkspaceRecord>> {
    let Some(worktree) = repository
        .worktrees
        .iter()
        .find(|worktree| worktree.branch.as_deref() == Some(branch))
    else {
        return Ok(None);
    };
    match state
        .workspace_at(&worktree.path)
        .filter(|workspace| workspace.ownership == WorkspaceOwnership::Acre && !worktree.is_main)
    {
        Some(workspace) => Ok(Some(workspace)),
        None => Err(AcreError::new(
            "ACRE_CHECKOUT_NOT_OWNED",
            format!(
                "{branch} is checked out at {}, which Acre does not own. Switch that checkout to another branch, then land again.",
                worktree.path.display()
            ),
            exit::REFUSED,
        )
        .with_details(serde_json::json!({ "branch": branch, "path": worktree.path }))),
    }
}

fn overwrites_ignored(part: &str, feature: &str, feature_path: &Path, paths: Vec<String>) -> AcreError {
    AcreError::new(
        "ACRE_LAND_OVERWRITES_IGNORED",
        format!(
            "{part} tracks files that are ignored in {feature}'s workspace, and merging would overwrite them: {}\nMove them out of {}, then land again. Both branches are unchanged.",
            listed(&paths),
            feature_path.display()
        ),
        exit::REFUSED,
    )
    .with_details(serde_json::json!({ "part": part, "feature": feature, "path": feature_path, "paths": paths }))
}

fn listed(paths: &[String]) -> String {
    let listed = paths.iter().take(8).cloned().collect::<Vec<_>>().join(", ");
    match paths.len().saturating_sub(8) {
        0 => listed,
        more => format!("{listed} and {more} more"),
    }
}

fn conflict(part: &str, feature: &str, paths: Vec<String>) -> AcreError {
    let listed = listed(&paths);
    AcreError::new(
        "ACRE_LAND_CONFLICT",
        format!(
            "{part} conflicts with {feature}. Acre aborted the merge; both branches are unchanged.\nConflicting: {listed}\nIn the part's workspace, run git merge {feature}, resolve, commit, then land again."
        ),
        exit::CONFLICT,
    )
    .with_details(serde_json::json!({ "part": part, "feature": feature, "paths": paths }))
}
