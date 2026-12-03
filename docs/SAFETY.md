# Safety model

Acre's safety promise is narrower and stronger than a generic `--force` flag.

## Ownership

Only worktrees beneath Acre's configured repository `workspaces/` and `slots/` roots can be Acre-owned. Existing worktrees discovered elsewhere are external and are never moved, reset, detached, removed, or recycled.

## Branch preservation and explicit cleanup

`acre done` detaches a branch from a directory but never deletes the branch ref. Commits remain reachable through the branch exactly as before. Newly created detached commits block return until the user attaches them to a branch; recovered detached workspaces are also retained.

`acre clean` previews cleanup; only `--yes` applies it. A local branch is eligible for deletion only when its tip is an ancestor of the selected base and it is no longer attached to a retained or external worktree. Default and base branches are protected. Ref deletion verifies both the branch tip and base tip in one Git transaction, refusing concurrent changes. Squash merges and closed pull requests are not sufficient evidence. Remote refs are never deleted. Workspace cleanup uses the return assessment and leaves the current workspace in place.

## Landing parts

`acre land` is the one place Acre merges. Every check runs before the merge: the part's workspace must pass the `done` assessment, the feature's workspace must be clean with no operation in progress and not held through `acquire`, and both must be Acre workspaces. Git overwrites ignored files without a word when a merge brings in a tracked file at the same path, so Acre refuses a part that tracks any path the feature's workspace holds as an ignored file, such as a local `.env`. A refused part is caught before Acre opens a workspace for the feature. A part branch is the feature branch's own commit, never a tag with the same name. Acre merges the exact commit it assessed. The merge ignores the feature's `branch.<name>.mergeOptions`, which could ask for `--no-commit` or `--squash`, and landing succeeds only when the feature's history then contains the part; a merge left uncommitted is undone. A conflict or any other stopped merge is aborted, so the feature is never left half merged; if the abort itself fails, Acre says so and leaves the merge for the user. The part branch is deleted only after its workspace is returned and only while it still points at the merged commit; until then the part stays recorded, so landing again finishes it.

Cleanup never removes an unlanded part, and does not clean a feature while it has unlanded parts or no commits of its own. Feature and part records live in Acre state; losing that state turns them back into ordinary branches without touching any commit. A branch Acre creates without `--feature` or `--part-of` starts with no lineage, even when it reuses the name of a deleted part or feature, so landing never merges it into a feature it was not made for.

## No automatic repository execution

Workspace preparation never runs package installation, build commands, checkout hooks, or code from `.acre.json`. Internal Git commands disable hooks and filesystem-monitor commands, ignore `GIT_DIR`, `GIT_WORK_TREE`, and the other repository-selecting variables Git exports to hooks, and never prompt for credentials. Git still uses locally configured filters, including Git LFS; the local Git configuration must be trusted. Explicit commands such as `acre <target> -- <command>` and `acre config edit` run only when requested.

## Return assessment

Acre performs the assessment before mutation and, for the current shell, again after the shell has moved. Failure retains the workspace. The shell's actual directory determines whether it must move first, even when `-C` selects another directory.

Tracked and untracked status comes from Git porcelain v2. Ignored state is listed separately with approved cache roots and build output excluded. Unknown ignored data is blocked by default. Build output is only what an ecosystem regenerates from the code, such as `.next` or `*.tsbuildinfo`, or what the user or repository declares in `outputRoots`; it is removed when the workspace returns to the pool, around any cache root inside it. Symlinked paths are never build output. If Git reports anything while listing, such as a directory it cannot open, the listing is treated as incomplete and the workspace is retained.

## Seed file preservation

Trusted seed paths are copied after the target is bound. Acre snapshots their content recursively. Any modification blocks return. Idle slots are scrubbed of all ignored seed paths, including ones created in the workspace, preventing secret carry-over into untrusted targets. Copies are staged before publication; existing seed paths, including dangling symlinks, are preserved. Cache and seed operations do not follow symlinked parent directories.

## Pull requests

Cross-repository PRs are untrusted. No seed file is copied. Approved cache roots may be cloned into an untrusted review workspace, but that workspace is destroyed on `done` and never becomes a trusted cache source. No repository command is executed.

## Locks

Repository state and the shared repository index use OS-backed exclusive file locks. The OS releases locks when a process exits, including crashes. Lock files remain on disk so concurrent processes always lock the same file. Do not run older versions using directory locks concurrently with this version.

A command that changes workspaces waits up to 30 seconds for the repository lock, so running one straight after another, or while a replenisher is between cache copies, takes a moment longer instead of failing. Shell navigation never waits: it moves the shell and skips its lease bookkeeping when the lock is held.

Replenishment reserves a retained worktree under the repository lock, then copies caches to
private temporary directories without holding that lock. A separate warming lock prevents
duplicate replenishers. Before publishing caches and making the slot idle, Acre reloads state
and checks that the checkout is still untouched and unclaimed. An explicit open or manual edit
preserves the checkout and discards the prepared copy. An interrupted preparation leaves a
retained checkout, never an idle slot that could be recycled with incomplete caches. A
preparation whose final check fails stops warming instead of creating another checkout;
`acre system gc` removes such abandoned checkouts once they pass the idle-slot checks and no
replenisher is running.

## Recovery bias

When metadata is uncertain:

- a state file that exists but cannot be read stops every command for that repository instead of being rebuilt over; `acre system repair` moves it aside, keeps it for inspection, and reconstructs from Git;
- active Acre paths are reconstructed conservatively;
- unknown ignored state blocks return;
- missing Git registrations become broken records;
- repair reports state rather than inventing branch identity;
- data retention wins over pool capacity.

Pool reuse, eviction, and garbage collection require an unlocked, detached, clean slot with known cache metadata, an unchanged recorded commit, no ignored data other than caches (build output in an idle slot counts as unknown), and no detected processes using the slot. When a slot is recycled for another generation, its old caches are moved into the repository's `trash` directory and deleted by a detached background process; `acre system gc` empties anything left there. Workspaces stay at their installation paths; opening an idle slot by path takes it out of the pool.

Activation removes a slot from the persisted pool before changing files. If activation or its final state write fails, recovery retains the directory without trusting the old cache fingerprint. Legacy idle slots without a recorded commit remain unverified; explicitly reopen them, attach a branch if detached, and return them to establish a safe baseline.

A process scan on macOS or Linux that cannot see even Acre's own process retains workspaces and disqualifies idle slots from reuse. A failed PID probe does not expire a lease. Windows has no working-directory process scanner; its lease checks still apply.

Repair removes missing Acre-owned worktree registrations individually. It never runs repository-wide pruning against external registrations. Active bisect sessions block return just like merges and rebases. Activation rollback only deletes a branch after that activation successfully created it.
