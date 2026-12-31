//! Tap: trace extraction and transformation for evaluation.
//!
//! Reads Morph traces and runs from the store, groups events into coherent
//! tasks, and produces structured output suitable for evaluation frameworks.
//! All evaluation-specific logic lives here — Morph's recording layer stays
//! general-purpose.

use crate::objects::{MorphObject, Run, Trace, TraceEvent};
use crate::store::{MorphError, ObjectType, Store};
use crate::Hash;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A single step extracted from a trace: one user turn + the assistant's
/// response and any tool interactions that follow.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TapStep {
    pub prompt: String,
    pub response: String,
    pub tool_calls: Vec<TapToolCall>,
    pub file_reads: Vec<TapFileEvent>,
    pub file_edits: Vec<TapFileEvent>,
    pub events: Vec<TapEvent>,
}

/// Normalized representation of a trace event for export.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TapEvent {
    #[serde(default)]
    pub id: String,
    pub seq: u64,
    pub kind: String,
    pub ts: String,
    pub text: Option<String>,
    pub payload: BTreeMap<String, serde_json::Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TapToolCall {
    /// The recorder's id for this call (`payload.call_id`), when it
    /// gave one. A tool result names the same id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: Option<String>,
    pub input: Option<String>,
    pub output: Option<String>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TapFileEvent {
    pub path: Option<String>,
    pub content: Option<String>,
}

/// Token usage data extracted from run environment parameters.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TapTokenUsage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
}

impl TapTokenUsage {
    fn from_parameters(params: &BTreeMap<String, serde_json::Value>) -> Self {
        let get = |key: &str| params.get(key).and_then(|v| v.as_u64());
        let input = get("input_tokens");
        let output = get("output_tokens");
        let total = get("total_tokens").or_else(|| input.zip(output).map(|(i, o)| i + o));
        TapTokenUsage {
            input_tokens: input,
            output_tokens: output,
            cache_read_tokens: get("cache_read_tokens").or_else(|| get("cache_read_input_tokens")),
            cache_write_tokens: get("cache_write_tokens")
                .or_else(|| get("cache_creation_input_tokens")),
            total_tokens: total,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.input_tokens.is_none()
            && self.output_tokens.is_none()
            && self.total_tokens.is_none()
            && self.cache_read_tokens.is_none()
            && self.cache_write_tokens.is_none()
    }
}

/// A complete task extracted from one run: all steps with metadata.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TapTask {
    pub run_hash: String,
    pub trace_hash: String,
    pub model: String,
    pub agent: String,
    pub agent_version: String,
    pub timestamp: String,
    pub steps: Vec<TapStep>,
    pub event_count: usize,
    pub step_count: usize,
    #[serde(default, skip_serializing_if = "TapTokenUsage::is_empty")]
    pub token_usage: TapTokenUsage,
}

/// Diagnostic report for a trace.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TapDiagnostic {
    pub run_hash: String,
    pub trace_hash: String,
    pub event_count: usize,
    pub event_kinds: BTreeMap<String, usize>,
    pub has_prompt: bool,
    pub has_response: bool,
    pub has_tool_calls: bool,
    pub has_file_reads: bool,
    pub has_file_edits: bool,
    pub has_tool_output: bool,
    pub prompt_count: usize,
    pub response_empty: bool,
    pub step_count: usize,
    pub issues: Vec<String>,
    pub prompt_lengths: Vec<usize>,
    pub response_lengths: Vec<usize>,
    pub model: String,
    pub agent: String,
    #[serde(default, skip_serializing_if = "TapTokenUsage::is_empty")]
    pub token_usage: TapTokenUsage,
}

/// Summary statistics across all runs in a repo.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TapSummary {
    pub total_runs: usize,
    pub total_traces: usize,
    pub total_events: usize,
    pub event_kind_counts: BTreeMap<String, usize>,
    pub model_counts: BTreeMap<String, usize>,
    pub agent_counts: BTreeMap<String, usize>,
    pub runs_with_metrics: usize,
    pub multi_step_runs: usize,
    pub empty_response_runs: usize,
    pub issues: Vec<String>,
}

/// Detailed statistics for a single trace (for debugging/inspection).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TapTraceStats {
    pub trace_hash: String,
    pub event_count: usize,
    pub event_kinds: BTreeMap<String, usize>,
    pub normalized_kinds: BTreeMap<String, usize>,
    pub has_structured_events: bool,
    pub prompt_lengths: Vec<usize>,
    pub response_lengths: Vec<usize>,
    pub timestamp_range: Option<(String, String)>,
    pub payload_keys: BTreeMap<String, usize>,
}

/// Filter criteria for selecting runs.
#[derive(Clone, Debug, Default)]
pub struct TapFilter {
    pub model: Option<String>,
    pub agent: Option<String>,
    pub min_steps: Option<usize>,
    pub has_tool_calls: Option<bool>,
}

fn normalize_kind(kind: &str) -> &str {
    match kind {
        "user" | "prompt" => "prompt",
        "assistant" | "response" => "response",
        _ => kind,
    }
}

fn is_prompt(kind: &str) -> bool {
    normalize_kind(kind) == "prompt"
}

fn is_response(kind: &str) -> bool {
    normalize_kind(kind) == "response"
}

fn is_tool_call(kind: &str) -> bool {
    matches!(kind, "tool_call" | "tool_use" | "function_call")
}

fn is_tool_result(kind: &str) -> bool {
    matches!(kind, "tool_result" | "tool_output" | "function_result")
}

fn is_file_read(kind: &str) -> bool {
    matches!(kind, "file_read" | "read_file")
}

fn is_file_edit(kind: &str) -> bool {
    matches!(
        kind,
        "file_edit" | "edit_file" | "write_file" | "file_write"
    )
}

fn event_text(event: &TraceEvent) -> Option<&str> {
    event.payload.get("text").and_then(|v| v.as_str())
}

fn extract_tap_event(event: &TraceEvent) -> TapEvent {
    TapEvent {
        id: event.id.clone(),
        seq: event.seq,
        kind: event.kind.clone(),
        ts: event.ts.clone(),
        text: event_text(event).map(|s| s.to_string()),
        payload: event.payload.clone(),
    }
}

fn extract_tool_call(event: &TraceEvent) -> TapToolCall {
    TapToolCall {
        id: call_id(event).map(str::to_string),
        name: event
            .payload
            .get("name")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .or_else(|| {
                event
                    .payload
                    .get("tool")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
            }),
        input: payload_text(event, "input").or_else(|| payload_text(event, "text")),
        output: None,
        error: None,
    }
}

