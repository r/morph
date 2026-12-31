# Morph

Morph versions the prompts behind your Git commits. A harness records the instructions, model replies, tool calls, results and edits. Each exact prompt has a stable hash. Repeating a prompt with a different reply keeps the same source and leaves a separate execution record.

Git still stores the files. Morph links them to the ordered prompts and the evidence available for each run. Teammates who use Git alone see ordinary history.

It is an alpha. Expect bugs and breaking changes.

## Install

```bash
brew tap r/morph && brew install morph    # installs morph and morph-mcp
```

These examples target 0.52.0. To try an unreleased checkout, run
`cargo build --workspace --locked` and put its `target/debug` directory
first on PATH. See the [installation guide](docs/INSTALLATION.md).

## Quickstart

### For a harness

Initialize once in a Git repository with `morph init --no-agent-capture`. Use
one recorder per turn. Here the harness has already staged the intended files
with Git. Give every new turn a stable ID and send the events on stdin.

```sh
receipt=$(morph session record --messages - --agent-id worker --model-name example \
  --session-id job-42 --turn-id step-1 --json <<'JSON'
[{"role":"user","content":"Retry uploads only on timeouts."},
 {"role":"tool_call","content":"run tests","metadata":{"name":"shell","call_id":"t1","input":{"command":"cargo test"}}},
 {"role":"tool_result","content":"2 passed","metadata":{"call_id":"t1"}},
 {"role":"assistant","content":"Added a timeout check and tested both cases."}]
JSON
)
run=$(printf '%s' "$receipt" | python3 -c 'import json,sys; print(json.load(sys.stdin)["run"])')
morph commit --staged --no-auto-run --session "$run" -m "Retry uploads on timeout" --json
morph session status "$run" --json
```

Save the receipt for retries and check `capture.status`. Repeat `--session`
to attach several turns in order. A prompt-only change can leave the Git tree
unchanged. An ordinary `git commit` attaches the available queue by default.
Use the [harness guide](docs/HARNESSES.md) for MCP, recovery and concurrent
worktrees.

### With an existing agent

```sh
morph init
morph setup claude-code    # or cursor, opencode, aoe
```

Use one recorder per turn. `morph init` already enables Claude Code capture when the project has a `.claude/` directory or a `CLAUDE.md`. Keep working and committing with Git. Refresh copied integrations after upgrading by running their setup command again.

### For an audit

```sh
morph status                                   # sessions waiting for a commit
morph prompt log -n 5                          # recent commits with prompts
morph prompt show HEAD                         # full instructions on this commit
morph prompt diff HEAD~1 HEAD                  # changes since its first parent
morph prompt show HEAD --json                  # includes run and trace links
morph inspect show RUN                         # full text and structured tool data
morph session events RUN --limit 25 --json     # page through a trace
morph session show RUN --with-trace --json     # one complete document
morph comparison HEAD --json                   # score sources and merge targets
morph serve                                    # inspect prompts and download trace JSON
```

To try an audit locally, put this build on PATH and run the
[example](docs/examples/audit.py) from the source checkout. It creates a new
Git repository, simulates two agent turns and runs three local checks. No
provider or credentials are needed.

```sh
python3 docs/examples/audit.py target/audit-example
morph visualize target/audit-example --port 0
```

Open the printed URL. Select the latest commit and choose **Compare with
parent** to see which instructions changed. Go back, open the trace and
search for `check-2` to pair the tool call with its result. The pending
`backoff` turn shows how a missing result appears.

The inspector can compare branches and switch between [named prompt versions](docs/NAMED-PROMPTS.md) and the recorded conversation. `morph session export --mode jsonl --run RUN -o ../session.jsonl` writes a [portable session](docs/SESSION-STREAM.md) with integrity checks.

The recorded trace contains what the integration saw. An upstream omission or an old clipped recording cannot be recovered from a hash. See the [review and plan](docs/plans/prompt-versioning.md) for guarantees and limits.

## How it fits with git

