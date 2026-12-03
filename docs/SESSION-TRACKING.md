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

Prompts and reply text are stored in full. A tool input or tool result
larger than 16 KiB is cut to 16 KiB; the event is marked
`truncated: true` and carries the original size. The model's thinking
blocks are never recorded.

## How a session reaches a commit

1. The agent integration records the session as it happens. For Claude
   Code, `morph setup claude-code` installs four lifecycle hooks
   (SessionStart, Stop, SubagentStop, SessionEnd) that run
   `morph capture claude-code`. Cursor and OpenCode use the hooks or
   plugin installed by `morph setup cursor` / `morph setup opencode`.
2. Sessions recorded since the previous commit wait.
   `morph status` shows `Agent sessions: N recorded since the last
   commit (the next commit carries them)`.
3. The next `git commit` (or `morph commit`) in this working tree
   attaches them. Their Run and Trace hashes become the commit's
   `evidence_refs`, and the agent is added to `contributors`.

A pull or a merge of other people's commits never takes local
sessions. A session that never gets a commit stays in the store until
you remove it with `morph forget`; `morph gc` does not delete it.

When you merge two branches with `morph merge`, the merge commit's
`evidence_refs` is the union of both parents'. A plain `git merge` is
mirrored without evidence of its own; the parents keep theirs.

## Reading sessions back

```bash
morph show HEAD                 # the commit, with its evidence_refs
morph session list              # recorded sessions
morph session show <hash> --with-trace
morph inspect recent            # recent traces, newest first
morph inspect show <hash>       # a Run's task structure, or a Trace's events
morph inspect summary           # totals for the repository
```

`morph visualize` shows the same data in a browser.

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

- [`MORPH-AND-GIT.md`](MORPH-AND-GIT.md): how Morph runs alongside git.
- [`SECURITY.md`](SECURITY.md): what is in a trace and what `git push`
  and `morph push` carry. Read it before you push to a Morph remote.
- [`EVAL-DRIVEN.md`](EVAL-DRIVEN.md): test metrics and acceptance cases.
- [`THEORY.md`](THEORY.md): the formal model.
