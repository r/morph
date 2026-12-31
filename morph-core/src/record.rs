//! Ingest execution evidence: run record and eval record (v0-spec §6.6, §6.7).

use crate::identity::identity_pipeline;
use crate::objects::{AgentInfo, MorphObject, Run, RunEnvironment, Trace, TraceEvent};
use crate::store::{MorphError, Store};
use crate::time::now_rfc3339_utc;
use crate::Hash;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Ingest a Run from JSON. Optionally ingest trace and artifacts first so refs resolve.
/// Returns the Run's hash.
pub fn record_run(
    store: &dyn Store,
    run_path: &Path,
    trace_path: Option<&Path>,
    artifact_paths: &[&Path],
) -> Result<Hash, MorphError> {
    record_run_checked(store, run_path, trace_path, artifact_paths, None)
}

/// Import an exported pair. A producer without a Morph store may leave
/// both references null. Fill them from the supplied trace only, without
/// changing either source file or accepting a mismatched declared hash.
pub fn record_run_checked(
    store: &dyn Store,
    run_path: &Path,
    trace_path: Option<&Path>,
    artifact_paths: &[&Path],
    expected_events: Option<usize>,
) -> Result<Hash, MorphError> {
    let invalid = |e: serde_json::Error| MorphError::Serialization(e.to_string());
    let mut doc: serde_json::Value =
        serde_json::from_slice(&std::fs::read(run_path)?).map_err(invalid)?;
    if doc.get("type").and_then(|v| v.as_str()) != Some("run") {
        return Err(MorphError::Serialization("file is not a Run object".into()));
    }

    if let Some(tp) = trace_path {
        let obj: MorphObject = serde_json::from_slice(&std::fs::read(tp)?).map_err(invalid)?;
        let MorphObject::Trace(trace) = &obj else {
            return Err(MorphError::Serialization(
                "file is not a Trace object".into(),
            ));
        };
        if expected_events.is_some_and(|n| n != trace.events.len()) {
            return Err(MorphError::Serialization(
                "trace event count differs from index".into(),
            ));
        }
        let hash = store.hash_object(&obj)?.to_string();
        if doc.get("trace").is_some_and(|v| v.is_null())
            && doc.get("pipeline").is_some_and(|v| v.is_null())
        {
            if let Some(params) = doc
                .get_mut("environment")
                .and_then(|env| env.get_mut("parameters"))
                .and_then(|v| v.as_object_mut())
            {
                if !params.contains_key("capture") {
                    let mut observed: BTreeMap<_, _> = std::mem::take(params).into_iter().collect();
                    if let Some(turn) = observed.get("suite").and_then(|s| s.get("turn")).cloned() {
                        observed.entry("turn_id".into()).or_insert(turn);
                    }
                    crate::capture::CaptureReport::default().record(
                        store,
                        &mut observed,
                        &trace.events,
                    )?;
                    params.extend(observed);
                }
            }
            doc["trace"] = hash.into();
            doc["pipeline"] = crate::extract::store_session_pipeline(store, &trace.events)?
                .to_string()
                .into();
        } else if doc["trace"] != hash {
            return Err(MorphError::Serialization(format!(
                "trace hash mismatch: computed {} vs run.trace {}",
                hash, doc["trace"]
            )));
        }
        store.put(&obj)?;
    }

    let run_obj: MorphObject = serde_json::from_value(doc).map_err(invalid)?;
    for ap in artifact_paths {
        let art_json = std::fs::read_to_string(ap)?;
        let art_obj: MorphObject = serde_json::from_str(&art_json)
            .map_err(|e| MorphError::Serialization(e.to_string()))?;
        store.put(&art_obj)?;
    }

    let hash = store.put(&run_obj)?;
    Ok(hash)
}

/// A receipt contains references only. The caller chooses when to load the content.
pub fn session_receipt(
    store: &dyn Store,
    hash: Hash,
    queued: bool,
) -> Result<serde_json::Value, MorphError> {
    let MorphObject::Run(run) = store.get(&hash)? else {
        return Err(MorphError::Serialization(format!(
            "expected a run at {hash}"
        )));
    };
    let prompts = match store.get(&Hash::from_hex(&run.pipeline)?) {
        Ok(MorphObject::Pipeline(p)) => Some(p.prompts),
        Err(MorphError::NotFound(_)) => None,
        Ok(_) => {
            return Err(MorphError::Serialization(format!(
                "expected a pipeline at {}",
                run.pipeline
            )))
        }
        Err(err) => return Err(err),
    };
    let mut receipt = serde_json::json!({
        "run": hash, "trace": run.trace, "pipeline": run.pipeline,
        "prompts": prompts, "queued": queued,
        "session_id": run.environment.parameters.get("session_id"),
    });
    for key in [
        "capture",
        "turn_id",
        "revision",
        "previous_run",
        "source_start",
        "source_end",
    ] {
        if let Some(v) = run.environment.parameters.get(key) {
            receipt[key] = v.clone();
        }
    }
    Ok(receipt)
}

/// Order by local ingestion time, with hashes breaking ties.
pub fn list_sessions(store: &dyn Store, morph_dir: &Path) -> Result<Vec<Hash>, MorphError> {
    let mut runs = store.list(crate::ObjectType::Run)?;
    runs.sort_by_cached_key(|hash| {
        (
            std::cmp::Reverse(
                morph_dir
                    .join(format!("runs/{hash}.json"))
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok(),
            ),
            hash.to_string(),
        )
    });
    Ok(runs)
}

