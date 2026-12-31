//! Morph CLI: read path and manual write operations.

mod capture;
mod cli;
mod inspect;
mod measurement;
mod prompt;
mod remote_helper;
mod session;
#[cfg(feature = "cursor-setup")]
mod setup;
#[cfg(feature = "cursor-setup")]
mod setup_claude;
mod status;

use clap::Parser;
use cli::*;
use morph_core::{
    find_repo, hex_prefix, migrate_to_latest, open_store, read_repo_version, require_store_version,
    resolve_revision, short_hash_str, Hash, MorphObject, Store, SUPPORTED_REPO_VERSIONS,
};
use std::path::PathBuf;

pub(crate) fn get_store(verbose: bool) -> anyhow::Result<(PathBuf, Box<dyn Store>)> {
    let cwd = std::env::current_dir()?;
    let repo_root =
        find_repo(&cwd).ok_or_else(|| anyhow::anyhow!("not a morph repository (or any parent)"))?;
    let morph_dir = repo_root.join(".morph");
    let version = read_repo_version(&morph_dir)?;
    verbose_msg(
        verbose,
        &format!("repo {} (store version {})", repo_root.display(), version),
    );
    require_store_version(&morph_dir, SUPPORTED_REPO_VERSIONS)?;
    let store = open_store(&morph_dir)?;
    Ok((repo_root, store))
}

/// Flush explicitly so a closed pipe or full disk cannot look like success.
fn print_json(value: &impl serde::Serialize) -> anyhow::Result<()> {
    use std::io::Write;
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    serde_json::to_writer_pretty(&mut out, value)?;
    writeln!(out)?;
    out.flush()?;
    Ok(())
}

fn parse_hash(s: &str) -> anyhow::Result<Hash> {
    Hash::from_hex(s).map_err(|e| anyhow::anyhow!("invalid hash: {}", e))
}

/// Resolve a user-supplied identifier (hash, ref, prefix) against the
/// store. Delegates to [`morph_core::resolve_revision`] so HEAD,
/// branches, tags, and short prefixes all work uniformly.
pub(crate) fn resolve_obj_hash(store: &dyn Store, s: &str) -> anyhow::Result<Hash> {
    resolve_revision(store, s).map_err(|e| anyhow::anyhow!("{}", e))
}

fn verbose_msg(on: bool, msg: &str) {
    if on {
        eprintln!("morph: {}", msg);
    }
}

/// Default destination directory for `morph clone`. Mirrors git:
/// the basename of the URL, minus a trailing `.morph` if present.
/// e.g. `you@host:repos/myproject.morph` → `myproject`.
///
/// We delegate URL discrimination to `SshUrl::parse` so this stays
/// in sync with the rest of the SSH plumbing (IPv6 brackets, SCP
/// form, etc.). Local paths fall through to plain basename logic.
fn default_clone_dest(url: &str) -> String {
    let path = match morph_core::ssh_store::SshUrl::parse(url) {
        Some(parsed) => parsed.path,
        None => url.to_string(),
    };
    let trimmed = path.trim_end_matches('/');
    let after_slash = trimmed.rsplit('/').next().unwrap_or(trimmed);
    let base = after_slash.trim_end_matches(".morph");
    if base.is_empty() {
        "morph-clone".to_string()
    } else {
        base.to_string()
    }
}

/// After `morph eval run` (or `eval from-output --record`) persists
/// a metric-bearing Run, drop a `LAST_RUN.json` breadcrumb under
/// `.morph/` so the next `morph commit` (without explicit
/// `--from-run`/`--metrics`) can auto-attach the run's metrics +
/// provenance. Failures are demoted to a stderr warning so a slow
/// disk or read-only `.morph/` never breaks the eval flow itself.
fn write_last_run_breadcrumb(store: &dyn Store, repo_root: &std::path::Path, run_hash: &Hash) {
    let morph_dir = repo_root.join(".morph");
    if let Err(e) = morph_core::record_last_run(store, &morph_dir, run_hash) {
        // Never fall back to an older observation after a failed refresh.
        let _ = morph_core::clear_last_run(&morph_dir);
        eprintln!("warning: could not write LAST_RUN breadcrumb: {}", e);
    }
}

/// Run the repository's configured `commit.test_command` (Phase 2,
/// v0.44+) before a commit is recorded, parse its output, and write
/// a fresh `LAST_RUN.json` breadcrumb so the commit's metric
/// resolution path picks the metrics up via the existing auto-run
/// machinery.
///
/// Returns:
/// - `Ok(true)` when the test command ran (or was found stale-and-
///   re-run); the breadcrumb is now fresh and the caller should
///   re-resolve `auto_run_hash` to pick it up.
/// - `Ok(false)` when no auto-run was warranted: `--no-test` was set,
///   `--from-run` already provides evidence, no command is
///   configured, or the existing breadcrumb is fresh and
///   `--rerun` wasn't passed.
/// - `Err` only on configuration / parse / shell-out failures.
///
/// On a non-zero exit from the configured command, the commit is
/// aborted: a failing test is treated as evidence the code is not in
/// a committable state. Override with `--no-test` (or fix the test).
fn maybe_run_configured_test(
    store: &dyn Store,
    repo_root: &std::path::Path,
    morph_dir: &std::path::Path,
    no_test: bool,
    rerun: bool,
    has_from_run: bool,
) -> anyhow::Result<bool> {
    if no_test || has_from_run {
        return Ok(false);
    }
    let command = match morph_core::read_commit_test_command(morph_dir)? {
        Some(c) if !c.trim().is_empty() => c,
        _ => return Ok(false),
    };
    if !rerun {
        // Reuse a fresh breadcrumb: skip the (potentially expensive)
        // shell-out when the most recent `morph eval run` already
        // covers this commit.
        if let Ok((Some(_), _)) = morph_core::resolve_fresh_last_run(store, morph_dir) {
            return Ok(false);
        }
    }
    let argv = shlex::split(&command).ok_or_else(|| {
        anyhow::anyhow!(
            "commit.test_command is not parseable as POSIX shell argv: {:?}",
            command
        )
    })?;
    if argv.is_empty() {
        return Ok(false);
    }
    eprintln!("running configured test command: {}", command);
    morph_core::clear_last_run(morph_dir)?;
    let outcome = morph_core::run_test_command(store, repo_root, &argv, "auto", None)?;
    if outcome.exit_code != Some(0) {
        let status = outcome.exit_code.map_or_else(
            || "was interrupted".to_owned(),
            |code| format!("exited with code {code}"),
        );
        anyhow::bail!(
            "commit.test_command {status} (run {}). Fix the failure and re-run, or pass `--no-test` to skip the configured test.",
            outcome.run_hash
        );
    }
    write_last_run_breadcrumb(store, repo_root, &outcome.run_hash);
    Ok(true)
}

/// Print a one-line policy summary at the end of `morph init` so a
/// fresh user can see the behavioral gate they're under (and how to
/// change it) without running `morph policy show`. The output is
/// purely informational; it never fails the init.
fn print_policy_summary(policy: &morph_core::RepoPolicy) {
    if policy.required_metrics.is_empty() {
        println!("  policy: relaxed (metrics optional) — tighten with `morph policy init`");
    } else {
        println!(
            "  policy: strict (requires {}) — loosen with `morph policy require-metrics`",
            policy.required_metrics.join(", ")
        );
    }
}

