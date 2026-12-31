//! Merge planning, dominance explanation, and merge execution (Phase 4).
//!
//! Provides a first-class merge workflow:
//! - `MergePlan`: pre-merge inspection state (both parents, union suite, reference bar)
//! - `prepare_merge`: computes the merge plan from both parents
//! - `execute_merge`: creates the merge commit using the plan with detailed failure reporting
//! - `DominanceResult` / `DominanceViolation`: per-metric dominance failure explanations

use crate::commit::{current_branch, resolve_head};
use crate::measurement::{Comparison, Evidence, Source, Spec};
use crate::objects::{
    ActorRef, AttributionEntry, Commit, EvalContract, EvalSuite, MorphObject, PipelineNode,
};
use crate::policy::read_policy;
use crate::store::{MorphError, ObjectType, Store};
use crate::time::now_rfc3339_utc;
use crate::Hash;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::path::Path;

/// Default reason text used when the user did not supply one via
/// `--retire-reason`. Kept short so the synthesized review node still
/// reads cleanly in `morph pipeline show`.
const DEFAULT_RETIRE_REASON: &str = "metric retirement requested at merge time";

/// Ensure the pipeline at `pipeline_hash` carries a `review` node when
/// `retired_metrics` is non-empty (paper §4.3 attribution requirement).
///
/// The user-supplied pipeline is used unchanged when:
/// - no metrics are being retired, or
/// - the pipeline already contains at least one `review` node, or
/// - the hash does not point to a [`MorphObject::Pipeline`] (legacy or
///   mismatched callers — we don't synthesize blindly).
///
/// Otherwise we append a deterministic review node (`id` derived from
/// the retirement context so identical retirements collapse to the same
/// id but different retirements don't collide), record the merge author
/// and `morph_instance` in `attribution`, store the new pipeline, and
/// return its hash. This keeps backward compatibility with pipelines
/// whose authors already hand-wrote a review node and surfaces a
/// machine-readable retirement record for everyone else.
pub fn ensure_review_node_for_retirement(
    store: &dyn Store,
    pipeline_hash: &Hash,
    retired_metrics: &[String],
    retire_reason: Option<&str>,
    author: &str,
    morph_instance: Option<&str>,
) -> Result<Hash, MorphError> {
    if retired_metrics.is_empty() {
        return Ok(*pipeline_hash);
    }
    let mut pipeline = match store.get(pipeline_hash) {
        Ok(MorphObject::Pipeline(p)) => p,
        // Either a non-pipeline object (legacy callers occasionally
        // pass a blob hash) or a missing object — either way, leave
        // the merge alone rather than failing on an opaque hash.
        _ => return Ok(*pipeline_hash),
    };
    if pipeline.graph.nodes.iter().any(|n| n.kind == "review") {
        return Ok(*pipeline_hash);
    }

    let mut sorted: Vec<&str> = retired_metrics.iter().map(|s| s.as_str()).collect();
    sorted.sort();
    let reason = retire_reason.unwrap_or(DEFAULT_RETIRE_REASON);

    let mut hasher = Sha256::new();
    hasher.update(b"review-retirement\0");
    hasher.update(sorted.join(",").as_bytes());
    hasher.update(b"\0");
    hasher.update(reason.as_bytes());
    hasher.update(b"\0");
    hasher.update(author.as_bytes());
    let digest = hasher.finalize();
    let id_suffix = digest
        .iter()
        .take(4)
        .map(|b| format!("{:02x}", b))
        .collect::<String>();
    let node_id = format!("review-retirement-{}", id_suffix);

    let mut params: BTreeMap<String, serde_json::Value> = BTreeMap::new();
    params.insert(
        "retired_metrics".into(),
        serde_json::Value::Array(
            sorted
                .iter()
                .map(|s| serde_json::Value::String((*s).to_string()))
                .collect(),
        ),
    );
    params.insert(
        "reason".into(),
        serde_json::Value::String(reason.to_string()),
    );

    pipeline.graph.nodes.push(PipelineNode {
        id: node_id.clone(),
        kind: "review".into(),
        ref_: None,
        params,
        env: None,
    });

    let entry = AttributionEntry {
        agent_id: author.to_string(),
        agent_version: None,
        instance_id: morph_instance.map(String::from),
        actors: Some(vec![ActorRef {
            id: author.to_string(),
            actor_type: "agent".to_string(),
            env_config: None,
        }]),
    };
    let mut attribution = pipeline.attribution.unwrap_or_default();
    attribution.insert(node_id, entry);
    pipeline.attribution = Some(attribution);

    store.put(&MorphObject::Pipeline(pipeline))
}

/// Whether `RepoPolicy.merge_policy` requires dominance for the
/// repo at `repo_root`. Returns `true` when no policy is reachable
/// (no repo root or read failure) so we never weaken the gate by
/// accident — a missing config is treated as "dominance".
fn dominance_required(repo_root: Option<&Path>) -> bool {
    let Some(root) = repo_root else { return true };
    match read_policy(&root.join(".morph")) {
        Ok(p) => p.merge_policy != "none",
        Err(_) => true,
    }
}

/// One metric on which a candidate scores worse than the bar it must
/// meet.
#[derive(Clone, Debug)]
pub struct DominanceViolation {
    pub metric: String,
    pub direction: String,
    /// The candidate's value, or None if it has no score for the metric.
    pub merged_value: Option<f64>,
    pub parent_value: f64,
    /// Who holds the bar: a branch name, or `current` / `other`.
    pub parent_label: String,
    /// Who was measured: a branch name, or `merged` for the merge result.
    pub candidate_label: String,
}

impl fmt::Display for DominanceViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.merged_value {
            Some(value) => {
                let op = if self.direction == MINIMIZE {
                    "<="
                } else {
                    ">="
                };
                write!(
                    f,
                    "{}: {} {}, {} {} (need {} {})",
                    self.metric,
                    self.candidate_label,
                    value,
                    self.parent_label,
                    self.parent_value,
                    op,
                    self.parent_value,
                )
            }
            None => write!(
                f,
                "{}: {} has no score, {} {}",
                self.metric, self.candidate_label, self.parent_label, self.parent_value,
            ),
        }
    }
}

const MINIMIZE: &str = "minimize";

/// What a missing score means when a candidate is compared with a bar.
#[derive(Clone, Copy, Debug)]
pub enum MissingScores<'a> {
    /// The candidate must have a score for every metric the bar has.
    /// Used for a merge result: it replaces both parents, so it has to
    /// answer for everything they claimed.
    AreRegressions,
    /// A missing score is "no claim" unless the metric is in this list
    /// (the policy's `required_metrics`). Used for a branch that has
    /// not been merged yet: it may simply never have been measured.
    OnlyIfRequired(&'a [String]),
}

