//! Human formatting for the prompt-history API.
use crate::{get_store, resolve_obj_hash};
use anyhow::{bail, Result};
use morph_core::{
    named,
    prompt::{self, at, from_commit},
    Hash, MorphObject,
};
use std::{io::Write, path::Path};

pub(crate) fn show(
    verbose: bool,
    reference: &str,
    upgrade: bool,
    json: bool,
    all: bool,
    manifest: bool,
    recorded: bool,
) -> Result<()> {
    let (root, mut store) = get_store(verbose)?;
    let dir = root.join(".morph");
    if upgrade {
        morph_core::migrate_to_latest(&dir)?;
        store = morph_core::open_store(&dir)?;
    }
    if manifest {
        let entries = named::read(store.as_ref(), resolve_obj_hash(store.as_ref(), reference)?)?;
        return crate::print_json(&named::manifest(store.as_ref(), &entries)?);
    }
    let snapshot = at(store.as_ref(), &dir, reference, recorded)?;
    let show_all = !snapshot.recording || all;
    let prompts = snapshot.prompts;
    if json {
        return crate::print_json(&prompts);
    }
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    if show_all && (prompts.len() > 1 || prompts.first().is_some_and(|p| p.name.is_some())) {
        for p in prompts {
            writeln!(
                out,
                "--- {}{}\n{}",
                p.name
                    .as_ref()
                    .map(|n| format!("{n}  "))
                    .unwrap_or_default(),
                p.hash
                    .map(|h| h.to_string())
                    .unwrap_or_else(|| "trace only".into()),
                p.text
            )?;
        }
    } else if let Some(p) = prompts.last() {
        out.write_all(p.text.as_bytes())?;
    }
    out.flush()?;
    Ok(())
}

pub(crate) fn log(
    verbose: bool,
    reference: &str,
    max_count: Option<usize>,
    json: bool,
) -> Result<()> {
    let (_, store) = get_store(verbose)?;
    let store = store.as_ref();
    let mut current = if reference == "HEAD" {
        morph_core::resolve_head(store)?
    } else {
        Some(resolve_obj_hash(store, reference)?)
    };
    // A history may contain many megabytes per turn. Write each commit
    // as we visit it instead of retaining every prompt in the repository.
    let mut out = std::io::stdout().lock();
    if json {
        write!(out, "{{\"commits\":[")?;
    }
    let mut count = 0;
    while let Some(hash) = current {
        if max_count == Some(count) {
            break;
        }
        let MorphObject::Commit(c) = store.get(&hash)? else {
            bail!("expected a commit at {hash}");
        };
        current = c.parents.first().map(|s| Hash::from_hex(s)).transpose()?;
        let prompts = from_commit(store, &c, false)?;
        if prompts.is_empty() {
            continue;
        }
        count += 1;
        if json {
            if count > 1 {
                write!(out, ",")?;
            }
            serde_json::to_writer(
                &mut out,
                &serde_json::json!({
                    "hash": hash, "git_origin_sha": c.git_origin_sha, "message": c.message,
                    "timestamp": c.timestamp, "pipeline": c.pipeline, "prompts": prompts,
                }),
            )?;
        } else {
            writeln!(
                out,
                "{}  {}",
                hash.short(),
                c.message.lines().next().unwrap_or_default()
            )?;
            for p in prompts {
                let label = p
                    .hash
                    .map(|h| h.short())
                    .unwrap_or_else(|| "trace   ".into());
                let subject = p.text.trim().lines().next().unwrap_or_default();
                let mut preview = subject.chars().take(96).collect::<String>();
                if preview.len() < p.text.trim().len() {
                    preview.push('…');
                }
                if let Some(name) = p.name {
                    writeln!(out, "  {label}  {name}  {preview}")?;
                } else {
                    writeln!(out, "  {label}  {preview}")?;
                }
            }
        }
    }
    if json {
        writeln!(out, "],\"count\":{count}}}")?;
    }
    Ok(())
}

pub(crate) fn diff(verbose: bool, from: &str, to: &str, recorded: bool, json: bool) -> Result<()> {
    let (root, store) = get_store(verbose)?;
    let lookup = |reference: &str| at(store.as_ref(), &root.join(".morph"), reference, recorded);
    let result = prompt::diff(lookup(from)?, lookup(to)?);
    if json {
        serde_json::to_writer(std::io::stdout().lock(), &result)?;
        println!();
    } else if result.changed {
        let prompt::Diff {
            from: before,
            to: after,
            changes,
            ..
        } = result;
        println!("--- {from}\n+++ {to}");
        for change in changes {
            let label = change
                .name
                .unwrap_or_else(|| format!("prompt {}", change.to.or(change.from).unwrap() + 1));
            println!("@@ {label} @@");
            if change.moved {
                println!(
                    "moved from {} to {}",
                    change.from.unwrap() + 1,
                    change.to.unwrap() + 1
                );
            }
            if change.kind == "moved" {
                continue;
            }
            let old = change.from.map(|i| before[i].text.as_str());
            let new = change.to.map(|i| after[i].text.as_str());
            for (mark, text) in [('-', old), ('+', new)] {
                if let Some(text) = text {
                    for line in text.split_inclusive('\n') {
                        print!("{mark}{line}");
                    }
                    if !text.ends_with('\n') {
                        println!("\n\\ No newline at end of prompt");
                    }
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn write(verbose: bool, path: &Path, json: bool) -> Result<()> {
    let (_, store) = get_store(verbose)?;
    let source: Vec<named::Instruction> = if path == Path::new("-") {
        serde_json::from_reader(std::io::stdin().lock())?
    } else {
        serde_json::from_slice(&std::fs::read(path)?)?
    };
    let (pipeline, prompts) = named::write(store.as_ref(), &source)?;
    if json {
        println!(
            "{}",
            serde_json::json!({"pipeline":pipeline,"prompts":prompts})
        );
    } else {
        println!("{pipeline}");
    }
    Ok(())
}

pub(crate) fn merge(verbose: bool, refs: [&str; 3], json: bool) -> Result<()> {
    let (_, store) = get_store(verbose)?;
    let store = store.as_ref();
    let read = |s| -> Result<_> { Ok(named::read(store, resolve_obj_hash(store, s)?)?) };
    let [base, ours, theirs] = refs.map(read);
    let result = named::merge(&base?, &ours?, &theirs?);
    if result.clean() {
        let id = result.store(store)?;
        if !json {
            println!("{id}");
        }
    }
    if json {
        println!("{}", result.report(store)?);
    }
    if !result.clean() {
        bail!(result.description());
    }
    Ok(())
}
