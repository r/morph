# Merging in Morph

Git merges the file tree. `morph merge` also reconciles [named prompts](NAMED-PROMPTS.md),
checks the available scores and records both parents' evidence.
A plain `git merge` works with the installed hooks. Choose `morph merge` for
preflight checks on prompt conflicts and [measurement definitions](MEASUREMENTS.md).

---

## 1. What `morph merge <branch>` does

1. Mirrors any git commits on the current branch and on `<branch>` that
   Morph has not seen yet.
2. Builds a merge plan (`prepare_merge`): the common ancestor, the union of
   the two eval suites, each parent's metrics, and the union of their
   `evidence_refs`. `morph merge-plan <branch>` prints the same plan
   without merging.
3. Checks the [named prompt snapshots](NAMED-PROMPTS.md) against the common
   base. A clean result keeps the reconciled order. For a conflict, write a
   resolved manifest with `morph prompt write` and supply `--pipeline HASH`.
   Missing parent metrics produce a warning.
4. Applies the merge gate. A blocked merge stops here, before git is
   touched.
5. Runs `git merge`. With `-m` it passes `--no-ff`; without `-m` git may
   fast-forward.
6. Mirrors the new Git HEAD. A two-parent commit records the chosen pipeline,
   union suite or explicit suite, both parents' evidence, frozen measurement
   targets and any supplied observation. Use `morph comparison HEAD --json`
   to distinguish a measured result from an unmeasured merge.

```bash
morph merge feature
# c8c6cdb898800aa0…   the Morph hash of the merge commit
```

A fast-forward can reuse the existing commit. Two prompt histories can also
share a Git SHA. When the Git tree is already up to date and Morph branches
diverged, Morph can still create a two-parent source revision.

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
`--continue` accepts `-m`, `--metrics` and `--measurement`. It checks the
resolved result against the saved inputs before it commits. A blocked
merge stays in progress.

`morph merge --abort` runs `git merge --abort` and removes
`.morph/MERGE_REF.json`.

---

## 2. The merge gate

A supplied result must meet every surviving parent target. A metric can
maximize (the default) or minimize. The measurement, evaluation suite and
policy must agree on the direction. Conflicting measurement protocols,
units, denominators, environments, fixtures or aggregations preclude a
comparison. No suite declaration is required for an observed metric.

What the candidate and the bar are depends on what you gave Morph:

| You run | Candidate | Bar | A missing score |
|---|---|---|---|
| `morph merge <branch>` | the incoming branch | the current branch | no claim, unless the policy requires the metric |
| `morph merge <branch> --metrics '{…}'` | the merged result | each parent | blocks |
| `git merge <branch>` with the Solo hook | the incoming branch | the current branch | no claim, unless the policy requires the metric |

The branch check can allow a merge without scores for the combined result.
A supplied observation is checked against both parents, even when it has
fewer keys. For the full contract see [Measurements](MEASUREMENTS.md).

```
$ morph merge cheaper-model
Error: merge blocked: cheaper-model scores worse than main
  features_shipped: cheaper-model 11, main 13 (need >= 13)
  pass the merged result's scores with --metrics, or drop a metric with --retire
```

`morph merge-plan BRANCH --json` shows the named prompt proposal, frozen
parent inputs, directions, targets and any conflicts. `--retire m1,m2` drops
those metrics from this comparison. Use `--retire-reason TEXT` to explain it.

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

Each parent records a tip and the nearest first-parent commit with scores,
within 500 visits. On the incoming side the search stops before the common
base. At the measured revision the latest certification takes precedence
for keys it covers. Inspect `measured_at` and each metric's `source`.
Stale measurements can still describe an earlier tree.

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
- A plain Git merge can finish before the hook sees a named prompt conflict.
  Inspect each parent, then supply a resolved manifest on a follow-up commit.
  The store-level path in section 4 has separate conflict state.

---

## 3. What a Morph merge commit holds

A commit links the stored file tree when available, pipeline, evaluation
suite and Git origin when present. `eval_contract.observed_metrics` contains
only scores supplied for the result. `eval_contract.evidence` preserves
the comparison and the sources of measurements. Use `morph show HEAD` for
the original object and `morph comparison HEAD` for the latest observation.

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
| Two `Pipeline`s + ancestor | Stable names and order, or graph nodes and edges | `morph-core/src/named/merge.rs`, `pipemerge.rs` |
| Two `EvalSuite`s + ancestor | Case/metric merge | `morph-core/src/objmerge.rs` |
| Two observations | Targets and comparability | `morph-core/src/measurement/` |
| Two `evidence_refs` lists | Deduped sorted union | `morph-core/src/merge.rs` |

The ancestor is the lowest common ancestor in the Morph commit DAG
(`objmerge::merge_base`).

- **EvalSuite**: cases are keyed by `id`, metrics by `name`. Identical
  edits are taken once, disjoint edits compose, different edits to the same
  entry are a conflict.
- **Named prompts** use the same three-way reconciliation as local merges.
  Resolve a named conflict with `morph pull --merge --pipeline HASH` or
  `morph sync --pipeline HASH`. Other pipeline graphs use node IDs and
  edge sets. Resolve a graph node with
  `morph merge resolve-node <id> --pick ours|theirs|base`.
- **Tree**: disjoint changes compose. When both sides change the same path
  differently, `git merge-file` writes conflict markers and the path is
  recorded in `index.unmerged_entries`.

State for an in-progress store-level merge is kept in `.morph/`
(`merge_state.rs`): `MERGE_HEAD`, `ORIG_HEAD`, `MERGE_MSG`,
`MERGE_PIPELINE.json`, `MERGE_SUITE` and `MERGE_COMPARISON.json`.

The stateful engine freezes the parent measurements before resolving file
conflicts. A clean automatic merge records no result scores. Evaluate the
combined change and use `morph certify`. If a merge stops for conflicts,
stage resolved files with `morph add` and use `morph merge --continue`
with optional `--metrics` and `--measurement`, or `morph merge --abort`.
The command recognizes store-level state even inside a Git worktree.
A store-level merge updates Morph state separately from Git history.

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