/// Phase 4.1 (v0.46+): handler for `morph eval add` (the flat
/// spelling that replaced the v0.46-deprecated, v0.48-removed
/// `morph eval add-case`). Ingests one or more spec files /
/// directories of specs as acceptance cases and either extends the
/// policy default suite or builds a fresh one.
fn do_eval_add(
    verbose: bool,
    paths: Vec<PathBuf>,
    suite: Option<String>,
    no_default: bool,
    no_set_default: bool,
) -> anyhow::Result<()> {
    if paths.is_empty() {
        return Err(anyhow::anyhow!(
            "no paths supplied. Usage: morph eval add <file_or_dir>..."
        ));
    }
    let (repo_root, store) = get_store(verbose)?;
    let cases = morph_core::add_cases_from_paths(&paths)?;
    if cases.is_empty() {
        return Err(anyhow::anyhow!(
            "no acceptance cases found in: {}",
            paths
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let morph_dir = repo_root.join(".morph");
    let policy = morph_core::read_policy(&morph_dir)?;
    let prev: Option<morph_core::Hash> = if no_default {
        None
    } else if let Some(s) = suite.as_deref() {
        let resolved = resolve_obj_hash(store.as_ref(), s)?;
        Some(resolved)
    } else {
        match policy.default_eval_suite.as_deref() {
            Some(h) => Some(morph_core::Hash::from_hex(h)?),
            None => None,
        }
    };
    let new_hash = morph_core::build_or_extend_suite(store.as_ref(), prev, &cases)?;
    if !no_set_default {
        let mut updated = policy.clone();
        updated.default_eval_suite = Some(new_hash.to_string());
        morph_core::write_policy(&morph_dir, &updated)?;
    }
    eprintln!(
        "Added {} case{} to suite {}",
        cases.len(),
        if cases.len() == 1 { "" } else { "s" },
        new_hash
    );
    println!("{}", new_hash);
    Ok(())
}

/// Phase 4.1 (v0.46+): handler for `morph eval rebuild` (the flat
/// spelling that replaced the v0.46-deprecated, v0.48-removed
/// `morph eval suite-from-specs`). Walks the supplied directories,
/// ingests every `*.yaml` / `*.yml` / `*.feature`, and replaces the
/// default suite with the result.
fn do_eval_rebuild(verbose: bool, paths: Vec<PathBuf>, no_set_default: bool) -> anyhow::Result<()> {
    if paths.is_empty() {
        return Err(anyhow::anyhow!(
            "no paths supplied. Usage: morph eval rebuild <dir>..."
        ));
    }
    let (repo_root, store) = get_store(verbose)?;
    let cases = morph_core::add_cases_from_paths(&paths)?;
    if cases.is_empty() {
        return Err(anyhow::anyhow!(
            "no acceptance cases found in: {}",
            paths
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let new_hash = morph_core::build_or_extend_suite(store.as_ref(), None, &cases)?;
    let morph_dir = repo_root.join(".morph");
    if !no_set_default {
        let mut policy = morph_core::read_policy(&morph_dir)?;
        policy.default_eval_suite = Some(new_hash.to_string());
        morph_core::write_policy(&morph_dir, &policy)?;
    }
    eprintln!(
        "Built fresh suite with {} case{}: {}",
        cases.len(),
        if cases.len() == 1 { "" } else { "s" },
        new_hash
    );
    println!("{}", new_hash);
    Ok(())
}

/// Phase 4.1 (v0.46+): handler for `morph eval show` (the flat
/// spelling that replaced the v0.46-deprecated, v0.48-removed
/// `morph eval suite-show`). Prints the contents of the default
/// suite (or `--suite <hash>`) in human-readable form, or as JSON
/// when `--json` is set.
fn do_eval_show(verbose: bool, suite: Option<String>, json: bool) -> anyhow::Result<()> {
    let (repo_root, store) = get_store(verbose)?;
    let morph_dir = repo_root.join(".morph");
    let policy = morph_core::read_policy(&morph_dir)?;
    let target_hash: morph_core::Hash = match suite.as_deref() {
        Some(s) => resolve_obj_hash(store.as_ref(), s)?,
        None => match policy.default_eval_suite.as_deref() {
            Some(h) => morph_core::Hash::from_hex(h)?,
            None => {
                return Err(anyhow::anyhow!(
                    "no suite hash supplied and policy.default_eval_suite is unset. \
                     Run `morph eval add <spec>` first or pass `--suite <hash>`."
                ));
            }
        },
    };
    let obj = store.get(&target_hash)?;
    let suite_obj = match obj {
        morph_core::MorphObject::EvalSuite(s) => s,
        _ => {
            return Err(anyhow::anyhow!(
                "object {} is not an EvalSuite",
                target_hash
            ));
        }
    };
    if json {
        print_json(&suite_obj)?;
    } else {
        println!("Suite {}", target_hash);
        println!("  cases:    {}", suite_obj.cases.len());
        println!("  metrics:  {}", suite_obj.metrics.len());
        for c in &suite_obj.cases {
            let kind = c.input.get("kind").and_then(|v| v.as_str()).unwrap_or("?");
            println!("    - {}  [{}]  metric={}", c.id, kind, c.metric);
        }
        for m in &suite_obj.metrics {
            println!(
                "    metric: {} agg={} threshold={} dir={}",
                m.name, m.aggregation, m.threshold, m.direction
            );
        }
    }
    Ok(())
}

/// Phase 4.1 (v0.46+): shared body for the four `morph session`
/// subcommands and the deprecated `morph run *` aliases. Dispatches
/// to the existing record/list/show/export plumbing in `morph_core`
/// and `inspect`.
fn do_session_dispatch(verbose: bool, sub: SessionCmd) -> anyhow::Result<()> {
    match sub {
        SessionCmd::Status { run, json } => session::status(verbose, run, json),
        SessionCmd::List { json } => do_session_list(verbose, json),
        SessionCmd::Events {
            run,
            offset,
            limit,
            json,
        } => session::events(verbose, &run, offset, limit.map(|n| n.get()), json),
        SessionCmd::Show {
            hash,
            json,
            with_trace,
        } => do_session_show(verbose, hash, json, with_trace),
        SessionCmd::Record {
            prompt,
            response,
            messages,
            model_name,
            agent_id,
            session_id,
            turn_id,
            revision,
            json,
        } => session::record(
            verbose,
            prompt,
            response,
            messages,
            session::Options {
                model_name,
                agent_id,
                source: morph_core::capture::SourceIds {
                    session_id,
                    turn_id,
                    revision,
                },
                json,
            },
        ),
        SessionCmd::Import {
            run_file,
            trace,
            artifact,
            json,
            jsonl,
            suite_native,
        } => session::import(
            verbose,
            run_file,
            trace,
            artifact,
            json,
            jsonl,
            suite_native,
        ),
        SessionCmd::Export {
            mode,
            output,
            model,
            agent,
            min_steps,
            run,
            all,
            metadata_only,
        } => {
            if mode == "jsonl" {
                if model.is_some() || agent.is_some() || min_steps != 0 {
                    anyhow::bail!("use --run or --all to select sessions in JSONL mode");
                }
                session::export(verbose, run, all, metadata_only, output.as_deref())
            } else {
                if !run.is_empty() || all || metadata_only {
                    anyhow::bail!("--run, --all and --metadata-only require --mode jsonl");
                }
                inspect::run_export(
                    verbose,
                    &mode,
                    output.as_deref(),
                    model,
                    agent,
                    Some(min_steps),
                )
            }
        }
    }
}

fn do_session_list(verbose: bool, json: bool) -> anyhow::Result<()> {
    let (root, store) = get_store(verbose)?;
    let runs = morph_core::record::list_sessions(store.as_ref(), &root.join(".morph"))?;
    if json {
        let body = morph_core::record::session_list_json(store.as_ref(), &runs)?;
        print_json(&body)?;
    } else {
        for h in runs {
            println!("{}", h);
        }
    }
    Ok(())
}

fn do_session_show(
    verbose: bool,
    hash: String,
    json: bool,
    with_trace: bool,
) -> anyhow::Result<()> {
    use std::io::Write;
    let (repo_root, store) = get_store(verbose)?;
    let hash = resolve_obj_hash(store.as_ref(), &hash)?;
    let obj = store.get_verified(&hash)?;
    let MorphObject::Run(run) = obj else {
        anyhow::bail!("object {} is not a run", hash);
    };
    let trace = if json && with_trace {
        let MorphObject::Trace(trace) = store.get_filtered(&parse_hash(&run.trace)?, |_| true)?
        else {
            anyhow::bail!("object {} is not a trace", run.trace);
        };
        Some(trace)
    } else {
        None
    };
    if json {
        #[derive(serde::Serialize)]
        struct Session {
            #[serde(flatten)]
            run: morph_core::objects::Run,
            #[serde(skip_serializing_if = "Option::is_none")]
            trace_data: Option<morph_core::objects::Trace>,
        }
        print_json(&Session {
            run,
            trace_data: trace,
        })?;
    } else {
        let mut out = std::io::BufWriter::new(std::io::stdout().lock());
        writeln!(
            out,
            "run    {}\ntrace  {}\npipeline {}\nagent  {} {}",
            hash,
            run.trace,
            run.pipeline,
            run.agent.id.escape_debug(),
            run.agent.version.escape_debug()
        )?;
        if let Some(ref c) = run.commit {
            writeln!(out, "base commit {}", c)?;
        }
        let params = &run.environment.parameters;
        if let Some(capture) = params.get("capture") {
            writeln!(
                out,
                "capture {}",
                capture["status"].as_str().unwrap_or("unknown")
            )?;
            for (label, key) in [
                ("missing tool results", "missing_results"),
                ("gaps", "gaps"),
                ("withheld", "withheld"),
                ("malformed bytes", "malformed_offsets"),
            ] {
                if let Some(items) = capture[key].as_array().filter(|a| !a.is_empty()) {
                    writeln!(out, "  {label} {}", serde_json::to_string(items)?)?;
                }
            }
        }
        for key in ["session_id", "turn_id", "revision", "previous_run"] {
            if let Some(value) = params.get(key) {
                writeln!(out, "{key} {value}")?;
            }
        }
        if !run.metrics.is_empty() {
            writeln!(out, "metrics {:?}", run.metrics)?;
        }
        if with_trace {
            let fs = morph_core::FsStore::from_store_version(&repo_root.join(".morph"))?;
            inspect::print_trace_events(&fs, parse_hash(&run.trace)?, &mut out)?;
        }
        out.flush()?;
    }
    Ok(())
}

/// The last step of `morph init`: when the project already uses Claude
/// Code, turn session capture on. The hooks go to the local settings
/// file, which git never sees, so this is safe to do without asking. A
/// failure is a warning: the repository itself initialized fine.
#[cfg(feature = "cursor-setup")]
fn init_agent_capture(project_root: &std::path::Path, opted_out: bool) {
    if opted_out {
        return;
    }
    if !setup_claude::detected(project_root) {
        println!(
            "  agent sessions: not recorded yet — `morph setup claude-code` turns it on \
             (`--scope user` for every project; also: cursor, opencode)"
        );
        return;
    }
    let opts = setup_claude::Options {
        scope: ClaudeScope::Local,
        mcp: false,
        user_config_dir: None,
    };
    match setup_claude::setup(project_root, &opts) {
        Ok(_) => println!(
            "  agent sessions: Claude Code sessions are recorded \
             (hooks in .claude/settings.local.json, kept out of git)"
        ),
        Err(e) => eprintln!(
            "warning: could not set up Claude Code session capture: {e}. \
             Run `morph setup claude-code` to retry."
        ),
    }
}

/// True when stderr is a terminal a person is looking at and they have
/// not opted out of colour (<https://no-color.org>).
fn stderr_wants_color() -> bool {
    use std::io::IsTerminal;
    std::io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none()
}

/// The text of a blocked merge. `alarm` lines say what was blocked and
/// why; `hint` says what to do next. On a terminal (`loud`) the alarm
/// lines are red and the terminal bell rings once: a refused merge is
/// the one event Morph interrupts a person for, and it arrives in the
/// middle of git's own output. Piped or logged, it is plain text.
fn refusal_text(alarm: &[String], hint: &str, loud: bool) -> String {
    const BELL: &str = "\x07";
    const RED: &str = "\x1b[31m";
    const RESET: &str = "\x1b[0m";
    let mut out = String::new();
    if loud {
        out.push_str(BELL);
    }
    for line in alarm {
        if loud {
            out.push_str(&format!("{RED}{line}{RESET}\n"));
        } else {
            out.push_str(&format!("{line}\n"));
        }
    }
    out.push_str(hint);
    out.push('\n');
    out
}

/// Never promise automatic mirroring when another program owns the hook.
fn print_yielded_hooks(report: &morph_core::HookInstallReport) {
    if report.custom_path {
        println!("  Git uses core.hooksPath or a linked hook directory. Kept it unchanged.");
        println!(
            "  Use `morph commit` for checkpoints or connect the Morph hooks in your hook manager."
        );
        return;
    }
    for name in &report.yielded {
        if name == "pre-commit" {
            println!("  kept your existing pre-commit hook. To check merges concluded with git commit, add `morph hook pre-merge-commit` to its merge handler.");
        } else {
            println!("  kept your existing {name} hook. Use `morph commit` or connect `morph hook {name}` in your hook manager.");
        }
    }
}

/// `1 thing` / `2 things`.
fn count_noun(n: usize, noun: &str) -> String {
    format!("{} {}{}", n, noun, if n == 1 { "" } else { "s" })
}

/// One-line report of what a git-hook sync did.
fn print_sync_outcome(outcome: &morph_core::SyncOutcome) {
    if outcome.already_synced {
        println!("Already up to date.");
        return;
    }
    let Some(sha) = outcome.git_sha.as_deref() else {
        return;
    };
    let sessions = match outcome.sessions_attached {
        0 => String::new(),
        n => format!(", {} attached", count_noun(n, "agent session")),
    };
    println!(
        "Synced {} (HEAD {}){}.",
        count_noun(outcome.created, "git commit"),
        hex_prefix(sha, 8),
        sessions,
    );
}

/// Dispatch a git-hook event into the right per-event handler. Called
/// from `morph hook <event>`, which is what every installed
/// reference-mode hook stub `exec`s. Errors out loudly when:
///
///   - the repo isn't found (we shouldn't have been invoked at all),
///   - the repo isn't in reference mode (likewise),
///   - or the event name isn't on the supported list (a stale stub
///     from a future binary, or a typo).
///
/// Output is best-effort: the installed shell stubs already redirect
/// stdout/stderr away and `|| true` away the exit code, so a useful
/// message printed here lands in user-visible terminals only when the
/// user runs `morph hook ...` themselves.
fn run_hook(event: &str, args: &[String]) -> anyhow::Result<()> {
    let cwd = std::env::current_dir()?;
    let repo_root =
        morph_core::find_repo(&cwd).ok_or_else(|| anyhow::anyhow!("not in a morph repository"))?;
    let morph_dir = repo_root.join(".morph");
    let store = morph_core::open_store(&morph_dir)?;
    let version = Some(env!("CARGO_PKG_VERSION"));

    match event {
        "post-commit" => {
            // post-commit fires per local `git commit`, so the typical
            // outcome is `created == 1`. We still honour `created > 1`
            // here in case the user disabled the hook for a stretch
            // and a later `git commit` triggers `sync_to_head`'s
            // walk-back-to-last-mirrored logic — better than silently
            // under-reporting.
            // The user (or their agent) just committed here, so the
            // sessions captured since the last commit produced it.
            // Rebase replays historical work. Its post-rewrite hook maps
            // the old sessions to the new commits when the replay finishes.
            if morph_core::reference::rebase_in_progress(&repo_root)? {
                return Ok(());
            }
            let selection = session::selection(store.as_ref(), &[], false)?;
            let mut pending = morph_core::capture::Pending::open(store.as_ref(), &morph_dir)?;
            let outcome = morph_core::reference::sync_with_sessions(
                store.as_ref(),
                &repo_root,
                &morph_core::SyncOpts {
                    origin: "git-hook",
                    morph_version: version,
                    attach_pending_sessions: true,
                },
                &mut pending,
                selection.as_deref(),
                None,
            )?;
            print_sync_outcome(&outcome);
        }
        "post-checkout" => {
            // git passes: <prev_sha> <new_sha> <branch_flag>
            let prev = args.first().map(String::as_str).unwrap_or("");
            let new = args.get(1).map(String::as_str).unwrap_or("");
            let flag = args.get(2).map(String::as_str).unwrap_or("0");
            let outcome =
                morph_core::handle_post_checkout(store.as_ref(), &repo_root, prev, new, flag)?;
            match outcome {
                morph_core::CheckoutOutcome::SwitchedBranch { branch, .. } => {
                    println!("morph HEAD now tracks git branch '{}'.", branch);
                }
                morph_core::CheckoutOutcome::DetachedHead => {
                    println!("git HEAD detached; morph HEAD unchanged.");
                }
                morph_core::CheckoutOutcome::NoMatchingMorphCommit { git_sha } => {
                    println!(
                        "no morph commit mirrors git {}; run `morph reference-sync` to create one.",
                        hex_prefix(&git_sha, 8)
                    );
                }
                morph_core::CheckoutOutcome::FileCheckout => {}
            }
        }
        "post-rewrite" => {
            // git passes: <command>; stdin is "<old> <new> [extra]" lines.
            let command = args.first().map(String::as_str).unwrap_or("rebase");
            let mut buf = String::new();
            use std::io::Read;
            std::io::stdin().read_to_string(&mut buf)?;
            let outcome = morph_core::handle_post_rewrite(
                store.as_ref(),
                &repo_root,
                command,
                &buf,
                version,
            )?;
            println!(
                "Rewrote {} commit(s) ({} annotated as 'rewritten').",
                outcome.rewrites.len(),
                outcome.annotated
            );
        }
        "post-merge" => {
            // git passes <is_squash> as $1 (we ignore it; sync_to_head
            // is idempotent either way).
            //
            // post-merge fires for both non-fast-forward `git merge`
            // (one new merge commit) and fast-forward `git pull`s
            // that bring in many remote commits at once. In the
            // multi-commit FF case `sync_to_head` walks back to the
            // last-mirrored ancestor and mirrors every commit in the
            // span, so `created` may be > 1.
            let outcome = morph_core::sync_to_head(store.as_ref(), &repo_root, version)?;
            print_sync_outcome(&outcome);
        }
        "pre-merge-commit" => {
            // Linked checkouts share hooks, but choose their own submode.
            if morph_core::read_repo_submode(&morph_dir)? != morph_core::RepoSubmode::Solo {
                return Ok(());
            }
            // PR 10: Solo-submode gate. Fires while git is mid-merge
            // (`.git/MERGE_HEAD` exists). Resolves both parents'
            // morph mirrors, runs dominance against the
            // worse-of-parents bar, and exits 1 with explanation if
            // the merge would regress. "No claim" stays a warning.
            let outcome = morph_core::handle_pre_merge_commit(store.as_ref(), &repo_root, version)?;
            for side in &outcome.no_claim_sides {
                eprintln!(
                    "morph: '{}' has no scores; merging without a comparison",
                    side
                );
            }
            if !outcome.violations.is_empty() {
                let mut alarm = vec![format!(
                    "morph: merge blocked: {} scores worse than {}",
                    outcome.other_label, outcome.head_label
                )];
                alarm.extend(outcome.violations.iter().map(|v| format!("  {}", v)));
                // git leaves a blocked merge in progress, so a second
                // `git merge` fails ("You have not concluded your
                // merge"). The override that works here is the commit
                // that concludes it.
                let hint = "  to undo:          git merge --abort\n  to merge anyway:  MORPH_NO_GATE=1 git commit --no-edit";
                eprint!("{}", refusal_text(&alarm, hint, stderr_wants_color()));
                std::process::exit(1);
            }
        }
        other => {
            anyhow::bail!(
                "unknown hook event '{}': expected one of post-commit, post-checkout, post-rewrite, post-merge, pre-merge-commit",
                other
            );
        }
    }
    Ok(())
}

/// Run configured tests for the CLI, then use the same publication and
/// validation path as an explicit Git-index commit over MCP.
#[allow(clippy::too_many_arguments)]
fn run_reference_commit(
    store: &dyn Store,
    repo_root: &std::path::Path,
    morph_dir: &std::path::Path,
    version: &str,
    message: &str,
    metrics: Option<&str>,
    measurement: Option<&morph_core::measurement::Spec>,
    from_run: Option<&str>,
    new_cases: Option<&str>,
    eval_suite: Option<&str>,
    pipeline: Option<&str>,
    author: Option<&str>,
    allow_empty_metrics: bool,
    allow_empty_commit: bool,
    sessions: Option<&[Hash]>,
    staged: bool,
    no_auto_run: bool,
    no_test: bool,
    rerun: bool,
    json: bool,
) -> anyhow::Result<()> {
    let prog_hash: Option<Hash> = pipeline.map(|s| resolve_obj_hash(store, s)).transpose()?;
    if let Some(id) = prog_hash {
        morph_core::prompt::validate_pipeline(store, id)?;
    }
    if !no_auto_run {
        maybe_run_configured_test(
            store,
            repo_root,
            morph_dir,
            no_test,
            rerun,
            from_run.is_some(),
        )?;
    }

    let auto_run_hash: Option<Hash> = if no_auto_run || from_run.is_some() {
        None
    } else {
        match morph_core::run_breadcrumb::resolve_for_commit(store, morph_dir, staged) {
            Ok((Some(last), _)) => Some(Hash::from_hex(&last.run)?),
            Ok((None, Some(reason))) => {
                eprintln!("warning: skipping automatic test evidence ({}). Use --from-run to identify a specific measurement.", reason.as_human());
                None
            }
            Ok((None, None)) => None,
            Err(err) => {
                eprintln!("warning: cannot verify automatic test evidence: {err}");
                None
            }
        }
    };

    let metrics = metrics
        .map(serde_json::from_str)
        .transpose()
        .map_err(|e| anyhow::anyhow!("invalid --metrics JSON: {}", e))?;
    let run = from_run
        .map(|s| resolve_obj_hash(store, s))
        .transpose()?
        .or(auto_run_hash);
    // Prompt-only checkpoints have always allowed empty Git tree diffs.
    let _ = allow_empty_commit;
    let mut receipt = morph_core::reference::commit::Options {
        origin: "cli",
        version,
        message,
        author,
        pipeline: prog_hash,
        suite: eval_suite.map(|s| resolve_obj_hash(store, s)).transpose()?,
        metrics,
        measurement,
        run,
        sessions,
        new_cases,
        stage_all: !staged,
        allow_empty_metrics,
    }
    .publish(store, repo_root)?;
    if let Err(e) = morph_core::clear_index(morph_dir) {
        receipt
            .warnings
            .push(format!("could not clear staging index after commit: {e}"));
    }
    if !receipt.sessions.is_empty() {
        eprintln!(
            "attaching {}",
            count_noun(receipt.sessions.len(), "agent session")
        );
    }
    if let Some((h, metrics)) = &receipt.run {
        let preview = metrics
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>();
        eprintln!(
            "attaching evidence from run {}: {}",
            h.short(),
            preview.join(", ")
        );
    }
    for warning in &receipt.warnings {
        eprintln!("warning: {warning}");
    }
    if let Some(cert) = &receipt.certification {
        if !cert.passed {
            eprintln!("warning: certification failed for {}:", receipt.hash);
            for failure in &cert.failures {
                eprintln!("  {failure}");
            }
        }
    } else {
        eprintln!(
            "warning: commit has no observed_metrics. Morph cannot enforce \
             behavioral merge gating without evidence. Pass --metrics, \
             run `morph eval record` / `morph eval run`, or set a policy \
             via `morph policy init`."
        );
    }

    if json {
        println!("{}", serde_json::to_string(&receipt)?);
    } else {
        println!("[{} (cli)] {}", receipt.hash.short(), message);
        println!("  git: {}", hex_prefix(&receipt.git_origin_sha, 12));
    }
    Ok(())
}

/// Structured version output for `morph version --json`. Stable
/// shape (additive only): release pipelines and downstream tooling
/// rely on the field names below to verify the binary's identity
/// without parsing the human-readable line.
fn version_json() -> String {
    let value = serde_json::json!({
        "name": "morph",
        "version": env!("CARGO_PKG_VERSION"),
        "build_date": env!("MORPH_BUILD_DATE"),
        "protocol_version": morph_core::ssh_proto::MORPH_PROTOCOL_VERSION,
        "supported_repo_versions": SUPPORTED_REPO_VERSIONS,
    });
    // Serializing a serde_json::Value built from string/number/array
    // literals is infallible — there are no Serialize-impl errors to
    // surface. Round-tripping is exercised by `version_json_has_stable_field_set`.
    serde_json::to_string(&value).expect("infallible: serializing serde_json::Value")
}

/// The merge gate, applied by every `morph merge` path.
///
/// With `merged` metrics (the scores of the merged result), they must
/// be at least as good as both parents'. Without them there is no
/// merged result to judge yet, so the incoming branch is compared with
/// the current one and a worse branch is blocked.
fn enforce_merge_gate(
    plan: &morph_core::MergePlan,
    policy: &morph_core::RepoPolicy,
    merged: Option<&std::collections::BTreeMap<String, f64>>,
) -> anyhow::Result<()> {
    let (headline, hint, violations) = match merged {
        Some(metrics) => (
            "merge blocked: the merged result scores worse than a parent".to_string(),
            "fix the regression, or drop a metric with --retire",
            plan.check_dominance(metrics).violations,
        ),
        None => (
            format!(
                "merge blocked: {} scores worse than {}",
                plan.other_branch,
                plan.head_branch.as_deref().unwrap_or("HEAD")
            ),
            "pass the merged result's scores with --metrics, or drop a metric with --retire",
            plan.incoming_regressions(&policy.required_metrics),
        ),
    };
    if violations.is_empty() {
        return Ok(());
    }
    let mut msg = headline;
    for v in &violations {
        msg.push_str(&format!("\n  {}", v));
    }
    msg.push_str(&format!("\n  {}", hint));
    anyhow::bail!(msg)
}

fn mirror_git_merge(
    store: &dyn Store,
    repo_root: &std::path::Path,
    version: &str,
    new_head: &str,
) -> anyhow::Result<Hash> {
    let mut pending = morph_core::capture::Pending::open(store, &repo_root.join(".morph"))?;
    let result = morph_core::reference::sync_with_sessions(
        store,
        repo_root,
        &morph_core::SyncOpts {
            origin: "cli",
            morph_version: Some(version),
            attach_pending_sessions: false,
        },
        &mut pending,
        None,
        Some(new_head),
    )?;
    result
        .new_commit
        .ok_or_else(|| anyhow::anyhow!("git merge {new_head} did not produce a new morph commit"))
}

/// PR 9: reference-mode `morph merge` wrapper. Symmetric with PR 5's
/// `run_reference_commit` — `morph merge X` becomes the canonical
/// way to merge in reference mode, driving `git merge` first (with
/// `MORPH_INTERNAL=1` so morph hooks short-circuit) and then
/// mirroring the resulting git HEAD into morph with
/// `morph_origin = "cli"`. Plain `git merge` keeps working for
/// teammates via the post-merge hook (PR 6).
///
/// PR 9 covers the clean-merge cases: divergent merge with no
/// conflicts, fast-forward, already-up-to-date, and gate-rejection
/// (the gate runs *before* git merge so a doomed merge never
/// produces a stranded git commit). Conflict resolution is wired
/// in PR 11.
#[allow(clippy::too_many_arguments)]
fn run_reference_merge(
    store: &dyn morph_core::Store,
    morph_dir: &std::path::Path,
    repo_root: &std::path::Path,
    branch: &str,
    pipeline: Option<String>,
    eval_suite: Option<String>,
    metrics: Option<String>,
    measurement: Option<morph_core::measurement::Spec>,
    message: Option<String>,
    author: Option<String>,
    retire: Option<String>,
    retire_reason: Option<String>,
) -> anyhow::Result<()> {
    let version = env!("CARGO_PKG_VERSION");
    let bare_branch = branch.strip_prefix("heads/").unwrap_or(branch);

    ensure_reference_synced_for_merge(store, repo_root, branch)?;

    let observed: Option<std::collections::BTreeMap<String, f64>> = metrics
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|e| anyhow::anyhow!("invalid --metrics JSON: {}", e))?;

    let suite_hash_opt = eval_suite
        .as_deref()
        .map(|s| resolve_obj_hash(store, s))
        .transpose()?;
    // Resolve the user-supplied --pipeline argument (a hash or a
    // short prefix) once so both the rebuild and the breadcrumb
    // record the canonical 64-char hex.
    let user_pipeline_hash: Option<String> = pipeline
        .as_deref()
        .map(|s| resolve_obj_hash(store, s))
        .transpose()?
        .map(|h| h.to_string());
    let retired: Option<Vec<String>> = retire
        .as_deref()
        .map(|s| s.split(',').map(|m| m.trim().to_string()).collect());
    let policy = morph_core::read_policy(morph_dir)?;
    let mut plan = morph_core::prepare_merge(
        store,
        bare_branch,
        suite_hash_opt.as_ref(),
        retired.as_deref(),
    )?
    .with_directions(&policy.directions);
    plan.measurement = measurement;
    plan.retire_reason = retire_reason.clone();
    warn_when_no_morph_claim(store, &plan);

    // Author drives the synthesised review-node attribution (when
    // `--retire` is in play). Resolve through morph's identity
    // chain so review nodes carry the same identity as commit
    // authors. Fall back to "morph-cli" only when absolutely no
    // identity can be established — review-node attribution is
    // user-visible and a meaningful identity is always preferred.
    let resolved_author = morph_core::resolve_author_for_repo(morph_dir, author.as_deref())
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "morph-cli".to_string());

    // Before git is touched: a blocked merge must leave no trace.
    plan.evidence(
        store,
        observed.as_ref().unwrap_or(&Default::default()),
        &resolved_author,
    )?;
    enforce_merge_gate(&plan, &policy, observed.as_ref())?;
    let user_pipeline_hash = match (user_pipeline_hash, &plan.prompts) {
        (Some(id), _) => {
            if !matches!(store.get(&Hash::from_hex(&id)?)?, MorphObject::Pipeline(_)) {
                anyhow::bail!("--pipeline must identify a pipeline");
            }
            Some(id)
        }
        (None, Some(result)) => Some(result.store(store)?.to_string()),
        _ => None,
    };

    let merge_message = message
        .clone()
        .unwrap_or_else(|| format!("Merge branch '{}'", bare_branch));
    // When the user provided -m, they want a real merge commit
    // (otherwise the message would have nowhere to go). Without -m,
    // let git fast-forward when it can — that mirrors `git merge`'s
    // own UX exactly.
    let can_advance = morph_core::sync::is_ancestor(store, &plan.head_hash, &plan.other_hash)?;
    let no_ff = !can_advance
        || message.is_some()
        || pipeline.is_some()
        || observed.is_some()
        || retired.is_some()
        || eval_suite.is_some();

    let outcome = morph_core::run_git_merge_with_morph_internal(
        repo_root,
        bare_branch,
        &merge_message,
        no_ff,
    )?;

    let mirrored = match outcome {
        morph_core::GitMergeOutcome::AlreadyUpToDate => {
            if morph_core::sync::is_ancestor(store, &plan.other_hash, &plan.head_hash)? {
                println!("Already up to date.");
                return Ok(());
            }
            // The two prompt histories can diverge even if Git sees the
            // same commit. Reuse the current tree and record both parents.
            if !no_ff && plan.head_commit().git_origin_sha == plan.other_commit().git_origin_sha {
                morph_core::reference::point_head_at_mirror(store, repo_root, &plan.other_hash)?;
                println!("Fast-forwarded to {}.", plan.other_hash.short());
                return Ok(());
            }
            let mut c = plan.head_commit().clone();
            c.message = merge_message;
            c.author = resolved_author.clone();
            c.timestamp = morph_core::time::now_rfc3339_utc();
            c.contributors =
                morph_core::commit::merge_contributors(plan.head_commit(), plan.other_commit());
            c.morph_origin = Some("cli".into());
            c.morph_version = Some(version.to_owned());
            c.human_edits = None;
            c.parents = vec![plan.head_hash.to_string(), plan.other_hash.to_string()];
            c.eval_contract.observed_metrics.clear();
            c.eval_contract.evidence = None;
            store.put(&MorphObject::Commit(c))?
        }
        morph_core::GitMergeOutcome::FastForward { new_head } => {
            if plan.other_commit().git_origin_sha.as_deref() != Some(&new_head) {
                anyhow::bail!("Merge target moved during fast-forward. Run morph reference-sync");
            }
            morph_core::reference::point_head_at_mirror(store, repo_root, &plan.other_hash)?;
            println!("Fast-forwarded to {}.", hex_prefix(&new_head, 12));
            return Ok(());
        }
        morph_core::GitMergeOutcome::Merged { new_head } => {
            mirror_git_merge(store, repo_root, version, &new_head)?
        }
        morph_core::GitMergeOutcome::Conflicts { paths } => {
            // PR 11: write the breadcrumb so `morph merge --continue`
            // / `--abort` know what to commit / abort. We need both
            // parents' git SHAs and the synthesised merge message.
            // `git rev-parse HEAD` still points at the OLD head here
            // (the unfinished merge hasn't created a commit yet).
            let head_git_sha = morph_core::git_head_sha(repo_root)?
                .ok_or_else(|| anyhow::anyhow!("git HEAD missing during conflict path"))?;
            let other_git_sha = morph_core::lookup_branch_git_sha(repo_root, bare_branch)?
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "could not resolve git SHA for branch '{}' after conflict",
                        bare_branch
                    )
                })?;
            let breadcrumb = morph_core::ReferenceMergeBreadcrumb {
                comparison: Some(plan.comparison.clone()),
                reviewer: Some(resolved_author.clone()),
                other_branch: bare_branch.to_string(),
                other_git_sha,
                head_git_sha,
                message: merge_message.clone(),
                pipeline: user_pipeline_hash.clone(),
                eval_suite: suite_hash_opt.as_ref().map(|h| h.to_string()),
                retired_metrics: retired.clone().unwrap_or_default(),
                retire_reason: plan.retire_reason.clone(),
            };
            morph_core::write_merge_breadcrumb(morph_dir, &breadcrumb)?;
            eprintln!(
                "Auto-merging failed for {} path{}; conflict markers written to disk.",
                paths.len(),
                if paths.len() == 1 { "" } else { "s" }
            );
            for p in &paths {
                eprintln!("  conflict: {}", p.escape_debug());
            }
            eprintln!(
                "Resolve the conflicts (edit + `git add` each path), then run \
                 `morph merge --continue` or `morph merge --abort`."
            );
            anyhow::bail!("merge produced conflicts");
        }
    };

    let opts = morph_core::MergeRebuildOpts {
        user_pipeline: user_pipeline_hash.clone(),
        user_eval_suite: suite_hash_opt.as_ref().map(|h| h.to_string()),
        user_metrics: observed.clone().unwrap_or_default(),
        retired_metrics: retired.clone().unwrap_or_default(),
        retire_reason: plan.retire_reason.clone(),
        author: resolved_author.clone(),
        morph_instance: morph_core::read_instance_id(morph_dir).ok().flatten(),
    };
    let new_morph = morph_core::rebuild_merge_commit(store, &mirrored, &plan, &opts)?;
    if observed.is_some_and(|m| !m.is_empty()) {
        let cert = morph_core::policy::certify_inline(store, morph_dir, &new_morph)?;
        if !cert.passed {
            eprintln!("warning: certification failed for {}:", new_morph);
            for f in &cert.failures {
                eprintln!("  {}", f);
            }
        }
    }
    println!("{}", new_morph);

    Ok(())
}

/// PR 11: reference-mode `morph merge --continue`. Reads the
/// breadcrumb left by [`run_reference_merge`]'s Conflicts arm,
/// verifies the user resolved every unmerged path, finalizes the
/// git merge under `MORPH_INTERNAL=1` (so the post-merge hook
/// short-circuits), mirrors into morph with `morph_origin = "cli"`,
/// optionally attaches certification metrics, and clears the
/// breadcrumb.
fn run_reference_merge_continue(
    store: &dyn morph_core::Store,
    morph_dir: &std::path::Path,
    repo_root: &std::path::Path,
    message_override: Option<String>,
    metrics: Option<String>,
    measurement: Option<morph_core::measurement::Spec>,
    author: Option<String>,
) -> anyhow::Result<()> {
    let breadcrumb = morph_core::read_merge_breadcrumb(morph_dir)?.ok_or_else(|| {
        anyhow::anyhow!(
            "no merge in progress (.morph/MERGE_REF.json missing). \
             Did you mean to start a new merge with `morph merge <branch>`?"
        )
    })?;

    // Refuse to commit until git's index is clean — every unmerged
    // path must be resolved AND staged.
    let unmerged = morph_core::list_unmerged_paths(repo_root)?;
    if !unmerged.is_empty() {
        eprintln!(
            "Cannot continue: {} path{} still unmerged.",
            unmerged.len(),
            if unmerged.len() == 1 { "" } else { "s" }
        );
        for p in &unmerged {
            eprintln!("  unmerged: {}", p.escape_debug());
        }
        anyhow::bail!(
            "resolve conflicts and `git add` each path, then re-run `morph merge --continue`"
        );
    }

    let version = env!("CARGO_PKG_VERSION");
    let message = message_override.unwrap_or_else(|| breadcrumb.message.clone());

    // v0.42: rebuild the merge plan up-front. Calling `prepare_merge`
    // here (with the breadcrumb's recorded suite and retired
    // metrics) reproduces the exact union suite + reference bar the
    // user committed to when they started the merge, so
    // `--continue`'s rewrite uses the same shape as the single-shot
    // path. The plan must be computed BEFORE the git commit lands —
    // afterwards HEAD has advanced and `prepare_merge` would see
    // the merged commit as its own ancestor.
    let suite_override_hash = match breadcrumb.eval_suite.as_deref() {
        Some(s) => Some(resolve_obj_hash(store, s)?),
        None => None,
    };
    let policy = morph_core::read_policy(morph_dir)?;
    let mut plan = morph_core::prepare_merge(
        store,
        &breadcrumb.other_branch,
        suite_override_hash.as_ref(),
        if breadcrumb.retired_metrics.is_empty() {
            None
        } else {
            Some(&breadcrumb.retired_metrics[..])
        },
    )?
    .with_directions(&policy.directions);
    plan.retire_reason = breadcrumb.retire_reason.clone();
    plan.measurement = measurement;
    if let Some(comp) = breadcrumb.comparison {
        plan.restore_comparison(comp)?;
    }
    let resolved_author =
        morph_core::resolve_author_for_repo(morph_dir, author.or(breadcrumb.reviewer).as_deref())
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "morph-cli".to_owned());
    if morph_core::git_head_sha(repo_root)?.as_deref() != Some(&breadcrumb.head_git_sha)
        || std::fs::read_to_string(
            morph_core::reference::worktree_git_dir(repo_root)?.join("MERGE_HEAD"),
        )?
        .trim()
            != breadcrumb.other_git_sha
    {
        anyhow::bail!("Git merge parents changed. Abort and start a new merge");
    }

    // Parse and gate before the git merge commit exists, so a bad
    // `--metrics` or a blocked merge leaves the merge in progress
    // instead of half finished.
    let observed_for_rebuild: std::collections::BTreeMap<String, f64> = match &metrics {
        Some(m) => {
            serde_json::from_str(m).map_err(|e| anyhow::anyhow!("invalid --metrics JSON: {}", e))?
        }
        None => std::collections::BTreeMap::new(),
    };
    plan.evidence(store, &observed_for_rebuild, &resolved_author)?;
    enforce_merge_gate(
        &plan,
        &policy,
        metrics.as_ref().map(|_| &observed_for_rebuild),
    )?;

    // Drive `git commit -m <msg>` under MORPH_INTERNAL=1. Git will
    // create the merge commit using `.git/MERGE_HEAD` (still in
    // place since the original `git merge` left it), reusing the
    // already-staged conflict resolutions.
    let new_git_sha =
        morph_core::run_git_commit_with_morph_internal(repo_root, &message, false, None)
            .map_err(|e| anyhow::anyhow!("{}", e))?;

    let mirrored = mirror_git_merge(store, repo_root, version, &new_git_sha)?;

    let opts = morph_core::MergeRebuildOpts {
        user_pipeline: breadcrumb.pipeline.clone(),
        user_eval_suite: breadcrumb.eval_suite.clone(),
        user_metrics: observed_for_rebuild.clone(),
        retired_metrics: breadcrumb.retired_metrics.clone(),
        retire_reason: breadcrumb.retire_reason.clone(),
        author: resolved_author,
        morph_instance: morph_core::read_instance_id(morph_dir).ok().flatten(),
    };
    let new_morph = morph_core::rebuild_merge_commit(store, &mirrored, &plan, &opts)?;

    if !observed_for_rebuild.is_empty() {
        let cert = morph_core::policy::certify_inline(store, morph_dir, &new_morph)?;
        for failure in cert.failures {
            eprintln!("warning: certification failed for {new_morph} ({failure})");
        }
    }
    morph_core::clear_merge_breadcrumb(morph_dir)?;
    println!("{}", new_morph);
    Ok(())
}

