//! Claude Code transcripts → trace events.
//!
//! Claude Code passes every lifecycle hook a JSON payload on stdin that
//! names the session and its transcript file. The transcript is JSONL:
//! one entry per line, of which only `type: "user"` and
//! `type: "assistant"` carry conversation; each holds an Anthropic
//! `message` whose `content` is a string or a list of blocks (`text`,
//! `thinking`, `tool_use`, `tool_result`). Other entry types are the
//! client's own bookkeeping and are skipped.
//!
//! Format verified against Claude Code's hooks reference and a v2.1
//! transcript (2026-12). Two facts shape this module:
//!
//! - The transcript "is written asynchronously and may lag" the hook, so
//!   reading is incremental from a byte offset and only whole lines are
//!   consumed.
//! - One assistant message spans several lines (one per content block),
//!   each repeating the message's `usage`; tokens are counted once per
//!   `message.id`.

use super::{CaptureCursor, CaptureReport, SessionKey, SessionSegment, SubagentRef, TokenUsage};
use crate::objects::TraceEvent;
use crate::store::MorphError;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// Agent id stamped on every Run captured from Claude Code.
pub const AGENT_ID: &str = "claude-code";

/// Tools whose call reads project content.
const READ_TOOLS: &[&str] = &["Read", "Glob", "Grep", "LS", "NotebookRead"];
/// Tools whose call changes a file.
const EDIT_TOOLS: &[&str] = &["Edit", "Write", "MultiEdit", "NotebookEdit"];
/// Placeholder model on client-synthesized assistant messages.
const SYNTHETIC_MODEL: &str = "<synthetic>";

/// The fields of a Claude Code hook payload that capture needs. Every
/// field is optional: an unknown event or a newer client must degrade
/// to "nothing to capture", never to an error.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct HookPayload {
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub transcript_path: Option<PathBuf>,
    #[serde(default)]
    pub prompt_id: Option<String>,
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub hook_event_name: Option<String>,
    /// Final assistant text of the turn (`Stop`, `SubagentStop`).
    #[serde(default)]
    pub last_assistant_message: Option<String>,
    /// Set on `SubagentStop`.
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub agent_type: Option<String>,
    #[serde(default)]
    pub agent_transcript_path: Option<PathBuf>,
}

impl HookPayload {
    pub fn parse(json: &str) -> Result<Self, MorphError> {
        serde_json::from_str(json)
            .map_err(|e| MorphError::Serialization(format!("hook payload: {e}")))
    }

    /// The conversation this event belongs to and the transcript that
    /// holds it. `SubagentStop` names the subagent's own transcript;
    /// every other event names the main session's. `None` when the
    /// payload lacks a session id or a transcript path.
    pub fn target(&self) -> Option<(SessionKey, PathBuf)> {
        let session_id = self.session_id.clone().filter(|s| !s.is_empty())?;
        let subagent = match (&self.agent_id, &self.agent_transcript_path) {
            (Some(id), Some(path)) if !id.is_empty() => Some((
                SubagentRef {
                    id: id.clone(),
                    kind: self.agent_type.clone().filter(|k| !k.is_empty()),
                },
                path.clone(),
            )),
            _ => None,
        };
        let (subagent, transcript) = match subagent {
            Some((sub, path)) => (Some(sub), path),
            None => (None, self.transcript_path.clone()?),
        };
        Some((
            SessionKey {
                agent: AGENT_ID.into(),
                session_id,
                subagent,
            },
            expand_home(&transcript),
        ))
    }
}

