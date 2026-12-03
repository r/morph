# Merging in Morph

Merging is git's job. A plain `git merge` or `git pull` works as before, and
the post-merge hook mirrors the result into Morph. `morph merge` is optional:
it runs `git merge` for you and records an eval suite, metrics and evidence
on the mirrored merge commit. It can also compare metrics you supply against
both parents. That comparison (behavioral dominance) is the least finished
part of Morph; [section 2](#2-the-dominance-check) lists its limits.

---

## 1. What `morph merge <branch>` does

1. Mirrors any git commits on the current branch and on `<branch>` that
   Morph has not seen yet.
2. Builds a merge plan (`prepare_merge`): the common ancestor, the union of
   the two eval suites, each parent's metrics, and the union of their
   `evidence_refs`. `morph merge-plan <branch>` prints the same plan
   without merging.
3. Prints a warning for each side that has no metrics.
4. If `--metrics` was passed, runs the dominance check. A failure stops
   here, before git is touched.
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
`--continue` accepts `-m` and `--metrics`. It records the metrics you pass
and does not run the dominance check.

`morph merge --abort` runs `git merge --abort` and removes
`.morph/MERGE_REF.json`.

---

## 2. The dominance check

`MergePlan::check_dominance` compares a candidate metric map against each
parent. For every metric that the union eval suite declares and the parent
has a value for:

- direction `maximize`: the candidate must be `>=` the parent's value;
- direction `minimize`: the candidate must be `<=` the parent's value;
- a metric missing from the candidate fails.

`--retire m1,m2` removes metrics from the union suite for this merge.

A failure looks like this:

```
merge rejected: merged metrics do not dominate both parents
  <one line per violated metric>
```

Limits, as of v0.49.1:

- It runs only when you pass `--metrics` to `morph merge <branch>`. A merge
  without `--metrics` is not checked and records empty metrics.
- It covers only metrics the eval suite declares. After `morph init` the
  suite is empty, and `morph eval add` / `morph eval rebuild` register
  cases without declaring metrics. With such a suite the reference bar is
  empty and every `--metrics` value passes. `morph merge-plan` shows the
  bar it would apply.
- The `--metrics` values are whatever you pass. Morph does not run the
  tests on the merged tree.
- `morph merge --continue` does not run it.
- `merge_policy: "none"` in the policy (`.morph/config.json`) is read by
  the store-level merge in section 4. `morph merge <branch> --metrics` in a
  git project checks regardless of it.

### Plain `git merge`

By default (Stowaway submode) a plain `git merge` is never checked; the
post-merge hook only mirrors it. `morph init --solo` or
`morph install-hooks --solo` adds a `pre-merge-commit` hook that compares
the parents' recorded metrics and blocks the git merge on a violation.
`MORPH_NO_GATE=1` overrides it once. `morph install-hooks --stowaway`
removes the hook. The same limit applies: only metrics the suite declares
are compared.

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
