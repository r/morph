# Setting up Morph with Cursor

Morph runs alongside git. You keep committing with git; Cursor hooks record each agent turn into `.morph/` as a Run with a Trace (prompts, responses, tool calls, file reads and edits, shell commands, token usage). For installing the binaries and `morph init`, see [Installation](INSTALLATION.md).

The next `git commit` attaches the Cursor sessions recorded since the previous commit, the same way it does for Claude Code. Cursor's hooks re-read the whole transcript on every turn, so each recorded session repeats the conversation so far, and a commit after several turns carries several overlapping sessions.

## Quick start

```bash
cd /path/to/your/project   # a git repo
morph init
morph setup cursor
```

`morph setup cursor` requires `.morph/` and is safe to re-run. It writes or merges:

| Path | Content |
|------|---------|
| `.cursor/mcp.json` | The `morph` MCP server, with `MORPH_WORKSPACE` set to the project path |
| `.cursor/hooks.json` | Hook entries for `beforeSubmitPrompt`, `afterAgentResponse` and `stop` |
| `.cursor/morph-record-*.sh` | Four hook scripts (they need `python3` and `morph` on PATH) |
| `.cursor/rules/*.mdc` | `morph-record`, `eval-driven-development`, `behavioral-commits`, `branch-merge-eval` |

Restart Cursor afterwards. The rest of this page describes what those files do and how to write them by hand.

## 1. The MCP server

Setup writes this to `.cursor/mcp.json`:

```json
{
  "mcpServers": {
    "morph": {
      "command": "/opt/homebrew/bin/morph-mcp",
      "args": [],
      "env": {
        "MORPH_WORKSPACE": "/absolute/path/to/your/project"
      }
    }
  }
}
```

`command` is an absolute path because Cursor is launched from the GUI and does not inherit your shell PATH. Setup resolves it in this order: the `MORPH_MCP_PATH` environment variable, a `morph-mcp` next to the running `morph` binary, a `morph-mcp` on PATH, then the bare name. If it falls back to the bare name, set the path by hand (`which morph-mcp`).

`MORPH_WORKSPACE` matters because Cursor may start the server in a directory that is not the project root. The server resolves the workspace in this order: the tool call's `workspace_path` argument, `MORPH_WORKSPACE`, `CURSOR_WORKSPACE_FOLDER`, `WORKSPACE_FOLDER`, then the process working directory.

## 2. Recording sessions

### Hooks

Cursor runs hooks on lifecycle events, so recording does not depend on the agent. Setup writes this to `.cursor/hooks.json` (paths are relative to the project root):

```json
{
  "version": 1,
  "hooks": {
    "beforeSubmitPrompt": [{"command": ".cursor/morph-record-prompt.sh"}],
    "afterAgentResponse": [{"command": ".cursor/morph-record-response.sh"}],
    "stop": [
      {"command": ".cursor/morph-record-stop.sh"},
      {"command": ".cursor/morph-record-checks.sh"}
    ]
  }
}
```

- `beforeSubmitPrompt` appends the prompt to `.morph/hooks/pending-<conversation_id>.jsonl`.
- `afterAgentResponse` parses the transcript at `transcript_path` into structured events (tool calls, file reads, file edits, text, token usage), builds a Run and a Trace, stores them with `morph session import`, and clears the pending file. Without a readable transcript it falls back to the pending prompts plus the response text.
- `stop` does the same parsing if the response hook did not fire. `morph-record-checks.sh` then runs `morph eval gaps --json` and prints any gaps to stderr.

To install by hand, copy the scripts from `morph-cli/assets/cursor/hooks/` into `.cursor/` and run `chmod +x .cursor/morph-record-*.sh`.

### The agent rule

Setup also installs `.cursor/rules/morph-record.mdc`, which tells the agent to call the `morph_record_session` MCP tool at the end of a task. The hooks record every turn without it.

### Reading sessions back

