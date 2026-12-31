//! Reference mode: Morph sits alongside Git.
//!
//! In reference mode, every git commit is mirrored into a Morph commit
//! with `morph_origin = Some("git-hook")` and `git_origin_sha` set to
//! the source git SHA. The mirror happens via `morph reference-sync`,
//! either invoked manually or triggered by the post-commit hook
//! installed by `morph init`.
//!
//! Mirrored commits start with empty inline `observed_metrics`. Late
//! certification (the unified model from PR 1) attaches evidence after
//! tests run, satisfying policy gates without ever blocking the user's
//! `git commit`.
//!
//! This module owns:
//!   - subprocess wrappers for `git rev-parse`, `git log`
//!   - the sync logic (`sync_to_head`)
//!   - the pending-certification helper used by `morph status`
//!   - the post-commit hook script template

use crate::capture::{session_evidence, Pending};
use crate::hash::Hash;
pub mod bindings;
pub mod commit;
pub mod hooks;
pub mod status;
use crate::objects::{Commit, EvalContract, MorphObject};
use crate::store::{MorphError, Store};
pub use hooks::install_reference_hooks;
pub use status::git_status;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Embedded post-commit hook script. Installed at `.git/hooks/post-commit`
/// by `morph init` and `morph install-hooks`. Mirrors every
/// git commit into a Morph commit with `morph_origin = "git-hook"` and
/// empty inline metrics. Late certification via `morph certify`
/// attaches evidence afterwards.
///
/// `MORPH_INTERNAL=1` short-circuits the hook so morph→git CLI
/// wrappers (PR 5) can drive `git commit` without a double-write —
/// the wrapper sets the env var, runs `git commit`, then writes the
/// morph commit itself with the right metadata.
///
/// Failures are swallowed so a hook problem never blocks a `git
/// commit`. The user fixes things up later with `morph reference-sync`.
///
/// The passive stubs call `morph` without `exec`: after an `exec` the
/// `|| true` never runs, so a missing or failing `morph` would become
/// the hook's exit status, which git reports as the exit status of
/// `git checkout`.
pub const POST_COMMIT_HOOK_SCRIPT: &str = r#"#!/bin/sh
# Installed by morph (`morph init` / `morph install-hooks`).
# Mirrors every git commit into a Morph commit with morph_origin=git-hook.
[ "$MORPH_INTERNAL" = "1" ] && exit 0
[ -f .morph/config.json ] || exit 0
morph hook post-commit >/dev/null 2>&1 || true
"#;

/// Embedded post-checkout hook script. Receives three positional args
/// from git: previous HEAD, new HEAD, and a flag (1 = branch
/// checkout, 0 = file checkout). The handler ignores file checkouts
/// and, for branch switches, advances morph HEAD to the morph commit
/// whose `git_origin_sha` matches the new git HEAD — creating the
/// morph branch ref on the fly when git's current branch has no
/// matching morph ref yet.
pub const POST_CHECKOUT_HOOK_SCRIPT: &str = r#"#!/bin/sh
# Installed by morph. Tracks git's HEAD movement so the next morph
# commit lands on the right morph branch.
[ "$MORPH_INTERNAL" = "1" ] && exit 0
[ -f .morph/config.json ] || exit 0
morph hook post-checkout "$@" >/dev/null 2>&1 || true
"#;

/// Embedded post-rewrite hook script. Receives one positional arg
/// (`amend` or `rebase`) and a stdin stream of `<old-sha> <new-sha>
/// [extra]` lines. The handler mirrors the new git history into morph
/// (so the branch ref advances onto the rewritten tip) and, for every
/// rewritten morph commit, attaches a `kind: "rewritten"` annotation
/// pointing at its successor — that's how stale `morph certify`
/// evidence is surfaced to consumers.
pub const POST_REWRITE_HOOK_SCRIPT: &str = r#"#!/bin/sh
# Installed by morph. Re-mirrors history after `git commit --amend`
# or `git rebase` and flags now-stale certifications via a
# `rewritten` annotation on each old commit.
[ "$MORPH_INTERNAL" = "1" ] && exit 0
[ -f .morph/config.json ] || exit 0
morph hook post-rewrite "$@" >/dev/null 2>&1 || true
"#;

/// Embedded post-merge hook script. Fires after `git merge` (incl. a
/// non-fast-forward `git pull`) once the merge commit has been
/// recorded. Pure fast-forward pulls fire no git hook at all — that
/// drift is surfaced separately by `morph status` in reference mode.
pub const POST_MERGE_HOOK_SCRIPT: &str = r#"#!/bin/sh
# Installed by morph. Mirrors merge commits into morph history so the
# morph branch ref keeps pace with `git merge` / non-FF `git pull`.
[ "$MORPH_INTERNAL" = "1" ] && exit 0
[ -f .morph/config.json ] || exit 0
morph hook post-merge "$@" >/dev/null 2>&1 || true
"#;

/// PR 10: pre-merge-commit hook script. Fires *before* `git merge`
/// records its merge commit, while `.git/MERGE_HEAD` exists and the
/// working tree is mid-merge. Solo-mode submode installs this hook
/// to gate plain `git merge` against the morph dominance contract;
/// Stowaway repos do not install it because Morph mustn't surprise
/// non-morph teammates' git workflows.
///
/// `MORPH_INTERNAL=1` short-circuits the gate so `morph merge`
/// (which sets it for its own `git merge` invocation) handles
/// dominance itself. `MORPH_NO_GATE=1` is a documented escape hatch
/// for power users who need to land an emergency merge bypassing
/// the gate — they get a warning, not a block.
pub const PRE_MERGE_COMMIT_HOOK_SCRIPT: &str = r#"#!/bin/sh
# Installed by morph in Solo submode. Blocks `git merge` when the
# resulting merge commit would regress on a parent's certified
# metrics. Bypassed by `morph merge` (sets MORPH_INTERNAL=1) and by
# `MORPH_NO_GATE=1` for documented escapes.
[ "$MORPH_INTERNAL" = "1" ] && exit 0
[ -f .morph/config.json ] || exit 0
if [ "$MORPH_NO_GATE" = "1" ]; then
    echo "morph: pre-merge gate bypassed (MORPH_NO_GATE=1)" >&2
    exit 0
fi
exec morph hook pre-merge-commit "$@"
"#;

/// Solo's second gate. After `pre-merge-commit` blocks a merge, git
/// leaves the merge in progress and prints "use 'git commit' to
/// complete the merge". That commit runs `pre-commit`, not
/// `pre-merge-commit`, so without this hook git's own advice walks
/// around the gate. The same is true of a merge that stopped on
/// conflicts and is concluded by hand.
///
/// The stub does nothing unless a merge is in progress (`MERGE_HEAD`
/// exists), so an ordinary commit pays for one `git rev-parse`.
pub const PRE_COMMIT_HOOK_SCRIPT: &str = r#"#!/bin/sh
# Installed by morph in Solo submode. Applies the merge gate to a
# commit that concludes a merge. Ordinary commits pass straight through.
[ "$MORPH_INTERNAL" = "1" ] && exit 0
[ -f .morph/config.json ] || exit 0
[ -f "$(git rev-parse --git-dir)/MERGE_HEAD" ] || exit 0
if [ "$MORPH_NO_GATE" = "1" ]; then
    echo "morph: pre-merge gate bypassed (MORPH_NO_GATE=1)" >&2
    exit 0
fi
exec morph hook pre-merge-commit "$@"
"#;

/// Stowaway hooks: passive observers only. Mirror after the fact;
/// never block git. Installed by default for `morph init`.
const STOWAWAY_HOOKS: &[(&str, &str)] = &[
    ("post-commit", POST_COMMIT_HOOK_SCRIPT),
    ("post-checkout", POST_CHECKOUT_HOOK_SCRIPT),
    ("post-rewrite", POST_REWRITE_HOOK_SCRIPT),
    ("post-merge", POST_MERGE_HOOK_SCRIPT),
];

/// Solo hooks: Stowaway plus the merge gate, as `pre-merge-commit` and
/// (for a merge concluded by `git commit`) `pre-commit`. The gate
/// blocks regressing merges. Installed when the user opts into Solo
/// submode via `morph init --solo` or
/// `morph install-hooks --solo`.
const SOLO_HOOKS: &[(&str, &str)] = &[
    ("post-commit", POST_COMMIT_HOOK_SCRIPT),
    ("post-checkout", POST_CHECKOUT_HOOK_SCRIPT),
    ("post-rewrite", POST_REWRITE_HOOK_SCRIPT),
    ("post-merge", POST_MERGE_HOOK_SCRIPT),
    ("pre-merge-commit", PRE_MERGE_COMMIT_HOOK_SCRIPT),
    ("pre-commit", PRE_COMMIT_HOOK_SCRIPT),
];

/// Filename → contents for every reference-mode hook this binary
/// installs, scoped by submode. Iterating this list keeps
/// `install_reference_hooks`, `morph init`, and the
/// spec-test assertions in lock-step without copy/paste.
///
/// Solo submode adds the two gate hooks (`pre-merge-commit`,
/// `pre-commit`) on top of Stowaway's four passive observers. The active gate is exactly
/// the difference between the two submodes from git's perspective.
pub fn reference_mode_hooks(
    submode: crate::repo::RepoSubmode,
) -> &'static [(&'static str, &'static str)] {
    match submode {
        crate::repo::RepoSubmode::Stowaway => STOWAWAY_HOOKS,
        crate::repo::RepoSubmode::Solo => SOLO_HOOKS,
    }
}

// Hooks and info/exclude are shared by linked worktrees. The index,
// MERGE_HEAD and rebase state are local to each checkout.
fn git_directory(root: &Path, option: &str) -> Result<PathBuf, MorphError> {
    let dot = root.join(".git");
    if !dot.is_file() {
        return Ok(dot);
    }
    git_path(root, &[option])
}

fn git_path(root: &Path, args: &[&str]) -> Result<PathBuf, MorphError> {
    let output = Command::new("git")
        .current_dir(root)
        .arg("rev-parse")
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(MorphError::Other(format!(
            "cannot locate Git directory ({})",
            args.join(" ")
        )));
    }
    let path = std::str::from_utf8(&output.stdout)
        .map_err(|_| MorphError::Other("Git directory must have a UTF-8 path".into()))?
        .trim_end_matches(['\n', '\r']);
    if path.is_empty() {
        return Err(MorphError::Other("empty Git directory".into()));
    }
    Ok(root.join(path))
}

pub(crate) fn common_git_dir(root: &Path) -> Result<PathBuf, MorphError> {
    git_directory(root, "--git-common-dir")
}

pub fn worktree_git_dir(root: &Path) -> Result<PathBuf, MorphError> {
    git_directory(root, "--absolute-git-dir")
}

/// Append `.morph/` to `.git/info/exclude` (creating the file when
/// missing) so a stray `git add .` can't pull morph state into the
/// shared repo. This is the Stowaway-mode safety net: the morph user's
/// clone gains a *local* exclude that teammates' clones never receive,
/// so their git workflow is unaffected.
///
/// Idempotent. Returns `true` if a new line was written; `false` when
/// `.morph/` was already present.
pub fn ensure_morph_in_git_info_exclude(repo_root: &Path) -> Result<bool, MorphError> {
    let info_dir = common_git_dir(repo_root)?.join("info");
    let store = repo_root.join(".morph");
    if store.is_dir() {
        crate::repo::protect_store(&store)?;
    }
    if !info_dir.exists() {
        std::fs::create_dir_all(&info_dir)
            .map_err(|e| MorphError::Other(format!("create .git/info: {}", e)))?;
    }
    let exclude_path = info_dir.join("exclude");
    let existing = if exclude_path.exists() {
        std::fs::read_to_string(&exclude_path)
            .map_err(|e| MorphError::Other(format!("read .git/info/exclude: {}", e)))?
    } else {
        String::new()
    };
    let target = ".morph/";
    let already = existing.lines().any(|l| l.trim() == target);
    if already {
        return Ok(false);
    }
    let mut new_content = existing.clone();
    if !new_content.is_empty() && !new_content.ends_with('\n') {
        new_content.push('\n');
    }
    if existing.is_empty() {
        new_content.push_str("# Local-only excludes managed by morph (Stowaway mode):\n");
        new_content.push_str(
            "# teammates' clones never see this file, so their git workflow is unaffected.\n",
        );
    }
    new_content.push_str(target);
    new_content.push('\n');
    std::fs::write(&exclude_path, new_content)
        .map_err(|e| MorphError::Other(format!("write .git/info/exclude: {}", e)))?;
    Ok(true)
}

/// True when the path is the working tree of a git repository (a `.git`
/// directory or file exists). We accept both a directory and a file
/// (git worktrees use a file pointing at the real gitdir) so the check
/// is liberal enough for the common cases.
pub fn is_git_working_tree(repo_root: &Path) -> bool {
    let dot_git = repo_root.join(".git");
    dot_git.exists()
}

/// Resolve `git rev-parse HEAD` for the working tree at `repo_root`.
/// Returns `Ok(None)` for an empty repo (no commits yet) so callers
/// can still record `init_at_git_sha = null` cleanly.
pub fn git_head_sha(repo_root: &Path) -> Result<Option<String>, MorphError> {
    let out = Command::new("git")
        .arg("rev-parse")
        .arg("--verify")
        .arg("HEAD")
        .current_dir(repo_root)
        .output()
        .map_err(|e| MorphError::Other(format!("git rev-parse failed to spawn: {}", e)))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        if stderr.contains("unknown revision") || stderr.contains("Needed a single revision") {
            return Ok(None);
        }
        return Err(MorphError::Other(format!(
            "git rev-parse failed: {}",
            stderr.trim()
        )));
    }
    Ok(Some(
        String::from_utf8_lossy(&out.stdout).trim().to_string(),
    ))
}

/// Read a single git commit's subject + body and author identity in
/// the form `Name <email>` plus the RFC 3339-ish committer timestamp.
pub struct GitCommitInfo {
    pub sha: String,
    pub message: String,
    pub author: String,
    pub timestamp: String,
}

