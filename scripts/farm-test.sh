#!/usr/bin/env bash
# Runs one Ferryx cargo check/test command for a git ref (or a merged batch of refs)
# on a fresh GitHub-hosted runner via Indosaram/ferryx's .github/workflows/farm-test.yml.
#
# Runner limit: farm-test is for cargo check, clippy, and filtered tests (or small crates).
# Do NOT run an unfiltered `src-tauri` `--lib` test here: its rustc peaks above 15 GB RAM
# and lost the ubuntu-latest runner after 61m ("lost communication with the server",
# run 50898760530). Run full unfiltered src-tauri gates on a real host via build-remote.sh.
#
# Usage:
#   scripts/farm-test.sh [--ref main|wip/x|<sha>] [--runner ubuntu-latest] [--profile dev|release] [--mode auto|pure-rust|vt-rust|full|js|fmt] [--logdir DIR] [--no-preflight] [--detach] -- 'cargo test ...'
#   scripts/farm-test.sh --ref br1 --ref br2 [--base origin/main] [--attribute] [--no-preflight] -- 'cargo test ...'
#   scripts/farm-test.sh --refs br1,br2 [--base origin/main] [--attribute] [--no-preflight] -- 'cargo test ...'
#   scripts/farm-test.sh --attach RUN_ID [--logdir DIR]
#
# Exit codes:
#   0   success
#   1   gate failure
#   2   usage error
#   10  preflight rustfmt failure
#   11  preflight cargo check failure
#   12  batch-gate merge conflict (names ref and conflicting files)
set -euo pipefail

export GH_PAGER=""
export PAGER=cat

HERE=$(cd "$(dirname "$0")" && pwd)
REPO="${FERRYX_FARM_REPO:-Indosaram/ferryx}"
WORKFLOW="${FERRYX_FARM_WORKFLOW:-farm-test.yml}"
WORKFLOW_REF="${FERRYX_FARM_WORKFLOW_REF:-main}"
runner="${FARM_RUNNER:-ubuntu-latest}"
profile="${BUILD_PROFILE:-dev}"
mode="${FARM_MODE:-auto}"
logdir="${FARM_LOGDIR:-$HOME/.cache/farm-test}"
detach=0
id=""
base_ref="origin/main"
attribute=0
no_preflight="${FERRYX_NO_PREFLIGHT:-0}"
declare -a refs=()

while [ $# -gt 0 ]; do
  case "$1" in
    --ref)
      [ $# -ge 2 ] && [ -n "$2" ] || { echo "usage error: --ref requires a value" >&2; exit 2; }
      refs+=("$2"); shift 2 ;;
    --refs)
      [ $# -ge 2 ] && [ -n "$2" ] || { echo "usage error: --refs requires a comma-separated list" >&2; exit 2; }
      IFS=',' read -r -a _split_refs <<< "$2"
      for _r in "${_split_refs[@]}"; do
        [ -n "$_r" ] && refs+=("$_r")
      done
      shift 2 ;;
    --base)
      [ $# -ge 2 ] && [ -n "$2" ] || { echo "usage error: --base requires a value" >&2; exit 2; }
      base_ref="$2"; shift 2 ;;
    --attribute) attribute=1; shift ;;
    --no-preflight) no_preflight=1; shift ;;
    --repo) REPO="$2"; shift 2 ;;
    --runner) runner="$2"; shift 2 ;;
    --profile) profile="$2"; shift 2 ;;
    --mode) mode="$2"; shift 2 ;;
    --logdir) logdir="$2"; shift 2 ;;
    --detach) detach=1; shift ;;
    --attach) id="$2"; shift 2 ;;
    --) shift; break ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done

mkdir -p "$logdir"

