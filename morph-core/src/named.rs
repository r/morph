//! Explicit, editable sources. A name identifies a position in the author's
//! vocabulary across snapshots. A blob identifies the exact text at that name.
//! Generated positional IDs on ordinary recorded turns are never used as names.
use crate::objects::{Commit, Pipeline, Provenance};
use crate::{Hash, MorphError, MorphObject, Store};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

mod merge;
pub use merge::{merge, Merge};

const METHOD: &str = "named-prompts-v1";
type Result<T> = std::result::Result<T, MorphError>;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Instruction {
    pub name: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub hash: Hash,
}

fn validate<'a>(names: impl Iterator<Item = &'a str>) -> Result<()> {
    let mut used = BTreeSet::new();
    for name in names {
        if name.trim() != name
            || name.contains('\\')
            || name.chars().any(char::is_control)
            || name.split('/').any(|s| matches!(s, "" | "." | ".."))
        {
            return Err(MorphError::Other(format!("invalid prompt name {name:?}")));
        }
        if !used.insert(name) {
            return Err(MorphError::Other(format!("duplicate prompt name {name:?}")));
        }
    }
    Ok(())
}

pub fn write(store: &dyn Store, manifest: &[Instruction]) -> Result<(Hash, Vec<Entry>)> {
    validate(manifest.iter().map(|e| e.name.as_str()))?;
    let mut entries = Vec::with_capacity(manifest.len());
    for item in manifest {
        let hash = store.put(&crate::working::prompt_blob(&item.text))?;
        entries.push(Entry {
            name: item.name.clone(),
            hash,
        });
    }
    let hash = store.put(&MorphObject::Pipeline(pipeline(&entries)))?;
    Ok((hash, entries))
}

pub fn pipeline(entries: &[Entry]) -> Pipeline {
    let mut p =
        crate::extract::source_pipeline(entries.iter().map(|e| e.hash.to_string()).collect());
    for (node, entry) in p.graph.nodes.iter_mut().zip(entries) {
        node.id = format!("prompt:{}", entry.name);
    }
    for (i, edge) in p.graph.edges.iter_mut().enumerate() {
        edge.from = p.graph.nodes[i].id.clone();
        edge.to = p.graph.nodes[i + 1].id.clone();
    }
    p.provenance = Some(Provenance {
        method: METHOD.into(),
        derived_from_run: None,
        derived_from_trace: None,
        derived_from_event: None,
    });
    p
}

/// Only a pipeline deliberately marked as a named snapshot is editable.
/// A later retirement may have added an attributed review node.
pub fn entries(p: &Pipeline) -> Result<Option<Vec<Entry>>> {
    if p.provenance
        .as_ref()
        .is_none_or(|prov| prov.method != METHOD)
    {
        return Ok(None);
    }
    let mut out = Vec::new();
    for node in p.graph.nodes.iter().filter(|node| node.kind != "review") {
        let Some(name) = node.id.strip_prefix("prompt:") else {
            return Err(MorphError::Other("invalid named prompt node".into()));
        };
        let Some(id) = p.prompts.get(out.len()) else {
            return Err(MorphError::Other("missing named prompt reference".into()));
        };
        if node.kind != "prompt_call" || node.ref_.as_ref() != Some(id) {
            return Err(MorphError::Other(format!(
                "invalid reference for prompt {name:?}"
            )));
        }
        out.push(Entry {
            name: name.into(),
            hash: Hash::from_hex(id)?,
        });
    }
    if p.prompts.len() != out.len() {
        return Err(MorphError::Other("wrong named prompt count".into()));
    }
    validate(out.iter().map(|e| e.name.as_str()))?;
    Ok(Some(out))
}

pub fn from_commit(store: &dyn Store, c: &Commit) -> Result<Option<Vec<Entry>>> {
    let Ok(hash) = Hash::from_hex(&c.pipeline) else {
        return Ok(None);
    };
    match store.get_verified(&hash) {
        Ok(MorphObject::Pipeline(p)) => entries(&p),
        Ok(_) | Err(MorphError::NotFound(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

pub fn read(store: &dyn Store, hash: Hash) -> Result<Vec<Entry>> {
    let entries = match store.get_verified(&hash)? {
        MorphObject::Pipeline(p) => entries(&p)?,
        MorphObject::Commit(c) => from_commit(store, &c)?,
        _ => None,
    };
    entries.ok_or_else(|| {
        MorphError::Other(format!(
            "no named prompt manifest at {hash}. Create one with morph prompt write"
        ))
    })
}

fn text(store: &dyn Store, hash: Hash) -> Result<String> {
    if store.is_forgotten(&hash)? {
        return Err(MorphError::Other(format!("prompt {hash} was forgotten")));
    }
    if let MorphObject::Blob(blob) = store.get_verified(&hash)? {
        if blob.kind == "prompt" {
            if let Some(text) = blob.content["body"].as_str() {
                return Ok(text.into());
            }
        }
    }
    Err(MorphError::Other(format!("{hash} is not a text prompt")))
}

pub fn manifest(store: &dyn Store, entries: &[Entry]) -> Result<Vec<Instruction>> {
    entries
        .iter()
        .map(|e| {
            Ok(Instruction {
                name: e.name.clone(),
                text: text(store, e.hash)?,
            })
        })
        .collect()
}

fn commit(store: &dyn Store, h: Hash) -> Result<Commit> {
    match store.get_verified(&h)? {
        MorphObject::Commit(c) => Ok(c),
        _ => Err(MorphError::Other(format!("{h} is not a commit"))),
    }
}

pub fn between(
    store: &dyn Store,
    base: Option<Hash>,
    ours: &Commit,
    theirs: &Commit,
) -> Result<Option<Merge>> {
    let a = from_commit(store, ours)?;
    let b = from_commit(store, theirs)?;
    if a.is_none() && b.is_none() {
        return Ok(None);
    }
    let old = base
        .map(|h| from_commit(store, &commit(store, h)?))
        .transpose()?
        .flatten();
    Ok(Some(merge(
        old.as_deref().unwrap_or_default(),
        a.as_deref().unwrap_or_default(),
        b.as_deref().unwrap_or_default(),
    )))
}

/// Keep a deliberately authored snapshot until replaced, including across a
/// code-only commit. The observed instructions stay in the run evidence.
pub fn inherited(store: &dyn Store, parents: &[String]) -> Result<Option<Hash>> {
    let Some(id) = parents.first() else {
        return Ok(None);
    };
    let left = Hash::from_hex(id)?;
    let first = commit(store, left)?;
    if parents.len() == 1 {
        return from_commit(store, &first)?
            .map(|_| Hash::from_hex(&first.pipeline))
            .transpose();
    }
    if parents.len() == 2 {
        let right = Hash::from_hex(&parents[1])?;
        let second = commit(store, right)?;
        if from_commit(store, &first)?.is_some() || from_commit(store, &second)?.is_some() {
            let base = crate::objmerge::merge_base(store, &left, &right)?;
            if let Some(reconciled) = between(store, base, &first, &second)? {
                if reconciled.clean() {
                    return reconciled.store(store).map(Some);
                }
            }
        }
    }
    Ok(None)
}
