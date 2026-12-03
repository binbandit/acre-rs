//! Features and their parts through the real CLI: create, land, conflicts, cleanup, and recovery.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::{Fixture, branch_exists, git, isolate_git};
use serde_json::Value;

fn create(f: &Fixture, args: &[&str]) -> PathBuf {
    let mut command = vec!["--json", "new"];
    command.extend_from_slice(args);
    command.push("--stay");
    let created = f.json(&command);
    assert_eq!(created["ok"], true, "{created}");
    PathBuf::from(created["path"].as_str().expect("workspace path"))
}

fn commit(path: &Path, file: &str, contents: &str) {
    fs::write(path.join(file), contents).unwrap();
    git(path, &["add", file]);
    git(path, &["commit", "-qm", &format!("write {file}")]);
}

fn git_output(cwd: &Path, args: &[&str]) -> String {
    let output = isolate_git(Command::new("git").current_dir(cwd).args(args))
        .output()
        .expect("run git");
    assert!(output.status.success(), "git {args:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn features(f: &Fixture) -> Value {
    let inspected = f.json(&["--json", "system", "inspect"]);
    inspected["state"]["features"].clone()
}

fn land(f: &Fixture, part: &str) -> (Option<i32>, Value) {
    let output = f.acre(&["--json", "land", part]).output().unwrap();
    (
        output.status.code(),
        serde_json::from_slice(&output.stdout).unwrap(),
    )
}

#[test]
fn a_feature_collects_two_parts_into_one_branch_ready_for_a_single_pull_request() {
    let f = Fixture::new();
    let feature = create(&f, &["big", "--feature"]);
    let api = create(&f, &["big-api", "--part-of", "big"]);
    let ui = create(&f, &["big-ui", "--part-of", "big"]);
    assert_eq!(features(&f)[0]["parts"], serde_json::json!(["big-api", "big-ui"]));

    // Parts start from the feature's tip, not from main.
    commit(&feature, "plan.md", "the plan\n");
    let later = create(&f, &["big-docs", "--part-of", "big"]);
    assert!(later.join("plan.md").exists());
    assert_eq!(f.json(&["--json", "done", later.to_str().unwrap()])["ok"], true);

    commit(&api, "api.txt", "api\n");
    commit(&api, "api-tests.txt", "tests\n");
    commit(&ui, "ui.txt", "ui\n");

    let (code, landed) = land(&f, "big-api");
    assert_eq!(code, Some(0), "{landed}");
    assert_eq!(landed["feature"], "big", "{landed}");
    assert_eq!(landed["commits"], 2, "{landed}");
    assert_eq!(landed["workspace"], "returned", "{landed}");
    assert_eq!(landed["branchDeleted"], true, "{landed}");
    assert!(!branch_exists(&f.repo, "big-api"));
    assert!(
        feature.join("api.txt").exists(),
        "the feature workspace has the part's files"
    );

    let (code, landed) = land(&f, "big-ui");
    assert_eq!(code, Some(0), "{landed}");
    assert!(!branch_exists(&f.repo, "big-ui"));

    // big-docs had nothing of its own: landing it just finishes it.
    let (code, landed) = land(&f, "big-docs");
    assert_eq!(code, Some(0), "{landed}");
    assert_eq!(landed["mergeOid"], Value::Null, "{landed}");
    assert_eq!(landed["workspace"], "none", "{landed}");
    assert!(!branch_exists(&f.repo, "big-docs"));
    assert_eq!(features(&f)[0]["parts"], serde_json::json!([]));

    // One branch, based on main, holding every part as its own merge commit.
    let changed = git_output(&f.repo, &["diff", "--name-only", "main...big"]);
    assert_eq!(
        changed.lines().collect::<Vec<_>>(),
        ["api-tests.txt", "api.txt", "plan.md", "ui.txt"]
    );
    git(&f.repo, &["merge-base", "--is-ancestor", "main", "big"]);
    let merges = git_output(&f.repo, &["log", "--merges", "--format=%s", "main..big"]);
    assert_eq!(
        merges.lines().collect::<Vec<_>>(),
        ["Land big-ui into big", "Land big-api into big"]
    );
    assert_eq!(git_output(&feature, &["status", "--porcelain"]), "");

    // Cleanup leaves the unmerged feature and its workspace alone.
    let cleaned = f.json(&["--json", "clean", "--yes"]);
    assert_eq!(cleaned["ok"], true, "{cleaned}");
    assert!(branch_exists(&f.repo, "big"));
    assert!(feature.join(".git").exists());
}

#[test]
fn a_conflicting_part_is_refused_whole_and_lands_once_resolved_in_the_part() {
    let f = Fixture::new();
    let feature = create(&f, &["big", "--feature"]);
    let first = create(&f, &["first", "--part-of", "big"]);
    let second = create(&f, &["second", "--part-of", "big"]);
    commit(&first, "shared.txt", "first\n");
    commit(&second, "shared.txt", "second\n");
    assert_eq!(land(&f, "first").0, Some(0));
    let feature_head = git_output(&feature, &["rev-parse", "HEAD"]);

    let (code, refused) = land(&f, "second");
    assert_eq!(code, Some(5), "{refused}");
    assert_eq!(refused["error"]["code"], "ACRE_LAND_CONFLICT", "{refused}");
    assert_eq!(
        refused["error"]["details"]["paths"],
        serde_json::json!(["shared.txt"])
    );
    // Nothing half merged: same head, clean tree, the part still waiting in its workspace.
    assert_eq!(git_output(&feature, &["rev-parse", "HEAD"]), feature_head);
    assert_eq!(git_output(&feature, &["status", "--porcelain"]), "");
    assert!(second.join(".git").exists());
    assert_eq!(features(&f)[0]["parts"], serde_json::json!(["second"]));

    // Resolve where the work is, as the error says, then land again.
    let merge = isolate_git(
        Command::new("git")
            .current_dir(&second)
            .args(["merge", "-q", "big"]),
    )
    .output()
    .unwrap();
    assert!(!merge.status.success(), "the fixture must conflict");
    commit(&second, "shared.txt", "first\nsecond\n");
    let (code, landed) = land(&f, "second");
    assert_eq!(code, Some(0), "{landed}");
    assert_eq!(
        fs::read_to_string(feature.join("shared.txt")).unwrap(),
        "first\nsecond\n"
    );
}

#[test]
fn landing_refuses_unfinished_work_and_things_that_are_not_parts() {
    let f = Fixture::new();
    let feature = create(&f, &["big", "--feature"]);
    let part = create(&f, &["part", "--part-of", "big"]);
    commit(&part, "done.txt", "done\n");
    let feature_head = git_output(&feature, &["rev-parse", "HEAD"]);

    // Uncommitted work in the part would be left behind.
    fs::write(part.join("unsaved.txt"), "not committed").unwrap();
    let output = f.acre(&["--json", "land", "part"]).output().unwrap();
    assert_eq!(output.status.code(), Some(6));
    assert_eq!(git_output(&feature, &["rev-parse", "HEAD"]), feature_head);
    fs::remove_file(part.join("unsaved.txt")).unwrap();

    // An agent still holding the part may not be finished.
    let acquired = f.json(&["--json", "acquire", "part", "--holder", "agent:part"]);
    let output = f.acre(&["--json", "land", "part"]).output().unwrap();
    assert_eq!(output.status.code(), Some(6));
    let lease = acquired["lease_id"].as_str().unwrap();
    assert_eq!(
        f.json(&["--json", "release", "--lease-id", lease, "--keep-active"])["ok"],
        true
    );

    // Uncommitted work in the feature would be merged over.
    fs::write(feature.join("draft.txt"), "draft").unwrap();
    let (code, refused) = land(&f, "part");
    assert_eq!(code, Some(6), "{refused}");
    assert_eq!(refused["error"]["code"], "ACRE_FEATURE_DIRTY");
    fs::remove_file(feature.join("draft.txt")).unwrap();

    let (code, refused) = land(&f, "big");
    assert_eq!(code, Some(2), "{refused}");
    assert_eq!(refused["error"]["code"], "ACRE_NOT_A_PART");
    assert_eq!(
        refused["error"]["details"]["matches"],
        serde_json::json!(["part"])
    );
    let (_, refused) = land(&f, "main");
    assert_eq!(refused["error"]["code"], "ACRE_NOT_A_PART");

    // From inside the part with no target, the current branch is the one landed.
    let output = f
        .acre(&["-C", part.to_str().unwrap(), "--json", "land"])
        .output()
        .unwrap();
    let landed: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(landed["part"], "part", "{landed}");
    assert!(feature.join("done.txt").exists());
}

#[test]
fn new_parts_need_an_open_feature_and_no_other_base() {
    let f = Fixture::new();
    let created = f.json(&["--json", "new", "loose", "--part-of", "main", "--stay"]);
    assert_eq!(created["error"]["code"], "ACRE_NOT_A_FEATURE", "{created}");
    assert!(!branch_exists(&f.repo, "loose"));

    create(&f, &["big", "--feature"]);
    for args in [
        ["--json", "new", "x", "--part-of", "big", "--from", "main"],
        ["--json", "new", "x", "--part-of", "big", "--feature", "--stay"],
    ] {
        let output = f.acre(&args).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
    }
    let output = f
        .acre(&["--json", "acquire", "big", "--holder", "agent", "--feature"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));

    // Agents create parts through the machine API.
    let acquired = f.json(&[
        "--json",
        "acquire",
        "agent-part",
        "--new",
        "--part-of",
        "big",
        "--holder",
        "agent:one",
    ]);
    assert_eq!(acquired["ok"], true, "{acquired}");
    assert_eq!(features(&f)[0]["parts"], serde_json::json!(["agent-part"]));
}

#[test]
fn cleanup_keeps_a_feature_until_its_own_work_is_merged_and_every_part_landed() {
    let f = Fixture::new();
    let feature = create(&f, &["big", "--feature"]);
    // Fresh from main, the feature is trivially "merged"; it must survive anyway.
    let report = f.json(&["--json", "clean", "--yes"]);
    assert!(branch_exists(&f.repo, "big"), "{report}");
    assert!(
        report["report"]["skipped"]
            .to_string()
            .contains("no commits of its own")
    );

    commit(&feature, "feature.txt", "work\n");
    let part = create(&f, &["part", "--part-of", "big"]);
    commit(&part, "part.txt", "part\n");
    git(&f.repo, &["merge", "-q", "--ff-only", "big"]);
    let report = f.json(&["--json", "clean", "--yes"]);
    assert!(branch_exists(&f.repo, "big"), "{report}");
    assert!(
        report["report"]["skipped"]
            .to_string()
            .contains("unlanded parts: part")
    );

    assert_eq!(land(&f, "part").0, Some(0));
    git(&f.repo, &["merge", "-q", "--ff-only", "big"]);
    let report = f.json(&["--json", "clean", "--yes"]);
    assert!(!branch_exists(&f.repo, "big"), "{report}");
    assert_eq!(features(&f), Value::Null, "a cleaned feature is forgotten");
}

#[test]
fn landing_reopens_a_returned_feature_and_forgets_a_deleted_one() {
    let f = Fixture::new();
    let feature = create(&f, &["big", "--feature"]);
    let part = create(&f, &["part", "--part-of", "big"]);
    commit(&part, "part.txt", "part\n");
    assert_eq!(f.json(&["--json", "done", feature.to_str().unwrap()])["ok"], true);
    let (code, landed) = land(&f, "part");
    assert_eq!(code, Some(0), "{landed}");
    let reopened = PathBuf::from(landed["featurePath"].as_str().unwrap());
    assert!(reopened.join("part.txt").exists());

    // Deleting the feature branch leaves its parts as ordinary branches.
    let orphan = create(&f, &["orphan", "--part-of", "big"]);
    commit(&orphan, "orphan.txt", "orphan\n");
    assert_eq!(
        f.json(&["--json", "done", reopened.to_str().unwrap()])["ok"],
        true
    );
    git(&f.repo, &["branch", "-D", "big"]);
    let (code, refused) = land(&f, "orphan");
    assert_eq!(code, Some(4), "{refused}");
    assert_eq!(refused["error"]["code"], "ACRE_FEATURE_MISSING");
    assert_eq!(features(&f), Value::Null);
    assert!(branch_exists(&f.repo, "orphan"));
}

/// The NUL-separated fields of a directive file: version, action, path, token.
fn directive_fields(path: &Path) -> Vec<String> {
    fs::read(path)
        .expect("directive file")
        .split(|byte| *byte == 0)
        .filter(|field| !field.is_empty())
        .map(|field| String::from_utf8_lossy(field).into_owned())
        .collect()
}

#[test]
fn landing_from_inside_the_part_moves_the_shell_to_the_feature_then_returns_the_part() {
    let f = Fixture::new();
    let feature = create(&f, &["big", "--feature"]);
    let part = create(&f, &["part", "--part-of", "big"]);
    commit(&part, "part.txt", "part\n");

    let (mut land, directive) = f.acre_in_shell(&["land"], "shell-land", &part);
    let output = land.output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(194),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("Landed part into big"));
    let fields = directive_fields(&directive);
    assert_eq!(fields[1], "resume-after-cd");
    assert_eq!(
        fs::canonicalize(&fields[2]).unwrap(),
        fs::canonicalize(&feature).unwrap()
    );
    assert!(feature.join("part.txt").exists(), "merged before the shell moves");
    assert!(
        branch_exists(&f.repo, "part"),
        "still checked out until the shell has left"
    );

    let (mut resume, _) = f.acre_in_shell(&["__resume", &fields[3]], "shell-land", &feature);
    let output = resume.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Branch part deleted"), "{stdout}");
    assert!(!stdout.contains("Branch and commits preserved"), "{stdout}");
    assert!(!branch_exists(&f.repo, "part"));
}

