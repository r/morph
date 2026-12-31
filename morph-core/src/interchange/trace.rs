//! The filesystem representation is compact canonical JSON. Read and write
//! its event array a member at a time. A complete scan checks the object ID.
use super::{invalid, json_error, Result};
use crate::objects::TraceEvent;
use crate::store::{FsStore, ObjectHash};
use crate::Hash;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::Path;

const PREFIX: &[u8] = br#"{"type":"trace","events":["#;
const SUFFIX: &[u8] = b"]}";

struct CheckedFile {
    file: File,
    digest: Sha256,
}

impl Read for CheckedFile {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.file.read(buf)?;
        self.digest.update(&buf[..n]);
        Ok(n)
    }
}

fn expect(reader: &mut impl Read, expected: &[u8]) -> Result<()> {
    let mut buf = [0u8; PREFIX.len()];
    reader.read_exact(&mut buf[..expected.len()])?;
    if &buf[..expected.len()] != expected {
        return Err(invalid("invalid canonical trace"));
    }
    Ok(())
}

fn compact_trace(store: &FsStore, hash: Hash) -> Result<bool> {
    let mut prefix = [0; PREFIX.len()];
    let mut file = File::open(store.object_path(&hash)).map_err(|err| match err.kind() {
        std::io::ErrorKind::NotFound => crate::MorphError::NotFound(hash.to_string()),
        _ => err.into(),
    })?;
    // Preserve the ordinary "not found" result for erased content. If a
    // copy has resurfaced, consult its retirement marker before reading.
    store.ensure_active(hash)?;
    Ok(file.read_exact(&mut prefix).is_ok() && prefix == PREFIX)
}

/// Resolve a run or standalone trace without loading a compact event array.
/// Use `visit_trace` to consume and verify the returned trace.
pub fn resolve_trace(store: &FsStore, hash: Hash) -> Result<(Hash, Option<crate::objects::Run>)> {
    if compact_trace(store, hash)? {
        return Ok((hash, None));
    }
    match super::load(store, hash)? {
        crate::MorphObject::Run(run) => Ok((Hash::from_hex(&run.trace)?, Some(run))),
        crate::MorphObject::Trace(_) => Ok((hash, None)),
        _ => Err(invalid(format!("{hash} is not a run or trace"))),
    }
}

/// Visit all events of a trace, checking its object hash at EOF.
pub fn visit_trace(
    store: &FsStore,
    trace: Hash,
    mut visit: impl FnMut(TraceEvent) -> Result<()>,
) -> Result<()> {
    scan(store, trace, 0, None, |_, event| visit(event))?;
    Ok(())
}

/// Most evidence references are small Run objects. Detect the compact
/// trace envelope from the object itself, independent of optional indexes.
pub(crate) fn filtered(
    store: &FsStore,
    hash: Hash,
    keep: fn(&TraceEvent) -> bool,
) -> Result<crate::MorphObject> {
    use crate::{MorphObject, Store};
    if compact_trace(store, hash)? {
        let mut events = Vec::new();
        scan(store, hash, 0, None, |_, event| {
            if keep(&event) {
                events.push(event);
            }
            Ok(())
        })?;
        return Ok(MorphObject::Trace(crate::objects::Trace { events }));
    }
    // Old or externally written, noncanonical objects use the normal reader.
    let mut object = store.get_verified(&hash)?;
    if let MorphObject::Trace(t) = &mut object {
        t.events.retain(keep);
    }
    Ok(object)
}