/// The CLI and MCP expose the same links without loading large traces.
pub fn session_list_json(
    store: &dyn Store,
    runs: &[Hash],
) -> Result<serde_json::Value, MorphError> {
    let mut entries = Vec::with_capacity(runs.len());
    for hash in runs {
        let MorphObject::Run(r) = store.get(hash)? else {
            return Err(MorphError::Serialization(format!(
                "expected a run at {hash}"
            )));
        };
        let mut entry = serde_json::json!({
            "hash": hash, "short": hash.short(), "agent_id": r.agent.id, "agent_version": r.agent.version,
            "model": r.environment.model, "model_version": r.environment.version,
            "morph_version": r.morph_version,
            "pipeline": r.pipeline, "trace": r.trace, "has_metrics": !r.metrics.is_empty(),
        });
        for field in [
            "session_id",
            "prompt_id",
            "turn_id",
            "revision",
            "capture",
            "source_start",
            "source_end",
            "segment",
            "previous_run",
            "subagent_id",
        ] {
            if let Some(value) = r.environment.parameters.get(field) {
                entry[field] = value.clone();
            }
        }
        if let Some(c) = r.commit {
            entry["commit"] = c.into();
        }
        if !r.metrics.is_empty() {
            entry["metrics"] = serde_json::json!(r.metrics);
        }
        entries.push(entry);
    }
    Ok(serde_json::json!({ "runs": entries, "count": runs.len() }))
}

/// Ingest evaluation results from JSON. Expected shape: {"metrics": {"name": number, ...}}.
/// Returns the metrics map for use in commit or merge.
pub fn record_eval_metrics(
    path: &Path,
) -> Result<std::collections::BTreeMap<String, f64>, MorphError> {
    let s = std::fs::read_to_string(path)?;
    let value: serde_json::Value =
        serde_json::from_str(&s).map_err(|e| MorphError::Serialization(e.to_string()))?;
    let obj = value
        .as_object()
        .ok_or_else(|| MorphError::Serialization("expected JSON object".into()))?;
    let metrics = obj
        .get("metrics")
        .ok_or_else(|| MorphError::Serialization("missing 'metrics' key".into()))?;
    let map = metrics
        .as_object()
        .ok_or_else(|| MorphError::Serialization("metrics must be an object".into()))?;
    let mut out = std::collections::BTreeMap::new();
    for (k, v) in map {
        let num = v
            .as_f64()
            .ok_or_else(|| MorphError::Serialization(format!("metric {} must be a number", k)))?;
        out.insert(k.clone(), num);
    }
    Ok(out)
}

/// A single message in a conversation (user prompt, assistant response, tool call, etc.).
///
/// The optional `metadata` map is merged into the trace event payload alongside
/// `text`, allowing callers to attach structured data (tool names, file paths,
/// etc.) without Morph needing to understand the semantics.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConversationMessage {
    pub role: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
}

/// Record a single prompt/response session as a Run with a Trace (no files).
/// Stores the submitted prompt separately from the execution.
pub fn record_session(
    store: &dyn Store,
    prompt: &str,
    response: &str,
    model_name: Option<&str>,
    agent_id: Option<&str>,
) -> Result<Hash, MorphError> {
    record_session_with_parameters(
        store,
        prompt,
        response,
        model_name,
        agent_id,
        BTreeMap::new(),
    )
}

pub fn record_session_with_parameters(
    store: &dyn Store,
    prompt: &str,
    response: &str,
    model_name: Option<&str>,
    agent_id: Option<&str>,
    parameters: BTreeMap<String, serde_json::Value>,
) -> Result<Hash, MorphError> {
    let messages = prompt_response(prompt, response);
    record_conversation_with_parameters(store, &messages, model_name, agent_id, parameters)
}

/// The shorthand uses the same capture contract as structured messages.
pub fn prompt_response(prompt: &str, response: &str) -> Vec<ConversationMessage> {
    vec![
        ConversationMessage {
            role: "user".into(),
            content: prompt.to_string(),
            metadata: BTreeMap::new(),
            timestamp: None,
        },
        ConversationMessage {
            role: "assistant".into(),
            content: response.to_string(),
            metadata: BTreeMap::new(),
            timestamp: None,
        },
    ]
}

/// Record a full multi-turn conversation as a Run with a Trace.
/// Each message becomes a TraceEvent preserving the complete back-and-forth
/// (user prompts, assistant responses, tool calls, tool results, etc.).
pub fn record_conversation(
    store: &dyn Store,
    messages: &[ConversationMessage],
    model_name: Option<&str>,
    agent_id: Option<&str>,
) -> Result<Hash, MorphError> {
    record_conversation_with_parameters(store, messages, model_name, agent_id, BTreeMap::new())
}

/// As `record_conversation`, with agent-provided session parameters (e.g. usage).
pub fn record_conversation_with_parameters(
    store: &dyn Store,
    messages: &[ConversationMessage],
    model_name: Option<&str>,
    agent_id: Option<&str>,
    parameters: BTreeMap<String, serde_json::Value>,
) -> Result<Hash, MorphError> {
    record_delivery(store, None, messages, model_name, agent_id, parameters)
}

