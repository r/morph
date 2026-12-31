# Setting up Morph with Agent of Empires

[Agent of Empires (AoE)](https://github.com/njbrake/agent-of-empires) runs Claude Code, OpenCode, Cursor CLI and other coding agents in `tmux` panes, optionally in Docker sandboxes, on git worktrees. `morph setup aoe` adds Morph lifecycle hooks to AoE and installs session recording for the agents Morph supports. For installing the binaries and `morph init`, see [Installation](INSTALLATION.md).

## Quick start

```bash
cd /path/to/your/project   # a git repo
morph init
morph setup aoe
```

`morph setup aoe` requires `.morph/`. It writes or merges:

| Path | Content |
| --- | --- |
| `.agent-of-empires/config.toml` | Morph hooks (`on_create`, `on_launch`, `on_destroy`) and `[sandbox]` `environment` and `extra_volumes` entries |
| `.agent-of-empires/Dockerfile.morph-aoe` | Template for a sandbox image with `morph` and `morph-mcp` built in (skip with `--no-dockerfile`) |
| `AGENTS.md` | Morph guidance for agents that read it |
| `.claude/settings.json` | Claude Code capture hooks, `project` scope |
| `.cursor/`, `opencode.json`, `.opencode/plugins/morph-record.ts` | Cursor and OpenCode recording |

Then use AoE as usual (`aoe add .`). AoE asks you to trust the new hooks the first time it sees them; see [AoE's hook trust system](https://www.agent-of-empires.com/guides/repo-config/#hook-trust-system). It asks again whenever `config.toml` changes, including after a re-run of `morph setup aoe`.

Linked Git worktrees share hooks and the local Git exclude file. Each
initialized worktree keeps its own Morph store and pending sessions. Check
`morph session status --json` inside the same worktree where the agent ran.
AoE lifecycle messages identify activity. The underlying agent integration
supplies the prompt and tool events.

## 1. What the hooks do

Setup writes these entries into `.agent-of-empires/config.toml`:

```toml
[hooks]
on_create = [
  "morph init --quiet 2>/dev/null || true",
  "morph add . && morph commit -m \"aoe-create: ${AOE_INSTANCE_ID:-unknown}\" --allow-empty-metrics 2>/dev/null || true",
]
on_launch = [
  "morph session record --messages '[{\"role\":\"lifecycle\",\"content\":\"aoe-launch\"}]' --session-id \"${AOE_INSTANCE_ID:-unknown}\" --model-name aoe --agent-id aoe 2>/dev/null || true",
]
on_destroy = [
  "morph add . && morph commit -m \"aoe-destroy: ${AOE_INSTANCE_ID:-unknown}\" --allow-empty-metrics 2>/dev/null || true",
  "morph session record --messages '[{\"role\":\"lifecycle\",\"content\":\"aoe-destroy\"}]' --session-id \"${AOE_INSTANCE_ID:-unknown}\" --model-name aoe --agent-id aoe 2>/dev/null || true",
]
```

- `on_create` and `on_destroy` commit the worktree. `morph commit` runs `git add -A` and `git commit`, so each one is a real git commit on the session's branch, named `aoe-create: <id>` or `aoe-destroy: <id>`, and it includes every uncommitted file. Remove those two lines if you do not want AoE sessions to commit for you.
- `on_launch` and the second `on_destroy` line store a marker Run for the session start and end.
- Every line ends in `|| true`, so a Morph failure does not fail the AoE hook.

`${AOE_INSTANCE_ID}` is the session identifier that AoE sets in the hook environment.

## 2. Sandboxes

With Docker sandboxes the hooks run inside the container, so `morph` and `morph-mcp` must exist there. In both setups below, setup adds `MORPH_WORKSPACE` and `AOE_INSTANCE_ID` to `[sandbox].environment` so AoE forwards them into the container.

### Default: bind-mount the host binaries

```toml
[sandbox]
environment = ["MORPH_WORKSPACE", "AOE_INSTANCE_ID"]
extra_volumes = [
  "/usr/local/bin/morph:/usr/local/bin/morph:ro",
  "/usr/local/bin/morph-mcp:/usr/local/bin/morph-mcp:ro",
]
```

This needs no image build. The host paths are fixed: the binaries must be at `/usr/local/bin/morph` and `/usr/local/bin/morph-mcp` on the host. If they are elsewhere, edit the left side of each entry. On a macOS host the binaries are macOS builds and do not run in the Linux container; use the image below.

### Alternative: build Morph into the sandbox image

```bash
# From a checkout of the morph repo:
cargo build --release -p morph-cli -p morph-mcp
docker build \
  -f /path/to/your/repo/.agent-of-empires/Dockerfile.morph-aoe \
  -t aoe-morph:latest \
  .
```

Then set the image in `.agent-of-empires/config.toml`:

```toml
[sandbox]
default_image = "aoe-morph:latest"
```

`Dockerfile.morph-aoe` also has a commented block that downloads release binaries instead of copying a local build. Run `morph setup aoe --no-bind-mount` to leave out the `extra_volumes` entries.

## 3. Per-agent recording

By default setup also installs recording for all three supported agents:

- **Claude Code**: four hook entries in `.claude/settings.json` that run `morph capture claude-code`. No scripts and no MCP server. Setup uses the `project` scope because AoE runs agents in worktrees and containers, which see tracked files only. Commit `.claude/settings.json`.
- **Cursor**: the same files as `morph setup cursor` ([CURSOR-SETUP.md](CURSOR-SETUP.md)).
- **OpenCode**: the same files as `morph setup opencode` ([OPENCODE-SETUP.md](OPENCODE-SETUP.md)).

A commit carries the pending agent sessions, whichever agent AoE launched.

```bash
morph setup aoe --agent claude-code   # only one agent; repeat --agent for more
morph setup aoe --skip-agents         # hooks, sandbox entries, Dockerfile and AGENTS.md only
```

`AGENTS.md` is written in every case.

## 4. Verifying

After `morph setup aoe` and `aoe add .`:

```bash
git log --oneline -3      # "aoe-create: <instance-id>" is the latest commit
morph log -n 3            # the same commit, mirrored
morph session list        # includes the "aoe-launch" marker run
```

`aoe rm` adds an `aoe-destroy: <id>` commit and a marker run.

## 5. Re-running setup

`morph setup aoe` is safe to re-run:

- It rewrites only its own hook lines, sandbox environment keys and bind-mount entries. Your own `[session]`, `[worktree]`, hook commands, `default_image` and volumes stay.
- It overwrites `Dockerfile.morph-aoe`. Copy your edits elsewhere first.
- It leaves an `AGENTS.md` that already has the Morph section unchanged.

Review what changed with `git status` and `git diff`.

## See also

- [Claude Code setup](CLAUDE-CODE-SETUP.md)
- [Cursor setup](CURSOR-SETUP.md)
- [OpenCode setup](OPENCODE-SETUP.md)
- [AoE repo-config docs](https://www.agent-of-empires.com/guides/repo-config/)
