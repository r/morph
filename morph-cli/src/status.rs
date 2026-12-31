//! Human status keeps Git staging separate from Morph receipts.
use crate::get_store;
use morph_core::{hex_prefix, reference::status::Change, Hash, MorphObject};

fn changes(title: &str, entries: &[Change]) {
    if entries.is_empty() {
        return;
    }
    println!("{title}:");
    for item in entries {
        let tag = match item.status {
            "untracked" | "added" => "new file",
            other => other,
        };
        println!("\t{:>12}:   {}", tag, item.path.escape_debug());
    }
    println!();
}

pub(crate) fn run(verbose: bool, json: bool) -> anyhow::Result<()> {
    let (repo_root, store) = get_store(verbose)?;
    let morph_dir = repo_root.join(".morph");
    if json {
        let body = morph_core::build_status_json(&repo_root, store.as_ref())?;
        return crate::print_json(&body);
    }

    let summary = morph_core::activity_summary(&store, &repo_root)?;
    let merge_progress = morph_core::merge_progress_summary(store.as_ref(), &repo_root)?;
    let git = morph_core::reference::git_status(&repo_root)?;
    if let Some(progress) = &merge_progress {
        if let Some(branch) = &progress.on_branch {
            println!("On branch {}", branch);
        }
        if progress.unmerged_paths.is_empty() && progress.pipeline_node_conflicts.is_empty() {
            println!("All conflicts resolved. Merge still in progress.");
        } else {
            println!("You have unmerged paths.");
        }
        println!("  (fix conflicts and run \"morph merge --continue\")");
        println!("  (use \"morph merge --abort\" to abort the merge)");
        println!();
        if !progress.unmerged_paths.is_empty() {
            println!("Unmerged paths:");
            println!("  (use \"morph add <file>...\" to mark resolution)");
            for p in &progress.unmerged_paths {
                println!("\tboth modified:   {}", p.escape_debug());
            }
            println!();
        }
        if !progress.pipeline_node_conflicts.is_empty() {
            println!("Pipeline nodes needing resolution:");
            println!("  (use \"morph merge resolve-node <id> --pick ours|theirs\")");
            for id in &progress.pipeline_node_conflicts {
                println!("\tnode:   {}", id);
            }
            println!();
        }
    }

    let clean = if let Some(mut git) = git {
        let hidden = git.hide_ignored_changes(&repo_root);
        if merge_progress.is_none() {
            if let Some(branch) = &git.branch {
                println!("On branch {}", branch.escape_debug());
            } else if let Some(head) = &git.head {
                println!("HEAD detached at {}", hex_prefix(head, 12));
            }
            changes("Unmerged paths", &git.unmerged);
        }
        changes("Changes to be committed", &git.staged);
        changes("Changes not staged for commit", &git.unstaged);
        changes("Untracked files", &git.untracked);
        if hidden > 0 {
            println!("{hidden} unstaged path(s) hidden by Morph filters. Check git status before staging the whole tree.");
        }
        git.clean
    } else {
        let files = morph_core::working_status(&store, &repo_root)?;
        if !files.is_empty() {
            println!("Changes not staged for commit:");
            for entry in &files {
                let tag = match entry.status {
                    morph_core::DiffStatus::Added => "new file",
                    morph_core::DiffStatus::Modified => "modified",
                    morph_core::DiffStatus::Deleted => "deleted",
                };
                println!("\t{:>12}:   {}", tag, entry.path.escape_debug());
            }
        }
        files.is_empty()
    };
    let pending_sessions = morph_core::capture::read_pending_sessions(&morph_dir)?;
    if clean && merge_progress.is_none() {
        if pending_sessions.is_empty() {
            println!("nothing to commit, working tree clean");
        } else {
            println!("working tree clean");
        }
    }

    if summary.runs > 0 || summary.traces > 0 || summary.prompts > 0 {
        let mut parts = Vec::new();
        if summary.runs > 0 {
            parts.push(format!(
                "{} run{}",
                summary.runs,
                if summary.runs == 1 { "" } else { "s" }
            ));
        }
        if summary.traces > 0 {
            parts.push(format!(
                "{} trace{}",
                summary.traces,
                if summary.traces == 1 { "" } else { "s" }
            ));
        }
        if summary.prompts > 0 {
            parts.push(format!(
                "{} prompt{}",
                summary.prompts,
                if summary.prompts == 1 { "" } else { "s" }
            ));
        }
        println!("Morph activity: {}", parts.join(", "));
    }

    // Capture is silent, so this line is how a user sees that
    // it works: sessions wait here until the next commit.
    if !pending_sessions.is_empty() {
        println!(
            "Agent sessions: {} pending (see morph session status)",
            pending_sessions.len()
        );
    }

    // Phase 1b: nudge when HEAD has no observed_metrics so the
    // gap is visible to anyone who runs `morph status`. Also
    // surfaces the empty default eval suite so users aren't
    // left wondering where their behavioral evidence lives.
    //
    // PR 1 (unified certification): a HEAD commit with empty
    // inline metrics but a passing certification annotation
    // is fine — the warning suppresses once `morph certify`
    // attaches evidence, matching the `morph eval gaps` and
    // merge-gate behavior.
    if let Some(head) = morph_core::resolve_head(&store)? {
        if matches!(store.get(&head)?, MorphObject::Commit(_)) {
            let effective = morph_core::effective_metrics(&store, &head)?;
            if effective.is_empty() {
                println!("warning: HEAD has no observed_metrics");
            }
        }
    }

    // The user's compass for the git ↔ morph relationship.
    // Surfaces:
    //   - drift count (git ahead of morph),
    //   - uncertified git-hook commits,
    //   - stale certifications from amend/rebase rewrites.
    // Reference mode is the only mode (v0.40+); the
    // `is_git_working_tree` guard exists so unit-test
    // tempdirs without a `.git/` skip the block.
    if morph_core::is_git_working_tree(&repo_root) {
        let hooks = morph_core::reference::hooks::coverage(
            &repo_root,
            morph_core::read_repo_submode(&morph_dir)?,
        )?;
        if hooks.custom_path {
            println!("Git uses core.hooksPath or a linked hook directory. Automatic mirroring is unverified. Use `morph commit` for checkpoints.");
        } else if !hooks.managed.is_empty() {
            println!(
                "Project-managed Git hooks: {}. Check their Morph integration.",
                hooks.managed.join(", ")
            );
        }
        if !hooks.missing.is_empty() || !hooks.outdated.is_empty() {
            let repair = [hooks.missing, hooks.outdated].concat();
            println!(
                "Missing or outdated Git hooks: {}. Run `morph install-hooks`.",
                repair.join(", ")
            );
        }
        let drift = morph_core::drift_summary(store.as_ref(), &repo_root)?;
        println!("Reference mode (git ↔ morph)");
        if let Some(sha) = drift.git_head.as_deref() {
            println!("  git HEAD:        {}", hex_prefix(sha, 12));
        }
        if drift.is_up_to_date() {
            println!("  drift:           up to date");
        } else {
            println!(
                "  drift:           {} unmirrored git commit{} — run `morph reference-sync`",
                drift.unmirrored_count,
                if drift.unmirrored_count == 1 { "" } else { "s" },
            );
            if let Some(last) = drift.last_mirrored_git_sha.as_deref() {
                println!("  last mirrored:   {}", hex_prefix(last, 12));
            } else {
                println!("  last mirrored:   (none — run `morph reference-sync --backfill`)");
            }
        }
        let stale = morph_core::list_stale_certifications(store.as_ref())?;
        if !stale.is_empty() {
            println!(
            "  stale certification{}: {} (a rewritten commit had certification evidence — re-certify the successor)",
            if stale.len() == 1 { "" } else { "s" },
            stale.len(),
        );
        }
        if let Some(head) = morph_core::resolve_head(&store)? {
            let pending = morph_core::pending_certifications(store.as_ref(), &head)?;
            if !pending.is_empty() {
                println!(
                "{} uncertified git-hook commit{} on this branch — run `morph certify` to attach evidence.",
                pending.len(),
                if pending.len() == 1 { "" } else { "s" },
            );
            }
        }
        // PR 11: surface a mid-merge state so the user knows
        // they need to resolve conflicts and run --continue
        // (or --abort to back out). The breadcrumb is written
        // by `morph merge` when `git merge` returns conflicts.
        if let Some(bc) = morph_core::read_merge_breadcrumb(&morph_dir)? {
            println!(
            "  merge in progress: '{}' → current branch (use `morph merge --continue` or `morph merge --abort`)",
            bc.other_branch
        );
        }
    }

    let policy = morph_core::read_policy(&morph_dir)?;
    let suite_cases = match policy.default_eval_suite.as_deref() {
        Some(suite_hex) => match Hash::from_hex(suite_hex)
            .ok()
            .and_then(|h| store.get(&h).ok())
        {
            Some(MorphObject::EvalSuite(s)) => Some(s.cases.len()),
            _ => None,
        },
        None => None,
    };
    match suite_cases {
        Some(0) | None => println!("Eval suite: 0 cases registered"),
        Some(n) => println!(
            "Eval suite: {} case{} registered",
            n,
            if n == 1 { "" } else { "s" }
        ),
    }

    Ok(())
}