/// The offset is the physical event position. Producers can reuse sequence
/// numbers or deliver the result of a call in a later run.
pub(super) fn scan(
    store: &FsStore,
    hash: Hash,
    offset: usize,
    limit: Option<usize>,
    mut visit: impl FnMut(usize, TraceEvent) -> Result<()>,
) -> Result<Option<usize>> {
    if limit == Some(0) {
        return Err(invalid("limit must be positive"));
    }
    store.ensure_active(hash)?;
    let file = File::open(store.object_path(&hash))?;
    let digest = store.scheme.digest(file.metadata()?.len());
    let mut src = BufReader::new(CheckedFile { file, digest });
    // Older writers may have indented JSON. Validate the canonical
    // object before delivering any of those events. Never retry a scan
    // after a visitor has seen part of the trace.
    if !src.fill_buf()?.starts_with(PREFIX) {
        let crate::MorphObject::Trace(trace) = super::load(store, hash)? else {
            return Err(invalid(format!("{hash} is not a trace")));
        };
        for (index, event) in trace.events.into_iter().enumerate().skip(offset) {
            if limit == Some(index - offset) {
                return Ok(Some(index));
            }
            visit(index, event)?;
        }
        return Ok(None);
    }
    expect(&mut src, PREFIX)?;
    let mut index = 0;
    while src.fill_buf()?.first() != Some(&b']') {
        if index != 0 {
            expect(&mut src, b",")?;
        }
        if index >= offset && limit == Some(index - offset) {
            return Ok(Some(index));
        }
        // Each member is a JSON object. A fresh deserializer can stop at
        // its closing brace, leaving the delimiter buffered for the caller.
        let mut de = serde_json::Deserializer::from_reader(&mut src);
        if index < offset {
            serde::de::IgnoredAny::deserialize(&mut de).map_err(json_error)?;
        } else {
            visit(index, TraceEvent::deserialize(&mut de).map_err(json_error)?)?;
        }
        index += 1;
    }
    expect(&mut src, SUFFIX)?;
    if !src.fill_buf()?.is_empty()
        || src.into_inner().digest.finalize().as_slice() != hash.as_bytes()
    {
        return Err(invalid(format!("trace hash mismatch for {hash}")));
    }
    Ok(None)
}

pub(super) struct TraceFile {
    file: BufWriter<File>,
    pub count: usize,
}

impl TraceFile {
    pub fn start(path: &Path) -> Result<Self> {
        let mut options = File::options();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = BufWriter::new(options.open(path)?);
        file.write_all(PREFIX)?;
        Ok(Self { file, count: 0 })
    }

    pub fn append(&mut self, index: usize, event: &TraceEvent) -> Result<()> {
        if index != self.count {
            return Err(invalid("out-of-order event index"));
        }
        if index != 0 {
            self.file.write_all(b",")?;
        }
        serde_json::to_writer(&mut self.file, event).map_err(json_error)?;
        self.count += 1;
        Ok(())
    }

    // The Git blob header contains the final length. Hash in a second
    // sequential pass over the private spool, never over a Vec of events.
    pub fn finish(mut self, path: &Path, scheme: ObjectHash) -> Result<Hash> {
        self.file.write_all(SUFFIX)?;
        self.file.flush()?;
        let mut reader = File::open(path)?;
        let mut digest = scheme.digest(reader.metadata()?.len());
        std::io::copy(&mut reader, &mut digest)?;
        Ok(Hash::from_bytes(digest.finalize().into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::{MorphObject, Trace};
    use crate::Store;

    #[test]
    fn exact_canonical_bytes_and_ids_on_every_layout() {
        let dir = tempfile::tempdir().unwrap();
        for (i, store) in [
            FsStore::new(dir.path()),
            FsStore::new_git(dir.path()),
            FsStore::new_git_fanout(dir.path()),
        ]
        .iter()
        .enumerate()
        {
            for n in 0..=2 {
                let path = dir.path().join(format!("{i}-{n}"));
                let mut stage = TraceFile::start(&path).unwrap();
                let events: Vec<_> = (0..n)
                    .map(|i| TraceEvent {
                        id: "id".into(),
                        seq: 1,
                        ts: "2026".into(),
                        kind: "input".into(),
                        payload: [(
                            "text".into(),
                            serde_json::json!([i, "🙂\\\n]}",{"x":"世界"}]),
                        )]
                        .into(),
                    })
                    .collect();
                for (i, event) in events.iter().enumerate() {
                    stage.append(i, event).unwrap();
                }
                let h = stage.finish(&path, store.scheme).unwrap();
                let obj = MorphObject::Trace(Trace {
                    events: events.clone(),
                });
                assert_eq!(h, store.hash_object(&obj).unwrap());
                store.publish_trace(h, &path).unwrap();
                assert_eq!(obj, store.get(&h).unwrap());
                let mut streamed = vec![];
                assert_eq!(
                    scan(store, h, 0, None, |_, e| {
                        streamed.push(e);
                        Ok(())
                    })
                    .unwrap(),
                    None
                );
                assert_eq!(streamed, events);
            }
        }
    }
}
