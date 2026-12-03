# Changelog

## Unreleased

- Added features and parts: `acre new <branch> --feature` creates a long-lived feature branch, `--part-of <feature>` starts a part from its tip, and `acre land` merges a finished part back as one merge commit, then returns its workspace and deletes its branch.
- Landing refuses unfinished parts, dirty or agent-held features, checkouts Acre does not own, and parts that would overwrite ignored files in the feature, and aborts conflicts without changing either branch.
- `acre clean` keeps unlanded parts, and keeps a feature while it has unlanded parts or no commits of its own.
- The picker and `acre system inspect` show features and their parts. `acquire --new` accepts `--feature` and `--part-of`.

## 0.3.0

- Rebuilt Acre as a Rust warm-workspace runtime.
- Added exact worktree, local branch, remote branch, and pull-request targets.
- Added reusable detached slots and environment generations.
- Added trusted seed-file handling and fork boundaries.
- Added leases, process evidence, conservative `done`, recovery, and machine acquire/release.
- Added Bash, Zsh, Fish, and PowerShell integration.