/// PR 11: reference-mode `morph merge --abort`. Best-effort: tolerate
/// a missing breadcrumb (user manually ran `git merge --abort`) and a
/// missing `.git/MERGE_HEAD` (already-aborted merge). Always clears
/// the breadcrumb so a subsequent `morph merge` starts clean.
fn run_reference_merge_abort(
    morph_dir: &std::path::Path,
    repo_root: &std::path::Path,
) -> anyhow::Result<()> {
    let breadcrumb = morph_core::read_merge_breadcrumb(morph_dir)?;
    let aborted = morph_core::run_git_merge_abort_with_morph_internal(repo_root)
        .map_err(|e| anyhow::anyhow!("{}", e))?;
    morph_core::clear_merge_breadcrumb(morph_dir)?;
    match (breadcrumb.is_some(), aborted) {
        (true, true) => println!("Merge aborted; working tree restored."),
        (true, false) => println!("Merge breadcrumb cleared; git was already in a clean state."),
        (false, true) => println!("git merge --abort completed; no morph breadcrumb to clear."),
        // Match `git merge --abort` UX: refusing to abort when no
        // merge is in progress is an error, not a no-op. Lets
        // scripts notice the mistake instead of silently moving on.
        (false, false) => {
            anyhow::bail!("no merge in progress");
        }
    }
    Ok(())
}

/// PR 7: Stowaway-mode pre-flight for `morph merge`. In reference
/// mode, mirror any unmirrored git history for both the current
/// branch (in case the user committed via plain `git commit` with
/// `MORPH_INTERNAL=1` or hooks were uninstalled) and the merge
/// target (a teammate's branch that may exist only in git). Also
/// surface a warning when either side has no morph evidence so the
/// user knows the gate has nothing to enforce on that side. Bails
/// out cheaply (`Ok(())`) for non-reference repos and for git tips
/// already mirrored.
fn ensure_reference_synced_for_merge(
    store: &dyn morph_core::Store,
    repo_root: &std::path::Path,
    branch: &str,
) -> anyhow::Result<()> {
    // Reference mode is the only mode (v0.40+); skip the auto-mirror
    // only for the rare unit-test case where the repo is missing its
    // sibling `.git/` (`init_repo` used as a tempdir fixture).
    if !morph_core::is_git_working_tree(repo_root) {
        return Ok(());
    }
    let version = env!("CARGO_PKG_VERSION");

    // Mirror current branch (HEAD) so the merge gate sees the user's
    // latest git commits even if they bypassed the post-commit hook.
    let head = morph_core::sync_to_head(store, repo_root, Some(version))?;
    if let Some(_new) = head.new_commit {
        let sha = head
            .git_sha
            .as_deref()
            .map(|s| &s[..s.len().min(7)])
            .unwrap_or("?");
        eprintln!(
            "morph: auto-mirroring current branch — git HEAD ({}) was ahead of morph",
            sha
        );
    }

    // Mirror the merge target. Strip a leading `heads/` so callers
    // can pass either form (matches `prepare_merge`'s rules).
    let bare = branch.strip_prefix("heads/").unwrap_or(branch);
    let other = morph_core::ensure_branch_synced(store, repo_root, bare, Some(version))?;
    if other.missing_in_git() {
        // No git branch by that name either. Fall through and let
        // `prepare_merge` / `start_merge` produce the canonical
        // "branch not found" error.
        return Ok(());
    }
    if other.created > 0 {
        let tip = other
            .git_tip
            .as_deref()
            .map(|s| &s[..s.len().min(7)])
            .unwrap_or("?");
        eprintln!(
            "morph: auto-mirroring '{}' from git into morph ({} new commit{}, tip {})",
            bare,
            other.created,
            if other.created == 1 { "" } else { "s" },
            tip
        );
    } else if other.branch_moved {
        eprintln!(
            "morph: pointing morph branch '{}' at the existing mirror",
            bare
        );
    }

    Ok(())
}

/// PR 7: emit a "no morph claim from <side>" warning when a parent
/// commit has no observed metrics and no certification annotations.
/// In reference / Stowaway mode this is the common case (a teammate's
/// branch never ran `morph eval run`), and we want the user to know
/// the merge gate has nothing to enforce on that side rather than
/// quietly blessing an evidence-free commit.
fn warn_when_no_morph_claim(store: &dyn morph_core::Store, plan: &morph_core::MergePlan) {
    if plan.head_metrics.is_empty() {
        let label = plan.head_branch.as_deref().unwrap_or("HEAD");
        eprintln!(
            "morph: no morph evidence on '{}' — merge proceeds without behavioral assertion from this side",
            label
        );
    }
    if plan.other_metrics.is_empty() {
        eprintln!(
            "morph: no morph evidence on '{}' — merge proceeds without behavioral assertion from this side",
            plan.other_branch
        );
    }
    let _ = store;
}

