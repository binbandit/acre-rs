# Acre

> **Every branch, already ready.**

Acre is a warm workspace runtime for Git. It opens an existing worktree, local branch, remote branch, or pull request in an isolated workspace while reusing a compatible dependency environment and build caches.

Acre is deliberately not a general Git workflow suite. It does not write your commits, push, run repository hooks, or replace your editor or agent harness. The one merge it makes is `acre land`, which folds a finished part into its feature.

```console
$ acre new feature/refunds

Created feature/refunds
from origin/main

→ feature/refunds
workspace ready · reused environment 52ba538f · 284 ms
```

## Daily interface

```text
acre
acre <target>
acre new <branch>
acre -
acre done
acre clean
acre land [part]
acre <target> -- <program> [args...]
```

- `acre` chooses existing work.
- `acre <target>` opens an existing worktree, local branch, remote branch, or pull request.
- `acre new <branch>` is the only operation that creates a branch.
- `acre -` returns to the previous exact location for the current shell.
- `acre done` safely returns an Acre-owned workspace to the warm pool.
- `acre clean` previews cleanup of merged workspaces, merged local branches, and missing Acre workspace references. Add `--yes` to apply it.
- `acre land` merges a finished part into its feature and returns the part's workspace.
- `acre <target> -- <program>` runs a command there without navigating.

An unknown target is never silently turned into a new branch.

## Requirements

- Rust 1.99 or newer
- Git 2.38 or newer
- `gh` only for `pr:<number>` and GitHub pull-request URLs

## Build and install

```bash
cargo build --release
cargo install --path .
acre setup
exec "$SHELL" -l
```

Run the complete local checks before using a development checkout:

```bash
./scripts/check.sh
```

## First trial

Start in a disposable or safely committed repository:

```bash
acre system doctor
acre system warm
acre new acre/trial
```

When Acre reports a cold environment, run the project's normal setup command yourself, such as:

```bash
pnpm install
```

Acre never executes repository-controlled setup scripts automatically. When the workspace is clean:

```bash
acre done
acre acre/trial
```

See [the work trial guide](docs/WORK_TRIAL.md) before using Acre against important uncommitted work.

## What Acre owns

Acre keeps a small pool of detached reusable Git worktrees per repository. It fingerprints dependency generations from lockfiles and toolchain declarations, selects a compatible warm slot at its fixed directory, binds the requested target, reuses approved cache roots, and copies trusted local seed files only for trusted targets.

When `acre done` is safe, Acre preserves the branch and commits, detaches the worktree, removes trusted seed copies and build output such as `.next`, and returns the prepared environment to the pool.

Acre refuses recycling when it finds dirty work, an in-progress Git operation, changed seed files, unexplained ignored files, another lease, a process using the directory, or state it cannot prove safe.

External worktrees created by Git, Worktrunk, Cursor, Claude, Codex, an IDE, or another tool are addressable but never moved, reset, removed, scrubbed, or pooled by Acre.

Run `acre clean` from your primary checkout after merging work. It uses the locally recorded remote default branch, falling back to the local default branch; `--base main` selects a different merge destination. Fetch first if you need the latest remote state. Cleanup uses the same safety checks as `done`, keeps branches used by retained or external worktrees, and deletes only local branches whose commits are reachable from the base. Squash merges and other unproven merges are retained. Remote branches are never deleted.

## Features and parts

A large change can be split into parts that are built in parallel, each in its own workspace, and gathered on one feature branch that becomes a single pull request:

```bash
acre new feature/refunds --feature
acre new feature/refunds-api --part-of feature/refunds
acre new feature/refunds-ui --part-of feature/refunds

# work and commit in each part, then from anywhere in the repository:
acre land feature/refunds-api
acre land feature/refunds-ui

# then push the feature and open one pull request to main
git push -u origin feature/refunds
```

A part starts from the feature's current tip. `acre land` merges it into the feature's workspace as one merge commit, so each part stays visible and revertible in the feature's history, then returns the part's workspace and deletes the part branch. Run it inside the part with shell integration and the shell moves to the feature first.

