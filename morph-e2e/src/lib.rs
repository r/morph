//! E2E test harness for morph.
//!
//! All tests are written in Gherkin (`.feature` files) and run via Cucumber.
//! Run with: `cargo test -p morph-e2e --test cucumber`

use std::path::{Path, PathBuf};

/// Environment variable that pins the `morph` binary the scenarios drive.
/// Set it to test an installed build instead of the workspace build.
pub const MORPH_BIN_ENV: &str = "MORPH_BIN";

/// Locate the workspace's `morph` binary for the e2e scenarios.
///
/// `CARGO_BIN_EXE_morph` is only set for the crate that builds the binary
/// (`morph-cli`), and `assert_cmd::Command::cargo_bin` guesses the path from
/// the test executable's directory, which newer cargo build-dir layouts
/// break. So the lookup is explicit: `$MORPH_BIN` first, then the nearest
/// ancestor of the running test executable that holds a `morph` binary
/// (`target/<profile>/morph`).
pub fn morph_bin() -> PathBuf {
    if let Some(path) = std::env::var_os(MORPH_BIN_ENV) {
        return PathBuf::from(path);
    }
    let exe = std::env::current_exe().expect("current test executable path");
    find_bin_in_ancestors(&exe, bin_file_name()).unwrap_or_else(|| {
        panic!(
            "morph binary not found above {}; run `cargo build -p morph-cli` \
             (a workspace-wide `cargo test` builds it) or set {}",
            exe.display(),
            MORPH_BIN_ENV
        )
    })
}

fn bin_file_name() -> &'static str {
    if cfg!(windows) {
        "morph.exe"
    } else {
        "morph"
    }
}

/// First `<ancestor>/<name>` that is a regular file, walking up from `start`.
fn find_bin_in_ancestors(start: &Path, name: &str) -> Option<PathBuf> {
    start
        .ancestors()
        .skip(1)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_binary_in_a_distant_ancestor() {
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("debug");
        let nested = profile.join("build").join("morph-e2e").join("out");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(profile.join("morph"), b"").unwrap();

        let found = find_bin_in_ancestors(&nested.join("cucumber-abc"), "morph");

        assert_eq!(found, Some(profile.join("morph")));
    }

    #[test]
    fn skips_a_directory_with_the_binary_name() {
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("debug");
        // `target/debug/build/morph/` is a directory, not the binary.
        let nested = profile.join("build").join("morph").join("out");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(profile.join("morph"), b"").unwrap();

        let found = find_bin_in_ancestors(&nested.join("cucumber-abc"), "morph");

        assert_eq!(found, Some(profile.join("morph")));
    }

    #[test]
    fn reports_none_when_no_ancestor_holds_it() {
        let root = tempfile::tempdir().unwrap();

        let found = find_bin_in_ancestors(&root.path().join("a").join("b"), "morph-missing-bin");

        assert_eq!(found, None);
    }
}