/// Dispatch for `morph merge`. Maps the flag combo onto the four
/// merge-flow entry points: `start_merge` (positional `<branch>`),
/// `continue_merge` (`--continue`), `abort_merge` (`--abort`), and
/// `resolve_node` (`resolve-node` subcommand). When the user passes
/// a branch *and* the legacy single-shot flags (`--pipeline`,
/// `--metrics`, `-m`), a clean three-way merge auto-finalizes via
/// `execute_merge` for backwards compatibility with PR≤3 scripts.
#[allow(clippy::too_many_arguments)]
fn run_merge(
    verbose: bool,
    branch: Option<String>,
    cont: bool,
    abort: bool,
    message: Option<String>,
    pipeline: Option<String>,
    eval_suite: Option<String>,
    metrics: Option<String>,
    author: Option<String>,
    retire: Option<String>,
    retire_reason: Option<String>,
    measurement: Option<morph_core::measurement::Spec>,
    sub: Option<MergeCmd>,
) -> anyhow::Result<()> {
    let (repo_root, store) = get_store(verbose)?;
    let morph_dir = repo_root.join(".morph");

    if let Some(MergeCmd::ResolveNode { node, pick }) = sub {
        morph_core::resolve_node(store.as_ref(), &repo_root, &node, &pick)?;
        println!("Resolved pipeline node `{}` -> {}", node, pick);
        return Ok(());
    }

    // Reference mode is the only mode (v0.40+); `--abort` and
    // `--continue` route to the reference-mode handlers (which drive
    // `git merge --abort` / `git commit -m <msg>`). The plain
    // `morph_core::abort_merge` path is only reached in unit-test
    // tempdirs that lack a `.git/` sibling.
    // A Morph remote uses the structural merge state, including when the
    // checkout also has a Git repository.
    let is_reference = morph_core::is_git_working_tree(&repo_root)
        && !((cont || abort) && morph_dir.join("MERGE_HEAD").is_file());

    if abort {
        if is_reference {
            return run_reference_merge_abort(&morph_dir, &repo_root);
        }
        morph_core::abort_merge(store.as_ref(), &repo_root)?;
        println!("Merge aborted; working tree restored to ORIG_HEAD.");
        return Ok(());
    }

    if cont {
        if is_reference {
            return run_reference_merge_continue(
                store.as_ref(),
                &morph_dir,
                &repo_root,
                message,
                metrics,
                measurement,
                author,
            );
        }
        let cont_outcome = morph_core::merge_flow::continue_merge_measured(
            store.as_ref(),
            &repo_root,
            morph_core::ContinueMergeOpts { message, author },
            metrics
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?
                .unwrap_or_default(),
            measurement.as_ref(),
        )?;
        println!("{}", cont_outcome.merge_commit);
        return Ok(());
    }

    let branch = branch.ok_or_else(|| {
        anyhow::anyhow!(
            "missing branch argument (use `morph merge <branch>` to start, \
             `--continue` / `--abort` to manage an in-progress merge, \
             or `morph merge resolve-node <id> --pick ours|theirs|base`)"
        )
    })?;

    // PR 9: in reference mode, `morph merge X` becomes the canonical
    // merge driver. It calls `git merge` with MORPH_INTERNAL=1 and
    // mirrors after the fact, exactly mirroring PR 5's `morph commit`
    // wrapper. Standalone repos keep the structural-merge code path
    // below unchanged.
    if is_reference {
        return run_reference_merge(
            store.as_ref(),
            &morph_dir,
            &repo_root,
            &branch,
            pipeline,
            eval_suite,
            metrics,
            measurement,
            message,
            author,
            retire,
            retire_reason,
        );
    }

    ensure_reference_synced_for_merge(store.as_ref(), &repo_root, &branch)?;

    // Single-shot path: caller supplied pipeline + metrics + message
    // up front, so we skip the stateful start/continue dance. Bind
    // them as a tuple so any future addition to the trio is caught
    // by exhaustiveness instead of three coupled `unwrap`s.
    if let (Some(pipeline_ref), Some(metrics_json), Some(commit_message)) =
        (pipeline.as_deref(), metrics.as_deref(), message.as_ref())
    {
        let version = env!("CARGO_PKG_VERSION");
        let prog_hash = resolve_obj_hash(store.as_ref(), pipeline_ref)?;
        let suite_hash_opt = eval_suite
            .as_deref()
            .map(|s| resolve_obj_hash(store.as_ref(), s))
            .transpose()?;
        let observed: std::collections::BTreeMap<String, f64> = serde_json::from_str(metrics_json)
            .map_err(|e| anyhow::anyhow!("invalid --metrics JSON: {}", e))?;
        let retired: Option<Vec<String>> =
            retire.map(|s| s.split(',').map(|m| m.trim().to_string()).collect());
        let mut plan = morph_core::prepare_merge(
            store.as_ref(),
            &branch,
            suite_hash_opt.as_ref(),
            retired.as_deref(),
        )?
        .with_directions(&morph_core::read_policy(&morph_dir)?.directions);
        warn_when_no_morph_claim(store.as_ref(), &plan);
        plan.retire_reason = retire_reason;
        plan.measurement = measurement;
        let resolved_author = morph_core::resolve_author_for_repo(&morph_dir, author.as_deref())?;
        let hash = morph_core::execute_merge(
            store.as_ref(),
            &plan,
            &prog_hash,
            observed,
            commit_message.clone(),
            Some(resolved_author),
            Some(&repo_root),
            Some(version),
        )?;
        println!("{}", hash);
        return Ok(());
    }

    // Stateful flow: kick off the structural merge, then either
    // surface the conflicts (so the user can resolve and run
    // `--continue`) or auto-finalize a clean three-way merge.
    let retired_metrics: Vec<String> = retire
        .as_deref()
        .map(|s| s.split(',').map(|m| m.trim().to_string()).collect())
        .unwrap_or_default();
    let mut start_opts = morph_core::StartMergeOpts::new(&branch);
    start_opts.pipeline = pipeline
        .as_deref()
        .map(|s| resolve_obj_hash(store.as_ref(), s))
        .transpose()?;
    start_opts.retired_metrics = &retired_metrics;
    start_opts.retire_reason = retire_reason.as_deref();
    let outcome = morph_core::start_merge(store.as_ref(), &repo_root, start_opts)?;

    if outcome.needs_resolution {
        if !outcome.textual_conflicts.is_empty() {
            println!(
                "Auto-merging failed for {} path{}; conflict markers written to disk.",
                outcome.textual_conflicts.len(),
                if outcome.textual_conflicts.len() == 1 {
                    ""
                } else {
                    "s"
                }
            );
            for p in &outcome.textual_conflicts {
                println!("  CONFLICT (content): {}", p);
            }
        }
        if !outcome.pipeline_node_conflicts.is_empty() {
            println!(
                "Pipeline has {} node-level conflict{}:",
                outcome.pipeline_node_conflicts.len(),
                if outcome.pipeline_node_conflicts.len() == 1 {
                    ""
                } else {
                    "s"
                }
            );
            for c in &outcome.pipeline_node_conflicts {
                println!("  CONFLICT (pipeline node): {}", c.id);
            }
            println!("  resolve with: morph merge resolve-node <id> --pick ours|theirs|base");
        }
        println!("Run `morph status` for details, then `morph merge --continue`.");
        std::process::exit(1);
    }

    if matches!(
        outcome.trivial,
        morph_core::TrivialOutcome::AlreadyMerged | morph_core::TrivialOutcome::AlreadyAhead
    ) {
        println!("Already up to date.");
        return Ok(());
    }

    if matches!(outcome.trivial, morph_core::TrivialOutcome::FastForward) {
        let branch_ref =
            morph_core::current_branch(store.as_ref())?.unwrap_or_else(|| "main".to_string());
        store.ref_write(&format!("heads/{}", branch_ref), &outcome.other)?;
        morph_core::checkout_tree(store.as_ref(), &repo_root, &branch_ref)?;
        println!("Fast-forwarded {} to {}.", branch_ref, outcome.other);
        return Ok(());
    }

    let cont_outcome = morph_core::merge_flow::continue_merge_measured(
        store.as_ref(),
        &repo_root,
        morph_core::ContinueMergeOpts {
            message: message.or_else(|| Some(format!("Merge branch '{}'", branch))),
            author,
        },
        metrics
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?
            .unwrap_or_default(),
        measurement.as_ref(),
    )?;
    println!("{}", cont_outcome.merge_commit);
    Ok(())
}

