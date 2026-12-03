//! Garbage collection: remove unreachable objects from the store.
//!
//! Builds a reachability set from refs, recorded evidence and work in
//! progress, then deletes every object outside it. See [`gc`].

use crate::hash::Hash;
use crate::store::{FsStore, MorphError, ObjectType, Store};
use crate::sync::{collect_reachable_objects, list_refs};
use std::collections::HashSet;
use std::path::Path;

/// Summary returned after a GC pass.
#[derive(Debug)]
pub struct GcResult {
    pub objects_before: usize,
    pub objects_after: usize,
    pub objects_removed: usize,
    pub bytes_freed: u64,
}

/// Run garbage collection on a Morph repository.
///
/// Deletes every object that nothing can reach, along with its
/// type-index entries. An object is reachable from:
///
/// - any ref (branches, tags, remote-tracking refs);
/// - recorded evidence: every Run, Trace, trace rollup, annotation,
///   tombstone, eval suite and prompt. Sessions are recorded before a
///   commit refers to them, and many never get a commit. They are the
///   record Morph exists to keep, so only `morph forget` removes them;
/// - work in progress: blobs named by the staging index or a stash.
///
/// What is left to collect is orphaned snapshot data: commits, trees,
/// file blobs, pipelines and artifacts that no ref leads to.
pub fn gc(store: &FsStore, morph_dir: &Path) -> Result<GcResult, MorphError> {
    let reachable = collect_all_reachable(store, morph_dir)?;

    let all_hashes = store.all_object_hashes()?;
    let objects_before = all_hashes.len();
    let mut objects_removed = 0usize;
    let mut bytes_freed = 0u64;

    for hash in &all_hashes {
        if reachable.contains(hash) {
            continue;
        }
        let size = std::fs::metadata(store.object_path(hash))
            .map(|m| m.len())
            .unwrap_or(0);
        if store.delete_object(hash)? {
            store.delete_from_type_indexes(hash)?;
            bytes_freed += size;
            objects_removed += 1;
        }
    }

    // Clean up empty fan-out prefix directories.
    let objects_dir = store.objects_dir();
    if objects_dir.is_dir() {
        for entry in std::fs::read_dir(&objects_dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                let sub = entry.path();
                if std::fs::read_dir(&sub)?.next().is_none() {
                    let _ = std::fs::remove_dir(&sub);
                }
            }
        }
    }

    Ok(GcResult {
        objects_before,
        objects_after: objects_before - objects_removed,
        objects_removed,
        bytes_freed,
    })
}

/// Object types that are evidence in their own right: kept whether or
/// not a ref reaches them.
const EVIDENCE_TYPES: &[ObjectType] = &[
    ObjectType::Run,
    ObjectType::Trace,
    ObjectType::TraceRollup,
    ObjectType::Annotation,
    ObjectType::Tombstone,
    ObjectType::EvalSuite,
];

