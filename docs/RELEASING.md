# Releasing Morph

The runbook for cutting a Morph release and publishing the binaries to the Homebrew tap. It is for the maintainer. End users install with `brew tap r/morph && brew install morph`.

---

## Release artifacts

Each release produces, for every target, a `morph-<target>.tar.gz` and a `morph-<target>.tar.gz.sha256`. The tarball holds both binaries: `morph` (the CLI) and `morph-mcp` (the MCP server).

Targets built by `.github/workflows/release-homebrew.yml`:

| Target | Built on | Used by |
|---|---|---|
| `aarch64-apple-darwin` | `macos-latest` | Apple Silicon Macs |
| `aarch64-unknown-linux-gnu` | `ubuntu-latest` (cross) | ARM Linux |
| `x86_64-unknown-linux-gnu` | `ubuntu-latest` | x86 Linux |

The macOS build uses the `macos-latest` alias, not a pinned image: a retired pinned runner cancelled the v0.49.0 release. There is no Intel macOS build; Intel Mac users build from source.

Binaries are stripped. The Homebrew formula pins the SHA-256 of each tarball.

---

## Versioning

The version lives in one place:

```toml
# /Cargo.toml (workspace root)
[workspace.package]
version = "X.Y.Z"
```

All crates inherit it with `version.workspace = true`. `build.rs` embeds the build date as `MORPH_BUILD_DATE`.

While Morph is pre-1.0:

- **Minor** (`0.X.0`): new commands, new MCP tools, breaking CLI changes.
- **Patch** (`0.0.X`): bug fixes and small improvements.

The release workflow refuses to publish a tag whose name does not match the workspace version.

---

## Cutting a stable release

1. Bump the version in the workspace `Cargo.toml`.
2. Update `morph-cli/tests/specs/version.yaml` so the spec asserts the new version string.
3. Add a section for the version to `CHANGELOG.md`. The website has no version number and no changelog page, so a release does not edit `site/`.
4. Run the test suite and confirm it is green:

   ```bash
   cargo test --workspace --locked
   ```

5. Commit and push to `main`. There is no manual tag step.

   `.github/workflows/auto-tag.yml` watches `Cargo.toml` on `main`. When the workspace version has no tag on origin yet, it creates the annotated tag `vX.Y.Z` and dispatches `release-homebrew.yml` against it. That workflow:

   - runs the test suite (`test`; the release blocks on it);
   - builds the three target tarballs (`build-artifacts`);
   - smoke-tests each native binary with `morph version --json`;
   - publishes a GitHub release at `vX.Y.Z` with all six files (`publish`);
   - updates the Homebrew formula in the tap repo with the new version, URLs and SHA-256s (`update-tap`).

   To tag by hand, `git tag vX.Y.Z && git push origin vX.Y.Z` triggers `release-homebrew.yml` directly. `gh workflow run auto-tag.yml --ref main` tags whatever version `Cargo.toml` on `main` holds.

6. Verify the release:

   - GitHub Releases page: tarballs and checksums attached.
   - Tap repo: `Formula/morph.rb` has the new version and SHAs.
   - Locally: `brew update && brew upgrade morph && morph version --json` reports the new version.

### If `update-tap` fails

The build and publish jobs do not depend on `update-tap`, so the GitHub release can exist while the formula is stale. Update the formula by hand:

```bash
scripts/update-tap-manually.sh X.Y.Z
```

Run it on a host whose ssh key can push to the tap, or feed it over ssh: `ssh HOST bash -s -- X.Y.Z < scripts/update-tap-manually.sh`. It clones the tap, points `Formula/morph.rb` at the published release (version, three URLs, three checksums read from the release's `.sha256` files), commits and pushes. It builds nothing and needs no token. `DRY_RUN=1` prints the diff and pushes nothing. If the formula is already at the version it does nothing. To roll back, `git revert` its one commit in the tap.

---

## Commit builds

A push to `main` runs the same workflow, but `update-tap` runs only for a tag release. A commit push runs the tests, builds all targets and publishes a `commit-<sha>` GitHub release. It does not touch the tap.

---

## Smoke test contract: `morph version --json`

The release workflow runs `morph version --json` on each native binary and asserts these keys:

- `name`: always `"morph"`.
- `version`: equals the workspace version.
- `build_date`: RFC 3339 UTC timestamp from `build.rs`.
- `protocol_version`: the SSH wire protocol version (`MORPH_PROTOCOL_VERSION`).
- `supported_repo_versions`: the repo schema versions this binary reads.

The shape is tested in `morph-cli/src/main.rs::tests::version_json_has_stable_field_set` and is additive only: removing or renaming a field breaks consumers.

The Homebrew formula's `test do` block also runs `morph version --json`.

---

## Required GitHub configuration

`update-tap` needs two settings on the main repo. Without them it fails; the build and publish jobs still succeed.

| Name | Type | Description |
|---|---|---|
| `HOMEBREW_TAP_TOKEN` | Secret | A fine-grained PAT with **contents: write** on the tap repo. |
| `HOMEBREW_TAP_REPO` | Variable | The tap repo in `owner/homebrew-name` form (`r/homebrew-morph`). |

To configure them:

1. Create the tap repo if it does not exist, with a `Formula/` directory.
2. Create the PAT at github.com/settings/tokens?type=beta: repository access limited to the tap repo, Contents set to read and write.
3. In the main repo, under Settings → Secrets and variables → Actions, add the secret `HOMEBREW_TAP_TOKEN` and the variable `HOMEBREW_TAP_REPO`.

---

## Not automated

- **Signing** of release tarballs (Sigstore / cosign).
- **macOS notarization**. Binaries are unsigned; a downloaded tarball needs `xattr -d com.apple.quarantine` on first run.
- **Reproducible builds**. The toolchain is not pinned in `rust-toolchain.toml`.
- **Linux packages** beyond a tarball: no `.deb`, `.rpm` or `apt` repo.

---

## Rolling back a release

Ship a new tag with the fix:

1. Fix the bug and bump the patch version.
2. Push to `main`. The new release overwrites the formula, and users get the fix on the next `brew upgrade`.

Do not delete and repush a tag that anyone may have installed: the formula pins the tarball SHA, so a republished tag with a different binary fails the checksum on user machines.

---

## See also

- `.github/workflows/release-homebrew.yml` and `auto-tag.yml`
- `.cursor/rules/version-bump.mdc`: when to bump minor or patch
- [INSTALLATION.md](INSTALLATION.md)
