# Security and privacy

Morph records agent sessions. A recorded session contains what the
agent was told, what it said, and what its tools read and returned.
This document says what is recorded, where it is stored, what
`git push` and `morph push` carry, and how to remove something.

## What is recorded

Each agent session is stored as a `Run` (metadata and pointers) and a
`Trace` (the event log). A trace holds:

- The **prompts** you sent, in full.
- The agent's **reply text**, in full.
- Every **tool call**: tool name and input. Shell commands are tool
  calls.
- Every **tool result**: file contents the agent read, command output,
  search results.
- The **model id**, the agent version and token counts.

Current capture integrations impose no length cap on supported prompt text, replies,
tool arguments or results. The available content depends on what the upstream agent
emits. Claude Code capture skips thinking, image and bookkeeping blocks. Suite
historical exports withhold content by default and apply Suite's redactions when
the person requests content. Direct hook capture has no secret scanner.
Check each worktree's store before sharing it.

If the agent read your `.env`, its entire output may be in the trace. A prompt can
also exist as a shared prompt blob. Keep exports and downloads outside the worktree.
Earlier versions may have left raw hook payloads in `.morph/hooks/debug/`.

A Morph commit also stores a snapshot of the file tree, the metrics
attached to it, and `evidence_refs`: the hashes of the Runs and Traces
behind it.

If something must not be recorded, do not show it to an agent that
Morph is recording.

## Where it is stored

```
your-project/
  .git/
  .morph/
    objects/            # every object, by hash
    runs/ traces/ prompts/ ...   # per-type indexes; these hold copies
    refs/               # branches, tags, remote-tracking refs
    config.json         # policy, submode, instance id
    hooks/sessions/     # capture cursors: how far each transcript was read
    hooks/turns/        # delivery fingerprints and run references
    hooks/logs/         # capture.log
    PENDING_SESSIONS    # unacknowledged run IDs
    PENDING_BINDINGS.json  # reserved Git commits
    forgotten/          # markers left by `morph forget`
```

- `morph init` adds `.morph/` to Git's local exclude file, shared by linked
  worktrees. Inside each store, `.morph/.gitignore` covers all contents so
  project-level negations do not expose full copies in the indexes.
  `morph install-hooks` restores a missing file and updates the old
  objects-only template. It leaves custom files and symlinks alone.
- `.morph/` is plain JSON and is not encrypted. Any process running as
  you can read it, and so can anyone with a backup of the directory.
  The agent's own transcripts have the same exposure. Use disk
  encryption if you need encryption at rest.
- The Claude Code hooks are written to `.claude/settings.local.json` by
  default, which is kept out of git. `--scope project` writes them to
  `.claude/settings.json`, which teammates receive.

## What crosses the wire

### Git history

Ordinarily Git has only the code. Local exclusions do not protect files
already tracked, a forced add or custom rules inside the store. Check
`git ls-files -- .morph` before pushing. Morph's Git staging excludes the
root store. Its commit wrapper refuses staged additions or modifications
under `.morph/`. Plain Git remains under the committer's control. A copied
trace, prompt manifest or exported archive elsewhere in the tree is just
another file to Git.

### Explicit transfers

[JSONL](SESSION-STREAM.md) and Suite exports can contain entire tool
responses, IDs and execution context. Write them outside the repository.
`--metadata-only` on a Morph stream still reveals lengths, order and kinds.
On Unix, `session export -o FILE` and `inspect export -o FILE` publish an
owner-only file after completing the transfer. This includes evaluation
case JSON. Keep logs, shell redirects and browser downloads private.
Deleting a stored object cannot recall an exported copy.

### `morph push`: opt-in, a separate remote

```
morph remote add team you@server:repos/project.morph
morph push team main
```

No Morph remote exists until you add one. `morph push <remote>
<branch>` sends everything reachable from the branch tip:

- the commits and their file tree snapshots (so the remote holds the
  code as well),
- pipelines, the prompt blobs they reference and eval suites,
- every Run and Trace named in a commit's `evidence_refs`,
- measurement context and whole-commit certification annotations for
  reachable history, including late certifications at an unchanged tip.

A session that no commit on the branch references is not sent. There
is no filter: a session attached to a commit on the branch goes with
it. A pipeline can still reference the prompt after the trace is gone.
The filesystem store refuses to recreate a forgotten object. Trying to record
the exact same prompt after forgetting its blob fails. Each other copy of
its text in a trace or export still needs separate handling.

### `morph fetch` and `morph pull`

