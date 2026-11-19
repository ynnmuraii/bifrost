#!/usr/bin/env bash
# Activates the repository-local git hooks from scripts/hooks/ for the
# current clone (core.hooksPath). Idempotent; per-machine, run once after
# cloning. The hooks live in the tree, so every agent/user on this machine
# that commits through git gets the same guard.
#
# Usage: bash scripts/install-hooks.sh
set -euo pipefail

root=$(git rev-parse --show-toplevel)
hooks="$root/scripts/hooks"
[ -f "$hooks/pre-commit" ] || { echo "install-hooks: $hooks/pre-commit missing" >&2; exit 1; }

git config core.hooksPath scripts/hooks
chmod +x "$hooks"/* 2>/dev/null || true # git requires executable hooks on Linux
echo "install-hooks: core.hooksPath = $(git config core.hooksPath)"
echo "install-hooks: pre-commit guard active (blocks staged gitignored paths,"
echo "                warns on identity/staging drift)."
