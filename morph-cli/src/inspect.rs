//! Handlers for the `morph inspect` namespace — the user-facing
//! interface for browsing recorded sessions (Run + Trace pairs) and
//! exporting them as evaluation cases. Introduced in Phase 3 (v0.45)
//! as a consolidation of the older `morph trace`, `morph tap`, and
//! `morph traces` commands; the predecessors were removed in
//! Phase 4.2 (v0.47). The Phase 4.1 (v0.46) `morph run` and
//! flat-`morph eval` aliases this module used to also back were
//! removed in Phase 4.3 (v0.48), along with the deprecation-notice
//! helper that pointed at them.

use crate::cli::InspectCmd;
use crate::resolve_obj_hash;
use anyhow::Result;
use morph_core::store::{ObjectType, Store};
use morph_core::{interchange, FsStore, Hash};
use std::io::{self, Write};

/// Top-level dispatch for `morph inspect <subcommand>`.
pub(crate) fn run_inspect(verbose: bool, sub: InspectCmd) -> Result<()> {
    match sub {
        InspectCmd::Summary { json } => run_summary(verbose, json),
        InspectCmd::Recent { limit, json } => run_recent(verbose, limit, json),
        InspectCmd::Show { hash } => run_show(verbose, &hash),
        InspectCmd::Diagnose { run_hash } => run_diagnose(verbose, &run_hash),
        InspectCmd::Export {
            mode,
            output,
            model,
            agent,
            min_steps,
        } => run_export(verbose, &mode, output.as_deref(), model, agent, min_steps),
        InspectCmd::Stats { trace_hash } => run_stats(verbose, &trace_hash),
        InspectCmd::Preview { run_hash, mode } => run_preview(verbose, &run_hash, &mode),
        InspectCmd::Task { hash } => run_task(verbose, &hash),
        InspectCmd::Target { hash } => run_target(verbose, &hash),
        InspectCmd::Artifact { hash } => run_artifact(verbose, &hash),
        InspectCmd::Semantics { hash } => run_semantics(verbose, &hash),
        InspectCmd::Verification { hash } => run_verification(verbose, &hash),
    }
}

pub(crate) fn run_summary(verbose: bool, json: bool) -> Result<()> {
    let (_repo_root, store) = crate::get_store(verbose)?;
    let summary = morph_core::summarize_repo(store.as_ref())?;
    if json {
        crate::print_json(&summary)?;
        return Ok(());
    }
    // Heading still says "Tap" so users running CI scripts that grep
    // for the marker line don't have to change anything during the
    // alias window. The new heading lands in v0.47 alongside removal
    // of the deprecated commands.
    println!("=== Tap Repository Summary ===\n");
    println!("Runs:           {}", summary.total_runs);
    println!("Traces:         {}", summary.total_traces);
    println!("Total events:   {}", summary.total_events);
    println!("Multi-step:     {}", summary.multi_step_runs);
    println!("Empty response: {}", summary.empty_response_runs);
    println!("With metrics:   {}", summary.runs_with_metrics);
    println!("\nEvent kinds:");
    for (kind, count) in &summary.event_kind_counts {
        println!("  {:<16} {}", kind, count);
    }
    println!("\nModels:");
    for (model, count) in &summary.model_counts {
        println!("  {:<30} {}", model, count);
    }
    println!("\nAgents:");
    for (agent, count) in &summary.agent_counts {
        println!("  {:<20} {}", agent, count);
    }
    if !summary.issues.is_empty() {
        println!("\nIssues:");
        for issue in &summary.issues {
            println!("  ⚠ {}", issue);
        }
    }
    Ok(())
}

pub(crate) fn run_recent(verbose: bool, limit: usize, json: bool) -> Result<()> {
    let (_repo_root, store) = crate::get_store(verbose)?;
    let summaries = morph_core::recent_trace_summaries(store.as_ref(), limit)?;
    if json {
        crate::print_json(&summaries)?;
        return Ok(());
    }
    println!("=== Recent Traces ({} shown) ===\n", summaries.len());
    for s in &summaries {
        let short = &s.run_hash[..12.min(s.run_hash.len())];
        let phase = serde_json::to_string(&s.task_phase).unwrap_or_default();
        let scope = serde_json::to_string(&s.task_scope).unwrap_or_default();
        println!(
            "{} {}  phase={}  scope={}",
            short,
            s.timestamp,
            phase.trim_matches('"'),
            scope.trim_matches('"')
        );
        if !s.target_files.is_empty() {
            println!("  files:   {}", s.target_files.join(", "));
        }
        if !s.target_symbols.is_empty() {
            println!("  symbols: {}", s.target_symbols.join(", "));
        }
        println!("  prompt:  {}\n", s.prompt_preview);
    }
    Ok(())
}