/// Read the parent SHAs of a git commit, in the order git stores them
/// (first parent is the mainline). For an octopus merge there will be
/// more than two; for the root commit the vec is empty.
pub fn git_parents(repo_root: &Path, sha: &str) -> Result<Vec<String>, MorphError> {
    let out = Command::new("git")
        .arg("rev-list")
        .arg("--parents")
        .arg("-n")
        .arg("1")
        .arg(sha)
        .current_dir(repo_root)
        .output()
        .map_err(|e| MorphError::Other(format!("git rev-list failed to spawn: {}", e)))?;
    if !out.status.success() {
        return Err(MorphError::Other(format!(
            "git rev-list failed for {}: {}",
            sha,
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let line = stdout.lines().next().unwrap_or("");
    let mut parts = line.split_whitespace();
    parts.next();
    Ok(parts.map(String::from).collect())
}

/// Topologically ordered list of git commit SHAs reachable from `to_sha`
/// but stopping at (and including) `from_sha`. The earliest commit in
/// the returned vec is `from_sha`, the latest is `to_sha`. When
/// `from_sha` is `None`, returns the entire history reachable from
/// `to_sha`. Used by `morph reference-sync --backfill`.
pub fn git_log_range(
    repo_root: &Path,
    from_sha: Option<&str>,
    to_sha: &str,
) -> Result<Vec<String>, MorphError> {
    let mut cmd = Command::new("git");
    cmd.arg("log")
        .arg("--reverse")
        .arg("--topo-order")
        .arg("--format=%H");
    match from_sha {
        Some(from) => {
            cmd.arg(format!("{}^..{}", from, to_sha));
        }
        None => {
            cmd.arg(to_sha);
        }
    }
    let out = cmd
        .current_dir(repo_root)
        .output()
        .map_err(|e| MorphError::Other(format!("git log failed to spawn: {}", e)))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        // `<root>^..HEAD` fails when from_sha is the very first commit
        // (no parent of root). Fall back to walking everything from
        // HEAD in that case — harmless because backfill skips already
        // mirrored commits.
        if stderr.contains("unknown revision") || stderr.contains("Needed a single revision") {
            return git_log_range(repo_root, None, to_sha);
        }
        return Err(MorphError::Other(format!(
            "git log range failed: {}",
            stderr.trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect())
}

/// Snapshot the git tree at `sha` into a content-addressed Morph tree.
/// Mirrors what `morph add .` would produce for the commit's working
/// state, but reads file contents from git so we don't depend on the
/// working directory matching the commit. Returns the morph root tree
/// hash; the caller stamps it onto the mirrored Commit so `morph
/// diff`, `morph checkout`, and `morph merge` can operate on the same
/// content git sees.
///
/// Implementation: `git ls-tree -r -z <sha>` enumerates every blob in
/// the tree, and `git cat-file --batch` streams their contents in a
/// single subprocess so we don't pay per-file fork overhead. Symlinks
/// (`120000`) are mirrored as morph blobs whose content is the link
/// target — same as how `morph add` would handle them on a unix file
/// system. Submodules (`160000`) are skipped: the submodule pointer
/// is part of git's index, not a tracked content blob.
pub fn snapshot_git_tree_to_morph(
    store: &dyn Store,
    repo_root: &Path,
    sha: &str,
) -> Result<Hash, MorphError> {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::process::Stdio;

    let ls = Command::new("git")
        .args(["ls-tree", "-r", "-z", sha])
        .current_dir(repo_root)
        .output()
        .map_err(|e| MorphError::Other(format!("git ls-tree failed to spawn: {}", e)))?;
    if !ls.status.success() {
        return Err(MorphError::Other(format!(
            "git ls-tree failed for {}: {}",
            sha,
            String::from_utf8_lossy(&ls.stderr).trim()
        )));
    }

    // Collect (path, git_blob_oid) entries up front so we can drive
    // `git cat-file --batch` on the gathered oids.
    let mut entries: Vec<(String, String)> = Vec::new();
    for chunk in ls.stdout.split(|b| *b == 0u8) {
        if chunk.is_empty() {
            continue;
        }
        let line = String::from_utf8_lossy(chunk);
        let mut parts = line.splitn(2, '\t');
        let meta = parts.next().unwrap_or("");
        let path = match parts.next() {
            Some(p) => p.to_string(),
            None => continue,
        };
        let mut meta_iter = meta.split_whitespace();
        let mode = meta_iter.next().unwrap_or("");
        let kind = meta_iter.next().unwrap_or("");
        let oid = meta_iter.next().unwrap_or("");
        if kind != "blob" {
            // Submodules (160000) and tree placeholders are skipped.
            continue;
        }
        let _ = mode;
        entries.push((path, oid.to_string()));
    }

    if entries.is_empty() {
        return crate::tree::empty_tree_hash(store);
    }

    // Stream every blob through one `git cat-file --batch` so file-heavy
    // commits don't fork once per file. The protocol is line-based:
    // we send `<oid>\n` on stdin and read `<oid> blob <size>\n<size
    // bytes>\n` on stdout for each request.
    let mut child = Command::new("git")
        .args(["cat-file", "--batch"])
        .current_dir(repo_root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| MorphError::Other(format!("git cat-file failed to spawn: {}", e)))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| MorphError::Other("git cat-file stdin missing".into()))?;
    let mut stdout = BufReader::new(
        child
            .stdout
            .take()
            .ok_or_else(|| MorphError::Other("git cat-file stdout missing".into()))?,
    );

    let mut path_to_blob: BTreeMap<String, String> = BTreeMap::new();
    for (path, oid) in &entries {
        writeln!(stdin, "{}", oid)
            .map_err(|e| MorphError::Other(format!("git cat-file write failed: {}", e)))?;
        stdin
            .flush()
            .map_err(|e| MorphError::Other(format!("git cat-file flush failed: {}", e)))?;

        let mut header = String::new();
        stdout
            .read_line(&mut header)
            .map_err(|e| MorphError::Other(format!("git cat-file read header failed: {}", e)))?;
        let header = header.trim_end_matches('\n');
        let mut hparts = header.split_whitespace();
        let _hoid = hparts.next();
        let kind = hparts.next().unwrap_or("");
        let size: usize = hparts
            .next()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| MorphError::Other(format!("git cat-file: bad header `{}`", header)))?;
        if kind != "blob" {
            return Err(MorphError::Other(format!(
                "git cat-file returned non-blob `{}` for {}",
                kind, oid
            )));
        }
        let mut content = vec![0u8; size];
        stdout
            .read_exact(&mut content)
            .map_err(|e| MorphError::Other(format!("git cat-file read body failed: {}", e)))?;
        // `--batch` writes a trailing `\n` after each object body.
        let mut tail = [0u8; 1];
        let _ = stdout.read_exact(&mut tail);

        // Match `blob_from_file`'s encoding: utf-8 inline, anything
        // else base64-tagged. Keeps `morph diff` against a `morph
        // add`-built tree from showing spurious diffs purely from
        // representation mismatch.
        let content_value = match std::str::from_utf8(&content) {
            Ok(s) => serde_json::json!({ "body": s }),
            Err(_) => {
                use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
                serde_json::json!({
                    "body": BASE64.encode(&content),
                    "encoding": "base64",
                })
            }
        };
        let blob = MorphObject::Blob(crate::objects::Blob {
            kind: "blob".to_string(),
            content: content_value,
        });
        let blob_hash = store.put(&blob)?;
        path_to_blob.insert(path.clone(), blob_hash.to_string());
    }

    drop(stdin);
    let _ = child.wait();

    crate::tree::build_tree(store, &path_to_blob)
}

pub fn read_git_commit(repo_root: &Path, sha: &str) -> Result<GitCommitInfo, MorphError> {
    let mut cmd = Command::new("git");
    cmd.arg("log")
        .arg("-1")
        .arg("--format=%H%n%aN <%aE>%n%aI%n%B")
        .arg(sha)
        .current_dir(repo_root);
    let out = cmd
        .output()
        .map_err(|e| MorphError::Other(format!("git log failed to spawn: {}", e)))?;
    if !out.status.success() {
        return Err(MorphError::Other(format!(
            "git log failed for {}: {}",
            sha,
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    let mut lines = raw.splitn(4, '\n');
    let sha = lines
        .next()
        .ok_or_else(|| MorphError::Other("git log produced no output".into()))?
        .trim()
        .to_string();
    let author = lines
        .next()
        .ok_or_else(|| MorphError::Other("git log: missing author line".into()))?
        .trim()
        .to_string();
    let timestamp = lines
        .next()
        .ok_or_else(|| MorphError::Other("git log: missing timestamp line".into()))?
        .trim()
        .to_string();
    let message = lines.next().unwrap_or("").trim_end().to_string();
    Ok(GitCommitInfo {
        sha,
        message,
        author,
        timestamp,
    })
}

/// Git invokes post-commit while replaying a rebase. The per-worktree
/// rebase directories also work in linked checkouts with a .git file.
pub fn rebase_in_progress(root: &Path) -> Result<bool, MorphError> {
    let path = worktree_git_dir(root)?;
    Ok(path.join("rebase-merge").is_dir() || path.join("rebase-apply").is_dir())
}

/// Outcome of a `sync_to_head` invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncOutcome {
    /// Hash of the most-recent new Morph commit (`None` when sync was
    /// a no-op). When `created > 1`, this is the morph hash that
    /// mirrors git HEAD; the earlier commits in the synced span have
    /// already been written and are reachable via `morph log`.
    pub new_commit: Option<Hash>,
    /// Git SHA the sync targeted (HEAD at the moment sync ran). Always
    /// populated even for no-op syncs so callers can report progress.
    pub git_sha: Option<String>,
    /// True when there was nothing to do (Morph already at this git
    /// SHA, or the git repo has no commits yet).
    pub already_synced: bool,
    /// Number of new morph commits this call wrote. Multi-commit FF
    /// pulls (where the post-merge hook sees N new git commits in one
    /// shot) produce values > 1 because `sync_to_head` walks back to
    /// the last-mirrored ancestor and mirrors the entire unmirrored
    /// span in topo-forward order. Single-commit syncs (post-commit
    /// hook, regular flow) yield `1`.
    pub created: usize,
    /// Agent sessions (Runs) attached to the mirror of git HEAD as
    /// evidence. Non-zero only under
    /// [`SyncOpts::attach_pending_sessions`].
    pub sessions_attached: usize,
}

/// How [`sync_to_head_with`] mirrors git HEAD.
#[derive(Clone, Copy, Debug)]
pub struct SyncOpts<'a> {
    /// Stamped on new commits as `morph_origin` (`"git-hook"`, `"cli"`).
    pub origin: &'a str,
    pub morph_version: Option<&'a str>,
    /// Attach the agent sessions captured since the last commit (the
    /// pending journal, see [`crate::capture`]) to the new commit.
    ///
    /// Set it only when the sync follows a commit the user just made in
    /// this working tree (post-commit, `morph commit`), never after a
    /// pull or a backfill: those commits came from somewhere else and
    /// local sessions did not produce them. The sessions go to the
    /// mirror of git HEAD; older commits mirrored in the same sync
    /// (history that predates `morph init`) get none.
    pub attach_pending_sessions: bool,
}

/// Git can assign the same SHA to independently recorded changes. Prefer
/// the branch's own tip for checkout, idempotent sync and parent resolution.
fn prefer_tip(
    store: &dyn Store,
    cache: &mut HashMap<String, Hash>,
    tip: Option<Hash>,
) -> Result<(), MorphError> {
    if let Some(h) = tip {
        if let MorphObject::Commit(c) = store.get(&h)? {
            if let Some(sha) = c.git_origin_sha {
                cache.insert(sha, h);
            }
        }
    }
    Ok(())
}

/// Build a `git_origin_sha → morph_hash` cache covering every morph
/// commit in the store, not just branch-reachable ones. Used by sync
/// to resolve git parents to the morph commits that mirror them, and
/// by `handle_post_rewrite` to find the old morph mirror after
/// `git commit --amend` rewrites HEAD's git SHA (the old mirror gets
/// orphaned the moment the branch ref advances onto the new mirror,
/// but the rewrite annotation still has to land on it).
///
/// Two passes:
///   1. Walk from branch refs forward through `Commit.parents`. This
///      establishes the *live* mappings — preferred when both a live
///      and an orphaned mirror exist for the same git SHA, the live
///      one wins. (`HashMap::entry().or_insert(...)` keeps the first
///      writer.)
///   2. List every persisted `Commit` object and populate any
///      `git_origin_sha` mapping that the live walk missed. This
///      covers orphaned mirrors created by amend/rebase + Fix 1's
///      correct parent edges, where the old mirror is no longer
///      reachable from a branch.
///
/// Listing all commits is bounded by the total number of morph
/// commits in the repo, which scales with git history; for the
/// reference-mode use case that's the same order as the cost of
/// `git log` and remains cheap in practice.
fn build_git_to_morph_cache(store: &dyn Store) -> Result<HashMap<String, Hash>, MorphError> {
    let mut cache: HashMap<String, Hash> = HashMap::new();
    let mut visited: std::collections::HashSet<Hash> = std::collections::HashSet::new();
    let mut frontier: Vec<Hash> = Vec::new();
    for (_name, hash) in store.list_branches()? {
        frontier.push(hash);
    }
    while let Some(h) = frontier.pop() {
        if !visited.insert(h) {
            continue;
        }
        let obj = match store.get(&h) {
            Ok(o) => o,
            Err(_) => continue,
        };
        if let MorphObject::Commit(c) = obj {
            if let Some(git_sha) = c.git_origin_sha.as_ref() {
                cache.entry(git_sha.clone()).or_insert(h);
            }
            for p in &c.parents {
                if let Ok(ph) = Hash::from_hex(p) {
                    frontier.push(ph);
                }
            }
        }
    }
    // A CLI commit first creates a minimal mirror, then enriches it with
    // source and evidence. After amend the old tip may be unreachable.
    // Prefer its last published version over arbitrary directory order.
    for (sha, h) in store.list_refs("mirrors")? {
        if !cache.contains_key(&sha)
            && matches!(store.get(&h), Ok(MorphObject::Commit(c)) if c.git_origin_sha.as_ref()==Some(&sha))
        {
            cache.insert(sha, h);
            visited.insert(h);
        }
    }
    // Second pass: include orphaned mirrors. `visited` from the live
    // walk skips the redundant get+decode for already-mapped commits;
    // `entry().or_insert(...)` preserves live-walk mappings when a
    // git SHA somehow had both a live and an orphan mirror (in
    // practice the cache check in `sync_one_commit` prevents this).
    for h in store.list(crate::store::ObjectType::Commit)? {
        if visited.contains(&h) {
            continue;
        }
        let obj = match store.get(&h) {
            Ok(o) => o,
            Err(_) => continue,
        };
        if let MorphObject::Commit(c) = obj {
            if let Some(git_sha) = c.git_origin_sha.as_ref() {
                cache.entry(git_sha.clone()).or_insert(h);
            }
        }
    }
    prefer_tip(store, &mut cache, crate::commit::resolve_head(store)?)?;
    Ok(cache)
}

fn mirror_evidence(
    store: &dyn Store,
    parents: &[String],
    sessions: Option<&crate::capture::SessionEvidence>,
) -> Result<Option<Vec<String>>, MorphError> {
    let mut refs = sessions
        .filter(|s| !s.is_empty())
        .map(|s| s.evidence_refs.clone());
    if parents.len() > 1 {
        for parent in parents {
            if let MorphObject::Commit(c) = store.get(&Hash::from_hex(parent)?)? {
                refs =
                    crate::merge::union_evidence_refs(refs.as_deref(), c.evidence_refs.as_deref());
            }
        }
    }
    Ok(refs)
}

/// Mirror a single git commit identified by `git_sha` into a Morph
/// commit. Resolves parents via `cache` (built from existing morph
/// history); falls back to current morph HEAD as a single parent when
/// no git-parent-side mirror is available (the user is partly
/// backfilled).
///
/// Updates `cache` with the new mapping so a subsequent sync in the
/// same backfill loop can find this commit as a parent.
fn sync_one_commit(
    store: &dyn Store,
    repo_root: &Path,
    git_sha: &str,
    origin: &str,
    morph_version: Option<&str>,
    cache: &mut HashMap<String, Hash>,
    sessions: Option<&crate::capture::SessionEvidence>,
) -> Result<Hash, MorphError> {
    let info = read_git_commit(repo_root, git_sha)?;
    let parent_shas = git_parents(repo_root, git_sha)?;

    let mut morph_parents: Vec<String> = Vec::new();
    let mut resolved_any = false;
    for p in &parent_shas {
        if let Some(h) = cache.get(p) {
            morph_parents.push(h.to_string());
            resolved_any = true;
        }
    }
    // Fallback: if git lists parents but none resolved (e.g. partial
    // backfill state), peg the new commit to current morph HEAD so
    // history stays connected. Better a slightly inaccurate parent than
    // a free-floating commit.
    if !parent_shas.is_empty() && !resolved_any {
        if let Some(head) = crate::commit::resolve_head(store)? {
            morph_parents.push(head.to_string());
        }
    }

    let pipeline = match sessions.filter(|s| !s.prompts.is_empty()) {
        Some(s) => MorphObject::Pipeline(crate::extract::source_pipeline(s.prompts.clone())),
        None => crate::identity::identity_pipeline(),
    };
    let pipeline_hash = match crate::named::inherited(store, &morph_parents)? {
        Some(hash) => hash,
        None => store.put(&pipeline)?,
    };
    let evidence_refs = mirror_evidence(store, &morph_parents, sessions)?;
    let empty_suite = MorphObject::EvalSuite(crate::objects::EvalSuite {
        cases: vec![],
        metrics: vec![],
    });
    let suite_hash = store.put(&empty_suite)?;

    let morph_dir = repo_root.join(".morph");
    // Snapshot the git tree into morph so `morph diff`, `morph
    // checkout`, and `morph merge` work on the same content git sees.
    // A tree-population failure (e.g. shallow clone, missing object)
    // is non-fatal — we fall back to `tree: None` and let downstream
    // tools surface "no tree available" instead of bailing out of
    // sync entirely.
    let tree_hash = snapshot_git_tree_to_morph(store, repo_root, git_sha)
        .ok()
        .map(|h| h.to_string());
    // Ordinary Git merges have no candidate score. Freeze both parent
    // observations now so a future certification can use this exact bar.
    let evidence = if let [left, right] = morph_parents.as_slice() {
        let head = Hash::from_hex(left)?;
        let other = Hash::from_hex(right)?;
        let base = crate::objmerge::merge_base(store, &head, &other)?;
        let policy = crate::policy::read_policy(&morph_dir)?;
        let comparison = crate::measurement::Comparison::parents(store, head, other, base)?.plan(
            &crate::objects::EvalSuite {
                cases: vec![],
                metrics: vec![],
            },
            &policy.directions,
            &[],
        );
        Some(Box::new(crate::measurement::Evidence {
            version: 1,
            scores: Default::default(),
            comparison: Some(comparison),
        }))
    } else {
        None
    };
    let commit = MorphObject::Commit(Commit {
        tree: tree_hash,
        pipeline: pipeline_hash.to_string(),
        parents: morph_parents,
        message: info.message,
        timestamp: info.timestamp,
        author: info.author,
        contributors: sessions
            .filter(|s| !s.contributors.is_empty())
            .map(|s| s.contributors.clone()),
        eval_contract: EvalContract {
            evidence,
            suite: suite_hash.to_string(),
            observed_metrics: BTreeMap::new(),
        },
        env_constraints: None,
        evidence_refs,
        morph_version: morph_version.map(String::from),
        morph_instance: crate::agent::read_instance_id(&morph_dir)?,
        morph_origin: Some(origin.into()),
        git_origin_sha: Some(info.sha.clone()),
        human_edits: None,
    });
    let hash = store.put(&commit)?;
    cache.insert(info.sha, hash);
    Ok(hash)
}

/// Walk first-parent git ancestry backward from `to_sha` until either
/// (a) a commit already present in `cache` is found, (b) the walk has
/// taken `oldest` (inclusive), or (c) it runs out of parents. Returns the unmirrored SHAs in topo-forward
/// order (oldest first), so callers can `sync_one_commit` them in
/// sequence with each commit's first-parent already in the cache by
/// the time it's mirrored.
///
/// Hard-capped at 10 000 commits to keep the `git rev-list -n 1`
/// fan-out bounded on huge histories. In practice the unmirrored
/// span between two consecutive `git pull`s is well under a hundred
/// commits.
fn collect_unmirrored_first_parent_ancestry(
    repo_root: &Path,
    to_sha: &str,
    cache: &HashMap<String, Hash>,
    oldest: Option<&str>,
) -> Result<Vec<String>, MorphError> {
    let mut chain: Vec<String> = Vec::new();
    let mut current = to_sha.to_string();
    let cap: usize = 10_000;
    while chain.len() < cap {
        if cache.contains_key(&current) {
            break;
        }
        chain.push(current.clone());
        if oldest == Some(current.as_str()) {
            break;
        }
        let parents = git_parents(repo_root, &current)?;
        match parents.first() {
            Some(p) => current = p.clone(),
            None => break,
        }
    }
    chain.reverse();
    Ok(chain)
}

/// Mirror every git commit in `[from_sha (exclusive) .. to_sha
/// (inclusive)]` reachable via first-parent ancestry into morph,
/// skipping anything already mirrored. Used by both `sync_to_head`
/// (post-commit / post-merge fast path) and `backfill_from_init`
/// (late-adoption escape hatch). Returns the morph hash of `to_sha`'s
/// mirror plus the count of newly created morph commits.
///
/// `cache` is updated in-place so callers can keep iterating over a
/// larger range without rebuilding the index between commits.
fn sync_range(
    store: &dyn Store,
    repo_root: &Path,
    shas: &[String],
    origin: &str,
    morph_version: Option<&str>,
    cache: &mut HashMap<String, Hash>,
    pending: &Pending,
) -> Result<(Option<Hash>, usize), MorphError> {
    let mut last_hash: Option<Hash> = None;
    let mut created = 0usize;
    for sha in shas {
        if let Some(h) = cache.get(sha) {
            last_hash = Some(*h);
            continue;
        }
        // A previous failed callback may have reserved sessions for
        // an older SHA in this span. Do not move them to today's HEAD.
        let sessions = pending
            .reserved(sha)
            .map(|runs| session_evidence(store, runs));
        let h = sync_one_commit(
            store,
            repo_root,
            sha,
            origin,
            morph_version,
            cache,
            sessions.as_ref(),
        )?;
        last_hash = Some(h);
        created += 1;
    }
    Ok((last_hash, created))
}

/// Mirror the git working tree's HEAD into Morph.
///
/// - Reads `git rev-parse HEAD`.
/// - If a morph commit already has `git_origin_sha` matching the git
///   SHA, advances the branch ref if needed and returns
///   `already_synced = true`.
/// - Otherwise walks first-parent git ancestry until the
///   last-mirrored commit (or root) and mirrors every intervening
///   commit in topo-forward order. This is what makes a multi-commit
///   `git pull --ff-only` produce N new morph commits with correct
///   parent edges instead of a single mirror of HEAD pegged to the
///   wrong morph parent.
/// - Advances the current branch ref to the morph mirror of git
///   HEAD.
pub fn sync_to_head(
    store: &dyn Store,
    repo_root: &Path,
    morph_version: Option<&str>,
) -> Result<SyncOutcome, MorphError> {
    sync_to_head_with_origin(store, repo_root, "git-hook", morph_version)
}

/// Same as [`sync_to_head`] but lets the caller stamp a non-default
/// `morph_origin` on the new commit. PR 5's `morph commit` wrapper uses
/// `"cli"` so policy + audit can distinguish CLI-driven commits from
/// passive post-commit hook mirrors.
pub fn sync_to_head_with_origin(
    store: &dyn Store,
    repo_root: &Path,
    origin: &str,
    morph_version: Option<&str>,
) -> Result<SyncOutcome, MorphError> {
    sync_to_head_with(
        store,
        repo_root,
        &SyncOpts {
            origin,
            morph_version,
            attach_pending_sessions: false,
        },
    )
}

/// `path` as given and as the filesystem resolves it. An agent may name
/// a file through either spelling (`/tmp/x` vs `/private/tmp/x`).
pub fn path_spellings(path: &Path) -> Vec<std::path::PathBuf> {
    let mut out = vec![path.to_path_buf()];
    if let Ok(canonical) = path.canonicalize() {
        if canonical != path {
            out.push(canonical);
        }
    }
    out
}

/// Make Morph's HEAD name `mirror`, the mirror of git HEAD.
///
/// On a git branch, Morph's current branch ref moves to `mirror`. On a
/// detached git HEAD no branch moves: the commit is on none of them,
/// and moving one would drop that branch's own newer commits from its
/// ref. Morph's HEAD detaches onto `mirror` instead, until the next
/// `git checkout <branch>` re-attaches it.
pub fn point_head_at_mirror(
    store: &dyn Store,
    repo_root: &Path,
    mirror: &Hash,
) -> Result<(), MorphError> {
    let Some(branch) = current_git_branch(repo_root)? else {
        return crate::commit::set_head_detached(store, mirror);
    };
    if crate::commit::current_branch(store)?.as_ref() != Some(&branch) {
        crate::commit::set_head_branch(store, &branch)?;
    }
    let branch_ref = format!("heads/{}", branch);
    if store.ref_read(&branch_ref)? != Some(*mirror) {
        store.ref_write(&branch_ref, mirror)?;
    }
    Ok(())
}

/// Mirror git HEAD into Morph under `opts`. See [`sync_to_head`] for
/// the walk; [`SyncOpts::attach_pending_sessions`] additionally links
/// the agent sessions captured since the last commit to the new one.
pub fn sync_to_head_with(
    store: &dyn Store,
    repo_root: &Path,
    opts: &SyncOpts<'_>,
) -> Result<SyncOutcome, MorphError> {
    let mut pending = Pending::open(store, &repo_root.join(".morph"))?;
    sync_with_sessions(store, repo_root, opts, &mut pending, None, None)
}

/// Mirror with explicit session selection. The CLI holds the same Pending
/// guard from validation before Git through the final enriched mirror.
pub fn sync_with_sessions(
    store: &dyn Store,
    repo_root: &Path,
    opts: &SyncOpts<'_>,
    pending: &mut Pending,
    selected: Option<&[Hash]>,
    expected_sha: Option<&str>,
) -> Result<SyncOutcome, MorphError> {
    sync_and_publish(store, repo_root, opts, pending, selected, expected_sha, Ok)
}

// A reference commit enriches the immutable mirror before the ref moves.
// Pending receipts are acknowledged only against that final revision.
fn sync_and_publish(
    store: &dyn Store,
    repo_root: &Path,
    opts: &SyncOpts<'_>,
    pending: &mut Pending,
    selected: Option<&[Hash]>,
    expected_sha: Option<&str>,
    finalize: impl FnOnce(Hash) -> Result<Hash, MorphError>,
) -> Result<SyncOutcome, MorphError> {
    let git_sha = match git_head_sha(repo_root)? {
        Some(s) => s,
        None if selected.is_some_and(|ids| !ids.is_empty()) || expected_sha.is_some() => {
            return Err(MorphError::Other(
                "Git HEAD is missing. No session can be attached".into(),
            ))
        }
        None => {
            return Ok(SyncOutcome {
                new_commit: None,
                git_sha: None,
                already_synced: true,
                created: 0,
                sessions_attached: 0,
            });
        }
    };

    if expected_sha.is_some_and(|sha| sha != git_sha) {
        return Err(MorphError::Other("Git HEAD changed during commit. The sessions remain reserved for their original Git SHA".into()));
    }
    let mut cache = build_git_to_morph_cache(store)?;
    pending.check_mirrors(store, &mut cache)?;
    // An explicit commit or a fresh local post-commit callback is a
    // new observation, even if the Git object already exists elsewhere.
    // A repeated callback on this branch still resolves to its own tip.
    if let Some(h) = cache.get(&git_sha) {
        if expected_sha.is_some()
            || (opts.attach_pending_sessions
                && pending.reserved(&git_sha).is_none()
                && Some(*h) != crate::commit::resolve_head(store)?)
        {
            cache.remove(&git_sha);
        }
    }
    if let Some(existing_hash) = cache.get(&git_sha).cloned() {
        if let Some(runs) = selected.filter(|runs| !runs.is_empty()) {
            let MorphObject::Commit(c) = store.get(&existing_hash)? else {
                unreachable!()
            };
            if runs.iter().any(|h| {
                !c.evidence_refs
                    .iter()
                    .flatten()
                    .any(|r| r == &h.to_string())
            }) {
                return Err(MorphError::Other(
                    "HEAD is already mirrored with different sessions".into(),
                ));
            }
        }
        // Hot path. Already mirrored — but the morph branch ref might
        // still point at an old morph commit (e.g. PR 9 fast-forward
        // case: `git merge --ff` advanced git's HEAD to a commit the
        // post-commit hook had already mirrored when the *other*
        // branch was checked out). Advance the current branch ref so
        // morph's view of "main" matches git's view. Idempotent for
        // the post-commit path because that path always lands a new
        // commit (cache miss).
        point_head_at_mirror(store, repo_root, &existing_hash)?;
        pending.published(store, existing_hash)?;
        return Ok(SyncOutcome {
            new_commit: None,
            git_sha: Some(git_sha),
            already_synced: true,
            created: 0,
            sessions_attached: 0,
        });
    }

    // HEAD is unmirrored. Walk first-parent ancestry to find the
    // last-mirrored commit (or root) and mirror the unmirrored span
    // in topo-forward order. Each commit's first-parent is already
    // in the cache by the time we sync it, so `sync_one_commit`'s
    // cache-based parent resolution produces the right edges.
    //
    // Single-commit syncs (the post-commit hot path) hit this branch
    // with a 1-element chain and behave exactly like the pre-fix
    // single-commit path.
    //
    // The walk stops at the commit `morph init` was bound to. History
    // older than that stays in git: mirroring it here would make the
    // first commit in an adopted repository snapshot every old tree.
    // `morph reference-sync --backfill` uses the same bound.
    let morph_dir = repo_root.join(".morph");
    if opts.attach_pending_sessions {
        if let Some(bound) = pending.reserved(&git_sha) {
            if selected.is_some_and(|ids| ids != bound) {
                return Err(MorphError::Other(format!(
                    "different sessions reserved for {git_sha}"
                )));
            }
        } else {
            if selected.is_none() {
                crate::capture::flush_open_sessions(
                    store,
                    &morph_dir,
                    &path_spellings(repo_root),
                    opts.morph_version,
                );
            }
            let runs = pending.select(store, selected)?;
            pending.reserve(&git_sha, &runs)?;
        }
    }
    let init_at = crate::repo::read_init_at_git_sha(&morph_dir)?;
    let chain =
        collect_unmirrored_first_parent_ancestry(repo_root, &git_sha, &cache, init_at.as_deref())?;

    let sessions_attached = pending.reserved(&git_sha).map_or(0, <[Hash]>::len);
    let (last_hash, created) = sync_range(
        store,
        repo_root,
        &chain,
        opts.origin,
        opts.morph_version,
        &mut cache,
        pending,
    )?;
    let final_hash = last_hash.ok_or_else(|| {
        MorphError::Other(
            "sync_to_head: HEAD unmirrored but ancestry walk produced no commits".into(),
        )
    })?;
    let final_hash = finalize(final_hash)?;
    point_head_at_mirror(store, repo_root, &final_hash)?;
    pending.published(store, final_hash)?;

    Ok(SyncOutcome {
        new_commit: Some(final_hash),
        git_sha: Some(git_sha),
        already_synced: false,
        created,
        sessions_attached,
    })
}

/// Run `git commit -m <message>` inside `repo_root` with
/// `MORPH_INTERNAL=1` exported so any installed Morph hooks
/// short-circuit. Used by `morph commit` in reference mode to
/// guarantee atomic git+morph creation: the wrapper runs git, then
/// performs the morph mirror itself with `morph_origin = "cli"`.
///
/// Returns the new git HEAD SHA on success. Bubbles up git's stderr
/// verbatim on failure so `nothing to commit`-style messages reach
/// the user.
///
/// `allow_empty` maps to git's `--allow-empty`. `author`, when
/// provided, maps to `git commit --author <author>`.
pub fn run_git_commit_with_morph_internal(
    repo_root: &Path,
    message: &str,
    allow_empty: bool,
    author: Option<&str>,
) -> Result<String, MorphError> {
    let mut cmd = std::process::Command::new("git");
    cmd.current_dir(repo_root)
        .arg("commit")
        .arg("-m")
        .arg(message)
        .env("MORPH_INTERNAL", "1");
    if allow_empty {
        cmd.arg("--allow-empty");
    }
    // Morph commits are behavioral checkpoints; the message is for
    // human readability and is not load-bearing for the merge gate.
    // Empty messages are common in eval-driven flows (the metrics
    // are the contract), so we always pass `--allow-empty-message`
    // to git rather than bubbling its default refusal.
    if message.trim().is_empty() {
        cmd.arg("--allow-empty-message");
    }
    if let Some(a) = author {
        cmd.arg(format!("--author={}", a));
    }
    let output = cmd
        .output()
        .map_err(|e| MorphError::Other(format!("failed to spawn git commit: {}", e)))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let combined = if stderr.trim().is_empty() {
            stdout
        } else {
            stderr
        };
        return Err(MorphError::Other(format!(
            "git commit failed: {}",
            combined.trim()
        )));
    }
    git_head_sha(repo_root)?
        .ok_or_else(|| MorphError::Other("git HEAD missing after successful commit".into()))
}

/// Outcome of [`run_git_merge_with_morph_internal`]. The variants
/// distinguish git's three trivial outcomes (`already_up_to_date`,
/// `fast_forwarded`, `merge_committed`) from the conflict path so the
/// CLI can route each to the right post-processing — mirror, exit
/// silently, or surface conflict guidance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitMergeOutcome {
    /// `feature` was already an ancestor of HEAD. Git printed
    /// "Already up to date." and made no changes.
    AlreadyUpToDate,
    /// HEAD was an ancestor of `feature`. Git fast-forwarded the
    /// branch ref. The new HEAD SHA is captured for mirroring.
    FastForward { new_head: String },
    /// Divergent histories merged cleanly. A new merge commit was
    /// created with two parents. The new HEAD SHA is captured for
    /// mirroring.
    Merged { new_head: String },
    /// `git merge` produced unmerged paths. The working tree carries
    /// conflict markers; `.git/MERGE_HEAD` exists. PR 11 wires
    /// `morph merge --continue` for this case.
    Conflicts { paths: Vec<String> },
}

/// Run `git merge <branch> -m <message>` inside `repo_root` with
/// `MORPH_INTERNAL=1` exported so morph hooks (post-merge,
/// pre-merge-commit) short-circuit. Symmetric with
/// [`run_git_commit_with_morph_internal`] (PR 5): `morph merge` in
/// reference mode owns the merge atomically by driving git first,
/// then mirroring.
///
/// `no_ff = true` forces a real merge commit even when a fast-forward
/// is possible. `no_ff = false` lets git fast-forward when it can.
///
/// Distinguishes git's four outcomes via [`GitMergeOutcome`]:
/// already-up-to-date, fast-forward, clean-merge, and conflicts. The
/// caller is responsible for mirroring and for routing conflict
/// outcomes to the stateful resolution flow (PR 11).
pub fn run_git_merge_with_morph_internal(
    repo_root: &Path,
    branch: &str,
    message: &str,
    no_ff: bool,
) -> Result<GitMergeOutcome, MorphError> {
    let pre_head = git_head_sha(repo_root)?;

    let mut cmd = Command::new("git");
    cmd.current_dir(repo_root)
        .arg("merge")
        .arg("--no-edit")
        .arg("-q")
        .env("MORPH_INTERNAL", "1");
    if no_ff {
        cmd.arg("--no-ff");
    }
    cmd.arg("-m").arg(message).arg(branch);
    let output = cmd
        .output()
        .map_err(|e| MorphError::Other(format!("failed to spawn git merge: {}", e)))?;

    if !output.status.success() {
        // Conflicts: `git merge` exits non-zero, leaves
        // `.git/MERGE_HEAD` and unmerged paths. Detect via
        // `git ls-files --unmerged` so we surface the actual paths.
        let merge_head_path = worktree_git_dir(repo_root)?.join("MERGE_HEAD");
        if merge_head_path.exists() {
            return Ok(GitMergeOutcome::Conflicts {
                paths: list_unmerged_paths(repo_root)?,
            });
        }
        // Anything else (malformed branch name, dirty tree, etc.) is
        // a real error — surface git's stderr.
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let combined = if stderr.trim().is_empty() {
            stdout
        } else {
            stderr
        };
        return Err(MorphError::Other(format!(
            "git merge failed: {}",
            combined.trim()
        )));
    }

    // Success path. Distinguish already-up-to-date / FF / merge by
    // comparing pre/post HEAD and whether HEAD has multiple parents.
    let post_head = git_head_sha(repo_root)?;
    let stdout_text = String::from_utf8_lossy(&output.stdout).to_string();
    if pre_head == post_head {
        return Ok(GitMergeOutcome::AlreadyUpToDate);
    }
    let post = post_head
        .ok_or_else(|| MorphError::Other("git HEAD missing after successful merge".into()))?;

    // A merge commit has >= 2 parents; a fast-forward leaves HEAD at
    // a single-parent commit (whatever `feature` already was). git's
    // own stdout helpfully says "Fast-forward" for FF, but parsing the
    // parent count is more robust.
    let parent_count = git_parents(repo_root, &post)?.len();
    if parent_count >= 2 {
        Ok(GitMergeOutcome::Merged { new_head: post })
    } else {
        // Fall back to stdout sniffing only as a tiebreaker — single-
        // parent post-HEAD is essentially always a fast-forward.
        let _ = stdout_text;
        Ok(GitMergeOutcome::FastForward { new_head: post })
    }
}

/// PR 10: outcome of [`handle_pre_merge_commit`]. The hook handler
/// surfaces dominance violations as a structured value so the CLI
/// can format the explanation, exit with the right code, and the
/// no-claim warning behavior stays consistent with PR 7's contract.
#[derive(Debug, Clone)]
pub struct PreMergeOutcome {
    /// Metrics on which the incoming branch scores worse than the
    /// current one. Empty when the gate passes, and when either side
    /// has no scores to compare.
    pub violations: Vec<crate::merge::DominanceViolation>,
    /// Branch names of the sides that have no scores. Reported as warnings, never
    /// blocks. Mirrors PR 7's `warn_when_no_morph_claim` contract.
    pub no_claim_sides: Vec<String>,
    /// Resolved morph hashes for the two parents, when found in the
    /// cache. Used by the CLI to emit a precise "comparing X vs Y"
    /// message and for downstream debugging.
    pub head_morph: Option<Hash>,
    pub other_morph: Option<Hash>,
    /// The current branch's name (`current` on a detached HEAD).
    pub head_label: String,
    /// The incoming branch's name, or its short SHA when unnamed.
    pub other_label: String,
}

/// PR 10: pre-merge-commit hook handler. Fires while git is mid-merge
/// — `.git/MERGE_HEAD` exists and lists the other tip's git SHA, and
/// `git rev-parse HEAD` still points at the user's current branch
/// tip (not the new merge commit yet).
///
/// Walks both parents through `lookup_morph_for_git_sha` (auto-syncing
/// the other branch via `ensure_branch_synced` when its morph mirror
/// is stale or missing), then builds a synthetic [`crate::merge::MergePlan`]
/// rooted at the *current* parent metrics — there is no merged
/// outcome yet, since the merge commit is what the hook is about to
/// block. Dominance against the worse-of-parents bar would mean a
/// parent that has tests=10 trying to merge a parent at tests=8: the
/// resulting merge commit can't claim 8 without violating the bar.
///
/// "No claim on either side" is *not* a block — same contract as PR 7.
/// The hook handler returns the violations + no-claim sides; the CLI
/// decides exit code and message.
pub fn handle_pre_merge_commit(
    store: &dyn Store,
    repo_root: &Path,
    morph_version: Option<&str>,
) -> Result<PreMergeOutcome, MorphError> {
    // For *clean* merges, git fires `pre-merge-commit` before
    // writing `.git/MERGE_HEAD` — the merge tree is in
    // `.git/AUTO_MERGE` and the other-parent SHA is exposed via
    // `GITHEAD_<sha>=<branch>` env vars. For conflicting merges
    // (which would route to `morph merge --continue` in PR 11),
    // `MERGE_HEAD` exists. Read both signals and prefer
    // `MERGE_HEAD` when available so the helper works in both
    // paths.
    let merge_head_path = worktree_git_dir(repo_root)?.join("MERGE_HEAD");
    let other_git_sha = if let Ok(contents) = std::fs::read_to_string(&merge_head_path) {
        contents
            .lines()
            .next()
            .map(|s| s.trim().to_string())
            .ok_or_else(|| {
                MorphError::Other(".git/MERGE_HEAD is empty; cannot resolve other parent".into())
            })?
    } else {
        // Walk env for `GITHEAD_<sha>=<branch>`; first match wins.
        // Multi-parent octopus merges aren't supported by morph yet.
        let mut found: Option<String> = None;
        for (k, _) in std::env::vars() {
            if let Some(rest) = k.strip_prefix("GITHEAD_") {
                if rest.len() >= 4 && rest.chars().all(|c| c.is_ascii_hexdigit()) {
                    found = Some(rest.to_string());
                    break;
                }
            }
        }
        found.ok_or_else(|| {
            MorphError::Other(
                "pre-merge-commit fired without .git/MERGE_HEAD or GITHEAD_<sha> env; \
                 cannot resolve other parent"
                    .into(),
            )
        })?
    };

    // Current parent: ORIG_HEAD captures git HEAD as it was before
    // the merge resolution. Use it when present (clean merge path);
    // fall back to `git rev-parse HEAD` for the conflict path.
    let orig_head_path = worktree_git_dir(repo_root)?.join("ORIG_HEAD");
    let head_git_sha = if let Ok(contents) = std::fs::read_to_string(&orig_head_path) {
        contents.lines().next().map(|s| s.trim().to_string())
    } else {
        None
    }
    .or(git_head_sha(repo_root)?)
    .ok_or_else(|| MorphError::Other("git HEAD missing; cannot gate merge".into()))?;

    // Pre-flight: make sure both parents have morph mirrors. The
    // current branch is mirrored via `sync_to_head` (idempotent, no
    // new commit if already synced); the other branch is mirrored
    // via `ensure_branch_synced` when we know its branch name.
    sync_to_head(store, repo_root, morph_version)?;
    if let Some(other_branch_name) = git_branch_name_for_sha(repo_root, &other_git_sha)? {
        ensure_branch_synced(store, repo_root, &other_branch_name, morph_version)?;
    }

    let head_morph = lookup_morph_for_git_sha(store, &head_git_sha)?;
    let other_morph = lookup_morph_for_git_sha(store, &other_git_sha)?;

    let mut no_claim_sides: Vec<String> = Vec::new();

    let policy = crate::policy::read_policy(&repo_root.join(".morph"))?;
    let (head_metrics, other_metrics, directions) = match (head_morph, other_morph) {
        (Some(head), Some(other)) => {
            let base = crate::objmerge::merge_base(store, &head, &other)?;
            if let (MorphObject::Commit(left), MorphObject::Commit(right)) =
                (store.get(&head)?, store.get(&other)?)
            {
                if let Some(m) =
                    crate::named::between(store, base, &left, &right)?.filter(|m| !m.clean())
                {
                    return Err(MorphError::Other(m.description()));
                }
            }
            let comparison = crate::measurement::Comparison::parents(store, head, other, base)?
                .plan(
                    &crate::objects::EvalSuite {
                        cases: vec![],
                        metrics: vec![],
                    },
                    &policy.directions,
                    &[],
                );
            comparison.check_comparable()?;
            (
                comparison.head.values(),
                comparison.other.values(),
                comparison.directions,
            )
        }
        _ => {
            let score = |tip: Option<Hash>| {
                tip.map(|h| crate::policy::latest_scored_metrics(store, &h, None))
                    .transpose()
                    .map(Option::unwrap_or_default)
            };
            (score(head_morph)?, score(other_morph)?, policy.directions)
        }
    };

    // Name the two sides the way the user does: by branch.
    let head_label = current_git_branch(repo_root)?.unwrap_or_else(|| "current".into());
    let other_label = git_branch_name_for_sha(repo_root, &other_git_sha)?
        .unwrap_or_else(|| crate::hash::hex_prefix(&other_git_sha, 8).to_string());

    if head_metrics.is_empty() {
        no_claim_sides.push(head_label.clone());
    }
    if other_metrics.is_empty() {
        no_claim_sides.push(other_label.clone());
    }

    // The merge is blocked when the incoming branch scores worse than
    // the current one. A better or equal branch merges. Without scores
    // on both sides there is nothing to compare: that is a warning,
    // never a block.
    let violations = if head_metrics.is_empty() || other_metrics.is_empty() {
        Vec::new()
    } else {
        crate::merge::regressions_against(
            &other_metrics,
            &other_label,
            &head_metrics,
            &head_label,
            &directions,
            &[],
            crate::merge::MissingScores::OnlyIfRequired(&policy.required_metrics),
        )
    };

    Ok(PreMergeOutcome {
        violations,
        no_claim_sides,
        head_morph,
        other_morph,
        head_label,
        other_label,
    })
}

/// PR 11: resolve a git branch name to its current tip SHA. Used by
/// `morph merge` (reference mode) when a conflict halts the merge —
/// we capture the *other* branch's git SHA in the breadcrumb so
/// `--continue` can re-resolve the morph mirror after the merge
/// commit lands. Returns `Ok(None)` for a missing branch.
pub fn lookup_branch_git_sha(repo_root: &Path, branch: &str) -> Result<Option<String>, MorphError> {
    let out = Command::new("git")
        .arg("rev-parse")
        .arg("--verify")
        .arg(branch)
        .current_dir(repo_root)
        .output()
        .map_err(|e| MorphError::Other(format!("git rev-parse {} failed: {}", branch, e)))?;
    if !out.status.success() {
        return Ok(None);
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if sha.is_empty() {
        Ok(None)
    } else {
        Ok(Some(sha))
    }
}

/// PR 10: best-effort branch lookup for a git SHA. Walks `git
/// for-each-ref refs/heads/` and returns the first branch whose tip
/// matches. `None` when no local branch points at the SHA — in that
/// case `handle_pre_merge_commit` skips `ensure_branch_synced` and
/// relies on the existing cache, which still resolves the morph
/// mirror if the tip is reachable from any branch.
fn git_branch_name_for_sha(repo_root: &Path, sha: &str) -> Result<Option<String>, MorphError> {
    let out = Command::new("git")
        .arg("for-each-ref")
        .arg("--format=%(refname:short) %(objectname)")
        .arg("refs/heads/")
        .current_dir(repo_root)
        .output()
        .map_err(|e| MorphError::Other(format!("git for-each-ref failed: {}", e)))?;
    if !out.status.success() {
        return Ok(None);
    }
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let mut parts = line.splitn(2, ' ');
        let name = parts.next().unwrap_or("").trim();
        let obj = parts.next().unwrap_or("").trim();
        if obj == sha && !name.is_empty() {
            return Ok(Some(name.to_string()));
        }
    }
    Ok(None)
}

/// PR 11: breadcrumb written to `.morph/MERGE_REF.json` while a
/// reference-mode merge is mid-conflict. Captures everything
/// `morph merge --continue` needs to finalize the merge after the
/// user resolves conflicts in the working tree:
///   - the original branch name (so PR 9's auto-mirror can re-resolve
///     the morph mirror after conflict resolution moves the SHA),
///   - both parents' git SHAs at the moment of the merge,
///   - the merge message that should be reused on commit.
///
/// Stored next to morph state so it survives across CLI invocations
/// and can be surfaced by `morph status`. Cleared by `--continue` or
/// `--abort` — leftover breadcrumbs from a manually-aborted merge
/// (`git merge --abort` without going through morph) are tolerated.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ReferenceMergeBreadcrumb {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comparison: Option<crate::measurement::Comparison>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer: Option<String>,
    pub other_branch: String,
    pub other_git_sha: String,
    pub head_git_sha: String,
    pub message: String,
    /// v0.42: user-supplied `--pipeline <hash>` carried through the
    /// conflict path so `--continue`'s merge-commit rebuild can use
    /// the same pipeline the user named when they started the merge.
    /// `None` falls back to the head commit's pipeline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipeline: Option<String>,
    /// v0.42: user-supplied `--eval-suite <hash>` (overrides the
    /// auto-union suite computed by `prepare_merge`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eval_suite: Option<String>,
    /// v0.42: metric names retired by this merge (`--retire <m>,…`).
    /// Drives the auto-injected review node and trims the union
    /// suite so dominance and certification both ignore the retired
    /// metric on the rebuilt commit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retired_metrics: Vec<String>,
    /// v0.42: optional `--retire-reason "..."` carried into the
    /// review node's `params.reason`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retire_reason: Option<String>,
}

const MERGE_REF_FILE: &str = "MERGE_REF.json";

/// Path to the merge breadcrumb. Lives directly under `.morph/` so
/// it sits beside the rest of repo-local state (HEAD, refs, etc.)
/// and is naturally excluded from git via `.git/info/exclude`.
pub fn merge_ref_path(morph_dir: &Path) -> std::path::PathBuf {
    morph_dir.join(MERGE_REF_FILE)
}

/// Write a `MERGE_REF.json` breadcrumb (PR 11). Idempotent — used
/// by `morph merge` when `git merge` produces conflicts so
/// `--continue` has everything it needs.
pub fn write_merge_breadcrumb(
    morph_dir: &Path,
    breadcrumb: &ReferenceMergeBreadcrumb,
) -> Result<(), MorphError> {
    let path = merge_ref_path(morph_dir);
    let s = serde_json::to_string_pretty(breadcrumb)
        .map_err(|e| MorphError::Serialization(e.to_string()))?;
    std::fs::write(&path, s)?;
    Ok(())
}

/// Read the breadcrumb, if present. `Ok(None)` when no merge is in
/// progress — used by `morph status` and the `--continue`/`--abort`
/// guards.
pub fn read_merge_breadcrumb(
    morph_dir: &Path,
) -> Result<Option<ReferenceMergeBreadcrumb>, MorphError> {
    let path = merge_ref_path(morph_dir);
    if !path.exists() {
        return Ok(None);
    }
    let s = std::fs::read_to_string(&path)?;
    let bc = serde_json::from_str(&s).map_err(|e| MorphError::Serialization(e.to_string()))?;
    Ok(Some(bc))
}

/// Remove the breadcrumb. Tolerant of missing files so `--abort`
/// can be re-run without erroring even if the user already cleaned
/// up manually.
pub fn clear_merge_breadcrumb(morph_dir: &Path) -> Result<(), MorphError> {
    let path = merge_ref_path(morph_dir);
    if path.exists() {
        std::fs::remove_file(&path)?;
    }
    Ok(())
}

/// v0.42: user-supplied overrides for the merge-commit rebuild.
/// Mirrors the optional flags `morph merge` exposes (`--pipeline`,
/// `--eval-suite`, `--metrics`, `--retire`, `--retire-reason`) so a
/// single call site (`rebuild_merge_commit`) handles both the
/// single-shot path (`run_reference_merge`) and the stateful path
/// (`run_reference_merge_continue`).
#[derive(Debug, Clone, Default)]
pub struct MergeRebuildOpts {
    /// User-supplied `--pipeline <hash>`, if any. `None` falls back
    /// to the head commit's pipeline (so a vanilla auto-union merge
    /// inherits its parent's pipeline rather than reverting to the
    /// identity pipeline that `sync_one_commit` initially planted).
    pub user_pipeline: Option<String>,
    /// User-supplied `--eval-suite <hash>` overriding the auto-union
    /// suite computed by `prepare_merge`. `None` ⇒ use plan's union.
    pub user_eval_suite: Option<String>,
    /// User-supplied `--metrics <json>` parsed into observed_metrics
    /// on the rewritten merge commit.
    pub user_metrics: BTreeMap<String, f64>,
    /// Metrics retired by this merge (`--retire m1,m2,…`). When
    /// non-empty, the final pipeline gets a synthesised `review`
    /// node attributing the retirement.
    pub retired_metrics: Vec<String>,
    /// Optional human-readable reason carried into the review
    /// node's `params.reason`.
    pub retire_reason: Option<String>,
    /// Author identity recorded on the synthesised review node.
    pub author: String,
    /// Optional morph instance id stamped on the review node.
    pub morph_instance: Option<String>,
}

/// v0.42: rebuild a freshly-mirrored merge commit so it carries the
/// user's pipeline / suite / metrics / retired-metrics decisions
/// instead of the empty placeholders `sync_one_commit` plants on
/// every git mirror.
///
/// Mirrors the rewrite recipe used by `run_reference_commit` for
/// non-merge commits (load → mutate → re-store → re-point branch
/// ref). The original mirror commit becomes a content-addressable
/// orphan — harmless because no ref points at it anymore; the
/// branch tip moves to the rebuilt hash.
///
/// `mirror_hash` is the `Hash` returned by
/// `sync_to_head_with_origin().new_commit`. `plan` is the
/// [`crate::merge::MergePlan`] produced by `prepare_merge` before
/// the git merge ran — its `union_suite`, `evidence_refs`, and
/// `head_commit.pipeline` feed the defaults.
pub fn rebuild_merge_commit(
    store: &dyn Store,
    mirror_hash: &Hash,
    plan: &crate::merge::MergePlan,
    opts: &MergeRebuildOpts,
) -> Result<Hash, MorphError> {
    // Resolve the pipeline hash. A user-supplied `--pipeline` wins;
    // otherwise we inherit the head commit's pipeline so the auto-
    // union merge looks the same as a hand-written merge against
    // the head's pipeline (the typical case). When `--retire` is in
    // play, ensure_review_node_for_retirement extends the chosen
    // base pipeline with a synthesised review node.
    let base_pipeline = match &opts.user_pipeline {
        Some(s) => Hash::from_hex(s)?,
        None => match &plan.prompts {
            Some(result) => result.store(store)?,
            None => Hash::from_hex(&plan.head_commit().pipeline)?,
        },
    };
    let final_pipeline = if opts.retired_metrics.is_empty() {
        base_pipeline
    } else {
        crate::merge::ensure_review_node_for_retirement(
            store,
            &base_pipeline,
            &opts.retired_metrics,
            opts.retire_reason.as_deref(),
            &opts.author,
            opts.morph_instance.as_deref(),
        )?
    };

    // Resolve the suite hash. User-supplied `--eval-suite` wins;
    // otherwise we serialize the plan's union (which is already
    // post-retirement-trimmed by `prepare_merge`).
    // prepare_merge already applied any explicit suite and retirements.
    let suite_hash = store.put(&MorphObject::EvalSuite(plan.union_suite.clone()))?;

    // Load the mirror commit so we can preserve everything
    // `sync_one_commit` got right (parents, tree, message,
    // timestamp, author, git_origin_sha, morph_origin) and only
    // override the merge-specific fields.
    let mut commit = match store.get(mirror_hash)? {
        MorphObject::Commit(c) => c,
        _ => {
            return Err(MorphError::Serialization(
                "mirror commit is not a Commit object".into(),
            ));
        }
    };
    // Git parent IDs alone can be ambiguous when prompt histories share a tree.
    commit.parents = vec![plan.head_hash.to_string(), plan.other_hash.to_string()];
    commit.pipeline = final_pipeline.to_string();
    commit.eval_contract = EvalContract {
        evidence: Some(plan.evidence(store, &opts.user_metrics, &opts.author)?),
        suite: suite_hash.to_string(),
        observed_metrics: opts.user_metrics.clone(),
    };
    commit.evidence_refs = crate::merge::union_evidence_refs(
        commit.evidence_refs.as_deref(),
        plan.evidence_refs.as_deref(),
    );

    let sha = commit.git_origin_sha.clone();
    let new_hash = store.put(&MorphObject::Commit(commit))?;
    if let Some(sha) = sha {
        remember_mirror(store, &sha, &new_hash)?;
    }
    let branch = crate::commit::current_branch(store)?
        .unwrap_or_else(|| crate::commit::DEFAULT_BRANCH.to_string());
    store.ref_write(&format!("heads/{}", branch), &new_hash)?;
    Ok(new_hash)
}

/// PR 11: list git's currently-unmerged paths. Used by
/// `morph merge --continue` to verify the user actually resolved
/// the conflicts before finalizing the merge. Empty list = ready
/// to commit.
pub fn list_unmerged_paths(repo_root: &Path) -> Result<Vec<String>, MorphError> {
    let out = Command::new("git")
        .arg("ls-files")
        .arg("--unmerged")
        .arg("-z")
        .current_dir(repo_root)
        .output()
        .map_err(|e| MorphError::Other(format!("git ls-files failed: {}", e)))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        return Err(MorphError::Other(format!(
            "git ls-files --unmerged failed: {}",
            stderr.trim()
        )));
    }
    let mut paths: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for line in String::from_utf8_lossy(&out.stdout).split('\0') {
        if let Some((_, path)) = line.split_once('\t') {
            paths.insert(path.to_string());
        }
    }
    Ok(paths.into_iter().collect())
}

/// Best-effort `git merge --abort` driver. Used by
/// `morph merge --abort` (PR 11) to roll back a conflict-state merge.
/// `MORPH_INTERNAL=1` is set so the post-merge hook stays out of the
/// way. Tolerant of "no merge in progress" (returns `Ok(false)`) so
/// the caller can clear breadcrumbs even when git's side is already
/// clean.
pub fn run_git_merge_abort_with_morph_internal(repo_root: &Path) -> Result<bool, MorphError> {
    let merge_head_path = worktree_git_dir(repo_root)?.join("MERGE_HEAD");
    if !merge_head_path.exists() {
        return Ok(false);
    }
    let output = Command::new("git")
        .current_dir(repo_root)
        .arg("merge")
        .arg("--abort")
        .env("MORPH_INTERNAL", "1")
        .output()
        .map_err(|e| MorphError::Other(format!("failed to spawn git merge --abort: {}", e)))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        return Err(MorphError::Other(format!(
            "git merge --abort failed: {}",
            stderr.trim()
        )));
    }
    Ok(true)
}

/// Snapshot of the git/morph relationship in reference mode. Used by
/// `morph status`, `morph_eval_gaps`, and the merge gate (PR 7) to
/// answer "is morph in sync with git?"
#[derive(Debug, Clone, serde::Serialize)]
pub struct DriftSummary {
    /// `git rev-parse HEAD` at the moment of the call. `None` when the
    /// repo has no commits yet.
    pub git_head: Option<String>,
    /// Most recent ancestor of `git_head` that already has a morph
    /// counterpart. `None` when no ancestor is mirrored (a fresh
    /// `morph init` with `init_at_git_sha` set but no sync
    /// yet — common for late adoption).
    pub last_mirrored_git_sha: Option<String>,
    /// Number of git commits between `last_mirrored_git_sha` and
    /// `git_head` (exclusive of the mirrored ancestor, inclusive of
    /// the unmirrored tip). `0` means morph is up to date with git.
    pub unmirrored_count: usize,
}

impl DriftSummary {
    pub fn is_up_to_date(&self) -> bool {
        self.unmirrored_count == 0
    }
}

/// Walk first-parent ancestry from `git HEAD` until we hit a commit
/// already mirrored into morph; the count of unmirrored commits seen
/// along the way is the drift.
///
/// We always walk — there is deliberately no `cache.contains_key(head)`
/// short-circuit. The HEAD-only check used to conflate "HEAD has a
/// mirror" with "every reachable commit has a mirror"; those aren't
/// the same invariant, and a single-commit mirror written by an
/// out-of-band tool (or by an older buggy `sync_to_head` that
/// mirrored only HEAD on a multi-commit FF pull) would silently
/// satisfy the first while the second was wildly violated.
///
/// Hard-caps the walk at 10 000 commits to keep the call cheap on huge
/// histories. For typical Stowaway scenarios drift is < 100.
pub fn drift_summary(store: &dyn Store, repo_root: &Path) -> Result<DriftSummary, MorphError> {
    let git_head = git_head_sha(repo_root)?;
    let head = match git_head {
        Some(h) => h,
        None => {
            return Ok(DriftSummary {
                git_head: None,
                last_mirrored_git_sha: None,
                unmirrored_count: 0,
            });
        }
    };
    let cache = build_git_to_morph_cache(store)?;
    // Uniform walk — no early-return on `cache.contains_key(&head)`.
    // At each iteration we ask "is `current` mirrored?" If yes,
    // that's our last-mirrored anchor and the count of unmirrored
    // commits seen so far is the drift. If no, increment count and
    // continue to first-parent. Reaching a root (no parents) ends
    // the walk with the running count.
    //
    // Functionally equivalent to the early-return for the well-formed
    // states `drift_summary` is meant to surface (HEAD unmirrored vs.
    // HEAD mirrored with full ancestor coverage). The early-return
    // was also semantically wrong: it conflated "HEAD has a mirror"
    // with "all of HEAD's ancestors have mirrors", and after Bug 1
    // those weren't the same invariant. Fix 1 restored the
    // invariant; this change keeps the walk single-shaped so future
    // logic edits don't accidentally re-introduce the conflation.
    //
    // The walk ends at the commit `morph init` was bound to, the same
    // bound `sync_to_head` and `--backfill` use. History older than
    // that was never meant to be mirrored, so it is not drift. The
    // bound commit itself is not drift either: nothing happened since
    // init, and the first commit after init mirrors it along the way.
    let init_at = crate::repo::read_init_at_git_sha(&repo_root.join(".morph"))?;
    let mut count = 0usize;
    let mut current = head.clone();
    let mut last_mirrored: Option<String> = None;
    while count < 10_000 {
        if cache.contains_key(&current) {
            last_mirrored = Some(current);
            break;
        }
        if init_at.as_deref() == Some(current.as_str()) {
            break;
        }
        count += 1;
        let parents = git_parents(repo_root, &current)?;
        match parents.first() {
            Some(p) => current = p.clone(),
            None => break,
        }
    }
    Ok(DriftSummary {
        git_head: Some(head),
        last_mirrored_git_sha: last_mirrored,
        unmirrored_count: count,
    })
}

/// List morph commit hashes whose `kind: "certification"` annotations
/// have been invalidated by a subsequent `kind: "rewritten"`
/// annotation. PR 4 attaches `rewritten` whenever `git commit --amend`
/// or `git rebase` supersedes a commit; PR 6 surfaces the resulting
/// stale certifications in `morph status` and `morph_eval_gaps`.
pub fn list_stale_certifications(store: &dyn Store) -> Result<Vec<Hash>, MorphError> {
    use std::collections::HashSet;
    let annotation_hashes = store.list(crate::store::ObjectType::Annotation)?;
    let mut rewritten: HashSet<String> = HashSet::new();
    let mut certified: HashSet<String> = HashSet::new();
    for h in &annotation_hashes {
        if let Ok(MorphObject::Annotation(ann)) = store.get(h) {
            match ann.kind.as_str() {
                "rewritten" => {
                    rewritten.insert(ann.target.clone());
                }
                "certification" => {
                    certified.insert(ann.target.clone());
                }
                _ => {}
            }
        }
    }
    let mut intersected: Vec<&String> = rewritten.intersection(&certified).collect();
    intersected.sort();
    let out: Vec<Hash> = intersected
        .iter()
        .filter_map(|s| Hash::from_hex(s).ok())
        .collect();
    Ok(out)
}

/// Outcome of [`ensure_branch_synced`]. `created` is the number of new
/// Morph commits the call wrote; `branch_moved` is true when the
/// `heads/<branch>` morph ref had to be updated to point at a fresh
/// tip; `already_synced` is true when nothing changed (the morph
/// branch already pointed at the matching morph commit).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BranchSyncOutcome {
    /// Number of new morph commits created during the sync.
    pub created: usize,
    /// `true` when `heads/<branch>` was advanced (or freshly written).
    pub branch_moved: bool,
    /// Git tip SHA the morph branch now mirrors. `None` when the git
    /// branch does not exist (caller falls back to "branch not found").
    pub git_tip: Option<String>,
    /// Morph hash the branch ref now points to. `None` when the git
    /// branch does not exist.
    pub morph_tip: Option<Hash>,
    /// `true` when the morph branch already matched the git tip and no
    /// work was performed. Implies `created == 0 && !branch_moved`.
    pub already_synced: bool,
}

