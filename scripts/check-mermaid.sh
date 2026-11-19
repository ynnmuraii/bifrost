#!/usr/bin/env bash
# Guard: Mermaid diagrams in Markdown must actually render. Parser-green
# blocks have failed at render time in this project (a caption colon broke
# mmdc while every link/schema validator passed).
#
# Extracts every ```mermaid fenced block from the given files and renders it
# with mmdc (local binary, else npx). Files with no mermaid blocks pass.
# NOTE: the extracted .mmd contains ONLY the block — mermaid-cli rejects a
# leading `%%` comment line before the diagram type, so block provenance
# lives in a sidecar (.src) file instead.
#
# Usage:
#   scripts/check-mermaid.sh                  # all tracked *.md
#   scripts/check-mermaid.sh <file|glob>...  # explicit targets (docs/ works)
#
# Requires node + npx. First run without a local mmdc downloads it via npx
# (slow, one-time). Rendering is local-only on purpose: ci.yml deliberately
# ignores **/*.md, so this gate belongs to the local doc/release workflow,
# not to push CI.
set -euo pipefail

cd "$(git rev-parse --show-toplevel 2>/dev/null || echo .)"

if [ $# -gt 0 ]; then
    files="$*"
else
    files=$(git ls-files '*.md')
fi
[ -n "$files" ] || { echo "check-mermaid: no markdown targets"; exit 0; }

# Preflight the renderer once, with a clear message instead of a per-block
# mystery failure. `npx` must be on PATH (login shells have it; a bare
# non-login shell may not).
renderer=""
if command -v mmdc >/dev/null 2>&1; then
    renderer=(mmdc)
elif command -v npx >/dev/null 2>&1; then
    renderer=(npx --yes @mermaid-js/mermaid-cli)
else
    echo "check-mermaid: no renderer available (need mmdc or node+npx on PATH)" >&2
    exit 69
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

blocks=0
for f in $files; do
    [ -f "$f" ] || continue
    awk -v out="$tmp" -v src="$f" '
        /^```mermaid[[:space:]]*$/ {
            inm = 1; n++; start = NR
            file = sprintf("%s/%06d.mmd", out, n)
            printf "%s:%d\n", src, start > sprintf("%s/%06d.src", out, n)
            next
        }
        inm && /^```[[:space:]]*$/ { inm = 0; next }
        inm { print > file }
    ' "$f" 2>/dev/null || true
done

shopt -s nullglob
bad=0
for mmd in "$tmp"/*.mmd; do
    blocks=$((blocks + 1))
    if ! "${renderer[@]}" -i "$mmd" -o "$mmd.svg" >/dev/null 2>&1; then
        origin=$(cat "${mmd%.mmd}.src" 2>/dev/null || echo "unknown source")
        echo "check-mermaid: FAIL — block from $origin does not render:" >&2
        sed 's/^/    /' "$mmd" >&2
        bad=1
    fi
done
shopt -u nullglob

if [ "$bad" -ne 0 ]; then
    exit 1
fi
echo "check-mermaid: OK ($blocks mermaid block(s) rendered)"
