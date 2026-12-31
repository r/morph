use super::*;
use sha2::{Digest, Sha256};
use std::io::{BufWriter, Write};
use std::path::Path;

struct Stream<W> {
    out: W,
    digest: Sha256,
}

impl<W: Write> Stream<W> {
    fn push(&mut self, record: Record) -> Result<()> {
        let mut line = serde_json::to_vec(&record).map_err(json_error)?;
        line.push(b'\n');
        self.digest.update(&line);
        self.out.write_all(&line)?;
        Ok(())
    }

    fn session(&mut self, store: &FsStore, hash: Hash, content: Content) -> Result<()> {
        let run = read_run(store, hash)?;
        let trace_hash = Hash::from_hex(&run.trace)?;
        let pipeline = Hash::from_hex(&run.pipeline)?;
        let artifacts = run.output_artifacts.clone();
        if content == Content::Full {
            self.push(Record::Run {
                hash,
                run: Box::new(run),
            })?;
            let MorphObject::Pipeline(p) = load(store, pipeline)? else {
                return Err(invalid(format!("invalid pipeline for run {hash}")));
            };
            let prompts = p.prompts.clone();
            self.push(Record::Pipeline {
                pipeline: Box::new(p),
            })?;
            for id in prompts {
                let MorphObject::Blob(blob) = load(store, Hash::from_hex(&id)?)? else {
                    return Err(invalid(format!("invalid prompt {id}")));
                };
                if blob.kind != "prompt" {
                    return Err(invalid(format!("expected a prompt at {id}")));
                }
                self.push(Record::Prompt { blob })?;
            }
        }
        let mut sizes = Vec::new();
        for id in artifacts {
            let hash = Hash::from_hex(&id)?;
            let object = load(store, hash)?;
            if !matches!(object, MorphObject::Artifact(_) | MorphObject::Blob(_)) {
                return Err(invalid(format!("invalid output artifact {id}")));
            }
            let bytes = crate::canonical_json(&object)?.len();
            if content == Content::Full {
                self.push(Record::Attachment {
                    hash,
                    bytes,
                    object: Box::new(object),
                })?;
            } else {
                sizes.push(bytes);
            }
        }
        if content == Content::Metadata {
            self.push(Record::Summary { attachments: sizes })?;
        }
        let mut events = 0;
        trace::scan(store, trace_hash, 0, None, |index, event| {
            events += 1;
            self.push(match content {
                Content::Full => Record::Event { index, event },
                Content::Metadata => Record::EventSize {
                    index,
                    kind: public_role(&event.kind).into(),
                    bytes: event
                        .payload
                        .get("text")
                        .and_then(|v| v.as_str())
                        .map(|text| text.len() as u64)
                        .or_else(|| event.payload.get("bytes").and_then(|v| v.as_u64())),
                    payload_bytes: serde_json::to_vec(&event.payload)
                        .map_err(json_error)?
                        .len(),
                },
            })
        })?;
        self.push(Record::End { events })
    }
}

/// Export exactly the requested runs, in request order. A partial stream
/// never has a valid footer, even if all earlier sessions were complete.
pub fn export(store: &FsStore, runs: &[Hash], content: Content, output: impl Write) -> Result<()> {
    if runs.is_empty() {
        return Err(invalid("select at least one run with --run"));
    }
    let mut stream = Stream {
        out: BufWriter::new(output),
        digest: Sha256::new(),
    };
    stream.push(Record::Header {
        format: FORMAT.into(),
        version: VERSION,
        content,
        objects: store.scheme,
    })?;
    for hash in runs {
        stream.session(store, *hash, content)?;
    }
    let sha256 = Hash::from_bytes(stream.digest.finalize_reset().into());
    stream.push(Record::Footer {
        runs: runs.len(),
        sha256,
    })?;
    stream.out.flush()?;
    Ok(())
}

/// Replace the destination only after the final integrity record is written.
/// The temporary and completed files have owner-only access on Unix.
pub fn export_file(store: &FsStore, runs: &[Hash], content: Content, path: &Path) -> Result<()> {
    write_export_file(path, |out| export(store, runs, content, out))
}

/// Publish only after the writer has completed successfully. The temporary
/// file lives beside its final destination, including for a relative path.
pub fn write_export_file<T>(
    path: &Path,
    write: impl FnOnce(&mut std::fs::File) -> Result<T>,
) -> Result<T> {
    let mut out = tempfile::NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))?;
    let result = write(out.as_file_mut())?;
    out.as_file().sync_data()?;
    out.persist(path).map_err(|e| e.error)?;
    Ok(result)
}
