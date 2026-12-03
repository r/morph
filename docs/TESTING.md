# Testing

## Test inventory

| Crate | Tests | Location |
|-------|-------|----------|
| **morph-core** | 707 unit tests | `#[cfg(test)]` blocks in each source file |
| **morph-cli** | 447 YAML-driven CLI specs, 45 unit tests, 20 integration tests (8 `remote_helper_integration`, 10 `ssh_fetch_integration`, 2 `status_merge_integration`) | Specs in `morph-cli/tests/specs/*.yaml`, compiled by `build.rs`; unit tests in `main.rs`, `setup.rs`, `setup_claude.rs`; integration files under `morph-cli/tests/` |
| **morph-mcp** | 31 integration tests | `#[cfg(test)]` in `morph-mcp/src/main.rs` |
| **morph-serve** | 40 unit and API tests | `morph-serve/src/tests.rs`, `org_policy.rs`, `graph.rs` |
| **morph-e2e** | 3 unit tests for the binary lookup; Cucumber suite of 16 features and 34 scenarios, 3 of them skipped (hosted service) | `morph-e2e/src/lib.rs`; `morph-e2e/features/*.feature`, step definitions in `morph-e2e/tests/cucumber.rs` |

Total: 1,293 tests in `cargo test --workspace`, plus the Cucumber suite.
Reproduce the count with:

```bash
cargo test --workspace 2>&1 | rg "^test result:" | awk '{s+=$4} END {print s}'
```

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

The three Rust integration files exercise the SSH server (`remote_helper_integration`, `ssh_fetch_integration`) and merge state in `status` (`status_merge_integration`).

### morph-mcp

The integration tests cover the MCP tools: init, record_session, record_eval, eval_from_output, eval_run, add_eval_case, eval_suite_from_specs, eval_suite_show, eval_gaps, stage, commit, branch, checkout, annotate, status, log, show, diff, merge, and the `get_trace_*` family. The MCP tool names did not change when the CLI commands were renamed in v0.46 to v0.48.

These tests run the tools against a Morph store without git. The MCP write tools do not call git, so they are not the way to commit in a git project.

---

## Running tests

```bash
cargo test --workspace        # everything, including the Cucumber suite
cargo test -p morph-core      # core library
cargo test -p morph-cli       # CLI specs, unit and integration tests
cargo test -p morph-mcp       # MCP server tests
cargo test --lib              # unit tests only
```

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

## Known gaps

- **Git-format hash paths**: no integration tests for Git-format hashing (`FsStore::new_git()`).
- **proptest**: in morph-core's dev-dependencies, not used yet.
- **MCP certification and gating**: `certify` and `gate` are CLI only.
- **Hosted service e2e**: 3 Cucumber scenarios are skipped.