fn payload_text(event: &TraceEvent, key: &str) -> Option<String> {
    event
        .payload
        .get(key)
        .filter(|v| !v.is_null())
        .map(|v| match v {
            serde_json::Value::String(s) => s.clone(),
            _ => v.to_string(),
        })
}

fn extract_tool_result(event: &TraceEvent) -> (Option<String>, Option<String>) {
    let output = payload_text(event, "output")
        .or_else(|| payload_text(event, "text"))
        .or_else(|| payload_text(event, "content"));
    let mut error = payload_text(event, "error");
    if error.is_none() && event.payload.get("is_error").and_then(|v| v.as_bool()) == Some(true) {
        error.clone_from(&output);
    }
    (output, error)
}

fn extract_file_event(event: &TraceEvent) -> TapFileEvent {
    TapFileEvent {
        path: event
            .payload
            .get("path")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .or_else(|| {
                event
                    .payload
                    .get("file")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
            }),
        content: payload_text(event, "new_content")
            .or_else(|| payload_text(event, "content"))
            .or_else(|| payload_text(event, "text")),
    }
}

/// Group trace events into steps. Each step starts with a prompt/user event
/// and includes all following events until the next prompt/user event.
///
/// Tool results are paired with their tool call: by `call_id` (or
/// `tool_call_id`) when the result names one, otherwise with the oldest
/// call still waiting for a result. See [`pair_tool_result`].
fn group_into_steps(events: &[TraceEvent]) -> Vec<TapStep> {
    let mut steps: Vec<TapStep> = Vec::new();
    for event in events {
        let kind = &event.kind;
        // A segment can start in the middle of a turn. Keep everything
        // preceding the first prompt, including tools without a reply.
        if steps.is_empty() || is_prompt(kind) {
            steps.push(TapStep::default());
        }
        let step = steps.last_mut().expect("created above");
        step.events.push(extract_tap_event(event));
        if is_prompt(kind) {
            step.prompt = event_text(event).unwrap_or_default().to_owned();
        } else if is_response(kind) {
            let text = event_text(event).unwrap_or_default();
            if !text.is_empty() && !step.response.is_empty() {
                step.response.push_str("\n\n");
            }
            step.response.push_str(text);
        } else if is_tool_call(kind) {
            step.tool_calls.push(extract_tool_call(event));
        } else if is_tool_result(kind) {
            let (output, error) = extract_tool_result(event);
            pair_tool_result(step, event, output, error);
        } else if is_file_read(kind) {
            step.file_reads.push(extract_file_event(event));
        } else if is_file_edit(kind) {
            step.file_edits.push(extract_file_event(event));
        }
    }
    steps
}

/// The id that ties a tool call to its result, under the keys
/// recorders use.
fn call_id(event: &TraceEvent) -> Option<&str> {
    event
        .payload
        .get("call_id")
        .or_else(|| event.payload.get("tool_call_id"))
        .or_else(|| event.payload.get("tool_use_id"))
        .and_then(|v| v.as_str())
}

/// Pair a tool result with its originating tool call.
///
/// A result that names a `call_id` goes to the call with that id and
/// to no other: when no call has it, the result belongs to an event
/// that is not a tool call (a file read or edit) and is left unpaired.
/// A result without an id goes to the oldest call still waiting,
/// because results arrive in call order.
fn pair_tool_result(
    step: &mut TapStep,
    event: &TraceEvent,
    output: Option<String>,
    error: Option<String>,
) {
    let idx = match call_id(event) {
        Some(cid) => step
            .tool_calls
            .iter()
            .position(|tc| tc.id.as_deref() == Some(cid)),
        None => step.tool_calls.iter().position(|tc| tc.output.is_none()),
    };

    if let Some(i) = idx {
        let tc = &mut step.tool_calls[i];
        if tc.output.is_none() {
            tc.output = output;
        }
        if tc.error.is_none() {
            tc.error = error;
        }
    }
}

/// Load a Run and its Trace from the store, returning both.
fn load_run_and_trace(
    store: &dyn Store,
    run_hash: &Hash,
) -> Result<(Run, Trace, Hash), MorphError> {
    let run = read_run(store, run_hash)?;
    let (trace, trace_hash) = read_trace(store, &run)?;
    Ok((run, trace, trace_hash))
}

fn read_run(store: &dyn Store, run_hash: &Hash) -> Result<Run, MorphError> {
    let obj = store.get(run_hash)?;
    if store.hash_object(&obj)? != *run_hash {
        return Err(MorphError::Serialization(format!(
            "run hash mismatch for {run_hash}"
        )));
    }
    let run = match obj {
        MorphObject::Run(r) => r,
        _ => {
            return Err(MorphError::Serialization(format!(
                "object {} is not a Run",
                run_hash
            )))
        }
    };
    Ok(run)
}

fn read_trace(store: &dyn Store, run: &Run) -> Result<(Trace, Hash), MorphError> {
    let trace_hash = Hash::from_hex(&run.trace)?;
    let trace = match store.get_filtered(&trace_hash, |_| true)? {
        MorphObject::Trace(t) => t,
        _ => {
            return Err(MorphError::Serialization(format!(
                "object {} (run.trace) is not a Trace",
                run.trace
            )))
        }
    };
    Ok((trace, trace_hash))
}

/// Extract a complete task from a single run.
pub fn extract_task(store: &dyn Store, run_hash: &Hash) -> Result<TapTask, MorphError> {
    let run = read_run(store, run_hash)?;
    task_from_run(store, run_hash, run)
}

fn task_from_run(store: &dyn Store, hash: &Hash, run: Run) -> Result<TapTask, MorphError> {
    let (trace, trace_hash) = read_trace(store, &run)?;
    let steps = group_into_steps(&trace.events);
    let event_count = trace.events.len();
    let step_count = steps.len();

    let timestamp = trace
        .events
        .first()
        .map(|e| e.ts.clone())
        .unwrap_or_default();

    let token_usage = TapTokenUsage::from_parameters(&run.environment.parameters);

    Ok(TapTask {
        run_hash: hash.to_string(),
        trace_hash: trace_hash.to_string(),
        model: run.environment.model.clone(),
        agent: run.agent.id.clone(),
        agent_version: run.agent.version.clone(),
        timestamp,
        steps,
        event_count,
        step_count,
        token_usage,
    })
}

