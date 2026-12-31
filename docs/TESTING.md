# Testing

## Test inventory

| Crate | Tests | Location |
|-------|-------|----------|
| **morph-core** | Storage, history, capture, transfer, measurement and policy | Module tests under `morph-core/src` |
| **morph-cli** | YAML acceptance cases, setup, Git, SSH, Suite imports and status | `morph-cli/tests` and module tests |
| **morph-mcp** | Direct calls and an actual JSON-RPC client | `morph-mcp/src/main.rs` and `morph-mcp/tests/stdio.rs` |
| **morph-serve** | Inspector data, branch selection, prompt diffs and access checks | `morph-serve/src/tests.rs`, `org_policy.rs` and `graph.rs` |
| **morph-e2e** | Binary lookup and end-to-end flows | `morph-e2e/features/*.feature` and `morph-e2e/tests/cucumber.rs` |

The final Cargo test lines count Rust tests, including the generated CLI
cases. Cucumber reports features, scenarios and steps separately.

### morph-core

- **Object model**: hash determinism, commit fields (review nodes, per-node `env`, attribution, `morph_instance`, `morph_version`), legacy aliases.
- **Storage**: `FsStore` in legacy, Git-format flat and fan-out modes; refs; type-index directories.
- **Migration**: `0.0 → 0.2` through `0.4 → 0.5`, idempotency.
- **Working tree and index**: `working_tree_clean`, `checkout_tree`, `apply_workdir_ops`, staging entries, `unmerged_entries`.
- **Reference mode**: git hooks, mirroring git commits, merge breadcrumb.
- **Merge**: LCA, `prepare_merge`, `execute_merge`, dominance with direction and retirement, evidence union, `merge_policy: "none"`, `start_merge` / `continue_merge` / `abort_merge` / `resolve_node`, tree, pipeline and eval-suite conflicts, `git merge-file` fallback.
- **Metrics and policy**: aggregation, thresholds, certification, gate, `push_gated_branches`.
- **Sync and SSH transport**: remotes, reachable closure, push/fetch/pull, `verify_closure`, schema handshake, `clone_repo`, `SshUrl` parsing, protocol-version mismatch.
- **Sessions**: capture, event grouping, task extraction, trace stats.
- **Eval**: YAML and Cucumber ingestion, `compute_eval_gaps`, cargo / pytest / vitest / jest / go output parsers, `record_eval_run`, `run_test_command`.
- **Misc**: `morphignore`, `diff`, `tag`, `stash`, `revert`, `gc`, `forget`, pipeline extraction.

### morph-cli

The YAML specs in `morph-cli/tests/specs/` run the built CLI. They cover repository lifecycle, commits (`commit`, `--from-run`, `commit.test_command`), sessions (`session`, `inspect`), agent capture and Claude Code setup (`agent_capture.yaml`, `setup_claude_code.yaml`), Cursor and AOE setup, branching, merging, remotes, policy and gate, reference mode (`reference_mode*.yaml`: init, sync, hooks), eval (`eval add` / `show` / `rebuild` / `gaps` / `run` / `from-output`), and error paths. `removed_inspect_aliases.yaml` and `removed_session_eval_aliases.yaml` pin the commands removed in v0.47 and v0.48.

The Rust integration files exercise SSH and Git merge status. The
[prompt versioning plan](plans/prompt-versioning.md) links the
cases for capture fidelity, explicit attribution, trace audits, JSONL,
prompt revisions and evaluation evidence.

### morph-mcp

The tests cover both the original store-only operations and Git-backed
checkpoints with `git_staged:true`. The [stdio test](../morph-mcp/tests/stdio.rs)
starts the actual server, discovers tools, sends a long Unicode turn twice,
pages through the tool events, checks a failed evaluation and verifies
the checkpoint through `morph_status`, `morph_show`, `morph_head` and
`morph_log`. See the [harness guide](HARNESSES.md) for the API.

---

## Running tests

```bash
cargo test --workspace        # everything, including the Cucumber suite
cargo test -p morph-core      # core library
cargo test -p morph-cli       # CLI specs, unit and integration tests
cargo test -p morph-mcp       # MCP server tests
cargo test --lib              # unit tests only
```

For integration checks beyond Cargo, build the binaries and use a local
installation of Bun. These tests use synthetic messages.

```bash
cargo build --workspace --locked
export PATH="$PWD/target/debug:$PATH"
bun test morph-cli/tests/opencode.test.ts
```

The [native import tests](../morph-cli/tests/specs/suite_native.yaml) check
exported records, including repeated prompts, subagents, permission events
and incomplete input. They use synthetic fixtures and require no installation
of Suite.

The inspector acceptance test opens an ephemeral loopback port and uses a
temporary repository. For the [browser test](../morph-cli/tests/inspector.cjs),
make `playwright-core` available to Bun or Node and set `MORPH_CHROMIUM` to
a local Chromium executable. With the built `morph` on PATH, run
`bun morph-cli/tests/inspector.cjs`. It checks mobile layout, links to Git
changes, local search, typed results and the JSON download under a filter.

The Cucumber suite drives a built `morph` binary. `morph_e2e::morph_bin()` uses `$MORPH_BIN` if set, otherwise the `morph` binary in the `target/<profile>/` directory above the test executable. To run the suite alone:

```bash
cargo build -p morph-cli && cargo test -p morph-e2e --test cucumber
MORPH_BIN=/path/to/morph cargo test -p morph-e2e --test cucumber   # test an installed build
```

---

## Coverage

Install [cargo-llvm-cov](https://github.com/taiki-e/cargo-llvm-cov):

```bash
rustup component add llvm-tools-preview
cargo install cargo-llvm-cov
```

```bash
cargo llvm-cov -p morph-core --html    # core library
cargo llvm-cov --html                  # full workspace
```

Open `target/llvm-cov/html/index.html`.

---

## Test architecture

Each morph-core module owns its tests in a `#[cfg(test)] mod tests` block and uses `tempfile::tempdir()` for isolation. Common helpers:

- `setup_repo()`: a temp dir with `init_repo`, returns `(TempDir, FsStore)`.
- `make_store()`: a bare store for lower-level store tests.
- `store_blob()`: stores a blob and returns its hash.

`morph-cli/build.rs` reads the YAML specs and generates Rust test functions into `$OUT_DIR/spec_tests.rs`, which `morph-cli/tests/spec_tests.rs` includes. The generated code uses `assert_cmd` and `predicates`.

A spec supports file and directory setup (`files`, `dirs`), sequenced `morph` steps, `shell` steps (used to set up git repos), variable capture (`capture`, `capture_first_line`) and interpolation (`${var}`), `compute_hash`, `write_file`, `delete_file`, a per-step `cwd`, a `skip` reason, and assertions on exit code, stdout, stderr and filesystem state.

---

## Scope

The inspector tests bind a disposable server on loopback. A sandbox that
blocks local sockets can prevent these scenarios from starting. The hosted
service is outside this suite. The OpenCode test supplies a simulated SDK.
Live agent and provider behavior can vary with versions and access settings.
