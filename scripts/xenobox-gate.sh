#!/usr/bin/env bash
# Run one command on a XenoBox macOS runner (GitHub Actions label xenobox-macos-latest).
#
#   scripts/xenobox-gate.sh [options] <slug> <rev> -- <command...>
#   scripts/xenobox-gate.sh [options] --script <file> <slug> <rev>
#
# XenoBox only serves GitHub organizations, so every run goes through the single private org
# mirror Project-Maho/ferryx-rdgate on a temporary branch ci/xenobox-<slug>; never a new repo
# per lane (each new repo starts with an empty runner cache) and never runs-on xenobox on
# Indosaram/ferryx (a personal account: its jobs queue forever).
#
# The branch holds one commit on top of <rev> that adds .xenobox-gate/command.sh (the command),
# overlays this checkout's .github/workflows/xenobox-gate.yml, configure-sccache action and
# scripts/zig-prefetch.sh, and
# drops every other workflow so the push can start nothing but the gate. The run is watched with
# `gh run view` every --poll seconds (at least 60), its logs and artifacts are downloaded, and
# the branch is deleted on every exit path (an interrupted run is cancelled first).
#
# XenoBox bills a prepaid org wallet and force-cancels the run when it reaches zero, with only
# "The run was canceled forcefully by @xenobox-dev[bot]" as the reason. So the wallet is checked
# before anything is pushed, and such a cancel is re-checked and reported as wallet exhaustion.
set -uo pipefail

REPO=${FERRYX_XENOBOX_REPO:-Project-Maho/ferryx-rdgate}
REMOTE_URL=${FERRYX_XENOBOX_REMOTE:-git@github.com:$REPO.git}
MIN_MINUTES=${FERRYX_XENOBOX_MIN_MINUTES:-90}
POLL=${FERRYX_XENOBOX_POLL:-60}
QUEUE_LIMIT=${FERRYX_XENOBOX_QUEUE_LIMIT:-1800}
TOPUP_URL=https://xenobox.dev/console
FORCE_CANCEL='canceled forcefully by @xenobox-dev'

usage() {
  cat >&2 <<'MSG'
usage: scripts/xenobox-gate.sh [options] <slug> <rev> -- <command...>
       scripts/xenobox-gate.sh [options] --script <file> <slug> <rev>
  <slug>   lowercase letters, digits and -; the branch is ci/xenobox-<slug>
  <rev>    any local revision; it is pushed to the mirror, not to origin
  command  run with bash from the checkout root on the runner, after Rust (rust-toolchain.toml),
           Zig 0.17.0, Bun, submodules, the FFmpeg SDK and sccache are set up; write files
           worth keeping to $XENOBOX_GATE_OUT (uploaded as the run's artifact)
options:
  --script <file>      use this file as the command script instead of <command...>
  --min-minutes <n>    refuse unless the wallet covers n minutes (default 90,
                       FERRYX_XENOBOX_MIN_MINUTES)
  --poll <seconds>     run status poll interval, at least 60 (FERRYX_XENOBOX_POLL)
  --log-dir <dir>      where run logs and artifacts go (default ~/.cache/ferryx-xenobox/<slug>-<time>)
  --dry-run            check the wallet and the mirror, build the gate commit and print what
                       would be pushed and run; push nothing
env: FERRYX_XENOBOX_REPO (default Project-Maho/ferryx-rdgate), FERRYX_XENOBOX_REMOTE,
     FERRYX_XENOBOX_QUEUE_LIMIT (seconds a run may stay queued, default 1800)
exit: 0 gate passed; 1 gate failed; 2 usage or local problem; 3 a required tool or the wallet
      status is unavailable; 8 wallet below the minimum (nothing pushed); 9 run cancelled by
      XenoBox with the wallet exhausted; 10 run cancelled otherwise; 11 no runner picked the run up
MSG
  exit 2
}

die() { echo "xenobox-gate: $2" >&2; exit "$1"; }

dry_run=0 script_file="" log_dir=""
while [ $# -gt 0 ]; do
  case "$1" in
    --dry-run) dry_run=1; shift ;;
    --script) [ $# -ge 2 ] || usage; script_file=$2; shift 2 ;;
    --min-minutes) [ $# -ge 2 ] || usage; MIN_MINUTES=$2; shift 2 ;;
    --poll) [ $# -ge 2 ] || usage; POLL=$2; shift 2 ;;
    --log-dir) [ $# -ge 2 ] || usage; log_dir=$2; shift 2 ;;
    -h|--help) usage ;;
    -*) usage ;;
    *) break ;;
  esac
