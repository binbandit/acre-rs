//! `acre land [part]`: merge a finished part into its feature, then return the part's workspace.

use std::path::{Path, PathBuf};

use crate::cli::CommandContext;
use crate::commands::done::{ShellMove, assess_options, render_unsafe, return_after_shell_moves};
use crate::error::{AcreError, Result, exit};
use crate::git::repository::{Repository, discover_repository};
use crate::model::RepositoryState;
use crate::state::config::load_config;
use crate::state::repository::load_repository_state;
use crate::ui::output::Renderer;
use crate::util::{canonical_or_absolute, is_inside};
use crate::workspace::land::{
    LandOutcome, LandResult, PartWorkspace, feature_of_part, land_part, open_feature_workspace, refused_part,
};
use crate::workspace::resolve::resolve_existing_target;

pub fn run(context: &CommandContext, selector: Option<&str>) -> Result<i32> {
    let config = load_config()?;
    let repository = discover_repository(&context.cwd)?;
    let state = load_repository_state(&config, &repository)?;
    let part = part_branch(&repository, &state, selector)?;
    let feature = feature_of_part(&state, &part)?;

    // Landing from inside the part moves the shell to the feature before the part is returned.
    // Refuse up front when that cannot happen, rather than after the merge.
    let shell_directory = std::env::current_dir()?;
    let shell_inside = checkout_of(&repository, &part).is_some_and(|path| is_inside(path, &shell_directory));
    if shell_inside && context.global.json {
        return Err(AcreError::new(
            "ACRE_SHELL_MOVE_REQUIRED",
            "Run land from outside the part's workspace in JSON mode.",
            exit::REFUSED,
        ));
    }
    if shell_inside && !context.shell.active {
        return Err(AcreError::new(
            "ACRE_SHELL_INTEGRATION_REQUIRED",
            "Acre cannot return the part containing this shell until shell integration is installed.",
            exit::ENVIRONMENT,
        )
        .with_details(serde_json::json!({ "hint": "acre setup" })));
    }

    let options = assess_options(context, context.shell.session_id.clone());
    // Refuse an unfinished part before opening anything for it.
    if let Some(assessment) = refused_part(&config, &repository, &state, &part, &options)? {
        render_unsafe(context, &assessment);
        return Ok(exit::REFUSED);
    }
    open_feature_workspace(&config, &repository, &state, &feature)?;

    let result = match land_part(&config, &repository, &part, &options, &shell_directory)? {
        LandOutcome::Refused(assessment) => {
            render_unsafe(context, &assessment);
            return Ok(exit::REFUSED);
        }
        LandOutcome::Landed(result) => result,
    };
    render_landed(context, &result);
    let PartWorkspace::AfterShellMoves {
        workspace,
        assessment,
    } = &result.workspace
    else {
        return Ok(exit::SUCCESS);
    };
    let destination = destination_in_feature(&workspace.path, &result.feature_path, &shell_directory);
    return_after_shell_moves(
        context,
        &config,
        &repository,
        workspace,
        assessment,
        ShellMove {
            from: &shell_directory,
            to: &destination,
        },
        Some(result.part.clone()),
    )
}

/// The branch to land: the one named, or the one checked out where the command runs.
fn part_branch(repository: &Repository, state: &RepositoryState, selector: Option<&str>) -> Result<String> {
    let branch = match selector {
        Some(selector) => resolve_existing_target(repository, state, selector)?.local_branch,
        None => repository
            .current_worktree
            .as_ref()
            .and_then(|worktree| worktree.branch.clone()),
    };
    branch.ok_or_else(|| {
        AcreError::new(
            "ACRE_PART_REQUIRED",
            "Name the part to land, or run land from the part's workspace.",
            exit::USAGE,
        )
    })
}

fn checkout_of<'a>(repository: &'a Repository, branch: &str) -> Option<&'a Path> {
    repository
        .worktrees
        .iter()
        .find(|worktree| worktree.branch.as_deref() == Some(branch))
        .map(|worktree| worktree.path.as_path())
}

