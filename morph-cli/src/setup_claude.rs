//! `morph setup claude-code`: record every Claude Code session.
//!
//! Setup writes four hook entries into one Claude Code settings file.
//! Each runs `morph capture claude-code`, which reads the session
//! transcript Claude Code already keeps. Nothing else is installed: no
//! scripts, no MCP server, no instructions the agent has to follow.
//!
//! The default scope is `local` (`.claude/settings.local.json`), which
//! Morph also adds to `.git/info/exclude`. A teammate who does not use
//! Morph sees no change. The hook command guards on `morph` being on
//! `PATH`, so a shared (`project`) install does not error for them
//! either.

use crate::cli::ClaudeScope;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

/// The command every capture hook runs. It must stay quiet and exit 0
/// when `morph` is missing: a hook that fails is shown to the user on
/// every turn.
pub const CAPTURE_COMMAND: &str =
    "command -v morph >/dev/null 2>&1 && morph capture claude-code || true";

/// Substring that identifies a hook entry as Morph's capture hook.
const CAPTURE_MARKER: &str = "morph capture claude-code";

/// Hook scripts that releases before v0.49 installed in `.claude/hooks/`.
const LEGACY_SCRIPTS: &[&str] = &["morph-record-prompt.sh", "morph-record-stop.sh"];

/// Seconds Claude Code allows the `SessionEnd` hook. Its default budget
/// (1.5 s) is too tight for a cold start on a large transcript.
const SESSION_END_TIMEOUT_SECS: u64 = 10;

struct HookSpec {
    event: &'static str,
    /// Run in the background so the user never waits on capture.
    background: bool,
    timeout_secs: Option<u64>,
}

/// Lifecycle events that trigger a capture.
///
/// - `SessionStart` registers the transcript, so a commit made during
///   the first turn can find it.
/// - `Stop` and `SubagentStop` record a finished turn.
/// - `SessionEnd` records what an interrupted turn left behind (`Stop`
///   does not fire on a user interrupt). It runs in the foreground:
///   the process is exiting and a background hook could be cut off.
const CAPTURE_HOOKS: &[HookSpec] = &[
    HookSpec {
        event: "SessionStart",
        background: false,
        timeout_secs: None,
    },
    HookSpec {
        event: "Stop",
        background: true,
        timeout_secs: None,
    },
    HookSpec {
        event: "SubagentStop",
        background: true,
        timeout_secs: None,
    },
    HookSpec {
        event: "SessionEnd",
        background: false,
        timeout_secs: Some(SESSION_END_TIMEOUT_SECS),
    },
];

impl HookSpec {
    fn entry(&self) -> Value {
        let mut hook = Map::new();
        hook.insert("type".into(), "command".into());
        hook.insert("command".into(), CAPTURE_COMMAND.into());
        if self.background {
            hook.insert("async".into(), true.into());
        }
        if let Some(secs) = self.timeout_secs {
            hook.insert("timeout".into(), secs.into());
        }
        json!({ "hooks": [hook] })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Report {
    /// The settings file that now holds the capture hooks.
    pub settings_path: PathBuf,
    /// Events the hooks are registered for.
    pub events: Vec<&'static str>,
    /// Pre-v0.49 artifacts that were removed (paths and settings keys).
    pub legacy_removed: Vec<String>,
    /// True when `.claude/settings.local.json` was newly excluded from git.
    pub git_excluded: bool,
    /// True when `.mcp.json` was written.
    pub mcp_registered: bool,
}

pub struct Options<'a> {
    pub scope: ClaudeScope,
    /// Also register `morph-mcp` in the project's `.mcp.json`.
    pub mcp: bool,
    /// Claude Code's user config directory (`~/.claude`). Needed for
    /// `ClaudeScope::User` only; injected so tests never touch a home.
    pub user_config_dir: Option<&'a Path>,
}

/// Claude Code's user config directory: `$CLAUDE_CONFIG_DIR`, else
/// `~/.claude`.
pub fn user_config_dir() -> Option<PathBuf> {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".claude")))
}