/// A live delivery has a local recorder. Preserve supplier timestamps verbatim
/// and keep the identity of each delivery off the shared trace and pipeline.
pub(crate) fn record_delivery(
    store: &dyn Store,
    morph_dir: Option<&Path>,
    messages: &[ConversationMessage],
    model_name: Option<&str>,
    agent_id: Option<&str>,
    mut parameters: BTreeMap<String, serde_json::Value>,
) -> Result<Hash, MorphError> {
    if messages
        .iter()
        .any(|m| !m.content.is_empty() && crate::capture::withheld(&m.metadata, "text"))
    {
        return Err(MorphError::Other(
            "withheld text must have empty content".into(),
        ));
    }
    if messages.iter().any(|m| {
        m.metadata
            .keys()
            .any(|key| key != "withheld" && crate::capture::withheld(&m.metadata, key))
    }) {
        return Err(MorphError::Other(
            "withheld fields must not include their values".into(),
        ));
    }
    if messages.iter().any(|m| m.metadata.contains_key("text")) {
        return Err(MorphError::Serialization(
            "message metadata.text is reserved for content".into(),
        ));
    }
    let now = now_rfc3339_utc();

    let events: Vec<TraceEvent> = messages
        .iter()
        .enumerate()
        .map(|(i, msg)| {
            let mut payload = msg.metadata.clone();
            if !crate::capture::withheld(&payload, "text") {
                payload.insert("text".into(), msg.content.clone().into());
            }
            let ts = msg.timestamp.as_deref().unwrap_or(&now).to_string();
            TraceEvent {
                id: format!("evt_{}", i),
                seq: i as u64,
                ts,
                kind: msg.role.clone(),
                payload,
            }
        })
        .collect();

    crate::capture::CaptureReport {
        observation_id: (morph_dir.is_some() && !parameters.contains_key("turn_id"))
            .then(|| uuid::Uuid::new_v4().to_string()),
        ..Default::default()
    }
    .record(store, &mut parameters, &events)?;
    let version = |key: &str| {
        parameters
            .get(key)
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("unknown")
            .to_owned()
    };
    let agent_version = version("agent_version");
    let model_version = version("model_version");
    let instance_id = morph_dir
        .map(crate::agent::read_instance_id)
        .transpose()?
        .flatten();
    let pipeline_hash = crate::extract::store_session_pipeline(store, &events)?;
    let trace_hash = store.put(&MorphObject::Trace(Trace { events }))?;

    // Link run to HEAD commit if one exists
    let head_commit = crate::commit::resolve_head(store)
        .ok()
        .flatten()
        .map(|h| h.to_string());

    let run = MorphObject::Run(Run {
        pipeline: pipeline_hash.to_string(),
        commit: head_commit,
        environment: RunEnvironment {
            model: model_name.unwrap_or("unknown").to_string(),
            version: model_version,
            parameters,
            toolchain: BTreeMap::new(),
        },
        input_state_hash: "0".repeat(64),
        output_artifacts: vec![],
        metrics: BTreeMap::new(),
        trace: trace_hash.to_string(),
        agent: AgentInfo {
            id: agent_id.unwrap_or("unknown").to_string(),
            version: agent_version,
            policy: None,
            instance_id,
        },
        contributors: None,
        morph_version: Some(env!("CARGO_PKG_VERSION").into()),
    });

    let run_hash = store.put(&run)?;
    Ok(run_hash)
}

/// Phase 3b: record a Run object that captures *behavioral evidence*
/// — the metrics map produced by parsing a test runner's stdout.
///
/// The run is linked to HEAD when a commit exists, so the resulting
/// hash composes directly with `morph commit --from-run <hash>` and
/// the MCP equivalent. The trace stores the captured stdout under
/// `kind = "test_output"` so the evidence is auditable later.
pub fn record_eval_run(
    store: &dyn Store,
    metrics: &BTreeMap<String, f64>,
    runner: &str,
    command: Option<&str>,
    captured_stdout: Option<&str>,
    exit_code: Option<i32>,
) -> Result<Hash, MorphError> {
    let now = now_rfc3339_utc();

    let mut payload: BTreeMap<String, serde_json::Value> = BTreeMap::new();
    payload.insert(
        "runner".into(),
        serde_json::Value::String(runner.to_string()),
    );
    if let Some(cmd) = command {
        payload.insert("command".into(), serde_json::Value::String(cmd.to_string()));
    }
    if let Some(stdout) = captured_stdout {
        payload.insert("text".into(), serde_json::Value::String(stdout.to_string()));
    }
    if let Some(code) = exit_code {
        payload.insert(
            "exit_code".into(),
            serde_json::Value::Number(serde_json::Number::from(code as i64)),
        );
    }
    let event = TraceEvent {
        id: "evt_test_output".into(),
        seq: 0,
        ts: now.clone(),
        kind: "test_output".into(),
        payload,
    };
    let trace = MorphObject::Trace(Trace {
        events: vec![event],
    });
    let trace_hash = store.put(&trace)?;

    let identity = identity_pipeline();
    let pipeline_hash = store.put(&identity)?;

    let head_commit = crate::commit::resolve_head(store)
        .ok()
        .flatten()
        .map(|h| h.to_string());

    let run = MorphObject::Run(Run {
        pipeline: pipeline_hash.to_string(),
        commit: head_commit,
        environment: RunEnvironment {
            model: "test-runner".to_string(),
            version: runner.to_string(),
            parameters: BTreeMap::new(),
            toolchain: BTreeMap::new(),
        },
        input_state_hash: "0".repeat(64),
        output_artifacts: vec![],
        metrics: metrics.clone(),
        trace: trace_hash.to_string(),
        agent: AgentInfo {
            id: "morph-eval-run".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            policy: None,
            instance_id: None,
        },
        contributors: None,
        morph_version: Some(env!("CARGO_PKG_VERSION").into()),
    });

    store.put(&run)
}

