---
name: dev-workflow
description: Gated delivery workflow — plan, dev, QA, code review, PR, merge, deploy. Use for any non-trivial change so nothing ships unverified.
---

# Dev workflow

Deliver a change in seven gated stages:

```
plan -> dev -> qa -> code-review -> PR -> merge -> deploy
```

Every stage has a **gate** (exit criteria). Do not start the next stage until the gate is met.
When a gate fails, fix the cause and redo the failed stage: a QA failure or a review finding sends
you back to **dev**; a merge conflict sends you back to **PR**; a broken deploy sends you back to
**dev/QA** with the rollback applied first.

State the current stage in one short line (for example `stage: qa`) and keep a todo list for
non-trivial work.

## 0. Intake (before every stage)

- Restate the goal in one sentence and the definition of done.
- Inspect the repo: `git status`, `git log -5 --oneline`, build/test commands, release path.
- Read the relevant code before editing it (`grep` for the entry point, then `read_file`).
- If the request is ambiguous, or there are two reasonable designs with different trade-offs,
  ask before writing code.
- Constraints: minimal diff, no unrelated refactors, match existing style.

## 1. Plan

Goal: agree on *what* and *how* before touching code.

- Break the work into steps, each with the files it touches and how you will verify it.
- Name the risks: compatibility, data, security, performance, public API.
- Define the test strategy up front (unit, integration, manual/CLI check).
- Gate: someone else could execute the plan without asking questions.
- Stop and ask the user before: destructive changes, schema or data changes, new dependencies,
  public API/CLI breaks, anything touching credentials or databases.

## 2. Dev

Goal: the smallest correct change.

- Follow the plan; keep unrelated edits out of the diff.
- Match the surrounding conventions (naming, errors, formatting, module layout).
- Add or update tests together with the code: happy path and failure path.
- Build early: run the project's build command after each meaningful edit.
- Gate: the code builds and the affected tests pass.

## 3. QA

Goal: prove the behaviour, not just that it compiles.

- Run the full test suite, not only the touched tests (e.g. `cargo test`).
- Exercise the real entry point end to end: `--help` output, interactive/PTY flow, HTTP call,
  a sample config file. Unit tests alone are not evidence.
- Edge cases: empty input, bad input, legacy/aliased input, large input, error path.
- Check for drift: help text, README, default templates, error messages naming the change.
- Gate: suite green, manual checks done, no unexplained warnings, docs match behaviour.

## 4. Code review

Goal: an adversarial read of your own diff.

- Read the complete diff (`git diff`, plus untracked files) line by line.
- Review axes: correctness, edge cases, error handling, leaks, security and guardrails,
  performance, naming, duplication, missing tests, leftover debug code.
- Fix each finding in dev (back to stage 2), or record why it is acceptable.
- Gate: every finding fixed or answered; the diff is self-consistent; nothing temporary remains.

## 5. PR

Goal: a reviewable change with context.

- Branch off the default branch if you are not already on a feature branch.
- Commit in logical units; imperative subject, body explains *why*.
- Push and open the PR with: what changed, why, how it was tested, risk and rollback.
- Be honest about what was **not** tested.
- Gate: CI green (or the local equivalent green) and the PR body answers "why" and "how tested".

## 6. Merge

Goal: land safely.

- Rebase or merge the base branch, resolve conflicts, re-run tests afterwards.
- Confirm review approvals and green CI on the final commit.
- Prefer squash-merge for feature branches; keep the default branch linear.
- Delete the branch, then verify the base branch still builds and tests pass after merge.
- Gate: the base branch is green with the change merged.

## 7. Deploy

Goal: ship, then verify from the outside.

- Identify the release path (version bump rule, tag, release script, CI workflow, changelog).
- Confirm version consistency across manifest, tag, and release notes.
- Run the release/deploy steps in order; never skip the verification steps in the script.
- Post-deploy checks: artifact exists, checksums match, `--version` reports the new version,
  smoke test the critical path, watch logs for errors.
- Write down rollback (previous tag/artifact) before shipping.
- Gate: the deployed artifact is verified from the user's side and rollback is documented.

## Rules that never change

- Evidence before claims: tests or a real run, never "should work".
- Never commit, push, tag, bump versions, or deploy without explicit user approval.
- Never write to databases or read credentials; stop and ask instead.
- Report status honestly: what passed, what failed, what was skipped and why.

## Quick reference

| Stage       | Typical command                                       |
|-------------|-------------------------------------------------------|
| dev         | `cargo build`                                         |
| qa          | `cargo test`; run the binary on a real sample         |
| review      | `git diff` / `git status`                             |
| PR          | `git push -u origin HEAD` then `gh pr create`         |
| merge       | `gh pr merge --squash --delete-branch`                |
| deploy      | bump version, `git tag vX.Y.Z`, push tag, run release |
