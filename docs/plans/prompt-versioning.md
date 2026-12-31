# Prompt versioning review and plan

Reviewed against Morph 0.50.4. Updated for 0.52.0 on 2026-12-31.

## Verdict

Morph can now answer **which instructions were recorded for this commit, and what happened when the agent followed them?** A harness can record a turn, keep its receipt and commit with Git. An auditor can recover the exact text, compare instructions across branches and inspect or export the corresponding events.

The unit of source is a text prompt. Its identity survives changing the model or receiving a different answer. A sequence of prompt hashes describes the instructions for a run or a commit. Repeated uses count. A commit records the prompts attached at that point in history. To recover the history of a branch, walk its commits. A file snapshot remains useful for verifying and recovering the actual output of a nondeterministic run.

For observed conversations the source is the ordered list of user instructions.
For editable projects it can also be a [manifest of named prompts](../NAMED-PROMPTS.md)
that survives ordinary file changes and reconciles across branches. The
recorded executions remain available separately. This lets a person audit
the difference between what was authored and what the model actually saw
through the integration. No trace can establish the contents of a request
that the producer withheld.

## Findings and changes

| Area | What could go wrong in 0.50.4 | Behavior in this implementation |
| --- | --- | --- |
| Source identity | Manual prompts, recorded sessions and pipeline extraction used different blob shapes. Runs could have identity pipelines, and extraction used one instruction. | `prompt create` and capture share the exact text body. Each user or prompt text event contributes one ordered reference. The run and its default commit pipeline retain those references through filesystem sync. |
| Capture | Cursor clipped text at 2,000 characters. OpenCode capped several fields and could miss same-length revisions. Claude Code clipped blocks and replaced write content with a byte count. | Supported text, inputs, edits, results and errors survive without those limits. New CLI ingestion uses stdin, including structured metadata. The Claude reader serializes callbacks per session. |
| Harness | Shell arguments imposed their own limit. Some recording paths bypassed the queue. Mixed human and JSON output made trace retrieval fragile. | CLI and MCP return references. Use `session show RUN --with-trace --json` for one document or `show TRACE` for the trace alone. The agentic evaluation export retains event payloads. |
| Historical imports | Importing an exported folder required manual hash substitution. | Morph checks file names and event counts, computes hashes and leaves historical runs out of the live queue. [Native imports](../SESSION-STREAM.md#import-a-suite-native-export) also preserve subagent and permission records. |
| Audit | A person had to walk raw object references. | Use `prompt log`, `prompt show` and `prompt diff`. The [inspector](../SESSION-TRACKING.md#reading-sessions-back) links commits to source and evidence, expands tool payloads and downloads trace JSON. |
| Privacy | Larger records increase the cost of accidental sharing. A forgotten object could be copied back. | New filesystem objects and full index copies are published privately. Filesystem sync handles tombstones even at an unchanged branch tip. A local write cannot recreate a retired hash. Removal is per object. |
| Comparisons | A preview could disagree with the gate on lower-is-better metrics or later certifications. The paper implied that rerunning a pipeline gave a fixed score. | Previews respect direction and updated scores. The [paper](../morph-paper.tex) proves the comparison for fixed, comparable records and one measured result projected onto surviving parent metrics. |

## Operating contract

- [Drive the recorder from a harness](../HARNESSES.md). Select one recorder per turn. Submit completed turns before committing and retain their receipts. Give retries the same IDs. Check `capture.status` and `morph session status RUN --json` after publication. Choose the runs and stage files explicitly when sharing a checkout.
- A run records what the producer supplies. Include system and developer messages, context, tool arguments, correlation IDs, results, errors and model identifiers when available and permitted. Other roles stay in the trace. The source sequence contains only user and prompt text. An upstream omission, redaction or truncation cannot be reversed. Older trace-only prompts can have a null source hash. Recover clipped records by reimporting the original complete transcript if available.
- Claude Code reads incremental transcript segments and skips private thinking, images and bookkeeping. A mid-turn commit may only include the events written so far. Cursor can fall back to a prompt and reply when its transcript is incomplete. Cursor and OpenCode omit a verified unchanged prefix on append. Edits, late transcript writes and lost checkpoints can produce overlapping snapshots. OpenCode uses a persisted digest to resume after a restart. An initialized linked worktree has its own queue and store. A selection identifies which runs the committer associated with a change. It cannot establish which task caused each edit.
- For historical transfer use the native export with explicit content access for the full indexed event stream, including subagents and permission activity. Its Morph export projects main-thread turns. Both follow Suite's redaction and access rules. Metadata-only exports create no substitute prompt. Check [the setup and export commands](../SESSION-TRACKING.md#suite).
- Human log subjects and previews are summaries. JSON and object retrieval carry full stored text. Prompt log follows first parents. Diff compares stable names when available, otherwise positions. Branches, `HEAD~N`, `HEAD^2` and unambiguous `git:<id>` references work for review. A merge may include inherited evidence from both parents, without a meaningful global execution order. Inspect the parents for origin. An explicit pipeline can differ from the recorded conversation.
- Keep the store and downloaded files private. Full tool output can contain secrets. Read [the deletion and sharing rules](../SECURITY.md) before pushing. A prompt may also occur inside several traces, and SSH remotes do not implement filesystem tombstone propagation.

## Verification

[CLI regression tests](../../morph-cli/tests/specs/prompt_history.yaml) exercise whitespace, Unicode, repeated prompts, multiple runs, Git hooks, sync, deletion, concurrent callbacks, Suite import and export fidelity. [OpenCode](../../morph-cli/tests/opencode.test.ts) runs the installed plugin with a simulated SDK. [Suite native import tests](../../morph-cli/tests/specs/suite_native.yaml) cover structured historical records. [Trace audits](../../morph-cli/tests/specs/trace_audit.yaml) exercise complete event output, older indented records and closed pipes. [Harness status](../../morph-cli/tests/specs/harness_status.yaml) checks staging, source and evidence links, and failed commands.

Cross-project checks used synthetic sessions in disposable repositories.

- Native imports matched all 164 records in 16 Suite scenarios with content
  enabled and again without it. A separate export from a synthetic Suite
  stream recovered four values of 16,777,218 bytes each, including a typed
  tool result. The normal index kept its size limits.
- The [browser check](../../morph-cli/tests/inspector.cjs) covered desktop and
  mobile rendering, pending turns, navigation, local search, typed results,
  long text containing markup and the full JSON download under a filter.

These checks cover synthetic input. Live agents may expose different data.

A synthetic 64 MiB trace made of 64 KiB tool results transferred between two
stores with byte-identical trace objects. In the optimized Linux build, export,
import, terminal inspection, prompt retrieval and last-page retrieval each
peaked below 9 MiB resident memory for both the 1 MiB and 64 MiB fixtures.
This is a measurement for those fixtures. One large event can require much
more memory.

## Completed implementation plan

All five work items have acceptance tests. The links below point to the
behavioral cases used to check them.

| Goal | Implemented contract | Verification |
| --- | --- | --- |
| Make capture gaps visible | Stable session, turn and revision IDs allow retries. Independent deliveries stay distinct even when their timestamps match. Reports distinguish partial and withheld content, rotation, missing tool results and malformed records. | [Capture integrity](../../morph-cli/tests/specs/capture_integrity.yaml), [MCP stdio](../../morph-mcp/tests/stdio.rs) |
| Make attribution recoverable | Explicit receipt selection, per-worktree reservations, acknowledgment after publication and recovery at one or several known Git IDs. Amend and rebase retain recorded source. | [Attribution](../../morph-cli/tests/specs/session_attribution.yaml), [linked worktrees](../../morph-cli/tests/specs/worktree_capture.yaml), [hook coverage](../../morph-cli/tests/specs/git_hook_coverage.yaml) |
| Transfer large histories | Versioned [JSONL](../SESSION-STREAM.md), event paging, metadata-only transfer, dependency checks and a final digest. Native Suite imports retain each exported record. | [Streams](../../morph-cli/tests/specs/session_stream.yaml), [Suite native](../../morph-cli/tests/specs/suite_native.yaml) |
| Reconcile prompt edits | Named snapshots support order-aware three-way edits and require explicit resolution of divergent text or ordering. Both branches retain execution evidence. | [Named prompts](../../morph-cli/tests/specs/named_prompts.yaml), [revisions](../../morph-cli/tests/specs/prompt_revisions.yaml) |
| Pin comparison evidence | The [comparison](../MEASUREMENTS.md) freezes observations, protocols, sources, units, denominators, directions, retirements and targets. An unmeasured merge has no result scores. | [Measurements](../../morph-cli/tests/specs/measurement.yaml) |

## Boundaries to keep visible

- Delivery deduplication and reservations are local. Git and Morph publish
  separately. After a lost callback, verify the receipt before another commit.
  Writers that disable Git hooks must retain the Git IDs and supply the
  [associations](../HARNESSES.md#when-another-program-publishes-several-git-commits)
  before the commits have been mirrored.
- The JSONL reader processes events individually. A single enormous event
  still needs memory for that event. The full-document and browser views can
  require memory for a whole trace. Suite's own native format lacks a footer.
- Names are author-supplied identity. A clean text merge cannot settle a
  disagreement in meaning. Re-evaluate the combined result.
- Matching protocol identifiers describe the evaluator's claim. They cannot
  demonstrate that the evaluator executed the stated program or establish
  a statistical guarantee across future runs.