#[test]
fn a_merge_git_cannot_commit_is_aborted_and_changes_nothing() {
    let f = Fixture::new();
    let feature = create(&f, &["big", "--feature"]);
    let part = create(&f, &["part", "--part-of", "big"]);
    commit(&part, "part.txt", "part\n");
    let feature_head = git_output(&feature, &["rev-parse", "HEAD"]);
    // No identity and no guessing one: Git stops the merge before it can commit.
    git(&f.repo, &["config", "user.useConfigOnly", "true"]);
    git(&f.repo, &["config", "--unset", "user.email"]);

    let (code, refused) = land(&f, "part");
    assert_eq!(code, Some(7), "{refused}");
    assert_eq!(refused["error"]["code"], "ACRE_GIT_FAILED", "{refused}");
    assert_eq!(git_output(&feature, &["rev-parse", "HEAD"]), feature_head);
    assert_eq!(git_output(&feature, &["status", "--porcelain"]), "");
    assert!(!feature.join("part.txt").exists());
    assert_eq!(features(&f)[0]["parts"], serde_json::json!(["part"]));
}

#[test]
fn landing_guards_the_feature_and_its_parts() {
    let f = Fixture::new();
    let feature = create(&f, &["big", "--feature"]);
    commit(&feature, "feature.txt", "feature\n");
    // A tag named like the feature must not become a part's base.
    git(&f.repo, &["tag", "big", "main"]);
    let part = create(&f, &["part", "--part-of", "big"]);
    assert!(
        part.join("feature.txt").exists(),
        "parts start from the feature branch"
    );

    // A fresh part is an ancestor of the feature; cleanup still leaves it to landing.
    let report = f.json(&["--json", "clean", "--yes"]);
    assert!(branch_exists(&f.repo, "part"), "{report}");
    assert!(
        report["report"]["skipped"]
            .to_string()
            .contains("unlanded part of big")
    );

    // An agent holding the feature is working there.
    let held = f.json(&["--json", "acquire", "big", "--holder", "agent:feature"]);
    commit(&part, "part.txt", "part\n");
    let (code, refused) = land(&f, "part");
    assert_eq!(code, Some(6), "{refused}");
    assert_eq!(refused["error"]["code"], "ACRE_FEATURE_HELD", "{refused}");
    let lease = held["lease_id"].as_str().unwrap();
    // The last lease going returns the clean feature workspace to the pool.
    let released = f.json(&["--json", "release", "--lease-id", lease]);
    assert_eq!(released["pooled"], true, "{released}");

    // With the feature returned, a refused part does not open a feature workspace for nothing.
    fs::write(part.join("unsaved.txt"), "unsaved").unwrap();
    let output = f.acre(&["--json", "land", "part"]).output().unwrap();
    assert_eq!(output.status.code(), Some(6));
    let worktrees = git_output(&f.repo, &["worktree", "list", "--porcelain"]);
    assert!(
        !worktrees.lines().any(|line| line == "branch refs/heads/big"),
        "{worktrees}"
    );
}

