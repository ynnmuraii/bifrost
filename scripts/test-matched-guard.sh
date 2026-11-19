#!/usr/bin/env bash
# Guard: a cargo test filter that matches zero tests is NOTRUN, not green.
#
# Historical incident: a relayed `cargo test <filter>` matched 0 tests,
# exited 0, and the run was reported as a green verification of the
# targeted behavior. Exit code alone cannot distinguish "0 matched" from
# "ran and passed".
#
# Usage:
#   scripts/test-matched-guard.sh <cargo test args...>
#     Runs `cargo test "$@"`, prints a matched-tests receipt, and exits:
#       0  cargo exited 0 AND at least one suite matched N>0 tests
#       3  cargo exited 0 but the total matched test count is 0 (NOTRUN)
#     Any non-zero cargo exit is passed through unchanged.
#
#   scripts/test-matched-guard.sh --self-test
#     Reads synthetic cargo output on stdin and runs only the analyzer.
#     (For testing this script without a build slot.)
set -euo pipefail

analyze() {
    # Sums every "running N tests" line across suites (lib, bins, doc-tests).
    # A full-workspace run with no doctests legitimately prints individual
    # "running 0 tests" lines; the guard therefore fires only when the TOTAL
    # across all suites is zero.
    local log="$1" total suites
    total=$( { grep -Eo 'running [0-9]+ tests?' "$log" || true; } \
        | awk '{s+=$2} END{printf "%d\n", s+0}')
    suites=$(grep -Ec 'running [0-9]+ tests?' "$log" || true)
    echo "matched-tests: ${total} across ${suites} suite(s)"
    [ "$total" -gt 0 ]
}

if [ "${1:-}" = "--self-test" ]; then
    shift
    tmp=$(mktemp)
    cat >"$tmp"
    if analyze "$tmp"; then
        echo "self-test: OK (tests matched)"
        rm -f "$tmp"
        exit 0
    fi
    echo "self-test: NOTRUN — filter matched zero tests" >&2
    rm -f "$tmp"
    exit 3
fi

if [ $# -eq 0 ]; then
    echo "usage: $0 <cargo test args...>   (or --self-test with a log on stdin)" >&2
    exit 64
fi

tmp=$(mktemp)
trap 'rm -f "$tmp"' EXIT
set +e
cargo test "$@" 2>&1 | tee "$tmp"
cargo_status=${PIPESTATUS[0]}
set -e

if [ "$cargo_status" -ne 0 ]; then
    echo "test-matched-guard: cargo exited ${cargo_status}; passing exit through" >&2
    exit "$cargo_status"
fi

if analyze "$tmp"; then
    exit 0
fi

echo "test-matched-guard: NOTRUN — the filter matched zero tests; this is not evidence of anything" >&2
echo "  check the target/filters, then re-run" >&2
exit 3
