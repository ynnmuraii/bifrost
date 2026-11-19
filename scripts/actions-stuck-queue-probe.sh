#!/usr/bin/env bash
# Guard: diagnose and work around GitHub Actions runs stuck `queued` with
# zero jobs. Historical incident (2026-11): two Nightly runs sat queued with
# 0 jobs; authenticated force-cancel returned HTTP 409 "Cannot cancel a
# workflow run that has not been queued yet", matching a GitHub incident.
# The workaround that worked: dispatch a NEW run with the same SHA and the
# same concurrency group (it scheduled normally, proving scheduling was
# healthy), then force-cancel that control run. Old stuck records self-delete
# only after ~2 weeks.
#
# Usage:
#   scripts/actions-stuck-queue-probe.sh <owner/repo> [--run <id>]... [--dry-run] [--wait <s>]
#
#   no --run    : list currently queued runs with their job counts
#   --run <id>  : diagnose that run; if stuck (queued, 0 jobs) and not
#                 --dry-run, execute the workaround:
#                 1. attempt force-cancel once (records the 409);
#                 2. dispatch the same workflow on the run's branch;
#                 3. wait for the control run to get jobs (default 90 s);
#                 4. force-cancel the control run.
#                 The control run shares the workflow's concurrency group by
#                 construction. If the branch head has moved since the stuck
#                 run, an exact same-SHA control is impossible and the tool
#                 says so instead of pretending.
#
# Requires: gh (authenticated), jq.
set -euo pipefail

repo="" ; dry=0 ; wait_s=90 ; runs=()
while [ $# -gt 0 ]; do
    case "$1" in
        --run) runs+=("$2"); shift 2 ;;
        --dry-run) dry=1; shift ;;
        --wait) wait_s="$2"; shift 2 ;;
        -*) echo "unknown option: $1" >&2; exit 64 ;;
        *) if [ -z "$repo" ]; then repo="$1"; shift
           else echo "unexpected arg: $1" >&2; exit 64; fi ;;
    esac
done
[ -n "$repo" ] || { echo "usage: $0 <owner/repo> [--run <id>]... [--dry-run] [--wait <s>]" >&2; exit 64; }
command -v gh >/dev/null || { echo "gh CLI required" >&2; exit 69; }
command -v jq >/dev/null || { echo "jq required" >&2; exit 69; }
gh auth status >/dev/null 2>&1 || { echo "gh not authenticated" >&2; exit 69; }

api() { gh api "$@"; }

jobs_of() { # -> total job count of a run
    api "repos/$1/actions/runs/$2/jobs?per_page=1" | jq '.total_count // 0'
}

is_stuck() { # run-json -> 0/1
    local status jobs
    status=$(echo "$1" | jq -r '.status')
    jobs=$(jobs_of "$repo" "$(echo "$1" | jq -r '.id')")
    [ "$status" = "queued" ] && [ "$jobs" -eq 0 ]
}

diagnose() { # run-json -> prints state
    local id status jobs sha branch wf
    id=$(echo "$1" | jq -r '.id'); status=$(echo "$1" | jq -r '.status')
    jobs=$(jobs_of "$repo" "$id"); sha=$(echo "$1" | jq -r '.head_sha')
    branch=$(echo "$1" | jq -r '.head_branch'); wf=$(echo "$1" | jq -r '.path')
    echo "run #$id: status=$status jobs=$jobs sha=${sha:0:10} branch=$branch workflow=$wf"
}

cancel_run() { # id -> records outcome, never fails the script
    local id="$1"
    if api -X POST "repos/$repo/actions/runs/$id/cancel" >/dev/null 2>&1; then
        echo "  force-cancel of #$id: accepted"
    else
        echo "  force-cancel of #$id: rejected (expected HTTP 409 'not been queued yet' for stuck records)"
    fi
}

if [ ${#runs[@]} -eq 0 ]; then
    echo "queued runs for $repo:"
    api "repos/$repo/actions/runs?status=queued&per_page=20" \
        | jq -r '.workflow_runs[] | "\(.id) \(.status) \(.path) \(.head_sha[0:10])"' \
        | while IFS= read -r line; do
            id=${line%% *}
            echo "$line  jobs=$(jobs_of "$repo" "$id")"
          done
    exit 0
fi

for id in "${runs[@]}"; do
    echo "== run #$id =="
    run=$(api "repos/$repo/actions/runs/$id")
    diagnose "$run"
    if ! is_stuck "$run"; then
        echo "  not stuck (queued-with-zero-jobs); nothing to do"
        continue
    fi
    wf=$(echo "$run" | jq -r '.path')
    branch=$(echo "$run" | jq -r '.head_branch')
    sha=$(echo "$run" | jq -r '.head_sha')
    if [ "$dry" -eq 1 ]; then
        echo "  DRY-RUN plan: force-cancel once (expect 409); dispatch $wf on ref $branch;"
        echo "  wait <=${wait_s}s for the control run to schedule jobs; then cancel it."
        continue
    fi
    cancel_run "$id"
    # Same-SHA caveat: dispatch takes a ref; exact SHA reproduction requires
    # the branch to still point at the stuck run's head.
    head_now=$(api "repos/$repo/commits/$branch" --jq '.sha' 2>/dev/null || echo "")
    if [ -n "$head_now" ] && [ "$head_now" != "$sha" ]; then
        echo "  NOTE: branch $branch has moved (${head_now:0:10} != ${sha:0:10});"
        echo "        the control run will use the NEW head — not an exact same-SHA probe."
    fi
    before=$(date +%s)
    gh workflow run "$wf" --ref "$branch" -R "$repo"
    echo "  dispatched control run; waiting for jobs..."
    control=""
    while [ $(( $(date +%s) - before )) -lt "$wait_s" ]; do
        control=$(api "repos/$repo/actions/runs?event=workflow_dispatch&head_sha=$sha&per_page=1" \
                  | jq -r '.workflow_runs[0].id // empty')
        [ -n "$control" ] && [ "$(jobs_of "$repo" "$control")" -gt 0 ] && break
        sleep 5
    done
    if [ -n "$control" ] && [ "$(jobs_of "$repo" "$control")" -gt 0 ]; then
        echo "  control run #$control scheduled with jobs — current scheduling is healthy;"
        echo "  the stuck record is a stale backend entry (self-deletes after ~2 weeks)."
        cancel_run "$control"
    else
        echo "  control run did not schedule jobs within ${wait_s}s — this now looks like a"
        echo "  live scheduling problem: check https://www.githubstatus.com before touching the repo."
        exit 1
    fi
done
