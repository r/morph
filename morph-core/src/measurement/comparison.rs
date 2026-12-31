use super::*;
use std::collections::BTreeSet;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Parent {
    pub tip: Hash,
    pub measured_at: Option<Hash>,
    pub scores: Scores,
}

impl Parent {
    pub fn values(&self) -> Values {
        values(&self.scores)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Retirement {
    pub metric: String,
    pub author: Option<String>,
    pub reason: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Unmeasured,
    Incomparable,
    Incomplete,
    Regression,
    NoTargets,
    Unverified,
    MeetsTargets,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unmeasured => "unmeasured",
            Self::Incomparable => "incomparable",
            Self::Incomplete => "incomplete",
            Self::Regression => "regression",
            Self::NoTargets => "no_targets",
            Self::Unverified => "unverified",
            Self::MeetsTargets => "meets_targets",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Comparison {
    pub head: Parent,
    pub other: Parent,
    pub targets: Values,
    pub directions: Labels,
    pub retirements: Vec<Retirement>,
    /// Pinned parent conflicts persist when the result is measured again.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub conflicts: BTreeMap<String, Vec<String>>,
    pub issues: Vec<String>,
    pub status: Status,
}

impl Score {
    fn verified(&self) -> bool {
        self.protocol.is_some()
            && self.fixtures.is_some()
            && self.unit.is_some()
            && self.environment.is_some()
    }

    fn differences(&self, other: &Self) -> Vec<&'static str> {
        let mut fields = vec![];
        // Unknown legacy context cannot validate an explicit measurement.
        // Two legacy records can still disagree on a known field.
        let strict = self.protocol.is_some() || other.protocol.is_some();
        macro_rules! compare {
            ($field:ident) => {
                if (strict || (self.$field.is_some() && other.$field.is_some()))
                    && self.$field != other.$field
                {
                    fields.push(stringify!($field));
                }
            };
        }
        compare!(protocol);
        compare!(fixtures);
        compare!(environment);
        compare!(unit);
        compare!(aggregation);
        compare!(denominator);
        fields
    }
}

impl Comparison {
    pub fn parents(store: &dyn Store, head: Hash, other: Hash, base: Option<Hash>) -> Result<Self> {
        let certs = Certifications::load(store)?;
        Ok(Self {
            head: certs.latest(store, head, None)?,
            other: certs.latest(store, other, base)?,
            conflicts: BTreeMap::new(),
            targets: Values::new(),
            directions: Labels::new(),
            retirements: vec![],
            issues: vec![],
            status: Status::Unmeasured,
        })
    }

    /// Compute the coordinate-wise target only for metrics that share a
    /// meaning. Directions can come from a recorded score, suite or policy.
    /// Contradictions are errors, never silent changes to the ordering.
    pub fn plan(mut self, suite: &EvalSuite, policy: &Labels, retired: &[String]) -> Self {
        self.retirements = retired
            .iter()
            .map(|name| Retirement {
                metric: name.clone(),
                author: None,
                reason: None,
            })
            .collect();
        self.directions = suite
            .metrics
            .iter()
            .map(|m| (m.name.clone(), m.direction.clone()))
            .collect();
        self.conflicts.clear();
        self.issues.clear();
        self.targets.clear();
        let names: BTreeSet<_> = self
            .head
            .scores
            .keys()
            .chain(self.other.scores.keys())
            .collect();
        for key in names {
            if retired.contains(key) {
                continue;
            }
            let head = self.head.scores.get(key);
            let other = self.other.scores.get(key);
            let mut mismatch = match (head, other) {
                (Some(a), Some(b)) => a.differences(b),
                _ => vec![],
            };
            let directions: BTreeSet<_> = [
                head.and_then(|m| m.direction.as_deref()),
                other.and_then(|m| m.direction.as_deref()),
                self.directions.get(key).map(String::as_str),
                policy.get(key).map(String::as_str),
            ]
            .into_iter()
            .flatten()
            .collect();
            let dir = directions.first().copied().unwrap_or("maximize");
            if directions.len() > 1 || !matches!(dir, "minimize" | "maximize") {
                mismatch.push("direction");
            }
            if !mismatch.is_empty() {
                self.conflicts.insert(
                    key.clone(),
                    mismatch.into_iter().map(str::to_owned).collect(),
                );
                continue;
            }
            let value = head
                .into_iter()
                .chain(other)
                .map(|s| s.value)
                .reduce(if dir == "minimize" {
                    f64::min
                } else {
                    f64::max
                })
                .expect("metric was present on a parent");
            self.targets.insert(key.clone(), value);
            self.directions.insert(key.clone(), dir.to_owned());
        }
        self.issues = self.parent_issues();
        self.status = if self.issues.is_empty() {
            Status::Unmeasured
        } else {
            Status::Incomparable
        };
        self
    }

    fn parent_issues(&self) -> Vec<String> {
        self.conflicts
            .iter()
            .map(|(key, reasons)| {
                format!(
                    "incomparable metric {key} ({} mismatch)",
                    reasons.join(", ")
                )
            })
            .collect()
    }

    pub fn attribute(mut self, author: &str, reason: Option<&str>) -> Self {
        for decision in &mut self.retirements {
            decision.author = Some(author.to_owned());
            decision.reason = reason.map(str::to_owned);
        }
        self
    }

    /// Re-evaluate only the result. Never re-read an ancestor, current
    /// suite, or policy while interpreting a historical comparison.
    pub fn evaluate(&self, scores: &Scores) -> Self {
        let mut checked = self.clone();
        // Keep parent incompatibilities across certifications. Candidate
        // failures refer to the old observation and must be evaluated anew.
        checked.issues = self.parent_issues();
        let mut incompatible = !checked.issues.is_empty();
        let mut unverified = false;
        let mut incomplete = false;
        let mut regression = false;
        for (key, &target) in &self.targets {
            let Some(score) = scores.get(key) else {
                if !scores.is_empty() {
                    checked.issues.push(format!("missing score for {key}"));
                    incomplete = true;
                }
                continue;
            };
            let dir = self
                .directions
                .get(key)
                .map(String::as_str)
                .unwrap_or("maximize");
            let mut mismatch = BTreeSet::new();
            for parent in [&self.head, &self.other] {
                if let Some(original) = parent.scores.get(key) {
                    mismatch.extend(original.differences(score));
                    unverified |= !original.verified() || !score.verified();
                }
            }
            if score.direction.as_ref().is_some_and(|d| d != dir) {
                mismatch.insert("direction");
            }
            if !mismatch.is_empty() {
                incompatible = true;
                checked.issues.push(format!(
                    "incomparable result for {key} ({} mismatch)",
                    mismatch.into_iter().collect::<Vec<_>>().join(", ")
                ));
                continue;
            }
            let minimize = dir == "minimize";
            if (minimize && score.value > target) || (!minimize && score.value < target) {
                regression = true;
                checked.issues.push(format!(
                    "regression in {key}, observed {} (need {} {target})",
                    score.value,
                    if minimize { "<=" } else { ">=" }
                ));
            }
        }
        checked.status = if incompatible {
            Status::Incomparable
        } else if scores.is_empty() {
            Status::Unmeasured
        } else if self.targets.is_empty() {
            Status::NoTargets
        } else if regression {
            Status::Regression
        } else if incomplete {
            Status::Incomplete
        } else if unverified {
            Status::Unverified
        } else {
            Status::MeetsTargets
        };
        checked
    }

    pub fn check_comparable(&self) -> Result<()> {
        if self.status == Status::Incomparable {
            return Err(MorphError::Other(self.issues.join("\n")));
        }
        Ok(())
    }
}