impl BranchSyncOutcome {
    /// `true` when the git branch did not exist (no auto-sync possible).
    /// Lets callers distinguish "git has the branch and we mirrored it"
    /// from "git doesn't have the branch either" without inspecting
    /// `git_tip`.
    pub fn missing_in_git(&self) -> bool {
        self.git_tip.is_none()
    }
}

/// Mirror git's `refs/heads/<branch>` into morph's `heads/<branch>`,
/// creating any missing morph commits in topological (parents-first)
/// order. Used by [`crate::merge::prepare_merge`] / `morph merge` in
/// reference mode so a teammate's git-only branch can still flow
/// through the merge gate without the user manually running
/// `morph reference-sync` first (PR 7, Stowaway mode).
///
/// Behavior:
/// - Returns an outcome with `git_tip = None` (no error) when the git
///   branch doesn't exist. Callers should fall through to whatever
///   "branch not found" handling already exists for the morph store.
/// - When the git branch tip is already mirrored, simply points the
///   morph branch ref at the existing morph commit (creating a fresh
///   `heads/<branch>` ref when needed).
/// - When unmirrored ancestors exist, walks `git log --reverse
///   --topo-order <tip>` and creates morph commits via the same
///   [`sync_one_commit`] path used by `sync_to_head`. New commits
///   carry `morph_origin = "git-hook"` so the policy carve-out
///   exempts them from required-metrics enforcement.
/// - Idempotent: a second call when nothing changed returns
///   `already_synced = true`.
pub fn ensure_branch_synced(
    store: &dyn Store,
    repo_root: &Path,
    branch_name: &str,
    morph_version: Option<&str>,
) -> Result<BranchSyncOutcome, MorphError> {
    if !is_git_working_tree(repo_root) {
        return Ok(BranchSyncOutcome::default());
    }

    let out = Command::new("git")
        .arg("rev-parse")
        .arg("--verify")
        .arg("--quiet")
        .arg(format!("refs/heads/{}", branch_name))
        .current_dir(repo_root)
        .output()
        .map_err(|e| MorphError::Other(format!("git rev-parse failed to spawn: {}", e)))?;
    if !out.status.success() {
        return Ok(BranchSyncOutcome::default());
    }
    let git_tip = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if git_tip.is_empty() {
        return Ok(BranchSyncOutcome::default());
    }

    let mut pending = Pending::open(store, &repo_root.join(".morph"))?;
    let mut cache = build_git_to_morph_cache(store)?;
    let morph_ref = format!("heads/{}", branch_name);
    let current_morph_branch = store.ref_read(&morph_ref)?;
    prefer_tip(store, &mut cache, current_morph_branch)?;
    pending.check_mirrors(store, &mut cache)?;

    if let Some(&existing_morph_tip) = cache.get(&git_tip) {
        let already_pointing = current_morph_branch == Some(existing_morph_tip);
        if !already_pointing {
            store.ref_write(&morph_ref, &existing_morph_tip)?;
        }
        pending.published(store, existing_morph_tip)?;
        return Ok(BranchSyncOutcome {
            created: 0,
            branch_moved: !already_pointing,
            git_tip: Some(git_tip),
            morph_tip: Some(existing_morph_tip),
            already_synced: already_pointing,
        });
    }

    let range = git_log_range(repo_root, None, &git_tip)?;
    let (last_hash, created) = sync_range(
        store,
        repo_root,
        &range,
        "git-hook",
        morph_version,
        &mut cache,
        &pending,
    )?;

    let morph_tip = last_hash.ok_or_else(|| {
        MorphError::Other(format!(
            "git log produced no commits for branch '{}' (tip {})",
            branch_name, git_tip
        ))
    })?;

    let branch_moved = current_morph_branch != Some(morph_tip);
    if branch_moved {
        store.ref_write(&morph_ref, &morph_tip)?;
    }

    pending.published(store, morph_tip)?;
    Ok(BranchSyncOutcome {
        created,
        branch_moved,
        git_tip: Some(git_tip),
        morph_tip: Some(morph_tip),
        already_synced: created == 0 && !branch_moved,
    })
}

