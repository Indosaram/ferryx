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
before=()
after=()
seen_sep=0
has_config=0
has_no_fail_fast=0
has_no_tests=0
for arg in "$@"; do
  if [ "$seen_sep" -eq 0 ] && [ "$arg" = "--" ]; then
    seen_sep=1
    continue
  fi
  if [ "$seen_sep" -eq 0 ]; then
    case "$arg" in
      --config-file|--config-file=*) has_config=1 ;;
      --no-fail-fast) has_no_fail_fast=1 ;;
      --no-tests|--no-tests=*) has_no_tests=1 ;;
    esac
    before+=("$arg")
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

cmd=(cargo test)
if [ "$has_no_fail_fast" -eq 0 ]; then
  cmd+=(--no-fail-fast)
fi
if [ "${#before[@]}" -gt 0 ]; then
  cmd+=("${before[@]}")
fi
cmd+=(-- --test-threads=1)
if [ "${#after[@]}" -gt 0 ]; then
  cmd+=("${after[@]}")
fi
exec "${cmd[@]}"
