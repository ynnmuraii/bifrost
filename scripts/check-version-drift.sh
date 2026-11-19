#!/usr/bin/env bash
# Guard: version drift between the tree, the changelog and memory-style
# claims. Historical incidents: memory said "latest 0.1.5" while git showed
# 0.4.0; local HEAD sat on 0.4.0 while origin/main already carried 0.5.1.
#
# Hard fail:
#   - CHANGELOG.md lacks a "## <workspace version> —" section
#   - tag v<workspace version> exists but points at a different commit
#     while the tree still claims that version (released-but-unsourced)
# Warnings (exit stays 0 unless --strict):
#   - local HEAD differs from origin/main (fetch required: --fetch)
#
# Usage:
#   scripts/check-version-drift.sh [--fetch] [--strict]
#     --fetch   git fetch origin first (network; no tree change)
#     --strict  promote warnings to failures
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"
fetch=0
strict=0
for a in "$@"; do
    case "$a" in
        --fetch) fetch=1 ;;
        --strict) strict=1 ;;
        *) echo "usage: $0 [--fetch] [--strict]" >&2; exit 64 ;;
    esac
done

ver=$(awk '/^\[workspace\.package\]/{ws=1} ws && /^version[[:space:]]*=/{gsub(/[" ]/,"",$3); print $3; exit}' Cargo.toml)
if [ -z "$ver" ]; then
    echo "check-version-drift: FAIL — cannot read workspace version from Cargo.toml" >&2
    exit 1
fi
echo "workspace version: $ver"

warn() { echo "check-version-drift: WARNING — $*" >&2; wfailed=1; }
hard() { echo "check-version-drift: FAIL — $*" >&2; failed=1; }
failed=0
wfailed=0

# 1. The changelog must carry a section for the current workspace version.
if ! grep -qE "^## ${ver//./\\.} —" CHANGELOG.md; then
    hard "CHANGELOG.md has no '## ${ver} —' section (release notes extract by '^## VERSION —')"
fi

# 2. A tag for this version must not already point somewhere else.
tag="v$ver"
if git rev-parse -q --verify "refs/tags/$tag^{commit}" >/dev/null 2>&1; then
    tagsha=$(git rev-parse "refs/tags/$tag^{commit}")
    if ! git merge-base --is-ancestor "$tagsha" HEAD 2>/dev/null; then
        hard "tag $tag exists at $tagsha which is not an ancestor of HEAD —" \
             "bump the workspace version before further work"
    fi
else
    echo "tag $tag: not created yet (unreleased workspace version)"
fi

# 3. Local vs remote drift (memory claims 'latest release' from one side).
if [ "$fetch" -eq 1 ]; then
    git fetch --quiet origin || warn "git fetch failed; remote drift unknown"
fi
if git rev-parse -q --verify refs/remotes/origin/main >/dev/null 2>&1; then
    ahead=$(git rev-list --count origin/main..HEAD 2>/dev/null || echo "?")
    behind=$(git rev-list --count HEAD..origin/main 2>/dev/null || echo "?")
    if [ "$ahead" != "0" ] || [ "$behind" != "0" ]; then
        warn "local HEAD is ahead $ahead / behind $behind vs origin/main;" \
             "verify which side carries the release before tagging (never trust local HEAD blindly)"
    fi
else
    warn "no origin/main ref; run with --fetch to compare remote state"
fi

if [ "$failed" -ne 0 ]; then exit 1; fi
if [ "$wfailed" -ne 0 ] && [ "$strict" -eq 1 ]; then exit 1; fi
echo "check-version-drift: OK (changelog section present; tag consistent)"
