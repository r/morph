//! Read prompt history without rewriting old runs or inventing missing blobs.
use crate::{
    named,
    objects::{Blob, Commit, Pipeline, Trace, TraceEvent},
    working::prompt_blob,
    Hash, MorphError, MorphObject, Store,
};
use std::{collections::HashSet, path::Path};

type Result<T> = std::result::Result<T, MorphError>;

fn invalid(error: impl Into<String>) -> MorphError {
    MorphError::Other(error.into())
}

fn instruction(e: &TraceEvent) -> bool {
    matches!(e.kind.as_str(), "prompt" | "user")
        && e.payload.get("text").is_some_and(|v| v.is_string())
}

#[derive(serde::Serialize)]
pub struct Prompt {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    // Pre-0.51 traces have text but may have no materializable source.
    pub hash: Option<Hash>,
    pub text: String,
    pub run: Option<Hash>,
    pub trace: Option<Hash>,
    pub seq: Option<u64>,
}

fn from_trace(
    store: &dyn Store,
    trace: Trace,
    hash: Hash,
    run: Option<Hash>,
) -> Result<Vec<Prompt>> {
    let mut prompts = Vec::new();
    for event in trace.events {
        if !matches!(event.kind.as_str(), "prompt" | "user") {
            continue;
        }
        if let Some(text) = event.payload.get("text").and_then(|v| v.as_str()) {
            let source = store.hash_object(&prompt_blob(text))?;
            if store.is_forgotten(&source)? {
                continue;
            }
            prompts.push(Prompt {
                name: None,
                hash: store.has(&source)?.then_some(source),
                text: text.to_owned(),
                run,
                trace: Some(hash),
                seq: Some(event.seq),
            });
        }
    }
    Ok(prompts)
}

fn from_run(store: &dyn Store, hash: Hash, trace: Hash) -> Result<Vec<Prompt>> {
    if store.is_forgotten(&trace)? {
        return Ok(Vec::new());
    }
    let MorphObject::Trace(t) = store.get_filtered(&trace, instruction)? else {
        return Err(invalid(format!("object {trace} is not a trace")));
    };
    from_trace(store, t, trace, Some(hash))
}