/// Backfill morph commits from `init_at_git_sha` (inclusive) up to the
/// current git HEAD. Skips git commits already mirrored. This is the
/// late-adoption path: a user who turned off the post-commit hook (or
/// who installed reference mode mid-history) calls
/// `morph reference-sync --backfill` to catch up.
///
/// Returns the number of new morph commits created. The branch ref is
/// advanced to the most recent mirrored commit when at least one is
/// created.
pub fn backfill_from_init(
    store: &dyn Store,
    repo_root: &Path,
    init_at_git_sha: Option<&str>,
    morph_version: Option<&str>,
) -> Result<usize, MorphError> {
    let head_sha = match git_head_sha(repo_root)? {
        Some(s) => s,
        None => return Ok(0),
    };
    let range = git_log_range(repo_root, init_at_git_sha, &head_sha)?;
    if range.is_empty() {
        return Ok(0);
    }

    let mut pending = Pending::open(store, &repo_root.join(".morph"))?;
    let mut cache = build_git_to_morph_cache(store)?;
    pending.check_mirrors(store, &mut cache)?;
    let (last_hash, created) = sync_range(
        store,
        repo_root,
        &range,
        "git-hook",
        morph_version,
        &mut cache,
        &pending,
    )?;
    // Branch ref advances to whichever morph commit corresponds to
    // git HEAD (the last entry of the range). When everything was
    // already mirrored, `sync_range` still returns the trailing
    // morph hash via the cache lookup, so the branch ref is kept
    // accurate even on idempotent re-runs.
    if let Some(hash) = last_hash {
        point_head_at_mirror(store, repo_root, &hash)?;
        pending.published(store, hash)?;
    }
    Ok(created)
}