- Git owns the code and its history. Morph stores a second record in `.morph/`, which `morph init` adds to `.git/info/exclude`.
- By default the hooks only observe. Check `reference.hooks` in `morph status --json` when the project [manages its own hooks](docs/reference-mode.md#projects-that-manage-their-own-hooks).
- Only a commit you make in this working tree takes the waiting sessions. A pull or a merge of other people's commits does not.
- When a harness disables Git hooks, it can [associate receipts with several Git commits](docs/HARNESSES.md#when-another-program-publishes-several-git-commits) using `morph reference-sync --bindings - --json`.
- The initial Git revision bounds automatic mirroring. `morph reference-sync --backfill` catches up from that point.
- Git push normally carries only Git history. Share sessions explicitly with a Morph remote or an export. Keep the store and exports out of the Git index.

Details: [docs/MORPH-AND-GIT.md](docs/MORPH-AND-GIT.md).

## Recording agents

```bash
morph setup claude-code               # hooks in .claude/settings.local.json, kept out of git
morph setup claude-code --scope user  # once per machine: every project that has a .morph/
morph setup cursor                    # .cursor/ hooks, rules and MCP server
morph setup opencode                  # opencode.json and a recording plugin
```

Claude Code needs only `morph` on your `PATH`: the hooks call `morph capture claude-code`, which reads the transcript Claude Code already keeps. Cursor and OpenCode also use `morph-mcp`.

Guides: [Claude Code](docs/CLAUDE-CODE-SETUP.md), [Cursor](docs/CURSOR-SETUP.md), [OpenCode](docs/OPENCODE-SETUP.md), [Agent of Empires](docs/AOE-SETUP.md).

Full prompts and tool results can contain secrets. A prompt may be stored in a shared prompt blob and in several traces. `morph forget <hash>` removes one object at a time. Read [docs/SECURITY.md](docs/SECURITY.md) before you share a store.

## When you want more

All of this is opt-in.

**Test evidence on a commit.** Tell Morph your test command once. `morph commit` then runs it, parses the result, and attaches it:

```bash
morph config commit.test_command "cargo test --workspace"
morph commit -m "fix retry logic"    # wraps git add -A and git commit
```

`--no-test` skips the run. See [docs/EVAL-DRIVEN.md](docs/EVAL-DRIVEN.md).

**A merge gate.** `morph merge <branch>` blocks a branch that scores worse than the one you are on, and `morph merge-plan <branch>` shows the bar. `morph install-hooks --solo` applies the same rule to a plain `git merge`. Morph checks the recorded scores. A parent target gives no evidence that the merged result meets it. [Pin measurement details](docs/MEASUREMENTS.md) and inspect the [merge rules](docs/MERGE.md).

```
$ git merge cheaper-model
morph: merge blocked: cheaper-model scores worse than main
  features_shipped: cheaper-model 11, main 13 (need >= 13)
```

**A shared record.** Code travels through your git remote. Sessions and evidence travel through a separate Morph remote:

```bash
morph remote add team ssh://user@host/srv/morph-repo
morph push team main
```

See [docs/MULTI-MACHINE.md](docs/MULTI-MACHINE.md) and [docs/SERVER-SETUP.md](docs/SERVER-SETUP.md).

**A browser view.** `morph serve` shows commits, sessions and policy at `http://127.0.0.1:8765`.

## Commands

`morph --help` lists every command by group. The ones you will use:

| Command | What it does |
|---|---|
| `morph status` | Sessions waiting for the next commit, drift from git, evidence gaps |
| `morph prompt log`, `show`, `diff` | Audit the instructions behind a revision |
| `morph session record --messages - --json` | Record structured messages from a harness |
| `morph session status [RUN] --json` | Find pending turns or published links to a receipt |
| `morph session events RUN` | Stream full events in order |
| `morph prompt write -`, `morph prompt merge BASE OURS THEIRS` | Version and reconcile named instructions |
| `morph comparison [REF] --json` | Check the result against the original targets |
| `morph log`, `morph show <ref>` | Commit history, and one commit with its evidence |
| `morph inspect recent`, `morph inspect show <hash>` | Read recorded sessions |
| `morph session list`, `morph session show <hash>` | List and print sessions |
| `morph commit -m` | `git commit` plus test evidence |
| `morph forget <hash>` | Remove a single run, trace or prompt blob |
| `morph install-hooks` | Reinstall the git hooks |

## Documentation

- [docs/README.md](docs/README.md): the index, and how the pieces fit.
- [docs/THEORY.md](docs/THEORY.md) and [docs/v0-spec.md](docs/v0-spec.md): the model and the object schemas.
- [CHANGELOG.md](CHANGELOG.md)

## Develop Morph

```bash
cargo test --workspace                    # unit tests and YAML acceptance specs
cargo test -p morph-e2e --test cucumber   # end-to-end scenarios
```

See [docs/TESTING.md](docs/TESTING.md) and [CONTRIBUTING.md](CONTRIBUTING.md).
