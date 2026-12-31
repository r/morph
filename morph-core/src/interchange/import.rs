mod suite;
pub use suite::import_suite;

use super::*;
use crate::objects::{AgentInfo, RunEnvironment};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::io::BufRead;
use std::path::PathBuf;

pub struct Imported {
    pub content: Content,
    pub runs: Vec<Hash>,
}

struct Stream<R> {
    input: R,
    digest: Sha256,
    number: usize,
    line: Vec<u8>,
}

impl<R: BufRead> Stream<R> {
    fn next(&mut self) -> Result<Record> {
        self.line.clear();
        self.number += 1;
        self.input.read_until(b'\n', &mut self.line)?;
        if self.line.last() != Some(&b'\n') {
            return Err(invalid(format!(
                "incomplete transfer at line {}",
                self.number
            )));
        }
        let record = serde_json::from_slice(&self.line).map_err(|e| {
            invalid(format!(
                "invalid session record on line {}: {e}",
                self.number
            ))
        })?;
        if let Record::Footer { sha256, .. } = &record {
            if self.digest.finalize_reset().as_slice() != sha256.as_bytes() {
                return Err(invalid("session stream checksum mismatch"));
            }
            if !self.input.fill_buf()?.is_empty() {
                return Err(invalid("unexpected data after session stream footer"));
            }
        } else {
            self.digest.update(&self.line);
        }
        Ok(record)
    }

    fn source(&mut self, stage: &mut Stage, run: &Run) -> Result<()> {
        let Record::Pipeline { pipeline } = self.next()? else {
            return Err(invalid("missing pipeline"));
        };
        let prompts = pipeline.prompts.clone();
        stage.object(MorphObject::Pipeline(*pipeline), &run.pipeline)?;
        for id in prompts {
            let Record::Prompt { blob } = self.next()? else {
                return Err(invalid("missing prompt"));
            };
            if blob.kind != "prompt" {
                return Err(invalid("invalid prompt kind"));
            }
            stage.object(MorphObject::Blob(blob), &id)?;
        }
        for id in &run.output_artifacts {
            let Record::Attachment {
                hash,
                bytes,
                object,
            } = self.next()?
            else {
                return Err(invalid("missing attachment"));
            };
            if !matches!(*object, MorphObject::Artifact(_) | MorphObject::Blob(_))
                || hash.to_string() != *id
                || crate::canonical_json(&object)?.len() != bytes
            {
                return Err(invalid("invalid attachment descriptor"));
            }
            stage.object(*object, id)?;
        }
        Ok(())
    }

    fn trace(&mut self, stage: &mut Stage, content: Content) -> Result<Hash> {
        let path = stage.trace_path();
        let mut file = trace::TraceFile::start(&path)?;
        loop {
            match (content, self.next()?) {
                (Content::Full, Record::Event { index, event }) => file.append(index, &event)?,
                (
                    Content::Metadata,
                    Record::EventSize {
                        index,
                        kind,
                        bytes,
                        payload_bytes,
                    },
                ) if public_role(&kind) == kind => {
                    let mut payload = std::collections::BTreeMap::from([
                        ("withheld".into(), json!(true)),
                        ("payload_bytes".into(), json!(payload_bytes)),
                    ]);
                    if let Some(n) = bytes {
                        payload.insert("bytes".into(), n.into());
                    }
                    file.append(
                        index,
                        &TraceEvent {
                            id: format!("evt_{index}"),
                            seq: index as u64,
                            ts: String::new(),
                            kind,
                            payload,
                        },
                    )?;
                }
                (_, Record::End { events }) if events == file.count => break,
                _ => {
                    return Err(invalid(format!(
                        "invalid event or count on line {}",
                        self.number
                    )))
                }
            }
        }
        stage.finish_trace(file)
    }
}

// Manifest paths and free-form labels are never filenames. Verify every
// reference and the transfer footer before exposing even the first run.
struct Stage<'a> {
    store: &'a FsStore,
    dir: tempfile::TempDir,
    objects: Vec<Hash>,
    traces: Vec<(Hash, PathBuf)>,
    runs: Vec<Hash>,
}

