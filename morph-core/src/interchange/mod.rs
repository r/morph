//! Portable historical sessions. Every line is a typed record and the
//! footer covers the exact bytes preceding it, including line endings.
//! Never resolve arbitrary paths, attach to HEAD, or run producer commands.
mod export;
mod import;
pub(crate) mod trace;

use crate::objects::{Blob, Pipeline, Run, TraceEvent};
use crate::store::{FsStore, ObjectHash};
use crate::{Hash, MorphError, MorphObject, Store};
use serde::{Deserialize, Serialize};

pub use export::{export, export_file, write_export_file};
pub use import::{import, import_suite, Imported};
pub use trace::{resolve_trace, visit_trace};

const FORMAT: &str = "morph-sessions";
const VERSION: u32 = 1;

type Result<T> = std::result::Result<T, MorphError>;

fn invalid(error: impl Into<String>) -> MorphError {
    MorphError::Other(error.into())
}

fn json_error(error: serde_json::Error) -> MorphError {
    MorphError::Serialization(error.to_string())
}

#[derive(Clone, Copy, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Content {
    Full,
    Metadata,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "record", rename_all = "snake_case", deny_unknown_fields)]
enum Record {
    Header {
        format: String,
        version: u32,
        content: Content,
        objects: ObjectHash,
    },
    Run {
        hash: Hash,
        run: Box<Run>,
    },
    Pipeline {
        pipeline: Box<Pipeline>,
    },
    Prompt {
        blob: Blob,
    },
    Attachment {
        hash: Hash,
        bytes: usize,
        object: Box<MorphObject>,
    },
    Event {
        index: usize,
        event: TraceEvent,
    },
    Summary {
        attachments: Vec<usize>,
    },
    EventSize {
        index: usize,
        kind: String,
        bytes: Option<u64>,
        payload_bytes: usize,
    },
    End {
        events: usize,
    },
    Footer {
        runs: usize,
        sha256: Hash,
    },
}

// A role can be chosen by the producer. Never copy a free-form string
// (even an event type or timestamp) into a metadata-only transfer.
fn public_role(s: &str) -> &str {
    match s {
        "system" | "developer" | "user" | "prompt" | "assistant" | "response" | "tool_call"
        | "tool_result" | "tool" | "file_edit" | "file_read" | "error" | "test_output"
        | "context" => s,
        _ => "other",
    }
}

fn load(store: &FsStore, hash: Hash) -> Result<MorphObject> {
    store.ensure_active(hash)?;
    store.get_verified(&hash)
}

fn read_run(store: &FsStore, hash: Hash) -> Result<Run> {
    match load(store, hash)? {
        MorphObject::Run(run) => Ok(run),
        _ => Err(invalid(format!("{hash} is not a run"))),
    }
}

/// Visit one event at a time. The result is the next zero-based offset
/// or None at EOF. The final page verifies the entire trace hash.
pub fn events(
    store: &FsStore,
    run: Hash,
    offset: usize,
    limit: Option<usize>,
    visit: impl FnMut(usize, TraceEvent) -> Result<()>,
) -> Result<Option<usize>> {
    let run = read_run(store, run)?;
    trace::scan(store, Hash::from_hex(&run.trace)?, offset, limit, visit)
}
