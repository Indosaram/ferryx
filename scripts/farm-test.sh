#!/usr/bin/env bash
# Runs one Ferryx cargo check/test command for a git ref on a fresh GitHub-hosted runner
# via Indosaram/ferryx's own .github/workflows/farm-test.yml with the shared S3 sccache.
# Each invocation runs on its own runner, so many calls can run in parallel.
# Usage:
#   scripts/farm-test.sh [--ref main|wip/x|<sha>] [--runner ubuntu-latest] [--profile dev|release] [--logdir DIR] [--detach] -- 'cargo test ...'
#   scripts/farm-test.sh --attach RUN_ID [--logdir DIR]
set -euo pipefail
REPO="${FERRYX_FARM_REPO:-Indosaram/ferryx}"
WORKFLOW="${FERRYX_FARM_WORKFLOW:-farm-test.yml}"
WORKFLOW_REF="${FERRYX_FARM_WORKFLOW_REF:-main}"
ref=main
runner="${FARM_RUNNER:-ubuntu-latest}"
profile="${BUILD_PROFILE:-dev}"
logdir="${FARM_LOGDIR:-$HOME/.cache/farm-test}"
detach=0
id=""
while [ $# -gt 0 ]; do
  case "$1" in
    --ref) ref="$2"; shift 2;;
    --repo) REPO="$2"; shift 2;;
    --runner) runner="$2"; shift 2;;
    --profile) profile="$2"; shift 2;;
    --logdir) logdir="$2"; shift 2;;
    --detach) detach=1; shift;;
    --attach) id="$2"; shift 2;;
    --) shift; break;;
    *) echo "unknown option: $1" >&2; exit 2;;
  esac
done
mkdir -p "$logdir"
if [ -z "$id" ]; then
  [ $# -gt 0 ] || { echo "usage: $0 [--ref REF] [--runner RUNNER] [--profile dev|release] [--logdir DIR] [--detach] -- '<cargo command>'" >&2; exit 2; }
  tag="ft-$(date +%s)-$$-$RANDOM"
  gh workflow run "$WORKFLOW" -R "$REPO" --ref "$WORKFLOW_REF" \
    -f ref="$ref" -f cmd="$*" -f runner="$runner" -f profile="$profile" -f tag="$tag" >/dev/null
  for _ in $(seq 1 30); do
    id=$(gh run list -R "$REPO" -w "$WORKFLOW" -L 30 --json databaseId,displayTitle -q "[.[] | select(.displayTitle | contains(\"$tag\"))][0].databaseId")
    [ -n "$id" ] && break
    sleep 2
  done
  [ -n "$id" ] || { echo "dispatched $tag but no run appeared" >&2; exit 1; }
  echo "TAG: $tag"
fi
log="$logdir/run-$id.log"
echo "RUN_ID: $id"
echo "RUN_URL: https://github.com/$REPO/actions/runs/$id"
echo "LOG: $log"
[ "$detach" = 1 ] && exit 0
# Own poll loop: `gh run watch` exits non-zero on a transient API error mid-run.
while [ "$(gh run view "$id" -R "$REPO" --json status -q .status 2>/dev/null || echo unknown)" != completed ]; do sleep 20; done
conclusion=$(gh run view "$id" -R "$REPO" --json conclusion -q .conclusion)
gh run view "$id" -R "$REPO" --log > "$log" 2>&1 || true
grep -E '== farm-test|^.*(test result:|Compile requests|Cache hits|Cache misses|Cache hits rate|Cache errors|Cache location)' "$log" | sed -E 's/^[^\t]+\t[^\t]+\t[^ ]+ //' || true
gh run view "$id" -R "$REPO" --json jobs -q '.jobs[0] | "WALL: \(.startedAt) -> \(.completedAt)"'
echo "STATUS: $conclusion"
[ "$conclusion" = success ]
