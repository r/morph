# Running Morph alongside Git

Morph does not replace Git. It runs in the same working directory as
your git repository, mirrors each git commit into its own store, and
keeps what git has no place for: agent sessions, test metrics, and the
links from a commit to the evidence behind it.

Git stays the source of truth for code. Morph records how the code got
there and what was measured about it:

1. **The code**: a file tree snapshot per commit, mirrored from git.
2. **The process**: runs and traces of the agent sessions that produced
   the commit (prompts, responses, tool calls, file reads and edits).
3. **The outcome**: test and evaluation metrics attached to the commit.

## How the two fit together

- `.morph/` sits next to `.git/` and is never tracked by git.
  `morph init` adds it to `.git/info/exclude`.
- `morph init` installs git hooks. A plain `git commit` is mirrored into
  Morph by the post-commit hook. Details:
  [`reference-mode.md`](reference-mode.md).
- Teammates who pull from your git remote see ordinary git commits.
  Sessions and metrics travel only through a separate Morph remote that
  you set up yourself (see "Sharing behavioral history").
- History older than `morph init` stays in git. The first commit after
  init mirrors the commit init was bound to, plus the new one.

This arrangement is called reference mode. It has been the only mode
since v0.40.0.

## Day one

`morph init` needs a git repository. Without one it asks:

```
$ morph init
morph requires a git repository here. Run `git init` for you? [y/N]
```

Answering no, or running non-interactively, exits non-zero. For scripts:

- `morph init --git-init` runs `git init` first, without asking.
- `morph init --no-git-init` never asks and fails if `.git/` is missing.

When the project has a `.claude/` directory or a `CLAUDE.md`,
`morph init` also sets up Claude Code session capture
(`--no-agent-capture` skips it). For other agents, run
`morph setup cursor` or `morph setup opencode`.

```
your-project/
  .git/         # git's objects, refs, config
  .morph/       # Morph's objects, refs, config; excluded from git
  .morphignore  # optional: Morph-only ignore rules, .gitignore syntax
  src/          # your code, one shared working tree
```

## Daily workflow

### The default: keep using git

You do not have to run a Morph command to get a record.

```bash
# you and your agent write code, then:
git commit -am "add retry logic to auth service"
git push origin main
```

The post-commit hook mirrors the git commit into Morph. It also
attaches the pending agent sessions: their
Runs and Traces become the commit's `evidence_refs`, and the agent
becomes a contributor. It works the same when the agent runs
`git commit` itself.

```bash
morph status       # Agent sessions: 2 pending
morph show HEAD    # evidence_refs: the sessions behind this commit
```

Three rules apply:

- Only a commit you make in this working tree takes the waiting
  sessions. A pull or a merge of other people's commits does not.
- A session that never gets a commit stays in the store. `morph gc`
  does not remove recorded sessions; `morph forget` does.
- The mirror carries no test metrics. `morph status` reports that as an
  evidence gap. Close it with `morph commit` (below) or `morph certify`.

### When you want test evidence on the commit

Tell Morph once what your test suite is:

```bash
morph config commit.test_command "cargo test --workspace"
```

Then commit through Morph:

```bash
morph commit -m "add retry logic to auth service"
# running configured test command: cargo test --workspace
# attaching evidence from run a3f2c…: pass_rate=1, tests_passed=42, tests_total=42
git push origin main
```

`morph commit` runs the suite, parses the metrics, runs `git add -A`
and `git commit`, and records a Morph commit that carries the metrics.
If the test command exits non-zero, nothing is committed. `--no-test`
skips the test run for one commit. `--rerun` forces a fresh run when a
recent result would otherwise be reused.

`morph commit` also carries the waiting agent sessions, as a plain
`git commit` does. Two differences from `git commit`: it always passes
`--allow-empty` to git, and it sets the git author from Morph's
identity (`--author`, `MORPH_AUTHOR_NAME`/`MORPH_AUTHOR_EMAIL`, then
`morph config user.name`/`user.email`).

For an agent, prefer `morph commit --staged --no-auto-run --session RUN
-m "Subject" --json` after staging exactly the intended files. Repeat
`--session` for more receipts. Use `morph session status RUN --json` to check
the publication, or the [recovery instructions](HARNESSES.md#recover-before-retrying-a-commit)
if Git advanced before Morph.

With MCP use `morph_git_stage` and `morph_commit` with `git_staged:true`
for the Git index. `morph_stage` and the default `morph_commit` operate
only on the Morph store. See the [harness guide](HARNESSES.md).

### Branching and merging

Use git. The hooks keep Morph's branch and HEAD in step.

`morph branch`, `morph checkout` and `morph merge` also work and drive
git for you. Before it runs `git merge`, `morph merge` compares the incoming branch's
scores with the current branch's and blocks a worse one; see
[`MERGE.md`](MERGE.md). After `morph init` the
policy is relaxed and metrics are optional.

## Sharing behavioral history

Code goes through your git remote. Sessions and metrics go through a
Morph remote, which you configure separately:

```bash
morph remote add team you@server:repos/project.morph
morph push team main
morph fetch team
```

Nothing is pushed until you do this. The two remotes can have different
access rules. Read [`SECURITY.md`](SECURITY.md) before the first push,
and [`MULTI-MACHINE.md`](MULTI-MACHINE.md) for the setup and the order
of `morph sync` and `git pull`.

## Reference

### Upgrading a pre-0.40 repository

Before v0.40 a repository could track `.morph/` in git. `morph upgrade`
migrates such a repository, adds `.morph/` to `.git/info/exclude` and
installs the hooks. Then stop tracking the directory:

```bash
git rm -r --cached .morph
git commit -m "stop tracking .morph/"
```

### CI

Clone the git repository as usual. A fresh clone has no `.morph/`, so
create one and mirror HEAD, then attach the metrics your CI produced
and check them against the policy:

```yaml
- name: Set up morph
  run: morph init --no-agent-capture && morph reference-sync


- name: Run tests
  run: cargo test --workspace 2>&1 | tee test-output.txt

- name: Generate metrics
  run: |
    PASSED=$(grep -c "test .* ok" test-output.txt || echo 0)
    TOTAL=$(grep -c "^test " test-output.txt || echo 0)
    echo "{\"tests_passed\": $PASSED, \"tests_total\": $TOTAL}" > metrics.json

- name: Certify with morph
  run: morph certify --metrics-file metrics.json --runner github-actions

- name: Gate check
  run: morph gate
```

`certify` and `gate` accept `--json`. `morph gate` exits `0` on pass
and `1` on fail. To publish the result, add `morph push team main`
after `morph certify`.

### Policy

```bash
morph policy show               # current policy
morph policy init               # require tests_total and tests_passed
morph policy set policy.json    # replace the policy from a file
```

### Browsing

```bash
morph visualize                 # browse this repository in a browser
morph serve                     # the same service for several repositories
```
