# Morph documentation

Morph versions prompts alongside Git. It links each commit to the recorded instructions, execution traces and any test evidence. Git stores the files. Morph keeps this additional history in `.morph/`.

Start with the [project README](../README.md) for install and the daily loop.

## What Morph stores

| Object | What it is |
|---|---|
| **Prompt blob** and **Pipeline** | The exact instruction text and the ordered list of prompt references for a recorded conversation. |
| **Run** and **Trace** | One recorded agent session: prompts, responses, tool calls, file reads and edits, model, token counts. The CLI calls this a *session*. |
| **Commit** | A mirror of one git commit. It can carry `evidence_refs` (the sessions that led to it), `contributors`, and test metrics. |
| **Eval suite** | The acceptance cases and metrics a project declares. Optional. |
| **Annotation** | A note or a certification attached to any object without changing its hash. |
| **Tombstone** | The audit record `morph forget` leaves when it removes a session or prompt. |

Every object is content-addressed and immutable.

## Guides

| Document | Read it when |
|---|---|
| [INSTALLATION.md](INSTALLATION.md) | You are installing Morph. |
| [Harness guide](HARNESSES.md) | Record a turn, retry, stage, commit and verify the receipt with the CLI or MCP. |
| [MORPH-AND-GIT.md](MORPH-AND-GIT.md) | You want to know how Morph and git share a repository. |
| [CLAUDE-CODE-SETUP.md](CLAUDE-CODE-SETUP.md), [CURSOR-SETUP.md](CURSOR-SETUP.md), [OPENCODE-SETUP.md](OPENCODE-SETUP.md), [AOE-SETUP.md](AOE-SETUP.md) | You are setting up recording for an agent. |
| [Named prompts](NAMED-PROMPTS.md) | Write, inspect and merge editable instructions by stable name. |
| [Session streams](SESSION-STREAM.md) | Transfer full sessions or sizes and page through long traces. |
| [SESSION-TRACKING.md](SESSION-TRACKING.md) | You want to know what a recorded session holds and why Morph keeps its own copy. |
| [Import Suite exports](SESSION-TRACKING.md#suite) | Transfer historical sessions from a native JSONL file or a Morph folder. |
| [Prompt versioning review](plans/prompt-versioning.md) | You need the current guarantees, limitations and verification cases. |
| [SECURITY.md](SECURITY.md) | Before you push sessions to a Morph remote. What is recorded, what crosses the wire, and `morph forget`. |
| [EVAL-DRIVEN.md](EVAL-DRIVEN.md) | You want test evidence on commits. |
| [Measurements](MEASUREMENTS.md) | Pin the protocol, fixtures, units and environment, then interpret a comparison. |
| [MERGE.md](MERGE.md) | You want to gate merges on that evidence. |
| [MULTI-MACHINE.md](MULTI-MACHINE.md), [SERVER-SETUP.md](SERVER-SETUP.md) | You want to share the record across machines or a team. |
| [reference-mode.md](reference-mode.md) | You want the detail of the git hooks and mirroring. |

## Design

| Document | What it covers |
|---|---|
| [THEORY.md](THEORY.md) | The model: pipelines, certificate vectors, merge as dominance. |
| [v0-spec.md](v0-spec.md) | Object schemas, storage, and the mapping from theory to code. |
| [morph-paper.tex](morph-paper.tex) | The formal version. |

When the spec and the theory disagree, the spec wins for v0.

## For contributors

| Document | What it covers |
|---|---|
| [TESTING.md](TESTING.md) | Test layout and how to run it. |
| [RELEASING.md](RELEASING.md) | Cutting a release. |
| [plans/](plans/) | Historical design plans, and the December 2026 [code and UX review](plans/review-2026-12-code-and-ux.md) with its open findings. |

## Architecture

```
morph-core/     Library: objects, storage, hashing, git mirroring, capture, merge, policy
morph-cli/      The morph command
morph-mcp/      MCP server: lets an agent query Morph
morph-serve/    morph serve: JSON API and browser UI
morph-e2e/      End-to-end tests (Cucumber)
```

How a session gets recorded: the agent's hook runs `morph capture` (Claude Code) or a hook script (Cursor, OpenCode), which writes a Run and a Trace into `.morph/objects/`. How it reaches a commit: git's post-commit hook runs `morph hook post-commit`, which mirrors the git commit and attaches the waiting sessions.

Storage is a filesystem store behind the `Store` trait, with git-style hashing and fan-out directories. `morph upgrade` migrates an older store.
