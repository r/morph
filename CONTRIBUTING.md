# Contributing to Morph

Morph is a Rust CLI that runs alongside git and records AI-agent sessions and test evidence as a side effect of `git commit`; it never replaces git.

## Getting started

- **Build and test:** from the repo root, `cargo build` and `cargo test --workspace`. See [docs/TESTING.md](docs/TESTING.md) for the test inventory, coverage and e2e.
- **Install and use:** [docs/INSTALLATION.md](docs/INSTALLATION.md) covers the binaries. [docs/CLAUDE-CODE-SETUP.md](docs/CLAUDE-CODE-SETUP.md), [docs/CURSOR-SETUP.md](docs/CURSOR-SETUP.md) and [docs/OPENCODE-SETUP.md](docs/OPENCODE-SETUP.md) cover agent integration. [docs/MORPH-AND-GIT.md](docs/MORPH-AND-GIT.md) explains how Morph sits next to git.

## Code and design

- **Rust:** keep the workspace warning-clean. See `.cursor/rules/rust-no-warnings.mdc`.
- **Design:** [docs/v0-spec.md](docs/v0-spec.md) is the specification; [docs/THEORY.md](docs/THEORY.md) describes the model.

## Crate structure

| Crate | Role |
|-------|------|
| `morph-core` | Library: object model, storage, hashing, commits, git mirroring, session capture, metrics, merge, sync, policy |
| `morph-cli` | The `morph` CLI |
| `morph-mcp` | MCP server for Cursor and OpenCode (optional for Claude Code). Its write tools do not call git |
| `morph-serve` | Hosted service: `morph serve` (multi-repo JSON API and browser UI) |
| `morph-e2e` | End-to-end tests (Cucumber) |

## Workflow

1. Run `cargo test --workspace` before and after changes.
2. Commit with `git commit`. If you use Morph in this repo, `morph commit -m` also attaches the test run; see [docs/EVAL-DRIVEN.md](docs/EVAL-DRIVEN.md).
3. A release needs a version bump and a `CHANGELOG.md` section; see [docs/RELEASING.md](docs/RELEASING.md).
