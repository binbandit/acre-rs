//! The Git mutations Acre performs: worktree lifecycle, branch binding, fetches.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::time::Duration;

use crate::error::{AcreError, Result, exit};
use crate::git::refs::{GitRef, is_ancestor};
use crate::git::repository::Repository;
use crate::git::runner::{ProcessResult, RunOptions, decode_stdout, run_git_with};
use crate::git::status::in_progress_operation;
use crate::model::{StoredTarget, TargetKind};
use crate::util::ensure_directory;

// Generous: worktree add on a big repo rewrites the index; fetch gets its own longer limit.
const GIT_TIMEOUT: Duration = Duration::from_secs(120);

pub fn create_detached_worktree(repository: &Repository, target_path: &Path, reference: &str) -> Result<()> {
    if let Some(parent) = target_path.parent() {
        ensure_directory(parent)?;
    }
    if target_path.exists() {
        return Err(path_exists(target_path));
    }
    let path = target_path.display().to_string();
    git(
        &repository.top_level,
        &["worktree", "add", "--detach", &path, reference],
    )?;
    Ok(())
}

pub fn bind_target(
    repository: &Repository,
    workspace_path: &Path,
    target: &StoredTarget,
    created_branch: &mut Option<String>,
) -> Result<()> {
    match target.kind {
        TargetKind::NewBranch => {
            let branch = required(target.local_branch.as_deref(), "New branch")?;
            git(workspace_path, &["switch", "--create", branch, &target.oid])?;
            *created_branch = Some(branch.to_owned());
        }
        TargetKind::LocalBranch => {
            let branch = required(target.local_branch.as_deref(), "Local branch")?;
            git(workspace_path, &["switch", branch])?;
        }
        TargetKind::RemoteBranch => {
            let branch = required(target.local_branch.as_deref(), "Remote branch")?;
            // Create the local branch at the remote's commit, then track it, like `git switch -c --track`.
            let remote_branch = required(target.remote_branch.as_deref(), "Remote branch")?;
            git(workspace_path, &["switch", "--create", branch, &target.oid])?;
            *created_branch = Some(branch.to_owned());
            git(
                workspace_path,
                &["branch", "--set-upstream-to", remote_branch, branch],
            )?;
        }
        // PR heads are checked out detached: there is no local branch to own, and none gets created.
        TargetKind::PullRequest => {
            git(workspace_path, &["switch", "--detach", &target.oid])?;
        }
        TargetKind::Worktree => {
            return Err(AcreError::new(
                "ACRE_TARGET_INVALID",
                "An existing worktree does not need to be bound.",
                exit::INTERNAL,
            ));
        }
    }
    // The ref may have moved between resolving and switching; refuse rather than open the wrong commit.
    verify_bound_head(repository, workspace_path, target)
}

pub fn restore_stored_target(workspace_path: &Path, target: &StoredTarget) -> Result<()> {
    match target.local_branch.as_deref() {
        Some(branch) => git(workspace_path, &["switch", branch])?,
        None => git(workspace_path, &["switch", "--detach", &target.oid])?,
    };
    Ok(())
}

pub fn detach_workspace(workspace_path: &Path) -> Result<()> {
    git(workspace_path, &["switch", "--detach"])?;
    Ok(())
}

pub fn reset_workspace(workspace_path: &Path, oid: &str) -> Result<()> {
    // Tracked files only; ignored caches are cleared separately, by name.
    git(workspace_path, &["reset", "--hard", oid])?;
    git(workspace_path, &["switch", "--detach", oid])?;
    Ok(())
}

pub fn remove_worktree(repository: &Repository, target_path: &Path, force: bool) -> Result<()> {
    let path = target_path.display().to_string();
    let mut args = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.push(&path);
    git(&repository.top_level, &args)?;
    Ok(())
}

pub fn fetch_ref(
    repository: &Repository,
    remote: &str,
    source: &str,
    destination: Option<&str>,
) -> Result<()> {
    let refspec = match destination {
        // Forced: a PR head or default branch may have been rewritten since we last fetched.
        Some(destination) => format!("+{source}:{destination}"),
        None => source.to_owned(),
    };
    run_git_with(
        &repository.top_level,
        &["fetch", "--no-tags", remote, &refspec],
        RunOptions {
            timeout: Some(Duration::from_secs(180)),
            ..RunOptions::default()
        },
    )?;
    Ok(())
}

/// Deletes a branch only while it still points at `expected_oid`; returns whether it did.
pub fn delete_branch_if_expected(repository: &Repository, branch: &str, expected_oid: &str) -> Result<bool> {
    let result = run_git_with(
        &repository.top_level,
        // update-ref with the old value is atomic: it refuses if anyone moved the branch meanwhile.
        &["update-ref", "-d", &format!("refs/heads/{branch}"), expected_oid],
        RunOptions {
            timeout: Some(GIT_TIMEOUT),
            accepted_statuses: &[0, 1, 128],
            ..RunOptions::default()
        },
    )?;
    Ok(result.status == 0)
}

