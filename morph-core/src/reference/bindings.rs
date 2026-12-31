//! A holder can make several Git commits with hooks disabled. Its list of
//! full Git IDs and ordered receipts is the attribution, never a timestamp.
//! Validate the complete list before reserving anything in the worktree.
use super::{
    build_git_to_morph_cache, collect_unmirrored_first_parent_ancestry, current_git_branch,
    git_head_sha, git_parents, mirror_evidence, point_head_at_mirror, session_evidence, sync_range,
    Pending, SyncOutcome,
};
use crate::{Hash, MorphError, MorphObject, Store};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

type Result<T> = std::result::Result<T, MorphError>;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Binding {
    /// Full Git commit ID. The last row must be the current Git HEAD.
    pub git_sha: String,
    /// Full run hashes in source order. Use [] for an intervening commit without sessions.
    #[cfg_attr(feature = "schemars", schemars(with = "Vec<String>"))]
    pub sessions: Vec<Hash>,
}

pub enum Request<'a> {
    Latest(Option<&'a [Hash]>),
    Backfill,
    Bindings(&'a [Binding]),
}

/// Shared by the CLI and MCP. Keep the original MCP fields on a normal
/// sync, including the distinction between a new mirror and the active tip.
pub fn sync(
    store: &dyn Store,
    root: &Path,
    version: Option<&str>,
    request: Request<'_>,
) -> Result<Value> {
    let dir = root.join(".morph");
    let (outcome, links) = match request {
        Request::Backfill => {
            let init = crate::read_init_at_git_sha(&dir)?;
            let count = super::backfill_from_init(store, root, init.as_deref(), version)?;
            return Ok(json!({
                "mode":"reference","backfill":true,"init_at_git_sha":init,
                "created":count,"synced":count,"already_synced":count==0,
                "hash":crate::resolve_head(store)?,"git_origin_sha":git_head_sha(root)?,
            }));
        }
        Request::Latest(None) => (super::sync_to_head(store, root, version)?, Vec::new()),
        Request::Latest(Some(sessions)) => {
            let row = Binding {
                git_sha: git_head_sha(root)?
                    .ok_or_else(|| MorphError::Other("Git HEAD is missing".into()))?,
                sessions: sessions.to_vec(),
            };
            bind(store, root, version, &[row])?
        }
        Request::Bindings(rows) => bind(store, root, version, rows)?,
    };
    Ok(json!({
        "mode":"reference","backfill":false,"created":outcome.created,"synced":outcome.created,
        "already_synced":outcome.already_synced,"new_commit":outcome.new_commit,
        "git_sha":outcome.git_sha,"git_origin_sha":outcome.git_sha,
        "hash":crate::resolve_head(store)?,"sessions_attached":outcome.sessions_attached,
        "bindings":links
    }))
}

fn bind(
    store: &dyn Store,
    root: &Path,
    version: Option<&str>,
    rows: &[Binding],
) -> Result<(SyncOutcome, Vec<Value>)> {
    let mut pending = Pending::open(store, &root.join(".morph"))?;
    let head =
        git_head_sha(root)?.ok_or_else(|| MorphError::Other("Git HEAD is missing".into()))?;
    let branch = current_git_branch(root)?;
    let oldest = crate::read_init_at_git_sha(&root.join(".morph"))?;
    check_order(root, &head, oldest.as_deref(), rows)?;
    let mut cache = build_git_to_morph_cache(store)?;
    pending.check_mirrors(store, &mut cache)?;
    let chain = collect_unmirrored_first_parent_ancestry(root, &head, &cache, oldest.as_deref())?;
    let count = reserve(store, &mut pending, &cache, &chain, rows)?;
    let (_, created) = sync_range(
        store, root, &chain, "git-hook", version, &mut cache, &pending,
    )?;
    let tip = *cache
        .get(&head)
        .ok_or_else(|| MorphError::Other("missing Git HEAD mirror".into()))?;

    // Check the actual parent links before moving a ref or consuming a
    // receipt. An orphan left by a previous failed attempt may be reusable.
    let mut links = Vec::with_capacity(rows.len());
    let mut cursor = Some(tip);
    for row in rows.iter().rev() {
        let hash = cursor
            .ok_or_else(|| MorphError::Other(format!("missing mirror of {}", row.git_sha)))?;
        let commit = check_mirror(store, hash, row)?;
        links.push(json!({"git_sha":row.git_sha,"hash":hash,"sessions":row.sessions}));
        cursor = commit
            .parents
            .first()
            .map(|s| Hash::from_hex(s))
            .transpose()?;
    }
    links.reverse();
    if git_head_sha(root)?.as_ref() != Some(&head) || current_git_branch(root)? != branch {
        return Err(MorphError::Other(
            "Git HEAD changed during sync. Check the reserved sessions before retrying".into(),
        ));
    }
    point_head_at_mirror(store, root, &tip)?;
    pending.published(store, tip)?;
    let outcome = SyncOutcome {
        git_sha: Some(head),
        new_commit: (created > 0).then_some(tip),
        already_synced: created == 0,
        created,
        sessions_attached: count,
    };
    Ok((outcome, links))
}

/// Only pass Git its own resolved hashes. Ambiguous names, unrelated commits,
/// reordered bindings and a moved tip must all fail before reservation.
fn check_order(root: &Path, head: &str, oldest: Option<&str>, rows: &[Binding]) -> Result<()> {
    let Some(last) = rows.last() else {
        return Err(MorphError::Other("expected at least one binding".into()));
    };
    if last.git_sha != head {
        return Err(MorphError::Other(format!(
            "last binding must name Git HEAD {head}"
        )));
    }
    for pair in rows.windows(2).rev() {
        let newer = &pair[1].git_sha;
        if Some(newer.as_str()) == oldest
            || git_parents(root, newer)?.first() != Some(&pair[0].git_sha)
        {
            return Err(MorphError::Other(format!(
                "bindings must be consecutive Git commits in first-parent order ending at HEAD. Check the parent of {newer}"
            )));
        }
    }
    Ok(())
}

fn reserve(
    store: &dyn Store,
    pending: &mut Pending,
    cache: &HashMap<String, Hash>,
    chain: &[String],
    rows: &[Binding],
) -> Result<usize> {
    let fresh: HashSet<_> = chain.iter().collect();
    let mut seen = HashSet::new();
    let mut additions = BTreeMap::new();
    let mut selected = Vec::new();
    let mut recovering = 0;
    for row in rows {
        for run in &row.sessions {
            if !seen.insert(*run) {
                return Err(MorphError::Other(format!(
                    "repeated session {run} in bindings"
                )));
            }
        }
        let sha = &row.git_sha;
        let reserved = pending.reserved(sha);
        if reserved.is_some_and(|ids| ids != row.sessions) {
            return Err(MorphError::Other(format!(
                "different sessions reserved for {sha}"
            )));
        }
        if reserved.is_some() {
            recovering += row.sessions.len();
        }
        if let Some(&hash) = cache.get(sha) {
            check_mirror(store, hash, row)?;
        } else if !fresh.contains(sha) {
            return Err(MorphError::Other(format!(
                "Git commit {sha} is outside the unmirrored span"
            )));
        } else if reserved.is_none() && !row.sessions.is_empty() {
            selected.extend_from_slice(&row.sessions);
            additions.insert(sha.clone(), row.sessions.clone());
            continue;
        }
        // Both published and interrupted deliveries need intact evidence.
        for run in &row.sessions {
            crate::commit::verified_run(store, run)?;
        }
    }
    pending.select(store, Some(&selected))?;
    pending.reserve_all(additions)?;
    Ok(selected.len() + recovering)
}

fn check_mirror(store: &dyn Store, hash: Hash, row: &Binding) -> Result<crate::objects::Commit> {
    let MorphObject::Commit(c) = store.get_verified(&hash)? else {
        return Err(MorphError::Other(format!("expected commit {hash}")));
    };
    let requested = session_evidence(store, &row.sessions);
    if c.git_origin_sha.as_ref() != Some(&row.git_sha)
        || requested.sessions != row.sessions.len()
        || c.evidence_refs != mirror_evidence(store, &c.parents, Some(&requested))?
    {
        return Err(MorphError::Other(format!(
            "Git commit {} already has a different mirror or unavailable evidence",
            row.git_sha
        )));
    }
    Ok(c)
}