/// Outcome of `install_reference_hooks`. `installed` lists the hook
/// names that were newly written or rewritten; `already_present`
/// lists those that matched the canonical script byte-for-byte
/// already. The split is exposed so the CLI can print a sensible
/// message ("Installed N hook(s)" vs "already installed").
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HookInstallReport {
    pub installed: Vec<String>,
    pub already_present: Vec<String>,
    /// PR 10: hook scripts removed during a Solo→Stowaway downgrade.
    /// Always empty during initial install or upgrade; populated only
    /// when `install_reference_hooks` is called for Stowaway in a
    /// directory that previously had Solo's `pre-merge-commit` script.
    pub removed: Vec<String>,
    pub custom_path: bool,
    /// Project-managed hooks that the caller should report.
    pub yielded: Vec<String>,
}

impl HookInstallReport {
    pub fn changed(&self) -> bool {
        !self.installed.is_empty() || !self.removed.is_empty()
    }
}

/// Backwards-compatible thin wrapper kept so existing callers (and
/// any external integrations from the PR-2/PR-3 era) keep working.
/// Always installs the Stowaway hook quartet under the hood — there's
/// no reference-mode path that wants the post-commit hook in
/// isolation, and pre-PR-10 callers can't yet name a submode.
pub fn install_post_commit_hook(repo_root: &Path) -> Result<bool, MorphError> {
    Ok(install_reference_hooks(repo_root, crate::repo::RepoSubmode::Stowaway)?.changed())
}