/// The caller proved ancestry and checked worktree use under the repository lock. Verify
/// both refs atomically so a concurrent commit or base rewrite cannot invalidate that proof.
pub fn delete_merged_branch(repository: &Repository, branch: &GitRef, base: &GitRef) -> Result<()> {
    let input = format!(
        "start\noption no-deref\nverify {} {}\ndelete {} {}\nprepare\ncommit\n",
        base.full_name, base.oid, branch.full_name, branch.oid
    );
    run_git_with(
        &repository.top_level,
        &["update-ref", "--stdin"],
        RunOptions {
            stdin: Some(input.into_bytes()),
            timeout: Some(GIT_TIMEOUT),
            ..RunOptions::default()
        },
    )?;
    Ok(())
}

/// What merging a part into the branch checked out in a worktree did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeOutcome {
    /// A merge commit now holds the part.
    Merged { oid: String },
    /// Everything in the part was already there; nothing changed.
    UpToDate,
    /// The merge stopped on these paths and was aborted, leaving the worktree as it was.
    Conflicted { paths: Vec<String> },
}

/// Merges `oid` into `branch`, checked out at `worktree`, as one merge commit, so each part
/// stays visible and revertible in the feature's history. The caller has proved the worktree
/// clean. A conflict, or a merge Git stopped short of committing, is undone before returning;
/// nothing is left half merged.
pub fn merge_commit(worktree: &Path, branch: &str, oid: &str, message: &str) -> Result<MergeOutcome> {
    let before = head_oid(worktree)?;
    // `branch.<name>.mergeOptions` could add --no-commit or --squash and leave the part only in
    // the index. Clearing it, then asking for a commit outright, keeps the user's options out.
    let ignore_merge_options = format!("branch.{branch}.mergeOptions=");
    let result = run_git_with(
        worktree,
        &[
            "-c",
            &ignore_merge_options,
            "merge",
            "--no-ff",
            "--commit",
            "--no-squash",
            "--no-edit",
            "--quiet",
            // Honoured by the recursive strategy only; ignored_paths_merge_would_overwrite
            // covers ort, Git's default.
            "--no-overwrite-ignore",
            "-m",
            message,
            oid,
        ],
        RunOptions {
            timeout: Some(GIT_TIMEOUT),
            // Failures are sorted out below: a conflict, a refusal, a failed strategy (2), or a
            // commit that could not be made.
            accepted_statuses: &[0, 1, 2, 128],
            ..RunOptions::default()
        },
    )?;
    if result.status == 0 {
        let after = head_oid(worktree)?;
        // Success means a commit that holds the part. Anything else would let the caller delete
        // the part branch while its work sits only in an index.
        let pending = in_progress_operation(worktree)?.is_some();
        if !pending && is_ancestor(worktree, oid, &after)? {
            return Ok(if after == before {
                MergeOutcome::UpToDate
            } else {
                MergeOutcome::Merged { oid: after }
            });
        }
        if after == before {
            undo_merge(worktree, pending)?;
            return Err(merge_failed("Git did not commit the merge."));
        }
        return Err(AcreError::new(
            "ACRE_GIT_FAILED",
            format!(
                "git merge made a commit that does not hold the part; check {} before landing again.",
                worktree.display()
            ),
            exit::GIT,
        ));
    }
    let stderr = String::from_utf8_lossy(&result.stderr).trim().to_owned();
    if in_progress_operation(worktree)?.as_deref() != Some("merge") {
        // Git refused before touching anything, such as an untracked file in the way.
        return Err(merge_failed(&stderr));
    }
    let conflicted = git(worktree, &["diff", "--name-only", "--diff-filter=U", "-z"])?;
    let paths = split_nul(&conflicted.stdout);
    undo_merge(worktree, true)?;
    // Stopped without conflicts, such as a missing committer identity: aborted, but not a conflict.
    if paths.is_empty() {
        return Err(merge_failed(&stderr));
    }
    Ok(MergeOutcome::Conflicted { paths })
}