#[test]
fn landing_refuses_to_overwrite_an_ignored_file_the_part_starts_tracking() {
    let f = Fixture::new();
    fs::write(f.repo.join(".gitignore"), "node_modules\nlocal.env\n").unwrap();
    git(&f.repo, &["commit", "-qam", "ignore local.env"]);
    let feature = create(&f, &["big", "--feature"]);
    let part = create(&f, &["part", "--part-of", "big"]);
    fs::write(feature.join("local.env"), "SECRET=mine\n").unwrap();
    fs::create_dir(feature.join("node_modules")).unwrap();
    fs::write(feature.join("node_modules/cache"), "built\n").unwrap();
    fs::write(part.join("local.env"), "SECRET=template\n").unwrap();
    fs::create_dir(part.join("node_modules")).unwrap();
    fs::write(part.join("node_modules/cache"), "vendored\n").unwrap();
    git(&part, &["add", "-f", "local.env", "node_modules/cache"]);
    git(&part, &["commit", "-qm", "track local.env and a vendored file"]);
    let feature_head = git_output(&feature, &["rev-parse", "HEAD"]);

    let (code, refused) = land(&f, "part");
    assert_eq!(code, Some(6), "{refused}");
    assert_eq!(
        refused["error"]["code"], "ACRE_LAND_OVERWRITES_IGNORED",
        "{refused}"
    );
    assert_eq!(
        refused["error"]["details"]["paths"],
        serde_json::json!(["local.env", "node_modules/cache"])
    );
    assert_eq!(
        fs::read_to_string(feature.join("local.env")).unwrap(),
        "SECRET=mine\n"
    );
    assert_eq!(git_output(&feature, &["rev-parse", "HEAD"]), feature_head);
    assert!(branch_exists(&f.repo, "part"));
    assert!(part.join(".git").exists());

    // Moved out of the way, the part lands.
    fs::remove_file(feature.join("local.env")).unwrap();
    fs::remove_dir_all(feature.join("node_modules")).unwrap();
    let (code, landed) = land(&f, "part");
    assert_eq!(code, Some(0), "{landed}");
    assert_eq!(
        fs::read_to_string(feature.join("local.env")).unwrap(),
        "SECRET=template\n"
    );
}

