//! Git's index is distinct from the Morph staging index. Ask Git once for
//! both sides of each path and reuse the same representation when checking
//! whether previously recorded test results describe the current checkout.
use crate::MorphError;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::path::Path;

#[derive(Debug, Serialize)]
pub struct Change {
    pub path: String,
    pub status: &'static str,
    // Git permits arbitrary path bytes on Unix. Retain these if a client
    // cannot reconstruct the name from the UTF-8 display value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path_bytes: Option<Vec<u8>>,
}

impl Change {
    fn new(path: &[u8], code: u8) -> Self {
        let status = match code {
            b'A' => "added",
            b'D' => "deleted",
            b'T' => "typechange",
            b'?' => "untracked",
            b'U' => "unmerged",
            _ => "modified",
        };
        let display = String::from_utf8_lossy(path);
        Self {
            status,
            path_bytes: matches!(display, std::borrow::Cow::Owned(_)).then(|| path.to_vec()),
            path: display.into_owned(),
        }
    }

    pub(crate) fn file_path(&self) -> &Path {
        #[cfg(unix)]
        if let Some(bytes) = &self.path_bytes {
            use std::os::unix::ffi::OsStrExt;
            return Path::new(std::ffi::OsStr::from_bytes(bytes));
        }
        Path::new(&self.path)
    }
}

#[derive(Debug, Default, Serialize)]
pub struct GitStatus {
    pub head: Option<String>,
    pub branch: Option<String>,
    pub staged: Vec<Change>,
    pub unstaged: Vec<Change>,
    pub untracked: Vec<Change>,
    pub unmerged: Vec<Change>,
    pub clean: bool,
    #[serde(skip)]
    pub(crate) digest: [u8; 32],
}

impl GitStatus {
    /// Keep staged and conflicted paths visible. Only the uncommitted
    /// working changes in a human summary use Morph's ignore rules.
    pub fn hide_ignored_changes(&mut self, root: &Path) -> usize {
        let matcher = crate::morphignore::load_ignore_rules(root);
        let visible = |change: &Change| {
            !crate::morphignore::is_rel_path_ignored(matcher.as_ref(), &change.path, false)
        };
        let total = self.unstaged.len() + self.untracked.len();
        self.unstaged.retain(visible);
        self.untracked.retain(visible);
        total - self.unstaged.len() - self.untracked.len()
    }
}

pub fn git_status(root: &Path) -> Result<Option<GitStatus>, MorphError> {
    if !super::is_git_working_tree(root) {
        return Ok(None);
    }
    let output = std::process::Command::new("git")
        .current_dir(root)
        .args([
            "--no-optional-locks",
            "status",
            "--porcelain=v2",
            "--branch",
            "--no-ahead-behind",
            "--no-renames",
            "--untracked-files=all",
            "-z",
            "--",
            ".",
            super::commit::EXCLUDE_STORE,
        ])
        .output()?;
    if !output.status.success() {
        return Err(MorphError::Other(format!(
            "git status failed. {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    parse(&output.stdout).map(Some)
}

fn parse(bytes: &[u8]) -> Result<GitStatus, MorphError> {
    let mut state = GitStatus {
        digest: Sha256::digest(bytes).into(),
        clean: true,
        ..Default::default()
    };
    for line in bytes.split(|b| *b == 0).filter(|l| !l.is_empty()) {
        if let Some(oid) = line.strip_prefix(b"# branch.oid ") {
            if oid != b"(initial)" {
                state.head = Some(String::from_utf8_lossy(oid).into_owned());
            }
        } else if let Some(name) = line.strip_prefix(b"# branch.head ") {
            if name != b"(detached)" {
                state.branch = Some(String::from_utf8_lossy(name).into_owned());
            }
        }
        if line[0] == b'#' {
            continue;
        }
        state.clean = false;
        let invalid = || MorphError::Other("invalid git status record".into());
        let path = |n| {
            line.splitn(n + 1, |b| *b == b' ')
                .nth(n)
                .filter(|s| !s.is_empty())
                .ok_or_else(invalid)
        };
        match line[0] {
            // 1 XY sub mH mI mW hH hI path. X is the index, Y the worktree.
            b'1' => {
                let name = path(8)?;
                if line[2] != b'.' {
                    state.staged.push(Change::new(name, line[2]));
                }
                if line[3] != b'.' {
                    state.unstaged.push(Change::new(name, line[3]));
                }
            }
            b'?' => state.untracked.push(Change::new(path(1)?, b'?')),
            b'u' => state.unmerged.push(Change::new(path(10)?, b'U')),
            _ => return Err(invalid()),
        }
    }
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn paths_can_be_non_utf8_contain_newlines_or_start_with_spaces() {
        let state = parse(b"# branch.head (detached)\0?  leading\n\xff\0").unwrap();
        assert_eq!(state.branch, None);
        let file = &state.untracked[0];
        assert_eq!(file.path_bytes.as_deref(), Some(&b" leading\n\xff"[..]));
        #[cfg(unix)]
        assert_eq!(
            file.file_path().as_os_str().as_encoded_bytes(),
            b" leading\n\xff"
        );
    }
}