# gh, waiting out a rate limit or a network error: neither says anything about the run. The reset
# time comes from the headers of a real response (/rate_limit reports another quota). A dispatch may
# have taken effect despite a network error, so it sets GH_AGAIN to repeat only refused requests.
gh_wait() {
  local out rc err wait told=0
  err=$(mktemp) || return 1
  while :; do
    rc=0
    out=$(gh "$@" 2>"$err") || rc=$?
    [ "$rc" -ne 0 ] || break
    grep -qiE "${GH_AGAIN:-rate limit|HTTP 429|HTTP 5[0-9][0-9]|dial tcp|timeout|connection re|unexpected EOF}" "$err" || { cat "$err" >&2; break; }
    wait=$(gh api -i "repos/$REPO" 2>/dev/null | tr -d '\r' | awk -v now="$(date +%s)" -v other="${FERRYX_FARM_RETRY_WAIT:-60}" '
      tolower($1) == "retry-after:" { after = $2 }
      tolower($1) == "x-ratelimit-remaining:" { left = $2 }
      tolower($1) == "x-ratelimit-reset:" { reset = $2 }
      END { if (after != "") print after; else if (left == "0") print (reset > now ? reset - now + 1 : 0); else print other }') || true
    [ "$told" = 1 ] || echo "farm-test: GitHub unavailable ($(head -c 160 "$err")); waiting ${wait:-60}s" >&2
    told=1
    sleep "${wait:-60}"
  done
  rm -f "$err"
  [ "$rc" -ne 0 ] || printf '%s\n' "$out"
  return "$rc"
}

# Infer the lightest valid farm-test.yml runner mode from cmd_str so even manual farm-test.sh
# invocations skip submodules and heavy Linux GUI/media apt installs whenever possible.
infer_mode() {
  local cmd="$1" manifests m crate cm result
  case "$cmd" in
    *"cargo check"*|*"cargo test"*|*"cargo clippy"*|*"cargo build"*|*"cargo nextest"*|*cargo-test-run.sh*|*test-fleet/shard.mjs*|*gridFrameSeam*)
      case "$cmd" in
        *"src-tauri"*|*test-fleet/shard.mjs*|*gridFrameSeam*|*voice-processing*|*"--workspace"*)
          echo full; return 0 ;;
        *"crates/"*"/Cargo.toml"*)
          manifests=$(printf '%s\n' "$cmd" | grep -oE 'crates/[A-Za-z0-9._-]+/Cargo\.toml' | sort -u || true)
          if [ -n "$manifests" ]; then
            result=pure-rust
            for m in $manifests; do
              crate=${m#crates/}; crate=${crate%/Cargo.toml}
              case "$crate" in
                browser-engine-protocol|ferryx-account|ferryx-agent-control-proto|ferryx-agent-detect|\
                ferryx-attach-core|ferryx-browser|ferryx-browser-import|ferryx-calendar|ferryx-core|\
                ferryx-daemon-protocol|ferryx-foundation|ferryx-hub|ferryx-hub-agent|ferryx-hub-checkpoint|\
                ferryx-hub-chat|ferryx-hub-lanes|ferryx-hub-ops|ferryx-hub-policy|ferryx-hub-supervisor|\
                ferryx-hub-core|ferryx-hub-engine|ferryx-hub-http|ferryx-hub-proto|ferryx-hub-sync|\
                ferryx-hub-voice|ferryx-mail|ferryx-mail-core|ferryx-mail-proto|\
                ferryx-mobile-ffi|ferryx-notify|ferryx-paired-host|ferryx-power|ferryx-ptykeeper|ferryx-relay|\
                ferryx-remote-chat|ferryx-remote-core|ferryx-remote-push|ferryx-terminal-types|\
                ferryx-theme|fxsh|keyferryx|keyferryx-core|session-core) cm=pure-rust ;;
                ferryx-agent-accounts|ferryx-agent-control|ferryx-browser-host|ferryx-cloud-host|\
                ferryx-daemon-client|ferryx-dag|ferryx-file-preview|ferryx-mcp-server|ferryx-native-vt|\
                ferryx-paired-host-runtime|ferryx-reference-chat|ferryx-remote-direct|\
                ferryx-remote-relay-client|ferryx-remote-ssh-server|ferryx-scope|ferryx-session|\
                ferryx-terminal-runtime|ferryx-vault|ferryx-worktree) cm=vt-rust ;;
                *) cm=full ;;
              esac
              if [ "$cm" = full ]; then echo full; return 0; fi
              if [ "$cm" = vt-rust ]; then result=vt-rust; fi
            done
            echo "$result"; return 0
          fi ;;
      esac
      echo full ;;
    *"cargo fmt"*) echo fmt ;;
    *) echo js ;;
  esac
}

