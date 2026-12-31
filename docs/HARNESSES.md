# Driving Morph from a coding harness

Use one recorder per turn. The harness knows which prompt produced a change,
which checkout ran it and when the last tool call finished. Send those facts
directly. People can audit the result later without running the harness.

## Make one checkpoint

Initialize each Git worktree once with `morph init --no-agent-capture`. In a
disposable project with Git author information configured, this Python
example records a turn and commits only the selected turn and Git index.

```python
import json
import pathlib
import subprocess


def morph(*args, body=None):
    data = None if body is None else json.dumps(body).encode()
    return json.loads(subprocess.check_output(["morph", *args, "--json"], input=data))


pathlib.Path("answer.txt").write_text("42\n")
turn = morph(
    "session", "record", "--messages", "-",
    "--agent-id", "worker", "--model-name", "example",
    "--session-id", "job-42", "--turn-id", "step-1",
    body=[
        {"role": "user", "content": "Write 42 to answer.txt.\n"},
        {"role": "tool_call", "content": "write",
         "metadata": {"call_id": "c1", "input": {"path": "answer.txt", "text": "42\n"}}},
        {"role": "tool_result", "content": "ok", "metadata": {"call_id": "c1"}},
        {"role": "assistant", "content": "Wrote answer.txt."},
    ],
)
assert turn["capture"]["status"] == "complete"
run = turn["run"]
subprocess.run(["git", "add", "--", "answer.txt"], check=True)
checkpoint = morph("commit", "--staged", "--no-auto-run", "--session", run,
                   "-m", "Write the answer")
link = morph("session", "status", run)
assert not link["queued"]
assert any(c["hash"] == checkpoint["hash"] for c in link["commits"])
print(checkpoint["git_origin_sha"], checkpoint["hash"], run)
```

To audit a checkpoint, read `morph head --json`, `morph log --json` or the
`head` field of `morph status --json`. They report the same `pipeline`,
`evidence_refs`, `git_origin_sha` and effective metrics. Use `morph prompt
show HEAD --json` for authored prompts and add `--recorded` for the
recorded instructions. A commit can reference several runs and traces.

A project with required metrics also needs evidence. Add `--from-run EVAL_RUN`
or `--metrics JSON` with the required values. [Pin the protocol](MEASUREMENTS.md)
for comparable results. A pasted model claim that tests passed is just text.

- **Delivery.** Store the original request and the receipt. Reuse the same
  agent, session, subagent, turn ID, revision and body for a retry. Keep a
  fresh ID for a new occurrence of a repeated instruction. Without these
  IDs each submission counts as a new observation, including a repeated
  transcript with identical timestamps. Turn IDs are local to a store.