/// Lands `part`, expecting a refusal that names `paths` and leaves everything as it was.
fn assert_refused_for_ignored(f: &Fixture, feature: &Path, part: &str, paths: &[&str]) {
    let feature_head = git_output(feature, &["rev-parse", "HEAD"]);
    let (code, refused) = land(f, part);
    assert_eq!(code, Some(6), "{refused}");
    assert_eq!(
        refused["error"]["code"], "ACRE_LAND_OVERWRITES_IGNORED",
        "{refused}"
    );
    assert_eq!(refused["error"]["details"]["paths"], serde_json::json!(paths));
    assert_eq!(git_output(feature, &["rev-parse", "HEAD"]), feature_head);
    assert!(branch_exists(&f.repo, part));
}

#[test]
fn landing_refuses_to_delete_ignored_files_in_a_directory_the_part_replaces_with_a_file() {
    let f = Fixture::new();
    fs::write(f.repo.join(".gitignore"), "local.secret\n").unwrap();
    fs::create_dir(f.repo.join("dir")).unwrap();
    fs::write(f.repo.join("dir/base"), "base\n").unwrap();
    git(&f.repo, &["add", "-A"]);
    git(&f.repo, &["commit", "-qm", "track dir/base"]);
    let feature = create(&f, &["big", "--feature"]);
    let part = create(&f, &["part", "--part-of", "big"]);
    fs::write(feature.join("dir/local.secret"), "mine\n").unwrap();
    git(&part, &["rm", "-q", "dir/base"]);
    commit(&part, "dir", "now a file\n");

    assert_refused_for_ignored(&f, &feature, "part", &["dir/local.secret"]);
    assert_eq!(
        fs::read_to_string(feature.join("dir/local.secret")).unwrap(),
        "mine\n"
    );

    fs::remove_file(feature.join("dir/local.secret")).unwrap();
    let (code, landed) = land(&f, "part");
    assert_eq!(code, Some(0), "{landed}");
    assert_eq!(fs::read_to_string(feature.join("dir")).unwrap(), "now a file\n");
}

