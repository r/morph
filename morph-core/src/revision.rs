//! Revision names shared by CLI, MCP and audit readers.
use crate::store::resolve_hash_prefix;
use crate::{Hash, MorphError, MorphObject, Store};
use std::collections::HashSet;

/// Resolve a Morph ID or prefix, HEAD, a branch, tag or explicit ref.
/// Supports Git's first-parent (~N) and parent-number (^N) suffixes.
/// Use git:<SHA or prefix> for the corresponding published Morph commit.
pub fn resolve_revision(store: &dyn Store, reference: &str) -> Result<Hash, MorphError> {
    let reference = reference.trim();
    let (base, mut suffix) = split_suffix(reference);
    let mut hash = resolve_base(store, base)?;
    while !suffix.is_empty() {
        let first_parent = suffix.starts_with('~');
        let (number, rest) = split_suffix(&suffix[1..]);
        let n = if number.is_empty() {
            1
        } else {
            number
                .parse::<usize>()
                .ok()
                .filter(|_| number.bytes().all(|b| b.is_ascii_digit()))
                .ok_or_else(|| MorphError::InvalidHash(format!("invalid revision '{reference}'")))?
        };
        suffix = rest;
        // ~0 and ^0 request the commit itself. They still require a commit.
        for _ in 0..if first_parent { n.max(1) } else { 1 } {
            let MorphObject::Commit(c) = store.get(&hash)? else {
                return Err(MorphError::Other(format!("expected a commit at {hash}")));
            };
            if n != 0 {
                let parent = c
                    .parents
                    .get(if first_parent { 0 } else { n - 1 })
                    .ok_or_else(|| MorphError::NotFound(format!("no ancestor at {reference}")))?;
                hash = Hash::from_hex(parent)?;
            }
        }
    }
    Ok(hash)
}

fn split_suffix(s: &str) -> (&str, &str) {
    s.split_at(s.find(['~', '^']).unwrap_or(s.len()))
}

// Walk published history. A single Git object can represent several
// independent prompt edits. Temporary mirrors written during publication
// must never win an audit lookup simply because a file sorts first.
fn git_revision(store: &dyn Store, prefix: &str) -> Result<Hash, MorphError> {
    if !(4..=64).contains(&prefix.len()) || !prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(MorphError::InvalidHash(
            "git: expects 4–64 hexadecimal characters".into(),
        ));
    }
    let prefix = prefix.to_ascii_lowercase();
    let mut frontier = Vec::new();
    frontier.extend(crate::resolve_head(store)?);
    for namespace in ["heads", "remotes", "tags"] {
        frontier.extend(store.list_refs(namespace)?.into_iter().map(|(_, h)| h));
    }
    let mut visited = HashSet::new();
    let mut found = None;
    while let Some(h) = frontier.pop() {
        if !visited.insert(h) || store.is_forgotten(&h)? {
            continue;
        }
        let MorphObject::Commit(c) = store.get(&h)? else {
            continue;
        };
        if c.git_origin_sha
            .as_ref()
            .is_some_and(|sha| sha.starts_with(&prefix))
        {
            if let Some(other) = found {
                return Err(MorphError::InvalidHash(format!(
                    "ambiguous Git ID '{prefix}' matches Morph commits {other} and {h}. Use a branch or a Morph ID"
                )));
            }
            found = Some(h);
        }
        for p in c.parents {
            frontier.push(Hash::from_hex(&p)?);
        }
    }
    found.ok_or_else(|| {
        MorphError::NotFound(format!("no published commit matches Git ID '{prefix}'"))
    })
}

fn resolve_base(store: &dyn Store, s: &str) -> Result<Hash, MorphError> {
    let s = s.trim();
    if let Some(prefix) = s.strip_prefix("git:") {
        return git_revision(store, prefix);
    }
    if s.is_empty() {
        return Err(MorphError::InvalidHash("empty revision".into()));
    }
    if s.len() == 64 && s.chars().all(|c| c.is_ascii_hexdigit()) {
        return Hash::from_hex(s);
    }
    if s == "HEAD" {
        return crate::commit::resolve_head(store)?
            .ok_or_else(|| MorphError::NotFound("HEAD has no commits".into()));
    }
    if let Some(h) = named(store, s)? {
        return Ok(h);
    }
    match resolve_hash_prefix(store, s) {
        Err(MorphError::NotFound(_)) if s.len() == 40 => git_revision(store, s),
        result => result,
    }
}

pub(crate) fn named(store: &dyn Store, s: &str) -> Result<Option<Hash>, MorphError> {
    if let Some(rest) = s.strip_prefix("refs/") {
        if let Some(h) = store.ref_read(rest)? {
            return Ok(Some(h));
        }
    }
    if let Some(h) = store.ref_read(&format!("heads/{}", s))? {
        return Ok(Some(h));
    }
    if let Some(h) = store.ref_read(&format!("tags/{}", s))? {
        return Ok(Some(h));
    }
    // Common in `morph diff` / `morph log` callers that already pass a
    // partial ref path (e.g. `remotes/origin/main`).
    if let Some(h) = store.ref_read(s)? {
        return Ok(Some(h));
    }
    Ok(None)
}
