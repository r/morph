//! Shared Git-backed commit path for the CLI and opt-in MCP clients.
//! Keep operator messages and automatic test execution in the front end.
use super::{
    path_spellings, remember_mirror, run_git_commit_with_morph_internal, sync_and_publish, SyncOpts,
};
use crate::capture::{flush_open_sessions, Pending};
use crate::commit::{self, CommitProvenance};
use crate::measurement::{self, Spec, Values};
use crate::objects::{Commit, EvalContract, Run};
use crate::policy::CertificationResult;
use crate::prompt::validate_pipeline;
use crate::{Hash, MorphError, MorphObject, Store};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::Command;

type Result<T> = std::result::Result<T, MorphError>;

pub struct Options<'a> {
    pub origin: &'a str,
    pub version: &'a str,
    pub message: &'a str,
    pub author: Option<&'a str>,
    pub pipeline: Option<Hash>,
    pub suite: Option<Hash>,
    pub metrics: Option<Values>,
    pub measurement: Option<&'a Spec>,
    pub run: Option<Hash>,
    pub sessions: Option<&'a [Hash]>,
    pub new_cases: Option<&'a str>,
    pub stage_all: bool,
    pub allow_empty_metrics: bool,
}

#[derive(Serialize)]
pub struct Receipt {
    pub hash: Hash,
    pub git_origin_sha: String,
    pub morph_origin: String,
    pub message: String,
    pub sessions: Vec<Hash>,
    pub pipeline: Hash,
    pub certification: Option<CertificationResult>,
    #[serde(skip)]
    pub run: Option<(Hash, Values)>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

fn require_git(root: &Path) -> Result<()> {
    if !super::is_git_working_tree(root) {
        return Err(MorphError::Other("a Git working tree is required".into()));
    }
    Ok(())
}

// A literal ".morph/" prefix makes git add fail when it is already
// ignored. The bracket expression matches only the root store, and
// avoids requesting that ignored directory as an explicit path.
pub(crate) const EXCLUDE_STORE: &str = ":(top,exclude,glob)[.]morph/**";

/// Only stage the literal paths requested by the caller. Keep the private
/// Morph store out of the index even in repos initialized by MCP.
pub fn stage(root: &Path, paths: &[PathBuf]) -> Result<()> {
    require_git(root)?;
    if paths.is_empty() {
        return Err(MorphError::Other(
            "provide at least one path to stage".into(),
        ));
    }
    super::ensure_morph_in_git_info_exclude(root)?;
    let mut cmd = Command::new("git");
    cmd.current_dir(root).args(["add", "--"]);
    for path in paths {
        let relative = path.strip_prefix(root).unwrap_or(path).as_os_str();
        if root.join(path).starts_with(root.join(".morph")) {
            return Err(MorphError::Other(
                "cannot stage the private .morph store in Git".into(),
            ));
        }
        let mut spec = std::ffi::OsString::from(":(literal)");
        if relative.is_empty() && path == root {
            spec.push(".");
        } else if relative.is_empty() || Path::new(relative).is_absolute() {
            return Err(MorphError::Other(
                "expected a path in the Git worktree".into(),
            ));
        } else {
            spec.push(relative);
        }
        cmd.arg(spec);
    }
    let output = cmd.arg(EXCLUDE_STORE).output()?;
    if !output.status.success() {
        return Err(MorphError::Other(format!(
            "git add failed. {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

// Ignore rules are insufficient for tracked paths, forced additions, or a
// project .gitignore with a negation. Allow deletions of leaked files.
fn check_private_index(root: &Path) -> Result<()> {
    let output = Command::new("git")
        .current_dir(root)
        .args([
            "diff",
            "--cached",
            "--quiet",
            "--no-renames",
            "--diff-filter=ACMT",
            "--",
            ".morph",
        ])
        .output()?;
    match output.status.code() {
        Some(0) => Ok(()),
        Some(1) => Err(MorphError::Other(
            "private .morph files are staged in Git. Unstage them before committing".into(),
        )),
        _ => Err(MorphError::Other(format!(
            "cannot check the Git index. {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))),
    }
}

fn git_author(author: String) -> String {
    if author.contains('<') && author.contains('>') {
        return author;
    }
    let mut slug: String = author
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .collect();
    if slug.is_empty() {
        slug.push_str("user");
    }
    format!("{author} <{slug}@morph.local>")
}

fn read_run(store: &dyn Store, id: Hash) -> Result<(Hash, Run, CommitProvenance)> {
    let run = match store.get(&id) {
        Ok(MorphObject::Run(run)) => run,
        Ok(_) => {
            return Err(MorphError::Other(format!(
                "--from-run target {id} is not a Run object"
            )))
        }
        Err(MorphError::NotFound(_)) => {
            return Err(MorphError::Other(format!(
                "--from-run target {id} not found"
            )))
        }
        Err(e) => return Err(e),
    };
    Ok((id, run, commit::resolve_provenance_from_run(store, &id)?))
}

impl Options<'_> {
    /// Preflight the supplied evidence before invoking Git. Keep the pending
    /// reservation until both the Git ID and the final enriched Morph ID exist.
    pub fn publish(self, store: &dyn Store, root: &Path) -> Result<Receipt> {
        require_git(root)?;
        let dir = root.join(".morph");
        let policy = crate::read_policy(&dir)?;
        if let Some(id) = self.pipeline {
            validate_pipeline(store, id)?;
        }
        let run = self.run.map(|h| read_run(store, h)).transpose()?;
        let scored_run = self.run.filter(|_| self.metrics.is_none());
        let metrics = self
            .metrics
            .or_else(|| run.as_ref().map(|(_, r, _)| r.metrics.clone()))
            .unwrap_or_default();
        let missing = crate::missing_required_metrics(&policy, &metrics);
        if !self.allow_empty_metrics && !missing.is_empty() {
            return Err(MorphError::Other(format!(
                "policy requires metrics that are missing: [{}]. Pass --metrics with these keys, run `morph eval record`, or override with --allow-empty-metrics.",
                missing.join(", ")
            )));
        }
        let suite = match self.suite {
            Some(h) => Some(h),
            None => policy
                .default_eval_suite
                .as_deref()
                .map(|s| crate::resolve_revision(store, s))
                .transpose()?,
        };
        if let Some(h) = suite {
            if !matches!(store.get(&h)?, MorphObject::EvalSuite(_)) {
                return Err(MorphError::Other(
                    "--eval-suite must identify an evaluation suite".into(),
                ));
            }
        }
        let evidence = measurement::for_commit(
            store,
            &metrics,
            self.measurement,
            suite.as_ref(),
            scored_run,
        )?;
        let author = crate::resolve_author_for_repo(&dir, self.author)?;
        let author = (!author.is_empty()).then(|| git_author(author));
        let mut pending = Pending::open(store, &dir)?;
        if self.sessions.is_none() {
            flush_open_sessions(store, &dir, &path_spellings(root), Some(self.version));
        }
        let mut selected = pending.select(store, self.sessions)?;
        if let Some(h) = self.run {
            pending.include_run(&mut selected, h)?;
        }
        check_private_index(root)?;
        if self.stage_all
            && !Command::new("git")
                .current_dir(root)
                .args(["add", "-A", "--", ".", EXCLUDE_STORE])
                .status()?
                .success()
        {
            return Err(MorphError::Other("git add failed. No commit made".into()));
        }
        // Allow an empty tree diff. A changed prompt or a fresh observation
        // can be valuable even when the resulting code stays the same.
        let sha = run_git_commit_with_morph_internal(root, self.message, true, author.as_deref())?;
        pending.reserve(&sha, &selected)?;
        let opts = SyncOpts {
            origin: self.origin,
            morph_version: Some(self.version),
            attach_pending_sessions: true,
        };
        let outcome = sync_and_publish(
            store,
            root,
            &opts,
            &mut pending,
            Some(&selected),
            Some(&sha),
            |mirror| {
                let MorphObject::Commit(mut c) = store.get(&mirror)? else {
                    return Err(MorphError::Other(format!("{mirror} is not a commit")));
                };
                if let Some(pipeline) = self.pipeline {
                    c.pipeline = pipeline.to_string();
                }
                if let Some((h, _, p)) = &run {
                    attach_run(store, &mut c, *h, p, self.pipeline.is_some())?;
                }
                let comparison = c
                    .eval_contract
                    .evidence
                    .as_ref()
                    .and_then(|e| e.comparison.as_ref());
                let evidence = match (evidence, comparison) {
                    (Some(e), Some(comp)) => Some(Box::new(e.against(Some(comp)))),
                    (None, Some(_)) => c.eval_contract.evidence,
                    (other, None) => other,
                };
                c.eval_contract = EvalContract {
                    suite: suite
                        .map(|s| s.to_string())
                        .unwrap_or(c.eval_contract.suite),
                    observed_metrics: metrics.clone(),
                    evidence,
                };
                let hash = store.put(&MorphObject::Commit(c))?;
                if hash != mirror {
                    remember_mirror(store, &sha, &hash)?;
                }
                Ok(hash)
            },
        )?;
        let hash = outcome.new_commit.ok_or_else(|| {
            MorphError::Other(format!(
                "Git commit {sha} did not produce a new Morph commit"
            ))
        })?;
        let MorphObject::Commit(c) = store.get(&hash)? else {
            return Err(MorphError::Other("expected a commit".into()));
        };
        let certification = if metrics.is_empty() {
            None
        } else {
            Some(crate::policy::certify_inline(store, &dir, &hash)?)
        };
        let cases = match self.new_cases {
            Some(arg) => crate::parse_introduces_cases_arg(arg),
            None => {
                let parent = c.parents.first().and_then(|h| Hash::from_hex(h).ok());
                crate::auto_detect_introduces_cases(store, parent.as_ref(), &c.eval_contract.suite)
                    .unwrap_or_default()
            }
        };
        if let Some(ann) =
            crate::build_introduces_cases_annotation(&hash, &cases, crate::current_branch(store)?)
        {
            store.put(&ann)?;
        }
        Ok(Receipt {
            hash,
            git_origin_sha: sha,
            morph_origin: self.origin.into(),
            message: self.message.into(),
            sessions: selected,
            pipeline: Hash::from_hex(&c.pipeline)?,
            certification,
            run: run.map(|(h, r, _)| (h, r.metrics)),
            warnings: Vec::new(),
        })
    }
}

// A historical run may not have been queued. Preserve the queue order,
// adding its source once, and never replace an editable named snapshot.
fn attach_run(
    store: &dyn Store,
    c: &mut Commit,
    h: Hash,
    p: &CommitProvenance,
    explicit: bool,
) -> Result<()> {
    if !explicit
        && !c
            .evidence_refs
            .iter()
            .flatten()
            .any(|s| s == &h.to_string())
        && crate::named::from_commit(store, c)?.is_none()
    {
        let extra = crate::capture::session_evidence(store, &[h]);
        if !extra.prompts.is_empty() {
            let mut prompts = match store.get(&Hash::from_hex(&c.pipeline)?)? {
                MorphObject::Pipeline(p) => p.prompts,
                _ => vec![],
            };
            prompts.extend(extra.prompts);
            c.pipeline = store
                .put(&MorphObject::Pipeline(crate::extract::source_pipeline(
                    prompts,
                )))?
                .to_string();
        }
    }
    let refs = c.evidence_refs.get_or_insert_with(Vec::new);
    for id in &p.evidence_refs {
        if !refs.contains(id) {
            refs.push(id.clone());
        }
    }
    c.env_constraints = Some(p.env_constraints.clone());
    let contributors = c.contributors.get_or_insert_with(Vec::new);
    for contributor in &p.contributors {
        if let Some(existing) = contributors.iter_mut().find(|e| e.id == contributor.id) {
            existing.role = contributor.role.clone();
        } else {
            contributors.push(contributor.clone());
        }
    }
    c.contributors = commit::fold_human_author_into_contributors(c.contributors.take(), &c.author);
    if let Some(tree) = &c.tree {
        let files = crate::flatten_tree(store, &Hash::from_hex(tree)?)?;
        let parent = commit::load_parent_tree(store, c.parents.first().map(String::as_str))?;
        let edits = commit::compute_human_edits(store, &h, &files, parent.as_ref())?;
        c.human_edits = (!edits.is_empty()).then_some(edits);
    }
    Ok(())
}