/// `inspect show <hash>` auto-detects what the user gave us:
///
/// - `all` → loop over every Run and print the extracted task.
/// - `<trace_hash>` → print the raw trace events.
/// - `<run_hash>` → print the extracted task structure (model,
///   agent, steps).
///
/// This collapses the two old commands `morph trace show` (events
/// only, errors on a Run) and `morph tap inspect` (task structure,
/// errors on a Trace) into one user-facing command.
pub(crate) fn run_show(verbose: bool, hash: &str) -> Result<()> {
    let (root, _) = crate::get_store(verbose)?;
    let store = FsStore::from_store_version(&root.join(".morph"))?;
    let mut out = io::BufWriter::new(io::stdout().lock());
    let hashes = if hash == "all" {
        store.list(ObjectType::Run)?
    } else {
        vec![resolve_obj_hash(&store, hash)?]
    };
    for id in hashes {
        let (trace, run) = interchange::resolve_trace(&store, id)?;
        if let Some(run) = run {
            writeln!(out, "=== Run {id} ===")?;
            writeln!(
                out,
                "  model: {}  agent: {}  trace: {trace}",
                run.environment.model.escape_debug(),
                run.agent.id.escape_debug()
            )?;
        }
        print_trace_events(&store, trace, &mut out)?;
    }
    out.flush()?;
    Ok(())
}

pub(crate) fn run_diagnose(verbose: bool, run_hash: &str) -> Result<()> {
    let (_repo_root, store) = crate::get_store(verbose)?;
    if run_hash == "all" {
        let hashes = store.list(ObjectType::Run)?;
        let mut total_issues = 0;
        let mut issue_counts: std::collections::BTreeMap<String, usize> =
            std::collections::BTreeMap::new();
        for h in &hashes {
            match morph_core::diagnose_run(store.as_ref(), h) {
                Ok(diag) => {
                    for issue in &diag.issues {
                        total_issues += 1;
                        let key = issue.split(" — ").next().unwrap_or(issue).to_string();
                        *issue_counts.entry(key).or_insert(0) += 1;
                    }
                }
                Err(e) => eprintln!("run {}: {}", h, e),
            }
        }
        println!("=== Tap Diagnostic Summary ({} runs) ===\n", hashes.len());
        println!("Total issues: {}\n", total_issues);
        for (issue, count) in &issue_counts {
            println!("  [{:>3}x] {}", count, issue);
        }
    } else {
        let h = resolve_obj_hash(store.as_ref(), run_hash)?;
        let diag = morph_core::diagnose_run(store.as_ref(), &h)?;
        crate::print_json(&diag)?;
    }
    Ok(())
}

pub(crate) fn run_export(
    verbose: bool,
    mode: &str,
    output: Option<&std::path::Path>,
    model: Option<String>,
    agent: Option<String>,
    min_steps: Option<usize>,
) -> Result<()> {
    let (_repo_root, store) = crate::get_store(verbose)?;
    let export_mode = parse_export_mode(mode)?;

    let filter = morph_core::TapFilter {
        model,
        agent,
        min_steps,
        has_tool_calls: None,
    };
    if let Some(path) = output.filter(|p| *p != std::path::Path::new("-")) {
        let count = interchange::write_export_file(path, |out| {
            morph_core::tap::write_eval_cases(store.as_ref(), &filter, &export_mode, out)
        })?;
        println!("Exported {} eval cases to {}", count, path.display());
    } else {
        morph_core::tap::write_eval_cases(
            store.as_ref(),
            &filter,
            &export_mode,
            io::stdout().lock(),
        )?;
    }
    Ok(())
}