- **Coverage.** Send every available permitted message in order, including
  context, system or developer instructions, intermediate replies, tool
  arguments, results, errors, timestamps and IDs. Use `metadata` for the
  producer's structured fields, including unrecognized ones. Only `user`
  and `prompt` text enters the recorded prompt list. Include reported
  `agent_version` and `model_version` in the optional `parameters` object.
  When absent, both versions appear as `unknown`. Read the
  [message and gap contract](SESSION-TRACKING.md#retries-partial-turns-and-late-events).
  A complete report means Morph detected no gap in what it received.
- **Late data.** Start at revision zero. Deliver only the new messages at
  `--revision 1`, then 2 and so on. Each delivery has its own run. Wait for
  the final result when possible. Pass `--session RUN` once per receipt in
  source order. A later correction needs a new checkpoint or an explicit
  history rewrite.
- **Staging.** `--staged` uses Git's index, including anything already there.
  Inspect `morph status --json` under `git`. The default `morph commit` stages the whole working tree. `--no-auto-run`
  suppresses both the configured command and automatic selection of the last
  test run. `--no-sessions` disables automatic attachment. A supplied
  `--from-run` still contributes its evidence. A prompt-only commit is valid.
- **Concurrency.** Give each independent writer its own initialized Git
  worktree. Git hooks are shared by linked worktrees. Morph state, pending
  runs and Git indexes are local to each checkout. Selecting runs in a
  shared checkout protects attribution but cannot separate two writers
  changing the same files or index.

## Recover before retrying a commit

Read `morph session status RUN --json`. If `commits` already includes the
intended Git SHA, the receipt is attached. A merge or rewrite can add more
than one match. If `reserved_for` is set, run `morph reference-sync` on
the branch containing that SHA and check again. A missing post-commit hook
can leave an unreserved run. While the intended Git commit is still the
unmirrored tip, use `morph reference-sync --session RUN`. Repeat the flag in
the original order for more than one receipt. A retry of
`session record` is idempotent with IDs. A second `commit` creates a commit.

Before relying on plain Git, check `reference.hooks` in `morph status --json`.
If the needed observer is missing or managed by another program, use
`morph commit --staged` or verify the [hook integration](reference-mode.md#projects-that-manage-their-own-hooks).

For plain Git with the installed hooks use `MORPH_SESSIONS="$a,$b" git commit
-m "Subject"` or `MORPH_SESSIONS=none` to leave the queue alone. By default a
new local commit takes available pending runs. Automatic selection leaves
damaged or unreadable runs pending. An explicit selection fails if any
requested trace or source is missing or changed. Post-commit hooks run after
Git succeeds and cannot roll Git back. Check the receipt even on Git success.

### When another program publishes several Git commits

Some harnesses disable project hooks when committing. Have the writer save
the full Git ID with each turn receipt.
Send the associations **before** plain sync, backfill or another commit can
mirror that part of history. The writer must know the mapping. Queue order
and timestamps alone cannot establish it.

For example, suppose the writer made a change, a maintenance commit with
no session, then a change based on two turns. Reuse the Python helper above,
with the full Git IDs and run hashes saved by the writer.

```python
rows = [
    {"git_sha": first_sha, "sessions": [first_run]},
    {"git_sha": maintenance_sha, "sessions": []},
    {"git_sha": last_sha, "sessions": [second_run, third_run]},
]
result = morph("reference-sync", "--bindings", "-", body=rows)
assert result["git_origin_sha"] == last_sha
for sent, saved in zip(rows, result["bindings"], strict=True):
    assert sent["git_sha"] == saved["git_sha"]
    assert sent["sessions"] == saved["sessions"]
    print(saved["git_sha"], saved["hash"])
```

The array lists consecutive first-parent commits, oldest first, ending at
the current Git HEAD. A file path can replace `-`. Use full IDs throughout.
Each receipt can appear once. Check the IDs before sending the batch. Morph
validates the list and selected evidence before reserving the pending runs.
A prior binding must match exactly. A stale tip, an unknown receipt or a
different published association fails. A row with `[]` leaves local sessions
alone. A merge can still inherit evidence from its parents.

After an interrupted sync, resend the same array while HEAD still matches.
A successful retry returns the same Git and Morph IDs. `sessions_attached`
counts newly published receipts, including recovered reservations. Check
`bindings` for all confirmed links. If Git advanced, verify each receipt
and extend the list through the new tip with the writer's actual mappings.

## MCP

Launch `morph-mcp` with `MORPH_WORKSPACE` set to the checkout, or supply
`workspace_path` per tool. Read `structuredContent` on success. For a text-only
client the recording receipt follows the short acknowledgment.

| Tool | Arguments and result |
| --- | --- |
| `morph_head`, `morph_log`, `morph_show` | Read the current checkpoint or history. Pass `hash` to `morph_show` to retrieve a specific object. |
| `morph_status` | Check `git.staged`, `git.unstaged`, `git.untracked` and `git.unmerged`. `staging` is the separate Morph index. |
| `morph_eval_run` | Pass `command` as an argument array. Check `success` and `exit_code` before using `metrics` or `run`. |
| `morph_record_session` | Pass `messages`, `agent_id`, `model_name`, `session_id`, `turn_id` and optional `revision` and `parameters`. Save `run`, `trace`, `pipeline` and `prompts`. |
| `morph_session_status` | Omit `run` for pending receipts. Supply it for all published links. |
| `morph_reference_sync` | Omit arguments for ordinary catch-up. Pass `bindings` as the array above to associate receipts with existing Git IDs. Use `backfill:true` separately. |
| `morph_git_stage` | Pass `paths` as an array of literal paths. Check `morph_status` for pre-existing Git staging. |
| `morph_commit` | Use `{"message":"Write the answer","git_staged":true,"sessions":["RUN"]}`. Supply `from_run` or `metrics` and `measurement` when appropriate. No automatic test execution. |
| `morph_prompt_show`, `morph_prompt_diff` | Pass `revision` or `from` and `to`. Use `recorded:true` for recorded conversations behind a [named snapshot](NAMED-PROMPTS.md). |
| `morph_session_events` | Pass `run` and optional `offset` and `limit`. Follow `next_offset` until null. |
| `morph_comparison`, `morph_gate` | Inspect the frozen targets and the current policy decision separately. |

For compatibility, `morph_init` only creates the store. `morph_stage`,
`morph_commit` without `git_staged:true`, `morph_branch` and `morph_merge`
operate on Morph state. `morph_checkout` can restore files while leaving Git
HEAD unchanged. Use the CLI for Git hook installation, switching Git branches
and Git-backed merges.

For large transfers use the [streaming format](SESSION-STREAM.md).
For earlier sessions, Morph can also [import Suite exports](SESSION-TRACKING.md#suite).
Before sharing, review [what leaves the checkout](SECURITY.md).