Landing refuses before changing anything when the part has uncommitted work or another holder, or the feature's workspace is dirty or held by an agent or editor through `acquire`. A conflict is aborted, leaving both branches as they were; merge the feature into the part, resolve there, commit, and land again.

`acre clean` never removes an unlanded part, and keeps a feature while it has unlanded parts or no commits of its own, even though a fresh feature is trivially merged into main. Once its pull request is merged and every part has landed, cleanup treats it like any other merged branch. `acre done` on a feature returns its workspace and keeps the branch; `acre land` reopens it when needed. If a feature branch is deleted, its parts become ordinary branches.

The picker marks features and parts, and `acre system inspect` lists each feature with its unlanded parts.

## Environment generations

Built-in definitions cover pnpm, npm, Yarn, Bun, Turborepo, Next.js, Rust, Python, uv, Poetry, and Go. Fingerprints include relevant project files plus platform and runtime facts. An incompatible slot is never presented as compatible.

Copy-on-write reuse is attempted where the host tools and filesystem support it. Acre records the actual clone mode and falls back to an ordinary copy rather than pretending.

Default trusted seed files are `.env` and `.env.local`. They are copied only from the trusted primary checkout, only when ignored by Git, and never into untrusted cross-repository pull-request workspaces.

## Machine API

Editors, agents, and automation can use the same broker:

```bash
acre --json acquire feature/refunds \
  --holder codex:session-218 \
  --pid 48122

acre --json release --lease-id <lease-id>
```

Explicit creation through the machine API requires `--new`:

```bash
acre --json acquire feature/new-work \
  --new \
  --from origin/main \
  --holder editor:zed
```

An agent building one part of a feature starts it with `--part-of`, and an orchestrator lands it after the agent releases its lease:

```bash
acre --json acquire feature/refunds-api --new --part-of feature/refunds --holder agent:api
acre --json land feature/refunds-api
```

See [the machine API reference](docs/MACHINE_API.md).

## Agent skill

Install Acre's agent skill with the [skills CLI](https://github.com/vercel-labs/skills):

```bash
npx skills add binbandit/acre-rs --skill acre
```

Add `--global` to use it across projects, or `--agent codex` (or another supported agent) to choose where it is installed. The skill teaches agents how to select workspaces, manage leases, reuse environments, and handle safe-return refusals. It includes guidance for developing Acre itself. Install the Acre executable separately using the steps above.

The skill lives in [`skills/acre/SKILL.md`](skills/acre/SKILL.md), with its supporting references bundled for installation outside this repository. To check discovery from a local checkout:

```bash
npx skills add . --list
```

## Administrative commands

```bash
acre system warm
acre system inspect
acre system doctor
acre system repair
acre system gc

acre config show
acre config path
acre config init
acre config set pool.maxSlots 6
acre config edit
acre config repo-init
```

These stay outside the daily product vocabulary.

## Architecture

This repository is intentionally one Rust crate with clear internal modules rather than a micro-crate graph:

```text
commands       one handler per command
workspace      resolve targets, warm pool, activation, assessment, return, leases
environment    fingerprints, cache roots, build output, reflink seeding, seed-file integrity
git            the only Git process boundary
state          atomic JSON, locks, repository state, sessions, pending operations
shell          parent-shell directive protocol and generated integrations
ui             semantic output, prompts, and the focused inline picker
```

Read [the architecture](docs/ARCHITECTURE.md) for the dependency rules and lifecycle.

## Verification

CI runs the checks from `./scripts/check.sh` on the pinned Rust toolchain across Linux, macOS, and Windows, plus current stable on Linux: formatting, clippy with warnings denied, and the unit and end-to-end tests. Run it locally before trialling a development checkout. [docs/VALIDATION.md](docs/VALIDATION.md) describes what the tests cover.

## License

MIT or Apache-2.0, at your option.