/// Outcome of [`run_test_command`]: the stored Run hash plus the
/// captured outputs callers usually want to surface to the user.
#[derive(Debug)]
pub struct EvalRunOutcome {
    pub run_hash: Hash,
    pub metrics: BTreeMap<String, f64>,
    pub combined_output: String,
    pub exit_code: Option<i32>,
}

impl EvalRunOutcome {
    /// A test command can print a passing summary before a later step fails.
    /// Consumers must check the process outcome independently of the scores.
    pub fn receipt(&self, store: &dyn Store) -> Result<serde_json::Value, MorphError> {
        let mut data = session_receipt(store, self.run_hash, false)?;
        data["success"] = (self.exit_code == Some(0)).into();
        data["exit_code"] = self.exit_code.into();
        data["metrics"] = serde_json::json!(self.metrics);
        Ok(data)
    }
}

/// Phase 3b: spawn a test command, capture its stdout+stderr, parse
/// metrics with the named runner (or `auto`), and persist the run via
/// [`record_eval_run`]. Both `morph eval run` and `morph_eval_run`
/// share this so the recorded evidence stays identical regardless of
/// the entry point.
///
/// `command[0]` is the program; the rest are argv. `cwd` is resolved
/// relative to `repo_root` when present and not absolute. An empty
/// `command` returns `MorphError::Serialization`.
pub fn run_test_command(
    store: &dyn Store,
    repo_root: &Path,
    command: &[String],
    runner: &str,
    cwd: Option<&Path>,
) -> Result<EvalRunOutcome, MorphError> {
    if command.is_empty() {
        return Err(MorphError::Serialization(
            "command must contain at least the program to run".into(),
        ));
    }
    let working_dir: PathBuf = match cwd {
        Some(p) if p.is_absolute() => p.to_path_buf(),
        Some(p) => repo_root.join(p),
        None => repo_root.to_path_buf(),
    };
    let prog = &command[0];
    let args: Vec<&str> = command.iter().skip(1).map(|s| s.as_str()).collect();
    let output = std::process::Command::new(prog)
        .args(&args)
        .current_dir(&working_dir)
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let combined = format!("{}\n{}", stdout, stderr);
    let cmd_str = command.join(" ");
    let metrics = crate::eval_parsers::parse_with_runner(runner, &combined, Some(&cmd_str));
    let exit_code = output.status.code();
    let run_hash = record_eval_run(
        store,
        &metrics,
        runner,
        Some(&cmd_str),
        Some(&combined),
        exit_code,
    )?;
    Ok(EvalRunOutcome {
        run_hash,
        metrics,
        combined_output: combined,
        exit_code,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::Blob;
    use crate::store::FsStore;

    #[test]
    fn record_session_stores_run_and_trace() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsStore::new(dir.path());
        let hash = record_session(
            &store,
            "What is 2+2?",
            "2+2 equals 4.",
            Some("test-model"),
            Some("test-agent"),
        )
        .unwrap();
        assert_eq!(hash.to_string().len(), 64);
        let run_obj = store.get(&hash).unwrap();
        assert!(matches!(run_obj, MorphObject::Run(_)));
    }

    #[test]
    fn record_session_populates_type_index_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::init_repo(dir.path()).unwrap();
        let run_hash = record_session(&store, "Hello", "Hi there!", None, None).unwrap();

        let morph = dir.path().join(".morph");
        let prompts: Vec<_> = std::fs::read_dir(morph.join("prompts"))
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert!(
            !prompts.is_empty(),
            "prompts/ should contain at least one file"
        );

        let runs: Vec<_> = std::fs::read_dir(morph.join("runs"))
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert_eq!(runs.len(), 1, "runs/ should contain exactly one file");
        assert!(
            runs[0]
                .file_name()
                .to_string_lossy()
                .contains(&run_hash.to_string()),
            "runs/ entry should match the run hash"
        );

        let traces: Vec<_> = std::fs::read_dir(morph.join("traces"))
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert_eq!(traces.len(), 1, "traces/ should contain exactly one file");
    }

    #[test]
    fn record_run_ingests_run_from_json_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsStore::new(dir.path());

        let trace = MorphObject::Trace(Trace {
            events: vec![TraceEvent {
                id: "e1".into(),
                seq: 0,
                ts: "2025-01-01T00:00:00Z".into(),
                kind: "prompt".into(),
                payload: BTreeMap::new(),
            }],
        });
        let trace_hash = store.put(&trace).unwrap();

        let run = MorphObject::Run(Run {
            pipeline: "0".repeat(64),
            commit: None,
            environment: RunEnvironment {
                model: "test".into(),
                version: "0".into(),
                parameters: BTreeMap::new(),
                toolchain: BTreeMap::new(),
            },
            input_state_hash: "0".repeat(64),
            output_artifacts: vec![],
            metrics: BTreeMap::new(),
            trace: trace_hash.to_string(),
            agent: AgentInfo {
                id: "test-agent".into(),
                version: "1".into(),
                policy: None,
                instance_id: None,
            },
            contributors: None,
            morph_version: None,
        });
        let run_json = serde_json::to_string_pretty(&run).unwrap();
        let run_file = dir.path().join("run.json");
        std::fs::write(&run_file, &run_json).unwrap();

        let hash = record_run(&store, &run_file, None, &[]).unwrap();
        let obj = store.get(&hash).unwrap();
        assert!(matches!(obj, MorphObject::Run(_)));
    }

    #[test]
    fn record_run_with_trace_file_validates_hash() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsStore::new(dir.path());

        let trace = MorphObject::Trace(Trace {
            events: vec![TraceEvent {
                id: "e1".into(),
                seq: 0,
                ts: "2025-01-01T00:00:00Z".into(),
                kind: "prompt".into(),
                payload: BTreeMap::new(),
            }],
        });
        let trace_json = serde_json::to_string_pretty(&trace).unwrap();
        let trace_file = dir.path().join("trace.json");
        std::fs::write(&trace_file, &trace_json).unwrap();
        let trace_hash = store.put(&trace).unwrap();

        let run = MorphObject::Run(Run {
            pipeline: "0".repeat(64),
            commit: None,
            environment: RunEnvironment {
                model: "test".into(),
                version: "0".into(),
                parameters: BTreeMap::new(),
                toolchain: BTreeMap::new(),
            },
            input_state_hash: "0".repeat(64),
            output_artifacts: vec![],
            metrics: BTreeMap::new(),
            trace: trace_hash.to_string(),
            agent: AgentInfo {
                id: "cli".into(),
                version: "0".into(),
                policy: None,
                instance_id: None,
            },
            contributors: None,
            morph_version: None,
        });
        let run_json = serde_json::to_string_pretty(&run).unwrap();
        let run_file = dir.path().join("run.json");
        std::fs::write(&run_file, &run_json).unwrap();

        let hash = record_run(&store, &run_file, Some(trace_file.as_path()), &[]).unwrap();
        assert!(store.get(&hash).is_ok());
    }

    #[test]
    fn record_run_trace_hash_mismatch_fails() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsStore::new(dir.path());

        let trace = MorphObject::Trace(Trace {
            events: vec![TraceEvent {
                id: "different".into(),
                seq: 0,
                ts: "2025-01-01T00:00:00Z".into(),
                kind: "prompt".into(),
                payload: BTreeMap::new(),
            }],
        });
        let trace_json = serde_json::to_string_pretty(&trace).unwrap();
        let trace_file = dir.path().join("trace.json");
        std::fs::write(&trace_file, &trace_json).unwrap();

        let run = MorphObject::Run(Run {
            pipeline: "0".repeat(64),
            commit: None,
            environment: RunEnvironment {
                model: "test".into(),
                version: "0".into(),
                parameters: BTreeMap::new(),
                toolchain: BTreeMap::new(),
            },
            input_state_hash: "0".repeat(64),
            output_artifacts: vec![],
            metrics: BTreeMap::new(),
            trace: "a".repeat(64),
            agent: AgentInfo {
                id: "cli".into(),
                version: "0".into(),
                policy: None,
                instance_id: None,
            },
            contributors: None,
            morph_version: None,
        });
        let run_json = serde_json::to_string_pretty(&run).unwrap();
        let run_file = dir.path().join("run.json");
        std::fs::write(&run_file, &run_json).unwrap();

        let result = record_run(&store, &run_file, Some(trace_file.as_path()), &[]);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("trace hash mismatch"),
            "expected mismatch error, got: {}",
            err
        );
    }

    #[test]
    fn record_run_rejects_non_run_object() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsStore::new(dir.path());

        let blob = MorphObject::Blob(Blob {
            kind: "prompt".into(),
            content: serde_json::json!({"text": "hello"}),
        });
        let blob_json = serde_json::to_string_pretty(&blob).unwrap();
        let run_file = dir.path().join("run.json");
        std::fs::write(&run_file, &blob_json).unwrap();

        let result = record_run(&store, &run_file, None, &[]);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("not a Run"));
    }

    #[test]
    fn record_eval_metrics_parses_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("metrics.json");
        std::fs::write(&path, r#"{"metrics": {"accuracy": 0.95, "latency": 1.2}}"#).unwrap();

        let metrics = record_eval_metrics(&path).unwrap();
        assert_eq!(metrics.len(), 2);
        assert!((metrics["accuracy"] - 0.95).abs() < 1e-10);
        assert!((metrics["latency"] - 1.2).abs() < 1e-10);
    }

    #[test]
    fn record_eval_metrics_rejects_missing_metrics_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("metrics.json");
        std::fs::write(&path, r#"{"accuracy": 0.95}"#).unwrap();

        let result = record_eval_metrics(&path);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("missing 'metrics' key"));
    }

    #[test]
    fn record_eval_metrics_rejects_non_numeric_metric() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("metrics.json");
        std::fs::write(&path, r#"{"metrics": {"name": "not-a-number"}}"#).unwrap();

        let result = record_eval_metrics(&path);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("must be a number"));
    }

    #[test]
    fn record_eval_metrics_rejects_non_object_root() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("metrics.json");
        std::fs::write(&path, r#"[1, 2, 3]"#).unwrap();

        let result = record_eval_metrics(&path);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("expected JSON object"));
    }

    #[test]
    fn record_eval_metrics_rejects_non_object_metrics() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("metrics.json");
        std::fs::write(&path, r#"{"metrics": "not-an-object"}"#).unwrap();

        let result = record_eval_metrics(&path);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("metrics must be an object"));
    }

    #[test]
    fn record_conversation_stores_all_messages() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsStore::new(dir.path());
        let messages = vec![
            ConversationMessage {
                role: "user".into(),
                content: "Build a web server".into(),
                metadata: BTreeMap::new(),
                timestamp: None,
            },
            ConversationMessage {
                role: "assistant".into(),
                content: "I'll create the files".into(),
                metadata: BTreeMap::new(),
                timestamp: None,
            },
            ConversationMessage {
                role: "tool_call".into(),
                content: "write_file(server.py)".into(),
                metadata: BTreeMap::new(),
                timestamp: None,
            },
            ConversationMessage {
                role: "tool_result".into(),
                content: "file written".into(),
                metadata: BTreeMap::new(),
                timestamp: None,
            },
            ConversationMessage {
                role: "assistant".into(),
                content: "Done! Server is ready.".into(),
                metadata: BTreeMap::new(),
                timestamp: None,
            },
        ];
        let hash =
            record_conversation(&store, &messages, Some("qwen-3.5"), Some("opencode")).unwrap();
        let run_obj = store.get(&hash).unwrap();
        let run = match run_obj {
            MorphObject::Run(r) => r,
            _ => panic!("expected Run"),
        };
        assert_eq!(run.environment.model, "qwen-3.5");
        assert_eq!(run.agent.id, "opencode");

        let trace_hash = Hash::from_hex(&run.trace).unwrap();
        let trace_obj = store.get(&trace_hash).unwrap();
        let trace = match trace_obj {
            MorphObject::Trace(t) => t,
            _ => panic!("expected Trace"),
        };
        assert_eq!(trace.events.len(), 5);
        assert_eq!(trace.events[0].kind, "user");
        assert_eq!(trace.events[1].kind, "assistant");
        assert_eq!(trace.events[2].kind, "tool_call");
        assert_eq!(trace.events[3].kind, "tool_result");
        assert_eq!(trace.events[4].kind, "assistant");
        assert_eq!(
            trace.events[0].payload["text"].as_str().unwrap(),
            "Build a web server"
        );
    }

    #[test]
    fn record_session_uses_defaults_for_model_and_agent() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsStore::new(dir.path());
        let hash = record_session(&store, "p", "r", None, None).unwrap();
        let obj = store.get(&hash).unwrap();
        if let MorphObject::Run(run) = obj {
            assert_eq!(run.environment.model, "unknown");
            assert_eq!(run.agent.id, "unknown");
        } else {
            panic!("expected Run");
        }
    }

    #[test]
    fn record_conversation_metadata_merges_into_payload() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsStore::new(dir.path());
        let mut meta = BTreeMap::new();
        meta.insert("name".into(), serde_json::json!("read_file"));
        meta.insert("path".into(), serde_json::json!("src/main.rs"));
        let messages = vec![
            ConversationMessage {
                role: "user".into(),
                content: "Read the file".into(),
                metadata: BTreeMap::new(),
                timestamp: None,
            },
            ConversationMessage {
                role: "file_read".into(),
                content: "fn main() {}".into(),
                metadata: meta,
                timestamp: None,
            },
        ];
        let hash = record_conversation(&store, &messages, Some("test"), Some("test")).unwrap();
        let run = match store.get(&hash).unwrap() {
            MorphObject::Run(r) => r,
            _ => panic!("expected Run"),
        };
        let trace_hash = Hash::from_hex(&run.trace).unwrap();
        let trace = match store.get(&trace_hash).unwrap() {
            MorphObject::Trace(t) => t,
            _ => panic!("expected Trace"),
        };

        assert_eq!(
            trace.events[1].payload["text"].as_str().unwrap(),
            "fn main() {}"
        );
        assert_eq!(
            trace.events[1].payload["name"].as_str().unwrap(),
            "read_file"
        );
        assert_eq!(
            trace.events[1].payload["path"].as_str().unwrap(),
            "src/main.rs"
        );
    }

    #[test]
    fn record_conversation_per_message_timestamps() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsStore::new(dir.path());
        let messages = vec![
            ConversationMessage {
                role: "user".into(),
                content: "Hello".into(),
                metadata: BTreeMap::new(),
                timestamp: Some("2026-01-01T10:00:00Z".into()),
            },
            ConversationMessage {
                role: "assistant".into(),
                content: "Hi".into(),
                metadata: BTreeMap::new(),
                timestamp: Some("2026-01-01T10:00:05Z".into()),
            },
        ];
        let hash = record_conversation(&store, &messages, Some("test"), Some("test")).unwrap();
        let run = match store.get(&hash).unwrap() {
            MorphObject::Run(r) => r,
            _ => panic!("expected Run"),
        };
        let trace_hash = Hash::from_hex(&run.trace).unwrap();
        let trace = match store.get(&trace_hash).unwrap() {
            MorphObject::Trace(t) => t,
            _ => panic!("expected Trace"),
        };

        assert_eq!(trace.events[0].ts, "2026-01-01T10:00:00Z");
        assert_eq!(trace.events[1].ts, "2026-01-01T10:00:05Z");
    }

    #[test]
    fn record_conversation_opencode_style_tool_parts() {
        // Simulates the JSON the OpenCode plugin emits on session.idle:
        // a user prompt, an assistant text part, a tool_call + tool_result for
        // a Read, a file_edit for Write, and a usage event. Asserts that every
        // structured kind survives to the trace with the right metadata so tap
        // can reconstruct the session.
        let dir = tempfile::tempdir().unwrap();
        let store = FsStore::new(dir.path());
        let json = r#"[
          {"role":"user","content":"Fix the bug in auth.rs"},
          {"role":"assistant","content":"Let me read the file first."},
          {"role":"file_read","content":"src/auth.rs","metadata":{"name":"read","call_id":"c1","path":"src/auth.rs","status":"pending","input":"{\"filePath\":\"src/auth.rs\"}"},"timestamp":"2026-04-18T10:00:00Z"},
          {"role":"tool_result","content":"fn login() { /* buggy */ }","metadata":{"name":"read","call_id":"c1","path":"src/auth.rs"},"timestamp":"2026-04-18T10:00:01Z"},
          {"role":"assistant","content":"Applying fix."},
          {"role":"file_edit","content":"fn login() { /* fixed */ }","metadata":{"name":"write","call_id":"c2","path":"src/auth.rs","status":"pending","new_content":"fn login() { /* fixed */ }","input":"{\"filePath\":\"src/auth.rs\"}"},"timestamp":"2026-04-18T10:00:02Z"},
          {"role":"tool_result","content":"file written","metadata":{"name":"write","call_id":"c2","path":"src/auth.rs"},"timestamp":"2026-04-18T10:00:03Z"},
          {"role":"tool_call","content":"{\"command\":\"cargo test\"}","metadata":{"name":"bash","call_id":"c3","status":"pending","input":"{\"command\":\"cargo test\"}"},"timestamp":"2026-04-18T10:00:04Z"},
          {"role":"tool_result","content":"test result: ok. 1 passed","metadata":{"name":"bash","call_id":"c3"},"timestamp":"2026-04-18T10:00:05Z"},
          {"role":"usage","content":"","metadata":{"input_tokens":120,"output_tokens":80,"reasoning_tokens":0}}
        ]"#;
        let messages: Vec<ConversationMessage> = serde_json::from_str(json).unwrap();
        let hash = record_conversation(
            &store,
            &messages,
            Some("anthropic/claude-opus-4"),
            Some("opencode"),
        )
        .unwrap();

        let run = match store.get(&hash).unwrap() {
            MorphObject::Run(r) => r,
            _ => panic!("expected Run"),
        };
        assert_eq!(run.environment.model, "anthropic/claude-opus-4");
        assert_eq!(run.agent.id, "opencode");

        let trace_hash = Hash::from_hex(&run.trace).unwrap();
        let trace = match store.get(&trace_hash).unwrap() {
            MorphObject::Trace(t) => t,
            _ => panic!("expected Trace"),
        };

        // Count kinds — every structured role must be present.
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for ev in &trace.events {
            *counts.entry(ev.kind.clone()).or_insert(0) += 1;
        }
        assert_eq!(counts.get("user").copied().unwrap_or(0), 1);
        assert_eq!(counts.get("assistant").copied().unwrap_or(0), 2);
        assert_eq!(counts.get("file_read").copied().unwrap_or(0), 1);
        assert_eq!(counts.get("file_edit").copied().unwrap_or(0), 1);
        assert_eq!(counts.get("tool_call").copied().unwrap_or(0), 1);
        assert_eq!(counts.get("tool_result").copied().unwrap_or(0), 3);
        assert_eq!(counts.get("usage").copied().unwrap_or(0), 1);

        // Path metadata should propagate so tap can surface file context.
        let first_file_read = trace.events.iter().find(|e| e.kind == "file_read").unwrap();
        assert_eq!(
            first_file_read.payload["path"].as_str().unwrap(),
            "src/auth.rs"
        );
        assert_eq!(first_file_read.payload["name"].as_str().unwrap(), "read");
        assert_eq!(first_file_read.payload["call_id"].as_str().unwrap(), "c1");

        // Per-message timestamps preserved.
        assert_eq!(trace.events[2].ts, "2026-04-18T10:00:00Z");
        assert_eq!(trace.events[3].ts, "2026-04-18T10:00:01Z");

        // Usage event carries tokens in the payload.
        let usage = trace.events.iter().find(|e| e.kind == "usage").unwrap();
        assert_eq!(usage.payload["input_tokens"].as_i64().unwrap(), 120);
        assert_eq!(usage.payload["output_tokens"].as_i64().unwrap(), 80);

        // Tap must also see this as a non-shallow trace with tools+files.
        let diag = crate::tap::diagnose_run(&store, &hash).unwrap();
        assert!(diag.has_tool_calls, "diag should detect tool_call");
        assert!(diag.has_file_reads, "diag should detect file_read");
        assert!(diag.has_file_edits, "diag should detect file_edit");
        assert!(diag.has_tool_output, "diag should detect tool_result");
    }

    #[test]
    fn record_conversation_backward_compat_no_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsStore::new(dir.path());
        let json = r#"[{"role":"user","content":"Hello"},{"role":"assistant","content":"Hi"}]"#;
        let messages: Vec<ConversationMessage> = serde_json::from_str(json).unwrap();
        assert!(messages[0].metadata.is_empty());
        assert!(messages[0].timestamp.is_none());
        let hash = record_conversation(&store, &messages, None, None).unwrap();
        assert!(store.get(&hash).is_ok());
    }

    #[test]
    fn record_conversation_links_to_head_commit() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::init_repo(dir.path()).unwrap();
        let commit_hash = crate::create_tree_commit(
            &store,
            dir.path(),
            None,
            None,
            BTreeMap::new(),
            "initial".into(),
            None,
            None,
        )
        .unwrap();

        let hash = record_session(&store, "p", "r", None, None).unwrap();
        let run = match store.get(&hash).unwrap() {
            MorphObject::Run(r) => r,
            _ => panic!("expected Run"),
        };
        assert_eq!(
            run.commit.as_deref(),
            Some(commit_hash.to_string().as_str())
        );
    }

    #[test]
    fn record_run_with_artifacts() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsStore::new(dir.path());

        let artifact = MorphObject::Artifact(crate::objects::Artifact {
            kind: "model".into(),
            content: "base64data".into(),
            metadata: BTreeMap::new(),
        });
        let art_json = serde_json::to_string_pretty(&artifact).unwrap();
        let art_file = dir.path().join("artifact.json");
        std::fs::write(&art_file, &art_json).unwrap();

        let trace = MorphObject::Trace(Trace { events: vec![] });
        let trace_hash = store.put(&trace).unwrap();

        let run = MorphObject::Run(Run {
            pipeline: "0".repeat(64),
            commit: None,
            environment: RunEnvironment {
                model: "test".into(),
                version: "0".into(),
                parameters: BTreeMap::new(),
                toolchain: BTreeMap::new(),
            },
            input_state_hash: "0".repeat(64),
            output_artifacts: vec![],
            metrics: BTreeMap::new(),
            trace: trace_hash.to_string(),
            agent: AgentInfo {
                id: "test".into(),
                version: "1".into(),
                policy: None,
                instance_id: None,
            },
            contributors: None,
            morph_version: None,
        });
        let run_json = serde_json::to_string_pretty(&run).unwrap();
        let run_file = dir.path().join("run.json");
        std::fs::write(&run_file, &run_json).unwrap();

        let hash = record_run(&store, &run_file, None, &[art_file.as_path()]).unwrap();
        assert!(store.get(&hash).is_ok());
    }

    #[test]
    fn record_eval_run_persists_run_with_metrics_and_trace() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::init_repo(dir.path()).unwrap();

        let mut metrics = BTreeMap::new();
        metrics.insert("tests_total".into(), 12.0);
        metrics.insert("tests_passed".into(), 11.0);
        metrics.insert("pass_rate".into(), 11.0_f64 / 12.0_f64);

        let run_hash = record_eval_run(
            &store,
            &metrics,
            "cargo",
            Some("cargo test --workspace"),
            Some("test result: ok. 11 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.0s"),
            Some(0),
        )
        .unwrap();

        let MorphObject::Run(run) = store.get(&run_hash).unwrap() else {
            panic!("expected Run")
        };
        assert_eq!(run.metrics["tests_total"], 12.0);
        assert_eq!(run.metrics["tests_passed"], 11.0);
        assert_eq!(run.environment.version, "cargo");
        assert_eq!(run.agent.id, "morph-eval-run");

        let trace_hash = Hash::from_hex(&run.trace).unwrap();
        let MorphObject::Trace(trace) = store.get(&trace_hash).unwrap() else {
            panic!("expected Trace")
        };
        assert_eq!(trace.events.len(), 1);
        assert_eq!(trace.events[0].kind, "test_output");
        assert_eq!(
            trace.events[0]
                .payload
                .get("runner")
                .and_then(|v| v.as_str()),
            Some("cargo"),
        );
        assert_eq!(
            trace.events[0]
                .payload
                .get("exit_code")
                .and_then(|v| v.as_i64()),
            Some(0),
        );
    }

    #[test]
    fn run_test_command_executes_and_records_metrics() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::init_repo(dir.path()).unwrap();

        // `printf` is universal on POSIX. We feed it a one-line cargo
        // summary so the parser produces real metrics.
        let summary = "test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.05s\\n";
        let cmd = vec!["printf".to_string(), summary.to_string()];

        let outcome = run_test_command(&store, dir.path(), &cmd, "cargo", None).unwrap();
        assert_eq!(outcome.exit_code, Some(0));
        assert_eq!(outcome.metrics.get("tests_passed").copied(), Some(3.0));
        assert_eq!(outcome.metrics.get("tests_total").copied(), Some(3.0));
        assert!(outcome.combined_output.contains("3 passed"));

        let MorphObject::Run(run) = store.get(&outcome.run_hash).unwrap() else {
            panic!("expected Run")
        };
        assert_eq!(run.metrics["tests_passed"], 3.0);
    }

    #[test]
    fn run_test_command_rejects_empty_command() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::init_repo(dir.path()).unwrap();
        let cmd: Vec<String> = Vec::new();
        let err = run_test_command(&store, dir.path(), &cmd, "auto", None).unwrap_err();
        match err {
            MorphError::Serialization(msg) => assert!(msg.contains("at least the program")),
            other => panic!("unexpected error: {:?}", other),
        }
    }
}