/// Install the capture hooks. Idempotent: a re-run leaves exactly one
/// Morph entry per event and keeps every other setting as it was.
///
/// `local` and `project` scopes require `project_root/.morph`. `user`
/// scope does not: it applies to every project, and capture does
/// nothing where no `.morph/` exists.
pub fn setup(project_root: &Path, opts: &Options<'_>) -> anyhow::Result<Report> {
    let in_project = opts.scope != ClaudeScope::User;
    if (in_project || opts.mcp) && !project_root.join(".morph").is_dir() {
        anyhow::bail!(
            ".morph directory not found in {}. Run `morph init` first.",
            project_root.display()
        );
    }

    let claude_dir = project_root.join(".claude");
    let settings_path = match opts.scope {
        ClaudeScope::Local => claude_dir.join("settings.local.json"),
        ClaudeScope::Project => claude_dir.join("settings.json"),
        ClaudeScope::User => opts
            .user_config_dir
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "cannot locate Claude Code's user settings: set HOME or CLAUDE_CONFIG_DIR"
                )
            })?
            .join("settings.json"),
    };

    let mut legacy_removed = Vec::new();
    if in_project {
        legacy_removed = remove_legacy(&claude_dir)?;
    }

    if let Some(dir) = settings_path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    edit_json(&settings_path, |root| {
        let hooks = object_entry(root, "hooks")?;
        for spec in CAPTURE_HOOKS {
            let groups = array_entry(hooks, spec.event)?;
            prune_hooks(groups, is_capture_hook);
            groups.push(spec.entry());
        }
        Ok(())
    })?;

    let git_excluded = opts.scope == ClaudeScope::Local
        && morph_core::is_git_working_tree(project_root)
        && exclude_from_git(project_root, ".claude/settings.local.json")?;

    let mcp_registered = opts.mcp;
    if opts.mcp {
        // No workspace path in the entry: `.mcp.json` is shared, and
        // Claude Code starts the server in the project directory.
        edit_json(&project_root.join(".mcp.json"), |root| {
            object_entry(root, "mcpServers")?.insert(
                "morph".into(),
                json!({ "command": "morph-mcp", "args": [] }),
            );
            Ok(())
        })?;
    }

    Ok(Report {
        settings_path,
        events: CAPTURE_HOOKS.iter().map(|s| s.event).collect(),
        legacy_removed,
        git_excluded,
        mcp_registered,
    })
}

fn is_capture_hook(command: &str) -> bool {
    command.contains(CAPTURE_MARKER)
}

fn is_legacy_hook(command: &str) -> bool {
    LEGACY_SCRIPTS
        .iter()
        .any(|script| command.ends_with(script))
}

/// Remove what pre-v0.49 `morph setup claude-code` left behind: the two
/// hook scripts, their settings entries, and an `mcpServers.morph` key
/// in `settings.json` (Claude Code reads MCP servers from `.mcp.json`,
/// never from settings, so that key did nothing).
fn remove_legacy(claude_dir: &Path) -> anyhow::Result<Vec<String>> {
    let mut removed = Vec::new();

    for name in ["settings.json", "settings.local.json"] {
        let path = claude_dir.join(name);
        if !path.exists() {
            continue;
        }
        let mut dropped: Vec<String> = Vec::new();
        edit_json(&path, |root| {
            if let Some(Value::Object(hooks)) = root.get_mut("hooks") {
                let events: Vec<String> = hooks.keys().cloned().collect();
                for event in events {
                    let Some(Value::Array(groups)) = hooks.get_mut(&event) else {
                        continue;
                    };
                    if !prune_hooks(groups, is_legacy_hook) {
                        continue;
                    }
                    let now_empty = groups.is_empty();
                    dropped.push(format!(".claude/{name}: hooks.{event}"));
                    if now_empty {
                        hooks.remove(&event);
                    }
                }
            }
            if let Some(Value::Object(servers)) = root.get_mut("mcpServers") {
                // 0.48.2 and later wrote an absolute path to the binary.
                let ours = servers
                    .get("morph")
                    .and_then(|s| s.get("command"))
                    .and_then(|c| c.as_str())
                    .and_then(|c| Path::new(c).file_stem())
                    .is_some_and(|stem| stem == "morph-mcp");
                if ours {
                    servers.remove("morph");
                    dropped.push(format!(".claude/{name}: mcpServers.morph"));
                    if servers.is_empty() {
                        root.remove("mcpServers");
                    }
                }
            }
            Ok(())
        })?;
        removed.extend(dropped);
    }

    let hooks_dir = claude_dir.join("hooks");
    for script in LEGACY_SCRIPTS {
        let path = hooks_dir.join(script);
        if path.is_file() {
            std::fs::remove_file(&path)?;
            removed.push(format!(".claude/hooks/{script}"));
        }
    }
    // Succeeds only when the directory is empty, which is the intent.
    let _ = std::fs::remove_dir(&hooks_dir);

    Ok(removed)
}