/// Every hash gc must keep: the roots listed on [`gc`] and everything
/// they lead to.
fn collect_all_reachable(store: &FsStore, morph_dir: &Path) -> Result<HashSet<Hash>, MorphError> {
    let mut roots: Vec<Hash> = list_refs(store)?.into_iter().map(|(_, tip)| tip).collect();
    for object_type in EVIDENCE_TYPES {
        roots.extend(store.list(*object_type)?);
    }
    roots.extend(store.list_prompt_blobs()?);

    let mut staged = vec![crate::index::read_index(morph_dir)?];
    staged.extend(
        crate::stash::stash_list(morph_dir)?
            .into_iter()
            .map(|s| s.index),
    );
    for index in &staged {
        let unmerged = index.unmerged_entries.values().flat_map(|u| {
            [&u.base_blob, &u.ours_blob, &u.theirs_blob]
                .into_iter()
                .flatten()
        });
        roots.extend(
            index
                .entries
                .values()
                .chain(unmerged)
                .filter_map(|hex| Hash::from_hex(hex).ok()),
        );
    }

    let mut reachable = HashSet::new();
    for root in roots {
        if reachable.contains(&root) || !store.has(&root)? {
            continue;
        }
        reachable.extend(collect_reachable_objects(store, &root, &|_| Ok(false))?);
    }
    Ok(reachable)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::*;
    use crate::repo::init_repo;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    /// A repository as `morph gc` opens it: by store version, the same
    /// way every other command does.
    fn setup_repo() -> (tempfile::TempDir, FsStore) {
        let dir = tempfile::tempdir().unwrap();
        let _ = init_repo(dir.path()).unwrap();
        let morph_dir = dir.path().join(".morph");
        let store = FsStore::from_store_version(&morph_dir).unwrap();
        (dir, store)
    }

    fn make_commit(store: &FsStore, root: &std::path::Path, msg: &str) -> Hash {
        std::fs::write(root.join(format!("{}.txt", msg.replace(' ', "_"))), msg).unwrap();
        crate::add_paths(store, root, &[PathBuf::from(".")]).unwrap();
        crate::create_tree_commit(
            store,
            root,
            None,
            None,
            BTreeMap::new(),
            msg.to_string(),
            None,
            Some("0.3"),
        )
        .unwrap()
    }

    fn orphan_blob(store: &FsStore, tag: &str) -> Hash {
        store
            .put(&MorphObject::Blob(Blob {
                kind: "orphan".into(),
                content: serde_json::json!({ "garbage": tag }),
            }))
            .unwrap()
    }

    /// A recorded session no commit refers to yet.
    fn unattached_session(store: &FsStore) -> (Hash, Hash) {
        let trace = store
            .put(&MorphObject::Trace(Trace {
                events: vec![TraceEvent {
                    id: "evt_0".into(),
                    seq: 0,
                    ts: "2026-01-01T00:00:00Z".into(),
                    kind: "user".into(),
                    payload: BTreeMap::from([("text".to_string(), serde_json::json!("hi"))]),
                }],
            }))
            .unwrap();
        let pipeline = store.put(&crate::identity::identity_pipeline()).unwrap();
        let run = store
            .put(&MorphObject::Run(Run {
                pipeline: pipeline.to_string(),
                commit: None,
                environment: RunEnvironment {
                    model: "test".into(),
                    version: "1".into(),
                    parameters: BTreeMap::new(),
                    toolchain: BTreeMap::new(),
                },
                input_state_hash: "0".repeat(64),
                output_artifacts: vec![],
                metrics: BTreeMap::new(),
                trace: trace.to_string(),
                agent: AgentInfo {
                    id: "a".into(),
                    version: "1".into(),
                    policy: None,
                    instance_id: None,
                },
                contributors: None,
                morph_version: None,
            }))
            .unwrap();
        (run, trace)
    }

    #[test]
    fn the_gc_store_reads_what_every_other_command_wrote() {
        // `from_store_version` once mapped the latest version to the
        // legacy layout: gc then saw an empty store and hid every
        // recorded session.
        let dir = tempfile::tempdir().unwrap();
        let writer = init_repo(dir.path()).unwrap();
        let morph_dir = dir.path().join(".morph");
        let commit = make_commit(&writer, dir.path(), "keep");
        let (run, _trace) = unattached_session(&writer);

        let gc_store = FsStore::from_store_version(&morph_dir).unwrap();
        assert!(gc_store.has(&commit).unwrap());
        gc(&gc_store, &morph_dir).unwrap();

        let reader = crate::open_store(&morph_dir).unwrap();
        assert!(reader.has(&commit).unwrap());
        assert_eq!(reader.list(ObjectType::Run).unwrap(), vec![run]);
    }

    #[test]
    fn gc_removes_unreachable_objects() {
        let (dir, store) = setup_repo();
        let root = dir.path();
        let morph_dir = root.join(".morph");

        make_commit(&store, root, "keep");
        let orphan_hash = orphan_blob(&store, "x");
        assert!(store.has(&orphan_hash).unwrap());

        let result = gc(&store, &morph_dir).unwrap();

        assert_eq!(result.objects_removed, 1);
        assert!(
            !store.has(&orphan_hash).unwrap(),
            "orphan should be deleted"
        );
        assert!(
            !store.list(ObjectType::Blob).unwrap().contains(&orphan_hash),
            "its type-index entry goes with it"
        );
    }

    #[test]
    fn gc_preserves_reachable_objects() {
        let (dir, store) = setup_repo();
        let root = dir.path();
        let morph_dir = root.join(".morph");

        let commit_hash = make_commit(&store, root, "keep-this");

        let before = store.all_object_hashes().unwrap().len();
        let result = gc(&store, &morph_dir).unwrap();
        assert_eq!(result.objects_removed, 0, "no objects should be removed");
        assert_eq!(result.objects_before, before);
        assert!(store.has(&commit_hash).unwrap());
    }

    #[test]
    fn gc_keeps_recorded_sessions_that_no_commit_refers_to() {
        let (dir, store) = setup_repo();
        let morph_dir = dir.path().join(".morph");
        make_commit(&store, dir.path(), "anchor");
        let (run, trace) = unattached_session(&store);
        let orphan = orphan_blob(&store, "y");

        let result = gc(&store, &morph_dir).unwrap();

        assert_eq!(result.objects_removed, 1, "only the orphan blob goes");
        assert!(!store.has(&orphan).unwrap());
        assert!(store.has(&run).unwrap());
        assert!(store.has(&trace).unwrap());
        assert_eq!(store.list(ObjectType::Run).unwrap(), vec![run]);
        assert_eq!(store.list(ObjectType::Trace).unwrap(), vec![trace]);
    }

    #[test]
    fn gc_keeps_annotations_and_staged_or_stashed_blobs() {
        let (dir, store) = setup_repo();
        let root = dir.path();
        let morph_dir = root.join(".morph");
        let commit = make_commit(&store, root, "anchor");
        let annotation =
            crate::create_annotation(&commit, None, "note".into(), BTreeMap::new(), None);
        let annotation = store.put(&annotation).unwrap();

        // Staged, not committed.
        std::fs::write(root.join("staged.txt"), "staged").unwrap();
        crate::add_paths(&store, root, &[PathBuf::from("staged.txt")]).unwrap();
        let staged = crate::read_index(&morph_dir).unwrap().entries["staged.txt"].clone();
        let staged = Hash::from_hex(&staged).unwrap();
        // Stashed: the index is cleared, the stash file holds the hash.
        crate::stash_save(&morph_dir, None).unwrap();

        gc(&store, &morph_dir).unwrap();

        assert!(store.has(&annotation).unwrap());
        assert!(
            store.has(&staged).unwrap(),
            "a stashed blob must survive gc"
        );
    }
}
