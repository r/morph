#!/usr/bin/env bash
# Cursor beforeSubmitPrompt, afterAgentResponse and stop share this recorder.
# Only metadata goes into diagnostics. Pending input survives a failed record.
set -e
umask 077
exec 3<&0
python3 - "$@" <<'PY'
import fcntl, hashlib, json, os, subprocess, sys, tempfile, uuid
from datetime import datetime, timezone
from pathlib import Path

hook = sys.argv[1] if len(sys.argv) > 1 else "afterAgentResponse"
try:
    with os.fdopen(3, encoding="utf-8") as f:
        payload = json.load(f)
except json.JSONDecodeError:
    sys.exit(0)

cid = payload.get("conversation_id") or "unknown"
if not isinstance(cid, str) or any(c in cid for c in "/\\\r\n\0"):
    sys.exit(0)
now = datetime.now(timezone.utc).isoformat()
READ = {"Read", "Grep", "Glob", "SemanticSearch"}
EDIT = {"StrReplace", "Write", "EditNotebook", "Delete"}

def message(role, text, ts=None, **metadata):
    return {"role": role, "content": text if isinstance(text, str) else json.dumps(text),
            "timestamp": str(ts) if ts else None, "metadata": metadata}

def tool(part, ts):
    name = part.get("name") or "unknown_tool"
    args = part.get("input", {})
    fields = args if isinstance(args, dict) else {}
    encoded = json.dumps(args, ensure_ascii=False)
    meta = {"name": name, "input": encoded}
    if part.get("id") or part.get("call_id"):
        meta["call_id"] = part.get("id") or part["call_id"]
    kind, text = "tool_call", encoded
    if name in READ or name in EDIT:
        kind = "file_read" if name in READ else "file_edit"
        meta["path"] = (fields.get("path") or fields.get("file_path") or fields.get("target_notebook")
                        or fields.get("glob_pattern") or fields.get("pattern") or "")
        if name == "Write" and isinstance(fields.get("content"), str):
            meta["new_content"] = fields["content"]
    elif name == "Shell":
        text = fields.get("command", encoded)
    elif name == "Task":
        text = fields.get("description") or fields.get("prompt") or encoded
    elif name == "CallMcpTool":
        text = f"{fields.get('server','')}/{fields.get('toolName','')}"
        meta["name"] = "mcp:" + str(fields.get("toolName", ""))
    return message(kind, text, ts, **meta)

def result(part, ts):
    value = part.get("content", part.get("output", ""))
    meta = {}
    def permitted(v):
        if isinstance(v, dict) and v.get("type") in ("image", "document", "thinking", "redacted_thinking"):
            meta["withheld"] = ["content_block"]
            return {"type": v["type"]}
        return v
    if isinstance(value, list):
        value = [permitted(v) for v in value]
        text = "\n".join(v["text"] if isinstance(v, dict) and isinstance(v.get("text"), str)
                         else v if isinstance(v, str) else json.dumps(v) for v in value)
    else:
        value = permitted(value)
        text = value if isinstance(value, str) else json.dumps(value)
    if not isinstance(value, str):
        meta["content"] = value
    if part.get("tool_use_id") or part.get("call_id"):
        meta["call_id"] = part.get("tool_use_id") or part["call_id"]
    if part.get("is_error") or part.get("error") is not None:
        meta.update(is_error=True, error=part.get("error", text))
    return message("tool_result", text, ts, **meta)

def skip_recorded(stream, previous, state):
    # Verify the bytes before the saved offset. Rewritten or compacted
    # transcripts need a fresh read even if their lengths did not change.
    digest = hashlib.sha256()
    remaining = previous.get("offset", 0)
    if not remaining:
        return digest
    while remaining > 0:
        chunk = stream.read(min(remaining, 65536))
        if not chunk:
            break
        digest.update(chunk)
        remaining -= len(chunk)
    if remaining == 0 and digest.hexdigest() == previous.get("digest"):
        return digest
    state["rotated"] = True
    stream.seek(0)
    return hashlib.sha256()

