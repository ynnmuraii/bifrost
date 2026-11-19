#!/usr/bin/env bash
# Guard: shell/CI lines that pipe a build/test runner must run under
# pipefail, otherwise `cargo ... | tail` swallows the failure exit code and
# a red gate reads green.
#
# Checks:
#   1. every tracked *.sh sets pipefail in a `set` line;
#   2. inside .github/workflows `run: |` blocks, a line piping a runner
#      (cargo/python/pytest/node) requires pipefail somewhere in the same
#      block.
#

set -euo pipefail

fail=0
say_fail() { echo "pipefail-lint: $*" >&2; fail=1; }
# Usage: scripts/lint-shell-pipefail.sh [extra paths...]
lint_shell_file() {
    local f="$1"
    [ -s "$f" ] || return 0
    grep -nE '(cargo|python|pytest|node) [^|]*\|' "$f" \
        | sed "s|^|pipefail-lint: note (check coverage): $f:|" || true
    # POSIX sh has no pipefail; `set -e` is the strongest portable form and
    # that is what a #!/bin/sh script (e.g. packaging/install.sh) may use.
    if head -1 "$f" | grep -qE '^#!(/usr/bin/env )?(/usr/bin/|/bin/)?sh([[:space:]]|$)'; then
        if ! grep -qE '^[[:space:]]*set[[:space:]].*-e' "$f"; then
            say_fail "$f: POSIX sh script without 'set -e'"
        fi
        return 0
    fi
    if ! grep -qE '^[[:space:]]*set[[:space:]].*pipefail' "$f"; then
        say_fail "$f: no 'set ... pipefail' line (required in every bash script)"
    fi
}

lint_workflow() {
    local f="$1"
    awk '
        function flush() { inblock = 0 }
        /^ *run: *\|/ { inblock = 1; haspf = 0; start = NR; next }
        inblock && $0 !~ /^ *$/ && $0 !~ /^    / { flush(); next }
        inblock {
            if ($0 ~ /pipefail/) haspf = 1
            if (haspf == 0 && $0 ~ /(cargo|python|pytest|node) [^|]*\|/) {
                printf "pipefail-lint: %s:%d: run block pipes a runner without pipefail: %s\n", FILENAME, NR, $0
                bad = 1
            }
            next
        }
        END { exit bad ? 1 : 0 }
    ' "$f" || fail=1
}

cd "$(git rev-parse --show-toplevel 2>/dev/null || echo .)"

for f in $(git ls-files '*.sh'); do lint_shell_file "$f"; done
for f in $(git ls-files '.github/workflows/*.yml' '.github/workflows/*.yaml'); do
    lint_workflow "$f"
done

for f in "$@"; do
    [ -e "$f" ] || { say_fail "no such path: $f"; continue; }
    case "$f" in
        *.sh) lint_shell_file "$f" ;;
        *.yml|*.yaml) lint_workflow "$f" ;;
        *) head -1 "$f" | grep -qE '^#!.*sh' \
               && lint_shell_file "$f" \
               || say_fail "unsupported extra path: $f" ;;
    esac
done

if [ "$fail" -ne 0 ]; then
    echo "pipefail-lint: FAIL" >&2
    exit 1
fi
echo "pipefail-lint: OK"
