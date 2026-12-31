//! The native file is exported by the person operating Suite. Only read the
//! supplied records. A REF's path is data, including when a value is missing.
//! One Run per session retains the original record order and cross-turn links.
use super::*;
use crate::capture::CaptureReport;
use crate::working::prompt_blob;
use serde_json::Value;
use std::collections::BTreeMap;

struct Session {
    id: String,
    agent: String,
    model: String,
    version: String,
    records: usize,
    report: CaptureReport,
    prompts: Vec<String>,
    trace: trace::TraceFile,
    // A native record can refer to later lines. Keep deferred projections
    // on disk in source order, with a tie breaker for blocks on one line.
    pending: BTreeMap<(u64, usize), tempfile::TempPath>,
}

fn observe_refs(value: &Value, report: &mut CaptureReport) {
    match value {
        Value::Object(o) if ["at", "len", "path"].iter().all(|key| o.contains_key(*key)) => {
            if o.contains_key("problem") {
                report.gaps.insert("unresolved_ref".into());
            } else if !o.contains_key("value") {
                report.withheld.insert("suite.content".into());
            } else if value["withheld"].as_u64().unwrap_or_default() > 0 {
                report.withheld.insert("suite.redaction".into());
            }
        }
        Value::Object(o) => o.values().for_each(|v| observe_refs(v, report)),
        Value::Array(a) => a.iter().for_each(|v| observe_refs(v, report)),
        _ => {}
    }
}

fn base_event(kind: &str, rec: &Value, at: u64) -> TraceEvent {
    let mut payload = BTreeMap::from([
        ("source_offset".into(), at.into()),
        ("source_id".into(), rec["id"].clone()),
    ]);
    for (from, to) in [("turn", "turn_id"), ("subagent", "subagent_id")] {
        if let Some(s) = rec[from].as_str() {
            payload.insert(to.into(), s.into());
        }
    }
    let times = match kind {
        "tool_result" | "result" | "error" => &["ended_at"][..],
        "user" => &["taken_at", "opened_at"][..],
        _ => &["ts", "started_at", "opened_at"][..],
    };
    TraceEvent {
        id: String::new(),
        seq: 0,
        kind: kind.into(),
        payload,
        ts: times
            .iter()
            .find_map(|s| rec[*s].as_str())
            .unwrap_or("")
            .into(),
    }
}

fn project(event: &mut TraceEvent, key: &str, reference: &Value) {
    if let Some(value) = reference
        .get("value")
        .filter(|_| reference.get("problem").is_none())
    {
        event.payload.insert(key.into(), value.clone());
    } else {
        event.payload.insert("withheld".into(), json!([key]));
        if let Some(bytes) = reference["bytes"].as_u64() {
            event.payload.insert("bytes".into(), bytes.into());
        }
    }
}

impl Session {
    fn new(stage: &Stage, rec: &Value) -> Result<Self> {
        if rec["version"] != 1 || rec["format"] != "suite-trace" {
            return Err(invalid("unsupported Suite native export"));
        }
        Ok(Self {
            id: rec["session"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| invalid("missing Suite session name"))?
                .into(),
            agent: rec["agent"].as_str().unwrap_or("suite").into(),
            model: "unknown".into(),
            version: String::new(),
            records: 0,
            report: CaptureReport::default(),
            prompts: vec![],
            trace: trace::TraceFile::start(&stage.trace_path())?,
            pending: BTreeMap::new(),
        })
    }

    fn emit(&mut self, mut event: TraceEvent) -> Result<()> {
        event.id = format!("evt_{}", self.trace.count);
        event.seq = self.trace.count as u64;
        self.trace.append(self.trace.count, &event)
    }

    fn flush(&mut self, until: u64) -> Result<()> {
        while self
            .pending
            .first_key_value()
            .is_some_and(|((at, _), _)| *at <= until)
        {
            let (_, path) = self.pending.pop_first().unwrap();
            self.emit(serde_json::from_slice(&std::fs::read(path)?).map_err(json_error)?)?;
        }
        Ok(())
    }

    fn defer(&mut self, stage: &Stage, at: u64, event: &TraceEvent) -> Result<()> {
        let mut temp = tempfile::NamedTempFile::new_in(stage.dir.path())?;
        serde_json::to_writer(temp.as_file_mut(), event).map_err(json_error)?;
        let order = self.trace.count + self.pending.len();
        self.pending.insert((at, order), temp.into_temp_path());
        Ok(())
    }

