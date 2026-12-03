# morph-e2e

End-to-end tests for morph: Gherkin `.feature` files run by Cucumber. The harness runs the real `morph` CLI and asserts on exit codes, stdout, stderr and the filesystem. 16 features, 34 scenarios, 3 of them skipped (hosted service).

## Run

From the repo root:

```bash
cargo build -p morph-cli && cargo test -p morph-e2e --test cucumber
```

The scenarios locate the binary through `morph_e2e::morph_bin()`: `$MORPH_BIN` if set, otherwise the `morph` binary in the `target/<profile>/` directory above the test executable. A workspace-wide `cargo test` builds it. To test an installed build:

```bash
MORPH_BIN="$(command -v morph)" cargo test -p morph-e2e --test cucumber
```

## Layout

- **features/**: Gherkin specs
  - `init_and_status.feature`: init, status, empty repo
  - `add_and_commit.feature`: stage, commit with pipeline and eval suite
  - `prompt_create_materialize.feature`: prompt blob create and materialize
  - `run_record_session.feature`: one agent records a session
  - `concurrent_agents.feature`: two agents record sessions at the same time
  - `branch_and_checkout.feature`: branching and checkout
  - `merge_workflow.feature`, `behavioral_merge_workflow.feature`: merges with metrics
  - `evidence_backed_commit.feature`: commits with `--from-run` provenance
  - `spec_first_workflow.feature`: `eval add`, commit with metrics, `eval gaps`
  - `rollup_workflow.feature`: rollup of commit sequences
  - `run_to_pipeline_extraction.feature`: extract pipelines from runs
  - `remote_sync_workflow.feature`: push/fetch/pull across repos
  - `hook_scripts.feature`: Cursor hook scripts
  - `hosted_inspection_workflow.feature`: `morph serve` API
  - `team_ci_workflow.feature`: certification and gating
- **src/lib.rs**: `morph_bin()`
- **tests/cucumber.rs**: step definitions

Claude Code capture is tested by YAML specs, not here: `morph-cli/tests/specs/agent_capture.yaml` and `setup_claude_code.yaml`.

## Adding tests

1. Add or edit a `.feature` file under `features/`.
2. For new phrases, add step definitions in `tests/cucumber.rs` (`#[given(...)]`, `#[when(...)]`, `#[then(...)]`).
3. Run the suite.

## Concurrent agents

Gherkin is sequential. Simultaneous agents are simulated by running several morph processes inside one step (`When 2 agents run record-session concurrently`). See `features/concurrent_agents.feature`.
