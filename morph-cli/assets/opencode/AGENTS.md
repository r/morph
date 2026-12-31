# Morph

This project uses [Morph](https://github.com/r/morph). Morph runs beside
git: it records each agent session and attaches it to the next git commit.
Git stays the source of truth for code.

## What you do differently: almost nothing

- **Commit with git, as usual.** `git add` and `git commit` work as they
  always did. A hook mirrors the commit into Morph and attaches the
  sessions that led to it.
- **Recording is automatic.** The Morph plugin
  (`.opencode/plugins/morph-record.ts`) records every prompt, response and
  tool call. Do NOT call `morph_record_session` yourself; the plugin blocks
  that tool. To check recording, read
  `.morph/hooks/logs/opencode-plugin.log`.
- **For a Git-backed MCP commit**, stage explicit paths with
  `morph_git_stage` and set `git_staged: true` on `morph_commit`.
  Check the existing Git index first. `morph_stage` and a default
  `morph_commit` operate on the separate Morph index. Use Git or the
  Morph CLI to switch and merge Git branches.
- **To attribute a specific turn**, read `morph_session_status` and pass
  its run hash in `sessions`. Verify the receipt again after committing.

## Reading the record

These MCP tools are read-only and safe at any time:

| Tool | Purpose |
|------|---------|
| `morph_status` | Working tree, sessions waiting for the next commit, evidence gaps |
| `morph_log`, `morph_show`, `morph_diff` | Commit history and objects |
| `morph_eval_gaps` | Missing test evidence, as a JSON list |
| `morph_eval_suite_show` | The project's acceptance cases |

## Test evidence, when the project asks for it

Do this only when the user asks, or when `morph policy show` lists
`required_metrics`. A fresh `morph init` requires none.

1. Run the tests through Morph so the result is recorded:
   `morph eval run -- <test command>`. It prints a run hash.
2. Commit with that evidence: `morph commit -m "<message>" --from-run <hash>`.
   `morph commit` runs `git add -A` and `git commit` for you.

A project that works spec-first keeps acceptance cases as YAML or
cucumber files and registers them with `morph eval add <file>`. Follow
that only when the project already does it.
