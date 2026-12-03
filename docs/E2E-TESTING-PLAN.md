# End-to-end testing plan

## Phases

| Phase | Scope | What is tested | State |
|-------|-------|----------------|-------|
| **1** | Single user, single agent | One workspace, one agent; CLI flows; disk and CLI output. | Covered |
| **2** | Multiple agents, concurrent | Same repo, several agents recording sessions; no corruption. | One step runs N morph processes in parallel (`features/concurrent_agents.feature`) |
| **3** | Multiple repos | Several repos, push/fetch/pull between them. | `features/remote_sync_workflow.feature` |
| **4** | Hosted service | `morph serve`, clients reading its API. | `features/hosted_inspection_workflow.feature` |

The suite has 16 feature files and 34 scenarios. 3 hosted-service scenarios are skipped.

---

## Harness

- **End-to-end**: the scenarios drive the real `morph` CLI in a temp directory. `Given a morph repo` runs `morph init --git-init`, so every scenario works in a git repository.
- **Specs**: `morph-e2e/features/*.feature`, in Gherkin (Given/When/Then).
- **Step definitions**: `morph-e2e/tests/cucumber.rs`. They run the binary, manage the temp dir and assert. Placeholders like `<prog_hash>` are filled from an earlier `I capture the last output as "prog_hash"`.
- **Binary**: `morph_e2e::morph_bin()` (`morph-e2e/src/lib.rs`) returns `$MORPH_BIN` if set, otherwise the `morph` binary in the `target/<profile>/` directory above the test executable.
- **Run**: `cargo build -p morph-cli && cargo test -p morph-e2e --test cucumber`. A workspace-wide `cargo test` builds the binary itself.

Assertions cover the CLI (exit code, stdout and stderr content) and the disk (files under the workspace, including `.morph/objects/`, `.morph/refs/`, `.morph/prompts/`, `.morph/runs/`).

---

## Flows covered

1. **Init and status**: init, create a file, `morph status` lists it as new.
2. **Stage and commit**: create a file, `add`, `commit`; `log` shows the commit.
3. **Prompt create and materialize**: `prompt create` prints a hash; `prompt materialize` restores the content.
4. **Session recording**: `morph session record --prompt "..." --response "..."` prints a run hash; runs and traces exist on disk.
5. **Evidence-backed commit**: `commit --from-run`.
6. **Branch and checkout**: `branch feat`, `checkout feat`, commit; `log` and refs reflect the branch.
7. **Merge**: `merge_workflow.feature`, `behavioral_merge_workflow.feature`.
8. **Spec-first workflow**: `eval add`, commit with metrics, `eval gaps`, `eval show`.
9. **Rollup, pipeline extraction, team CI** (`certify`, `gate`).
10. **Cursor hook scripts**: `hook_scripts.feature` pipes JSON into the scripts under `morph-cli/assets/cursor/hooks/`.

Claude Code capture has no hook scripts and no Cucumber scenarios. Its cases are YAML specs: `morph-cli/tests/specs/agent_capture.yaml` and `setup_claude_code.yaml`.

---

## Multi-repo steps

- **Cucumber**: `Given a second morph repo at "<name>"` initializes a repo in a subdirectory. `When I run "..." in directory "<name>"` runs morph there.
- **YAML specs**: the `cwd` field on a step overrides the working directory (`morph-cli/tests/specs/remote.yaml`, `push_pull.yaml`).
