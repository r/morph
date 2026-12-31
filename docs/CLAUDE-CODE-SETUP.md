# Recording Claude Code sessions with Morph

Morph records every Claude Code session in a project as a side effect of
you using Claude Code and git. You run one setup command. After that you
do nothing: no MCP server, no instructions for the agent, no extra commit
command.

For installing the binaries, see **[Installation](INSTALLATION.md)**.

---

## Quick start

```bash
morph init                 # inside a git repo; does the setup below when the
                           # project already has a .claude/ directory or CLAUDE.md
morph setup claude-code    # or run it yourself
```

Start (or restart) Claude Code in the project. Work as usual. Commit with
`git commit` as usual, or let the agent commit.

Check that it works:

```bash
morph status               # "Agent sessions: 2 pending"
git commit -am "add retry"
morph show HEAD            # evidence_refs lists the sessions behind this commit
morph inspect recent       # browse recorded sessions
```

To record in **every** project on this machine, install once at user
scope. Capture does nothing in a directory that has no `.morph/`:

```bash
morph setup claude-code --scope user
```

---

## What setup writes

`morph setup claude-code` adds four hook entries to one Claude Code
settings file. Each runs the same command:

```
command -v morph >/dev/null 2>&1 && morph capture claude-code || true
```

| Hook | Why |
|------|-----|
| `SessionStart` | Registers the session's transcript, so a commit made during the first turn can find it. Records nothing. |
| `Stop` | Records the turn that just finished. Runs in the background (`"async": true`). |
| `SubagentStop` | Records a subagent's own conversation. Runs in the background. |
| `SessionEnd` | Records what an interrupted turn left behind (`Stop` does not fire on a user interrupt). |

It writes no scripts and needs no Python.

### Scope: who gets the hooks

| `--scope` | File | Use it when |
|-----------|------|-------------|
| `local` (default) | `.claude/settings.local.json` | You use Morph; your teammates may not. Morph adds the file to `.git/info/exclude`, so git never sees it. |
| `project` | `.claude/settings.json` | The team uses Morph. Commit the file. A teammate without `morph` installed is unaffected: the command checks for it first. |
| `user` | `~/.claude/settings.json` | You want capture in every project that has a `.morph/`. |

Setup is idempotent. It keeps your other settings and hooks, and leaves
exactly one Morph entry per event.

### Optional: the MCP server

Capture does not use MCP. Register the Morph MCP server only if you want
the agent to query Morph or commit through it (`morph_status`,
`morph_commit`, ...):

```bash
morph setup claude-code --mcp      # writes mcpServers.morph into .mcp.json
```

Claude Code reads project MCP servers from `.mcp.json`, not from
`.claude/settings.json`.

---

For a Git-backed MCP commit, follow [the harness guide](HARNESSES.md).
Use `morph_commit` with `git_staged:true`. Let the hooks record the turn.

## What is recorded

`morph capture claude-code` reads the hook payload on stdin, finds the
session transcript Claude Code already keeps, and stores the part it has
not seen yet as a `Run` plus a `Trace`.

| Transcript content | Trace event |
|--------------------|-------------|
| Your prompt | `user` |
| Assistant text | `assistant` |
| `Read`, `Grep`, `Glob` | `file_read`, with the path relative to the repo |
| `Edit`, `Write`, `MultiEdit`, `NotebookEdit` | `file_edit`; `Write` also records the whole new content |
| Any other tool (`Bash`, MCP tools, ...) | `tool_call` |
| Tool output | `tool_result`, tied to its call by `call_id` |

Also recorded: the model, the Claude Code version, real event timestamps,
and token counts (counted once per assistant message).

Not recorded: the model's thinking blocks, and Claude Code's own
bookkeeping entries.

Limits you should know:

- Capture preserves tool input, output, structured result blocks, error
  text and Write content without a size cutoff. The transcript may already
  have omitted data. Image and thinking content is excluded.
- One `Run` holds one *segment* of a session: what arrived since the
  previous capture. `environment.parameters` carries `session_id`,
  `segment`, and `previous_run`, so segments chain into one conversation.
- Capture is silent by default. A failure is written to
  `.morph/hooks/logs/capture.log`. A harness can use `--strict` to get a
  nonzero exit on failure and a run hash when it captured new events.

---

## How sessions reach a commit

Pending sessions wait in `.morph/PENDING_SESSIONS`.
The next commit in this working tree takes them:

- **`git commit`** (you or the agent): the post-commit hook mirrors the
  git commit into Morph and attaches the waiting sessions as
  `evidence_refs`, with `claude-code` as a contributor.
- **`morph commit`**: the same, plus test metrics.

An agent often commits in the middle of its own turn, before `Stop` runs.
The commit handles that: it first reads the unread tail of every session
it knows about, then attaches. Text the agent writes after the commit
belongs to the next commit.

A pull or a merge of other people's commits never takes your sessions.

Sessions that never get a commit stay in the store. `morph gc` does not
remove recorded sessions; `morph forget <hash>` does.

---

## Upgrading from a release before 0.49

Older releases installed two scripts (`.claude/hooks/morph-record-*.sh`)
and wrote hooks plus an `mcpServers.morph` key into
`.claude/settings.json`. Run setup again:

```bash
morph setup claude-code
```

It removes the scripts, their hook entries, and the `mcpServers.morph`
key (Claude Code never read MCP servers from that file), then installs
the new hooks. If you want the team-wide install you had before, add
`--scope project`.

What changes in the data: the old scripts re-read the whole transcript on
every turn, so each `Run` repeated the conversation so far, labeled your
prompts as `assistant`, and recorded the model as `unknown`. New `Run`s
hold only new events, with correct roles, tool kinds, timestamps, model
and token counts. Existing `Run`s are not rewritten.

---

## Debugging

| Symptom | Check |
|---------|-------|
| `morph status` never shows `Agent sessions:` | Is `morph` on the `PATH` Claude Code runs hooks with? Restart Claude Code after setup: it reads hooks at startup. Run `/hooks` in Claude Code to see the entries. |
| Hooks are installed, nothing is recorded | Read `.morph/hooks/logs/capture.log`. |
| You want to see an error directly | Pipe a payload yourself: `echo '{"session_id":"s","transcript_path":"/path/to/session.jsonl","cwd":"'$PWD'","hook_event_name":"Stop"}' \| morph capture claude-code --strict` |
| A commit carries no sessions | The sessions were recorded in another working tree, or the commit came from a pull. |

## Reference

- [Hooks reference](https://code.claude.com/docs/en/hooks): events, payloads, `async`.
- [Running Morph alongside Git](MORPH-AND-GIT.md)
- [Session tracking](SESSION-TRACKING.md): why Morph keeps its own record.
- [Security](SECURITY.md): what a recorded session can contain, and `morph forget`.
