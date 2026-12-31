# Setting up Morph with OpenCode

Morph runs alongside git. You keep committing with git; a plugin records each [OpenCode](https://open-code.ai) turn into `.morph/` as a Run with a Trace. For installing the binaries and `morph init`, see [Installation](INSTALLATION.md).

The next `git commit` attaches pending OpenCode sessions, the same way it does for Claude Code. The plugin records newly appended events on each idle notification and sets `previous_run` in the run parameters. The plugin remembers the digest, event count and run ID of the last successful snapshot in `.morph/hooks/opencode/`. A restart can resume from that checkpoint. If an edit or compaction changes the prefix, the new run contains the full visible snapshot and records the rotation.

## Quick start

```bash
cd /path/to/your/project   # a git repo
morph init
morph setup opencode
```

`morph setup opencode` requires `.morph/` and is safe to re-run. It writes or merges `opencode.json`, `AGENTS.md` and `.opencode/plugins/morph-record.ts`. The plugin calls `morph`, so `morph` must be on the PATH that OpenCode runs with.

## 1. The MCP server

OpenCode connects to tools over [MCP](https://open-code.ai/docs/en/mcp-servers). Setup writes this to `opencode.json`:

```json
{
  "$schema": "https://opencode.ai/config.json",
  "instructions": ["AGENTS.md"],
  "mcp": {
    "morph": {
      "type": "local",
      "command": ["/opt/homebrew/bin/morph-mcp"],
      "environment": {
        "MORPH_WORKSPACE": "/absolute/path/to/your/project"
      }
    }
  }
}
```

`command` is an absolute path. Setup resolves it in this order: the `MORPH_MCP_PATH` environment variable, a `morph-mcp` next to the running `morph` binary, a `morph-mcp` on PATH, then the bare name.

`MORPH_WORKSPACE` tells the server where `.morph/` is. The server resolves the workspace in this order: the tool call's `workspace_path` argument, `MORPH_WORKSPACE`, `CURSOR_WORKSPACE_FOLDER`, `WORKSPACE_FOLDER`, then the process working directory.

## 2. Recording with the plugin

OpenCode loads [plugins](https://open-code.ai/docs/en/plugins) from `.opencode/plugins/` at startup. `morph-record.ts` does three things:

- On `session.idle` it fetches the session's messages, turns each message part into a trace event (`user`, `assistant`, `reasoning`, `file_read`, `file_edit`, `tool_call`, `tool_result`, `error`, `usage`), and pipes them through `morph session record --messages -`. It compares the complete snapshot to the last successful write, so an edited message with the same length is recorded.
- When a `bash` tool call runs a known test runner, it calls `morph eval from-output --record`, which stores a Run with the parsed metrics.
- It blocks the agent from calling the `morph_record_session` MCP tool. The plugin is the only recording path.

Read sessions back with `morph session list` and `morph inspect recent`.

## 3. Agent instructions (AGENTS.md)

Setup writes an `AGENTS.md`, or appends a Morph section to an existing one (once; a re-run does not duplicate it). It explains Git commits, the Git-backed MCP option and how to add test evidence. Setup also adds `AGENTS.md` to the `instructions` array in `opencode.json`.

Setup does not replace a Morph section that an earlier release wrote. That older section says to commit through `morph_commit`; delete it from `AGENTS.md` and re-run setup.

## 4. Committing

Commit with git:

```bash
git add -A
git commit -m "implement feature"
```

The post-commit hook that `morph init` installed mirrors the commit into Morph. `morph commit -m "..."` is optional: it runs `git add -A` and `git commit`, and adds test evidence (it runs `commit.test_command` if one is configured). See [MORPH-AND-GIT.md](MORPH-AND-GIT.md).

With MCP use `morph_git_stage` and `morph_commit` with `git_staged:true`
for the Git index. `morph_stage` and the default `morph_commit` operate
only on the Morph store. See the [harness guide](HARNESSES.md). The read tools (`morph_status`, `morph_log`, `morph_show`, `morph_diff`) are safe.

The full tool list is in [CURSOR-SETUP.md](CURSOR-SETUP.md#4-mcp-tool-reference); the server is the same.

## Troubleshooting

| Symptom | Fix |
|---------|-----|
| "not a morph repository" | Run `morph init` in the project root, or set `MORPH_WORKSPACE` in `opencode.json` under `mcp.morph.environment`. |
| MCP tools not available | Check `opencode mcp list`. Use the full path to `morph-mcp` in `opencode.json`. |
| Plugin not loaded | Check that `.opencode/plugins/morph-record.ts` exists, then restart OpenCode. |
| Sessions not recorded | Work through the checks below. |

### Nothing recorded

1. Check that the repo is initialized. `ls .morph/` shows `objects/`, `runs/`, `traces/` and `prompts/`. If not, run `morph init`.

2. Record by hand from the project root:
   ```bash
   morph session record --prompt "test" --response "test"
   ```
   It prints a 64-character hash. If it fails, fix that error first.

3. After one prompt and response in OpenCode, read the plugin log:
   ```bash
   cat .morph/hooks/logs/opencode-plugin.log
   ```
   - `plugin loaded` means OpenCode loaded the plugin.
   - `fetched N raw messages` shows what the SDK returned.
   - `recorded conversation` confirms that Morph stored a run.
   - `session.idle error: ...` gives the reason a recording failed.

   The last recording's role counts are in `.morph/hooks/debug/last-record.json`.
   Use `morph session show RUN --with-trace --json` for the full stored data.

4. If the log file does not exist, run `morph setup opencode` again and restart OpenCode. Setup overwrites the plugin with the current version.

## Reference

- [OpenCode MCP servers](https://open-code.ai/docs/en/mcp-servers)
- [OpenCode rules (AGENTS.md)](https://open-code.ai/docs/en/rules)
- [OpenCode plugins](https://open-code.ai/docs/en/plugins)
- [Installation](INSTALLATION.md), [Cursor setup](CURSOR-SETUP.md), [Claude Code setup](CLAUDE-CODE-SETUP.md)
