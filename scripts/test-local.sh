#!/usr/bin/env bash
# Fast parallel single-machine verification runner for Ferryx (Linux/macOS).
# Exploits every structural optimization:
#   - Unified root Cargo workspace (1 dependency graph, 1 Cargo.lock, 1 profile truth)
#   - CI debug=0 + codegen-units=256 + clang/mold linker on Linux (unified R2 sccache keys)
#   - 1-pass `cargo fmt --all` across the 60-crate workspace
#   - 3-project multi-worker Vitest (`node` pure-logic + `app` + `mail`)
#   - Single parallel workspace build + process-per-test cargo-nextest across all cores
#   - Consolidated `integration` test binary (1 link instead of 95) run in parallel via nextest
#
# Usage:
#   bash scripts/test-local.sh [--only fmt,policy,ui,crates,lib,integration,bins,check,clippy]
#                              [--jobs N] [--dev-debug]
set -euo pipefail

REPO_ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$REPO_ROOT"

ONLY="fmt,policy,ui,crates,bins,lib,integration"
JOBS=""
DEV_DEBUG=0
while [ $# -gt 0 ]; do
  case "$1" in
    --only) ONLY="$2"; shift 2 ;;
    --jobs) JOBS="$2"; shift 2 ;;
    --dev-debug) DEV_DEBUG=1; shift ;;
    -h|--help)
      sed -n '2,14p' "$0"
      exit 0 ;;
    *) echo "test-local: unknown option $1" >&2; exit 2 ;;
  esac
done

CPUS=$(getconf _NPROCESSORS_ONLN 2>/dev/null || nproc 2>/dev/null || echo 4)
if [ -z "$JOBS" ]; then
  JOBS=$(( CPUS > 12 ? 12 : CPUS ))
  [ "$JOBS" -lt 1 ] && JOBS=1
fi

export PATH="$HOME/.cargo/bin:$HOME/.bun/bin:$PATH"
for _nd in "$HOME/.build-farm"/nextest-*; do
  [ -d "$_nd" ] && PATH="$_nd:$PATH"
done
export PATH
export CARGO_INCREMENTAL=0
export FERRYX_NO_PREFLIGHT=1

if [ "$DEV_DEBUG" = 0 ] && [ -f scripts/sccache/ci-profile.sh ]; then
  sh scripts/sccache/ci-profile.sh
fi

# Match Linux build hosts / GHA farm-test linker flags so R2 sccache keys stay unified.
if [ "$(uname -s)" = Linux ] && command -v clang >/dev/null 2>&1 && command -v mold >/dev/null 2>&1; then
  case "$(uname -m)" in
    x86_64)
      export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER="${CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER:-clang}"
      export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="${CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS:--C link-arg=-fuse-ld=mold}"
      ;;
    aarch64)
      export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER="${CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER:-clang}"
      export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS="${CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS:--C link-arg=-fuse-ld=mold}"
      ;;
  esac
fi

# On Linux dev/test runs, link system libssl-dev when installed instead of compiling vendored
# OpenSSL 3.6.3 from source (~3m44s uncached per target dir).
if [ "$(uname -s)" = Linux ] && [ -z "${OPENSSL_NO_VENDOR:-}" ] && [ -z "${OPENSSL_DIR:-}" ] && [ -f /usr/include/openssl/ssl.h ]; then
  for _ossl_lib in /usr/lib/x86_64-linux-gnu /usr/lib/aarch64-linux-gnu /usr/lib; do
    if [ -f "$_ossl_lib/libssl.so" ] || [ -f "$_ossl_lib/libssl.a" ]; then
      export OPENSSL_NO_VENDOR=1
      export OPENSSL_INCLUDE_DIR=/usr/include
      export OPENSSL_LIB_DIR="$_ossl_lib"
      break
    fi
  done
fi

want() {
  case ",$ONLY," in
    *,all,*|*,"$1",*) return 0 ;;
    *) return 1 ;;
  esac
}

run_stage() {
  local name="$1"; shift
  local s=$SECONDS
  echo "== test-local: [$name] starting =="
  "$@"
  echo "== test-local: [$name] PASS ($((SECONDS - s))s) =="
}

total_start=$SECONDS
echo "== test-local: only=$ONLY jobs=$JOBS cpus=$CPUS nextest=$(command -v cargo-nextest >/dev/null 2>&1 && echo yes || echo fallback) =="

