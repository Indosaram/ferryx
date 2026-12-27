#!/usr/bin/env bash
# Both QA scenarios of control-to-node forwarding, on a control relay and a data node that run as
# real processes on loopback ports with stores in temporary directories:
#   old-client.log  a client that dials only the canonical origin uses a shell on a machine whose
#                   home is the node
#   abort.log       the node is killed while it answers: the client sees an abort, and an
#                   allocation is delivered at most once
#
# Usage: scripts/qa/relay-forward-qa.sh [--evidence-dir <dir>]
# Builds with cargo, so run it on a build host. Needs macOS or Linux.
set -euo pipefail

cd "$(dirname "$0")/../.."
ROOT=$(pwd)
EVIDENCE_DIR=".omo/evidence/relay-scale-out/task-7"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --evidence-dir)
      [[ $# -ge 2 ]] || { echo "--evidence-dir needs a directory" >&2; exit 2; }
      EVIDENCE_DIR="$2"
      shift 2
      ;;
    *) echo "usage: $0 [--evidence-dir <dir>]" >&2; exit 2 ;;
  esac
done
mkdir -p "$EVIDENCE_DIR"

cargo build --manifest-path crates/ferryx-relay/Cargo.toml --bin ferryx-relay
relay_target_dir=${CARGO_TARGET_DIR:-$ROOT/target}
case "$relay_target_dir" in
  /*) ;;
  *) relay_target_dir=$ROOT/$relay_target_dir ;;
esac
export FERRYX_RELAY_BIN="$relay_target_dir/${CARGO_BUILD_TARGET:+$CARGO_BUILD_TARGET/}debug/ferryx-relay"
[[ -x "$FERRYX_RELAY_BIN" ]] || { echo "FAIL: built ferryx-relay not found at $FERRYX_RELAY_BIN" >&2; exit 1; }

# scenario <log> <manifest> <test> <line the log must have>...
scenario() {
  local log="$EVIDENCE_DIR/$1" manifest="$2" test="$3" line
  shift 3
  local cargo_args=(test --manifest-path "$manifest")
  if [[ "$manifest" == "src-tauri/Cargo.toml" ]]; then
    cargo_args+=(--no-default-features --test integration)
    test="relay_node_processes::$test"
  else
    cargo_args+=(--test relay_node_processes)
  fi
  cargo "${cargo_args[@]}" -- --exact "$test" --nocapture --test-threads=1 2>&1 | tee "$log"
  # A renamed test would pass by running nothing.
  for line in "1 passed; 0 failed" "$@"; do
    grep -qF -- "$line" "$log" || { echo "FAIL: $log has no line with: $line" >&2; exit 1; }
  done
  echo "PASS: $test ($log)"
}

scenario old-client.log src-tauri/Cargo.toml a_client_of_the_canonical_origin_opens_a_terminal_on_the_node \
  "serving a request that control forwarded" \
  "QA: the terminal on the node showed"
scenario abort.log crates/ferryx-relay/Cargo.toml a_node_killed_midway_aborts_the_response_and_no_request_is_repeated \
  "QA: the client's response ended with" \
  "QA: the machine did not get the POST a second time"