/// The one rule of the merge gate: every metric on which `candidate`
/// scores worse than `bar`.
///
/// A metric counts when `bar` has a score for it and it is not
/// `retired`. "Worse" follows `directions` (`minimize` means lower is
/// better; anything else, and any metric not listed, is maximize).
/// The rule looks at the scores themselves. It does not consult an
/// eval suite, because scores usually arrive through `morph certify`
/// and the suite often declares no metrics at all.
pub fn regressions_against(
    candidate: &BTreeMap<String, f64>,
    candidate_label: &str,
    bar: &BTreeMap<String, f64>,
    bar_label: &str,
    directions: &BTreeMap<String, String>,
    retired: &[String],
    missing: MissingScores<'_>,
) -> Vec<DominanceViolation> {
    let mut out = Vec::new();
    for (metric, &bar_value) in bar {
        if retired.contains(metric) {
            continue;
        }
        let direction = match directions.get(metric).map(String::as_str) {
            Some(MINIMIZE) => MINIMIZE,
            _ => "maximize",
        };
        let candidate_value = candidate.get(metric).copied();
        let worse = match candidate_value {
            Some(v) if direction == MINIMIZE => v > bar_value,
            Some(v) => v < bar_value,
            None => match missing {
                MissingScores::AreRegressions => true,
                MissingScores::OnlyIfRequired(required) => required.contains(metric),
            },
        };
        if worse {
            out.push(DominanceViolation {
                metric: metric.clone(),
                direction: direction.to_string(),
                merged_value: candidate_value,
                parent_value: bar_value,
                parent_label: bar_label.to_string(),
                candidate_label: candidate_label.to_string(),
            });
        }
    }
    out
}

/// Result of a dominance check with detailed explanation.
#[derive(Clone, Debug)]
pub struct DominanceResult {
    pub passed: bool,
    pub violations: Vec<DominanceViolation>,
}

/// Pre-merge inspection state: both parents, union suite, reference bar.
#[derive(Clone, Debug)]
pub struct MergePlan {
    /// The comparison preview contains no candidate observations.
    pub comparison: Comparison,
    pub measurement: Option<Spec>,
    /// Named source decisions are independent of the metric gate.
    pub prompts: Option<crate::named::Merge>,
    pub head_hash: Hash,
    pub other_hash: Hash,
    pub head_branch: Option<String>,
    pub other_branch: String,
    pub head_metrics: BTreeMap<String, f64>,
    pub other_metrics: BTreeMap<String, f64>,
    pub head_suite_hash: String,
    pub other_suite_hash: String,
    pub union_suite: EvalSuite,
    /// The strictest bar from either parent that the merged candidate must meet.
    pub reference_bar: BTreeMap<String, f64>,
    pub retired_metrics: Vec<String>,
    /// Direction per metric (`minimize` or `maximize`), from the union
    /// suite. Callers overlay the repo policy with
    /// [`MergePlan::with_directions`]. A metric not listed is maximize.
    pub directions: BTreeMap<String, String>,
    /// Optional human-readable reason for retiring metrics. Recorded in
    /// the auto-injected `review` node's `params.reason` (paper §4.3).
    /// `None` falls back to a generic placeholder message at injection
    /// time. Set via `morph merge --retire-reason "..."`.
    pub retire_reason: Option<String>,
    /// PR 6 stage C: deduped union of both parents' `evidence_refs`.
    /// `None` when neither parent had any (don't churn hashes by
    /// emitting an empty array on legacy / suite-free histories).
    pub evidence_refs: Option<Vec<String>>,
    /// Phase 6b: acceptance case ids contributed by each branch's
    /// history since the merge base (or since the root, when there
    /// is no shared history). Recorded via `morph commit
    /// --new-cases`. Sorted+deduped per branch.
    pub head_introduces_cases: Vec<String>,
    pub other_introduces_cases: Vec<String>,
    head_commit: Commit,
    other_commit: Commit,
}

impl MergePlan {
    /// Borrow the head commit (the user's branch tip when
    /// `prepare_merge` ran). Read-only; preserves the encapsulation
    /// the merge engine relies on (the plan is meant to be a value
    /// type produced once and consumed by callers that don't need
    /// to mutate parent commits).
    pub fn head_commit(&self) -> &Commit {
        &self.head_commit
    }

    /// Borrow the other-side commit (the branch being merged in).
    pub fn other_commit(&self) -> &Commit {
        &self.other_commit
    }

    /// Check policy directions against the definitions on both parent records.
    pub fn with_directions(mut self, overrides: &BTreeMap<String, String>) -> Self {
        self.comparison = self
            .comparison
            .plan(&self.union_suite, overrides, &self.retired_metrics);
        self.reference_bar = self.comparison.targets.clone();
        self.directions = self.comparison.directions.clone();
        self
    }

    /// Restore the exact comparison approved before a conflict. A branch
    /// move invalidates that approval even when the underlying Git SHA is unchanged.
    pub fn restore_comparison(&mut self, comparison: Comparison) -> Result<(), MorphError> {
        if self.head_hash != comparison.head.tip || self.other_hash != comparison.other.tip {
            return Err(MorphError::Other(
                "Merge parent changed. Abort and start a new merge".into(),
            ));
        }
        self.head_metrics = comparison.head.values();
        self.other_metrics = comparison.other.values();
        self.directions = comparison.directions.clone();
        self.reference_bar = comparison.targets.clone();
        self.comparison = comparison;
        Ok(())
    }

    pub fn evidence(
        &self,
        store: &dyn Store,
        metrics: &BTreeMap<String, f64>,
        author: &str,
    ) -> Result<Box<Evidence>, MorphError> {
        let mut source = Source::new("inline");
        source.suite = Some(
            store
                .hash_object(&MorphObject::EvalSuite(self.union_suite.clone()))?
                .to_string(),
        );
        let comparison = self
            .comparison
            .clone()
            .attribute(author, self.retire_reason.as_deref());
        let evidence = Evidence::record(
            metrics,
            self.measurement.as_ref(),
            Some(&self.union_suite),
            source,
        )?
        .against(Some(&comparison));
        evidence.check_comparable()?;
        Ok(Box::new(evidence))
    }

    fn head_label(&self) -> &str {
        self.head_branch.as_deref().unwrap_or("HEAD")
    }

    fn other_label(&self) -> &str {
        self.other_branch
            .strip_prefix("heads/")
            .unwrap_or(&self.other_branch)
    }

    /// Before the merge: metrics on which the incoming branch scores
    /// worse than the current one. A better or equal branch returns
    /// nothing. A metric the incoming branch was never scored on is no
    /// claim, unless it is in `required` (the policy's
    /// `required_metrics`).
    pub fn incoming_regressions(&self, required: &[String]) -> Vec<DominanceViolation> {
        regressions_against(
            &self.other_metrics,
            self.other_label(),
            &self.head_metrics,
            self.head_label(),
            &self.directions,
            &self.retired_metrics,
            MissingScores::OnlyIfRequired(required),
        )
    }

    /// After the merge: `merged` must be at least as good as both
    /// parents on every metric either of them has a score for.
    pub fn check_dominance(&self, merged: &BTreeMap<String, f64>) -> DominanceResult {
        let mut violations = Vec::new();
        for (bar, label) in [
            (&self.head_metrics, self.head_label()),
            (&self.other_metrics, self.other_label()),
        ] {
            violations.extend(regressions_against(
                merged,
                "merged",
                bar,
                label,
                &self.directions,
                &self.retired_metrics,
                MissingScores::AreRegressions,
            ));
        }
        DominanceResult {
            passed: violations.is_empty(),
            violations,
        }
    }