/// Diagnose a single run/trace for recording quality issues.
pub fn diagnose_run(store: &dyn Store, run_hash: &Hash) -> Result<TapDiagnostic, MorphError> {
    let (run, trace, trace_hash) = load_run_and_trace(store, run_hash)?;
    let steps = group_into_steps(&trace.events);

    let mut event_kinds: BTreeMap<String, usize> = BTreeMap::new();
    let mut has_prompt = false;
    let mut has_response = false;
    let mut has_tool_calls = false;
    let mut has_file_reads = false;
    let mut has_file_edits = false;
    let mut has_tool_output = false;
    let mut prompt_count = 0;
    let mut response_empty = false;
    let mut prompt_lengths = Vec::new();
    let mut response_lengths = Vec::new();

    for event in &trace.events {
        *event_kinds.entry(event.kind.clone()).or_insert(0) += 1;

        if is_prompt(&event.kind) {
            has_prompt = true;
            prompt_count += 1;
            let text = event_text(event).unwrap_or("");
            prompt_lengths.push(text.len());
        }
        if is_response(&event.kind) {
            has_response = true;
            let text = event_text(event).unwrap_or("");
            response_lengths.push(text.len());
            if text.is_empty() || is_placeholder_response(text) {
                response_empty = true;
            }
        }
        if is_tool_call(&event.kind) {
            has_tool_calls = true;
        }
        if is_file_read(&event.kind) {
            has_file_reads = true;
        }
        if is_file_edit(&event.kind) {
            has_file_edits = true;
        }
        if is_tool_result(&event.kind) {
            has_tool_output = true;
        }
    }

    let mut issues = Vec::new();

    if trace.events.iter().any(|e| {
        e.payload
            .values()
            .filter_map(|v| v.as_str())
            .any(|s| s.ends_with("... [truncated]") || s.ends_with("…[truncated]"))
    }) {
        issues.push("possible truncation marker from an older recorder".into());
    }
    if !has_prompt {
        issues.push("no prompt/user event found".into());
    }
    if !has_response {
        issues.push("no response/assistant event found".into());
    }
    if response_empty {
        issues.push("response text is empty (hook may not have captured it)".into());
    }
    if !has_tool_calls && !has_file_reads && !has_file_edits {
        issues.push("no tool/file events — trace is prompt-response only (shallow)".into());
    }
    if run.environment.model == "cursor" || run.environment.model == "unknown" {
        issues.push(format!(
            "model name is '{}' — not the actual LLM model",
            run.environment.model
        ));
    }
    if run.metrics.is_empty() {
        issues.push("no metrics attached to run".into());
    }
    if prompt_lengths.iter().any(|&l| l < 10) {
        issues.push("very short prompt (<10 chars) — may be a recording artifact".into());
    }

    let token_usage = TapTokenUsage::from_parameters(&run.environment.parameters);

    Ok(TapDiagnostic {
        run_hash: run_hash.to_string(),
        trace_hash: trace_hash.to_string(),
        event_count: trace.events.len(),
        event_kinds,
        has_prompt,
        has_response,
        has_tool_calls,
        has_file_reads,
        has_file_edits,
        has_tool_output,
        prompt_count,
        response_empty,
        step_count: steps.len(),
        issues,
        prompt_lengths,
        response_lengths,
        model: run.environment.model.clone(),
        agent: run.agent.id.clone(),
        token_usage,
    })
}

fn is_placeholder_response(text: &str) -> bool {
    text == "(task completed; response not captured by hook)"
        || text.starts_with("(task completed")
        || text == "(no response)"
}

/// Summarize all runs in a repository for diagnostic overview.
pub fn summarize_repo(store: &dyn Store) -> Result<TapSummary, MorphError> {
    let run_hashes = store.list(ObjectType::Run)?;
    let trace_hashes = store.list(ObjectType::Trace)?;

    let mut total_events = 0;
    let mut event_kind_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut model_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut agent_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut runs_with_metrics = 0;
    let mut multi_step_runs = 0;
    let mut empty_response_runs = 0;
    let mut issues = Vec::new();

    for run_hash in &run_hashes {
        match load_run_and_trace(store, run_hash) {
            Ok((run, trace, _)) => {
                total_events += trace.events.len();

                for event in &trace.events {
                    *event_kind_counts
                        .entry(normalize_kind(&event.kind).to_string())
                        .or_insert(0) += 1;
                }

                *model_counts
                    .entry(run.environment.model.clone())
                    .or_insert(0) += 1;
                *agent_counts.entry(run.agent.id.clone()).or_insert(0) += 1;

                if !run.metrics.is_empty() {
                    runs_with_metrics += 1;
                }

                let steps = group_into_steps(&trace.events);
                if steps.len() > 1 {
                    multi_step_runs += 1;
                }

                let has_empty_response =
                    trace
                        .events
                        .iter()
                        .filter(|e| is_response(&e.kind))
                        .any(|e| {
                            let text = event_text(e).unwrap_or("");
                            text.is_empty()
                                || text == "(task completed; response not captured by hook)"
                        });
                if has_empty_response {
                    empty_response_runs += 1;
                }
            }
            Err(e) => {
                issues.push(format!("run {} failed to load: {}", run_hash, e));
            }
        }
    }

    let has_any_structured = event_kind_counts.iter().any(|(k, &c)| {
        c > 0 && (is_tool_call(k) || is_tool_result(k) || is_file_read(k) || is_file_edit(k))
    });
    if !has_any_structured {
        issues.push(
            "no tool/file events in any trace — all traces are shallow prompt-response".into(),
        );
    }

    let bad_model_count = model_counts.get("cursor").copied().unwrap_or(0)
        + model_counts.get("unknown").copied().unwrap_or(0);
    if bad_model_count > 0 {
        issues.push(format!(
            "{} runs have model='cursor' or 'unknown' — actual LLM model not recorded",
            bad_model_count
        ));
    }

    if empty_response_runs > 0 {
        issues.push(format!(
            "{} runs have empty or placeholder responses",
            empty_response_runs
        ));
    }

    Ok(TapSummary {
        total_runs: run_hashes.len(),
        total_traces: trace_hashes.len(),
        total_events,
        event_kind_counts,
        model_counts,
        agent_counts,
        runs_with_metrics,
        multi_step_runs,
        empty_response_runs,
        issues,
    })
}

/// Export format for evaluation: one entry per task, structured for promptfoo
/// or similar frameworks.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TapEvalCase {
    pub run_hash: String,
    pub model: String,
    pub agent: String,
    pub prompt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    pub expected_response: String,
    pub step_index: usize,
    pub total_steps: usize,
    /// Agentic exports retain the original ordered events as well as summaries.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<TapEvent>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<TapToolCall>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub file_reads: Vec<TapFileEvent>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub file_edits: Vec<TapFileEvent>,
}

