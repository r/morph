//! Completeness describes the evidence we observed. A successful storage
//! operation alone says nothing about withheld content or late tool results.
use crate::objects::{MorphObject, TraceEvent};
use crate::{Hash, MorphError, Store};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default, Debug, Serialize, Deserialize, PartialEq, Clone)]
#[serde(default)]
pub struct CaptureReport {
    pub status: String,
    /// Distinguish unkeyed deliveries even when all source timestamps match.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observation_id: Option<String>,
    /// IDs, not tool arguments or results. Errors also close calls.
    pub missing_results: BTreeSet<String>,
    /// Fields the provider deliberately omitted.
    pub withheld: BTreeSet<String>,
    pub gaps: BTreeSet<String>,
    pub malformed_offsets: Vec<u64>,
    pub rotated: bool,
}

pub fn withheld(payload: &BTreeMap<String, Value>, field: &str) -> bool {
    match payload.get("withheld") {
        Some(Value::Bool(true)) => true,
        Some(Value::Array(fields)) => fields.iter().any(|f| f == field),
        Some(Value::String(label)) => label == field,
        _ => false,
    }
}

impl CaptureReport {
    fn observe(&mut self, events: &[TraceEvent]) {
        let mut waiting = self.gaps.remove("awaiting_reply");
        let mut anonymous_calls = 0usize;
        for e in events {
            let p = &e.payload;
            match p.get("withheld") {
                Some(Value::Array(fields)) => self
                    .withheld
                    .extend(fields.iter().filter_map(Value::as_str).map(str::to_owned)),
                Some(Value::String(field)) => {
                    self.withheld.insert(field.clone());
                }
                Some(Value::Bool(true)) => {
                    self.withheld.insert("content".into());
                }
                _ => {}
            }
            if p.contains_key("bytes") && !p.contains_key("text") && !p.contains_key("input") {
                self.withheld.insert("content".into());
            }
            let call = p
                .get("call_id")
                .or_else(|| p.get("tool_use_id"))
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty());
            match e.kind.as_str() {
                "user" | "prompt" => waiting = true,
                "assistant" | "response" => waiting = false,
                "tool_call" | "file_edit" | "file_read" => {
                    if let Some(id) = call {
                        self.missing_results.insert(id.into());
                    } else if e.kind == "tool_call" {
                        anonymous_calls += 1;
                    }
                }
                "tool_result" | "error" => {
                    if let Some(id) = call {
                        self.missing_results.remove(id);
                    } else if e.kind == "tool_result" {
                        anonymous_calls = anonymous_calls.saturating_sub(1);
                    }
                }
                _ => {}
            }
        }
        if waiting {
            self.gaps.insert("awaiting_reply".into());
        }
        if anonymous_calls > 0 {
            self.gaps.insert("unmatched_tool_call".into());
        }
        if !self.malformed_offsets.is_empty() {
            self.gaps.insert("malformed_records".into());
        }
        self.update_status();
    }

    pub(crate) fn update_status(&mut self) {
        self.status = if !self.gaps.is_empty() || !self.missing_results.is_empty() {
            "partial"
        } else if !self.withheld.is_empty() {
            "withheld"
        } else {
            "complete"
        }
        .into();
    }

    /// Preserve unresolved calls across segments of the same turn. A later
    /// result may settle them, but cannot recover a withheld or malformed record.
    pub(crate) fn record(
        mut self,
        store: &dyn Store,
        params: &mut BTreeMap<String, Value>,
        events: &[TraceEvent],
    ) -> Result<(), MorphError> {
        if params.contains_key("capture") {
            return Err(MorphError::Other(
                "parameters.capture is reserved for the capture report".into(),
            ));
        }
        if params.get("rotated").and_then(Value::as_bool) == Some(true) {
            self.rotated = true;
        }
        if let Some(prev) = params.get("previous_run").and_then(Value::as_str) {
            if let Some(MorphObject::Run(run)) =
                Hash::from_hex(prev).ok().and_then(|h| store.get(&h).ok())
            {
                let prior = &run.environment.parameters;
                let continuing = params
                    .get("turn_id")
                    .is_some_and(|id| Some(id) == prior.get("turn_id"))
                    || !events
                        .iter()
                        .any(|e| matches!(e.kind.as_str(), "user" | "prompt"));
                if continuing
                    && !self.rotated
                    && params.get("session_id") == prior.get("session_id")
                {
                    if let Some(old) = prior
                        .get("capture")
                        .and_then(|v| serde_json::from_value::<Self>(v.clone()).ok())
                    {
                        self.missing_results.extend(old.missing_results);
                        self.withheld.extend(old.withheld);
                        self.malformed_offsets.extend(old.malformed_offsets);
                        if old.gaps.contains("awaiting_reply") {
                            self.gaps.insert("awaiting_reply".into());
                        }
                    }
                }
            }
        }
        if params.get("partial").and_then(Value::as_bool) == Some(true) {
            self.gaps.insert("partial_transcript".into());
        }
        if let Some(offsets) = params.get("malformed_offsets").and_then(Value::as_array) {
            self.malformed_offsets
                .extend(offsets.iter().filter_map(Value::as_u64));
        }
        self.observe(events);
        params.insert(
            "capture".into(),
            serde_json::to_value(self).map_err(|e| MorphError::Serialization(e.to_string()))?,
        );
        Ok(())
    }
}
