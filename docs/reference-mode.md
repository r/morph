# Reference mode: how Morph mirrors git

Morph runs alongside a git repository and mirrors its commits. This is
the only mode since v0.40.0. This document describes the mechanism: the
git hooks, what each one does, and what happens when Morph falls behind
git. For the workflow, read [`MORPH-AND-GIT.md`](MORPH-AND-GIT.md).

## What `morph init` changes in a git repository

- It creates `.morph/` and adds `.morph/` to `.git/info/exclude`. That
  file is local to the clone and untracked, so `git add .` cannot pick
  up Morph state.
- It records the current git HEAD as `init_at_git_sha` in
  `.morph/config.json`. History older than that commit stays in git.
- It installs hooks in `.git/hooks/`. Git does not track that
  directory, so teammates do not receive the hooks.
  `morph install-hooks` reinstalls them. It refuses to overwrite a hook
  that Morph did not write.

Nothing Morph writes is tracked by git.

## Submodes

A clone is in one of two submodes, stored as `repo_submode` in
`.morph/config.json`. The setting is local to the clone.

**Stowaway** (default). Four passive hooks. They observe git and never
block it. Use it when teammates work with plain git.

**Solo** (opt-in). Stowaway plus two gate hooks, `pre-merge-commit` and
`pre-commit`, that can block a plain `git merge`. Use it only when every committer on the
project uses Morph.

```sh
morph init --solo              # start in Solo
morph install-hooks --solo     # switch an existing clone to Solo
morph install-hooks --stowaway # switch back; removes pre-merge-commit
```

## The hooks

| Hook | Fires | Stowaway | Solo |
| --- | --- | :---: | :---: |
| `post-commit` | after `git commit` | yes | yes |
| `post-merge` | after `git merge` and `git pull`, fast-forward included | yes | yes |
| `post-checkout` | after `git checkout` / `git switch` | yes | yes |
| `post-rewrite` | after `git commit --amend` and `git rebase` | yes | yes |
| `pre-merge-commit` | before `git merge` records its commit | | yes |
| `pre-commit` | before `git commit`; acts only when a merge is in progress | | yes |

Each hook is a short shell stub that calls `morph hook <event>`. The
four passive stubs discard output and end in `|| true`, so git succeeds
when `morph` is missing or fails.

**post-commit** mirrors the new git commit into a Morph commit. The
mirror has `morph_origin = "git-hook"`, `git_origin_sha` set to the git
SHA, a snapshot of the git tree, and no metrics. It also attaches the
agent sessions recorded since the previous commit as `evidence_refs`
and `contributors`. If the agent committed in the middle of its turn,
the hook first reads the unread tail of the agent's transcript.

**post-merge** mirrors every commit that arrived, walking git's
first-parent chain from HEAD back to the last mirrored commit. It never
attaches local sessions: those commits came from elsewhere.

**post-checkout** moves Morph's HEAD to the git branch you switched to.
If the branch tip is already mirrored, the Morph branch ref moves to
that mirror. A detached HEAD and a file checkout change nothing.

**post-rewrite** handles amend and rebase. For each rewritten commit it
mirrors the new commit and attaches a `rewritten` annotation to the old
Morph commit, naming its successor. The old commit and any
certification on it are not modified. `morph status` reports the
result:

```text
  stale certification: 1 (a rewritten commit had certification evidence — re-certify the successor)
```

Certify the new commit with `morph certify --commit HEAD --metrics '{...}'`.

**pre-commit** (Solo) does nothing unless a merge is in progress. Then
it applies the same check as `pre-merge-commit`, so `git commit` cannot
complete a merge the gate blocked. Morph does not install it over a
`pre-commit` hook the project already has.

**pre-merge-commit** (Solo) compares the incoming branch's recorded
metrics with the current branch's. If the incoming branch is worse on
any metric, it exits 1 and git stops before the merge commit. A better
or equal branch merges. A side with no metrics passes with a warning. A fast-forward creates no merge commit, so the
hook does not run for it.

Two environment variables skip hooks:

- `MORPH_INTERNAL=1` skips every Morph hook. `morph commit` and
  `morph merge` set it when they call git, then write the Morph commit
  themselves with `morph_origin = "cli"`.
- `MORPH_NO_GATE=1` lets one `git merge`, or the `git commit` that
  concludes a blocked merge, past the Solo gate, with a
  warning on stderr.

## Drift

Some git operations move HEAD without firing a hook, for example
`git reset --hard origin/main` after a fetch, or `git update-ref`.
Morph then lags behind git. `morph status` shows it:

```text
Reference mode (git ↔ morph)
  git HEAD:        a1b2c3d4e5f6
  drift:           3 unmirrored git commits — run `morph reference-sync`
  last mirrored:   9f8e7d6c5b4a
```

`morph reference-sync` mirrors the missing commits. It walks the
first-parent chain from HEAD back to the last mirrored commit and stops
at the commit `morph init` was bound to. Running it again is a no-op.
`morph eval gaps` reports the same state as a `git_morph_drift` entry.

Drift is also repaired without a command: the next `git commit` or
`morph merge` mirrors whatever is missing first.

## Backfill

`morph reference-sync --backfill` walks git history from the init
commit (inclusive) to HEAD and mirrors every commit that has no mirror.
Use it when the hooks were missing or disabled for a while. It does not
reach back before `morph init`.

Commits mirrored by sync or backfill carry no sessions and no metrics.
Attach metrics later with `morph certify`.

## Policy and mirrored commits

`morph init` writes a relaxed policy: no required metrics, and
`exempt_origins = ["git-hook"]`. With that exemption `morph gate`
passes hook-mirrored commits even after you add required metrics
(`morph policy init`). Commits made with `morph commit` are not exempt.

## Removing Morph

```sh
rm .git/hooks/post-commit .git/hooks/post-checkout \
   .git/hooks/post-rewrite .git/hooks/post-merge \
   .git/hooks/pre-merge-commit .git/hooks/pre-commit   # the last two exist only in Solo;
                                 # keep pre-commit if it is your own
rm -rf .morph                    # deletes the recorded sessions too
```

Neither step changes anything git tracks.