    fn tool(&mut self, row: &Value, at: u64, events: &mut Vec<TraceEvent>) {
        let mut event = base_event("tool_call", row, at);
        event.payload.insert("name".into(), row["name"].clone());
        event.payload.insert("call_id".into(), row["id"].clone());
        project(&mut event, "input", &row["input"]);
        events.push(event);
        if row["result"].is_object() {
            let end = row["result"]["at"].as_u64().unwrap_or(at);
            let mut result = base_event("tool_result", row, end);
            result.payload.insert("call_id".into(), row["id"].clone());
            result
                .payload
                .insert("is_error".into(), row["is_error"].clone());
            project(&mut result, "result", &row["result"]);
            events.push(result);
        } else if let Some(id) = row["id"].as_str() {
            self.report.missing_results.insert(id.into());
        }
    }

    fn launch(&mut self, row: &Value, at: u64, events: &mut Vec<TraceEvent>) {
        let launch = &row["launch"];
        let prefix = &launch["append_system_prompt"];
        let rest = launch["append_rest"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        if launch["append_cut"] == true
            && (rest.is_empty()
                || !prefix.is_object()
                || launch["append_parts"].as_u64() != Some(rest.len() as u64))
        {
            self.report.gaps.insert("suite.append_cut".into());
            return;
        }
        if !prefix.is_object() {
            return;
        }
        let mut event = base_event("system", row, at);
        let parts = std::iter::once(prefix).chain(rest);
        let text = parts
            .map(|r| r["value"].as_str().filter(|_| r.get("problem").is_none()))
            .collect::<Option<String>>();
        if let Some(text) = text {
            event.payload.insert("text".into(), text.into());
        } else {
            event.payload.insert("withheld".into(), json!(["text"]));
        }
        events.push(event);
    }

    fn turn(
        &mut self,
        stage: &mut Stage,
        row: &Value,
        at: u64,
        events: &mut Vec<TraceEvent>,
    ) -> Result<()> {
        if row["state"].is_null() {
            self.report.gaps.insert("open_turn".into());
        }
        let refs = std::iter::once(&row["prompt"])
            .chain(row["followups"].as_array().into_iter().flatten());
        for prompt in refs.filter(|p| p.is_object()) {
            let offset = prompt["at"].as_u64().unwrap_or(at);
            let mut texts = Vec::new();
            if prompt.get("problem").is_none() {
                match &prompt["value"] {
                    Value::String(text) => texts.push(text.as_str()),
                    Value::Array(blocks) => texts.extend(
                        blocks
                            .iter()
                            .filter(|block| block["type"] == "text")
                            .filter_map(|block| block["text"].as_str()),
                    ),
                    _ => {}
                }
            }
            if texts.is_empty() && !prompt["value"].is_array() {
                let mut event = base_event("user", row, offset);
                event.payload.insert("withheld".into(), json!(["text"]));
                events.push(event);
            }
            for text in texts {
                self.prompts.push(stage.create(prompt_blob(text))?);
                let mut event = base_event("user", row, offset);
                event.payload.insert("turn_id".into(), row["id"].clone());
                event.payload.insert("text".into(), text.into());
                events.push(event);
            }
        }
        for (name, kind) in [("result", "result"), ("errors", "error")] {
            let reference = &row[name];
            if !reference.is_object() {
                continue;
            }
            let offset = reference["at"].as_u64().unwrap_or(at);
            let mut event = base_event(kind, row, offset);
            event.payload.insert("turn_id".into(), row["id"].clone());
            if let Some(errors) = reference["value"]
                .as_array()
                .filter(|_| kind == "error" && reference.get("problem").is_none())
            {
                for error in errors {
                    let mut error_event = event.clone();
                    error_event.payload.insert("text".into(), error.clone());
                    events.push(error_event);
                }
            } else {
                project(&mut event, "text", reference);
                events.push(event);
            }
        }
        Ok(())
    }

    fn row(&mut self, stage: &mut Stage, row: Value) -> Result<()> {
        let r = row["r"]
            .as_str()
            .ok_or_else(|| invalid("missing Suite record kind"))?;
        if self.records == 1 && r != "session" {
            return Err(invalid("missing Suite session record"));
        }
        let at = row["at"]
            .as_u64()
            .ok_or_else(|| invalid("invalid Suite source offset"))?;
        self.flush(at)?;
        observe_refs(&row, &mut self.report);
        if row["lost"] == true {
            self.report.gaps.insert("suite.lost".into());
        }
        self.records += 1;
        let mut events = vec![];
        match r {
            "event" => {
                // These records describe missing source data. They can appear
                // even in an otherwise valid, fully resolved content export.
                if let Some(kind @ ("too_long" | "unreadable" | "unknown" | "dropped" | "cut")) =
                    row["kind"].as_str()
                {
                    self.report.gaps.insert(format!("suite.{kind}"));
                    if kind == "unreadable" {
                        self.report.malformed_offsets.push(at);
                    }
                }
            }
            "run" => {
                self.launch(&row, at, &mut events);
                if let Some(model) = row["model"].as_str() {
                    self.model = model.into();
                }
                if let Some(v) = row["agent_version"].as_str() {
                    self.version = v.into();
                }
                for kind in row["not_recorded"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    self.report.gaps.insert(format!("suite.{kind}"));
                }
            }
            "turn" => self.turn(stage, &row, at, &mut events)?,
            "call" => {
                for reference in row["text"].as_array().into_iter().flatten() {
                    let offset = reference["at"].as_u64().unwrap_or(at);
                    let mut event = base_event("assistant", &row, offset);
                    project(&mut event, "text", reference);
                    events.push(event);
                }
            }
            "tool" => self.tool(&row, at, &mut events),
            _ => {}
        }
        if events
            .first()
            .is_none_or(|e| e.payload["source_offset"] != at)
        {
            events.insert(0, base_event(&format!("suite.{r}"), &row, at));
        }
        // There is exactly one original record, even for multi-part text.
        events[0].payload.insert("suite".into(), row);
        for event in events {
            let offset = event.payload["source_offset"].as_u64().unwrap_or(at);
            if offset > at {
                self.defer(stage, offset, &event)?;
            } else {
                self.emit(event)?;
            }
        }
        Ok(())
    }

    fn finish(mut self, stage: &mut Stage) -> Result<()> {
        if self.records < 2 {
            return Err(invalid("missing Suite session record"));
        }
        self.flush(u64::MAX)?;
        let trace = stage.finish_trace(self.trace)?;
        let pipeline = stage.create(if self.prompts.is_empty() {
            crate::identity_pipeline()
        } else {
            MorphObject::Pipeline(crate::extract::source_pipeline(self.prompts))
        })?;
        self.report.update_status();
        stage.create(MorphObject::Run(Run {
            pipeline,
            trace: trace.to_string(),
            commit: None,
            input_state_hash: "0".repeat(64),
            output_artifacts: vec![],
            metrics: Default::default(),
            contributors: None,
            morph_version: None,
            agent: AgentInfo {
                id: self.agent,
                version: self.version,
                instance_id: None,
                policy: None,
            },
            environment: RunEnvironment {
                model: self.model,
                version: String::new(),
                toolchain: Default::default(),
                parameters: [
                    ("source".into(), json!("suite-trace")),
                    ("session_id".into(), self.id.into()),
                    ("source_records".into(), self.records.into()),
                    ("capture".into(), json!(self.report)),
                ]
                .into(),
            },
        }))?;
        Ok(())
    }
}

/// Import one or more sessions from Suite's native JSONL export. Unlike a
/// Morph stream, this format has no checksum or final record count.
pub fn import_suite(store: &FsStore, mut input: impl BufRead) -> Result<Vec<Hash>> {
    let mut stage = Stage::new(store)?;
    let mut current: Option<Session> = None;
    let mut buf = vec![];
    let mut line = 0;
    loop {
        buf.clear();
        if input.read_until(b'\n', &mut buf)? == 0 {
            break;
        }
        line += 1;
        let row: Value = serde_json::from_slice(&buf)
            .map_err(|e| invalid(format!("invalid Suite data on line {line}: {e}")))?;
        if buf.last() != Some(&b'\n') || row["v"] != 1 || !row["id"].is_string() {
            return Err(invalid(format!(
                "invalid or incomplete Suite record on line {line}"
            )));
        }
        if row["r"] == "header" {
            if let Some(prev) = current.take() {
                prev.finish(&mut stage)?;
            }
            current = Some(Session::new(&stage, &row)?);
        }
        current
            .as_mut()
            .ok_or_else(|| invalid("missing Suite header"))?
            .row(&mut stage, row)?;
    }
    current
        .ok_or_else(|| invalid("no Suite sessions in export"))?
        .finish(&mut stage)?;
    stage.publish()
}
