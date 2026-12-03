//! Bare `acre` and `acre <target>`: pick or resolve a target and open it.

use std::collections::BTreeSet;
use std::ffi::OsString;

use crate::cli::CommandContext;
use crate::commands::opened::navigate_to_materialized;
use crate::error::{AcreError, Result, exit};
use crate::git::refs::{GitRef, GitRefKind, list_refs};
use crate::git::repository::{Repository, discover_repository};
use crate::git::runner::run_passthrough;
use crate::model::{RepositoryState, WorkspaceStatus};
use crate::shell::navigation::navigate_direct;
use crate::state::config::load_config;
use crate::state::repository::load_repository_state;
use crate::state::shell::read_shell_state;
use crate::ui::output::Renderer;
use crate::ui::picker::{PickerResult, PickerRow, pick};
use crate::util::canonical_or_absolute;
use crate::workspace::activate::materialize_workspace;
use crate::workspace::lease::{LeaseRequest, release_workspace_lease};
use crate::workspace::resolve::resolve_existing_target;

pub fn run(context: &CommandContext, selector: Option<&str>, child_argv: &[OsString]) -> Result<i32> {
    if context.global.json && !child_argv.is_empty() {
        return Err(AcreError::new(
            "ACRE_JSON_CHILD_COMMAND",
            "Run child commands without --json so their terminal output can pass through unchanged.",
            exit::USAGE,
        ));
    }
    let config = load_config()?;
    if selector == Some("-") {
        if !child_argv.is_empty() {
            return Err(AcreError::new(
                "ACRE_INVALID_PREVIOUS_COMMAND",
                "Acre cannot run a command through the previous-location shortcut.",
                exit::USAGE,
            ));
        }
        let session_id = context.shell.session_id.as_deref().ok_or_else(|| {
            AcreError::new(
                "ACRE_NO_SHELL_HISTORY",
                "This shell has no Acre navigation history.",
                exit::NOT_FOUND,
            )
        })?;
        let previous = read_shell_state(&config, session_id)?
            .and_then(|state| state.previous_directory)
            .filter(|path| path.exists())
            .ok_or_else(|| {
                AcreError::new(
                    "ACRE_NO_PREVIOUS_LOCATION",
                    "The previous Acre location is no longer available.",
                    exit::NOT_FOUND,
                )
            })?;
        if context.global.json {
            Renderer::new(context).json(
                &serde_json::json!({"ok": true, "action": "previous", "path": previous, "navigated": false}),
            );
            return Ok(exit::SUCCESS);
        }
        let repository = discover_repository(&previous).ok();
        // Workspace directories are named by slot id, so the branch there is the better name.
        let label = repository
            .as_ref()
            .and_then(|repository| repository.current_worktree.as_ref())
            .and_then(|worktree| worktree.branch.clone())
            .or_else(|| {
                previous
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| "previous location".to_owned());
        navigate_direct(context, &config, &previous, repository.as_ref(), &label)?;
        return Ok(exit::SUCCESS);
    }

    let repository = discover_repository(&context.cwd)?;
    let state = load_repository_state(&config, &repository)?;
    let selector = match selector {
        Some(selector) => selector.to_owned(),
        None => {
            // No terminal to draw the picker on; ask for an explicit target instead of hanging.
            if !context.interactive {
                return Err(AcreError::new(
                    "ACRE_TARGET_REQUIRED",
                    "Specify a branch, remote branch, or pull request target.",
                    exit::USAGE,
                ));
            }
            let rows = picker_rows(&repository, &state)?;
            match pick(&Renderer::new(context), &repository.name, &rows)? {
                PickerResult::Selected(value) => value,
                PickerResult::Cancelled => return Ok(exit::SUCCESS),
                PickerResult::Interrupted => return Ok(exit::INTERRUPTED),
            }
        }
    };
    let target = resolve_existing_target(&repository, &state, &selector)?;
    // A shell keeps its lease until it leaves; a one-off command releases it when it exits.
    let lease = if child_argv.is_empty() {
        (!context.global.json)
            .then(|| LeaseRequest::for_shell(&context.shell))
            .flatten()
    } else {
        Some(LeaseRequest {
            holder: format!("command:{}", std::process::id()),
            pid: Some(std::process::id()),
            session_id: None,
        })
    };
    let materialized = materialize_workspace(&config, &repository, &target, lease.as_ref())?;

    if !child_argv.is_empty() {
        let executable = child_argv[0].to_string_lossy().into_owned();
        // Run first, release after: the lease keeps `done` from pulling the directory out mid-command.
        let status = run_passthrough(&executable, &child_argv[1..], &materialized.path);
        if let Some(lease) = &materialized.lease {
            let _ = release_workspace_lease(&config, &materialized.repository, &lease.id);
        }
        return status;
    }
    navigate_to_materialized(context, &config, &materialized)?;
    Ok(exit::SUCCESS)
}

fn picker_rows(repository: &Repository, state: &RepositoryState) -> Result<Vec<PickerRow<String>>> {
    let mut rows = Vec::new();
    let mut used = BTreeSet::new();
    for worktree in &repository.worktrees {
        // Idle pool slots are infrastructure, not work; picking one would pull it out of the pool.
        let pooled = state.slots.iter().any(|slot| {
            slot.status == WorkspaceStatus::Idle
                && canonical_or_absolute(&slot.path) == canonical_or_absolute(&worktree.path)
        });
        // So is a bare repository directory: there is nothing checked out to open.
        if worktree.bare || (pooled && state.workspace_at(&worktree.path).is_none()) {
            continue;
        }
        let label = worktree
            .branch
            .clone()
            .or_else(|| {
                state
                    .workspace_at(&worktree.path)
                    .map(|workspace| workspace.target.display_name.clone())
            })
            .unwrap_or_else(|| format!("detached {}", &worktree.head[..worktree.head.len().min(8)]));
        // Remember which branches already have a worktree so the branch list below doesn't repeat them.
        if let Some(branch) = &worktree.branch {
            used.insert(branch.clone());
        }
        let here = repository
            .current_worktree
            .as_ref()
            .is_some_and(|current| current.path == worktree.path);
        let kind = if here { "here · worktree" } else { "worktree" };
        rows.push(PickerRow {
            label: label.clone(),
            detail: Some(with_lineage(state, worktree.branch.as_deref(), kind)),
            searchable: format!("{} {}", label, worktree.path.display()),
            value: worktree
                .branch
                .clone()
                .unwrap_or_else(|| worktree.path.display().to_string()),
        });
    }
    let refs = list_refs(&repository.top_level)?;
    for reference in refs
        .iter()
        .filter(|reference| reference.kind == GitRefKind::Local && !used.contains(&reference.short_name))
    {
        let detail = with_lineage(state, Some(&reference.short_name), "local branch");
        rows.push(ref_row(reference, &reference.short_name, &detail, None));
    }
    // A remote branch that also exists locally is already listed; showing it twice just confuses.
    let local_names = refs
        .iter()
        .filter(|reference| reference.kind == GitRefKind::Local)
        .map(|reference| reference.short_name.as_str())
        .collect::<BTreeSet<_>>();
    for reference in refs
        .iter()
        .filter(|reference| {
            reference.kind == GitRefKind::Remote && !local_names.contains(reference.short_name.as_str())
        })
        // A huge remote would otherwise make the picker crawl.
        .take(1_000)
    {
        let remote = reference.remote.as_deref().unwrap_or("remote");
        rows.push(ref_row(
            reference,
            &reference.short_name,
            &format!("{remote} · remote branch"),
            Some(reference.qualified_name()),
        ));
    }
    Ok(rows)
}

/// `kind`, plus where the branch sits in a feature: the feature itself, or one of its parts.
fn with_lineage(state: &RepositoryState, branch: Option<&str>, kind: &str) -> String {
    let Some(branch) = branch else {
        return kind.to_owned();
    };
    if let Some(feature) = state.feature(branch) {
        return match feature.parts.len() {
            0 => format!("{kind} · feature"),
            1 => format!("{kind} · feature · 1 part"),
            count => format!("{kind} · feature · {count} parts"),
        };
    }
    match state.feature_of(branch) {
        Some(feature) => format!("{kind} · part of {}", feature.branch),
        None => kind.to_owned(),
    }
}

fn ref_row(reference: &GitRef, label: &str, detail: &str, value: Option<String>) -> PickerRow<String> {
    PickerRow {
        label: label.to_owned(),
        detail: Some(detail.to_owned()),
        searchable: format!("{label} {}", reference.full_name),
        value: value.unwrap_or_else(|| label.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::FeatureRecord;

    #[test]
    fn picker_rows_show_where_a_branch_sits_in_a_feature() {
        let mut state: RepositoryState = serde_json::from_value(serde_json::json!({
            "schemaVersion": 1,
            "repositoryId": "id",
            "repositoryCommonDir": "/repo/.git",
            "repositoryName": "repo",
            "updatedAt": "2026-01-01T00:00:00Z",
        }))
        .unwrap();
        state.features.push(FeatureRecord {
            branch: "big".to_owned(),
            start_oid: "abc".to_owned(),
            parts: vec!["big-api".to_owned(), "big-ui".to_owned()],
            created_at: "2026-01-01T00:00:00Z".to_owned(),
        });
        assert_eq!(
            with_lineage(&state, Some("big"), "worktree"),
            "worktree · feature · 2 parts"
        );
        assert_eq!(
            with_lineage(&state, Some("big-ui"), "local branch"),
            "local branch · part of big"
        );
        assert_eq!(with_lineage(&state, Some("main"), "worktree"), "worktree");
        assert_eq!(with_lineage(&state, None, "worktree"), "worktree");
    }
}