    pub fn report(&self, store: &dyn Store) -> Result<serde_json::Value, MorphError> {
        let prompts = self.prompts.as_ref().map(|m| m.report(store)).transpose()?;
        Ok(serde_json::json!({
            "head": self.head_hash, "other": self.other_hash, "prompts": prompts,
            "head_metrics":self.head_metrics,"other_metrics":self.other_metrics,
            "reference_bar":self.reference_bar, "directions":self.directions, "comparison":self.comparison,
            "retired_metrics":self.retired_metrics,"evidence_refs":self.evidence_refs,
            "head_introduces_cases":self.head_introduces_cases,"other_introduces_cases":self.other_introduces_cases,
        }))
    }

    /// Format the merge plan as human-readable text for CLI output.
    pub fn format_plan(&self) -> String {
        let mut out = String::new();
        let head_label = self.head_branch.as_deref().unwrap_or("HEAD (detached)");
        out.push_str(&format!(
            "Merge plan: {} -> {}\n\n",
            self.other_branch, head_label
        ));

        if let Some(result) = &self.prompts {
            out.push_str(&result.description());
            out.push_str("\n\n");
        }
        out.push_str(&format!("Current branch ({}):\n", head_label));
        out.push_str(&format!("  commit: {}\n", self.head_hash));
        out.push_str(&format!("  suite: {}\n", self.head_suite_hash));
        out.push_str(&format!(
            "  metrics: {}\n\n",
            format_metrics_inline(&self.head_metrics)
        ));

        out.push_str(&format!("Other branch ({}):\n", self.other_branch));
        out.push_str(&format!("  commit: {}\n", self.other_hash));
        out.push_str(&format!("  suite: {}\n", self.other_suite_hash));
        out.push_str(&format!(
            "  metrics: {}\n\n",
            format_metrics_inline(&self.other_metrics)
        ));

        out.push_str(&format!(
            "Union eval suite ({} metrics):\n",
            self.union_suite.metrics.len()
        ));
        if self.union_suite.metrics.is_empty() {
            out.push_str("  (none)\n");
        } else {
            for m in &self.union_suite.metrics {
                out.push_str(&format!(
                    "  {} {} threshold={}\n",
                    m.name, m.direction, m.threshold
                ));
            }
        }
        out.push('\n');

        out.push_str(&format!(
            "Comparison  {}\n",
            self.comparison.status.as_str()
        ));
        for (label, p) in [
            (head_label, &self.comparison.head),
            (self.other_branch.as_str(), &self.comparison.other),
        ] {
            if let Some(id) = p.measured_at {
                out.push_str(&format!("  {label} measured at {id}\n"));
            }
        }
        for issue in &self.comparison.issues {
            out.push_str(&format!("  {issue}\n"));
        }
        out.push_str("Reference bar:\n");
        if self.reference_bar.is_empty() {
            out.push_str("  (none)\n");
        } else {
            for (name, val) in &self.reference_bar {
                let dir = match self.directions.get(name).map(String::as_str) {
                    Some(MINIMIZE) => MINIMIZE,
                    _ => "maximize",
                };
                let op = if dir == MINIMIZE { "<=" } else { ">=" };
                out.push_str(&format!("  {} {} {} ({})\n", name, op, val, dir));
            }
        }
        out.push('\n');

        out.push_str("Retired metrics: ");
        if self.retired_metrics.is_empty() {
            out.push_str("none\n");
        } else {
            out.push_str(&self.retired_metrics.join(", "));
            out.push('\n');
        }

        // Phase 6b: surface case provenance so a reviewer can see at
        // a glance which acceptance cases each branch introduced and
        // therefore which cases the merged candidate must satisfy.
        let union: BTreeSet<&String> = self
            .head_introduces_cases
            .iter()
            .chain(self.other_introduces_cases.iter())
            .collect();
        out.push_str("\nCase provenance:\n");
        out.push_str(&format!(
            "  {} introduces {} case(s){}\n",
            head_label,
            self.head_introduces_cases.len(),
            format_case_list(&self.head_introduces_cases),
        ));
        out.push_str(&format!(
            "  {} introduces {} case(s){}\n",
            self.other_branch,
            self.other_introduces_cases.len(),
            format_case_list(&self.other_introduces_cases),
        ));
        out.push_str(&format!(
            "  Merged candidate must pass all {} (union) plus existing suite.\n",
            union.len(),
        ));

        out
    }
}

fn format_case_list(cases: &[String]) -> String {
    if cases.is_empty() {
        String::new()
    } else {
        format!(": {}", cases.join(", "))
    }
}

