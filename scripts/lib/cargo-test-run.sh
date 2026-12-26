#!/usr/bin/env bash
# Runs a Rust crate test suite with process-per-test parallelism via cargo-nextest when installed,
# falling back cleanly to `cargo test --no-fail-fast ... -- --test-threads=1` when unavailable.
# Used by both distributed farm-test (`scripts/test-fleet/fleet.mjs`) and single-machine runs
# (`scripts/test-local.sh`) so both get full multi-core test parallelism without env-var races.
set -euo pipefail

REPO_ROOT=$(cd "$(dirname "$0")/../.." && pwd)
NEXTEST_CONFIG="$REPO_ROOT/.config/nextest.toml"

find_nextest() {
  if command -v cargo-nextest >/dev/null 2>&1; then
    command -v cargo-nextest
    return 0
  fi
  local cand
  for cand in "$HOME/.cargo/bin/cargo-nextest" "$HOME/.cargo/bin/cargo-nextest.exe" \
              "$HOME/.build-farm"/nextest-*/cargo-nextest "$HOME/.build-farm"/nextest-*/cargo-nextest.exe; do
    if [ -x "$cand" ]; then
      printf '%s\n' "$cand"
      return 0
    fi
  done
  return 1
}

# Split arguments before and after `--` so both nextest and cargo-test fallback forward them cleanly.
# `--partition <spec>` (e.g. `hash:1/4`) is forwarded natively to cargo-nextest; under the
# cargo-test fallback, shard 1 runs the full crate and shards >1 exit 0 so no test is dropped.
before=()
before_fallback=()
after=()
seen_sep=0
has_config=0
has_no_fail_fast=0
has_no_tests=0
partition_spec=""
expect_partition=0
for arg in "$@"; do
  if [ "$expect_partition" -eq 1 ]; then
    partition_spec="$arg"
    before+=("$arg")
    expect_partition=0
    continue
  fi
  if [ "$seen_sep" -eq 0 ] && [ "$arg" = "--" ]; then
    seen_sep=1
    continue
  fi
  if [ "$seen_sep" -eq 0 ]; then
    case "$arg" in
      --config-file|--config-file=*) has_config=1 ;;
      --no-fail-fast) has_no_fail_fast=1 ;;
      --no-tests|--no-tests=*) has_no_tests=1 ;;
      --partition)
        expect_partition=1
        before+=("$arg")
        continue
        ;;
      --partition=*)
        partition_spec="${arg#--partition=}"
        before+=("$arg")
        continue
        ;;
    esac
    before+=("$arg")
    before_fallback+=("$arg")
  else
    after+=("$arg")
  fi
done

nextest_bin=""
if [ "${FERRYX_NO_NEXTEST:-0}" != "1" ] && nextest_bin=$(find_nextest); then
  nextest_dir=$(dirname "$nextest_bin")
  case ":$PATH:" in
    *":$nextest_dir:"*) ;;
    *) export PATH="$nextest_dir:$PATH" ;;
  esac
  cmd=(cargo nextest run)
  if [ "$has_config" -eq 0 ] && [ -f "$NEXTEST_CONFIG" ]; then
    cmd+=(--config-file "$NEXTEST_CONFIG")
  fi
  if [ "$has_no_fail_fast" -eq 0 ]; then
    cmd+=(--no-fail-fast)
  fi
  if [ "$has_no_tests" -eq 0 ]; then
    cmd+=(--no-tests=pass)
  fi
  if [ "${#before[@]}" -gt 0 ]; then
    cmd+=("${before[@]}")
  fi
  if [ "${#after[@]}" -gt 0 ]; then
    cmd+=(-- "${after[@]}")
  fi
  exec "${cmd[@]}"
fi

if [ -n "$partition_spec" ]; then
  shard_idx="${partition_spec#*:}"
  shard_idx="${shard_idx%%/*}"
  if [ -n "$shard_idx" ] && [ "$shard_idx" != "1" ]; then
    echo "cargo-test-run: nextest unavailable; shard ${partition_spec} covered by shard 1" >&2
    exit 0
  fi
fi

cmd=(cargo test)
if [ "$has_no_fail_fast" -eq 0 ]; then
  cmd+=(--no-fail-fast)
fi
if [ "${#before_fallback[@]}" -gt 0 ]; then
  cmd+=("${before_fallback[@]}")
fi
cmd+=(-- --test-threads=1)
if [ "${#after[@]}" -gt 0 ]; then
  cmd+=("${after[@]}")
fi
exec "${cmd[@]}"