/// Resolve git's current branch name (the unqualified form, e.g.
/// `"main"`). Returns `Ok(None)` for detached HEAD.
pub fn current_git_branch(repo_root: &Path) -> Result<Option<String>, MorphError> {
    let out = Command::new("git")
        .arg("symbolic-ref")
        .arg("--quiet")
        .arg("--short")
        .arg("HEAD")
        .current_dir(repo_root)
        .output()
        .map_err(|e| MorphError::Other(format!("git symbolic-ref failed to spawn: {}", e)))?;
    if !out.status.success() {
        return Ok(None);
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        Ok(None)
    } else {
        Ok(Some(s))
    }
}

/// Index the published mirror separately from intermediate objects sharing
/// the same Git SHA. The index is local. Reachable history still takes priority.
pub fn remember_mirror(store: &dyn Store, git_sha: &str, hash: &Hash) -> Result<(), MorphError> {
    if !matches!(git_sha.len(), 40 | 64) || !git_sha.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(MorphError::Other("invalid git commit ID".into()));
    }
    store.ref_write(&format!("mirrors/{git_sha}"), hash)
}

/// Find the morph commit whose `git_origin_sha` matches the supplied
/// git SHA, walking the cache built from every branch's history.
/// Returns `Ok(None)` when no morph mirror exists yet (the user
/// `git checkout`-ed an unmirrored commit).
pub fn lookup_morph_for_git_sha(
    store: &dyn Store,
    git_sha: &str,
) -> Result<Option<Hash>, MorphError> {
    let cache = build_git_to_morph_cache(store)?;
    Ok(cache.get(git_sha).copied())
}

/// Outcome of `handle_post_checkout`. Designed for the CLI to print
/// without ambiguity in unit-tests; the hook itself swallows output
/// in production.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckoutOutcome {
    /// HEAD landed on a branch and morph followed.
    SwitchedBranch { branch: String, morph_hash: Hash },
    /// HEAD is detached (e.g. `git checkout <sha>`); morph stays put.
    DetachedHead,
    /// Branch checkout, but no morph commit exists for the new git
    /// SHA yet. Caller may want to run `morph reference-sync` to
    /// create one.
    NoMatchingMorphCommit { git_sha: String },
    /// File-level checkout (`git checkout -- file`); HEAD didn't
    /// move so morph has nothing to do.
    FileCheckout,
}

/// Handle a `post-checkout` hook firing. The hook receives three
/// args from git: `prev_sha`, `new_sha`, and `branch_flag` (1 for
/// branch checkout, 0 for file checkout). We ignore file checkouts
/// outright. For branch checkouts:
///
///   1. Read git's new symbolic branch (detached HEAD short-circuits
///      to `DetachedHead` so we don't pin morph to nothing).
///   2. Move morph HEAD to that branch — even when no morph commit
///      mirrors `new_sha` yet. That's critical for the "user runs
///      `git checkout -b feature` before any morph commit exists"
///      flow: the next post-commit hook needs to land on the
///      right morph branch, not on whatever branch morph used to
///      be on.
///   3. If a morph commit *does* mirror `new_sha`, fast-forward
///      `heads/<branch>` to it so morph and git agree on tip.
pub fn handle_post_checkout(
    store: &dyn Store,
    repo_root: &Path,
    prev_sha: &str,
    new_sha: &str,
    branch_flag: &str,
) -> Result<CheckoutOutcome, MorphError> {
    if branch_flag != "1" {
        return Ok(CheckoutOutcome::FileCheckout);
    }
    let git_branch = match current_git_branch(repo_root)? {
        Some(b) => b,
        None => return Ok(CheckoutOutcome::DetachedHead),
    };
    // A new branch at the current Git SHA starts at the checkout's
    // previous prompt snapshot. Existing branches keep their own tips.
    let previous = crate::commit::resolve_head(store)?;
    crate::commit::set_head_branch(store, &git_branch)?;
    let mut cache = build_git_to_morph_cache(store)?;
    if crate::commit::resolve_head(store)?.is_none() && prev_sha == new_sha {
        prefer_tip(store, &mut cache, previous)?;
    }
    let morph_hash = match cache.get(new_sha).copied() {
        Some(h) => h,
        None => {
            return Ok(CheckoutOutcome::NoMatchingMorphCommit {
                git_sha: new_sha.into(),
            });
        }
    };
    store.ref_write(&format!("heads/{}", git_branch), &morph_hash)?;
    Ok(CheckoutOutcome::SwitchedBranch {
        branch: git_branch,
        morph_hash,
    })
}

/// Outcome of `handle_post_rewrite`. `rewrites` reports the
/// (old_morph, new_morph) pairs the hook produced; `annotated`
/// counts how many old morph commits got a `kind: "rewritten"`
/// annotation (== `rewrites.len()` minus any pair where the old
/// commit was never mirrored to morph in the first place).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RewriteOutcome {
    pub command: String,
    pub rewrites: Vec<(Hash, Hash)>,
    pub annotated: usize,
}

/// Handle a `post-rewrite` hook firing. `command` is `"amend"` or
/// `"rebase"`. `rewrite_lines` is the stdin git fed the hook: each
/// line is `old_sha new_sha [extra]`.
///
/// For each pair we:
///   1. Mirror `new_sha` into a morph commit (idempotent — if the
///      post-commit hook already created it, we just look it up).
///   2. If a morph commit exists for `old_sha`, attach a `kind:
///      "rewritten"` annotation to it pointing at the new morph
///      hash. That's the signal certified-evidence consumers use to
///      surface "stale" state — we do not mutate the original
///      certification annotation, since morph's object model is
///      append-only.
///
/// Finally we advance the current branch ref to whichever new morph
/// commit corresponds to git's current HEAD, so subsequent morph
/// operations see the rewritten history.
pub fn handle_post_rewrite(
    store: &dyn Store,
    repo_root: &Path,
    command: &str,
    rewrite_lines: &str,
    morph_version: Option<&str>,
) -> Result<RewriteOutcome, MorphError> {
    let mut outcome = RewriteOutcome {
        command: command.into(),
        ..Default::default()
    };

    let mut pending = Pending::open(store, &repo_root.join(".morph"))?;
    let mut cache = build_git_to_morph_cache(store)?;

    // Git can squash several commits into one. Group by successor in the
    // supplied replay order, then fold their recordings in that order once.
    let mut successors = Vec::new();
    let mut predecessors = BTreeMap::<&str, Vec<&str>>::new();
    for line in rewrite_lines.lines() {
        let mut parts = line.split_whitespace();
        if let (Some(old), Some(new)) = (parts.next(), parts.next()) {
            if !predecessors.contains_key(new) {
                successors.push(new);
            }
            predecessors.entry(new).or_default().push(old);
        }
    }
    for new_sha in successors {
        let new_morph = if let Some(h) = cache.get(new_sha) {
            *h
        } else {
            sync_one_commit(
                store,
                repo_root,
                new_sha,
                "git-hook",
                morph_version,
                &mut cache,
                None,
            )?
        };

        let old = &predecessors[new_sha];
        let mut runs = Vec::new();
        let mut authored = None;
        for old_sha in old {
            if let Some(h) = cache.get(*old_sha) {
                collect_recordings(store, h, &mut runs)?;
                if let MorphObject::Commit(c) = store.get(h)? {
                    if crate::named::from_commit(store, &c)?.is_some() {
                        authored = Some(c.pipeline);
                    }
                }
            }
        }
        let mut new_morph = if !runs.is_empty() {
            // post-commit may already have associated new amend-time work.
            // Retain that too. Re-measure the rewritten tree separately.
            collect_recordings(store, &new_morph, &mut runs)?;
            let sessions = session_evidence(store, &runs);
            sync_one_commit(
                store,
                repo_root,
                new_sha,
                "git-hook",
                morph_version,
                &mut cache,
                Some(&sessions),
            )?
        } else {
            new_morph
        };
        if let Some(pipeline) = authored {
            if let MorphObject::Commit(mut successor) = store.get(&new_morph)? {
                successor.pipeline = pipeline;
                new_morph = store.put(&MorphObject::Commit(successor))?;
                cache.insert(new_sha.into(), new_morph);
            }
        }
        remember_mirror(store, new_sha, &new_morph)?;
        for &old_sha in old {
            if let Some(old_morph) = cache.get(old_sha).copied() {
                if old_morph != new_morph {
                    let mut data = BTreeMap::new();
                    data.insert(
                        "successor".into(),
                        serde_json::Value::String(new_morph.to_string()),
                    );
                    data.insert(
                        "git_command".into(),
                        serde_json::Value::String(command.to_string()),
                    );
                    data.insert(
                        "old_git_sha".into(),
                        serde_json::Value::String(old_sha.to_string()),
                    );
                    data.insert(
                        "new_git_sha".into(),
                        serde_json::Value::String(new_sha.to_string()),
                    );
                    let annotation = crate::annotate::create_annotation(
                        &old_morph,
                        None,
                        "rewritten".into(),
                        data,
                        None,
                    );
                    store.put(&annotation)?;
                    outcome.annotated += 1;
                }
                outcome.rewrites.push((old_morph, new_morph));
            }
        }
    }

    if let Some(head_sha) = git_head_sha(repo_root)? {
        if let Some(h) = cache.get(&head_sha).copied() {
            let branch = current_git_branch(repo_root)?
                .or_else(|| crate::commit::current_branch(store).ok().flatten())
                .unwrap_or_else(|| crate::commit::DEFAULT_BRANCH.to_string());
            store.ref_write(&format!("heads/{}", branch), &h)?;
            crate::commit::set_head_branch(store, &branch)?;
            pending.published(store, h)?;
        }
    }

    Ok(outcome)
}

/// A Git rewrite changes the subject of an evaluation. Preserve conversation
/// evidence and exclude evaluation-only runs and their measurements.
fn collect_recordings(
    store: &dyn Store,
    hash: &Hash,
    runs: &mut Vec<Hash>,
) -> Result<(), MorphError> {
    let MorphObject::Commit(commit) = store.get(hash)? else {
        return Ok(());
    };
    let mut traces = std::collections::HashSet::new();
    for reference in commit.evidence_refs.iter().flatten() {
        if traces.contains(reference) {
            continue;
        }
        let Ok(h) = Hash::from_hex(reference) else {
            continue;
        };
        if let Ok(MorphObject::Run(run)) = store.get(&h) {
            traces.insert(run.trace);
            if !runs.contains(&h)
                && run.agent.id != "morph-eval-run"
                && (run.metrics.is_empty() || run.environment.parameters.contains_key("capture"))
            {
                runs.push(h);
            }
        }
    }
    Ok(())
}

