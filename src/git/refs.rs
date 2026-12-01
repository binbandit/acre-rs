//! Listing and resolving refs.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{AcreError, Result, exit};
use crate::git::runner::{RunOptions, decode_stdout, run_git, run_git_with};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GitRef {
    pub full_name: String,
    pub short_name: String,
    pub oid: String,
    pub kind: GitRefKind,
    pub remote: Option<String>,
    pub upstream: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum GitRefKind {
    Local,
    Remote,
}

impl GitRef {
    /// `origin/feature` for a remote branch, `feature` for a local one.
    pub fn qualified_name(&self) -> String {
        match &self.remote {
            Some(remote) => format!("{remote}/{}", self.short_name),
            None => self.short_name.clone(),
        }
    }
}

pub fn list_refs(cwd: &Path) -> Result<Vec<GitRef>> {
    // NUL-separated so branch names with odd characters survive; the trailing %00 ends each record.
    let format = "%(refname)%00%(objectname)%00%(upstream)%00";
    let result = run_git(
        cwd,
        &[
            "for-each-ref",
            &format!("--format={format}"),
            "refs/heads",
            "refs/remotes",
        ],
    )?;
    let remotes = list_remotes(cwd)?;
    Ok(parse_refs_with_remotes(
        &result.stdout,
        &remotes.iter().map(String::as_str).collect::<Vec<_>>(),
    ))
}

pub fn list_remotes(cwd: &Path) -> Result<Vec<String>> {
    let result = run_git(cwd, &["remote"])?;
    Ok(String::from_utf8_lossy(&result.stdout)
        .lines()
        .map(ToOwned::to_owned)
        .collect())
}

/// Parses `for-each-ref` output: NUL-separated name, object id, and upstream per ref, with a
/// newline between refs that lands at the start of the next name.
fn parse_refs_with_remotes(buffer: &[u8], remotes: &[&str]) -> Vec<GitRef> {
    let values: Vec<String> = buffer
        .split(|byte| *byte == 0)
        .map(|value| String::from_utf8_lossy(value).into_owned())
        .collect();
    values
        .as_chunks::<3>()
        .0
        .iter()
        .filter_map(|record| {
            let full_name = record[0].trim_start_matches(['\r', '\n']);
            let oid = record[1].as_str();
            let upstream = record[2].trim_end_matches(['\r', '\n']);
            if full_name.is_empty() || oid.is_empty() {
                return None;
            }
            if let Some(short_name) = full_name.strip_prefix("refs/heads/") {
                return Some(GitRef {
                    full_name: full_name.to_owned(),
                    short_name: short_name.to_owned(),
                    oid: oid.to_owned(),
                    kind: GitRefKind::Local,
                    remote: None,
                    // Shortened to `origin/main`, which is how the picker and completion present it.
                    upstream: (!upstream.is_empty()).then(|| {
                        upstream
                            .strip_prefix("refs/remotes/")
                            .unwrap_or(upstream)
                            .to_owned()
                    }),
                });
            }
            let qualified = full_name.strip_prefix("refs/remotes/")?;
            // Remote names can contain slashes. Prefer the longest configured prefix.
            let (remote, short_name) = remotes
                .iter()
                .filter_map(|remote| {
                    qualified
                        .strip_prefix(&format!("{remote}/"))
                        .map(|branch| (*remote, branch))
                })
                .max_by_key(|(remote, _)| remote.len())
                .or_else(|| qualified.split_once('/'))?;
            // origin/HEAD is a pointer, not a branch anyone opens.
            if short_name == "HEAD" {
                return None;
            }
            Some(GitRef {
                full_name: full_name.to_owned(),
                short_name: short_name.to_owned(),
                oid: oid.to_owned(),
                kind: GitRefKind::Remote,
                remote: Some(remote.to_owned()),
                upstream: None,
            })
        })
        .collect()
}

pub fn validate_branch_name(cwd: &Path, branch: &str) -> Result<bool> {
    let result = run_git_with(
        cwd,
        &["check-ref-format", "--branch", branch],
        RunOptions {
            // 1 means invalid, 128 means git itself objected; both are just "no".
            accepted_statuses: &[0, 1, 128],
            ..RunOptions::default()
        },
    )?;
    // `--branch` expands shorthands like `@{-1}` to another branch's name; only a literal name is valid.
    Ok(result.status == 0 && decode_stdout(&result) == branch)
}

pub fn resolve_oid(cwd: &Path, reference: &str) -> Result<Option<String>> {
    let result = run_git_with(
        cwd,
        // ^{commit} peels tags, so a tag name resolves to something we can check out detached.
        &["rev-parse", "--verify", &format!("{reference}^{{commit}}")],
        RunOptions {
            accepted_statuses: &[0, 128],
            ..RunOptions::default()
        },
    )?;
    Ok((result.status == 0).then(|| decode_stdout(&result)))
}

/// Checks one fully qualified ref without enumerating refs or applying revision-name shorthand.
pub fn ref_exists(cwd: &Path, reference: &str) -> Result<bool> {
    let result = run_git_with(
        cwd,
        &["show-ref", "--verify", "--quiet", "--", reference],
        RunOptions {
            accepted_statuses: &[0, 1],
            ..RunOptions::default()
        },
    )?;
    Ok(result.status == 0)
}

pub fn is_ancestor(cwd: &Path, head: &str, base: &str) -> Result<bool> {
    let result = run_git_with(
        cwd,
        &["merge-base", "--is-ancestor", head, base],
        RunOptions {
            accepted_statuses: &[0, 1],
            ..RunOptions::default()
        },
    )?;
    Ok(result.status == 0)
}

/// How many commits `head` has that `base` does not.
pub fn count_commits_ahead(cwd: &Path, base: &str, head: &str) -> Result<u64> {
    let result = run_git(cwd, &["rev-list", "--count", &format!("{base}..{head}")])?;
    decode_stdout(&result).parse().map_err(|_| {
        AcreError::new(
            "ACRE_GIT_FAILED",
            "git rev-list returned an unreadable count.",
            exit::GIT,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_local_and_remote_refs() {
        let input =
            b"refs/heads/main\0abc\0refs/remotes/origin/main\0\nrefs/remotes/origin/feature/x\0def\0\0";
        let refs = parse_refs_with_remotes(input, &["origin"]);
        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0].short_name, "main");
        assert_eq!(refs[1].remote.as_deref(), Some("origin"));
        assert_eq!(refs[1].short_name, "feature/x");
    }
}
