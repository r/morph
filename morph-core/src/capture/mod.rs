//! Agent session capture: turn an agent's own transcript into Runs and
//! Traces as a side effect of the agent's lifecycle hooks.
//!
//! The agent (Claude Code, ...) already writes a complete transcript. A
//! lifecycle hook hands Morph the transcript path; Morph reads only the
//! part it has not seen and stores it. Three pieces make that safe to run
//! on every turn:
//!
//! - **A per-session cursor** (`.morph/hooks/sessions/<key>.json`) holds
//!   the byte offset already consumed. A capture costs O(new bytes), not
//!   O(session), and a transcript that lags the hook is picked up by the
//!   next capture instead of being lost.
//! - **Segments are content-addressed.** A Run built from a segment holds
//!   no wall-clock value, so capturing the same bytes twice yields the
//!   same hashes. Two hooks racing on one session cannot duplicate data.
//! - **A pending journal** (`.morph/PENDING_SESSIONS`) lists the Runs
//!   recorded since the last commit. The commit mirror drains it, so a
//!   plain `git commit` carries the sessions that produced it.
//!
//! The cursor also remembers where the transcript lives. An agent often
//! commits in the middle of its own turn, before any end-of-turn hook
//! runs; [`flush_open_sessions`] lets the commit mirror pull the unread
//! tail of every known session first, so the commit still carries the
//! conversation that led to it.
//!
//! Agent-specific transcript formats live in submodules
//! ([`claude_code`]); everything here is agent-neutral.

pub mod claude_code;

use crate::identity::identity_pipeline;
use crate::objects::{
    AgentInfo, CommitContributor, MorphObject, Run, RunEnvironment, Trace, TraceEvent,
};
use crate::store::{MorphError, Store};
use crate::Hash;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Upper bound on one tool input or tool result stored in a trace event.
/// Tool results are the bulk of a transcript (whole files, build logs);
/// prompts and assistant text are never cut.
pub const MAX_TOOL_TEXT_BYTES: usize = 16 * 1024;

const PENDING_SESSIONS_FILE: &str = "PENDING_SESSIONS";
const CURSOR_DIR: &str = "hooks/sessions";
const MAX_KEY_LEN: usize = 120;

/// Token counts summed over the assistant messages of a segment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub cache_read_input_tokens: u64,
}

impl TokenUsage {
    pub fn is_zero(&self) -> bool {
        *self == Self::default()
    }

    fn add(&mut self, other: &TokenUsage) {
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.cache_creation_input_tokens += other.cache_creation_input_tokens;
        self.cache_read_input_tokens += other.cache_read_input_tokens;
    }
}

/// The not-yet-captured tail of one transcript, already converted to
/// trace events.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionSegment {
    pub events: Vec<TraceEvent>,
    /// Model named by the transcript's assistant messages, when any.
    pub model: Option<String>,
    /// Version of the agent that wrote the transcript, when it says.
    pub agent_version: Option<String>,
    pub usage: TokenUsage,
    /// Byte offset just past the last complete line consumed.
    pub next_offset: u64,
}

/// Identity of one captured conversation: an agent, its session, and
/// optionally a subagent inside that session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionKey {
    pub agent: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent: Option<SubagentRef>,
}

/// A subagent's own conversation inside a parent session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentRef {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

impl SessionKey {
    /// File-system-safe name for the cursor file. Ids come from a hook
    /// payload, so nothing outside `[A-Za-z0-9._-]` survives.
    fn file_stem(&self) -> String {
        let mut raw = format!("{}-{}", self.agent, self.session_id);
        if let Some(sub) = &self.subagent {
            raw.push_str("-agent-");
            raw.push_str(&sub.id);
        }
        let mut stem: String = raw
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                    c
                } else {
                    '_'
                }
            })
            .take(MAX_KEY_LEN)
            .collect();
        if stem.trim_matches('.').is_empty() {
            stem = "session".into();
        }
        stem
    }
}

/// Where a session's capture stands. Persisted between hook runs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureCursor {
    /// Transcript bytes already consumed.
    pub offset: u64,
    /// Trace events already recorded; the next segment's first `seq`.
    pub events: u64,
    /// Runs recorded for this session, oldest first.
    #[serde(default)]
    pub runs: Vec<String>,
    /// Who this cursor belongs to and where its transcript is, so the
    /// session can be flushed without a hook payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SessionSource>,
}