/// Count git-hook-origin commits reachable from HEAD whose effective
/// metrics (PR 1) are still empty. Used by `morph status` in reference
/// mode to surface the "uncertified git commits" lifecycle state.
///
/// Walks the parent chain from HEAD and stops at the first commit
/// without `morph_origin == "git-hook"` so older Morph-authored
/// commits don't count.
pub fn pending_certifications(store: &dyn Store, head: &Hash) -> Result<Vec<Hash>, MorphError> {
    let certs = crate::measurement::Certifications::load(store)?;
    let mut pending = Vec::new();
    let mut cursor = Some(*head);
    while let Some(h) = cursor {
        let obj = store.get(&h)?;
        let c = match obj {
            MorphObject::Commit(c) => c,
            _ => break,
        };
        let is_git_hook = c.morph_origin.as_deref() == Some("git-hook");
        if !is_git_hook {
            break;
        }
        let effective = certs.effective_metrics(&h, &c)?;
        if effective.is_empty() {
            pending.push(h);
        }
        cursor = c.parents.first().and_then(|p| Hash::from_hex(p).ok());
    }
    Ok(pending)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup_repo() -> (tempfile::TempDir, Box<dyn Store>) {
        let dir = tempfile::tempdir().unwrap();
        let store: Box<dyn Store> = Box::new(crate::init_repo(dir.path()).unwrap());
        (dir, store)
    }

    fn run_git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "tester")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "tester")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .status()
            .expect("git invoke failed");
        assert!(status.success(), "git {:?} failed", args);
    }

    #[test]
    fn is_git_working_tree_detects_dot_git() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!is_git_working_tree(dir.path()));
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        assert!(is_git_working_tree(dir.path()));
    }

    #[test]
    fn git_head_sha_none_for_empty_repo() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        let sha = git_head_sha(dir.path()).unwrap();
        assert_eq!(sha, None);
    }

    #[test]
    fn git_head_sha_resolves_after_commit() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        run_git(
            dir.path(),
            &["commit", "--allow-empty", "-q", "-m", "first"],
        );
        let sha = git_head_sha(dir.path()).unwrap().expect("sha");
        assert_eq!(sha.len(), 40);
    }

    #[test]
    fn sync_to_head_creates_git_hook_commit() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        run_git(
            dir.path(),
            &["commit", "--allow-empty", "-q", "-m", "first git commit"],
        );
        let store: Box<dyn Store> = Box::new(crate::init_repo(dir.path()).unwrap());
        let outcome = sync_to_head(store.as_ref(), dir.path(), Some("0.24.0")).unwrap();
        assert!(!outcome.already_synced);
        let hash = outcome.new_commit.expect("new commit");
        let obj = store.get(&hash).unwrap();
        match obj {
            MorphObject::Commit(c) => {
                assert_eq!(c.morph_origin.as_deref(), Some("git-hook"));
                assert_eq!(c.git_origin_sha.unwrap().len(), 40);
                assert_eq!(c.message.trim(), "first git commit");
                assert!(c.eval_contract.observed_metrics.is_empty());
            }
            _ => panic!("expected commit"),
        }
    }

    /// Record one captured agent session and return its Run hash.
    fn capture_session(store: &dyn Store, repo: &Path, session_id: &str, prompt: &str) -> Hash {
        use crate::capture::{
            record_segment, CaptureCursor, SessionKey, SessionSegment, SessionSource,
        };
        let segment = SessionSegment {
            events: vec![crate::objects::TraceEvent {
                id: "evt_0".into(),
                seq: 0,
                ts: "2026-01-01T00:00:00Z".into(),
                kind: "user".into(),
                payload: BTreeMap::from([("text".to_string(), serde_json::json!(prompt))]),
            }],
            next_offset: 1,
            ..SessionSegment::default()
        };
        let source = SessionSource {
            key: SessionKey {
                agent: "claude-code".into(),
                session_id: session_id.into(),
                subagent: None,
            },
            transcript: repo.join(format!("{session_id}.jsonl")),
        };
        record_segment(
            store,
            &repo.join(".morph"),
            &source,
            &CaptureCursor::default(),
            segment,
            None,
        )
        .unwrap()
        .run
        .expect("a run")
    }

    const ATTACH: SyncOpts<'static> = SyncOpts {
        origin: "git-hook",
        morph_version: None,
        attach_pending_sessions: true,
    };

    #[test]
    fn sync_attaches_sessions_captured_since_the_last_commit() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        run_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", "v1"]);
        let store: Box<dyn Store> = Box::new(crate::init_repo(dir.path()).unwrap());
        sync_to_head(store.as_ref(), dir.path(), None).unwrap();

        let run_a = capture_session(store.as_ref(), dir.path(), "s-a", "add retries");
        let run_b = capture_session(store.as_ref(), dir.path(), "s-b", "now add a test");
        run_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", "v2"]);

        let outcome = sync_to_head_with(store.as_ref(), dir.path(), &ATTACH).unwrap();

        assert_eq!(outcome.sessions_attached, 2);
        let MorphObject::Commit(commit) = store.get(&outcome.new_commit.unwrap()).unwrap() else {
            panic!("expected commit");
        };
        let refs = commit.evidence_refs.expect("evidence refs");
        assert!(refs.contains(&run_a.to_string()));
        assert!(refs.contains(&run_b.to_string()));
        assert_eq!(
            refs.len(),
            4,
            "each session contributes its run and its trace"
        );
        assert_eq!(
            commit.contributors,
            Some(vec![crate::objects::CommitContributor {
                id: "claude-code".into(),
                role: Some("agent".into()),
            }])
        );

        // The journal is drained: the next commit starts clean.
        run_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", "v3"]);
        let next = sync_to_head_with(store.as_ref(), dir.path(), &ATTACH).unwrap();
        assert_eq!(next.sessions_attached, 0);
        let MorphObject::Commit(commit) = store.get(&next.new_commit.unwrap()).unwrap() else {
            panic!("expected commit");
        };
        assert_eq!(commit.evidence_refs, None);
        assert_eq!(commit.contributors, None);
    }

    #[test]
    fn sync_gives_sessions_to_head_only_when_it_also_mirrors_older_commits() {
        // First commit after `morph init` on a repo with history: the
        // sync mirrors the old commit and the new one together.
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        run_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", "old"]);
        let store: Box<dyn Store> = Box::new(crate::init_repo(dir.path()).unwrap());
        let run = capture_session(store.as_ref(), dir.path(), "s-a", "local work");
        run_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", "new"]);

        let outcome = sync_to_head_with(store.as_ref(), dir.path(), &ATTACH).unwrap();

        assert_eq!(outcome.created, 2);
        assert_eq!(outcome.sessions_attached, 1);
        let MorphObject::Commit(head) = store.get(&outcome.new_commit.unwrap()).unwrap() else {
            panic!("expected commit");
        };
        assert!(head.evidence_refs.unwrap().contains(&run.to_string()));
        let parent = Hash::from_hex(&head.parents[0]).unwrap();
        let MorphObject::Commit(old) = store.get(&parent).unwrap() else {
            panic!("expected commit");
        };
        assert_eq!(old.message.trim(), "old");
        assert_eq!(old.evidence_refs, None);
        assert!(
            crate::capture::read_pending_sessions(&dir.path().join(".morph"))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn sync_without_the_attach_option_leaves_sessions_pending() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        run_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", "v1"]);
        let store: Box<dyn Store> = Box::new(crate::init_repo(dir.path()).unwrap());
        let run = capture_session(store.as_ref(), dir.path(), "s-a", "work");

        let outcome = sync_to_head(store.as_ref(), dir.path(), None).unwrap();

        assert_eq!(outcome.sessions_attached, 0);
        assert_eq!(
            crate::capture::read_pending_sessions(&dir.path().join(".morph")).unwrap(),
            vec![run]
        );
    }

    /// Exit status of a hook stub run where `morph` is not installed.
    #[cfg(unix)]
    fn run_stub_without_morph(script: &str, args: &[&str]) -> std::process::ExitStatus {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hook");
        std::fs::write(&path, script).unwrap();
        Command::new("/bin/sh")
            .arg(&path)
            .args(args)
            // An empty directory: `morph` cannot be found.
            .env("PATH", dir.path())
            .env_remove("MORPH_INTERNAL")
            .env_remove("MORPH_NO_GATE")
            .stdin(std::process::Stdio::null())
            .status()
            .unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn passive_hook_stubs_never_fail_git_when_morph_is_missing() {
        // git reports a post-checkout hook's exit status as the status
        // of `git checkout` itself, so a passive stub must exit 0.
        for (name, script) in STOWAWAY_HOOKS {
            let status = run_stub_without_morph(script, &["a", "b", "1"]);
            assert!(status.success(), "{name} stub exited {status:?}");
        }
    }

    #[test]
    fn a_commit_on_detached_git_head_does_not_move_a_branch() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        run_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", "v1"]);
        run_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", "v2"]);
        let store: Box<dyn Store> = Box::new(crate::init_repo(dir.path()).unwrap());
        let main_tip = sync_to_head(store.as_ref(), dir.path(), None)
            .unwrap()
            .new_commit
            .unwrap();

        // Work on top of an old commit, off every branch.
        run_git(dir.path(), &["checkout", "-q", "--detach", "HEAD~1"]);
        run_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", "side"]);
        let outcome = sync_to_head(store.as_ref(), dir.path(), None).unwrap();

        let side = outcome.new_commit.expect("the side commit is mirrored");
        assert_eq!(
            store.ref_read("heads/main").unwrap(),
            Some(main_tip),
            "main must still point at v2: the side commit is not on main"
        );
        assert_eq!(
            crate::commit::resolve_head(store.as_ref()).unwrap(),
            Some(side)
        );
        assert_eq!(crate::commit::current_branch(store.as_ref()).unwrap(), None);
    }

    #[test]
    fn first_commit_after_init_does_not_mirror_the_history_before_init() {
        // Adopting Morph in an existing repository must not make the
        // first `git commit` pay for the whole history.
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        for msg in ["old-1", "old-2", "old-3", "at-init"] {
            run_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", msg]);
        }
        let store: Box<dyn Store> = Box::new(crate::init_repo(dir.path()).unwrap());
        let init_at = git_head_sha(dir.path()).unwrap().unwrap();
        crate::repo::write_init_at_git_sha(&dir.path().join(".morph"), &init_at).unwrap();

        run_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", "new"]);
        let outcome = sync_to_head(store.as_ref(), dir.path(), None).unwrap();

        assert_eq!(outcome.created, 2, "the init commit and the new one");
        let MorphObject::Commit(new) = store.get(&outcome.new_commit.unwrap()).unwrap() else {
            panic!("expected commit");
        };
        assert_eq!(new.message.trim(), "new");
        let MorphObject::Commit(base) = store
            .get(&Hash::from_hex(&new.parents[0]).unwrap())
            .unwrap()
        else {
            panic!("expected commit");
        };
        assert_eq!(base.message.trim(), "at-init");
        assert!(base.parents.is_empty(), "history before init stays in git");

        // Steady state is unchanged: one commit, one mirror.
        run_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", "next"]);
        assert_eq!(
            sync_to_head(store.as_ref(), dir.path(), None)
                .unwrap()
                .created,
            1
        );
    }

    #[test]
    fn drift_does_not_count_history_before_init() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        for msg in ["old-1", "old-2", "at-init"] {
            run_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", msg]);
        }
        let store: Box<dyn Store> = Box::new(crate::init_repo(dir.path()).unwrap());
        let init_at = git_head_sha(dir.path()).unwrap().unwrap();
        crate::repo::write_init_at_git_sha(&dir.path().join(".morph"), &init_at).unwrap();

        // Fresh init: nothing happened since, so nothing is behind.
        let drift = drift_summary(store.as_ref(), dir.path()).unwrap();
        assert!(drift.is_up_to_date());

        // A commit the hook did not see is drift; old history is not.
        run_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", "new"]);
        let drift = drift_summary(store.as_ref(), dir.path()).unwrap();
        assert_eq!(drift.unmirrored_count, 1);

        sync_to_head(store.as_ref(), dir.path(), None).unwrap();
        assert!(drift_summary(store.as_ref(), dir.path())
            .unwrap()
            .is_up_to_date());
    }

    #[test]
    fn sync_to_head_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        run_git(
            dir.path(),
            &["commit", "--allow-empty", "-q", "-m", "first"],
        );
        let store: Box<dyn Store> = Box::new(crate::init_repo(dir.path()).unwrap());
        let first = sync_to_head(store.as_ref(), dir.path(), None).unwrap();
        assert!(!first.already_synced);
        let second = sync_to_head(store.as_ref(), dir.path(), None).unwrap();
        assert!(second.already_synced);
        assert_eq!(second.new_commit, None);
    }

    #[test]
    fn sync_to_head_appends_for_new_git_commits() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        run_git(
            dir.path(),
            &["commit", "--allow-empty", "-q", "-m", "first"],
        );
        let store: Box<dyn Store> = Box::new(crate::init_repo(dir.path()).unwrap());
        let first = sync_to_head(store.as_ref(), dir.path(), None).unwrap();
        run_git(
            dir.path(),
            &["commit", "--allow-empty", "-q", "-m", "second"],
        );
        let second = sync_to_head(store.as_ref(), dir.path(), None).unwrap();
        assert!(!second.already_synced);
        let new = second.new_commit.unwrap();
        assert_ne!(Some(new), first.new_commit);
        match store.get(&new).unwrap() {
            MorphObject::Commit(c) => {
                assert_eq!(c.parents.len(), 1);
                assert_eq!(c.message.trim(), "second");
            }
            _ => panic!("expected commit"),
        }
    }

    #[test]
    fn pending_certifications_counts_uncertified_git_hook_commits() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        run_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", "a"]);
        let store: Box<dyn Store> = Box::new(crate::init_repo(dir.path()).unwrap());
        let first = sync_to_head(store.as_ref(), dir.path(), None)
            .unwrap()
            .new_commit
            .unwrap();
        run_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", "b"]);
        let second = sync_to_head(store.as_ref(), dir.path(), None)
            .unwrap()
            .new_commit
            .unwrap();
        let pending = pending_certifications(store.as_ref(), &second).unwrap();
        assert_eq!(pending.len(), 2, "expected 2 uncertified git-hook commits");
        assert!(pending.contains(&first));
        assert!(pending.contains(&second));
    }

    #[test]
    fn pending_certifications_drops_after_certify() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        run_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", "a"]);
        let store: Box<dyn Store> = Box::new(crate::init_repo(dir.path()).unwrap());
        let first = sync_to_head(store.as_ref(), dir.path(), None)
            .unwrap()
            .new_commit
            .unwrap();
        let mut metrics = BTreeMap::new();
        metrics.insert("pass_rate".to_string(), 1.0);
        let morph_dir = dir.path().join(".morph");
        let _ =
            crate::policy::certify_commit(store.as_ref(), &morph_dir, &first, &metrics, None, None)
                .unwrap();
        let pending = pending_certifications(store.as_ref(), &first).unwrap();
        assert!(pending.is_empty(), "certified commit should not be pending");
    }

    #[test]
    fn git_parents_returns_empty_for_root_commit() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        run_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", "root"]);
        let head = git_head_sha(dir.path()).unwrap().unwrap();
        let parents = git_parents(dir.path(), &head).unwrap();
        assert!(parents.is_empty());
    }

    #[test]
    fn git_parents_returns_two_for_merge_commit() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        run_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", "base"]);
        run_git(dir.path(), &["checkout", "-q", "-b", "feature"]);
        run_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", "feat"]);
        run_git(dir.path(), &["checkout", "-q", "main"]);
        run_git(
            dir.path(),
            &["merge", "--no-ff", "feature", "-q", "-m", "merge"],
        );
        let head = git_head_sha(dir.path()).unwrap().unwrap();
        let parents = git_parents(dir.path(), &head).unwrap();
        assert_eq!(parents.len(), 2, "merge commit has two parents");
    }

    #[test]
    fn backfill_creates_one_commit_per_git_commit_in_topo_order() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        run_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", "g1"]);
        run_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", "g2"]);
        run_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", "g3"]);
        let store: Box<dyn Store> = Box::new(crate::init_repo(dir.path()).unwrap());
        let init_sha = git_head_sha(dir.path()).unwrap().unwrap();
        // Backfill from current HEAD: only the init point itself
        // (g3) gets mirrored, since the range `g3^..g3` is just g3.
        let n = backfill_from_init(store.as_ref(), dir.path(), Some(&init_sha), None).unwrap();
        assert_eq!(n, 1);

        // Add more commits, then backfill: g4 enters the range, the
        // already-mirrored g3 is skipped (idempotent).
        run_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", "g4"]);
        let n2 = backfill_from_init(store.as_ref(), dir.path(), Some(&init_sha), None).unwrap();
        assert_eq!(n2, 1, "only g4 should be new");
    }

    #[test]
    fn backfill_resolves_merge_commit_parents_from_both_branches() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        run_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", "base"]);
        let init_sha = git_head_sha(dir.path()).unwrap().unwrap();
        run_git(dir.path(), &["checkout", "-q", "-b", "feature"]);
        run_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", "feat"]);
        run_git(dir.path(), &["checkout", "-q", "main"]);
        run_git(
            dir.path(),
            &["merge", "--no-ff", "feature", "-q", "-m", "merge"],
        );
        let store: Box<dyn Store> = Box::new(crate::init_repo(dir.path()).unwrap());
        let n = backfill_from_init(store.as_ref(), dir.path(), Some(&init_sha), None).unwrap();
        assert_eq!(n, 3, "base + feat + merge → 3 morph commits");

        // Resolve HEAD's two parents and confirm one tracks back to
        // the base commit's mirror and the other to the feature
        // commit's mirror.
        let head = crate::commit::resolve_head(store.as_ref())
            .unwrap()
            .unwrap();
        let merge_commit = match store.get(&head).unwrap() {
            MorphObject::Commit(c) => c,
            _ => panic!("expected commit"),
        };
        assert_eq!(
            merge_commit.parents.len(),
            2,
            "merge mirror has two morph parents"
        );
        let mut messages: Vec<String> = merge_commit
            .parents
            .iter()
            .map(|p| {
                let h = Hash::from_hex(p).unwrap();
                match store.get(&h).unwrap() {
                    MorphObject::Commit(c) => c.message.trim().to_string(),
                    _ => panic!("parent not a commit"),
                }
            })
            .collect();
        messages.sort();
        assert_eq!(messages, vec!["base".to_string(), "feat".to_string()]);
    }

    /// Bug 1 regression: a multi-commit fast-forward `git pull` fires
    /// `post-merge` once with N new commits between morph HEAD and
    /// git HEAD. `sync_to_head` must walk first-parent ancestry back
    /// to the last-mirrored commit and mirror every intermediate one
    /// — not just HEAD — so the morph parent chain mirrors git's.
    #[test]
    fn sync_to_head_mirrors_every_commit_back_to_last_mirrored_ancestor() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        run_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", "v1"]);
        let store: Box<dyn Store> = Box::new(crate::init_repo(dir.path()).unwrap());
        // Mirror v1 first so we have a known last-mirrored anchor.
        let v1_outcome = sync_to_head(store.as_ref(), dir.path(), None).unwrap();
        assert_eq!(v1_outcome.created, 1);
        let v1_morph = v1_outcome.new_commit.expect("v1 mirrored");

        // Five more git commits, none mirrored. This is exactly the
        // shape of an N-commit fast-forward `git pull` from a
        // teammate: morph stays at v1; git advances five steps.
        for msg in &["v2", "v3", "v4", "v5", "v6"] {
            run_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", msg]);
        }

        let outcome = sync_to_head(store.as_ref(), dir.path(), None).unwrap();
        assert!(!outcome.already_synced);
        assert_eq!(
            outcome.created, 5,
            "every git commit between morph HEAD and git HEAD must be mirrored"
        );

        // Walk the morph parent chain from the new HEAD: should be
        // v6 → v5 → v4 → v3 → v2 → v1, with each commit's first
        // parent the immediately-prior version.
        let mut messages: Vec<String> = Vec::new();
        let mut cursor = outcome.new_commit;
        while let Some(h) = cursor {
            let c = match store.get(&h).unwrap() {
                MorphObject::Commit(c) => c,
                _ => panic!("non-commit in chain"),
            };
            messages.push(c.message.trim().to_string());
            cursor = c.parents.first().and_then(|p| Hash::from_hex(p).ok());
        }
        assert_eq!(
            messages,
            vec![
                "v6".to_string(),
                "v5".to_string(),
                "v4".to_string(),
                "v3".to_string(),
                "v2".to_string(),
                "v1".to_string(),
            ],
            "first-parent chain must mirror git's first-parent chain"
        );

        // The v1 mirror's hash must be the same one we recorded
        // earlier — Fix 1 must NOT re-create it.
        let v1_in_chain = {
            let mut h = outcome.new_commit;
            for _ in 0..5 {
                h = match store.get(&h.unwrap()).unwrap() {
                    MorphObject::Commit(c) => {
                        c.parents.first().and_then(|p| Hash::from_hex(p).ok())
                    }
                    _ => panic!(),
                };
            }
            h.unwrap()
        };
        assert_eq!(v1_in_chain, v1_morph, "v1 mirror reused, not re-created");
    }

    /// Bug 1 regression: post-commit hot path (the single-commit case)
    /// must remain a no-walkback when HEAD is unmirrored and the
    /// parent already is. Verifies Fix 1 didn't regress the
    /// happy path performance/semantic for the dominant case.
    #[test]
    fn sync_to_head_single_commit_path_creates_one_commit() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        run_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", "v1"]);
        let store: Box<dyn Store> = Box::new(crate::init_repo(dir.path()).unwrap());
        let v1 = sync_to_head(store.as_ref(), dir.path(), None).unwrap();
        assert_eq!(v1.created, 1);

        run_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", "v2"]);
        let v2 = sync_to_head(store.as_ref(), dir.path(), None).unwrap();
        assert_eq!(
            v2.created, 1,
            "single new commit on top of mirrored HEAD = exactly one new mirror"
        );
        assert!(!v2.already_synced);
    }

    /// Bug 2 regression: when intermediate commits are unmirrored
    /// (the explicit late-adoption / suppressed-hook scenario),
    /// drift_summary's count must equal the number of unmirrored
    /// first-parent ancestors. This pins the original walk semantics.
    #[test]
    fn drift_summary_counts_unmirrored_first_parent_ancestors() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        run_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", "v1"]);
        let store: Box<dyn Store> = Box::new(crate::init_repo(dir.path()).unwrap());
        sync_to_head(store.as_ref(), dir.path(), None).unwrap();

        for msg in &["v2", "v3", "v4", "v5", "v6"] {
            run_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", msg]);
        }
        let drift = drift_summary(store.as_ref(), dir.path()).unwrap();
        assert_eq!(drift.unmirrored_count, 5);
        assert!(drift.last_mirrored_git_sha.is_some());
    }

    /// Bug 2: when git HEAD is itself mirrored AND its full ancestry
    /// is mirrored, drift is 0 — the up-to-date case. Pins the new
    /// walk's behavior on the well-formed state.
    #[test]
    fn drift_summary_zero_when_head_and_ancestors_all_mirrored() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        for msg in &["v1", "v2", "v3"] {
            run_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", msg]);
        }
        let store: Box<dyn Store> = Box::new(crate::init_repo(dir.path()).unwrap());
        // Mirror everything via sync_to_head (Fix 1 walks back).
        let outcome = sync_to_head(store.as_ref(), dir.path(), None).unwrap();
        assert_eq!(outcome.created, 3);

        let drift = drift_summary(store.as_ref(), dir.path()).unwrap();
        assert_eq!(drift.unmirrored_count, 0);
        assert_eq!(
            drift.last_mirrored_git_sha, drift.git_head,
            "last-mirrored == HEAD when everything is mirrored"
        );
    }

    #[test]
    fn install_reference_hooks_writes_stowaway_quartet() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        let _ = std::fs::remove_dir_all(dir.path().join(".git").join("hooks"));
        let report =
            install_reference_hooks(dir.path(), crate::repo::RepoSubmode::Stowaway).unwrap();
        assert_eq!(report.installed.len(), 4);
        assert!(report.already_present.is_empty());
        assert!(report.removed.is_empty());
        for hook in &["post-commit", "post-checkout", "post-rewrite", "post-merge"] {
            let hook_path = dir.path().join(format!(".git/hooks/{}", hook));
            assert!(hook_path.is_file(), "{} missing", hook);
            let content = std::fs::read_to_string(&hook_path).unwrap();
            assert!(
                content.contains(&format!("morph hook {}", hook)),
                "{} hook content unexpected: {}",
                hook,
                content
            );
            assert!(content.contains("MORPH_INTERNAL"));
        }
        // Stowaway never installs pre-merge-commit.
        assert!(!dir.path().join(".git/hooks/pre-merge-commit").exists());
        let report2 =
            install_reference_hooks(dir.path(), crate::repo::RepoSubmode::Stowaway).unwrap();
        assert_eq!(report2.installed.len(), 0);
        assert_eq!(report2.already_present.len(), 4);
        assert!(!report2.changed());
    }

    #[test]
    fn install_reference_hooks_solo_adds_pre_merge_commit() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        let _ = std::fs::remove_dir_all(dir.path().join(".git").join("hooks"));
        let report = install_reference_hooks(dir.path(), crate::repo::RepoSubmode::Solo).unwrap();
        assert_eq!(
            report.installed.len(),
            6,
            "four observers and the two gate hooks"
        );
        assert!(report.removed.is_empty());
        assert!(report.yielded.is_empty());
        let pre_commit = std::fs::read_to_string(dir.path().join(".git/hooks/pre-commit")).unwrap();
        assert!(
            pre_commit.contains("MERGE_HEAD"),
            "inert unless a merge is in progress"
        );
        let pre_merge =
            std::fs::read_to_string(dir.path().join(".git/hooks/pre-merge-commit")).unwrap();
        assert!(pre_merge.contains("morph hook pre-merge-commit"));
        assert!(pre_merge.contains("MORPH_INTERNAL"));
        assert!(pre_merge.contains("MORPH_NO_GATE"));
    }

    #[test]
    fn install_reference_hooks_solo_to_stowaway_removes_pre_merge() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        let _ = std::fs::remove_dir_all(dir.path().join(".git").join("hooks"));
        // Install Solo first so pre-merge-commit exists.
        install_reference_hooks(dir.path(), crate::repo::RepoSubmode::Solo).unwrap();
        assert!(dir.path().join(".git/hooks/pre-merge-commit").exists());
        // Downgrade to Stowaway: pre-merge-commit must be removed.
        let report =
            install_reference_hooks(dir.path(), crate::repo::RepoSubmode::Stowaway).unwrap();
        assert_eq!(
            report.removed,
            vec!["pre-merge-commit".to_string(), "pre-commit".to_string()],
            "Solo→Stowaway should remove both gate hooks"
        );
        assert!(!dir.path().join(".git/hooks/pre-merge-commit").exists());
        assert!(!dir.path().join(".git/hooks/pre-commit").exists());
        assert!(report.changed());
    }

    #[test]
    fn install_post_commit_hook_back_compat_alias() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        let wrote = install_post_commit_hook(dir.path()).unwrap();
        assert!(wrote);
        let again = install_post_commit_hook(dir.path()).unwrap();
        assert!(!again);
    }

    #[test]
    fn install_reference_hooks_tolerates_legacy_post_commit() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        let hooks_dir = dir.path().join(".git/hooks");
        std::fs::create_dir_all(&hooks_dir).unwrap();
        // A pre-PR-4 morph stub (PR2/PR3 era).
        std::fs::write(
            hooks_dir.join("post-commit"),
            "#!/bin/sh\nexec morph reference-sync >/dev/null 2>&1 || true\n",
        )
        .unwrap();
        let report =
            install_reference_hooks(dir.path(), crate::repo::RepoSubmode::Stowaway).unwrap();
        assert!(report.installed.contains(&"post-commit".to_string()));
        let content = std::fs::read_to_string(hooks_dir.join("post-commit")).unwrap();
        assert!(content.contains("morph hook post-commit"));
    }

    #[test]
    fn install_reference_hooks_refuses_to_clobber_foreign_content() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        let hooks_dir = dir.path().join(".git/hooks");
        std::fs::create_dir_all(&hooks_dir).unwrap();
        std::fs::write(hooks_dir.join("post-checkout"), "#!/bin/sh\necho hi\n").unwrap();
        let report = install_reference_hooks(dir.path(), crate::repo::RepoSubmode::Stowaway)
            .expect("preserve the project hook and install the other observers");
        assert_eq!(report.yielded, ["post-checkout"]);
        assert_eq!(report.installed.len(), 3);
        assert_eq!(
            std::fs::read_to_string(hooks_dir.join("post-checkout")).unwrap(),
            "#!/bin/sh\necho hi\n"
        );
    }

    #[test]
    fn handle_post_checkout_advances_morph_branch_to_match_git() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        run_git(
            dir.path(),
            &["commit", "--allow-empty", "-q", "-m", "main 1"],
        );
        let store: Box<dyn Store> = Box::new(crate::init_repo(dir.path()).unwrap());
        sync_to_head(store.as_ref(), dir.path(), None).unwrap();

        run_git(dir.path(), &["checkout", "-q", "-b", "feature"]);
        run_git(
            dir.path(),
            &["commit", "--allow-empty", "-q", "-m", "feature 1"],
        );
        let new_sha = git_head_sha(dir.path()).unwrap().unwrap();
        sync_to_head(store.as_ref(), dir.path(), None).unwrap();

        let outcome = handle_post_checkout(store.as_ref(), dir.path(), "", &new_sha, "1").unwrap();
        match outcome {
            CheckoutOutcome::SwitchedBranch { branch, .. } => assert_eq!(branch, "feature"),
            other => panic!("expected SwitchedBranch, got {:?}", other),
        }
        assert_eq!(
            crate::commit::current_branch(store.as_ref())
                .unwrap()
                .as_deref(),
            Some("feature")
        );
    }

    #[test]
    fn handle_post_checkout_returns_detached_head_outcome() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        run_git(
            dir.path(),
            &["commit", "--allow-empty", "-q", "-m", "first"],
        );
        let store: Box<dyn Store> = Box::new(crate::init_repo(dir.path()).unwrap());
        sync_to_head(store.as_ref(), dir.path(), None).unwrap();
        let head = git_head_sha(dir.path()).unwrap().unwrap();
        run_git(dir.path(), &["checkout", "-q", "--detach", "HEAD"]);
        let outcome = handle_post_checkout(store.as_ref(), dir.path(), "", &head, "1").unwrap();
        assert_eq!(outcome, CheckoutOutcome::DetachedHead);
    }

    #[test]
    fn handle_post_checkout_skips_file_checkouts() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        run_git(
            dir.path(),
            &["commit", "--allow-empty", "-q", "-m", "first"],
        );
        let store: Box<dyn Store> = Box::new(crate::init_repo(dir.path()).unwrap());
        let outcome = handle_post_checkout(store.as_ref(), dir.path(), "", "", "0").unwrap();
        assert_eq!(outcome, CheckoutOutcome::FileCheckout);
    }

    #[test]
    fn handle_post_rewrite_amend_annotates_old_commit() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        run_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", "v1"]);
        let store: Box<dyn Store> = Box::new(crate::init_repo(dir.path()).unwrap());
        sync_to_head(store.as_ref(), dir.path(), None).unwrap();
        let old_git = git_head_sha(dir.path()).unwrap().unwrap();
        let old_morph = crate::commit::resolve_head(store.as_ref())
            .unwrap()
            .unwrap();
        run_git(
            dir.path(),
            &[
                "commit",
                "--amend",
                "-q",
                "--allow-empty",
                "-m",
                "v1 (amended)",
            ],
        );
        let new_git = git_head_sha(dir.path()).unwrap().unwrap();
        let stdin = format!("{} {}\n", old_git, new_git);
        let outcome =
            handle_post_rewrite(store.as_ref(), dir.path(), "amend", &stdin, None).unwrap();
        assert_eq!(outcome.command, "amend");
        assert_eq!(outcome.rewrites.len(), 1);
        assert_eq!(outcome.annotated, 1);
        let anns = crate::annotate::list_annotations(store.as_ref(), &old_morph, None).unwrap();
        assert!(
            anns.iter().any(|(_, a)| a.kind == "rewritten"),
            "expected a `rewritten` annotation on the old morph commit, got {:?}",
            anns
        );
    }

    #[test]
    fn handle_post_rewrite_skips_when_old_morph_unknown() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        run_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", "v1"]);
        let store: Box<dyn Store> = Box::new(crate::init_repo(dir.path()).unwrap());
        // Don't sync first — old SHA has no morph mirror, so the
        // post-rewrite handler must not panic.
        let stdin = format!(
            "{} {}\n",
            "a".repeat(40),
            git_head_sha(dir.path()).unwrap().unwrap()
        );
        let outcome =
            handle_post_rewrite(store.as_ref(), dir.path(), "rebase", &stdin, None).unwrap();
        assert_eq!(outcome.annotated, 0);
        // No mapping for the old SHA, but the new commit was still
        // synced (the rewrite advances the mirror forward even if
        // we can't annotate).
        assert!(outcome.rewrites.is_empty());
    }

    #[test]
    fn pending_certifications_stops_at_non_git_hook_parent() {
        let (dir, store) = setup_repo();
        // First commit is morph-authored (no git-hook origin) — should
        // terminate the walk.
        let suite = crate::objects::EvalSuite {
            cases: vec![],
            metrics: vec![],
        };
        let suite_hash = store.put(&MorphObject::EvalSuite(suite)).unwrap();
        let pipe = crate::identity::identity_pipeline();
        let pipe_hash = store.put(&pipe).unwrap();
        let cli_commit = MorphObject::Commit(Commit {
            tree: None,
            pipeline: pipe_hash.to_string(),
            parents: vec![],
            message: "morph cli".into(),
            timestamp: "2026-01-01T00:00:00Z".into(),
            author: "test".into(),
            contributors: None,
            eval_contract: EvalContract {
                evidence: None,
                suite: suite_hash.to_string(),
                observed_metrics: BTreeMap::new(),
            },
            env_constraints: None,
            evidence_refs: None,
            morph_version: None,
            morph_instance: None,
            morph_origin: None,
            git_origin_sha: None,
            human_edits: None,
        });
        let cli_hash = store.put(&cli_commit).unwrap();
        let hook_commit = MorphObject::Commit(Commit {
            tree: None,
            pipeline: pipe_hash.to_string(),
            parents: vec![cli_hash.to_string()],
            message: "git mirror".into(),
            timestamp: "2026-01-02T00:00:00Z".into(),
            author: "test".into(),
            contributors: None,
            eval_contract: EvalContract {
                evidence: None,
                suite: suite_hash.to_string(),
                observed_metrics: BTreeMap::new(),
            },
            env_constraints: None,
            evidence_refs: None,
            morph_version: None,
            morph_instance: None,
            morph_origin: Some("git-hook".into()),
            git_origin_sha: Some("a".repeat(40)),
            human_edits: None,
        });
        let hook_hash = store.put(&hook_commit).unwrap();
        let pending = pending_certifications(store.as_ref(), &hook_hash).unwrap();
        assert_eq!(pending, vec![hook_hash]);
        let _ = dir;
    }
}
