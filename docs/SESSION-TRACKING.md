# Session tracking

A diff and a commit message are not enough to review code an agent
wrote. The reviewer also needs the prompt. Morph records each agent
session and links it to the commit it produced.

Read [`SECURITY.md`](SECURITY.md) with this document. It says what is
in a recorded session and what leaves your machine.

## Why a diff is not enough

Review of human-written code assumes the committer can explain it.
When an agent wrote the code, the person who ran `git commit` often
cannot: they read the diff, judged it reasonable, and shipped it. The
diff shows what changed. The prompt and the trace show what was asked,
what the agent looked at, and what it ran to check its work.

With the session linked from the commit you can:

- **Review the request, not only the result.** Compare what was asked
  with what was changed.
- **Recover intent later.** The prompt is the closest thing to a spec
  for the change. It is stored as written and cannot be edited.
- **Trace a bug to its session.** `morph show <commit>` lists the
  sessions behind a commit. `morph inspect show <hash>` shows what
  happened in one.
- **Read one format across tools.** Claude Code, Cursor and OpenCode
  sessions are stored as the same object types in one place.

## What is recorded

A session is stored as a **Run** that points at a **Trace**. Both are
content-addressed objects in `.morph/`: the hash of the bytes is the
identity, and a stored object is never rewritten.

A Run is the receipt (abbreviated):

```json
{
  "type": "run",
  "agent": { "id": "claude-code", "version": "2.1.300" },
  "environment": { "model": "claude-sonnet-4", "version": "...", "parameters": {}, "toolchain": {} },
  "metrics": {},
  "trace": "46f82f6205ba..."
}
```

A Trace is the ordered event log. Each event has an `id`, a `seq`, a
timestamp, a `kind` and a `payload`. Claude Code capture writes these
kinds:

| Kind | Content |
| --- | --- |
| `user` | a prompt |
| `assistant` | the model's reply text |
| `tool_call` | a tool invocation and its input, shell commands included |
| `file_read` | a call to a tool that reads project content |
| `file_edit` | a call to a tool that changes a file |
| `tool_result` | what a tool returned |

Each user instruction with a text payload becomes a prompt blob. Whitespace
counts. A run's `pipeline` lists those hashes in order, including repetitions.
Reusing the instruction reuses its blob. Tool arguments, results, errors,
other roles, timestamps and the model response belong to the trace. New
recordings keep these fields at their full available length.

## Recording from a harness

Use one recorder. Initialize with `morph init --no-agent-capture` for a custom
harness. In the project directory, pipe JSON to stdin. This avoids
shell quoting, command length limits and exposing the transcript in argv.

```sh
morph session record --messages - --session-id build-29 --turn-id initial --model-name example --agent-id worker --json <<'JSON'
{"messages":[
  {"role":"user","content":"Retry failed uploads."},
  {"role":"tool_call","content":"read","metadata":{"name":"read","call_id":"c1","input":{"path":"upload.rs"}}},
  {"role":"tool_result","content":"fn upload() {}","metadata":{"call_id":"c1"}},
  {"role":"assistant","content":"Added retries."},
  {"role":"user","content":"Only on timeouts."},
  {"role":"assistant","content":"Restricted retries and added a timeout test."}
],"parameters":{"input_tokens":230,"agent_version":"2.3","model_version":"r8"}}
JSON
```

The example wraps the array with `parameters` for run metadata. The wrapper
is optional. Use `agent_version` and `model_version` for reported versions.
The recorder keeps both parameters and fills `agent.version` and
`environment.version`. An absent version is `unknown`. The recording binary
and worktree have separate fields, `morph_version` and `agent.instance_id`.

Each message needs `role` and string `content`. A timestamp and a
JSON object named `metadata` are optional. Put extra fields there, including
structured tool data. The recorder reserves `payload.text` for `content`.
Use matching `call_id` values for concurrent calls. Only `user` and `prompt`
events contribute to prompt identity. Other roles stay in the trace.

Check the exit status and save the JSON receipt. It contains `run`, `trace`,
`pipeline`, `prompts`, `session_id` and `queued`. It omits the conversation.
The MCP tool `morph_record_session` accepts the same messages and returns
structured references. Submit completed turns before committing. Independent
tasks can select runs explicitly or use separate worktrees.

### Retries, partial turns and late events

Give each new turn a stable ID. These commands deliver a turn in two parts.

```sh
morph session record --session-id build-29 --turn-id fix --messages - --json <<'JSON'
[{"role":"user","content":"Test it","metadata":{"message_id":"u1"}},
 {"role":"tool_call","content":"cargo test","metadata":{"parent_id":"u1","call_id":"t1"}}]
JSON
morph session record --session-id build-29 --turn-id fix --revision 1 --messages - --json <<'JSON'
[{"role":"tool_result","content":"Passed","metadata":{"call_id":"t1"}},
 {"role":"assistant","content":"All tests passed."}]
JSON
```