/// A session's identity and transcript location, as a hook reported them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSource {
    pub key: SessionKey,
    pub transcript: PathBuf,
}

fn cursor_path(morph_dir: &Path, key: &SessionKey) -> PathBuf {
    morph_dir
        .join(CURSOR_DIR)
        .join(format!("{}.json", key.file_stem()))
}

/// Read the cursor for `key`. A missing or unreadable cursor is a fresh
/// one: the worst case is re-capturing a session, which is idempotent.
pub fn read_cursor(morph_dir: &Path, key: &SessionKey) -> CaptureCursor {
    std::fs::read_to_string(cursor_path(morph_dir, key))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn write_cursor(
    morph_dir: &Path,
    key: &SessionKey,
    cursor: &CaptureCursor,
) -> Result<(), MorphError> {
    let path = cursor_path(morph_dir, key);
    let dir = path
        .parent()
        .ok_or_else(|| MorphError::Other("cursor path has no parent".into()))?;
    std::fs::create_dir_all(dir)?;
    let json =
        serde_json::to_string(cursor).map_err(|e| MorphError::Serialization(e.to_string()))?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(json.as_bytes())?;
    tmp.persist(&path).map_err(|e| MorphError::Io(e.error))?;
    Ok(())
}

/// Result of [`record_segment`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptureOutcome {
    /// The Run stored for this segment; `None` when it held no events.
    pub run: Option<Hash>,
    pub events: usize,
}

/// Make a session known before its first capture, so a commit made
/// during the first turn can still flush it. Keeps an existing cursor's
/// progress; only the source is refreshed.
pub fn register_session(morph_dir: &Path, source: &SessionSource) -> Result<(), MorphError> {
    let mut cursor = read_cursor(morph_dir, &source.key);
    if cursor.source.as_ref() == Some(source) {
        return Ok(());
    }
    cursor.source = Some(source.clone());
    write_cursor(morph_dir, &source.key, &cursor)
}

/// Capture the unread tail of every known session. Returns how many
/// Runs were recorded.
///
/// Best effort by design: it runs inside a commit, and a session whose
/// transcript is gone or unreadable must not fail that commit. Such a
/// session is skipped and stays where it was.
pub fn flush_open_sessions(
    store: &dyn Store,
    morph_dir: &Path,
    roots: &[PathBuf],
    morph_version: Option<&str>,
) -> usize {
    let Ok(entries) = std::fs::read_dir(morph_dir.join(CURSOR_DIR)) else {
        return 0;
    };
    let mut recorded = 0;
    for path in entries.filter_map(|e| e.ok()).map(|e| e.path()) {
        if path.extension().and_then(|x| x.to_str()) != Some("json") {
            continue;
        }
        let Some(cursor) = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<CaptureCursor>(&s).ok())
        else {
            continue;
        };
        let Some(source) = cursor.source.clone() else {
            continue;
        };
        let grown = std::fs::metadata(&source.transcript)
            .map(|m| m.len() != cursor.offset)
            .unwrap_or(false);
        if !grown {
            continue;
        }
        let segment = match source.key.agent.as_str() {
            claude_code::AGENT_ID => {
                claude_code::read_segment(&source.transcript, cursor.offset, cursor.events, roots)
            }
            _ => continue,
        };
        let outcome = segment.and_then(|segment| {
            record_segment(store, morph_dir, &source, &cursor, segment, morph_version)
        });
        if matches!(outcome, Ok(CaptureOutcome { run: Some(_), .. })) {
            recorded += 1;
        }
    }
    recorded
}

