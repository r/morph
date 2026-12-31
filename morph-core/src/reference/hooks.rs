//! Report hook coverage as seen by Git. Only install into the private,
//! shared hooks directory. Leave project-managed scripts and links alone.
use super::{common_git_dir, is_git_working_tree, reference_mode_hooks, HookInstallReport};
use crate::{MorphError, RepoSubmode};
use serde::Serialize;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::Path;

#[derive(Default, Serialize)]
pub struct Coverage {
    /// A directory selected by core.hooksPath or a linked hook directory.
    pub custom_path: bool,
    /// Only recognized executable stubs count as installed. A managed hook
    /// may already dispatch to Morph. We do not try to interpret its code.
    pub installed: Vec<String>,
    pub managed: Vec<String>,
    pub missing: Vec<String>,
    pub outdated: Vec<String>,
}

impl Coverage {
    pub fn validate_install(&self) -> Result<(), MorphError> {
        if self.managed.iter().any(|n| n == "pre-merge-commit") {
            let reason = if self.custom_path {
                "core.hooksPath or a linked hooks directory is in use"
            } else {
                "an existing pre-merge-commit hook is managed by the project"
            };
            return Err(MorphError::Other(format!(
                "cannot install the Solo pre-merge-commit gate. {reason}. Use the default mode and morph merge for checked merges"
            )));
        }
        Ok(())
    }
}

#[derive(PartialEq)]
enum State {
    Installed,
    Managed,
    Missing,
    Outdated,
}

fn state(path: &Path, name: &str, canonical: &str) -> Result<State, MorphError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(State::Missing),
        Err(e) => return Err(e.into()),
    };
    if !metadata.is_file() || metadata.len() > canonical.len() as u64 {
        return Ok(State::Managed);
    }
    let bytes = fs::read(path)?;
    if bytes == canonical.as_bytes() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o100 == 0 {
                return Ok(State::Outdated);
            }
        }
        return Ok(State::Installed);
    }
    // Upgrade only exact known scripts. A project hook may call Morph
    // alongside its own commands or merely mention a command in a comment.
    let prior = canonical.replace("[ -f .morph/config.json ] || exit 0\n", "");
    if bytes == prior.as_bytes()
        || (name == "post-commit"
            && bytes == b"#!/bin/sh\nexec morph reference-sync >/dev/null 2>&1 || true\n")
    {
        return Ok(State::Outdated);
    }
    Ok(State::Managed)
}

pub fn coverage(root: &Path, mode: RepoSubmode) -> Result<Coverage, MorphError> {
    if !is_git_working_tree(root) {
        return Err(MorphError::Other(
            "not a git working tree (.git missing)".into(),
        ));
    }
    let private = common_git_dir(root)?.join("hooks");
    let active = super::git_path(root, &["--git-path", "hooks"])?;
    let custom_path = private.is_symlink()
        || (active != private
            && !matches!((active.canonicalize(), private.canonicalize()), (Ok(a), Ok(b)) if a == b));
    let mut report = Coverage {
        custom_path,
        ..Default::default()
    };
    for &(name, script) in reference_mode_hooks(mode) {
        if custom_path {
            report.managed.push(name.into());
            continue;
        }
        let list = match state(&private.join(name), name, script)? {
            State::Installed => &mut report.installed,
            State::Managed => &mut report.managed,
            State::Missing => &mut report.missing,
            State::Outdated => &mut report.outdated,
        };
        list.push(name.into());
    }
    Ok(report)
}

/// Install missing hooks, update stock scripts and repair executable bits.
/// An optional pre-commit hook can be managed by a project even in Solo
/// mode. The actual pre-merge-commit gate must be installable in that mode.
pub fn install_reference_hooks(
    root: &Path,
    mode: RepoSubmode,
) -> Result<HookInstallReport, MorphError> {
    let coverage = coverage(root, mode)?;
    coverage.validate_install()?;
    let mut report = HookInstallReport {
        already_present: coverage.installed,
        custom_path: coverage.custom_path,
        yielded: coverage.managed,
        ..Default::default()
    };
    if report.custom_path {
        return Ok(report);
    }
    let git = common_git_dir(root)?;
    let dir = git.join("hooks");
    fs::create_dir_all(&dir)?;
    for &(name, script) in reference_mode_hooks(mode) {
        let path = dir.join(name);
        let missing = coverage.missing.iter().any(|n| n == name);
        if !missing && !coverage.outdated.iter().any(|n| n == name) {
            continue;
        }
        let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
        tmp.write_all(script.as_bytes())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tmp.as_file()
                .set_permissions(fs::Permissions::from_mode(0o755))?;
        }
        if missing {
            tmp.persist_noclobber(&path).map_err(|e| e.error)?;
        } else if state(&path, name, script)? == State::Outdated {
            tmp.persist(&path).map_err(|e| e.error)?;
        } else {
            return Err(MorphError::Other(format!(
                "hook changed during installation: {name}"
            )));
        }
        report.installed.push(name.into());
    }

    // Other linked checkouts may still use Solo. The shared scripts
    // check each worktree's settings before attempting to gate a merge.
    if mode == RepoSubmode::Stowaway && !git.join("worktrees").is_dir() {
        for &(name, script) in reference_mode_hooks(RepoSubmode::Solo) {
            if !matches!(name, "pre-merge-commit" | "pre-commit") {
                continue;
            }
            let path = dir.join(name);
            if matches!(
                state(&path, name, script)?,
                State::Installed | State::Outdated
            ) {
                fs::remove_file(path)?;
                report.removed.push(name.into());
            }
        }
    }
    Ok(report)
}
