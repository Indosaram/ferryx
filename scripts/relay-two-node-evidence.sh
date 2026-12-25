#!/usr/bin/env bash
# Runs the relay suites and collects their evidence: relay_two_node three times in a row, then
# relay_mixed_versions once against programs that this script builds from the base revision.
#
# Usage: scripts/relay-two-node-evidence.sh [EVIDENCE_DIR]
#
# Run it in the checkout under test, on a macOS or Linux build host where no Ferryx daemon runs.
# EVIDENCE_DIR must be new. It defaults to .omo/evidence/relay-scale-out/task-11 and gets
#   e2e-1.log e2e-2.log e2e-3.log base-build.log matrix.log
#       raw output, with the command, the revision, the host and the exit code
#   node-kill.json suspension.json revocation.json
#       the times that the last run of relay_two_node measured
#   matrix.json
#       every combination with what came of it, and the hashes of both sets of programs
#
# Exit codes: 0 every run passed, 1 a build or a run failed, 2 usage error.
set -euo pipefail

BASE_REVISION=b0ef0fb3aab55ca621ca56196a0b3c40141e5061

root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
[ $# -le 1 ] || { echo "usage: $0 [EVIDENCE_DIR]" >&2; exit 2; }
out=${1:-.omo/evidence/relay-scale-out/task-11}
[ ! -e "$out" ] || { echo "$out exists already; name a new directory" >&2; exit 2; }
mkdir -p "$out"
out=$(cd "$out" && pwd)
export FERRYX_EVIDENCE_DIR=$out
export RUST_TEST_NOCAPTURE=1
# Debug information would take several GB for each of the two builds.
export CARGO_PROFILE_DEV_DEBUG=0

# Runs a command in the current directory for at most 90 minutes and logs it as described above.
logged() {
  local log=$out/$1
  shift
  # shellcheck disable=SC2016 # the inner shell expands these
  python3 "$root/scripts/ci-run-bounded.py" --timeout-seconds 5400 --log "$log" -- bash -c '
    echo "command: $*"
    echo "revision: $(git describe --always --abbrev=40 --dirty --exclude "*")"
    echo "host: $(uname -nsm)"
    exec "$@"' bash "$@"
}

# Runs one test target. A run that executed no test is a failure.
suite() {
  local log=$1 target=$2
  logged "$log" cargo test --manifest-path src-tauri/Cargo.toml --no-default-features \
    --features server --test "$target" -- --test-threads=1 || return 1
  grep -Eq '^test result: ok\. [1-9][0-9]* passed; 0 failed; 0 ignored;' "$out/$log" || {
    echo "$log: no test ran, or one was ignored" >&2
    return 1
  }
}

# Builds the base revision's programs in a worktree of their own and sets FERRYX_BASE_BIN_DIR.
build_base() {
  git cat-file -e "$BASE_REVISION^{commit}" 2>/dev/null \
    || git fetch --depth 1 origin "$BASE_REVISION" || return 1
  git worktree add --detach "$base" "$BASE_REVISION" || return 1
  git -C "$base" submodule update --init --recursive --depth 1 || return 1
  (
    cd "$base" || exit 1
    export CARGO_TARGET_DIR=$base/target
    logged base-build.log cargo build --manifest-path src-tauri/Cargo.toml --no-default-features \
      --features server --bin ferryx-relay --bin ferryx-cli
  ) || return 1
  export FERRYX_BASE_BIN_DIR=$base/target/${CARGO_BUILD_TARGET:+$CARGO_BUILD_TARGET/}debug
}

clone=$(dirname "$(cd "$(git rev-parse --git-common-dir)" && pwd)")
base=$(dirname "$clone")/ferryx-wt/relay-base-$$-$(date +%Y%m%d)
trap 'git worktree remove --force "$base" 2>/dev/null || true; git worktree prune' EXIT

# The web client of relay_two_node runs from the sources in ui.
[ -d ui/node_modules ] || bun install --cwd ui --frozen-lockfile

failed=()
for run in 1 2 3; do
  suite "e2e-$run.log" relay_two_node || failed+=("e2e-$run")
done
if build_base; then
  suite matrix.log relay_mixed_versions || failed+=("matrix")
else
  failed+=("base-build")
fi

if [ ${#failed[@]} -gt 0 ]; then
  echo "FAILED: ${failed[*]}; see $out" >&2
  exit 1
fi
echo "PASSED: relay_two_node three times and relay_mixed_versions once; see $out"