/// Store `segment` as a Trace plus a Run, advance the session cursor,
/// and queue the Run for the next commit.
///
/// A segment with no events only advances the cursor. The Run links to
/// the current HEAD (the commit the agent worked on top of) and to the
/// session's previous Run, so segments chain into one conversation.
pub fn record_segment(
    store: &dyn Store,
    morph_dir: &Path,
    source: &SessionSource,
    cursor: &CaptureCursor,
    segment: SessionSegment,
    morph_version: Option<&str>,
) -> Result<CaptureOutcome, MorphError> {
    let key = &source.key;
    let mut next = cursor.clone();
    next.offset = segment.next_offset;
    next.source = Some(source.clone());
    let event_count = segment.events.len();
    if event_count == 0 {
        if next != *cursor {
            write_cursor(morph_dir, key, &next)?;
        }
        return Ok(CaptureOutcome {
            run: None,
            events: 0,
        });
    }

    let trace_hash = store.put(&MorphObject::Trace(Trace {
        events: segment.events,
    }))?;
    let pipeline_hash = store.put(&identity_pipeline())?;
    let head = crate::commit::resolve_head(store)?.map(|h| h.to_string());

    let mut parameters: BTreeMap<String, serde_json::Value> = BTreeMap::new();
    parameters.insert("session_id".into(), key.session_id.clone().into());
    parameters.insert("segment".into(), (cursor.runs.len() as u64).into());
    if let Some(prev) = cursor.runs.last() {
        parameters.insert("previous_run".into(), prev.clone().into());
    }
    if let Some(sub) = &key.subagent {
        parameters.insert("subagent_id".into(), sub.id.clone().into());
        if let Some(kind) = &sub.kind {
            parameters.insert("subagent_type".into(), kind.clone().into());
        }
    }
    if !segment.usage.is_zero() {
        let usage = serde_json::to_value(segment.usage)
            .map_err(|e| MorphError::Serialization(e.to_string()))?;
        if let serde_json::Value::Object(map) = usage {
            parameters.extend(map);
        }
    }

    let run = MorphObject::Run(Run {
        pipeline: pipeline_hash.to_string(),
        commit: head,
        environment: RunEnvironment {
            model: segment.model.unwrap_or_else(|| "unknown".into()),
            version: "1.0".into(),
            parameters,
            toolchain: BTreeMap::new(),
        },
        input_state_hash: "0".repeat(64),
        output_artifacts: vec![],
        metrics: BTreeMap::new(),
        trace: trace_hash.to_string(),
        agent: AgentInfo {
            id: key.agent.clone(),
            version: segment.agent_version.unwrap_or_else(|| "unknown".into()),
            instance_id: crate::agent::read_instance_id(morph_dir)?,
            policy: None,
        },
        contributors: None,
        morph_version: morph_version.map(String::from),
    });
    let run_hash = store.put(&run)?;

    append_pending_session(morph_dir, &run_hash)?;
    next.events += event_count as u64;
    next.runs.push(run_hash.to_string());
    write_cursor(morph_dir, key, &next)?;

    Ok(CaptureOutcome {
        run: Some(run_hash),
        events: event_count,
    })
}

// ── Pending sessions journal ─────────────────────────────────────────

fn pending_path(morph_dir: &Path) -> PathBuf {
    morph_dir.join(PENDING_SESSIONS_FILE)
}

/// Queue `run` as evidence for the next commit. One short `O_APPEND`
/// write per Run, so concurrent hooks do not interleave lines.
pub fn append_pending_session(morph_dir: &Path, run: &Hash) -> Result<(), MorphError> {
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(pending_path(morph_dir))?;
    file.write_all(format!("{}\n", run).as_bytes())?;
    Ok(())
}

fn parse_pending(text: &str) -> Vec<Hash> {
    let mut seen = std::collections::HashSet::new();
    text.lines()
        .filter_map(|line| Hash::from_hex(line.trim()).ok())
        .filter(|h| seen.insert(*h))
        .collect()
}

/// Runs recorded since the last commit, oldest first, without draining.
pub fn read_pending_sessions(morph_dir: &Path) -> Result<Vec<Hash>, MorphError> {
    match std::fs::read_to_string(pending_path(morph_dir)) {
        Ok(text) => Ok(parse_pending(&text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.into()),
    }
}

/// Drain the journal: return the queued Runs and leave it empty.
///
/// The journal is renamed before it is read, so a hook that appends
/// during the drain writes a fresh journal and loses nothing.
pub fn take_pending_sessions(morph_dir: &Path) -> Result<Vec<Hash>, MorphError> {
    let path = pending_path(morph_dir);
    let claimed = morph_dir.join(format!(
        "{}.{}.taken",
        PENDING_SESSIONS_FILE,
        std::process::id()
    ));
    match std::fs::rename(&path, &claimed) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    }
    let text = std::fs::read_to_string(&claimed);
    let _ = std::fs::remove_file(&claimed);
    Ok(parse_pending(&text?))
}

