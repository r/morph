#!/usr/bin/env bash
# Manual fallback for the `update-tap` job of release-homebrew.yml.
#
# RUNS ON: any host whose ssh key can push to the Homebrew tap on GitHub
# (nuc-3 today). Feed it over ssh from another machine with:
#     ssh nuc-3 bash -s -- 0.49.1 < scripts/update-tap-manually.sh
#
# What it does: clones the tap into a temp dir, points Formula/morph.rb at
# the already-published GitHub release for VERSION (version, three URLs,
# three sha256 values taken from the release's own .sha256 files), shows
# the diff, commits and pushes. It builds nothing and holds no secret.
# Idempotent: if the formula is already at VERSION it pushes nothing.
# Rollback: `git revert` the one commit it makes in the tap.
set -euo pipefail

version="${1:?usage: update-tap-manually.sh VERSION   (e.g. 0.49.1)}"
src_repo="${MORPH_REPO:-r/morph}"
tap_repo="${HOMEBREW_TAP_REPO:-r/homebrew-morph}"
base="https://github.com/${src_repo}/releases/download/v${version}"

work="$(mktemp -d "${TMPDIR:-/tmp}/morph-tap.XXXXXX")"
trap 'rm -rf "$work"' EXIT

echo "== fetching release checksums for v${version}"
sha_for() { curl -fsSL "${base}/morph-$1.tar.gz.sha256" | cut -d' ' -f1; }
arm_mac="$(sha_for aarch64-apple-darwin)"
arm_linux="$(sha_for aarch64-unknown-linux-gnu)"
intel_linux="$(sha_for x86_64-unknown-linux-gnu)"
for s in "$arm_mac" "$arm_linux" "$intel_linux"; do
  [[ "$s" =~ ^[0-9a-f]{64}$ ]] || { echo "bad checksum: '$s'" >&2; exit 1; }
done

echo "== cloning ${tap_repo}"
git clone -q "git@github.com:${tap_repo}.git" "$work/tap"
f="$work/tap/Formula/morph.rb"

echo "== rewriting Formula/morph.rb"
# Each sha256 line follows the url line it belongs to, so the target on
# the previous line decides which checksum goes in.
awk -v ver="$version" -v base="$base" \
    -v s_mac="$arm_mac" -v s_al="$arm_linux" -v s_il="$intel_linux" '
  /^[[:space:]]*version "/ { sub(/"[^"]*"/, "\"" ver "\"") }
  /^[[:space:]]*url "/ {
    n = split($0, parts, "/"); file = parts[n]; sub(/".*/, "", file)
    target = file; sub(/^morph-/, "", target); sub(/\.tar\.gz$/, "", target)
    match($0, /^[[:space:]]*/); indent = substr($0, 1, RLENGTH)
    $0 = indent "url \"" base "/" file "\""
  }
  /^[[:space:]]*sha256 "/ {
    sha = (target == "aarch64-apple-darwin") ? s_mac : \
          (target == "aarch64-unknown-linux-gnu") ? s_al : \
          (target == "x86_64-unknown-linux-gnu") ? s_il : ""
    if (sha == "") { print "no checksum for target: " target > "/dev/stderr"; exit 1 }
    sub(/"[^"]*"/, "\"" sha "\"")
  }
  { print }
' "$f" > "$f.new"
mv "$f.new" "$f"

if [ "${DRY_RUN:-0}" = 1 ]; then
  git -C "$work/tap" --no-pager diff
  echo "== DRY_RUN=1: nothing pushed"
  exit 0
fi
if git -C "$work/tap" diff --quiet; then
  echo "== formula is already at ${version}; nothing to push"
  exit 0
fi
git -C "$work/tap" --no-pager diff --stat
echo "== committing and pushing"
git -C "$work/tap" -c user.name="${GIT_AUTHOR_NAME:-$(git config user.name || echo morph-release)}" \
    -c user.email="${GIT_AUTHOR_EMAIL:-$(git config user.email || echo morph-release@users.noreply.github.com)}" \
    commit -q -am "morph ${version}"
git -C "$work/tap" push -q origin HEAD
echo "== tap updated to ${version}: $(git -C "$work/tap" rev-parse --short HEAD)"