pub(crate) fn run_stats(verbose: bool, trace_hash: &str) -> Result<()> {
    let (_repo_root, store) = crate::get_store(verbose)?;
    let h = resolve_obj_hash(store.as_ref(), trace_hash)?;
    let stats = morph_core::trace_stats(store.as_ref(), &h)?;
    println!(
        "=== Trace {} ===\n",
        &trace_hash[..12.min(trace_hash.len())]
    );
    println!("Events:             {}", stats.event_count);
    println!(
        "Structured events:  {}",
        if stats.has_structured_events {
            "yes"
        } else {
            "no"
        }
    );
    if let Some((first, last)) = &stats.timestamp_range {
        println!("Time range:         {} .. {}", first, last);
    }
    println!("\nEvent kinds (raw):");
    for (kind, count) in &stats.event_kinds {
        println!("  {:<20} {}", kind, count);
    }
    println!("\nEvent kinds (normalized):");
    for (kind, count) in &stats.normalized_kinds {
        println!("  {:<20} {}", kind, count);
    }
    println!("\nPayload keys:");
    for (key, count) in &stats.payload_keys {
        println!("  {:<20} {}", key, count);
    }
    if !stats.prompt_lengths.is_empty() {
        let avg: f64 =
            stats.prompt_lengths.iter().sum::<usize>() as f64 / stats.prompt_lengths.len() as f64;
        println!(
            "\nPrompt lengths:     {} prompts, avg {:.0} chars",
            stats.prompt_lengths.len(),
            avg
        );
    }
    if !stats.response_lengths.is_empty() {
        let avg: f64 = stats.response_lengths.iter().sum::<usize>() as f64
            / stats.response_lengths.len() as f64;
        println!(
            "Response lengths:   {} responses, avg {:.0} chars",
            stats.response_lengths.len(),
            avg
        );
    }
    Ok(())
}

pub(crate) fn run_preview(verbose: bool, run_hash: &str, mode: &str) -> Result<()> {
    let (_repo_root, store) = crate::get_store(verbose)?;
    let h = resolve_obj_hash(store.as_ref(), run_hash)?;
    let task = morph_core::extract_task(store.as_ref(), &h)?;
    let export_mode = parse_export_mode(mode)?;
    let cases = morph_core::task_to_eval_cases(&task, &export_mode);

    println!(
        "=== Preview: {} ({} steps, mode: {}) ===\n",
        &run_hash[..12.min(run_hash.len())],
        task.step_count,
        mode
    );
    println!("Model: {}  Agent: {}", task.model, task.agent);
    println!();

    for case in &cases {
        println!("--- Step {}/{} ---", case.step_index + 1, case.total_steps);
        println!("[PROMPT] ({} chars)", case.prompt.len());
        let prompt_preview = if case.prompt.len() > 300 {
            format!(
                "{}...",
                &case.prompt[..case.prompt.floor_char_boundary(300)]
            )
        } else {
            case.prompt.clone()
        };
        println!("{}", prompt_preview);

        if let Some(ref ctx) = case.context {
            println!("\n[CONTEXT] ({} chars)", ctx.len());
            let ctx_preview = if ctx.len() > 500 {
                format!("{}...", &ctx[..ctx.floor_char_boundary(500)])
            } else {
                ctx.clone()
            };
            println!("{}", ctx_preview);
        }

        if !case.file_reads.is_empty() {
            println!("\n[FILE READS] {}", case.file_reads.len());
            for fr in &case.file_reads {
                let has_content = fr.content.is_some();
                println!(
                    "  {} {}",
                    fr.path.as_deref().unwrap_or("?"),
                    if has_content {
                        "(has content)"
                    } else {
                        "(path only)"
                    }
                );
            }
        }
        if !case.file_edits.is_empty() {
            println!("\n[FILE EDITS] {}", case.file_edits.len());
            for fe in &case.file_edits {
                let has_content = fe.content.is_some();
                println!(
                    "  {} {}",
                    fe.path.as_deref().unwrap_or("?"),
                    if has_content {
                        "(has content)"
                    } else {
                        "(path only)"
                    }
                );
            }
        }
        if !case.tool_calls.is_empty() {
            println!("\n[TOOL CALLS] {}", case.tool_calls.len());
            for tc in &case.tool_calls {
                println!(
                    "  {} {}{}",
                    tc.name.as_deref().unwrap_or("(unnamed)"),
                    if tc.output.is_some() {
                        "[has output]"
                    } else {
                        ""
                    },
                    if tc.error.is_some() {
                        " [has error]"
                    } else {
                        ""
                    }
                );
            }
        }

        println!(
            "\n[EXPECTED RESPONSE] ({} chars)",
            case.expected_response.len()
        );
        let resp_preview = if case.expected_response.len() > 300 {
            format!(
                "{}...",
                &case.expected_response[..case.expected_response.floor_char_boundary(300)]
            )
        } else {
            case.expected_response.clone()
        };
        println!("{}\n", resp_preview);
    }
    Ok(())
}