/// Backwards-compat alias retained for call sites that historically
/// only accepted ref-style identifiers (e.g. `morph diff`, `morph log`,
/// `morph checkout`). Resolution rules are unified in
/// [`resolve_obj_hash`] / [`morph_core::resolve_revision`].
fn resolve_ref_name(store: &dyn Store, r: &str) -> anyhow::Result<Hash> {
    resolve_obj_hash(store, r)
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let verbose = cli.verbose;

    match cli.command {
        Command::Version { json } => {
            if json {
                println!("{}", version_json());
            } else {
                println!(
                    "morph {} (built {})",
                    env!("CARGO_PKG_VERSION"),
                    env!("MORPH_BUILD_DATE"),
                );
            }
        }

        Command::Init {
            path,
            bare,
            no_default_policy,
            solo,
            git_init,
            no_git_init,
            no_agent_capture,
        } => {
            verbose_msg(
                verbose,
                &format!(
                    "initializing {} repo at {}",
                    if bare { "bare" } else { "reference-mode" },
                    path.display()
                ),
            );
            if bare {
                morph_core::init_bare(&path)?;
                let abs = path
                    .canonicalize()
                    .unwrap_or_else(|_| std::env::current_dir().unwrap_or_default().join(&path));
                println!("Initialized bare Morph repository in {}/", abs.display());
                // Surface the active policy so the operator knows the
                // gate they're under without `morph policy show`.
                // Bare repos keep the opinionated default from
                // `init_morph_dir_at` (tests_total + tests_passed
                // required); print the loosening recipe alongside.
                // Bare layout puts `config.json` directly at the repo
                // root (no `.morph/` wrapper).
                let bare_policy = morph_core::read_policy(&abs).unwrap_or_default();
                print_policy_summary(&bare_policy);
                return Ok(());
            }

            // Reference-mode (the only working-tree mode in v0.40+).
            // morph requires a git repository alongside; if `path`
            // isn't already a git working tree, ask before running
            // `git init`. `--git-init` and `--no-git-init` skip the
            // prompt for scripting / CI.
            if !morph_core::is_git_working_tree(&path) {
                let should_git_init = if git_init {
                    true
                } else if no_git_init {
                    false
                } else if std::io::IsTerminal::is_terminal(&std::io::stdin()) {
                    use std::io::Write;
                    eprint!("morph requires a git repository here. Run `git init` for you? [y/N] ");
                    let _ = std::io::stderr().flush();
                    let mut answer = String::new();
                    if std::io::stdin().read_line(&mut answer).is_err() {
                        false
                    } else {
                        let trimmed = answer.trim().to_lowercase();
                        trimmed == "y" || trimmed == "yes"
                    }
                } else {
                    false
                };
                if should_git_init {
                    // `-b main` pins the initial branch to `main`
                    // regardless of the host's `init.defaultBranch`
                    // setting. Without this, a fresh GitHub-Actions
                    // runner (or any host that hasn't opted in to
                    // git 2.28's default-branch rename) lands on
                    // `master`, and downstream `morph checkout main`
                    // / `morph branch feature` then fail with
                    // `pathspec 'main' did not match` because git's
                    // `main` ref doesn't exist. Morph's user-facing
                    // contract is `main` (DEFAULT_BRANCH in
                    // morph-core); aligning git on init avoids the
                    // ref-mode mismatch from the start.
                    let status = std::process::Command::new("git")
                        .arg("init")
                        .arg("-b")
                        .arg(morph_core::DEFAULT_BRANCH)
                        .arg(&path)
                        .status()
                        .map_err(|e| anyhow::anyhow!("failed to spawn `git init`: {}", e))?;
                    if !status.success() {
                        anyhow::bail!(
                            "`git init -b {} {}` failed (exit {}); fix the underlying error and re-run",
                            morph_core::DEFAULT_BRANCH,
                            path.display(),
                            status.code().map(|c| c.to_string()).unwrap_or_else(|| "?".into())
                        );
                    }
                } else {
                    eprintln!(
                        "morph init: {} is not a git repository (no .git/ found). \
                         Run `git init` first, or pass `--git-init` to morph init to do it for you.",
                        path.display()
                    );
                    std::process::exit(1);
                }
            }

            if solo {
                morph_core::reference::hooks::coverage(&path, morph_core::RepoSubmode::Solo)?
                    .validate_install()?;
            }
            let store = morph_core::init_repo(&path)?;
            if let Some(branch) = morph_core::reference::current_git_branch(&path)? {
                morph_core::set_head_branch(&store, &branch)?;
            }
            let init_at = morph_core::git_head_sha(&path)?;
            let morph_dir = path.join(".morph");
            if let Some(sha) = init_at.as_deref() {
                morph_core::write_init_at_git_sha(&morph_dir, sha)?;
            }
            let submode = if solo {
                morph_core::RepoSubmode::Solo
            } else {
                morph_core::RepoSubmode::Stowaway
            };
            morph_core::write_repo_submode(&morph_dir, submode)?;
            // Reference-mode default policy: empty `required_metrics`
            // plus a carve-out for git-hook commits in `gate_check`.
            // Every git commit produces a morph commit before the user
            // has had a chance to certify it; without this carve-out
            // the manual gate would always fail. The merge gate is
            // unaffected — it still requires evidence on each parent.
            // Written even when `--no-default-policy` is set, because
            // reference-mode correctness *depends* on the carve-out.
            let policy = morph_core::RepoPolicy {
                exempt_origins: vec!["git-hook".to_string()],
                ..Default::default()
            };
            morph_core::write_policy(&morph_dir, &policy)?;
            let exclude_added = morph_core::ensure_morph_in_git_info_exclude(&path)?;
            let hook_report = morph_core::install_reference_hooks(&path, submode)?;
            let abs_morph = path
                .canonicalize()
                .unwrap_or_else(|_| std::env::current_dir().unwrap_or_default().join(&path))
                .join(".morph");
            println!(
                "Initialized empty Morph repository in {}/",
                abs_morph.display()
            );
            if let Some(sha) = init_at.as_deref() {
                println!("  bound to git HEAD {}", hex_prefix(sha, 12));
            } else {
                println!("  bound to empty git repository (no commits yet)");
            }
            let total = hook_report.installed.len() + hook_report.already_present.len();
            if total > 0 {
                println!(
                    "  installed {} git hook(s) at .git/hooks/ ({} present, {} already up to date)",
                    total,
                    hook_report.installed.len(),
                    hook_report.already_present.len()
                );
            }
            print_yielded_hooks(&hook_report);
            if exclude_added {
                println!(
                    "  morph state is local to this clone (.morph/ added to .git/info/exclude)"
                );
            } else {
                println!(
                    "  morph state is local to this clone (.git/info/exclude already excludes .morph/)"
                );
            }
            // Surface the active policy so a fresh user knows the gate
            // they're under without having to run `morph policy show`.
            // Reference-mode init writes a permissive policy with a
            // git-hook carve-out; print "relaxed" plus the tightening
            // recipe (`morph policy init`).
            print_policy_summary(&policy);
            match submode {
                morph_core::RepoSubmode::Stowaway => {
                    println!(
                        "  teammates not using morph are unaffected — your git workflow is unchanged"
                    );
                }
                morph_core::RepoSubmode::Solo => {
                    println!(
                        "  Solo submode: pre-merge-commit hook is active — plain `git merge` is gated"
                    );
                    println!(
                        "  bypass the gate one-off with MORPH_NO_GATE=1; flip back with `morph install-hooks --stowaway`"
                    );
                }
            }
            #[cfg(feature = "cursor-setup")]
            init_agent_capture(&path, no_agent_capture);
            #[cfg(not(feature = "cursor-setup"))]
            let _ = no_agent_capture;
            // The opinionated default policy (with `git-hook` carve-
            // out) is correctness-load-bearing for reference mode, so
            // even `--no-default-policy` keeps it. The flag still has
            // an effect on bare repos (handled above) and is kept for
            // legacy spec fixtures.
            let _ = no_default_policy;
        }

        Command::ReferenceSync {
            backfill,
            sessions,
            bindings,
            json,
        } => {
            session::sync(verbose, backfill, &sessions, bindings.as_deref(), json)?;
        }

        Command::InstallHooks { solo, stowaway } => {
            let cwd = std::env::current_dir()?;
            let repo_root = morph_core::find_repo(&cwd)
                .ok_or_else(|| anyhow::anyhow!("not in a morph repository"))?;
            let morph_dir = repo_root.join(".morph");
            if !morph_core::is_git_working_tree(&repo_root) {
                eprintln!(
                    "morph install-hooks: {} is not a git working tree (no .git/ found). \
                     Hooks live in `.git/hooks/`; this morph repo has no git to install into.",
                    repo_root.display()
                );
                std::process::exit(1);
            }
            // PR 10: `--solo` and `--stowaway` flip the submode and
            // install/remove the pre-merge-commit gate accordingly.
            // Without either flag, keep whatever submode is already
            // recorded — reinstall is a pure idempotent rewrite.
            let submode = if solo {
                morph_core::RepoSubmode::Solo
            } else if stowaway {
                morph_core::RepoSubmode::Stowaway
            } else {
                morph_core::read_repo_submode(&morph_dir)?
            };
            let report = morph_core::install_reference_hooks(&repo_root, submode)?;
            if solo || stowaway {
                morph_core::write_repo_submode(&morph_dir, submode)?;
            }
            let exclude_added = morph_core::ensure_morph_in_git_info_exclude(&repo_root)?;
            print_yielded_hooks(&report);
            if report.changed() {
                if !report.installed.is_empty() {
                    println!(
                        "Installed {} hook(s) at .git/hooks/: {}.",
                        report.installed.len(),
                        report.installed.join(", ")
                    );
                }
                if !report.removed.is_empty() {
                    println!(
                        "Removed {} hook(s) (submode downgrade): {}.",
                        report.removed.len(),
                        report.removed.join(", ")
                    );
                }
                if !report.already_present.is_empty() {
                    println!(
                        "  ({} already up to date: {})",
                        report.already_present.len(),
                        report.already_present.join(", ")
                    );
                }
            } else if report.yielded.is_empty() {
                println!(
                    "All {} reference-mode hooks already installed (no changes).",
                    report.already_present.len()
                );
            }
            match submode {
                morph_core::RepoSubmode::Stowaway => println!("  submode: stowaway"),
                morph_core::RepoSubmode::Solo => {
                    println!("  submode: solo — `git merge` is gated by pre-merge-commit hook");
                    println!(
                        "  bypass once with MORPH_NO_GATE=1; flip back with `morph install-hooks --stowaway`"
                    );
                }
            }
            if exclude_added {
                println!("Added .morph/ to .git/info/exclude (local to this clone).");
            }
        }

        Command::Capture { agent, strict } => capture::run(agent, strict, verbose)?,

        Command::Hook { event, args } => {
            run_hook(&event, &args)?;
        }

        Command::Clone {
            url,
            destination,
            branch,
            bare,
        } => {
            let dest =
                destination.unwrap_or_else(|| std::path::PathBuf::from(default_clone_dest(&url)));
            verbose_msg(
                verbose,
                &format!(
                    "cloning {} -> {} ({} clone)",
                    url,
                    dest.display(),
                    if bare { "bare" } else { "working" }
                ),
            );
            let outcome =
                morph_core::clone_repo(&url, &dest, morph_core::CloneOpts { branch, bare })?;
            let abs = dest
                .canonicalize()
                .unwrap_or_else(|_| std::env::current_dir().unwrap_or_default().join(&dest));
            println!(
                "Cloned {} into {}",
                url,
                if bare {
                    format!("{}/ (bare)", abs.display())
                } else {
                    abs.display().to_string()
                }
            );
            println!("  branch:  {} ({})", outcome.branch, outcome.tip.short());
            println!("  fetched: {} branch(es)", outcome.fetched.len());
        }

        #[cfg(feature = "cursor-setup")]
        Command::Setup { sub } => match sub {
            SetupCmd::Cursor { path } => {
                let root = std::path::Path::new(&path)
                    .canonicalize()
                    .unwrap_or_else(|_| path.clone());
                verbose_msg(
                    verbose,
                    &format!("setting up Cursor integration at {}", root.display()),
                );
                let report = setup::setup_cursor(&root)?;
                println!("Cursor integration installed in {}", root.display());
                println!("  Hook scripts: {}", report.hooks_written.join(", "));
                println!("  Rules: {}", report.rules_written.join(", "));
                println!(
                    "  .cursor/hooks.json: {}",
                    if report.hooks_json_updated {
                        "updated"
                    } else {
                        "unchanged"
                    }
                );
                println!(
                    "  .cursor/mcp.json: {}",
                    if report.mcp_json_updated {
                        "updated"
                    } else {
                        "unchanged"
                    }
                );
                println!("  morph-mcp: {}", report.mcp_command);
                if !report.mcp_command.contains('/') && !report.mcp_command.contains('\\') {
                    eprintln!(
                        "warning: could not locate `morph-mcp` on disk; wrote bare command name into mcp.json. Cursor on macOS doesn't inherit shell PATH, so the MCP server may fail to start. Set MORPH_MCP_PATH or edit .cursor/mcp.json with the absolute path."
                    );
                }
            }
            SetupCmd::Opencode { path } => {
                let root = std::path::Path::new(&path)
                    .canonicalize()
                    .unwrap_or_else(|_| path.clone());
                verbose_msg(
                    verbose,
                    &format!("setting up OpenCode integration at {}", root.display()),
                );
                let report = setup::setup_opencode(&root)?;
                println!("OpenCode integration installed in {}", root.display());
                println!(
                    "  opencode.json: {}",
                    if report.opencode_json_updated {
                        "updated"
                    } else {
                        "unchanged"
                    }
                );
                println!(
                    "  AGENTS.md: {}",
                    if report.agents_md_written {
                        "written"
                    } else {
                        "unchanged"
                    }
                );
                println!(
                    "  .opencode/plugins/morph-record.ts: {}",
                    if report.plugin_written {
                        "written"
                    } else {
                        "unchanged"
                    }
                );
                println!("  morph-mcp: {}", report.mcp_command);
            }
            SetupCmd::ClaudeCode { path, scope, mcp } => {
                let root = std::path::Path::new(&path)
                    .canonicalize()
                    .unwrap_or_else(|_| path.clone());
                verbose_msg(
                    verbose,
                    &format!("setting up Claude Code capture at {}", root.display()),
                );
                let user_dir = setup_claude::user_config_dir();
                let report = setup_claude::setup(
                    &root,
                    &setup_claude::Options {
                        scope,
                        mcp,
                        user_config_dir: user_dir.as_deref(),
                    },
                )?;
                println!("Claude Code sessions are now recorded.");
                println!(
                    "  hooks ({}): {}",
                    report.events.join(", "),
                    report.settings_path.display()
                );
                match scope {
                    ClaudeScope::Local if report.git_excluded => {
                        println!("  kept out of git (.git/info/exclude); teammates see no change")
                    }
                    ClaudeScope::Local => println!("  kept out of git; teammates see no change"),
                    ClaudeScope::Project => println!(
                        "  shared with the team once committed; the hook does nothing where morph is not installed"
                    ),
                    ClaudeScope::User => println!(
                        "  applies to every project; records only where a .morph/ exists"
                    ),
                }
                if report.mcp_registered {
                    println!("  MCP server `morph` registered in .mcp.json");
                }
                for item in &report.legacy_removed {
                    println!("  removed pre-0.49 setup: {item}");
                }
                println!("  check it: `morph status` lists sessions waiting for the next commit");
            }
            SetupCmd::Aoe {
                path,
                agent,
                skip_agents,
                no_bind_mount,
                no_dockerfile,
            } => {
                let root = std::path::Path::new(&path)
                    .canonicalize()
                    .unwrap_or_else(|_| path.clone());
                verbose_msg(
                    verbose,
                    &format!(
                        "setting up Agent of Empires integration at {}",
                        root.display()
                    ),
                );
                let opts = setup::AoeSetupOpts {
                    agents: agent,
                    skip_agents,
                    bind_mount: !no_bind_mount,
                    write_dockerfile: !no_dockerfile,
                };
                let report = setup::setup_aoe(&root, &opts)?;
                println!(
                    "Agent of Empires integration installed in {}",
                    root.display()
                );
                println!(
                    "  .agent-of-empires/config.toml: {}",
                    if report.config_toml_updated {
                        "updated"
                    } else {
                        "unchanged"
                    }
                );
                println!(
                    "  .agent-of-empires/Dockerfile.morph-aoe: {}",
                    if report.dockerfile_written {
                        "written"
                    } else {
                        "skipped"
                    }
                );
                println!(
                    "  AGENTS.md: {}",
                    if report.agents_md_written {
                        "written"
                    } else {
                        "unchanged"
                    }
                );
                if report.delegated.is_empty() {
                    println!("  Per-agent setups: skipped");
                } else {
                    println!("  Per-agent setups: {}", report.delegated.join(", "));
                }
            }
        },

        Command::Upgrade => {
            let cwd = std::env::current_dir()?;
            let repo_root = find_repo(&cwd)
                .ok_or_else(|| anyhow::anyhow!("not a morph repository (or any parent)"))?;
            let morph_dir = repo_root.join(".morph");
            let report = migrate_to_latest(&morph_dir)?;
            verbose_msg(
                verbose,
                &format!(
                    "{} → {} ({} step(s))",
                    report.initial_version,
                    report.final_version,
                    report.steps.len()
                ),
            );
            if report.is_noop() {
                println!(
                    "Store version is {} (latest). No upgrade needed.",
                    report.final_version
                );
            } else if report.steps.len() == 1 {
                let s = &report.steps[0];
                println!(
                    "Migrated store from {} to {} ({}).",
                    s.from, s.to, s.description
                );
            } else {
                let detail: Vec<String> = report
                    .steps
                    .iter()
                    .map(|s| format!("{}→{} ({})", s.from, s.to, s.description))
                    .collect();
                println!(
                    "Migrated store from {} to {} via {}.",
                    report.initial_version,
                    report.final_version,
                    detail.join(", ")
                );
            }

            // v0.40 standalone → reference migration. Pre-0.40 repos
            // could carry `repo_mode: "standalone"` in their config;
            // that flag is gone as of 0.40 (reference is the only
            // mode). The migration:
            //   1. Drop the legacy `repo_mode` key from config.
            //   2. If a sibling `.git/` exists, install the
            //      reference-mode hooks + `.git/info/exclude` line +
            //      capture `init_at_git_sha` so the repo gets the
            //      same wiring fresh `morph init` produces.
            //   3. If no `.git/` exists, error out with the recipe.
            let was_legacy = morph_core::is_legacy_standalone(&morph_dir)?;
            if was_legacy {
                if !morph_core::is_git_working_tree(&repo_root) {
                    anyhow::bail!(
                        "morph upgrade: this repo was Standalone (pre-0.40) and has no `.git/` \
                         alongside. v0.40+ requires git. Either run `git init` here and \
                         re-run `morph upgrade`, or pin to morph 0.39.x with `cargo install \
                         --version 0.39.2 morph-cli`."
                    );
                }
                morph_core::drop_legacy_repo_mode(&morph_dir)?;
                if morph_core::read_init_at_git_sha(&morph_dir)?.is_none() {
                    if let Some(sha) = morph_core::git_head_sha(&repo_root)? {
                        morph_core::write_init_at_git_sha(&morph_dir, &sha)?;
                    }
                }
                let submode = morph_core::read_repo_submode(&morph_dir)?;
                let report = morph_core::install_reference_hooks(&repo_root, submode)?;
                print_yielded_hooks(&report);
                let _ = morph_core::ensure_morph_in_git_info_exclude(&repo_root)?;
                println!(
                    "Migrated repo mode: standalone → reference. \
                     `.morph/` is now in `.git/info/exclude`. \
                     If `.morph/` was previously tracked by git, run \
                     `git rm -r --cached .morph && git commit` to stop tracking it."
                );
            }
        }

        Command::RemoteHelper { repo_root } => {
            // The helper intentionally bypasses `get_store` so it
            // can produce a clear "not a morph repository" message
            // for the SSH client instead of inheriting the CLI's
            // discover-via-cwd behavior.
            remote_helper::run(&repo_root)?;
        }

        Command::Forget {
            hash,
            reason,
            force,
            remote,
            dry_run,
            yes,
        } => {
            let (repo_root, _store_handle) = get_store(verbose)?;
            let morph_dir = repo_root.join(".morph");
            let fs_store = morph_core::FsStore::from_store_version(&morph_dir)?;

            let target = morph_core::resolve_hash_prefix(&fs_store, &hash)?;

            // Pre-flight: load and classify so dry-run / confirm
            // can be honest about what's about to die.
            if morph_core::Store::is_forgotten(&fs_store, &target)? {
                anyhow::bail!("{} is already forgotten in this store", target);
            }
            let obj = morph_core::Store::get(&fs_store, &target)?;
            let kind = morph_core::forget::forgettable_kind_label(&obj).ok_or_else(|| {
                anyhow::anyhow!(
                    "refused: {} is not a forgettable kind. \
                     `morph forget` only retires runs, traces, and prompt blobs; \
                     other kinds carry structural meaning the DAG depends on.",
                    target
                )
            })?;
            let referencing = morph_core::commits_referencing(&fs_store, &target)?;

            println!("Forget plan:");
            println!("  hash:     {}", target);
            println!("  kind:     {}", kind);
            println!("  reason:   {}", reason.as_deref().unwrap_or("(none)"));
            if referencing.is_empty() {
                println!("  commits:  0 (no commit references this hash)");
            } else {
                let preview: Vec<String> = referencing
                    .iter()
                    .take(3)
                    .map(|h| hex_prefix(&h.to_string(), 12).to_string())
                    .collect();
                let extra = if referencing.len() > 3 {
                    format!(" (+{} more)", referencing.len() - 3)
                } else {
                    String::new()
                };
                println!(
                    "  commits:  {} referencing: {}{}",
                    referencing.len(),
                    preview.join(", "),
                    extra
                );
                if !force {
                    println!(
                        "  refuse:   yes — pass --force to forget anyway \
                         (merge gate will read those refs as 'no claim')"
                    );
                }
            }
            if let Some(name) = &remote {
                println!(
                    "  remote:   {} (push tombstone with `morph push {}`)",
                    name, name
                );
            }

            if dry_run {
                println!("\n--dry-run: no objects deleted.");
                return Ok(());
            }

            if !referencing.is_empty() && !force {
                anyhow::bail!(
                    "refused: {} is named in evidence_refs of {} commit(s). \
                     Pass --force to forget anyway.",
                    target,
                    referencing.len()
                );
            }

            // Interactive confirmation. Non-TTY callers must pass
            // --yes; this stops a runaway script from forgetting
            // the wrong hash.
            if !yes {
                use std::io::IsTerminal;
                if !std::io::stdin().is_terminal() {
                    anyhow::bail!(
                        "morph forget refuses non-interactive input without --yes. \
                         Re-run as `morph forget {} --yes` (and consider --reason '<...>').",
                        hash
                    );
                }
                eprint!(
                    "Forget {} (kind={}). Type 'forget' to confirm: ",
                    target, kind
                );
                use std::io::Write;
                std::io::stderr().flush().ok();
                let mut line = String::new();
                std::io::stdin().read_line(&mut line)?;
                if line.trim() != "forget" {
                    anyhow::bail!("aborted: confirmation text did not match 'forget'");
                }
            }

            let actor = morph_core::resolve_author_for_repo(&morph_dir, None)?;
            let report =
                morph_core::forget_local(&fs_store, &target, &actor, reason.as_deref(), force)?;

            println!(
                "forgot {} {}; tombstone {}",
                report.original_kind, report.original_hash, report.tombstone_hash
            );
            if !report.referencing_commits.is_empty() {
                println!(
                    "{} commit(s) now read as 'no claim' on this evidence \
                     (merge gate will warn at next merge).",
                    report.referencing_commits.len()
                );
            }

            if let Some(name) = &remote {
                let remotes = morph_core::read_remotes(&morph_dir)?;
                if !remotes.contains_key(name) {
                    eprintln!(
                        "warning: remote '{}' is not configured. \
                         The tombstone is recorded locally; \
                         configure with `morph remote add {} <url>` and run \
                         `morph push {} <branch>` to ship it.",
                        name, name, name
                    );
                } else {
                    println!(
                        "Tombstone queued for remote '{}'. Run `morph push {} <branch>` \
                         to propagate.",
                        name, name
                    );
                }
            }

            println!("\nNote: {}", morph_core::RETROACTIVE_NOTE);
        }

        Command::Gc => {
            let (repo_root, store) = get_store(verbose)?;
            let morph_dir = repo_root.join(".morph");
            let fs_store = morph_core::FsStore::from_store_version(&morph_dir)?;
            let result = morph_core::gc(&fs_store, &morph_dir)?;
            if result.objects_removed == 0 {
                println!(
                    "Nothing to clean up. {} objects total.",
                    result.objects_before
                );
            } else {
                let freed_mb = result.bytes_freed as f64 / 1_048_576.0;
                println!(
                    "Removed {} unreachable objects ({:.1} MB freed). {} objects remaining.",
                    result.objects_removed, freed_mb, result.objects_after
                );
            }
            drop(store);
        }

        #[cfg(feature = "visualize")]
        Command::Visualize {
            path,
            port,
            interface,
        } => {
            let repo_root = path.canonicalize().unwrap_or(path);
            let morph_dir = if repo_root.join(".morph").exists() {
                repo_root.join(".morph")
            } else {
                find_repo(&repo_root)
                    .ok_or_else(|| anyhow::anyhow!("not a morph repository"))?
                    .join(".morph")
            };
            let addr = format!("{}:{}", interface, port)
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid address: {}:{}", interface, port))?;
            morph_serve::run_blocking(morph_dir, addr).map_err(|e| anyhow::anyhow!("{}", e))?;
        }

        #[cfg(feature = "visualize")]
        Command::Serve {
            repos,
            port,
            interface,
            org_policy,
        } => {
            let repo_entries = if repos.is_empty() {
                let cwd = std::env::current_dir()?;
                let repo_root = find_repo(&cwd).ok_or_else(|| {
                    anyhow::anyhow!("not a morph repository; specify --repo name=path")
                })?;
                vec![morph_serve::RepoEntry {
                    name: "default".into(),
                    morph_dir: repo_root.join(".morph"),
                }]
            } else {
                repos
                    .iter()
                    .map(|spec| {
                        let (name, path_str) = spec.split_once('=').ok_or_else(|| {
                            anyhow::anyhow!("repo spec must be name=path, got: {}", spec)
                        })?;
                        let path = PathBuf::from(path_str);
                        let morph_dir = if path.join(".morph").exists() {
                            path.join(".morph")
                        } else {
                            find_repo(&path)
                                .ok_or_else(|| {
                                    anyhow::anyhow!("not a morph repository: {}", path_str)
                                })?
                                .join(".morph")
                        };
                        Ok(morph_serve::RepoEntry {
                            name: name.to_string(),
                            morph_dir,
                        })
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?
            };
            let addr: std::net::SocketAddr = format!("{}:{}", interface, port)
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid address: {}:{}", interface, port))?;
            morph_serve::run_service(morph_serve::ServiceConfig {
                repos: repo_entries,
                addr,
                org_policy_path: org_policy,
            })
            .map_err(|e| anyhow::anyhow!("{}", e))?;
        }

        Command::Diff {
            old_ref,
            new_ref,
            json,
        } => {
            let (_repo_root, store) = get_store(verbose)?;
            let old_hash = resolve_ref_name(&store, &old_ref)?;
            let new_hash = resolve_ref_name(&store, &new_ref)?;
            let entries = morph_core::diff_commits(&store, &old_hash, &new_hash)?;
            if json {
                let changes: Vec<_> = entries
                    .iter()
                    .map(|e| {
                        serde_json::json!({
                            "status": e.status.to_string(),
                            "path": e.path,
                        })
                    })
                    .collect();
                let body = serde_json::json!({
                    "from": { "ref": old_ref, "hash": old_hash.to_string() },
                    "to":   { "ref": new_ref, "hash": new_hash.to_string() },
                    "changes": changes,
                    "count": entries.len(),
                });
                print_json(&body)?;
            } else {
                for e in &entries {
                    println!("{}  {}", e.status, e.path);
                }
            }
        }

        Command::Tag { name, delete, json } => {
            let (_repo_root, store) = get_store(verbose)?;
            if delete {
                let name = name.ok_or_else(|| anyhow::anyhow!("tag name required with -d"))?;
                morph_core::delete_tag(&store, &name)?;
                println!("Deleted tag {}", name);
            } else if let Some(name) = name {
                let head = morph_core::resolve_head(&store)?
                    .ok_or_else(|| anyhow::anyhow!("no commit yet"))?;
                morph_core::create_tag(&store, &name, &head)?;
                println!("Tagged {} as {}", head, name);
            } else {
                let tags = morph_core::list_tags(&store)?;
                if json {
                    let entries: Vec<_> = tags
                        .iter()
                        .map(|(name, hash)| {
                            serde_json::json!({
                                "name": name,
                                "hash": hash.to_string(),
                                "short": hash.short(),
                            })
                        })
                        .collect();
                    let body = serde_json::json!({ "tags": entries, "count": tags.len() });
                    print_json(&body)?;
                } else {
                    for (name, hash) in &tags {
                        println!("{}  {}", name, hash);
                    }
                }
            }
        }

        Command::Stash { sub } => {
            let (repo_root, _store) = get_store(verbose)?;
            let morph_dir = repo_root.join(".morph");
            match sub {
                StashCmd::Save { message } => {
                    let entry = morph_core::stash_save(&morph_dir, message.as_deref())?;
                    println!(
                        "Saved stash {}{}",
                        entry.id,
                        entry
                            .message
                            .as_ref()
                            .map(|m| format!(": {}", m))
                            .unwrap_or_default()
                    );
                }
                StashCmd::Pop => {
                    let entry = morph_core::stash_pop(&morph_dir)?;
                    println!(
                        "Restored stash {}{}",
                        entry.id,
                        entry
                            .message
                            .as_ref()
                            .map(|m| format!(": {}", m))
                            .unwrap_or_default()
                    );
                }
                StashCmd::List => {
                    for (i, entry) in morph_core::stash_list(&morph_dir)?.iter().enumerate() {
                        println!(
                            "stash@{{{}}}: {}",
                            i,
                            entry.message.as_deref().unwrap_or("(no message)")
                        );
                    }
                }
            }
        }

        Command::Revert { commit, author } => {
            let (_repo_root, store) = get_store(verbose)?;
            let hash = resolve_obj_hash(store.as_ref(), &commit)?;
            let revert_hash = morph_core::revert_commit(&store, &hash, author)?;
            println!("{}", revert_hash);
        }

        Command::Prompt { sub } => match sub {
            PromptCmd::Write { file, json } => prompt::write(verbose, &file, json)?,
            PromptCmd::Merge {
                base,
                ours,
                theirs,
                json,
            } => prompt::merge(verbose, [&base, &ours, &theirs], json)?,
            PromptCmd::Create { path } => {
                let (repo_root, store) = get_store(verbose)?;
                let full = if path.is_absolute() {
                    path
                } else {
                    repo_root.join(&path)
                };
                let obj = morph_core::blob_from_prompt_file(&full)?;
                let hash = store.put(&obj)?;
                println!("{}", hash);
            }
            PromptCmd::Materialize { hash, output } => {
                let (repo_root, store) = get_store(verbose)?;
                let h = resolve_obj_hash(store.as_ref(), &hash)?;
                let dest = output.unwrap_or_else(|| {
                    repo_root
                        .join(".morph")
                        .join("prompts")
                        .join(format!("{}.prompt", h))
                });
                morph_core::materialize_blob(&store, &h, &dest)?;
                println!("Materialized to {}", dest.display());
            }
            PromptCmd::Log {
                revision,
                max_count,
                json,
            } => prompt::log(verbose, &revision, max_count, json)?,
            PromptCmd::Diff {
                from,
                to,
                recorded,
                json,
            } => prompt::diff(verbose, &from, &to, recorded, json)?,
            PromptCmd::Show {
                run_ref,
                run_upgrade,
                json,
                all,
                manifest,
                recorded,
            } => {
                prompt::show(
                    verbose,
                    &run_ref,
                    run_upgrade,
                    json,
                    all,
                    manifest,
                    recorded,
                )?;
            }
        },

        Command::Pipeline { sub } => match sub {
            PipelineCmd::Create { path } => {
                let (repo_root, store) = get_store(verbose)?;
                let full = if path.is_absolute() {
                    path
                } else {
                    repo_root.join(&path)
                };
                let obj = morph_core::pipeline_from_file(&full)?;
                println!("{}", store.put(&obj)?);
            }
            PipelineCmd::FromTrace { trace } => {
                let (_, store) = get_store(verbose)?;
                let hash = resolve_obj_hash(store.as_ref(), &trace)?;
                let MorphObject::Trace(trace) = store.get(&hash)? else {
                    anyhow::bail!("expected a trace at {hash}");
                };
                println!(
                    "{}",
                    morph_core::extract::store_session_pipeline(store.as_ref(), &trace.events)?
                );
            }
            PipelineCmd::IdentityHash => {
                let (_repo_root, store) = get_store(verbose)?;
                println!("{}", store.put(&morph_core::identity_pipeline())?);
            }
            PipelineCmd::Show { hash } => {
                let (_repo_root, store) = get_store(verbose)?;
                let obj = store.get(&resolve_obj_hash(store.as_ref(), &hash)?)?;
                print_json(&obj)?;
            }
            PipelineCmd::Extract { from_run } => {
                let (_repo_root, store) = get_store(verbose)?;
                let run_hash = resolve_obj_hash(store.as_ref(), &from_run)?;
                println!(
                    "{}",
                    morph_core::extract_pipeline_from_run(&store, &run_hash)?
                );
            }
        },

        Command::Status { json } => status::run(verbose, json)?,

        Command::Files { json } => {
            let (repo_root, store) = get_store(verbose)?;
            let entries = morph_core::status(&store, &repo_root)?;
            if json {
                let items: Vec<_> = entries
                    .iter()
                    .map(|e| {
                        serde_json::json!({
                            "path": e.path.display().to_string(),
                            "status": if e.in_store { "tracked" } else { "new" },
                            "hash": e.hash.as_ref().map(|h| h.to_string()),
                        })
                    })
                    .collect();
                let body = serde_json::json!({ "files": items, "count": entries.len() });
                print_json(&body)?;
                return Ok(());
            }
            if entries.is_empty() {
                println!("No files to track");
                return Ok(());
            }
            for e in entries {
                let status = if e.in_store { "tracked" } else { "new" };
                let hash_str = e.hash.as_ref().map(|h| h.to_string()).unwrap_or_default();
                println!("{} {} {}", status, hash_str, e.path.display());
            }
        }

        Command::Add { paths } => {
            let (repo_root, store) = get_store(verbose)?;
            let any_dir = paths
                .iter()
                .any(|p| p.as_os_str() == "." || repo_root.join(p).is_dir());
            let hashes = morph_core::add_paths(&store, &repo_root, &paths)?;
            // .morph/prompts and .morph/evals can be staged as Morph
            // objects. They and the rest of the store stay out of Git.
            if morph_core::is_git_working_tree(&repo_root) {
                let private = repo_root.join(".morph");
                let files = paths
                    .into_iter()
                    .filter(|p| !repo_root.join(p).starts_with(&private))
                    .collect::<Vec<_>>();
                if !files.is_empty() {
                    morph_core::reference::commit::stage(&repo_root, &files)?;
                }
            }
            if any_dir && !verbose {
                if !hashes.is_empty() {
                    eprintln!(
                        "{} file{} staged",
                        hashes.len(),
                        if hashes.len() == 1 { "" } else { "s" }
                    );
                }
            } else {
                for h in &hashes {
                    println!("{}", h);
                }
            }
        }

        Command::Commit {
            measurement,
            message,
            pipeline,
            eval_suite,
            metrics,
            author,
            from_run,
            sessions,
            no_sessions,
            staged,
            allow_empty_metrics,
            new_cases,
            no_auto_run,
            no_test,
            rerun,
            json,
            allow_empty_commit,
        } => {
            let (repo_root, store) = get_store(verbose)?;
            let morph_dir = repo_root.join(".morph");
            let version = env!("CARGO_PKG_VERSION");
            let measurement = measurement::read(measurement)?;
            let selection = session::selection(store.as_ref(), &sessions, no_sessions)?;
            // `morph commit` is a thin wrapper around `git commit`
            // with `MORPH_INTERNAL=1` to suppress the post-commit
            // hook, followed by an explicit morph mirror tagged
            // `morph_origin = "cli"`. Reference mode is the only
            // mode (v0.40+); the `is_git_working_tree` guard exists
            // so unit-test tempdirs without a `.git/` fall through
            // to the legacy structural commit path.
            if morph_core::is_git_working_tree(&repo_root) {
                run_reference_commit(
                    store.as_ref(),
                    &repo_root,
                    &morph_dir,
                    version,
                    &message,
                    metrics.as_deref(),
                    measurement.as_ref(),
                    from_run.as_deref(),
                    new_cases.as_deref(),
                    eval_suite.as_deref(),
                    pipeline.as_deref(),
                    author.as_deref(),
                    allow_empty_metrics,
                    allow_empty_commit,
                    selection.as_deref(),
                    staged,
                    no_auto_run,
                    no_test,
                    rerun,
                    json,
                )?;
                if let Err(e) = morph_core::clear_last_run(&morph_dir) {
                    eprintln!(
                        "warning: could not clear LAST_RUN breadcrumb after commit: {}",
                        e
                    );
                }
                return Ok(());
            }
            // Phase 2 (v0.44+): mirror the reference-mode auto-run on
            // the standalone path so spec tests (which run in
            // tempdirs without a `.git/`) and any remaining
            // standalone users get the same one-command commit
            // ergonomics.
            if !no_auto_run {
                maybe_run_configured_test(
                    store.as_ref(),
                    &repo_root,
                    &morph_dir,
                    no_test,
                    rerun,
                    from_run.is_some(),
                )?;
            }
            // Reference-mode-only flag: a no-op for standalone commits
            // since we don't shell out to git here.
            let _ = allow_empty_commit;
            let prog_hash = pipeline
                .as_deref()
                .map(|s| resolve_obj_hash(store.as_ref(), s))
                .transpose()?;
            let policy = morph_core::read_policy(&morph_dir)?;
            // Resolve --eval-suite, falling back to the policy default
            // when unset so commits inherit the latest registered
            // acceptance suite instead of pointing at an empty one.
            let suite_hash = match eval_suite.as_deref() {
                Some(s) => Some(resolve_obj_hash(store.as_ref(), s)?),
                None => match policy.default_eval_suite.as_deref() {
                    Some(s) => Some(resolve_obj_hash(store.as_ref(), s)?),
                    None => None,
                },
            };

            // Phase 7 step 1: when neither `--from-run` nor `--metrics`
            // is supplied (and `--no-auto-run` isn't set), pick up the
            // most recent `morph eval run` from `.morph/LAST_RUN.json`
            // — but only if HEAD and the staging index still match
            // what they were when the run was recorded. Stale
            // breadcrumbs are skipped with a stderr nudge so the user
            // can see why their evidence wasn't attached.
            let auto_run_hash: Option<Hash> = if no_auto_run || from_run.is_some() {
                None
            } else {
                match morph_core::resolve_fresh_last_run(store.as_ref(), &morph_dir) {
                    Ok((Some(last), _)) => match Hash::from_hex(&last.run) {
                        Ok(h) => Some(h),
                        Err(e) => {
                            eprintln!("warning: ignoring LAST_RUN breadcrumb (bad hash): {}", e);
                            None
                        }
                    },
                    Ok((None, Some(reason))) => {
                        eprintln!(
                            "warning: ignoring stale `morph eval run` evidence ({}). \
                             Re-run `morph eval run` to refresh, or pass \
                             --metrics / --from-run / --no-auto-run.",
                            reason.as_human(),
                        );
                        None
                    }
                    Ok((None, None)) => None,
                    Err(e) => {
                        eprintln!("warning: could not read LAST_RUN breadcrumb: {}", e);
                        None
                    }
                }
            };

            let mut observed_metrics: std::collections::BTreeMap<String, f64> = metrics
                .as_deref()
                .map(serde_json::from_str)
                .transpose()
                .map_err(|e| anyhow::anyhow!("invalid --metrics JSON: {}", e))?
                .unwrap_or_default();
            // Auto-attach the run's metrics only when the user didn't
            // pass `--metrics`. Explicit metrics always win so CI
            // scripts retain deterministic, repeatable input even
            // when a stale breadcrumb is sitting on disk.
            //
            // Precedence inside this branch:
            //   1. `--from-run <hash>` — the user explicitly nominated
            //      a run as evidence, so propagate its `metrics` map
            //      into observed_metrics. Without this, --from-run
            //      silently produced metrics-less commits even though
            //      the run had full evidence — the merge gate had no
            //      data to compare and `morph eval gaps` kept
            //      reporting `empty_head_metrics`.
            //   2. `LAST_RUN.json` breadcrumb (auto_run_hash) — the
            //      single-use bridge written by `morph eval run`,
            //      consumed silently by the next `morph commit`.
            if metrics.is_none() {
                if let Some(s) = from_run.as_deref() {
                    let run_hash = resolve_obj_hash(store.as_ref(), s)?;
                    match store.get(&run_hash) {
                        Ok(MorphObject::Run(run)) => {
                            if !run.metrics.is_empty() {
                                let preview: Vec<String> = run
                                    .metrics
                                    .iter()
                                    .map(|(k, v)| format!("{}={}", k, v))
                                    .collect();
                                eprintln!(
                                    "attaching evidence from run {}: {}",
                                    run_hash.short(),
                                    preview.join(", "),
                                );
                                observed_metrics = run.metrics.clone();
                            }
                        }
                        Ok(_) => {
                            eprintln!(
                                "warning: --from-run {} is not a Run object; metrics not attached",
                                run_hash.short(),
                            );
                        }
                        Err(e) => {
                            eprintln!(
                                "warning: could not load run from --from-run {}: {}",
                                run_hash.short(),
                                e,
                            );
                        }
                    }
                } else if let Some(ref run_hash) = auto_run_hash {
                    match store.get(run_hash) {
                        Ok(MorphObject::Run(run)) => {
                            if !run.metrics.is_empty() {
                                let preview: Vec<String> = run
                                    .metrics
                                    .iter()
                                    .map(|(k, v)| format!("{}={}", k, v))
                                    .collect();
                                eprintln!(
                                    "attaching evidence from run {}: {}",
                                    run_hash.short(),
                                    preview.join(", "),
                                );
                                observed_metrics = run.metrics.clone();
                            }
                        }
                        Ok(_) => {
                            eprintln!(
                                "warning: LAST_RUN breadcrumb points at non-Run object {}; ignoring",
                                run_hash.short(),
                            );
                        }
                        Err(e) => {
                            eprintln!(
                                "warning: could not load run from LAST_RUN breadcrumb: {}",
                                e
                            );
                        }
                    }
                }
            }

            // Phase 2: enforce required_metrics from policy unless escape hatch is set.
            if !allow_empty_metrics {
                let missing = morph_core::missing_required_metrics(&policy, &observed_metrics);
                if !missing.is_empty() {
                    return Err(anyhow::anyhow!(
                        "policy requires metrics that are missing: [{}]. \
                         Pass --metrics with these keys, run `morph eval record`, \
                         or override with --allow-empty-metrics. \
                         (Configured in .morph/config.json under policy.required_metrics.)",
                        missing.join(", ")
                    ));
                }
            }
            let provenance = match from_run
                .as_ref()
                .map(|s| resolve_obj_hash(store.as_ref(), s))
                .transpose()?
            {
                Some(run_hash) => Some(morph_core::resolve_provenance_from_run(&store, &run_hash)?),
                None => match &auto_run_hash {
                    Some(h) => Some(morph_core::resolve_provenance_from_run(&store, h)?),
                    None => None,
                },
            };

            let branch = morph_core::current_branch(&store)?.unwrap_or_else(|| "main".to_string());
            let is_root = morph_core::resolve_head(&store)?.is_none();
            let head_before_commit = morph_core::resolve_head(&store)?;
            let index = morph_core::read_index(&morph_dir)?;
            let file_count = index.entries.len();
            let metrics_were_empty = observed_metrics.is_empty();

            // Phase 7 step 3: when `--new-cases` is unset, auto-detect
            // newly introduced acceptance cases by diffing the
            // about-to-commit suite against HEAD's suite. Pass
            // `--new-cases ""` to opt out without listing manual ids.
            let auto_new_cases: Option<Vec<String>> = if new_cases.is_some() {
                None
            } else {
                let head_suite_hash: Option<Hash> = match head_before_commit.as_ref() {
                    Some(h) => match store.get(h) {
                        Ok(MorphObject::Commit(c)) => Hash::from_hex(&c.eval_contract.suite).ok(),
                        _ => None,
                    },
                    None => None,
                };
                let diff = morph_core::diff_suite_case_ids(
                    store.as_ref(),
                    suite_hash.as_ref(),
                    head_suite_hash.as_ref(),
                )?;
                if diff.is_empty() {
                    None
                } else {
                    Some(diff)
                }
            };

            let resolved_author =
                morph_core::resolve_author_for_repo(&morph_dir, author.as_deref())?;
            let hash = morph_core::commit::create_tree_commit_with_sessions(
                &store,
                &repo_root,
                prog_hash.as_ref(),
                suite_hash.as_ref(),
                observed_metrics,
                message.clone(),
                Some(resolved_author),
                Some(version),
                provenance.as_ref(),
                selection.as_deref(),
                morph_core::measurement::Input {
                    spec: measurement.as_ref(),
                    run: if metrics.is_none() {
                        provenance
                            .as_ref()
                            .and_then(|p| p.evidence_refs.first())
                            .map(|s| Hash::from_hex(s))
                            .transpose()?
                    } else {
                        None
                    },
                },
            )?;

            // Phase 6b: record which acceptance cases this commit
            // introduces via an `introduces_cases` annotation. The
            // case ids are caller-defined; we just split, trim, and
            // store them so merge planning can show provenance.
            // Phase 7 step 3 extension: when `--new-cases` is unset
            // we substitute the suite-diff result.
            let cases_for_annotation: Option<Vec<String>> = match new_cases.as_deref() {
                Some(arg) => Some(morph_core::parse_introduces_cases_arg(arg)),
                None => auto_new_cases,
            };
            if let Some(cases) = cases_for_annotation {
                if let Some(ann) = morph_core::build_introduces_cases_annotation(
                    &hash,
                    &cases,
                    Some(branch.clone()),
                ) {
                    store.put(&ann)?;
                }
            }

            // Phase 7 step 1 cleanup: clear the breadcrumb after a
            // successful commit so a follow-up `morph commit` doesn't
            // silently re-attach the same run. The breadcrumb is
            // single-use by design — its job is to bridge the
            // `eval run` → `commit` boundary, not to persist evidence.
            if let Err(e) = morph_core::clear_last_run(&morph_dir) {
                eprintln!(
                    "warning: could not clear LAST_RUN breadcrumb after commit: {}",
                    e
                );
            }

            // Phase 1a: warn when committing without observed_metrics.
            // Morph cannot enforce behavioral merge gating without
            // evidence; print a stderr nudge so the leak is visible.
            if metrics_were_empty {
                eprintln!(
                    "warning: commit has no observed_metrics. Morph cannot enforce \
                     behavioral merge gating without evidence. Pass --metrics, \
                     run `morph eval record` / `morph eval run`, or set a policy \
                     via `morph policy init`."
                );
            }

            if json {
                let out = serde_json::json!({
                    "hash": hash.to_string(),
                    "branch": branch,
                    "root_commit": is_root,
                    "message": message,
                    "files_committed": file_count,
                });
                println!("{}", serde_json::to_string(&out)?);
            } else {
                let short = hash.short();
                let root_tag = if is_root { " (root-commit)" } else { "" };
                let first_line = message.lines().next().unwrap_or("");
                println!("[{}{} {}] {}", branch, root_tag, short, first_line);
                if file_count > 0 {
                    println!(
                        " {} file{} committed",
                        file_count,
                        if file_count == 1 { "" } else { "s" }
                    );
                }
            }
        }

        Command::Show { hash } => {
            let (_repo_root, store) = get_store(verbose)?;
            let obj = store.get_filtered(&resolve_obj_hash(store.as_ref(), &hash)?, |_| true)?;
            print_json(&obj)?;
        }

        Command::Log {
            ref_name,
            max_count,
            oneline,
            full_hash,
            json,
        } => {
            let (_repo_root, store) = get_store(verbose)?;
            let mut hashes = morph_core::log_from(&store, &ref_name)?;
            if let Some(n) = max_count {
                hashes.truncate(n);
            }
            if json {
                return print_json(&morph_core::commit::log_summary(store.as_ref(), &hashes)?);
            }
            for h in &hashes {
                if let MorphObject::Commit(c) = store.get(h)? {
                    let h_str = h.to_string();
                    let display_hash = if full_hash { h_str.clone() } else { h.short() };
                    let subject = c.message.lines().next().unwrap_or("");
                    if oneline {
                        println!("{}  {}", display_hash, subject);
                    } else {
                        let ver_tag = c
                            .morph_version
                            .as_deref()
                            .map(|v| format!("[v{}]", v))
                            .unwrap_or_else(|| "[pre-tree]".into());
                        let tree_tag = if c.tree.is_some() {
                            ""
                        } else {
                            " (no file tree)"
                        };
                        println!(
                            "{} {} {}{} {}",
                            display_hash, ver_tag, subject, tree_tag, c.author
                        );
                    }
                }
            }
        }

        Command::Head { json } => {
            let (_repo_root, store) = get_store(verbose)?;
            let head_hash = morph_core::resolve_head(&store)?
                .ok_or_else(|| anyhow::anyhow!("no commit yet on this branch"))?;
            let branch = morph_core::current_branch(&store)?;
            if json {
                return print_json(&morph_core::commit::head_summary(
                    store.as_ref(),
                    &head_hash,
                    branch.as_deref(),
                )?);
            }
            let MorphObject::Commit(commit) = store.get(&head_hash)? else {
                anyhow::bail!("HEAD does not point to a commit");
            };
            let where_ = match &branch {
                Some(b) => format!("on branch {}", b),
                None => "in detached HEAD state".to_string(),
            };
            let subject = commit.message.lines().next().unwrap_or("");
            println!("HEAD {} ({})", head_hash.short(), where_);
            println!("    {}", subject);
            println!("    {}  {}", commit.author, commit.timestamp);
        }

        Command::Identify { revision, json } => {
            let (_repo_root, store) = get_store(verbose)?;
            let resolved = resolve_obj_hash(store.as_ref(), &revision)?;
            let obj = store.get(&resolved)?;
            let kind = obj.kind_str();
            let h_str = resolved.to_string();
            if json {
                let mut body = serde_json::json!({
                    "input": revision,
                    "hash": h_str,
                    "short": short_hash_str(&h_str),
                    "type": kind,
                });
                if let MorphObject::Commit(c) = &obj {
                    body["message"] = serde_json::Value::String(c.message.clone());
                    body["author"] = serde_json::Value::String(c.author.clone());
                    body["timestamp"] = serde_json::Value::String(c.timestamp.clone());
                }
                print_json(&body)?;
            } else {
                println!("{}\t{}", h_str, kind);
            }
        }

        Command::Branch {
            name,
            set_upstream,
            json,
        } => {
            let (repo_root, store) = get_store(verbose)?;
            // `branch --set-upstream <remote>/<branch>` works on
            // the named branch (or current if unspecified).
            if let Some(spec) = set_upstream {
                let target = match name.as_ref() {
                    Some(n) => n.clone(),
                    None => morph_core::current_branch(&store)?.ok_or_else(|| {
                        anyhow::anyhow!(
                            "no current branch (detached HEAD?); name a branch explicitly"
                        )
                    })?,
                };
                let (remote, upstream_branch) = spec
                    .split_once('/')
                    .ok_or_else(|| anyhow::anyhow!("expected <remote>/<branch>, got: {}", spec))?;
                morph_core::set_branch_upstream(
                    &repo_root.join(".morph"),
                    &target,
                    morph_core::BranchUpstream {
                        remote: remote.to_string(),
                        branch: upstream_branch.to_string(),
                    },
                )?;
                println!(
                    "Branch '{}' set up to track '{}/{}'",
                    target, remote, upstream_branch
                );
                return Ok(());
            }
            if let Some(branch_name) = name {
                let head = morph_core::resolve_head(&store)?
                    .ok_or_else(|| anyhow::anyhow!("no commit yet; make a commit first"))?;
                store.ref_write(&format!("heads/{}", branch_name), &head)?;
                // Reference mode (v0.40+): mirror the morph branch
                // ref into git so `morph checkout`, `morph merge`,
                // and the underlying `git merge` see the same set
                // of branches. Idempotent: if the branch already
                // exists in git we leave it alone.
                if morph_core::is_git_working_tree(&repo_root) {
                    let _ = std::process::Command::new("git")
                        .current_dir(&repo_root)
                        .args(["branch", "--quiet", &branch_name])
                        .status();
                }
                println!("Created branch {}", branch_name);
            } else {
                // Use the transport-neutral `list_branches` so the
                // same listing works against an SSH-backed remote
                // store (PR5 Stage D) without any code change here.
                let current = morph_core::current_branch(&store)?;
                let mut branches = store.list_branches()?;
                branches.sort_by(|a, b| a.0.cmp(&b.0));
                if json {
                    let entries: Vec<_> = branches
                        .iter()
                        .map(|(name, hash)| {
                            let h_str = hash.to_string();
                            serde_json::json!({
                                "name": name,
                                "hash": h_str,
                                "short": short_hash_str(&h_str),
                                "current": current.as_deref() == Some(name.as_str()),
                            })
                        })
                        .collect();
                    let body = serde_json::json!({
                        "current": current,
                        "branches": entries,
                        "count": branches.len(),
                    });
                    print_json(&body)?;
                } else {
                    for (name, _hash) in branches {
                        let mark = if current.as_deref() == Some(&name) {
                            "* "
                        } else {
                            "  "
                        };
                        println!("{}{}", mark, name);
                    }
                }
            }
        }

        Command::Checkout { ref_name } => {
            let (repo_root, store) = get_store(verbose)?;
            // Reference mode (v0.40+): in a git working tree, the
            // git checkout is what actually moves files around and
            // updates `HEAD`. Drive git first; the post-checkout
            // hook (or the explicit morph step below) updates morph
            // refs to keep them aligned. Skip the git step for bare
            // hex hashes — git wouldn't know about a morph object
            // hash, and morph's detached-HEAD semantics still apply.
            let is_hex_hash =
                ref_name.len() == 64 && ref_name.chars().all(|c| c.is_ascii_hexdigit());
            if !is_hex_hash && morph_core::is_git_working_tree(&repo_root) {
                let status = std::process::Command::new("git")
                    .current_dir(&repo_root)
                    .args(["checkout", "--quiet", &ref_name])
                    .env("MORPH_INTERNAL", "1")
                    .status();
                if let Ok(s) = &status {
                    if !s.success() {
                        return Err(anyhow::anyhow!(
                            "git checkout {} failed (exit {})",
                            ref_name,
                            s.code().unwrap_or(-1)
                        ));
                    }
                }
            }
            let (hash, tree_restored) = morph_core::checkout_tree(&store, &repo_root, &ref_name)?;
            if is_hex_hash {
                println!("Detached HEAD at {}", hash);
            } else {
                println!(
                    "Switched to branch {}",
                    ref_name.trim_start_matches("heads/")
                );
            }
            if tree_restored {
                verbose_msg(verbose, "working tree restored from commit tree");
            }
        }

        Command::Session { sub } => do_session_dispatch(verbose, sub)?,

        Command::Inspect { sub } => inspect::run_inspect(verbose, sub)?,

        Command::Eval { sub } => match sub {
            EvalCmd::Record { file } => {
                let (repo_root, _store) = get_store(verbose)?;
                let full = if file.is_absolute() {
                    file
                } else {
                    repo_root.join(&file)
                };
                let metrics = morph_core::record_eval_metrics(&full)?;
                print_json(&metrics)?;
            }
            EvalCmd::FromOutput {
                runner,
                file,
                record,
            } => {
                let stdout_text = if file.as_os_str() == "-" {
                    use std::io::Read;
                    let mut buf = String::new();
                    std::io::stdin().read_to_string(&mut buf)?;
                    buf
                } else if file.is_absolute() {
                    std::fs::read_to_string(&file)?
                } else {
                    // Resolve relative paths from the repo root when one
                    // is available, otherwise fall back to the cwd so
                    // the command works outside a repo (handy for one-off
                    // scripts piping CI output).
                    match get_store(verbose) {
                        Ok((repo_root, _store)) => std::fs::read_to_string(repo_root.join(&file))?,
                        Err(_) => std::fs::read_to_string(&file)?,
                    }
                };
                let metrics = morph_core::parse_with_runner(&runner, &stdout_text, None);
                if record {
                    let (repo_root, store) = get_store(verbose)?;
                    let hash = morph_core::record_eval_run(
                        store.as_ref(),
                        &metrics,
                        &runner,
                        None,
                        Some(&stdout_text),
                        None,
                    )?;
                    write_last_run_breadcrumb(&store, &repo_root, &hash);
                    println!("{}", hash);
                } else {
                    print_json(&metrics)?;
                }
            }
            EvalCmd::Add {
                paths,
                suite,
                no_default,
                no_set_default,
            } => {
                do_eval_add(verbose, paths, suite, no_default, no_set_default)?;
            }
            EvalCmd::Rebuild {
                paths,
                no_set_default,
            } => {
                do_eval_rebuild(verbose, paths, no_set_default)?;
            }
            EvalCmd::Show { suite, json } => {
                do_eval_show(verbose, suite, json)?;
            }
            EvalCmd::Gaps { json, fail_on_gap } => {
                let (repo_root, store) = get_store(verbose)?;
                let morph_dir = repo_root.join(".morph");
                let changes = morph_core::working_status(&store, &repo_root)?;
                let gaps = morph_core::compute_eval_gaps(
                    &morph_dir,
                    store.as_ref(),
                    changes.len() as u64,
                )?;
                if json {
                    let body = serde_json::json!({
                        "gaps": gaps,
                        "count": gaps.len(),
                    });
                    print_json(&body)?;
                } else if gaps.is_empty() {
                    println!("No behavioral evidence gaps detected.");
                } else {
                    println!("Found {} gap(s):", gaps.len());
                    for g in &gaps {
                        let kind = g.get("kind").and_then(|v| v.as_str()).unwrap_or("?");
                        let hint = g.get("hint").and_then(|v| v.as_str()).unwrap_or("");
                        println!("  - {}: {}", kind, hint);
                    }
                }
                if fail_on_gap && !gaps.is_empty() {
                    std::process::exit(1);
                }
            }
            EvalCmd::Run {
                json,
                runner,
                cwd,
                command,
            } => {
                if command.is_empty() {
                    return Err(anyhow::anyhow!(
                        "no command supplied. Usage: morph eval run -- cargo test --workspace"
                    ));
                }
                let (repo_root, store) = get_store(verbose)?;
                morph_core::clear_last_run(&repo_root.join(".morph"))?;
                let outcome = morph_core::run_test_command(
                    store.as_ref(),
                    &repo_root,
                    &command,
                    &runner,
                    cwd.as_deref(),
                )?;
                if outcome.metrics.is_empty() {
                    eprintln!(
                        "warning: no metrics extracted from `{}` (runner={}). \
                         Pass `--runner cargo|pytest|vitest|jest|go` explicitly \
                         if auto-detection failed.",
                        command.join(" "),
                        runner,
                    );
                }
                if json {
                    println!(
                        "{}",
                        serde_json::to_string(&outcome.receipt(store.as_ref())?)?
                    );
                } else {
                    println!("{}", outcome.run_hash);
                }
                if outcome.exit_code == Some(0) {
                    write_last_run_breadcrumb(&store, &repo_root, &outcome.run_hash);
                } else {
                    // Keep the failed run inspectable, never automatically reusable.
                    std::process::exit(outcome.exit_code.unwrap_or(1));
                }
            }
        },

        Command::MergePlan {
            branch,
            retire,
            json,
        } => {
            let (repo_root, store) = get_store(verbose)?;
            let retired: Option<Vec<String>> =
                retire.map(|s| s.split(',').map(|m| m.trim().to_string()).collect());
            let policy = morph_core::read_policy(&repo_root.join(".morph"))?;
            let plan = morph_core::prepare_merge(&store, &branch, None, retired.as_deref())?
                .with_directions(&policy.directions);
            if json {
                println!("{}", plan.report(store.as_ref())?);
            } else {
                print!("{}", plan.format_plan());
            }
        }

        Command::Merge {
            measurement,
            branch,
            cont,
            abort,
            message,
            pipeline,
            eval_suite,
            metrics,
            author,
            retire,
            retire_reason,
            sub,
        } => {
            run_merge(
                verbose,
                branch,
                cont,
                abort,
                message,
                pipeline,
                eval_suite,
                metrics,
                author,
                retire,
                retire_reason,
                measurement::read(measurement)?,
                sub,
            )?;
        }

        Command::Rollup {
            base_ref,
            tip_ref,
            message,
        } => {
            let (_repo_root, store) = get_store(verbose)?;
            println!(
                "{}",
                morph_core::rollup(&store, &base_ref, &tip_ref, message)?
            );
        }

        Command::Remote { sub } => match sub {
            RemoteCmd::Add { name, path } => {
                let (repo_root, _store) = get_store(verbose)?;
                let morph_dir = repo_root.join(".morph");
                // PR5 Stage F: URL-shaped remotes (`ssh://...`,
                // `user@host:path`) are stored verbatim. Plain paths
                // are still resolved to absolute so the remote
                // works from any cwd.
                let raw = path.to_string_lossy().to_string();
                let stored =
                    if morph_core::ssh_store::SshUrl::parse(&raw).is_some() || path.is_absolute() {
                        raw
                    } else {
                        std::env::current_dir()?
                            .join(&path)
                            .to_string_lossy()
                            .to_string()
                    };
                morph_core::add_remote(&morph_dir, &name, &stored)?;
                println!("Remote '{}' added: {}", name, stored);
            }
            RemoteCmd::List { json } => {
                let (repo_root, _store) = get_store(verbose)?;
                let remotes = morph_core::read_remotes(&repo_root.join(".morph"))?;
                if json {
                    let entries: Vec<_> = remotes
                        .iter()
                        .map(|(name, spec)| {
                            serde_json::json!({
                                "name": name,
                                "path": spec.path,
                            })
                        })
                        .collect();
                    let body = serde_json::json!({ "remotes": entries, "count": remotes.len() });
                    print_json(&body)?;
                } else {
                    for (name, spec) in &remotes {
                        println!("{}\t{}", name, spec.path);
                    }
                }
            }
        },

        Command::Push { remote, branch } => {
            let (repo_root, local_store) = get_store(verbose)?;
            let remotes = morph_core::read_remotes(&repo_root.join(".morph"))?;
            let spec = remotes
                .get(&remote)
                .ok_or_else(|| anyhow::anyhow!("remote '{}' not found", remote))?;
            let remote_store = morph_core::open_remote_store(&spec.path)?;
            let tip =
                morph_core::push_branch(local_store.as_ref(), remote_store.as_ref(), &branch)?;
            println!("Pushed {} -> {}/{} ({})", branch, remote, branch, tip);
        }

        Command::Fetch { remote } => {
            let (repo_root, local_store) = get_store(verbose)?;
            let remotes = morph_core::read_remotes(&repo_root.join(".morph"))?;
            let spec = remotes
                .get(&remote)
                .ok_or_else(|| anyhow::anyhow!("remote '{}' not found", remote))?;
            let remote_store = morph_core::open_remote_store(&spec.path)?;
            let updated =
                morph_core::fetch_remote(local_store.as_ref(), remote_store.as_ref(), &remote)?;
            if updated.is_empty() {
                println!("Already up to date.");
            } else {
                for (branch, hash) in &updated {
                    println!("{}/{} -> {}", remote, branch, hash);
                }
            }
        }

        Command::Pull {
            remote,
            branch,
            merge,
            pipeline,
        } => {
            let (repo_root, local_store) = get_store(verbose)?;
            let remotes = morph_core::read_remotes(&repo_root.join(".morph"))?;
            let spec = remotes
                .get(&remote)
                .ok_or_else(|| anyhow::anyhow!("remote '{}' not found", remote))?;
            let remote_store = morph_core::open_remote_store(&spec.path)?;
            match morph_core::pull_branch(
                local_store.as_ref(),
                remote_store.as_ref(),
                &remote,
                &branch,
            ) {
                Ok(tip) => {
                    println!("Updated {} -> {} ({})", branch, tip, remote);
                }
                Err(morph_core::MorphError::Diverged {
                    branch: b,
                    local_tip,
                    remote_tip,
                }) if merge => {
                    // Fast-forward not possible. Kick off a structural
                    // merge against the remote-tracking ref so the user
                    // can resolve conflicts locally.
                    eprintln!(
                        "fast-forward not possible (local {} vs remote {}); starting merge",
                        local_tip, remote_tip
                    );
                    let other_ref = format!("remotes/{}/{}", remote, b);
                    let outcome = morph_core::start_merge(
                        local_store.as_ref(),
                        &repo_root,
                        morph_core::StartMergeOpts {
                            pipeline: pipeline
                                .as_deref()
                                .map(|s| resolve_obj_hash(local_store.as_ref(), s))
                                .transpose()?,
                            ..morph_core::StartMergeOpts::new(&other_ref)
                        },
                    )?;
                    if outcome.needs_resolution {
                        println!(
                            "Merge needs resolution. Run `morph status` for details, then `morph merge --continue`."
                        );
                        std::process::exit(1);
                    } else {
                        // Auto-finalize the clean three-way merge.
                        let cont = morph_core::continue_merge(
                            local_store.as_ref(),
                            &repo_root,
                            morph_core::ContinueMergeOpts {
                                message: Some(format!(
                                    "Merge remote-tracking branch '{}/{}'",
                                    remote, b
                                )),
                                author: None,
                            },
                        )?;
                        println!("Merged {} -> {} ({})", b, cont.merge_commit, remote);
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }

        Command::Sync { branch, pipeline } => {
            // PR5 Stage G: bring the configured upstream into the
            // current branch in one step. Equivalent to
            // `morph pull --merge <remote> <branch>` except the
            // remote/branch comes from the per-branch config.
            let (repo_root, local_store) = get_store(verbose)?;
            let morph_dir = repo_root.join(".morph");
            let target = match branch {
                Some(n) => n,
                None => morph_core::current_branch(&local_store)?.ok_or_else(|| {
                    anyhow::anyhow!("no current branch (detached HEAD?); name a branch explicitly")
                })?,
            };
            let upstream = morph_core::get_branch_upstream(&morph_dir, &target)?
                .ok_or_else(|| anyhow::anyhow!(
                    "no upstream configured for '{}'; run `morph branch --set-upstream <remote>/<branch>`",
                    target
                ))?;
            let remotes = morph_core::read_remotes(&morph_dir)?;
            let spec = remotes.get(&upstream.remote).ok_or_else(|| {
                anyhow::anyhow!(
                    "upstream remote '{}' not found in remotes config",
                    upstream.remote
                )
            })?;
            let remote_store = morph_core::open_remote_store(&spec.path)?;
            match morph_core::pull_branch(
                local_store.as_ref(),
                remote_store.as_ref(),
                &upstream.remote,
                &upstream.branch,
            ) {
                Ok(tip) => {
                    println!(
                        "Synced {} -> {} ({}/{})",
                        target, tip, upstream.remote, upstream.branch
                    );
                }
                Err(morph_core::MorphError::Diverged {
                    branch: b,
                    local_tip,
                    remote_tip,
                }) => {
                    eprintln!(
                        "fast-forward not possible (local {} vs remote {}); starting merge",
                        local_tip, remote_tip
                    );
                    let other_ref = format!("remotes/{}/{}", upstream.remote, b);
                    let outcome = morph_core::start_merge(
                        local_store.as_ref(),
                        &repo_root,
                        morph_core::StartMergeOpts {
                            pipeline: pipeline
                                .as_deref()
                                .map(|s| resolve_obj_hash(local_store.as_ref(), s))
                                .transpose()?,
                            ..morph_core::StartMergeOpts::new(&other_ref)
                        },
                    )?;
                    if outcome.needs_resolution {
                        println!(
                            "Merge needs resolution. Run `morph status` for details, then `morph merge --continue`."
                        );
                        std::process::exit(1);
                    } else {
                        let cont = morph_core::continue_merge(
                            local_store.as_ref(),
                            &repo_root,
                            morph_core::ContinueMergeOpts {
                                message: Some(format!(
                                    "Merge remote-tracking branch '{}/{}'",
                                    upstream.remote, b
                                )),
                                author: None,
                            },
                        )?;
                        println!(
                            "Merged {} -> {} ({}/{})",
                            b, cont.merge_commit, upstream.remote, upstream.branch
                        );
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }

        Command::Refs { json } => {
            let (_repo_root, store) = get_store(verbose)?;
            let refs = morph_core::list_refs(store.as_ref())?;
            if json {
                let entries: Vec<_> = refs
                    .iter()
                    .map(|(name, hash)| {
                        let h_str = hash.to_string();
                        serde_json::json!({
                            "name": name,
                            "hash": h_str,
                            "short": short_hash_str(&h_str),
                        })
                    })
                    .collect();
                let body = serde_json::json!({ "refs": entries, "count": refs.len() });
                print_json(&body)?;
            } else {
                for (name, hash) in refs {
                    println!("{}\t{}", hash, name);
                }
            }
        }

        Command::Config { key, value, get } => {
            // `morph config` exposes a small, explicit set of keys
            // rather than a generic JSON tree. Each key has its own
            // typed reader/writer in `morph-core` so the on-disk
            // shape stays consistent across versions. Unknown keys
            // error out with the supported list rather than silently
            // writing.
            let (repo_root, _) = get_store(verbose)?;
            let morph_dir = repo_root.join(".morph");
            let getting = get || value.is_none();
            match key.as_str() {
                "user.name" => {
                    let (cfg_name, _) = morph_core::read_identity_config(&morph_dir)?;
                    if getting {
                        match cfg_name {
                            Some(v) => println!("{}", v),
                            None => std::process::exit(1),
                        }
                    } else {
                        morph_core::write_identity_config(&morph_dir, value.as_deref(), None)?;
                    }
                }
                "user.email" => {
                    let (_, cfg_email) = morph_core::read_identity_config(&morph_dir)?;
                    if getting {
                        match cfg_email {
                            Some(v) => println!("{}", v),
                            None => std::process::exit(1),
                        }
                    } else {
                        morph_core::write_identity_config(&morph_dir, None, value.as_deref())?;
                    }
                }
                "commit.test_command" => {
                    if getting {
                        match morph_core::read_commit_test_command(&morph_dir)? {
                            Some(v) => println!("{}", v),
                            None => std::process::exit(1),
                        }
                    } else {
                        morph_core::write_commit_test_command(
                            &morph_dir,
                            value.as_deref().unwrap_or(""),
                        )?;
                    }
                }
                other => {
                    return Err(anyhow::anyhow!(
                        "unsupported config key '{}'. Supported keys: user.name, user.email, commit.test_command",
                        other
                    ));
                }
            }
        }

        Command::Comparison { revision, json } => measurement::show(verbose, &revision, json)?,
        Command::Certify {
            measurement,
            metrics,
            metrics_file,
            commit,
            eval_suite,
            runner,
            author,
            json,
        } => {
            let (repo_root, store) = get_store(verbose)?;
            let morph_dir = repo_root.join(".morph");
            let commit_hash = match commit {
                Some(ref h) => resolve_obj_hash(store.as_ref(), h)?,
                None => morph_core::resolve_head(&store)?
                    .ok_or_else(|| anyhow::anyhow!("no HEAD commit; specify --commit"))?,
            };
            // PR 1: `--metrics` (inline JSON) and `--metrics-file`
            // (file path) are mutually exclusive. clap enforces the
            // conflict via `conflicts_with`; here we just pick which
            // source to read from. At least one must be provided.
            let metrics: std::collections::BTreeMap<String, f64> = match (metrics, metrics_file) {
                (Some(s), None) => serde_json::from_str(&s).map_err(|e| {
                    anyhow::anyhow!("--metrics is not a JSON object of metric → number: {}", e)
                })?,
                (None, Some(path)) => {
                    let full_path = if path.is_absolute() {
                        path
                    } else {
                        repo_root.join(&path)
                    };
                    serde_json::from_str(&std::fs::read_to_string(&full_path)?)?
                }
                (Some(_), Some(_)) => unreachable!("clap conflicts_with prevents this"),
                (None, None) => {
                    return Err(anyhow::anyhow!(
                        "morph certify requires --metrics '<json>' or --metrics-file <path>"
                    ));
                }
            };
            let result = morph_core::policy::certify_measurement(
                &store,
                &morph_dir,
                &commit_hash,
                &metrics,
                runner.as_deref().or(author.as_deref()),
                eval_suite.as_deref(),
                measurement::read(measurement)?.as_ref(),
            )?;
            if json {
                print_json(&result)?;
                if !result.passed {
                    std::process::exit(1);
                }
            } else if result.passed {
                println!("PASS: commit {} certified", commit_hash);
                for (k, v) in &result.metrics_provided {
                    println!("  {} = {}", k, v);
                }
            } else {
                eprintln!("FAIL: commit {} not certified", commit_hash);
                for f in &result.failures {
                    eprintln!("  {}", f);
                }
                std::process::exit(1);
            }
        }

        Command::Gate { commit, json } => {
            let (repo_root, store) = get_store(verbose)?;
            let morph_dir = repo_root.join(".morph");
            let commit_hash = match commit {
                Some(ref h) => resolve_obj_hash(store.as_ref(), h)?,
                None => morph_core::resolve_head(&store)?
                    .ok_or_else(|| anyhow::anyhow!("no HEAD commit; specify --commit"))?,
            };
            let result = morph_core::gate_check(&store, &morph_dir, &commit_hash)?;
            if json {
                print_json(&result)?;
                if !result.passed {
                    std::process::exit(1);
                }
            } else if result.passed {
                println!("PASS: commit {} satisfies policy", commit_hash);
            } else {
                eprintln!("FAIL: commit {} does not satisfy policy", commit_hash);
                for r in &result.reasons {
                    eprintln!("  {}", r);
                }
                std::process::exit(1);
            }
        }

        Command::Policy { sub } => match sub {
            PolicyCmd::Init { force } => {
                let (repo_root, _store) = get_store(verbose)?;
                let morph_dir = repo_root.join(".morph");
                let existing = morph_core::read_policy(&morph_dir)?;
                let already_set = !existing.required_metrics.is_empty()
                    || !existing.thresholds.is_empty()
                    || existing.default_eval_suite.is_some();
                if already_set && !force {
                    println!("Policy already initialized; pass --force to overwrite");
                } else {
                    // Change the required metrics only. Everything else
                    // stays: the `git-hook` exemption `morph init` wrote
                    // is what lets freshly mirrored commits pass the gate.
                    let policy = morph_core::RepoPolicy {
                        required_metrics: vec![
                            "tests_total".to_string(),
                            "tests_passed".to_string(),
                        ],
                        ..existing
                    };
                    morph_core::write_policy(&morph_dir, &policy)?;
                    println!("Policy initialized: required_metrics=[tests_total, tests_passed]");
                }
            }
            PolicyCmd::Show => {
                let (repo_root, _store) = get_store(verbose)?;
                let policy = morph_core::read_policy(&repo_root.join(".morph"))?;
                print_json(&policy)?;
            }
            PolicyCmd::Set { file } => {
                let (repo_root, _store) = get_store(verbose)?;
                let morph_dir = repo_root.join(".morph");
                let full = if file.is_absolute() {
                    file
                } else {
                    repo_root.join(&file)
                };
                let policy: morph_core::RepoPolicy =
                    serde_json::from_str(&std::fs::read_to_string(&full)?)?;
                morph_core::write_policy(&morph_dir, &policy)?;
                println!("Policy updated");
            }
            PolicyCmd::SetDefaultEval { hash } => {
                let (repo_root, store) = get_store(verbose)?;
                let morph_dir = repo_root.join(".morph");
                let resolved = resolve_obj_hash(store.as_ref(), &hash)?.to_string();
                let mut policy = morph_core::read_policy(&morph_dir)?;
                policy.default_eval_suite = Some(resolved.clone());
                morph_core::write_policy(&morph_dir, &policy)?;
                println!("Default eval suite set to {}", resolved);
            }
            PolicyCmd::RequireMetrics { metrics } => {
                let (repo_root, _store) = get_store(verbose)?;
                let morph_dir = repo_root.join(".morph");
                let mut policy = morph_core::read_policy(&morph_dir)?;
                policy.required_metrics = metrics.clone();
                morph_core::write_policy(&morph_dir, &policy)?;
                if metrics.is_empty() {
                    println!("Cleared required_metrics");
                } else {
                    println!("required_metrics = [{}]", metrics.join(", "));
                }
            }
        },

        Command::Annotate {
            target_hash,
            kind,
            data,
            sub,
            author,
        } => {
            let (_repo_root, store) = get_store(verbose)?;
            let target = resolve_obj_hash(store.as_ref(), &target_hash)?;
            let data_map: std::collections::BTreeMap<String, serde_json::Value> =
                serde_json::from_str(&data)
                    .map_err(|e| anyhow::anyhow!("invalid --data JSON: {}", e))?;
            morph_core::annotate::validate_manual(&kind, &data_map)?;
            let ann = morph_core::create_annotation(&target, sub, kind, data_map, author);
            println!("{}", store.put(&ann)?);
        }

        Command::Annotations {
            target_hash,
            sub,
            json,
        } => {
            let (_repo_root, store) = get_store(verbose)?;
            let target = resolve_obj_hash(store.as_ref(), &target_hash)?;
            let anns = morph_core::list_annotations(&store, &target, sub.as_deref())?;
            if json {
                let entries: Vec<_> = anns
                    .iter()
                    .map(|(h, a)| {
                        let h_str = h.to_string();
                        serde_json::json!({
                            "hash": h_str,
                            "short": short_hash_str(&h_str),
                            "kind": a.kind,
                            "author": a.author,
                            "target": a.target,
                            "target_sub": a.target_sub,
                            "data": a.data,
                        })
                    })
                    .collect();
                let body = serde_json::json!({
                    "target": target.to_string(),
                    "target_short": target.short(),
                    "annotations": entries,
                    "count": anns.len(),
                });
                print_json(&body)?;
            } else {
                for (h, a) in &anns {
                    println!(
                        "{} {} {} {}",
                        h,
                        a.kind,
                        a.author,
                        serde_json::to_string(&a.data).unwrap_or_default()
                    );
                }
            }
        }

        Command::HashObject { path } => {
            let (repo_root, store) = get_store(verbose)?;
            let full = if path.is_absolute() {
                path
            } else {
                repo_root.join(&path)
            };
            let json = std::fs::read_to_string(&full)?;
            let obj: MorphObject = serde_json::from_str(&json)
                .map_err(|e| anyhow::anyhow!("invalid Morph object JSON: {}", e))?;
            println!("{}", store.put(&obj)?);
        }
    }
    Ok(())
}

/// Resolve a user-supplied hash to a Run hash. Accepts either a Run
/// hash directly or a Trace hash (in which case we locate the
/// latest Run pointing at that trace). Thin wrapper over
/// `morph_core::resolve_run_or_trace_hash` that adds CLI-side
/// hash-prefix resolution and converts errors to `anyhow`.
pub(crate) fn resolve_run_hash(store: &dyn Store, hash_str: &str) -> anyhow::Result<Hash> {
    let h = resolve_obj_hash(store, hash_str)?;
    morph_core::resolve_run_or_trace_hash(store, &h).map_err(|e| anyhow::anyhow!("{}", e))
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_refusal_is_plain_text_when_piped() {
        let alarm = vec!["morph: merge blocked: b scores worse than main".to_string()];

        let text = refusal_text(&alarm, "  undo with `git merge --abort`", false);

        assert_eq!(
            text,
            "morph: merge blocked: b scores worse than main\n  undo with `git merge --abort`\n"
        );
    }

    #[test]
    fn a_refusal_on_a_terminal_rings_once_and_is_red() {
        let alarm = vec![
            "morph: merge blocked: b scores worse than main".to_string(),
            "  acc: b 1, main 2 (need >= 2)".to_string(),
        ];

        let text = refusal_text(&alarm, "  hint", true);

        assert_eq!(text.matches('\x07').count(), 1, "one bell");
        assert!(text.starts_with('\x07'));
        assert_eq!(
            text.matches("\x1b[31m").count(),
            2,
            "both alarm lines are red"
        );
        assert_eq!(
            text.matches("\x1b[0m").count(),
            2,
            "colour is reset on each line"
        );
        assert!(text.ends_with("  hint\n"), "the hint is not coloured");
        // Stripped of control codes it is the piped text.
        let plain = text
            .replace('\x07', "")
            .replace("\x1b[31m", "")
            .replace("\x1b[0m", "");
        assert_eq!(plain, refusal_text(&alarm, "  hint", false));
    }

    use super::*;

    /// PR 8: `default_clone_dest` mirrors `git clone`'s
    /// directory-naming heuristic: take the last URL segment, strip
    /// a trailing `.morph` if present.
    #[test]
    fn default_clone_dest_strips_morph_suffix() {
        assert_eq!(
            default_clone_dest("you@host:repos/myproject.morph"),
            "myproject"
        );
        assert_eq!(default_clone_dest("ssh://you@host/srv/proj.morph"), "proj");
        assert_eq!(default_clone_dest("/tmp/foo.morph"), "foo");
        assert_eq!(default_clone_dest("/tmp/bar/"), "bar");
        assert_eq!(default_clone_dest("plain"), "plain");
        assert_eq!(default_clone_dest(""), "morph-clone");
    }

    /// IPv6 SSH URLs land us in the bracketed-host branch of
    /// `SshUrl::parse`; we still want a sensible basename.
    #[test]
    fn default_clone_dest_handles_ipv6_ssh_url() {
        assert_eq!(
            default_clone_dest("ssh://you@[::1]:2222/srv/repo.morph"),
            "repo"
        );
        assert_eq!(default_clone_dest("ssh://[::1]/srv/proj"), "proj");
    }

    #[test]
    fn short_hash_str_truncates_to_eight_chars() {
        assert_eq!(
            short_hash_str("abcdef0123456789abcdef0123456789"),
            "abcdef01"
        );
        assert_eq!(short_hash_str("abc"), "abc");
        assert_eq!(short_hash_str(""), "");
    }

    /// PR 10: `morph version --json` is the documented machine-
    /// readable handshake for release pipelines and downstream
    /// tooling. The shape is stable (additive only) and pinned by
    /// this test — adding fields is fine, removing or renaming is
    /// a breaking change.
    #[test]
    fn version_json_has_stable_field_set() {
        let body = version_json();
        let value: serde_json::Value =
            serde_json::from_str(&body).expect("version_json must emit valid JSON");
        assert_eq!(value["name"], "morph");
        assert_eq!(value["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(value["build_date"], env!("MORPH_BUILD_DATE"));
        assert!(
            value["protocol_version"].is_number(),
            "protocol_version must be a number, got: {}",
            value["protocol_version"]
        );
        let supported = value["supported_repo_versions"]
            .as_array()
            .expect("supported_repo_versions must be an array");
        assert!(
            supported.iter().any(|v| v == "0.5"),
            "current schema 0.5 must be in supported_repo_versions: {:?}",
            supported
        );
        assert!(
            supported.iter().any(|v| v == "0.0"),
            "the legacy 0.0 schema must remain supported: {:?}",
            supported
        );
    }
}
