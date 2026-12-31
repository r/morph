//! The queue is an append-only list between acknowledgments. A reservation
//! binds runs to a Git SHA before the first mirror write. A crashed mirror
//! leaves both the queue and that association intact. Readers see either the
//! old or new list. Writers can still append while we snapshot a large tree.
use super::{atomic_json, lock_file, lock_journal, pending_path, read_pending_sessions};
use crate::{Hash, MorphError, MorphObject, Store};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};

const BINDINGS: &str = "PENDING_BINDINGS.json";
type Bindings = BTreeMap<String, Vec<Hash>>;

fn bindings(dir: &Path) -> Result<Bindings, MorphError> {
    match std::fs::read(dir.join(BINDINGS)) {
        Ok(data) => serde_json::from_slice(&data)
            .map_err(|e| MorphError::Serialization(format!("invalid session reservations: {e}"))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Bindings::new()),
        Err(e) => Err(e.into()),
    }
}

pub(super) fn write_pending(dir: &Path, runs: &[Hash]) -> Result<(), MorphError> {
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    for h in runs {
        writeln!(tmp, "{h}")?;
    }
    tmp.as_file().sync_data()?;
    tmp.persist(pending_path(dir))
        .map_err(|e| MorphError::Io(e.error))?;
    Ok(())
}

/// Serialize worktree commits, not recorders. Take the short journal lock
/// only to snapshot or publish, never while waiting for a producer lock.
pub struct Pending {
    dir: PathBuf,
    _guard: std::fs::File,
    by_target: Bindings,
}

impl Pending {
    pub fn open(store: &dyn Store, dir: &Path) -> Result<Self, MorphError> {
        let guard = lock_file(&dir.join("PENDING_COMMIT.lock"))?;
        let mut pending = Self {
            dir: dir.to_owned(),
            _guard: guard,
            by_target: bindings(dir)?,
        };
        if !pending.by_target.is_empty() {
            // An interrupted acknowledgment may have already updated the ref
            // or the queue. Only live mirrors count as publication.
            let tips = live_tips(store)?;
            pending.acknowledge(store, tips, true)?;
        }
        Ok(pending)
    }

    /// None means all available runs in queue order, an empty slice means
    /// none. Explicit selection keeps the caller's order and fails closed.
    pub fn select(
        &self,
        store: &dyn Store,
        requested: Option<&[Hash]>,
    ) -> Result<Vec<Hash>, MorphError> {
        let mut available = {
            let _lock = lock_journal(&self.dir)?;
            read_pending_sessions(&self.dir)?
        };
        let bound: HashSet<_> = self.by_target.values().flatten().copied().collect();
        available.retain(|run| !bound.contains(run));
        if let Some(selection) = requested {
            let mut seen = HashSet::new();
            for h in selection {
                if !seen.insert(h) || !available.contains(h) {
                    return Err(MorphError::Other(format!("session {h} is repeated, reserved or not pending. Check morph session status {h}")));
                }
                crate::commit::verified_run(store, h)?;
            }
            return Ok(selection.to_vec());
        }
        // A retired or unreadable run must not prevent committing other
        // sessions, and a transient read failure is not an acknowledgment.
        available.retain(|h| crate::commit::verified_run(store, h).is_ok());
        Ok(available)
    }

    /// Explicit run-backed evidence consumes a pending delivery exactly
    /// once, even if automatic selection was disabled. Historical imports
    /// do not enter the queue.
    pub fn include_run(&self, selected: &mut Vec<Hash>, run: Hash) -> Result<(), MorphError> {
        if self.by_target.values().any(|bound| bound.contains(&run)) {
            return Err(MorphError::Other(format!(
                "session {run} is reserved for an earlier commit"
            )));
        }
        let _guard = lock_journal(&self.dir)?;
        if !selected.contains(&run) && read_pending_sessions(&self.dir)?.contains(&run) {
            selected.push(run);
        }
        Ok(())
    }

    /// Reserve the selected pending runs before publishing a mirror.
    pub fn reserve(&mut self, target: &str, runs: &[Hash]) -> Result<(), MorphError> {
        if runs.is_empty() {
            return Ok(());
        }
        self.reserve_all(Bindings::from([(target.to_owned(), runs.to_vec())]))
    }

    /// Validate a whole set before replacing the journal. Recovery sees
    /// every destination or none of them, even on a failed disk write.
    pub(crate) fn reserve_all(&mut self, additions: Bindings) -> Result<(), MorphError> {
        if additions.is_empty() {
            return Ok(());
        }
        if let Some(sha) = additions
            .keys()
            .find(|key| self.by_target.contains_key(*key))
        {
            return Err(MorphError::Other(format!(
                "sessions already reserved for {sha}"
            )));
        }
        let mut next = self.by_target.clone();
        next.extend(additions);
        atomic_json(&self.dir.join(BINDINGS), &next)?;
        self.by_target = next;
        Ok(())
    }

    pub(crate) fn reserved(&self, target: &str) -> Option<&[Hash]> {
        self.by_target.get(target).map(Vec::as_slice)
    }