impl<'a> Stage<'a> {
    fn new(store: &'a FsStore) -> Result<Self> {
        let mut builder = tempfile::Builder::new();
        builder.prefix("import-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        Ok(Self {
            store,
            dir: builder.tempdir_in(store.root())?,
            objects: Vec::new(),
            traces: Vec::new(),
            runs: Vec::new(),
        })
    }

    fn trace_path(&self) -> PathBuf {
        self.dir.path().join(format!("trace-{}", self.traces.len()))
    }

    fn finish_trace(&mut self, file: trace::TraceFile) -> Result<Hash> {
        let path = self.trace_path();
        let hash = file.finish(&path, self.store.scheme)?;
        self.store.ensure_active(hash)?;
        self.traces.push((hash, path));
        Ok(hash)
    }

    fn create(&mut self, object: MorphObject) -> Result<String> {
        let id = self.store.hash_object(&object)?.to_string();
        self.object(object, &id)?;
        Ok(id)
    }

    fn object(&mut self, object: MorphObject, expected: &str) -> Result<()> {
        let hash = self.store.hash_object(&object)?;
        if hash.to_string() != expected {
            return Err(invalid(format!("object hash mismatch, computed {hash}")));
        }
        self.store.ensure_active(hash)?;
        let path = self.dir.path().join(hash.to_string());
        if !path.exists() {
            std::fs::write(path, crate::canonical_json(&object)?)?;
            if !matches!(object, MorphObject::Run(_)) {
                self.objects.push(hash);
            }
        }
        if matches!(object, MorphObject::Run(_)) {
            self.runs.push(hash);
        }
        Ok(())
    }

    fn publish(self) -> Result<Vec<Hash>> {
        let put = |hash: &Hash| -> Result<()> {
            let bytes = std::fs::read(self.dir.path().join(hash.to_string()))?;
            let obj = serde_json::from_slice(&bytes).map_err(json_error)?;
            if self.store.put(&obj)? != *hash {
                return Err(invalid("staged object changed during import"));
            }
            Ok(())
        };
        for hash in &self.objects {
            put(hash)?;
        }
        for (hash, path) in &self.traces {
            self.store.publish_trace(*hash, path)?;
        }
        for hash in &self.runs {
            put(hash)?;
        }
        Ok(self.runs)
    }

    fn summary(&mut self, trace: Hash, attachments: Vec<usize>) -> Result<()> {
        let id = self.create(crate::identity_pipeline())?;
        let run = MorphObject::Run(Run {
            pipeline: id,
            trace: trace.to_string(),
            commit: None,
            input_state_hash: "0".repeat(64),
            metrics: Default::default(),
            output_artifacts: vec![],
            contributors: None,
            morph_version: None,
            agent: AgentInfo {
                id: "withheld".into(),
                version: String::new(),
                instance_id: None,
                policy: None,
            },
            environment: RunEnvironment {
                model: "withheld".into(),
                version: String::new(),
                toolchain: Default::default(),
                parameters: [
                    ("content_policy".into(), json!("metadata")),
                    ("stream_index".into(), json!(self.runs.len())),
                    ("attachment_bytes".into(), json!(attachments)),
                    (
                        "capture".into(),
                        json!({"status":"withheld","withheld":["content"]}),
                    ),
                ]
                .into(),
            },
        });
        self.create(run).map(|_| ())
    }
}

/// Validate and import historical evidence without touching the live queue.
/// The objects in a full stream use the sender's canonical IDs.
pub fn import(store: &FsStore, input: impl BufRead) -> Result<Imported> {
    let mut stream = Stream {
        input,
        number: 0,
        line: Vec::new(),
        digest: Sha256::new(),
    };
    let Record::Header {
        format,
        version,
        content,
        objects,
    } = stream.next()?
    else {
        return Err(invalid("missing session stream header"));
    };
    if format != FORMAT || version != VERSION {
        return Err(invalid("unsupported session stream format or version"));
    }
    if content == Content::Full && objects != store.scheme {
        return Err(invalid(
            "object hash formats differ. Upgrade the older store first",
        ));
    }
    let mut stage = Stage::new(store)?;
    loop {
        match (content, stream.next()?) {
            (Content::Full, Record::Run { hash, run }) => {
                stream.source(&mut stage, &run)?;
                let trace = stream.trace(&mut stage, content)?;
                if trace.to_string() != run.trace {
                    return Err(invalid(format!("trace hash mismatch in run {hash}")));
                }
                stage.object(MorphObject::Run(*run), &hash.to_string())?;
            }
            (Content::Metadata, Record::Summary { attachments }) => {
                let trace = stream.trace(&mut stage, content)?;
                stage.summary(trace, attachments)?;
            }
            (_, Record::Footer { runs, .. }) if runs > 0 && runs == stage.runs.len() => {
                return Ok(Imported {
                    content,
                    runs: stage.publish()?,
                });
            }
            _ => {
                return Err(invalid(format!(
                    "unexpected session record on line {}",
                    stream.number
                )))
            }
        }
    }
}