/// Evidence a commit inherits from the sessions that led to it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionEvidence {
    /// Run hash then trace hash for each session, in recording order.
    pub evidence_refs: Vec<String>,
    /// One entry per distinct agent id.
    pub contributors: Vec<CommitContributor>,
    /// Number of sessions (Runs) the refs above cover.
    pub sessions: usize,
}

impl SessionEvidence {
    pub fn is_empty(&self) -> bool {
        self.evidence_refs.is_empty()
    }
}

/// Resolve queued Runs into commit evidence. A hash that no longer
/// resolves to a Run (forgotten, or a corrupt journal line) is skipped:
/// evidence is a claim about what exists, and a commit must not fail
/// because a trace was retired.
pub fn session_evidence(store: &dyn Store, runs: &[Hash]) -> SessionEvidence {
    let mut evidence = SessionEvidence::default();
    let mut agents = std::collections::BTreeSet::new();
    for run_hash in runs {
        let Ok(MorphObject::Run(run)) = store.get(run_hash) else {
            continue;
        };
        evidence.sessions += 1;
        evidence.evidence_refs.push(run_hash.to_string());
        if !evidence.evidence_refs.contains(&run.trace) {
            evidence.evidence_refs.push(run.trace.clone());
        }
        if agents.insert(run.agent.id.clone()) {
            evidence.contributors.push(CommitContributor {
                id: run.agent.id,
                role: Some("agent".into()),
            });
        }
    }
    evidence
}