done
[ $# -ge 2 ] || usage
slug=$1 rev_arg=$2; shift 2
case "$slug" in ''|*[!a-z0-9-]*) die 2 "slug must be lowercase letters, digits and -" ;; esac
if [ -n "$script_file" ]; then
  [ $# -eq 0 ] || usage
  [ -f "$script_file" ] || die 2 "script not found: $script_file"
else
  [ "${1:-}" = "--" ] || usage
  shift
  [ $# -ge 1 ] || usage
fi
case "$MIN_MINUTES" in ''|*[!0-9]*) die 2 "--min-minutes must be a whole number" ;; esac
case "$POLL" in ''|*[!0-9]*) die 2 "--poll must be a whole number of seconds" ;; esac
[ "$POLL" -ge 60 ] || die 2 "--poll must be at least 60 seconds"

for t in git gh box; do command -v "$t" >/dev/null 2>&1 || die 3 "$t is not installed"; done
repo_dir=$(cd "$(dirname "$0")/.." && pwd)
rev=$(git -C "$repo_dir" rev-parse --verify --quiet "$rev_arg^{commit}") || die 2 "unknown revision: $rev_arg"
branch=ci/xenobox-$slug

# wallet prints "<org> <dollars> <minutes>" from `box status`, whose wallet line reads
# "wallet   Project-Maho  $50.27 (201 min)".
wallet() {
  # shellcheck disable=SC2016 # the $ is a literal dollar sign in box's output
  box status 2>/dev/null | sed -nE 's/^wallet[[:space:]]+([^[:space:]]+)[[:space:]]+\$([0-9.]+)[[:space:]]+\(([0-9]+) min\).*/\1 \2 \3/p' | head -1
}
read -r w_org w_usd w_min <<<"$(wallet)"
[ -n "${w_min:-}" ] || die 3 "could not read the wallet from \`box status\`; run \`box status\` and \`box doctor\`"
echo "xenobox-gate: wallet $w_org \$$w_usd ($w_min min); this run needs at least $MIN_MINUTES min" >&2
[ "$w_org" = "${REPO%%/*}" ] || die 8 "the active XenoBox wallet is $w_org, not ${REPO%%/*} (the mirror's owner); switch the wallet before running"
if [ "$w_min" -lt "$MIN_MINUTES" ]; then
  die 8 "wallet $w_org has \$$w_usd ($w_min min), below the $MIN_MINUTES min this run needs; nothing was pushed. Top up at $TOPUP_URL"
fi
gh api "repos/$REPO" --jq .full_name >/dev/null 2>&1 || die 3 "gh cannot read $REPO (gh auth status)"
if [ -n "$(git ls-remote "$REMOTE_URL" "refs/heads/$branch" 2>/dev/null)" ]; then
  die 2 "$REPO already has $branch; another run owns that slug (delete it only if that run is over)"
fi