```bash
morph session list
morph inspect recent
morph prompt show latest~1    # the prompt of the run before the latest
```

### Debugging hooks

| File | What it shows |
|------|---------------|
| `.morph/hooks/logs/cursor-invoke.log` | One line each time Cursor calls a hook script |
| `.morph/hooks/logs/morph-record.log` | One line per stored run, with its hash |
| `.morph/hooks/debug/last-beforeSubmitPrompt.json` | Last `beforeSubmitPrompt` payload |
| `.morph/hooks/debug/last-afterAgentResponse.json` | Last `afterAgentResponse` payload |
| `.morph/hooks/debug/last-stop.json` | Last `stop` payload |

## 3. Committing

Commit with git:

```bash
git add -A
git commit -m "implement feature"
```

The post-commit hook that `morph init` installed mirrors the commit into Morph. `morph show HEAD` shows the result.

`morph commit -m "..."` is optional. It runs `git add -A` and `git commit`, and adds test evidence: it runs `commit.test_command` if one is configured, or takes a run you name:

```bash
morph eval run -- cargo test --workspace      # stores a Run with metrics, prints its hash
morph commit -m "implement feature" --from-run <run_hash>
```

After `morph init` the policy is relaxed and metrics are optional. `morph policy init` tightens it; `--allow-empty-metrics` then bypasses the requirement for one commit.

Do not commit through the MCP tools. `morph_commit`, `morph_stage`, `morph_branch`, `morph_checkout`, `morph_merge` and `morph_init` do not call git, so `morph_commit` creates a Morph commit with no git commit behind it. The installed rule `behavioral-commits.mdc` tells the agent the same. A project set up before this release has the older rule, which says to call `morph_commit`; re-run `morph setup cursor` to replace it.

## 4. MCP tool reference

The same server and tools are used by every IDE. All tools accept an optional `workspace_path`.

Read and record tools:

| Tool | Purpose |
|------|---------|
| `morph_status` | Working-tree status and an evidence summary |
| `morph_log`, `morph_head`, `morph_refs`, `morph_branch_list`, `morph_remote_list` | History and refs |
| `morph_show`, `morph_identify`, `morph_diff` | Show an object, resolve a revision, compare two commits |
| `morph_run_list`, `morph_get_recent_trace_summaries`, `morph_get_trace_*` | Read recorded sessions |
| `morph_annotate`, `morph_annotations` | Attach and list metadata on an object |
| `morph_record_session` | Record a prompt and response as a Run and Trace |
| `morph_record_run` | Store a Run from a JSON file |
| `morph_record_eval`, `morph_eval_from_output`, `morph_eval_run` | Store metrics from a file, from captured test output, or by running a test command |
| `morph_add_eval_case`, `morph_eval_suite_from_specs`, `morph_eval_suite_show` | Edit and show the eval suite |
| `morph_eval_gaps` | List missing behavioral evidence |
| `morph_reference_sync` | Mirror the current git HEAD into Morph |

Write tools that do not call git (see section 3): `morph_init`, `morph_stage`, `morph_commit`, `morph_branch`, `morph_checkout`, `morph_merge`.

## Troubleshooting

| Symptom | Fix |
|---------|-----|
| "not a morph repository" | Run `morph init` in the project root, or set `MORPH_WORKSPACE` in `.cursor/mcp.json`. |
| MCP tools not available | Check Cursor Settings > MCP for the server status. Fix the `command` path and restart Cursor. |
| `spawn ... ENOENT` | The path in `mcp.json` does not exist. Run `which morph-mcp` and re-run `morph setup cursor`. |
| Sessions not recorded | Check `.cursor/hooks.json` and the logs under `.morph/hooks/logs/`. Re-run `morph setup cursor`. |
| `Object not found` from `morph prompt show` | The run in `.morph/runs/` names a trace that is not in the store. Run `morph prompt show --run-upgrade` (it runs `morph upgrade` and retries once), or read an older run: `morph prompt show latest~2`. |