- Scope a turn ID to the agent, session and optional subagent. Revision zero
  is the default. Increment it for each group of **new** events. Store the
  returned run hashes in order. Each delta links to its `previous_run`.
  Use the same fields in `parameters` or MCP. For an independent occurrence
  of identical text use a fresh turn ID.
- An identical delivery with the same IDs returns the original receipt and
  `replayed: true`, even across a restart or commit. Changing the body under
  an accepted key fails. Retry protection is local to the recording store.
  Without a turn ID, each call has a fresh `capture.observation_id`.
  Two observations can have identical source and trace hashes, even down
  to the timestamps. They retain distinct run hashes in the queue.
- Inspect `capture.status` in the receipt or `environment.parameters.capture`
  on the run. A `partial` recording can include `missing_results`, other
  `gaps` or `malformed_offsets`. Set `parameters.partial` when a transcript
  is still arriving. A later delivery can complete a call. The earlier
  observation stays immutable.
- For intentionally withheld text, send empty content and
  `"metadata":{"withheld":["text"]}`. This records an omission without
  creating a prompt blob. Never send values for withheld fields. The
  `withheld` list remains visible even if other gaps make the status
  partial. `complete` means no gap was detected in the supplied data.
- The inspector marks gaps and links adjacent segments. Claude and Cursor
  report byte offsets. OpenCode counts events. The end is exclusive. A
  changed source prefix can produce a new overlapping snapshot marked
  `rotated`.

## Suite

To transfer historical sessions, ask Suite to export them.
Choose a new destination outside the project and Suite's state.

```sh
suite trace export NAME --format native --to "$HOME/session.jsonl" --content --json
morph session import --suite-native "$HOME/session.jsonl" --json
suite trace export NAME --format morph --to "$HOME/session.morph" --content
morph session import "$HOME/session.morph" --json
```

Choose one of the two export and import pairs. Native JSONL includes subagents
and permission decisions. Morph stores one run per exported session and keeps
each original record under `payload.suite`. The Morph folder represents main
thread turns. Morph resolves the placeholder hashes and leaves the source
files alone. Reimporting the same folder yields the same hashes. These runs
stay out of the pending queue. Use `morph commit --from-run RUN -m MESSAGE`
to attach a chosen historical run. This command stages files and commits.

Suite withholds content unless the person requests it. Its redactions
still apply. Metadata-only exports have no prompt text to materialize.
A fresh export can recover only bytes that the producer wrote.
Missing launch continuations and explicit cuts
appear in the import's capture report.

## How a session reaches a commit

1. The agent integration records the session as it happens. For Claude
   Code, `morph setup claude-code` installs four lifecycle hooks
   (SessionStart, Stop, SubagentStop, SessionEnd) that run
   `morph capture claude-code`. Cursor and OpenCode use the hooks or
   plugin installed by `morph setup cursor` / `morph setup opencode`.
2. Recorded turns stay pending until attached, including turns left out
   of an earlier selection. `morph status` shows `Agent sessions: N pending (see morph session status)`.
3. By default the next `git commit` (or `morph commit`) in this working tree
   attaches them. Their Run and Trace hashes become the commit's
   `evidence_refs`, and the agent is added to `contributors`.

### Selecting and recovering receipts

Use the returned **run** hashes, in order, for the turns behind a change.
Unselected turns stay pending. For Git's normal staging semantics add
`--staged` to `morph commit`. Without it the command stages the whole tree.

```sh
morph session status --json
git add src/upload.rs
morph commit --staged --session "$FIRST" --session "$SECOND" -m "Retry uploads" --json
morph session status "$FIRST" --json
```

Plain Git accepts a comma-separated list through `MORPH_SESSIONS`. Use
`MORPH_SESSIONS=none git commit …` or `morph commit --no-sessions …` to
skip automatic attachment. An explicit `--from-run` still contributes its
evidence. For MCP use the array `sessions` on `morph_commit` and
`morph_session_status` for lookup. An empty array disables automatic selection.
Coordinate access to the shared Git index or use separate worktrees for
concurrent file changes.

`morph session status RUN --json` reports the queue, any reservation and the
published commits containing that receipt. A run's own `commit` field names
the base it was recorded on. If a mirror failed after Git succeeded, run
`morph reference-sync` on that branch. Reservations are tied to the original
Git SHA and removed after verifying the published Morph commit includes
the run. If Git's hook never executed, recover before another commit with
`morph reference-sync --session RUN` at the unmirrored Git HEAD. The command
refuses to replace a different published association. An amend or rebase
retains conversation evidence. Evaluate the rewritten tree again.