# When both non-Cargo stages (fmt/policy/ui) and Cargo stages run, build ui/dist first if any
# src-tauri stage needs it, then run fmt, policy, and ui tests concurrently with Rust crates.
bg_pids=()
bg_names=()
bg_logs=()
bg_dir=$(mktemp -d)
trap 'rm -rf "$bg_dir"' EXIT

start_bg_stage() {
  local name="$1"; shift
  local log="$bg_dir/$name.log"
  bg_names+=("$name")
  bg_logs+=("$log")
  (
    s=$SECONDS
    echo "== test-local: [$name] starting (parallel) =="
    "$@"
    echo "== test-local: [$name] PASS ($((SECONDS - s))s) =="
  ) >"$log" 2>&1 &
  bg_pids+=("$!")
}

wait_bg_stages() {
  local failed=0 i pid name log
  for i in "${!bg_pids[@]}"; do
    pid="${bg_pids[$i]}"
    name="${bg_names[$i]}"
    log="${bg_logs[$i]}"
    if wait "$pid"; then
      tail -n 1 "$log" || true
    else
      echo "== test-local: [$name] FAILED ==" >&2
      cat "$log" >&2
      failed=1
    fi
  done
  bg_pids=()
  bg_names=()
  bg_logs=()
  return "$failed"
}

has_rust_stage=0
if want crates || want check || want clippy || want bins || want lib || want integration; then
  has_rust_stage=1
fi
needs_ui_dist=0
if want check || want clippy || want bins || want lib || want integration; then
  needs_ui_dist=1
fi

if want ui && [ "$needs_ui_dist" = 1 ]; then
  run_stage ui-build bun run --cwd ui build
fi

if [ "$has_rust_stage" = 1 ]; then
  if want fmt; then
    start_bg_stage fmt bash -c '
      printf "%s\n" Cargo.toml crates/ferryx-rd/Cargo.toml crates/ferryx-browser-engine/Cargo.toml crates/ferryx-vt/Cargo.toml crates/ferryx-host/Cargo.toml \
        | xargs -P "${FERRYX_FMT_JOBS:-8}" -I{} sh -c '\''[ ! -f "$1" ] || (cd "$(dirname "$1")" && cargo fmt --all -- --check) || { echo "fmt failed: $1" >&2; exit 1; }'\'' _ {}
    '
  fi
  if want policy; then
    start_bg_stage policy bash -c '
      bun scripts/release-workflow-policy.mjs &&
      bun scripts/native-terminal-thread-policy.mjs &&
      bun test scripts/native-terminal-thread-policy.test.mjs &&
      bun scripts/multi-window-policy.mjs &&
      bun test scripts/multi-window-policy.test.mjs &&
      bun scripts/crate-policy.mjs &&
      bun test scripts/crate-policy.test.mjs &&
      python3 scripts/ci_native_tests_test.py
    '
  fi
  if want ui; then
    if [ "$needs_ui_dist" = 1 ]; then
      start_bg_stage ui bash -c '
        bun run --cwd ui typecheck:test &&
        VITEST_MAX_WORKERS="${VITEST_MAX_WORKERS:-'"$JOBS"'}" bun run --cwd ui test
      '
    else
      start_bg_stage ui bash -c '
        bun run --cwd ui build &&
        bun run --cwd ui typecheck:test &&
        VITEST_MAX_WORKERS="${VITEST_MAX_WORKERS:-'"$JOBS"'}" bun run --cwd ui test
      '
    fi
  fi
else
  if want fmt; then
    run_stage fmt bash -c '
      printf "%s\n" Cargo.toml crates/ferryx-rd/Cargo.toml crates/ferryx-browser-engine/Cargo.toml crates/ferryx-vt/Cargo.toml crates/ferryx-host/Cargo.toml \
        | xargs -P "${FERRYX_FMT_JOBS:-8}" -I{} sh -c '\''[ ! -f "$1" ] || (cd "$(dirname "$1")" && cargo fmt --all -- --check) || { echo "fmt failed: $1" >&2; exit 1; }'\'' _ {}
    '
  fi
  if want policy; then
    run_stage policy bash -c '
      bun scripts/release-workflow-policy.mjs &&
      bun scripts/native-terminal-thread-policy.mjs &&
      bun test scripts/native-terminal-thread-policy.test.mjs &&
      bun scripts/multi-window-policy.mjs &&
      bun test scripts/multi-window-policy.test.mjs &&
      bun scripts/crate-policy.mjs &&
      bun test scripts/crate-policy.test.mjs &&
      python3 scripts/ci_native_tests_test.py
    '
  fi
  if want ui; then
    run_stage ui bash -c '
      bun run --cwd ui build &&
      bun run --cwd ui typecheck:test &&
      VITEST_MAX_WORKERS="${VITEST_MAX_WORKERS:-'"$JOBS"'}" bun run --cwd ui test
    '
  fi