/// The same subdirectory of the feature when it exists there, like any other navigation.
fn destination_in_feature(part_path: &Path, feature_path: &Path, shell_directory: &Path) -> PathBuf {
    // Compared canonically: the shell reports resolved paths, stored paths may go through symlinks.
    canonical_or_absolute(shell_directory)
        .strip_prefix(canonical_or_absolute(part_path))
        .ok()
        .filter(|relative| !relative.as_os_str().is_empty())
        .map(|relative| feature_path.join(relative))
        .filter(|candidate| candidate.is_dir())
        .unwrap_or_else(|| feature_path.to_path_buf())
}

fn render_landed(context: &CommandContext, result: &LandResult) {
    let renderer = Renderer::new(context);
    if context.global.json {
        let (workspace, pooled) = match &result.workspace {
            PartWorkspace::None => ("none", false),
            PartWorkspace::Returned(returned) => ("returned", returned.pooled),
            PartWorkspace::Retained(_) => ("retained", false),
            PartWorkspace::AfterShellMoves { .. } => ("pending", false),
        };
        let reasons = match &result.workspace {
            PartWorkspace::Retained(assessment) => assessment.reasons.clone(),
            _ => Vec::new(),
        };
        renderer.json(&serde_json::json!({
            "ok": true,
            "action": "land",
            "part": result.part,
            "feature": result.feature,
            "featurePath": result.feature_path,
            "partOid": result.part_oid,
            "mergeOid": result.merge_oid,
            "commits": result.commits,
            "workspace": workspace,
            "pooled": pooled,
            "reasons": reasons,
            "branchDeleted": result.branch_deleted,
        }));
        return;
    }
    renderer.line(format!(
        "<bold><green>Landed</green></bold> <blue>{}</blue> into <blue>{}</blue>",
        renderer.value(&result.part),
        renderer.value(&result.feature)
    ));
    let commits = match result.commits {
        1 => "1 commit".to_owned(),
        count => format!("{count} commits"),
    };
    renderer.line(match &result.merge_oid {
        Some(oid) => format!(
            "<dim>{commits} · merge {}</dim>",
            renderer.value(&oid[..oid.len().min(8)])
        ),
        None => "<dim>already in the feature; nothing to merge</dim>".to_owned(),
    });
    renderer.line("");
    match &result.workspace {
        PartWorkspace::None => {}
        PartWorkspace::Returned(returned) => renderer.line(if returned.pooled {
            "<dim>Warm workspace returned to the pool</dim>"
        } else {
            "<dim>Workspace directory removed</dim>"
        }),
        PartWorkspace::Retained(assessment) => {
            renderer.line(format!(
                "<yellow>Workspace kept: {}</yellow>",
                renderer.value(assessment.reasons.join("; "))
            ));
            renderer.line(format!(
                "<dim>Its commits are in the feature. Run acre land {} again when it is free.</dim>",
                renderer.value(&result.part)
            ));
        }
        // The resumed return reports the workspace and the branch once the shell has moved.
        PartWorkspace::AfterShellMoves { .. } => {}
    }
    if result.branch_deleted {
        renderer.line(format!(
            "<dim>Branch {} deleted; its commits are in the feature</dim>",
            renderer.value(&result.part)
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lands_in_the_same_subdirectory_of_the_feature_when_it_exists() {
        let temp = tempfile::TempDir::new().unwrap();
        let part = temp.path().join("part");
        let feature = temp.path().join("feature");
        std::fs::create_dir_all(part.join("src/api")).unwrap();
        std::fs::create_dir_all(feature.join("src")).unwrap();
        assert_eq!(
            destination_in_feature(&part, &feature, &part.join("src")),
            feature.join("src")
        );
        assert_eq!(
            destination_in_feature(&part, &feature, &part.join("src/api")),
            feature
        );
        assert_eq!(destination_in_feature(&part, &feature, &part), feature);
    }
}