    /// An unpublished intermediary or a different branch can have the
    /// same Git ID. A catch-up walk must reach a reserved parent even
    /// if such an object was found by the store-wide mirror index.
    pub(crate) fn check_mirrors(
        &self,
        store: &dyn Store,
        cache: &mut std::collections::HashMap<String, Hash>,
    ) -> Result<(), MorphError> {
        for (target, runs) in &self.by_target {
            if let Some(h) = cache.get(target) {
                let MorphObject::Commit(commit) = store.get(h)? else {
                    return Err(MorphError::Other(format!("expected commit {h}")));
                };
                let refs = commit.evidence_refs.unwrap_or_default();
                if runs.iter().any(|r| !refs.contains(&r.to_string())) {
                    cache.remove(target);
                }
            }
        }
        Ok(())
    }

    /// The caller has successfully updated the ref to this tip. A retry
    /// also finds reservations from older commits in a catch-up sync.
    pub(crate) fn published(&mut self, store: &dyn Store, tip: Hash) -> Result<(), MorphError> {
        if !self.by_target.is_empty() {
            self.acknowledge(store, vec![tip], false)?;
        }
        Ok(())
    }

    fn acknowledge(
        &mut self,
        store: &dyn Store,
        mut frontier: Vec<Hash>,
        recovery: bool,
    ) -> Result<(), MorphError> {
        let mut seen = HashSet::new();
        let mut done = HashSet::new();
        while let Some(h) = frontier.pop() {
            if self.by_target.is_empty() {
                break;
            }
            if !seen.insert(h) {
                continue;
            }
            let MorphObject::Commit(c) = store.get(&h)? else {
                continue;
            };
            let target = c.git_origin_sha.unwrap_or_else(|| format!("morph:{h}"));
            if let Some(runs) = self.by_target.get_mut(&target) {
                let refs: HashSet<_> = c.evidence_refs.iter().flatten().collect();
                runs.retain(|r| {
                    if refs.contains(&r.to_string()) {
                        done.insert(*r);
                        false
                    } else {
                        true
                    }
                });
                if runs.is_empty() {
                    self.by_target.remove(&target);
                }
            }
            frontier.extend(c.parents.iter().filter_map(|s| Hash::from_hex(s).ok()));
        }
        let _lock = lock_journal(&self.dir)?;
        let mut pending = read_pending_sessions(&self.dir)?;
        let before = pending.len();
        pending.retain(|r| !done.contains(r));
        if pending.len() != before {
            write_pending(&self.dir, &pending)?;
        }
        // A standalone object which never acquired a ref has no Git commit
        // waiting for a mirror. Release it for a fresh standalone commit.
        self.by_target.retain(|target, runs| {
            runs.retain(|r| pending.contains(r));
            !runs.is_empty() && !(recovery && target.starts_with("morph:"))
        });
        atomic_json(&self.dir.join(BINDINGS), &self.by_target)
    }
}

fn live_tips(store: &dyn Store) -> Result<Vec<Hash>, MorphError> {
    let mut tips = store
        .list_branches()?
        .into_iter()
        .map(|(_, h)| h)
        .collect::<Vec<_>>();
    tips.extend(crate::resolve_head(store)?);
    Ok(tips)
}

/// Look up receipts against published commits, not a Run's base commit
/// or intermediate immutable objects left by reference-mode enrichment.
pub fn session_status(
    store: &dyn Store,
    dir: &Path,
    run: Option<Hash>,
) -> Result<Value, MorphError> {
    let (queue, reservations) = {
        let _lock = lock_journal(dir)?;
        (read_pending_sessions(dir)?, bindings(dir)?)
    };
    let target = |h: &Hash| {
        reservations
            .iter()
            .find(|(_, runs)| runs.contains(h))
            .map(|(s, _)| s.as_str())
    };
    if let Some(h) = run {
        let mut result = crate::record::session_receipt(store, h, queue.contains(&h))?;
        result["reserved_for"] = json!(target(&h));
        let mut commits = vec![];
        let mut frontier = live_tips(store)?;
        let mut seen = HashSet::new();
        let id = h.to_string();
        while let Some(hash) = frontier.pop() {
            if !seen.insert(hash) {
                continue;
            }
            let MorphObject::Commit(c) = store.get(&hash)? else {
                continue;
            };
            if c.evidence_refs.is_some_and(|refs| refs.contains(&id)) {
                commits.push(json!({"hash":hash,"git_sha":c.git_origin_sha}));
            }
            frontier.extend(c.parents.iter().filter_map(|s| Hash::from_hex(s).ok()));
        }
        result["commits"] = Value::Array(commits);
        return Ok(result);
    }
    let mut pending = vec![];
    for h in queue {
        let mut entry = match crate::record::session_receipt(store, h, true) {
            Ok(v) => v,
            Err(MorphError::Forgotten { .. } | MorphError::NotFound(_)) => {
                json!({"run":h,"queued":true,"unavailable":true})
            }
            Err(e) => return Err(e),
        };
        entry["reserved_for"] = json!(target(&h));
        pending.push(entry);
    }
    Ok(json!({"pending":pending}))
}
