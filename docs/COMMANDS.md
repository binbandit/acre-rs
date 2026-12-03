# Command reference

## Global options

```text
-C, --directory <path>  run as though started in another directory
--json                  emit one stable JSON document
--no-color              disable ANSI colours
--plain                 no colour, ASCII symbols; names and paths print verbatim
--verbose               retain underlying diagnostics in errors
-V, --version           print version
```

JSON mode returns configuration results and argument errors as JSON documents. The previous-location shortcut reports its destination without moving the shell. Finishing the current workspace in JSON mode requires invoking `done` from another directory; the private shell-resume protocol is reserved for shell navigation. Use `config set` instead of the interactive `config edit` in JSON mode. Generated shell scripts are returned in a JSON `script` field when requested with `--json`. Child commands require omitting `--json` because they own their terminal output.

## `acre [target] [-- command...]`

With no target, open the interactive existing-target picker.

Target forms:

```text
feature/refunds
origin/alex/refund-fix
pr:1842
https://github.com/acme/repo/pull/1842
/path/to/an/existing/worktree
-
```

`-` means the previous exact path for the current shell and cannot be combined with a child command.

Anything after a literal `--` is executed in the materialised target. Extra positional arguments without `--` are rejected.

## `acre new <branch>`

```text
--from <ref>          explicit base; `.` means the current HEAD
--fresh               fetch exact remote base before creation
--feature             make the branch a feature that parts start from and land into
--part-of <feature>   start a part from the feature's tip (no --from or --fresh)
--stay                do not navigate the current shell
```

Fails when the local branch already exists. Never pushes. `--part-of` fails unless the named branch was created with `--feature` and still exists.

## `acre land [part]`

Merges a part into its feature, then finishes the part. Defaults to the branch checked out in the current worktree.

```text
1. the part must have been created with --part-of and its feature branch must exist
2. the feature is opened in a workspace if nothing has it checked out
3. the part's workspace must pass the same assessment as done (checked before anything is opened)
4. the feature's workspace must be clean, with no operation in progress and no acquire lease
   and no ignored file at a path the part tracks
5. git merge --no-ff --commit of the part's assessed commit, message "Land <part> into <feature>",
   ignoring the feature's branch.<name>.mergeOptions
6. the part's workspace is returned and its branch deleted if it still points at that commit
```

A shell standing in the feature does not block landing; a lease taken with `acquire` does. The part stays recorded until its branch is deleted: if its workspace cannot be returned right after the merge, running `acre land` again finishes it without a second merge.

Both checkouts must be Acre workspaces; a part or feature checked out in the primary or an external worktree is refused. A part with nothing new finishes without a merge commit. A conflict aborts the merge and exits 5 with the conflicting paths in `details.paths`; merge the feature into the part, resolve and commit there, then land again. A part that starts tracking a path the feature's workspace has as an ignored file, such as a local `.env`, is refused with `ACRE_LAND_OVERWRITES_IGNORED` and those paths, because the merge would overwrite the file; move it out of the way, then land again. Run from inside the part with shell integration, the shell moves to the same subdirectory of the feature (or its root) before the part is returned. In JSON mode, run it from outside the part.

JSON output contains `part`, `feature`, `featurePath`, `partOid`, `mergeOid` (null when nothing was merged), `commits`, `workspace` (`returned`, `retained`, or `none`), `pooled`, `reasons` for a retained workspace, and `branchDeleted`.

## `acre done [target]`

Defaults to the current worktree. The repository primary worktree is permanent. External worktrees are left untouched.

For an Acre-owned workspace, safe return requires:

```text
clean Git status
no operation in progress
no changed seed files
no new unknown ignored data
no other leases
no detectable process use
unlocked and registered worktree
```

The branch and commits are preserved. Build output such as `.next` is not unknown data: a pooled workspace has it removed and keeps its caches. See [build output](ENVIRONMENTS.md#build-output).

## `acre clean`

```text
--base <branch>  check merges against an existing local or remote branch
--dry-run        preview only (the default)
-y, --yes        apply cleanup
```

Run from the primary checkout. The preview lists proposed actions and reasons for retained entries. `--yes` rechecks eligibility and applies cleanup without a prompt; `--dry-run` and `--yes` cannot be combined.

Cleanup returns safely merged Acre-owned workspaces to the warm pool, removes missing Acre-owned worktree registrations and records, and deletes merged local branches, including branches already returned with `done`. It preserves the primary checkout, default and selected base branches, current workspace, external worktrees, and branches attached to retained workspaces. Dirty files, changed seeds, unknown ignored files, leases, locks, detached commits, and process use receive the same protections as `done`. A Git operation in any worktree blocks branch deletion.

An unlanded part is always kept: landing finishes it. A feature is kept, with its workspace, while it has unlanded parts or its tip is still where it started; a fresh feature is otherwise trivially merged into its base. After that it is cleaned like any other branch. Records of features and parts whose branches were deleted outside Acre are dropped when cleanup is applied.

Merge detection requires commit ancestry. Squash merges, rebased equivalents, and closed but unmerged pull requests are retained. The base defaults to the locally recorded remote default branch, then the local default branch. Nothing is fetched or changed on a remote; run `git fetch --prune` first to refresh remote knowledge and remove obsolete remote-tracking refs. `--base main` explicitly checks against local main.

JSON output contains `ok` and a `report` with `base`, `baseOid`, `dryRun`, `candidates`, `cleaned`, and `skipped`. Entries contain an action (`return-workspace`, `remove-stale-reference`, or `delete-branch`), description, optional path and branch, and a reason when skipped. A successful run may retain unsafe entries; consult `skipped` for details.

## `acre setup`

```text
--shell <bash|zsh|fish|powershell>
-y, --yes
```

Creates config if absent and idempotently installs or upgrades a marked shell block.

Bash setup installs integration into `.bashrc` and the active login profile (`.bash_profile`, `.bash_login`, or `.profile`); the login block only runs under bash outside POSIX mode, so `sh` and `dash` can still read `.profile`. Zsh setup honors `ZDOTDIR`. PowerShell setup writes `$PROFILE.CurrentUserCurrentHost`: `Documents/PowerShell` on Windows, `~/.config/powershell` elsewhere. Re-loading integration preserves the current shell session, while child shells receive their own session identities.

## Machine commands

Hidden from normal root help:

```text
acre --json acquire <target> --holder <label> [--pid <pid>]
acre --json acquire <branch> --new --holder <label> [--from <ref>] [--fresh] [--feature | --part-of <feature>]
acre --json release --lease-id <id> [--keep-active]
```

## System commands

```text
acre system warm [--slots <count>]
acre system inspect
acre system doctor
acre system repair
acre system gc
```

`doctor` exits non-zero only for failures (Git missing, unreadable configuration or state, broken records). An empty warm pool or running outside a repository is reported as a warning.

## Configuration commands

```text
acre config show
acre config path
acre config init [--force]
acre config set <dotted-key> <json-or-string>
acre config edit
acre config repo-init [--force]
```

Unknown configuration keys and duplicate paths are rejected rather than ignored. `config set root` always takes its value as a literal path. `config edit` runs `$VISUAL`, or `$EDITOR` when that is unset or empty, through the shell like Git does.

## Reserved names and explicit target types

The words `new`, `done`, `clean`, `land`, `setup`, `system`, and `config` are command names. A branch with one of those exact names remains addressable with an explicit type:

```bash
acre branch:done
acre remote:origin/new
acre worktree:/absolute/path/to/worktree
```

Git branch names cannot contain `:`, so typed target prefixes are unambiguous.
