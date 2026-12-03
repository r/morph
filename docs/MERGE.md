# Merging in Morph

Merging is git's job. A plain `git merge` or `git pull` works as before, and
the post-merge hook mirrors the result into Morph. `morph merge` is optional:
it runs `git merge` for you, records an eval suite, metrics and evidence on
the mirrored merge commit, and applies the merge gate first: a branch that
scores worse than the current one is blocked.
[Section 2](#2-the-merge-gate) states the rule and its limits.

---

## 1. What `morph merge <branch>` does

1. Mirrors any git commits on the current branch and on `<branch>` that
   Morph has not seen yet.
2. Builds a merge plan (`prepare_merge`): the common ancestor, the union of
   the two eval suites, each parent's metrics, and the union of their
   `evidence_refs`. `morph merge-plan <branch>` prints the same plan
   without merging.
3. Prints a warning for each side that has no metrics.
4. Applies the merge gate. A blocked merge stops here, before git is
   touched.
5. Runs `git merge`. With `-m` it passes `--no-ff`; without `-m` git may
   fast-forward.
6. Mirrors the new git HEAD into Morph (`morph_origin = "cli"`). For a real
   merge commit it then rewrites the mirror to carry the union suite (or
   `--eval-suite`), the pipeline (HEAD's, or `--pipeline`), the `--metrics`
   values, and the union of the parents' `evidence_refs`.

```bash
morph merge feature
# c8c6cdb898800aa0…   the Morph hash of the merge commit
```

Other outcomes print `Already up to date.` or `Fast-forwarded to <sha>.`

### Conflicts

`git merge` writes the conflict markers. Morph records the merge in
`.morph/MERGE_REF.json` and exits non-zero.

```bash
morph merge feature
# Auto-merging failed for 1 path; conflict markers written to disk.
#   conflict: src/lib.rs
# Resolve the conflicts (edit + `git add` each path), then run
# `morph merge --continue` or `morph merge --abort`.

morph status
# Unmerged paths:
#   both modified:   src/lib.rs

# Edit src/lib.rs and remove the markers.
morph add src/lib.rs        # or: git add src/lib.rs
morph merge --continue
# 83425c335eb5512c…
```

`morph add <file>` stages the path in Morph and runs `git add` on it.
`--continue` refuses while git still lists unmerged paths. It then runs
`git commit`, mirrors the merge commit, and rewrites it as in step 6.
`--continue` accepts `-m` and `--metrics`. It applies the merge gate again
before it commits, so a blocked merge stays in progress.

`morph merge --abort` runs `git merge --abort` and removes
`.morph/MERGE_REF.json`.

---

## 2. The merge gate

One rule: **a candidate must be at least as good as the bar on every
metric the bar has a score for.** "As good" follows the metric's
direction: `maximize` (the default) or `minimize`, set in the policy's
`directions` or by the eval suite. Scores are the ones on the commits,
from `morph certify` or `morph commit --metrics`. No eval suite has to
declare the metric.

What the candidate and the bar are depends on what you gave Morph:

| You run | Candidate | Bar | A missing score |
|---|---|---|---|
| `morph merge <branch>` | the incoming branch | the current branch | no claim, unless the policy requires the metric |
| `morph merge <branch> --metrics '{…}'` | the merged result | each parent | blocks |
| `git merge <branch>` with the Solo hook | the incoming branch | the current branch | no claim, unless the policy requires the metric |

So a branch that scores worse than the current one is blocked, and a
better or equal branch merges. When you pass `--metrics`, you are
stating the merged result's own scores, and those are judged against
both parents instead.

```
$ morph merge cheaper-model
Error: merge blocked: cheaper-model scores worse than main
  features_shipped: cheaper-model 11, main 13 (need >= 13)
  pass the merged result's scores with --metrics, or drop a metric with --retire
```

`morph merge-plan <branch>` prints the bar. `--retire m1,m2` drops
metrics from the comparison for this merge.

### Plain `git merge`

By default (Stowaway submode) a plain `git merge` is never checked; the
post-merge hook only mirrors it. `morph init --solo` or
`morph install-hooks --solo` adds two hooks that apply the rule above:
`pre-merge-commit`, and `pre-commit` for a merge concluded by
`git commit`.

```
$ git merge cheaper-model
morph: merge blocked: cheaper-model scores worse than main
  features_shipped: cheaper-model 11, main 13 (need >= 13)
  to undo:          git merge --abort
  to merge anyway:  MORPH_NO_GATE=1 git commit --no-edit
```

git leaves a blocked merge in progress, so the override is the commit
that concludes it. `MORPH_NO_GATE=1 git merge <branch>` works only
before the block, as the first command.

`morph install-hooks --stowaway` removes the hook.

### Which score counts

A branch's score is its most recent scored commit: the tip, or the
nearest first-parent ancestor that has one. The incoming branch is
judged on its own commits only, back to the merge base.

### Limits

- After the Solo hook blocks a merge, git says "use 'git commit' to
  complete the merge". Solo also installs a `pre-commit` hook, so that
  commit is blocked too; run `git merge --abort`. If the project
  already had its own `pre-commit` hook, Morph keeps it and the gap
  stays open until you add `morph hook pre-merge-commit` to it.

- Morph does not run your tests. A score is whatever was certified on
  the commit, and `--metrics` is whatever you pass.
- With no scores on one side there is nothing to compare. Morph prints
  a warning and merges.
- git runs no `pre-merge-commit` hook for a fast-forward, so the Solo
  hook does not see one. `morph merge` checks before git runs, so it
  does.
- The store-level merge in section 4 (`morph pull --merge`, and the MCP
  `morph_merge` tool) has its own older checks.

---

## 3. What a Morph merge commit holds

A Morph commit points at:

- a **Tree**: the file snapshot;
- a **Pipeline**: the operator DAG, a placeholder for mirrored commits;
- an **EvalSuite** through `eval_contract.suite`;
- `eval_contract.observed_metrics`;
- optional `evidence_refs`: Run and Trace hashes;
- `git_origin_sha`: the git commit it mirrors.

The merge commit's `evidence_refs` is the deduped, sorted union of both
parents' lists (`merge::union_evidence_refs`), so `morph show` on a merge
still reaches either parent's sessions. If neither parent has evidence the
field stays `None`.

---

## 4. The store-level merge engine

`morph-core` also contains a merge engine that works on Morph objects
without git. In a git project the CLI reaches it through
`morph pull --merge` and `morph sync`, which merge a Morph remote-tracking
ref into the local Morph branch. `morph pull` alone is fast-forward only.

| Object | Reconciled by | Lives in |
|---|---|---|
| Two `Tree`s + ancestor | 3-way tree merge, `git merge-file` for text | `morph-core/src/treemerge.rs`, `text3way.rs` |
| Two `Pipeline`s + ancestor | Node/edge merge | `morph-core/src/pipemerge.rs` |
| Two `EvalSuite`s + ancestor | Case/metric merge | `morph-core/src/objmerge.rs` |
| Two metric maps | Dominance check | `morph-core/src/merge.rs` |
| Two `evidence_refs` lists | Deduped sorted union | `morph-core/src/merge.rs` |

The ancestor is the lowest common ancestor in the Morph commit DAG
(`objmerge::merge_base`).

- **EvalSuite**: cases are keyed by `id`, metrics by `name`. Identical
  edits are taken once, disjoint edits compose, different edits to the same
  entry are a conflict.
- **Pipeline**: nodes are keyed by `id` with the same rules. Edge sets and
  prompt lists are unioned. A node conflict is resolved with
  `morph merge resolve-node <id> --pick ours|theirs|base`.
- **Tree**: disjoint changes compose. When both sides change the same path
  differently, `git merge-file` writes conflict markers and the path is
  recorded in `index.unmerged_entries`.

State for an in-progress store-level merge is kept in `.morph/`
(`merge_state.rs`): `MERGE_HEAD`, `ORIG_HEAD`, `MERGE_MSG`,
`MERGE_PIPELINE.json`, `MERGE_SUITE`.

`continue_merge` (in `merge_flow.rs`) builds the merge commit. It does not
take metrics from the user: it synthesizes them by taking the better value
per metric from the two parents, then runs the dominance check on that
result unless `merge_policy` is `"none"`. A map built that way dominates
both parents for every metric with a declared direction, so the check does
not measure the merged code.

In a git working tree `morph merge --continue` and `--abort` always take the
git path of section 1 and look for `.morph/MERGE_REF.json`. A
`morph pull --merge` that stops on a conflict writes the store-level state
files instead.
UNVERIFIED: how to finish a conflicted `morph pull --merge` in a git
project.

---

## 5. Where to look in the code

| File | Role |
|---|---|
| `morph-cli/src/main.rs` | `run_merge` dispatch; `run_reference_merge`, `run_reference_merge_continue`, `run_reference_merge_abort` (the git path) |
| `morph-core/src/reference.rs` | `run_git_merge_with_morph_internal`, `rebuild_merge_commit`, `list_unmerged_paths`, merge breadcrumb, git hooks |
| `morph-core/src/merge.rs` | `prepare_merge`, `MergePlan`, `check_dominance`, `union_evidence_refs`, `execute_merge` |
| `morph-core/src/objmerge.rs` | `merge_base`, `merge_commits`, `TrivialOutcome`, EvalSuite merge |
| `morph-core/src/merge_flow.rs` | `start_merge`, `continue_merge`, `abort_merge`, `resolve_node` (store-level) |
| `morph-core/src/merge_state.rs` | The `.morph/MERGE_*` files |
| `morph-core/src/treemerge.rs` | 3-way tree merge, `WorkdirOp`, `apply_workdir_ops` |
| `morph-core/src/text3way.rs` | Wrapper around `git merge-file` |
| `morph-core/src/pipemerge.rs` | Pipeline merge |
| `morph-core/src/index.rs` | `StagingIndex.unmerged_entries` |
| `morph-cli/tests/specs/merge*.yaml` | Spec tests for the CLI merge paths |
