# Transferring large sessions

Use JSON Lines to exchange historical runs. Use the session recorder for live
turns that should be included in a commit. Both preserve the values the
producer made available.

## Copy selected runs

In the sending repository, pass receipt hashes in the desired order. Include
earlier runs if a late result refers to a previous turn. Use `--all` in place
of the run flags to select the entire local history, oldest local write first.

```sh
morph session export --mode jsonl --run "$first" --run "$second" -o ../sessions.jsonl
```

In the receiving repository, import from the file or from a pipe.

```sh
morph session import ../sessions.jsonl --json
morph session import - --json < ../sessions.jsonl
```

Both commands return the same hashes. An import never queues a turn or
moves a branch. Use `--jsonl` when the filename lacks a `.jsonl` extension.

**Treat a full export like a copy of the source conversation.** It can include
tool arguments, credentials, local paths and model context. The sender
writes `-o` privately on Unix. For a pipe or shell redirection the caller
controls the destination. Use `--metadata-only` for an export containing
event positions, familiar role names, text and payload lengths, and attachment
sizes. This omits original IDs, hashes, timestamps, arbitrary labels, body
text and environment values. Unknown roles become `other`. Counts, sizes
and ordering can still reveal information. Imported summaries have new
object IDs, no prompt references, and a `withheld` capture report.

## Read incrementally

```sh
morph session events "$run"                      # one complete event per line
morph session events "$run" --offset 0 --limit 25 --json
```

Offsets count events from zero within this immutable run. A producer's
sequence numbers can repeat. With `--json`, read `events` and pass
`next_offset` on the next request until it is null. The MCP tool
`morph_session_events` takes the same run, offset and limit, defaulting to
32 events. No field is shortened. A page reads through the skipped prefix
and stops at its boundary. A complete scan checks the trace hash at EOF.
Check the command's exit status before accepting the output. Morph reads
compact trace objects one event at a time. An older, indented object may
require loading the full trace to check its canonical hash.

## Wire format v1

The stream is UTF-8. Each line is one JSON object ending in LF. `record`
selects the following variants. The order is part of the format.

1. A `header` names `format` = `morph-sessions`, `version` = 1, `content`
   = `full` or `metadata`, and `objects` = `git-sha256` or legacy `sha256`.
2. A full run starts with `run` containing its `hash` and the untagged
   [Run](v0-spec.md#46-run) object under `run`. Next comes a `pipeline`
   containing the untagged `pipeline`. Each prompt reference, including
   repeats, has one `prompt` with its untagged `blob`. Each output artifact
   has one `attachment` with its `hash`, canonical JSON length `bytes` and
   tagged `object` of type artifact or blob. Events follow as `event` with
   a zero-based `index` and the full `event` object.
3. For metadata only, a `summary` with `attachments` as an array of lengths
   replaces the run and its dependencies. Each `event_size` carries `index`,
   `kind`, optional UTF-8 text length `bytes` and `payload_bytes`.
4. Every run ends with `end` carrying the count `events`. Repeat for each run.
5. The last line is a `footer` carrying the count `runs` and the lowercase
   hexadecimal `sha256` of all preceding bytes including their LF characters.

The importer checks ordering, counts, dependencies, object hashes and the
footer before publishing. A checksum detects damage. It does not establish
who created a recording or whether a producer exposed every event. Files
are staged privately inside `.morph`. Reimport after a disk error is safe.
A retired object blocks restoration. A full transfer requires compatible
hash formats. Upgrade a legacy store first. Commit, evaluation suite and
prior run IDs are references only. The transfer does not copy a branch,
dereference paths in payloads, read linked files or execute instructions.

Memory use depends on the largest record, including any prompt, attachment
or event, plus run and source references. Trace arrays are read and rebuilt
incrementally. Allow disk space for staging and the store's separate trace
index. The interactive `session show --with-trace` command still constructs
a complete document.

## Import a Suite native export

The [Suite workflow](SESSION-TRACKING.md#suite) uses the person's existing export
permission. Run `morph session import --suite-native FILE --json` to import one
or more native sessions. The reader also accepts stdin. Each session yields
one historical run, preserving each original record exactly once under
`payload.suite`. This includes subagent calls, task prompts, permission
decisions, source offsets and any redactions. Filter events with that key to
recover the source records. Morph also projects user text blocks, assistant
text, tool inputs and results into normal events. Tool results use their own
offsets. User follow-ups and the terminal result can also carry their own
offsets. Multi-part launch instructions become a system event when all
parts are available. Task prompts generated by an agent remain evidence.

Suite resolves references at export time. Missing references, omitted record
types, incomplete launch instructions, cut frames and open turns are reported
as gaps. Check `capture.status` before relying on a complete turn. A metadata-only export supplies
no text to restore. Suite's native format lacks an end marker and a transfer
checksum. A missing suffix of whole records may go undetected. For subsequent
transfers, export the imported runs in Morph JSONL.
