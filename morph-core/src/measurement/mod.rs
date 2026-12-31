//! Immutable evidence for observations and comparisons. Identifiers are
//! supplied by the evaluator. Morph records them without inspecting the
//! machine, expanding paths, or reading environment variables.
use crate::objects::{Commit, EvalSuite};
use crate::{Hash, MorphError, MorphObject, Store};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

mod comparison;
mod history;
pub use comparison::{Comparison, Parent, Retirement, Status};
pub use history::{audit, latest, Certifications};

pub type Values = BTreeMap<String, f64>;
pub type Scores = BTreeMap<String, Score>;
type Labels = BTreeMap<String, String>;
type Result<T> = std::result::Result<T, MorphError>;

/// Identifiers should be immutable, e.g. the revision of a benchmark,
/// a fixture manifest digest and a runner image digest.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Spec {
    pub protocol: String,
    pub fixtures: String,
    pub environment: String,
    pub units: Labels,
    #[serde(default)]
    pub denominators: BTreeMap<String, u64>,
    #[serde(default)]
    pub directions: Labels,
    #[serde(default)]
    pub aggregations: Labels,
}

impl Spec {
    fn validate(&self, values: &Values) -> Result<()> {
        if values.is_empty() {
            return Err(MorphError::Other(
                "measurement requires observed metrics".into(),
            ));
        }
        for (key, value) in [
            ("protocol", &self.protocol),
            ("fixtures", &self.fixtures),
            ("environment", &self.environment),
        ] {
            if value.trim().is_empty() {
                return Err(MorphError::Other(format!("measurement requires {key}")));
            }
        }
        for name in values.keys() {
            if name.trim().is_empty() || self.units.get(name).is_none_or(|s| s.trim().is_empty()) {
                return Err(MorphError::Other(format!(
                    "measurement requires a unit for {name:?}"
                )));
            }
        }
        for (key, dir) in &self.directions {
            if !matches!(dir.as_str(), "maximize" | "minimize") {
                return Err(MorphError::Other(format!(
                    "invalid direction {dir} for {key}"
                )));
            }
        }
        for (key, n) in &self.denominators {
            if *n == 0 {
                return Err(MorphError::Other(format!(
                    "denominator for {key} must be positive"
                )));
            }
        }
        for (key, agg) in &self.aggregations {
            if agg.trim().is_empty() {
                return Err(MorphError::Other(format!("empty aggregation for {key}")));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Source {
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<Hash>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub certification: Option<Hash>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suite: Option<String>,
}

impl Source {
    pub fn new(kind: &str) -> Self {
        Self {
            kind: kind.into(),
            run: None,
            runner: None,
            certification: None,
            suite: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Score {
    pub value: f64,
    pub protocol: Option<String>,
    pub fixtures: Option<String>,
    pub environment: Option<String>,
    pub unit: Option<String>,
    pub direction: Option<String>,
    pub aggregation: Option<String>,
    pub denominator: Option<u64>,
    pub source: Source,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Evidence {
    pub version: u32,
    pub scores: Scores,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comparison: Option<Comparison>,
}

fn definition(
    name: &str,
    key: &str,
    provided: Option<&String>,
    declared: Option<&String>,
) -> Result<Option<String>> {
    if provided.is_some() && declared.is_some() && provided != declared {
        return Err(MorphError::Other(format!(
            "incomparable metric {name} has a conflicting {key}"
        )));
    }
    Ok(provided.or(declared).cloned())
}

impl Evidence {
    /// Record each observation with its own context. A later certification
    /// can replace a subset and keep the original sources of the other keys.
    pub fn record(
        values: &Values,
        spec: Option<&Spec>,
        suite: Option<&EvalSuite>,
        source: Source,
    ) -> Result<Self> {
        if let Some(s) = spec {
            s.validate(values)?;
        }
        let mut scores = Scores::new();
        for (key, &value) in values {
            if !value.is_finite() {
                return Err(MorphError::Other(format!("non-finite score for {key}")));
            }
            let declared = suite.and_then(|s| s.metrics.iter().find(|m| &m.name == key));
            let direction = definition(
                key,
                "direction",
                spec.and_then(|s| s.directions.get(key)),
                declared.map(|m| &m.direction),
            )?;
            let aggregation = definition(
                key,
                "aggregation",
                spec.and_then(|s| s.aggregations.get(key)),
                declared.map(|m| &m.aggregation),
            )?;
            let mut unit = spec.and_then(|s| s.units.get(key)).cloned();
            let mut denominator = spec.and_then(|s| s.denominators.get(key)).copied();
            // The standard runner parsers compute pass_rate over tests_total.
            // A raw metric called "pass_rate" need not share this convention.
            if source.run.is_some() && source.runner.is_some() {
                if key == "pass_rate" {
                    let n = values
                        .get("tests_total")
                        .copied()
                        .filter(|n| *n > 0. && n.fract() == 0. && *n < u64::MAX as f64)
                        .map(|n| n as u64);
                    if n.is_some() && denominator.is_some() && denominator != n {
                        return Err(MorphError::Other(
                            "pass_rate denominator differs from tests_total".into(),
                        ));
                    }
                    denominator = denominator.or(n);
                    unit.get_or_insert_with(|| "ratio".into());
                } else if key.starts_with("tests_") {
                    unit.get_or_insert_with(|| "tests".into());
                } else if key == "wall_time_secs" {
                    unit.get_or_insert_with(|| "seconds".into());
                }
            }
            scores.insert(
                key.clone(),
                Score {
                    value,
                    protocol: spec.map(|s| s.protocol.clone()),
                    fixtures: spec.map(|s| s.fixtures.clone()),
                    environment: spec.map(|s| s.environment.clone()),
                    unit,
                    direction,
                    aggregation,
                    denominator,
                    source: source.clone(),
                },
            );
        }
        Ok(Self {
            version: 1,
            scores,
            comparison: None,
        })
    }

    pub fn values(&self) -> Values {
        values(&self.scores)
    }

    /// Keep exactly the stored parent inputs across subsequent certifications.
    pub fn against(mut self, original: Option<&Comparison>) -> Self {
        if let Some(comp) = original {
            self.comparison = Some(comp.evaluate(&self.scores));
        }
        self
    }

    pub fn check_comparable(&self) -> Result<()> {
        if let Some(c) = &self.comparison {
            c.check_comparable()?;
        }
        Ok(())
    }
}

fn values(scores: &Scores) -> Values {
    scores.iter().map(|(k, s)| (k.clone(), s.value)).collect()
}

#[derive(Default)]
pub struct Input<'a> {
    pub spec: Option<&'a Spec>,
    pub run: Option<Hash>,
}

/// Build before Git moves. Only name a run when it actually provided the
/// scores. A manually supplied override retains its own source identity.
pub fn for_commit(
    store: &dyn Store,
    metrics: &Values,
    spec: Option<&Spec>,
    suite: Option<&Hash>,
    scored_run: Option<Hash>,
) -> Result<Option<Box<Evidence>>> {
    if metrics.is_empty() && spec.is_none() {
        return Ok(None);
    }
    let mut source = Source::new("inline");
    if let Some(h) = scored_run {
        let MorphObject::Run(run) = store.get(&h)? else {
            return Err(MorphError::Other(format!("score source {h} is not a run")));
        };
        if &run.metrics != metrics {
            return Err(MorphError::Other(format!("metrics differ from run {h}")));
        }
        source.kind = "run".into();
        source.run = Some(h);
        if run.environment.model == "test-runner" {
            source.runner = Some(run.environment.version);
        }
    }
    let suite = suite
        .map(|h| {
            source.suite = Some(h.to_string());
            match store.get(h)? {
                MorphObject::EvalSuite(s) => Ok(s),
                _ => Err(MorphError::Other(format!("{h} is not an eval suite"))),
            }
        })
        .transpose()?;
    Evidence::record(metrics, spec, suite.as_ref(), source)
        .map(Box::new)
        .map(Some)
}