def transcript(path, previous, state):
    if not path:
        state["partial"] = True
        return
    try:
        with open(path, "rb") as stream:
            digest = skip_recorded(stream, previous, state)
            state["source_start"] = stream.tell()
            state["offset"] = stream.tell()
            for line in stream:
                start = state["offset"]
                try:
                    entry = json.loads(line)
                except (UnicodeDecodeError, json.JSONDecodeError):
                    if not line.endswith(b"\n"):
                        state["partial"] = True
                        break
                    entry = None
                digest.update(line)
                state["offset"] = stream.tell()
                if not isinstance(entry, dict):
                    if line.strip():
                        state.setdefault("malformed_offsets", []).append(start)
                    continue
                msg = entry.get("message") or entry
                if not isinstance(msg, dict):
                    state.setdefault("malformed_offsets", []).append(start)
                    continue
                role = msg.get("role") or entry.get("role") or entry.get("type") or "unknown"
                ts = entry.get("timestamp") or msg.get("timestamp")
                parts = msg.get("content", [])
                if isinstance(parts, str):
                    parts = [parts]
                if not isinstance(parts, list):
                    state.setdefault("malformed_offsets", []).append(start)
                    continue
                source = {
                    "source_offset": start,
                    "message_id": msg.get("id") or entry.get("uuid"),
                    "record_id": entry.get("uuid"),
                    "parent_id": entry.get("parentUuid") or msg.get("parentId") or msg.get("parent_id"),
                    "generation_id": entry.get("generation_id") or msg.get("generation_id"),
                }
                for index, p in enumerate(parts):
                    if isinstance(p, str):
                        event = message(role, p, ts)
                    elif not isinstance(p, dict):
                        continue
                    elif p.get("type", "text") == "text" and "text" in p:
                        event = message(role, p["text"], ts)
                    elif p.get("type") == "tool_use":
                        event = tool(p, ts)
                    elif p.get("type") == "tool_result":
                        event = result(p, ts)
                    else:
                        state["withheld"] = True
                        continue
                    event["metadata"].update((k, v) for k, v in source.items() if v is not None)
                    event["metadata"]["part_index"] = index
                    yield event
            state["digest"] = digest.hexdigest()
    except OSError:
        state["partial"] = True

def signature(event):
    return event["role"] + ":" + hashlib.sha256(event["content"].encode()).hexdigest()

def save(cursor, data):
    with tempfile.NamedTemporaryFile(dir=cursor.parent, mode="w", delete=False) as f:
        json.dump(data, f)
    os.replace(f.name, cursor)

