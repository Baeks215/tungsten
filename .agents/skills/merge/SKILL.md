---
name: merge
description: >-
  Merge the requested tungsten changes into main on Baeks215/tungsten: commit,
  verify, open a PR, merge it and confirm the result. Invoke only when the user
  has requested merging or landing changes, not merely for review, preparation,
  passing checks, or skill installation.
disable-model-invocation: true
metadata:
  delta-action: land
---

# Merge into Baeks215/tungsten

Invoking this skill is the merge request. Carry it through to a verified merge;
do not ask whether the user wants to merge. Stop only for a genuine blocker or
unresolved scope. Whenever you stop early, state that the changes have **not**
been merged, and why.

## Boundaries

- The destination is `main` on `Baeks215/tungsten` (remote `origin`). Never
  push, open a PR, or submit anything to `pwnwrkz/tungsten` (remote `upstream`).
- `gh` can resolve to `upstream` in this clone. Pass `-R Baeks215/tungsten` to
  every `gh pr` and `gh run` command.
- Never force-push, bypass checks, disable commit signing, or create or push
  tags. Version tags publish releases (`.github/workflows/release.yml`,
  `.github/workflows/publish.yml`).
- Never stash, discard, or overwrite unrelated work.
- AI instruction files may be committed. Never commit credentials, API keys, or
  machine-local settings such as `.claude/settings.local.json`.

Commands below use Bash syntax. Replace `<...>` placeholders.

## 1. Preflight and scope

```sh
git remote get-url origin
gh auth status
git fetch origin
git status --short --branch
git diff HEAD
git log --oneline origin/main..HEAD
```

- Confirm `origin` is `Baeks215/tungsten`.
- Work out which uncommitted changes and unmerged commits the request covers,
  including untracked files. Ask if the scope is unclear. Leave everything else
  untouched.
- Use one PR per feature or fix (`CONTRIBUTING.md`, Pull Requests). Handle
  separate requested changes as separate PRs, one after another.
- If the changes are already on `origin/main`, report that and stop. If an open
  PR already covers them, continue with it instead of creating another:
  `gh pr list -R Baeks215/tungsten --state open`.

## 2. Meet contribution requirements

Act only on requirements that apply and are not already met.

- **Changelog:** notable changes need an entry under `[Unreleased]` in
  `CHANGELOG.md`. Match the existing style.
- **Understanding:** the submitter must be able to explain AI-generated code
  (`AI_POLICY.md`, Code Ownership). If the changes include such code and the
  user has not already confirmed they understand it, summarize it and ask once.
- **Disclosure:** if a significant portion was AI-assisted, the PR description
  needs a line starting `AI assistance:` (`AI_POLICY.md`, Disclosure).

## 3. Branch and commit

If the work is on `main`, create a branch named `<type>/<short_description>`,
in lowercase with underscores (`CONTRIBUTING.md`, Branch Naming):

```sh
git switch -c <type>/<short_description>
```

This keeps uncommitted work in place. If local `main` has commits missing from
`origin/main`, they become part of the branch. Check that they are in scope;
if not, build the branch from `origin/main` in a separate worktree.

Stage only in-scope paths or hunks, without interactive commands, and review
`git diff --cached` before committing. Pass the message with `-m` or `-F`:

- Format: `<type>(<scope>): <short description>`, scope optional.
- Imperative, lowercase except proper nouns, under 72 characters, no trailing
  period (`CONTRIBUTING.md`, Commit Messages).
- Commits are signed through the user's Git configuration. If signing fails,
  report it; do not work around it.

## 4. Bring in the latest main

```sh
git fetch origin
git merge --no-edit origin/main
```

If unrelated uncommitted work prevents this, do the merge in a separate
worktree. Do not move that work out of the way.

Resolve conflicts when the intended result is clear, preserving both sides'
intent, then continue to verification. If the intent is ambiguous or unrelated
work is at risk, abort the merge, describe the conflict, and wait for the
user's decision.

## 5. Verify the exact commit

Verify the committed branch head, not a tree that also has unrelated edits. If
the working tree is not clean, use a temporary detached worktree outside the
repository and remove it afterwards:

```sh
git worktree add --detach <temporary-path> <head-sha>
```

If the branch changes `src/**`, `Cargo.toml`, `Cargo.lock`, or
`.github/workflows/**` relative to `origin/main`, run all of these
(`.github/workflows/ci.yml`, jobs `build` and `lint`):

```sh
cargo build --locked --verbose
cargo test --locked --verbose
cargo fmt --check
RUSTFLAGS="-Dwarnings" cargo clippy --all-features --all-targets
```

Other changes do not need them, matching the CI path filters. Allow long
timeouts for the first build.

For changes under `docs/**`, run `bun run build` in `docs/` if Bun and the
dependencies are available (`docs/package.json`, script `build`). Do not
install tools for this. If it cannot run, say so in the PR and final report.

Fix a failure only when the fix is clear and within scope, then commit it and
repeat this step. Otherwise stop. Any new commit invalidates earlier results.

## 6. Publish the PR

```sh
git push -u origin <branch>
gh pr create -R Baeks215/tungsten --base main --head <branch> --title "<title>" --body-file <file>
```

Keep the body file outside the repository. Include what changed and why,
related issues, the checks run and their results, and the AI disclosure if it
applies. Update the description if it becomes inaccurate.

## 7. Check GitHub

Look up the current rules and the checks on the PR:

```sh
gh api repos/Baeks215/tungsten/rules/branches/main
gh api repos/Baeks215/tungsten/branches/main --jq '{protected, protection}'
gh pr view <number> -R Baeks215/tungsten --json headRefOid,mergeable,mergeStateStatus,reviewDecision
gh pr checks <number> -R Baeks215/tungsten
gh run list -R Baeks215/tungsten --branch <branch>
```

- Confirm `headRefOid` is the commit verified in step 5.
- Every required check must have passed on that commit, and any required review
  must be satisfied. Failing, pending, missing, or unverifiable required checks
  block the merge. If the rules cannot be read, treat that as a blocker.
- A failed check blocks the merge even if it is not required. Investigate it.
- If optional checks are running, wait for them. The workflows use Blacksmith
  runners, which may not be available to this repository. If optional checks
  never appear, or stay queued for about 10 minutes without a runner, continue
  on the local results and report that CI did not run and that only this
  machine's operating system was tested.

## 8. Merge

Run `git fetch origin` again. If `origin/main` has moved past what the branch
contains, repeat from step 4. Then merge the verified commit:

```sh
gh pr merge <number> -R Baeks215/tungsten --merge --match-head-commit <head-sha>
```

Do not use `--admin` or `--auto`. If the merge is rejected, find out why
rather than bypassing it.

## 9. Confirm

```sh
gh pr view <number> -R Baeks215/tungsten --json state,mergedAt,mergeCommit,url
git fetch origin
git merge-base --is-ancestor <head-sha> origin/main
```

The merge succeeded only if the state is `MERGED` and the last command exits
with 0. Then update local `main` if it is safe:

```sh
git switch main
git merge --ff-only origin/main
```

If either command refuses, or would affect unrelated work, leave the checkout
as it is and say so. Leave the feature branch in place unless the user asks to
delete it.

Report the PR link, the merge commit, which checks ran and where, and any
checks that did not run.
