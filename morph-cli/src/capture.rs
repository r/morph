//! `morph capture <agent>`: the entry point an agent's lifecycle hooks
//! call. It reads the hook payload on stdin and records the part of the
//! session transcript Morph has not stored yet.
//!
//! The command runs inside someone else's tool, on every turn, so it
//! follows two rules. It is silent, and it never fails the caller: any
//! error goes to `.morph/hooks/logs/capture.log` and the exit code
//! stays 0. `--strict` turns both off for debugging and tests.

use crate::cli::CaptureAgent;
use morph_core::capture::claude_code::{self, HookPayload};
use morph_core::capture::{
    record_segment, register_session, resume_cursor, CaptureOutcome, SessionSource,
};
use morph_core::{find_repo, open_store, require_store_version, SUPPORTED_REPO_VERSIONS};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long to wait for the agent to flush the turn's final message to
/// its transcript. The hook runs in the background, so the wait costs
/// the user nothing; whatever still lags is picked up by the next
/// capture.
const SETTLE_TRIES: u32 = 20;
const SETTLE_INTERVAL: Duration = Duration::from_millis(100);

const SESSION_START_EVENT: &str = "SessionStart";

pub fn run(agent: CaptureAgent, strict: bool, verbose: bool) -> anyhow::Result<()> {
    let mut raw = String::new();
    std::io::stdin().read_to_string(&mut raw)?;

    let result = match agent {
        CaptureAgent::ClaudeCode => capture_claude_code(&raw),
    };
    match result {
        Ok(Some(outcome)) => {
            if let Some(run) = outcome.run {
                if verbose || strict {
                    eprintln!("morph: captured {} events as run {}", outcome.events, run);
                }
                if strict {
                    println!("{}", run);
                }
            }
            Ok(())
        }
        Ok(None) => Ok(()),
        Err(e) if strict => Err(e),
        Err(e) => {
            log_failure(&raw, &e);
            Ok(())
        }
    }
}

/// Record the unread part of the session a Claude Code hook describes.
/// `Ok(None)` means there was nothing to do: no Morph repository at the
/// session's directory, or a payload that names no transcript.
fn capture_claude_code(raw: &str) -> anyhow::Result<Option<CaptureOutcome>> {
    let payload = HookPayload::parse(raw)?;
    let Some(repo_root) = repo_for(&payload) else {
        return Ok(None);
    };
    let morph_dir = repo_root.join(".morph");
    require_store_version(&morph_dir, SUPPORTED_REPO_VERSIONS)?;
    let Some((key, transcript)) = payload.target() else {
        return Ok(None);
    };
    let source = SessionSource { key, transcript };

    // A new session has nothing to capture yet. Registering it lets a
    // commit made during the first turn find the transcript.
    if payload.hook_event_name.as_deref() == Some(SESSION_START_EVENT) {
        register_session(&morph_dir, &source)?;
        return Ok(None);
    }

    let store = open_store(&morph_dir)?;
    let _guard = morph_core::capture::lock_session(&morph_dir, &source.key)?;
    let cursor = resume_cursor(store.as_ref(), &morph_dir, &source.key)?;
    let mut roots = morph_core::path_spellings(&repo_root);
    roots.extend(payload.cwd.iter().cloned());

    let read = || claude_code::read_from_cursor(&source.transcript, &cursor, &roots);
    let mut segment = read()?;
    if let Some(final_message) = payload.last_assistant_message.as_deref() {
        for _ in 0..SETTLE_TRIES {
            if claude_code::holds_final_message(&segment, final_message) {
                break;
            }
            std::thread::sleep(SETTLE_INTERVAL);
            segment = read()?;
        }
        if !claude_code::holds_final_message(&segment, final_message) {
            segment.report.gaps.insert("awaiting_final_message".into());
        }
    }

    // A Stop can cover several prompts. Its ID describes only the last turn.
    if let (Some(id), Some(event)) = (payload.prompt_id, segment.events.last_mut()) {
        event
            .payload
            .entry("prompt_id".to_string())
            .or_insert(id.into());
    }
    let outcome = record_segment(
        store.as_ref(),
        &morph_dir,
        &source,
        &cursor,
        segment,
        Some(env!("CARGO_PKG_VERSION")),
    )?;
    Ok(Some(outcome))
}

/// The Morph repository a hook payload belongs to: the one containing
/// the session's working directory, else the process's.
fn repo_for(payload: &HookPayload) -> Option<PathBuf> {
    payload
        .cwd
        .as_deref()
        .and_then(find_repo)
        .or_else(|| find_repo(&std::env::current_dir().ok()?))
}

/// Append one line to the capture log of the repository the payload
/// names. Best effort: with no repository there is nowhere to log, and
/// a hook must stay quiet.
fn log_failure(raw: &str, error: &anyhow::Error) {
    let Some(repo_root) = HookPayload::parse(raw)
        .ok()
        .and_then(|p| repo_for(&p))
        .or_else(|| find_repo(&std::env::current_dir().ok()?))
    else {
        return;
    };
    let _ = append_log(&repo_root.join(".morph/hooks/logs"), error);
}

fn append_log(log_dir: &Path, error: &anyhow::Error) -> std::io::Result<()> {
    std::fs::create_dir_all(log_dir)?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_dir.join("capture.log"))?;
    writeln!(file, "{} {:#}", morph_core::now_rfc3339_utc(), error)
}