/// Cut `text` to at most [`MAX_TOOL_TEXT_BYTES`] on a char boundary.
/// Returns the kept text and the original byte length when it was cut.
pub(crate) fn cap_tool_text(text: &str) -> (&str, Option<usize>) {
    if text.len() <= MAX_TOOL_TEXT_BYTES {
        return (text, None);
    }
    let mut end = MAX_TOOL_TEXT_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], Some(text.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::init_repo;
    use crate::store::FsStore;

    fn setup() -> (tempfile::TempDir, FsStore, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let store = init_repo(dir.path()).unwrap();
        let morph_dir = dir.path().join(".morph");
        (dir, store, morph_dir)
    }

    fn key() -> SessionKey {
        SessionKey {
            agent: "claude-code".into(),
            session_id: "sess-1".into(),
            subagent: None,
        }
    }

    fn source() -> SessionSource {
        SessionSource {
            key: key(),
            transcript: PathBuf::from("/nonexistent/sess-1.jsonl"),
        }
    }

    fn event(seq: u64, kind: &str, text: &str) -> TraceEvent {
        TraceEvent {
            id: format!("evt_{seq}"),
            seq,
            ts: "2026-01-01T00:00:00Z".into(),
            kind: kind.into(),
            payload: BTreeMap::from([("text".to_string(), serde_json::json!(text))]),
        }
    }

    fn segment(first_seq: u64, texts: &[(&str, &str)], next_offset: u64) -> SessionSegment {
        SessionSegment {
            events: texts
                .iter()
                .enumerate()
                .map(|(i, (kind, text))| event(first_seq + i as u64, kind, text))
                .collect(),
            model: Some("claude-test".into()),
            agent_version: Some("2.0.0".into()),
            usage: TokenUsage {
                input_tokens: 10,
                output_tokens: 5,
                ..TokenUsage::default()
            },
            next_offset,
        }
    }

    #[test]
    fn record_segment_stores_run_trace_and_advances_cursor() {
        let (_dir, store, morph_dir) = setup();
        let cursor = read_cursor(&morph_dir, &key());

        let outcome = record_segment(
            &store,
            &morph_dir,
            &source(),
            &cursor,
            segment(0, &[("user", "hi"), ("assistant", "hello")], 120),
            Some("9.9.9"),
        )
        .unwrap();

        let run_hash = outcome.run.expect("a run");
        assert_eq!(outcome.events, 2);
        let MorphObject::Run(run) = store.get(&run_hash).unwrap() else {
            panic!("not a run");
        };
        assert_eq!(run.agent.id, "claude-code");
        assert_eq!(run.agent.version, "2.0.0");
        assert_eq!(run.environment.model, "claude-test");
        assert_eq!(run.environment.parameters["session_id"], "sess-1");
        assert_eq!(run.environment.parameters["segment"], 0);
        assert_eq!(run.environment.parameters["input_tokens"], 10);
        assert_eq!(run.morph_version.as_deref(), Some("9.9.9"));
        let MorphObject::Trace(trace) = store.get(&Hash::from_hex(&run.trace).unwrap()).unwrap()
        else {
            panic!("not a trace");
        };
        assert_eq!(trace.events.len(), 2);

        let saved = read_cursor(&morph_dir, &key());
        assert_eq!(saved.offset, 120);
        assert_eq!(saved.events, 2);
        assert_eq!(saved.runs, vec![run_hash.to_string()]);
        assert_eq!(saved.source, Some(source()));
    }

    fn transcript_line(text: &str) -> String {
        format!(
            "{}\n",
            serde_json::json!({"type": "user", "timestamp": "2026-01-01T00:00:00Z",
                               "message": {"role": "user", "content": text}})
        )
    }

    #[test]
    fn flush_captures_the_unread_tail_of_registered_sessions() {
        let (dir, store, morph_dir) = setup();
        let transcript = dir.path().join("live.jsonl");
        std::fs::write(&transcript, transcript_line("first prompt")).unwrap();
        let live = SessionSource {
            key: key(),
            transcript: transcript.clone(),
        };
        register_session(&morph_dir, &live).unwrap();
        // A second session whose transcript is gone must not get in the way.
        register_session(
            &morph_dir,
            &SessionSource {
                key: SessionKey {
                    session_id: "gone".into(),
                    ..key()
                },
                transcript: dir.path().join("missing.jsonl"),
            },
        )
        .unwrap();

        assert_eq!(flush_open_sessions(&store, &morph_dir, &[], None), 1);
        assert_eq!(read_pending_sessions(&morph_dir).unwrap().len(), 1);
        // Nothing new: a second flush records nothing.
        assert_eq!(flush_open_sessions(&store, &morph_dir, &[], None), 0);

        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&transcript)
            .unwrap();
        f.write_all(transcript_line("second prompt").as_bytes())
            .unwrap();
        assert_eq!(flush_open_sessions(&store, &morph_dir, &[], None), 1);
        let cursor = read_cursor(&morph_dir, &key());
        assert_eq!(cursor.events, 2);
        assert_eq!(cursor.runs.len(), 2);
    }

    #[test]
    fn register_keeps_the_progress_of_a_known_session() {
        let (_dir, store, morph_dir) = setup();
        record_segment(
            &store,
            &morph_dir,
            &source(),
            &CaptureCursor::default(),
            segment(0, &[("user", "hi")], 40),
            None,
        )
        .unwrap();

        let moved = SessionSource {
            key: key(),
            transcript: PathBuf::from("/elsewhere/sess-1.jsonl"),
        };
        register_session(&morph_dir, &moved).unwrap();

        let cursor = read_cursor(&morph_dir, &key());
        assert_eq!(cursor.offset, 40);
        assert_eq!(cursor.events, 1);
        assert_eq!(cursor.source, Some(moved));
    }

    #[test]
    fn second_segment_chains_to_the_first() {
        let (_dir, store, morph_dir) = setup();
        let first = record_segment(
            &store,
            &morph_dir,
            &source(),
            &CaptureCursor::default(),
            segment(0, &[("user", "one")], 50),
            None,
        )
        .unwrap()
        .run
        .unwrap();

        let cursor = read_cursor(&morph_dir, &key());
        let second = record_segment(
            &store,
            &morph_dir,
            &source(),
            &cursor,
            segment(cursor.events, &[("user", "two")], 90),
            None,
        )
        .unwrap()
        .run
        .unwrap();

        let MorphObject::Run(run) = store.get(&second).unwrap() else {
            panic!("not a run");
        };
        assert_eq!(run.environment.parameters["segment"], 1);
        assert_eq!(
            run.environment.parameters["previous_run"],
            first.to_string()
        );
        assert_eq!(read_cursor(&morph_dir, &key()).events, 2);
    }

    #[test]
    fn empty_segment_records_nothing_but_keeps_the_offset() {
        let (_dir, store, morph_dir) = setup();
        let empty = SessionSegment {
            next_offset: 77,
            ..SessionSegment::default()
        };

        let outcome = record_segment(
            &store,
            &morph_dir,
            &source(),
            &CaptureCursor::default(),
            empty,
            None,
        )
        .unwrap();

        assert_eq!(outcome.run, None);
        assert_eq!(read_cursor(&morph_dir, &key()).offset, 77);
        assert!(read_pending_sessions(&morph_dir).unwrap().is_empty());
        assert!(store
            .list(crate::store::ObjectType::Run)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn recording_the_same_segment_twice_is_idempotent() {
        let (_dir, store, morph_dir) = setup();
        let cursor = CaptureCursor::default();
        let a = record_segment(
            &store,
            &morph_dir,
            &source(),
            &cursor,
            segment(0, &[("user", "same")], 10),
            None,
        )
        .unwrap();
        // A racing hook starts from the same stale cursor.
        let b = record_segment(
            &store,
            &morph_dir,
            &source(),
            &cursor,
            segment(0, &[("user", "same")], 10),
            None,
        )
        .unwrap();

        assert_eq!(a.run, b.run);
        assert_eq!(store.list(crate::store::ObjectType::Run).unwrap().len(), 1);
        assert_eq!(read_pending_sessions(&morph_dir).unwrap().len(), 1);
    }

    #[test]
    fn take_pending_drains_and_dedupes() {
        let (_dir, _store, morph_dir) = setup();
        let h1 = Hash::from_hex(&"a".repeat(64)).unwrap();
        let h2 = Hash::from_hex(&"b".repeat(64)).unwrap();
        append_pending_session(&morph_dir, &h1).unwrap();
        append_pending_session(&morph_dir, &h2).unwrap();
        append_pending_session(&morph_dir, &h1).unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(pending_path(&morph_dir))
            .unwrap()
            .write_all(b"not-a-hash\n")
            .unwrap();

        assert_eq!(take_pending_sessions(&morph_dir).unwrap(), vec![h1, h2]);
        assert!(take_pending_sessions(&morph_dir).unwrap().is_empty());
        assert!(read_pending_sessions(&morph_dir).unwrap().is_empty());
    }

    #[test]
    fn session_evidence_lists_run_then_trace_and_distinct_agents() {
        let (_dir, store, morph_dir) = setup();
        let first = record_segment(
            &store,
            &morph_dir,
            &source(),
            &CaptureCursor::default(),
            segment(0, &[("user", "one")], 5),
            None,
        )
        .unwrap()
        .run
        .unwrap();
        let cursor = read_cursor(&morph_dir, &key());
        let second = record_segment(
            &store,
            &morph_dir,
            &source(),
            &cursor,
            segment(1, &[("user", "two")], 9),
            None,
        )
        .unwrap()
        .run
        .unwrap();
        let missing = Hash::from_hex(&"c".repeat(64)).unwrap();

        let evidence = session_evidence(&store, &[first, missing, second]);

        assert_eq!(evidence.sessions, 2);
        assert_eq!(evidence.evidence_refs.len(), 4);
        assert_eq!(evidence.evidence_refs[0], first.to_string());
        assert_eq!(evidence.evidence_refs[2], second.to_string());
        assert_eq!(
            evidence.contributors,
            vec![CommitContributor {
                id: "claude-code".into(),
                role: Some("agent".into()),
            }]
        );
    }

    #[test]
    fn cursor_file_name_cannot_escape_the_cursor_dir() {
        let hostile = SessionKey {
            agent: "claude-code".into(),
            session_id: "../../etc/passwd".into(),
            subagent: Some(SubagentRef {
                id: "a/b".into(),
                kind: None,
            }),
        };

        let stem = hostile.file_stem();

        assert!(!stem.contains('/'));
        assert!(!stem.contains('\\'));
        let morph_dir = Path::new("/repo/.morph");
        assert_eq!(
            cursor_path(morph_dir, &hostile).parent().unwrap(),
            morph_dir.join(CURSOR_DIR)
        );
    }

    #[test]
    fn cap_tool_text_cuts_on_a_char_boundary() {
        let short = "abc";
        assert_eq!(cap_tool_text(short), (short, None));

        let long = "é".repeat(MAX_TOOL_TEXT_BYTES);
        let (kept, original) = cap_tool_text(&long);

        assert!(kept.len() <= MAX_TOOL_TEXT_BYTES);
        assert_eq!(original, Some(long.len()));
        assert!(long.starts_with(kept));
    }
}