fn prompt_text(hash: Hash, blob: &Blob) -> Result<&str> {
    if blob.kind != "prompt" {
        return Err(invalid(format!("object {hash} is not a prompt")));
    }
    blob.content
        .get("body")
        .or_else(|| blob.content.get("text"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| invalid(format!("prompt {hash} has no text")))
}

fn from_blob(hash: Hash, blob: Blob) -> Result<Prompt> {
    let text = prompt_text(hash, &blob)?;
    Ok(Prompt {
        name: None,
        hash: Some(hash),
        text: text.into(),
        run: None,
        trace: None,
        seq: None,
    })
}

/// Explicit publication must resolve every source before changing the
/// index, a branch or the pending journal. Repeated instructions share an ID.
pub fn validate_pipeline(store: &dyn Store, id: Hash) -> Result<()> {
    let MorphObject::Pipeline(p) = store.get_verified(&id)? else {
        return Err(invalid("--pipeline must identify a pipeline"));
    };
    named::entries(&p)?;
    let mut seen = HashSet::new();
    for reference in &p.prompts {
        let hash = Hash::from_hex(reference)?;
        if !seen.insert(hash) {
            continue;
        }
        if store.is_forgotten(&hash)? {
            return Err(invalid(format!("prompt {hash} is unavailable")));
        }
        let MorphObject::Blob(blob) = store.get_verified(&hash)? else {
            return Err(invalid(format!("pipeline entry {hash} is not a prompt")));
        };
        prompt_text(hash, &blob)?;
    }
    Ok(())
}

fn from_pipeline(store: &dyn Store, pipeline: Pipeline) -> Result<Vec<Prompt>> {
    let mut prompts = Vec::new();
    let names = named::entries(&pipeline)?;
    for (i, s) in pipeline.prompts.iter().enumerate() {
        let hash = Hash::from_hex(s)?;
        if store.is_forgotten(&hash)? {
            continue;
        }
        let MorphObject::Blob(blob) = store.get_verified(&hash)? else {
            return Err(invalid(format!("pipeline entry {hash} is not a prompt")));
        };
        let mut p = from_blob(hash, blob)?;
        p.name = names.as_ref().map(|n| n[i].name.clone());
        prompts.push(p);
    }
    Ok(prompts)
}

/// A captured commit references both the Run and its Trace. Visit each
/// session once and retain repeated instructions (even in identical runs).
pub fn from_commit(store: &dyn Store, commit: &Commit, recorded: bool) -> Result<Vec<Prompt>> {
    if !recorded && named::from_commit(store, commit)?.is_some() {
        if let MorphObject::Pipeline(p) = store.get_verified(&Hash::from_hex(&commit.pipeline)?)? {
            return from_pipeline(store, p);
        }
    }
    let mut prompts = Vec::new();
    let mut visited = HashSet::new();
    let mut traces = Vec::new();
    let mut linked = HashSet::new();
    let mut standalone = std::collections::HashMap::new();
    for reference in commit.evidence_refs.iter().flatten() {
        let hash = Hash::from_hex(reference)?;
        if !visited.insert(hash) || store.is_forgotten(&hash)? {
            continue;
        }
        if linked.contains(&hash) {
            continue;
        }
        match store.get_filtered(&hash, instruction)? {
            MorphObject::Run(run) => {
                let trace = Hash::from_hex(&run.trace)?;
                linked.insert(trace);
                traces.push((trace, Some(hash)));
            }
            MorphObject::Trace(trace) => {
                traces.push((hash, None));
                standalone.insert(hash, from_trace(store, trace, hash, None)?);
            }
            _ => {}
        }
    }
    // Merge evidence can be sorted by hash. Pair standalone trace
    // references with their runs even when a trace sorts first.
    for (hash, run) in traces {
        if let Some(run) = run {
            if let Some(mut entries) = standalone.remove(&hash) {
                for entry in &mut entries {
                    entry.run = Some(run);
                }
                prompts.extend(entries);
            } else {
                prompts.extend(from_run(store, run, hash)?);
            }
        } else if !linked.contains(&hash) {
            prompts.extend(standalone.remove(&hash).unwrap_or_default());
        }
    }
    // Explicitly authored pipelines may have no conversation evidence.
    if !recorded && prompts.is_empty() {
        if let MorphObject::Pipeline(p) = store.get_verified(&Hash::from_hex(&commit.pipeline)?)? {
            return from_pipeline(store, p);
        }
    }
    Ok(prompts)
}

fn recent(store: &dyn Store, dir: &Path, mut skip: usize) -> Result<Vec<Prompt>> {
    for hash in crate::record::list_sessions(store, dir)? {
        let MorphObject::Run(run) = store.get_verified(&hash)? else {
            continue;
        };
        let prompts = from_run(store, hash, Hash::from_hex(&run.trace)?)?;
        if !prompts.is_empty() {
            if skip == 0 {
                return Ok(prompts);
            }
            skip -= 1;
        }
    }
    Err(invalid("no recorded prompts at this position"))
}

/// Complete prompt text with stable name or recording provenance where available.
#[derive(serde::Serialize)]
pub struct Snapshot {
    pub prompts: Vec<Prompt>,
    /// Used only for the CLI's human-readable default.
    #[serde(skip)]
    pub recording: bool,
}

/// Resolve the latest local recordings or a published revision.
pub fn at(store: &dyn Store, dir: &Path, reference: &str, recorded: bool) -> Result<Snapshot> {
    let latest = match reference {
        "latest" | "" => Some(0),
        s => s
            .strip_prefix("latest~")
            .or_else(|| s.strip_prefix("latest-"))
            .map(str::parse::<usize>)
            .transpose()
            .map_err(|_| invalid("expected a non-negative recording offset"))?,
    };
    if let Some(n) = latest {
        return Ok(Snapshot {
            prompts: recent(store, dir, n)?,
            recording: true,
        });
    }
    read(store, crate::resolve_revision(store, reference)?, recorded)
}

/// Read a single object. For a named snapshot, recorded=true selects
/// the original execution evidence behind the commit.
pub fn read(store: &dyn Store, h: Hash, recorded: bool) -> Result<Snapshot> {
    let obj = store.get_filtered(&h, instruction)?;
    let recording = matches!(obj, MorphObject::Trace(_) | MorphObject::Run(_));
    let prompts = match obj {
        MorphObject::Commit(c) => from_commit(store, &c, recorded)?,
        MorphObject::Pipeline(p) => from_pipeline(store, p)?,
        MorphObject::Blob(b) => vec![from_blob(h, b)?],
        MorphObject::Trace(t) => from_trace(store, t, h, None)?,
        MorphObject::Run(run) => from_run(store, h, Hash::from_hex(&run.trace)?)?,
        _ => return Err(invalid("expected a commit, pipeline, prompt, run or trace")),
    };
    Ok(Snapshot { prompts, recording })
}

/// Indexes in changes point into the two complete ordered prompt arrays.
#[derive(serde::Serialize)]
pub struct Diff {
    pub changed: bool,
    pub from: Vec<Prompt>,
    pub to: Vec<Prompt>,
    pub changes: Vec<Change>,
}

pub fn diff(before: Snapshot, after: Snapshot) -> Diff {
    let changes = changes(&before.prompts, &after.prompts);
    Diff {
        changed: !changes.is_empty(),
        from: before.prompts,
        to: after.prompts,
        changes,
    }
}

#[derive(serde::Serialize)]
pub struct Change {
    pub name: Option<String>,
    pub kind: &'static str,
    pub moved: bool,
    pub from: Option<usize>,
    pub to: Option<usize>,
}

fn changes<'a>(before: &'a [Prompt], after: &'a [Prompt]) -> Vec<Change> {
    let mut changes = vec![];
    let mut add = |name: Option<&str>, from: Option<usize>, to: Option<usize>, moved| {
        let kind = match (from, to) {
            (None, Some(_)) => "added",
            (Some(_), None) => "deleted",
            (Some(i), Some(j))
                if before[i].text != after[j].text || before[i].name != after[j].name =>
            {
                "modified"
            }
            _ if moved => "moved",
            _ => return,
        };
        changes.push(Change {
            name: name.map(str::to_owned),
            kind,
            from,
            to,
            moved,
        });
    };
    if before.iter().chain(after).all(|p| p.name.is_some()) {
        let positions = |prompts: &'a [Prompt]| {
            prompts
                .iter()
                .enumerate()
                .map(|(i, p)| (p.name.as_deref().unwrap(), i))
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        let left = positions(before);
        let right = positions(after);
        // Ignore shifts due solely to insertions or deletions.
        let common = |prompts: &'a [Prompt]| {
            prompts
                .iter()
                .filter_map(|p| p.name.as_deref())
                .filter(|n| left.contains_key(n) && right.contains_key(n))
                .enumerate()
                .map(|(i, n)| (n, i))
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        let a = common(before);
        let b = common(after);
        for p in after {
            let name = p.name.as_deref().unwrap();
            add(
                Some(name),
                left.get(name).copied(),
                Some(right[name]),
                a.get(name) != b.get(name),
            );
        }
        for p in before {
            let name = p.name.as_deref().unwrap();
            if !right.contains_key(name) {
                add(Some(name), Some(left[name]), None, false);
            }
        }
    } else {
        for i in 0..before.len().max(after.len()) {
            add(
                None,
                (i < before.len()).then_some(i),
                (i < after.len()).then_some(i),
                false,
            );
        }
    }
    changes
}
