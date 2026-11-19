#!/usr/bin/env bash
# Guard: refuted identity strings must not re-enter the curated memory
# layers. Historical incident: a memory-only identity claim ("CatJam by
# LitterBox AI") was repeated as product fact for weeks; a grep over the
# repo and remote returned zero matches and the line was refuted.
#
# Policy implemented here (matches the 2026-11-19 memory cleanup):
#   - curated files (MEMORY.md, memory_summary.md): a hit is a FAILURE
#     unless the same line is clearly evidence (contains "refut" or
#     "zero matches") — instructions are junk, refutation records are not;
#   - everything else (raw_memories, rollout summaries): report-only.
#
# Usage:
#   scripts/check-identity-junk.sh [dir]...
#     default dir: $HOME/.omp/agent/memories (all projects are scanned)
set -euo pipefail

PATTERNS='[Cc]at[Jj]am|[Ll]itter[Bb]ox'
dirs=("$@")
if [ ${#dirs[@]} -eq 0 ]; then
    default="$HOME/.omp/agent/memories"
    [ -d "$default" ] || { echo "check-identity-junk: no memory dir given and $default missing" >&2; exit 64; }
    dirs=("$default")
fi

failed=0
for d in "${dirs[@]}"; do
    [ -d "$d" ] || { echo "check-identity-junk: no such dir: $d" >&2; exit 64; }
    while IFS= read -r hit; do
        # hit format (grep -n): <path>:<line>:<content>
        file=${hit%%:*}
        rest=${hit#*:}
        num=${rest%%:*}
        body=${rest#*:}
        case "$(basename "$file")" in
            MEMORY.md|memory_summary.md)
                if printf '%s' "$body" | grep -qiE 'refut|zero matches|not supported'; then
                    echo "check-identity-junk: evidence (allowed): $file:$num: $(printf '%s' "$body" | cut -c1-90)"
                else
                    echo "check-identity-junk: FAIL — junk instruction in curated layer: $file:$num: $(printf '%s' "$body" | cut -c1-90)" >&2
                    failed=1
                fi
                ;;
            *)
                echo "check-identity-junk: report-only: $file:$num: $(printf '%s' "$body" | cut -c1-90)"
                ;;
        esac
    done < <(grep -rniE "$PATTERNS" "$d" --include='*.md' 2>/dev/null || true)
done

if [ "$failed" -ne 0 ]; then
    echo "check-identity-junk: FAIL — remove the instruction or reword it as a refutation record" >&2
    exit 1
fi
echo "check-identity-junk: OK (curated layers clean; report-only lines above are historical evidence)"