# Sets run_conclusion to how GitHub says the run ended; empty when there is no such answer.
dispatch_one() {
  run_conclusion=""
  local target_ref="$1" cmd_str="$2" attach_id="${3:-}"
  if [[ "$target_ref" =~ ^[0-9a-fA-F]{7,39}$ ]]; then
    local resolved_sha
    resolved_sha=$(git rev-parse --verify --quiet "${target_ref}^{commit}" 2>/dev/null || true)
    if [ -n "$resolved_sha" ]; then
      target_ref="$resolved_sha"
    fi
  fi
  local effective_cmd="$cmd_str"
  if [ "$no_preflight" = "1" ]; then
    effective_cmd="export FERRYX_NO_PREFLIGHT=1; $cmd_str"
  fi
  local effective_mode="$mode"
  if [ "$effective_mode" = auto ] || [ -z "$effective_mode" ]; then
    effective_mode=$(infer_mode "$cmd_str")
  fi
  local run_id="$attach_id" tag=""
  if [ -z "$run_id" ]; then
    tag="ft-$(date +%s)-$$-$RANDOM"
    GH_AGAIN='rate limit|HTTP 429' gh_wait workflow run "$WORKFLOW" -R "$REPO" --ref "$WORKFLOW_REF" \
      -f ref="$target_ref" -f cmd="$effective_cmd" -f runner="$runner" -f profile="$profile" -f mode="$effective_mode" -f tag="$tag" >/dev/null
    local _attempt _pid
    for _attempt in $(seq 1 30); do
      run_id=$(gh_wait run list -R "$REPO" -w "$WORKFLOW" -L 30 --json databaseId,displayTitle -q "[.[] | select(.displayTitle | contains(\"$tag\"))][0].databaseId")
      [ -n "$run_id" ] && break
      sleep "${FERRYX_FARM_POLL_INTERVAL:-2}" &
      _pid=$!
      wait "$_pid" || return 1
    done
    [ -n "$run_id" ] || { echo "dispatched $tag but no run appeared" >&2; return 1; }
    echo "TAG: $tag"
  fi
  local log="$logdir/run-$run_id.log"
  echo "RUN_ID: $run_id"
  echo "RUN_URL: https://github.com/$REPO/actions/runs/$run_id"
  echo "LOG: $log"
  [ "$detach" = 1 ] && return 0

  local poll_s="${FERRYX_FARM_POLL_INTERVAL:-90}" _spid
  while [ "$(gh_wait run view "$run_id" -R "$REPO" --json status -q .status || echo unknown)" != completed ]; do
    sleep "$poll_s" &
    _spid=$!
    wait "$_spid" || return 1
  done
  run_conclusion=$(gh_wait run view "$run_id" -R "$REPO" --json conclusion -q .conclusion)
  gh_wait run view "$run_id" -R "$REPO" --log > "$log" 2>&1 || true
  grep -E '== farm-test|^.*(test result:|preflight:|Compile requests|Cache hits|Cache misses|Cache hits rate|Cache errors|Cache location)' "$log" | sed -E 's/^[^\t]+\t[^\t]+\t[^ ]+ //' || true
  gh_wait run view "$run_id" -R "$REPO" --json jobs -q '.jobs[0] | "WALL: \(.startedAt) -> \(.completedAt)"' || true
  echo "STATUS: $run_conclusion"
  if [ "$run_conclusion" = success ]; then
    return 0
  fi
  local pf_rc=""
  pf_rc=$(grep -Eo '== farm-test preflight_exit=(10|11)' "$log" | tail -n 1 | cut -d= -f4 || true)
  if [ "$pf_rc" = "10" ] || [ "$pf_rc" = "11" ]; then
    return "$pf_rc"
  fi
  return 1
}