When an external program commits with hooks disabled, keep each Git ID
together with its ordered runs. Before ordinary sync, use
`morph reference-sync --bindings - --json` with the
[batch format](HARNESSES.md#when-another-program-publishes-several-git-commits).
A retry checks the stored source and trace. A failed verification means
the harness must investigate the missing or altered object before counting
the receipt as delivered.

A pull or a merge of other people's commits never takes local
sessions. A session that never gets a commit stays in the store until
you remove it with `morph forget`; `morph gc` does not delete it.

When you merge two branches with `morph merge`, the merge commit's
`evidence_refs` is the union of both parents'. A plain `git merge` is
mirrored with the available parent references. A two-parent mirror can carry both original runs and no measurement of the combined result.

## Reading sessions back

```bash
morph prompt log -n 10          # first-parent history, skipping commits without prompts
morph prompt show HEAD --json   # ordered prompt text and available links
morph prompt diff HEAD~1 HEAD   # compare by name or position
morph prompt show HEAD --recorded --json  # read recorded turns behind named prompts
morph show HEAD                 # the commit, with its evidence_refs
morph session list              # recorded sessions
morph session show <hash> --with-trace --json
morph inspect recent            # recent traces, newest first
morph inspect show <hash>       # full events from a Run or Trace
morph inspect summary           # totals for the repository
```

For a terminal audit, `morph inspect show RUN` prints the complete text
and additional structured fields of every event in order. It escapes control
characters in text, leaving tabs and newlines readable. `inspect show all`
does this for every run in the store. Use `inspect recent` for an overview.

For the recorded session, read `trace_data.events` in the JSON output. The
`trace` field remains the hash. `morph show TRACE` gives the trace object
alone. Use `morph session events RUN --offset 0 --limit 25 --json` to page
through a large trace, or `morph_session_events` from MCP.
[Portable history](SESSION-STREAM.md) covers JSONL exports, metadata-only
transfers and import checks. The other `session export` modes build evaluation
cases. The `agentic` mode includes ordered events. A selected run with
a missing or corrupt trace fails the export and leaves an existing output
file intact. Filter with `--model` or `--agent` to select a subset before
reading the traces.

`morph serve` starts a local inspector at `http://127.0.0.1:8765`.
Use `morph serve --port 0` to pick a free port and read the printed URL.
Choose a branch and commit. **View prompts** shows the source. A run lists
the commits that cite it along the selected first-parent history. For links
on other branches use `morph session status RUN --json`. The **pending**
badge reflects the local queue when you loaded the page.

Use **Open trace** to inspect the original activity. Search for a call ID to
see the matching request and result. The search includes collapsed events
and nested tool data. Use **Event type** to narrow the list. Search stays
in the browser. **Download trace JSON** retrieves the complete stored trace
even when the view is filtered. For a large trace that exceeds the browser's
memory, use `morph session events`.

Only events delivered by the integration are available. Claude Code capture
excludes private thinking, images and bookkeeping. Cursor can fall back to
the submitted prompt and reply when the transcript is missing. Cursor and
OpenCode skip a verified, previously recorded prefix of a growing transcript.
Runs can overlap after edits, compaction or ambiguous delayed writes. Cursor
uses generation IDs when available. OpenCode persists its prefix digest across
restarts. For precise turn boundaries use explicit IDs on stdin.

## Why the agent's own transcript is not enough

Each agent already writes a transcript to disk, and tracing backends
and LLM observability services record model calls. They answer other
questions.

| Property | Agent transcript on disk | OTEL / LLM observability | Morph |
| --- | --- | --- | --- |
| Linked to a specific commit | no, by timestamp at best | no, by tag at best | yes, `evidence_refs` |
| Content-addressed | no | no | yes |
| Same shape across agents | no | varies | yes |
| Stays on your machine by default | yes | no | yes |
| Shared with the team | no | yes | opt-in, `morph push` |

Use an observability service for a production LLM workload. Morph
answers one question: which session produced this commit.

## See also

- [Harness guide](HARNESSES.md) for a working recorder, explicit staging and receipt verification.
- [`MORPH-AND-GIT.md`](MORPH-AND-GIT.md): how Morph runs alongside git.
- [`SECURITY.md`](SECURITY.md): what is in a trace and what `git push`
  and `morph push` carry. Read it before you push to a Morph remote.
- [`EVAL-DRIVEN.md`](EVAL-DRIVEN.md): test metrics and acceptance cases.
- [`THEORY.md`](THEORY.md): the formal model.