fn format_metrics_inline(m: &BTreeMap<String, f64>) -> String {
    if m.is_empty() {
        return "(none)".to_string();
    }
    m.iter()
        .map(|(k, v)| format!("{}={}", k, v))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Prepare a merge plan: resolve both parents, compute union suite, reference bar.
///
/// If `eval_suite_hash` is Some, uses that suite directly (no auto-union).
/// If None, computes the union of both parents' suites.
/// If `retired_metrics` is provided, retires those metrics from the suite.
pub fn prepare_merge(
    store: &dyn Store,
    other_branch: &str,
    eval_suite_hash: Option<&Hash>,
    retired_metrics: Option<&[String]>,
) -> Result<MergePlan, MorphError> {
    let head_hash =
        resolve_head(store)?.ok_or_else(|| MorphError::Serialization("no HEAD commit".into()))?;

    let other_ref = if other_branch.starts_with("heads/") {
        other_branch.to_string()
    } else {
        format!("heads/{}", other_branch)
    };
    let other_hash = store
        .ref_read(&other_ref)?
        .ok_or_else(|| MorphError::NotFound(other_branch.into()))?;

    let head_commit = match store.get(&head_hash)? {
        MorphObject::Commit(c) => c,
        _ => return Err(MorphError::Serialization("HEAD is not a commit".into())),
    };
    let other_commit = match store.get(&other_hash)? {
        MorphObject::Commit(c) => c,
        _ => {
            return Err(MorphError::Serialization(
                "other ref is not a commit".into(),
            ))
        }
    };

    let retired = retired_metrics.unwrap_or_default();
    let surviving = |id: &str| {
        crate::commit::load_eval_suite(store, id)
            .map(|s| crate::metrics::without_retired(s, retired))
    };
    let union = match eval_suite_hash {
        Some(h) => surviving(&h.to_string())?,
        None => crate::metrics::union_suites(
            &surviving(&head_commit.eval_contract.suite)?,
            &surviving(&other_commit.eval_contract.suite)?,
        )?,
    };

    let base = crate::objmerge::merge_base(store, &head_hash, &other_hash)?;
    let comparison = Comparison::parents(store, head_hash, other_hash, base)?.plan(
        &union,
        &BTreeMap::new(),
        retired,
    );
    let head_effective = comparison.head.values();
    let other_effective = comparison.other.values();
    let directions = comparison.directions.clone();
    let reference_bar = comparison.targets.clone();

    let head_branch = current_branch(store)?;

    // PR 6 stage C cycles 10/12: union of both parents' evidence_refs.
    // Stable order (sorted) so the resulting commit hash doesn't
    // depend on which parent we read first; deduped so a Run that
    // both parents reference shows up exactly once. Stays `None` if
    // neither parent has any evidence — emitting `Some(vec![])`
    // would change canonical hashes for histories that never had
    // evidence in the first place.
    let evidence_refs = union_evidence_refs(
        head_commit.evidence_refs.as_deref(),
        other_commit.evidence_refs.as_deref(),
    );

    // Phase 6b: walk back from each tip, stopping at the merge base
    // when there is one, to collect `introduces_cases` annotations.
    // We deliberately tolerate missing-base (disjoint histories) by
    // walking back to root.
    let head_introduces_cases = collect_introduces_cases(store, &head_hash, base.as_ref())?;
    let other_introduces_cases = collect_introduces_cases(store, &other_hash, base.as_ref())?;

    Ok(MergePlan {
        comparison,
        measurement: None,
        prompts: crate::named::between(store, base, &head_commit, &other_commit)?,
        head_hash,
        other_hash,
        head_branch,
        other_branch: other_branch.to_string(),
        head_metrics: head_effective,
        other_metrics: other_effective,
        head_suite_hash: head_commit.eval_contract.suite.clone(),
        other_suite_hash: other_commit.eval_contract.suite.clone(),
        union_suite: union,
        reference_bar,
        retired_metrics: retired.to_vec(),
        directions,
        retire_reason: None,
        evidence_refs,
        head_introduces_cases,
        other_introduces_cases,
        head_commit,
        other_commit,
    })
}

/// Phase 6b: collect acceptance case ids from `introduces_cases`
/// annotations recorded along a branch's ancestry. Walks
/// `commit.parents` from `tip` and stops at any commit hash in
/// `stop_at` (typically the merge base). The returned list is
/// sorted+deduped.
pub fn collect_introduces_cases(
    store: &dyn Store,
    tip: &Hash,
    stop_at: Option<&Hash>,
) -> Result<Vec<String>, MorphError> {
    // BFS the ancestry from `tip`, excluding `stop_at` (so its cases
    // remain attributed to shared history). We track hashes as hex
    // strings to avoid requiring `Ord` on the binary `Hash` newtype.
    let stop_str = stop_at.map(|h| h.to_string());
    let mut branch_commits: BTreeSet<String> = BTreeSet::new();
    let mut queue: VecDeque<Hash> = VecDeque::new();
    queue.push_back(*tip);

    while let Some(h) = queue.pop_front() {
        let h_str = h.to_string();
        if stop_str.as_deref() == Some(h_str.as_str()) || !branch_commits.insert(h_str) {
            continue;
        }
        if let MorphObject::Commit(c) = store.get(&h)? {
            for p in &c.parents {
                if let Ok(ph) = Hash::from_hex(p) {
                    queue.push_back(ph);
                }
            }
        }
    }

    if branch_commits.is_empty() {
        return Ok(Vec::new());
    }

    let mut cases: BTreeSet<String> = BTreeSet::new();
    for ah in store.list(ObjectType::Annotation)? {
        let MorphObject::Annotation(a) = store.get(&ah)? else {
            continue;
        };
        if a.kind != "introduces_cases" || !branch_commits.contains(&a.target) {
            continue;
        }
        if let Some(arr) = a.data.get("cases").and_then(|v| v.as_array()) {
            for v in arr {
                if let Some(s) = v.as_str() {
                    if !s.is_empty() {
                        cases.insert(s.to_string());
                    }
                }
            }
        }
    }
    Ok(cases.into_iter().collect())
}

/// Pure helper: deduped sorted union of two optional evidence_ref
/// lists. Returns `None` when both inputs are absent or empty so
/// merges of legacy histories don't grow new fields.
pub(crate) fn union_evidence_refs(
    a: Option<&[String]>,
    b: Option<&[String]>,
) -> Option<Vec<String>> {
    use std::collections::BTreeSet;
    let mut set: BTreeSet<String> = BTreeSet::new();
    if let Some(refs) = a {
        set.extend(refs.iter().cloned());
    }
    if let Some(refs) = b {
        set.extend(refs.iter().cloned());
    }
    if set.is_empty() {
        None
    } else {
        Some(set.into_iter().collect())
    }
}

/// Execute a merge: check dominance and create the merge commit.
/// Returns detailed error messages when dominance fails.
///
/// Honors `RepoPolicy.merge_policy` when `repo_root` is supplied:
/// `"dominance"` (default) enforces metric dominance, `"none"`
/// short-circuits the gate so structural-only merges land. Without
/// a `repo_root` we cannot read policy and behave conservatively
/// (always check dominance), matching the historical behavior of
/// every callsite that drives merges from outside a repo.
#[allow(clippy::too_many_arguments)] // mirrors `create_tree_commit`'s shape
pub fn execute_merge(
    store: &dyn Store,
    plan: &MergePlan,
    merged_pipeline_hash: &Hash,
    merged_observed_metrics: BTreeMap<String, f64>,
    message: String,
    author: Option<String>,
    repo_root: Option<&Path>,
    morph_version: Option<&str>,
) -> Result<Hash, MorphError> {
    let author = author.unwrap_or_else(|| "morph".to_string());
    let evidence = plan.evidence(store, &merged_observed_metrics, &author)?;
    if dominance_required(repo_root) {
        let dominance = plan.check_dominance(&merged_observed_metrics);
        if !dominance.passed {
            let mut msg =
                String::from("merge rejected: merged metrics do not dominate both parents\n");
            for v in &dominance.violations {
                msg.push_str(&format!("  {}\n", v));
            }
            return Err(MorphError::Serialization(msg));
        }
    }

    let suite_obj = MorphObject::EvalSuite(plan.union_suite.clone());
    let suite_hash_str = store.put(&suite_obj)?.to_string();

    let tree_hash = if let Some(root) = repo_root {
        let morph_dir = root.join(".morph");
        let index = crate::index::read_index(&morph_dir)?;
        let rules = crate::morphignore::load_ignore_rules(root);
        let entries = index
            .entries
            .into_iter()
            .filter(|(path, _)| {
                !crate::morphignore::is_rel_path_ignored(rules.as_ref(), path, false)
            })
            .collect();
        let h = crate::tree::build_tree(store, &entries)?;
        Some(h.to_string())
    } else {
        None
    };

    let merged_contributors =
        crate::commit::merge_contributors(&plan.head_commit, &plan.other_commit);

    let parents = vec![plan.head_hash.to_string(), plan.other_hash.to_string()];
    let timestamp = now_rfc3339_utc();
    let morph_instance = repo_root.and_then(|r| {
        crate::agent::read_instance_id(&r.join(".morph"))
            .ok()
            .flatten()
    });
    // Paper §4.3: enforce review-node attribution for any retirement.
    // Auto-injection happens after the dominance check (so we don't
    // mutate the pipeline on a doomed merge) and before commit
    // construction (so the commit's pipeline hash points at the
    // version that includes the review node).
    let merged_pipeline_hash = ensure_review_node_for_retirement(
        store,
        merged_pipeline_hash,
        &plan.retired_metrics,
        plan.retire_reason.as_deref(),
        &author,
        morph_instance.as_deref(),
    )?;
    let commit = MorphObject::Commit(Commit {
        tree: tree_hash,
        pipeline: merged_pipeline_hash.to_string(),
        parents,
        message,
        timestamp,
        author,
        contributors: merged_contributors,
        eval_contract: EvalContract {
            evidence: Some(evidence),
            suite: suite_hash_str,
            observed_metrics: merged_observed_metrics,
        },
        env_constraints: None,
        evidence_refs: plan.evidence_refs.clone(),
        morph_version: morph_version.map(String::from),
        morph_instance,
        morph_origin: None,
        git_origin_sha: None,
        human_edits: None,
    });
    let hash = store.put(&commit)?;

    let branch =
        current_branch(store)?.unwrap_or_else(|| crate::commit::DEFAULT_BRANCH.to_string());
    store.ref_write(&format!("heads/{}", branch), &hash)?;
    if let Some(root) = repo_root {
        crate::index::clear_index(&root.join(".morph"))?;
    }
    Ok(hash)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::{Blob, EvalMetric};

    fn setup_repo() -> (tempfile::TempDir, Box<dyn Store>) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let _ = crate::repo::init_repo(root).unwrap();
        let morph_dir = root.join(".morph");
        let store = crate::open_store(&morph_dir).unwrap();
        (dir, store)
    }

    fn make_suite(metrics: Vec<EvalMetric>) -> EvalSuite {
        EvalSuite {
            cases: vec![],
            metrics,
        }
    }

    fn setup_two_branches(
        store: &dyn Store,
        root: &Path,
        head_suite: &EvalSuite,
        other_suite: &EvalSuite,
        head_metrics: BTreeMap<String, f64>,
        other_metrics: BTreeMap<String, f64>,
    ) {
        let prog = MorphObject::Blob(Blob {
            kind: "p".into(),
            content: serde_json::json!({}),
        });
        let prog_hash = store.put(&prog).unwrap();

        let suite_a_obj = MorphObject::EvalSuite(head_suite.clone());
        let suite_a_hash = store.put(&suite_a_obj).unwrap();

        let suite_b_obj = MorphObject::EvalSuite(other_suite.clone());
        let suite_b_hash = store.put(&suite_b_obj).unwrap();

        std::fs::write(root.join("a.txt"), "a").unwrap();
        crate::add_paths(store, root, &[std::path::PathBuf::from(".")]).unwrap();
        crate::create_tree_commit(
            store,
            root,
            Some(&prog_hash),
            Some(&suite_a_hash),
            head_metrics,
            "main commit".into(),
            None,
            Some("0.3"),
        )
        .unwrap();
        let main_hash = crate::resolve_head(store).unwrap().unwrap();

        store.ref_write("heads/feature", &main_hash).unwrap();
        crate::set_head_branch(store, "feature").unwrap();

        std::fs::write(root.join("b.txt"), "b").unwrap();
        crate::add_paths(store, root, &[std::path::PathBuf::from(".")]).unwrap();
        crate::create_tree_commit(
            store,
            root,
            Some(&prog_hash),
            Some(&suite_b_hash),
            other_metrics,
            "feature commit".into(),
            None,
            Some("0.3"),
        )
        .unwrap();
        let feature_hash = crate::resolve_head(store).unwrap().unwrap();

        store.ref_write("heads/feature", &feature_hash).unwrap();
        store.ref_write("heads/main", &main_hash).unwrap();
        crate::set_head_branch(store, "main").unwrap();
    }

    // PR 6 stage C cycle 10: pure helper round-trip.
    #[test]
    fn union_evidence_refs_dedupes_and_sorts() {
        let a: Vec<String> = vec!["zzz".into(), "aaa".into(), "mmm".into()];
        let b: Vec<String> = vec!["aaa".into(), "bbb".into()];
        let out = union_evidence_refs(Some(&a), Some(&b)).unwrap();
        assert_eq!(
            out,
            vec!["aaa".to_string(), "bbb".into(), "mmm".into(), "zzz".into()]
        );
    }

    #[test]
    fn union_evidence_refs_returns_none_when_both_empty() {
        // Both `None` → None, both `Some(empty)` → None, mixed → None.
        assert_eq!(union_evidence_refs(None, None), None);
        let empty: Vec<String> = vec![];
        assert_eq!(union_evidence_refs(Some(&empty), Some(&empty)), None);
        assert_eq!(union_evidence_refs(None, Some(&empty)), None);
    }

    #[test]
    fn union_evidence_refs_handles_one_sided() {
        let a: Vec<String> = vec!["x".into(), "y".into()];
        let out = union_evidence_refs(Some(&a), None).unwrap();
        assert_eq!(out, vec!["x".to_string(), "y".into()]);
        let out = union_evidence_refs(None, Some(&a)).unwrap();
        assert_eq!(out, vec!["x".to_string(), "y".into()]);
    }

    // Phase 6b: case provenance.
    #[test]
    fn prepare_merge_collects_introduces_cases_per_branch() {
        let (dir, store) = setup_repo();
        let suite = make_suite(vec![EvalMetric::new("acc", "mean", 0.0)]);
        let mut m1 = BTreeMap::new();
        m1.insert("acc".into(), 0.9);
        let mut m2 = BTreeMap::new();
        m2.insert("acc".into(), 0.85);
        setup_two_branches(store.as_ref(), dir.path(), &suite, &suite, m1, m2);

        // Annotate main HEAD (case `alpha`) and feature HEAD (case `beta`).
        let main_hash = store.ref_read("heads/main").unwrap().unwrap();
        let feature_hash = store.ref_read("heads/feature").unwrap().unwrap();
        let mut data_main = BTreeMap::new();
        data_main.insert(
            "cases".to_string(),
            serde_json::Value::Array(vec![serde_json::json!("alpha")]),
        );
        let ann_main =
            crate::create_annotation(&main_hash, None, "introduces_cases".into(), data_main, None);
        store.put(&ann_main).unwrap();

        let mut data_feat = BTreeMap::new();
        data_feat.insert(
            "cases".to_string(),
            serde_json::Value::Array(vec![serde_json::json!("beta"), serde_json::json!("gamma")]),
        );
        let ann_feat = crate::create_annotation(
            &feature_hash,
            None,
            "introduces_cases".into(),
            data_feat,
            None,
        );
        store.put(&ann_feat).unwrap();

        let plan = prepare_merge(store.as_ref(), "feature", None, None).unwrap();
        // Merge base is the shared `main commit` (same hash on
        // both branches before we forked); annotations on `main`
        // before the fork are excluded, but our annotation lives
        // on `main_hash` which IS the merge base. So head_branch
        // (still on `main`) reports zero new cases, and `feature`
        // reports its own [beta, gamma]. This matches the
        // documented contract: cases from the shared base are
        // shared history, not branch-introduced.
        assert_eq!(plan.head_introduces_cases, Vec::<String>::new());
        assert_eq!(
            plan.other_introduces_cases,
            vec!["beta".to_string(), "gamma".into()],
        );

        let txt = plan.format_plan();
        assert!(txt.contains("Case provenance:"), "missing header: {txt}");
        assert!(txt.contains("introduces 0 case(s)"), "head 0: {txt}");
        assert!(
            txt.contains("introduces 2 case(s): beta, gamma"),
            "feature 2: {txt}"
        );
        assert!(
            txt.contains("Merged candidate must pass all 2"),
            "union: {txt}"
        );
    }

    #[test]
    fn prepare_merge_computes_union_suite() {
        let (dir, store) = setup_repo();
        let suite_a = make_suite(vec![EvalMetric::new("acc", "mean", 0.0)]);
        let suite_b = make_suite(vec![EvalMetric::new("f1", "mean", 0.0)]);
        let mut m1 = BTreeMap::new();
        m1.insert("acc".into(), 0.9);
        let mut m2 = BTreeMap::new();
        m2.insert("f1".into(), 0.85);
        setup_two_branches(store.as_ref(), dir.path(), &suite_a, &suite_b, m1, m2);

        let plan = prepare_merge(store.as_ref(), "feature", None, None).unwrap();
        assert_eq!(plan.union_suite.metrics.len(), 2);
        assert!(plan.union_suite.metrics.iter().any(|m| m.name == "acc"));
        assert!(plan.union_suite.metrics.iter().any(|m| m.name == "f1"));
    }

    #[test]
    fn prepare_merge_computes_reference_bar_maximize() {
        let (dir, store) = setup_repo();
        let suite = make_suite(vec![EvalMetric::new("acc", "mean", 0.0)]);
        let mut m1 = BTreeMap::new();
        m1.insert("acc".into(), 0.9);
        let mut m2 = BTreeMap::new();
        m2.insert("acc".into(), 0.85);
        setup_two_branches(store.as_ref(), dir.path(), &suite, &suite, m1, m2);

        let plan = prepare_merge(store.as_ref(), "feature", None, None).unwrap();
        assert_eq!(*plan.reference_bar.get("acc").unwrap(), 0.9);
    }

    #[test]
    fn prepare_merge_reference_bar_minimize() {
        let (dir, store) = setup_repo();
        let suite = make_suite(vec![EvalMetric {
            name: "latency".into(),
            aggregation: "p95".into(),
            threshold: 5.0,
            direction: "minimize".into(),
        }]);
        let mut m1 = BTreeMap::new();
        m1.insert("latency".into(), 2.0);
        let mut m2 = BTreeMap::new();
        m2.insert("latency".into(), 3.0);
        setup_two_branches(store.as_ref(), dir.path(), &suite, &suite, m1, m2);

        let plan = prepare_merge(store.as_ref(), "feature", None, None).unwrap();
        assert_eq!(
            *plan.reference_bar.get("latency").unwrap(),
            2.0,
            "minimize reference bar should be the min (strictest)"
        );
    }

    #[test]
    fn dominance_explanation_identifies_blocking_metric() {
        let (dir, store) = setup_repo();
        let suite = make_suite(vec![EvalMetric::new("acc", "mean", 0.0)]);
        let mut m1 = BTreeMap::new();
        m1.insert("acc".into(), 0.9);
        let mut m2 = BTreeMap::new();
        m2.insert("acc".into(), 0.85);
        setup_two_branches(store.as_ref(), dir.path(), &suite, &suite, m1, m2);

        let plan = prepare_merge(store.as_ref(), "feature", None, None).unwrap();
        let mut bad = BTreeMap::new();
        bad.insert("acc".into(), 0.87);
        let result = plan.check_dominance(&bad);
        assert!(!result.passed);
        assert!(
            result
                .violations
                .iter()
                .any(|v| v.metric == "acc" && v.parent_label == "main"),
            "should identify acc violation against the current branch, by name"
        );
        assert!(
            !result.violations.iter().any(|v| v.parent_label == "other"),
            "should pass against other branch (0.87 >= 0.85)"
        );
    }

    #[test]
    fn dominance_explanation_direction_aware() {
        let (dir, store) = setup_repo();
        let suite = make_suite(vec![EvalMetric {
            name: "latency".into(),
            aggregation: "p95".into(),
            threshold: 5.0,
            direction: "minimize".into(),
        }]);
        let mut m1 = BTreeMap::new();
        m1.insert("latency".into(), 2.0);
        let mut m2 = BTreeMap::new();
        m2.insert("latency".into(), 3.0);
        setup_two_branches(store.as_ref(), dir.path(), &suite, &suite, m1, m2);

        let plan = prepare_merge(store.as_ref(), "feature", None, None).unwrap();

        let mut good = BTreeMap::new();
        good.insert("latency".into(), 1.5);
        assert!(plan.check_dominance(&good).passed);

        let mut bad = BTreeMap::new();
        bad.insert("latency".into(), 2.5);
        let result = plan.check_dominance(&bad);
        assert!(!result.passed);
        assert!(result
            .violations
            .iter()
            .any(|v| v.metric == "latency" && v.direction == "minimize"));
    }

    #[test]
    fn retirement_removes_metric_from_dominance_check() {
        let (dir, store) = setup_repo();
        let suite = make_suite(vec![
            EvalMetric::new("acc", "mean", 0.0),
            EvalMetric::new("old_metric", "mean", 0.0),
        ]);
        let mut m1 = BTreeMap::new();
        m1.insert("acc".into(), 0.9);
        m1.insert("old_metric".into(), 0.8);
        let mut m2 = BTreeMap::new();
        m2.insert("acc".into(), 0.85);
        m2.insert("old_metric".into(), 0.7);
        setup_two_branches(store.as_ref(), dir.path(), &suite, &suite, m1, m2);

        let plan_no_retire = prepare_merge(store.as_ref(), "feature", None, None).unwrap();
        let mut merged = BTreeMap::new();
        merged.insert("acc".into(), 0.92);
        let result = plan_no_retire.check_dominance(&merged);
        assert!(
            !result.passed,
            "should fail without retirement (missing old_metric)"
        );

        let plan_retire = prepare_merge(
            store.as_ref(),
            "feature",
            None,
            Some(&["old_metric".to_string()]),
        )
        .unwrap();
        assert_eq!(plan_retire.union_suite.metrics.len(), 1);
        assert!(
            plan_retire.check_dominance(&merged).passed,
            "should pass with old_metric retired"
        );
    }

    #[test]
    fn prepare_merge_incompatible_suites_fails() {
        let (dir, store) = setup_repo();
        let suite_a = make_suite(vec![EvalMetric::new("acc", "mean", 0.8)]);
        let suite_b = make_suite(vec![EvalMetric::new("acc", "mean", 0.9)]);
        let mut m1 = BTreeMap::new();
        m1.insert("acc".into(), 0.9);
        let mut m2 = BTreeMap::new();
        m2.insert("acc".into(), 0.95);
        setup_two_branches(store.as_ref(), dir.path(), &suite_a, &suite_b, m1, m2);

        let result = prepare_merge(store.as_ref(), "feature", None, None);
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("defined differently"),
            "error should mention conflicting metric: {}",
            msg
        );
    }

    #[test]
    fn execute_merge_succeeds_when_dominating() {
        let (dir, store) = setup_repo();
        let suite = make_suite(vec![EvalMetric::new("acc", "mean", 0.0)]);
        let mut m1 = BTreeMap::new();
        m1.insert("acc".into(), 0.9);
        let mut m2 = BTreeMap::new();
        m2.insert("acc".into(), 0.85);
        setup_two_branches(store.as_ref(), dir.path(), &suite, &suite, m1, m2);

        let plan = prepare_merge(store.as_ref(), "feature", None, None).unwrap();
        let prog = MorphObject::Blob(Blob {
            kind: "p".into(),
            content: serde_json::json!({}),
        });
        let prog_hash = store.put(&prog).unwrap();
        let mut merged = BTreeMap::new();
        merged.insert("acc".into(), 0.92);

        let hash = execute_merge(
            store.as_ref(),
            &plan,
            &prog_hash,
            merged,
            "merge".into(),
            None,
            None,
            Some("0.3"),
        )
        .unwrap();

        let commit = match store.get(&hash).unwrap() {
            MorphObject::Commit(c) => c,
            _ => panic!("expected commit"),
        };
        assert_eq!(commit.parents.len(), 2);
        assert_eq!(commit.parents[0], plan.head_hash.to_string());
        assert_eq!(commit.parents[1], plan.other_hash.to_string());
    }

    #[test]
    fn execute_merge_fails_with_detailed_explanation() {
        let (dir, store) = setup_repo();
        let suite = make_suite(vec![EvalMetric::new("acc", "mean", 0.0)]);
        let mut m1 = BTreeMap::new();
        m1.insert("acc".into(), 0.9);
        let mut m2 = BTreeMap::new();
        m2.insert("acc".into(), 0.85);
        setup_two_branches(store.as_ref(), dir.path(), &suite, &suite, m1, m2);

        let plan = prepare_merge(store.as_ref(), "feature", None, None).unwrap();
        let prog = MorphObject::Blob(Blob {
            kind: "p".into(),
            content: serde_json::json!({}),
        });
        let prog_hash = store.put(&prog).unwrap();
        let mut merged = BTreeMap::new();
        merged.insert("acc".into(), 0.87);

        let result = execute_merge(
            store.as_ref(),
            &plan,
            &prog_hash,
            merged,
            "merge".into(),
            None,
            None,
            None,
        );
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("merge rejected"),
            "should say 'merge rejected': {}",
            msg
        );
        assert!(
            msg.contains("acc"),
            "should name the blocking metric: {}",
            msg
        );
        assert!(
            msg.contains("main"),
            "should identify the parent by branch name: {}",
            msg
        );
    }

    #[test]
    fn execute_merge_skips_dominance_when_policy_is_none() {
        // `RepoPolicy.merge_policy = "none"` should let a merge land
        // even when the candidate metrics regress against a parent.
        // This pins the documented escape hatch in MERGE.md so it
        // stays wired to the gate.
        let (dir, store) = setup_repo();
        let suite = make_suite(vec![EvalMetric::new("acc", "mean", 0.0)]);
        let mut m1 = BTreeMap::new();
        m1.insert("acc".into(), 0.9);
        let mut m2 = BTreeMap::new();
        m2.insert("acc".into(), 0.85);
        setup_two_branches(store.as_ref(), dir.path(), &suite, &suite, m1, m2);

        let policy = crate::policy::RepoPolicy {
            merge_policy: "none".into(),
            ..Default::default()
        };
        crate::policy::write_policy(&dir.path().join(".morph"), &policy).unwrap();

        let plan = prepare_merge(store.as_ref(), "feature", None, None).unwrap();
        let prog = MorphObject::Blob(Blob {
            kind: "p".into(),
            content: serde_json::json!({}),
        });
        let prog_hash = store.put(&prog).unwrap();
        let mut merged = BTreeMap::new();
        merged.insert("acc".into(), 0.5);

        let hash = execute_merge(
            store.as_ref(),
            &plan,
            &prog_hash,
            merged,
            "merge".into(),
            None,
            Some(dir.path()),
            None,
        )
        .expect("merge_policy=none must let the regression land");
        assert!(matches!(store.get(&hash).unwrap(), MorphObject::Commit(_)));
    }

    /// Helper: rewrite the commit at `branch_ref` to set its
    /// `evidence_refs` to `refs`. Used by the cycle 11/12 tests
    /// below to construct parent commits with deterministic
    /// evidence without going through the full `record` pipeline.
    fn set_branch_evidence(store: &dyn Store, branch_ref: &str, refs: Option<Vec<String>>) {
        let h = store.ref_read(branch_ref).unwrap().unwrap();
        let mut c = match store.get(&h).unwrap() {
            MorphObject::Commit(c) => c,
            _ => panic!("not a commit"),
        };
        c.evidence_refs = refs;
        let new = MorphObject::Commit(c);
        let new_hash = store.put(&new).unwrap();
        store.ref_write(branch_ref, &new_hash).unwrap();
    }

    /// PR 6 stage C cycle 11: when both parents carry evidence,
    /// the resulting merge commit's `evidence_refs` is the deduped
    /// sorted union.
    #[test]
    fn execute_merge_writes_evidence_union_to_commit() {
        let (dir, store) = setup_repo();
        let suite = make_suite(vec![EvalMetric::new("acc", "mean", 0.0)]);
        let mut m1 = BTreeMap::new();
        m1.insert("acc".into(), 0.9);
        let mut m2 = BTreeMap::new();
        m2.insert("acc".into(), 0.85);
        setup_two_branches(store.as_ref(), dir.path(), &suite, &suite, m1, m2);

        // Inject evidence onto each parent before merging.
        set_branch_evidence(
            store.as_ref(),
            "heads/main",
            Some(vec!["run-A".into(), "shared".into()]),
        );
        set_branch_evidence(
            store.as_ref(),
            "heads/feature",
            Some(vec!["run-B".into(), "shared".into()]),
        );

        let plan = prepare_merge(store.as_ref(), "feature", None, None).unwrap();
        // Sanity: plan reflects the union before we call execute_merge.
        assert_eq!(
            plan.evidence_refs.as_deref(),
            Some(
                ["run-A", "run-B", "shared"]
                    .as_slice()
                    .iter()
                    .map(|s| s.to_string())
                    .collect::<Vec<_>>()
                    .as_slice()
            )
        );

        let prog = MorphObject::Blob(Blob {
            kind: "p".into(),
            content: serde_json::json!({}),
        });
        let prog_hash = store.put(&prog).unwrap();
        let mut merged = BTreeMap::new();
        merged.insert("acc".into(), 0.92);
        let h = execute_merge(
            store.as_ref(),
            &plan,
            &prog_hash,
            merged,
            "merge".into(),
            None,
            None,
            Some("0.5"),
        )
        .unwrap();
        let commit = match store.get(&h).unwrap() {
            MorphObject::Commit(c) => c,
            _ => panic!("expected commit"),
        };
        assert_eq!(
            commit.evidence_refs.as_deref(),
            Some(
                ["run-A", "run-B", "shared"]
                    .as_slice()
                    .iter()
                    .map(|s| s.to_string())
                    .collect::<Vec<_>>()
                    .as_slice()
            ),
            "merge commit should carry the deduped sorted union of parent evidence"
        );
    }

    /// PR 6 stage C cycle 12: when neither parent has evidence_refs,
    /// the merge commit must keep `evidence_refs = None` rather than
    /// emitting an empty array — that would change canonical hashes
    /// for legacy histories that never recorded evidence.
    #[test]
    fn execute_merge_keeps_none_when_neither_parent_has_evidence() {
        let (dir, store) = setup_repo();
        let suite = make_suite(vec![EvalMetric::new("acc", "mean", 0.0)]);
        let mut m1 = BTreeMap::new();
        m1.insert("acc".into(), 0.9);
        let mut m2 = BTreeMap::new();
        m2.insert("acc".into(), 0.85);
        setup_two_branches(store.as_ref(), dir.path(), &suite, &suite, m1, m2);
        // Both parents start with evidence_refs = None (default).

        let plan = prepare_merge(store.as_ref(), "feature", None, None).unwrap();
        assert_eq!(plan.evidence_refs, None);

        let prog = MorphObject::Blob(Blob {
            kind: "p".into(),
            content: serde_json::json!({}),
        });
        let prog_hash = store.put(&prog).unwrap();
        let mut merged = BTreeMap::new();
        merged.insert("acc".into(), 0.92);
        let h = execute_merge(
            store.as_ref(),
            &plan,
            &prog_hash,
            merged,
            "merge".into(),
            None,
            None,
            Some("0.5"),
        )
        .unwrap();
        let commit = match store.get(&h).unwrap() {
            MorphObject::Commit(c) => c,
            _ => panic!("expected commit"),
        };
        assert_eq!(commit.evidence_refs, None);
    }

    #[test]
    fn format_plan_contains_expected_sections() {
        let (dir, store) = setup_repo();
        let suite = make_suite(vec![EvalMetric::new("acc", "mean", 0.0)]);
        let mut m1 = BTreeMap::new();
        m1.insert("acc".into(), 0.9);
        let mut m2 = BTreeMap::new();
        m2.insert("acc".into(), 0.85);
        setup_two_branches(store.as_ref(), dir.path(), &suite, &suite, m1, m2);

        let plan = prepare_merge(store.as_ref(), "feature", None, None).unwrap();
        let text = plan.format_plan();
        assert!(text.contains("Merge plan"), "should have header");
        assert!(
            text.contains(&plan.head_hash.to_string()),
            "should have head hash"
        );
        assert!(
            text.contains(&plan.other_hash.to_string()),
            "should have other hash"
        );
        assert!(text.contains("Reference bar"), "should have reference bar");
        assert!(text.contains(">= 0.9"), "should show reference bar value");
        assert!(
            text.contains("Retired metrics: none"),
            "should show no retired metrics"
        );
    }

    fn metrics(pairs: &[(&str, f64)]) -> BTreeMap<String, f64> {
        pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect()
    }

    fn minimize(names: &[&str]) -> BTreeMap<String, String> {
        names
            .iter()
            .map(|n| (n.to_string(), "minimize".to_string()))
            .collect()
    }

    #[test]
    fn a_worse_candidate_is_a_regression_and_a_better_one_is_not() {
        let main = metrics(&[("features_shipped", 13.0)]);
        let none = BTreeMap::new();

        let worse = regressions_against(
            &metrics(&[("features_shipped", 11.0)]),
            "cheaper-model",
            &main,
            "main",
            &none,
            &[],
            MissingScores::AreRegressions,
        );
        assert_eq!(worse.len(), 1);
        assert_eq!(
            worse[0].to_string(),
            "features_shipped: cheaper-model 11, main 13 (need >= 13)"
        );

        for score in [13.0, 14.0] {
            let fine = regressions_against(
                &metrics(&[("features_shipped", score)]),
                "better-model",
                &main,
                "main",
                &none,
                &[],
                MissingScores::AreRegressions,
            );
            assert!(fine.is_empty(), "{score} is not worse than 13");
        }
    }

    #[test]
    fn direction_decides_what_worse_means() {
        let main = metrics(&[("latency_ms", 100.0)]);
        let dirs = minimize(&["latency_ms"]);

        let slower = regressions_against(
            &metrics(&[("latency_ms", 140.0)]),
            "feature",
            &main,
            "main",
            &dirs,
            &[],
            MissingScores::AreRegressions,
        );
        assert_eq!(
            slower[0].to_string(),
            "latency_ms: feature 140, main 100 (need <= 100)"
        );

        let faster = regressions_against(
            &metrics(&[("latency_ms", 80.0)]),
            "feature",
            &main,
            "main",
            &dirs,
            &[],
            MissingScores::AreRegressions,
        );
        assert!(faster.is_empty());
    }

    #[test]
    fn a_missing_score_counts_only_when_the_rule_says_so() {
        let main = metrics(&[("features_shipped", 13.0), ("pass_rate", 1.0)]);
        let candidate = metrics(&[("features_shipped", 13.0)]);
        let none = BTreeMap::new();

        let strict = regressions_against(
            &candidate,
            "merged",
            &main,
            "main",
            &none,
            &[],
            MissingScores::AreRegressions,
        );
        assert_eq!(strict.len(), 1);
        assert_eq!(
            strict[0].to_string(),
            "pass_rate: merged has no score, main 1"
        );

        let lenient = regressions_against(
            &candidate,
            "feature",
            &main,
            "main",
            &none,
            &[],
            MissingScores::OnlyIfRequired(&[]),
        );
        assert!(lenient.is_empty(), "an unscored metric is no claim");

        let required = ["pass_rate".to_string()];
        let policy = regressions_against(
            &candidate,
            "feature",
            &main,
            "main",
            &none,
            &[],
            MissingScores::OnlyIfRequired(&required),
        );
        assert_eq!(policy.len(), 1, "policy requires pass_rate");
    }

    #[test]
    fn a_retired_metric_is_never_a_regression() {
        let found = regressions_against(
            &metrics(&[("old_metric", 0.1)]),
            "feature",
            &metrics(&[("old_metric", 0.9)]),
            "main",
            &BTreeMap::new(),
            &["old_metric".to_string()],
            MissingScores::AreRegressions,
        );
        assert!(found.is_empty());
    }

    /// The suites `morph eval add` builds declare no metrics. Scores
    /// reach commits through `morph certify`. The gate must still see
    /// them: it once skipped every metric the suite did not declare.
    #[test]
    fn the_gate_checks_scores_even_when_the_suite_declares_no_metrics() {
        let (dir, store) = setup_repo();
        let empty = make_suite(vec![]);
        setup_two_branches(
            store.as_ref(),
            dir.path(),
            &empty,
            &empty,
            metrics(&[("pass_rate", 1.0)]),
            metrics(&[("pass_rate", 0.75)]),
        );
        let plan = prepare_merge(store.as_ref(), "feature", None, None).unwrap();

        assert_eq!(plan.reference_bar, metrics(&[("pass_rate", 1.0)]));

        // The incoming branch is worse than the current one.
        let incoming = plan.incoming_regressions(&[]);
        assert_eq!(incoming.len(), 1);
        assert_eq!(
            incoming[0].to_string(),
            "pass_rate: feature 0.75, main 1 (need >= 1)"
        );

        // A merged result below either parent is rejected.
        let merged = plan.check_dominance(&metrics(&[("pass_rate", 0.25)]));
        assert!(!merged.passed);
        // One that matches the better parent passes.
        assert!(plan.check_dominance(&metrics(&[("pass_rate", 1.0)])).passed);
    }

    #[test]
    fn merging_a_better_branch_is_not_blocked() {
        let (dir, store) = setup_repo();
        let empty = make_suite(vec![]);
        setup_two_branches(
            store.as_ref(),
            dir.path(),
            &empty,
            &empty,
            metrics(&[("features_shipped", 11.0)]),
            metrics(&[("features_shipped", 13.0)]),
        );
        let plan = prepare_merge(store.as_ref(), "feature", None, None).unwrap();

        assert!(plan.incoming_regressions(&[]).is_empty());
    }

    #[test]
    fn a_metric_outside_the_suite_can_be_retired() {
        let (dir, store) = setup_repo();
        let empty = make_suite(vec![]);
        setup_two_branches(
            store.as_ref(),
            dir.path(),
            &empty,
            &empty,
            metrics(&[("pass_rate", 1.0)]),
            metrics(&[("pass_rate", 0.5)]),
        );
        let retired = ["pass_rate".to_string()];

        let plan = prepare_merge(store.as_ref(), "feature", None, Some(&retired)).unwrap();

        assert!(plan.incoming_regressions(&[]).is_empty());
        assert!(plan.reference_bar.is_empty());
    }
}