#[test]
fn landing_refuses_to_overwrite_an_ignored_file_where_directory_renames_move_the_part() {
    // Git reports a conflict by default, and moves the file outright with directoryRenames=true.
    for directory_renames in [None, Some("true")] {
        let f = Fixture::new();
        fs::write(f.repo.join(".gitignore"), "extra\n").unwrap();
        fs::create_dir(f.repo.join("old")).unwrap();
        fs::write(f.repo.join("old/a"), "a\n").unwrap();
        fs::write(f.repo.join("old/b"), "b\n").unwrap();
        git(&f.repo, &["add", "-A"]);
        git(&f.repo, &["commit", "-qm", "add old"]);
        let feature = create(&f, &["big", "--feature"]);
        let part = create(&f, &["part", "--part-of", "big"]);
        git(&feature, &["mv", "old", "new"]);
        git(&feature, &["commit", "-qm", "rename old to new"]);
        fs::write(part.join("old/extra"), "the part's\n").unwrap();
        git(&part, &["add", "-f", "old/extra"]);
        git(&part, &["commit", "-qm", "add old/extra"]);
        fs::write(feature.join("new/extra"), "mine\n").unwrap();
        if let Some(value) = directory_renames {
            git(&f.repo, &["config", "merge.directoryRenames", value]);
        }

        assert_refused_for_ignored(&f, &feature, "part", &["new/extra"]);
        assert_eq!(
            fs::read_to_string(feature.join("new/extra")).unwrap(),
            "mine\n",
            "{directory_renames:?}"
        );
    }
}