/// Export mode determines how traces are converted to eval cases.
#[derive(Clone, Debug)]
pub enum ExportMode {
    /// Each step becomes a separate eval case with just its prompt.
    PromptOnly,
    /// Each step includes file context from prior steps.
    WithContext,
    /// Multi-step tasks are exported as agentic workflows.
    Agentic,
}

/// Export all runs from a store as eval cases.
pub fn export_eval_cases(
    store: &dyn Store,
    mode: &ExportMode,
) -> Result<Vec<TapEvalCase>, MorphError> {
    let mut cases = Vec::new();
    visit_tasks(store, &TapFilter::default(), |_, task| {
        cases.extend(eval_cases(&task, mode));
        Ok(())
    })?;
    Ok(cases)
}

/// Serialize one case at a time, retaining just the current task and
/// its context. Unreadable matching runs must never silently disappear.
pub fn write_eval_cases(
    store: &dyn Store,
    filter: &TapFilter,
    mode: &ExportMode,
    out: impl std::io::Write,
) -> Result<usize, MorphError> {
    use serde::ser::{SerializeSeq, Serializer};
    use std::io::Write;
    let mut out = std::io::BufWriter::new(out);
    let mut serializer = serde_json::Serializer::pretty(&mut out);
    let mut seq = serializer
        .serialize_seq(None)
        .map_err(std::io::Error::other)?;
    let mut count = 0;
    visit_tasks(store, filter, |_, task| {
        for case in eval_cases(&task, mode) {
            seq.serialize_element(&case)
                .map_err(std::io::Error::other)?;
            count += 1;
        }
        Ok(())
    })?;
    seq.end().map_err(std::io::Error::other)?;
    writeln!(out)?;
    out.flush()?;
    Ok(count)
}

/// Compute detailed statistics for a single trace (for debugging).
pub fn trace_stats(store: &dyn Store, trace_hash: &Hash) -> Result<TapTraceStats, MorphError> {
    let obj = store.get(trace_hash)?;
    let trace = match obj {
        MorphObject::Trace(t) => t,
        _ => {
            return Err(MorphError::Serialization(format!(
                "object {} is not a Trace",
                trace_hash
            )))
        }
    };

    let mut event_kinds: BTreeMap<String, usize> = BTreeMap::new();
    let mut normalized_kinds: BTreeMap<String, usize> = BTreeMap::new();
    let mut prompt_lengths = Vec::new();
    let mut response_lengths = Vec::new();
    let mut payload_keys: BTreeMap<String, usize> = BTreeMap::new();
    let mut first_ts: Option<String> = None;
    let mut last_ts: Option<String> = None;

    for event in &trace.events {
        *event_kinds.entry(event.kind.clone()).or_insert(0) += 1;
        *normalized_kinds
            .entry(normalize_kind(&event.kind).to_string())
            .or_insert(0) += 1;

        for key in event.payload.keys() {
            *payload_keys.entry(key.clone()).or_insert(0) += 1;
        }

        if is_prompt(&event.kind) {
            prompt_lengths.push(event_text(event).unwrap_or("").len());
        }
        if is_response(&event.kind) {
            response_lengths.push(event_text(event).unwrap_or("").len());
        }

        if first_ts.is_none() {
            first_ts = Some(event.ts.clone());
        }
        last_ts = Some(event.ts.clone());
    }

    let has_structured_events = trace.events.iter().any(|e| {
        is_tool_call(&e.kind)
            || is_tool_result(&e.kind)
            || is_file_read(&e.kind)
            || is_file_edit(&e.kind)
    });

    let timestamp_range = first_ts.zip(last_ts);

    Ok(TapTraceStats {
        trace_hash: trace_hash.to_string(),
        event_count: trace.events.len(),
        event_kinds,
        normalized_kinds,
        has_structured_events,
        prompt_lengths,
        response_lengths,
        timestamp_range,
        payload_keys,
    })
}

/// List run hashes that match the given filter criteria.
pub fn filter_runs(store: &dyn Store, filter: &TapFilter) -> Result<Vec<Hash>, MorphError> {
    let mut matched = Vec::new();
    visit_tasks(store, filter, |hash, _| {
        matched.push(hash);
        Ok(())
    })?;
    Ok(matched)
}

fn visit_tasks(
    store: &dyn Store,
    filter: &TapFilter,
    mut visit: impl FnMut(Hash, TapTask) -> Result<(), MorphError>,
) -> Result<(), MorphError> {
    for hash in store.list(ObjectType::Run)? {
        let run = read_run(store, &hash)?;
        if filter
            .model
            .as_ref()
            .is_some_and(|m| !run.environment.model.contains(m))
            || filter
                .agent
                .as_ref()
                .is_some_and(|a| !run.agent.id.contains(a))
        {
            continue;
        }
        let task = task_from_run(store, &hash, run)?;
        if filter.min_steps.is_some_and(|min| task.steps.len() < min)
            || filter.has_tool_calls.is_some_and(|want| {
                task.steps.iter().any(|step| !step.tool_calls.is_empty()) != want
            })
        {
            continue;
        }
        visit(hash, task)?;
    }
    Ok(())
}

/// Convert a single task into eval cases (public API for filtered export).
pub fn task_to_eval_cases(task: &TapTask, mode: &ExportMode) -> Vec<TapEvalCase> {
    eval_cases(task, mode).collect()
}