/// Untracked files in `worktree` that merging `oid` would overwrite or delete. The caller has
/// proved the worktree clean, so each one is ignored, such as a local `.env`. Git's default
/// strategy, ort, does not honour `--no-overwrite-ignore` and would lose them without a word.
pub fn ignored_paths_merge_would_overwrite(worktree: &Path, oid: &str) -> Result<Vec<String>> {
    // The tree the merge would leave, worked out by the same machinery and rename settings as
    // `git merge`, so a file moved by directory rename detection is where the merge would put it.
    // A conflicted merge writes the same paths into the worktree before Acre aborts it.
    let merged = run_git_with(
        worktree,
        &["merge-tree", "--write-tree", "HEAD", oid],
        RunOptions {
            timeout: Some(GIT_TIMEOUT),
            // 1 is a conflicted merge, which still writes a tree.
            accepted_statuses: &[0, 1],
            ..RunOptions::default()
        },
    )?;
    let stdout = decode_stdout(&merged);
    let tree = stdout.lines().next().unwrap_or_default();
    // Every path the merge writes that HEAD does not track is in the result but not in HEAD.
    let added = git(
        worktree,
        &[
            "diff",
            "--name-only",
            "--no-renames",
            "--diff-filter=A",
            "-z",
            "HEAD",
            tree,
        ],
    )?;
    let mut present = BTreeSet::new();
    let mut replaced_directories = Vec::new();
    for path in split_nul(&added.stdout) {
        // A file where the merge needs a directory is in the way too.
        for (index, _) in path.match_indices('/') {
            let parent = &path[..index];
            if fs::symlink_metadata(worktree.join(parent)).is_ok_and(|metadata| !metadata.is_dir()) {
                present.insert(parent.to_owned());
            }
        }
        match fs::symlink_metadata(worktree.join(&path)) {
            // Replacing a directory with a file deletes everything left in it.
            Ok(metadata) if metadata.is_dir() => replaced_directories.push(path),
            Ok(_) => {
                present.insert(path);
            }
            Err(_) => {}
        }
    }
    if !present.is_empty() {
        // A file HEAD tracks where the merge needs a directory is an ordinary merge, which Git
        // handles or reports as a conflict.
        let mut args = vec!["--literal-pathspecs", "ls-files", "-z", "--"];
        args.extend(present.iter().map(String::as_str));
        for tracked in split_nul(&git(worktree, &args)?.stdout) {
            present.remove(&tracked);
        }
    }
    if !replaced_directories.is_empty() {
        // HEAD's files in there are part of the merge; only what it does not track is lost.
        let mut args = vec!["--literal-pathspecs", "ls-files", "--others", "-z", "--"];
        args.extend(replaced_directories.iter().map(String::as_str));
        present.extend(split_nul(&git(worktree, &args)?.stdout));
    }
    Ok(present.into_iter().collect())
}

/// Puts a stopped merge back to HEAD. The caller proved the worktree clean before merging, so
/// nothing of the user's is lost.
fn undo_merge(worktree: &Path, in_progress: bool) -> Result<()> {
    // A squash leaves no MERGE_HEAD for --abort to find; reset --merge undoes it the same way.
    let args: &[&str] = if in_progress {
        &["merge", "--abort"]
    } else {
        &["reset", "--merge"]
    };
    git(worktree, args).map_err(|error| {
        AcreError::new(
            "ACRE_MERGE_ABORT_FAILED",
            format!(
                "The merge stopped and Acre could not abort it; finish or abort it in {}: {}",
                worktree.display(),
                error.message
            ),
            exit::GIT,
        )
    })?;
    Ok(())
}

fn merge_failed(stderr: &str) -> AcreError {
    AcreError::new(
        "ACRE_GIT_FAILED",
        format!("git merge did not complete, and nothing was changed: {stderr}"),
        exit::GIT,
    )
}

fn head_oid(worktree: &Path) -> Result<String> {
    Ok(decode_stdout(&git(worktree, &["rev-parse", "HEAD"])?))
}

fn split_nul(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|byte| *byte == 0)
        .filter(|value| !value.is_empty())
        .map(|value| String::from_utf8_lossy(value).into_owned())
        .collect()
}

fn git(cwd: &Path, args: &[&str]) -> Result<ProcessResult> {
    run_git_with(
        cwd,
        args,
        RunOptions {
            timeout: Some(GIT_TIMEOUT),
            ..RunOptions::default()
        },
    )
}

fn required<'a>(value: Option<&'a str>, kind: &str) -> Result<&'a str> {
    value.ok_or_else(|| {
        AcreError::new(
            "ACRE_TARGET_INVALID",
            format!("{kind} target is incomplete."),
            exit::INTERNAL,
        )
    })
}

fn path_exists(path: &Path) -> AcreError {
    AcreError::new(
        "ACRE_PATH_EXISTS",
        format!("The workspace path already exists: {}", path.display()),
        exit::CONFLICT,
    )
}

fn verify_bound_head(repository: &Repository, workspace_path: &Path, target: &StoredTarget) -> Result<()> {
    let actual = decode_stdout(&run_git_with(
        workspace_path,
        &["rev-parse", "HEAD"],
        RunOptions {
            timeout: Some(Duration::from_secs(30)),
            ..RunOptions::default()
        },
    )?);
    if actual == target.oid {
        return Ok(());
    }
    Err(AcreError::new(
        "ACRE_TARGET_MOVED",
        format!(
            "{} changed while Acre was opening it. Acre left the target untouched; run the command again.",
            target.display_name
        ),
        exit::CONFLICT,
    )
    .with_details(serde_json::json!({
        "repository": repository.name,
        "target": target.display_name,
        "expectedOid": target.oid,
        "actualOid": actual,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_nul_separated_paths() {
        assert_eq!(split_nul(b"a.txt\0dir/b c.txt\0"), ["a.txt", "dir/b c.txt"]);
        assert!(split_nul(b"").is_empty());
    }
}