/// Drop every hook whose command `is_ours` matches, then every matcher
/// group left with no hooks. Returns true when something was dropped.
/// Groups that mix a Morph hook with the user's own keep the user's.
fn prune_hooks(groups: &mut Vec<Value>, is_ours: fn(&str) -> bool) -> bool {
    let mut changed = false;
    groups.retain_mut(|group| {
        let Some(hooks) = group.get_mut("hooks").and_then(Value::as_array_mut) else {
            return true;
        };
        let before = hooks.len();
        hooks.retain(|hook| {
            !hook
                .get("command")
                .and_then(Value::as_str)
                .is_some_and(is_ours)
        });
        changed |= hooks.len() != before;
        !hooks.is_empty()
    });
    changed
}

fn object_entry<'a>(
    parent: &'a mut Map<String, Value>,
    key: &str,
) -> anyhow::Result<&'a mut Map<String, Value>> {
    parent
        .entry(key)
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("`{key}` is not a JSON object"))
}

fn array_entry<'a>(
    parent: &'a mut Map<String, Value>,
    key: &str,
) -> anyhow::Result<&'a mut Vec<Value>> {
    parent
        .entry(key)
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or_else(|| anyhow::anyhow!("`{key}` is not a JSON array"))
}

/// Apply `mutate` to the JSON object in `path` (an absent file is an
/// empty object) and write it back only when it changed, so a file the
/// user formatted by hand is not rewritten for nothing.
fn edit_json<F>(path: &Path, mutate: F) -> anyhow::Result<()>
where
    F: FnOnce(&mut Map<String, Value>) -> anyhow::Result<()>,
{
    let original: Value = match std::fs::read_to_string(path) {
        Ok(text) if !text.trim().is_empty() => serde_json::from_str(&text)
            .map_err(|e| anyhow::anyhow!("{} is not valid JSON: {e}", path.display()))?,
        Ok(_) => json!({}),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(e) => return Err(e.into()),
    };
    let mut doc = original.clone();
    let root = doc
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("{} root is not a JSON object", path.display()))?;
    mutate(root)?;
    if doc != original || !path.exists() {
        std::fs::write(path, format!("{}\n", serde_json::to_string_pretty(&doc)?))?;
    }
    Ok(())
}

/// Add `pattern` to `.git/info/exclude`. Returns true when it was added.
fn exclude_from_git(project_root: &Path, pattern: &str) -> anyhow::Result<bool> {
    let info_dir = project_root.join(".git").join("info");
    // A worktree's `.git` is a file; its excludes live in the main
    // checkout, which this function does not edit.
    if !project_root.join(".git").is_dir() {
        return Ok(false);
    }
    std::fs::create_dir_all(&info_dir)?;
    let path = info_dir.join("exclude");
    let mut content = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    if content.lines().any(|line| line.trim() == pattern) {
        return Ok(false);
    }
    if !content.is_empty() && !content.ends_with('\n') {
        content.push('\n');
    }
    content.push_str(pattern);
    content.push('\n');
    std::fs::write(&path, content)?;
    Ok(true)
}

