use crate::{get_store, resolve_obj_hash};
use morph_core::measurement::{audit, Scores, Spec};
use std::path::{Path, PathBuf};

pub fn read(path: Option<PathBuf>) -> anyhow::Result<Option<Spec>> {
    let Some(path) = path else { return Ok(None) };
    let spec = if path == Path::new("-") {
        serde_json::from_reader(std::io::stdin().lock())
    } else {
        serde_json::from_reader(std::io::BufReader::new(std::fs::File::open(path)?))
    };
    Ok(Some(spec.map_err(|e| {
        anyhow::anyhow!("invalid --measurement JSON ({e})")
    })?))
}

fn print_scores(scores: &Scores) {
    for (name, score) in scores {
        let mut details = vec![];
        for (label, value) in [
            ("protocol", score.protocol.as_deref()),
            ("fixtures", score.fixtures.as_deref()),
            ("environment", score.environment.as_deref()),
            ("runner", score.source.runner.as_deref()),
            ("aggregation", score.aggregation.as_deref()),
        ] {
            if let Some(value) = value {
                details.push(format!("{label}={value}"));
            }
        }
        if let Some(n) = score.denominator {
            details.push(format!("denominator={n}"));
        }
        if let Some(h) = score.source.run {
            details.push(format!("run={h}"));
        }
        if let Some(h) = score.source.certification {
            details.push(format!("certification={h}"));
        }
        println!(
            "  {name}  {} {}  ({})",
            score.value,
            score.unit.as_deref().unwrap_or(""),
            score.source.kind
        );
        if !details.is_empty() {
            println!("    {}", details.join("  "));
        }
    }
}

pub fn show(verbose: bool, revision: &str, json: bool) -> anyhow::Result<()> {
    let (_, store) = get_store(verbose)?;
    let hash = resolve_obj_hash(store.as_ref(), revision)?;
    let record = audit(store.as_ref(), &hash)?;
    if json {
        crate::print_json(&record)?;
        return Ok(());
    }
    println!("commit {hash}");
    if let Some(comp) = record.comparison {
        println!("comparison  {}", comp.status.as_str());
        for (label, p) in [("head", comp.head), ("other", comp.other)] {
            println!("\n{label} {}", p.tip);
            if let Some(at) = p.measured_at {
                if at != p.tip {
                    println!("  measured at {at}");
                }
            }
            print_scores(&p.scores);
        }
        if !comp.targets.is_empty() {
            println!("\nTargets");
            for (name, value) in comp.targets {
                let op = if comp.directions.get(&name).is_some_and(|d| d == "minimize") {
                    "<="
                } else {
                    ">="
                };
                println!("  {name} {op} {value}");
            }
        }
        for r in comp.retirements {
            println!(
                "  retired {} by {} ({})",
                r.metric,
                r.author.as_deref().unwrap_or("unknown"),
                r.reason.as_deref().unwrap_or("no reason supplied")
            );
        }
        for issue in comp.issues {
            println!("  {issue}");
        }
    } else {
        println!("No comparison recorded");
    }
    if record.scores.is_empty() {
        println!("\nNo observed scores");
    } else {
        println!("\nObserved");
        print_scores(&record.scores);
    }
    Ok(())
}
