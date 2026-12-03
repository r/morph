# Setting up Morph with OpenCode

Morph runs alongside git. You keep committing with git; a plugin records each [OpenCode](https://open-code.ai) turn into `.morph/` as a Run with a Trace. For installing the binaries and `morph init`, see [Installation](INSTALLATION.md).

The next `git commit` attaches the OpenCode sessions recorded since the previous commit, the same way it does for Claude Code. The plugin records the whole conversation each time the session goes idle, so a commit after several turns carries several overlapping sessions.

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

- On `session.idle` it fetches the session's messages, turns each message part into a trace event (`user`, `assistant`, `reasoning`, `file_read`, `file_edit`, `tool_call`, `tool_result`, `error`, `usage`), and stores them with `morph session record --messages`.
- When a `bash` tool call runs a known test runner, it calls `morph eval from-output --record`, which stores a Run with the parsed metrics.
- It blocks the agent from calling the `morph_record_session` MCP tool. The plugin is the only recording path.

Read sessions back with `morph session list` and `morph inspect recent`.

## 3. Agent instructions (AGENTS.md)

Setup writes an `AGENTS.md`, or appends a Morph section to an existing one (once; a re-run does not duplicate it). It tells the agent to commit with git, not to call the MCP write tools, and how to add test evidence. Setup also adds `AGENTS.md` to the `instructions` array in `opencode.json`.

Setup does not replace a Morph section that an earlier release wrote. That older section says to commit through `morph_commit`; delete it from `AGENTS.md` and re-run setup.

## 4. Committing

Commit with git:

```bash
git add -A
git commit -m "implement feature"
```

The post-commit hook that `morph init` installed mirrors the commit into Morph. `morph commit -m "..."` is optional: it runs `git add -A` and `git commit`, and adds test evidence (it runs `commit.test_command` if one is configured). See [MORPH-AND-GIT.md](MORPH-AND-GIT.md).

Do not commit through the MCP tools. `morph_commit`, `morph_stage`, `morph_branch`, `morph_checkout`, `morph_merge` and `morph_init` do not call git, so `morph_commit` creates a Morph commit with no git commit behind it. The read tools (`morph_status`, `morph_log`, `morph_show`, `morph_diff`) are safe.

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
   - `session.idle: recording for <id>` and `fetched N raw messages` mean the turn was captured.
   - `session.idle: no messages found` or `session.idle: no session ID` mean the event arrived without usable data.
   - `session.idle error: ...` gives the reason a recording failed.

   The last recorded payload is in `.morph/hooks/debug/last-record.json`.

4. If the log file does not exist, run `morph setup opencode` again and restart OpenCode. Setup overwrites the plugin with the current version.

## Reference

- [OpenCode MCP servers](https://open-code.ai/docs/en/mcp-servers)
- [OpenCode rules (AGENTS.md)](https://open-code.ai/docs/en/rules)
- [OpenCode plugins](https://open-code.ai/docs/en/plugins)
- [Installation](INSTALLATION.md), [Cursor setup](CURSOR-SETUP.md), [Claude Code setup](CLAUDE-CODE-SETUP.md)