/// True when this project already uses Claude Code: it has a `.claude/`
/// directory or a `CLAUDE.md`.
///
/// Project files only, on purpose. Looking for a `claude` binary or an
/// environment variable would make `morph init` behave differently from
/// one machine to the next for the same repository.
pub fn detected(project_root: &Path) -> bool {
    project_root.join(".claude").is_dir() || project_root.join("CLAUDE.md").is_file()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn repo() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join(".morph")).unwrap();
        fs::create_dir_all(tmp.path().join(".git")).unwrap();
        tmp
    }

    fn local() -> Options<'static> {
        Options {
            scope: ClaudeScope::Local,
            mcp: false,
            user_config_dir: None,
        }
    }

    fn read(path: &Path) -> Value {
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    }

    fn commands(settings: &Value, event: &str) -> Vec<String> {
        settings["hooks"][event]
            .as_array()
            .map(|groups| {
                groups
                    .iter()
                    .flat_map(|g| g["hooks"].as_array().cloned().unwrap_or_default())
                    .filter_map(|h| h["command"].as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn requires_morph_init() {
        let tmp = tempfile::tempdir().unwrap();

        let err = setup(tmp.path(), &local()).unwrap_err();

        assert!(err.to_string().contains("morph init"), "{err}");
        assert!(!tmp.path().join(".claude").exists());
    }

    #[test]
    fn local_scope_installs_one_capture_hook_per_event_and_hides_the_file() {
        let tmp = repo();

        let report = setup(tmp.path(), &local()).unwrap();

        let path = tmp.path().join(".claude/settings.local.json");
        assert_eq!(report.settings_path, path);
        assert_eq!(
            report.events,
            ["SessionStart", "Stop", "SubagentStop", "SessionEnd"]
        );
        let settings = read(&path);
        for event in &report.events {
            assert_eq!(commands(&settings, event), [CAPTURE_COMMAND], "{event}");
        }
        assert_eq!(settings["hooks"]["Stop"][0]["hooks"][0]["async"], true);
        assert_eq!(
            settings["hooks"]["SessionEnd"][0]["hooks"][0]["timeout"],
            SESSION_END_TIMEOUT_SECS
        );
        assert!(settings["hooks"]["SessionEnd"][0]["hooks"][0]
            .get("async")
            .is_none());
        assert!(report.git_excluded);
        let exclude = fs::read_to_string(tmp.path().join(".git/info/exclude")).unwrap();
        assert!(exclude.lines().any(|l| l == ".claude/settings.local.json"));
        // Nothing shared is created.
        assert!(!tmp.path().join(".claude/settings.json").exists());
        assert!(!tmp.path().join(".claude/hooks").exists());
        assert!(!tmp.path().join(".mcp.json").exists());
    }

    #[test]
    fn rerun_is_stable_and_does_not_duplicate() {
        let tmp = repo();
        setup(tmp.path(), &local()).unwrap();
        let path = tmp.path().join(".claude/settings.local.json");
        let first = fs::read_to_string(&path).unwrap();

        let report = setup(tmp.path(), &local()).unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), first);
        assert!(!report.git_excluded, "already excluded");
        assert_eq!(commands(&read(&path), "Stop").len(), 1);
    }

    #[test]
    fn keeps_the_users_settings_and_hooks() {
        let tmp = repo();
        let path = tmp.path().join(".claude/settings.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{
              "model": "opus",
              "hooks": {
                "Stop": [{"hooks": [{"type": "command", "command": "my-notify.sh"}]}],
                "PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "guard.sh"}]}]
              }
            }"#,
        )
        .unwrap();

        setup(
            tmp.path(),
            &Options {
                scope: ClaudeScope::Project,
                ..local()
            },
        )
        .unwrap();

        let settings = read(&path);
        assert_eq!(settings["model"], "opus");
        assert_eq!(
            commands(&settings, "Stop"),
            ["my-notify.sh", CAPTURE_COMMAND]
        );
        assert_eq!(commands(&settings, "PreToolUse"), ["guard.sh"]);
        assert!(!tmp.path().join(".git/info/exclude").exists());
    }

    #[test]
    fn removes_what_older_releases_installed() {
        let tmp = repo();
        let claude = tmp.path().join(".claude");
        fs::create_dir_all(claude.join("hooks")).unwrap();
        fs::write(claude.join("hooks/morph-record-prompt.sh"), "#!/bin/sh\n").unwrap();
        fs::write(claude.join("hooks/morph-record-stop.sh"), "#!/bin/sh\n").unwrap();
        fs::write(claude.join("hooks/mine.sh"), "#!/bin/sh\n").unwrap();
        fs::write(
            claude.join("settings.json"),
            r#"{
              "mcpServers": {
                "morph": {"command": "/opt/homebrew/bin/morph-mcp", "args": [], "env": {"MORPH_WORKSPACE": "/x"}},
                "other": {"command": "other-mcp"}
              },
              "hooks": {
                "UserPromptSubmit": [
                  {"hooks": [{"type": "command", "command": ".claude/hooks/morph-record-prompt.sh"}]}
                ],
                "Stop": [
                  {"hooks": [
                    {"type": "command", "command": ".claude/hooks/morph-record-stop.sh"},
                    {"type": "command", "command": ".claude/hooks/mine.sh"}
                  ]}
                ]
              }
            }"#,
        )
        .unwrap();

        let report = setup(tmp.path(), &local()).unwrap();

        let shared = read(&claude.join("settings.json"));
        assert!(shared["hooks"].get("UserPromptSubmit").is_none());
        assert_eq!(commands(&shared, "Stop"), [".claude/hooks/mine.sh"]);
        assert!(shared["mcpServers"].get("morph").is_none());
        assert!(shared["mcpServers"]["other"].is_object());
        assert!(!claude.join("hooks/morph-record-prompt.sh").exists());
        assert!(!claude.join("hooks/morph-record-stop.sh").exists());
        assert!(
            claude.join("hooks/mine.sh").exists(),
            "the user's script stays"
        );
        assert_eq!(
            report.legacy_removed.len(),
            5,
            "{:?}",
            report.legacy_removed
        );
        // The new hooks live in the local file only.
        assert_eq!(
            commands(&read(&claude.join("settings.local.json")), "Stop"),
            [CAPTURE_COMMAND]
        );
    }

    #[test]
    fn user_scope_writes_the_user_file_and_needs_no_repo() {
        let project = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        fs::write(home.path().join("settings.json"), r#"{"theme": "dark"}"#).unwrap();

        let report = setup(
            project.path(),
            &Options {
                scope: ClaudeScope::User,
                mcp: false,
                user_config_dir: Some(home.path()),
            },
        )
        .unwrap();

        let settings = read(&home.path().join("settings.json"));
        assert_eq!(settings["theme"], "dark");
        assert_eq!(commands(&settings, "Stop"), [CAPTURE_COMMAND]);
        assert!(!report.git_excluded);
        assert!(!project.path().join(".claude").exists());
    }

    #[test]
    fn mcp_option_registers_the_server_without_a_machine_path() {
        let tmp = repo();
        fs::write(
            tmp.path().join(".mcp.json"),
            r#"{"mcpServers": {"other": {"command": "x"}}}"#,
        )
        .unwrap();

        let report = setup(
            tmp.path(),
            &Options {
                mcp: true,
                ..local()
            },
        )
        .unwrap();

        assert!(report.mcp_registered);
        let mcp = read(&tmp.path().join(".mcp.json"));
        assert_eq!(mcp["mcpServers"]["morph"]["command"], "morph-mcp");
        assert!(mcp["mcpServers"]["morph"].get("env").is_none());
        assert!(mcp["mcpServers"]["other"].is_object());
    }

    #[test]
    fn rejects_a_settings_file_that_is_not_json_and_leaves_it_alone() {
        let tmp = repo();
        let path = tmp.path().join(".claude/settings.local.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "{ not json").unwrap();

        let err = setup(tmp.path(), &local()).unwrap_err();

        assert!(err.to_string().contains("not valid JSON"), "{err}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "{ not json");
    }

    #[test]
    fn the_capture_command_is_recognised_as_ours_and_legacy_is_not() {
        assert!(is_capture_hook(CAPTURE_COMMAND));
        assert!(!is_capture_hook(".claude/hooks/morph-record-stop.sh"));
        assert!(is_legacy_hook(
            "\"$CLAUDE_PROJECT_DIR\"/.claude/hooks/morph-record-stop.sh"
        ));
        assert!(!is_legacy_hook("my-notify.sh"));
    }

    #[test]
    fn detects_claude_code_from_project_files() {
        let with_dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(with_dir.path().join(".claude")).unwrap();
        let with_md = tempfile::tempdir().unwrap();
        fs::write(with_md.path().join("CLAUDE.md"), "# x").unwrap();

        let bare = tempfile::tempdir().unwrap();

        assert!(detected(with_dir.path()));
        assert!(detected(with_md.path()));
        assert!(!detected(bare.path()));
    }
}
