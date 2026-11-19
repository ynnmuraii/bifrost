#!/usr/bin/env bash
# Guard: installed-version smoke checks must match the version TOKEN, not an
# exact product string. Historical incident: the release verification
# harness expected the exact string "bifrost 0.5.1" while Ubuntu printed
# "Bifrost 0.5.1"; the product was correct and the oracle was brittle.
#
# Usage:
#   scripts/check-installed-version.sh <expected-version> <binary> [args...]
#     runs `<binary> [args...] --version` (default args: --version)
#   scripts/check-installed-version.sh <expected-version> --stdin
#     reads the version output from stdin (self-test / captured logs)
#   scripts/check-installed-version.sh <expected-version> --pe <exe>
#     Windows PE FileVersion/ProductVersion via PowerShell
#
# Passes iff the token <expected-version> appears as a word, case-blind.
set -euo pipefail

[ $# -ge 2 ] || { echo "usage: $0 <expected-version> (<binary> [args...] | --stdin | --pe <exe>)" >&2; exit 64; }
expected="$1"
shift
case "$expected" in
    [0-9]*.[0-9]*) ;;
    *) echo "check-version: expected a version like X.Y[.Z], got '$expected'" >&2; exit 64 ;;
esac

out=""
case "${1:-}" in
    --stdin)
        shift || true
        out=$(cat)
        ;;
    --pe)
        exe="${2:?--pe needs a file}"
        out=$(powershell -NoProfile -Command \
            "(Get-Item '$exe').VersionInfo | Format-List FileVersion, ProductVersion | Out-String")
        ;;
    *)
        bin="${1:?}"
        shift
        if [ $# -eq 0 ]; then set -- --version; fi
        out=$("$bin" "$@" 2>&1 || true)
        ;;
esac

esc=$(printf '%s' "$expected" | sed 's/\./\\./g')
if printf '%s' "$out" | grep -qiE "(^|[^0-9])${esc}([^0-9]|$)"; then
    echo "check-version: OK — token ${expected} present in: $(printf '%s' "$out" | head -1)"
    exit 0
fi
echo "check-version: FAIL — token ${expected} not found in output:" >&2
printf '%s\n' "$out" | head -5 | sed 's/^/    /' >&2
exit 1