#[test]
fn landing_commits_the_merge_even_when_the_feature_asks_git_not_to() {
    for options in ["--no-commit", "--squash"] {
        let f = Fixture::new();
        let feature = create(&f, &["big", "--feature"]);
        let part = create(&f, &["part", "--part-of", "big"]);
        commit(&part, "part.txt", "part\n");
        let part_oid = git_output(&part, &["rev-parse", "HEAD"]);
        git(&f.repo, &["config", "branch.big.mergeOptions", options]);

        let (code, landed) = land(&f, "part");
        assert_eq!(code, Some(0), "{options}: {landed}");
        assert_ne!(landed["mergeOid"], Value::Null, "{options}: {landed}");
        assert_eq!(landed["branchDeleted"], true, "{options}: {landed}");
        // The part's commit is in the feature's history, not only in its index.
        git(&feature, &["merge-base", "--is-ancestor", &part_oid, "HEAD"]);
        assert_eq!(git_output(&feature, &["status", "--porcelain"]), "", "{options}");
        let git_dir = git_output(&feature, &["rev-parse", "--absolute-git-dir"]);
        assert!(!Path::new(&git_dir).join("MERGE_HEAD").exists(), "{options}");
    }
}

#[test]
fn a_plain_branch_reusing_a_deleted_parts_name_is_not_that_part() {
    let f = Fixture::new();
    let feature = create(&f, &["big", "--feature"]);
    let part = create(&f, &["part", "--part-of", "big"]);
    assert_eq!(f.json(&["--json", "done", part.to_str().unwrap()])["ok"], true);
    git(&f.repo, &["branch", "-D", "part"]);

    let unrelated = create(&f, &["part"]);
    commit(&unrelated, "unrelated.txt", "unrelated\n");
    assert_eq!(features(&f)[0]["parts"], serde_json::json!([]));

    let (code, refused) = land(&f, "part");
    assert_eq!(code, Some(2), "{refused}");
    assert_eq!(refused["error"]["code"], "ACRE_NOT_A_PART", "{refused}");
    assert!(branch_exists(&f.repo, "part"));
    assert!(!feature.join("unrelated.txt").exists());
}