def finish(repo, pending, logs, cursor, previous, rows):
    if not rows and not previous.get("run"):
        return
    state = {}
    events = list(transcript(payload.get("transcript_path"), previous, state))
    # A response may reach the hook before the transcript. Consume a
    # matching late copy once, retaining any tool records between the two.
    waiting = previous.get("waiting", [])
    if state.get("rotated"):
        waiting = []
    for item in waiting[:]:
        matches = [i for i, event in enumerate(events) if signature(event) == item]
        # Reserve matching new turns, even if they have exactly the same text.
        reserved = sum(signature(message("user", row["prompt"])) == item for row in rows)
        if len(matches) > reserved:
            events.pop(matches[0])
            waiting.remove(item)

    end = len(events)
    for row in reversed(rows):
        match = next((i for i in range(end-1, -1, -1)
                      if events[i]["role"] == "user" and events[i]["content"] == row["prompt"]), None)
        if match is None:
            match = next((i+1 for i in range(end-1, -1, -1)
                          if events[i]["role"] == "assistant"), 0)
            events.insert(match, message("user", row["prompt"], row.get("ts")))
            waiting.append(signature(events[match]))
        for key in ("generation_id", "composer_mode"):
            if row.get(key):
                events[match]["metadata"][key] = row[key]
        end = match

    reply = payload.get("text")
    if isinstance(reply, str) and reply:
        candidate = message("assistant", reply, payload.get("timestamp"))
        if not (events and signature(events[-1]) == signature(candidate)) and (
            rows or signature(candidate) != previous.get("reply")
        ):
            events.append(candidate)
            waiting.append(signature(candidate))

    checkpoint = dict(previous, waiting=waiting)
    if "digest" in state:
        checkpoint.update(offset=state["offset"], digest=state["digest"])
    if not events:
        if checkpoint != previous:
            save(cursor, checkpoint)
        return

    model = payload.get("model")
    if not model or model == "unknown":
        model = (rows[-1].get("model") if rows else previous.get("model")) or "unknown"
    params = {k: payload[k] for k in ("input_tokens", "output_tokens", "cache_read_tokens",
              "cache_write_tokens") if payload.get(k) is not None}
    turn_id = rows[-1]["turn_id"] if rows else previous.get("turn_id")
    revision = 0 if rows else previous.get("revision", 0) + 1
    if turn_id:
        params.update(turn_id=turn_id, revision=revision)
    params["session_id"] = cid
    if previous.get("run"):
        params["previous_run"] = previous["run"]
    if "digest" in state:
        params.update(source_start=state["source_start"], source_end=state["offset"])
    if state.get("malformed_offsets"):
        params["malformed_offsets"] = state["malformed_offsets"]
    if state.get("rotated"):
        params["rotated"] = True
    if waiting or state.get("partial"):
        params["partial"] = True
    if state.get("withheld"):
        events[0]["metadata"].setdefault("withheld", ["omitted_block"])
    run = subprocess.run(
        ["morph", "session", "record", "--messages", "-", "--model-name", model, "--agent-id", "cursor"],
        cwd=repo, input=json.dumps({"messages": events, "parameters": params}),
        stdout=subprocess.PIPE, text=True,
    )
    if run.returncode != 0:
        return
    if cid != "unknown":
        checkpoint.update(run=run.stdout.strip(), turn_id=turn_id, revision=revision, model=model)
        if events[-1]["role"] == "assistant":
            checkpoint["reply"] = signature(events[-1])
        checkpoint.setdefault("submitted", []).extend(row["turn_id"] for row in rows if row.get("generation_id"))
        save(cursor, checkpoint)
    pending.unlink(missing_ok=True)
    with (logs / "morph-record.log").open("a") as log:
        log.write(f"{now} conversation_id={cid} run_hash={run.stdout.strip()}\n")

for root in payload.get("workspace_roots") or []:
    if not root:
        continue
    repo = Path(root).resolve()
    if not (repo / ".morph").is_dir():
        continue
    hooks = repo / ".morph" / "hooks"
    logs = hooks / "logs"
    logs.mkdir(parents=True, exist_ok=True)
    with (logs / "cursor-invoke.log").open("a") as log:
        log.write(f"{now} {hook} conversation_id={cid}\n")
    pending = hooks / f"pending-{cid}.jsonl"
    # A stop and response may race. Do not consume the same queue twice
    # or unlink a newly appended prompt while the CLI is still recording.
    with (hooks / f"cursor-{cid}.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        cursor = pending.with_name(f"cursor-{cid}.json")
        previous = json.loads(cursor.read_text()) if cid != "unknown" and cursor.exists() else {}
        seen = set(previous.get("submitted", []))
        rows = []
        if pending.exists():
            with pending.open() as f:
                for line in f:
                    if not line.strip():
                        continue
                    row = json.loads(line)
                    row.setdefault("turn_id", str(row.get("generation_id") or uuid.uuid4().hex))
                    if row["turn_id"] not in seen:
                        seen.add(row["turn_id"])
                        rows.append(row)
        if hook == "beforeSubmitPrompt":
            row = {key: payload.get(key) for key in ("generation_id", "composer_mode", "model")}
            row.update(ts=payload.get("timestamp") or now, prompt=payload.get("prompt") or "",
                       turn_id=str(row["generation_id"] or uuid.uuid4().hex))
            if row["turn_id"] not in seen:
                with pending.open("a") as f:
                    f.write(json.dumps(row) + "\n")
        else:
            finish(repo, pending, logs, cursor, previous, rows)
PY