if [ -n "$id" ]; then
  dispatch_one "" "" "$id"
  exit $?
fi

[ $# -gt 0 ] || { echo "usage: $0 [--ref REF] [--refs R1,R2] [--base BASE] [--attribute] [--no-preflight] [--runner RUNNER] [--profile dev|release] [--logdir DIR] [--detach] -- '<cargo command>'" >&2; exit 2; }
cmd_str="$*"

if [ "${#refs[@]}" -le 1 ]; then
  single_ref="${refs[0]:-main}"
  dispatch_one "$single_ref" "$cmd_str"
  exit $?
fi

[ "$detach" = 0 ] || { echo "batch mode cannot --detach because temporary ci/* ref is cleaned up on exit" >&2; exit 2; }

. "$HERE/lib/batch-gate.sh" || { echo "farm-test: batch library missing: $HERE/lib/batch-gate.sh" >&2; exit 2; }
repo_root=$(fx_batch_find_repo) || { echo "farm-test: batch mode must run inside a git repository" >&2; exit 2; }

_batch_signal_cleanup() {
  local sig_rc="$1"
  fx_batch_cleanup
  exit "$sig_rc"
}
trap 'fx_batch_cleanup' EXIT
trap '_batch_signal_cleanup 130' INT
trap '_batch_signal_cleanup 143' TERM
trap '_batch_signal_cleanup 129' HUP

prep_rc=0
fx_batch_prepare "$repo_root" "$base_ref" 1 "${refs[@]}" || prep_rc=$?
if [ "$prep_rc" -ne 0 ]; then
  exit "$prep_rc"
fi

merged_sha="$FX_BATCH_MERGED_SHA"
base_sha="$FX_BATCH_BASE_SHA"
ci_ref="$FX_BATCH_CI_REF"
gate_rc=0
dispatch_one "$ci_ref" "$cmd_str" || gate_rc=$?

if [ "$gate_rc" -eq 0 ]; then
  echo "batch-gate: PASS merged=$merged_sha base=$base_ref ($base_sha) refs=${refs[*]}"
  exit 0
fi

echo "batch-gate: FAILED (exit $gate_rc) testing merged revision $merged_sha (base=$base_ref $base_sha, refs=${refs[*]})" >&2
echo "batch-gate: culprit not guessed" >&2

if [ "$attribute" -eq 1 ]; then
  fx_batch_cleanup
  FERRYX_BATCH_PINNED_REFS="$FX_BATCH_RESOLVED_REFS"
  echo "batch-gate: attributing failure by rerunning failing command per ref" >&2
  declare -a attr_lines=()
  all_passed=1
  for r in "${refs[@]}"; do
    r_sha=$(fx_batch_resolve_ref "$repo_root" "$r" 2>/dev/null || echo "$r")
    r_rc=0
    run_conclusion=""
    # Each ref is tested as the batch was: merged onto the same base commit.
    fx_batch_prepare "$repo_root" "$base_sha" 1 "$r" && dispatch_one "$FX_BATCH_CI_REF" "$cmd_str" || r_rc=$?
    fx_batch_cleanup
    [ "$r_rc" -eq 0 ] || all_passed=0
    not_run=""
    case "$run_conclusion" in ''|cancelled|startup_failure) not_run=not-run ;; esac
    attr_lines+=("$(fx_batch_attribution "$r" "$r_sha" "$r_rc" "$not_run")")
  done
  echo "batch-gate: attribution results (merged=$merged_sha):" >&2
  printf '%s\n' "${attr_lines[@]}" >&2
  if [ "$all_passed" -eq 1 ]; then
    echo "batch-gate: all refs passed individually; failure is a merge interaction across: ${refs[*]}" >&2
  fi
fi

exit "$gate_rc"