/// Claude Code writes some payload paths with a leading `~/`.
fn expand_home(path: &Path) -> PathBuf {
    match (path.strip_prefix("~"), std::env::var_os("HOME")) {
        (Ok(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => path.to_path_buf(),
    }
}

/// Read the part of `transcript` past `offset` and convert it.
///
/// Only complete lines are consumed, so a line the client is still
/// writing is left for the next capture. An `offset` past the end of
/// the file means the transcript was replaced; reading restarts at 0.
pub fn read_segment(
    transcript: &Path,
    offset: u64,
    first_seq: u64,
    roots: &[PathBuf],
) -> Result<SessionSegment, MorphError> {
    read_from_cursor(
        transcript,
        &CaptureCursor {
            offset,
            events: first_seq,
            ..Default::default()
        },
        roots,
    )
}

/// Verify the prefix before skipping it. A transcript can be replaced by a
/// longer (or exactly same-size) file between two notifications. Prefix bytes
/// are hashed in constant space, and only the new segment is parsed.
pub fn read_from_cursor(
    transcript: &Path,
    cursor: &CaptureCursor,
    roots: &[PathBuf],
) -> Result<SessionSegment, MorphError> {
    let mut file = std::fs::File::open(transcript)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(MorphError::Other(
            "expected a regular transcript file".into(),
        ));
    }
    let mut digest = Sha256::new();
    let mut start = cursor.offset;
    let rotated = start > meta.len()
        || std::io::copy(&mut file.by_ref().take(start), &mut digest)? != start
        || cursor
            .prefix_digest
            .as_ref()
            .is_some_and(|was| *was != hex::encode(digest.clone().finalize()));
    if rotated {
        start = 0;
        digest = Sha256::new();
        file.seek(SeekFrom::Start(0))?;
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let complete = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    digest.update(&bytes[..complete]);
    let mut segment = parse_bytes(&bytes[..complete], start, cursor.events, roots);
    segment.next_offset = start + complete as u64;
    segment.start_offset = start;
    segment.modified = meta.modified().ok();
    segment.report.rotated = rotated;
    if complete < bytes.len() {
        segment.report.gaps.insert("incomplete_line".to_string());
    }
    segment.prefix_digest = Some(hex::encode(digest.finalize()));
    Ok(segment)
}

/// Convert transcript lines to trace events. Pure: no I/O, no clock.
///
/// `first_seq` numbers the first event, so `seq` stays unique across
/// the segments of one session. `roots` are directories (the repo root
/// and its spellings) stripped from absolute file paths, which makes
/// `payload.path` comparable with paths in a commit's tree.
pub fn parse_lines(text: &str, first_seq: u64, roots: &[PathBuf]) -> SessionSegment {
    parse_bytes(text.as_bytes(), 0, first_seq, roots)
}

fn parse_bytes(text: &[u8], start: u64, first_seq: u64, roots: &[PathBuf]) -> SessionSegment {
    let mut report = CaptureReport::default();
    let mut out = Builder {
        events: Vec::new(),
        next_seq: first_seq,
        roots,
    };
    let mut model = None;
    let mut agent_version = None;
    let mut usage_by_message: BTreeMap<String, TokenUsage> = BTreeMap::new();
    let mut usage = TokenUsage::default();

    let mut offset = start;
    for line in text.split_inclusive(|b| *b == b'\n') {
        let source_offset = offset;
        offset += line.len() as u64;
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let Ok(entry) = serde_json::from_slice::<Entry>(line) else {
            report.malformed_offsets.push(source_offset);
            continue;
        };
        let role = match entry.kind.as_str() {
            "user" => Role::User,
            "assistant" => Role::Assistant,
            _ => continue,
        };
        let Some(message) = entry.message else {
            report.malformed_offsets.push(source_offset);
            continue;
        };
        if entry.version.is_some() {
            agent_version = entry.version;
        }
        if entry.is_meta {
            continue;
        }
        if let Some(m) = message.model.filter(|m| m != SYNTHETIC_MODEL) {
            model = Some(m);
        }
        if let Some(u) = message.usage {
            match &message.id {
                Some(id) => {
                    usage_by_message.insert(id.clone(), u.into());
                }
                None => usage.add(&u.into()),
            }
        }
        let ts = entry.timestamp.unwrap_or_default();
        let first = out.events.len();
        match message.content {
            Content::Text(text) => out.text(role, &text, &ts, entry.is_sidechain),
            Content::Blocks(blocks) => {
                for block in blocks {
                    if matches!(block, Block::Other) {
                        report.withheld.insert("omitted_block".into());
                    }
                    out.block(role, block, &ts, entry.is_sidechain);
                }
            }
        }
        for event in &mut out.events[first..] {
            event
                .payload
                .insert("source_offset".into(), source_offset.into());
            if let Some(id) = &entry.uuid {
                event.payload.insert("record_id".into(), id.clone().into());
            }
            if let Some(id) = &entry.parent_id {
                event.payload.insert("parent_id".into(), id.clone().into());
            }
            if let Some(id) = message.id.as_ref().or(entry.uuid.as_ref()) {
                event.payload.insert("message_id".into(), id.clone().into());
            }
            if let Some(id) = &entry.prompt_id {
                event.payload.insert("prompt_id".into(), id.clone().into());
            }
        }
    }
    for u in usage_by_message.values() {
        usage.add(u);
    }

    SessionSegment {
        events: out.events,
        model,
        agent_version,
        usage,
        report,
        ..Default::default()
    }
}

/// True when `segment` already holds the turn's final assistant text.
/// The Stop hook can fire before the client has flushed that text; the
/// caller uses this to decide whether a short wait is worthwhile.
pub fn holds_final_message(segment: &SessionSegment, last_assistant_message: &str) -> bool {
    let wanted = last_assistant_message.trim();
    if wanted.is_empty() {
        return true;
    }
    segment
        .events
        .iter()
        .rev()
        .find(|e| matches!(e.kind.as_str(), "assistant" | "user"))
        .filter(|e| e.kind == "assistant")
        .and_then(|e| e.payload.get("text")?.as_str())
        .is_some_and(|text| text.trim() == wanted)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    User,
    Assistant,
}

impl Role {
    fn kind(self) -> &'static str {
        match self {
            Role::User => "user",
            Role::Assistant => "assistant",
        }
    }
}

#[derive(Deserialize)]
struct Entry {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    uuid: Option<String>,
    #[serde(default, rename = "parentUuid", alias = "parent_id")]
    parent_id: Option<String>,
    #[serde(default)]
    message: Option<Message>,
    #[serde(default)]
    timestamp: Option<String>,
    #[serde(default, rename = "isMeta")]
    is_meta: bool,
    #[serde(default, rename = "promptId", alias = "prompt_id")]
    prompt_id: Option<String>,
    #[serde(default, rename = "isSidechain")]
    is_sidechain: bool,
    #[serde(default)]
    version: Option<String>,
}

#[derive(Deserialize)]
struct Message {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    model: Option<String>,
    content: Content,
    #[serde(default)]
    usage: Option<Usage>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Content {
    Text(String),
    Blocks(Vec<Block>),
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Block {
    Text {
        #[serde(default)]
        text: String,
    },
    ToolUse {
        #[serde(default)]
        id: String,
        #[serde(default)]
        name: String,
        #[serde(default)]
        input: serde_json::Value,
    },
    ToolResult {
        #[serde(default)]
        tool_use_id: String,
        #[serde(default)]
        content: serde_json::Value,
        #[serde(default)]
        is_error: bool,
    },
    /// Thinking, images, and block types this version does not know.
    /// Not recorded: thinking is the model's private scratch work, and
    /// an unknown block has no stable meaning to store.
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct Usage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    cache_creation_input_tokens: u64,
    #[serde(default)]
    cache_read_input_tokens: u64,
}

impl From<Usage> for TokenUsage {
    fn from(u: Usage) -> Self {
        TokenUsage {
            input_tokens: u.input_tokens,
            output_tokens: u.output_tokens,
            cache_creation_input_tokens: u.cache_creation_input_tokens,
            cache_read_input_tokens: u.cache_read_input_tokens,
        }
    }
}

struct Builder<'a> {
    events: Vec<TraceEvent>,
    next_seq: u64,
    roots: &'a [PathBuf],
}

type Payload = BTreeMap<String, serde_json::Value>;

impl Builder<'_> {
    fn push(&mut self, kind: &str, ts: &str, sidechain: bool, mut payload: Payload) {
        if sidechain {
            payload.insert("sidechain".into(), true.into());
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        self.events.push(TraceEvent {
            id: format!("evt_{seq}"),
            seq,
            ts: ts.to_string(),
            kind: kind.to_string(),
            payload,
        });
    }

    fn text(&mut self, role: Role, text: &str, ts: &str, sidechain: bool) {
        if text.is_empty() {
            return;
        }
        let payload = Payload::from([("text".to_string(), text.into())]);
        self.push(role.kind(), ts, sidechain, payload);
    }

    fn block(&mut self, role: Role, block: Block, ts: &str, sidechain: bool) {
        match block {
            Block::Text { text } => self.text(role, &text, ts, sidechain),
            Block::ToolUse { id, name, input } => {
                let (kind, payload) = self.tool_use(&id, &name, &input);
                self.push(kind, ts, sidechain, payload);
            }
            Block::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                let payload = tool_result(&tool_use_id, content, is_error);
                self.push("tool_result", ts, sidechain, payload);
            }
            Block::Other => {}
        }
    }

    fn tool_use(&self, id: &str, name: &str, input: &serde_json::Value) -> (&'static str, Payload) {
        let mut payload = Payload::new();
        payload.insert("name".into(), name.into());
        if !id.is_empty() {
            payload.insert("call_id".into(), id.into());
        }
        let str_field = |key: &str| input.get(key).and_then(|v| v.as_str());

        if EDIT_TOOLS.contains(&name) {
            let path = str_field("file_path").or_else(|| str_field("notebook_path"));
            if let Some(path) = path {
                payload.insert("path".into(), self.relative(path).into());
            }
            // Only `Write` states the whole file, so only it can back a
            // content-level authorship claim (`new_content`).
            if name == "Write" {
                if let Some(content) = str_field("content") {
                    payload.insert("new_content".into(), content.into());
                }
            }
            let summary = str_field("new_string")
                .or_else(|| str_field("new_source"))
                .map(str::to_string)
                .unwrap_or_else(|| path.map(|p| self.relative(p)).unwrap_or_default());
            payload.insert("text".into(), summary.into());
            payload.insert("input".into(), input.to_string().into());
            return ("file_edit", payload);
        }

        if READ_TOOLS.contains(&name) {
            let path = str_field("file_path")
                .or_else(|| str_field("notebook_path"))
                .or_else(|| str_field("path"))
                .map(|p| self.relative(p))
                .or_else(|| str_field("pattern").map(str::to_string))
                .unwrap_or_default();
            payload.insert("path".into(), path.clone().into());
            payload.insert("text".into(), path.into());
            payload.insert("input".into(), input.to_string().into());
            return ("file_read", payload);
        }

        let input_json = input.to_string();
        let summary = str_field("command")
            .or_else(|| str_field("description"))
            .or_else(|| str_field("prompt"))
            .unwrap_or(&input_json);
        payload.insert("text".into(), summary.into());
        payload.insert("input".into(), input_json.into());
        ("tool_call", payload)
    }

    /// `path` relative to the first root that contains it; unchanged
    /// when it is relative already or lies outside every root.
    fn relative(&self, path: &str) -> String {
        let p = Path::new(path);
        self.roots
            .iter()
            .find_map(|root| p.strip_prefix(root).ok())
            .filter(|rel| !rel.as_os_str().is_empty())
            .map(|rel| rel.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string())
    }
}

fn tool_result(tool_use_id: &str, mut content: serde_json::Value, is_error: bool) -> Payload {
    let mut payload = Payload::new();
    if !tool_use_id.is_empty() {
        payload.insert("call_id".into(), tool_use_id.into());
    }
    // Apply the same exclusions as top-level blocks, retaining their position.
    let parts = match &mut content {
        serde_json::Value::Array(parts) => parts.as_mut_slice(),
        other => std::slice::from_mut(other),
    };
    for part in parts {
        if let Some(kind @ ("image" | "document" | "thinking" | "redacted_thinking")) =
            part.get("type").and_then(|t| t.as_str())
        {
            payload.insert("withheld".into(), serde_json::json!(["content_block"]));
            *part = serde_json::json!({"type":kind});
        }
    }
    let text = flatten_result(&content);
    if !content.is_string() {
        payload.insert("content".into(), content);
    }
    if is_error {
        payload.insert("is_error".into(), true.into());
        payload.insert("error".into(), text.clone().into());
    }
    payload.insert("text".into(), text.into());
    payload
}

/// Text view for existing readers. Structured results survive alongside it.
fn flatten_result(content: &serde_json::Value) -> String {
    match content {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(parts) => parts
            .iter()
            .map(|part| match part.get("text").and_then(|t| t.as_str()) {
                Some(text) => text.to_string(),
                None => format!(
                    "[{}]",
                    part.get("type")
                        .and_then(|t| t.as_str())
                        .unwrap_or("content")
                ),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        serde_json::Value::Null => String::new(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn user(content: serde_json::Value) -> String {
        json!({"type": "user", "timestamp": "2026-01-01T00:00:01Z",
               "message": {"role": "user", "content": content}})
        .to_string()
    }

    fn assistant(id: &str, block: serde_json::Value, usage: serde_json::Value) -> String {
        json!({"type": "assistant", "timestamp": "2026-01-01T00:00:02Z", "version": "2.1.300",
               "message": {"id": id, "role": "assistant", "model": "claude-test-1",
                           "content": [block], "usage": usage}})
        .to_string()
    }

    fn usage(input: u64, output: u64) -> serde_json::Value {
        json!({"input_tokens": input, "output_tokens": output,
               "cache_creation_input_tokens": 0, "cache_read_input_tokens": 7})
    }

    fn parse(lines: &[String]) -> SessionSegment {
        parse_lines(&lines.join("\n"), 0, &[PathBuf::from("/repo")])
    }

    #[test]
    fn labels_user_and_assistant_text_from_the_entry_type() {
        let seg = parse(&[
            user(json!("fix the bug")),
            assistant("m1", json!({"type": "text", "text": "done"}), usage(3, 4)),
        ]);

        let kinds: Vec<_> = seg.events.iter().map(|e| e.kind.as_str()).collect();
        assert_eq!(kinds, ["user", "assistant"]);
        assert_eq!(seg.events[0].payload["text"], "fix the bug");
        assert_eq!(seg.events[0].ts, "2026-01-01T00:00:01Z");
        assert_eq!(seg.events[1].payload["text"], "done");
        assert_eq!(seg.model.as_deref(), Some("claude-test-1"));
        assert_eq!(seg.agent_version.as_deref(), Some("2.1.300"));
    }

    #[test]
    fn skips_bookkeeping_entries_meta_messages_and_thinking() {
        let seg = parse(&[
            json!({"type": "api-request-blob", "hash": "x",
                   "message": {"role": "user", "content": [{"type": "text", "text": "dup"}]}})
            .to_string(),
            json!({"type": "file-history-snapshot", "snapshot": {}}).to_string(),
            json!({"type": "user", "isMeta": true,
                   "message": {"role": "user", "content": "injected caveat"}})
            .to_string(),
            "{not json".to_string(),
            assistant(
                "m1",
                json!({"type": "thinking", "thinking": "hmm"}),
                usage(1, 1),
            ),
            assistant("m1", json!({"type": "text", "text": "answer"}), usage(1, 1)),
        ]);

        assert_eq!(seg.events.len(), 1);
        assert_eq!(seg.events[0].payload["text"], "answer");
    }

    #[test]
    fn counts_tokens_once_per_message_id() {
        // One assistant message, three content blocks, three lines:
        // each line repeats the message's usage.
        let seg = parse(&[
            assistant(
                "m1",
                json!({"type": "thinking", "thinking": "..."}),
                usage(100, 20),
            ),
            assistant("m1", json!({"type": "text", "text": "a"}), usage(100, 20)),
            assistant(
                "m1",
                json!({"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "ls"}}),
                usage(100, 25),
            ),
            assistant("m2", json!({"type": "text", "text": "b"}), usage(50, 5)),
        ]);

        assert_eq!(seg.usage.input_tokens, 150);
        assert_eq!(seg.usage.output_tokens, 30);
        assert_eq!(seg.usage.cache_read_input_tokens, 14);
    }

    #[test]
    fn classifies_claude_code_tools() {
        let seg = parse(&[
            assistant(
                "m1",
                json!({"type": "tool_use", "id": "t1", "name": "Read",
                       "input": {"file_path": "/repo/src/lib.rs"}}),
                usage(1, 1),
            ),
            assistant(
                "m1",
                json!({"type": "tool_use", "id": "t2", "name": "Edit",
                       "input": {"file_path": "/repo/src/lib.rs", "old_string": "a", "new_string": "b"}}),
                usage(1, 1),
            ),
            assistant(
                "m1",
                json!({"type": "tool_use", "id": "t3", "name": "Bash",
                       "input": {"command": "cargo test", "description": "run tests"}}),
                usage(1, 1),
            ),
            assistant(
                "m1",
                json!({"type": "tool_use", "id": "t4", "name": "Grep",
                       "input": {"pattern": "fn main"}}),
                usage(1, 1),
            ),
        ]);

        let read = &seg.events[0];
        assert_eq!(read.kind, "file_read");
        assert_eq!(read.payload["path"], "src/lib.rs");
        assert_eq!(read.payload["call_id"], "t1");

        let edit = &seg.events[1];
        assert_eq!(edit.kind, "file_edit");
        assert_eq!(edit.payload["path"], "src/lib.rs");
        assert_eq!(edit.payload["text"], "b");
        assert!(!edit.payload.contains_key("new_content"));

        let bash = &seg.events[2];
        assert_eq!(bash.kind, "tool_call");
        assert_eq!(bash.payload["name"], "Bash");
        assert_eq!(bash.payload["text"], "cargo test");

        assert_eq!(seg.events[3].kind, "file_read");
        assert_eq!(seg.events[3].payload["path"], "fn main");
    }

    #[test]
    fn write_records_whole_input_and_authorship_content() {
        let seg = parse(&[assistant(
            "m1",
            json!({"type": "tool_use", "id": "t1", "name": "Write",
                   "input": {"file_path": "/repo/a.txt", "content": "hello\n"}}),
            usage(1, 1),
        )]);

        let write = &seg.events[0];
        assert_eq!(write.kind, "file_edit");
        assert_eq!(write.payload["path"], "a.txt");
        assert_eq!(write.payload["new_content"], "hello\n");
        let input = write.payload["input"].as_str().unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(input).unwrap()["content"],
            "hello\n"
        );
    }

    #[test]
    fn paths_outside_the_repo_stay_absolute() {
        let seg = parse(&[assistant(
            "m1",
            json!({"type": "tool_use", "id": "t1", "name": "Read",
                   "input": {"file_path": "/etc/hosts"}}),
            usage(1, 1),
        )]);

        assert_eq!(seg.events[0].payload["path"], "/etc/hosts");
    }

    #[test]
    fn tool_results_keep_their_call_id_and_error_flag() {
        let seg = parse(&[
            user(json!([{"type": "tool_result", "tool_use_id": "t1", "content": "ok"}])),
            user(
                json!([{"type": "tool_result", "tool_use_id": "t2", "is_error": true,
                         "content": [{"type": "text", "text": "boom"}, {"type": "image"}]}]),
            ),
        ]);

        assert_eq!(seg.events[0].kind, "tool_result");
        assert_eq!(seg.events[0].payload["call_id"], "t1");
        assert_eq!(seg.events[0].payload["text"], "ok");
        assert!(!seg.events[0].payload.contains_key("error"));
        assert_eq!(seg.events[1].payload["text"], "boom\n[image]");
        assert_eq!(seg.events[1].payload["is_error"], true);
        assert_eq!(seg.events[1].payload["error"], "boom\n[image]");
    }

    #[test]
    fn oversized_tool_output_survives_exactly() {
        let big = "μ".repeat(32_768);
        let seg = parse(&[user(
            json!([{"type": "tool_result", "tool_use_id": "t1", "content": big}]),
        )]);

        let payload = &seg.events[0].payload;
        assert_eq!(payload["text"], big);
        assert!(!payload.contains_key("truncated"));
    }

    #[test]
    fn user_prompts_are_never_cut() {
        let big = "p".repeat(32_768);
        let seg = parse(&[user(json!(big))]);

        assert_eq!(
            seg.events[0].payload["text"].as_str().unwrap().len(),
            big.len()
        );
    }

    #[test]
    fn seq_continues_from_first_seq_and_marks_sidechains() {
        let line = json!({"type": "user", "isSidechain": true,
                          "message": {"role": "user", "content": "sub task"}})
        .to_string();

        let seg = parse_lines(&line, 41, &[]);

        assert_eq!(seg.events[0].seq, 41);
        assert_eq!(seg.events[0].id, "evt_41");
        assert_eq!(seg.events[0].payload["sidechain"], true);
    }

    #[test]
    fn read_segment_consumes_only_complete_lines_and_resumes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        let first = user(json!("one"));
        let second = user(json!("two"));
        // The client is mid-write on the second line.
        std::fs::write(&path, format!("{first}\n{}", &second[..10])).unwrap();

        let a = read_segment(&path, 0, 0, &[]).unwrap();
        assert_eq!(a.events.len(), 1);
        assert_eq!(a.next_offset, first.len() as u64 + 1);

        std::fs::write(&path, format!("{first}\n{second}\n")).unwrap();
        let b = read_segment(&path, a.next_offset, 1, &[]).unwrap();
        assert_eq!(b.events.len(), 1);
        assert_eq!(b.events[0].payload["text"], "two");
        assert_eq!(b.events[0].seq, 1);

        let c = read_segment(&path, b.next_offset, 2, &[]).unwrap();
        assert!(c.events.is_empty());
        assert_eq!(c.next_offset, b.next_offset);
    }

    #[test]
    fn read_segment_restarts_when_the_transcript_shrank() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        std::fs::write(&path, format!("{}\n", user(json!("fresh")))).unwrap();

        let seg = read_segment(&path, 10_000, 0, &[]).unwrap();

        assert_eq!(seg.events.len(), 1);
    }

    #[test]
    fn payload_targets_the_subagent_transcript_on_subagent_stop() {
        let main = HookPayload::parse(
            r#"{"session_id":"s1","transcript_path":"/t/s1.jsonl","hook_event_name":"Stop",
                "unknown_future_field": 1}"#,
        )
        .unwrap();
        let (key, path) = main.target().unwrap();
        assert_eq!(key.subagent, None);
        assert_eq!(path, PathBuf::from("/t/s1.jsonl"));

        let sub = HookPayload::parse(
            r#"{"session_id":"s1","transcript_path":"/t/s1.jsonl","hook_event_name":"SubagentStop",
                "agent_id":"a9","agent_type":"Explore",
                "agent_transcript_path":"/t/s1/subagents/agent-a9.jsonl"}"#,
        )
        .unwrap();
        let (key, path) = sub.target().unwrap();
        assert_eq!(
            key.subagent,
            Some(SubagentRef {
                id: "a9".into(),
                kind: Some("Explore".into()),
            })
        );
        assert_eq!(path, PathBuf::from("/t/s1/subagents/agent-a9.jsonl"));

        assert_eq!(HookPayload::parse("{}").unwrap().target(), None);
    }

    #[test]
    fn holds_final_message_compares_the_last_assistant_text() {
        let seg = parse(&[
            user(json!("q")),
            assistant(
                "m1",
                json!({"type": "text", "text": "final answer"}),
                usage(1, 1),
            ),
        ]);

        assert!(holds_final_message(&seg, "final answer\n"));
        assert!(holds_final_message(&seg, ""));
        assert!(!holds_final_message(&seg, "a later answer"));
    }
}