fn eval_cases<'a>(
    task: &'a TapTask,
    mode: &'a ExportMode,
) -> impl Iterator<Item = TapEvalCase> + 'a {
    let mut accumulated_context = Vec::new();

    task.steps.iter().enumerate().filter_map(move |(i, step)| {
        if matches!(mode, ExportMode::PromptOnly)
            && step.prompt.is_empty()
            && step.response.is_empty()
        {
            return None;
        }

        let context = match mode {
            ExportMode::PromptOnly => None,
            ExportMode::WithContext | ExportMode::Agentic => {
                if accumulated_context.is_empty() {
                    None
                } else {
                    Some(accumulated_context.join("\n\n---\n\n"))
                }
            }
        };

        let tool_calls = match mode {
            ExportMode::Agentic => step.tool_calls.clone(),
            _ => Vec::new(),
        };
        let file_reads = match mode {
            ExportMode::Agentic | ExportMode::WithContext => step.file_reads.clone(),
            _ => Vec::new(),
        };
        let file_edits = match mode {
            ExportMode::Agentic | ExportMode::WithContext => step.file_edits.clone(),
            _ => Vec::new(),
        };

        let case = TapEvalCase {
            run_hash: task.run_hash.clone(),
            model: task.model.clone(),
            agent: task.agent.clone(),
            prompt: step.prompt.clone(),
            context,
            expected_response: step.response.clone(),
            step_index: i,
            total_steps: task.steps.len(),
            events: if matches!(mode, ExportMode::Agentic) {
                step.events.clone()
            } else {
                Vec::new()
            },
            tool_calls,
            file_reads,
            file_edits,
        };

        if matches!(mode, ExportMode::PromptOnly) || i + 1 == task.steps.len() {
            return Some(case);
        }
        // Accumulate full context, including a prompt with no assistant reply.
        if !step.prompt.is_empty() || !step.response.is_empty() {
            accumulated_context.push(format!(
                "[Step {}] User: {}\nAssistant: {}",
                i + 1,
                step.prompt,
                step.response,
            ));
        }
        for fr in &step.file_reads {
            match (&fr.path, &fr.content) {
                (Some(path), Some(content)) => {
                    accumulated_context.push(format!("[File read: {}]\n{}", path, content,));
                }
                (Some(path), None) => {
                    accumulated_context.push(format!("[File read: {}]", path));
                }
                _ => {}
            }
        }
        for fe in &step.file_edits {
            match (&fe.path, &fe.content) {
                (Some(path), Some(content)) => {
                    accumulated_context.push(format!("[File edit: {}]\n{}", path, content,));
                }
                (Some(path), None) => {
                    accumulated_context.push(format!("[File edit: {}]", path));
                }
                _ => {}
            }
        }
        for tc in &step.tool_calls {
            let name = tc.name.as_deref().unwrap_or("tool");
            if let Some(ref output) = tc.output {
                accumulated_context.push(format!("[Tool: {}] {}", name, output,));
            }
        }
        Some(case)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::*;

    fn setup_store() -> (tempfile::TempDir, Box<dyn Store>) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let _ = crate::repo::init_repo(root).unwrap();
        let morph_dir = root.join(".morph");
        let store = crate::open_store(&morph_dir).unwrap();
        (dir, store)
    }

    fn make_trace_events(specs: &[(&str, &str)]) -> Vec<TraceEvent> {
        specs
            .iter()
            .enumerate()
            .map(|(i, (kind, text))| {
                let mut payload = BTreeMap::new();
                payload.insert("text".into(), serde_json::Value::String(text.to_string()));
                TraceEvent {
                    id: format!("evt_{}", i),
                    seq: i as u64,
                    ts: "2026-01-01T00:00:00Z".into(),
                    kind: kind.to_string(),
                    payload,
                }
            })
            .collect()
    }

    fn store_run_with_events(
        store: &dyn Store,
        events: Vec<TraceEvent>,
        model: &str,
        agent: &str,
    ) -> Hash {
        let trace = MorphObject::Trace(Trace { events });
        let trace_hash = store.put(&trace).unwrap();

        let identity = crate::identity::identity_pipeline();
        let pipeline_hash = store.put(&identity).unwrap();

        let run = MorphObject::Run(Run {
            pipeline: pipeline_hash.to_string(),
            commit: None,
            environment: RunEnvironment {
                model: model.into(),
                version: "1.0".into(),
                parameters: BTreeMap::new(),
                toolchain: BTreeMap::new(),
            },
            input_state_hash: "0".repeat(64),
            output_artifacts: vec![],
            metrics: BTreeMap::new(),
            trace: trace_hash.to_string(),
            agent: AgentInfo {
                id: agent.into(),
                version: "1.0".into(),
                policy: None,
                instance_id: None,
            },
            contributors: None,
            morph_version: None,
        });
        store.put(&run).unwrap()
    }

    #[test]
    fn group_simple_prompt_response() {
        let events = make_trace_events(&[("prompt", "What is 2+2?"), ("response", "4")]);
        let steps = group_into_steps(&events);
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].prompt, "What is 2+2?");
        assert_eq!(steps[0].response, "4");
    }

    #[test]
    fn group_user_assistant_aliases() {
        let events = make_trace_events(&[("user", "Hello"), ("assistant", "Hi there")]);
        let steps = group_into_steps(&events);
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].prompt, "Hello");
        assert_eq!(steps[0].response, "Hi there");
    }

    #[test]
    fn group_multi_step() {
        let events = make_trace_events(&[
            ("prompt", "Step 1"),
            ("response", "Reply 1"),
            ("prompt", "Step 2"),
            ("response", "Reply 2"),
        ]);
        let steps = group_into_steps(&events);
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0].prompt, "Step 1");
        assert_eq!(steps[1].prompt, "Step 2");
        assert_eq!(steps[1].response, "Reply 2");
    }

    #[test]
    fn group_with_tool_calls() {
        let mut events = make_trace_events(&[
            ("prompt", "Build a server"),
            ("assistant", "Creating files"),
        ]);
        let mut tc_payload = BTreeMap::new();
        tc_payload.insert("name".into(), serde_json::json!("write_file"));
        tc_payload.insert("input".into(), serde_json::json!("server.py"));
        events.push(TraceEvent {
            id: "evt_tc".into(),
            seq: 2,
            ts: "2026-01-01T00:00:00Z".into(),
            kind: "tool_call".into(),
            payload: tc_payload,
        });
        let mut tr_payload = BTreeMap::new();
        tr_payload.insert("output".into(), serde_json::json!("file written"));
        events.push(TraceEvent {
            id: "evt_tr".into(),
            seq: 3,
            ts: "2026-01-01T00:00:00Z".into(),
            kind: "tool_result".into(),
            payload: tr_payload,
        });
        events.push(TraceEvent {
            id: "evt_r2".into(),
            seq: 4,
            ts: "2026-01-01T00:00:00Z".into(),
            kind: "assistant".into(),
            payload: {
                let mut p = BTreeMap::new();
                p.insert("text".into(), serde_json::json!("Done!"));
                p
            },
        });

        let steps = group_into_steps(&events);
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].tool_calls.len(), 1);
        assert_eq!(steps[0].tool_calls[0].name.as_deref(), Some("write_file"));
        assert_eq!(
            steps[0].tool_calls[0].output.as_deref(),
            Some("file written")
        );
        assert!(steps[0].response.contains("Done!"));
    }

    #[test]
    fn group_with_file_events() {
        let mut events = make_trace_events(&[("prompt", "Read the config")]);
        let mut fr_payload = BTreeMap::new();
        fr_payload.insert("path".into(), serde_json::json!("config.toml"));
        fr_payload.insert("content".into(), serde_json::json!("[server]\nport=8080"));
        events.push(TraceEvent {
            id: "evt_fr".into(),
            seq: 1,
            ts: "2026-01-01T00:00:00Z".into(),
            kind: "file_read".into(),
            payload: fr_payload,
        });
        events.push(TraceEvent {
            id: "evt_r".into(),
            seq: 2,
            ts: "2026-01-01T00:00:00Z".into(),
            kind: "response".into(),
            payload: {
                let mut p = BTreeMap::new();
                p.insert("text".into(), serde_json::json!("Config says port 8080"));
                p
            },
        });

        let steps = group_into_steps(&events);
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].file_reads.len(), 1);
        assert_eq!(steps[0].file_reads[0].path.as_deref(), Some("config.toml"));
    }

    #[test]
    fn group_empty_trace() {
        let steps = group_into_steps(&[]);
        assert!(steps.is_empty());
    }

    #[test]
    fn group_multiple_prompts_single_response() {
        let events = make_trace_events(&[
            ("prompt", "First question"),
            ("prompt", "Follow-up"),
            ("response", "Combined answer"),
        ]);
        let steps = group_into_steps(&events);
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0].prompt, "First question");
        assert!(steps[0].response.is_empty());
        assert_eq!(steps[1].prompt, "Follow-up");
        assert_eq!(steps[1].response, "Combined answer");
    }

    #[test]
    fn extract_task_from_store() {
        let (_dir, store) = setup_store();
        let events = make_trace_events(&[
            ("prompt", "Explain recursion"),
            ("response", "Recursion is when a function calls itself."),
        ]);
        let run_hash = store_run_with_events(store.as_ref(), events, "gpt-4o", "cursor");
        let task = extract_task(store.as_ref(), &run_hash).unwrap();

        assert_eq!(task.model, "gpt-4o");
        assert_eq!(task.agent, "cursor");
        assert_eq!(task.steps.len(), 1);
        assert_eq!(task.steps[0].prompt, "Explain recursion");
        assert_eq!(task.event_count, 2);
    }

    #[test]
    fn diagnose_shallow_trace() {
        let (_dir, store) = setup_store();
        let events = make_trace_events(&[("prompt", "Do something"), ("response", "Done")]);
        let run_hash = store_run_with_events(store.as_ref(), events, "cursor", "cursor");
        let diag = diagnose_run(store.as_ref(), &run_hash).unwrap();

        assert!(diag.has_prompt);
        assert!(diag.has_response);
        assert!(!diag.has_tool_calls);
        assert!(!diag.has_file_reads);
        assert!(diag.issues.iter().any(|i| i.contains("shallow")));
        assert!(diag.issues.iter().any(|i| i.contains("model name")));
    }

    #[test]
    fn diagnose_empty_response() {
        let (_dir, store) = setup_store();
        let events = make_trace_events(&[("prompt", "Do something"), ("response", "")]);
        let run_hash = store_run_with_events(store.as_ref(), events, "gpt-4o", "cursor");
        let diag = diagnose_run(store.as_ref(), &run_hash).unwrap();

        assert!(diag.response_empty);
        assert!(diag.issues.iter().any(|i| i.contains("empty")));
    }

    #[test]
    fn summarize_repo_counts() {
        let (_dir, store) = setup_store();
        let events1 = make_trace_events(&[("prompt", "Task 1"), ("response", "Done 1")]);
        store_run_with_events(store.as_ref(), events1, "gpt-4o", "cursor");

        let events2 = make_trace_events(&[
            ("prompt", "Task 2a"),
            ("response", "Part 1"),
            ("prompt", "Task 2b"),
            ("response", "Part 2"),
        ]);
        store_run_with_events(store.as_ref(), events2, "claude-4", "opencode");

        let summary = summarize_repo(store.as_ref()).unwrap();
        assert_eq!(summary.total_runs, 2);
        assert_eq!(summary.total_events, 6);
        assert_eq!(summary.multi_step_runs, 1);
        assert_eq!(summary.model_counts.get("gpt-4o"), Some(&1));
        assert_eq!(summary.model_counts.get("claude-4"), Some(&1));
    }

    #[test]
    fn export_prompt_only() {
        let (_dir, store) = setup_store();
        let events = make_trace_events(&[("prompt", "Fix the bug"), ("response", "Bug fixed")]);
        store_run_with_events(store.as_ref(), events, "gpt-4o", "test");

        let cases = export_eval_cases(store.as_ref(), &ExportMode::PromptOnly).unwrap();
        assert_eq!(cases.len(), 1);
        assert_eq!(cases[0].prompt, "Fix the bug");
        assert_eq!(cases[0].expected_response, "Bug fixed");
        assert!(cases[0].context.is_none());
    }

    #[test]
    fn export_agentic_multi_step() {
        let (_dir, store) = setup_store();
        let events = make_trace_events(&[
            ("prompt", "Build feature"),
            ("response", "Starting build"),
            ("prompt", "Now test it"),
            ("response", "Tests pass"),
        ]);
        store_run_with_events(store.as_ref(), events, "gpt-4o", "test");

        let cases = export_eval_cases(store.as_ref(), &ExportMode::Agentic).unwrap();
        assert_eq!(cases.len(), 2);
        assert_eq!(cases[0].step_index, 0);
        assert!(cases[0].context.is_none());
        assert_eq!(cases[1].step_index, 1);
        assert!(cases[1].context.is_some());
    }

    #[test]
    fn normalize_kind_handles_aliases() {
        assert_eq!(normalize_kind("user"), "prompt");
        assert_eq!(normalize_kind("prompt"), "prompt");
        assert_eq!(normalize_kind("assistant"), "response");
        assert_eq!(normalize_kind("response"), "response");
        assert_eq!(normalize_kind("tool_call"), "tool_call");
    }

    #[test]
    fn extract_task_fails_on_non_run() {
        let (_dir, store) = setup_store();
        let blob = MorphObject::Blob(Blob {
            kind: "x".into(),
            content: serde_json::json!({}),
        });
        let hash = store.put(&blob).unwrap();
        assert!(extract_task(store.as_ref(), &hash).is_err());
    }

    #[test]
    fn trace_stats_reports_event_details() {
        let (_dir, store) = setup_store();
        let events = make_trace_events(&[
            ("user", "Hello world"),
            ("assistant", "Hi"),
            ("user", "Another question here"),
            ("assistant", "Short"),
        ]);
        let trace = MorphObject::Trace(Trace { events });
        let trace_hash = store.put(&trace).unwrap();

        let stats = trace_stats(store.as_ref(), &trace_hash).unwrap();
        assert_eq!(stats.event_count, 4);
        assert_eq!(stats.event_kinds.get("user"), Some(&2));
        assert_eq!(stats.event_kinds.get("assistant"), Some(&2));
        assert_eq!(stats.normalized_kinds.get("prompt"), Some(&2));
        assert_eq!(stats.normalized_kinds.get("response"), Some(&2));
        assert!(!stats.has_structured_events);
        assert_eq!(stats.prompt_lengths.len(), 2);
        assert_eq!(stats.response_lengths.len(), 2);
        assert!(stats.payload_keys.contains_key("text"));
    }

    #[test]
    fn trace_stats_detects_structured_events() {
        let (_dir, store) = setup_store();
        let mut events = make_trace_events(&[("prompt", "Do it")]);
        let mut tc_payload = BTreeMap::new();
        tc_payload.insert("name".into(), serde_json::json!("read_file"));
        events.push(TraceEvent {
            id: "evt_tc".into(),
            seq: 1,
            ts: "2026-01-01T00:00:00Z".into(),
            kind: "tool_call".into(),
            payload: tc_payload,
        });
        let trace = MorphObject::Trace(Trace { events });
        let trace_hash = store.put(&trace).unwrap();

        let stats = trace_stats(store.as_ref(), &trace_hash).unwrap();
        assert!(stats.has_structured_events);
    }

    #[test]
    fn filter_runs_by_model() {
        let (_dir, store) = setup_store();
        let events1 = make_trace_events(&[("prompt", "A"), ("response", "B")]);
        store_run_with_events(store.as_ref(), events1, "gpt-4o", "cursor");

        let events2 = make_trace_events(&[("prompt", "C"), ("response", "D")]);
        store_run_with_events(store.as_ref(), events2, "claude-4", "opencode");

        let filter = TapFilter {
            model: Some("gpt".into()),
            ..Default::default()
        };
        let matched = filter_runs(store.as_ref(), &filter).unwrap();
        assert_eq!(matched.len(), 1);

        let filter_all = TapFilter::default();
        let matched_all = filter_runs(store.as_ref(), &filter_all).unwrap();
        assert_eq!(matched_all.len(), 2);
    }

    #[test]
    fn filter_runs_by_min_steps() {
        let (_dir, store) = setup_store();
        let events1 = make_trace_events(&[("prompt", "A"), ("response", "B")]);
        store_run_with_events(store.as_ref(), events1, "gpt-4o", "cursor");

        let events2 = make_trace_events(&[
            ("prompt", "C"),
            ("response", "D"),
            ("prompt", "E"),
            ("response", "F"),
        ]);
        store_run_with_events(store.as_ref(), events2, "gpt-4o", "cursor");

        let filter = TapFilter {
            min_steps: Some(2),
            ..Default::default()
        };
        let matched = filter_runs(store.as_ref(), &filter).unwrap();
        assert_eq!(matched.len(), 1);
    }

    #[test]
    fn diagnose_includes_prompt_lengths_and_model() {
        let (_dir, store) = setup_store();
        let events = make_trace_events(&[
            ("prompt", "Hi"),
            ("response", "Hello there, nice to meet you!"),
        ]);
        let run_hash = store_run_with_events(store.as_ref(), events, "gpt-4o", "cursor");
        let diag = diagnose_run(store.as_ref(), &run_hash).unwrap();

        assert_eq!(diag.model, "gpt-4o");
        assert_eq!(diag.agent, "cursor");
        assert_eq!(diag.prompt_lengths, vec![2]);
        assert_eq!(diag.response_lengths, vec![30]);
        assert!(diag.issues.iter().any(|i| i.contains("very short prompt")));
    }

    #[test]
    fn placeholder_response_detected() {
        assert!(is_placeholder_response(
            "(task completed; response not captured by hook)"
        ));
        assert!(is_placeholder_response("(task completed)"));
        assert!(is_placeholder_response("(no response)"));
        assert!(!is_placeholder_response("This is a real response"));
    }

    #[test]
    fn tool_results_without_ids_pair_in_call_order() {
        let mut events = make_trace_events(&[("prompt", "Do work")]);

        let mut tc1 = BTreeMap::new();
        tc1.insert("name".into(), serde_json::json!("read_file"));
        tc1.insert("input".into(), serde_json::json!("a.txt"));
        events.push(TraceEvent {
            id: "tc1".into(),
            seq: 1,
            ts: "2026-01-01T00:00:00Z".into(),
            kind: "tool_call".into(),
            payload: tc1,
        });

        let mut tc2 = BTreeMap::new();
        tc2.insert("name".into(), serde_json::json!("write_file"));
        tc2.insert("input".into(), serde_json::json!("b.txt"));
        events.push(TraceEvent {
            id: "tc2".into(),
            seq: 2,
            ts: "2026-01-01T00:00:00Z".into(),
            kind: "tool_call".into(),
            payload: tc2,
        });

        let mut tr1 = BTreeMap::new();
        tr1.insert("output".into(), serde_json::json!("contents of a"));
        events.push(TraceEvent {
            id: "tr1".into(),
            seq: 3,
            ts: "2026-01-01T00:00:00Z".into(),
            kind: "tool_result".into(),
            payload: tr1,
        });

        let mut tr2 = BTreeMap::new();
        tr2.insert("output".into(), serde_json::json!("written"));
        events.push(TraceEvent {
            id: "tr2".into(),
            seq: 4,
            ts: "2026-01-01T00:00:00Z".into(),
            kind: "tool_result".into(),
            payload: tr2,
        });

        let steps = group_into_steps(&events);
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].tool_calls.len(), 2);
        // Results without ids arrive in call order: first result,
        // first unpaired call.
        assert_eq!(
            steps[0].tool_calls[0].output.as_deref(),
            Some("contents of a")
        );
        assert_eq!(steps[0].tool_calls[1].output.as_deref(), Some("written"));
    }

    fn tool_event(seq: u64, kind: &str, fields: &[(&str, &str)]) -> TraceEvent {
        TraceEvent {
            id: format!("evt_{seq}"),
            seq,
            ts: "2026-01-01T00:00:00Z".into(),
            kind: kind.into(),
            payload: fields
                .iter()
                .map(|(k, v)| (k.to_string(), serde_json::json!(v)))
                .collect(),
        }
    }

    #[test]
    fn tool_result_pairs_by_call_id_when_results_arrive_out_of_order() {
        let mut events = make_trace_events(&[("prompt", "Do work")]);
        events.push(tool_event(
            1,
            "tool_call",
            &[("name", "Bash"), ("call_id", "a"), ("text", "ls")],
        ));
        events.push(tool_event(
            2,
            "tool_call",
            &[("name", "Bash"), ("call_id", "b"), ("text", "pwd")],
        ));
        events.push(tool_event(
            3,
            "tool_call",
            &[("name", "Bash"), ("call_id", "c"), ("text", "id")],
        ));
        events.push(tool_event(
            4,
            "tool_result",
            &[("call_id", "b"), ("text", "/repo")],
        ));
        events.push(tool_event(
            5,
            "tool_result",
            &[("call_id", "a"), ("text", "file.txt")],
        ));
        events.push(tool_event(
            6,
            "tool_result",
            &[("call_id", "c"), ("text", "uid=501")],
        ));

        let steps = group_into_steps(&events);

        let calls = &steps[0].tool_calls;
        assert_eq!(calls[0].id.as_deref(), Some("a"));
        assert_eq!(calls[0].output.as_deref(), Some("file.txt"));
        assert_eq!(calls[1].output.as_deref(), Some("/repo"));
        assert_eq!(calls[2].output.as_deref(), Some("uid=501"));
    }

    #[test]
    fn result_of_a_file_event_is_not_given_to_another_tool_call() {
        // A Read is a `file_read` event, not a tool call. Its result
        // names the Read's id and must not land on the pending Bash.
        let mut events = make_trace_events(&[("prompt", "Do work")]);
        events.push(tool_event(
            1,
            "tool_call",
            &[("name", "Bash"), ("call_id", "bash-1"), ("text", "make")],
        ));
        events.push(tool_event(
            2,
            "file_read",
            &[("name", "Read"), ("call_id", "read-1"), ("path", "a.rs")],
        ));
        events.push(tool_event(
            3,
            "tool_result",
            &[("call_id", "read-1"), ("text", "fn main() {}")],
        ));

        let steps = group_into_steps(&events);

        assert_eq!(steps[0].tool_calls.len(), 1);
        assert_eq!(steps[0].tool_calls[0].output, None);
    }

    #[test]
    fn token_usage_extracted_from_run_parameters() {
        let (_dir, store) = setup_store();
        let events = make_trace_events(&[("user", "Hello"), ("assistant", "Hi")]);
        let trace = MorphObject::Trace(Trace { events });
        let trace_hash = store.put(&trace).unwrap();

        let identity = crate::identity::identity_pipeline();
        let pipeline_hash = store.put(&identity).unwrap();

        let mut params = BTreeMap::new();
        params.insert("input_tokens".into(), serde_json::json!(1500));
        params.insert("output_tokens".into(), serde_json::json!(500));
        params.insert("cache_read_tokens".into(), serde_json::json!(1000));

        let run = MorphObject::Run(Run {
            pipeline: pipeline_hash.to_string(),
            commit: None,
            environment: RunEnvironment {
                model: "claude-opus-4".into(),
                version: "1.0".into(),
                parameters: params,
                toolchain: BTreeMap::new(),
            },
            input_state_hash: "0".repeat(64),
            output_artifacts: vec![],
            metrics: BTreeMap::new(),
            trace: trace_hash.to_string(),
            agent: AgentInfo {
                id: "cursor".into(),
                version: "1.0".into(),
                policy: None,
                instance_id: None,
            },
            contributors: None,
            morph_version: None,
        });
        let run_hash = store.put(&run).unwrap();

        let task = extract_task(store.as_ref(), &run_hash).unwrap();
        assert_eq!(task.token_usage.input_tokens, Some(1500));
        assert_eq!(task.token_usage.output_tokens, Some(500));
        assert_eq!(task.token_usage.cache_read_tokens, Some(1000));
        assert_eq!(task.token_usage.total_tokens, Some(2000));
        assert!(!task.token_usage.is_empty());

        let diag = diagnose_run(store.as_ref(), &run_hash).unwrap();
        assert_eq!(diag.token_usage.input_tokens, Some(1500));
    }

    #[test]
    fn export_context_includes_file_content() {
        let (_dir, store) = setup_store();
        let mut events = make_trace_events(&[("prompt", "Read the config")]);

        let mut fr_payload = BTreeMap::new();
        fr_payload.insert("path".into(), serde_json::json!("config.toml"));
        fr_payload.insert("content".into(), serde_json::json!("[server]\nport=8080"));
        events.push(TraceEvent {
            id: "evt_fr".into(),
            seq: 1,
            ts: "2026-01-01T00:00:00Z".into(),
            kind: "file_read".into(),
            payload: fr_payload,
        });
        events.push(TraceEvent {
            id: "evt_r".into(),
            seq: 2,
            ts: "2026-01-01T00:00:00Z".into(),
            kind: "response".into(),
            payload: {
                let mut p = BTreeMap::new();
                p.insert("text".into(), serde_json::json!("Config says port 8080"));
                p
            },
        });
        events.push(TraceEvent {
            id: "evt_p2".into(),
            seq: 3,
            ts: "2026-01-01T00:00:00Z".into(),
            kind: "prompt".into(),
            payload: {
                let mut p = BTreeMap::new();
                p.insert("text".into(), serde_json::json!("Change the port"));
                p
            },
        });
        events.push(TraceEvent {
            id: "evt_r2".into(),
            seq: 4,
            ts: "2026-01-01T00:00:00Z".into(),
            kind: "response".into(),
            payload: {
                let mut p = BTreeMap::new();
                p.insert("text".into(), serde_json::json!("Done"));
                p
            },
        });

        let run_hash = store_run_with_events(store.as_ref(), events, "gpt-4o", "test");
        let task = extract_task(store.as_ref(), &run_hash).unwrap();
        let cases = task_to_eval_cases(&task, &ExportMode::WithContext);

        assert_eq!(cases.len(), 2);
        let ctx = cases[1]
            .context
            .as_ref()
            .expect("step 2 should have context");
        assert!(
            ctx.contains("config.toml"),
            "context should mention file path"
        );
        assert!(
            ctx.contains("port=8080"),
            "context should include file content"
        );
    }
}