`morph fetch <remote>` downloads every branch on the remote with the
same closure. A teammate can then run `morph inspect show <hash>` and
read your prompts, replies and tool output.

## Recommended team setup

1. Code goes through your existing git remote.
2. Sessions go through a separate Morph remote. Give access only to
   people you would let read your editor history.
3. Agree on what gets pushed. If your traces often contain customer
   data or credentials, do not push automatically.
4. Protect the Morph remote at least as well as your secrets manager.

## `morph forget`

`morph forget <hash>` permanently removes a `Run`, a `Trace` or a
prompt `Blob` from the local store. Use it when a session captured a
credential, a sensitive file, or data you are obliged to delete.

Forget removes one object. The text of a session is in its **Trace**.
Forgetting only the Run leaves the Trace, and the text, in the store.
Use `morph prompt show <run-hash> --json` to find prompt hashes before deletion.
Each exact prompt can be shared by several runs. Check every trace that repeats
it, any older standalone blobs that combined prompts and replies, and any exports,
agent transcripts or backups. Forgetting a prompt leaves the text in traces.
Forgetting the trace leaves the prompt blob. Review both before sharing.

What it does:

1. Deletes the object and its copies in the per-type indexes.
2. Writes a `Tombstone` object (who, when, why) and a marker in
   `.morph/forgotten/`. The bytes are gone; the record of the deletion
   stays.
3. With `--remote <name>`, reminds you to push. The next successful
   `morph push <name> <branch>` to a filesystem remote sends the tombstone. The remote then
   deletes its copy, and each teammate's next `morph fetch` deletes
   theirs.

A commit whose `evidence_refs` names a forgotten hash stays valid. The
merge gate reads that reference as "no claim" and prints a warning.

What it refuses:

- Any other kind of object (commits, trees, file blobs, pipelines, eval
  suites, artifacts, trace rollups, annotations).
- A hash named in a commit's `evidence_refs`, unless you pass
  `--force`. It lists the commits first.
- A non-interactive call without `--yes`. Interactively you type
  `forget` to confirm. `--dry-run` shows the plan and deletes nothing.

What it does not do:

- **Reach copies already fetched.** A teammate who fetched the trace
  keeps it until their next `morph fetch` applies the tombstone.
  Backups and machines that never fetch again keep it.
- **Travel over SSH.** Tombstones propagate to Morph remotes addressed
  by filesystem path. A push to an SSH remote skips them with a
  warning. For an SSH remote, log in to the server and run
  `morph forget` there as well.
- **Edit a trace.** Forget is whole-object. You cannot remove one line.
- **Run through MCP.** It is a CLI command only.

`morph gc` is not a way to delete sessions. It removes unreachable
commits, trees, file blobs, pipelines and artifacts, and it never
deletes runs, traces, prompts or annotations.

### If a secret leaked into a trace

```
# 1. find the session and its trace
morph session list
morph session show <run-hash> --json
morph prompt show <run-hash> --json           # review locally before deleting

# 2. forget affected prompts and traces, then the run as needed
morph forget <prompt-hash> --remote team --reason "sensitive prompt"
morph forget <trace-hash> --remote team --reason "leaked db password; rotated"
morph forget <run-hash>   --remote team --reason "leaked db password; rotated"

# 3. send the tombstones (filesystem remotes only; see above for SSH)
morph push team main

# 4. rotate the secret
```

Step 4 is the one that protects you. Once a credential has been
shared, deleting it is not enough.

## What Morph does not do

- No redaction or secret scanning, at record time or at push time.
- No selective fetch. `morph fetch` downloads full branches, traces
  included.
- No encryption at rest.
- No transport security of its own. An SSH remote has OpenSSH's; a
  filesystem remote has that filesystem's permissions.
- No tombstones over SSH.

## Before you share traces with a team

1. Is the Morph remote separate from the git remote, with tighter
   access?
2. Have you looked at the sessions on the commits you are about to
   push? `morph show <commit>` lists them; `morph inspect show <hash>`
   prints one.
3. Do you accept that prompts, replies and tool output in those traces
   will be on every teammate's machine after `morph fetch`?
4. When someone leaves the project, their fetched copy stays with
   them. `morph forget` cannot recall it.

If you cannot answer these, keep the Morph remote private to yourself.

## See also

- [`SESSION-TRACKING.md`](SESSION-TRACKING.md): what a session is and
  how it reaches a commit.
- [`MORPH-AND-GIT.md`](MORPH-AND-GIT.md): how Morph runs alongside git.
- [`MULTI-MACHINE.md`](MULTI-MACHINE.md): Morph remotes, push, fetch,
  sync.