pub(crate) fn run_task(verbose: bool, hash: &str) -> Result<()> {
    let (_repo_root, store) = crate::get_store(verbose)?;
    let run_hash = crate::resolve_run_hash(store.as_ref(), hash)?;
    let out = morph_core::task_structure(store.as_ref(), &run_hash)?;
    crate::print_json(&out)?;
    Ok(())
}

pub(crate) fn run_target(verbose: bool, hash: &str) -> Result<()> {
    let (_repo_root, store) = crate::get_store(verbose)?;
    let run_hash = crate::resolve_run_hash(store.as_ref(), hash)?;
    let out = morph_core::target_context(store.as_ref(), &run_hash)?;
    crate::print_json(&out)?;
    Ok(())
}

pub(crate) fn run_artifact(verbose: bool, hash: &str) -> Result<()> {
    let (_repo_root, store) = crate::get_store(verbose)?;
    let run_hash = crate::resolve_run_hash(store.as_ref(), hash)?;
    let out = morph_core::final_artifact(store.as_ref(), &run_hash)?;
    crate::print_json(&out)?;
    Ok(())
}

pub(crate) fn run_semantics(verbose: bool, hash: &str) -> Result<()> {
    let (_repo_root, store) = crate::get_store(verbose)?;
    let run_hash = crate::resolve_run_hash(store.as_ref(), hash)?;
    let out = morph_core::change_semantics(store.as_ref(), &run_hash)?;
    crate::print_json(&out)?;
    Ok(())
}

pub(crate) fn run_verification(verbose: bool, hash: &str) -> Result<()> {
    let (_repo_root, store) = crate::get_store(verbose)?;
    let run_hash = crate::resolve_run_hash(store.as_ref(), hash)?;
    let out = morph_core::verification_steps(store.as_ref(), &run_hash)?;
    crate::print_json(&out)?;
    Ok(())
}

fn parse_export_mode(mode: &str) -> Result<morph_core::ExportMode> {
    match mode {
        "prompt-only" => Ok(morph_core::ExportMode::PromptOnly),
        "with-context" => Ok(morph_core::ExportMode::WithContext),
        "agentic" => Ok(morph_core::ExportMode::Agentic),
        other => anyhow::bail!(
            "unknown export mode '{}' (use: prompt-only, with-context, agentic)",
            other
        ),
    }
}

/// Show the events we received in producer order. In particular a tool may
/// store everything of interest outside "text". Avoid a lossy task projection.
pub(crate) fn print_trace_events(store: &FsStore, trace: Hash, out: &mut impl Write) -> Result<()> {
    interchange::visit_trace(store, trace, |mut event| {
        writeln!(
            out,
            "\n--- {}  {}  {}  {} ---",
            event.seq,
            event.kind.escape_debug(),
            event.id.escape_debug(),
            event.ts.escape_debug()
        )?;
        match event.payload.remove("text") {
            Some(serde_json::Value::String(text)) => {
                write_text(out, &text)?;
                if !text.ends_with('\n') {
                    writeln!(out)?;
                }
            }
            Some(value) => {
                event.payload.insert("text".into(), value);
            }
            None => {}
        }
        if !event.payload.is_empty() {
            serde_json::to_writer_pretty(&mut *out, &event.payload).map_err(io::Error::other)?;
            writeln!(out)?;
        }
        Ok(())
    })?;
    Ok(())
}

// Keep newlines, tabs and Unicode readable. Never interpret escape sequences
// from tools as terminal commands. Raw content remains available in JSON.
fn write_text(out: &mut impl Write, text: &str) -> io::Result<()> {
    let mut start = 0;
    for (index, ch) in text.char_indices() {
        if ch.is_control() && !matches!(ch, '\n' | '\t') {
            out.write_all(&text.as_bytes()[start..index])?;
            write!(out, "{}", ch.escape_debug())?;
            start = index + ch.len_utf8();
        }
    }
    out.write_all(&text.as_bytes()[start..])
}
