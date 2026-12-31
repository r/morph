# Eval-driven development with Morph

This layer is opt-in. The daily loop needs no morph command: a plain
`git commit` is mirrored into Morph with the agent sessions recorded since
the previous commit (see [MORPH-AND-GIT.md](MORPH-AND-GIT.md)). The commands
here add test evidence to commits: an eval suite of acceptance cases, the
metrics from each test run, and a comparison of those metrics at merge time.

Morph compares scores; it does not produce them. Read
[the limits](MERGE.md#limits) before relying on the merge gate.

## 0. Policy

`morph init` writes a relaxed policy:

```
required_metrics: []
merge_policy: dominance
exempt_origins: ["git-hook"]
```

Commits without metrics are accepted. To require metrics on every
`morph commit`:

```bash
morph policy init --force           # required_metrics = [tests_total, tests_passed]
# or set your own list:
morph policy require-metrics tests_total tests_passed pass_rate
```

`morph policy init` without `--force` does nothing when a policy exists,
which is the case after `morph init`. `morph policy show` prints the active
policy. `morph init --bare` (a server-side repo) starts with the strict
policy.

## 1. Write the acceptance case before the code

Two formats are supported:

- **YAML**: one case per top-level entry. A case needs a `name`; the rest
  is kept in `expected.raw` for human review.
- **Cucumber `.feature`**: one case per `Scenario:`.

Example (`specs/login.yaml`):

```yaml
- name: user_can_login
  steps:
    - given: a user with email alice@example.com
    - when: they POST /login with their password
    - then: the response body contains an auth token
```

## 2. Register the case in the eval suite

```bash
morph eval add specs/login.yaml
```

The first call creates an `EvalSuite`, appends the case, and records the
suite hash in `policy.default_eval_suite`. Later calls extend the same suite
and dedupe by case id.

To replace the suite with the contents of a directory (YAML and cucumber
mixed):

```bash
morph eval rebuild specs/
```

Inspect the suite:

```bash
morph eval show          # human-readable
morph eval show --json
```

A suite built this way holds cases and declares no metrics
(`morph eval show` prints `metrics: 0`). That matters at merge time.

## 3. Record a test run

`morph eval run` runs a command, parses the runner output (cargo, pytest,
vitest, jest, go), and stores a `Run` linked to HEAD with the parsed
metrics. It prints the run hash.

```bash
morph eval run -- cargo test --workspace
```

To parse output you already have, pass a file, or `-` for stdin:

```bash
morph eval from-output --runner pytest --record ci-output.txt
morph eval from-output --runner pytest --record - < ci-output.txt
```

For a harness use `morph eval run --json -- cargo test --workspace` or
`morph_eval_run`. Read `success` and `exit_code` separately from `metrics`.
A runner can print passing tests and then fail. Both interfaces return the
`run` and `trace` IDs even on a nonzero process exit. CLI callers should
save stdout and check the exit status.

## 4. Implement

Run `morph eval run` after each change. To see where evidence is missing:

```bash
morph status                   # shows the eval suite size and metric warnings
morph eval gaps                # gap report
morph eval gaps --json
morph eval gaps --fail-on-gap  # non-zero exit, for CI and hooks
```

The MCP tools `morph_status` and `morph_eval_gaps` return the same
information to an agent. `morph setup cursor` installs a stop hook
(`.cursor/morph-record-checks.sh`) that prints outstanding gaps at the end
of each agent turn.

## 5. Commit with evidence

`morph commit -m` wraps `git add -A` and `git commit`, then attaches test
evidence to the Morph commit. Configure the test command once:

```bash
morph config commit.test_command "cargo test --workspace"

morph commit -m "implement login"
# running configured test command: cargo test --workspace
# attaching evidence from run a3f2c1d0: pass_rate=1, tests_passed=42, tests_total=42
# [d4e5f6a7 (cli)] implement login
#   git: 1b2c3d4e5f6a
```

- `commit.test_command` lives in `.morph/config.json`. It is split with
  POSIX shell quoting.
- A nonzero exit or signal stops the configured commit. Morph keeps the
  run and its trace for review. A retry runs the command again.
- After a successful command, `.morph/LAST_RUN.json` points to the
  observation. Reuse checks Morph HEAD and index, the Git branch, HEAD
  and index state, and the contents of Git-visible working changes.
  A staged-only commit skips automatic evidence if the worktree differs
  from the index. A successful commit clears the saved selection.
- These checks cannot certify the state a runner saw while executing.
  Ignored files, data services and the environment can affect the result.
  Rerun after a fixture or environment change.
- Cases the commit adds to the default suite are recorded as
  `introduces_cases` and shown by `morph merge-plan`.

Flags:

- `--no-test` skips the configured command for this commit. An existing
  breadcrumb is still picked up.
- `--rerun` runs the command even when a breadcrumb exists.
- `--no-auto-run` skips the configured command and ignores the breadcrumb. Metrics then come only from
  `--metrics` or `--from-run`.
- `--from-run <hash>` attaches a specific run.
- `--new-cases <ids>` overrides case auto-detection. Pass `""` to suppress
  it.
- `--allow-empty-metrics` commits without metrics when the policy requires
  them.

If you run the suite yourself first, the commit uses that run and does not
run the command again:

```bash
morph eval run -- cargo test --workspace
morph commit -m "implement login"
```

A plain `git commit` is mirrored without metrics. Attach them afterwards
with `morph certify --metrics '{"tests_passed": 42, "tests_total": 42}'`.

For a comparable result pass `--measurement FILE` on `commit` or `certify`.
Include the protocol, fixture and environment versions and the units for
each score. Check [the worked example](MEASUREMENTS.md). With `--staged`
confirm your tests exercised the selected tree. An unstaged change can
affect a test even if excluded from the commit.

With MCP use `morph_git_stage` and `morph_commit` with `git_staged:true`
for the Git index. `morph_stage` and the default `morph_commit` operate
only on the Morph store. See the [harness guide](HARNESSES.md).

## 6. Merge

```bash
morph merge-plan feature
```

```
Merge plan: feature -> main

Current branch (main):
  commit: ab12…
  suite: 2e5d0eb8…
  metrics: pass_rate=1, tests_passed=812, tests_total=812

Other branch (feature):
  commit: cd34…
  suite: 2e5d0eb8…
  metrics: pass_rate=1, tests_passed=825, tests_total=825

Union eval suite (0 metrics):
  (none)

Reference bar:
  pass_rate >= 1 (maximize)
  tests_passed >= 825 (maximize)
  tests_total >= 825 (maximize)

Retired metrics: none

Case provenance:
  main introduces 4 case(s): auth:logout_clears_session, …
  feature introduces 8 case(s): login:user_can_login, …
  Merged candidate must pass all 12 (union) plus existing suite.
```

```bash
morph merge feature \
  -m "merge feature into main" \
  --metrics '{"tests_passed": 825, "tests_total": 825, "pass_rate": 1.0}'
```

`morph merge` runs `git merge` and mirrors the result. What it checks:

- With `--metrics`, the supplied values are the merged result's scores.
  They must be at least as good as both parents' on every metric either
  parent has. A regression blocks the merge before `git merge` runs, with
  one line per metric.
- Without `--metrics`, the incoming branch is compared with the current
  one, and a worse branch is blocked.
- The comparison uses the scores on the commits. The suite does not have
  to declare the metric.
- `morph merge` does not run your tests. The `--metrics` values are what you
  pass.

`morph gate` checks a commit against `required_metrics` and thresholds in
the policy, and is the check to run in CI. See [MERGE.md](MERGE.md) for the
merge flow.

## CLI and MCP surface

| CLI | MCP tool | Purpose |
|-----|----------|---------|
| `morph eval add <file>...` | `morph_add_eval_case` | Add YAML or cucumber cases to the default suite. |
| `morph eval rebuild <dir>` | `morph_eval_suite_from_specs` | Rebuild the default suite from a directory. |
| `morph eval show [--suite H] [--json]` | `morph_eval_suite_show` | Print the cases in a suite. |
| `morph eval run -- <cmd>` | `morph_eval_run` | Run a test command and record a `Run` with metrics. |
| `morph eval from-output [--runner R] [--record] <file>` | `morph_eval_from_output` | Parse captured output into metrics; `--record` writes a `Run`. |
| `morph eval record <file.json>` | `morph_record_eval` | Ingest precomputed `{"metrics": {...}}` JSON. |
| `morph eval gaps [--json] [--fail-on-gap]` | `morph_eval_gaps` | List evidence gaps. |
| `morph policy require-metrics <name>...` | none | Set or clear `policy.required_metrics`. |
| `morph commit ... --from-run H --new-cases ids` | none (use the CLI) | Commit with run metrics and case provenance. |
| `morph certify --metrics JSON` | none | Attach metrics to an existing commit. |
| `morph status` | `morph_status` | Working state, eval suite size, metric warnings. |
| `morph merge-plan <branch>` | none | Pre-merge view of both sides and case provenance. |
