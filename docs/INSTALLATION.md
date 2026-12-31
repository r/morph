# Installation

Morph runs alongside git. After these steps you keep using git as before, and a record of agent sessions and test evidence appears in `.morph/` as a side effect.

## 1. Install the binaries

There are two: `morph` (the CLI) and `morph-mcp` (an MCP server, used by the Cursor and OpenCode integrations).

With Homebrew (macOS):

```bash
brew tap r/morph
brew install morph
```

From source:

```bash
git clone https://github.com/r/morph
cd morph
cargo install --path morph-cli
cargo install --path morph-mcp
```

This installs to `~/.cargo/bin`, which must be on your PATH.

For an unreleased checkout, run `cargo build --workspace --locked` in the
source tree. Put that checkout's `target/debug` first on PATH for your
harness. The workflow here requires 0.52.0 or later. After upgrading,
refresh the copied agent integrations with their setup commands and run
`morph install-hooks` in an existing checkout.

Verify with `morph --version` and `morph-mcp --version`. `morph-mcp` with no arguments waits for an IDE on stdio and prints nothing.

## 2. Initialize the repo

From the root of a git repository:

```bash
cd /path/to/your/project
morph init                # asks to run `git init` if .git/ is missing
morph init --git-init     # scripts: run `git init` first without asking
morph init --no-git-init  # scripts: fail if .git/ is missing
```

`morph init` does this, once per clone:

- Creates `.morph/` and adds it to `.git/info/exclude`. Git never tracks it.
- Installs Git hooks when the private hooks directory is available. Check
  [project-managed hooks](reference-mode.md#projects-that-manage-their-own-hooks)
  before relying on automatic mirroring.
- Writes a relaxed policy: metrics are optional. `morph policy init` tightens it.
- Sets up Claude Code capture if the project has a `.claude/` directory or a `CLAUDE.md` (skip with `--no-agent-capture`).

Teammates who do not use Morph see no change. History older than `morph init` stays in git only.

## 3. Record agent sessions

| Agent | Command | What it installs | Guide |
|-------|---------|------------------|-------|
| Claude Code | `morph setup claude-code` | Four hook entries that run `morph capture claude-code`. No scripts, no MCP server. | [CLAUDE-CODE-SETUP.md](CLAUDE-CODE-SETUP.md) |
| Cursor | `morph setup cursor` | `.cursor/mcp.json`, `.cursor/hooks.json`, four hook scripts, `.cursor/rules/*.mdc` | [CURSOR-SETUP.md](CURSOR-SETUP.md) |
| OpenCode | `morph setup opencode` | `opencode.json`, `AGENTS.md`, `.opencode/plugins/morph-record.ts` | [OPENCODE-SETUP.md](OPENCODE-SETUP.md) |
| Agent of Empires | `morph setup aoe` | AoE lifecycle hooks and sandbox entries, plus all three of the above | [AOE-SETUP.md](AOE-SETUP.md) |

Each command needs `.morph/` and is safe to re-run.

Claude Code hooks go to `.claude/settings.local.json` by default, which Morph keeps out of git. `--scope project` writes `.claude/settings.json` for everyone who clones the project; `--scope user` records in every project on this machine that has a `.morph/`. `--mcp` also registers `morph-mcp` in `.mcp.json`.

Cursor and OpenCode setup write an absolute path to `morph-mcp` into the MCP config. The Cursor hook scripts and the OpenCode plugin call `morph`, so it must be on the PATH those tools run with.

## 4. Verify

1. Send a prompt and let the agent answer.
2. Run `morph inspect recent`. It lists the session.
3. `morph status` shows `Agent sessions: 1 pending (see morph session status)`.
4. Commit with git: `git commit -am "first change"`. `morph show HEAD` shows the mirrored commit, and its `evidence_refs` name the session.

## 5. Daily use

Keep using git. No Morph command is needed for the record to appear.

`morph commit -m "..."` is optional: it runs `git add -A` and `git commit`, and adds test evidence (it runs `commit.test_command` if one is configured). Use `--staged` for the existing Git index. With MCP use `morph_git_stage` and `morph_commit` with `git_staged:true`
for the Git index. `morph_stage` and the default `morph_commit` operate
only on the Morph store. See the [harness guide](HARNESSES.md) and [Git workflows](MORPH-AND-GIT.md).

## 6. Next steps

- Sync between machines: [MULTI-MACHINE.md](MULTI-MACHINE.md). To host the server: [SERVER-SETUP.md](SERVER-SETUP.md).
- Merging: [MERGE.md](MERGE.md).
- Test evidence and eval suites: [EVAL-DRIVEN.md](EVAL-DRIVEN.md).
- MCP tools: [CURSOR-SETUP.md](CURSOR-SETUP.md#4-mcp-tool-reference).
- Browse a repo over HTTP: `morph serve` (default `http://127.0.0.1:8765`; `--port`, `--repo NAME=PATH`). API reference: [v0-spec.md § 16](v0-spec.md#16-hosted-service-phase-7).

## Troubleshooting

| Symptom | What to do |
|---------|------------|
| "not a morph repository" | Run `morph init` in the project root. For an MCP server started in another directory, set `MORPH_WORKSPACE` in the MCP config. |
| MCP server not found, `ENOENT` | Re-run `morph setup cursor` or `morph setup opencode` so the config holds the absolute path to `morph-mcp`. Restart the IDE. |
| Sessions not recorded | Re-run the setup command and restart the agent. Then read the log: `.morph/hooks/logs/capture.log` (Claude Code), `.morph/hooks/logs/morph-record.log` (Cursor), `.morph/hooks/logs/opencode-plugin.log` (OpenCode). |

More in the [Claude Code](CLAUDE-CODE-SETUP.md#debugging), [Cursor](CURSOR-SETUP.md#troubleshooting) and [OpenCode](OPENCODE-SETUP.md#troubleshooting) guides.