fi

if want check; then
  run_stage check cargo check --locked --manifest-path src-tauri/Cargo.toml
fi

if want clippy; then
  run_stage clippy cargo clippy --locked --manifest-path src-tauri/Cargo.toml --all-targets --all-features
fi

if want crates; then
  run_stage crates bash -c '
    set -euo pipefail
    # 1. Single parallel workspace build + nextest across all non-app/non-hub workspace crates.
    bash scripts/lib/cargo-test-run.sh --locked --workspace \
      --exclude ferryx \
      --exclude ferryx-hub \
      --exclude ferryx-hub-core \
      --exclude ferryx-hub-voice \
      --exclude ferryx-hub-sync \
      --exclude ferryx-hub-policy \
      --exclude ferryx-hub-lanes \
      --exclude ferryx-hub-supervisor \
      --exclude ferryx-hub-chat \
      --exclude ferryx-hub-ops \
      --exclude ferryx-hub-engine \
      --exclude ferryx-hub-checkpoint \
      --exclude ferryx-hub-agent \
      --exclude ferryx-hub-http
    # 2. All 8 hub crates compiled & tested in ONE unified parallel Cargo/nextest pass with full
    #    production chat connectors enabled (no sequential per-crate resolve/link overhead).
    hub_f=$(bun scripts/lib/crate-features.mjs crates/ferryx-hub/Cargo.toml | sed "s/^--features //")
    hub_flags=""
    if [ -n "$hub_f" ]; then
      IFS=, read -r -a _hf <<< "$hub_f"
      _prefixed=()
      for _feat in "${_hf[@]}"; do _prefixed+=("ferryx-hub/$_feat"); done
      hub_flags="--features $(IFS=,; echo "${_prefixed[*]}")"
    fi
    bash scripts/lib/cargo-test-run.sh --locked \
      -p ferryx-hub-core -p ferryx-hub-voice -p ferryx-hub-sync \
      -p ferryx-hub-policy -p ferryx-hub-lanes -p ferryx-hub-supervisor -p ferryx-hub-chat -p ferryx-hub-ops \
      -p ferryx-hub-engine \
      -p ferryx-hub-checkpoint -p ferryx-hub-agent -p ferryx-hub-http -p ferryx-hub \
      $hub_flags
    # 3. Excluded sub-workspaces (ferryx-rd under PipeWire, plus standalone prototype/engine crates).
    if command -v wireplumber >/dev/null 2>&1; then
      bash crates/ferryx-rd/ferryx-rd-host/tests/support/with-pipewire.sh \
        bash scripts/lib/cargo-test-run.sh --locked --manifest-path crates/ferryx-rd/Cargo.toml
    else
      bash scripts/lib/cargo-test-run.sh --locked --manifest-path crates/ferryx-rd/Cargo.toml
    fi
    bash scripts/lib/cargo-test-run.sh --manifest-path crates/ferryx-rd/ferryx-rd-app/Cargo.toml --features agent --lib dispatch_contract
    for m in crates/ferryx-browser-engine/Cargo.toml crates/ferryx-vt/Cargo.toml crates/ferryx-host/Cargo.toml; do
      [ -f "$m" ] || continue
      f=$(bun scripts/lib/crate-features.mjs "$m")
      bash scripts/lib/cargo-test-run.sh --manifest-path "$m" $f
    done
  '
fi

if want bins; then
  run_stage bins cargo test --locked --manifest-path src-tauri/Cargo.toml --bins --no-fail-fast
fi

if want lib; then
  run_stage lib bash -c '
    set -euo pipefail
    out=$(mktemp -d)
    trap "rm -rf \"$out\"" EXIT
    bun scripts/test-fleet/shard.mjs build --out "$out/build"
    indices=$(seq -s, 0 $(( '"$JOBS"' - 1 )))
    bun scripts/test-fleet/shard.mjs run --from "$out/build" --shards '"$JOBS"' --index "$indices" --concurrency '"$JOBS"' --out "$out/results"
    bun scripts/test-fleet/shard.mjs merge --shards '"$JOBS"' "$out/results"
  '
fi

if want integration; then
  run_stage integration bun scripts/test-fleet/shard.mjs integration --index 0 --of 1 --concurrency "$JOBS"
fi

wait_bg_stages
echo "== test-local: ALL SELECTED STAGES PASSED in $((SECONDS - total_start))s =="