work=$(mktemp -d "${TMPDIR:-/tmp}/xenobox-gate.XXXXXX") || die 2 "mktemp failed"
pushed=0 run_id="" finished=0
# shellcheck disable=SC2329 # run by the EXIT trap
cleanup() {
  if [ -n "$run_id" ] && [ "$finished" = 0 ]; then
    echo "xenobox-gate: cancelling run $run_id" >&2
    gh run cancel "$run_id" -R "$REPO" >/dev/null 2>&1 || echo "xenobox-gate: could not cancel run $run_id; cancel it by hand" >&2
  fi
  if [ "$pushed" = 1 ]; then
    git -C "$repo_dir" push -q "$REMOTE_URL" --delete "refs/heads/$branch" 2>/dev/null \
      || echo "xenobox-gate: could not delete $branch on $REPO; delete it by hand" >&2
  fi
  rm -rf "$work"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM HUP

{
  echo '#!/usr/bin/env bash'
  echo "# xenobox-gate $slug for $rev"
  echo 'set -euo pipefail'
  if [ -n "$script_file" ]; then cat "$script_file"; else printf '%q ' "$@"; echo; fi
} > "$work/command.sh"

# The gate commit: <rev>'s tree, minus its workflows, plus the gate workflow and command.
export GIT_INDEX_FILE="$work/index"
git -C "$repo_dir" read-tree "$rev" || die 2 "read-tree $rev failed"
git -C "$repo_dir" ls-files -z -- .github/workflows | xargs -0 git -C "$repo_dir" update-index --force-remove -- \
  || die 2 "cannot drop $rev's workflows from the gate commit"
add_blob() {
  local blob
  blob=$(git -C "$repo_dir" hash-object -w "$1") || die 2 "cannot store $1"
  git -C "$repo_dir" update-index --add --cacheinfo "$3,$blob,$2" || die 2 "cannot stage $2"
}
add_blob "$repo_dir/.github/workflows/xenobox-gate.yml" .github/workflows/xenobox-gate.yml 100644
add_blob "$repo_dir/.github/actions/configure-sccache/action.yml" .github/actions/configure-sccache/action.yml 100644
add_blob "$repo_dir/scripts/zig-prefetch.sh" scripts/zig-prefetch.sh 100755
add_blob "$work/command.sh" .xenobox-gate/command.sh 100755
tree=$(git -C "$repo_dir" write-tree) || die 2 "write-tree failed"
unset GIT_INDEX_FILE
commit=$(git -C "$repo_dir" commit-tree "$tree" -p "$rev" -m "ci: xenobox gate $slug (temporary, deleted after the run)") \
  || die 2 "commit-tree failed"

echo "xenobox-gate: $REPO $branch <- $commit (gate commit on $rev)" >&2
if [ "$dry_run" = 1 ]; then
  echo "dry run: would push $commit to $REMOTE_URL as refs/heads/$branch"
  echo "dry run: the runner would execute .xenobox-gate/command.sh:"
  sed 's/^/  | /' "$work/command.sh"
  echo "dry run: workflows in the gate commit:"
  git -C "$repo_dir" ls-tree --name-only "$commit" .github/workflows/ | sed 's/^/  /'
  exit 0
fi

[ -n "$log_dir" ] || log_dir="$HOME/.cache/ferryx-xenobox/$slug-$(date +%Y%m%dT%H%M%S)"
mkdir -p "$log_dir" || die 2 "cannot create $log_dir"
git -C "$repo_dir" push -q "$REMOTE_URL" "$commit:refs/heads/$branch" || die 2 "push to $REPO failed"
pushed=1

for _ in $(seq 10); do
  run_id=$(gh run list -R "$REPO" --branch "$branch" --json databaseId,headSha \
    --jq ".[] | select(.headSha == \"$commit\") | .databaseId" 2>/dev/null | head -1)
  [ -n "$run_id" ] && break
  sleep 30
done
[ -n "$run_id" ] || die 2 "no workflow run appeared for $commit on $branch within 5 minutes"
echo "xenobox-gate: run https://github.com/$REPO/actions/runs/$run_id (log dir $log_dir)" >&2

started=$(date +%s) last="" status="" conclusion=""
while :; do
  view=$(gh run view "$run_id" -R "$REPO" --json status,conclusion \
    --jq '"\(.status) \(.conclusion)"' 2>/dev/null) || view=""
  read -r status conclusion <<<"$view"
  if [ -n "$status" ] && [ "$view" != "$last" ]; then
    echo "xenobox-gate: $(date +%H:%M:%S) run $run_id $status ${conclusion:-}" >&2
    last=$view
  fi
  [ "$status" = completed ] && break
  if [ "$status" = queued ] && [ $(( $(date +%s) - started )) -ge "$QUEUE_LIMIT" ]; then
    echo "xenobox-gate: no XenoBox runner picked up run $run_id in ${QUEUE_LIMIT}s" >&2
    gh run cancel "$run_id" -R "$REPO" >/dev/null 2>&1 || true
    finished=1
    exit 11
  fi
  sleep "$POLL"
done
finished=1

gh run view "$run_id" -R "$REPO" --log > "$log_dir/run.log" 2>"$log_dir/run-log.err" \
  || echo "xenobox-gate: could not download the run log (see $log_dir/run-log.err)" >&2
gh run download "$run_id" -R "$REPO" -D "$log_dir/artifacts" >/dev/null 2>&1 || true
annotations=$(gh api "repos/$REPO/actions/runs/$run_id/jobs" --jq '.jobs[].id' 2>/dev/null \
  | while read -r job; do gh api "repos/$REPO/check-runs/$job/annotations" --jq '.[].message' 2>/dev/null; done)
printf '%s\n' "$annotations" > "$log_dir/annotations.txt"
echo "xenobox-gate: run $run_id $conclusion; logs in $log_dir" >&2

case "$conclusion" in
  success) exit 0 ;;
  failure|cancelled|timed_out)
    if grep -q "$FORCE_CANCEL" <<<"$annotations"; then
      read -r w_org w_usd w_min <<<"$(wallet)"
      if [ -z "${w_min:-}" ] || [ "$w_min" -lt "$MIN_MINUTES" ]; then
        echo "xenobox-gate: wallet exhausted: XenoBox force-cancelled run $run_id; wallet ${w_org:-?} now \$${w_usd:-?} (${w_min:-?} min). Top up at $TOPUP_URL" >&2
        exit 9
      fi
      echo "xenobox-gate: XenoBox force-cancelled run $run_id although wallet $w_org still has \$$w_usd ($w_min min); report it with \`box report-issue\`" >&2
      exit 10
    fi
    [ "$conclusion" = failure ] && exit 1
    exit 10
    ;;
  *) exit 1 ;;
esac
