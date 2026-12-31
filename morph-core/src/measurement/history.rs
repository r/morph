use super::*;
use crate::objects::Annotation;

/// The latest whole-commit observation per target, frozen for one read.
/// Build once per history walk, comparison or gate decision.
#[derive(Default)]
pub struct Certifications(BTreeMap<String, (Hash, Annotation)>);

impl Certifications {
    pub fn load(store: &dyn Store) -> Result<Self> {
        let mut index = Self::default();
        for hash in store.list(crate::ObjectType::Annotation)? {
            let MorphObject::Annotation(ann) = store.get(&hash)? else {
                continue;
            };
            if ann.kind != "certification" || ann.target_sub.is_some() {
                continue;
            }
            if let Some((prev_hash, prev)) = index.0.get(&ann.target) {
                // Compare timestamps as instants even when imported producers
                // use different offsets. Break ties identically across stores.
                let order = match (
                    chrono::DateTime::parse_from_rfc3339(&ann.timestamp),
                    chrono::DateTime::parse_from_rfc3339(&prev.timestamp),
                ) {
                    (Ok(a), Ok(b)) => a.cmp(&b),
                    (Ok(_), Err(_)) => std::cmp::Ordering::Greater,
                    (Err(_), Ok(_)) => std::cmp::Ordering::Less,
                    _ => ann.timestamp.cmp(&prev.timestamp),
                };
                if !order
                    .then_with(|| hash.as_bytes().cmp(prev_hash.as_bytes()))
                    .is_gt()
                {
                    continue;
                }
            }
            index.0.insert(ann.target.clone(), (hash, ann));
        }
        Ok(index)
    }

    pub fn annotation(&self, at: &Hash) -> Option<&Annotation> {
        self.0.get(&at.to_string()).map(|(_, ann)| ann)
    }

    fn certified(&self, at: &Hash) -> Result<Option<Evidence>> {
        let Some((hash, ann)) = self.0.get(&at.to_string()) else {
            return Ok(None);
        };
        let invalid =
            |msg: &str| MorphError::Serialization(format!("invalid certification {hash} ({msg})"));
        let metrics = ann
            .data
            .get("metrics")
            .map(Values::deserialize)
            .transpose()
            .map_err(|_| invalid("invalid metrics"))?
            .unwrap_or_default();
        if let Some(value) = ann.data.get("result") {
            let result = crate::policy::CertificationResult::deserialize(value)
                .map_err(|_| invalid("invalid result"))?;
            if result.commit != ann.target
                || result.metrics_provided != metrics
                || ann.data.get("passed").and_then(|v| v.as_bool()) != Some(result.passed)
                || result.passed != result.failures.is_empty()
            {
                return Err(invalid("result disagrees with annotation"));
            }
        } else if ann.data.contains_key("passed") {
            return Err(invalid("verdict without a certification result"));
        }
        let mut evidence = if let Some(value) = ann.data.get("evidence") {
            let e = Evidence::deserialize(value).map_err(|_| invalid("invalid evidence"))?;
            if e.version != 1 || e.values() != metrics {
                return Err(invalid(
                    "evidence disagrees with metrics or has an unknown version",
                ));
            }
            e
        } else {
            let mut src = Source::new("certification");
            src.runner = ann
                .data
                .get("runner")
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            src.suite = ann
                .data
                .get("eval_suite")
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            Evidence::record(&metrics, None, None, src)?
        };
        // A later measurement supplies the observed values. It cannot
        // replace the parent records fixed by the commit.
        evidence.comparison = None;
        for score in evidence.scores.values_mut() {
            score.source.certification = Some(*hash);
        }
        Ok(Some(evidence))
    }

    pub fn effective_metrics(&self, at: &Hash, commit: &Commit) -> Result<Values> {
        let mut metrics = commit.eval_contract.observed_metrics.clone();
        if let Some(cert) = self.certified(at)? {
            metrics.extend(cert.values());
        }
        Ok(metrics)
    }

    /// The result is one observation, never a composite assembled from
    /// unrelated runs. History also exposes per-key effective values,
    /// preserving inline metrics that the latest annotation did not cover.
    pub(crate) fn observations(
        &self,
        store: &dyn Store,
        at: &Hash,
        commit: &Commit,
    ) -> Result<(Evidence, Scores)> {
        let original = inline(store, commit)?;
        let cert = self.certified(at)?;
        let mut effective = original.scores.clone();
        let observation = match cert {
            Some(cert) => {
                effective.extend(cert.scores.clone());
                cert.against(original.comparison.as_ref())
            }
            None => original,
        };
        Ok((observation, effective))
    }

    /// First measured commit on this branch. Exclude the common base on
    /// the incoming walk, so shared measurements aren't counted twice.
    pub fn latest(&self, store: &dyn Store, tip: Hash, stop_at: Option<Hash>) -> Result<Parent> {
        let mut at = tip;
        for _ in 0..crate::policy::SCORE_LOOKBACK {
            if Some(at) == stop_at {
                break;
            }
            let MorphObject::Commit(c) = store.get(&at)? else {
                break;
            };
            let (_, scores) = self.observations(store, &at, &c)?;
            if !scores.is_empty() {
                return Ok(Parent {
                    tip,
                    measured_at: Some(at),
                    scores,
                });
            }
            let Some(parent) = c.parents.first() else {
                break;
            };
            at = Hash::from_hex(parent)?;
        }
        Ok(Parent {
            tip,
            measured_at: None,
            scores: Scores::new(),
        })
    }
}

fn inline(store: &dyn Store, c: &Commit) -> Result<Evidence> {
    if let Some(evidence) = &c.eval_contract.evidence {
        if evidence.version != 1 || evidence.values() != c.eval_contract.observed_metrics {
            return Err(MorphError::Serialization(
                "invalid inline measurement version or scores".into(),
            ));
        }
        let mut result = (**evidence).clone();
        if let Some(comp) = &evidence.comparison {
            result.comparison = Some(comp.evaluate(&result.scores));
        }
        return Ok(result);
    }
    let mut source = Source::new("legacy");
    source.suite = Some(c.eval_contract.suite.clone());
    let suite = if c.eval_contract.observed_metrics.is_empty() {
        None
    } else {
        crate::commit::load_eval_suite(store, &c.eval_contract.suite).ok()
    };
    Evidence::record(
        &c.eval_contract.observed_metrics,
        None,
        suite.as_ref(),
        source,
    )
}

/// Latest observation against the original comparison. Missing historical
/// inputs are never reconstructed from today's parent annotations.
pub fn audit(store: &dyn Store, hash: &Hash) -> Result<Evidence> {
    let MorphObject::Commit(commit) = store.get(hash)? else {
        return Err(MorphError::Other(format!("{hash} is not a commit")));
    };
    Ok(Certifications::load(store)?
        .observations(store, hash, &commit)?
        .0)
}

pub fn latest(store: &dyn Store, tip: Hash, stop_at: Option<Hash>) -> Result<Parent> {
    Certifications::load(store)?.latest(store, tip, stop_at)
}
